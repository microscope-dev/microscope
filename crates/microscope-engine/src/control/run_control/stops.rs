use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::ThreadId as Pid;

use crate::protocol::{DebuggerEvent, SignalPolicy, StepKind, StopId, StopReason, WatchpointId};

use crate::{Error, Result, VirtualAddress};

use super::super::awaits::Followed;

use super::super::classify::format_raw_stop;
use super::super::loops::LoopReach;
use super::super::trap::{AtTrap, Lift, Trap, TrapEvent};
use super::super::{
    ActiveKind, BreakpointOwner, ClassifiedStop, Controller, Edit, ExpectedStop, Inferior,
    NativeThreadState, PendingSignal, PublicStop, Resume, ResumeGuard, StopBarrier,
    debug_thread_id, exception_info, pending_exception_info, process_id, steps_instructions,
};
use crate::target::signals::Signal;
use crate::target::traits::{LiveTraceOps, is_vanished_tracee};

use super::{continue_thread, resume_awaiting_thread, resume_native, start_next_repair};

pub fn handle_classified_stop<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    stop: ClassifiedStop,
) -> Result<()> {
    record!("classified {pid} as {stop:?}");

    {
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior.thread_mut(pid)?.state = NativeThreadState::Stopped;
    }

    match stop {
        ClassifiedStop::ThreadStart => super::super::lifecycle::handle_thread_start(ctrl, pid),
        ClassifiedStop::DebuggerRequested => {
            let barrier = barrier_active(ctrl);
            let thread = ctrl
                .session
                .inferior_mut()
                .ok_or(Error::NotRunning)?
                .thread_mut(pid)?;
            if !barrier {
                thread.reason = None;
            }
            thread.debugger_stop_pending = false;
            restart_after_internal(ctrl, pid)
        }
        ClassifiedStop::RemovedTrap => {
            record!("{pid} executed a trap before its site was removed");
            ctrl.session
                .inferior_mut()
                .ok_or(Error::NotRunning)?
                .thread_mut(pid)?
                .reason = None;
            restart_after_internal(ctrl, pid)
        }

        ClassifiedStop::CarriedTrap => {
            record!("{pid} executed a trap carried by moved or copied code");
            ctrl.session
                .inferior_mut()
                .ok_or(Error::NotRunning)?
                .thread_mut(pid)?
                .reason = None;
            let address = ctrl.ptrace.registers(pid)?.program_counter().get();
            super::super::code_copies::forget_copy_at(ctrl, address);
            super::super::libraries::queue_module_refresh(ctrl)?;
            restart_after_internal(ctrl, pid)
        }
        ClassifiedStop::Breakpoint(address) => handle_breakpoint_stop(ctrl, pid, address),
        ClassifiedStop::ProgramTrap(address) => begin_visible_stop(
            ctrl,
            pid,
            StopReason::ProgramBreakpoint {
                address: Some(address),
            },
        ),
        ClassifiedStop::Watch(owners) => handle_watch_stop(ctrl, pid, owners),
        ClassifiedStop::Trace { watch } => handle_trace_stop(ctrl, pid, watch),
        ClassifiedStop::SignalDelivery(pending) => handle_signal_stop(ctrl, pid, pending),
        ClassifiedStop::GroupStop(signal) => begin_visible_stop(
            ctrl,
            pid,
            StopReason::Exception(exception_info(ctrl.ptrace.target().os, signal)),
        ),

        ClassifiedStop::Superseded => {
            let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
            inferior.thread_mut(pid)?.state = NativeThreadState::Running;
            Ok(())
        }
        ClassifiedStop::Unclassifiable(raw) => begin_visible_stop(
            ctrl,
            pid,
            StopReason::Unclassifiable {
                description: format_raw_stop(&raw).into(),
            },
        ),
    }
}
fn handle_breakpoint_stop<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    let nop_companion = super::super::language_exceptions::is_nop_companion_hook(ctrl, address);
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if !nop_companion {
        inferior.trap_event(pid, TrapEvent::Hit(address))?;
    }
    let thread = inferior.thread_mut(pid)?;
    if thread.retrap == Some(address) {
        thread.retrap = None;
        debug_assert!(
            inferior
                .run
                .execution()
                .is_some_and(|active| active.resume_threads.contains(&pid)),
            "thread {pid} returned to the trap at {address} outside the execution"
        );
        return start_next_repair(ctrl);
    }

    super::super::stepping::forget_trap_judgement(ctrl, pid, address);
    note_internal_sites(ctrl, pid, address)?;
    let stopping = super::super::breakpoints::record_breakpoint_hits(ctrl, pid, address);
    if !stopping.is_empty() {
        return begin_visible_stop(
            ctrl,
            pid,
            StopReason::Breakpoint {
                address: Some(address),
                hits: stopping,
            },
        );
    }

    arrive_unstopped(ctrl, pid, address)
}
fn arrive_unstopped<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    if let Some(reason) = super::super::language_exceptions::runtime_hook_stop(ctrl, pid, address) {
        let park_for_sigkill =
            super::super::language_exceptions::is_nop_companion_hook(ctrl, address)
                && ctrl.ptrace.target().os == crate::TargetOs::Linux
                && ctrl
                    .session
                    .inferior()
                    .is_some_and(|inferior| inferior.origin.seized());
        if park_for_sigkill {
            return begin_parked_visible_stop(ctrl, pid, reason);
        }
        return begin_visible_stop(ctrl, pid, reason);
    }

    if super::super::awaits::reach_resumed_future(ctrl, pid, address)? {
        return Ok(());
    }

    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let step = inferior
        .run
        .execution()
        .and_then(|active| match &active.kind {
            ActiveKind::Step { owner, kind, .. } if ctrl.runs_step(*owner, pid) => {
                Some((active.id, *kind))
            }
            _ => None,
        });
    let planned = step.filter(|(execution, _)| {
        inferior
            .traps
            .breakpoints
            .get(&address)
            .is_some_and(|site| site.owners.contains(&BreakpointOwner::Plan(*execution)))
    });
    if step.is_some() {
        super::super::stepping::follow_step(ctrl, pid);
    }

    if let Some((_, kind)) = planned {
        return reach_plan_site(ctrl, pid, address, kind);
    }

    if super::super::inspector::addons::reach_native_entry(ctrl, pid, address) {
        return if barrier_active(ctrl) {
            finish_barrier_if_ready(ctrl)
        } else {
            super::super::internal_stops::repair_when_alone(ctrl, pid, address)
        };
    }

    if let Some(kind) = super::super::runtime_steps::runtime_step_arrival(ctrl, pid, address) {
        return begin_visible_stop(ctrl, pid, StopReason::Step { kind });
    }

    if let Some((_, kind)) = step
        && !steps_instructions(kind)
        && !step_runs_to_guard(ctrl)
        && let Some(reason) = super::super::stepping::user_step_stop(ctrl, pid, kind)?
    {
        return begin_visible_stop(ctrl, pid, reason);
    }

    if barrier_active(ctrl) {
        finish_barrier_if_ready(ctrl)
    } else if ctrl
        .session
        .inferior()
        .ok_or(Error::NotRunning)?
        .thread(pid)?
        .trap
        == (AtTrap::MustStepOver { at: address })
    {
        super::super::internal_stops::repair_when_alone(ctrl, pid, address)
    } else {
        continue_thread(ctrl, pid)
    }
}
fn reach_plan_site<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
    kind: StepKind,
) -> Result<()> {
    super::super::returns::note_returned_values(ctrl, pid);

    if super::super::stepping::is_advance_target(ctrl, address) {
        return reach_advance_target(ctrl, pid, address);
    }

    if reach_waypoint(ctrl, pid, address)? {
        return Ok(());
    }

    if super::super::exceptions::go_on_from_landing_pad(ctrl, pid, kind)? {
        return go_on_without_plan(ctrl, pid, address, Some(kind));
    }

    match super::super::loops::reach_loop(ctrl, pid, address, kind)? {
        LoopReach::Elsewhere => {}
        LoopReach::Complete => {
            return begin_visible_stop(ctrl, pid, StopReason::Step { kind });
        }
        LoopReach::Pass => {
            return super::super::internal_stops::repair_when_alone(ctrl, pid, address);
        }
        LoopReach::Restarted => {
            return go_on_without_plan(ctrl, pid, address, Some(kind));
        }
    }

    match super::super::awaits::follow_poll_return(ctrl, pid, kind)? {
        Some(Followed::Waits) => return go_on_without_plan(ctrl, pid, address, None),
        Some(Followed::Ended(reason)) => return begin_visible_stop(ctrl, pid, reason),
        None => {}
    }

    if super::super::stepping::begin_following(ctrl, pid, kind)?
        || super::super::loops::wait_for_loop(ctrl, pid, kind)?
    {
        return go_on_without_plan(ctrl, pid, address, Some(kind));
    }

    let mode = super::super::stepping::step_mode(ctrl, kind);

    if !steps_instructions(kind) {
        super::super::stepping::begin_epilogue_traversal(ctrl, pid)?;
    }

    super::super::stepping::note_returned_activation(ctrl, pid, mode)?;

    if super::super::runtime_steps::source_step_returned_to_runtime(ctrl, pid, mode)?
        || super::super::inspector::addons::native_step_returned_to_javascript(ctrl, pid, mode)?
    {
        super::super::stepping::let_step_run_on(ctrl)?;
        super::super::internal_stops::queue_internal_edit(ctrl, Edit::ReturnToRuntime { pid })?;
        return go_on_without_plan(ctrl, pid, address, None);
    }

    if super::super::stepping::source_step_returned_to_undescribed_code(ctrl, pid, mode)? {
        super::super::stepping::let_step_run_on(ctrl)?;
        return go_on_without_plan(ctrl, pid, address, None);
    }

    if let Some(reason) = super::super::stepping::user_step_stop(ctrl, pid, kind)? {
        return begin_visible_stop(ctrl, pid, reason);
    }

    super::super::stepping::mark_epilogue_return_for_retirement(ctrl, address);
    super::super::stepping::mark_return_guard_for_retirement(ctrl, pid, address)?;
    go_on_without_plan(ctrl, pid, address, Some(kind))
}
pub fn step_runs_to_guard<P: LiveTraceOps>(ctrl: &Controller<P>) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .is_some_and(|active| {
            matches!(&active.kind, ActiveKind::Step { start, .. } if start.resume_guard.is_some())
        })
}
fn note_internal_sites<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    if super::super::libraries::is_loader_site(ctrl, address) {
        super::super::libraries::queue_module_refresh(ctrl)?;
    }

    super::super::stack_watches::note_stack_move(ctrl, pid, address)?;
    super::super::interpreted_watches::note_interpreted_move(ctrl, pid, address)?;
    super::super::indirect::note_resolver(ctrl, pid, address)?;
    super::super::inspector::note_inspector_hook(ctrl, pid, address)
}
pub fn reach_advance_target<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    if !super::super::stepping::take_standing_arrival(ctrl, address) {
        return begin_visible_stop(
            ctrl,
            pid,
            StopReason::Step {
                kind: StepKind::Advance,
            },
        );
    }

    if barrier_active(ctrl) {
        finish_barrier_if_ready(ctrl)
    } else if ctrl
        .session
        .inferior()
        .ok_or(Error::NotRunning)?
        .thread(pid)?
        .trap
        == (AtTrap::MustStepOver { at: address })
    {
        super::super::internal_stops::repair_when_alone(ctrl, pid, address)
    } else {
        continue_thread(ctrl, pid)
    }
}
pub fn go_on_without_plan<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
    stepping: Option<StepKind>,
) -> Result<()> {
    let trapped = ctrl
        .session
        .inferior()
        .ok_or(Error::NotRunning)?
        .thread(pid)?
        .trap
        == (AtTrap::MustStepOver { at: address });
    if trapped {
        super::super::internal_stops::repair_when_alone(ctrl, pid, address)
    } else if barrier_active(ctrl) {
        finish_barrier_if_ready(ctrl)
    } else if let Some(kind) = stepping {
        super::super::stepping::start_user_step(ctrl, pid, kind)
    } else {
        continue_thread(ctrl, pid)
    }
}
fn handle_trace_stop<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    watch: BTreeSet<WatchpointId>,
) -> Result<()> {
    let expected = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.threads.get_mut(&pid))
        .map(|thread| std::mem::replace(&mut thread.expected, ExpectedStop::None))
        .ok_or(Error::NotRunning)?;
    let watch = super::super::watchpoints::stopping_watch_hits(ctrl, pid, watch)?;
    if !watch.is_empty() {
        return finish_watched_instruction(ctrl, pid, &expected, watch);
    }

    finish_traced_instruction(ctrl, pid, expected)
}
fn finish_traced_instruction<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    expected: ExpectedStop,
) -> Result<()> {
    if barrier_active(ctrl) {
        return settle_trace_during_barrier(ctrl, pid, expected);
    }

    if repairs(ctrl, pid) {
        return complete_repair(ctrl, pid);
    }

    match expected {
        ExpectedStop::UserStep { kind } => {
            super::super::stepping::complete_user_step(ctrl, pid, kind)
        }
        other => begin_visible_stop(
            ctrl,
            pid,
            StopReason::Unclassifiable {
                description: format!("unexpected trace stop in {other:?}").into(),
            },
        ),
    }
}
fn handle_watch_stop<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    owners: BTreeSet<WatchpointId>,
) -> Result<()> {
    let expected = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.threads.get_mut(&pid))
        .map(|thread| std::mem::replace(&mut thread.expected, ExpectedStop::None))
        .ok_or(Error::NotRunning)?;
    let owners = super::super::watchpoints::stopping_watch_hits(ctrl, pid, owners)?;
    if !owners.is_empty() {
        return finish_watched_instruction(ctrl, pid, &expected, owners);
    }

    match expected {
        _ if repairs(ctrl, pid) => finish_traced_instruction(ctrl, pid, expected),
        ExpectedStop::UserStep { .. } => finish_traced_instruction(ctrl, pid, expected),
        expected => {
            ctrl.session
                .inferior_mut()
                .ok_or(Error::NotRunning)?
                .thread_mut(pid)?
                .expected = expected;
            restart_after_internal(ctrl, pid)
        }
    }
}
fn finish_watched_instruction<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    expected: &ExpectedStop,
    owners: BTreeMap<WatchpointId, u64>,
) -> Result<()> {
    let repaired = repairs(ctrl, pid);
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if repaired {
        inferior.trap_event(pid, TrapEvent::Stepped)?;
    }

    inferior.thread_mut(pid)?.watch_hits.extend(owners);
    if repaired || matches!(expected, ExpectedStop::UserStep { .. }) {
        super::super::internal_stops::note_step_progress(ctrl, pid);
    }

    begin_visible_stop(
        ctrl,
        pid,
        StopReason::Watchpoint {
            hits: Arc::from([]),
        },
    )
}
pub fn barrier_active<P: LiveTraceOps>(ctrl: &Controller<P>) -> bool {
    ctrl.session
        .inferior()
        .is_some_and(|inferior| inferior.run.barrier().is_some())
}
fn settle_trace_during_barrier<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    expected: ExpectedStop,
) -> Result<()> {
    match expected {
        _ if repairs(ctrl, pid) => {
            ctrl.session
                .inferior_mut()
                .ok_or(Error::NotRunning)?
                .trap_event(pid, TrapEvent::Stepped)?;
            super::super::internal_stops::note_step_progress(ctrl, pid);
        }
        ExpectedStop::UserStep { .. } => {
            super::super::internal_stops::note_step_progress(ctrl, pid);
        }
        other => {
            return begin_visible_stop(
                ctrl,
                pid,
                StopReason::Unclassifiable {
                    description: format!("unexpected trace stop during a stop in {other:?}").into(),
                },
            );
        }
    }

    finish_barrier_if_ready(ctrl)
}
fn handle_signal_stop<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    pending: PendingSignal,
) -> Result<()> {
    const QUIET: SignalPolicy = SignalPolicy {
        stop: false,
        print: false,
        pass: true,
    };
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    let tgid = inferior.tgid;
    let terminating = inferior
        .terminating
        .as_mut()
        .filter(|terminating| terminating.signal == pending.signal);
    let policy = if let Some(terminating) = terminating {
        terminating.delivered = true;
        QUIET
    } else if !ctrl.traps.signals.is_overridden(pending.signal)
        && ctrl.ptrace.signal_ignored(tgid, pid, pending.signal)
    {
        QUIET
    } else {
        // Cargo wakes one of its own threads with SIGUSR1.
        let own = pending.signal == Signal::sigusr1(ctrl.ptrace.target().os)
            && !ctrl.traps.signals.is_overridden(pending.signal)
            && crate::group::following::is_launcher(ctrl);
        let policy = ctrl.traps.signals.get(pending.signal);
        SignalPolicy {
            stop: policy.stop && !own,
            ..policy
        }
    };

    if policy.stop {
        return stop_for_signal(ctrl, pid, pending);
    }

    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    if policy.print {
        let _ = ctrl.events.send(DebuggerEvent::SignalReceived {
            revision: ctrl.revision,
            process_id: process_id(inferior.tgid),
            thread_id: debug_thread_id(pid),
            exception: pending_exception_info(ctrl.ptrace.target().os, pending),
        });
    }

    let thread = inferior.thread(pid)?;
    let expected = thread.expected.clone();
    let repairing = thread.trap.repairing();
    let mut delivered = policy.pass.then_some(pending);
    if let Some(pending) = delivered.filter(|pending| {
        inferior.holds_signals(thread, &expected)
            && crate::inspect::runtimes::defers(&ctrl.target_view(), pending.signal)
    }) {
        record!("hold {} in {pid}", pending.signal);
        ctrl.session
            .inferior_mut()
            .ok_or(Error::NotRunning)?
            .thread_mut(pid)?
            .held_signal = Some(pending);
        delivered = None;
    }

    if let Some(address) = repairing {
        return signal_during_repair(ctrl, pid, address, delivered);
    }

    match expected {
        ExpectedStop::UserStep { kind } => signal_during_step(ctrl, pid, kind, delivered),
        expected => {
            ctrl.session
                .inferior_mut()
                .ok_or(Error::NotRunning)?
                .thread_mut(pid)?
                .pending_signal = delivered;
            if barrier_active(ctrl) {
                return finish_barrier_if_ready(ctrl);
            }

            resume_native(ctrl, pid, Resume::Continue, true, expected)
        }
    }
}
fn stop_for_signal<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    pending: PendingSignal,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if let Some(address) = inferior.thread(pid)?.trap.repairing() {
        inferior.trap_event(pid, TrapEvent::RepairInterrupted)?;
        inferior.thread_mut(pid)?.retrap = Some(address);
        super::super::breakpoints::restore_active_breakpoints(ctrl)?;
    }

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let thread = inferior.thread_mut(pid)?;
    thread.expected = ExpectedStop::None;
    thread.pending_signal = Some(pending);
    let os = ctrl.ptrace.target().os;
    begin_visible_stop(
        ctrl,
        pid,
        StopReason::Exception(pending_exception_info(os, pending)),
    )
}
fn signal_during_repair<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
    delivered: Option<PendingSignal>,
) -> Result<()> {
    let barrier = barrier_active(ctrl);
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let Some(pending) = delivered else {
        inferior.thread_mut(pid)?.pending_signal = None;
        if barrier {
            return finish_barrier_if_ready(ctrl);
        }

        return resume_native(ctrl, pid, Resume::Step, false, ExpectedStop::None);
    };

    if inferior
        .traps
        .breakpoints
        .get(&address)
        .is_some_and(|site| site.trap == Trap::Lifted(Lift::Repair))
    {
        let memory = inferior.memory_thread();
        ctrl.ptrace
            .reinstall_breakpoint(memory, &mut inferior.traps.breakpoints, address)?;
    }
    inferior.trap_event(pid, TrapEvent::RepairInterrupted)?;
    let thread = inferior.thread_mut(pid)?;
    thread.retrap = Some(address);
    thread.pending_signal = Some(pending);
    thread.expected = ExpectedStop::None;
    if barrier {
        finish_barrier_if_ready(ctrl)
    } else {
        resume_awaiting_thread(ctrl, pid)
    }
}
fn signal_during_step<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    kind: StepKind,
    delivered: Option<PendingSignal>,
) -> Result<()> {
    let barrier = barrier_active(ctrl);
    let Some(pending) = delivered else {
        ctrl.session
            .inferior_mut()
            .ok_or(Error::NotRunning)?
            .thread_mut(pid)?
            .pending_signal = None;
        if barrier {
            return finish_barrier_if_ready(ctrl);
        }

        return resume_native(
            ctrl,
            pid,
            Resume::Step,
            false,
            ExpectedStop::UserStep { kind },
        );
    };

    let registers = ctrl.ptrace.registers(pid)?;
    let guard = ResumeGuard {
        address: registers.program_counter(),
        stack: crate::inspect::frames::stack_position(&ctrl.target_view(), pid, &registers),
        call: false,
    };

    let execution = super::super::stepping::active_execution(ctrl)?;
    super::super::breakpoints::install_additional_plan_breakpoints(
        ctrl,
        execution,
        &BTreeSet::from([guard.address]),
    )?;
    if let Some(start) = super::super::stepping::active_step_mut(ctrl) {
        start.resume_guard = Some(guard);
    }

    let thread = ctrl
        .session
        .inferior_mut()
        .ok_or(Error::NotRunning)?
        .thread_mut(pid)?;
    thread.pending_signal = Some(pending);
    thread.expected = ExpectedStop::None;
    if barrier {
        finish_barrier_if_ready(ctrl)
    } else {
        continue_thread(ctrl, pid)
    }
}
fn reach_waypoint<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<bool> {
    if super::super::new_task::reach_new_task(ctrl, pid, address)? {
        return Ok(true);
    }

    retire_escape(ctrl, address)?;
    reach_resume_guard(ctrl, pid, address)
}
fn retire_escape<P: LiveTraceOps>(ctrl: &mut Controller<P>, address: VirtualAddress) -> Result<()> {
    let Some((execution, retired)) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.run.execution_mut())
        .and_then(|active| match &mut active.kind {
            ActiveKind::Step { start, .. } if start.escape.contains(&address) => {
                let escape = std::mem::take(&mut start.escape);
                let retired = escape
                    .into_iter()
                    .filter(|site| !start.owns_plan_site(*site))
                    .collect::<Vec<_>>();
                Some((active.id, retired))
            }
            _ => None,
        })
    else {
        return Ok(());
    };

    let owner = BreakpointOwner::Plan(execution);
    for site in retired {
        let planted = ctrl.session.inferior().is_some_and(|inferior| {
            inferior
                .traps
                .breakpoints
                .get(&site)
                .is_some_and(|breakpoint| breakpoint.owners.contains(&owner))
        });
        if planted {
            super::super::breakpoints::remove_breakpoint_owner(ctrl, site, owner)?;
        }

        if let Some(sites) = ctrl
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.traps.plan_sites.get_mut(&execution))
        {
            sites.remove(&site);
        }
    }

    Ok(())
}
fn reach_resume_guard<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<bool> {
    let Some((execution, kind, guard, planned)) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step {
                owner, kind, start, ..
            } if ctrl.runs_step(*owner, pid) => start
                .resume_guard
                .filter(|guard| guard.address == address)
                .map(|guard| {
                    let planned = start.plan_addresses.contains(&address)
                        || start.panic_guards.contains(&address)
                        || start.landing_pads.contains(&address)
                        || start.targets.contains(&address)
                        || start.escape.contains(&address)
                        || start
                            .new_task
                            .as_ref()
                            .is_some_and(|task| task.owns(address));
                    (active.id, *kind, guard, planned)
                }),
            _ => None,
        })
    else {
        return Ok(false);
    };

    if crate::inspect::frames::stack_position(
        &ctrl.target_view(),
        pid,
        &ctrl.ptrace.registers(pid)?,
    ) != guard.stack
    {
        if planned {
            return Ok(false);
        }

        super::super::internal_stops::repair_when_alone(ctrl, pid, address)?;
        return Ok(true);
    }

    if let Some(start) = super::super::stepping::active_step_mut(ctrl) {
        start.resume_guard = None;
    }

    if planned {
        return Ok(false);
    }

    super::super::breakpoints::remove_breakpoint_owner(
        ctrl,
        address,
        BreakpointOwner::Plan(execution),
    )?;
    if let Some(sites) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.traps.plan_sites.get_mut(&execution))
    {
        sites.remove(&address);
    }

    let trapped = matches!(
        ctrl.session
            .inferior()
            .ok_or(Error::NotRunning)?
            .thread(pid)?
            .trap,
        AtTrap::MustStepOver { .. }
    );
    if trapped {
        if !steps_instructions(kind)
            && let Some(reason) = super::super::stepping::user_step_stop(ctrl, pid, kind)?
        {
            begin_visible_stop(ctrl, pid, reason)?;
            return Ok(true);
        }

        super::super::internal_stops::repair_when_alone(ctrl, pid, address)?;
    } else if barrier_active(ctrl) {
        if guard.call {
            super::super::internal_stops::note_step_progress(ctrl, pid);
        }
        finish_barrier_if_ready(ctrl)?;
    } else if guard.call {
        super::super::stepping::complete_user_step(ctrl, pid, kind)?;
    } else {
        super::super::stepping::start_user_step(ctrl, pid, kind)?;
    }

    Ok(true)
}

pub fn repairs<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.threads.get(&pid))
        .is_some_and(|thread| thread.trap.repairing().is_some())
}
fn complete_repair<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    ctrl.session
        .inferior_mut()
        .ok_or(Error::NotRunning)?
        .trap_event(pid, TrapEvent::Stepped)?;

    super::super::internal_stops::note_step_progress(ctrl, pid);
    start_next_repair(ctrl)
}
pub fn begin_visible_stop<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    reason: StopReason,
) -> Result<()> {
    let reason = super::super::awaits::dropped_step_reason(
        ctrl,
        super::super::new_task::requested_step_reason(ctrl, reason),
    );
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let thread = inferior.thread_mut(pid)?;
    thread.state = NativeThreadState::Stopped;
    thread.reason = Some(reason.clone());
    thread.expected = ExpectedStop::None;

    raise_barrier(ctrl, pid, reason)
}

fn begin_parked_visible_stop<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    reason: StopReason,
) -> Result<()> {
    let reason = super::super::awaits::dropped_step_reason(
        ctrl,
        super::super::new_task::requested_step_reason(ctrl, reason),
    );
    {
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        let thread = inferior.thread_mut(pid)?;
        thread.state = NativeThreadState::Stopped;
        thread.reason = Some(reason.clone());
        thread.expected = ExpectedStop::None;
        if let Some(barrier) = inferior.run.barrier_mut() {
            barrier.offer(Some(pid), reason);
        } else {
            inferior.run.gather(StopBarrier::visible(pid, reason))?;
            request_stops(ctrl)?;
        }
        // Convert the SIGTRAP signal-delivery-stop into a PTRACE_EVENT_STOP
        // (`exit_code = 0`) without executing user instructions so that
        // `SIGKILL` of the debugger resumes the tracee cleanly without
        // delivering a fatal SIGTRAP.
        if ctrl.ptrace.interrupt(pid)? {
            ctrl.ptrace.continue_execution(pid, None)?;
            let thread = ctrl
                .session
                .inferior_mut()
                .ok_or(Error::NotRunning)?
                .thread_mut(pid)?;
            thread.debugger_stop_pending = true;
            thread.state = NativeThreadState::StopRequested;
        }
    }

    finish_barrier_if_ready(ctrl)
}
pub fn raise_barrier<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    reason: StopReason,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if let Some(barrier) = inferior.run.barrier_mut() {
        barrier.offer(Some(pid), reason);
    } else {
        inferior.run.gather(StopBarrier::visible(pid, reason))?;
        request_stops(ctrl)?;
    }

    finish_barrier_if_ready(ctrl)
}
pub fn recover_partial_resume<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    super::super::breakpoints::restore_active_breakpoints(ctrl)?;

    {
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        let triggering_thread = inferior
            .threads
            .iter()
            .find_map(|(&pid, thread)| {
                matches!(thread.state, NativeThreadState::Stopped).then_some(pid)
            })
            .or_else(|| inferior.threads.keys().next().copied())
            .ok_or(Error::NotRunning)?;
        let reason = StopReason::Unclassifiable {
            description: "execution resume failed; the debugger recovered to all-stop".into(),
        };

        inferior.thread_mut(triggering_thread)?.reason = Some(reason.clone());
        if let Some(barrier) = inferior.run.barrier_mut() {
            barrier.offer(Some(triggering_thread), reason);
        } else {
            inferior
                .run
                .gather(StopBarrier::visible(triggering_thread, reason))?;
        }
    }

    request_stops(ctrl)?;
    finish_barrier_if_ready(ctrl)
}
pub fn request_stops<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let tgid = inferior.tgid;
    let attached = inferior.origin.seized();
    let running: Vec<_> = inferior
        .threads
        .iter()
        .filter_map(|(&pid, thread)| {
            matches!(thread.state, NativeThreadState::Running).then_some(pid)
        })
        .collect();

    for pid in running {
        let thread = inferior.thread_mut(pid)?;
        if attached {
            let _ = ctrl.ptrace.interrupt(pid)?;
        } else if !thread.debugger_stop_pending {
            match ctrl.ptrace.request_stop(tgid, pid) {
                Err(error) if is_vanished_tracee(&error) => {}
                result => result?,
            }
        }

        thread.debugger_stop_pending = true;
        thread.state = NativeThreadState::StopRequested;
    }

    Ok(())
}
fn presenting_thread<P: LiveTraceOps>(ctrl: &Controller<P>, triggering_thread: Pid) -> Pid {
    ctrl.session
        .inferior()
        .filter(|inferior| {
            inferior
                .threads
                .get(&triggering_thread)
                .is_some_and(|thread| inferior.exited_leader(triggering_thread, thread))
        })
        .and_then(|inferior| {
            inferior.threads.iter().find_map(|(&pid, thread)| {
                matches!(thread.state, NativeThreadState::Stopped).then_some(pid)
            })
        })
        .unwrap_or(triggering_thread)
}
fn apply_pending_edits<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
) -> Result<Option<(Pid, VirtualAddress)>> {
    let edits = ctrl
        .session
        .inferior_mut()
        .map(Inferior::take_pending_edits)
        .unwrap_or_default();
    let stepping_hit = if edits.is_empty() {
        None
    } else {
        stepping_thread_hit(ctrl)
    };

    for edit in edits {
        super::super::internal_stops::apply_edit(ctrl, edit);
    }

    super::super::internal_stops::settle_edited_reasons(ctrl)?;
    Ok(stepping_hit.filter(|(pid, _)| {
        ctrl.session
            .inferior()
            .and_then(|inferior| inferior.threads.get(pid))
            .is_some_and(|thread| thread.reason.is_none())
    }))
}
fn stepping_thread_hit<P: LiveTraceOps>(ctrl: &Controller<P>) -> Option<(Pid, VirtualAddress)> {
    let inferior = ctrl.session.inferior()?;
    let ActiveKind::Step { owner, .. } = inferior.run.execution()?.kind else {
        return None;
    };

    inferior
        .threads
        .iter()
        .find_map(|(&pid, thread)| match thread.reason {
            Some(StopReason::Breakpoint {
                address: Some(address),
                ..
            }) if ctrl.runs_step(owner, pid) => Some((pid, address)),
            _ => None,
        })
}
pub fn finish_barrier_if_ready<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let ready = ctrl.session.inferior().is_some_and(|inferior| {
        inferior.run.barrier().is_some()
            && inferior
                .threads
                .iter()
                .all(|(&pid, thread)| inferior.settled(pid, thread))
    });
    if !ready {
        return Ok(());
    }

    if super::super::lifecycle::settle_vfork_windows(ctrl)? {
        return Ok(());
    }

    let _span = crate::span!("stop");
    if ctrl.session.attaching() {
        if super::super::lifecycle::seize_untraced_threads(ctrl)? {
            return Ok(());
        }

        super::super::lifecycle::initialize_attached_inferior(ctrl)?;
    } else if super::super::lifecycle::drain_queued_traps(ctrl)? {
        return Ok(());
    }

    super::super::breakpoints::restore_active_breakpoints(ctrl)?;

    if let Some((pid, address)) = apply_pending_edits(ctrl)? {
        return arrive_unstopped(ctrl, pid, address);
    }

    if super::super::inspector::teardown::inspector_cleanup_barrier(ctrl)? {
        return Ok(());
    }

    if ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.barrier())
        .is_some_and(|barrier| barrier.reason().is_none())
    {
        return super::super::internal_stops::resume_after_internal_stop(ctrl);
    }

    if let Some(execution) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .map(|active| active.id)
    {
        super::super::breakpoints::cleanup_plan_breakpoints(ctrl, execution)?;
    }

    super::super::runtime_steps::end_runtime_step(ctrl);
    super::super::assignments::end_runtime_assignment(ctrl);
    super::super::eval_call::end_runtime_eval(ctrl);

    let exec_replaced = ctrl
        .session
        .inferior()
        .is_some_and(|inferior| inferior.unfollowed_exec.is_some());
    if !exec_replaced {
        super::super::libraries::refresh_libraries(ctrl)?;
    }

    super::super::watchpoints::evaluate_watchpoints(ctrl)?;
    refresh_thread_names(ctrl);

    let (triggering_thread, reason) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.barrier())
        .and_then(StopBarrier::publishable)
        .ok_or_else(|| Error::internal("ready barrier publishes a reason"))?;
    publish_stop(ctrl, triggering_thread, reason)
}
fn select_published_stop_frame<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    stop_id: StopId,
    triggering_thread: Pid,
    reason: &StopReason,
) {
    let reported =
        super::super::inspector::pauses::inspector_holds(ctrl, debug_thread_id(triggering_thread))
            || match reason {
                StopReason::LanguageException(_) | StopReason::Breakpoint { address: None, .. } => {
                    true
                }
                StopReason::Step { .. } | StopReason::StepIncomplete { .. } | StopReason::Pause => {
                    super::super::language_exceptions::agent_hook(ctrl, triggering_thread).is_some()
                }
                _ => false,
            };
    let paused_interpreted = (!reported && matches!(reason, StopReason::Pause))
        .then(|| {
            super::super::language_exceptions::native_paused_interpreted_frame(
                ctrl,
                stop_id,
                triggering_thread,
            )
        })
        .flatten();
    let watched = match reason {
        StopReason::Watchpoint { hits } => hits.first().and_then(|hit| {
            match ctrl
                .session
                .inferior()?
                .traps
                .watch
                .watchpoints
                .get(&hit.watchpoint)?
                .watchpoint
                .scope
            {
                crate::WatchScope::Interpreted { frame, .. } => Some(frame),
                _ => None,
            }
        }),
        _ => None,
    };
    if reported {
        super::super::language_exceptions::select_blamed_frame(ctrl, triggering_thread);
    } else if let Some(frame) = paused_interpreted {
        super::super::language_exceptions::select_frame_id(ctrl, triggering_thread, frame);
    } else if let Some(frame) = watched {
        super::super::language_exceptions::select_interpreted_frame(ctrl, triggering_thread, frame);
    }
}

fn publish_stop<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    triggering_thread: Pid,
    reason: StopReason,
) -> Result<()> {
    let triggering_thread = presenting_thread(ctrl, triggering_thread);
    let presentation = crate::inspect::frames::presentation_for_thread(
        &ctrl.target_view(),
        triggering_thread,
        Some(&reason),
    )?;
    let returned = super::super::returns::capture_returned(ctrl, triggering_thread, &reason);

    let temporaries_removed = super::super::breakpoints::remove_stopped_temporaries(ctrl)?;
    super::super::inspector::pauses::mark_published_pause(ctrl, triggering_thread, &reason);
    let stop_id = ctrl.ptrace.allocate_stop_id()?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    check_publishable(inferior, stop_id);

    for thread in inferior.threads.values_mut() {
        thread.expected = ExpectedStop::None;
    }

    inferior.runtimes.inspectors.end_interrupt();

    inferior.terminating = inferior
        .terminating
        .filter(|terminating| !terminating.delivered);
    let mut stop = PublicStop::new(
        stop_id,
        triggering_thread,
        reason.clone(),
        BTreeMap::from([(triggering_thread, presentation)]),
    );
    stop.returned = returned;
    let execution = inferior.run.publish(stop)?;

    for installation in inferior.runtimes.agents.values_mut() {
        installation.pause_deadline(std::time::Instant::now());
    }

    let process_id = process_id(inferior.tgid);
    super::super::runtime_agents::clear_agent_pause(ctrl);
    select_published_stop_frame(ctrl, stop_id, triggering_thread, &reason);

    super::super::assignments::select_assigned_frame(ctrl, &reason);
    super::super::eval_call::select_eval_frame(ctrl, &reason);

    ctrl.bump_revision();

    if ctrl.session.attaching() {
        let _ = ctrl.events.send(DebuggerEvent::InferiorAttached {
            revision: ctrl.revision,
            process_id,
        });
    }

    let reason_published = reason.clone();
    let _ = ctrl.events.send(DebuggerEvent::InferiorStopped {
        revision: ctrl.revision,
        process_id,
        execution_id: execution,
        stop_id,
        thread_id: debug_thread_id(triggering_thread),
        reason,
    });

    if temporaries_removed {
        super::super::breakpoints::publish_breakpoints_changed(ctrl);
    }

    if let Some(reply) = ctrl.session.take_attach() {
        let _ = reply.send(Ok(stop_id));
    }

    super::super::assignments::answer_assignment(ctrl, stop_id, &reason_published);
    super::super::eval_call::answer_eval_call(ctrl, &reason_published);

    Ok(())
}
pub fn refresh_thread_names<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };

    for (&pid, thread) in &mut inferior.threads {
        thread.name = ctrl.ptrace.thread_name(inferior.tgid, pid);
    }
}
pub fn restart_after_internal<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    if barrier_active(ctrl) {
        return finish_barrier_if_ready(ctrl);
    }

    let thread = ctrl
        .session
        .inferior()
        .ok_or(Error::NotRunning)?
        .thread(pid)?;
    if thread.trap.repairing().is_some() {
        return resume_native(ctrl, pid, Resume::Step, false, ExpectedStop::None);
    }
    if thread.retrap.is_some() {
        return resume_awaiting_thread(ctrl, pid);
    }

    match thread.expected.clone() {
        ExpectedStop::UserStep { kind } => super::super::stepping::start_user_step(ctrl, pid, kind),
        ExpectedStop::InitialExec
        | ExpectedStop::AdoptedExec
        | ExpectedStop::InitialAttach
        | ExpectedStop::None => continue_thread(ctrl, pid),
    }
}

fn check_publishable(inferior: &Inferior, stop_id: StopId) {
    for (&pid, thread) in &inferior.threads {
        debug_assert!(
            inferior.settled(pid, thread),
            "publishing stop {stop_id} while thread {pid} is {:?}",
            thread.state
        );
        debug_assert!(
            thread.trap.repairing().is_none(),
            "publishing stop {stop_id} while thread {pid} steps over a trap"
        );
    }

    let execution = inferior.run.execution().map(|active| active.id);
    for (&address, site) in &inferior.traps.breakpoints {
        debug_assert!(
            site.trap == Trap::Installed,
            "publishing stop {stop_id} with the trap at {address} lifted"
        );
        debug_assert!(
            execution.is_none_or(|execution| {
                !site.owners.contains(&BreakpointOwner::Plan(execution))
            }),
            "publishing stop {stop_id} while execution {execution:?} still owns the \
             trap at {address}"
        );
    }
}
