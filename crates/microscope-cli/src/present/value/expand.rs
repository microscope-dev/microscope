//! Bounded recursive value expansion for CLI `print` and debugger rendering.

use std::sync::Arc;

use microscope_engine::{
    ArrayDimension, DebuggerHandle, InspectionLimit, InspectionLimits, IntegerValue, Presentation,
    PresentedCount, PresentedShape, ScalarValue, TypeInfo, ValueChildPage, ValueChildQuery,
    ValueChildRelationship, ValueChildren, ValueChildrenReference, VariableState, VariableValue,
};

use super::layout::{Builder, Layout, Lines, compact, pretty};
use super::{
    BoundedOutput, OUTPUT_LIMIT, assignment, exhaustion, is_leaf, rendered_summary, state_summary,
    stored_text, value_summary, view_failure,
};
use crate::present::terminal::{Renderer, Role};

enum Work {
    State(Box<(TypeInfo, VariableState)>, u64),
    Text(String),
    Separate,
    Close(String),
    CloseSequence {
        closing: String,
        depth: u64,
        omitted: u64,
        has_items: bool,
    },
    WithholdBudget {
        remaining_siblings: u64,
    },
    RestoreBudget,
}

struct ExpandWalker<'a> {
    debugger: &'a DebuggerHandle,
    layout: Layout,
    remaining: InspectionLimits,
    output: Builder,
    work: Vec<Work>,
    budget_stack: Vec<InspectionLimits>,
}

impl<'a> ExpandWalker<'a> {
    fn new(
        debugger: &'a DebuggerHandle,
        type_info: &TypeInfo,
        state: &VariableState,
        remaining: InspectionLimits,
        layout: Layout,
    ) -> Self {
        Self {
            debugger,
            layout,
            remaining,
            output: Builder::default(),
            work: vec![Work::State(Box::new((type_info.clone(), state.clone())), 0)],
            budget_stack: Vec::new(),
        }
    }

    fn handle_exhausted(&mut self, resource: InspectionLimit, depth: u64) {
        if is_direct_sequence_element(&self.work, depth) {
            finish_truncated_sequence(
                &mut self.work,
                &mut self.output,
                &mut self.remaining,
                &mut self.budget_stack,
                depth,
            );
        } else if resource == InspectionLimit::ValueNodes {
            self.output.text("<truncated>".to_owned());
        } else {
            self.output.text(format!("<truncated: {resource:?}>"));
        }
    }

    async fn expand_presented(
        &mut self,
        type_info: &TypeInfo,
        presentation: &Presentation,
        depth: u64,
    ) -> microscope_engine::Result<()> {
        if presentation.shape == PresentedShape::Value
            && matches!(presentation.summary.as_ref(), "{…}" | "[…]")
            && let Some(inner) = &presentation.presented
            && let Some(inner_type) = &inner.type_info
        {
            self.work.push(Work::State(
                Box::new((inner_type.clone(), inner.state.clone())),
                depth,
            ));
            return Ok(());
        }

        if is_expandable_python_record(presentation)
            && depth < self.remaining.aggregate_depth.min(self.layout.max_depth)
            && let ValueChildren::Available(reference) = &presentation.children
        {
            return self.expand_python_record(type_info, reference, depth).await;
        }

        let (
            shape @ (PresentedShape::Sequence | PresentedShape::Map),
            ValueChildren::Available(reference),
            Some(count),
        ) = (
            presentation.shape,
            &presentation.children,
            presentation.count,
        )
        else {
            let number = presentation
                .number
                .as_deref()
                .filter(|_| self.layout.hexadecimal)
                .and_then(|number| hexadecimal_text(number.type_info.as_ref()?, &number.state));
            let text = if depth == 0 && self.layout.lines != Lines::One {
                presentation.text()
            } else {
                &presentation.summary
            };
            self.output.text(number.unwrap_or_else(|| text.to_string()));
            return Ok(());
        };

        self.expand_presented_collection(type_info, presentation, shape, reference, count, depth)
            .await
    }

    async fn expand_python_record(
        &mut self,
        type_info: &TypeInfo,
        reference: &Arc<ValueChildrenReference>,
        depth: u64,
    ) -> microscope_engine::Result<()> {
        if let Some(resource) = exhausted_resource(&self.remaining) {
            self.handle_exhausted(resource, depth);
            return Ok(());
        }

        let page = first_children(
            self.debugger,
            reference,
            reference.total(),
            self.layout,
            &mut self.remaining,
        )
        .await?;
        let short = type_info.name.rsplit('.').next().unwrap_or(&type_info.name);
        self.output.open(format!("{short}("));
        self.work.push(Work::Close(")".to_owned()));
        schedule_children(
            &mut self.work,
            reference.total(),
            page.as_ref(),
            depth + 1,
            self.layout.raw,
            &[],
            false,
            true,
        );
        Ok(())
    }

    async fn expand_presented_collection(
        &mut self,
        type_info: &TypeInfo,
        presentation: &Presentation,
        shape: PresentedShape,
        reference: &Arc<ValueChildrenReference>,
        count: PresentedCount,
        depth: u64,
    ) -> microscope_engine::Result<()> {
        let length = match count {
            PresentedCount::Exact(count) => format!("len={count}"),
            PresentedCount::AtLeast(count) => format!("len>={count}"),
        };

        if let Some(resource) = exhausted_resource(&self.remaining) {
            self.handle_exhausted(resource, depth);
            return Ok(());
        }

        let count = count.known();
        let page = first_children(
            self.debugger,
            reference,
            count,
            self.layout,
            &mut self.remaining,
        )
        .await?;
        let omitted =
            count.saturating_sub(page.as_ref().map_or(0, |page| page.children.len() as u64));
        let (opening, closing) =
            sequence_delimiters(type_info, presentation, shape, count, omitted);
        let has_items = page.as_ref().is_some_and(|page| {
            !page.children.is_empty() || page.completion.exhaustion().is_some()
        });
        let short = type_info.name.rsplit('.').next().unwrap_or(&type_info.name);
        let is_namedtuple = shape == PresentedShape::Sequence
            && presentation.view.header.as_ref() == "Python objects"
            && short != "frozenset"
            && presentation
                .summary
                .strip_prefix(short)
                .is_some_and(|rest| rest.starts_with('('));
        let (header, closing) = if is_namedtuple {
            (format!("{short}("), ")")
        } else if let Some((shape, dtype)) = microscope_engine::interpreted_array_info(reference) {
            let h = if depth == 0 {
                format!("shape={} dtype={dtype} {opening}", array_shape_text(&shape))
            } else {
                opening.to_owned()
            };
            (h, closing)
        } else {
            (format!("{length} {opening}"), closing)
        };
        self.output.open(header);
        self.work.push(Work::CloseSequence {
            closing: closing.to_owned(),
            depth: depth + 1,
            omitted,
            has_items,
        });
        schedule_children(
            &mut self.work,
            count,
            page.as_ref(),
            depth + 1,
            self.layout.raw,
            &[],
            true,
            is_namedtuple,
        );
        Ok(())
    }

    async fn expand_raw(
        &mut self,
        type_info: &TypeInfo,
        state: &VariableState,
        value: &VariableValue,
        children: &ValueChildren,
        depth: u64,
    ) -> microscope_engine::Result<()> {
        if stored_text(state).is_some() || is_leaf(value) {
            let hexadecimal = self
                .layout
                .hexadecimal
                .then(|| hexadecimal_text(type_info, state))
                .flatten();
            self.output
                .text(hexadecimal.unwrap_or_else(|| rendered_summary(type_info, state, true)));
            return Ok(());
        }

        if depth >= self.remaining.aggregate_depth.min(self.layout.max_depth) {
            self.output.text("<truncated: AggregateDepth>".to_owned());
            return Ok(());
        }

        let ValueChildren::Available(reference) = children else {
            self.output.text(value_summary(type_info, value, children));
            return Ok(());
        };

        if let Some(resource) = exhausted_resource(&self.remaining) {
            self.handle_exhausted(resource, depth);
            return Ok(());
        }

        let page = first_children(
            self.debugger,
            reference,
            reference.total(),
            self.layout,
            &mut self.remaining,
        )
        .await?;
        let is_sequence = matches!(
            value,
            VariableValue::Array { .. } | VariableValue::Slice { .. }
        );
        let (opening, closing) = raw_delimiters(value);
        let dimensions = match value {
            VariableValue::Array { dimensions } => dimensions.as_ref(),
            _ => &[],
        };

        self.output.open(opening);
        if is_sequence {
            let omitted = reference
                .total()
                .saturating_sub(page.as_ref().map_or(0, |page| page.children.len() as u64));
            let has_items = page.as_ref().is_some_and(|page| {
                !page.children.is_empty() || page.completion.exhaustion().is_some()
            });
            self.work.push(Work::CloseSequence {
                closing,
                depth: depth + 1,
                omitted,
                has_items,
            });
        } else {
            self.work.push(Work::Close(closing));
        }
        schedule_children(
            &mut self.work,
            reference.total(),
            page.as_ref(),
            depth + 1,
            self.layout.raw,
            dimensions,
            is_sequence,
            false,
        );
        Ok(())
    }
}

fn raw_delimiters(value: &VariableValue) -> (String, String) {
    match value {
        VariableValue::Array { .. } | VariableValue::Slice { .. } => {
            ("[".to_owned(), "]".to_owned())
        }
        VariableValue::Function { code, function } => (
            format!(
                "{} {{",
                microscope_engine::function_text(*code, function.as_deref())
            ),
            "}".to_owned(),
        ),
        VariableValue::Variant { active, .. } => (
            "{".to_owned(),
            active
                .as_ref()
                .and_then(|variant| variant.name.as_deref())
                .map_or_else(|| "}".to_owned(), |name| format!("}}<{name}>")),
        ),
        VariableValue::Union => ("{".to_owned(), "} <active member unknown>".to_owned()),
        _ => ("{".to_owned(), "}".to_owned()),
    }
}

pub async fn expanded(
    debugger: &DebuggerHandle,
    type_info: &TypeInfo,
    name: &str,
    state: &VariableState,
    remaining: InspectionLimits,
    layout: Layout,
    renderer: Renderer<'_>,
) -> microscope_engine::Result<String> {
    let mut walker = ExpandWalker::new(debugger, type_info, state, remaining, layout);

    while let Some(item) = walker.work.pop() {
        if walker.output.full() {
            break;
        }

        let (boxed, depth) = match item {
            Work::Text(text) => {
                walker.output.text(text);
                continue;
            }
            Work::Separate => {
                walker.output.separate();
                continue;
            }
            Work::Close(close) => {
                walker.output.close(close);
                continue;
            }
            Work::CloseSequence {
                closing,
                omitted,
                has_items,
                ..
            } => {
                if omitted > 0 {
                    if has_items {
                        walker.output.separate();
                    }
                    walker.output.text(format!("<{omitted} omitted>"));
                }
                walker.output.close(closing);
                continue;
            }
            Work::WithholdBudget { remaining_siblings } => {
                let withheld = reserve_for_siblings(&mut walker.remaining, remaining_siblings);
                walker.budget_stack.push(withheld);
                continue;
            }
            Work::RestoreBudget => {
                if let Some(withheld) = walker.budget_stack.pop() {
                    restore_budget(&mut walker.remaining, withheld);
                }
                continue;
            }
            Work::State(boxed, depth) => (boxed, depth),
        };

        let (item_type, item_state) = &*boxed;
        let VariableState::Available {
            value,
            children,
            presentation,
            ..
        } = item_state
        else {
            walker.output.text(state_summary(item_type, item_state));
            continue;
        };

        let presentation = presentation.as_deref().filter(|_| !walker.layout.raw);
        if let Some(presentation) = presentation {
            if presentation.shape != PresentedShape::Raw {
                walker
                    .expand_presented(item_type, presentation, depth)
                    .await?;
                continue;
            }
            walker
                .work
                .push(Work::Text(format!(" {}", view_failure(presentation))));
        }

        walker
            .expand_raw(item_type, item_state, value, children, depth)
            .await?;
    }

    let docs = walker.output.finish();
    let mut text = BoundedOutput::new(OUTPUT_LIMIT);
    if layout.lines == Lines::Pretty {
        let prefix = format!("({}) {name} = ", type_info.name);
        let mut column = prefix.chars().count();
        pretty(&docs, layout, 0, 0, &mut column, &mut text);
    } else {
        compact(&docs, &mut text);
    }

    Ok(assignment(
        &type_info.name,
        name,
        &renderer.paint(Role::Value, text.into_string()).to_string(),
        renderer,
    ))
}

fn exhausted_resource(remaining: &InspectionLimits) -> Option<InspectionLimit> {
    [
        (InspectionLimit::ValueNodes, remaining.value_nodes),
        (InspectionLimit::MemoryReads, remaining.memory_reads),
        (InspectionLimit::MemoryBytes, remaining.memory_bytes),
        (InspectionLimit::ExpressionWork, remaining.expression_work),
    ]
    .into_iter()
    .find_map(|(resource, left)| (left == 0).then_some(resource))
}

fn reserve_for_siblings(remaining: &mut InspectionLimits, siblings: u64) -> InspectionLimits {
    let split = |total: u64, cap: u64| -> u64 {
        if total <= 1 || siblings == 0 {
            return 0;
        }
        let per = (total / (siblings + 1)).min(cap);
        per.saturating_mul(siblings).min(total - 1)
    };

    let withheld = InspectionLimits {
        variables: 0,
        value_nodes: split(remaining.value_nodes, 64),
        aggregate_depth: 0,
        memory_reads: split(remaining.memory_reads, 32),
        memory_bytes: split(remaining.memory_bytes, 4096),
        expression_work: split(remaining.expression_work, 256),
    };
    remaining.value_nodes -= withheld.value_nodes;
    remaining.memory_reads -= withheld.memory_reads;
    remaining.memory_bytes -= withheld.memory_bytes;
    remaining.expression_work -= withheld.expression_work;
    withheld
}

const fn restore_budget(remaining: &mut InspectionLimits, withheld: InspectionLimits) {
    remaining.value_nodes = remaining.value_nodes.saturating_add(withheld.value_nodes);
    remaining.memory_reads = remaining.memory_reads.saturating_add(withheld.memory_reads);
    remaining.memory_bytes = remaining.memory_bytes.saturating_add(withheld.memory_bytes);
    remaining.expression_work = remaining
        .expression_work
        .saturating_add(withheld.expression_work);
}

fn is_direct_sequence_element(work: &[Work], depth: u64) -> bool {
    for item in work.iter().rev() {
        match item {
            Work::CloseSequence {
                depth: seq_depth, ..
            } => return *seq_depth == depth,
            Work::Close(_) => return false,
            _ => {}
        }
    }
    false
}

fn finish_truncated_sequence(
    work: &mut Vec<Work>,
    output: &mut Builder,
    remaining: &mut InspectionLimits,
    budget_stack: &mut Vec<InspectionLimits>,
    depth: u64,
) {
    let mut skipped = 1_u64;
    while let Some(item) = work.pop() {
        match item {
            Work::CloseSequence {
                closing,
                depth: seq_depth,
                omitted,
                ..
            } if seq_depth == depth => {
                let total_omitted = skipped.saturating_add(omitted);
                output.text(format!("<{total_omitted} omitted>"));
                output.close(closing);
                return;
            }
            Work::State(_, item_depth) if item_depth == depth => {
                skipped = skipped.saturating_add(1);
            }
            Work::RestoreBudget => {
                if let Some(withheld) = budget_stack.pop() {
                    restore_budget(remaining, withheld);
                }
            }
            _ => {}
        }
    }
    output.text("<truncated>".to_owned());
}

fn is_expandable_python_record(presentation: &Presentation) -> bool {
    presentation.shape == PresentedShape::Record
        && presentation.view.header.as_ref() == "Python objects"
        && presentation.summary.contains(" object at 0x")
        && matches!(
            &presentation.children,
            ValueChildren::Available(reference) if reference.total() > 0
        )
}

fn has_expandable_children(child: &microscope_engine::ValueChild, raw: bool) -> bool {
    let VariableState::Available {
        value,
        children,
        presentation,
        ..
    } = &child.state
    else {
        return false;
    };

    if !raw
        && let Some(presentation) = presentation.as_deref()
        && presentation.shape != PresentedShape::Raw
    {
        if is_expandable_python_record(presentation) {
            return true;
        }
        return matches!(
            (
                presentation.shape,
                &presentation.children,
                presentation.count
            ),
            (
                PresentedShape::Sequence | PresentedShape::Map,
                ValueChildren::Available(_),
                Some(_),
            )
        );
    }

    if stored_text(&child.state).is_some() || is_leaf(value) {
        return false;
    }

    matches!(children, ValueChildren::Available(_))
}

fn hexadecimal_text(type_info: &TypeInfo, state: &VariableState) -> Option<String> {
    let integer = match state {
        VariableState::Available {
            value: VariableValue::Scalar(ScalarValue::Signed(value)),
            ..
        } => IntegerValue::Signed(*value),
        VariableState::Available {
            value: VariableValue::Scalar(ScalarValue::Unsigned(value)),
            ..
        } => IntegerValue::Unsigned(*value),
        VariableState::Available {
            value: VariableValue::Enumeration { value, .. },
            ..
        } => *value,
        _ => return None,
    };

    let width = type_info
        .byte_size
        .map(|size| size.saturating_mul(8).min(128));

    match (integer, width) {
        (IntegerValue::Signed(value), None) if value < 0 => {
            Some(format!("-{:#x}", value.unsigned_abs()))
        }
        (IntegerValue::Signed(value), Some(width)) => {
            let mask = if width >= 128 {
                u128::MAX
            } else {
                (1_u128 << width) - 1
            };

            Some(format!("{:#x}", value.cast_unsigned() & mask))
        }
        (IntegerValue::Signed(value), None) => Some(format!("{value:#x}")),
        (IntegerValue::Unsigned(value), _) => Some(format!("{value:#x}")),
    }
}

fn array_shape_text(shape: &[u64]) -> String {
    match shape {
        [one] => format!("({one},)"),
        many => format!(
            "({})",
            many.iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn sequence_delimiters(
    type_info: &TypeInfo,
    presentation: &Presentation,
    shape: PresentedShape,
    count: u64,
    omitted: u64,
) -> (&'static str, &'static str) {
    if shape == PresentedShape::Map {
        return ("{", "}");
    }
    if presentation.view.header.as_ref() == "Python objects" {
        match type_info.name.as_ref() {
            "tuple" => {
                return (
                    "(",
                    if count == 1 && omitted == 0 {
                        ",)"
                    } else {
                        ")"
                    },
                );
            }
            "set" => return ("{", "}"),
            "frozenset" => return ("frozenset({", "})"),
            _ => {
                if presentation.summary.starts_with('(') {
                    return (
                        "(",
                        if count == 1 && omitted == 0 {
                            ",)"
                        } else {
                            ")"
                        },
                    );
                }
                if presentation.summary.starts_with("frozenset({") {
                    return ("frozenset({", "})");
                }
                if presentation.summary.starts_with('{') {
                    return ("{", "}");
                }
            }
        }
    }
    ("[", "]")
}

async fn first_children(
    debugger: &DebuggerHandle,
    reference: &Arc<ValueChildrenReference>,
    count: u64,
    layout: Layout,
    remaining: &mut InspectionLimits,
) -> microscope_engine::Result<Option<ValueChildPage>> {
    let requested = count.min(layout.max_elements).min(remaining.value_nodes);
    if requested == 0 {
        return Ok(None);
    }

    let page = debugger
        .value_children_with_limits(
            reference.clone(),
            ValueChildQuery {
                offset: 0,
                limit: u32::try_from(requested)
                    .map_err(|_| microscope_engine::Error::InvalidValueChildPageLimit(u32::MAX))?,
            },
            *remaining,
        )
        .await?;
    *remaining = remaining.remaining_after(page.usage);
    Ok(Some(page))
}

#[expect(
    clippy::too_many_arguments,
    reason = "schedules bounded child work items from one page"
)]
fn schedule_children(
    work: &mut Vec<Work>,
    total: u64,
    page: Option<&ValueChildPage>,
    depth: u64,
    raw: bool,
    dimensions: &[ArrayDimension],
    is_sequence: bool,
    compact_fields: bool,
) {
    let children = page.map_or(&[][..], |page| page.children.as_ref());
    let omitted = if is_sequence {
        0
    } else {
        total.saturating_sub(children.len() as u64)
    };
    let rendered: Vec<_> = children
        .iter()
        .filter(|child| {
            !matches!(
                &child.relationship,
                ValueChildRelationship::Member(member) if member.artificial
            ) && (!raw || !matches!(child.relationship, ValueChildRelationship::Raw))
        })
        .collect();

    let mut remaining_expandable = if is_sequence {
        0
    } else {
        rendered
            .iter()
            .filter(|child| has_expandable_children(child, raw))
            .count() as u64
    };

    let mut open_rows = 0;
    let mut items = rendered
        .into_iter()
        .map(|child| {
            let label = match &child.relationship {
                ValueChildRelationship::Member(member) => {
                    format!("{} = ", member.name.as_deref().unwrap_or("<anonymous>"))
                }
                ValueChildRelationship::Base(_) => format!("<base {}> = ", child.type_info.name),
                ValueChildRelationship::ArrayElement { .. }
                | ValueChildRelationship::SliceElement { .. }
                | ValueChildRelationship::Element { .. } => String::new(),
                ValueChildRelationship::Field { name } => {
                    if compact_fields {
                        format!("{name}=")
                    } else {
                        format!("{name} = ")
                    }
                }
                ValueChildRelationship::Entry { key, .. } => {
                    format!("{}: ", state_summary(&key.type_info, &key.state))
                }
                ValueChildRelationship::Raw => "[raw] = ".to_owned(),
            };

            let (opened, closed) = match &child.relationship {
                ValueChildRelationship::ArrayElement { indices, .. } => rows(dimensions, indices),
                _ => (0, 0),
            };

            open_rows += opened;
            open_rows -= closed.min(open_rows);

            let withhold = if !is_sequence && has_expandable_children(child, raw) {
                remaining_expandable = remaining_expandable.saturating_sub(1);
                remaining_expandable
            } else {
                0
            };

            let mut steps = Vec::with_capacity(5);
            steps.push(Work::Text(format!("{}{label}", "[".repeat(opened))));
            if withhold > 0 {
                steps.push(Work::WithholdBudget {
                    remaining_siblings: withhold,
                });
            }
            steps.push(Work::State(
                Box::new((child.type_info.clone(), child.state.clone())),
                depth,
            ));
            if withhold > 0 {
                steps.push(Work::RestoreBudget);
            }
            steps.push(Work::Text("]".repeat(closed)));
            steps
        })
        .collect::<Vec<_>>();

    if open_rows > 0
        && let Some(last) = items.last_mut()
    {
        last.push(Work::Text("]".repeat(open_rows)));
    }

    let mut items = items
        .into_iter()
        .chain(
            page.and_then(|page| page.completion.exhaustion())
                .map(|marker| vec![Work::Text(exhaustion(marker))]),
        )
        .chain((omitted != 0).then(|| vec![Work::Text(format!("<{omitted} omitted>"))]))
        .collect::<Vec<_>>();

    while let Some(item) = items.pop() {
        work.extend(item.into_iter().rev());
        if !items.is_empty() {
            work.push(Work::Separate);
        }
    }
}

fn rows(dimensions: &[ArrayDimension], indices: &[i128]) -> (usize, usize) {
    if dimensions.len() < 2 || indices.len() != dimensions.len() {
        return (0, 0);
    }

    let edge = |last: bool| {
        dimensions
            .iter()
            .zip(indices)
            .skip(1)
            .rev()
            .take_while(|(dimension, index)| {
                let offset = **index - dimension.lower_bound;
                if last {
                    offset + 1 == i128::from(dimension.count)
                } else {
                    offset == 0
                }
            })
            .count()
    };

    (edge(false), edge(true))
}
