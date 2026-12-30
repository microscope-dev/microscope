use super::super::values::Types;
use super::values::{read_value, with_values};
use super::{Process, layout};
use crate::layout::Field;
use microscope_core::{InspectionLimits, VirtualAddress};

const INT32: i32 = 5;
const FLOAT64: i32 = 12;

const ARRAY_FIELDS: u64 = 80;

struct Spec<'a> {
    data: &'a [u8],

    first: u64,
    shape: &'a [i64],
    strides: &'a [i64],
    number: i32,
    order: u8,
}

impl<'a> Spec<'a> {
    const fn new(data: &'a [u8], shape: &'a [i64], strides: &'a [i64], number: i32) -> Self {
        Self {
            data,
            first: 0,
            shape,
            strides,
            number,
            order: b'=',
        }
    }
}

fn numpy_world(fields: u64) -> (Process, Types, VirtualAddress) {
    let mut process = Process::new(layout());
    let types = process.builtin_types();
    let ty = process.type_object("numpy.ndarray");
    let size = process.offset(Field::ObjectSize) + fields;
    process.word(ty.get(), Field::TypeBasicsize, size);
    (process, types, ty)
}

fn array(process: &mut Process, ty: VirtualAddress, spec: &Spec<'_>) -> u64 {
    let header = process.offset(Field::ObjectSize);
    let data = process.alloc((spec.data.len() as u64).max(8));
    process.memory.fill(data, spec.data);
    let words = |process: &mut Process, values: &[i64]| {
        let at = process.alloc((8 * values.len() as u64).max(8));
        let values: Vec<u64> = values.iter().map(|value| value.cast_unsigned()).collect();
        process.words(at, &values);
        at
    };
    let shape = words(process, spec.shape);
    let strides = words(process, spec.strides);

    let dtype = process.alloc(header + 16);
    process
        .memory
        .write(dtype + header + 10, u64::from(spec.order), 1);
    process.memory.write(
        dtype + header + 12,
        u64::from(spec.number.cast_unsigned()),
        4,
    );

    let object = process.object(ty, header + ARRAY_FIELDS);
    process.memory.write(object + header, data + spec.first, 8);
    process
        .memory
        .write(object + header + 8, spec.shape.len() as u64, 4);
    process.memory.write(object + header + 16, shape, 8);
    process.memory.write(object + header + 24, strides, 8);
    process.memory.write(object + header + 40, dtype, 8);
    object
}

fn bytes_of<const N: usize>(values: impl IntoIterator<Item = [u8; N]>) -> Vec<u8> {
    values.into_iter().flatten().collect()
}

#[test]
fn a_part_past_an_arrays_shape_is_no_part_of_it() {
    let (mut process, types, ty) = numpy_world(ARRAY_FIELDS);
    let data = bytes_of((0_i32..6).map(i32::to_le_bytes));
    let object = array(
        &mut process,
        ty,
        &Spec::new(&data, &[2, 3], &[12, 4], INT32),
    );
    let past = with_values(&process, types, InspectionLimits::default(), |values| {
        values.children(VirtualAddress::new(object), &[2], 0..1)
    });
    assert!(past.is_err(), "row 2 of 2: {past:?}");
}

#[test]
fn a_type_of_numpys_name_too_small_for_its_fields_is_no_array() {
    let (mut process, types, ty) = numpy_world(16);
    let data = [0; 8];
    let object = array(&mut process, ty, &Spec::new(&data, &[1], &[8], FLOAT64));
    assert_eq!(
        &*read_value(&process, types, object).summary,
        format!("<numpy.ndarray object at {object:#x}>")
    );
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(128))]

    /// Corrupted ndarray headers (arbitrary ndim, shape/stride values, dtype
    /// numbers, or wild data pointers) never panic and stay within budget.
    #[test]
    fn corrupted_ndarray_headers_never_panic(
        ndim in proptest::prelude::any::<u32>(),
        shape in proptest::collection::vec(proptest::prelude::any::<i64>(), 0..4),
        strides in proptest::collection::vec(proptest::prelude::any::<i64>(), 0..4),
        dtype_num in proptest::prelude::any::<i32>(),
        data_ptr in crate::test_strategies::hostile_address(vec![super::HEAP]),
    ) {
        let (mut process, types, ty) = numpy_world(ARRAY_FIELDS);
        let data = [0u8; 16];
        let object = array(&mut process, ty, &Spec::new(&data, &shape, &strides, dtype_num));
        let header = process.offset(Field::ObjectSize);
        process.memory.write(object + header, data_ptr, 8);
        process.memory.write(object + header + 8, u64::from(ndim), 4);
        let limits = InspectionLimits {
            memory_reads: 32,
            ..InspectionLimits::default()
        };
        with_values(&process, types, limits, |values| {
            let _ = values.value(VirtualAddress::new(object));
            let _ = values.children(VirtualAddress::new(object), &[], 0..4);
        });
    }
}
