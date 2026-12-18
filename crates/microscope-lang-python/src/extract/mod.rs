//! Discovers CPython runtime metadata and struct layouts from ELF binaries.
//!
//! CPython 3.13+ embeds a `_Py_DebugOffsets` table in `.PyRuntime` prefixed with
//! `"xdebugpy"`. Because that table omits internal fields needed for inspection,
//! we cross-check it against pre-generated header layouts and merge the two;
//! CPython 3.12 relies solely on exact-version generated layouts.

mod schemas;

#[rustfmt::skip]
#[path = "layouts.gen.rs"]
mod layouts;

#[cfg(test)]
mod conformance;

use std::sync::Arc;

use object::{Object, ObjectSection, ObjectSymbol};

use crate::layout::{
    Constant, FREE_THREADED, Field, GENERATED_TABLE, MAX_STRUCTURE, PyVersion, PythonLayout,
    PythonRuntime, TARGET_TABLE,
};
use microscope_core::{AddressRange, CodeRole, FunctionInfo, ImageAddress, SymbolInfo};

pub(super) const RUNTIME_SECTION: &str = ".PyRuntime";
pub(super) const MACHO_RUNTIME_SECTION: &str = "PyRuntime";

const COOKIE: &[u8; 8] = b"xdebugpy";

const TABLE_START: usize = 24;

const _: () = assert!(
    TABLE_START == COOKIE.len() + 2 * 8,
    "the table's offsets begin past the cookie, the version word, and the flag word"
);

#[expect(
    clippy::indexing_slicing,
    reason = "a const block fails the build on an index out of bounds"
)]
const _: () = {
    let mut at = 0;
    while at < layouts::GENERATED.len() {
        let generated = &layouts::GENERATED[at];
        let version = PyVersion(generated.version);
        assert!(version.major() == 3, "a generated layout is of CPython 3");
        assert!(
            12 <= version.minor() && version.minor() <= 15,
            "a generated layout is of a minor version microscope reads"
        );
        assert!(
            !generated.free_threaded || version.minor() >= 13,
            "a generated free-threaded layout is of 3.13 or later"
        );

        let fields = generated.fields;
        let mut field = 0;
        while field < fields.len() {
            assert!(
                fields[field].1 != u32::MAX,
                "a generated offset is not the one a layout keeps for an absent field"
            );
            let mut before = 0;
            while before < field {
                assert!(
                    fields[before].0 as usize != fields[field].0 as usize,
                    "a generated layout places each field once"
                );
                before += 1;
            }
            field += 1;
        }

        let constants = generated.constants;
        let mut constant = 0;
        while constant < constants.len() {
            let mut before = 0;
            while before < constant {
                assert!(
                    constants[before].0 as usize != constants[constant].0 as usize,
                    "a generated layout gives each constant once"
                );
                before += 1;
            }
            constant += 1;
        }

        at += 1;
    }
};

pub(super) struct Generated {
    pub name: &'static str,

    pub version: u32,
    pub free_threaded: bool,
    pub fields: &'static [(Field, u32)],
    pub constants: &'static [(Constant, u8)],
}

impl Generated {
    fn layout(&self) -> PythonLayout {
        let mut layout = PythonLayout::default();
        for &(field, offset) in self.fields {
            layout.set_field(field, u64::from(offset));
        }

        for &(constant, value) in self.constants {
            layout.set_constant(constant, value);
        }

        layout
    }
}

pub fn generated(name: &str) -> Option<PythonLayout> {
    layouts::GENERATED
        .iter()
        .find(|generated| generated.name == name)
        .map(Generated::layout)
}

const REQUIRED: [Field; 34] = [
    Field::RuntimeInterpretersHead,
    Field::InterpreterNext,
    Field::InterpreterThreadsHead,
    Field::ThreadSize,
    Field::ThreadNext,
    Field::ThreadCurrentFrame,
    Field::ThreadNativeId,
    Field::FrameSize,
    Field::FramePrevious,
    Field::FrameExecutable,
    Field::FrameInstruction,
    Field::FrameLocalsplus,
    Field::FrameOwner,
    Field::CodeSize,
    Field::CodeFilename,
    Field::CodeQualname,
    Field::CodeLinetable,
    Field::CodeFirstlineno,
    Field::CodeCodeAdaptive,
    Field::CodeLocalsplusnames,
    Field::CodeLocalspluskinds,
    Field::CodeArgcount,
    Field::CodeKwonlyargcount,
    Field::CodeFlags,
    Field::ObjectType,
    Field::VarObjectSize,
    Field::TupleItems,
    Field::TupleSize,
    Field::BytesSize,
    Field::BytesData,
    Field::UnicodeState,
    Field::UnicodeLength,
    Field::UnicodeAsciiSize,
    Field::UnicodeCompactSize,
];

pub fn carries_runtime<'data, R: object::ReadRef<'data>>(object: &object::File<'data, R>) -> bool {
    runtime_section(object).is_some()
}

fn runtime_section<'data, 'file, R: object::ReadRef<'data>>(
    object: &'file object::File<'data, R>,
) -> Option<object::Section<'data, 'file, R>> {
    object
        .section_by_name(RUNTIME_SECTION)
        .or_else(|| object.section_by_name(MACHO_RUNTIME_SECTION))
        .filter(|section| section.size() > 0)
}

pub fn early_runtime<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> Option<(PythonRuntime, Option<ImageAddress>)> {
    let runtime = runtime(object)?;
    let code_type = object
        .dynamic_symbols()
        .chain(object.symbols())
        .find(|symbol| {
            symbol.is_definition() && matches!(symbol.name(), Ok("PyCode_Type" | "_PyCode_Type"))
        })
        .map(|symbol| ImageAddress::new(symbol.address()));
    Some((runtime, code_type))
}

pub fn runtime<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> Option<PythonRuntime> {
    let section = runtime_section(object)?;
    let runtime = AddressRange {
        start: ImageAddress::new(section.address()),
        end: ImageAddress::new(section.address().saturating_add(section.size())),
    };
    let bytes = section.data().ok().filter(|bytes| !bytes.is_empty());
    let is_macho = matches!(object, object::File::MachO64(_));
    let (version, flags, layout) = describe(bytes, py_version(object), is_macho);
    debug_assert_eq!(
        flags & !(FREE_THREADED | TARGET_TABLE | GENERATED_TABLE),
        0,
        "the runtime of CPython {version} sets only defined flags, not {flags:#x}"
    );
    debug_assert!(
        runtime.start <= runtime.end,
        "the .PyRuntime section ends at image address {:#x}, before its start {:#x}",
        runtime.end,
        runtime.start
    );
    debug_assert!(
        layout.is_err() || flags & GENERATED_TABLE != 0,
        "a layout of CPython {version} is at least partly generated, but its flags are {flags:#x}"
    );
    debug_assert!(
        layout.is_err() || version.minor() < 13 || flags & TARGET_TABLE != 0,
        "a layout of CPython {version} comes from its offsets table, but its flags are {flags:#x}"
    );
    Some(PythonRuntime {
        version,
        flags,
        runtime,
        layout: layout.and_then(|layout| validated(version, flags & FREE_THREADED != 0, layout)),
    })
}

fn describe(
    bytes: Option<&[u8]>,
    symbol: Option<u32>,
    is_macho: bool,
) -> (PyVersion, u16, Result<PythonLayout, Arc<str>>) {
    let Some(table) = bytes.filter(|bytes| bytes.starts_with(COOKIE)) else {
        let Some(version) = symbol.map(PyVersion) else {
            return (
                PyVersion(0),
                0,
                Err(
                    "it has no offsets table and names no Py_Version, so its version is unknown"
                        .into(),
                ),
            );
        };

        let layout = if version.minor() >= 13 {
            Err(format!("CPython {version} has no offsets table in its .PyRuntime section").into())
        } else if version.major() == 3 && version.minor() == 12 && version.is_final() {
            generated_minor(version, false, is_macho)
        } else {
            generated_exactly(version, false, is_macho)
        };
        return (version, GENERATED_TABLE, layout);
    };

    let word = |at: usize| {
        table
            .get(at..at + 8)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u64::from_le_bytes)
    };
    let (Some(version), Some(free_threaded)) = (word(8), word(16)) else {
        return (
            PyVersion(0),
            TARGET_TABLE,
            Err("its offsets table is cut short".into()),
        );
    };

    let Ok(version) = u32::try_from(version).map(PyVersion) else {
        return (
            PyVersion(0),
            TARGET_TABLE,
            Err(format!("its offsets table names version {version:#x}, which is none").into()),
        );
    };

    let free_threaded = match free_threaded {
        0 => false,
        1 => true,
        _ => {
            return (
                version,
                TARGET_TABLE,
                Err(
                    format!("its offsets table's free_threaded is {free_threaded}, not 0 or 1")
                        .into(),
                ),
            );
        }
    };
    let flags = TARGET_TABLE | GENERATED_TABLE | if free_threaded { FREE_THREADED } else { 0 };
    if let Some(symbol) = symbol.filter(|symbol| *symbol != version.0) {
        let named = PyVersion(symbol);
        return (
            version,
            flags,
            Err(format!("its Py_Version, {named}, is not its offsets table's, {version}").into()),
        );
    }

    (
        version,
        flags,
        from_table(version, free_threaded, table, is_macho),
    )
}

fn matches_platform(name: &str, is_macho: bool) -> bool {
    name.starts_with("macos-") == is_macho
}

/// Distro and standalone builds can differ in compile-time options that shift
/// fields not present in `_Py_DebugOffsets`, so we reject the binary if no
/// generated build agrees with the table or if agreeing builds disagree on the
/// remaining fields.
fn from_table(
    version: PyVersion,
    free_threaded: bool,
    table: &[u8],
    is_macho: bool,
) -> Result<PythonLayout, Arc<str>> {
    let build = if free_threaded { "free-threaded " } else { "" };
    let schema = match (version.major(), version.minor()) {
        (3, 13) => schemas::V3_13,
        (3, 14) => schemas::V3_14,
        (3, 15) => schemas::V3_15,
        _ => return Err(unsupported(version)),
    };

    let end = TABLE_START + 8 * schema.len();
    let offsets = table
        .get(TABLE_START..end)
        .ok_or_else(|| -> Arc<str> { "its offsets table is cut short".into() })?;
    debug_assert!(
        offsets.as_chunks::<8>().0.len() == schema.len(),
        "CPython 3.{}'s table has a word for each of its schema's {} names",
        version.minor(),
        schema.len()
    );
    let mut named = Vec::new();
    for (name, bytes) in schema.iter().zip(offsets.as_chunks::<8>().0) {
        let Some(field) = Field::named(name) else {
            continue;
        };

        // Standard builds still reserve slots for these free-threaded fields (typically 0).
        if !free_threaded
            && matches!(
                field,
                Field::FrameTlbcIndex | Field::CodeTlbc | Field::GilEnabled
            )
        {
            continue;
        }

        let offset = u64::from_le_bytes(*bytes);
        if offset >= u64::from(u32::MAX) {
            return Err(format!("its table puts {name} at {offset}, past any structure").into());
        }

        debug_assert!(
            named.iter().all(|&(other, _)| other != field),
            "CPython 3.{}'s schema names {} once",
            version.minor(),
            field.name()
        );
        named.push((field, offset));
    }

    let candidates = if version.is_final() {
        let candidates = layouts::GENERATED
            .iter()
            .filter(|generated| {
                PyVersion(generated.version).minor() == version.minor()
                    && generated.free_threaded == free_threaded
                    && matches_platform(generated.name, is_macho)
            })
            .map(|generated| (generated.name, generated.layout()))
            .collect::<Vec<_>>();
        if candidates.is_empty() {
            return Err(format!(
                "microscope has no layout of {build}CPython 3.{}",
                version.minor()
            )
            .into());
        }
        candidates
    } else {
        vec![("", generated_exactly(version, free_threaded, is_macho)?)]
    };

    let builds = candidates
        .iter()
        .map(|(name, _)| *name)
        .collect::<Vec<_>>()
        .join(", ");
    let mut agreeing = candidates.into_iter().filter(|(_, layout)| {
        named
            .iter()
            .all(|&(field, offset)| layout.field(field).is_none_or(|own| own == offset))
    });
    let Some((_, mut layout)) = agreeing.next() else {
        return Err(format!(
            "its offsets table disagrees with the layout of each build of {build}CPython 3.{} \
             microscope has checked ({builds})",
            version.minor()
        )
        .into());
    };
    if agreeing.any(|(_, other)| other != layout) {
        return Err(format!(
            "builds of {build}CPython 3.{} that agree with its offsets table lay out what \
             the table leaves out differently ({builds})",
            version.minor()
        )
        .into());
    }

    for (field, offset) in named {
        layout.set_field(field, offset);
    }

    Ok(layout)
}

/// Matches a final CPython 3.12 release (which predates `_Py_DebugOffsets`)
/// against the checked 3.12 generated layout, preferring an exact patch match.
fn generated_minor(
    version: PyVersion,
    free_threaded: bool,
    is_macho: bool,
) -> Result<PythonLayout, Arc<str>> {
    if let Ok(exact) = generated_exactly(version, free_threaded, is_macho) {
        return Ok(exact);
    }

    let mut matching = layouts::GENERATED.iter().filter(|generated| {
        PyVersion(generated.version).minor() == version.minor()
            && generated.free_threaded == free_threaded
            && matches_platform(generated.name, is_macho)
    });
    let Some(first) = matching.next() else {
        return generated_exactly(version, free_threaded, is_macho);
    };
    let layout = first.layout();
    if matching.any(|other| other.layout() != layout) {
        return generated_exactly(version, free_threaded, is_macho);
    }
    Ok(layout)
}

fn generated_exactly(
    version: PyVersion,
    free_threaded: bool,
    is_macho: bool,
) -> Result<PythonLayout, Arc<str>> {
    layouts::GENERATED
        .iter()
        .find(|generated| {
            generated.version == version.0
                && generated.free_threaded == free_threaded
                && matches_platform(generated.name, is_macho)
        })
        .map(Generated::layout)
        .ok_or_else(|| {
            if version.major() == 3 && (12..=15).contains(&version.minor()) {
                let known = layouts::GENERATED
                    .iter()
                    .filter(|generated| {
                        PyVersion(generated.version).minor() == version.minor()
                            && generated.free_threaded == free_threaded
                            && matches_platform(generated.name, is_macho)
                    })
                    .map(|generated| {
                        format!("{} ({})", PyVersion(generated.version), generated.name)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                format!(
                    "CPython {version} is not a release microscope has checked the layout of; \
                     it has checked {known}"
                )
                .into()
            } else {
                unsupported(version)
            }
        })
}

fn unsupported(version: PyVersion) -> Arc<str> {
    format!("CPython {version} is not supported: microscope reads 3.12 through 3.15").into()
}

const THREAD_LOCAL_BYTECODE: [Field; 4] = [
    Field::FrameTlbcIndex,
    Field::CodeTlbc,
    Field::CodeArraySize,
    Field::CodeArrayEntries,
];

const READ_WHOLE: [Field; 6] = [
    Field::ThreadSize,
    Field::FrameSize,
    Field::CodeSize,
    Field::UnicodeCompactSize,
    Field::DictEntrySize,
    Field::DictUnicodeEntrySize,
];

fn validated(
    version: PyVersion,
    free_threaded: bool,
    layout: PythonLayout,
) -> Result<PythonLayout, Arc<str>> {
    debug_assert_eq!(
        version.major(),
        3,
        "only a layout of CPython 3 is validated, not CPython {version}'s"
    );
    debug_assert!(
        (12..=15).contains(&version.minor()),
        "only a layout of a minor version microscope reads is validated, not CPython {version}'s"
    );
    debug_assert!(
        !free_threaded || version.minor() >= 13,
        "only a layout of 3.13 or later is free-threaded, not CPython {version}'s"
    );
    let thread_local = if free_threaded && version.minor() >= 14 {
        &THREAD_LOCAL_BYTECODE[..]
    } else {
        &[]
    };

    if let Some(missing) = REQUIRED
        .iter()
        .chain(thread_local)
        .find(|field| !layout.has(**field))
    {
        return Err(format!("CPython {version}'s layout has no {}", missing.name()).into());
    }

    if let Some((field, size)) = READ_WHOLE
        .iter()
        .filter_map(|&field| Some((field, layout.field(field)?)))
        .find(|(_, size)| *size > MAX_STRUCTURE)
    {
        return Err(format!(
            "CPython {version}'s layout makes {} {size} bytes",
            field.name()
        )
        .into());
    }

    for &field in Field::ALL {
        let Some(offset) = layout.field(field) else {
            continue;
        };

        let Some(size) = structure_size(field).and_then(|size| layout.field(size)) else {
            continue;
        };

        if offset >= size {
            return Err(format!(
                "CPython {version}'s layout puts {} at {offset}, past its structure's {size} bytes",
                field.name()
            )
            .into());
        }
    }

    let owners = [
        Constant::OwnerThread,
        Constant::OwnerGenerator,
        Constant::OwnerFrameObject,
        Constant::OwnerEntry,
    ]
    .map(|owner| layout.constant(owner));
    if owners
        .iter()
        .enumerate()
        .any(|(at, owner)| owners.iter().take(at).any(|before| before == owner))
    {
        return Err(format!("CPython {version}'s frame owners {owners:?} repeat").into());
    }

    Ok(layout)
}

const fn structure_size(field: Field) -> Option<Field> {
    use Field::{
        CodeArgcount, CodeFilename, CodeFirstlineno, CodeFlags, CodeKwonlyargcount, CodeLinetable,
        CodeLocalspluskinds, CodeLocalsplusnames, CodeName, CodeNlocalsplus, CodeQualname,
        CodeSize, CodeTlbc, FrameBuiltins, FrameExecutable, FrameFunction, FrameGlobals,
        FrameInstruction, FrameOwner, FramePrevious, FrameSize, FrameTlbcIndex, ThreadBaseFrame,
        ThreadCurrentFrame, ThreadGilRequested, ThreadHoldsGil, ThreadId, ThreadInterp,
        ThreadNativeId, ThreadNext, ThreadPrev, ThreadSize,
    };

    match field {
        ThreadPrev | ThreadNext | ThreadInterp | ThreadCurrentFrame | ThreadBaseFrame
        | ThreadId | ThreadNativeId | ThreadHoldsGil | ThreadGilRequested => Some(ThreadSize),
        FramePrevious | FrameExecutable | FrameInstruction | FrameOwner | FrameTlbcIndex
        | FrameGlobals | FrameBuiltins | FrameFunction => Some(FrameSize),

        CodeFilename | CodeName | CodeQualname | CodeLinetable | CodeFirstlineno | CodeArgcount
        | CodeKwonlyargcount | CodeLocalsplusnames | CodeLocalspluskinds | CodeTlbc | CodeFlags
        | CodeNlocalsplus => Some(CodeSize),

        _ => None,
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "a const block fails the build on an index out of bounds"
)]
const _: () = {
    let mut at = 0;
    while at < Field::ALL.len() {
        if let Some(size) = structure_size(Field::ALL[at]) {
            assert!(
                structure_size(size).is_none(),
                "a structure's size is in no structure"
            );

            let mut found = false;
            let mut whole = 0;
            while whole < READ_WHOLE.len() {
                found |= READ_WHOLE[whole] as usize == size as usize;
                whole += 1;
            }
            assert!(
                found,
                "a structure whose fields are checked against its size is read whole, so its size is bounded"
            );
        }
        at += 1;
    }
};

fn py_version<'data, R: object::ReadRef<'data>>(object: &object::File<'data, R>) -> Option<u32> {
    let symbol = object
        .dynamic_symbols()
        .chain(object.symbols())
        .find(|symbol| {
            matches!(symbol.name(), Ok("Py_Version" | "_Py_Version")) && symbol.is_definition()
        })?;
    let address = symbol.address();
    let section = object.section_by_index(symbol.section_index()?).ok()?;
    let bytes = section.data_range(address, 4).ok()??;
    Some(u32::from_le_bytes(bytes.try_into().ok()?))
}

pub fn is_asyncio<'data, R: object::ReadRef<'data>>(object: &object::File<'data, R>) -> bool {
    if !microscope_debuginfo::debug_info::elf::strtab_might_contain(object, b"PyInit__asyncio") {
        return false;
    }
    object
        .symbols()
        .chain(object.dynamic_symbols())
        .any(|symbol| {
            matches!(symbol.name(), Ok("PyInit__asyncio" | "_PyInit__asyncio"))
                && symbol.is_definition()
        })
}

pub fn assign_roles(
    functions: &mut [FunctionInfo],
    symbols: &mut [SymbolInfo],
    role: fn(&str) -> Option<CodeRole>,
) {
    for function in functions {
        if function.role == CodeRole::Ordinary
            && let Some(role) = role(&function.name)
        {
            function.role = role;
        }
    }

    for symbol in symbols {
        if symbol.role == CodeRole::Ordinary
            && let Some(role) = role(&symbol.name)
        {
            symbol.role = role;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(
        version: u32,
        free_threaded: bool,
        schema: &[&str],
        fields: usize,
        layout: &PythonLayout,
    ) -> Vec<u8> {
        let mut bytes = COOKIE.to_vec();
        bytes.extend(u64::from(version).to_le_bytes());
        bytes.extend(u64::from(free_threaded).to_le_bytes());
        for (position, name) in schema.iter().enumerate().take(fields) {
            let offset = Field::named(name)
                .and_then(|field| layout.field(field))
                .unwrap_or(position as u64 + 8);
            bytes.extend(offset.to_le_bytes());
        }

        bytes
    }

    fn table_of(name: &str, schema: &[&str]) -> (u32, Vec<u8>) {
        let generated = layouts::GENERATED
            .iter()
            .find(|generated| generated.name == name)
            .unwrap_or_else(|| panic!("{name} is in the matrix"));
        let bytes = table(
            generated.version,
            generated.free_threaded,
            schema,
            schema.len(),
            &generated.layout(),
        );

        (generated.version, bytes)
    }

    #[test]
    fn a_table_is_completed_by_the_build_it_agrees_with() {
        let static_types = |name| {
            let (version, bytes) = table_of(name, schemas::V3_14);
            let layout = describe(Some(&bytes), Some(version), false)
                .2
                .expect("a layout");
            layout.field(Field::InterpreterStaticTypes)
        };
        let older = generated("3.14").expect("3.14 is in the matrix");
        let newer = generated("standalone-3.14").expect("standalone-3.14 is in the matrix");
        assert_eq!(
            static_types("3.14"),
            older.field(Field::InterpreterStaticTypes)
        );
        assert_eq!(
            static_types("standalone-3.14"),
            newer.field(Field::InterpreterStaticTypes)
        );

        let thread_size = |name| {
            let (version, bytes) = table_of(name, schemas::V3_13);
            let layout = describe(Some(&bytes), Some(version), false)
                .2
                .expect("a layout");
            layout.field(Field::ThreadSize)
        };
        let py313 = generated("3.13").expect("3.13 is in the matrix");
        let debian313 = generated("debian-3.13").expect("debian-3.13 is in the matrix");
        assert_ne!(
            py313.field(Field::ThreadSize),
            debian313.field(Field::ThreadSize)
        );
        assert_eq!(thread_size("3.13"), py313.field(Field::ThreadSize));
        assert_eq!(
            thread_size("debian-3.13"),
            debian313.field(Field::ThreadSize)
        );

        let (version, mut bytes) = table_of("3.14", schemas::V3_14);
        let at = TABLE_START
            + 8 * schemas::V3_14
                .iter()
                .position(|name| *name == "interpreter_state.gil_runtime_state")
                .expect("3.14's table places the GIL");
        bytes[at..at + 8].copy_from_slice(&1u64.to_le_bytes());

        let refused = describe(Some(&bytes), Some(version), false)
            .2
            .expect_err("no build agrees");
        assert!(
            refused.contains("disagrees with the layout of each build"),
            "{refused}"
        );
    }

    #[test]
    fn a_table_that_names_no_offset_or_flag_is_refused() {
        let (version, mut bytes) = table_of("3.14", schemas::V3_14);
        let at = TABLE_START
            + 8 * schemas::V3_14
                .iter()
                .position(|name| *name == "code_object.qualname")
                .expect("3.14's table places co_qualname");
        bytes[at..at + 8].copy_from_slice(&u64::from(u32::MAX).to_le_bytes());

        let refused = describe(Some(&bytes), Some(version), false)
            .2
            .expect_err("no structure is that long");
        assert!(refused.contains("past any structure"), "{refused}");

        let (version, mut bytes) = table_of("3.14", schemas::V3_14);
        bytes[16..24].copy_from_slice(&2u64.to_le_bytes());
        let refused = describe(Some(&bytes), Some(version), false)
            .2
            .expect_err("2 is no flag");
        assert!(refused.contains("free_threaded"), "{refused}");
    }

    #[test]
    fn versions_microscope_has_not_checked_are_refused_by_name() {
        let refused = |bytes: Option<&[u8]>, symbol| match describe(bytes, symbol, false).2 {
            Err(reason) => reason.to_string(),
            Ok(_) => panic!("{symbol:x?} was read"),
        };

        assert!(refused(None, Some(0x030c_00b3)).contains("CPython 3.12.0b3 is not a release"));
        assert!(refused(None, Some(0x030b_04f0)).contains("3.11.4 is not supported"));
        assert!(refused(None, Some(0x020c_0df0)).contains("2.12.13 is not supported"));
        assert!(refused(None, Some(0x030d_02f0)).contains("has no offsets table"));
        assert!(refused(None, None).contains("version is unknown"));
        let none = PythonLayout::default();
        let next = table(
            0x0310_00f0,
            false,
            schemas::V3_15,
            schemas::V3_15.len(),
            &none,
        );
        assert!(refused(Some(&next), Some(0x0310_00f0)).contains("3.16.0 is not supported"));
        let (_, mut four) = table_of("3.14", schemas::V3_14);
        four[8..16].copy_from_slice(&0x040e_04f0u64.to_le_bytes());
        assert!(refused(Some(&four), Some(0x040e_04f0)).contains("4.14.4 is not supported"));
        let beta = table(
            0x030f_00b3,
            false,
            schemas::V3_15,
            schemas::V3_15.len(),
            &none,
        );
        assert!(refused(Some(&beta), Some(0x030f_00b3)).contains("3.15.0b3 is not a release"));
        let cut = table(0x030d_0df0, false, schemas::V3_13, 3, &none);
        assert!(refused(Some(&cut), None).contains("cut short"));
        let other = table(
            0x030d_0df0,
            false,
            schemas::V3_13,
            schemas::V3_13.len(),
            &none,
        );
        assert!(refused(Some(&other), Some(0x030d_0cf0)).contains("is not its offsets table's"));
    }

    #[test]
    fn a_checked_312_release_is_read_by_its_generated_layout() {
        let checked = layouts::GENERATED
            .iter()
            .find(|generated| generated.name == "3.12")
            .expect("3.12 is in the matrix");
        for (raw, expected) in [
            (0x030c_0df0, "3.12.13".to_string()),
            (0x030c_0ef0, "3.12.14".to_string()),
            (checked.version, PyVersion(checked.version).to_string()),
        ] {
            let (version, flags, layout) = describe(Some(&[1, 0, 0, 0]), Some(raw), false);
            assert_eq!(version.to_string(), expected);
            assert_eq!(flags, GENERATED_TABLE);
            let layout = validated(version, false, layout.expect("a layout")).expect("valid");
            assert!(layout.has(Field::CframeCurrentFrame));
        }
    }

    #[test]
    fn each_interpreter_in_the_matrix_agrees_with_its_headers() {
        let root = std::env::var_os("MICROSCOPE_CPYTHON")
            .expect("MICROSCOPE_CPYTHON names the interpreters; run tests in the dev shell");
        for generated in layouts::GENERATED
            .iter()
            .filter(|generated| matches_platform(generated.name, false))
        {
            let module =
                conformance::runtime_module(&std::path::Path::new(&root).join(generated.name));
            let bytes = std::fs::read(module).expect("read the module");
            let object = object::File::parse(&*bytes).expect("parse the module");
            let runtime = runtime(&object).expect("a Python runtime");
            assert_eq!(
                (runtime.version.0, runtime.flags & FREE_THREADED != 0),
                (generated.version, generated.free_threaded),
                "{}",
                generated.name
            );

            let layout = runtime
                .layout
                .unwrap_or_else(|problem| panic!("{}: {problem}", generated.name));
            let headers = generated.layout();

            for &field in Field::ALL {
                assert_eq!(
                    layout.field(field),
                    headers.field(field),
                    "{}: {}",
                    generated.name,
                    field.name()
                );
            }

            assert_eq!(
                runtime.flags & TARGET_TABLE != 0,
                runtime.version.minor() >= 13,
                "{}",
                generated.name
            );
        }
    }

    #[test]
    fn a_layout_whose_structure_is_too_large_to_read_is_refused() {
        let generated = &layouts::GENERATED[0];
        for size in READ_WHOLE {
            let mut layout = generated.layout();
            layout.set_field(size, MAX_STRUCTURE + 1);

            let refused = validated(
                PyVersion(generated.version),
                generated.free_threaded,
                layout,
            )
            .expect_err(size.name());
            assert!(
                refused.contains(&format!("makes {} ", size.name())),
                "{refused}"
            );
        }
    }
}
