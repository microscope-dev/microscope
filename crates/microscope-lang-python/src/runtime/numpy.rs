//! Direct memory decoding for `numpy.ndarray` (`PyArrayObject` and `PyArray_Descr`).
//!
//! Uses fixed `NumPy` C-ABI offsets relative to the `PyObject` header size to read shape, strides,
//! and native-endian scalar elements without executing Python code.

use std::sync::Arc;

use super::instances::Class;
use super::objects::{Head, Problem, malformed};
use super::text;
use super::values::{SUMMARY_DEPTH, SUMMARY_ITEMS, SUMMARY_OBJECTS, Summary, Values, note};
use crate::layout::Field;
use microscope_core::{FloatValue, NumberKind, ScalarValue, VirtualAddress};
use microscope_runtimes::runtime_model::{
    ArrayElement, InterpretedArray, InterpretedChild, InterpretedKind, InterpretedNumber,
    InterpretedSlot, InterpretedValue,
};

const DATA: u64 = 0;
const AXES: u64 = 8;
const SHAPE: u64 = 16;
const STRIDES: u64 = 24;
const DTYPE: u64 = 40;
pub(super) const FIELDS: u64 = 48;

const BYTE_ORDER: u64 = 10;
const TYPE_NUMBER: u64 = 12;

const _: () = assert!(DATA + 8 <= AXES && AXES + 4 <= SHAPE);
const _: () = assert!(SHAPE + 8 <= STRIDES && STRIDES + 8 <= DTYPE);
const _: () = assert!(DTYPE + 8 <= FIELDS);
const _: () = assert!(BYTE_ORDER < TYPE_NUMBER);

const MAX_AXES: u64 = 64;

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
    pub(super) shape: Vec<u64>,
    pub(super) strides: Vec<i64>,
    pub(super) element: Element,
    pub(super) mask: Option<Mask>,
}

#[derive(Debug, Clone)]
pub(super) enum Element {
    Read(ArrayElement, &'static str),
    Unread(String, &'static str),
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
        match (self.shape.first(), &self.element) {
            (Some(&length), Element::Read(..)) => InterpretedKind::Sequence { length },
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

    fn part(&self, part: &[u64]) -> Option<Self> {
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

fn element(number: i32, order: u8) -> Element {
    let read = |element, name| {
        if order == b'>' {
            Element::Unread(
                format!("{name} (big-endian)"),
                "microscope reads the elements of arrays in the machine's byte order",
            )
        } else {
            Element::Read(element, name)
        }
    };
    let number_of = |kind, name| read(ArrayElement::Number(kind), name);
    match number {
        0 => read(ArrayElement::Bool, "bool"),
        1 => number_of(NumberKind::I8, "int8"),
        2 => number_of(NumberKind::U8, "uint8"),
        3 => number_of(NumberKind::I16, "int16"),
        4 => number_of(NumberKind::U16, "uint16"),
        5 => number_of(NumberKind::I32, "int32"),
        6 => number_of(NumberKind::U32, "uint32"),
        7 | 9 => number_of(NumberKind::I64, "int64"),
        8 | 10 => number_of(NumberKind::U64, "uint64"),
        11 => number_of(NumberKind::F32, "float32"),
        12 => number_of(NumberKind::F64, "float64"),
        number => {
            let name = match number {
                13 => "longdouble",
                14 => "complex64",
                15 => "complex128",
                16 => "clongdouble",
                17 => "object",
                18 => "bytes",
                19 => "str",
                20 => "void",
                21 => "datetime64",
                22 => "timedelta64",
                23 => "float16",
                _ => "",
            };
            Element::Unread(
                if name.is_empty() {
                    format!("dtype {number}")
                } else {
                    name.to_owned()
                },
                "microscope reads the elements of arrays of truth values, integers, and 32- \
                 and 64-bit floats",
            )
        }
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
    let number_at = usize::try_from(TYPE_NUMBER - BYTE_ORDER).map_err(|_| bad())?;
    let described = reader.bytes(
        dtype.wrapping_add(header + BYTE_ORDER),
        TYPE_NUMBER - BYTE_ORDER + 4,
    )?;
    let order = described.first().copied().ok_or_else(bad)?;
    let number = described
        .get(number_at..)
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .map(i32::from_le_bytes)
        .ok_or_else(bad)?;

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
        shape,
        strides,
        element: element(number, order),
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
        super::values::Object::Bool(false) => return Ok(Mask::None),
        super::values::Object::Bool(true) => return Ok(Mask::All),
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
        let name = match &array.element {
            Element::Read(_, name) => (*name).to_owned(),
            Element::Unread(name, _) => name.clone(),
        };
        return format!(
            "<masked_array of shape {}, dtype {name}>",
            shape_text(&array.shape)
        );
    }

    match array.element {
        Element::Read(element, name) => {
            let prefix = if array.mask.is_some() {
                "masked_array"
            } else {
                "array"
            };
            if array.shape.contains(&0) {
                return format!(
                    "{prefix}([], shape={}, dtype={name})",
                    shape_text(&array.shape)
                );
            }
            let elements = nested(values, array, element, 0, summary);
            format!("{prefix}({elements}, dtype={name})")
        }
        Element::Unread(ref name, why) => {
            note(summary, why.to_owned());
            let prefix = if array.mask.is_some() {
                "masked_array"
            } else {
                "numpy.ndarray"
            };
            format!(
                "<{prefix} of shape {}, dtype {name}>",
                shape_text(&array.shape)
            )
        }
    }
}

fn nested(
    values: &Values<'_, '_>,
    array: &Array,
    element: ArrayElement,
    depth: usize,
    summary: &mut Summary,
) -> String {
    let Some(&length) = array.shape.first() else {
        match array.element_masked(values) {
            Ok(true) => {
                summary.objects += 1;
                return "--".to_owned();
            }
            Ok(false) => return element_text(values, array.data, element, summary),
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

        texts.push(nested(
            values,
            &array.row(index),
            element,
            depth + 1,
            summary,
        ));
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

fn element_text(
    values: &Values<'_, '_>,
    at: VirtualAddress,
    element: ArrayElement,
    summary: &mut Summary,
) -> String {
    summary.objects += 1;
    match number(values, at, element) {
        Ok(number) => number.text(),
        Err(problem) => {
            note(summary, problem.to_string());
            "...".to_owned()
        }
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
    let (Some(&length), Element::Read(element, name)) =
        (array.shape.first(), array.element.clone())
    else {
        return Err(format!("the object at {object:#x} holds no items").into());
    };

    let end = range.end.min(length);
    let start = range.start.min(end);
    let mut children = Vec::new();

    for index in start..end {
        let row = array.row(index);
        let slot = if row.shape.is_empty() {
            match row.element_masked(values) {
                Ok(true) => InterpretedSlot::Value(InterpretedValue {
                    object: super::handle(object),
                    address: None,
                    class: super::handle(class.address),
                    module: Some("numpy.ma".into()),
                    type_name: "MaskedConstant".into(),
                    kind: InterpretedKind::Other,
                    attributes: 0,
                    summary: "--".into(),
                    detail: None,
                    problem: None,
                    part: Arc::from([]),
                    array: None,
                }),
                Ok(false) => match number(values, row.data, element) {
                    Ok(number) => InterpretedSlot::Number(InterpretedNumber {
                        address: row.data,
                        summary: number.text().into(),
                        value: number.scalar(),
                        element,
                        module: Some("numpy".into()),
                        type_name: name.into(),
                    }),
                    Err(problem) => values.failed(problem),
                },
                Err(problem) => values.failed(problem),
            }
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
