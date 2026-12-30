//! Shared value-tree child pagination and metadata helpers used by CLI expansion,
//! DAP inspection, and visual input walking.

use std::sync::Arc;

use microscope_engine::{
    DebuggerHandle, InspectionCompletion, InspectionExhaustion, InspectionLimits, Presentation,
    PresentedShape, ValueChild, ValueChildQuery, ValueChildRelationship, ValueChildren,
    ValueChildrenReference, Variant,
};

use crate::present::PAGE;

/// Collected pages of value children together with any budget/short-read stop.
pub struct ChildPages {
    pub children: Vec<ValueChild>,
    pub exhaustion: Option<InspectionExhaustion>,
    pub stopped_at: Option<(u64, InspectionCompletion)>,
}

/// Paginates `count` children starting at `start` using `PAGE`-sized requests.
///
/// When `consume_budget` is true, `limits` is decremented after each page by its
/// reported usage; otherwise `limits` is passed unchanged to every page call.
pub async fn read_children_pages(
    handle: &DebuggerHandle,
    reference: &Arc<ValueChildrenReference>,
    start: u64,
    count: u64,
    limits: &mut InspectionLimits,
    consume_budget: bool,
) -> microscope_engine::Result<ChildPages> {
    let end = start.saturating_add(count);
    let mut children = Vec::new();
    let mut exhaustion = None;
    let mut stopped_at = None;
    let mut offset = start;

    while offset < end {
        let limit = u32::try_from(end - offset).unwrap_or(PAGE).min(PAGE);
        let page = handle
            .value_children_with_limits(
                Arc::clone(reference),
                ValueChildQuery { offset, limit },
                *limits,
            )
            .await?;
        if consume_budget {
            *limits = limits.remaining_after(page.usage);
        }
        children.extend(page.children.iter().cloned());
        if let Some(limit_hit) = page.completion.exhaustion() {
            exhaustion = Some(limit_hit);
            break;
        }
        if page.children.is_empty() {
            stopped_at = Some((offset, page.completion));
            break;
        }
        offset += page.children.len() as u64;
    }

    Ok(ChildPages {
        children,
        exhaustion,
        stopped_at,
    })
}

/// Resolves the active child collection, preferring a non-raw view presentation.
#[must_use]
pub fn effective_children<'a>(
    children: &'a ValueChildren,
    presentation: Option<&'a Presentation>,
) -> &'a ValueChildren {
    presentation
        .filter(|presentation| presentation.shape != PresentedShape::Raw)
        .map_or(children, |presentation| &presentation.children)
}

/// Display name of an active sum/enum variant.
#[must_use]
pub fn variant_name(variant: &Variant) -> &str {
    variant
        .name
        .as_deref()
        .or_else(|| match variant.members.as_ref() {
            [member] => member.name.as_deref(),
            _ => None,
        })
        .unwrap_or("<unnamed variant>")
}

/// Field or member name of a record-like child (`Member`, `Field`, or `Base`).
#[must_use]
pub fn record_child_name(child: &ValueChild) -> Option<String> {
    match &child.relationship {
        ValueChildRelationship::Member(member) => member.name.as_deref().map(str::to_owned),
        ValueChildRelationship::Field { name } => Some(name.to_string()),
        ValueChildRelationship::Base(_) => Some(child.type_info.name.to_string()),
        _ => None,
    }
}

/// Counts the number of nested row lists produced by outer array dimensions.
#[must_use]
pub fn array_row_lists(dimensions: &[u64]) -> u64 {
    let mut rows = 1_u64;
    let mut lists = 0_u64;
    for &count in dimensions.iter().take(dimensions.len().saturating_sub(1)) {
        rows = rows.saturating_mul(count);
        lists = lists.saturating_add(rows);
    }
    lists
}
