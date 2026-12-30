use std::sync::Arc;

use super::super::code::CodeTable;
use super::super::objects::Reader;
use super::super::values::{Budget, Types, Values};
use super::{Process, UNMAPPED, layout};
use crate::layout::{Constant, Field};
use microscope_core::inspection::InspectionBudget;
use microscope_core::{
    InspectionExhaustion, InspectionLimit, InspectionLimits, VariableUnavailableReason,
    VirtualAddress,
};
use microscope_runtimes::runtime_model::StopMemory;
use microscope_runtimes::runtime_model::{
    InterpretedChild, InterpretedKind, InterpretedLocal, InterpretedSlot, InterpretedValue,
};

const TYPE_SIZE: u64 = 144;

#[derive(Clone, Copy)]
pub(super) struct Table {
    pub(super) kind: Kind,
    pub(super) log2_size: u8,
    pub(super) log2_index_bytes: u8,
}

impl Table {
    pub(super) const fn eight(kind: Kind) -> Self {
        Self {
            kind,
            log2_size: 3,
            log2_index_bytes: 3,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Kind {
    General,
    Unicode,
}

impl Process {
    pub(super) fn c_string(&mut self, text: &str) -> u64 {
        let size = (text.len() as u64 + 1).next_multiple_of(16);
        let address = self.alloc(size);
        self.memory.fill(address, text.as_bytes());
        address
    }

    pub(super) fn type_object(&mut self, name: &str) -> VirtualAddress {
        let object = self.alloc(TYPE_SIZE);
        let name = self.c_string(name);
        self.word(object, Field::TypeName, name);
        self.word(object, Field::ObjectType, self.metatype);
        VirtualAddress::new(object)
    }

    pub(super) fn builtin_types(&mut self) -> Types {
        let class = self.type_object("type");
        self.word(class.get(), Field::ObjectType, class.get());
        self.metatype = class.get();
        Types {
            none: self.type_object("NoneType"),
            bool: self.type_object("bool"),
            int: self.type_object("int"),
            float: self.type_object("float"),
            str: self.type_object("str"),
            bytes: self.type_object("bytes"),
            list: self.type_object("list"),
            tuple: self.type_object("tuple"),
            dict: self.type_object("dict"),
            set: self.type_object("set"),
            frozenset: self.type_object("frozenset"),
            cell: self.type_object("cell"),
            module: self.type_object("module"),
            function: self.type_object("function"),
            builtin: self.type_object("builtin_function_or_method"),
            coroutine: self.type_object("coroutine"),
            generator: self.type_object("generator"),
            code: self.type_object("code"),
            class,
            member: self.type_object("member_descriptor"),
            wrapper: self.type_object("wrapper_descriptor"),
            method: self.type_object("method_descriptor"),
            generic_getattr: VirtualAddress::new(self.alloc(16)),
        }
    }

    pub(super) fn object(&mut self, ty: VirtualAddress, size: u64) -> u64 {
        let object = self.alloc(size);
        self.word(object, Field::ObjectType, ty.get());
        object
    }

    pub(super) fn words(&mut self, at: u64, values: &[u64]) {
        for (index, value) in (0_u64..).zip(values) {
            self.memory.write(at + 8 * index, *value, 8);
        }
    }

    pub(super) fn long_tag(&self, sign: u64, digits: usize) -> u64 {
        let shift = u32::from(self.layout.constant(Constant::LongNonSizeBits));
        sign | ((digits as u64) << shift)
    }

    pub(super) fn long(&mut self, ty: VirtualAddress, tag: u64, digits: &[u32]) -> u64 {
        let size = self.offset(Field::LongDigits) + 4 * (digits.len() as u64);
        let object = self.object(ty, size);
        self.word(object, Field::LongTag, tag);
        let at = object + self.offset(Field::LongDigits);

        for (index, digit) in (0_u64..).zip(digits) {
            self.memory.write(at + 4 * index, u64::from(*digit), 4);
        }
        object
    }

    pub(super) fn int(&mut self, ty: VirtualAddress, value: i128) -> u64 {
        let shift = u32::from(self.layout.constant(Constant::LongShift));
        let mut magnitude = value.unsigned_abs();
        let mut digits = Vec::new();

        while magnitude != 0 {
            let digit = magnitude & ((1 << shift) - 1);
            digits.push(u32::try_from(digit).expect("a digit fits in 32 bits"));
            magnitude >>= shift;
        }

        let sign = if digits.is_empty() {
            1
        } else if value < 0 {
            2
        } else {
            0
        };
        let tag = self.long_tag(sign, digits.len());
        self.long(ty, tag, &digits)
    }

    pub(super) fn str_object(&mut self, ty: VirtualAddress, text: &str) -> u64 {
        let object = self.string(text);
        self.word(object, Field::ObjectType, ty.get());
        object
    }

    pub(super) fn tuple(&mut self, ty: VirtualAddress, items: &[u64]) -> u64 {
        let size = self.offset(Field::TupleItems) + 8 * (items.len() as u64);
        let object = self.object(ty, size);
        self.word(object, Field::TupleSize, items.len() as u64);
        let at = object + self.offset(Field::TupleItems);
        self.words(at, items);
        object
    }

    pub(super) fn list(&mut self, ty: VirtualAddress, items: &[u64]) -> u64 {
        let object = self.object(ty, self.offset(Field::ListItems) + 8);
        self.set_items(object, items);
        object
    }

    fn set_items(&mut self, list: u64, items: &[u64]) {
        let array = if items.is_empty() {
            0
        } else {
            let array = self.alloc(8 * (items.len() as u64));
            self.words(array, items);
            array
        };
        self.word(list, Field::ListSize, items.len() as u64);
        self.word(list, Field::ListItems, array);
    }

    pub(super) fn dict(
        &mut self,
        ty: VirtualAddress,
        table: Table,
        used: u64,
        entries: &[(u64, u64)],
    ) -> u64 {
        let (size_field, key_field, value_field, kind_constant) = entry_fields(table.kind);

        let size = self.offset(size_field);
        let indices = self.offset(Field::DictKeysIndices);
        let slots = 1_u64 << table.log2_index_bytes;
        let keys = self.alloc(indices + slots + size * (entries.len() as u64));
        let kind = u64::from(self.layout.constant(kind_constant));
        self.put(keys, Field::DictKeysLog2Size, u64::from(table.log2_size), 1);
        self.put(
            keys,
            Field::DictKeysLog2IndexBytes,
            u64::from(table.log2_index_bytes),
            1,
        );
        self.put(keys, Field::DictKeysKind, kind, 1);
        self.word(keys, Field::DictKeysNentries, entries.len() as u64);
        let first = keys + indices + slots;

        for (index, (key, value)) in (0_u64..).zip(entries) {
            let entry = first + size * index;
            self.put(entry, key_field, *key, 8);
            self.put(entry, value_field, *value, 8);
        }

        let object = self.object(ty, self.offset(Field::DictKeys) + 8);
        self.word(object, Field::DictUsed, used);
        self.word(object, Field::DictValues, 0);
        self.word(object, Field::DictKeys, keys);
        object
    }

    pub(super) fn hashed_dict(
        &mut self,
        ty: VirtualAddress,
        table: Table,
        entries: &[(u64, u64, i64)],
        deleted: &[usize],
    ) -> u64 {
        let (size_field, key_field, value_field, kind_constant) = entry_fields(table.kind);
        let size = self.offset(size_field);
        let indices = self.offset(Field::DictKeysIndices);
        let slots = 1_u64 << table.log2_index_bytes;
        let width = 1_u64 << (table.log2_index_bytes - table.log2_size);
        let keys = self.alloc(indices + slots + size * (entries.len() as u64));
        let kind = u64::from(self.layout.constant(kind_constant));
        self.put(keys, Field::DictKeysLog2Size, u64::from(table.log2_size), 1);
        self.put(
            keys,
            Field::DictKeysLog2IndexBytes,
            u64::from(table.log2_index_bytes),
            1,
        );
        self.put(keys, Field::DictKeysKind, kind, 1);
        self.word(keys, Field::DictKeysNentries, entries.len() as u64);

        let index_slots = 1_u64 << table.log2_size;
        let mask = index_slots - 1;
        let width_bytes = usize::try_from(width).expect("an index is a few bytes wide");
        let at = |slot: u64| usize::try_from(slot).expect("a slot is within the table");
        let empty = (-1_i64).cast_unsigned();

        for slot in 0..index_slots {
            self.memory
                .write(keys + indices + slot * width, empty, width_bytes);
        }

        let mut taken = vec![false; at(index_slots)];
        let mut placed = Vec::with_capacity(entries.len());

        for (index, (_, _, hash)) in (0_u64..).zip(entries) {
            let mut slot = hash.cast_unsigned() & mask;
            let mut perturb = hash.cast_unsigned();
            while taken[at(slot)] {
                perturb >>= 5;
                slot = slot.wrapping_mul(5).wrapping_add(perturb).wrapping_add(1) & mask;
            }

            taken[at(slot)] = true;
            placed.push(slot);
            self.memory
                .write(keys + indices + slot * width, index, width_bytes);
        }

        for &index in deleted {
            let slot = placed[index];
            self.memory.write(
                keys + indices + slot * width,
                (-2_i64).cast_unsigned(),
                width_bytes,
            );
        }

        let first = keys + indices + slots;

        for (index, (key, value, hash)) in (0_u64..).zip(entries) {
            let entry = first + size * index;
            let live = !deleted.contains(&usize::try_from(index).expect("an entry index fits"));
            let (key, value) = if live { (*key, *value) } else { (0, 0) };
            self.put(entry, key_field, key, 8);
            self.put(entry, value_field, value, 8);

            match table.kind {
                Kind::General => self.put(entry, Field::DictEntryHash, hash.cast_unsigned(), 8),
                Kind::Unicode if live => {
                    self.put(key, Field::UnicodeHash, hash.cast_unsigned(), 8);
                }
                Kind::Unicode => {}
            }
        }

        let object = self.object(ty, self.offset(Field::DictKeys) + 8);
        self.word(
            object,
            Field::DictUsed,
            (entries.len() - deleted.len()) as u64,
        );
        self.word(object, Field::DictValues, 0);
        self.word(object, Field::DictKeys, keys);
        object
    }

    pub(super) fn locals(&mut self, types: &Types, code: u64, names: &[&str], kinds: &[u8]) {
        let name_objects: Vec<u64> = names.iter().map(|name| self.string(name)).collect();
        let tuple = self.tuple(types.tuple, &name_objects);
        let kinds = self.bytes(kinds);
        self.word(code, Field::CodeLocalsplusnames, tuple);
        self.word(code, Field::CodeLocalspluskinds, kinds);
    }
}

fn entry_fields(kind: Kind) -> (Field, Field, Field, Constant) {
    match kind {
        Kind::General => (
            Field::DictEntrySize,
            Field::DictEntryKey,
            Field::DictEntryValue,
            Constant::DictKeysGeneral,
        ),
        Kind::Unicode => (
            Field::DictUnicodeEntrySize,
            Field::DictUnicodeEntryKey,
            Field::DictUnicodeEntryValue,
            Constant::DictKeysUnicode,
        ),
    }
}

pub(super) fn with_values<R>(
    process: &Process,
    types: Types,
    limits: InspectionLimits,
    read: impl FnOnce(&Values<'_, '_>) -> R,
) -> R {
    with_secret(process, types, limits, None, read)
}

pub(super) fn with_secret<R>(
    process: &Process,
    types: Types,
    limits: InspectionLimits,
    secret: Option<VirtualAddress>,
    read: impl FnOnce(&Values<'_, '_>) -> R,
) -> R {
    with_runtime(
        process,
        types,
        limits,
        secret,
        VirtualAddress::new(UNMAPPED),
        read,
    )
}

pub(super) fn with_runtime<R>(
    process: &Process,
    types: Types,
    limits: InspectionLimits,
    secret: Option<VirtualAddress>,
    runtime: VirtualAddress,
    read: impl FnOnce(&Values<'_, '_>) -> R,
) -> R {
    let mut inspection = InspectionBudget::new(limits);
    let budget = Budget::new(&mut inspection);
    let blocks = StopMemory::default();

    let values = Values {
        reader: Reader {
            stop: &process.memory,
            layout: &process.layout,
            charge: Some(&budget),
            blocks: Some(&blocks),
        },
        types,
        budget: &budget,
        secret,
        hashing: std::cell::Cell::new(None),
        runtime,
        classes: std::cell::RefCell::default(),
    };
    read(&values)
}

pub(super) fn value_at(process: &Process, types: Types, address: u64) -> InterpretedSlot {
    with_values(process, types, InspectionLimits::default(), |values| {
        values.value(VirtualAddress::new(address))
    })
}

pub(super) fn read_value(process: &Process, types: Types, address: u64) -> InterpretedValue {
    value_of(value_at(process, types, address))
}

fn value_of(slot: InterpretedSlot) -> InterpretedValue {
    match slot {
        InterpretedSlot::Value(value) => value,
        other => panic!("expected a value, got {other:?}"),
    }
}

pub(super) fn describe(slot: &InterpretedSlot) -> String {
    match slot {
        InterpretedSlot::Value(value) => value.summary.to_string(),
        InterpretedSlot::Number(number) => number.summary.to_string(),
        InterpretedSlot::Unbound => "unbound".to_owned(),
        InterpretedSlot::Limit(_) => "limit".to_owned(),
        InterpretedSlot::Unreadable(problem) => format!("unreadable: {problem}"),
    }
}

pub(super) fn children_of(
    process: &Process,
    types: Types,
    address: u64,
    range: std::ops::Range<u64>,
) -> Result<Vec<InterpretedChild>, Arc<str>> {
    with_values(process, types, InspectionLimits::default(), |values| {
        values.children(VirtualAddress::new(address), &[], range)
    })
}

fn locals_of(process: &Process, types: Types, frame: u64) -> Vec<InterpretedLocal> {
    with_values(process, types, InspectionLimits::default(), |values| {
        let record = values
            .reader
            .record(VirtualAddress::new(frame), Field::FrameSize)
            .expect("the frame is readable");
        let code = record
            .word(Field::FrameExecutable)
            .expect("the frame names its code");
        let mut table = CodeTable::default();
        let code = table
            .code(
                &values.reader,
                VirtualAddress::new(process.code_type),
                VirtualAddress::new(code),
            )
            .expect("the code object is readable");
        values
            .locals(&table, code, &record)
            .expect("the locals are readable")
    })
}

fn local_frame(process: &mut Process, types: &Types, slots: [u64; 5]) -> u64 {
    let code = process.code("f", 1, &[(1, 0)]);
    process.put(code, Field::CodeArgcount, 1, 4);

    process.locals(
        types,
        code,
        &["a", "b", "c", "d", "e"],
        &[0x20, 0x20, 0x30, 0x40, 0x20],
    );
    let frame = process.frame(0, code, process.instruction(code, 0));
    let at = frame + process.offset(Field::FrameLocalsplus);
    process.words(at, &slots);
    frame
}

#[test]
fn an_object_whose_head_cannot_be_read_whole_is_read_by_its_fields() {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    let address = process.int(types.int, 7);
    let end = address + process.offset(Field::LongDigits) + 4;
    process.unmap(end, 64);

    let shown = read_value(&process, types, address);
    assert_eq!(shown.summary.as_ref(), "7");
    assert_eq!(shown.problem, None);
}

#[test]
fn an_int_whose_tag_or_digits_disagree_is_unreadable_as_malformed() {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    let sign_bits_of_three = process.long_tag(3, 1);
    let digit_past_thirty_bits = process.long_tag(0, 1);
    let zero_with_a_digit = process.long_tag(1, 1);
    let cases = [
        process.long(types.int, sign_bits_of_three, &[1]),
        process.long(types.int, digit_past_thirty_bits, &[1 << 30]),
        process.long(types.int, zero_with_a_digit, &[1]),
    ];
    for address in cases {
        let slot = value_at(&process, types, address);
        let expected = format!("the int at {address:#x} is malformed");
        assert_eq!(slot, InterpretedSlot::Unreadable(expected.into()));
    }
}

#[test]
fn a_dict_whose_count_disagrees_with_its_entries_is_malformed() {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    let a = process.str_object(types.str, "a");
    let b = process.str_object(types.str, "b");
    let one = process.int(types.int, 1);
    let two = process.int(types.int, 2);
    let dict = process.dict(
        types.dict,
        Table::eight(Kind::Unicode),
        1,
        &[(a, one), (b, two)],
    );
    let problem = format!("the dict at {dict:#x} is malformed");

    let shown = read_value(&process, types, dict);
    assert_eq!(shown.summary.as_ref(), "{'a': 1, 'b': 2, ...}");
    assert_eq!(shown.kind, InterpretedKind::Map { length: 1 });
    assert_eq!(shown.problem.as_deref(), Some(problem.as_str()));

    let children = children_of(&process, types, dict, 0..1);
    assert_eq!(children.err().as_deref(), Some(problem.as_str()));
}

#[test]
fn a_dict_whose_index_is_smaller_than_its_table_is_unreadable() {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    let a = process.str_object(types.str, "a");
    let one = process.int(types.int, 1);
    let table = Table {
        kind: Kind::Unicode,
        log2_size: 3,
        log2_index_bytes: 2,
    };
    let dict = process.dict(types.dict, table, 1, &[(a, one)]);

    assert_eq!(
        value_at(&process, types, dict),
        InterpretedSlot::Unreadable(format!("the dict at {dict:#x} is malformed").into())
    );
}

#[test]
fn a_list_item_at_unmapped_memory_is_unreadable_in_the_summary_and_the_children() {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    let list = process.list(types.list, &[UNMAPPED]);
    let problem = format!("the memory at {UNMAPPED:#x} is unreadable");

    let shown = read_value(&process, types, list);
    assert_eq!(
        shown.summary.as_ref(),
        format!("[<unreadable object at {UNMAPPED:#x}>]")
    );
    assert_eq!(shown.problem.as_deref(), Some(problem.as_str()));

    let children = children_of(&process, types, list, 0..1).expect("the items are readable");
    match children.as_slice() {
        [InterpretedChild::Element(slot)] => {
            assert_eq!(*slot, InterpretedSlot::Unreadable(problem.into()));
        }
        other => panic!("expected one element, got {other:?}"),
    }
}

#[test]
fn an_element_the_budget_cannot_afford_is_a_limit_and_the_ones_before_it_are_read() {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    process.spread();
    let items: Vec<u64> = (1..=3).map(|value| process.int(types.int, value)).collect();
    let list = process.list(types.list, &items);
    let limits = InspectionLimits {
        memory_reads: 3,
        ..InspectionLimits::default()
    };

    let children = with_values(&process, types, limits, |values| {
        values.children(VirtualAddress::new(list), &[], 0..3)
    })
    .expect("the list's items are read");
    let slots: Vec<&InterpretedSlot> = children
        .iter()
        .map(|child| match child {
            InterpretedChild::Element(slot) => slot,
            InterpretedChild::Entry { .. } | InterpretedChild::Attribute { .. } => {
                panic!("a list has only elements")
            }
        })
        .collect();

    assert_eq!(describe(slots[0]), "1");
    assert!(
        matches!(
            slots[1],
            InterpretedSlot::Limit(exhaustion)
                if exhaustion.resource == InspectionLimit::MemoryReads && exhaustion.limit == 3
        ),
        "the second element: {:?}",
        slots[1]
    );
    assert_eq!(describe(slots[2]), "limit");
}

#[test]
fn a_summary_the_budget_runs_out_in_ends_where_it_ran_out() {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    process.spread();
    let inner: Vec<u64> = (3..=4).map(|value| process.int(types.int, value)).collect();
    let inner = process.list(types.list, &inner);
    let items = [
        process.int(types.int, 1),
        process.int(types.int, 2),
        inner,
        process.int(types.int, 5),
    ];
    let list = process.list(types.list, &items);
    let mapping = process.dict(
        types.dict,
        Table::eight(Kind::General),
        2,
        &[(items[0], items[1]), (items[3], inner)],
    );

    let limits = InspectionLimits {
        memory_reads: 7,
        ..InspectionLimits::default()
    };
    let shown = value_of(with_values(&process, types, limits, |values| {
        values.value(VirtualAddress::new(list))
    }));
    assert_eq!(shown.summary.as_ref(), "[1, 2, ...]");
    let spent = VariableUnavailableReason::InspectionLimit(InspectionExhaustion {
        resource: InspectionLimit::MemoryReads,
        limit: 7,
        used: 7,
        requested: 1,
    })
    .to_string();
    assert_eq!(shown.problem.as_deref(), Some(spent.as_str()));

    let limits = InspectionLimits {
        memory_reads: 5,
        ..InspectionLimits::default()
    };
    let shown = value_of(with_values(&process, types, limits, |values| {
        values.value(VirtualAddress::new(mapping))
    }));
    assert_eq!(shown.summary.as_ref(), "{1: 2, ...}");
}

#[test]
fn a_stack_reference_reads_its_object_and_a_tagged_integer_is_unreadable() {
    let mut process = Process::new(layout());
    process.layout.set_constant(Constant::StackRefs, 1);
    let types = process.builtin_types();
    let five = process.int(types.int, 5);
    let frame = local_frame(&mut process, &types, [five | 1, 1, 0, 0, (5 << 2) | 3]);

    let shown: Vec<(String, String)> = locals_of(&process, types, frame)
        .iter()
        .map(|local| (local.name.to_string(), describe(&local.slot)))
        .collect();
    assert_eq!(
        shown,
        [
            ("a".to_owned(), "5".to_owned()),
            ("b".to_owned(), "unbound".to_owned()),
            ("d".to_owned(), "unbound".to_owned()),
            (
                "e".to_owned(),
                "unreadable: the variable holds a tagged integer, which only the interpreter uses"
                    .to_owned(),
            ),
        ]
    );
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(128))]

    /// Corrupted Python value graphs (pointer cycles, wild pointers, bogus
    /// UTF-8/UCS-2/UCS-4 encodings, truncated reads) against `MemoryStop`
    /// never panic and strictly respect `InspectionLimits::memory_reads`.
    #[test]
    fn corrupted_python_objects_never_panic_and_respect_budget(
        kind in 0u8..6,
        mut_writes in proptest::collection::vec(
            (
                0u64..0x200,
                proptest::prop_oneof![
                    crate::test_strategies::hostile_address(vec![super::HEAP, super::HEAP + 0x80]),
                    crate::test_strategies::u64_edges(),
                ],
            ),
            1..10,
        ),
        payload in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..48),
        unmap_at in proptest::option::of(0u64..0x200),
        read_limit in 1u64..48,
    ) {
        let layout = layout();
        let mut stop = microscope_runtimes::runtime_model::MemoryStop::new();
        stop.bytes(super::HEAP, &vec![0u8; 0x300]);

        let mut next_ty = super::HEAP + 0x200;
        let mut alloc_ty = || {
            let at = next_ty;
            next_ty += 8;
            VirtualAddress::new(at)
        };
        let types = Types {
            none: alloc_ty(),
            bool: alloc_ty(),
            int: alloc_ty(),
            float: alloc_ty(),
            str: alloc_ty(),
            bytes: alloc_ty(),
            list: alloc_ty(),
            tuple: alloc_ty(),
            dict: alloc_ty(),
            set: alloc_ty(),
            frozenset: alloc_ty(),
            cell: alloc_ty(),
            module: alloc_ty(),
            function: alloc_ty(),
            builtin: alloc_ty(),
            coroutine: alloc_ty(),
            generator: alloc_ty(),
            code: alloc_ty(),
            class: alloc_ty(),
            member: alloc_ty(),
            wrapper: alloc_ty(),
            method: alloc_ty(),
            generic_getattr: alloc_ty(),
        };

        let root = super::HEAP;
        let ty = [types.int, types.str, types.list, types.tuple, types.dict, types.set][usize::from(kind)];
        stop.word(root + layout.field(Field::ObjectType).unwrap(), ty.get());
        // Seed a self-cycle for containers and raw payload bytes for strings/ints.
        stop.word(root + 16, 4);
        stop.word(root + 24, root);
        stop.word(root + 32, root + 0x80);
        stop.bytes(root + 40, &payload);
        for (off, val) in mut_writes {
            stop.word(root + (off & !7), val);
        }
        if let Some(cut) = unmap_at {
            stop.bytes.retain(|&addr, _| addr < root + cut);
        }

        let mut inspection = InspectionBudget::new(InspectionLimits {
            memory_reads: read_limit,
            ..InspectionLimits::default()
        });
        let budget = Budget::new(&mut inspection);
        let blocks = StopMemory::default();
        let values = Values {
            reader: Reader {
                stop: &stop,
                layout: &layout,
                charge: Some(&budget),
                blocks: Some(&blocks),
            },
            types,
            budget: &budget,
            secret: None,
            hashing: std::cell::Cell::new(None),
            runtime: VirtualAddress::new(UNMAPPED),
            classes: std::cell::RefCell::default(),
        };
        let _ = values.value(VirtualAddress::new(root));
        let _ = values.children(VirtualAddress::new(root), &[], 0..8);
        proptest::prop_assert!(inspection.usage().memory_reads <= read_limit);
    }

    /// Arbitrary `PyUnicodeObject` state bits (kind 0..8, compact/ascii flags),
    /// lengths (including extreme edges), and bogus UTF-8/UCS-2/UCS-4 bytes
    /// never panic and never exceed the read budget.
    #[test]
    fn bogus_unicode_objects_never_panic_and_stay_bounded(
        state in proptest::prelude::any::<u32>(),
        length in crate::test_strategies::u64_edges(),
        bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..64),
        read_limit in 1u64..32,
    ) {
        let layout = layout();
        let mut stop = microscope_runtimes::runtime_model::MemoryStop::new();
        let root = super::HEAP;
        let str_ty = VirtualAddress::new(super::HEAP + 0x200);
        stop.bytes(root, &vec![0u8; 0x100]);
        stop.word(root + layout.field(Field::ObjectType).unwrap(), str_ty.get());
        stop.word(root + layout.field(Field::UnicodeLength).unwrap(), length);
        stop.write(root + layout.field(Field::UnicodeState).unwrap(), u64::from(state), 4);
        stop.bytes(root + layout.field(Field::UnicodeAsciiSize).unwrap(), &bytes);

        let dummy = VirtualAddress::new(UNMAPPED);
        let types = Types {
            none: dummy,
            bool: dummy,
            int: dummy,
            float: dummy,
            str: str_ty,
            bytes: dummy,
            list: dummy,
            tuple: dummy,
            dict: dummy,
            set: dummy,
            frozenset: dummy,
            cell: dummy,
            module: dummy,
            function: dummy,
            builtin: dummy,
            coroutine: dummy,
            generator: dummy,
            code: dummy,
            class: dummy,
            member: dummy,
            wrapper: dummy,
            method: dummy,
            generic_getattr: dummy,
        };
        let mut inspection = InspectionBudget::new(InspectionLimits {
            memory_reads: read_limit,
            ..InspectionLimits::default()
        });
        let budget = Budget::new(&mut inspection);
        let values = Values {
            reader: Reader {
                stop: &stop,
                layout: &layout,
                charge: Some(&budget),
                blocks: None,
            },
            types,
            budget: &budget,
            secret: None,
            hashing: std::cell::Cell::new(None),
            runtime: dummy,
            classes: std::cell::RefCell::default(),
        };
        let _ = values.value(VirtualAddress::new(root));
        proptest::prop_assert!(inspection.usage().memory_reads <= read_limit);
    }
}

impl Types {
    pub(super) fn images(&self) -> [microscope_core::ImageAddress; 23] {
        [
            self.none,
            self.bool,
            self.int,
            self.float,
            self.str,
            self.bytes,
            self.list,
            self.tuple,
            self.dict,
            self.set,
            self.frozenset,
            self.cell,
            self.module,
            self.function,
            self.builtin,
            self.coroutine,
            self.generator,
            self.code,
            self.class,
            self.member,
            self.wrapper,
            self.method,
            self.generic_getattr,
        ]
        .map(|address| microscope_core::ImageAddress::new(address.get()))
    }
}
