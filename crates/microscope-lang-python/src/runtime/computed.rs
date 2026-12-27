//! Evaluation, stepping, and presentation of computed (non-`PyObject`) values
//! produced by side-effect-free expressions such as `NumPy` array indexing and
//! metadata attributes (`.shape`, `.ndim`, `.size`, `.dtype`).

use std::sync::Arc;

use super::instances::Class;
use super::library::Library;
use super::numpy::{array_attribute, array_index, array_index_key, array_slice_slot};
use super::numpy_extra::{Scalar, f16_to_f64};
use super::objects::malformed;
use super::text;
use super::values::{Object, Values};
use super::{address, handle};
use microscope_core::{
    ExpressionErrorKind as ErrorKind, FloatValue, ScalarValue, TextCompletion, TextSummary,
    VirtualAddress,
};
use microscope_runtimes::runtime_model::{
    InterpretedComputed, InterpretedFailure, InterpretedKey, InterpretedKind, InterpretedOperand,
    InterpretedSlot, InterpretedStep, InterpretedStepOutcome, InterpretedValue,
};

fn refused(kind: ErrorKind, message: impl Into<Arc<str>>) -> InterpretedFailure {
    InterpretedFailure::Refused(kind, message.into())
}

pub(super) fn step_outcome(
    values: &Values<'_, '_>,
    object: VirtualAddress,
    step: InterpretedStep<'_>,
) -> Result<InterpretedStepOutcome, InterpretedFailure> {
    let read = values
        .object(object)
        .map_err(|problem| values.unavailable(problem))?;
    let array = match &read {
        Object::Library {
            value: Library::Array(array),
            ..
        } => Some(array),
        Object::Instance {
            base: Some(base), ..
        } => match &**base {
            Object::Library {
                value: Library::Array(array),
                ..
            } => Some(array),
            _ => None,
        },
        _ => None,
    };

    if let Some(array) = array {
        match step {
            InterpretedStep::Attribute(name) => {
                if let Some(result) = array_attribute(array, &[], name) {
                    return result;
                }
            }
            InterpretedStep::Item(key) => {
                let resolved = resolved_index_key(values, key)?;
                let indices = array_index_key(&resolved)?;
                return array_index(values, object, array, &[], &indices);
            }
        }
    }

    if let Object::Library {
        value:
            Library::NumpyScalar(Scalar::DType {
                name,
                itemsize,
                kind,
            }),
        ..
    } = &read
        && let InterpretedStep::Attribute(attr) = step
    {
        match attr {
            "name" => {
                return Ok(InterpretedStepOutcome::Computed(InterpretedComputed::Text(
                    Arc::clone(name),
                )));
            }
            "itemsize" => {
                return Ok(InterpretedStepOutcome::Computed(InterpretedComputed::Int(
                    i128::from(*itemsize),
                )));
            }
            "kind" => {
                return Ok(InterpretedStepOutcome::Computed(InterpretedComputed::Text(
                    kind.to_string().into(),
                )));
            }
            _ => {}
        }
    }

    if let InterpretedStep::Attribute(attr) = step {
        match &read {
            Object::Library {
                value: Library::Stdlib(stdlib),
                ..
            } => {
                if let Some(result) = super::stdlib::stdlib_attribute(values, stdlib, attr) {
                    return result;
                }
            }
            Object::Instance {
                class,
                base: Some(base),
            } => {
                if let Object::Tuple { items, length } = &**base
                    && let Some(result) =
                        super::stdlib::namedtuple_attribute(values, class, *items, *length, attr)
                {
                    return result;
                }
            }
            _ => {}
        }
    }

    values
        .step(object, step)
        .map(|addr| InterpretedStepOutcome::Object(handle(addr)))
}

fn resolved_index_key(
    values: &Values<'_, '_>,
    key: &InterpretedKey,
) -> Result<InterpretedKey, InterpretedFailure> {
    match key {
        InterpretedKey::Tuple(items) => {
            let mut resolved = Vec::with_capacity(items.len());
            for item in items {
                resolved.push(values.resolved(item)?);
            }
            Ok(InterpretedKey::Tuple(resolved))
        }
        other => values.resolved(other),
    }
}

fn read_array_of(
    values: &Values<'_, '_>,
    object: VirtualAddress,
) -> Result<(Arc<Class>, super::numpy::Array), InterpretedFailure> {
    let read = values
        .object(object)
        .map_err(|problem| values.unavailable(problem))?;
    match read {
        Object::Library {
            class,
            value: Library::Array(array),
            ..
        } => Ok((class, array)),
        Object::Instance {
            class,
            base: Some(base),
        } => match *base {
            Object::Library {
                value: Library::Array(array),
                ..
            } => Ok((class, array)),
            _ => Err(values.unavailable(malformed(object, "numpy array"))),
        },
        _ => Err(values.unavailable(malformed(object, "numpy array"))),
    }
}

pub(super) fn computed_step(
    values: &Values<'_, '_>,
    value: &InterpretedComputed,
    step: InterpretedStep<'_>,
) -> Result<InterpretedStepOutcome, InterpretedFailure> {
    match value {
        InterpretedComputed::ArraySlice { object, part } => {
            let addr = address(*object);
            let (_, array) = read_array_of(values, addr)?;
            match step {
                InterpretedStep::Attribute(name) => {
                    if let Some(result) = array_attribute(&array, part, name) {
                        return result;
                    }
                    Err(refused(
                        ErrorKind::Unsupported,
                        format!("`numpy.ndarray` slice has no readable attribute `{name}`"),
                    ))
                }
                InterpretedStep::Item(key) => {
                    let resolved = resolved_index_key(values, key)?;
                    let indices = array_index_key(&resolved)?;
                    array_index(values, addr, &array, part, &indices)
                }
            }
        }
        InterpretedComputed::Tuple(items) => match step {
            InterpretedStep::Item(key) => {
                let resolved = values.resolved(key)?;
                let raw = match resolved {
                    InterpretedKey::Int(v) => v,
                    InterpretedKey::Bool(v) => i128::from(v),
                    _ => {
                        return Err(refused(ErrorKind::Type, "a `tuple` is indexed by integers"));
                    }
                };
                let len = items.len() as u64;
                let norm = if raw < 0 { i128::from(len) + raw } else { raw };
                let pos = usize::try_from(norm).ok().filter(|&p| p < items.len());
                pos.and_then(|p| items.get(p)).map_or_else(
                    || {
                        Err(refused(
                            ErrorKind::Bounds,
                            format!(
                                "the `tuple` holds {len} items, and {raw} indexes none of them"
                            ),
                        ))
                    },
                    |item| Ok(InterpretedStepOutcome::Computed(item.clone())),
                )
            }
            InterpretedStep::Attribute(name) => Err(refused(
                ErrorKind::MissingKey,
                format!("`tuple` has no attribute `{name}`"),
            )),
        },
        _ => Err(refused(
            ErrorKind::Type,
            "this computed value has no readable attributes or items",
        )),
    }
}

pub(super) fn computed_value(
    values: &Values<'_, '_>,
    value: &InterpretedComputed,
) -> InterpretedSlot {
    let builtin = |type_name: &str, kind: InterpretedKind, summary: String| {
        InterpretedSlot::Value(InterpretedValue {
            object: handle(VirtualAddress::new(0)),
            address: None,
            class: handle(VirtualAddress::new(0)),
            module: Some("builtins".into()),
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

    match value {
        InterpretedComputed::Number(number) => InterpretedSlot::Number(number.clone()),
        InterpretedComputed::Int(v) => {
            builtin("int", InterpretedKind::Int(Some(*v)), v.to_string())
        }
        InterpretedComputed::Float(v) => {
            builtin("float", InterpretedKind::Float(*v), text::float(*v))
        }
        InterpretedComputed::Bool(v) => builtin(
            "bool",
            InterpretedKind::Bool(*v),
            if *v { "True" } else { "False" }.to_owned(),
        ),
        InterpretedComputed::Text(s) => {
            let points: Vec<u32> = s.chars().map(u32::from).collect();
            builtin("str", InterpretedKind::Text, text::string(&points))
        }
        InterpretedComputed::Bytes(b) => builtin("bytes", InterpretedKind::Bytes, text::bytes(b)),
        InterpretedComputed::Tuple(items) => {
            let summary = computed_tuple_summary(items);
            builtin("tuple", InterpretedKind::Other, summary)
        }
        InterpretedComputed::ArraySlice { object, part } => {
            let addr = address(*object);
            match read_array_of(values, addr) {
                Ok((class, array)) => array_slice_slot(values, (addr, &class), &array, part),
                Err(failure) => match failure {
                    InterpretedFailure::Unavailable(reason) => {
                        InterpretedSlot::Unreadable(reason.to_string().into())
                    }
                    InterpretedFailure::Refused(_, msg) => InterpretedSlot::Unreadable(msg),
                },
            }
        }
        InterpretedComputed::Other {
            module,
            type_name,
            summary,
        } => InterpretedSlot::Value(InterpretedValue {
            object: handle(VirtualAddress::new(0)),
            address: None,
            class: handle(VirtualAddress::new(0)),
            module: module.clone(),
            type_name: Arc::clone(type_name),
            kind: InterpretedKind::Other,
            attributes: 0,
            summary: Arc::clone(summary),
            detail: None,
            problem: None,
            part: Arc::from([]),
            array: None,
        }),
    }
}

pub(super) fn computed_length(
    values: &Values<'_, '_>,
    value: &InterpretedComputed,
) -> Result<u64, InterpretedFailure> {
    match value {
        InterpretedComputed::Tuple(items) => Ok(items.len() as u64),
        InterpretedComputed::Text(s) => Ok(s.chars().count() as u64),
        InterpretedComputed::Bytes(b) => Ok(b.len() as u64),
        InterpretedComputed::ArraySlice { object, part } => {
            let (_, array) = read_array_of(values, address(*object))?;
            let slice = array
                .part(part)
                .ok_or_else(|| values.unavailable(malformed(address(*object), "numpy array")))?;
            slice
                .shape
                .first()
                .copied()
                .ok_or_else(|| refused(ErrorKind::Type, "a 0-d `numpy.ndarray` has no length"))
        }
        _ => Err(refused(ErrorKind::Type, "this value has no length")),
    }
}

pub(super) fn computed_operand(
    values: &Values<'_, '_>,
    value: &InterpretedComputed,
) -> Result<InterpretedOperand, InterpretedFailure> {
    let complete_text = |bytes: Vec<u8>| {
        Some(TextSummary {
            extent: None,
            bytes: bytes.into(),
            completion: TextCompletion::Complete,
        })
    };
    Ok(match value {
        InterpretedComputed::Number(number) => {
            let kind = match &number.value {
                ScalarValue::Boolean(v) => InterpretedKind::Bool(*v),
                ScalarValue::Signed(v) => InterpretedKind::Int(Some(*v)),
                ScalarValue::Unsigned(v) => InterpretedKind::Int(i128::try_from(*v).ok()),
                ScalarValue::Floating(FloatValue::Binary32(bits)) => {
                    InterpretedKind::Float(f64::from(f32::from_bits(*bits)))
                }
                ScalarValue::Floating(FloatValue::Binary64(bits)) => {
                    InterpretedKind::Float(f64::from_bits(*bits))
                }
                ScalarValue::Floating(FloatValue::Binary16(bits)) => {
                    InterpretedKind::Float(f16_to_f64(*bits))
                }
                _ => InterpretedKind::Other,
            };
            InterpretedOperand {
                type_name: Arc::clone(&number.type_name),
                kind,
                text: None,
            }
        }
        InterpretedComputed::Int(v) => InterpretedOperand {
            type_name: "int".into(),
            kind: InterpretedKind::Int(Some(*v)),
            text: None,
        },
        InterpretedComputed::Float(v) => InterpretedOperand {
            type_name: "float".into(),
            kind: InterpretedKind::Float(*v),
            text: None,
        },
        InterpretedComputed::Bool(v) => InterpretedOperand {
            type_name: "bool".into(),
            kind: InterpretedKind::Bool(*v),
            text: None,
        },
        InterpretedComputed::Text(s) => InterpretedOperand {
            type_name: "str".into(),
            kind: InterpretedKind::Text,
            text: complete_text(s.as_bytes().to_vec()),
        },
        InterpretedComputed::Bytes(b) => InterpretedOperand {
            type_name: "bytes".into(),
            kind: InterpretedKind::Bytes,
            text: complete_text(b.to_vec()),
        },
        InterpretedComputed::Tuple(items) => InterpretedOperand {
            type_name: "tuple".into(),
            kind: InterpretedKind::Sequence {
                length: items.len() as u64,
            },
            text: None,
        },
        InterpretedComputed::ArraySlice { object, part } => {
            let (_, array) = read_array_of(values, address(*object))?;
            let slice = array
                .part(part)
                .ok_or_else(|| values.unavailable(malformed(address(*object), "numpy array")))?;
            InterpretedOperand {
                type_name: "numpy.ndarray".into(),
                kind: slice.kind(),
                text: None,
            }
        }
        InterpretedComputed::Other { type_name, .. } => InterpretedOperand {
            type_name: Arc::clone(type_name),
            kind: InterpretedKind::Other,
            text: None,
        },
    })
}

fn computed_tuple_summary(items: &[InterpretedComputed]) -> String {
    let parts: Vec<String> = items
        .iter()
        .map(|item| match item {
            InterpretedComputed::Int(v) => v.to_string(),
            InterpretedComputed::Float(v) => text::float(*v),
            InterpretedComputed::Bool(true) => "True".to_owned(),
            InterpretedComputed::Bool(false) => "False".to_owned(),
            InterpretedComputed::Text(s) => {
                let points: Vec<u32> = s.chars().map(u32::from).collect();
                text::string(&points)
            }
            InterpretedComputed::Bytes(b) => text::bytes(b),
            InterpretedComputed::Number(n) => n.summary.to_string(),
            InterpretedComputed::Tuple(inner) => computed_tuple_summary(inner),
            InterpretedComputed::Other { summary, .. } => summary.to_string(),
            InterpretedComputed::ArraySlice { .. } => "array(...)".to_owned(),
        })
        .collect();
    match parts.as_slice() {
        [one] => format!("({one},)"),
        many => format!("({})", many.join(", ")),
    }
}
