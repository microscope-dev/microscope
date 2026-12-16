use super::super::expressions::hash_text;
use super::super::values::Types;
use super::values::{Kind, Table, children_of, describe, read_value, value_at, with_runtime};
use super::{FILE, Process, SMALL, layout};
use crate::layout::{Constant, Field};
use microscope_core::{InspectionLimits, VirtualAddress};
use microscope_runtimes::runtime_model::{
    InterpretedChild, InterpretedFailure, InterpretedSlot, InterpretedStep, InterpretedValue,
};

const STATIC_BUILTIN: u64 = 1 << 1;
const MANAGED_DICT: u64 = 1 << 4;
const HEAPTYPE: u64 = 1 << 9;
const MANAGED_PREFIX: u64 = 24;

fn world(process: &mut Process) -> (Types, u64) {
    let types = process.builtin_types();
    let object = new_type(process, &types, "object");

    for ty in [types.class, types.module] {
        let mro = process.tuple(types.tuple, &[ty.get()]);
        process.word(ty.get(), Field::TypeMro, mro);
    }

    (types, object)
}

fn new_type(process: &mut Process, types: &Types, name: &str) -> u64 {
    let ty = process.type_object(name).get();
    process.word(ty, Field::ObjectType, types.class.get());
    ty
}

#[derive(Default, Clone, Copy)]
struct Spec<'a> {
    name: &'a str,
    module: Option<&'a str>,
    flags: u64,
    basicsize: u64,
    dictoffset: i64,
    keys: &'a [&'a str],
}

fn class(process: &mut Process, types: &Types, spec: &Spec<'_>, mro: &[u64]) -> u64 {
    let ty = new_type(process, types, spec.name);
    process.word(ty, Field::TypeFlags, HEAPTYPE | spec.flags);
    process.word(ty, Field::TypeBasicsize, spec.basicsize);
    process.word(ty, Field::TypeDictoffset, spec.dictoffset.cast_unsigned());
    process.word(ty, Field::TypeBase, mro[0]);

    let chain: Vec<u64> = std::iter::once(ty).chain(mro.iter().copied()).collect();
    let chain = process.tuple(types.tuple, &chain);
    process.word(ty, Field::TypeMro, chain);
    process.word(ty, Field::TypeGetattro, types.generic_getattr.get());

    let qualname = process.str_object(types.str, spec.name);
    process.word(ty, Field::HeapTypeQualname, qualname);
    let keys = shared_keys(process, types, spec.keys);
    process.word(ty, Field::HeapTypeCachedKeys, keys);
    process.word(ty, Field::HeapTypeSlots, 0);

    let mut entries = Vec::new();
    if let Some(module) = spec.module {
        let module = process.str_object(types.str, module);
        entries.push(("__module__", module));
    }
    let dict = text_dict(process, types, &entries);
    process.word(ty, Field::TypeDict, dict);

    ty
}

fn shared_keys(process: &mut Process, types: &Types, names: &[&str]) -> u64 {
    let size = process.offset(Field::DictUnicodeEntrySize);
    let indices = process.offset(Field::DictKeysIndices);
    let keys = process.alloc(indices + 8 + size * names.len() as u64);
    process.put(keys, Field::DictKeysLog2Size, 3, 1);
    process.put(keys, Field::DictKeysLog2IndexBytes, 3, 1);
    let split = u64::from(process.layout.constant(Constant::DictKeysSplit));
    process.put(keys, Field::DictKeysKind, split, 1);
    process.word(keys, Field::DictKeysNentries, names.len() as u64);

    let first = keys + indices + 8;
    for (index, name) in names.iter().enumerate() {
        let entry = first + size * index as u64;
        let key = process.str_object(types.str, name);
        process.word(entry, Field::DictUnicodeEntryKey, key);
    }

    keys
}

fn text_dict(process: &mut Process, types: &Types, entries: &[(&str, u64)]) -> u64 {
    let mut hashed = Vec::with_capacity(entries.len());
    for &(text, value) in entries {
        let key = process.str_object(types.str, text);
        let points: Vec<u32> = text.chars().map(u32::from).collect();
        hashed.push((key, value, hash_text((0, 0), &points)));
    }

    process.hashed_dict(types.dict, Table::eight(Kind::Unicode), &hashed, &[])
}

fn managed_instance(process: &mut Process, ty: u64, size: u64) -> u64 {
    let base = process.alloc(MANAGED_PREFIX + size);
    let object = base + MANAGED_PREFIX;
    process.word(object, Field::ObjectType, ty);
    object
}

fn set_managed(process: &mut Process, object: u64, word: u64) {
    process.memory.write(object - MANAGED_PREFIX, word, 8);
}

fn tagged_values(process: &mut Process, values: &[(u64, u64)]) -> u64 {
    let base = process.alloc(96);
    let array = base + 32;
    process.memory.write(array - 2, values.len() as u64, 1);

    for (position, &(index, value)) in values.iter().enumerate() {
        process.memory.write(array - 3 - position as u64, index, 1);
        process.memory.write(array + 8 * index, value, 8);
    }

    array - 1
}

fn function_object(process: &mut Process, types: &Types, qualname: &str) -> u64 {
    let name = process.str_object(types.str, qualname);
    let function = process.object(types.function, 32);
    process.word(function, Field::FunctionQualname, name);
    function
}

fn code_object(process: &mut Process, types: &Types, name: &str, first_line: u32) -> u64 {
    let code = process.code(name, first_line, &[(1, 0)]);
    process.word(code, Field::ObjectType, types.code.get());
    let qualname = process.str_object(types.str, name);
    process.word(code, Field::CodeName, qualname);
    let file = process.str_object(types.str, FILE);
    process.word(code, Field::CodeFilename, file);
    code
}

pub(super) enum Slot {
    Empty,
    Item(u64),
}

pub(super) fn set_object(process: &mut Process, ty: VirtualAddress, slots: &[Slot]) -> u64 {
    let object = process.object(ty, 48);
    let stride = process.offset(Field::SetEntrySize);
    let table = process.alloc(stride * slots.len() as u64);
    let mut used = 0;

    for (index, slot) in slots.iter().enumerate() {
        let entry = table + stride * index as u64;
        match *slot {
            Slot::Empty => {}
            Slot::Item(key) => {
                used += 1;
                process.word(entry, Field::SetEntryKey, key);
                process.word(entry, Field::SetEntryHash, 1);
            }
        }
    }

    process.word(object, Field::SetUsed, used);
    process.word(object, Field::SetMask, slots.len() as u64 - 1);
    process.word(object, Field::SetTable, table);
    object
}

fn attributes_of(children: &[InterpretedChild]) -> Vec<(String, String)> {
    children
        .iter()
        .map(|child| match child {
            InterpretedChild::Attribute { name, value } => (name.to_string(), describe(value)),
            InterpretedChild::Element(_) | InterpretedChild::Entry { .. } => {
                panic!("the children are attributes")
            }
        })
        .collect()
}

fn presented_at(process: &Process, types: Types, object: u64) -> InterpretedValue {
    read_value(process, types, object)
}

fn field_of(process: &Process, object: u64, field: Field) -> u64 {
    let mut bytes = [0; 8];
    let at = VirtualAddress::new(object + process.offset(field));
    assert!(microscope_runtimes::runtime_model::RuntimeStop::read(
        &process.memory,
        at,
        &mut bytes
    ));
    u64::from_le_bytes(bytes)
}

#[test]
fn an_object_named_by_what_leads_back_to_it_is_unreadable() {
    let mut process = Process::new(layout());
    let (types, object) = world(&mut process);
    let point = class(
        &mut process,
        &types,
        &Spec {
            name: "Point",
            basicsize: 16,
            ..Spec::default()
        },
        &[object],
    );
    let instance = process.object(VirtualAddress::new(point), 16);
    process.word(point, Field::HeapTypeQualname, instance);

    let function = function_object(&mut process, &types, "f");
    process.word(function, Field::FunctionQualname, function);
    let code = code_object(&mut process, &types, "g", 3);
    process.word(code, Field::CodeName, code);

    for object in [instance, function, code] {
        let slot = value_at(&process, types, object);
        assert!(
            matches!(slot, InterpretedSlot::Unreadable(_)),
            "{object:#x}: {}",
            describe(&slot)
        );
    }
}

#[test]
fn an_instance_whose_dict_lies_past_its_items_is_unreadable_by_its_class() {
    let mut process = Process::new(layout());
    let (types, object) = world(&mut process);
    let gate = class(
        &mut process,
        &types,
        &Spec {
            name: "Gate",
            module: Some("app"),
            basicsize: 24,
            dictoffset: -8,
            ..Spec::default()
        },
        &[object],
    );
    let instance = process.object(VirtualAddress::new(gate), 24);

    match value_at(&process, types, instance) {
        InterpretedSlot::Unreadable(problem) => assert!(
            problem.contains("`app.Gate` keeps its dict past its items"),
            "the problem: {problem}"
        ),
        other => panic!(
            "expected the instance to be unreadable, got {}",
            describe(&other)
        ),
    }
}

#[test]
fn a_static_type_whose_state_is_another_types_is_malformed() {
    let mut process = Process::new(layout());
    let (types, _) = world(&mut process);
    let answer = process.int(types.int, 42);
    let dict = text_dict(&mut process, &types, &[("answer", answer)]);
    let flagged = new_type(&mut process, &types, "Flagged");
    process.word(flagged, Field::TypeFlags, STATIC_BUILTIN);
    process.word(flagged, Field::TypeSubclasses, 1);
    let mro = process.tuple(types.tuple, &[flagged]);
    process.word(flagged, Field::TypeMro, mro);

    let interpreter = process.alloc(128);

    for field in [
        Field::InterpreterStaticTypes,
        Field::InterpreterStaticExtensionTypes,
    ] {
        let state = interpreter + process.offset(field);
        process.memory.write(state, types.int.get(), 8);
        process
            .memory
            .write(state + process.offset(Field::StaticTypeStateDict), dict, 8);
    }
    let runtime = process.alloc(SMALL);
    process.word(runtime, Field::RuntimeInterpretersHead, interpreter);

    let found = with_runtime(
        &process,
        types,
        InspectionLimits::default(),
        None,
        VirtualAddress::new(runtime),
        |values| {
            values.step(
                VirtualAddress::new(flagged),
                InterpretedStep::Attribute("answer"),
            )
        },
    );
    assert!(
        matches!(&found, Err(InterpretedFailure::Unavailable(reason)) if format!("{reason:?}").contains("malformed")),
        "{found:?}"
    );
}

#[test]
fn a_module_whose_dict_cannot_be_read_is_shown_by_its_address() {
    let mut process = Process::new(layout());
    let (types, _) = world(&mut process);
    let unread = process.object(types.module, 32);
    process.word(unread, Field::ModuleDict, 0x10);
    let shown = presented_at(&process, types, unread);
    assert_eq!(
        shown.summary.as_ref(),
        format!("<module object at {unread:#x}>")
    );
    assert!(shown.problem.is_some(), "{shown:?}");
}

#[test]
fn a_class_whose_mro_claims_too_many_items_is_unreadable() {
    for size in [1 << 40, super::HEAP, 1 << 61, i64::MAX.cast_unsigned()] {
        let mut process = Process::new(layout());
        let (types, object) = world(&mut process);
        let point = class(
            &mut process,
            &types,
            &Spec {
                name: "Point",
                module: Some("geom"),
                flags: MANAGED_DICT,
                basicsize: 16,
                keys: &["x"],
                ..Spec::default()
            },
            &[object],
        );
        let x = process.int(types.int, 3);
        let values = tagged_values(&mut process, &[(0, x)]);
        let instance = managed_instance(&mut process, point, 16);
        set_managed(&mut process, instance, values);
        let mro = field_of(&process, point, Field::TypeMro);
        process.word(mro, Field::TupleSize, size);

        assert!(children_of(&process, types, instance, 0..2).is_err());
    }
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig {
        fork: true,
        timeout: 10_000,
        ..proptest::prelude::ProptestConfig::default()
    })]

    /// An instance whose class, values, or attributes memory has damaged
    /// is presented with its attributes or a reason, and as written where
    /// the damage left a word as it was. A damaged size may ask for more
    /// memory than there is, which aborts, so each case runs in a process
    /// of its own.
    #[test]
    fn a_damaged_instance_shows_its_attributes_or_a_reason(
        target in 0..8_usize,
        pointer in crate::test_strategies::hostile_address(vec![super::HEAP]),
        size in crate::test_strategies::u64_edges(),
        as_size in proptest::prelude::any::<bool>(),
    ) {
        let mut process = Process::new(layout());
        let (types, object) = world(&mut process);
        let point = class(
            &mut process,
            &types,
            &Spec {
                name: "Point",
                module: Some("geom"),
                flags: MANAGED_DICT,
                basicsize: 16,
                keys: &["x", "y"],
                ..Spec::default()
            },
            &[object],
        );
        let x = process.int(types.int, 3);
        let y = process.int(types.int, 5);
        let values = tagged_values(&mut process, &[(1, y), (0, x)]);
        let instance = managed_instance(&mut process, point, 16);
        set_managed(&mut process, instance, values);

        let mro = field_of(&process, point, Field::TypeMro);
        let dict = field_of(&process, point, Field::TypeDict);
        let keys = field_of(&process, point, Field::HeapTypeCachedKeys);
        let (at, field) = [
            (point, Field::TypeMro),
            (mro, Field::TupleSize),
            (point, Field::TypeDict),
            (dict, Field::DictUsed),
            (dict, Field::DictKeys),
            (point, Field::HeapTypeCachedKeys),
            (keys, Field::DictKeysNentries),
            (y, Field::ObjectSize),
        ][target];
        let before = field_of(&process, at, field);
        let damage = if as_size { size } else { pointer };
        process.word(at, field, damage);

        let children = children_of(&process, types, instance, 0..2);
        if damage == before {
            proptest::prop_assert_eq!(
                attributes_of(&children.expect("the attributes are read")),
                vec![("y".to_owned(), "5".to_owned()), ("x".to_owned(), "3".to_owned())]
            );
        }
        let _ = value_at(&process, types, instance);
    }
}
