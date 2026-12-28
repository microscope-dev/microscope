use std::sync::Arc;

#[cfg(test)]
use microscope_engine::ScalarValue;
use microscope_engine::{
    InspectionExhaustion, Presentation, PresentedShape, TypeInfo, ValueChildPage, ValueChildren,
    Variable, VariableKind, VariableSnapshot, VariableState, VariableUnavailableReason,
    VariableValue,
};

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

fn assignment(type_name: &str, name: &str, value: &str, renderer: Renderer<'_>) -> String {
    bound_output(&format!(
        "({}) {} = {value}",
        renderer.paint(Role::Type, type_name),
        renderer.paint(Role::Name, name)
    ))
}

pub const fn is_unbound(variable: &Variable) -> bool {
    matches!(
        variable.state,
        VariableState::Unavailable(VariableUnavailableReason::Unbound)
    )
}

pub fn variables(snapshot: &VariableSnapshot, renderer: Renderer<'_>) -> String {
    variables_marked(snapshot, renderer, &mut |_, _| false)
}

pub fn variables_marked(
    snapshot: &VariableSnapshot,
    renderer: Renderer<'_>,
    changed: &mut dyn FnMut(&str, &str) -> bool,
) -> String {
    let mut output = BoundedOutput::new(OUTPUT_LIMIT);
    let mut reason: Option<&str> = None;
    let mut lines = snapshot
        .variables
        .iter()
        .filter(|variable| !is_unbound(variable))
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

pub fn variable_summary(variable: &Variable, renderer: Renderer<'_>) -> String {
    let line = variable_line(variable, renderer);
    if variable.kind == VariableKind::Returned {
        return format!("{} {line}", renderer.paint(Role::Metadata, "returned"));
    }

    line
}

fn variable_line(variable: &Variable, renderer: Renderer<'_>) -> String {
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

pub fn untyped(name: &str, state: &VariableState, renderer: Renderer<'_>) -> String {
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

pub fn range(expression: &str, page: &ValueChildPage, renderer: Renderer<'_>) -> String {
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

mod expand;
mod layout;
mod watched;

pub use super::ptype::type_definition;
pub use expand::expanded;
#[cfg(test)]
use layout::{Doc, compact, pretty};
pub use layout::{Layout, Lines};
pub use watched::hit_values;
#[cfg(test)]
use watched::watched_bytes;

#[cfg(test)]
mod tests;
