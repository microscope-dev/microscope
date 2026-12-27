//! Assignment encoding, slicing/key evaluation, and [`InspectedValue`] presentation.

use super::super::dynamic;
use super::super::error::ErrorKind;
use super::super::ir::{KeyNode, Node, Op};
use super::super::number::{Bits, Exact, Float, FloatFormat, IntType, Integer};
use super::super::syntax::Span;
use super::super::target::{
    Key, Loaded, LoadedValue, MAX_TUPLE_DEPTH, MAX_TUPLE_KEYS, Machine, Rules,
};
use super::super::types::{self, Category, Ty, category, size_of, type_info};
use super::{
    Assigned, Evaluated, Halt, Interpreter, Outcome, Value, float_bits, incomplete, scalar,
    unavailable,
};
use microscope_core::{
    ByteOrder, DereferenceState, InspectedValue, ScalarValue, TextCompletion, ValueChildren,
    VariableState, VariableValue, VariableValueSource, VirtualAddress,
};

impl<M: Machine> Interpreter<'_, M> {
    pub(super) fn assign(
        &mut self,
        target: &Node<M::Object, M::Step>,
        value: &Node<M::Object, M::Step>,
        span: Span,
    ) -> Result<Outcome<M::Place>, Halt> {
        if matches!(target.ty, Ty::Dynamic) {
            if matches!(value.ty, Ty::Null) {
                return Ok(Outcome::AssignDynamic {
                    value: Assigned::Nothing,
                    span,
                });
            }
            let assigned = self.eval(value)?;
            return Ok(Outcome::AssignDynamic {
                value: Self::assigned(assigned, value.span)?,
                span,
            });
        }

        let fitted = self.eval(value)?;
        if let Op::Register(register) = &target.op {
            return Ok(Outcome::AssignRegister {
                register: register.clone(),
                bytes: self.encode(&fitted, usize::from(register.width / 8)),
                span,
            });
        }

        let place = self.place(target)?;
        let size = size_of(self.machine, &target.ty)
            .and_then(|size| usize::try_from(size).ok())
            .ok_or_else(|| Self::error(target.span, ErrorKind::Type, "the target has no size"))?;
        Ok(Outcome::Assign {
            target: place,
            bytes: self.encode(&fitted, size),
            whole: matches!(target.op, Op::Object(_)),
            span,
        })
    }

    fn assigned(value: Value<M::Place>, span: Span) -> Result<Assigned<M::Place>, Halt> {
        let refuse = |what: &str| {
            Self::error(
                span,
                ErrorKind::Assignment,
                format!("{what} cannot be given to a variable of a dynamic type"),
            )
        };
        let float = |float: Float| {
            let wide = float.convert(FloatFormat::Binary64);
            let same = float.is_nan()
                || wide.convert(float.format()).compare(float) == Some(std::cmp::Ordering::Equal);
            match (same, wide.to_value()) {
                (true, microscope_core::FloatValue::Binary64(bits)) => {
                    Ok(Assigned::Float(f64::from_bits(bits)))
                }
                _ => Err(refuse("a float wider than 64 bits")),
            }
        };

        match value {
            Value::Int(integer) => Ok(Assigned::Integer(integer.value())),
            Value::Float(value) => float(value),
            Value::Bool(value) => Ok(Assigned::Bool(value)),
            Value::Text(bytes) => String::from_utf8(bytes)
                .map(Assigned::Text)
                .map_err(|_| refuse("text that is not UTF-8")),
            Value::Place(place) => Ok(Assigned::Object(place)),
            Value::Loaded(loaded) if loaded.language == Some(Rules::JavaScript) => {
                match loaded.value {
                    LoadedValue::Nothing => Ok(Assigned::Nothing),
                    LoadedValue::Undefined => Ok(Assigned::Undefined),
                    LoadedValue::Bool(value) => Ok(Assigned::Bool(value)),
                    LoadedValue::Int(value) => Ok(Assigned::BigInt(value)),
                    LoadedValue::Float(value) => float(value),
                    LoadedValue::Text(text)
                        if matches!(text.completion, microscope_core::TextCompletion::Complete) =>
                    {
                        String::from_utf8(text.bytes.to_vec())
                            .map(Assigned::Text)
                            .map_err(|_| refuse("text that is not UTF-8"))
                    }
                    LoadedValue::Text(_) => Err(refuse("text that was not read whole")),
                    _ => Err(refuse("a JavaScript value of this type")),
                }
            }
            Value::Loaded(loaded) => match loaded.value {
                LoadedValue::Nothing => Ok(Assigned::Nothing),
                LoadedValue::Bool(value) => Ok(Assigned::Bool(value)),
                LoadedValue::Int(value) => Ok(Assigned::Integer(value)),
                LoadedValue::Float(value) => float(value),
                _ => Err(refuse("a value of this type")),
            },
            Value::Raw(_) | Value::Pointer(_) => Err(refuse("a value of a program's type")),
        }
    }

    /// Assignments require exact, lossless fitting into the target type rather
    /// than silently truncating or rounding as C casts do.
    pub(super) fn fit(
        &mut self,
        ty: &Ty,
        operand: &Node<M::Object, M::Step>,
    ) -> Evaluated<M::Place> {
        let span = operand.span;
        let value = scalar(self.eval(operand)?);
        let shown = match &value {
            Value::Int(integer) => integer.value().to_string(),
            Value::Float(float) => float.to_string(),
            Value::Bool(value) => value.to_string(),
            Value::Pointer(address) => format!("{address:#x}"),
            _ => "the value".to_owned(),
        };

        let refuse = |interpreter: &Self| {
            Self::error(
                span,
                ErrorKind::Assignment,
                format!(
                    "{shown} does not fit `{}` exactly",
                    types::type_name(interpreter.machine, ty)
                ),
            )
        };

        let exact_integer = |value: &Value<M::Place>| match value {
            Value::Int(integer) => Some(integer.value()),
            Value::Bool(value) => Some(Exact::from(u128::from(*value))),
            Value::Pointer(address) => Some(Exact::from(u128::from(*address))),
            Value::Float(float) => float.to_int(IntType::I128).ok().and_then(|bits| {
                (float.compare_exact(bits.value()) == Some(std::cmp::Ordering::Equal))
                    .then(|| bits.value())
            }),
            _ => None,
        };

        Ok(match category(self.machine, ty) {
            Category::Integer { int: Some(int), .. } => {
                let bits = exact_integer(&value)
                    .and_then(|exact| Bits::exactly(int, exact).ok())
                    .ok_or_else(|| refuse(self))?;
                Value::Int(Integer::Typed(bits))
            }
            Category::Float(format) => {
                let fitted = match value {
                    Value::Float(float) => {
                        let converted = float.convert(format);
                        let round_trip = converted.convert(float.format());
                        let same = float.is_nan()
                            || round_trip.compare(float) == Some(std::cmp::Ordering::Equal);
                        same.then_some(converted)
                    }
                    Value::Int(integer) => {
                        let converted = Float::from_exact(integer.value(), format);
                        (converted.compare_exact(integer.value())
                            == Some(std::cmp::Ordering::Equal))
                        .then_some(converted)
                    }
                    _ => None,
                };

                Value::Float(fitted.ok_or_else(|| refuse(self))?)
            }
            Category::Bool => match exact_integer(&value) {
                Some(exact) if exact.is_zero() => Value::Bool(false),
                Some(exact) if exact == Exact::from(1_u128) => Value::Bool(true),
                _ => return Err(refuse(self)),
            },
            Category::Pointer(_) => {
                let exact = exact_integer(&value).ok_or_else(|| refuse(self))?;
                Value::Pointer(self.address_value(exact, span)?)
            }
            _ => return Err(refuse(self)),
        })
    }

    pub(super) fn range(
        &mut self,
        base: &Node<M::Object, M::Step>,
        start: Option<&Node<M::Object, M::Step>>,
        end: Option<&Node<M::Object, M::Step>>,
        span: Span,
    ) -> Result<Outcome<M::Place>, Halt> {
        let start = start.map(|start| self.index(start)).transpose()?;
        let end = end.map(|end| self.index(end)).transpose()?;
        let place = self.place(base)?;
        let presented = Self::at(base.span, self.machine.present(&place))?;
        let bounds = match &presented.state {
            VariableState::Available {
                value: VariableValue::Array { dimensions },
                ..
            } => dimensions
                .first()
                .map(|dimension| (dimension.lower_bound, dimension.count)),
            VariableState::Available {
                value: VariableValue::Slice { length, .. },
                ..
            } => Some((0, *length)),
            _ => None,
        };

        let (start, end) = match bounds {
            Some((lower, count)) => {
                let upper = lower + i128::from(count);
                let (start, end) = (start.unwrap_or(lower), end.unwrap_or(upper));
                if start < lower || start > end || end > upper {
                    return Err(Self::error(
                        span,
                        ErrorKind::Bounds,
                        format!("{start}..{end} is outside {lower}..{upper}"),
                    ));
                }

                (start, end)
            }

            None => (start.unwrap_or(0), end.unwrap_or(0)),
        };

        Ok(Outcome::Range {
            base: presented,
            start,
            end,
        })
    }

    pub(super) fn text_slice(
        &mut self,
        base: &Node<M::Object, M::Step>,
        start: Option<&Node<M::Object, M::Step>>,
        end: Option<&Node<M::Object, M::Step>>,
        span: Span,
    ) -> Evaluated<M::Place> {
        let start = start.map(|start| self.index(start)).transpose()?;
        let end = end.map(|end| self.index(end)).transpose()?;

        let (computed, stored) = match self.eval(base)? {
            Value::Text(bytes) => (Some(bytes), None),
            Value::Place(place) => {
                let stored =
                    Self::at(base.span, self.machine.text_span(&place))?.ok_or_else(|| {
                        Self::error(base.span, ErrorKind::Type, "the value holds no text")
                    })?;
                (None, Some(stored))
            }
            _ => return Self::invariant("the binder slices text and places only"),
        };

        let length = match (&computed, &stored) {
            (Some(bytes), _) => bytes.len() as u64,
            (_, Some(stored)) => stored.length,
            _ => return Self::invariant("text is computed or stored"),
        };

        let (start, end) = (
            start.unwrap_or(0),
            end.unwrap_or_else(|| i128::from(length)),
        );
        if start < 0 || start > end || end > i128::from(length) {
            return Err(Self::error(
                span,
                ErrorKind::Bounds,
                format!("{start}..{end} is outside the text's {length} bytes"),
            ));
        }

        let (first, last) = (
            usize::try_from(start).unwrap_or(usize::MAX),
            usize::try_from(end).unwrap_or(usize::MAX),
        );
        Ok(Value::Text(match (computed, stored) {
            (Some(bytes), _) => match bytes.get(first..last) {
                Some(slice) => slice.to_vec(),
                None => return Self::invariant("a checked slice is inside its text"),
            },
            (_, Some(stored)) => {
                let address = stored
                    .address
                    .checked_add(u64::try_from(start).unwrap_or(u64::MAX))
                    .ok_or_else(|| {
                        Self::error(span, ErrorKind::Arithmetic, "the text is outside memory")
                    })?;
                Self::at(span, self.machine.read(address, last - first))?
            }
            _ => return Self::invariant("text is computed or stored"),
        }))
    }

    pub(super) fn key(&mut self, key: &KeyNode<M::Object, M::Step>) -> Result<Key, Halt> {
        let node = match key {
            KeyNode::Value(node) => node,
            KeyNode::Tuple(items) => {
                let mut keys = Vec::with_capacity(items.len());
                for item in items {
                    keys.push(self.key(item)?);
                }

                return Ok(Key::Tuple(keys));
            }
        };

        Ok(match self.eval(node)? {
            Value::Int(integer) => Key::Integer(integer.value()),
            Value::Float(value) => Key::Float(value),
            Value::Bool(value) => Key::Bool(value),
            Value::Pointer(address) => Key::Address(address),
            Value::Text(bytes) => Key::Text(bytes),
            Value::Loaded(loaded) => Self::at(node.span, dynamic::key(&loaded))?,
            Value::Place(place) if matches!(node.ty, Ty::Dynamic) => {
                Key::Object(Self::at(node.span, self.machine.dynamic_key(&place))?)
            }
            Value::Place(place) => self.held_key(&place, node.span, 0)?,
            Value::Raw(_) => return Self::invariant("the binder loads raw keys"),
        })
    }

    fn held_key(&mut self, place: &M::Place, span: Span, depth: usize) -> Result<Key, Halt> {
        if let Some(text) = Self::at(span, self.machine.text(place))? {
            if text.completion != TextCompletion::Complete {
                return Err(Halt::Missing {
                    state: Box::new(unavailable(incomplete(text.completion))),
                    cause: span,
                });
            }

            return Ok(Key::Text(text.bytes.to_vec()));
        }

        if let Some(elements) = Self::at(span, self.machine.tuple_elements(place))? {
            if elements.len() > MAX_TUPLE_KEYS || depth + 1 >= MAX_TUPLE_DEPTH {
                return Err(Self::error(
                    span,
                    ErrorKind::Limit,
                    format!(
                        "a tuple key may hold at most {MAX_TUPLE_KEYS} keys, in tuples nested \
                         at most {MAX_TUPLE_DEPTH} deep"
                    ),
                ));
            }

            let mut keys = Vec::with_capacity(elements.len());
            for element in &elements {
                Self::at(span, self.machine.charge())?;
                keys.push(self.held_key(element, span, depth + 1)?);
            }

            return Ok(Key::Tuple(keys));
        }

        let value = if depth == 0 {
            None
        } else {
            Some(Self::at(span, self.machine.load(place))?)
        };

        Ok(match value {
            Some(VariableValue::Scalar(ScalarValue::Signed(value))) => {
                Key::Integer(Exact::from(value))
            }
            Some(VariableValue::Scalar(ScalarValue::Unsigned(value))) => {
                Key::Integer(Exact::from(value))
            }
            Some(VariableValue::Enumeration { value, .. }) => Key::Integer(Exact::from(value)),
            Some(VariableValue::Scalar(ScalarValue::Floating(value))) => {
                Key::Float(Float::from_value(value))
            }
            Some(VariableValue::Scalar(ScalarValue::Boolean(value))) => Key::Bool(value),
            Some(VariableValue::Address(address)) => Key::Address(address.address.get()),
            _ => {
                return Err(Self::error(
                    span,
                    ErrorKind::Type,
                    if depth == 0 {
                        "the key holds no text and is no tuple, number, truth value, or pointer"
                    } else {
                        "an element of the key holds no text and is no tuple, number, truth \
                         value, or pointer"
                    },
                ));
            }
        })
    }

    pub(super) fn present(
        &mut self,
        node: &Node<M::Object, M::Step>,
        value: Value<M::Place>,
    ) -> Result<InspectedValue, Halt> {
        let span = node.span;
        let ty = &node.ty;
        let value = match value {
            Value::Place(place) => return Self::at(span, self.machine.present(&place)),
            Value::Raw(address) => {
                let loaded = self.read_raw(ty, address, span)?;
                return self.present_computed(ty, &loaded, Some(address), span);
            }
            Value::Text(bytes) => return Ok(self.present_text(ty, bytes)),
            Value::Loaded(loaded) if loaded.language.is_some() => {
                return self.present_loaded(ty, loaded, span);
            }
            value => scalar(value),
        };

        if !matches!(ty, Ty::Program(_)) && self.machine.language() == Some(Rules::Python) {
            let loaded = match &value {
                Value::Bool(v) => Some(Loaded {
                    type_name: "bool".into(),
                    language: Some(Rules::Python),
                    value: LoadedValue::Bool(*v),
                }),
                Value::Int(v) => Some(Loaded {
                    type_name: "int".into(),
                    language: Some(Rules::Python),
                    value: LoadedValue::Int(v.value()),
                }),
                Value::Float(v) => Some(Loaded {
                    type_name: "float".into(),
                    language: Some(Rules::Python),
                    value: LoadedValue::Float(*v),
                }),
                _ => None,
            };
            if let Some(loaded) = loaded {
                return self.present_loaded(ty, loaded, span);
            }
        }

        let ty = match (ty, &value) {
            (Ty::Dynamic, Value::Int(_)) => &Ty::Exact,
            (Ty::Dynamic, Value::Float(value)) => &Ty::Float(value.format()),
            (Ty::Dynamic, Value::Bool(_)) => &Ty::Bool,
            (ty, _) => ty,
        };

        self.present_computed(ty, &value, None, span)
    }

    fn present_loaded(
        &mut self,
        ty: &Ty,
        loaded: Loaded,
        span: Span,
    ) -> Result<InspectedValue, Halt> {
        let (Some(language), Some(summary)) = (loaded.language, dynamic::shown(&loaded)) else {
            return Self::invariant("operations compute numbers and truth values");
        };

        let type_name = std::sync::Arc::clone(&loaded.type_name);
        let value = scalar(Value::Loaded(loaded));
        let ty = match (ty, &value) {
            (Ty::Dynamic, Value::Int(_)) => &Ty::Exact,
            (Ty::Dynamic, Value::Float(value)) => &Ty::Float(value.format()),
            (Ty::Dynamic, Value::Bool(_)) => &Ty::Bool,
            (ty, _) => ty,
        };

        let mut presented = self.present_computed(ty, &value, None, span)?;
        if let Some(info) = &mut presented.type_info {
            info.name = type_name;
        }

        if let VariableState::Available { presentation, .. } = &mut presented.state {
            let header = match language {
                Rules::Python => "Python objects",
                Rules::JavaScript => "JavaScript values",
            };
            *presentation = Some(std::sync::Arc::new(microscope_core::Presentation {
                view: std::sync::Arc::new(microscope_core::ViewName {
                    source: "microscope".into(),
                    line: 0,
                    header: header.into(),
                    extend: false,
                }),
                shape: microscope_core::PresentedShape::Value,
                count: None,
                summary: summary.into(),
                detail: None,
                children: ValueChildren::NotApplicable,
                problem: None,
                number: None,
                presented: None,
                visualizers: std::sync::Arc::from([]),
            }));
        }

        Ok(presented)
    }

    fn present_computed(
        &mut self,
        ty: &Ty,
        value: &Value<M::Place>,
        address: Option<u64>,
        span: Span,
    ) -> Result<InspectedValue, Halt> {
        let size = size_of(self.machine, ty).and_then(|size| usize::try_from(size).ok());
        if let (Ty::Program(reference), Some(size)) = (ty, size) {
            let bytes = self.encode(value, size);
            return Self::at(span, self.machine.present_bytes(*reference, &bytes));
        }

        if let (Ty::Pointer(pointee), Value::Pointer(address)) = (ty, value) {
            let pointee = match pointee.as_ref() {
                Ty::Program(reference) => Some(*reference),
                _ => None,
            };

            let info = type_info(self.machine, ty);
            return Self::at(span, self.machine.present_pointer(*address, pointee, info));
        }

        let scalar = match value {
            Value::Int(integer) => {
                let integer = *integer;
                let value = integer.value();
                let signed = matches!(integer, Integer::Typed(bits) if bits.ty().is_signed());
                match (signed, value.to_u128(), value.to_i128()) {
                    (false, Some(unsigned), _) => {
                        VariableValue::Scalar(ScalarValue::Unsigned(unsigned))
                    }
                    (_, _, Some(signed)) => VariableValue::Scalar(ScalarValue::Signed(signed)),
                    _ => return Self::invariant("exact integers fit i128 or u128"),
                }
            }
            Value::Float(value) => VariableValue::Scalar(ScalarValue::Floating(value.to_value())),
            Value::Bool(value) => VariableValue::Scalar(ScalarValue::Boolean(*value)),
            Value::Pointer(address) => VariableValue::Address(microscope_core::AddressValue {
                function: None,
                address: VirtualAddress::new(*address),
            }),
            Value::Place(_) | Value::Raw(_) | Value::Text(_) | Value::Loaded(_) => {
                return Self::invariant("places and strings are presented elsewhere");
            }
        };

        let raw = size.map(|size| std::sync::Arc::from(self.encode_scalar(&scalar, size)));
        let state = VariableState::Available {
            source: address.map_or(VariableValueSource::Computed, |address| {
                VariableValueSource::Memory(VirtualAddress::new(address))
            }),
            raw,
            value: scalar,
            dereference: DereferenceState::NotApplicable,
            children: ValueChildren::NotApplicable,
            text: None,
            presentation: None,
        };

        Ok(self
            .machine
            .finish(Some(type_info(self.machine, ty)), state))
    }

    fn present_text(&self, ty: &Ty, bytes: Vec<u8>) -> InspectedValue {
        let text = microscope_core::TextSummary {
            extent: None,
            bytes: bytes.clone().into(),
            completion: TextCompletion::Complete,
        };

        let state = VariableState::Available {
            source: VariableValueSource::Computed,
            value: VariableValue::Slice {
                length: bytes.len() as u64,
                capacity: None,
            },
            raw: Some(bytes.into()),
            dereference: DereferenceState::NotApplicable,
            children: ValueChildren::NotApplicable,
            text: Some(std::sync::Arc::new(text)),
            presentation: None,
        };

        self.machine
            .finish(Some(type_info(self.machine, ty)), state)
    }

    fn encode(&self, value: &Value<M::Place>, size: usize) -> Vec<u8> {
        let raw = match value {
            Value::Int(integer) => match integer {
                Integer::Typed(bits) => bits.raw(),
                Integer::Exact(value) => {
                    let width = u8::try_from(size.saturating_mul(8).min(128)).unwrap_or(128);
                    IntType::new(width.max(1), false)
                        .map_or(0, |int| Bits::truncate(int, *value).raw())
                }
            },
            Value::Bool(value) => u128::from(*value),
            Value::Pointer(address) => u128::from(*address),
            Value::Float(value) => float_bits(value.to_value()),
            Value::Place(_) | Value::Raw(_) | Value::Text(_) | Value::Loaded(_) => 0,
        };

        self.ordered(raw, size)
    }

    fn encode_scalar(&self, scalar: &VariableValue, size: usize) -> Vec<u8> {
        let raw = match scalar {
            VariableValue::Scalar(ScalarValue::Signed(value)) => value.cast_unsigned(),
            VariableValue::Scalar(ScalarValue::Unsigned(value)) => *value,
            VariableValue::Scalar(ScalarValue::Boolean(value)) => u128::from(*value),
            VariableValue::Address(address) => u128::from(address.address.get()),
            VariableValue::Scalar(ScalarValue::Floating(value)) => float_bits(*value),
            _ => 0,
        };

        self.ordered(raw, size)
    }

    fn ordered(&self, raw: u128, size: usize) -> Vec<u8> {
        let mut bytes = raw.to_le_bytes().to_vec();
        bytes.resize(size, 0);
        if self.machine.byte_order() == ByteOrder::Big {
            bytes.reverse();
        }

        bytes
    }
}
