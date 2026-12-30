use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::headers::Headers;
mod matrix;

pub(in crate::extract) use matrix::matrix;

use super::{requires_constant, requires_field};
use crate::layout::{Constant, Field};

const GENERATED_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/extract/layouts.gen.rs");

const RENAMED: [(Field, &str); 4] = [
    (Field::ByteArrayValues, "ByteArray::Bytes"),
    (Field::TrustedByteArrayValues, "TrustedByteArray::Bytes"),
    (Field::ScriptInfos, "Script::SharedFunctionInfos"),
    (Field::FixedDoubleArrayValues, "FixedDoubleArray::Floats"),
];

const BIT_FIELDS: [(&str, &str); 15] = [
    ("SharedFunctionInfo", "SHARED_FUNCTION_INFO_FLAGS"),
    ("ScopeInfo", "SCOPE_FLAGS"),
    ("Script", "SCRIPT_FLAGS"),
    ("FeedbackVector", "FEEDBACK_VECTOR_FLAGS"),
    ("FeedbackVector", "OSR_STATE"),
    ("Map", "MAP_BIT_FIELDS1"),
    ("Map", "MAP_BIT_FIELDS2"),
    ("Map", "MAP_BIT_FIELDS3"),
    ("Symbol", "SYMBOL_FLAGS"),
    ("JSPromise", "JS_PROMISE_FLAGS"),
    ("JSArrayBuffer", "JS_ARRAY_BUFFER_FLAGS"),
    ("JSArrayBufferView", "JS_ARRAY_BUFFER_VIEW_FLAGS"),
    ("JSRegExp", "JS_REG_EXP_FLAGS"),
    ("CallSiteInfo", "CALL_SITE_INFO_FLAGS"),
    ("ScopeInfo", "VARIABLE_PROPERTIES"),
];

const V8_NOTICE: &str = "\
Copyright 2014, the V8 project authors. All rights reserved.
Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

    * Redistributions of source code must retain the above copyright
      notice, this list of conditions and the following disclaimer.
    * Redistributions in binary form must reproduce the above
      copyright notice, this list of conditions and the following
      disclaimer in the documentation and/or other materials provided
      with the distribution.
    * Neither the name of Google Inc. nor the names of its
      contributors may be used to endorse or promote products derived
      from this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
\"AS IS\" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
";

fn torque_versions() -> Vec<((u32, u32), PathBuf)> {
    let root = std::env::var_os("MICROSCOPE_V8_TORQUE")
        .expect("MICROSCOPE_V8_TORQUE names V8's Torque output; run tests in the dev shell");
    let mut versions: Vec<_> = std::fs::read_dir(&root)
        .expect("read MICROSCOPE_V8_TORQUE")
        .map(|entry| {
            let entry = entry.expect("an entry of MICROSCOPE_V8_TORQUE");
            let name = entry.file_name().into_string().expect("a UTF-8 name");
            let (major, minor) = name.split_once('.').expect("a major.minor version");
            let version = (
                major.parse().expect("a major version"),
                minor.parse().expect("a minor version"),
            );
            (version, entry.path().join("torque-generated"))
        })
        .collect();
    versions.sort();
    assert!(
        !versions.is_empty(),
        "MICROSCOPE_V8_TORQUE names no version"
    );
    versions
}

fn read(directory: &Path, file: &str) -> String {
    std::fs::read_to_string(directory.join(file))
        .unwrap_or_else(|error| panic!("read {}: {error}", directory.join(file).display()))
}

fn torque_fields(readers: &str) -> BTreeMap<String, u32> {
    let mut fields = BTreeMap::new();
    let mut lines = readers.lines();
    while let Some(line) = lines.next() {
        let Some(getter) = line
            .strip_prefix("uintptr_t Tq")
            .and_then(|rest| rest.strip_suffix("Address() const {"))
        else {
            continue;
        };

        let (class, field) = getter.split_once("::Get").expect("TqClass::GetField");
        let body = lines.next().unwrap_or_default();
        let offset = body
            .strip_prefix("  return address_ - i::kHeapObjectTag + ")
            .and_then(|rest| rest.strip_suffix(';'))
            .and_then(|offset| offset.parse().ok())
            .unwrap_or_else(|| panic!("{class}::{field}'s reader is {body:?}"));
        let previous = fields.insert(format!("{class}::{field}"), offset);
        assert!(
            previous.is_none_or(|previous| previous == offset),
            "{class}::{field} is read at two offsets"
        );
    }

    assert!(fields.len() > 500, "class-debug-readers.cc reads fields");
    fields
}

fn torque_reads_double(readers: &str, class: &str, field: &str) -> bool {
    let getter = format!("> Tq{class}::Get{field}Value(d::MemoryAccessor accessor) const {{");
    let line = readers
        .lines()
        .find(|line| line.starts_with("Value<") && line.ends_with(&getter))
        .unwrap_or_else(|| panic!("class-debug-readers.cc reads no {class}::{field}"));
    if line.starts_with("Value<double ") || line.starts_with("Value<double>") {
        return true;
    }
    assert!(
        line.starts_with("Value<uintptr_t>"),
        "{class}::{field} is read as {line:?}"
    );
    false
}

fn torque_instance_types(header: &str) -> Vec<(String, u16)> {
    let list = header
        .split_once("#define TORQUE_ASSIGNED_INSTANCE_TYPES(V) \\\n")
        .expect("instance-types.h assigns instance types")
        .1;
    let mut types = Vec::new();
    for line in list.lines().take_while(|line| !line.trim().is_empty()) {
        let entry = line
            .trim()
            .strip_prefix("V(")
            .and_then(|rest| rest.split_once(')'))
            .and_then(|(entry, _)| entry.split_once(", "))
            .unwrap_or_else(|| panic!("an instance type is {line:?}"));
        let value = entry.1.parse().expect("an instance type's number");
        assert!(
            types.iter().all(|(name, _)| name != entry.0),
            "{} is assigned twice",
            entry.0
        );
        types.push((entry.0.to_owned(), value));
    }

    assert!(types.len() > 300, "instance-types.h assigns instance types");
    types
}

fn torque_bit_fields(header: &str) -> BTreeMap<String, (u32, u32)> {
    let mut fields = BTreeMap::new();
    for (class, flags) in BIT_FIELDS {
        let start = format!("#define DEFINE_TORQUE_GENERATED_{flags}() \\\n");
        let list = header
            .split_once(&start)
            .unwrap_or_else(|| panic!("bit-fields.h defines {flags}"))
            .1;
        let mut lines = list.lines().take_while(|line| !line.trim().is_empty());
        let mut own = Vec::new();
        for line in lines.by_ref() {
            if let Some(storage) = line
                .trim()
                .strip_prefix("enum Flag: ")
                .and_then(|rest| rest.strip_suffix(" { \\"))
            {
                check_flag_enum(flags, &own, storage, lines.by_ref());
                break;
            }
            let (name, shift, size) = line
                .trim()
                .strip_prefix("using ")
                .and_then(|rest| rest.split_once(" = base::BitField<"))
                .and_then(|(name, rest)| {
                    let arguments = rest.strip_suffix(">; \\")?;
                    let mut parts = arguments.rsplitn(4, ", ");
                    let _storage = parts.next()?;
                    let size = parts.next()?.parse().ok()?;
                    let shift = parts.next()?.parse().ok()?;
                    Some((name, shift, size))
                })
                .unwrap_or_else(|| panic!("a bit field of {flags} is {line:?}"));
            fields.insert(format!("{class}::{name}"), (shift, size));
            own.push((name, shift, size));
        }
    }

    fields
}

fn check_flag_enum<'a>(
    flags: &str,
    fields: &[(&str, u32, u32)],
    storage: &str,
    lines: impl Iterator<Item = &'a str>,
) {
    let lines: Vec<&str> = lines
        .map(|line| line.trim().trim_end_matches('\\').trim_end())
        .collect();
    let mut expected = vec!["kNone = 0,".to_owned()];
    for &(name, shift, size) in fields {
        assert_eq!(
            size, 1,
            "{flags} has a Flag enum but its {name} is {size} bits"
        );
        let flag = name.strip_suffix("Bit").unwrap_or(name);
        expected.push(format!("k{flag} = {storage}{{1}} << {shift},"));
    }
    expected.extend([
        "};".to_owned(),
        "using Flags = base::Flags<Flag>;".to_owned(),
        format!("static constexpr int kFlagCount = {};", fields.len()),
    ]);
    assert_eq!(lines, expected, "{flags}'s Flag enum");
}

fn torque_constant(
    constant: Constant,
    types: &[(String, u16)],
    bits: &BTreeMap<String, (u32, u32)>,
) -> Option<i64> {
    let name = constant.name();
    if let Some(field) = name.strip_suffix("::kShift") {
        return bits.get(field).map(|&(shift, _)| i64::from(shift));
    }

    if let Some(field) = name.strip_suffix("::kMask") {
        return bits
            .get(field)
            .map(|&(shift, size)| ((1i64 << size) - 1) << shift);
    }

    types
        .iter()
        .find(|(own, _)| own == name)
        .map(|&(_, value)| i64::from(value))
}

fn header_constants(headers: &Headers, leaptiering: bool) -> BTreeMap<String, i64> {
    let mut constants: BTreeMap<String, i64> = headers
        .code_kinds()
        .into_iter()
        .map(|(kind, value)| (format!("CodeKind::{kind}"), value))
        .collect();
    constants.insert(
        "internal::kCodeAlignment".to_owned(),
        headers.constant("src/common/globals.h", "kCodeAlignment"),
    );
    if let Some(&turbofan) = constants.get("CodeKind::TURBOFAN") {
        let previous = constants.insert("CodeKind::TURBOFAN_JS".to_owned(), turbofan);
        assert!(previous.is_none(), "both TURBOFAN and TURBOFAN_JS");
    }

    let deopt = "src/objects/deoptimization-data.h";
    for index in DEOPTIMIZATION_INDICES {
        let name = format!("k{index}Index");
        if let Some(value) = headers.class_constant(deopt, &["DeoptimizationData"], &name) {
            constants.insert(format!("DeoptimizationData::{name}"), value);
        }
    }

    let (size, offsets) = headers.inlining_position();
    constants.insert("sizeof(InliningPosition)".to_owned(), size);
    for (member, offset) in offsets {
        constants.insert(format!("offsetof(InliningPosition, {member})"), offset);
    }

    let positions = "src/codegen/source-position.h";
    for (field, (shift, size)) in headers.bit_fields(positions, "SourcePosition") {
        constants.insert(format!("SourcePosition::{field}::kShift"), shift);
        constants.insert(
            format!("SourcePosition::{field}::kMask"),
            ((1i64 << size) - 1) << shift,
        );
    }
    assert!(
        headers.contains(positions, "return InliningIdField::decode(value_) - 1;"),
        "SourcePosition's inlining id is no longer the field less one"
    );
    let not_inlined = headers.class_constant(positions, &["SourcePosition"], "kNotInlined");
    constants.insert(
        "SourcePosition::kNotInlined".to_owned(),
        not_inlined.expect("kNotInlined"),
    );

    for (class, chain, file, names) in HEADER_CLASS_CONSTANTS {
        for name in names {
            let value = headers
                .class_constant(file, chain, name)
                .unwrap_or_else(|| panic!("{file} gives {class} no {name}"));
            constants.insert(format!("{class}::{name}"), value);
        }
    }

    for (file, name) in [
        ("include/v8-internal.h", "kWeakHeapObjectTag"),
        ("src/common/globals.h", "kWeakHeapObjectMask"),
        ("src/common/globals.h", "kClearedWeakHeapObjectLower32"),
        ("src/objects/instance-type.h", "kUncachedExternalStringMask"),
        ("src/objects/instance-type.h", "kUncachedExternalStringTag"),
    ] {
        constants.insert(format!("internal::{name}"), headers.constant(file, name));
    }

    if leaptiering {
        add_dispatch_constants(headers, &mut constants);
    }
    super::deoptimization::add_constants(headers, &mut constants);
    for (name, value) in headers.isolate_constants() {
        let previous = constants.insert(name.clone(), value);
        assert!(previous.is_none(), "{name} is given twice");
    }
    add_value_constants(headers, &mut constants);
    add_await_constants(headers, &mut constants);
    constants
}

fn add_await_constants(headers: &Headers, constants: &mut BTreeMap<String, i64>) {
    let executing = headers
        .class_constant(
            "src/objects/js-generator.h",
            &["JSGeneratorObject"],
            "kGeneratorExecuting",
        )
        .expect("js-generator.h gives JSGeneratorObject no kGeneratorExecuting");
    constants.insert(
        "JSGeneratorObject::kGeneratorExecuting".to_owned(),
        executing,
    );

    let slots = headers.promise_context_slots(constants["Context::MIN_CONTEXT_SLOTS"]);
    for name in [
        "kPromiseAllResolveElementCapabilitySlot",
        "kPromiseAnyRejectElementCapabilitySlot",
    ] {
        constants.insert(format!("PromiseBuiltins::{name}"), slots[name]);
    }
    let promise = match (
        slots.get("kPromiseIfNotResolvedSlot"),
        slots.get("kPromiseSlot"),
    ) {
        (Some(&slot), None) | (None, Some(&slot)) => slot,
        both => panic!("a capability's resolve function keeps its promise in {both:?}"),
    };
    constants.insert(
        "PromiseBuiltins::kPromiseIfNotResolvedSlot".to_owned(),
        promise,
    );
}

const VALUE_ENUMS: [(&str, &str, &str, bool); 8] = [
    (
        "ElementsKind",
        "src/objects/elements-kind.h",
        "enum ElementsKind",
        false,
    ),
    (
        "FunctionKind",
        "src/objects/function-kind.h",
        "enum class FunctionKind",
        true,
    ),
    ("Promise", "include/v8-promise.h", "enum PromiseState", true),
    (
        "VariableMode",
        "src/common/globals.h",
        "enum class VariableMode",
        true,
    ),
    (
        "InitializationFlag",
        "src/common/globals.h",
        "enum InitializationFlag",
        true,
    ),
    (
        "PrivateSymbolKind",
        "src/objects/name.h",
        "enum class PrivateSymbolKind",
        true,
    ),
    (
        "CallSiteInfo",
        "src/objects/call-site-info.h",
        "enum Fields",
        true,
    ),
    (
        "ContextCell",
        "src/objects/contexts.h",
        "enum State : int32_t",
        true,
    ),
];

fn add_value_constants(headers: &Headers, constants: &mut BTreeMap<String, i64>) {
    let mut add = |name: String, value: i64| {
        let previous = constants.insert(name.clone(), value);
        assert!(previous.is_none(), "{name} is given twice");
    };

    for (class, file, head, plain) in VALUE_ENUMS {
        if !headers.contains(file, head) {
            continue;
        }
        let values = if plain {
            headers.enumerators(file, head)
        } else {
            headers.elements_kinds()
        };
        for (name, value) in values {
            add(format!("{class}::{name}"), value);
        }
    }

    add_call_site_constants(headers, &mut add);

    for class in ["OrderedHashMap", "OrderedHashSet"] {
        for (name, value) in headers.ordered_hash_table(class) {
            add(name, value);
        }
    }
    for (name, value) in headers.context_slots() {
        add(format!("Context::{name}"), value);
    }
    add(
        "internal::kHoleNanInt64".to_owned(),
        headers.hole_nan_int64(),
    );
    add_frame_constants(headers, &mut add);

    assert!(
        headers.global_dictionary_cell_is_key(),
        "a global dictionary's entry is no longer the property cell at its key"
    );
    for (file, class, fields) in [
        (
            "src/objects/bigint.h",
            "BigIntBase",
            &["SignBits", "LengthBits"][..],
        ),
        (
            "src/objects/property-details.h",
            "PropertyDetails",
            &["DictionaryStorageField"][..],
        ),
    ] {
        let bits = headers.bit_fields(file, class);
        for field in fields {
            let (shift, size) = bits
                .get(*field)
                .copied()
                .unwrap_or_else(|| panic!("{class} has no {field}"));
            add(format!("{class}::{field}::kShift"), shift);
            add(
                format!("{class}::{field}::kMask"),
                ((1i64 << size) - 1) << shift,
            );
        }
    }
}

fn add_frame_constants(headers: &Headers, add: &mut impl FnMut(String, i64)) {
    for (name, value) in headers.frame_constants(&[
        ("StandardFrameConstants", "kArgCOffset"),
        ("UnoptimizedFrameConstants", "kRegisterFileFromFp"),
        ("UnoptimizedFrameConstants", "kFirstParamFromFp"),
        ("UnoptimizedFrameConstants", "kFeedbackVectorFromFp"),
        ("UnoptimizedFrameConstants", "kBytecodeArrayFromFp"),
        ("InterpreterFrameConstants", "kBytecodeOffsetFromFp"),
        ("CommonFrameConstants", "kCallerFPOffset"),
        ("CommonFrameConstants", "kCallerPCOffset"),
        ("CommonFrameConstants", "kContextOrFrameTypeOffset"),
    ]) {
        add(name, value);
    }
    let globals = "src/common/globals.h";
    assert_eq!(
        headers
            .file(globals)
            .matches("kJSArgcReceiverSlots =")
            .count(),
        1,
        "globals.h defines kJSArgcReceiverSlots once"
    );
    add(
        "internal::kJSArgcReceiverSlots".to_owned(),
        headers.constant(globals, "kJSArgcReceiverSlots"),
    );
}

fn add_dispatch_constants(headers: &Headers, constants: &mut BTreeMap<String, i64>) {
    let globals = "src/common/globals.h";
    let table = "src/sandbox/js-dispatch-table.h";
    for name in ["kJSDispatchTableEntrySize", "kJSDispatchHandleShift"] {
        if name == "kJSDispatchHandleShift" {
            assert!(headers.first_is_64_bit(globals, name), "{name} is 64-bit's");
        }
        constants.insert(format!("internal::{name}"), headers.constant(globals, name));
    }
    for name in [
        "kEntrypointOffset",
        "kCodeObjectOffset",
        "kObjectPointerShift",
        "kParameterCountMask",
    ] {
        if matches!(name, "kObjectPointerShift" | "kParameterCountMask") {
            assert!(headers.first_is_64_bit(table, name), "{name} is 64-bit's");
        }
        let value = headers
            .class_constant(table, &["JSDispatchEntry"], name)
            .unwrap_or_else(|| panic!("JSDispatchEntry has no {name}"));
        constants.insert(format!("JSDispatchEntry::{name}"), value);
    }
}

const DEOPTIMIZATION_INDICES: [&str; 12] = [
    "FrameTranslation",
    "InlinedFunctionCount",
    "ProtectedLiteralArray",
    "LiteralArray",
    "OsrBytecodeOffset",
    "OsrPcOffset",
    "OptimizationId",
    "SharedFunctionInfo",
    "WrappedSharedFunctionInfo",
    "InliningPositions",
    "DeoptExitStart",
    "FirstDeoptEntry",
];

fn add_call_site_constants(headers: &Headers, add: &mut impl FnMut(String, i64)) {
    let script = "src/objects/script.h";
    for (name, value) in headers.enumerators(script, "enum class CompilationType") {
        add(format!("Script::CompilationType::{name}"), value);
    }

    let name = "src/objects/name.h";
    for text in [
        "using HashFieldTypeBits = base::BitField<HashFieldType, 0, 2>;",
        "kHash = 0b10,",
        "HashFieldTypeBits::Next<uint32_t, kBitsPerInt - HashFieldTypeBits::kSize>;",
    ] {
        assert!(headers.contains(name, text), "{name} no longer has {text}");
    }
    add("Name::HashFieldTypeBits::kMask".to_owned(), 0b11);
    add("Name::HashFieldType::kHash".to_owned(), 0b10);
    add("Name::HashBits::kShift".to_owned(), 2);
}

const HEADER_CLASS_CONSTANTS: [(&str, &[&str], &str, &[&str]); 10] = [
    (
        "Oddball",
        &["Oddball"],
        "src/objects/oddball.h",
        &["kUndefined", "kNull", "kTrue", "kFalse"],
    ),
    (
        "NumberDictionary",
        &["NumberDictionary"],
        "src/objects/dictionary.h",
        &["kEntryValueIndex", "kEntryDetailsIndex"],
    ),
    (
        "GlobalDictionaryShape",
        &["GlobalDictionaryShape"],
        "src/objects/dictionary.h",
        &["kPrefixSize"],
    ),
    (
        "HashTableBase",
        &["HashTableBase"],
        "src/objects/hash-table.h",
        &[
            "kNumberOfElementsIndex",
            "kNumberOfDeletedElementsIndex",
            "kCapacityIndex",
            "kPrefixStartIndex",
        ],
    ),
    (
        "HashTable",
        &["HashTable"],
        "src/objects/hash-table.h",
        &["kEntryKeyIndex"],
    ),
    (
        "NameToIndexShape",
        &["NameToIndexShape"],
        "src/objects/hash-table.h",
        &["kPrefixSize", "kEntrySize", "kEntryValueIndex"],
    ),
    (
        "BaseNameDictionary",
        &["BaseNameDictionary"],
        "src/objects/dictionary.h",
        &["kNextEnumerationIndexIndex", "kObjectHashIndex"],
    ),
    (
        "NameDictionary",
        &["NameDictionary", "BaseNameDictionary"],
        "src/objects/dictionary.h",
        &["kFlagsIndex", "kEntryValueIndex", "kEntryDetailsIndex"],
    ),
    (
        "PropertyArray",
        &["PropertyArray"],
        "src/objects/property-array.h",
        &["kLengthFieldSize"],
    ),
    (
        "JSFunction",
        &["JSFunction", "JSFunctionOrBoundFunctionOrWrappedFunction"],
        "src/objects/js-function.h",
        &["kNameDescriptorIndex", "kMinDescriptorsForFastBindAndWrap"],
    ),
];

fn checked_constants(
    headers: &Headers,
    constants: &BTreeMap<String, i64>,
    bits: &BTreeMap<String, (u32, u32)>,
) -> Vec<(String, i64)> {
    let mut checked = Vec::new();
    let mut check = |name: &str, value: i64| checked.push((name.to_owned(), value));
    for (name, kind) in [
        ("CodeKindInterpretedFunction", "INTERPRETED_FUNCTION"),
        ("CodeKindBaseline", "BASELINE"),
        ("CodeKindBytecodeHandler", "BYTECODE_HANDLER"),
    ] {
        check(name, constants[&format!("CodeKind::{kind}")]);
    }
    let (shift, size) = headers.code_kind_field();
    check("CodeKindFieldShift", shift);
    check("CodeKindFieldMask", ((1 << size) - 1) << shift);

    for index in DEOPTIMIZATION_INDICES {
        if let Some(&value) = constants.get(&format!("DeoptimizationData::k{index}Index")) {
            check(&format!("DeoptimizationData{index}Index"), value);
        }
    }

    let descriptors = "src/objects/descriptor-array.h";
    for (name, own) in [
        ("prop_desc_key", "kEntryKeyIndex"),
        ("prop_desc_details", "kEntryDetailsIndex"),
        ("prop_desc_value", "kEntryValueIndex"),
        ("prop_desc_size", "kEntrySize"),
    ] {
        let value = headers.class_constant(descriptors, &["DescriptorArray"], own);
        check(
            name,
            value.unwrap_or_else(|| panic!("DescriptorArray has no {own}")),
        );
    }

    add_property_details(headers, &mut check);

    let map = |name: &str| {
        bits.get(name)
            .map(|&(shift, size)| (i64::from(shift), i64::from(size)))
    };
    let (dictionary_map, _) = map("Map::IsDictionaryMapBit").expect("Map::IsDictionaryMapBit");
    check("bit_field3_is_dictionary_map_shift", dictionary_map);
    let (shift, size) = map("Map::NumberOfOwnDescriptorsBits").expect("NumberOfOwnDescriptorsBits");
    check("bit_field3_number_of_own_descriptors_shift", shift);
    check(
        "bit_field3_number_of_own_descriptors_mask",
        ((1 << size) - 1) << shift,
    );

    add_value_checks(constants, bits, &mut check);

    check(
        "namedictionary_prefix_start_index",
        constants["HashTableBase::kPrefixStartIndex"],
    );
    let dictionaries = "src/objects/dictionary.h";
    for (name, class, own) in [
        (
            "namedictionaryshape_entry_size",
            "NameDictionaryShape",
            "kEntrySize",
        ),
        (
            "namedictionaryshape_prefix_size",
            "NameDictionaryShape",
            "kPrefixSize",
        ),
        (
            "globaldictionaryshape_entry_size",
            "GlobalDictionaryShape",
            "kEntrySize",
        ),
        (
            "numberdictionaryshape_entry_size",
            "NumberDictionaryShape",
            "kEntrySize",
        ),
        (
            "numberdictionaryshape_prefix_size",
            "NumberDictionaryShape",
            "kPrefixSize",
        ),
    ] {
        let value = headers.class_constant(dictionaries, &[class], own);
        check(
            name,
            value.unwrap_or_else(|| panic!("{class} has no {own}")),
        );
    }

    check(
        "HeapObjectTag",
        headers.constant("include/v8-internal.h", "kHeapObjectTag"),
    );
    checked
}

fn add_value_checks(
    constants: &BTreeMap<String, i64>,
    bits: &BTreeMap<String, (u32, u32)>,
    check: &mut impl FnMut(&str, i64),
) {
    for (prefix, name) in [
        ("bit_field2_elements_kind", "Map::ElementsKindBits"),
        (
            "jsarray_buffer_was_detached",
            "JSArrayBuffer::WasDetachedBit",
        ),
    ] {
        let (shift, size) = bits.get(name).unwrap_or_else(|| panic!("no {name}"));
        let (shift, size) = (i64::from(*shift), i64::from(*size));
        check(&format!("{prefix}_shift"), shift);
        check(&format!("{prefix}_mask"), ((1 << size) - 1) << shift);
    }
    for (name, own) in [
        ("OddballUndefined", "Oddball::kUndefined"),
        ("OddballNull", "Oddball::kNull"),
        ("OddballTrue", "Oddball::kTrue"),
        ("OddballFalse", "Oddball::kFalse"),
        ("elements_fast_elements", "ElementsKind::PACKED_ELEMENTS"),
        (
            "elements_fast_holey_elements",
            "ElementsKind::HOLEY_ELEMENTS",
        ),
        (
            "elements_dictionary_elements",
            "ElementsKind::DICTIONARY_ELEMENTS",
        ),
        ("context_idx_scope_info", "Context::SCOPE_INFO_INDEX"),
        ("context_idx_prev", "Context::PREVIOUS_INDEX"),
        ("context_min_slots", "Context::MIN_CONTEXT_SLOTS"),
        (
            "off_fp_args",
            "UnoptimizedFrameConstants::kFirstParamFromFp",
        ),
        (
            "off_fp_bytecode_array",
            "UnoptimizedFrameConstants::kBytecodeArrayFromFp",
        ),
        (
            "off_fp_bytecode_offset",
            "InterpreterFrameConstants::kBytecodeOffsetFromFp",
        ),
    ] {
        check(name, constants[own]);
    }
}

fn add_property_details(headers: &Headers, check: &mut impl FnMut(&str, i64)) {
    let file = "src/objects/property-details.h";
    let kinds = headers.enumerators(file, "enum class PropertyKind");
    check("prop_kind_Data", kinds["kData"]);
    check("prop_kind_Accessor", kinds["kAccessor"]);
    let locations = headers.enumerators(file, "enum class PropertyLocation");
    check("prop_location_Field", locations["kField"]);
    check("prop_location_Descriptor", locations["kDescriptor"]);
    let representations = headers.enumerators(file, "enum Kind");
    for (name, own) in [
        ("smi", "kSmi"),
        ("double", "kDouble"),
        ("heapobject", "kHeapObject"),
        ("tagged", "kTagged"),
    ] {
        check(&format!("prop_representation_{name}"), representations[own]);
    }

    let fields = headers.bit_fields(file, "PropertyDetails");
    let field = |name: &str| {
        fields
            .get(name)
            .copied()
            .unwrap_or_else(|| panic!("no {name}"))
    };
    let (_, kind_size) = field("KindField");
    check("prop_kind_mask", (1 << kind_size) - 1);
    for (prefix, name) in [
        ("prop_location", "LocationField"),
        ("prop_representation", "RepresentationField"),
        ("prop_attributes", "AttributesField"),
        ("prop_index", "FieldIndexField"),
    ] {
        let (shift, size) = field(name);
        check(&format!("{prefix}_shift"), shift);
        check(&format!("{prefix}_mask"), ((1 << size) - 1) << shift);
    }
}

struct VersionData {
    version: (u32, u32),
    fields: Vec<(Field, u32)>,
    constants: Vec<(Constant, i64)>,
    instance_types: Vec<(String, u16)>,
    checked: Vec<(String, i64)>,
    accessor_pair: [u32; 2],
}

fn collect_version((major, minor): (u32, u32), torque: &Path) -> VersionData {
    let readers = read(torque, "class-debug-readers.cc");
    let mut fields = torque_fields(&readers);
    let types = torque_instance_types(&read(torque, "instance-types.h"));
    let bits = torque_bit_fields(&read(torque, "bit-fields.h"));
    let leaptiering = fields.contains_key("JSFunction::DispatchHandle");
    let v8 = torque.parent().expect("a version's directory").join("v8");
    let headers = Headers::read(&v8, leaptiering);
    for (name, offset) in headers
        .code_fields()
        .into_iter()
        .chain(headers.code_wrapper_fields())
        .chain(headers.instruction_stream_fields())
        .chain(headers.bigint_fields())
        .chain(headers.accessor_pair_fields().into_iter().flatten())
    {
        let offset = u32::try_from(offset).expect("an offset");
        let previous = fields.insert(name.clone(), offset);
        assert!(
            previous.is_none_or(|previous| previous == offset),
            "{name} is at two offsets"
        );
    }
    let length_and_hash = fields["PropertyArray::LengthAndHash"];
    let objects = headers.property_array_objects(i64::from(length_and_hash));
    fields.insert(
        "PropertyArray::Objects".to_owned(),
        u32::try_from(objects).expect("an offset"),
    );
    let mut constants = header_constants(&headers, leaptiering);
    constants.insert(
        "JSDate::value is float64".to_owned(),
        i64::from(torque_reads_double(&readers, "JSDate", "Value")),
    );
    let checked = checked_constants(&headers, &constants, &bits);

    let mut out_fields = Vec::new();
    for &field in Field::ALL {
        let names = std::iter::once(field.name()).chain(
            RENAMED
                .iter()
                .filter(|(own, _)| *own == field)
                .map(|(_, name)| *name),
        );
        let found: Vec<u32> = names.filter_map(|name| fields.get(name).copied()).collect();
        match found.as_slice() {
            [] => assert!(
                !requires_field(field, (major, minor)),
                "V8 {major}.{minor}'s Torque output has no {}",
                field.name()
            ),
            [offset] => out_fields.push((field, *offset)),
            _ => panic!("V8 {major}.{minor} names {} twice", field.name()),
        }
    }

    let mut out_constants = Vec::new();
    for &constant in Constant::ALL.iter().filter(|constant| constant.is_torque()) {
        let value = constants
            .get(constant.name())
            .copied()
            .or_else(|| torque_constant(constant, &types, &bits));
        match value {
            Some(value) => out_constants.push((constant, value)),
            None => assert!(
                !requires_constant(constant, (major, minor)),
                "V8 {major}.{minor}'s Torque output has no {}",
                constant.name()
            ),
        }
    }

    let accessor_pair =
        [Field::AccessorPairGetter, Field::AccessorPairSetter].map(|field| fields[field.name()]);
    VersionData {
        version: (major, minor),
        fields: out_fields,
        constants: out_constants,
        instance_types: types,
        checked,
        accessor_pair,
    }
}

fn emit_version(text: &mut String, data: &VersionData, base: Option<&VersionData>) {
    let (major, minor) = data.version;
    writeln!(text, "    Generated {{").expect("write");
    writeln!(text, "        major: {major},\n        minor: {minor},").expect("write");
    match base {
        Some(prev) => writeln!(
            text,
            "        base: Some(({}, {})),",
            prev.version.0, prev.version.1
        )
        .expect("write"),
        None => writeln!(text, "        base: None,").expect("write"),
    }

    let base_fields: BTreeMap<Field, u32> = base
        .map(|prev| prev.fields.iter().copied().collect())
        .unwrap_or_default();
    let cur_fields: BTreeMap<Field, u32> = data.fields.iter().copied().collect();
    let diff_fields: Vec<(Field, u32)> = data
        .fields
        .iter()
        .copied()
        .filter(|&(f, v)| base_fields.get(&f) != Some(&v))
        .collect();
    let removed_fields: Vec<Field> = base
        .into_iter()
        .flat_map(|prev| prev.fields.iter().map(|&(f, _)| f))
        .filter(|f| !cur_fields.contains_key(f))
        .collect();

    write_slice(text, "fields", &diff_fields, |t, (f, v)| {
        writeln!(t, "            (Field::{f:?}, {v}),").expect("write");
    });
    write_slice(text, "removed_fields", &removed_fields, |t, f| {
        writeln!(t, "            Field::{f:?},").expect("write");
    });

    let base_consts: BTreeMap<Constant, i64> = base
        .map(|prev| prev.constants.iter().copied().collect())
        .unwrap_or_default();
    let cur_consts: BTreeMap<Constant, i64> = data.constants.iter().copied().collect();
    let diff_consts: Vec<(Constant, i64)> = data
        .constants
        .iter()
        .copied()
        .filter(|&(c, v)| base_consts.get(&c) != Some(&v))
        .collect();
    let removed_consts: Vec<Constant> = base
        .into_iter()
        .flat_map(|prev| prev.constants.iter().map(|&(c, _)| c))
        .filter(|c| !cur_consts.contains_key(c))
        .collect();

    write_slice(text, "constants", &diff_consts, |t, (c, v)| {
        writeln!(t, "            (Constant::{c:?}, {v}),").expect("write");
    });
    write_slice(text, "removed_constants", &removed_consts, |t, c| {
        writeln!(t, "            Constant::{c:?},").expect("write");
    });

    write_slice(
        text,
        "instance_types",
        &data.instance_types,
        |t, (name, value)| {
            writeln!(t, "            ({name:?}, {value}),").expect("write");
        },
    );

    let base_checked: BTreeMap<&str, i64> = base
        .map(|prev| prev.checked.iter().map(|(k, v)| (k.as_str(), *v)).collect())
        .unwrap_or_default();
    let cur_checked: BTreeMap<&str, i64> =
        data.checked.iter().map(|(k, v)| (k.as_str(), *v)).collect();
    let diff_checked: Vec<(&str, i64)> = data
        .checked
        .iter()
        .filter(|(k, v)| base_checked.get(k.as_str()) != Some(v))
        .map(|(k, v)| (k.as_str(), *v))
        .collect();
    let removed_checked: Vec<&str> = base
        .into_iter()
        .flat_map(|prev| prev.checked.iter().map(|(k, _)| k.as_str()))
        .filter(|k| !cur_checked.contains_key(k))
        .collect();

    write_slice(text, "checked", &diff_checked, |t, (name, value)| {
        writeln!(t, "            ({name:?}, {value}),").expect("write");
    });
    write_slice(text, "removed_checked", &removed_checked, |t, name| {
        writeln!(t, "            {name:?},").expect("write");
    });

    writeln!(text, "    }},").expect("write");
}

fn write_slice<T>(
    text: &mut String,
    field: &str,
    items: &[T],
    mut fmt_item: impl FnMut(&mut String, &T),
) {
    if items.is_empty() {
        writeln!(text, "        {field}: &[],").expect("write");
        return;
    }
    writeln!(text, "        {field}: &[").expect("write");
    for item in items {
        fmt_item(text, item);
    }
    writeln!(text, "        ],").expect("write");
}

fn generate() -> String {
    let mut text = String::from(
        "// @generated from V8's Torque output for each supported version, the\n\
         // class-debug-readers.cc, instance-types.h, and bit-fields.h that\n\
         // MICROSCOPE_V8_TORQUE holds, and from the V8 headers beside them\n\
         // (code.h, deoptimization-data.h, source-position.h, hash-table.h,\n\
         // dictionary.h, dictionary-inl.h, descriptor-array.h,\n\
         // property-details.h, globals.h, v8-internal.h, js-dispatch-table.h,\n\
         // heap-object.h, primitive-heap-object.h, bigint.h, struct.h,\n\
         // oddball.h, name.h, elements-kind.h, function-kind.h,\n\
         // ordered-hash-table.h, contexts.h, contexts-inl.h, map-inl.h,\n\
         // call-site-info.h, v8-promise.h, frame-constants.h,\n\
         // frame-constants-x64.h, constants-x64.h, isolate-data.h,\n\
         // isolate-data-fields.h, stack-guard.h, thread-local-top.h,\n\
         // thread-id.h, v8-unwinder.h, v8-callbacks.h, isolate.h), by\n\
         // `debug_info::v8::conformance::layouts_match_torque`. Do not edit;\n\
         // rerun that test with MICROSCOPE_UPDATE_V8=1.\n\
         //\n\
         // The values derive from V8, which carries this notice:\n\
         //\n",
    );
    for line in V8_NOTICE.lines() {
        if line.is_empty() {
            text.push_str("//\n");
        } else {
            writeln!(text, "// {line}").expect("write");
        }
    }

    text.push_str(
        "\n#![allow(\n    \
         clippy::unreadable_literal,\n    \
         reason = \"generated numbers, written as Torque gives them\"\n)]\n\n\
         use super::Generated;\n\
         use crate::layout::{Constant, Field};\n\n\
         pub(super) const GENERATED: &[Generated] = &[\n",
    );
    let collected: Vec<VersionData> = torque_versions()
        .into_iter()
        .map(|(version, torque)| collect_version(version, &torque))
        .collect();
    assert!(
        collected
            .iter()
            .all(|v| v.accessor_pair == collected[0].accessor_pair),
        "the versions' accessor pairs disagree"
    );
    for (idx, data) in collected.iter().enumerate() {
        let base = idx.checked_sub(1).map(|prev| &collected[prev]);
        emit_version(&mut text, data, base);
    }

    text.push_str("];\n");
    text
}

#[test]
fn layouts_match_torque() {
    let expected = generate();
    if std::env::var_os("MICROSCOPE_UPDATE_V8").is_some() {
        std::fs::write(GENERATED_FILE, &expected).expect("write the generated layouts");
        return;
    }

    let actual = std::fs::read_to_string(GENERATED_FILE).unwrap_or_default();
    assert!(
        actual == expected,
        "src/extract/layouts.gen.rs is stale; rerun with MICROSCOPE_UPDATE_V8=1"
    );
}

fn check_scope_info_version((major, minor): (u32, u32), torque: &Path) {
    use crate::layout::{
        SCOPE_INFO_CONTEXT_LOCAL_COUNT_OFFSET, SCOPE_INFO_FLAGS_OFFSET,
        SCOPE_INFO_MAX_INLINED_LOCAL_NAMES, SCOPE_INFO_SPECS, ScopeInfoSlice,
    };

    let spec = SCOPE_INFO_SPECS
        .iter()
        .find(|s| (s.major, s.minor) == (major, minor))
        .unwrap_or_else(|| panic!("no ScopeInfoSpec for V8 {major}.{minor}"));
    let v8 = torque.parent().expect("version dir").join("v8");
    let headers = Headers::read(&v8, false);
    let fields = torque_fields(&read(torque, "class-debug-readers.cc"));
    let bits = torque_bit_fields(&read(torque, "bit-fields.h"));

    assert_eq!(
        headers.constant("src/common/globals.h", "kScopeInfoMaxInlinedLocalNamesSize"),
        i64::try_from(SCOPE_INFO_MAX_INLINED_LOCAL_NAMES).expect("fits i64"),
    );
    assert_eq!(
        u64::from(fields["ScopeInfo::Flags"]),
        SCOPE_INFO_FLAGS_OFFSET
    );
    assert_eq!(
        u64::from(fields["ScopeInfo::ContextLocalCount"]),
        SCOPE_INFO_CONTEXT_LOCAL_COUNT_OFFSET,
    );
    let expected_start = fields
        .get("ScopeInfo::PositionInfo")
        .map_or(32_u64, |&pos| u64::from(pos) + 16);
    assert_eq!(spec.slices_start, expected_start);

    let scope_types = headers.enumerators("src/common/globals.h", "enum ScopeType : uint8_t");
    for (name, actual) in [
        ("CLASS_SCOPE", spec.class_scope),
        ("EVAL_SCOPE", spec.eval_scope),
        ("FUNCTION_SCOPE", spec.function_scope),
        ("MODULE_SCOPE", spec.module_scope),
        ("SCRIPT_SCOPE", spec.script_scope),
        ("SHADOW_REALM_SCOPE", spec.shadow_realm_scope),
    ] {
        assert_eq!(
            i64::from(actual),
            scope_types[name],
            "V8 {major}.{minor}: {name}"
        );
    }
    assert_eq!(
        headers.enumerators("src/common/globals.h", "enum class VariableAllocationInfo")["NONE"],
        0,
    );

    for (name, shift, size) in [
        ("ScopeInfo::ScopeTypeBits", 0_u32, 4_u32),
        ("ScopeInfo::SloppyEvalCanExtendVarsBit", 4, 1),
        ("ScopeInfo::HasSavedClassVariableBit", 10, 1),
        ("ScopeInfo::FunctionVariableBits", 12, 2),
        ("ScopeInfo::HasInferredFunctionNameBit", 14, 1),
        ("ScopeInfo::HasOuterScopeInfoBit", 22, 1),
        ("ScopeInfo::IsEmptyBit", 29, 1),
    ] {
        assert_eq!(bits[name], (shift, size), "V8 {major}.{minor}: {name}");
    }
    if spec.slices.contains(&ScopeInfoSlice::LocalsBlockList) {
        assert_eq!(bits["ScopeInfo::HasLocalsBlockListBit"], (28, 1));
    }

    let macros = read(torque, "debug-macros.cc");
    let mut torque_slices: Vec<ScopeInfoSlice> = macros
        .lines()
        .filter_map(|line| {
            let name = line
                .split_once("TqDebugFieldSliceScopeInfo")?
                .1
                .split_once('(')?
                .0;
            Some(
                ScopeInfoSlice::ALL
                    .iter()
                    .copied()
                    .find(|s| format!("{s:?}") == name)
                    .unwrap_or_else(|| panic!("V8 {major}.{minor}: unknown slice {name}")),
            )
        })
        .collect();
    torque_slices.sort();
    torque_slices.dedup();
    let mut spec_slices = spec.slices.to_vec();
    spec_slices.sort();
    assert_eq!(torque_slices, spec_slices, "V8 {major}.{minor}: slice set");

    let tq = read(&v8.join("src/objects"), "scope-info.tq");
    assert_eq!(
        spec.flags_is_smi,
        tq.contains("const flags: SmiTagged<ScopeFlags>;"),
        "V8 {major}.{minor}: flags_is_smi",
    );
}

#[test]
fn scope_info_slices_match_torque() {
    let versions = torque_versions();
    assert_eq!(versions.len(), crate::layout::SCOPE_INFO_SPECS.len());
    for (version, torque) in versions {
        check_scope_info_version(version, &torque);
    }
}

const TRANSLATIONS_FILE: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/src/layout/translation.gen.rs");

#[test]
fn translations_match_torque() {
    let expected = super::deoptimization::generate(&torque_versions(), V8_NOTICE);
    if std::env::var_os("MICROSCOPE_UPDATE_V8").is_some() {
        std::fs::write(TRANSLATIONS_FILE, &expected).expect("write the generated opcodes");
        return;
    }

    let actual = std::fs::read_to_string(TRANSLATIONS_FILE).unwrap_or_default();
    assert!(
        actual == expected,
        "src/layout/translation.gen.rs is stale; rerun with MICROSCOPE_UPDATE_V8=1"
    );
}

const BYTECODES_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/layout/bytecodes.gen.rs");

#[test]
fn bytecode_sizes_match_torque() {
    let expected = super::bytecodes::generate(&torque_versions(), V8_NOTICE);
    if std::env::var_os("MICROSCOPE_UPDATE_V8").is_some() {
        std::fs::write(BYTECODES_FILE, &expected).expect("write the generated sizes");
        return;
    }

    let actual = std::fs::read_to_string(BYTECODES_FILE).unwrap_or_default();
    assert!(
        actual == expected,
        "src/layout/bytecodes.gen.rs is stale; rerun with MICROSCOPE_UPDATE_V8=1"
    );
}

const BUILTINS_FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/layout/builtins.gen.rs");

#[test]
fn builtin_ids_match_release() {
    let builds: Vec<_> = matrix()
        .into_iter()
        .filter(|(entry, ..)| ["26", "24", "22"].contains(entry))
        .map(|(_, path, version)| (version, super::builtins::names(&path)))
        .collect();
    let expected = super::builtins::generate(&builds, V8_NOTICE);
    if std::env::var_os("MICROSCOPE_UPDATE_V8").is_some() {
        std::fs::write(BUILTINS_FILE, &expected).expect("write the generated builtins");
        return;
    }

    let actual = std::fs::read_to_string(BUILTINS_FILE).unwrap_or_default();
    assert!(
        actual == expected,
        "src/layout/builtins.gen.rs is stale; rerun with MICROSCOPE_UPDATE_V8=1"
    );
}
