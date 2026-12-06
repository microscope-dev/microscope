use std::sync::Arc;

use microscope_engine::{
    ArrayDimension, BaseTypeEncoding, ByteOrder, DebuggerHandle, InspectionExhaustion,
    InspectionLimit, InspectionLimits, IntegerValue, ModuleImage, Presentation, PresentedCount,
    PresentedShape, ScalarValue, TypeInfo, TypeKind, ValueChildPage, ValueChildQuery,
    ValueChildRelationship, ValueChildren, ValueChildrenReference, Variable, VariableKind,
    VariableSnapshot, VariableState, VariableValue,
};

use super::format::register_bytes;
use super::terminal::{Renderer, Role, escape_length};

pub const OUTPUT_LIMIT: usize = 64 * 1024;

pub const OUTPUT_TRUNCATION_MARKER: &str = "<truncated: OutputBytes>";

const ANSI_RESET: &str = "\u{1b}[0m";

const LINK_END: &str = "\u{1b}]8;;\u{1b}\\";

struct BoundedOutput {
    value: String,
    limit: usize,
    truncated: bool,
}

impl BoundedOutput {
    const fn new(limit: usize) -> Self {
        Self {
            value: String::new(),
            limit,
            truncated: false,
        }
    }

    fn push_str(&mut self, text: &str) {
        if self.truncated {
            return;
        }

        if self.value.len() + text.len() <= self.limit {
            self.value.push_str(text);
            return;
        }

        let room = self.limit - self.value.len();
        self.value
            .push_str(&text[..floor_char_boundary(text, room)]);

        let marker_bytes = OUTPUT_TRUNCATION_MARKER.len().min(self.limit);
        let closing_bytes = if self.value.contains('\u{1b}') {
            LINK_END.len() + ANSI_RESET.len()
        } else {
            0
        };

        let content_limit = self.limit.saturating_sub(marker_bytes + closing_bytes);
        let end = safe_ansi_prefix_end(&self.value, content_limit);
        self.value.truncate(end);

        if leaves_link_open(&self.value) {
            self.value.push_str(LINK_END);
        }

        if self.value.contains("\u{1b}[") {
            self.value.push_str(ANSI_RESET);
        }

        self.value.push_str(
            &OUTPUT_TRUNCATION_MARKER
                [..floor_char_boundary(OUTPUT_TRUNCATION_MARKER, marker_bytes)],
        );
        self.truncated = true;
    }

    const fn is_truncated(&self) -> bool {
        self.truncated
    }

    fn into_string(self) -> String {
        self.value
    }
}

impl std::fmt::Write for BoundedOutput {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        self.push_str(text);
        Ok(())
    }
}

fn floor_char_boundary(text: &str, limit: usize) -> usize {
    let mut end = text.len().min(limit);
    while !text.is_char_boundary(end) {
        end -= 1;
    }

    end
}

fn safe_ansi_prefix_end(text: &str, limit: usize) -> usize {
    let mut end = 0;

    while let Some(character) = text[end..].chars().next() {
        let length = if character == '\u{1b}' {
            escape_length(&text[end..])
        } else {
            Some(character.len_utf8())
        };

        match length {
            Some(length) if end + length <= limit => end += length,
            _ => break,
        }
    }

    end
}

fn leaves_link_open(text: &str) -> bool {
    let mut open = false;
    let mut rest = text;

    while let Some(start) = rest.find('\u{1b}') {
        let Some(length) = escape_length(&rest[start..]) else {
            break;
        };

        let sequence = &rest[start..start + length];
        if let Some(link) = sequence.strip_prefix("\u{1b}]8;") {
            let link = link
                .strip_suffix("\u{1b}\\")
                .or_else(|| link.strip_suffix('\u{7}'))
                .unwrap_or(link);
            open = link
                .split_once(';')
                .is_some_and(|(_, target)| !target.is_empty());
        }

        rest = &rest[start + length..];
    }

    open
}

pub fn bound_output(rendered: &str) -> String {
    let mut output = BoundedOutput::new(OUTPUT_LIMIT);
    output.push_str(rendered);
    output.into_string()
}

fn state_failure(state: &VariableState) -> Option<(Role, String)> {
    match state {
        VariableState::Available { .. } => None,
        VariableState::Unavailable(reason) => {
            Some((Role::Warning, format!("<unavailable: {reason}>")))
        }
        VariableState::Malformed(reason) => {
            Some((Role::Error, format!("<malformed: {}>", reason.description)))
        }
        VariableState::Invalid { reason, .. } => {
            Some((Role::Error, format!("<invalid value: {reason}>")))
        }
    }
}

pub fn exhaustion(exhaustion: InspectionExhaustion) -> String {
    format!(
        "<truncated: {:?} limit {} after {}; requested {}>",
        exhaustion.resource, exhaustion.limit, exhaustion.used, exhaustion.requested
    )
}

fn assignment(type_name: &str, name: &str, value: &str, renderer: Renderer) -> String {
    bound_output(&format!(
        "({}) {} = {value}",
        renderer.paint(Role::Type, type_name),
        renderer.paint(Role::Name, name)
    ))
}

pub fn variables(snapshot: &VariableSnapshot, renderer: Renderer) -> String {
    variables_marked(snapshot, renderer, &mut |_, _| false)
}

pub fn variables_marked(
    snapshot: &VariableSnapshot,
    renderer: Renderer,
    changed: &mut dyn FnMut(&str, &str) -> bool,
) -> String {
    let mut output = BoundedOutput::new(OUTPUT_LIMIT);
    let mut reason: Option<&str> = None;
    let mut lines = snapshot
        .variables
        .iter()
        .flat_map(|variable| {
            let note = variable
                .unnamed
                .as_deref()
                .filter(|unnamed| reason != Some(*unnamed))
                .map(|unnamed| {
                    reason = Some(unnamed);
                    renderer
                        .paint(Role::Metadata, format!("(unnamed: {unnamed})"))
                        .to_string()
                });
            let line = variable_summary(variable, renderer);
            let available = matches!(variable.state, VariableState::Available { .. });
            let line = if !available || !changed(&variable.name, &super::terminal::plain(&line)) {
                line
            } else if renderer.is_colored() {
                variable_summary(variable, renderer.changed())
            } else {
                format!("{line}*")
            };
            note.into_iter().chain(std::iter::once(line))
        })
        .chain(snapshot.completion.exhaustion().map(exhaustion));
    if let Some(first) = lines.next() {
        output.push_str(&first);
    }

    for line in lines {
        if output.is_truncated() {
            break;
        }

        output.push_str("\n");
        output.push_str(&line);
    }

    output.into_string()
}

pub fn variable_summary(variable: &Variable, renderer: Renderer) -> String {
    let line = variable_line(variable, renderer);
    if variable.kind == VariableKind::Returned {
        return format!("{} {line}", renderer.paint(Role::Metadata, "returned"));
    }

    line
}

fn variable_line(variable: &Variable, renderer: Renderer) -> String {
    let Some(type_info) = &variable.type_info else {
        return untyped(&variable.name, &variable.state, renderer);
    };

    let value = match state_failure(&variable.state) {
        Some((role, failure)) => renderer.paint(role, failure).to_string(),
        None => renderer
            .paint(Role::Value, state_summary(type_info, &variable.state))
            .to_string(),
    };

    assignment(&type_info.name, &variable.name, &value, renderer)
}

pub fn untyped(name: &str, state: &VariableState, renderer: Renderer) -> String {
    let (role, value) =
        state_failure(state).unwrap_or_else(|| (Role::Warning, "<unknown value>".to_owned()));
    assignment(
        "<unknown type>",
        name,
        &renderer.paint(role, value).to_string(),
        renderer,
    )
}

pub fn summary(type_info: Option<&TypeInfo>, state: &VariableState) -> String {
    type_info.map_or_else(
        || state_failure(state).map_or_else(|| "<unknown value>".to_owned(), |(_, text)| text),
        |type_info| state_summary(type_info, state),
    )
}

fn state_summary(type_info: &TypeInfo, state: &VariableState) -> String {
    rendered_summary(type_info, state, false)
}

fn stored_text(state: &VariableState) -> Option<&Arc<microscope_engine::TextSummary>> {
    let VariableState::Available {
        text, presentation, ..
    } = state
    else {
        return None;
    };

    let from_view = presentation
        .as_ref()
        .is_some_and(|presentation| presentation.shape == PresentedShape::Text);

    text.as_ref().filter(|_| !from_view)
}

fn rendered_summary(type_info: &TypeInfo, state: &VariableState, raw: bool) -> String {
    match state {
        VariableState::Available {
            value,
            children,
            presentation,
            ..
        } => {
            if let Some(presentation) = presentation.as_ref().filter(|_| !raw)
                && presentation.shape != PresentedShape::Raw
            {
                return presentation.summary.to_string();
            }

            let summary = value_summary(type_info, value, children);
            let summary = match (stored_text(state), value) {
                (None, _) => summary,
                (Some(text), VariableValue::Address(_)) => {
                    format!("{summary} {}", microscope_engine::quoted_text(text))
                }
                (Some(text), _) => microscope_engine::quoted_text(text),
            };

            match presentation.as_ref().filter(|_| !raw) {
                Some(presentation) => format!("{summary} {}", view_failure(presentation)),
                None => summary,
            }
        }
        _ => state_failure(state)
            .map(|(_, text)| text)
            .unwrap_or_default(),
    }
}

fn view_failure(presentation: &Presentation) -> String {
    format!(
        "<view {}: {}>",
        presentation.view,
        presentation
            .problem
            .as_ref()
            .map_or_else(|| "failed".to_owned(), ToString::to_string)
    )
}

pub fn range(expression: &str, page: &ValueChildPage, renderer: Renderer) -> String {
    let mut values = BoundedOutput::new(OUTPUT_LIMIT);
    let items = page
        .children
        .iter()
        .map(|child| state_summary(&child.type_info, &child.state))
        .chain(page.completion.exhaustion().map(exhaustion));

    for (index, item) in items.enumerate() {
        if values.is_truncated() {
            break;
        }

        if index != 0 {
            values.push_str(", ");
        }

        values.push_str(&item);
    }

    bound_output(&format!(
        "{} = [{}]",
        renderer.paint(Role::Name, expression),
        renderer.paint(Role::Value, values.into_string())
    ))
}

fn value_summary(type_info: &TypeInfo, value: &VariableValue, children: &ValueChildren) -> String {
    let total = match children {
        ValueChildren::Available(reference) => reference.total(),
        _ => 0,
    };

    match value {
        VariableValue::Scalar(value) => {
            microscope_engine::scalar_text(value, microscope_engine::characters_of(type_info))
        }
        VariableValue::Enumeration { value, matches } => {
            let raw = microscope_engine::integer_text(*value);

            match matches.as_ref() {
                [] => raw,
                [enumerator] => format!("{} ({raw})", enumerator.name),
                flags if flags.iter().all(|flag| flag.value != *value) => {
                    format!(
                        "{} ({raw})",
                        microscope_engine::symbol_text(*value, flags).unwrap_or_default()
                    )
                }
                aliases => format!(
                    "{raw} <{}>",
                    aliases
                        .iter()
                        .map(|alias| alias.name.as_ref())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            }
        }
        VariableValue::Address(value) => {
            let width = type_info
                .byte_size
                .and_then(|size| usize::try_from(size.checked_mul(2)?).ok())
                .unwrap_or(16);
            let address = format!("0x{:0width$x}", value.address.get());

            match &value.function {
                Some(function) => format!("{address} <{function}>"),
                None => address,
            }
        }
        VariableValue::ImplicitPointer => "<implicit pointer>".to_owned(),
        VariableValue::NotAllocated => "<not allocated>".to_owned(),
        VariableValue::NotAssociated => "<not associated>".to_owned(),
        VariableValue::Function { code, function } => {
            microscope_engine::function_text(*code, function.as_deref())
        }
        VariableValue::Array { .. } => format!("[<{total} elements>]"),
        VariableValue::Slice { length, capacity } => capacity.map_or_else(
            || format!("[<{length} elements>]"),
            |capacity| format!("[<{length} elements; capacity {capacity}>]"),
        ),
        VariableValue::Record => format!("{{<{total} fields>}}"),
        VariableValue::Union => format!("{{<{total} alternatives; active unknown>}}"),
        VariableValue::Variant {
            discriminant,
            active,
        } => {
            let active = active.as_ref().map_or("<no matching variant>", |variant| {
                variant
                    .name
                    .as_deref()
                    .or_else(|| match variant.members.as_ref() {
                        [member] => member.name.as_deref(),
                        _ => None,
                    })
                    .unwrap_or("<unnamed variant>")
            });

            discriminant.map_or_else(
                || format!("{{<{active}; {total} fields>}}"),
                |value| {
                    format!(
                        "{{<{active} = {}; {total} fields>}}",
                        microscope_engine::integer_text(value)
                    )
                },
            )
        }
        _ => "<unsupported value>".to_owned(),
    }
}

const fn is_leaf(value: &VariableValue) -> bool {
    matches!(
        value,
        VariableValue::Scalar(_)
            | VariableValue::Enumeration { .. }
            | VariableValue::Address(_)
            | VariableValue::ImplicitPointer
            | VariableValue::NotAllocated
            | VariableValue::NotAssociated
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Layout {
    pub lines: Lines,

    pub width: usize,

    pub indent: usize,

    pub hexadecimal: bool,

    pub raw: bool,

    pub max_depth: u64,

    pub max_elements: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lines {
    One,
    Runtime,
    Pretty,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Doc {
    Text(String),
    Group {
        open: String,
        items: Vec<Vec<Self>>,
        close: String,
    },
}

#[derive(Default)]
struct Builder {
    root: Vec<Doc>,
    frames: Vec<(String, Vec<Vec<Doc>>, Vec<Doc>)>,
    bytes: usize,
}

impl Builder {
    fn current(&mut self) -> &mut Vec<Doc> {
        match self.frames.last_mut() {
            Some((_, _, item)) => item,
            None => &mut self.root,
        }
    }

    fn text(&mut self, text: String) {
        self.bytes += text.len();
        self.current().push(Doc::Text(text));
    }

    fn open(&mut self, open: String) {
        self.bytes += open.len();
        self.frames.push((open, Vec::new(), Vec::new()));
    }

    fn separate(&mut self) {
        self.bytes += 2;
        if let Some((_, items, item)) = self.frames.last_mut() {
            items.push(std::mem::take(item));
        }
    }

    fn close(&mut self, close: String) {
        self.bytes += close.len();
        let Some((open, mut items, item)) = self.frames.pop() else {
            return;
        };

        if !item.is_empty() {
            items.push(item);
        }

        self.current().push(Doc::Group { open, items, close });
    }

    const fn full(&self) -> bool {
        self.bytes > OUTPUT_LIMIT
    }

    fn finish(mut self) -> Vec<Doc> {
        while !self.frames.is_empty() {
            self.close(String::new());
        }

        self.root
    }
}

fn flat_width(docs: &[Doc]) -> usize {
    docs.iter()
        .map(|doc| match doc {
            Doc::Text(text) => text.chars().count(),
            Doc::Group { open, items, close } => {
                open.chars().count()
                    + items.iter().map(|item| flat_width(item)).sum::<usize>()
                    + 2 * items.len().saturating_sub(1)
                    + close.chars().count()
            }
        })
        .sum()
}

fn compact(docs: &[Doc], output: &mut BoundedOutput) {
    for doc in docs {
        if output.is_truncated() {
            return;
        }

        match doc {
            Doc::Text(text) => output.push_str(text),
            Doc::Group { open, items, close } => {
                output.push_str(open);
                for (index, item) in items.iter().enumerate() {
                    if index != 0 {
                        output.push_str(", ");
                    }

                    compact(item, output);
                }

                output.push_str(close);
            }
        }
    }
}

fn pretty(
    docs: &[Doc],
    layout: Layout,
    indent: usize,
    trailing: usize,
    column: &mut usize,
    output: &mut BoundedOutput,
) {
    for (index, doc) in docs.iter().enumerate() {
        if output.is_truncated() {
            return;
        }

        let after = flat_width(docs.get(index + 1..).unwrap_or_default()) + trailing;

        match doc {
            Doc::Text(text) => {
                output.push_str(text);
                *column += text.chars().count();
            }

            Doc::Group { items, .. }
                if items.is_empty()
                    || *column + flat_width(std::slice::from_ref(doc)) + after <= layout.width =>
            {
                compact(std::slice::from_ref(doc), output);
                *column += flat_width(std::slice::from_ref(doc));
            }
            Doc::Group { open, items, close } => {
                output.push_str(open);
                let inner = indent + layout.indent;

                let fill = open.ends_with('[')
                    && items
                        .iter()
                        .all(|item| item.iter().all(|doc| matches!(doc, Doc::Text(_))));

                for (index, item) in items.iter().enumerate() {
                    let item_width = flat_width(item) + 1;
                    if !fill || index == 0 || *column + 1 + item_width > layout.width {
                        output.push_str("\n");
                        output.push_str(&" ".repeat(inner));
                        *column = inner;
                    } else {
                        output.push_str(" ");
                        *column += 1;
                    }

                    pretty(item, layout, inner, 1, column, output);
                    output.push_str(",");
                    *column += 1;
                }

                output.push_str("\n");
                output.push_str(&" ".repeat(indent));
                output.push_str(close);
                *column = indent + close.chars().count();
            }
        }
    }
}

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
    resource: InspectionLimit,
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
                output.text(format!("<{total_omitted} omitted ({resource:?} limit)>"));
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
    output.text(format!("<truncated: {resource:?}>"));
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
        _ => None,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "values as stored and as presented are expanded in one bounded walk"
)]
pub async fn expanded(
    debugger: &DebuggerHandle,
    type_info: &TypeInfo,
    name: &str,
    state: &VariableState,
    mut remaining: InspectionLimits,
    layout: Layout,
    renderer: Renderer,
) -> microscope_engine::Result<String> {
    let raw = layout.raw;
    let mut output = Builder::default();
    let mut work = vec![Work::State(Box::new((type_info.clone(), state.clone())), 0)];
    let mut budget_stack = Vec::new();

    while let Some(item) = work.pop() {
        if output.full() {
            break;
        }

        let (boxed, depth) = match item {
            Work::Text(text) => {
                output.text(text);
                continue;
            }
            Work::Separate => {
                output.separate();
                continue;
            }
            Work::Close(close) => {
                output.close(close);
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
                        output.separate();
                    }
                    output.text(format!("<{omitted} omitted>"));
                }
                output.close(closing);
                continue;
            }
            Work::WithholdBudget { remaining_siblings } => {
                budget_stack.push(reserve_for_siblings(&mut remaining, remaining_siblings));
                continue;
            }
            Work::RestoreBudget => {
                if let Some(withheld) = budget_stack.pop() {
                    restore_budget(&mut remaining, withheld);
                }
                continue;
            }
            Work::State(boxed, depth) => (boxed, depth),
        };

        let (type_info, state) = &*boxed;
        let VariableState::Available {
            value,
            children,
            presentation,
            ..
        } = state
        else {
            output.text(state_summary(type_info, state));
            continue;
        };

        let presentation = presentation.as_deref().filter(|_| !raw);

        if let Some(presentation) = presentation
            && presentation.shape != PresentedShape::Raw
        {
            if presentation.shape == PresentedShape::Value
                && matches!(presentation.summary.as_ref(), "{…}" | "[…]")
                && let Some(inner) = &presentation.presented
                && let Some(inner_type) = &inner.type_info
            {
                work.push(Work::State(
                    Box::new((inner_type.clone(), inner.state.clone())),
                    depth,
                ));
                continue;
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
                    .filter(|_| layout.hexadecimal)
                    .and_then(|number| hexadecimal_text(number.type_info.as_ref()?, &number.state));
                let text = if depth == 0 && layout.lines != Lines::One {
                    presentation.text()
                } else {
                    &presentation.summary
                };
                output.text(number.unwrap_or_else(|| text.to_string()));
                continue;
            };

            let length = match count {
                PresentedCount::Exact(count) => format!("len={count}"),
                PresentedCount::AtLeast(count) => format!("len>={count}"),
                _ => {
                    output.text(presentation.summary.to_string());
                    continue;
                }
            };

            if let Some(resource) = exhausted_resource(&remaining) {
                if is_direct_sequence_element(&work, depth) {
                    finish_truncated_sequence(
                        &mut work,
                        &mut output,
                        &mut remaining,
                        &mut budget_stack,
                        depth,
                        resource,
                    );
                } else {
                    output.text(format!("<truncated: {resource:?}>"));
                }
                continue;
            }

            let count = count.known();
            let page = first_children(debugger, reference, count, layout, &mut remaining).await?;
            let (opening, closing) = if shape == PresentedShape::Map {
                ("{", "}")
            } else {
                ("[", "]")
            };

            let omitted =
                count.saturating_sub(page.as_ref().map_or(0, |page| page.children.len() as u64));
            let has_items = page.as_ref().is_some_and(|page| {
                !page.children.is_empty() || page.completion.exhaustion().is_some()
            });
            output.open(format!("{length} {opening}"));
            work.push(Work::CloseSequence {
                closing: closing.to_owned(),
                depth: depth + 1,
                omitted,
                has_items,
            });
            schedule_children(&mut work, count, page.as_ref(), depth + 1, raw, &[], true);
            continue;
        }

        if let Some(presentation) = presentation {
            work.push(Work::Text(format!(" {}", view_failure(presentation))));
        }

        if stored_text(state).is_some() || is_leaf(value) {
            let hexadecimal = layout
                .hexadecimal
                .then(|| hexadecimal_text(type_info, state))
                .flatten();
            output.text(hexadecimal.unwrap_or_else(|| rendered_summary(type_info, state, true)));
            continue;
        }

        if depth >= remaining.aggregate_depth.min(layout.max_depth) {
            output.text("<truncated: AggregateDepth>".to_owned());
            continue;
        }

        let ValueChildren::Available(reference) = children else {
            output.text(value_summary(type_info, value, children));
            continue;
        };

        if let Some(resource) = exhausted_resource(&remaining) {
            if is_direct_sequence_element(&work, depth) {
                finish_truncated_sequence(
                    &mut work,
                    &mut output,
                    &mut remaining,
                    &mut budget_stack,
                    depth,
                    resource,
                );
            } else {
                output.text(format!("<truncated: {resource:?}>"));
            }
            continue;
        }

        let page = first_children(
            debugger,
            reference,
            reference.total(),
            layout,
            &mut remaining,
        )
        .await?;
        let is_sequence = matches!(
            value,
            VariableValue::Array { .. } | VariableValue::Slice { .. }
        );
        let (opening, closing) = match value {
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
        };

        let dimensions = match value {
            VariableValue::Array { dimensions } => dimensions.as_ref(),
            _ => &[],
        };

        output.open(opening);
        if is_sequence {
            let omitted = reference
                .total()
                .saturating_sub(page.as_ref().map_or(0, |page| page.children.len() as u64));
            let has_items = page.as_ref().is_some_and(|page| {
                !page.children.is_empty() || page.completion.exhaustion().is_some()
            });
            work.push(Work::CloseSequence {
                closing,
                depth: depth + 1,
                omitted,
                has_items,
            });
        } else {
            work.push(Work::Close(closing));
        }
        schedule_children(
            &mut work,
            reference.total(),
            page.as_ref(),
            depth + 1,
            raw,
            dimensions,
            is_sequence,
        );
    }

    let docs = output.finish();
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

fn schedule_children(
    work: &mut Vec<Work>,
    total: u64,
    page: Option<&ValueChildPage>,
    depth: u64,
    raw: bool,
    dimensions: &[ArrayDimension],
    is_sequence: bool,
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
                ValueChildRelationship::Field { name } => format!("{name} = "),
                ValueChildRelationship::Entry { key, .. } => {
                    format!("{}: ", state_summary(&key.type_info, &key.state))
                }
                ValueChildRelationship::Raw => "[raw] = ".to_owned(),
                _ => "<child> = ".to_owned(),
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

enum WatchedScalar {
    Integer { signed: bool },
    Boolean,
    Float,
    Address,
}

pub fn hit_values(
    hit: &microscope_engine::WatchpointHit,
    type_info: Option<&TypeInfo>,
    image: Option<&ModuleImage>,
) -> (String, String) {
    let shown = |value: Option<&str>, bytes: Option<&[u8]>| {
        value.map_or_else(|| watched_bytes(bytes, type_info, image), str::to_owned)
    };
    (
        shown(hit.previous_value.as_deref(), hit.previous.as_deref()),
        shown(hit.current_value.as_deref(), hit.current.as_deref()),
    )
}

pub fn watched_bytes(
    bytes: Option<&[u8]>,
    type_info: Option<&TypeInfo>,
    image: Option<&ModuleImage>,
) -> String {
    let Some(bytes) = bytes else {
        return "<unreadable>".to_owned();
    };

    #[expect(clippy::indexing_slicing, reason = "callers pass at most 16 bytes")]
    let little_endian = |bytes: &[u8]| {
        debug_assert!(bytes.len() <= 16, "{} bytes do not fit a u128", bytes.len());
        let mut word = [0_u8; 16];
        word[..bytes.len()].copy_from_slice(bytes);
        u128::from_le_bytes(word)
    };

    match (
        type_info.and_then(|info| watched_scalar(info, image)),
        bytes.len(),
    ) {
        (Some(WatchedScalar::Integer { signed }), length @ 1..=16) => {
            let value = little_endian(bytes);
            if signed {
                let shift = 128 - 8 * length;
                ((value.cast_signed() << shift) >> shift).to_string()
            } else {
                value.to_string()
            }
        }
        (Some(WatchedScalar::Boolean), 1) => bytes.iter().any(|&byte| byte != 0).to_string(),
        (Some(WatchedScalar::Float), 4) => bytes.first_chunk::<4>().map_or_else(
            || register_bytes(bytes, ByteOrder::Little),
            |chunk| {
                microscope_engine::float_text(microscope_engine::FloatValue::Binary32(
                    u32::from_le_bytes(*chunk),
                ))
            },
        ),
        (Some(WatchedScalar::Float), 8) => bytes.first_chunk::<8>().map_or_else(
            || register_bytes(bytes, ByteOrder::Little),
            |chunk| {
                microscope_engine::float_text(microscope_engine::FloatValue::Binary64(
                    u64::from_le_bytes(*chunk),
                ))
            },
        ),
        (Some(WatchedScalar::Address), 8) => format!("{:#x}", little_endian(bytes)),
        _ => register_bytes(bytes, ByteOrder::Little),
    }
}

fn watched_scalar(type_info: &TypeInfo, image: Option<&ModuleImage>) -> Option<WatchedScalar> {
    const MAX_TYPE_CHAIN: usize = 16;
    let mut current = type_info;

    for _ in 0..MAX_TYPE_CHAIN {
        let next = match &current.kind {
            TypeKind::Base(base)
            | TypeKind::Enumeration {
                representation: base,
                ..
            } => {
                return Some(match base.encoding {
                    BaseTypeEncoding::Boolean => WatchedScalar::Boolean,
                    BaseTypeEncoding::Floating => WatchedScalar::Float,
                    BaseTypeEncoding::ComplexFloating => return None,
                    BaseTypeEncoding::Signed | BaseTypeEncoding::SignedCharacter => {
                        WatchedScalar::Integer { signed: true }
                    }
                    _ => WatchedScalar::Integer { signed: false },
                });
            }
            TypeKind::Pointer { .. } | TypeKind::Reference { .. } => {
                return Some(WatchedScalar::Address);
            }

            TypeKind::Modified { target, .. }
            | TypeKind::Named {
                target: Some(target),
                ..
            } => *target,
            _ => return None,
        };

        current = image
            .filter(|image| image.id() == next.image)?
            .type_info(next)?;
    }

    None
}

pub use super::ptype::type_definition;

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    use crate::cli::terminal::{Look, Palette, PathStyle, ThemeName, ThemeOverrides, plain};

    fn links() -> Renderer {
        static LOOK: std::sync::OnceLock<Look> = std::sync::OnceLock::new();
        let look = LOOK.get_or_init(|| Look {
            palette: Palette::new(ThemeName::Default, &ThemeOverrides::default()),
            paths: PathStyle::Absolute,
            root: None,
            unicode: false,
            hyperlinks: true,
        });
        Renderer::with_look(true, look)
    }

    fn segment() -> impl Strategy<Value = String> {
        let text = prop::collection::vec(
            prop::sample::select(vec!["a", "b", " ", "é", "日本", "🦀", "\\", "\n"]),
            0..8,
        )
        .prop_map(|pieces| pieces.concat());
        prop_oneof![
            3 => text.clone(),
            2 => (prop::sample::select(Role::ALL.to_vec()), text.clone())
                .prop_map(|(role, text)| Renderer::new(true).paint(role, text).to_string()),
            2 => (prop::sample::select(vec!["/a b/é.c", "/src/x.rs"]), 1..1000_u32)
                .prop_map(|(path, line)| links().location(std::path::Path::new(path), line)),
            1 => Just("\u{1b}7".to_owned()),
            1 => text.prop_map(|title| format!("\u{1b}]0;{title}\u{7}")),
        ]
    }

    fn shown(text: &str) -> Result<String, String> {
        let mut shown = String::new();
        let mut characters = text.char_indices().peekable();
        let mut link_open = false;

        while let Some((start, character)) = characters.next() {
            if character != '\u{1b}' {
                shown.push(character);
                continue;
            }

            match characters.next() {
                Some((_, '[')) => {
                    if !characters.any(|(_, character)| matches!(character, '@'..='~')) {
                        return Err(format!("control sequence at {start} is open"));
                    }
                }
                Some((body, ']')) => {
                    let mut end = None;
                    while let Some((index, character)) = characters.next() {
                        if character == '\u{7}' {
                            end = Some(index);
                            break;
                        }

                        if character == '\u{1b}'
                            && characters.next_if(|(_, next)| *next == '\\').is_some()
                        {
                            end = Some(index);
                            break;
                        }
                    }

                    let end = end.ok_or_else(|| format!("command at {start} is open"))?;
                    if let Some(link) = text[body + 1..end].strip_prefix("8;") {
                        link_open = link.split_once(';').is_some_and(|(_, url)| !url.is_empty());
                    }
                }
                Some(_) => {}
                None => return Err(format!("escape at {start} ends the text")),
            }
        }

        if link_open {
            return Err("a link is left open".to_owned());
        }

        Ok(shown)
    }

    proptest! {
        /// Bounded output keeps to its limit, marks exactly the output it
        /// cut, and cuts only where the plain text keeps a prefix of the
        /// input and every escape and link is whole.
        #[test]
        fn bounded_output_is_a_whole_prefix_within_its_limit(
            segments in prop::collection::vec(segment(), 0..=6),
            limit in 1..80_usize,
        ) {
            let mut output = BoundedOutput::new(limit);
            for segment in &segments {
                output.push_str(segment);
            }

            let truncated = output.is_truncated();
            let rendered = output.into_string();
            let input = segments.concat();
            let marker = &OUTPUT_TRUNCATION_MARKER[..OUTPUT_TRUNCATION_MARKER.len().min(limit)];

            prop_assert!(rendered.len() <= limit, "{:?}", rendered);
            prop_assert_eq!(truncated, input.len() > limit);
            prop_assert_eq!(Ok(plain(&input)), shown(&input));
            if truncated {
                let content = rendered.strip_suffix(marker);
                prop_assert!(content.is_some(), "{:?}", rendered);
                let content = shown(content.unwrap_or_default());
                prop_assert!(content.is_ok(), "{:?}: {:?}", rendered, content);
                let content = content.unwrap_or_default();
                prop_assert!(
                    plain(&input).starts_with(&content),
                    "{:?} is no prefix of {:?}", content, input
                );
            } else {
                prop_assert_eq!(&rendered, &input);
            }
        }
    }

    fn docs() -> impl Strategy<Value = Vec<Doc>> {
        let leaf = prop::sample::select(vec!["a", "bb", "x=", "0x7f", "longer_leaf_text", "é"])
            .prop_map(|text| Doc::Text(text.to_owned()));
        let doc = leaf.prop_recursive(4, 40, 4, |inner| {
            (
                prop::sample::select(vec![
                    ("{", "}"),
                    ("[", "]"),
                    ("Some(", ")"),
                    ("{", "} <active member unknown>"),
                ]),
                prop::collection::vec(prop::collection::vec(inner, 1..3), 0..5),
            )
                .prop_map(|((open, close), items)| Doc::Group {
                    open: open.to_owned(),
                    items,
                    close: close.to_owned(),
                })
        });
        prop::collection::vec(doc, 1..3)
    }

    fn layout(width: usize, indent: usize) -> Layout {
        Layout {
            lines: Lines::Pretty,
            width,
            indent,
            hexadecimal: false,
            raw: false,
            max_depth: 0,
            max_elements: 0,
        }
    }

    proptest! {
        /// A pretty value is the compact one when it fits, and otherwise
        /// the same text broken into lines that fit, but for a line no
        /// break can shorten, which holds no two items side by side.
        #[test]
        fn pretty_layout_breaks_the_compact_form_into_lines_that_fit(
            docs in docs(),
            width in 1..80_usize,
            indent in 1..5_usize,
            start in 0..20_usize,
        ) {
            let mut flat = BoundedOutput::new(OUTPUT_LIMIT);
            compact(&docs, &mut flat);
            let flat = flat.into_string();
            let mut broken = BoundedOutput::new(OUTPUT_LIMIT);
            let mut column = start;
            pretty(&docs, layout(width, indent), 0, 0, &mut column, &mut broken);
            let broken = broken.into_string();

            if start + flat.chars().count() <= width {
                prop_assert_eq!(&broken, &flat);
            }

            let bare = |text: &str| text.chars().filter(|c| *c != ',' && !c.is_whitespace()).collect::<String>();
            prop_assert_eq!(bare(&broken), bare(&flat));

            for (index, line) in broken.split('\n').enumerate() {
                let columns = line.chars().count() + if index == 0 { start } else { 0 };
                prop_assert!(
                    columns <= width || !line.contains(", "),
                    "line {} of {:?} is {} columns wide", index, broken, columns
                );
            }

            prop_assert_eq!(column, broken.rsplit('\n').next().unwrap_or_default().chars().count()
                + if broken.contains('\n') { 0 } else { start });
        }
    }

    #[test]
    fn bounded_output_keeps_a_prefix_and_closes_the_link_it_cuts() {
        let mut output = BoundedOutput::new(26);
        output.push_str("aé");
        output.push_str(&"x".repeat(30));
        assert_eq!(output.into_string(), format!("a{OUTPUT_TRUNCATION_MARKER}"));

        let start = "\u{1b}]8;;file:///a%20b/%C3%A9.c\u{1b}\\";
        let link = format!("{start}/a b/é.c:1{LINK_END}");
        let mut output = BoundedOutput::new(56);
        output.push_str(&link);
        output.push_str(&link);
        assert_eq!(output.into_string(), OUTPUT_TRUNCATION_MARKER);

        let mut output = BoundedOutput::new(68);
        output.push_str(&link);
        output.push_str(&link);
        assert_eq!(
            output.into_string(),
            format!("{start}/a b{LINK_END}{OUTPUT_TRUNCATION_MARKER}")
        );
    }

    #[test]
    fn plain_text_drops_an_escape_the_text_ends_inside() {
        assert_eq!(plain("a\u{1b}[3"), "a");
    }

    #[test]
    fn bounded_output_closes_ansi_style_before_its_marker() {
        let styled = Renderer::new(true)
            .paint(Role::Value, "é".repeat(32))
            .to_string();
        let mut output = BoundedOutput::new(48);
        output.push_str(&styled);
        let rendered = output.into_string();
        let content = rendered
            .strip_suffix(OUTPUT_TRUNCATION_MARKER)
            .expect("truncated output ends with its marker");

        assert!(rendered.len() <= 48, "{rendered:?}");
        assert!(plain(content).starts_with('é'), "{rendered:?}");
        assert!(content.ends_with(ANSI_RESET), "{rendered:?}");
    }

    #[test]
    fn range_and_untyped_rendering_bound_the_complete_emitted_value() {
        let page = ValueChildPage {
            stop_id: microscope_engine::StopId::new(1),
            offset: 0,
            total: 0,
            children: [].into(),
            completion: microscope_engine::InspectionCompletion::Complete,
            usage: microscope_engine::InspectionUsage::default(),
        };

        let state = VariableState::Malformed(microscope_engine::VariableMalformedReason {
            kind: microscope_engine::VariableMalformedKind::InvalidAttribute,
            description: "x".repeat(OUTPUT_LIMIT).into(),
        });
        for rendered in [
            range(&"x".repeat(OUTPUT_LIMIT), &page, Renderer::new(false)),
            untyped("value", &state, Renderer::new(false)),
        ] {
            assert!(
                rendered.len() <= OUTPUT_LIMIT,
                "rendered {} bytes",
                rendered.len()
            );
            assert!(rendered.ends_with(OUTPUT_TRUNCATION_MARKER));
        }
    }

    #[test]
    fn scalars_render_characters_and_special_floats() {
        use microscope_engine::Characters;
        let character = |value: i128| {
            microscope_engine::scalar_text(&ScalarValue::Signed(value), Characters::Bytes)
        };
        assert_eq!(character(65), "65 'A'");
        assert_eq!(character(39), r"39 '\''");
        assert_eq!(character(92), r"92 '\\'");
        assert_eq!(character(-1), "-1");

        assert_eq!(character(233), "233");
        assert_eq!(
            microscope_engine::scalar_text(&ScalarValue::Unsigned(66), Characters::Bytes),
            "66 'B'"
        );
        assert_eq!(
            microscope_engine::scalar_text(&ScalarValue::Unsigned(66), Characters::None),
            "66"
        );
        let unicode = |value: u128| {
            microscope_engine::scalar_text(&ScalarValue::Unsigned(value), Characters::Unicode)
        };
        assert_eq!(unicode(233), "233 'é'");
        assert_eq!(unicode(10), "10");
        assert_eq!(unicode(0xd800), "55296");

        let float = microscope_engine::float_text;
        assert_eq!(
            float(microscope_engine::FloatValue::Binary32(
                f32::INFINITY.to_bits()
            )),
            "inf"
        );
        assert_eq!(
            float(microscope_engine::FloatValue::Binary64(
                (-0.0_f64).to_bits()
            )),
            "-0"
        );
        assert_eq!(
            float(microscope_engine::FloatValue::X87Extended {
                significand: 0xc800_0000_0000_0000,
                sign_exponent: 0x4000,
            }),
            "3.125"
        );

        let double = |value: f64| float(microscope_engine::FloatValue::Binary64(value.to_bits()));
        assert_eq!(double(3e300), "3e300");
        assert_eq!(double(1e21), "1e21");
        assert_eq!(
            double(123_456_789_012_345_680_000.0),
            "123456789012345680000"
        );
        assert_eq!(double(0.000_001), "0.000001");
        assert_eq!(double(-1.5e-7), "-1.5e-7");
        assert_eq!(double(0.1), "0.1");
        assert_eq!(
            float(microscope_engine::FloatValue::Binary32(f32::MAX.to_bits())),
            "3.4028235e38"
        );

        let quad = |text: &str| {
            use rustc_apfloat::Float as _;
            let value = rustc_apfloat::ieee::Quad::from_str_r(
                text,
                rustc_apfloat::Round::NearestTiesToEven,
            )
            .expect("a number")
            .value;
            float(microscope_engine::FloatValue::Binary128(value.to_bits()))
        };

        assert_eq!(quad("0.1"), "0.1");
        assert_eq!(quad("123456"), "123456");
        assert_eq!(quad("-1e30"), "-1e30");
        assert_eq!(quad("1e-9"), "1e-9");
        assert_eq!(quad("0.000001"), "0.000001");
        assert_eq!(
            float(microscope_engine::FloatValue::Binary16(0x3e00)),
            "1.5"
        );

        assert_eq!(
            float(microscope_engine::FloatValue::Binary16(0x7bff)),
            "65500"
        );
        assert_eq!(float(microscope_engine::FloatValue::Binary16(1)), "6e-8");
        assert_eq!(
            float(microscope_engine::FloatValue::Binary16(0x7c00)),
            "inf"
        );
        assert_eq!(
            float(microscope_engine::FloatValue::BFloat16(0xc049)),
            "-3.14"
        );
        assert_eq!(
            float(microscope_engine::FloatValue::X87Extended {
                significand: 0xcccc_cccc_cccc_cccd,
                sign_exponent: 0x3ffb,
            }),
            "0.1"
        );
        assert_eq!(
            microscope_engine::scalar_text(
                &ScalarValue::Complex {
                    real: microscope_engine::FloatValue::Binary64(1.5_f64.to_bits()),
                    imaginary: microscope_engine::FloatValue::Binary64((-2.0_f64).to_bits()),
                },
                Characters::None
            ),
            "(1.5-2i)"
        );
    }

    #[test]
    fn watched_bytes_without_a_scalar_type_render_as_little_endian_hex() {
        assert_eq!(
            watched_bytes(Some(&[0x34, 0x12, 0, 0]), None, None),
            "0x00001234"
        );
        assert_eq!(watched_bytes(None, None, None), "<unreadable>");
    }
}
