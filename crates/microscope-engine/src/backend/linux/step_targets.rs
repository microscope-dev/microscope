use std::collections::BTreeSet;

use nix::unistd::Pid;

use crate::protocol::StopId;
use crate::{Error, Result, VirtualAddress};

use super::native::LinuxTraceOps;
use super::{ActiveKind, Controller, ResumeGuard};

impl<P: LinuxTraceOps> Controller<P> {
    pub(super) fn chosen_call(
        &self,
        stop_id: StopId,
        pid: Pid,
        call: VirtualAddress,
    ) -> Result<VirtualAddress> {
        if crate::inspect::step_targets::step_targets(&self.target_view(), stop_id, pid)?
            .iter()
            .any(|target| target.call == call)
        {
            Ok(call)
        } else {
            Err(Error::NotAStepTarget(call))
        }
    }

    pub(super) fn pass_unchosen_call(&mut self, pid: Pid) -> Result<bool> {
        if !self.guard_unchosen_call(pid)? {
            return Ok(false);
        }

        self.continue_thread(pid)?;
        Ok(true)
    }

    pub(super) fn guard_unchosen_call(&mut self, pid: Pid) -> Result<bool> {
        let Some(chosen) = self
            .session
            .inferior()
            .and_then(|inferior| inferior.run.execution())
            .and_then(|active| match &active.kind {
                ActiveKind::Step { start, owner, .. }
                    if self.runs_step(*owner, pid) && start.resume_guard.is_none() =>
                {
                    start.into_call
                }
                _ => None,
            })
        else {
            return Ok(false);
        };

        let registers = self.ptrace.registers(pid)?;
        if registers.program_counter().get() == chosen.get() {
            return Ok(false);
        }

        let inferior = self.session.inferior().ok_or(Error::NotRunning)?;
        let Some((address, stack)) = self.call_return(inferior, pid, &registers)? else {
            return Ok(false);
        };

        let execution = self.active_execution()?;
        self.install_additional_plan_breakpoints(execution, &BTreeSet::from([address]))?;
        if let Some(start) = self.active_step_mut() {
            start.resume_guard = Some(ResumeGuard {
                address,
                stack,
                call: true,
            });
        }

        record!(
            "{pid} runs the call at {:#x} to {address}",
            registers.program_counter().get()
        );

        Ok(true)
    }
}
