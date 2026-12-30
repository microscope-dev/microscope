use proptest::prelude::*;

use super::super::expressions::{hash_float, hash_int, hash_text};
use super::super::values::Types;
use super::values::{Kind, Table, with_secret};
use super::{Process, layout};
use microscope_core::ExpressionErrorKind as ErrorKind;
use microscope_core::{
    InspectionLimit, InspectionLimits, VariableUnavailableReason, VirtualAddress,
};
use microscope_runtimes::runtime_model::{InterpretedFailure, InterpretedKey, InterpretedStep};

fn code_points(text: &str) -> Vec<u32> {
    text.chars().map(u32::from).collect()
}

fn zero_secret(process: &mut Process) -> VirtualAddress {
    VirtualAddress::new(process.alloc(16))
}

fn text_dict(process: &mut Process, types: &Types, table: Table, entries: &[(&str, u64)]) -> u64 {
    let mut hashed = Vec::with_capacity(entries.len());
    for (text, value) in entries {
        let key = process.str_object(types.str, text);
        hashed.push((key, *value, hash_text((0, 0), &code_points(text))));
    }

    process.hashed_dict(types.dict, table, &hashed, &[])
}

fn item_in(
    process: &Process,
    types: Types,
    secret: Option<VirtualAddress>,
    object: u64,
    key: &InterpretedKey,
) -> Result<VirtualAddress, InterpretedFailure> {
    with_secret(
        process,
        types,
        InspectionLimits::default(),
        secret,
        |values| values.step(VirtualAddress::new(object), InterpretedStep::Item(key)),
    )
}

#[test]
fn a_table_whose_probe_never_meets_an_empty_slot_is_unavailable() {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    let key = process.int(types.int, 1);
    let item = process.int(types.int, 42);
    let dict = process.dict(types.dict, Table::eight(Kind::General), 1, &[(key, item)]);

    assert!(
        matches!(
            item_in(&process, types, None, dict, &InterpretedKey::Int(2)),
            Err(InterpretedFailure::Unavailable(
                VariableUnavailableReason::Interpreted(_)
            ))
        ),
        "the malformed table is unavailable"
    );
}

#[test]
fn a_str_key_in_a_large_table_is_found_by_probing_within_a_small_budget_that_a_scan_exhausts() {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    let secret = zero_secret(&mut process);
    let names: Vec<String> = (0..300).map(|index| format!("key{index}")).collect();
    let items: Vec<u64> = (0..300)
        .map(|index| process.int(types.int, index))
        .collect();
    let entries: Vec<(&str, u64)> = names
        .iter()
        .map(String::as_str)
        .zip(items.iter().copied())
        .collect();
    let table = Table {
        kind: Kind::Unicode,
        log2_size: 9,
        log2_index_bytes: 10,
    };
    let dict = text_dict(&mut process, &types, table, &entries);
    let wanted = InterpretedKey::Text(b"key299".to_vec());
    let limits = InspectionLimits {
        memory_reads: 64,
        ..InspectionLimits::default()
    };

    let found = with_secret(&process, types, limits, Some(secret), |values| {
        values.step(VirtualAddress::new(dict), InterpretedStep::Item(&wanted))
    });
    assert_eq!(found, Ok(VirtualAddress::new(items[299])));

    let scanned = with_secret(&process, types, limits, None, |values| {
        values.step(VirtualAddress::new(dict), InterpretedStep::Item(&wanted))
    });
    assert!(
        matches!(
            scanned,
            Err(InterpretedFailure::Unavailable(
                VariableUnavailableReason::InspectionLimit(exhaustion)
            )) if exhaustion.resource == InspectionLimit::MemoryReads
        ),
        "the scan: {scanned:?}"
    );
}

fn reference_float_hash(value: f64) -> i64 {
    const MODULUS: u128 = (1 << 61) - 1;
    let bits = value.to_bits();
    let biased = i32::try_from((bits >> 52) & 0x7ff).unwrap();
    let fraction = bits & ((1 << 52) - 1);
    let (significand, exponent) = if biased == 0 {
        (fraction, -1074)
    } else {
        (fraction | 1 << 52, biased - 1075)
    };

    let (factor, times) = if exponent >= 0 {
        (2, exponent)
    } else {
        (MODULUS.div_ceil(2), -exponent)
    };
    let mut hash = u128::from(significand) % MODULUS;
    for _ in 0..times {
        hash = hash * factor % MODULUS;
    }

    let hash = i64::try_from(hash).unwrap();
    match if value < 0.0 { -hash } else { hash } {
        -1 => -2,
        hash => hash,
    }
}

fn finite_float() -> impl Strategy<Value = f64> {
    (any::<bool>(), 0_u64..0x7ff, any::<u64>()).prop_map(|(negative, exponent, fraction)| {
        f64::from_bits(u64::from(negative) << 63 | exponent << 52 | fraction & ((1 << 52) - 1))
    })
}

fn integral_float() -> impl Strategy<Value = f64> {
    (-(1_i64 << 53)..=1 << 53, 0..=73_i32).prop_map(|(significand, shift)| {
        #[expect(
            clippy::cast_precision_loss,
            reason = "the significand fits in 53 bits"
        )]
        let significand = significand as f64;
        significand * 2_f64.powi(shift)
    })
}

proptest! {
    #[test]
    fn a_floats_hash_is_its_value_modulo_the_hash_prime(value in finite_float()) {
        prop_assert_eq!(hash_float(value), Some(reference_float_hash(value)), "{:e}", value);
        prop_assert_ne!(hash_float(value), Some(-1));
    }

    #[test]
    fn an_integral_float_hashes_as_its_int(value in integral_float()) {
        #[expect(clippy::cast_possible_truncation, reason = "the value is an integer below 2^127")]
        let int = value as i128;
        prop_assert_eq!(hash_float(value), Some(hash_int(int)), "{:e}", value);
        prop_assert_eq!(hash_float(value), Some(reference_float_hash(value)), "{:e}", value);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Corrupted dict hash tables (bogus log2 sizes, corrupt indices, wild
    /// pointers, truncated keys) never panic and always terminate within budget.
    #[test]
    fn corrupted_dict_probing_terminates_within_budget(
        log2_size in any::<u8>(),
        log2_index_bytes in any::<u8>(),
        dict_kind in any::<u8>(),
        nentries in crate::test_strategies::u64_edges(),
        key_choice in 0u8..3,
        read_limit in 1u64..48,
    ) {
        let mut process = Process::new(layout());
        let types = process.builtin_types();
        let secret = zero_secret(&mut process);
        let k = process.str_object(types.str, "k");
        let v = process.int(types.int, 1);
        let dict = process.dict(types.dict, Table::eight(Kind::Unicode), 1, &[(k, v)]);
        let mut keys_bytes = [0u8; 8];
        let keys_off = dict + process.offset(crate::layout::Field::DictKeys);
        if microscope_runtimes::runtime_model::RuntimeStop::read(
            &process.memory,
            VirtualAddress::new(keys_off),
            &mut keys_bytes,
        ) {
            let keys = u64::from_le_bytes(keys_bytes);
            process.put(keys, crate::layout::Field::DictKeysLog2Size, u64::from(log2_size), 1);
            process.put(keys, crate::layout::Field::DictKeysLog2IndexBytes, u64::from(log2_index_bytes), 1);
            process.put(keys, crate::layout::Field::DictKeysKind, u64::from(dict_kind), 1);
            process.word(keys, crate::layout::Field::DictKeysNentries, nentries);
        }
        let wanted = match key_choice {
            0 => InterpretedKey::Int(1),
            1 => InterpretedKey::Float(f64::NAN),
            _ => InterpretedKey::Text(b"k".to_vec()),
        };
        let limits = InspectionLimits {
            memory_reads: read_limit,
            ..InspectionLimits::default()
        };
        let _ = with_secret(&process, types, limits, Some(secret), |values| {
            values.step(VirtualAddress::new(dict), InterpretedStep::Item(&wanted))
        });
    }
}

fn secret_with_k0(process: &mut Process, k0: u64) -> VirtualAddress {
    let secret = zero_secret(process);
    process.memory.write(secret.get(), k0, 8);
    secret
}

fn int_entry(process: &mut Process, types: &Types, value: i128, item: u64) -> (u64, u64, i64) {
    (process.int(types.int, value), item, hash_int(value))
}

#[test]
fn the_least_float_an_int_key_can_equal_finds_it() {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    let item = process.str_object(types.str, "one");
    let least = process.str_object(types.str, "least");
    let entries = [
        int_entry(&mut process, &types, 1, item),
        int_entry(&mut process, &types, i128::MIN, least),
    ];
    let dict = process.hashed_dict(types.dict, Table::eight(Kind::General), &entries, &[]);

    let key = InterpretedKey::Float(-(2.0_f64.powi(127)));
    assert_eq!(
        item_in(&process, types, None, dict, &key),
        Ok(VirtualAddress::new(least))
    );
}

#[test]
fn a_str_key_is_found_by_scanning_when_the_secret_gives_other_hashes() {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    let secret = secret_with_k0(&mut process, 1);
    let item = process.int(types.int, 42);
    let dict = text_dict(
        &mut process,
        &types,
        Table::eight(Kind::Unicode),
        &[("a", item)],
    );

    let (found, hashing) = with_secret(
        &process,
        types,
        InspectionLimits::default(),
        Some(secret),
        |values| {
            let found = values.step(
                VirtualAddress::new(dict),
                InterpretedStep::Item(&InterpretedKey::Text(b"a".to_vec())),
            );
            (found, values.hashing.get())
        },
    );
    assert_eq!(found, Ok(VirtualAddress::new(item)));
    assert_eq!(hashing, Some(false));
}

#[test]
fn a_nan_key_finds_nothing_by_scanning() {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    let item = process.int(types.int, 42);
    let entries = [int_entry(&mut process, &types, 1, item)];
    let dict = process.hashed_dict(types.dict, Table::eight(Kind::General), &entries, &[]);

    assert!(
        matches!(
            item_in(
                &process,
                types,
                None,
                dict,
                &InterpretedKey::Float(f64::NAN)
            ),
            Err(InterpretedFailure::Refused(ErrorKind::MissingKey, _))
        ),
        "a NaN finds no key"
    );
}
