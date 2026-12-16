use nix::unistd::Pid;

use super::native::InspectionOps;
use super::{ActiveKind, Controller};
pub(super) use crate::inspect::returns::{Returned, Returning};
use crate::{StepKind, StopReason};

impl<P: InspectionOps> Controller<P> {
    pub(super) fn capture_returned(&self, pid: Pid, reason: &StopReason) -> Option<Returned> {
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

        let inferior = self.session.inferior()?;
        let ActiveKind::Step { start, .. } = &inferior.run.execution()?.kind else {
            return None;
        };

        start.returned.clone().or_else(|| {
            crate::inspect::returns::read_returned(&self.target_view(), pid, start.returning?)
        })
    }

    /// Eagerly snapshots return registers when landing on the return address so
    /// multi-step `StepKind::Out` sequences do not lose them before stopping.
    pub(super) fn note_returned_values(&mut self, pid: Pid) {
        let Some(returning) = self
            .session
            .inferior()
            .and_then(|inferior| inferior.run.execution())
            .and_then(|active| match &active.kind {
                ActiveKind::Step {
                    owner,
                    kind: StepKind::Out,
                    start,
                    ..
                } if self.runs_step(*owner, pid) && start.returned.is_none() => start.returning,
                _ => None,
            })
        else {
            return;
        };

        let returned = crate::inspect::returns::read_returned(&self.target_view(), pid, returning);

        if let Some(ActiveKind::Step { start, .. }) = self
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.run.execution_mut())
            .map(|active| &mut active.kind)
        {
            start.returned = returned;
        }
    }
}
