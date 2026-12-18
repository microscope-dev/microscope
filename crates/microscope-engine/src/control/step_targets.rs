use std::collections::BTreeSet;

use crate::ThreadId as Pid;

use crate::protocol::StopId;
use crate::{Error, Result, VirtualAddress};

use super::{ActiveKind, Controller, ResumeGuard};
use crate::target::traits::LiveTraceOps;

pub(super) fn chosen_call<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    stop_id: StopId,
    pid: Pid,
    call: VirtualAddress,
) -> Result<VirtualAddress> {
    if crate::inspect::step_targets::step_targets(&ctrl.target_view(), stop_id, pid)?
        .iter()
        .any(|target| target.call == call)
    {
        Ok(call)
    } else {
        Err(Error::NotAStepTarget(call))
    }
}
pub(super) fn pass_unchosen_call<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
) -> Result<bool> {
    if !guard_unchosen_call(ctrl, pid)? {
        return Ok(false);
    }

    super::run_control::continue_thread(ctrl, pid)?;
    Ok(true)
}
pub(super) fn guard_unchosen_call<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
) -> Result<bool> {
    let Some(chosen) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { start, owner, .. }
                if ctrl.runs_step(*owner, pid) && start.resume_guard.is_none() =>
            {
                start.into_call
            }
            _ => None,
        })
    else {
        return Ok(false);
    };

    let registers = ctrl.ptrace.registers(pid)?;
    if registers.program_counter().get() == chosen.get() {
        return Ok(false);
    }

    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let Some((address, stack)) = super::stepping::call_return(ctrl, inferior, pid, &registers)?
    else {
        return Ok(false);
    };

    let execution = super::stepping::active_execution(ctrl)?;
    super::breakpoints::install_additional_plan_breakpoints(
        ctrl,
        execution,
        &BTreeSet::from([address]),
    )?;
    if let Some(start) = super::stepping::active_step_mut(ctrl) {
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
