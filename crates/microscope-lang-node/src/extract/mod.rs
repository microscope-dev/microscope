//! Extracts V8 runtime metadata and validates pre-generated Torque/header layouts
//! against the `v8dbg_` postmortem constants exported by a Node/V8 binary.
//!
//! Only uncompressed 64-bit tagged pointers (`v8dbg_TaggedSize == 8`) without the
//! V8 sandbox are supported; mismatched builds are rejected with an explicit reason
//! rather than misreading heap memory.

#[rustfmt::skip]
#[path = "layouts.gen.rs"]
mod layouts;

mod accessors;
mod arm64;
#[cfg(test)]
mod arm64_tests;
mod inspector;
mod inspector_activation;
mod node_tasks;
mod symbols;

#[cfg(test)]
mod conformance;

#[cfg(test)]
mod headers;

#[cfg(test)]
mod deoptimization;

#[cfg(test)]
mod bytecodes;

#[cfg(test)]
mod builtins;

#[cfg(test)]
mod translate;

#[cfg(test)]
mod isolate_oracle;

use std::collections::BTreeMap;
use std::sync::Arc;

use object::{Object, ObjectSection, ObjectSymbol, SectionKind, SymbolKind};

use crate::image::v8::{Constant, DYNAMIC_SYMBOLS, Field, V8Layout, V8Runtime, V8Version};

pub(crate) const FRAME_FUNCTION_OFFSET: &str = "v8dbg_off_fp_function";

pub fn is_v8(image: &microscope_debuginfo::ModuleImage) -> bool {
    image.symbol_named(FRAME_FUNCTION_OFFSET).is_ok() || image.symbol_named(EMBEDDED_BLOB).is_ok()
}

pub(crate) fn carries_runtime<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> bool {
    if !microscope_debuginfo::debug_info::elf::strtab_might_contain(
        object,
        FRAME_FUNCTION_OFFSET.as_bytes(),
    ) {
        return false;
    }
    object
        .symbols()
        .chain(object.dynamic_symbols())
        .any(|symbol| {
            symbol
                .name()
                .is_ok_and(|raw| symbols::sym_name(object, raw) == FRAME_FUNCTION_OFFSET)
        })
}

const EMBEDDED_BLOB: &str = "v8_Default_embedded_blob_code_";

const BUILTIN: &str = "Builtins_";

use crate::image::v8::CURRENT_ISOLATE;

const GET_CURRENT: &str = "_ZN2v87Isolate10GetCurrentEv";

/// Recovers the current-isolate TLS location from `v8::Isolate::GetCurrent` when
/// the internal TLS symbol is stripped or hidden.
pub(crate) fn add_thread_locals<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    thread_locals: &mut std::collections::BTreeMap<
        std::sync::Arc<str>,
        Result<microscope_debuginfo::ThreadLocal, std::sync::Arc<str>>,
    >,
) {
    if thread_locals.contains_key(CURRENT_ISOLATE) {
        return;
    }
    let Some(accessor) = object
        .symbols()
        .chain(object.dynamic_symbols())
        .find(|symbol| {
            symbol.kind() == SymbolKind::Text
                && symbol
                    .name()
                    .is_ok_and(|raw| symbols::sym_name(object, raw) == GET_CURRENT)
        })
    else {
        return;
    };
    thread_locals.insert(
        CURRENT_ISOLATE.into(),
        microscope_debuginfo::debug_info::elf::accessor_thread_local(object, accessor.address()),
    );
}

/// V8 continuation trampolines entered with an already-established Ignition
/// `%rbp` frame (e.g. lazy/eager deoptimization return targets) rather than via
/// a `call` instruction pushing a return address at `[%rsp]`.
const FRAME_POINTER_BUILTINS: &[&str] = &[
    "Builtins_InterpreterEnterAtBytecode",
    "Builtins_InterpreterEnterAtNextBytecode",
    "Builtins_RestartFrameTrampoline",
];

fn is_frame_pointer_builtin(name: &str) -> bool {
    FRAME_POINTER_BUILTINS.contains(&name)
}

pub(crate) fn builtin_ranges(
    object: &object::File<'_>,
) -> Vec<microscope_core::AddressRange<microscope_core::ImageAddress>> {
    builtin_ranges_matching(object, |name| !is_frame_pointer_builtin(name))
}

pub(crate) fn frame_pointer_builtin_ranges(
    object: &object::File<'_>,
) -> Vec<microscope_core::AddressRange<microscope_core::ImageAddress>> {
    builtin_ranges_matching(object, is_frame_pointer_builtin)
}

fn builtin_ranges_matching(
    object: &object::File<'_>,
    keep: impl Fn(&str) -> bool,
) -> Vec<microscope_core::AddressRange<microscope_core::ImageAddress>> {
    let Some(blob) = object
        .symbols()
        .find(|symbol| {
            symbol
                .name()
                .is_ok_and(|raw| symbols::sym_name(object, raw) == EMBEDDED_BLOB)
        })
        .map(|symbol| symbol.address())
    else {
        return Vec::new();
    };

    // On Mach-O (`nlist_64`), symbol sizes are 0; pre-collect sorted text symbol
    // addresses once so every builtin's upper bound resolves in O(log N).
    let needs_inferred_sizes = object.format() == object::BinaryFormat::MachO;
    let sorted_text_addrs: Vec<u64> = if needs_inferred_sizes {
        let mut addrs: Vec<u64> = object
            .symbols()
            .filter(|s| s.kind() == SymbolKind::Text && s.is_definition() && s.address() >= blob)
            .map(|s| s.address())
            .collect();
        addrs.sort_unstable();
        addrs.dedup();
        addrs
    } else {
        Vec::new()
    };

    let mut builtins: Vec<_> = object
        .symbols()
        .filter(|symbol| {
            symbol.kind() == SymbolKind::Text
                && symbol.address() >= blob
                && symbol.name().is_ok_and(|raw| {
                    let name = symbols::sym_name(object, raw);
                    name.starts_with(BUILTIN) && keep(name)
                })
        })
        .filter_map(|symbol| {
            let section = object.section_by_index(symbol.section_index()?).ok()?;
            if section.kind() != SectionKind::Text {
                return None;
            }
            let addr = symbol.address();
            let size = if symbol.size() > 0 {
                symbol.size()
            } else if needs_inferred_sizes {
                let sec_end = section.address().checked_add(section.size())?;
                let next_idx = sorted_text_addrs.partition_point(|&a| a <= addr);
                let next_addr = sorted_text_addrs
                    .get(next_idx)
                    .copied()
                    .unwrap_or(sec_end)
                    .min(sec_end);
                next_addr.saturating_sub(addr)
            } else {
                0
            };
            if size == 0 {
                return None;
            }
            let end = addr.checked_add(size)?;
            Some(microscope_core::AddressRange {
                start: microscope_core::ImageAddress::new(addr),
                end: microscope_core::ImageAddress::new(end),
            })
        })
        .collect();
    builtins.sort_unstable_by_key(|range| range.start);
    builtins.dedup_by_key(|range| range.start);
    debug_assert!(
        builtins.is_sorted_by(|first, second| first.start < second.start),
        "the {} builtins' image addresses are not strictly ascending",
        builtins.len()
    );
    builtins
}

pub(super) struct Generated {
    pub major: u32,
    pub minor: u32,
    pub fields: &'static [(Field, u32)],

    pub constants: &'static [(Constant, i64)],

    pub instance_types: &'static [(&'static str, u16)],

    pub checked: &'static [(&'static str, i64)],
}

impl Generated {
    fn layout(&self) -> V8Layout {
        let mut layout = V8Layout::default();
        for &(field, offset) in self.fields {
            debug_assert!(
                !layout.has(field),
                "V8 {}.{}'s generated layout gives {} twice",
                self.major,
                self.minor,
                field.name()
            );
            layout.set_field(field, u64::from(offset));
            debug_assert_eq!(
                layout.field(field),
                Some(u64::from(offset)),
                "V8 {}.{}'s generated offset of {} does not fit a layout",
                self.major,
                self.minor,
                field.name()
            );
        }

        for &(constant, value) in self.constants {
            debug_assert!(
                constant.is_torque(),
                "V8 {}.{}'s generated layout gives {}, which the binary exports",
                self.major,
                self.minor,
                constant.name()
            );
            debug_assert!(
                !layout.has_constant(constant),
                "V8 {}.{}'s generated layout gives {} twice",
                self.major,
                self.minor,
                constant.name()
            );
            layout.set_constant(constant, value);
            debug_assert!(
                layout.has_constant(constant),
                "V8 {}.{}'s generated {} is {value}, which reads back as absent",
                self.major,
                self.minor,
                constant.name()
            );
        }

        layout
    }

    fn instance_type(&self, name: &str) -> Option<u16> {
        self.instance_types
            .iter()
            .find(|(own, _)| *own == name)
            .map(|&(_, value)| value)
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "a const block fails the build on an index out of bounds"
)]
const _: () = {
    let mut at = 1;
    while at < layouts::GENERATED.len() {
        let (before, after) = (&layouts::GENERATED[at - 1], &layouts::GENERATED[at]);
        assert!(
            before.major < after.major
                || (before.major == after.major && before.minor < after.minor),
            "the generated layouts' versions are not strictly ascending"
        );
        at += 1;
    }
};

#[must_use]
pub fn generated_layout(major: u32, minor: u32) -> Option<V8Layout> {
    layouts::GENERATED
        .iter()
        .find(|generated| (generated.major, generated.minor) == (major, minor))
        .map(Generated::layout)
}

const PREFIX: &str = "v8dbg_";

const VERSION: [&str; 4] = [
    "_ZN2v88internal7Version6major_E",
    "_ZN2v88internal7Version6minor_E",
    "_ZN2v88internal7Version6build_E",
    "_ZN2v88internal7Version6patch_E",
];

const CHECKED_FIELDS: &[(Field, &str)] = &[
    (Field::HeapObjectMap, "HeapObject__map"),
    (Field::StringLength, "String__length"),
    (Field::ConsStringFirst, "ConsString__first"),
    (Field::ConsStringSecond, "ConsString__second"),
    (Field::SlicedStringParent, "SlicedString__parent"),
    (Field::SlicedStringOffset, "SlicedString__offset"),
    (Field::ThinStringActual, "ThinString__actual"),
    (Field::SymbolDescription, "Symbol__name"),
    (Field::ExternalStringResource, "ExternalString__resource"),
    (Field::SeqOneByteStringChars, "SeqOneByteString__chars"),
    (Field::SeqTwoByteStringChars, "SeqTwoByteString__chars"),
    (Field::FixedArrayBaseLength, "FixedArrayBase__length"),
    (Field::FixedArrayObjects, "FixedArray__data"),
    (Field::MapInstanceSizeInWords, "Map__instance_size_in_words"),
    (
        Field::MapInobjectPropertiesStartOrConstructorFunctionIndex,
        "Map__inobject_properties_start_or_constructor_function_index",
    ),
    (Field::MapInstanceType, "Map__instance_type"),
    (Field::MapBitField, "Map__bit_field"),
    (Field::MapBitField2, "Map__bit_field2"),
    (Field::MapBitField3, "Map__bit_field3"),
    (Field::MapPrototype, "Map__prototype"),
    (
        Field::MapConstructorOrBackPointerOrNativeContext,
        "Map__constructor_or_back_pointer",
    ),
    (Field::MapInstanceDescriptors, "Map__instance_descriptors"),
    (Field::JSFunctionCode, "JSFunction__code"),
    (Field::JSFunctionSharedFunctionInfo, "JSFunction__shared"),
    (Field::JSFunctionContext, "JSFunction__context"),
    (
        Field::JSFunctionFeedbackCell,
        "JSFunction__raw_feedback_cell",
    ),
    (Field::FeedbackCellValue, "FeedbackCell__value"),
    (
        Field::SharedFunctionInfoNameOrScopeInfo,
        "SharedFunctionInfo__name_or_scope_info",
    ),
    (
        Field::SharedFunctionInfoOuterScopeInfoOrFeedbackMetadata,
        "SharedFunctionInfo__feedback_metadata",
    ),
    (
        Field::SharedFunctionInfoScript,
        "SharedFunctionInfo__script",
    ),
    (
        Field::SharedFunctionInfoScript,
        "SharedFunctionInfo__raw_script",
    ),
    (
        Field::SharedFunctionInfoLength,
        "SharedFunctionInfo__length",
    ),
    (
        Field::SharedFunctionInfoFormalParameterCount,
        "SharedFunctionInfo__internal_formal_parameter_count",
    ),
    (
        Field::SharedFunctionInfoFunctionTokenOffset,
        "SharedFunctionInfo__raw_function_token_offset",
    ),
    (Field::SharedFunctionInfoFlags, "SharedFunctionInfo__flags"),
    (
        Field::SharedFunctionInfoWrapperSharedInfo,
        "SharedFunctionInfoWrapper__shared_info",
    ),
    (
        Field::UncompiledDataInferredName,
        "UncompiledData__inferred_name",
    ),
    (
        Field::UncompiledDataStartPosition,
        "UncompiledData__start_position",
    ),
    (
        Field::UncompiledDataEndPosition,
        "UncompiledData__end_position",
    ),
    (Field::BytecodeArrayLength, "BytecodeArray__length"),
    (Field::BytecodeArrayWrapper, "BytecodeArray__wrapper"),
    (Field::BytecodeArrayBytes, "BytecodeArray__data"),
    (Field::ScriptSource, "Script__source"),
    (Field::ScriptName, "Script__name"),
    (Field::ScriptLineEnds, "Script__line_ends"),
    (
        Field::ScriptEvalFromSharedOrWrappedArguments,
        "Script__eval_from_shared_or_wrapped_arguments",
    ),
    (Field::ScriptEvalFromPosition, "Script__eval_from_position"),
    (
        Field::JSReceiverPropertiesOrHash,
        "JSReceiver__raw_properties_or_hash",
    ),
    (Field::JSObjectElements, "JSObject__elements"),
    (
        Field::DescriptorArrayDescriptors,
        "DescriptorArray__header_size",
    ),
    (Field::CodeInstructionStart, "Code__instruction_start"),
    (Field::CodeInstructionSize, "Code__instruction_size"),
    (Field::CodeFlags, "Code__flags"),
    (Field::CodeInstructionStream, "Code__instruction_stream"),
    (Field::CodeWrapper, "Code__wrapper"),
    (Field::HeapNumberValue, "HeapNumber__value"),
    (Field::OddballKind, "Oddball__kind"),
    (Field::JSDateValue, "JSDate__value"),
    (Field::JSRegExpSource, "JSRegExp__source"),
    (Field::JSTypedArrayBasePointer, "JSTypedArray__base_pointer"),
    (
        Field::JSTypedArrayExternalPointer,
        "JSTypedArray__external_pointer",
    ),
    (
        Field::JSArrayBufferViewRawByteLength,
        "JSArrayBufferView__byte_length",
    ),
    (
        Field::JSArrayBufferViewRawByteOffset,
        "JSArrayBufferView__byte_offset",
    ),
    (
        Field::JSArrayBufferBackingStore,
        "JSArrayBuffer__backing_store",
    ),
    (
        Field::JSArrayBufferRawByteLength,
        "JSArrayBuffer__byte_length",
    ),
    (
        Field::JSFunctionPrototypeOrInitialMap,
        "JSFunction__prototype_or_initial_map",
    ),
    (Field::AccessorPairGetter, "AccessorPair__getter"),
    (Field::AccessorPairSetter, "AccessorPair__setter"),
];

#[expect(
    clippy::indexing_slicing,
    reason = "a const block fails the build on an index out of bounds"
)]
const _: () = {
    let mut at = 0;
    while at < CHECKED_FIELDS.len() {
        let name = CHECKED_FIELDS[at].1.as_bytes();
        let mut separators = 0;
        let mut byte = 1;
        while byte < name.len() {
            if name[byte - 1] == b'_' && name[byte] == b'_' {
                separators += 1;
            }
            byte += 1;
        }
        assert!(
            separators == 1,
            "a checked field's constant is not written Class__field"
        );
        at += 1;
    }
};

#[derive(Debug, Default)]
struct Exports {
    values: BTreeMap<String, i64>,
    version: [Option<u32>; 4],

    in_symbol_table: bool,
    sandbox: bool,
}

fn builtin_bounds<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> Option<microscope_core::AddressRange<microscope_core::ImageAddress>> {
    let mut start: Option<u64> = None;
    let mut end: Option<u64> = None;
    for symbol in object.symbols().chain(object.dynamic_symbols()) {
        if symbol.kind() != SymbolKind::Text
            || !symbol
                .name()
                .is_ok_and(|raw| symbols::sym_name(object, raw).starts_with(BUILTIN))
        {
            continue;
        }
        let addr = symbol.address();
        start = Some(start.map_or(addr, |cur| cur.min(addr)));
        let size = symbol.size().max(4);
        if let Some(symbol_end) = addr.checked_add(size) {
            end = Some(end.map_or(symbol_end, |cur| cur.max(symbol_end)));
        }
    }
    let (start, end) = (start?, end?);
    (start <= end).then(|| microscope_core::AddressRange {
        start: microscope_core::ImageAddress::new(start),
        end: microscope_core::ImageAddress::new(end),
    })
}

pub(crate) fn early_runtime<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> Option<crate::V8EarlyRuntime> {
    if !carries_runtime(object) {
        return None;
    }
    let runtime = describe(&exports(object))?;
    let mut thread_locals = microscope_debuginfo::debug_info::elf::load_thread_locals(object);
    add_thread_locals(object, &mut thread_locals);
    Some((
        runtime,
        thread_locals.remove(CURRENT_ISOLATE),
        builtin_bounds(object),
    ))
}

pub(crate) fn runtime(object: &object::File<'_>) -> Option<V8Runtime> {
    let exports = exports(object);
    let mut runtime = describe(&exports)?;
    let syms = symbols::ExtractorSymbols::new(object);
    if exports.version.iter().all(Option::is_some) {
        runtime.dispatch_table = accessors::dispatch_table(&syms, runtime.version);
        runtime.embedded_blob = accessors::embedded_blob(&syms);
    }
    runtime.node = accessors::node_release(&syms);
    runtime.inspector = inspector::layout(&syms);
    runtime.tasks = node_tasks::layout(&syms, runtime.layout.as_ref());
    runtime.entry_stack = accessors::entry_stack(&syms);
    Some(runtime)
}

const UNKNOWN_VERSION: &str =
    "it exports V8's v8dbg_ constants but not v8::internal::Version, so its version is unknown";

fn describe(exports: &Exports) -> Option<V8Runtime> {
    if !exports.values.contains_key(FRAME_FUNCTION_OFFSET) {
        return None;
    }

    let flags = if exports.in_symbol_table {
        0
    } else {
        DYNAMIC_SYMBOLS
    };
    let [Some(major), Some(minor), Some(build), Some(patch)] = exports.version else {
        return Some(V8Runtime {
            version: V8Version::default(),
            flags,
            layout: Err(UNKNOWN_VERSION.into()),
            dispatch_table: Err(UNKNOWN_VERSION.into()),
            embedded_blob: Err(UNKNOWN_VERSION.into()),
            node: Err(UNKNOWN_VERSION.into()),
            inspector: Err(UNKNOWN_VERSION.into()),
            tasks: Err(UNKNOWN_VERSION.into()),
            entry_stack: Err(UNKNOWN_VERSION.into()),
        });
    };

    let version = V8Version {
        major,
        minor,
        build,
        patch,
    };
    let unread: Arc<str> = "the module's code was not read".into();
    Some(V8Runtime {
        version,
        flags,
        layout: bind(version, &exports.values, exports.sandbox),
        dispatch_table: Err(unread.clone()),
        embedded_blob: Err(unread.clone()),
        inspector: Err(unread.clone()),
        tasks: Err(unread.clone()),
        entry_stack: Err(unread.clone()),
        node: Err(unread),
    })
}

fn exports<'data, R: object::ReadRef<'data>>(object: &object::File<'data, R>) -> Exports {
    let mut exports = Exports::default();
    let tables = object
        .symbols()
        .map(|symbol| (symbol, true))
        .chain(object.dynamic_symbols().map(|symbol| (symbol, false)));
    for (symbol, in_symbol_table) in tables {
        let Ok(raw_name) = symbol.name() else {
            continue;
        };
        let name = symbols::sym_name(object, raw_name);

        exports.sandbox |= is_sandbox_api(name);
        if !symbol.is_definition() {
            continue;
        }

        if name.starts_with(PREFIX) {
            exports.in_symbol_table |= in_symbol_table;
            if !exports.values.contains_key(name)
                && let Some(value) = int_value(object, &symbol)
            {
                exports.values.insert(name.to_owned(), value);
            }
        } else if let Some(slot) = VERSION
            .iter()
            .zip(exports.version.iter_mut())
            .find_map(|(own, slot)| (*own == name).then_some(slot))
            && slot.is_none()
        {
            *slot = int_value(object, &symbol).and_then(|value| u32::try_from(value).ok());
        }
    }

    exports
}

fn is_sandbox_api(name: &str) -> bool {
    (name.starts_with("_ZN2v82V8") && name.contains("Sandbox"))
        || name.starts_with("_ZN2v88internal7Sandbox")
}

fn int_value<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    symbol: &object::Symbol<'data, '_, R>,
) -> Option<i64> {
    if !matches!(symbol.size(), 0 | 4) {
        return None;
    }

    let section = object.section_by_index(symbol.section_index()?).ok()?;
    if section.file_range().is_none() {
        return Some(0);
    }

    let bytes = section.data_range(symbol.address(), 4).ok()??;
    Some(i64::from(i32::from_le_bytes(bytes.try_into().ok()?)))
}

/// Binds a pre-generated Torque layout for `version` against the binary's exported
/// `v8dbg_` symbols.
///
/// `v8dbg_` supplies frame offsets and runtime constants while the generated layout
/// supplies full heap-object offsets; every overlapping field, instance type, and
/// checked constant must match before the layout is accepted.
fn bind(
    version: V8Version,
    values: &BTreeMap<String, i64>,
    sandbox: bool,
) -> Result<V8Layout, Arc<str>> {
    let generated = layouts::GENERATED
        .iter()
        .find(|generated| (generated.major, generated.minor) == (version.major, version.minor))
        .ok_or_else(|| -> Arc<str> {
            format!(
                "V8 {}.{} has no layout in this build of microscope (supported: Node 22, 24, 26)",
                version.major, version.minor
            )
            .into()
        })?;
    refuse_configuration(version, values, sandbox)?;

    let mut layout = generated.layout();
    for &constant in Constant::ALL {
        if !constant.is_torque()
            && let Some(&value) = values.get(&format!("{PREFIX}{}", constant.name()))
        {
            layout.set_constant(constant, value);
        }
    }

    check_fields(version, &layout, values)?;
    check_instance_types(version, generated, values)?;
    check_constants(version, generated, values)?;
    check_complete(version, &layout)?;
    debug_assert_eq!(
        layout.constant(Constant::TaggedSize),
        Some(8),
        "V8 {version} bound with a tagged size refuse_configuration refuses"
    );
    debug_assert_eq!(
        layout.constant(Constant::SmiShiftSize),
        Some(31),
        "V8 {version} bound with a Smi shift refuse_configuration refuses"
    );
    for &(name, own) in generated.checked {
        let bound = Constant::named(name).and_then(|constant| layout.constant(constant));
        debug_assert!(
            bound.is_none_or(|value| value == own),
            "V8 {version} bound {PREFIX}{name} as {bound:?}, but its headers make it {own}"
        );
    }
    Ok(layout)
}

fn check_constants(
    version: V8Version,
    generated: &Generated,
    values: &BTreeMap<String, i64>,
) -> Result<(), Arc<str>> {
    for &(name, own) in generated.checked {
        if let Some(&value) = values.get(&format!("{PREFIX}{name}"))
            && value != own
        {
            return Err(format!(
                "V8 {version}'s {PREFIX}{name} is {value}, but its headers make it {own}"
            )
            .into());
        }
    }

    Ok(())
}

fn refuse_configuration(
    version: V8Version,
    values: &BTreeMap<String, i64>,
    sandbox: bool,
) -> Result<(), Arc<str>> {
    let scalar = |constant: Constant| {
        values
            .get(&format!("{PREFIX}{}", constant.name()))
            .copied()
            .ok_or_else(|| -> Arc<str> {
                format!("V8 {version} exports no {PREFIX}{}", constant.name()).into()
            })
    };

    match scalar(Constant::TaggedSize)? {
        8 => {}
        size => {
            return Err(format!(
                "V8 {version} keeps tagged values in {size} bytes, built with pointer \
                 compression, which microscope does not read"
            )
            .into());
        }
    }

    match scalar(Constant::SmiShiftSize)? {
        31 => {}
        0 => {
            return Err(format!(
                "V8 {version} has 31-bit Smis (v8dbg_SmiShiftSize is 0), which microscope \
                 does not read"
            )
            .into());
        }
        shift => {
            return Err(
                format!("V8 {version}'s v8dbg_SmiShiftSize is {shift}, not 31 or 0").into(),
            );
        }
    }

    if sandbox {
        return Err(format!(
            "V8 {version} is built with V8's sandbox, which microscope does not read"
        )
        .into());
    }

    Ok(())
}

fn class_values<'a>(
    values: &'a BTreeMap<String, i64>,
    field: &str,
) -> impl Iterator<Item = (&'a str, i64)> {
    let prefix = format!("{PREFIX}class_{field}__");
    values
        .range(prefix.clone()..)
        .take_while(move |(name, _)| name.starts_with(&prefix))
        .map(|(name, &value)| (name.as_str(), value))
}

fn check_fields(
    version: V8Version,
    layout: &V8Layout,
    values: &BTreeMap<String, i64>,
) -> Result<(), Arc<str>> {
    for &(field, name) in CHECKED_FIELDS {
        for (symbol, value) in class_values(values, name) {
            let Some(offset) = layout.field(field) else {
                return Err(format!(
                    "V8 {version} exports {symbol}, but its generated layout has no {}",
                    field.name()
                )
                .into());
            };

            if u64::try_from(value) != Ok(offset) {
                return Err(format!(
                    "V8 {version}'s {symbol} is {value}, but its generated layout puts {} \
                     at {offset}",
                    field.name()
                )
                .into());
            }
        }
    }

    Ok(())
}

fn check_instance_types(
    version: V8Version,
    generated: &Generated,
    values: &BTreeMap<String, i64>,
) -> Result<(), Arc<str>> {
    let prefix = format!("{PREFIX}type_");
    let types = values
        .range(prefix.clone()..)
        .take_while(|(name, _)| name.starts_with(&prefix));
    for (symbol, &value) in types {
        let Some((_, name)) = symbol.rsplit_once("__") else {
            continue;
        };

        let Some(own) = generated.instance_type(name) else {
            continue;
        };

        if value != i64::from(own) {
            return Err(format!(
                "V8 {version}'s {symbol} is {value}, but its Torque output numbers {name} \
                 {own}: the build is configured unlike the release"
            )
            .into());
        }
    }

    Ok(())
}

fn check_complete(version: V8Version, layout: &V8Layout) -> Result<(), Arc<str>> {
    let minor = (version.major, version.minor);
    if let Some(field) = Field::ALL
        .iter()
        .find(|&&field| requires_field(field, minor) && !layout.has(field))
    {
        return Err(format!("V8 {version}'s layout has no {}", field.name()).into());
    }

    if let Some(constant) = Constant::ALL
        .iter()
        .find(|&&constant| requires_constant(constant, minor) && !layout.has_constant(constant))
    {
        let source = if constant.is_torque() { "" } else { PREFIX };
        return Err(format!("V8 {version}'s layout has no {source}{}", constant.name()).into());
    }

    Ok(())
}

/// First V8 release with leaptiering (`JSDispatchTable`), replacing direct
/// `JSFunction::code` pointers with dispatch handles and splitting
/// `SharedFunctionInfo` data into trusted/untrusted slots.
const LEAPTIERING: (u32, u32) = (13, 6);

const _: () = assert!(
    LEAPTIERING.0 < 14 || (LEAPTIERING.0 == 14 && LEAPTIERING.1 < 6),
    "leaptiering must precede 14.6, whose fields and constants assume it"
);

fn requires_field(field: Field, version: (u32, u32)) -> bool {
    match field {
        Field::JSFunctionCode
        | Field::SharedFunctionInfoFunctionData
        | Field::FeedbackVectorMaybeOptimizedCode
        | Field::ErrorStackDataLimitOrStackFrameInfos => version < LEAPTIERING,
        Field::JSFunctionDispatchHandle
        | Field::SharedFunctionInfoTrustedFunctionData
        | Field::SharedFunctionInfoUntrustedFunctionData
        | Field::SharedFunctionInfoWrapperSharedInfo
        | Field::ScopeInfoPositionInfo
        | Field::FeedbackCellDispatchHandle
        | Field::CodeDispatchHandle
        | Field::CodeParameterCount
        | Field::TrustedWeakFixedArrayLength
        | Field::TrustedWeakFixedArrayObjects => version >= LEAPTIERING,
        Field::ErrorStackDataCallSiteInfosOrFormattedStack => version < (14, 6),
        Field::ErrorStackDataRawDataForCallSiteInfosOrFormattedStack
        | Field::JSAsyncFunctionObjectAwaitResolveClosure
        | Field::JSAsyncFunctionObjectAwaitRejectClosure
        | Field::ContextCellTaggedValue
        | Field::ContextCellState
        | Field::ContextCellDoubleValue => version >= (14, 6),
        _ => true,
    }
}

fn requires_constant(constant: Constant, version: (u32, u32)) -> bool {
    use Constant as C;

    let since_13_6 = version >= LEAPTIERING;
    let since_14_6 = version >= (14, 6);
    match constant {
        C::FrameEntry
        | C::FrameConstructEntry
        | C::FrameExit
        | C::FrameBuiltinExit
        | C::FrameInterpreted
        | C::FrameBaseline
        | C::FrameMaglev
        | C::FrameStub
        | C::FrameBuiltin
        | C::FrameInternal
        | C::FrameConstruct => true,
        C::FrameTurbofan | C::DeoptimizationDataSharedFunctionInfoIndex => !since_13_6,
        C::FrameTurbofanJS | C::DeoptimizationDataWrappedSharedFunctionInfoIndex => since_13_6,
        constant if constant.name().starts_with("frametype_") => false,

        C::TrustedWeakFixedArrayType
        | C::ProtectedWeakFixedArrayType
        | C::DeoptimizationDataProtectedLiteralArrayIndex
        | C::JSDispatchTableEntrySize
        | C::JSDispatchHandleShift
        | C::JSDispatchEntryEntrypointOffset
        | C::JSDispatchEntryCodeObjectOffset
        | C::JSDispatchEntryObjectPointerShift
        | C::JSDispatchEntryParameterCountMask
        | C::FeedbackTieringInProgressShift
        | C::FeedbackTieringInProgressMask
        | C::FeedbackOsrTieringInProgressShift
        | C::FeedbackOsrTieringInProgressMask
        | C::SharedFunctionInfoWrapperType
        | C::SfiLiveEditedShift
        | C::SfiLiveEditedMask
        | C::ScopeSomeContextHasExtensionShift
        | C::ScopeSomeContextHasExtensionMask
        | C::ScopeIsHiddenShift
        | C::ScopeIsHiddenMask
        | C::ScopeIsWrappedFunctionShift
        | C::ScopeIsWrappedFunctionMask
        | C::VariableModeAwaitUsing
        | C::FunctionKindModuleWithTopLevelAwait
        | C::EntryFrameNextFastCallFrameFpOffset
        | C::EntryFrameNextFastCallFramePcOffset => since_13_6,
        C::ScopeIsReplModeScopeShift
        | C::ScopeIsReplModeScopeMask
        | C::ScopeHasLocalsBlockListShift
        | C::ScopeHasLocalsBlockListMask
        | C::FeedbackMaybeHasMaglevCodeShift
        | C::FeedbackMaybeHasMaglevCodeMask
        | C::FeedbackMaybeHasTurbofanCodeShift
        | C::FeedbackMaybeHasTurbofanCodeMask
        | C::FunctionKindAsyncModule => !since_13_6,
        C::ScopeHasNewTargetShift
        | C::ScopeHasNewTargetMask
        | C::SymbolIsPrivateShift
        | C::SymbolIsPrivateMask
        | C::SymbolIsPrivateNameShift
        | C::SymbolIsPrivateNameMask
        | C::SymbolIsPrivateBrandShift
        | C::SymbolIsPrivateBrandMask => !since_14_6,
        C::ScopeAllocatesArgumentsShift
        | C::ScopeAllocatesArgumentsMask
        | C::ScopeHasContextCellsShift
        | C::ScopeHasContextCellsMask
        | C::ContextCellType
        | C::ContextCellStateConst
        | C::ContextCellStateSmi
        | C::ContextCellStateInt32
        | C::ContextCellStateFloat64
        | C::ContextCellStateDetached
        | C::SymbolPrivateSymbolKindShift
        | C::SymbolPrivateSymbolKindMask
        | C::PrivateSymbolKindPublic
        | C::PrivateSymbolKindInternal
        | C::PrivateSymbolKindFieldName
        | C::PrivateSymbolKindBrand
        | C::CallSiteInfoIsDeferredBaselineFrameShift
        | C::CallSiteInfoIsDeferredBaselineFrameMask
        | C::CallSiteInfoRawCode
        | C::CallSiteInfoRawReceiver
        | C::CallSiteInfoRawFunction
        | C::CallSiteInfoRawOffset
        | C::CallSiteInfoRawParameters
        | C::CallSiteInfoRawFlags
        | C::CallSiteInfoRawCount
        | C::FunctionKindClassMembersInitializerFunctionPrecededByStatic
        | C::FunctionKindClassStaticInitializerFunctionPrecededByMember => since_14_6,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_build_places_the_current_isolate() {
        let root = std::env::var("MICROSCOPE_NODE").expect("MICROSCOPE_NODE; run in the dev shell");
        for entry in ["26", "24", "22", "nixpkgs-24", "debian-24"] {
            let path = if entry == "debian-24" {
                format!("{root}/debian-24/root/usr/lib/x86_64-linux-gnu/libnode.so.137")
            } else {
                format!("{root}/{entry}/node")
            };
            let data = std::fs::read(&path).expect("the build");
            let object = object::File::parse(data.as_slice()).expect("an ELF file");
            let mut thread_locals =
                microscope_debuginfo::debug_info::elf::load_thread_locals(&object);
            add_thread_locals(&object, &mut thread_locals);
            let place = thread_locals.get(CURRENT_ISOLATE);
            match entry {
                "debian-24" => assert_eq!(
                    place,
                    Some(&Ok(microscope_debuginfo::ThreadLocal::Dynamic(0x170)))
                ),
                _ => assert!(
                    matches!(
                        place,
                        Some(Ok(microscope_debuginfo::ThreadLocal::Offset(_)
                            | microscope_debuginfo::ThreadLocal::Slot(_)))
                    ),
                    "{entry}: {place:?}"
                ),
            }
        }
    }

    #[test]
    fn the_heaps_stack_scan_unwinds_to_its_caller() {
        use object::{Object as _, ObjectSymbol as _};

        use microscope_debuginfo::unwind::{
            FRAME_POINTER, MemoryReader, PROGRAM_COUNTER, RegisterFile, STACK_POINTER,
        };

        struct Words(std::collections::HashMap<u64, u64>);
        impl MemoryReader for Words {
            fn read_u64(&mut self, address: microscope_core::VirtualAddress) -> Option<u64> {
                self.0.get(&address.get()).copied()
            }
        }

        let root = std::env::var("MICROSCOPE_NODE").expect("MICROSCOPE_NODE; run in the dev shell");
        for entry in ["26", "24", "22"] {
            let path = std::path::PathBuf::from(format!("{root}/{entry}/node"));
            let data = std::fs::read(&path).expect("the build");
            let object = object::File::parse(data.as_slice()).expect("an ELF file");
            let scan = object
                .symbols()
                .find(|symbol| symbol.name() == Ok("PushAllRegistersAndIterateStack"))
                .expect("the scan");
            let code = microscope_debuginfo::debug_info::code_bytes(
                &object,
                scan.address(),
                scan.address() + scan.size().max(33),
            )
            .expect("its code");
            let returned = iced_x86::Decoder::with_ip(
                64,
                code,
                scan.address(),
                iced_x86::DecoderOptions::NONE,
            )
            .iter()
            .find(|instruction| instruction.flow_control() == iced_x86::FlowControl::IndirectCall)
            .expect("its call of the visitor")
            .next_ip();

            let search = microscope_debuginfo::debug_info::DebugFileSearch::default()
                .with_extensions(vec![crate::image_extension()]);
            let info = microscope_debuginfo::debug_info::load_module_bytes(
                &path,
                &data,
                microscope_core::ModuleImageId::new(0),
                &search,
            )
            .expect("its debug information");
            let rbp = 0x7fff_0000_0000;
            let registers = RegisterFile::new([(FRAME_POINTER, rbp), (STACK_POINTER, rbp - 48)]);
            let mut memory = Words([(rbp, 0x1111), (rbp + 8, 0x2222)].into());
            let step = info
                .unwind
                .unwind(
                    microscope_core::ImageAddress::new(returned),
                    &registers,
                    &mut memory,
                )
                .unwrap_or_else(|stop| panic!("{entry}: {stop:?}"));
            assert_eq!(step.registers.get(PROGRAM_COUNTER), Some(0x2222), "{entry}");
            assert_eq!(step.registers.get(FRAME_POINTER), Some(0x1111), "{entry}");
            assert_eq!(step.cfa.get(), rbp + 16, "{entry}");
        }
    }

    const V14_6: V8Version = V8Version {
        major: 14,
        minor: 6,
        build: 202,
        patch: 34,
    };

    fn exported() -> BTreeMap<String, i64> {
        let mut values: BTreeMap<String, i64> = Constant::ALL
            .iter()
            .filter(|constant| !constant.is_torque())
            .map(|constant| (format!("{PREFIX}{}", constant.name()), 0))
            .collect();
        let generated = layouts::GENERATED
            .iter()
            .find(|generated| (generated.major, generated.minor) == (14, 6))
            .expect("14.6's layout");
        for &(name, value) in generated.checked {
            values.insert(format!("{PREFIX}{name}"), value);
        }
        values.insert("v8dbg_TaggedSize".to_owned(), 8);
        values.insert("v8dbg_SmiShiftSize".to_owned(), 31);
        values.insert("v8dbg_off_fp_function".to_owned(), -16);
        values.insert(
            "v8dbg_class_Code__instruction_start__Address".to_owned(),
            40,
        );

        values.insert(
            "v8dbg_class_JSFunction__shared__SharedFunctionInfo".to_owned(),
            32,
        );
        values.insert("v8dbg_type_Script__SCRIPT_TYPE".to_owned(), 166);
        values
    }

    fn refused(values: &BTreeMap<String, i64>, sandbox: bool) -> String {
        bind(V14_6, values, sandbox)
            .expect_err("the build is refused")
            .to_string()
    }

    #[test]
    fn a_build_whose_constants_agree_binds() {
        let layout = bind(V14_6, &exported(), false).expect("a layout");
        assert_eq!(layout.field(Field::JSFunctionSharedFunctionInfo), Some(32));
        assert_eq!(layout.field(Field::CodeInstructionStart), Some(40));
        assert_eq!(layout.field(Field::CodeBuiltinId), Some(90));
        assert_eq!(layout.field(Field::JSFunctionCode), None);
        assert_eq!(layout.field(Field::FeedbackVectorMaybeOptimizedCode), None);
        assert_eq!(layout.constant(Constant::JSDispatchHandleShift), Some(8));
        assert_eq!(layout.constant(Constant::OffFpFunction), Some(-16));
        assert_eq!(layout.constant(Constant::ScriptType), Some(166));
        assert_eq!(layout.constant(Constant::FrameTurbofan), Some(0));
        assert!(layout.has_constant(Constant::ScopeHasContextCellsMask));
        assert_eq!(layout.constant(Constant::ScopeHasNewTargetShift), None);
    }

    #[test]
    fn a_version_with_no_layout_is_refused_by_name() {
        for (major, minor) in [(10, 2), (11, 3), (12, 3)] {
            let version = V8Version {
                major,
                minor,
                ..V14_6
            };
            let refused = bind(version, &exported(), false).expect_err("no layout");
            assert_eq!(
                &*refused,
                format!(
                    "V8 {major}.{minor} has no layout in this build of microscope \
                     (supported: Node 22, 24, 26)"
                )
            );
        }

        let mut exports = Exports {
            values: exported(),
            ..Exports::default()
        };
        let unknown = describe(&exports).expect("a V8 runtime");
        assert!(
            unknown
                .layout
                .expect_err("no version")
                .contains("its version is unknown")
        );
        assert_eq!(unknown.flags, DYNAMIC_SYMBOLS);

        exports.values.remove(FRAME_FUNCTION_OFFSET);
        assert_eq!(describe(&exports), None, "not V8's");
    }

    #[test]
    fn builds_unlike_the_layouts_are_refused_with_the_reason() {
        let mut compressed = exported();
        compressed.insert("v8dbg_TaggedSize".to_owned(), 4);
        assert!(refused(&compressed, false).contains("pointer compression"));

        let mut small = exported();
        small.insert("v8dbg_SmiShiftSize".to_owned(), 0);
        assert!(refused(&small, false).contains("31-bit Smis"));

        assert!(refused(&exported(), true).contains("sandbox"));

        let mut silent = exported();
        silent.remove("v8dbg_TaggedSize");
        assert!(refused(&silent, false).contains("exports no v8dbg_TaggedSize"));
    }

    #[test]
    fn the_sandbox_is_told_by_the_api_only_it_declares() {
        assert!(is_sandbox_api("_ZN2v82V821GetSandboxSizeInBytesEv"));
        assert!(is_sandbox_api("_ZN2v82V826IsSandboxConfiguredSecurelyEv"));
        assert!(is_sandbox_api(
            "_ZN2v88internal7Sandbox10InitializeEPNS_19VirtualAddressSpaceE"
        ));
        assert!(!is_sandbox_api("_ZN2v82V810GetVersionEv"));
        assert!(!is_sandbox_api(
            "_ZNK2v88internal10JSFunction4codeENS0_17IsolateForSandboxE"
        ));
        assert!(!is_sandbox_api(
            "_ZN2v88internal22SandboxHardwareSupport25NotifyReadOnlyPageCreatedEmm"
        ));
    }

    #[test]
    fn a_field_or_type_unlike_the_layouts_names_the_first_that_differs() {
        let mut moved = exported();
        moved.insert(
            "v8dbg_class_JSFunction__shared__SharedFunctionInfo".to_owned(),
            40,
        );
        let refused_moved = refused(&moved, false);
        assert!(
            refused_moved.contains("v8dbg_class_JSFunction__shared__SharedFunctionInfo is 40")
                && refused_moved.contains("JSFunction::SharedFunctionInfo at 32"),
            "{refused_moved}"
        );

        let mut extra = exported();
        extra.insert("v8dbg_class_JSFunction__code__Tagged_Code_".to_owned(), 24);
        assert!(refused(&extra, false).contains("has no JSFunction::Code"));

        let mut renumbered = exported();
        renumbered.insert("v8dbg_type_Script__SCRIPT_TYPE".to_owned(), 167);
        let refused_type = refused(&renumbered, false);
        assert!(
            refused_type.contains("v8dbg_type_Script__SCRIPT_TYPE is 167")
                && refused_type.contains("configured unlike the release"),
            "{refused_type}"
        );

        let mut code = exported();
        code.insert(
            "v8dbg_class_Code__instruction_start__Address".to_owned(),
            48,
        );
        assert!(
            refused(&code, false).contains("puts Code::InstructionStart at 40"),
            "a code field the headers place elsewhere"
        );

        let mut kind = exported();
        kind.insert("v8dbg_CodeKindBaseline".to_owned(), 10);
        let refused_kind = refused(&kind, false);
        assert!(
            refused_kind.contains("v8dbg_CodeKindBaseline is 10, but its headers make it 11"),
            "{refused_kind}"
        );

        let mut descriptors = exported();
        descriptors.insert("v8dbg_prop_desc_size".to_owned(), 2);
        assert!(refused(&descriptors, false).contains("v8dbg_prop_desc_size is 2"));

        let mut string = exported();
        string.insert(
            "v8dbg_type_SeqOneByteString__SEQ_ONE_BYTE_STRING_TYPE".to_owned(),
            1,
        );
        assert!(bind(V14_6, &string, false).is_ok());
    }

    #[test]
    fn a_build_missing_a_constant_or_field_it_needs_is_refused() {
        let mut values = exported();
        values.remove("v8dbg_frametype_InterpretedFrame");
        assert!(refused(&values, false).contains("layout has no v8dbg_frametype_InterpretedFrame"));

        let mut values = exported();
        values.remove("v8dbg_CodeKindFieldMask");
        assert!(refused(&values, false).contains("layout has no v8dbg_CodeKindFieldMask"));

        let mut values = exported();
        values.remove("v8dbg_frametype_WasmJspiFrame");
        assert!(bind(V14_6, &values, false).is_ok());
    }
}
