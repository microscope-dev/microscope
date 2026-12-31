//! Walks inspected debugger values and visualizer inputs into
//! `microscope_visual_v1` [`HostValue`] trees (with typed numeric array packing
//! and bounded traversal limits).

use std::sync::Arc;

use microscope_engine::{
    BaseTypeEncoding, DebuggerHandle, Evaluation, EvaluationMode, Expression, FloatValue,
    InspectedValue, InspectionLimits, NumberKind, Presentation, PresentedCount, PresentedShape,
    ScalarValue, StopContext, TextCompletion, TypeInfo, TypeKind, ValueChildRelationship,
    ValueChildren, ValueChildrenReference, VariableState, VariableValue, VisualizerInputs,
    VisualizerValue,
};
use microscope_visual::{ArrayKind, HostValue};

use super::walk::{array_row_lists, read_children_pages, record_child_name, variant_name};

pub const MOST_VALUES: u64 = 65_536;

pub const MOST_DEPTH: usize = 16;

/// Largest integer an IEEE-754 `f64` holds exactly (`Number.MAX_SAFE_INTEGER`).
pub const MOST_EXACT: u128 = (1 << 53) - 1;

#[must_use]
pub const fn input_limits() -> InspectionLimits {
    microscope_engine::MAX_INSPECTION_LIMITS
}

/// If `value` is a pointer whose pointee offers visualizers, dereferences and
/// returns that pointee; otherwise returns `value` unchanged.
pub async fn pointee_with_drawings(
    handle: &DebuggerHandle,
    context: StopContext,
    path: &str,
    value: InspectedValue,
) -> InspectedValue {
    if let VariableState::Available {
        value: VariableValue::Address(_),
        ..
    } = &value.state
        && let Ok(pointee) = Expression::parse(&format!("*({path})"))
        && let Ok(Evaluation::Value { value: pointee, .. }) = handle
            .at(context)
            .evaluate_with(&pointee, EvaluationMode::Read, input_limits())
            .await
        && let VariableState::Available {
            presentation: Some(presentation),
            ..
        } = &pointee.state
        && !presentation.visualizers.is_empty()
    {
        pointee
    } else {
        value
    }
}

pub type Walked = Result<HostValue, String>;

/// One walked visualizer input together with its optional expression path and
/// starting slice offset.
pub struct WalkedInput {
    pub name: String,
    pub value: Walked,
    pub path: Option<String>,
    pub path_offset: Option<u64>,
}

/// Bounded walker converting inspected debugger values into [`HostValue`]s.
pub struct Walk<'a> {
    handle: &'a DebuggerHandle,
    bulk_bytes: u64,
    values: u64,
}

impl<'a> Walk<'a> {
    #[must_use]
    pub const fn new(handle: &'a DebuggerHandle) -> Self {
        Self {
            handle,
            bulk_bytes: 0,
            values: 0,
        }
    }

    const fn account_bulk(&mut self, len: usize) {
        self.bulk_bytes = self.bulk_bytes.saturating_add(len as u64);
    }

    fn count(&mut self, path: &str, values: u64) -> Result<(), String> {
        self.values = self.values.saturating_add(values);
        if self.values > MOST_VALUES {
            return Err(format!(
                "`{path}`: the inputs hold more than {MOST_VALUES} values; hand over bulk data with `bytes(PTR, LEN)` or name less"
            ));
        }

        Ok(())
    }

    pub async fn inputs(&mut self, inputs: &VisualizerInputs) -> Vec<WalkedInput> {
        let mut read = Vec::new();
        for input in inputs.inputs.iter() {
            let path = input.path.as_deref().map(str::to_owned);
            let mut path_offset = None;
            let value = match &input.value {
                VisualizerValue::Value(value) => {
                    self.value(value.type_info.as_ref(), &value.state, &input.name, 0)
                        .await
                }
                VisualizerValue::Range { base, start, count } => {
                    if *start > 0 {
                        path_offset = Some(*start);
                    }
                    self.range(&base.state, *start, *count, &input.name, 0)
                        .await
                }
                VisualizerValue::Bytes(bytes) => {
                    self.account_bulk(bytes.len());
                    Ok(HostValue::Array {
                        kind: ArrayKind::U8,
                        bytes: bytes.to_vec(),
                    })
                }
                VisualizerValue::Text(text) => Ok(HostValue::Str(text.to_string())),
                VisualizerValue::Problem(problem) => Err(format!("`{}`: {problem}", input.name)),
            };

            read.push(WalkedInput {
                name: input.name.to_string(),
                value,
                path,
                path_offset,
            });
        }

        read
    }

    pub fn value<'b>(
        &'b mut self,
        type_info: Option<&'b TypeInfo>,
        state: &'b VariableState,
        path: &'b str,
        depth: usize,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Walked> + Send + 'b>> {
        Box::pin(async move {
            if depth > MOST_DEPTH {
                return Err(format!(
                    "`{path}`: the inputs nest more than {MOST_DEPTH} deep"
                ));
            }

            self.count(path, 1)?;
            let VariableState::Available {
                value: raw,
                text,
                presentation,
                children,
                ..
            } = state
            else {
                return Err(format!("`{path}`: {}", unreadable(state)));
            };

            if let Some(text) = text {
                return match &text.completion {
                    TextCompletion::Complete => Ok(HostValue::Str(
                        String::from_utf8_lossy(&text.bytes).into_owned(),
                    )),
                    TextCompletion::Truncated { .. } | TextCompletion::Limited { .. } => {
                        Err(format!(
                            "`{path}`: the string is longer than the {} bytes a drawing reads",
                            microscope_engine::TextSummary::MAX_BYTES
                        ))
                    }
                    TextCompletion::Unreadable { address } => {
                        Err(format!("`{path}`: its text at {address} cannot be read"))
                    }
                };
            }

            if let VariableValue::Variant { active, .. } = raw {
                return self.sum(active.as_deref(), children, path, depth).await;
            }

            if let Some(presentation) = presentation {
                match presentation.shape {
                    PresentedShape::Raw => {
                        return Err(format!(
                            "`{path}`: its view failed: {}",
                            presentation.summary
                        ));
                    }
                    PresentedShape::Formatted => {}
                    PresentedShape::Text => {
                        return Err(format!("`{path}`: its text cannot be read"));
                    }
                    PresentedShape::Empty => return Ok(HostValue::Null),
                    PresentedShape::Value => {
                        if let Some(inner) = &presentation.presented {
                            return self
                                .value(inner.type_info.as_ref(), &inner.state, path, depth + 1)
                                .await;
                        }

                        return self.record(&presentation.children, path, depth).await;
                    }
                    PresentedShape::Dynamic | PresentedShape::Record => {
                        return self.record(&presentation.children, path, depth).await;
                    }
                    PresentedShape::Sequence => {
                        let count = exact(presentation.count, path)?;
                        return self
                            .sequence(&presentation.children, count, None, path, depth)
                            .await;
                    }
                    PresentedShape::Map => {
                        let count = exact(presentation.count, path)?;
                        return self.map(&presentation.children, count, path, depth).await;
                    }
                }
            }

            match raw {
                VariableValue::Address(address) => {
                    return Ok(HostValue::Int(i128::from(address.address.get())));
                }
                VariableValue::Function { code, .. } => {
                    return Ok(HostValue::Int(i128::from(
                        code.map_or(0, microscope_engine::VirtualAddress::get),
                    )));
                }
                _ => {}
            }

            self.stored(type_info, raw, children, path, depth).await
        })
    }

    async fn stored(
        &mut self,
        type_info: Option<&TypeInfo>,
        raw: &VariableValue,
        children: &ValueChildren,
        path: &str,
        depth: usize,
    ) -> Walked {
        match raw {
            VariableValue::Scalar(scalar) => Ok(scalar_value(scalar, type_info)),
            VariableValue::Enumeration {
                value: number,
                matches,
            } => {
                let name = matches
                    .iter()
                    .find(|enumerator| enumerator.value == *number)
                    .map(|enumerator| enumerator.name.to_string());
                let size = type_info.and_then(|info| info.byte_size).unwrap_or(8);
                Ok(HostValue::Enum {
                    name,
                    value: Box::new(integer_value(*number, size)),
                })
            }
            VariableValue::Array { dimensions } => {
                let counts = dimensions
                    .iter()
                    .map(|dimension| dimension.count)
                    .collect::<Vec<_>>();
                let total = counts
                    .iter()
                    .try_fold(1_u64, |total, count| total.checked_mul(*count));
                let total = total.ok_or_else(|| format!("`{path}`: the array is too large"))?;
                // Each outer dimension adds a list per row, even when an
                // inner one is empty, as in `[[u8; 0]; 1 << 30]`.
                self.count(path, array_row_lists(&counts))?;
                self.sequence(children, total, Some(&counts), path, depth)
                    .await
            }
            VariableValue::Slice { length, .. } => {
                self.sequence(children, *length, None, path, depth).await
            }
            VariableValue::Record | VariableValue::Union => {
                self.record(children, path, depth).await
            }
            VariableValue::ImplicitPointer => Err(format!(
                "`{path}`: the compiler left out the pointer itself"
            )),
            VariableValue::NotAllocated | VariableValue::NotAssociated => Ok(HostValue::Null),
            _ => Err(format!("`{path}`: a value of this kind cannot be drawn")),
        }
    }

    async fn sum(
        &mut self,
        active: Option<&microscope_engine::Variant>,
        children: &ValueChildren,
        path: &str,
        depth: usize,
    ) -> Walked {
        let Some(active) = active else {
            return Err(format!(
                "`{path}`: its value matches none of its type's variants"
            ));
        };

        let members = active.members.len();
        let variant = variant_name(active).to_owned();
        if members == 0 {
            return Ok(HostValue::Record(vec![(
                "variant".to_owned(),
                HostValue::Str(variant),
            )]));
        }

        let children = self.children(children, path).await?;
        let mut payload = children
            .iter()
            .skip(children.len().saturating_sub(members))
            .cloned()
            .collect::<Vec<_>>();

        if let [only] = &payload[..]
            && record_child_name(only).as_deref() == Some(variant.as_str())
            && let VariableState::Available {
                presentation,
                children,
                ..
            } = &only.state
            && presentation
                .as_deref()
                .is_none_or(Presentation::is_rust_tuple)
        {
            payload = self.children(children, path).await?;
        }

        if payload.is_empty() {
            return Ok(HostValue::Record(vec![(
                "variant".to_owned(),
                HostValue::Str(variant),
            )]));
        }

        let payload = if let [only] = &payload[..] {
            self.value(
                Some(&only.type_info),
                &only.state,
                &format!("{path}.{variant}"),
                depth + 1,
            )
            .await?
        } else {
            let mut fields = Vec::new();
            for child in &payload {
                let name = record_child_name(child).unwrap_or_default();
                let value = self
                    .value(
                        Some(&child.type_info),
                        &child.state,
                        &format!("{path}.{name}"),
                        depth + 1,
                    )
                    .await?;
                fields.push((name, value));
            }

            tuple_or_record(fields)
        };

        Ok(HostValue::Record(vec![
            ("variant".to_owned(), HostValue::Str(variant)),
            ("value".to_owned(), payload),
        ]))
    }

    async fn record(&mut self, children: &ValueChildren, path: &str, depth: usize) -> Walked {
        let children = self.children(children, path).await?;
        let mut members = Vec::new();
        for child in &children {
            let Some(name) = record_child_name(child) else {
                continue;
            };

            let value = self
                .value(
                    Some(&child.type_info),
                    &child.state,
                    &format!("{path}.{name}"),
                    depth + 1,
                )
                .await?;
            members.push((name, value));
        }

        Ok(tuple_or_record(members))
    }

    async fn map(
        &mut self,
        children: &ValueChildren,
        count: u64,
        path: &str,
        depth: usize,
    ) -> Walked {
        let ValueChildren::Available(reference) = children else {
            return Err(format!("`{path}`: its entries cannot be read"));
        };

        self.count(path, count.saturating_mul(2))?;
        let mut entries = Vec::new();
        for child in self.page(reference, 0, count, path).await? {
            let ValueChildRelationship::Entry { index, key } = &child.relationship else {
                continue;
            };

            let at = format!("{path}[{index}]");
            let key = self
                .value(Some(&key.type_info), &key.state, &at, depth + 1)
                .await?;
            let value = self
                .value(Some(&child.type_info), &child.state, &at, depth + 1)
                .await?;
            entries.push((key, value));
        }

        Ok(HostValue::Map(entries))
    }

    async fn range(
        &mut self,
        state: &VariableState,
        start: u64,
        count: u64,
        path: &str,
        depth: usize,
    ) -> Walked {
        let VariableState::Available {
            value: raw,
            children,
            ..
        } = state
        else {
            return Err(format!("`{path}`: {}", unreadable(state)));
        };

        match raw {
            VariableValue::Array { dimensions } => {
                let mut counts = dimensions
                    .iter()
                    .map(|dimension| dimension.count)
                    .collect::<Vec<_>>();
                let inner = counts
                    .iter()
                    .skip(1)
                    .try_fold(1_u64, |acc, d| acc.checked_mul(*d))
                    .ok_or_else(|| format!("`{path}`: the array is too large"))?;
                if let Some(first) = counts.first_mut() {
                    *first = count;
                } else {
                    counts.push(count);
                }
                let flat_start = start
                    .checked_mul(inner)
                    .ok_or_else(|| format!("`{path}`: the slice is too large"))?;
                let flat_count = count
                    .checked_mul(inner)
                    .ok_or_else(|| format!("`{path}`: the slice is too large"))?;
                self.count(path, array_row_lists(&counts))?;
                self.sequence_range(children, flat_start, flat_count, Some(&counts), path, depth)
                    .await
            }
            VariableValue::Slice { .. } => {
                self.sequence_range(children, start, count, None, path, depth)
                    .await
            }
            _ => Err(format!("`{path}`: a value of this kind cannot be sliced")),
        }
    }

    async fn sequence(
        &mut self,
        children: &ValueChildren,
        count: u64,
        dimensions: Option<&[u64]>,
        path: &str,
        depth: usize,
    ) -> Walked {
        self.sequence_range(children, 0, count, dimensions, path, depth)
            .await
    }

    async fn sequence_range(
        &mut self,
        children: &ValueChildren,
        start: u64,
        count: u64,
        dimensions: Option<&[u64]>,
        path: &str,
        depth: usize,
    ) -> Walked {
        let ValueChildren::Available(reference) = children else {
            return if count == 0 {
                Ok(HostValue::List(Vec::new()))
            } else {
                Err(format!("`{path}`: its elements cannot be read"))
            };
        };

        let room = microscope_engine::MAX_DRAWING_BYTES.saturating_sub(self.bulk_bytes);
        let numbers = self
            .handle
            .numbers_range(Arc::clone(reference), start, Some(count), room)
            .await
            .map_err(|error| format!("`{path}`: {error}"))?;
        if let Some(numbers) = numbers.filter(|numbers| numbers.count == count) {
            self.count(path, count / 64)?;
            self.account_bulk(numbers.bytes.len());
            return Ok(rows(
                array_kind(numbers.kind),
                &numbers.bytes,
                dimensions.unwrap_or(&[count]),
            ));
        }

        self.count(path, count)?;
        let children = self.page(reference, start, count, path).await?;

        let kinds = children
            .iter()
            .map(|child| number_kind(&child.type_info, &child.state))
            .collect::<Vec<_>>();
        if let Some(Some(first)) = kinds.first()
            && kinds.iter().all(|kind| *kind == Some(*first))
        {
            let mut bytes = Vec::with_capacity(children.len() * first.element_size());
            for child in &children {
                let VariableState::Available {
                    value: VariableValue::Scalar(scalar),
                    ..
                } = &child.state
                else {
                    return Err(format!("`{path}`: its numbers are not all scalars"));
                };

                number_bytes(*first, scalar, &mut bytes);
            }

            self.account_bulk(bytes.len());
            return Ok(rows(*first, &bytes, dimensions.unwrap_or(&[count])));
        }

        let mut items = Vec::with_capacity(children.len());
        for (index, child) in children.iter().enumerate() {
            items.push(
                self.value(
                    Some(&child.type_info),
                    &child.state,
                    &format!("{path}[{}]", start + index as u64),
                    depth + 1,
                )
                .await?,
            );
        }

        Ok(nest(items, dimensions.unwrap_or(&[count])))
    }

    async fn children(
        &self,
        children: &ValueChildren,
        path: &str,
    ) -> Result<Vec<microscope_engine::ValueChild>, String> {
        match children {
            ValueChildren::NotApplicable => Ok(Vec::new()),
            ValueChildren::Unavailable(reason) => Err(format!("`{path}`: {reason}")),
            ValueChildren::Available(reference) => {
                self.page(reference, 0, reference.total(), path).await
            }
        }
    }

    async fn page(
        &self,
        reference: &Arc<ValueChildrenReference>,
        start: u64,
        count: u64,
        path: &str,
    ) -> Result<Vec<microscope_engine::ValueChild>, String> {
        let mut limits = input_limits();
        let pages = read_children_pages(self.handle, reference, start, count, &mut limits, false)
            .await
            .map_err(|error| format!("`{path}`: {error}"))?;
        if let Some((next, completion)) = pages.stopped_at {
            return Err(format!(
                "`{path}`: reading its children stopped at {next}: {completion:?}"
            ));
        }
        if let Some(exhaustion) = pages.exhaustion {
            let next = start.saturating_add(pages.children.len() as u64);
            if next < start.saturating_add(count) {
                return Err(format!(
                    "`{path}`: reading its children stopped at {next}: {exhaustion:?}"
                ));
            }
        }

        Ok(pages.children)
    }
}

fn exact(count: Option<PresentedCount>, path: &str) -> Result<u64, String> {
    match count {
        Some(PresentedCount::Exact(count)) => Ok(count),
        Some(PresentedCount::AtLeast(count)) => Err(format!(
            "`{path}`: it has at least {count} elements, too many to count"
        )),
        None => Ok(0),
    }
}

fn unsigned_host_value(value: u128) -> HostValue {
    i128::try_from(value).map_or(HostValue::Wide(value), HostValue::Int)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "size <= 4 guarantees the integer fits in i32/u32 and therefore exactly in f64"
)]
fn integer_value(value: microscope_engine::IntegerValue, size: u64) -> HostValue {
    match value {
        microscope_engine::IntegerValue::Signed(value) => {
            if size <= 4
                && let Ok(small) = i64::try_from(value)
            {
                HostValue::Num(small as f64)
            } else {
                HostValue::Int(value)
            }
        }
        microscope_engine::IntegerValue::Unsigned(value) => {
            if size <= 4
                && let Ok(small) = i64::try_from(value)
            {
                HostValue::Num(small as f64)
            } else {
                unsigned_host_value(value)
            }
        }
    }
}

fn tuple_or_record(members: Vec<(String, HostValue)>) -> HostValue {
    let tuple = !members.is_empty()
        && members
            .iter()
            .enumerate()
            .all(|(index, (name, _))| *name == format!("__{index}"));
    if tuple {
        HostValue::List(members.into_iter().map(|(_, value)| value).collect())
    } else {
        HostValue::Record(members)
    }
}

fn rows(kind: ArrayKind, bytes: &[u8], dimensions: &[u64]) -> HostValue {
    match dimensions {
        [] | [_] => HostValue::Array {
            kind,
            bytes: bytes.to_vec(),
        },
        [outer, inner @ ..] => {
            let outer_usize = usize::try_from(*outer).unwrap_or(0);
            let each_bytes = bytes.len().checked_div(outer_usize).unwrap_or(0);
            HostValue::List(
                (0..outer_usize)
                    .map(|row| {
                        let start = row.saturating_mul(each_bytes);
                        let end = start.saturating_add(each_bytes).min(bytes.len());
                        rows(kind, bytes.get(start..end).unwrap_or(&[]), inner)
                    })
                    .collect(),
            )
        }
    }
}

fn nest(items: Vec<HostValue>, dimensions: &[u64]) -> HostValue {
    match dimensions {
        [] | [_] => HostValue::List(items),
        [outer, inner @ ..] => {
            let each = items.len() / usize::try_from(*outer).unwrap_or(1).max(1);
            let mut items = items.into_iter();
            HostValue::List(
                (0..*outer)
                    .map(|_| nest(items.by_ref().take(each).collect(), inner))
                    .collect(),
            )
        }
    }
}

const fn array_kind(kind: NumberKind) -> ArrayKind {
    match kind {
        NumberKind::I8 => ArrayKind::I8,
        NumberKind::U8 => ArrayKind::U8,
        NumberKind::I16 => ArrayKind::I16,
        NumberKind::U16 => ArrayKind::U16,
        NumberKind::I32 => ArrayKind::I32,
        NumberKind::U32 => ArrayKind::U32,
        NumberKind::I64 => ArrayKind::I64,
        NumberKind::U64 => ArrayKind::U64,
        NumberKind::F32 => ArrayKind::F32,
        NumberKind::F64 => ArrayKind::F64,
    }
}

fn number_kind(type_info: &TypeInfo, state: &VariableState) -> Option<ArrayKind> {
    let VariableState::Available {
        value: VariableValue::Scalar(scalar),
        text: None,
        ..
    } = state
    else {
        return None;
    };

    if wide_character(type_info) {
        return None;
    }

    Some(match (scalar, type_info.byte_size?) {
        (ScalarValue::Signed(_), 1) => ArrayKind::I8,
        (ScalarValue::Unsigned(_), 1) => ArrayKind::U8,
        (ScalarValue::Signed(_), 2) => ArrayKind::I16,
        (ScalarValue::Unsigned(_), 2) => ArrayKind::U16,
        (ScalarValue::Signed(_), 4) => ArrayKind::I32,
        (ScalarValue::Unsigned(_), 4) => ArrayKind::U32,
        (ScalarValue::Signed(_), 8) => ArrayKind::I64,
        (ScalarValue::Unsigned(_), 8) => ArrayKind::U64,
        (ScalarValue::Floating(FloatValue::Binary32(_)), _) => ArrayKind::F32,
        (ScalarValue::Floating(FloatValue::Binary64(_)), _) => ArrayKind::F64,
        _ => return None,
    })
}

fn number_bytes(kind: ArrayKind, scalar: &ScalarValue, bytes: &mut Vec<u8>) {
    let integer = match scalar {
        ScalarValue::Signed(value) => u128::from_ne_bytes(value.to_ne_bytes()),
        ScalarValue::Unsigned(value) => *value,
        ScalarValue::Floating(FloatValue::Binary32(bits)) => u128::from(*bits),
        ScalarValue::Floating(FloatValue::Binary64(bits)) => u128::from(*bits),
        _ => 0,
    };

    let size = kind.element_size();
    bytes.extend(integer.to_le_bytes().into_iter().take(size));
}

const fn wide_character(type_info: &TypeInfo) -> bool {
    matches!(
        &type_info.kind,
        TypeKind::Base(base)
            if matches!(base.encoding, BaseTypeEncoding::SignedCharacter | BaseTypeEncoding::UnsignedCharacter)
                && base.byte_size > 1
    )
}

#[expect(
    clippy::cast_precision_loss,
    reason = "size <= 4 guarantees the integer fits in i32/u32 and therefore exactly in f64"
)]
fn scalar_value(scalar: &ScalarValue, type_info: Option<&TypeInfo>) -> HostValue {
    let size = type_info
        .and_then(|info| info.byte_size)
        .unwrap_or_else(|| {
            let exact = match scalar {
                ScalarValue::Signed(value) => value.unsigned_abs() <= MOST_EXACT,
                ScalarValue::Unsigned(value) => *value <= MOST_EXACT,
                _ => false,
            };

            if exact { 4 } else { 8 }
        });
    let character = type_info.is_some_and(wide_character);

    match scalar {
        ScalarValue::Boolean(value) => HostValue::Bool(*value),
        ScalarValue::Signed(value) if character => {
            character_value(u128::from_ne_bytes(value.to_ne_bytes()))
        }
        ScalarValue::Unsigned(value) if character => character_value(*value),
        ScalarValue::Signed(value) if size <= 4 => {
            HostValue::Num(i64::try_from(*value).unwrap_or_default() as f64)
        }
        ScalarValue::Unsigned(value) if size <= 4 => {
            HostValue::Num(i64::try_from(*value).unwrap_or_default() as f64)
        }
        ScalarValue::Signed(value) => HostValue::Int(*value),
        ScalarValue::Unsigned(value) => unsigned_host_value(*value),
        ScalarValue::Wide { signed, bytes } => wide_value(*signed, bytes),
        ScalarValue::Floating(value) => HostValue::Num(float_number(*value)),
        ScalarValue::Complex { real, imaginary } => HostValue::Record(vec![
            ("real".to_owned(), HostValue::Num(float_number(*real))),
            ("imag".to_owned(), HostValue::Num(float_number(*imaginary))),
        ]),
    }
}

fn wide_value(signed: bool, bytes: &[u8]) -> HostValue {
    if bytes.len() <= 16 {
        let negative = signed && bytes.last().is_some_and(|top| top & 0x80 != 0);
        let fill = if negative { 0xff_u8 } else { 0x00_u8 };
        let mut padded = [fill; 16];
        if let Some(dst) = padded.get_mut(..bytes.len()) {
            dst.copy_from_slice(bytes);
        }
        return if signed {
            HostValue::Int(i128::from_le_bytes(padded))
        } else {
            unsigned_host_value(u128::from_le_bytes(padded))
        };
    }
    HostValue::Str(microscope_engine::wide_decimal(signed, bytes))
}

fn character_value(code: u128) -> HostValue {
    let character = u32::try_from(code)
        .ok()
        .and_then(char::from_u32)
        .unwrap_or(char::REPLACEMENT_CHARACTER);

    HostValue::Str(character.to_string())
}

fn float_number(value: FloatValue) -> f64 {
    match value {
        FloatValue::Binary32(bits) => f64::from(f32::from_bits(bits)),
        FloatValue::Binary64(bits) => f64::from_bits(bits),
        _ => match microscope_engine::float_text(value).as_str() {
            "inf" | "Infinity" => f64::INFINITY,
            "-inf" | "-Infinity" => f64::NEG_INFINITY,
            text => text.parse::<f64>().unwrap_or(f64::NAN),
        },
    }
}

fn unreadable(state: &VariableState) -> String {
    match state {
        VariableState::Unavailable(reason) => reason.to_string(),
        VariableState::Invalid { reason, .. } => format!("{reason:?}"),
        VariableState::Malformed(reason) => reason.description.to_string(),
        VariableState::Available { .. } => "available".to_owned(),
    }
}
