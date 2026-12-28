//! `microscope/renderers`, `microscope/renderer`, and `microscope/draw`: the
//! requests a client that draws values sends, as `microscope web` does.
//!
//! A drawing's inputs are encoded directly as a `microscope_visual_v1` binary
//! [`HostValue::Record`] in the answer's `"data"` binary frame, accompanied by
//! lightweight JSON metadata (input names, program paths, and slice offsets).

use std::sync::Arc;

use microscope_engine::{
    BaseTypeEncoding, DebuggerHandle, Evaluation, EvaluationMode, Expression, FloatValue,
    InspectionLimits, NumberKind, Presentation, PresentedCount, PresentedShape, ScalarValue,
    TextCompletion, TypeInfo, TypeKind, ValueChildQuery, ValueChildRelationship, ValueChildren,
    ValueChildrenReference, VariableState, VariableValue,
};
pub use microscope_visual::{ArrayKind, HostValue, decode_value};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::protocol::{Binary, ErrorBody};
use super::session::{Answer, Session, error, parse};

const MOST_VALUES: u64 = 65_536;

const MOST_DEPTH: usize = 16;

/// Largest integer an IEEE-754 `f64` holds exactly (`Number.MAX_SAFE_INTEGER`).
const MOST_EXACT: u128 = (1 << 53) - 1;

const PAGE: u32 = 256;

const fn input_limits() -> InspectionLimits {
    microscope_engine::MAX_INSPECTION_LIMITS
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DrawArguments {
    frame_id: i64,
    expression: String,
    renderer: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RendererArguments {
    digest: String,
}

#[derive(Debug, Clone, Serialize)]
struct RendererInfo {
    name: String,
    origin: String,
    digest: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct DrawInput {
    name: String,
    path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path_offset: Option<u64>,
}

impl Session {
    pub(super) async fn renderers(&self) -> Result<Value, ErrorBody> {
        let handle = self.target_handle()?;
        let mut list = Vec::<RendererInfo>::new();
        for renderer in handle.renderers().await.map_err(error)?.iter() {
            if !list.iter().any(|seen| *seen.name == *renderer.name) {
                list.push(info(renderer));
            }
        }

        Ok(json!({"renderers": list}))
    }

    pub(super) async fn renderer(&self, arguments: Value) -> Result<Answer, ErrorBody> {
        let arguments = parse::<RendererArguments>(arguments, "microscope/renderer arguments")?;
        let handle = self.target_handle()?;
        let renderers = handle.renderers().await.map_err(error)?;
        let renderer = renderers
            .iter()
            .find(|renderer| *renderer.digest == *arguments.digest)
            .ok_or_else(|| {
                ErrorBody::new("no renderer has that digest any longer; the views were reloaded")
            })?;

        Ok(Answer {
            body: json!({"renderer": info(renderer)}),
            binary: Some(Binary {
                field: "wasm",
                bytes: renderer.wasm.to_vec(),
            }),
        })
    }

    pub(super) async fn draw(&self, arguments: Value) -> Result<Answer, ErrorBody> {
        let arguments = parse::<DrawArguments>(arguments, "microscope/draw arguments")?;
        let context = self.frame_context(arguments.frame_id)?;
        let handle = self.target_handle()?;
        let expression = Expression::parse(&arguments.expression)
            .map_err(|failure| error(microscope_engine::Error::Expression(failure)))?;
        let evaluation = handle
            .at(context)
            .evaluate_with(&expression, EvaluationMode::Read, input_limits())
            .await
            .map_err(error)?;
        let Evaluation::Value { value, .. } = evaluation else {
            return Err(ErrorBody::new(
                "a range of elements is drawn one element at a time",
            ));
        };

        let value = pointee_with_drawings(&handle, context, &arguments.expression, value).await;
        let offered = match &value.state {
            VariableState::Available {
                presentation: Some(presentation),
                ..
            } => presentation
                .visualizers
                .iter()
                .find(|visualizer| *visualizer.renderer.name == *arguments.renderer)
                .cloned(),
            _ => None,
        };

        let is_offered = offered.is_some();
        let mut walk = Walk {
            handle: &handle,
            bulk_bytes: 0,
            values: 0,
        };

        let (renderer, inputs) = if let Some(visualizer) = offered {
            let inputs = handle
                .visualizer_inputs(Arc::clone(&visualizer.inputs), input_limits())
                .await
                .map_err(error)?;
            (Arc::clone(&visualizer.renderer), walk.inputs(&inputs).await)
        } else {
            let renderer = handle
                .renderers()
                .await
                .map_err(error)?
                .iter()
                .find(|renderer| *renderer.name == *arguments.renderer)
                .cloned()
                .ok_or_else(|| {
                    ErrorBody::new(format!("no renderer is named `{}`", arguments.renderer))
                })?;
            let walked = walk
                .value(value.type_info.as_ref(), &value.state, "values", 0)
                .await;

            (
                renderer,
                vec![("values".to_owned(), walked, Some(String::new()), None)],
            )
        };

        let mut problem = None;
        let mut meta = Vec::new();
        let mut record = Vec::new();
        for (name, walked, path, path_offset) in inputs {
            match walked {
                Ok(value) => {
                    meta.push(DrawInput {
                        name: name.clone(),
                        path,
                        path_offset,
                    });
                    record.push((name, value));
                }
                Err(reason) => {
                    problem = Some(reason);
                    break;
                }
            }
        }

        let bytes = if problem.is_some() {
            Vec::new()
        } else {
            microscope_visual::encode_value(&HostValue::Record(record))
        };

        Ok(Answer {
            body: json!({
                "renderer": info(&renderer),
                "offered": is_offered,
                "inputs": problem.is_none().then_some(meta),
                "problem": problem,
            }),
            binary: Some(Binary {
                field: "data",
                bytes,
            }),
        })
    }
}

async fn pointee_with_drawings(
    handle: &DebuggerHandle,
    context: microscope_engine::StopContext,
    path: &str,
    value: microscope_engine::InspectedValue,
) -> microscope_engine::InspectedValue {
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

fn info(renderer: &microscope_engine::Renderer) -> RendererInfo {
    RendererInfo {
        name: renderer.name.to_string(),
        origin: renderer.origin.to_string(),
        digest: renderer.digest.to_string(),
    }
}

struct Walk<'a> {
    handle: &'a DebuggerHandle,
    bulk_bytes: u64,
    values: u64,
}

type Walked = Result<HostValue, String>;

impl Walk<'_> {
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

    async fn inputs(
        &mut self,
        inputs: &microscope_engine::VisualizerInputs,
    ) -> Vec<(String, Walked, Option<String>, Option<u64>)> {
        let mut read = Vec::new();
        for input in inputs.inputs.iter() {
            let path = input.path.as_deref().map(str::to_owned);
            let mut path_offset = None;
            let value = match &input.value {
                microscope_engine::VisualizerValue::Value(value) => {
                    self.value(value.type_info.as_ref(), &value.state, &input.name, 0)
                        .await
                }
                microscope_engine::VisualizerValue::Range { base, start, count } => {
                    if *start > 0 {
                        path_offset = Some(*start);
                    }
                    self.range(&base.state, *start, *count, &input.name, 0)
                        .await
                }
                microscope_engine::VisualizerValue::Bytes(bytes) => {
                    self.account_bulk(bytes.len());
                    Ok(HostValue::Array {
                        kind: ArrayKind::U8,
                        bytes: bytes.to_vec(),
                    })
                }
                microscope_engine::VisualizerValue::Text(text) => {
                    Ok(HostValue::Str(text.to_string()))
                }
                microscope_engine::VisualizerValue::Problem(problem) => {
                    Err(format!("`{}`: {problem}", input.name))
                }
            };

            read.push((input.name.to_string(), value, path, path_offset));
        }

        read
    }

    fn value<'b>(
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
                let mut rows = 1_u64;
                let mut lists = 0_u64;
                for count in counts.iter().take(counts.len().saturating_sub(1)) {
                    rows = rows.saturating_mul(*count);
                    lists = lists.saturating_add(rows);
                }
                self.count(path, lists)?;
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
        let variant = active
            .name
            .clone()
            .or_else(|| match &*active.members {
                [member] => member.name.clone(),
                _ => None,
            })
            .map_or_else(|| "<unnamed variant>".to_owned(), |name| name.to_string());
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
            && child_name(only).as_deref() == Some(variant.as_str())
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
                let name = child_name(child).unwrap_or_default();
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
            let Some(name) = child_name(child) else {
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
                let mut rows = 1_u64;
                let mut lists = 0_u64;
                for dim in counts.iter().take(counts.len().saturating_sub(1)) {
                    rows = rows.saturating_mul(*dim);
                    lists = lists.saturating_add(rows);
                }
                self.count(path, lists)?;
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
        let mut children = Vec::new();
        let end = start.saturating_add(count);
        let mut next = start;
        while next < end {
            let limit = u32::try_from(end - next).unwrap_or(u32::MAX).min(PAGE);
            let page = self
                .handle
                .value_children_with_limits(
                    Arc::clone(reference),
                    ValueChildQuery {
                        offset: next,
                        limit,
                    },
                    input_limits(),
                )
                .await
                .map_err(|error| format!("`{path}`: {error}"))?;
            if page.children.is_empty() {
                return Err(format!(
                    "`{path}`: reading its children stopped at {next}: {:?}",
                    page.completion
                ));
            }

            next += page.children.len() as u64;
            children.extend(page.children.iter().cloned());
        }

        Ok(children)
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

fn child_name(child: &microscope_engine::ValueChild) -> Option<String> {
    match &child.relationship {
        ValueChildRelationship::Member(member) => member.name.as_deref().map(str::to_owned),
        ValueChildRelationship::Field { name } => Some(name.to_string()),
        ValueChildRelationship::Base(_) => Some(child.type_info.name.to_string()),
        _ => None,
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
