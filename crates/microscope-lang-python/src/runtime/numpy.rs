//! Direct memory decoding for `numpy.ndarray` (`PyArrayObject` and `PyArray_Descr`).
//!
//! Uses fixed `NumPy` C-ABI offsets relative to the `PyObject` header size to read shape, strides,
//! and native-endian scalar elements without executing Python code.

use std::sync::Arc;

use super::instances::Class;
use super::numpy_extra::{
    DtypeMeta, dtype_display_name, f16_to_f64, format_complex, format_datetime64,
    format_timedelta64, read_dtype_meta,
};
use super::objects::{Head, Problem, malformed};
use super::text;
use super::values::{SUMMARY_DEPTH, SUMMARY_ITEMS, SUMMARY_OBJECTS, Summary, Values, note};
use crate::layout::Field;
use microscope_core::{
    ExpressionErrorKind as ErrorKind, FloatValue, NumberKind, ScalarValue, VirtualAddress,
};
use microscope_runtimes::runtime_model::{
    ArrayElement, InterpretedArray, InterpretedChild, InterpretedComputed, InterpretedFailure,
    InterpretedKey, InterpretedKind, InterpretedNumber, InterpretedSlot, InterpretedStepOutcome,
    InterpretedValue,
};

const DATA: u64 = 0;
const AXES: u64 = 8;
const SHAPE: u64 = 16;
const STRIDES: u64 = 24;
const DTYPE: u64 = 40;
pub(super) const FIELDS: u64 = 48;

const _: () = assert!(DATA + 8 <= AXES && AXES + 4 <= SHAPE);
const _: () = assert!(SHAPE + 8 <= STRIDES && STRIDES + 8 <= DTYPE);
const _: () = assert!(DTYPE + 8 <= FIELDS);

const MAX_AXES: u64 = 64;
const MAX_FIXED_TEXT_BYTES: u64 = 4096;

#[derive(Debug, Clone)]
pub(super) enum Mask {
    None,
    All,
    Array {
        data: VirtualAddress,
        strides: Vec<i64>,
    },
    Unknown,
}

#[derive(Debug, Clone)]
pub(super) struct Array {
    pub(super) data: VirtualAddress,
    pub(super) dtype: VirtualAddress,
    pub(super) shape: Vec<u64>,
    pub(super) strides: Vec<i64>,
    pub(super) element: Element,
    pub(super) mask: Option<Mask>,
}

#[derive(Debug, Clone)]
pub(super) enum Element {
    Read(ArrayElement, &'static str),
    Float16,
    Complex64,
    Complex128,
    Object,
    Bytes { elsize: u64, name: Arc<str> },
    Str { elsize: u64, name: Arc<str> },
    DateTime { unit: i32, num: i32, name: Arc<str> },
    TimeDelta { unit: i32, num: i32, name: Arc<str> },
    Unread(String, &'static str),
}

impl Element {
    pub(super) const fn is_readable(&self) -> bool {
        !matches!(self, Self::Unread(..))
    }

    pub(super) fn dtype_name(&self) -> &str {
        match self {
            Self::Read(_, name) => name,
            Self::Float16 => "float16",
            Self::Complex64 => "complex64",
            Self::Complex128 => "complex128",
            Self::Object => "object",
            Self::Bytes { name, .. }
            | Self::Str { name, .. }
            | Self::DateTime { name, .. }
            | Self::TimeDelta { name, .. } => name,
            Self::Unread(name, _) => name,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum Number {
    Bool(bool),
    Signed(i64),
    Unsigned(u64),
    F32(f32),
    F64(f64),
}

impl Number {
    fn scalar(self) -> ScalarValue {
        match self {
            Self::Bool(value) => ScalarValue::Boolean(value),
            Self::Signed(value) => ScalarValue::Signed(i128::from(value)),
            Self::Unsigned(value) => ScalarValue::Unsigned(u128::from(value)),
            Self::F32(value) => ScalarValue::Floating(FloatValue::Binary32(value.to_bits())),
            Self::F64(value) => ScalarValue::Floating(FloatValue::Binary64(value.to_bits())),
        }
    }

    fn text(self) -> String {
        match self {
            Self::Bool(true) => "True".to_owned(),
            Self::Bool(false) => "False".to_owned(),
            Self::Signed(value) => value.to_string(),
            Self::Unsigned(value) => value.to_string(),
            Self::F32(value) => text::float32(value),
            Self::F64(value) => text::float(value),
        }
    }
}

impl Array {
    pub(super) fn kind(&self) -> InterpretedKind {
        if matches!(self.mask, Some(Mask::Unknown)) {
            return InterpretedKind::Other;
        }
        match self.shape.first() {
            Some(&length) if self.element.is_readable() => InterpretedKind::Sequence { length },
            _ => InterpretedKind::Other,
        }
    }

    pub(super) fn interpreted(&self) -> Option<Arc<InterpretedArray>> {
        if matches!(
            self.mask,
            Some(Mask::All | Mask::Array { .. } | Mask::Unknown)
        ) {
            return None;
        }
        let Element::Read(element, name) = self.element else {
            return None;
        };

        (!self.shape.is_empty()).then(|| {
            Arc::new(InterpretedArray {
                data: self.data,
                shape: self.shape.clone().into(),
                strides: self.strides.clone().into(),
                element,
                element_name: name.into(),
            })
        })
    }

    fn row(&self, index: u64) -> Self {
        debug_assert!(
            self.shape.first().is_some_and(|length| index < *length),
            "row {index} lies past the first axis, of {:?} rows, of the array at virtual {:#x}",
            self.shape.first(),
            self.data,
        );
        debug_assert_eq!(
            self.shape.len(),
            self.strides.len(),
            "the axes and strides of the array at virtual {:#x} differ in count",
            self.data,
        );
        let mask = self.mask.as_ref().map(|mask| match mask {
            Mask::None => Mask::None,
            Mask::All => Mask::All,
            Mask::Unknown => Mask::Unknown,
            Mask::Array { data, strides } => Mask::Array {
                data: offset(*data, index, strides.first().copied().unwrap_or(0)),
                strides: strides.get(1..).unwrap_or_default().to_vec(),
            },
        });
        Self {
            data: offset(self.data, index, self.strides.first().copied().unwrap_or(0)),
            dtype: self.dtype,
            shape: self.shape.get(1..).unwrap_or_default().to_vec(),
            strides: self.strides.get(1..).unwrap_or_default().to_vec(),
            element: self.element.clone(),
            mask,
        }
    }

    fn element_masked(&self, values: &Values<'_, '_>) -> Result<bool, Problem> {
        match &self.mask {
            None | Some(Mask::None) => Ok(false),
            Some(Mask::All | Mask::Unknown) => Ok(true),
            Some(Mask::Array { data, .. }) => Ok(values
                .reader
                .bytes(*data, 1)?
                .first()
                .copied()
                .is_some_and(|byte| byte != 0)),
        }
    }

    pub(super) fn part(&self, part: &[u64]) -> Option<Self> {
        let mut array = self.clone();
        for &index in part {
            if array.shape.first().is_none_or(|length| index >= *length) {
                return None;
            }

            array = array.row(index);
        }

        Some(array)
    }
}

fn offset(data: VirtualAddress, index: u64, stride: i64) -> VirtualAddress {
    let bytes = i64::try_from(index)
        .unwrap_or(i64::MAX)
        .wrapping_mul(stride);
    VirtualAddress::new(data.get().wrapping_add_signed(bytes))
}

fn element(meta: &DtypeMeta) -> Element {
    let endian = |elem: Element, name: &str| {
        if meta.order == b'>' {
            Element::Unread(
                format!("{name} (big-endian)"),
                "microscope reads the elements of arrays in the machine's byte order",
            )
        } else {
            elem
        }
    };
    let num =
        |kind, name: &'static str| endian(Element::Read(ArrayElement::Number(kind), name), name);
    let dt_meta = || meta.dt_unit.unwrap_or((14, 1));
    match meta.type_num {
        0 => endian(Element::Read(ArrayElement::Bool, "bool"), "bool"),
        1 => num(NumberKind::I8, "int8"),
        2 => num(NumberKind::U8, "uint8"),
        3 => num(NumberKind::I16, "int16"),
        4 => num(NumberKind::U16, "uint16"),
        5 => num(NumberKind::I32, "int32"),
        6 => num(NumberKind::U32, "uint32"),
        7 | 9 => num(NumberKind::I64, "int64"),
        8 | 10 => num(NumberKind::U64, "uint64"),
        11 => num(NumberKind::F32, "float32"),
        12 => num(NumberKind::F64, "float64"),
        14 => endian(Element::Complex64, "complex64"),
        15 => endian(Element::Complex128, "complex128"),
        17 => Element::Object,
        18 => Element::Bytes {
            elsize: meta.elsize,
            name: dtype_display_name(meta).into(),
        },
        19 => endian(
            Element::Str {
                elsize: meta.elsize,
                name: dtype_display_name(meta).into(),
            },
            "str",
        ),
        21 => {
            let (unit, mult) = dt_meta();
            endian(
                Element::DateTime {
                    unit,
                    num: mult,
                    name: dtype_display_name(meta).into(),
                },
                "datetime64",
            )
        }
        22 => {
            let (unit, mult) = dt_meta();
            endian(
                Element::TimeDelta {
                    unit,
                    num: mult,
                    name: dtype_display_name(meta).into(),
                },
                "timedelta64",
            )
        }
        23 => endian(Element::Float16, "float16"),
        number => Element::Unread(
            match number {
                13 => "longdouble".to_owned(),
                16 => "clongdouble".to_owned(),
                20 => "void".to_owned(),
                _ => format!("dtype {number}"),
            },
            "microscope does not decode elements of this NumPy dtype",
        ),
    }
}

pub(super) fn array(values: &Values<'_, '_>, head: &Head<'_, '_>) -> Result<Array, Problem> {
    let address = head.address();
    let reader = &values.reader;
    let header = reader.offset(Field::ObjectSize)?;
    let bad = || malformed(address, "numpy array");
    let word = |at: u64| head.bytes(address.wrapping_add(header + at), 8);
    let le = |bytes: Vec<u8>| -> Result<u64, Problem> {
        Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| bad())?))
    };

    let data = VirtualAddress::new(le(word(DATA)?)?);
    let axes = head.bytes(address.wrapping_add(header + AXES), 4)?;
    let axes = u32::from_le_bytes(axes.try_into().map_err(|_| bad())?);
    let axes = u64::from(axes);
    if axes > MAX_AXES {
        return Err(bad());
    }

    let numbers = |pointer: u64| -> Result<Vec<i64>, Problem> {
        if axes == 0 {
            return Ok(Vec::new());
        }

        Ok(reader
            .bytes(VirtualAddress::new(pointer), axes * 8)?
            .as_chunks::<8>()
            .0
            .iter()
            .map(|number| i64::from_le_bytes(*number))
            .collect())
    };
    let shape = numbers(le(word(SHAPE)?)?)?
        .into_iter()
        .map(|length| u64::try_from(length).map_err(|_| bad()))
        .collect::<Result<Vec<u64>, Problem>>()?;
    let strides = numbers(le(word(STRIDES)?)?)?;
    if shape
        .iter()
        .try_fold(1_u64, |count, length| count.checked_mul(*length))
        .is_none()
    {
        return Err(bad());
    }

    let dtype = VirtualAddress::new(le(word(DTYPE)?)?);
    let meta = read_dtype_meta(values, dtype)?;

    debug_assert_eq!(
        shape.len() as u64,
        axes,
        "the shape read of the array at virtual {address:#x} is not its axes'",
    );
    debug_assert_eq!(
        strides.len() as u64,
        axes,
        "the strides read of the array at virtual {address:#x} are not its axes'",
    );
    Ok(Array {
        data,
        dtype,
        shape,
        strides,
        element: element(&meta),
        mask: None,
    })
}

pub(super) fn read_mask(
    values: &Values<'_, '_>,
    address: VirtualAddress,
    class: &Class,
    array: &Array,
) -> Result<Mask, Problem> {
    let Some(dict) = values.instance_dict(address, class)? else {
        return Ok(Mask::Unknown);
    };
    let found = values
        .lookup(
            dict,
            &microscope_runtimes::runtime_model::InterpretedKey::Text(b"_mask".to_vec()),
        )
        .map_err(super::instances::problem)?;
    let Some(mask_addr) = found else {
        return Ok(Mask::Unknown);
    };

    let object = values.object(mask_addr)?;
    let mask_array = match object {
        super::values::Object::Bool(false)
        | super::values::Object::Library {
            value: super::library::Library::NumpyScalar(super::numpy_extra::Scalar::Bool(false)),
            ..
        } => return Ok(Mask::None),
        super::values::Object::Bool(true)
        | super::values::Object::Library {
            value: super::library::Library::NumpyScalar(super::numpy_extra::Scalar::Bool(true)),
            ..
        } => return Ok(Mask::All),
        super::values::Object::Instance {
            class: mask_class,
            base: None,
        } if mask_class.module.as_deref() == Some("numpy")
            && matches!(&*mask_class.name, "bool" | "bool_") =>
        {
            let offset = values.reader.offset(Field::ObjectSize)?;
            let byte = values
                .reader
                .bytes(mask_addr.wrapping_add(offset), 1)?
                .first()
                .copied()
                .unwrap_or(0);
            return Ok(if byte == 0 { Mask::None } else { Mask::All });
        }
        super::values::Object::Library {
            value: super::library::Library::Array(mask_array),
            ..
        } => Some(mask_array),
        super::values::Object::Instance {
            base: Some(base), ..
        } => match *base {
            super::values::Object::Library {
                value: super::library::Library::Array(mask_array),
                ..
            } => Some(mask_array),
            _ => None,
        },
        _ => None,
    };

    match mask_array {
        Some(mask_array)
            if matches!(mask_array.element, Element::Read(ArrayElement::Bool, _))
                && mask_array.shape == array.shape =>
        {
            Ok(Mask::Array {
                data: mask_array.data,
                strides: mask_array.strides,
            })
        }
        _ => Ok(Mask::Unknown),
    }
}

fn number(
    values: &Values<'_, '_>,
    at: VirtualAddress,
    element: ArrayElement,
) -> Result<Number, Problem> {
    let size = match element {
        ArrayElement::Bool => 1,
        ArrayElement::Number(kind) => kind.size(),
    };
    debug_assert!(
        (1..=8).contains(&size),
        "an element at virtual {at:#x} is {size} bytes, not a word or less",
    );
    let bytes = values.reader.bytes(at, size)?;
    let mut word = [0; 8];
    word.get_mut(..bytes.len())
        .ok_or_else(|| malformed(at, "number"))?
        .copy_from_slice(&bytes);
    let bits = u64::from_le_bytes(word);

    let signed = |width: u64| {
        let shift = 64 - width * 8;
        Number::Signed((bits << shift).cast_signed() >> shift)
    };

    Ok(match element {
        ArrayElement::Bool => Number::Bool(bits != 0),
        ArrayElement::Number(
            kind @ (NumberKind::I8 | NumberKind::I16 | NumberKind::I32 | NumberKind::I64),
        ) => signed(kind.size()),
        ArrayElement::Number(
            NumberKind::U8 | NumberKind::U16 | NumberKind::U32 | NumberKind::U64,
        ) => Number::Unsigned(bits),
        ArrayElement::Number(NumberKind::F32) => Number::F32(f32::from_bits(
            u32::try_from(bits).map_err(|_| malformed(at, "number"))?,
        )),
        ArrayElement::Number(NumberKind::F64) => Number::F64(f64::from_bits(bits)),
    })
}

fn shape_text(shape: &[u64]) -> String {
    let shape: Vec<String> = shape.iter().map(u64::to_string).collect();
    match shape.as_slice() {
        [one] => format!("({one},)"),
        shape => format!("({})", shape.join(", ")),
    }
}

pub(super) fn array_text(values: &Values<'_, '_>, array: &Array, summary: &mut Summary) -> String {
    if matches!(array.mask, Some(Mask::Unknown)) {
        return format!(
            "<masked_array of shape {}, dtype {}>",
            shape_text(&array.shape),
            array.element.dtype_name()
        );
    }

    if let Element::Unread(ref name, why) = array.element {
        note(summary, why.to_owned());
        let prefix = if array.mask.is_some() {
            "masked_array"
        } else {
            "numpy.ndarray"
        };
        return format!(
            "<{prefix} of shape {}, dtype {name}>",
            shape_text(&array.shape)
        );
    }

    let prefix = if array.mask.is_some() {
        "masked_array"
    } else {
        "array"
    };
    let name = array.element.dtype_name();
    if array.shape.contains(&0) {
        return format!(
            "{prefix}([], shape={}, dtype={name})",
            shape_text(&array.shape)
        );
    }
    let elements = nested(values, array, 0, summary);
    format!("{prefix}({elements}, dtype={name})")
}

fn nested(values: &Values<'_, '_>, array: &Array, depth: usize, summary: &mut Summary) -> String {
    let Some(&length) = array.shape.first() else {
        match array.element_masked(values) {
            Ok(true) => {
                summary.objects += 1;
                return "--".to_owned();
            }
            Ok(false) => return element_text(values, array.data, &array.element, depth, summary),
            Err(problem) => {
                note(summary, problem.to_string());
                return "...".to_owned();
            }
        }
    };

    if depth >= SUMMARY_DEPTH {
        note(
            summary,
            format!("a summary nests {SUMMARY_DEPTH} containers deep"),
        );
        return "...".to_owned();
    }

    summary.objects += 1;
    let shown = length.min(SUMMARY_ITEMS);
    let mut texts = Vec::new();
    for index in 0..shown {
        if summary.objects >= SUMMARY_OBJECTS || values.budget.exhaustion().is_some() {
            note(
                summary,
                format!("a summary shows {SUMMARY_OBJECTS} objects"),
            );
            texts.push("...".to_owned());
            return format!("[{}]", texts.join(", "));
        }

        texts.push(nested(values, &array.row(index), depth + 1, summary));
    }

    if shown < length {
        note(
            summary,
            format!("a summary shows {SUMMARY_ITEMS} items of each container"),
        );
        texts.push("...".to_owned());
    }

    format!("[{}]", texts.join(", "))
}

fn read_fixed_bytes(
    values: &Values<'_, '_>,
    at: VirtualAddress,
    elsize: u64,
) -> Result<(Vec<u8>, bool), Problem> {
    let take = elsize.min(MAX_FIXED_TEXT_BYTES);
    let mut bytes = values.reader.bytes(at, take)?;
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    Ok((bytes, take < elsize))
}

fn read_fixed_str(
    values: &Values<'_, '_>,
    at: VirtualAddress,
    elsize: u64,
) -> Result<(Vec<u32>, bool), Problem> {
    let chars = elsize / 4;
    let take_chars = chars.min(MAX_FIXED_TEXT_BYTES / 4);
    let bytes = values.reader.bytes(at, take_chars * 4)?;
    let mut points: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| u32::from_le_bytes(*chunk))
        .collect();
    while points.last() == Some(&0) {
        points.pop();
    }
    Ok((points, take_chars < chars))
}

fn element_text(
    values: &Values<'_, '_>,
    at: VirtualAddress,
    element: &Element,
    depth: usize,
    summary: &mut Summary,
) -> String {
    summary.objects += 1;
    let failed = |summary: &mut Summary, problem: Problem| {
        note(summary, problem.to_string());
        "...".to_owned()
    };
    match element {
        Element::Read(elem, _) => match number(values, at, *elem) {
            Ok(number) => number.text(),
            Err(problem) => failed(summary, problem),
        },
        Element::Float16 => match values.reader.bytes(at, 2) {
            Ok(bytes) => bytes.try_into().map_or_else(
                |_| "...".to_owned(),
                |chunk| text::float(f16_to_f64(u16::from_le_bytes(chunk))),
            ),
            Err(problem) => failed(summary, problem),
        },
        Element::Complex64 => match values.reader.bytes(at, 8) {
            Ok(bytes) => {
                let (r, i) = bytes.split_at(4);
                match (r.try_into(), i.try_into()) {
                    (Ok(r), Ok(i)) => format_complex(
                        f64::from(f32::from_le_bytes(r)),
                        f64::from(f32::from_le_bytes(i)),
                    ),
                    _ => "...".to_owned(),
                }
            }
            Err(problem) => failed(summary, problem),
        },
        Element::Complex128 => match values.reader.bytes(at, 16) {
            Ok(bytes) => {
                let (r, i) = bytes.split_at(8);
                match (r.try_into(), i.try_into()) {
                    (Ok(r), Ok(i)) => format_complex(f64::from_le_bytes(r), f64::from_le_bytes(i)),
                    _ => "...".to_owned(),
                }
            }
            Err(problem) => failed(summary, problem),
        },
        Element::Object => match values.reader.word(at) {
            Ok(0) => "None".to_owned(),
            Ok(ptr) => values.item_text(VirtualAddress::new(ptr), depth + 1, summary),
            Err(problem) => failed(summary, problem),
        },
        Element::Bytes { elsize, .. } => match read_fixed_bytes(values, at, *elsize) {
            Ok((bytes, truncated)) => {
                let mut out = text::bytes(&bytes);
                if truncated {
                    out.push_str("...");
                }
                out
            }
            Err(problem) => failed(summary, problem),
        },
        Element::Str { elsize, .. } => match read_fixed_str(values, at, *elsize) {
            Ok((points, truncated)) => {
                let mut out = text::string(&points);
                if truncated {
                    out.push_str("...");
                }
                out
            }
            Err(problem) => failed(summary, problem),
        },
        Element::DateTime { unit, num, .. } => match values.reader.bytes(at, 8) {
            Ok(bytes) => bytes.try_into().map_or_else(
                |_| "...".to_owned(),
                |chunk| format_datetime64(i64::from_le_bytes(chunk), *unit, *num),
            ),
            Err(problem) => failed(summary, problem),
        },
        Element::TimeDelta { unit, num, .. } => match values.reader.bytes(at, 8) {
            Ok(bytes) => bytes.try_into().map_or_else(
                |_| "...".to_owned(),
                |chunk| format_timedelta64(i64::from_le_bytes(chunk), *unit, *num),
            ),
            Err(problem) => failed(summary, problem),
        },
        Element::Unread(..) => "...".to_owned(),
    }
}

fn read_fixed_le<const N: usize>(
    values: &Values<'_, '_>,
    at: VirtualAddress,
    label: &str,
) -> Result<[u8; N], Problem> {
    let bytes = values.reader.bytes(at, N as u64)?;
    bytes.try_into().map_err(|_| malformed(at, label))
}

fn scalar_slot(
    values: &Values<'_, '_>,
    (object, class): (VirtualAddress, &Class),
    row: &Array,
) -> InterpretedSlot {
    let make =
        |module: &str, address: Option<VirtualAddress>, type_name: &str, kind, summary: String| {
            InterpretedSlot::Value(InterpretedValue {
                object: super::handle(object),
                address,
                class: super::handle(class.address),
                module: Some(module.into()),
                type_name: type_name.into(),
                kind,
                attributes: 0,
                summary: summary.into(),
                detail: None,
                problem: None,
                part: Arc::from([]),
                array: None,
            })
        };
    match row.element_masked(values) {
        Ok(true) => {
            return make(
                "numpy.ma",
                None,
                "MaskedConstant",
                InterpretedKind::Other,
                "--".to_owned(),
            );
        }
        Err(problem) => return values.failed(problem),
        Ok(false) => {}
    }

    let make_np = |type_name: &str, kind: InterpretedKind, summary: String| {
        make("numpy", Some(row.data), type_name, kind, summary)
    };
    match &row.element {
        Element::Read(element, name) => match number(values, row.data, *element) {
            Ok(number) => InterpretedSlot::Number(InterpretedNumber {
                address: row.data,
                summary: number.text().into(),
                value: number.scalar(),
                element: *element,
                module: Some("numpy".into()),
                type_name: (*name).into(),
            }),
            Err(problem) => values.failed(problem),
        },
        Element::Float16 => match read_fixed_le::<2>(values, row.data, "float16") {
            Ok(chunk) => {
                let v = f16_to_f64(u16::from_le_bytes(chunk));
                make_np("float16", InterpretedKind::Float(v), text::float(v))
            }
            Err(problem) => values.failed(problem),
        },
        Element::Complex64 | Element::Complex128 => {
            let mut summary = Summary::default();
            let text = element_text(values, row.data, &row.element, 0, &mut summary);
            make_np(row.element.dtype_name(), InterpretedKind::Other, text)
        }
        Element::Object => match values.reader.word(row.data) {
            Ok(0) => make_np("NoneType", InterpretedKind::Nothing, "None".to_owned()),
            Ok(ptr) => values.value(VirtualAddress::new(ptr)),
            Err(problem) => values.failed(problem),
        },
        Element::Bytes { elsize, .. } => match read_fixed_bytes(values, row.data, *elsize) {
            Ok((bytes, _)) => make_np("bytes_", InterpretedKind::Bytes, text::bytes(&bytes)),
            Err(problem) => values.failed(problem),
        },
        Element::Str { elsize, .. } => match read_fixed_str(values, row.data, *elsize) {
            Ok((points, _)) => make_np("str_", InterpretedKind::Text, text::string(&points)),
            Err(problem) => values.failed(problem),
        },
        Element::DateTime { unit, num, .. } => {
            match read_fixed_le::<8>(values, row.data, "datetime64") {
                Ok(chunk) => make_np(
                    "datetime64",
                    InterpretedKind::Other,
                    format_datetime64(i64::from_le_bytes(chunk), *unit, *num),
                ),
                Err(problem) => values.failed(problem),
            }
        }
        Element::TimeDelta { unit, num, .. } => {
            match read_fixed_le::<8>(values, row.data, "timedelta64") {
                Ok(chunk) => make_np(
                    "timedelta64",
                    InterpretedKind::Other,
                    format_timedelta64(i64::from_le_bytes(chunk), *unit, *num),
                ),
                Err(problem) => values.failed(problem),
            }
        }
        Element::Unread(_, why) => values.failed((*why).into()),
    }
}

pub(super) fn array_slice_slot(
    values: &Values<'_, '_>,
    (object, class): (VirtualAddress, &Class),
    array: &Array,
    part: &[u64],
) -> InterpretedSlot {
    let Some(slice) = array.part(part) else {
        return values.failed(malformed(object, "numpy array"));
    };
    let mut summary = Summary {
        objects: 1,
        within: vec![object],
        problem: None,
    };
    let text = array_text(values, &slice, &mut summary);
    InterpretedSlot::Value(InterpretedValue {
        object: super::handle(object),
        address: Some(object),
        class: super::handle(class.address),
        module: class.module.clone(),
        type_name: Arc::clone(&class.name),
        kind: slice.kind(),
        attributes: 0,
        summary: text.into(),
        detail: None,
        problem: summary.problem,
        part: part.into(),
        array: slice.interpreted(),
    })
}

pub(super) fn array_attribute(
    array: &Array,
    part: &[u64],
    name: &str,
) -> Option<Result<InterpretedStepOutcome, InterpretedFailure>> {
    let slice = array.part(part)?;
    match name {
        "shape" => {
            let dims: Vec<InterpretedComputed> = slice
                .shape
                .iter()
                .map(|&d| InterpretedComputed::Int(i128::from(d)))
                .collect();
            Some(Ok(InterpretedStepOutcome::Computed(
                InterpretedComputed::Tuple(dims.into()),
            )))
        }
        "ndim" => Some(Ok(InterpretedStepOutcome::Computed(
            InterpretedComputed::Int(slice.shape.len() as i128),
        ))),
        "size" => {
            let total = slice
                .shape
                .iter()
                .try_fold(1_u64, |acc, &d| acc.checked_mul(d))
                .unwrap_or(u64::MAX);
            Some(Ok(InterpretedStepOutcome::Computed(
                InterpretedComputed::Int(i128::from(total)),
            )))
        }
        "dtype" => Some(Ok(InterpretedStepOutcome::Object(super::handle(
            slice.dtype,
        )))),
        _ => None,
    }
}

pub(super) fn array_index(
    values: &Values<'_, '_>,
    object: VirtualAddress,
    array: &Array,
    part: &[u64],
    indices: &[i128],
) -> Result<InterpretedStepOutcome, InterpretedFailure> {
    let refused = |kind, msg: String| InterpretedFailure::Refused(kind, msg.into());
    let Some(mut slice) = array.part(part) else {
        return Err(values.unavailable(malformed(object, "numpy array")));
    };
    if indices.len() > slice.shape.len() {
        return Err(refused(
            ErrorKind::Bounds,
            format!(
                "too many indices for array: array is {}-dimensional, but {} were indexed",
                slice.shape.len(),
                indices.len()
            ),
        ));
    }

    let mut new_part = part.to_vec();
    for (axis, &raw) in indices.iter().enumerate() {
        let Some(&len) = slice.shape.first() else {
            return Err(refused(
                ErrorKind::Bounds,
                "too many indices for 0-d array".to_owned(),
            ));
        };
        let normalized = if raw < 0 { i128::from(len) + raw } else { raw };
        let Ok(pos) = u64::try_from(normalized) else {
            return Err(refused(
                ErrorKind::Bounds,
                format!("index {raw} is out of bounds for axis {axis} with size {len}"),
            ));
        };
        if pos >= len {
            return Err(refused(
                ErrorKind::Bounds,
                format!("index {raw} is out of bounds for axis {axis} with size {len}"),
            ));
        }
        slice = slice.row(pos);
        new_part.push(pos);
    }

    if !slice.shape.is_empty() {
        return Ok(InterpretedStepOutcome::Computed(
            InterpretedComputed::ArraySlice {
                object: super::handle(object),
                part: new_part.into(),
            },
        ));
    }

    match slice.element_masked(values) {
        Ok(true) => {
            return Ok(InterpretedStepOutcome::Computed(
                InterpretedComputed::Other {
                    module: Some("numpy.ma".into()),
                    type_name: "MaskedConstant".into(),
                    summary: "--".into(),
                },
            ));
        }
        Err(problem) => return Err(values.unavailable(problem)),
        Ok(false) => {}
    }

    array_scalar_outcome(values, &slice)
}

fn array_scalar_outcome(
    values: &Values<'_, '_>,
    slice: &Array,
) -> Result<InterpretedStepOutcome, InterpretedFailure> {
    let computed_other = |module: &str, type_name: &str, summary: String| {
        Ok(InterpretedStepOutcome::Computed(
            InterpretedComputed::Other {
                module: Some(module.into()),
                type_name: type_name.into(),
                summary: summary.into(),
            },
        ))
    };
    let map_err = |problem| values.unavailable(problem);
    match &slice.element {
        Element::Read(elem, name) => {
            let num = number(values, slice.data, *elem).map_err(map_err)?;
            Ok(InterpretedStepOutcome::Computed(
                InterpretedComputed::Number(InterpretedNumber {
                    address: slice.data,
                    value: num.scalar(),
                    element: *elem,
                    module: Some("numpy".into()),
                    type_name: (*name).into(),
                    summary: num.text().into(),
                }),
            ))
        }
        Element::Float16 => {
            let chunk = read_fixed_le::<2>(values, slice.data, "float16").map_err(map_err)?;
            Ok(InterpretedStepOutcome::Computed(
                InterpretedComputed::Float(f16_to_f64(u16::from_le_bytes(chunk))),
            ))
        }
        Element::Complex64 | Element::Complex128 => {
            let mut summary = Summary::default();
            let text = element_text(values, slice.data, &slice.element, 0, &mut summary);
            computed_other("numpy", slice.element.dtype_name(), text)
        }
        Element::Object => match values.reader.word(slice.data).map_err(map_err)? {
            0 => computed_other("builtins", "NoneType", "None".to_owned()),
            ptr => Ok(InterpretedStepOutcome::Object(super::handle(
                VirtualAddress::new(ptr),
            ))),
        },
        Element::Bytes { elsize, .. } => {
            let (bytes, _) = read_fixed_bytes(values, slice.data, *elsize).map_err(map_err)?;
            Ok(InterpretedStepOutcome::Computed(
                InterpretedComputed::Bytes(bytes.into()),
            ))
        }
        Element::Str { elsize, .. } => {
            let (points, _) = read_fixed_str(values, slice.data, *elsize).map_err(map_err)?;
            let text: String = points
                .into_iter()
                .map(|cp| char::from_u32(cp).unwrap_or('\u{FFFD}'))
                .collect();
            Ok(InterpretedStepOutcome::Computed(InterpretedComputed::Text(
                text.into(),
            )))
        }
        Element::DateTime { unit, num, .. } => {
            let chunk = read_fixed_le::<8>(values, slice.data, "datetime64").map_err(map_err)?;
            computed_other(
                "numpy",
                "datetime64",
                format_datetime64(i64::from_le_bytes(chunk), *unit, *num),
            )
        }
        Element::TimeDelta { unit, num, .. } => {
            let chunk = read_fixed_le::<8>(values, slice.data, "timedelta64").map_err(map_err)?;
            computed_other(
                "numpy",
                "timedelta64",
                format_timedelta64(i64::from_le_bytes(chunk), *unit, *num),
            )
        }
        Element::Unread(_, why) => Err(InterpretedFailure::Refused(
            ErrorKind::Unsupported,
            (*why).into(),
        )),
    }
}

pub(super) fn array_index_key(key: &InterpretedKey) -> Result<Vec<i128>, InterpretedFailure> {
    let as_int = |k: &InterpretedKey| match k {
        InterpretedKey::Int(v) => Ok(*v),
        InterpretedKey::Bool(v) => Ok(i128::from(*v)),
        _ => Err(InterpretedFailure::Refused(
            ErrorKind::Type,
            "NumPy array indices must be integers or tuples of integers".into(),
        )),
    };
    match key {
        InterpretedKey::Tuple(items) => items.iter().map(as_int).collect(),
        other => Ok(vec![as_int(other)?]),
    }
}

pub(super) fn array_children(
    values: &Values<'_, '_>,
    (object, class): (VirtualAddress, &Class),
    array: &Array,
    part: &[u64],
    range: std::ops::Range<u64>,
) -> Result<Vec<InterpretedChild>, Problem> {
    if matches!(array.mask, Some(Mask::Unknown)) {
        return Err(format!("the masked array at {object:#x} has an unread mask").into());
    }
    let array = array
        .part(part)
        .ok_or_else(|| malformed(object, "numpy array"))?;
    let Some(&length) = array.shape.first() else {
        return Err(format!("the object at {object:#x} holds no items").into());
    };
    if !array.element.is_readable() {
        return Err(format!("the object at {object:#x} holds no items").into());
    }

    let end = range.end.min(length);
    let start = range.start.min(end);
    let mut children = Vec::new();

    for index in start..end {
        let row = array.row(index);
        let slot = if row.shape.is_empty() {
            scalar_slot(values, (object, class), &row)
        } else {
            let mut summary = Summary {
                objects: 1,
                within: vec![object],
                problem: None,
            };
            let text = array_text(values, &row, &mut summary);
            InterpretedSlot::Value(InterpretedValue {
                object: super::handle(object),
                address: Some(object),
                class: super::handle(class.address),
                module: class.module.clone(),
                type_name: Arc::clone(&class.name),
                kind: row.kind(),
                attributes: 0,
                summary: text.into(),
                detail: None,
                problem: summary.problem,
                part: part.iter().copied().chain([index]).collect(),
                array: row.interpreted(),
            })
        };

        children.push(InterpretedChild::Element(slot));
    }

    debug_assert_eq!(
        children.len() as u64,
        end - start,
        "the elements of the array at virtual {object:#x} are not its {start}..{end}",
    );
    Ok(children)
}
