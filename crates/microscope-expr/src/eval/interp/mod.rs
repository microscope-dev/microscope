//! Tree-walking interpreter for bound [`Program`]s.
//!
//! Enforces step budgets via `Machine::charge`, turns `Stop::Missing` into a
//! presentable [`InspectedValue`] tagged with the failing span, and never writes
//! to target memory directly (assignments return encoded bytes in [`Outcome`]).

mod present;

use std::cmp::Ordering;

use super::dynamic;
use super::error::{ErrorKind, ExpressionError};
use super::ir::{Capacity, Comparison, Constant, Conversion, Length, Node, Op, Program};
use super::number::{Bits, Exact, Float, FloatFormat, IntType, Integer, NumberError};
use super::syntax::Span;
use super::syntax::ast::BinaryOp;
use super::target::{Loaded, LoadedValue, Machine, Refusal, Register, Rules, Stop};
use super::types::{Category, Ty, category, size_of, type_info};
use microscope_core::{
    ByteOrder, InspectedValue, ScalarValue, TextCompletion, ValueAccessUnavailableReason,
    VariableMalformedKind, VariableMalformedReason, VariableState, VariableUnavailableReason,
    VariableValue,
};

#[derive(Debug)]
pub enum Outcome<P> {
    Value {
        value: InspectedValue,
        cause: Option<Span>,
    },

    Assign {
        target: P,
        bytes: Vec<u8>,
        whole: bool,
        span: Span,
    },

    /// Dynamic-variable assignment; callers read the target handle from `Program::assigned_object`.
    AssignDynamic { value: Assigned<P>, span: Span },

    AssignRegister {
        register: Register,
        bytes: Vec<u8>,
        span: Span,
    },

    Range {
        base: InspectedValue,
        start: i128,
        end: i128,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Assigned<P> {
    Integer(Exact),
    Float(f64),
    Bool(bool),
    Text(String),

    Nothing,

    Undefined,

    BigInt(Exact),
    Object(P),
}

#[derive(Debug)]
pub enum Failure {
    Expression(ExpressionError),
    Debugger(microscope_core::Error),
}

#[derive(Debug, Clone)]
pub enum Value<P> {
    Place(P),

    Raw(u64),
    Int(Integer),
    Float(Float),
    Bool(bool),
    Pointer(u64),
    Text(Vec<u8>),

    Loaded(Loaded),
}

enum Halt {
    Missing {
        state: Box<VariableState>,
        cause: Span,
    },
    Error(ExpressionError),
    Failed(microscope_core::Error),
}

pub fn run<M: Machine>(
    program: &Program<M::Object, M::Step>,
    machine: &mut M,
) -> Result<Outcome<M::Place>, Failure> {
    let mut interpreter = Interpreter { machine };
    let root = &program.root;
    let result = if let Op::Range { base, start, end } = &root.op {
        interpreter.range(base, start.as_deref(), end.as_deref(), root.span)
    } else if let Op::Assign { target, value } = &root.op {
        interpreter.assign(target, value, root.span)
    } else {
        interpreter
            .eval(root)
            .and_then(|value| interpreter.present(root, value))
            .map(|value| Outcome::Value { value, cause: None })
    };

    match result {
        Ok(outcome) => Ok(outcome),
        Err(Halt::Missing { state, cause }) => Ok(Outcome::Value {
            value: interpreter
                .machine
                .finish(Some(type_info(interpreter.machine, &root.ty)), *state),
            cause: Some(cause),
        }),
        Err(Halt::Error(error)) => Err(Failure::Expression(error)),
        Err(Halt::Failed(error)) => Err(Failure::Debugger(error)),
    }
}

pub fn value<M: Machine>(
    program: &Program<M::Object, M::Step>,
    machine: &mut M,
) -> Result<Value<M::Place>, Stop> {
    let mut interpreter = Interpreter { machine };
    interpreter.eval(&program.root).map_err(|halt| match halt {
        Halt::Missing { state, .. } => Stop::Missing(state),
        Halt::Error(error) => Stop::Refused(Refusal::new(error.kind, error.message)),
        Halt::Failed(error) => Stop::Failed(error),
    })
}

struct Interpreter<'m, M: Machine> {
    machine: &'m mut M,
}

type Evaluated<P> = Result<Value<P>, Halt>;

const fn unavailable(reason: VariableUnavailableReason) -> VariableState {
    VariableState::Unavailable(reason)
}

pub fn scalar<P>(value: Value<P>) -> Value<P> {
    match value {
        Value::Loaded(Loaded {
            value: LoadedValue::Int(value),
            ..
        }) => Value::Int(Integer::Exact(value)),
        Value::Loaded(Loaded {
            value: LoadedValue::Float(value),
            ..
        }) => Value::Float(value),
        Value::Loaded(Loaded {
            value: LoadedValue::Bool(value),
            ..
        }) => Value::Bool(value),
        value => value,
    }
}

fn malformed(description: &str) -> VariableState {
    VariableState::Malformed(VariableMalformedReason {
        kind: VariableMalformedKind::InvalidExpression,
        description: description.into(),
    })
}

impl<M: Machine> Interpreter<'_, M> {
    fn at<T>(span: Span, result: Result<T, Stop>) -> Result<T, Halt> {
        result.map_err(|stop| match stop {
            Stop::Missing(state) => Halt::Missing { state, cause: span },
            Stop::Refused(Refusal { kind, message }) => {
                Halt::Error(ExpressionError::new(kind, span, message))
            }
            Stop::Failed(error) => Halt::Failed(error),
        })
    }

    fn error(span: Span, kind: ErrorKind, message: impl Into<String>) -> Halt {
        Halt::Error(ExpressionError::new(kind, span, message))
    }

    fn arithmetic(span: Span, error: NumberError) -> Halt {
        Self::error(span, ErrorKind::Arithmetic, error.to_string())
    }

    fn invariant<T>(fact: &'static str) -> Result<T, Halt> {
        Err(Halt::Failed(microscope_core::Error::internal(fact)))
    }

    fn integer(&mut self, node: &Node<M::Object, M::Step>) -> Result<Integer, Halt> {
        match self.eval(node)? {
            Value::Int(integer) => Ok(integer),
            _ => Self::invariant("the binder made this operand an integer"),
        }
    }

    fn truth(&mut self, node: &Node<M::Object, M::Step>) -> Result<bool, Halt> {
        match self.eval(node)? {
            Value::Bool(value) => Ok(value),
            _ => Self::invariant("the binder made this operand a truth value"),
        }
    }

    fn pointer(&mut self, node: &Node<M::Object, M::Step>) -> Result<u64, Halt> {
        match self.eval(node)? {
            Value::Pointer(address) => Ok(address),
            _ => Self::invariant("the binder made this operand a pointer"),
        }
    }

    fn float(&mut self, node: &Node<M::Object, M::Step>) -> Result<Float, Halt> {
        match self.eval(node)? {
            Value::Float(value) => Ok(value),
            _ => Self::invariant("the binder made this operand a float"),
        }
    }

    fn dynamic(&mut self, node: &Node<M::Object, M::Step>) -> Result<Loaded, Halt> {
        let value = match self.eval(node)? {
            Value::Loaded(loaded) => return Ok(loaded),
            Value::Int(integer) => LoadedValue::Int(integer.value()),
            Value::Float(value) => LoadedValue::Float(value),
            Value::Bool(value) => LoadedValue::Bool(value),
            Value::Text(bytes) => LoadedValue::Text(microscope_core::TextSummary {
                extent: None,
                bytes: bytes.into(),
                completion: TextCompletion::Complete,
            }),
            _ => return Self::invariant("the binder loads the operands of dynamic operations"),
        };

        let ty = match (&node.ty, &value) {
            (Ty::Dynamic, LoadedValue::Float(value)) => Ty::Float(value.format()),
            (Ty::Dynamic, _) => Ty::Exact,
            (ty, _) => ty.clone(),
        };

        Ok(Loaded {
            type_name: super::types::type_name(self.machine, &ty).into(),
            language: None,
            value,
        })
    }

    fn place(&mut self, node: &Node<M::Object, M::Step>) -> Result<M::Place, Halt> {
        match self.eval(node)? {
            Value::Place(place) => Ok(place),
            _ => Self::invariant("the binder made this operand a program place"),
        }
    }

    fn pointee_address(
        &mut self,
        node: &Node<M::Object, M::Step>,
        span: Span,
    ) -> Result<u64, Halt> {
        match self.pointer(node)? {
            0 => Err(Halt::Missing {
                state: Box::new(unavailable(VariableUnavailableReason::ValueAccess(
                    ValueAccessUnavailableReason::NullPointer,
                ))),
                cause: span,
            }),
            address => Ok(address),
        }
    }

    fn index(&mut self, node: &Node<M::Object, M::Step>) -> Result<i128, Halt> {
        let value = self.integer(node)?.value();
        value.to_i128().ok_or_else(|| {
            Self::error(
                node.span,
                ErrorKind::Bounds,
                format!("the index {value} is out of bounds"),
            )
        })
    }

    fn address_width(&self) -> u32 {
        u32::from(self.machine.pointer_size()) * 8
    }

    #[expect(clippy::too_many_lines, reason = "one arm per operation")]
    fn eval(&mut self, node: &Node<M::Object, M::Step>) -> Evaluated<M::Place> {
        let span = node.span;
        Self::at(span, self.machine.charge())?;
        Ok(match &node.op {
            Op::Object(object) => Value::Place(Self::at(span, self.machine.locate(object))?),
            Op::Bound(object) => Self::at(span, self.machine.bound(object))?,
            Op::Step {
                base,
                step,
                indices,
                ..
            } => {
                let mut values = Vec::with_capacity(indices.len());
                for index in indices {
                    values.push(self.index(index)?);
                }

                Self::at(span, self.machine.check_indices(step, &values))?;
                let base = self.place(base)?;
                Value::Place(Self::at(span, self.machine.step(&base, step, &values))?)
            }
            Op::Holds { base, step, negate } => {
                let base = self.place(base)?;
                let holds = match self.machine.step(&base, step, &[]) {
                    Ok(_) => true,
                    Err(Stop::Missing(state))
                        if matches!(
                            *state,
                            VariableState::Unavailable(VariableUnavailableReason::ValueAccess(
                                ValueAccessUnavailableReason::InactiveVariant(_)
                            ))
                        ) =>
                    {
                        false
                    }
                    Err(stop) => return Self::at(span, Err(stop)),
                };

                Value::Bool(holds != *negate)
            }
            Op::Entry { base, step, key } => {
                let key = self.key(key)?;
                let map = self.place(base)?;
                match Self::at(span, self.machine.entry(&map, step, &key))? {
                    Some(place) => Value::Place(place),
                    None => {
                        return Err(Self::error(
                            span,
                            ErrorKind::MissingKey,
                            format!(
                                "`{}` holds no key {key}",
                                super::types::type_name(self.machine, &base.ty)
                            ),
                        ));
                    }
                }
            }
            Op::Task => Value::Int(Integer::Exact(Exact::from(u128::from(Self::at(
                span,
                self.machine.task(),
            )?)))),
            Op::At { address, pointee } => {
                let address = self.pointee_address(address, span)?;
                Value::Place(Self::at(span, self.machine.place_at(address, *pointee))?)
            }
            Op::Raw { address } => Value::Raw(self.pointee_address(address, span)?),
            Op::Interpreted { ty, address } => {
                let address = self.pointee_address(address, span)?;
                Value::Place(Self::at(span, self.machine.dynamic_at(ty, address))?)
            }
            Op::Load(place) => match self.eval(place)? {
                Value::Place(at) if matches!(node.ty, Ty::Dynamic) => {
                    Value::Loaded(Self::at(span, self.machine.load_dynamic(&at))?)
                }
                Value::Place(at) => {
                    let loaded = Self::at(span, self.machine.load(&at))?;
                    Self::at(span, self.loaded(&node.ty, loaded))?
                }
                Value::Raw(address) => self.read_raw(&node.ty, address, span)?,
                other => other,
            },
            Op::Register(register) => {
                let raw = Self::at(span, self.machine.register(register))?;
                let Ty::Int(int) = node.ty else {
                    return Self::invariant("registers are unsigned integers");
                };

                Value::Int(Integer::Typed(Bits::from_raw(int, raw)))
            }
            Op::Constant(constant) => match constant {
                Constant::Integer(integer) => Value::Int(*integer),
                Constant::Float(value) => Value::Float(*value),
                Constant::Bool(value) => Value::Bool(*value),
                Constant::Pointer(address) => Value::Pointer(*address),
                Constant::Text(bytes) => Value::Text(bytes.clone()),
                Constant::BigInt(value) => Value::Loaded(Loaded {
                    type_name: "bigint".into(),
                    language: Some(Rules::JavaScript),
                    value: LoadedValue::Int(*value),
                }),
            },
            Op::AddressOf(place) | Op::Decay(place) => match self.eval(place)? {
                Value::Place(at) => {
                    Value::Pointer(Self::at(place.span, self.machine.address(&at))?)
                }
                Value::Raw(address) => Value::Pointer(address),
                _ => return Self::invariant("the binder takes addresses of places only"),
            },
            Op::Negate(operand) => {
                let value = self.integer(operand)?.value();
                Value::Int(Integer::Exact(
                    value.neg().map_err(|error| Self::arithmetic(span, error))?,
                ))
            }
            Op::FloatNegate(operand) => Value::Float(self.float(operand)?.neg()),
            Op::Not(operand) => Value::Bool(!self.truth(operand)?),
            Op::BitNot(operand) => Value::Int(
                self.integer(operand)?
                    .not()
                    .map_err(|error| Self::arithmetic(span, error))?,
            ),
            Op::Arithmetic { op, left, right } => {
                let left = self.integer(left)?.value();
                let right = self.integer(right)?.value();
                let result = match op {
                    BinaryOp::Add => left.add(right),
                    BinaryOp::Sub => left.sub(right),
                    BinaryOp::Mul => left.mul(right),
                    BinaryOp::Div => left.div(right),
                    _ => left.rem(right),
                };

                Value::Int(Integer::Exact(
                    result.map_err(|error| Self::arithmetic(span, error))?,
                ))
            }
            Op::FloatArithmetic { op, left, right } => {
                let left = self.float(left)?;
                let right = self.float(right)?;
                Value::Float(Float::binary(*op, left, right))
            }
            Op::DynamicArithmetic { op, left, right } => {
                let left = self.dynamic(left)?;
                let right = self.dynamic(right)?;
                Value::Loaded(Self::at(span, dynamic::binary(*op, &left, &right))?)
            }
            Op::DynamicUnary { op, operand } => {
                let operand = self.dynamic(operand)?;
                Value::Loaded(Self::at(span, dynamic::unary(*op, &operand))?)
            }
            Op::Bitwise { op, left, right } => {
                let left_value = self.integer(left)?;
                let right_value = self.integer(right)?;
                let combined = left_value.bitwise(*op, right_value).map_err(|error| {
                    let culprit = match (left_value, right_value) {
                        (Integer::Exact(_), Integer::Exact(_)) => span,
                        (Integer::Exact(_), Integer::Typed(_)) => left.span,
                        _ => right.span,
                    };

                    Self::arithmetic(culprit, error)
                })?;
                Value::Int(self.retype(&node.ty, combined))
            }

            Op::Shift {
                left,
                value,
                amount,
            } => {
                let shifted = self.integer(value)?;
                let amount = self.integer(amount)?.value();
                let result = if *left {
                    shifted.shl(amount)
                } else {
                    shifted.shr(amount)
                };

                Value::Int(result.map_err(|error| Self::arithmetic(span, error))?)
            }

            Op::Compare {
                op,
                how,
                left,
                right,
            } => Value::Bool(self.compare(*op, *how, left, right)?),
            Op::Logical { and, left, right } => {
                let left = self.truth(left)?;
                if left == *and {
                    Value::Bool(self.truth(right)?)
                } else {
                    Value::Bool(left)
                }
            }

            Op::Fail(error) => return Err(Halt::Error(error.clone())),
            Op::Choose {
                condition,
                then,
                otherwise,
                ..
            } => {
                if self.truth(condition)? {
                    self.eval(then)?
                } else {
                    self.eval(otherwise)?
                }
            }

            Op::Convert {
                operand,
                conversion,
            } => self.convert(&node.ty, operand, *conversion, span)?,
            Op::Offset {
                pointer,
                count,
                scale,
                backward,
            } => {
                let address = Exact::from(u128::from(self.pointer(pointer)?));
                let count = self.integer(count)?.value();
                let bytes = count
                    .mul(Exact::from(u128::from(*scale)))
                    .map_err(|error| Self::arithmetic(span, error))?;
                let moved = if *backward {
                    address.sub(bytes)
                } else {
                    address.add(bytes)
                }
                .map_err(|error| Self::arithmetic(span, error))?;
                Value::Pointer(self.address_value(moved, span)?)
            }
            Op::Difference { left, right, scale } => {
                let left = Exact::from(u128::from(self.pointer(left)?));
                let right = Exact::from(u128::from(self.pointer(right)?));
                let bytes = left
                    .sub(right)
                    .map_err(|error| Self::arithmetic(span, error))?;
                let scale = Exact::from(u128::from(*scale));
                let apart = bytes
                    .rem(scale)
                    .map_err(|error| Self::arithmetic(span, error))?;
                if !apart.is_zero() {
                    return Err(Self::error(
                        span,
                        ErrorKind::Arithmetic,
                        "the pointers are not a whole number of elements apart",
                    ));
                }

                Value::Int(Integer::Exact(
                    bytes
                        .div(scale)
                        .map_err(|error| Self::arithmetic(span, error))?,
                ))
            }

            Op::Length {
                operand,
                how: Length::Bytes,
            } => {
                let Value::Text(bytes) = self.eval(operand)? else {
                    return Self::invariant("the binder measures strings as strings");
                };

                Value::Int(Integer::Exact(Exact::from(bytes.len() as u128)))
            }
            Op::Length { operand, how } => {
                let place = self.place(operand)?;
                let length = match how {
                    Length::Slice => Self::at(span, self.machine.length(&place))?,
                    Length::Dynamic => Self::at(span, self.machine.presented_length(&place))?
                        .ok_or_else(|| {
                            Self::error(span, ErrorKind::Type, "the value has no length")
                        })?,
                    _ => self.text_length(&place, operand.span)?,
                };

                Value::Int(Integer::Exact(Exact::from(u128::from(length))))
            }
            Op::Capacity { operand, how } => {
                let place = self.place(operand)?;
                let capacity = match how {
                    Capacity::Slice => Self::at(span, self.machine.capacity(&place))?,
                    Capacity::Presented => {
                        Self::at(operand.span, self.machine.presented_capacity(&place))?
                            .ok_or_else(|| {
                                Self::error(
                                    operand.span,
                                    ErrorKind::Type,
                                    format!(
                                        "no view of `{}` gives it a capacity",
                                        super::types::type_name(self.machine, &operand.ty)
                                    ),
                                )
                            })?
                    }
                };

                Value::Int(Integer::Exact(Exact::from(u128::from(capacity))))
            }
            Op::TextSlice { base, start, end } => {
                self.text_slice(base, start.as_deref(), end.as_deref(), span)?
            }
            Op::Fit(operand) => self.fit(&node.ty, operand)?,
            Op::Range { .. } | Op::Assign { .. } => {
                return Self::invariant(
                    "ranges and assignments are only ever the whole expression",
                );
            }
        })
    }

    fn retype(&self, ty: &Ty, integer: Integer) -> Integer {
        match (category(self.machine, ty), integer) {
            (Category::Integer { int: Some(int), .. }, Integer::Typed(bits))
                if bits.ty() != int =>
            {
                Integer::Typed(bits.cast(int))
            }
            (_, integer) => integer,
        }
    }

    fn address_value(&self, address: Exact, span: Span) -> Result<u64, Halt> {
        let width = self.address_width();
        address
            .to_u128()
            .filter(|&address| width >= 128 || address >> width == 0)
            .and_then(|address| u64::try_from(address).ok())
            .ok_or_else(|| {
                Self::error(
                    span,
                    ErrorKind::Arithmetic,
                    format!("the address {address} is outside the address space"),
                )
            })
    }

    fn loaded(&self, ty: &Ty, value: VariableValue) -> Result<Value<M::Place>, Stop> {
        let integer = Exact::from;
        Ok(match (category(self.machine, ty), value) {
            (
                Category::Integer { int: Some(int), .. },
                VariableValue::Scalar(ScalarValue::Signed(value)),
            ) => Value::Int(Integer::Typed(Bits::truncate(int, Exact::from(value)))),
            (
                Category::Integer { int: Some(int), .. },
                VariableValue::Scalar(ScalarValue::Unsigned(value)),
            ) => Value::Int(Integer::Typed(Bits::truncate(int, Exact::from(value)))),
            (
                Category::Integer { int: Some(int), .. },
                VariableValue::Enumeration { value, .. },
            ) => Value::Int(Integer::Typed(Bits::truncate(int, integer(value)))),
            (Category::Float(format), VariableValue::Scalar(ScalarValue::Floating(value))) => {
                Value::Float(Float::from_value(value).convert(format))
            }
            (Category::Bool, VariableValue::Scalar(ScalarValue::Boolean(value))) => {
                Value::Bool(value)
            }
            (Category::Pointer(_), VariableValue::Address(address)) => {
                Value::Pointer(address.address.get())
            }
            (Category::Pointer(_), VariableValue::ImplicitPointer) => {
                return Err(Stop::missing(unavailable(
                    microscope_core::UnsupportedVariableFeature::ImplicitPointer.into(),
                )));
            }
            _ => {
                return Err(Stop::missing(malformed(
                    "the value's representation does not match its type",
                )));
            }
        })
    }

    fn read_raw(&mut self, ty: &Ty, address: u64, span: Span) -> Evaluated<M::Place> {
        let size = size_of(self.machine, ty).and_then(|size| usize::try_from(size).ok());
        let Some(size) = size else {
            return Err(Self::error(span, ErrorKind::Type, "the value has no size"));
        };

        let bytes = Self::at(span, self.machine.read(address, size))?;
        Self::at(span, self.decode(ty, &bytes))
    }

    fn decode(&self, ty: &Ty, bytes: &[u8]) -> Result<Value<M::Place>, Stop> {
        let mut ordered = bytes.to_vec();
        if self.machine.byte_order() == ByteOrder::Big {
            ordered.reverse();
        }

        let mut wide = [0_u8; 16];
        for (slot, byte) in wide.iter_mut().zip(&ordered) {
            *slot = *byte;
        }

        let raw = u128::from_le_bytes(wide);
        Ok(match category(self.machine, ty) {
            Category::Integer { int: Some(int), .. } => {
                Value::Int(Integer::Typed(Bits::from_raw(int, raw)))
            }
            Category::Bool => Value::Bool(raw != 0),
            Category::Pointer(_) => Value::Pointer(u64::try_from(raw).unwrap_or(u64::MAX)),
            Category::Float(format) => {
                let value = match format {
                    FloatFormat::Binary16 => microscope_core::FloatValue::Binary16(
                        u16::try_from(raw).unwrap_or_default(),
                    ),
                    FloatFormat::BFloat16 => microscope_core::FloatValue::BFloat16(
                        u16::try_from(raw).unwrap_or_default(),
                    ),
                    FloatFormat::Binary128 => microscope_core::FloatValue::Binary128(raw),
                    FloatFormat::Binary32 => microscope_core::FloatValue::Binary32(
                        u32::try_from(raw).unwrap_or_default(),
                    ),
                    FloatFormat::Binary64 => microscope_core::FloatValue::Binary64(
                        u64::try_from(raw).unwrap_or_default(),
                    ),
                    FloatFormat::X87Extended => microscope_core::FloatValue::X87Extended {
                        significand: u64::try_from(raw & u128::from(u64::MAX)).unwrap_or_default(),
                        sign_exponent: u16::try_from((raw >> 64) & 0xffff).unwrap_or_default(),
                    },
                };

                Value::Float(Float::from_value(value))
            }
            _ => return Err(Stop::missing(malformed("the value is not a scalar"))),
        })
    }

    fn convert(
        &mut self,
        ty: &Ty,
        operand: &Node<M::Object, M::Step>,
        conversion: Conversion,
        span: Span,
    ) -> Evaluated<M::Place> {
        Ok(match conversion {
            Conversion::Truncate(int) => Value::Int(Integer::Typed(Bits::truncate(
                int,
                self.integer(operand)?.value(),
            ))),
            Conversion::IntegerToFloat(format) => {
                Value::Float(Float::from_exact(self.integer(operand)?.value(), format))
            }
            Conversion::FloatToInteger(int) => Value::Int(Integer::Typed(
                self.float(operand)?
                    .to_int(int)
                    .map_err(|error| Self::arithmetic(span, error))?,
            )),
            Conversion::FloatToFloat(format) => Value::Float(self.float(operand)?.convert(format)),
            Conversion::Truth => Value::Bool(match self.eval(operand)? {
                Value::Int(integer) => !integer.value().is_zero(),
                Value::Float(value) => !value.is_zero(),
                Value::Pointer(address) => address != 0,
                Value::Bool(value) => value,
                Value::Loaded(loaded) => Self::at(span, dynamic::truth(&loaded))?,
                _ => return Self::invariant("the binder converts only scalars to truth values"),
            }),
            Conversion::BoolToInteger(int) => {
                let value = u128::from(self.truth(operand)?);
                Value::Int(Integer::Typed(Bits::from_raw(int, value)))
            }
            Conversion::PointerToInteger(int) => {
                let address = u128::from(self.pointer(operand)?);
                Value::Int(Integer::Typed(Bits::truncate(int, Exact::from(address))))
            }
            Conversion::IntegerToPointer => {
                let value = self.integer(operand)?.value();
                let width = u8::try_from(self.address_width()).unwrap_or(64);
                let Some(int) = IntType::new(width, false) else {
                    return Err(Self::error(
                        span,
                        ErrorKind::Unsupported,
                        format!("a {width}-bit address is not a width microscope computes with"),
                    ));
                };

                let bits = Bits::truncate(int, value);
                Value::Pointer(u64::try_from(bits.raw()).unwrap_or(u64::MAX))
            }
            Conversion::PointerToPointer => Value::Pointer(self.pointer(operand)?),
        })
        .map(|value| {
            if let Value::Int(integer) = value {
                Value::Int(self.retype(ty, integer))
            } else {
                value
            }
        })
    }

    fn compare(
        &mut self,
        op: BinaryOp,
        how: Comparison,
        left: &Node<M::Object, M::Step>,
        right: &Node<M::Object, M::Step>,
    ) -> Result<bool, Halt> {
        let ordering = match how {
            Comparison::Integers => {
                let left = self.integer(left)?.value();
                Some(left.cmp(&self.integer(right)?.value()))
            }
            Comparison::Floats => {
                let left = self.float(left)?;
                left.compare(self.float(right)?)
            }
            Comparison::FloatInteger => {
                let left = self.float(left)?;
                left.compare_exact(self.integer(right)?.value())
            }
            Comparison::IntegerFloat => {
                let left = self.integer(left)?.value();
                self.float(right)?
                    .compare_exact(left)
                    .map(Ordering::reverse)
            }
            Comparison::Addresses => {
                let left = self.pointer_or_zero(left)?;
                Some(left.cmp(&self.pointer_or_zero(right)?))
            }
            Comparison::Bools => {
                let left = self.truth(left)?;
                Some(left.cmp(&self.truth(right)?))
            }
            Comparison::Texts => {
                let (Value::Text(left), Value::Text(right)) = (self.eval(left)?, self.eval(right)?)
                else {
                    return Self::invariant("the binder compares strings with strings");
                };

                Some(if left == right {
                    Ordering::Equal
                } else {
                    Ordering::Less
                })
            }
            Comparison::Dynamic => {
                let span = left.span.to(right.span);
                let left = self.dynamic(left)?;
                let right = self.dynamic(right)?;
                return Self::at(span, dynamic::compare(op, &left, &right));
            }
            Comparison::Interfaces => {
                let span = left.span.to(right.span);
                let left = self.place(left)?;
                let right = self.place(right)?;
                let equal = Self::at(span, self.machine.interfaces_equal(&left, &right))?;
                return Ok(equal == (op == BinaryOp::Eq));
            }
            Comparison::Text => {
                let place = self.place(left)?;
                let Value::Text(literal) = self.eval(right)? else {
                    return Self::invariant("the binder compares text with a string");
                };

                let equal = self.text_equals(&place, &literal, left.span)?;
                Some(if equal {
                    Ordering::Equal
                } else {
                    Ordering::Less
                })
            }
        };

        Ok(match (op, ordering) {
            (BinaryOp::Ne, None) => true,
            (_, None) => false,
            (BinaryOp::Eq, Some(order)) => order == Ordering::Equal,
            (BinaryOp::Ne, Some(order)) => order != Ordering::Equal,
            (BinaryOp::Lt, Some(order)) => order == Ordering::Less,
            (BinaryOp::Le, Some(order)) => order != Ordering::Greater,
            (BinaryOp::Gt, Some(order)) => order == Ordering::Greater,
            (BinaryOp::Ge, Some(order)) => order != Ordering::Less,
            _ => return Self::invariant("only comparisons compare"),
        })
    }

    fn pointer_or_zero(&mut self, node: &Node<M::Object, M::Step>) -> Result<u64, Halt> {
        match self.eval(node)? {
            Value::Pointer(address) => Ok(address),
            Value::Int(_) => Ok(0),
            _ => Self::invariant("the binder compares pointers with pointers and zero"),
        }
    }

    fn text_equals(&mut self, place: &M::Place, literal: &[u8], span: Span) -> Result<bool, Halt> {
        let Some(text) = Self::at(span, self.machine.text(place))? else {
            return Err(Self::error(
                span,
                ErrorKind::Type,
                "the value holds no text",
            ));
        };

        let read = text.bytes.as_ref();
        match text.completion {
            TextCompletion::Complete => Ok(read == literal),

            _ if !literal.starts_with(read) => Ok(false),
            completion => Err(Halt::Missing {
                state: Box::new(unavailable(incomplete(completion))),
                cause: span,
            }),
        }
    }

    fn text_length(&mut self, place: &M::Place, span: Span) -> Result<u64, Halt> {
        if let Some(length) = Self::at(span, self.machine.presented_length(place))? {
            return Ok(length);
        }

        let Some(text) = Self::at(span, self.machine.text(place))? else {
            return Err(Self::error(
                span,
                ErrorKind::Type,
                "the value holds no text",
            ));
        };

        match text.completion {
            TextCompletion::Complete => Ok(u64::try_from(text.bytes.len()).unwrap_or(u64::MAX)),
            TextCompletion::Truncated {
                length: Some(length),
            }
            | TextCompletion::Limited {
                length: Some(length),
                ..
            } => Ok(length),
            completion => Err(Halt::Missing {
                state: Box::new(unavailable(incomplete(completion))),
                cause: span,
            }),
        }
    }
}

fn float_bits(value: microscope_core::FloatValue) -> u128 {
    match value {
        microscope_core::FloatValue::Binary16(bits)
        | microscope_core::FloatValue::BFloat16(bits) => u128::from(bits),
        microscope_core::FloatValue::Binary128(bits) => bits,
        microscope_core::FloatValue::Binary32(bits) => u128::from(bits),
        microscope_core::FloatValue::Binary64(bits) => u128::from(bits),
        microscope_core::FloatValue::X87Extended {
            significand,
            sign_exponent,
        } => u128::from(sign_exponent) << 64 | u128::from(significand),
    }
}

pub(in crate::eval) const fn incomplete(completion: TextCompletion) -> VariableUnavailableReason {
    match completion {
        TextCompletion::Unreadable { address } => VariableUnavailableReason::MemoryInaccessible {
            address,
            requested: 1,
            completed: 0,
            next_address: address,
        },
        TextCompletion::Limited { exhaustion, .. } => {
            VariableUnavailableReason::InspectionLimit(exhaustion)
        }
        _ => VariableUnavailableReason::EvaluationLimit,
    }
}
