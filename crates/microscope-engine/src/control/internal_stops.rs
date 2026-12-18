//! Breakpoint, watchpoint, and runtime mutations cannot be applied while threads are running;
//! when requested mid-run, they trigger an internal `StopBarrier`, execute once all threads
//! settle, and transparently resume unless a visible stop occurred concurrently.

use crate::ThreadId as Pid;

use crate::protocol::StopReason;
use crate::{Error, VirtualAddress};

use super::classify::visible_stop_priority;
use super::trap::AtTrap;
use super::{
    ActiveKind, Controller, Edit, Inferior, NativeThreadState, Result, StopBarrier, debug_thread_id,
};
use crate::target::traits::LiveTraceOps;

pub(crate) fn edit<P: LiveTraceOps>(ctrl: &mut Controller<P>, edit: Edit) {
    if ctrl.shutdown.is_some() {
        edit.reject(Error::RequestCancelled);
        return;
    }

    let running = ctrl
        .session
        .inferior()
        .is_some_and(|inferior| inferior.run.stop().is_none())
        && !ctrl.session.starting();
    if !running {
        apply_edit(ctrl, edit);
        return;
    }

    if let Err(error) = begin_internal_stop(ctrl) {
        edit.reject(error);
        return;
    }

    let Some(barrier) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.run.barrier_mut())
    else {
        edit.reject(Error::internal("an internal stop has a barrier"));
        return;
    };

    barrier.queue(edit);
    if let Err(error) = super::run_control::finish_barrier_if_ready(ctrl) {
        super::lifecycle::fail_inferior(ctrl, error);
    }
}
pub(super) fn settle_pending_edits<P: LiveTraceOps>(ctrl: &mut Controller<P>, edits: Vec<Edit>) {
    for edit in edits {
        if ctrl.shutdown.is_some() {
            edit.reject(Error::RequestCancelled);
        } else {
            apply_edit(ctrl, edit);
        }
    }
}
pub(super) fn sites_live<P: LiveTraceOps>(ctrl: &Controller<P>) -> bool {
    !ctrl.session.starting()
        && ctrl.session.inferior().is_some_and(|inferior| {
            inferior
                .threads
                .iter()
                .all(|(&pid, thread)| inferior.settled(pid, thread))
        })
}
pub(super) fn apply_edit<P: LiveTraceOps>(ctrl: &mut Controller<P>, edit: Edit) {
    match edit {
        Edit::AddBreakpoint {
            spec,
            options,
            reply,
        } => {
            let _ = reply.send(super::breakpoints::add_breakpoint(ctrl, spec, *options));
        }
        Edit::SetBreakpointEnabled { id, enabled, reply } => {
            let _ = reply.send(super::breakpoints::set_breakpoint_enabled(
                ctrl, id, enabled,
            ));
        }
        Edit::RemoveBreakpoint { id, reply } => {
            let _ = reply.send(super::breakpoints::remove_breakpoint(ctrl, id));
        }
        Edit::RemoveAllBreakpoints { reply } => {
            let _ = reply.send(super::breakpoints::remove_all_breakpoints(ctrl));
        }

        Edit::AddWatchpoint {
            spec,
            access,
            options,
            reply,
        } => {
            let _ = reply.send(super::watchpoints::add_watchpoint(
                ctrl, spec, access, options,
            ));
        }
        Edit::SetWatchpointEnabled { id, enabled, reply } => {
            let _ = reply.send(super::watchpoints::set_watchpoint_enabled(
                ctrl, id, enabled,
            ));
        }
        Edit::RemoveWatchpoint { id, reply } => {
            let _ = reply.send(super::watchpoints::remove_watchpoint(ctrl, id));
        }
        Edit::RemoveAllWatchpoints { reply } => {
            let _ = reply.send(super::watchpoints::remove_all_watchpoints(ctrl));
        }
        Edit::SetExceptionStops { stops, reply } => {
            let _ = reply.send(super::language_exceptions::set_exception_stops(ctrl, stops));
        }

        Edit::AddCatchpoint {
            id,
            calls,
            phase,
            condition,
            reply,
        } => {
            let _ = reply.send(Ok(super::catchpoints::add_catchpoint(
                ctrl, id, calls, phase, condition,
            )));
        }
        Edit::RemoveCatchpoint { id, reply } => {
            let _ = reply.send(super::catchpoints::remove_catchpoint(ctrl, id));
        }
        Edit::RefreshModules => {
            let _ = super::libraries::refresh_libraries(ctrl);
        }
        Edit::FollowStacks => super::stack_watches::follow_stacks(ctrl),
        Edit::FollowInterpreted => super::interpreted_watches::follow_interpreted(ctrl),
        Edit::AgentReport {
            runtime,
            generation,
            failure,
        } => super::runtime_agents::apply_agent_report(ctrl, runtime, generation, failure.as_ref()),
        Edit::ArmAgents => {
            if super::managed::sync_runtime_arming(ctrl) {
                super::breakpoints::publish_breakpoints_changed(ctrl);
            }
        }
        Edit::ReturnToRuntime { pid } => super::runtime_steps::return_to_runtime(ctrl, pid),
        Edit::InspectorPaused if !super::inspector::teardown::inspector_cleanup_running(ctrl) => {
            super::inspector::pauses::apply_inspector_pauses(ctrl);
        }
        Edit::InspectorPaused => {}
        Edit::InspectorAssigned => super::inspector::assignments::apply_inspector_assignment(ctrl),
        Edit::InspectorCleanup => super::inspector::teardown::apply_inspector_cleanup(ctrl),
    }
}
pub(super) fn queue_internal_edit<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    edit: Edit,
) -> Result<()> {
    if ctrl
        .session
        .inferior()
        .ok_or(Error::NotRunning)?
        .run
        .barrier()
        .is_none()
    {
        begin_internal_stop(ctrl)?;
    }

    let barrier = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.run.barrier_mut())
        .ok_or_else(|| Error::internal("an internal stop has a barrier"))?;

    barrier.queue_once(edit);
    Ok(())
}
pub(super) fn begin_internal_stop<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if inferior.run.barrier().is_some() {
        return Ok(());
    }

    let triggering_thread = *inferior.threads.keys().next().ok_or(Error::NotRunning)?;
    inferior
        .run
        .gather(StopBarrier::internal(triggering_thread))?;

    for installation in inferior.runtimes.agents.values_mut() {
        installation.pause_deadline(std::time::Instant::now());
    }
    super::run_control::request_stops(ctrl)
}
pub(super) fn resume_after_internal_stop<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if !inferior.run.resume() {
        return Ok(());
    }
    for installation in inferior.runtimes.agents.values_mut() {
        installation.start_deadline(std::time::Instant::now());
    }

    match super::watchpoints::sync_debug_registers(ctrl) {
        Err(error @ Error::WatchpointHardwareBusy { thread }) => {
            let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
            let pid = inferior
                .threads
                .keys()
                .copied()
                .find(|&pid| debug_thread_id(pid) == thread)
                .ok_or_else(|| Error::internal("an unarmed thread is the inferior's"))?;
            return super::run_control::begin_visible_stop(
                ctrl,
                pid,
                StopReason::WatchpointArmFailed {
                    thread_id: thread,
                    description: error.to_string().into(),
                },
            );
        }
        result => result?,
    }

    super::run_control::advance_execution(ctrl)
}
pub(super) fn repair_when_alone<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    debug_assert_eq!(
        inferior.thread(pid)?.trap,
        AtTrap::MustStepOver { at: address },
        "thread {pid} steps over a trap it does not stand at"
    );
    debug_assert!(
        inferior
            .run
            .execution()
            .is_some_and(|active| active.resume_threads.contains(&pid)),
        "thread {pid} steps over the trap at {address} outside the execution"
    );
    if inferior.run.barrier().is_none() && others_stopped(inferior, pid) {
        return super::run_control::start_next_repair(ctrl);
    }

    begin_internal_stop(ctrl)?;
    super::run_control::finish_barrier_if_ready(ctrl)
}
pub(super) fn note_step_progress<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) {
    let owner = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match active.kind {
            ActiveKind::Step { owner, .. } => Some(owner),
            _ => None,
        });
    if !owner.is_some_and(|owner| ctrl.runs_step(owner, pid)) {
        return;
    }

    if let Some(ActiveKind::Step { progress_owed, .. }) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.run.execution_mut())
        .map(|active| &mut active.kind)
    {
        *progress_owed = true;
    }
}
pub(super) fn continue_scope_threads<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };

    if inferior.run.barrier().is_some() {
        return Ok(());
    }

    let Some(active) = inferior.run.execution() else {
        return Ok(());
    };

    let threads = active
        .resume_threads
        .iter()
        .copied()
        .filter(|pid| {
            inferior
                .threads
                .get(pid)
                .is_some_and(|thread| matches!(thread.state, NativeThreadState::Stopped))
        })
        .collect::<Vec<_>>();

    for pid in threads {
        super::run_control::continue_thread(ctrl, pid)?;
    }

    Ok(())
}
/// Re-evaluates pending thread stop reasons after deferred edits run at a barrier,
/// dropping hits for removed/disabled breakpoints or watchpoints and updating the barrier.
pub(super) fn settle_edited_reasons<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let unchanged = super::watchpoints::unchanged_watchpoints(
        ctrl,
        ctrl.session
            .inferior()
            .into_iter()
            .flat_map(|inferior| inferior.threads.values())
            .flat_map(|thread| thread.watch_hits.keys().copied()),
    )?;

    let breakpoints = &ctrl.traps.breakpoints;
    let exists = |id| {
        breakpoints
            .iter()
            .any(|breakpoint| breakpoint.id == id && breakpoint.enabled)
    };

    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };

    let Some(resumed) = inferior
        .run
        .execution()
        .map(|active| active.resume_threads.clone())
    else {
        return Ok(());
    };

    for (pid, thread) in &mut inferior.threads {
        if !resumed.contains(pid) {
            continue;
        }

        thread.watch_hits.retain(|id, _| {
            inferior
                .traps
                .watch
                .watchpoints
                .get(id)
                .is_some_and(|record| record.watchpoint.enabled)
                && !unchanged.contains(id)
        });

        match &thread.reason {
            Some(StopReason::Breakpoint { address, hits }) => {
                let hits = hits
                    .iter()
                    .copied()
                    .filter(|hit| exists(hit.breakpoint))
                    .collect::<Vec<_>>();
                let address = *address;
                thread.reason = (!hits.is_empty()).then(|| StopReason::Breakpoint {
                    address,
                    hits: hits.into(),
                });
            }
            Some(StopReason::Watchpoint { .. }) if thread.watch_hits.is_empty() => {
                thread.reason = None;
            }
            _ => {}
        }
    }

    let Some(triggering_thread) = inferior.run.barrier().map(StopBarrier::triggering_thread) else {
        return Ok(());
    };

    let own = inferior
        .threads
        .get(&triggering_thread)
        .and_then(|thread| thread.reason.clone());
    let best = inferior
        .threads
        .iter()
        .filter(|(pid, _)| resumed.contains(pid))
        .filter_map(|(&pid, thread)| thread.reason.clone().map(|reason| (pid, reason)))
        .max_by_key(|(_, reason)| visible_stop_priority(reason));
    if let Some(barrier) = inferior.run.barrier_mut() {
        barrier.settle_dropped_hit(own, best);
    }

    Ok(())
}

impl Edit {
    fn reject(self, error: Error) {
        match self {
            Self::AddBreakpoint { reply, .. }
            | Self::SetBreakpointEnabled { reply, .. }
            | Self::RemoveBreakpoint { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::RemoveAllBreakpoints { reply } => {
                let _ = reply.send(Err(error));
            }

            Self::AddWatchpoint { reply, .. }
            | Self::SetWatchpointEnabled { reply, .. }
            | Self::RemoveWatchpoint { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::RemoveAllWatchpoints { reply } => {
                let _ = reply.send(Err(error));
            }
            Self::SetExceptionStops { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::AddCatchpoint { reply, .. } | Self::RemoveCatchpoint { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::RefreshModules
            | Self::FollowStacks
            | Self::FollowInterpreted
            | Self::ArmAgents
            | Self::ReturnToRuntime { .. }
            | Self::InspectorPaused
            | Self::InspectorAssigned
            | Self::InspectorCleanup
            | Self::AgentReport { .. } => {}
        }
    }
}

fn others_stopped(inferior: &Inferior, pid: Pid) -> bool {
    inferior
        .threads
        .iter()
        .all(|(&other, thread)| other == pid || inferior.settled(other, thread))
}
