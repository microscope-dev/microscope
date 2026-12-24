//! Breakpoints where a step comes back to. V8 forgets a step when it pauses at a breakpoint in a
//! call the step passes over, and it loses one that leaves a `finally` block by way of a `return`,
//! as Node's loader does. These breakpoints then end the step.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{Value, json};

use super::super::cdp::RequestId;
use super::arming::Target;
use super::pauses::PausedFrame;
use super::steps::{Skips, Stepping};
use super::{Isolate, Placement};
use crate::StepKind;
use microscope_lang_node::inspector_protocol;

/// V8 takes longer for each breakpoint a function already has, so only this many are set on each
/// side of the call.
const NEAREST: usize = 64;

#[derive(Debug, Default)]
pub(super) struct Landing {
    /// The number of the step.
    pub(super) step: Option<u64>,

    /// The deepest the step may end. The function can also run in a deeper call.
    depth: usize,

    /// The line and column the function runs on from.
    from: (u64, u64),

    /// Whether the step passes over the other calls of its statement.
    over: bool,

    asked: BTreeSet<RequestId>,

    /// Where V8 can pause in the function.
    places: BTreeMap<(u64, u64), Value>,

    placements: Vec<Placement>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Landed {
    Elsewhere,

    /// The function runs in a call that the step passes over.
    Deeper,

    Here,
}

impl Isolate {
    /// Finds where the step comes back to from these frames.
    pub(super) fn seek_landing(
        &mut self,
        target: &Target<'_>,
        step: &Stepping,
        frames: &[PausedFrame],
        skips: &Skips<'_>,
    ) {
        self.withdraw_landing(target);
        self.landing = Landing::seek(target, step, frames, skips);
    }

    pub(super) fn withdraw_landing(&mut self, target: &Target<'_>) {
        for placement in std::mem::take(&mut self.landing).placements {
            target.withdraw(placement, &mut self.withdrawn);
        }
    }
}

impl Landing {
    /// Asks V8 where it can pause in the function that the step comes back to.
    fn seek(
        target: &Target<'_>,
        step: &Stepping,
        frames: &[PausedFrame],
        skips: &Skips<'_>,
    ) -> Self {
        let leaves = step.kind == StepKind::Out
            || (frames.first()).is_some_and(|frame| returns(&frame.reported));
        let mut landing = Self {
            step: Some(step.number),
            over: step.kind == StepKind::OverSource && !leaves,
            ..Self::default()
        };
        let back = (frames.iter().enumerate())
            .skip(usize::from(leaves))
            .find(|(_, frame)| frame.path.as_ref().is_some_and(|path| !skips.skip(path)));
        let Some((index, frame)) = back else {
            return landing;
        };

        landing.depth = match step.kind {
            StepKind::IntoSource => usize::MAX,
            _ => frames.len().saturating_sub(index),
        };
        landing.from = (frame.line, frame.column);
        let from = frame.reported.get("location").unwrap_or(&Value::Null);
        let above = |lines: u64| {
            let line = frame.line.checked_sub(lines)?;
            Some(json!({ "scriptId": from.get("scriptId"), "lineNumber": line }))
        };
        // A loop goes back to a line above. V8 lists only the places of the function that a range
        // starts in, and that can be another function, even at the start of a script.
        let ranges = (frame.reported.get("functionLocation").cloned().into_iter())
            .chain([64, 16, 4].into_iter().filter_map(above))
            .map(|start| json!({ "start": start, "end": from, "restrictToFunction": true }))
            .chain([json!({ "start": from, "restrictToFunction": true })]);
        for range in ranges {
            let asked = target.send(inspector_protocol::POSSIBLE_BREAKPOINTS, range);
            landing.asked.extend(asked);
        }
        landing
    }

    pub(super) fn awaits(&self, id: RequestId) -> bool {
        self.asked.contains(&id)
    }

    pub(super) fn answer(&mut self, id: RequestId, mut result: Value) {
        self.asked.remove(&id);
        let places = (result.get_mut("locations"))
            .and_then(Value::as_array_mut)
            .map(std::mem::take);
        self.places
            .extend(places.into_iter().flatten().filter_map(|place| {
                let at = (
                    place.get("lineNumber")?.as_u64()?,
                    place.get("columnNumber")?.as_u64()?,
                );
                Some((at, place))
            }));
    }

    /// Sets the breakpoints, and says whether there are any.
    pub(super) fn set(&mut self, target: &Target<'_>) -> bool {
        if self.placements.is_empty() {
            self.placements = (self.chosen().into_iter())
                .map(|place| target.breakpoint_at(place, ""))
                .collect();
        }
        !self.placements.is_empty()
    }

    /// The first place of each line, nearest the call. On the call's own line, V8 does not tell
    /// the next statement from the rest of this one if both are calls.
    fn chosen(&self) -> Vec<&Value> {
        let mut lines = BTreeSet::new();
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for (&(line, column), place) in &self.places {
            let kind = place["type"].as_str();
            let chosen = if line == self.from.0 {
                !self.over || kind != Some("call")
            } else {
                lines.insert(line)
            };
            // V8 stops at a `debugger` statement by itself.
            if !chosen || kind == Some("debuggerStatement") {
                continue;
            }
            if (line, column) < self.from {
                before.push(place);
            } else {
                after.push(place);
            }
        }

        let end = after.iter().skip(NEAREST).last().copied();
        before.reverse();
        before.truncate(NEAREST);
        after.truncate(NEAREST);
        before.into_iter().chain(after).chain(end).collect()
    }

    pub(super) fn placements(&mut self) -> &mut [Placement] {
        &mut self.placements
    }

    /// Takes the landing's breakpoints out of `hits`.
    pub(super) fn landed(&self, hits: &mut Vec<Arc<str>>, depth: usize) -> Landed {
        let before = hits.len();
        hits.retain(|hit| {
            let mut ids = self.placements.iter().map(|placement| &placement.id);
            !ids.any(|id| id.as_ref() == Some(hit))
        });
        match () {
            () if hits.len() == before => Landed::Elsewhere,
            () if depth > self.depth => Landed::Deeper,
            () => Landed::Here,
        }
    }
}

/// Whether V8 paused where the frame returns.
pub(super) fn returns(frame: &Value) -> bool {
    frame.get("returnValue").is_some()
}
