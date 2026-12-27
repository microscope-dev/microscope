use crate::ThreadId as Pid;

use super::{ActiveKind, Controller};
pub(super) use crate::inspect::returns::{Returned, Returning};
use crate::target::traits::TargetRead;
use crate::{StepKind, StopReason};

pub(super) fn capture_returned<P: TargetRead>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    reason: &StopReason,
) -> Option<Returned> {
    let pending_interpreted = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.steps.pending_returned.take());
    if !matches!(
        reason,
        StopReason::Step {
            kind: StepKind::Out
        } | StopReason::TaskEnded {
            kind: StepKind::Out,
            ..
        }
    ) {
        return None;
    }

    if let Some((runtime, thread, returned)) = pending_interpreted
        && thread == pid
    {
        return Some(Returned::Interpreted {
            runtime,
            thread,
            function: returned.function,
            object: returned.object,
        });
    }

    let inferior = ctrl.session.inferior()?;
    let ActiveKind::Step { start, .. } = &inferior.run.execution()?.kind else {
        return None;
    };

    start.returned.clone().or_else(|| {
        crate::inspect::returns::read_returned(&ctrl.target_view(), pid, start.returning?)
    })
}
/// Eagerly snapshots return registers when landing on the return address so
/// multi-step `StepKind::Out` sequences do not lose them before stopping.
pub(super) fn note_returned_values<P: TargetRead>(ctrl: &mut Controller<P>, pid: Pid) {
    let Some(returning) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step {
                owner,
                kind: StepKind::Out,
                start,
                ..
            } if ctrl.runs_step(*owner, pid) && start.returned.is_none() => start.returning,
            _ => None,
        })
    else {
        return;
    };

    let returned = crate::inspect::returns::read_returned(&ctrl.target_view(), pid, returning);

    if let Some(ActiveKind::Step { start, .. }) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.run.execution_mut())
        .map(|active| &mut active.kind)
    {
        start.returned = returned;
    }
}
