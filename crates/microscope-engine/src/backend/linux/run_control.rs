use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::signals::Signal;
use nix::unistd::Pid;

use crate::protocol::{
    DebuggerEvent, ExceptionDisposition, ExecutionId, ProcessId, Reply, ResumeScope, SignalPolicy,
    StepKind, StopId, StopReason, WatchpointId,
};

use crate::{Error, Result, StackFrameId, VirtualAddress};

use super::awaits::Followed;
use super::breakpoints::{
    install_plan_breakpoint, remove_breakpoint_owner_from, runtime_breakpoint_address,
};

use super::classify::format_raw_stop;
use super::loops::LoopReach;
use super::native::{LinuxTraceOps, is_vanished_tracee};
use super::new_task::NewTask;
use super::trap::{AtTrap, Lift, Trap, TrapEvent};
use super::{
    ActiveExecution, ActiveKind, BreakpointOwner, ClassifiedStop, Controller, Edit, ExpectedStop,
    Inferior, LinuxError, NativeThreadState, PendingSignal, PublicStop, Resume, ResumeGuard,
    StepOwner, StopBarrier, backend_error, debug_thread_id, exception_info, pending_exception_info,
    process_id, scoped_threads, steps_instructions, validate_process, validate_public_stop,
    validate_resumable, validate_stopped_thread,
};

pub(super) fn resume<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    process_id: ProcessId,
    stop_id: StopId,
    scope: ResumeScope,
    exception: ExceptionDisposition,
    reply: Reply<ExecutionId>,
) {
    let result = begin_execution(
        ctrl,
        process_id,
        stop_id,
        scope,
        ActiveKind::Continue,
        exception,
    );
    reply_execution(ctrl, result, scope, reply);
}
fn resolve_step_frame<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    stop_id: StopId,
    pid: Pid,
    frame: StackFrameId,
    kind: StepKind,
    into_call: bool,
) -> Result<StackFrameId> {
    if !into_call
        && frame == StackFrameId::INNERMOST
        && matches!(
            kind,
            StepKind::IntoSource | StepKind::OverSource | StepKind::Out
        )
    {
        return match super::language_exceptions::reported_frame(ctrl, stop_id, pid) {
            Some(blamed) => Ok(blamed),
            None if super::language_exceptions::agent_hook(ctrl, pid).is_some() => {
                Err(Error::FrameStepUnsupported(
                    "the agent's stop names no frame of the program to step from".into(),
                ))
            }
            None => Ok(frame),
        };
    }
    Ok(frame)
}

#[expect(
    clippy::too_many_arguments,
    reason = "a step request names its stop, thread, frame, kind, scope, and exception disposition"
)]
pub(super) fn step<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    process_id: ProcessId,
    stop_id: StopId,
    pid: Pid,
    frame: StackFrameId,
    (kind, call): (StepKind, Option<VirtualAddress>),
    scope: ResumeScope,
    exception: ExceptionDisposition,
    reply: Reply<ExecutionId>,
) {
    use super::{awaits, new_task, runtime_steps, step_targets, stepping};

    let valid = match (kind, call) {
        (StepKind::Advance, _) => Err(Error::AdvanceWithoutLocation),
        (StepKind::IntoSource, _) | (_, None) => {
            validate_step(ctrl, process_id, stop_id, pid, frame, kind, scope)
        }
        (_, Some(call)) => Err(Error::NotAStepTarget(call)),
    }
    .and_then(|()| {
        call.map(|call| step_targets::chosen_call(ctrl, stop_id, pid, call))
            .transpose()
    });
    let into_call = match valid {
        Ok(into_call) => into_call,
        Err(error) => {
            let _ = reply.send(Err(error));
            return;
        }
    };

    let frame = match resolve_step_frame(ctrl, stop_id, pid, frame, kind, into_call.is_some()) {
        Ok(frame) => frame,
        Err(error) => {
            let _ = reply.send(Err(error));
            return;
        }
    };
    if into_call.is_none()
        && let Some(interpreted) =
            runtime_steps::runtime_step_origin(ctrl, stop_id, pid, frame, kind)
    {
        let result = runtime_steps::begin_runtime_step(
            ctrl,
            process_id,
            stop_id,
            pid,
            interpreted,
            kind,
            scope,
            exception,
        );
        reply_execution(ctrl, result, scope, reply);
        return;
    }

    let virtual_step = if into_call.is_some() {
        Ok(None)
    } else {
        stepping::try_virtual_step(ctrl, process_id, stop_id, pid, kind)
    };

    match virtual_step {
        Ok(Some((execution, stopped))) => {
            let _ = reply.send(Ok(execution));
            let _ = ctrl.events.send(stopped);
            return;
        }
        Err(error) => {
            let _ = reply.send(Err(error));
            return;
        }
        Ok(None) => {}
    }

    let task = stepping::step_task(ctrl, pid);

    let (requested, kind) = (
        kind,
        match kind {
            StepKind::IntoNewTask => StepKind::OverSource,
            kind => kind,
        },
    );
    let result = stepping::step_start(ctrl, pid, kind, frame).and_then(|mut start| {
        if requested == StepKind::IntoNewTask {
            start.new_task = Some(NewTask::Watching(new_task::task_starters(ctrl)));
        }

        if frame.get() == 0 {
            start.awaiting = awaits::await_step(ctrl, pid, kind, &start);
        }

        start.into_call = into_call;
        begin_execution(
            ctrl,
            process_id,
            stop_id,
            scope,
            ActiveKind::Step {
                owner: StepOwner { thread: pid, task },
                kind,
                requested,
                start: Box::new(start),
                progress_owed: false,
            },
            exception,
        )
    });
    reply_execution(ctrl, result, scope, reply);
}
fn validate_step<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    process_id: ProcessId,
    stop_id: StopId,
    pid: Pid,
    frame: StackFrameId,
    kind: StepKind,
    scope: ResumeScope,
) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    validate_process(inferior, process_id)?;
    validate_public_stop(inferior, Some(stop_id))?;
    validate_resumable(inferior)?;
    validate_stopped_thread(inferior, pid)?;
    if let ResumeScope::Thread(resumed) = scope
        && resumed != debug_thread_id(pid)
    {
        return Err(Error::StepScopeMismatch {
            stepping: debug_thread_id(pid),
            resumed,
        });
    }

    if frame.get() != 0
        && kind != StepKind::Out
        && super::runtime_steps::interpreted_frame(ctrl, stop_id, pid, frame).is_none()
    {
        return Err(Error::FrameStepUnsupported(
            "only stepping out applies to an outer frame; other steps begin at the innermost frame"
                .into(),
        ));
    }

    Ok(())
}
#[expect(
    clippy::too_many_arguments,
    reason = "an advance names its stop, thread, frame, location, scope, and exception disposition"
)]
pub(super) fn advance<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    process_id: ProcessId,
    stop_id: StopId,
    pid: Pid,
    frame: StackFrameId,
    spec: crate::BreakpointSpec,
    scope: ResumeScope,
    exception: ExceptionDisposition,
    reply: Reply<ExecutionId>,
) {
    let result = validate_step(ctrl, process_id, stop_id, pid, frame, StepKind::Out, scope)
        .and_then(|()| advance_targets(ctrl, spec))
        .and_then(|targets| {
            let mut start = super::stepping::step_start(ctrl, pid, StepKind::Out, frame)?;
            start.targets = targets;

            if frame.get() == 0 {
                start.awaiting = super::awaits::await_step(ctrl, pid, StepKind::Out, &start);
            }

            begin_execution(
                ctrl,
                process_id,
                stop_id,
                scope,
                ActiveKind::Step {
                    owner: StepOwner {
                        thread: pid,
                        task: super::stepping::step_task(ctrl, pid),
                    },
                    kind: StepKind::Out,
                    requested: StepKind::Out,
                    start: Box::new(start),
                    progress_owed: false,
                },
                exception,
            )
        });
    reply_execution(ctrl, result, scope, reply);
}
pub(super) fn advance_targets<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    spec: crate::BreakpointSpec,
) -> Result<BTreeSet<VirtualAddress>> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    super::breakpoints::resolve_breakpoint(ctrl, crate::BreakpointId::new(0), spec, false)?
        .locations
        .iter()
        .filter_map(|resolved| runtime_breakpoint_address(inferior, &resolved.location).transpose())
        .collect()
}
pub(super) fn begin_execution<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    requested_process: ProcessId,
    stop_id: StopId,
    scope: ResumeScope,
    mut kind: ActiveKind,
    exception: ExceptionDisposition,
) -> Result<ExecutionId> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    validate_process(inferior, requested_process)?;
    validate_public_stop(inferior, Some(stop_id))?;
    validate_resumable(inferior)?;
    scoped_threads(inferior, scope)?;
    super::runtime_agents::validate_agent_resume(ctrl, scope)?;
    super::watchpoints::sync_debug_registers(ctrl)?;
    super::watchpoints::refresh_watch_baselines(ctrl)?;

    let standing = match &kind {
        ActiveKind::Step { owner, start, .. } if !start.targets.is_empty() => {
            let at = ctrl.ptrace.registers(owner.thread)?.program_counter();
            start.targets.contains(&at).then_some((owner.thread, at))
        }
        _ => None,
    };

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    let resume_threads = scoped_threads(inferior, scope)?;
    inferior.next_execution += 1;
    let execution_id = ExecutionId::new(inferior.next_execution);
    install_plan(ctrl, &kind, execution_id)?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    if let Some((pid, at)) = standing
        && inferior.thread(pid)?.trap != (AtTrap::MustStepOver { at })
        && let ActiveKind::Step { start, .. } = &mut kind
    {
        start.standing = Some(at);
    }

    let mut suppressed = Vec::new();
    if exception == ExceptionDisposition::Suppress {
        for &pid in &resume_threads {
            let thread = inferior.thread_mut(pid)?;
            if let Some(pending) = thread.pending_signal.take() {
                suppressed.push((pid, pending));
            }
        }
    }

    for &pid in &resume_threads {
        inferior.thread_mut(pid)?.reason = None;
    }

    inferior.run.begin(ActiveExecution {
        id: execution_id,
        kind,
        scope,
        resume_threads,
    });

    for installation in inferior.runtimes.agents.values_mut() {
        installation.start_deadline(std::time::Instant::now());
    }

    super::inspector::open_inspectors(ctrl);
    if let Err(error) = advance_execution(ctrl) {
        if is_vanished_tracee(&error) && ctrl.release_superseded_threads(None) {
            ctrl.bump_revision();
            return Ok(execution_id);
        }

        restore_unconsumed_signals(ctrl, &suppressed);
        let cause = error.to_string();
        if let Err(recovery) = recover_partial_resume(ctrl) {
            let _ = super::lifecycle::kill_inferior(ctrl);
            return Err(backend_error(LinuxError::ResumeRecovery {
                cause,
                recovery: recovery.to_string(),
            }));
        }

        return Err(error);
    }

    ctrl.bump_revision();
    Ok(execution_id)
}
fn install_plan<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    kind: &ActiveKind,
    execution: ExecutionId,
) -> Result<()> {
    if let ActiveKind::RuntimeStep { runtime, kind, .. } = kind {
        return super::inspector::addons::install_native_entry(ctrl, *runtime, *kind, execution);
    }
    let ActiveKind::Step { start, .. } = kind else {
        return Ok(());
    };

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let mut installed = Vec::new();
    let mut failure = None;
    for address in start.plan_sites() {
        if let Err(error) = install_plan_breakpoint(&ctrl.ptrace, inferior, address, execution) {
            failure = Some(error);
            break;
        }

        installed.push(address);
    }

    let Some(error) = failure else {
        return Ok(());
    };

    if ctrl.lost_to_sigkill(&error) {
        return Err(error);
    }

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let owner = BreakpointOwner::Plan(execution);
    for address in installed.into_iter().rev() {
        if let Err(recovery) = remove_breakpoint_owner_from(&ctrl.ptrace, inferior, address, owner)
        {
            let _ = ctrl.ptrace.kill(inferior.tgid, Signal::SIGKILL);
            return Err(backend_error(LinuxError::ResumeRecovery {
                cause: error.to_string(),
                recovery: recovery.to_string(),
            }));
        }
    }

    Err(error)
}
fn restore_unconsumed_signals<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    suppressed: &[(Pid, PendingSignal)],
) {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };

    for &(pid, pending) in suppressed {
        if let Some(thread) = inferior.threads.get_mut(&pid)
            && matches!(thread.state, NativeThreadState::Stopped)
            && thread.pending_signal.is_none()
        {
            thread.pending_signal = Some(pending);
        }
    }
}
pub(super) fn reply_execution<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    result: Result<ExecutionId>,
    scope: ResumeScope,
    reply: Reply<ExecutionId>,
) {
    match result {
        Ok(execution_id) => {
            let Some(process_id) = ctrl
                .session
                .inferior()
                .map(|inferior| process_id(inferior.tgid))
            else {
                let _ = reply.send(Err(Error::internal("successful execution has an inferior")));
                return;
            };

            let _ = reply.send(Ok(execution_id));
            let _ = ctrl.events.send(DebuggerEvent::InferiorContinued {
                revision: ctrl.revision,
                process_id,
                execution_id,
                resumed: scope,
            });
        }
        Err(error) => {
            let _ = reply.send(Err(error));
        }
    }
}
pub(super) fn begin_pause<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    requested_process: ProcessId,
) -> Result<ExecutionId> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    validate_process(inferior, requested_process)?;
    let execution_id = inferior.run.execution().ok_or(Error::AlreadyStopped)?.id;

    if super::inspector::interrupts::interrupt_javascript(ctrl) {
        return Ok(execution_id);
    }
    pause_natively(ctrl)?;
    Ok(execution_id)
}
pub(super) fn pause_natively<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if let Some(barrier) = inferior.run.barrier_mut() {
        barrier.pause();
        return Ok(());
    }

    if inferior
        .threads
        .values()
        .all(|thread| matches!(thread.state, NativeThreadState::Exiting))
    {
        return Ok(());
    }

    let triggering_thread = inferior
        .threads
        .iter()
        .find_map(|(&pid, thread)| {
            (matches!(
                thread.state,
                NativeThreadState::Running | NativeThreadState::Starting
            ) || matches!(
                thread.expected,
                ExpectedStop::InitialExec | ExpectedStop::AdoptedExec
            ))
            .then_some(pid)
        })
        .or_else(|| {
            inferior.threads.iter().find_map(|(&pid, thread)| {
                matches!(thread.state, NativeThreadState::Stopped).then_some(pid)
            })
        })
        .ok_or(Error::NotStopped)?;
    inferior
        .run
        .gather(StopBarrier::visible(triggering_thread, StopReason::Pause))?;

    request_stops(ctrl)?;
    finish_barrier_if_ready(ctrl)
}

pub(super) fn advance_execution<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    if inferior.repairing().is_some() || inferior.next_repair().is_some() {
        return start_next_repair(ctrl);
    }

    let active = inferior.run.execution().ok_or(Error::NotRunning)?;
    let (kind, resume_threads) = (active.kind.clone(), active.resume_threads.clone());

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    for thread in inferior.threads.values_mut() {
        if thread.retrap.is_some_and(|address| {
            !inferior
                .traps
                .breakpoints
                .get(&address)
                .is_some_and(|site| site.trap == Trap::Installed)
        }) {
            thread.retrap = None;
        }
    }

    if let Some(pid) = resume_threads.iter().copied().find(|pid| {
        inferior
            .threads
            .get(pid)
            .is_some_and(|thread| thread.retrap.is_some())
    }) {
        return resume_awaiting_thread(ctrl, pid);
    }

    match kind {
        ActiveKind::Step {
            owner: StepOwner { thread, .. },
            kind,
            progress_owed,
            ..
        } => {
            let exiting = ctrl
                .session
                .inferior()
                .and_then(|inferior| inferior.threads.get(&thread))
                .is_none_or(|stepping| !matches!(stepping.state, NativeThreadState::Stopped));
            if exiting {
                return super::internal_stops::continue_scope_threads(ctrl);
            }

            if progress_owed {
                if let Some(ActiveKind::Step { progress_owed, .. }) = ctrl
                    .session
                    .inferior_mut()
                    .and_then(|inferior| inferior.run.execution_mut())
                    .map(|active| &mut active.kind)
                {
                    *progress_owed = false;
                }

                if step_runs_to_guard(ctrl) {
                    super::stepping::start_user_step(ctrl, thread, kind)?;
                } else {
                    super::stepping::complete_user_step(ctrl, thread, kind)?;
                }
            } else if super::stepping::arrival_left_to_a_lost_trap(ctrl, thread)? {
                super::stepping::complete_user_step(ctrl, thread, kind)?;
            } else {
                super::stepping::start_user_step(ctrl, thread, kind)?;
            }

            super::internal_stops::continue_scope_threads(ctrl)?;
            super::inspector::pauses::resume_inspectors(ctrl, &resume_threads)
        }
        ActiveKind::Launch
        | ActiveKind::Continue
        | ActiveKind::RuntimeStep { .. }
        | ActiveKind::RuntimeAssignment { .. } => {
            for &pid in &resume_threads {
                continue_thread(ctrl, pid)?;
            }

            super::inspector::pauses::resume_inspectors(ctrl, &resume_threads)
        }
    }
}
pub(super) fn start_next_repair<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if inferior.repairing().is_some() {
        return Ok(());
    }

    let next = inferior.next_repair();
    let pid = inferior.memory_thread();
    let lifted = inferior
        .traps
        .breakpoints
        .iter()
        .filter(|&(&address, site)| {
            site.trap == Trap::Lifted(Lift::Repair) && next.is_none_or(|(_, next)| next != address)
        })
        .map(|(&address, _)| address)
        .collect::<Vec<_>>();
    for address in lifted {
        ctrl.ptrace
            .reinstall_breakpoint(pid, &mut inferior.traps.breakpoints, address)?;
    }

    let Some((pid, address)) = next else {
        return advance_execution(ctrl);
    };

    if inferior.thread(pid)?.pending_signal.is_some() {
        return Err(backend_error(LinuxError::UnexpectedWait(format!(
            "repair thread {pid} has a pending signal"
        ))));
    }

    if inferior
        .traps
        .breakpoints
        .get(&address)
        .is_some_and(|site| site.trap == Trap::Installed)
    {
        let memory = inferior.memory_thread();
        ctrl.ptrace.lift_breakpoint(
            memory,
            &mut inferior.traps.breakpoints,
            address,
            Lift::Repair,
        )?;
    }
    inferior.trap_event(pid, TrapEvent::RepairStarted)?;

    super::step_targets::guard_unchosen_call(ctrl, pid)?;
    resume_native(ctrl, pid, Resume::Step, false, ExpectedStop::None)
}
fn resume_awaiting_thread<P: LinuxTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    debug_assert!(
        ctrl.session
            .inferior()
            .and_then(|inferior| inferior.threads.get(&pid))
            .is_some_and(|thread| thread.retrap.is_some()),
        "thread {pid} runs alone with no trap to return to"
    );
    resume_native(ctrl, pid, Resume::Continue, true, ExpectedStop::None)
}
pub(super) fn continue_thread<P: LinuxTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    if !matches!(inferior.thread(pid)?.state, NativeThreadState::Stopped) {
        return Ok(());
    }

    if super::inspector::steps::step_gate_holds(ctrl, pid) {
        return Ok(());
    }

    resume_native(ctrl, pid, Resume::Continue, true, ExpectedStop::None)
}
pub(super) fn resume_native<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    resume: Resume,
    deliver_signal: bool,
    expected: ExpectedStop,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let repairing = inferior.thread(pid)?.trap.repairing().is_some();
    let stepping_call = matches!(resume, Resume::Step)
        && (repairing || matches!(expected, ExpectedStop::UserStep { .. }))
        && !ctrl.traps.catchpoints.is_empty()
        && super::catchpoints::steps_into_call(ctrl, pid)?;

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let holds = inferior.holds_signals(inferior.thread(pid)?, &expected);
    let thread = inferior.thread_mut(pid)?;

    debug_assert!(
        matches!(
            thread.state,
            NativeThreadState::Stopped | NativeThreadState::Exiting
        ),
        "resuming thread {pid} from {:?}, not from a stop",
        thread.state
    );

    let mut signal = deliver_signal
        .then(|| thread.pending_signal.map(|pending| pending.signal))
        .flatten()
        .filter(|signal| ctrl.traps.signals.get(*signal).pass);

    if matches!(resume, Resume::Continue) && signal.is_none() && !holds {
        signal = thread
            .held_signal
            .take()
            .map(|held| held.signal)
            .filter(|signal| ctrl.traps.signals.get(*signal).pass);
    }

    let stepping_call = stepping_call && signal.is_none();
    let to_call =
        stepping_call || matches!(resume, Resume::Continue) && !ctrl.traps.catchpoints.is_empty();
    thread.stepping_call = stepping_call;
    thread.call.resume(to_call);

    let result = match resume {
        _ if to_call => ctrl.ptrace.continue_to_syscall(pid, signal),
        Resume::Continue => ctrl.ptrace.continue_execution(pid, signal),
        Resume::Step => ctrl.ptrace.step(pid, signal),
    };

    match result {
        Ok(()) => thread.state = NativeThreadState::Running,
        Err(error) if is_vanished_tracee(&error) => thread.state = NativeThreadState::Exiting,
        Err(error) => return Err(error),
    }

    if deliver_signal {
        thread.pending_signal = None;
    }

    thread.expected = expected;
    thread.reason = None;
    inferior.trap_event(pid, TrapEvent::Resumed)
}
pub(super) fn handle_classified_stop<P: LinuxTraceOps>(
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
        ClassifiedStop::ThreadStart => super::lifecycle::handle_thread_start(ctrl, pid),
        ClassifiedStop::DebuggerRequested => {
            let thread = ctrl
                .session
                .inferior_mut()
                .ok_or(Error::NotRunning)?
                .thread_mut(pid)?;
            thread.reason = None;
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
            super::code_copies::forget_copy_at(ctrl, address);
            super::libraries::queue_module_refresh(ctrl)?;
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
        ClassifiedStop::GroupStop(signal) => {
            begin_visible_stop(ctrl, pid, StopReason::Exception(exception_info(signal)))
        }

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
fn handle_breakpoint_stop<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    inferior.trap_event(pid, TrapEvent::Hit(address))?;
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

    super::stepping::forget_trap_judgement(ctrl, pid, address);
    note_internal_sites(ctrl, pid, address)?;
    let stopping = super::breakpoints::record_breakpoint_hits(ctrl, pid, address);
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
fn arrive_unstopped<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    if let Some(reason) = super::language_exceptions::runtime_hook_stop(ctrl, pid, address) {
        return begin_visible_stop(ctrl, pid, reason);
    }

    if super::awaits::reach_resumed_future(ctrl, pid, address)? {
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
        super::stepping::follow_step(ctrl, pid);
    }

    if let Some((_, kind)) = planned {
        return reach_plan_site(ctrl, pid, address, kind);
    }

    if super::inspector::addons::reach_native_entry(ctrl, pid, address) {
        return if barrier_active(ctrl) {
            finish_barrier_if_ready(ctrl)
        } else {
            super::internal_stops::repair_when_alone(ctrl, pid, address)
        };
    }

    if let Some(kind) = super::runtime_steps::runtime_step_arrival(ctrl, pid, address) {
        return begin_visible_stop(ctrl, pid, StopReason::Step { kind });
    }

    if let Some((_, kind)) = step
        && !steps_instructions(kind)
        && !step_runs_to_guard(ctrl)
        && let Some(reason) = super::stepping::user_step_stop(ctrl, pid, kind)?
    {
        return begin_visible_stop(ctrl, pid, reason);
    }

    if barrier_active(ctrl) {
        finish_barrier_if_ready(ctrl)
    } else {
        super::internal_stops::repair_when_alone(ctrl, pid, address)
    }
}
fn reach_plan_site<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
    kind: StepKind,
) -> Result<()> {
    super::returns::note_returned_values(ctrl, pid);

    if super::stepping::is_advance_target(ctrl, address) {
        return reach_advance_target(ctrl, pid, address);
    }

    if reach_waypoint(ctrl, pid, address)? {
        return Ok(());
    }

    if super::exceptions::go_on_from_landing_pad(ctrl, pid, kind)? {
        return go_on_without_plan(ctrl, pid, address, Some(kind));
    }

    match super::loops::reach_loop(ctrl, pid, address, kind)? {
        LoopReach::Elsewhere => {}
        LoopReach::Complete => {
            return begin_visible_stop(ctrl, pid, StopReason::Step { kind });
        }
        LoopReach::Pass => return super::internal_stops::repair_when_alone(ctrl, pid, address),
        LoopReach::Restarted => {
            return go_on_without_plan(ctrl, pid, address, Some(kind));
        }
    }

    match super::awaits::follow_poll_return(ctrl, pid, kind)? {
        Some(Followed::Waits) => return go_on_without_plan(ctrl, pid, address, None),
        Some(Followed::Ended(reason)) => return begin_visible_stop(ctrl, pid, reason),
        None => {}
    }

    if super::stepping::begin_following(ctrl, pid, kind)?
        || super::loops::wait_for_loop(ctrl, pid, kind)?
    {
        return go_on_without_plan(ctrl, pid, address, Some(kind));
    }

    let mode = super::stepping::step_mode(ctrl, kind);

    if !steps_instructions(kind) {
        super::stepping::begin_epilogue_traversal(ctrl, pid)?;
    }

    super::stepping::note_returned_activation(ctrl, pid, mode)?;

    if super::runtime_steps::source_step_returned_to_runtime(ctrl, pid, mode)?
        || super::inspector::addons::native_step_returned_to_javascript(ctrl, pid, mode)?
    {
        super::stepping::let_step_run_on(ctrl)?;
        super::internal_stops::queue_internal_edit(ctrl, Edit::ReturnToRuntime { pid })?;
        return go_on_without_plan(ctrl, pid, address, None);
    }

    if super::stepping::source_step_returned_to_undescribed_code(ctrl, pid, mode)? {
        super::stepping::let_step_run_on(ctrl)?;
        return go_on_without_plan(ctrl, pid, address, None);
    }

    if let Some(reason) = super::stepping::user_step_stop(ctrl, pid, kind)? {
        return begin_visible_stop(ctrl, pid, reason);
    }

    super::stepping::mark_epilogue_return_for_retirement(ctrl, address);
    super::stepping::mark_return_guard_for_retirement(ctrl, pid, address)?;
    go_on_without_plan(ctrl, pid, address, Some(kind))
}
fn step_runs_to_guard<P: LinuxTraceOps>(ctrl: &Controller<P>) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .is_some_and(|active| {
            matches!(&active.kind, ActiveKind::Step { start, .. } if start.resume_guard.is_some())
        })
}
fn note_internal_sites<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    if super::libraries::is_loader_site(ctrl, address) {
        super::libraries::queue_module_refresh(ctrl)?;
    }

    super::stack_watches::note_stack_move(ctrl, pid, address)?;
    super::interpreted_watches::note_interpreted_move(ctrl, pid, address)?;
    super::indirect::note_resolver(ctrl, pid, address)?;
    super::inspector::note_inspector_hook(ctrl, pid, address)
}
pub(super) fn reach_advance_target<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    if !super::stepping::take_standing_arrival(ctrl, address) {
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
    } else {
        super::internal_stops::repair_when_alone(ctrl, pid, address)
    }
}
pub(super) fn go_on_without_plan<P: LinuxTraceOps>(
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
        super::internal_stops::repair_when_alone(ctrl, pid, address)
    } else if barrier_active(ctrl) {
        finish_barrier_if_ready(ctrl)
    } else if let Some(kind) = stepping {
        super::stepping::start_user_step(ctrl, pid, kind)
    } else {
        continue_thread(ctrl, pid)
    }
}
fn handle_trace_stop<P: LinuxTraceOps>(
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
    let watch = super::watchpoints::stopping_watch_hits(ctrl, pid, watch)?;
    if !watch.is_empty() {
        return finish_watched_instruction(ctrl, pid, &expected, watch);
    }

    finish_traced_instruction(ctrl, pid, expected)
}
fn finish_traced_instruction<P: LinuxTraceOps>(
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
        ExpectedStop::UserStep { kind } => super::stepping::complete_user_step(ctrl, pid, kind),
        other => begin_visible_stop(
            ctrl,
            pid,
            StopReason::Unclassifiable {
                description: format!("unexpected trace stop in {other:?}").into(),
            },
        ),
    }
}
fn handle_watch_stop<P: LinuxTraceOps>(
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
    let owners = super::watchpoints::stopping_watch_hits(ctrl, pid, owners)?;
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
fn finish_watched_instruction<P: LinuxTraceOps>(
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
        super::internal_stops::note_step_progress(ctrl, pid);
    }

    begin_visible_stop(
        ctrl,
        pid,
        StopReason::Watchpoint {
            hits: Arc::from([]),
        },
    )
}
pub(super) fn barrier_active<P: LinuxTraceOps>(ctrl: &Controller<P>) -> bool {
    ctrl.session
        .inferior()
        .is_some_and(|inferior| inferior.run.barrier().is_some())
}
fn settle_trace_during_barrier<P: LinuxTraceOps>(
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
            super::internal_stops::note_step_progress(ctrl, pid);
        }
        ExpectedStop::UserStep { .. } => super::internal_stops::note_step_progress(ctrl, pid),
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
fn handle_signal_stop<P: LinuxTraceOps>(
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

    let terminating = inferior
        .terminating
        .as_mut()
        .filter(|terminating| terminating.signal == pending.signal);
    let policy = if let Some(terminating) = terminating {
        terminating.delivered = true;
        QUIET
    } else {
        ctrl.traps.signals.get(pending.signal)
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
            exception: pending_exception_info(pending),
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
fn stop_for_signal<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    pending: PendingSignal,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if let Some(address) = inferior.thread(pid)?.trap.repairing() {
        inferior.trap_event(pid, TrapEvent::RepairInterrupted)?;
        inferior.thread_mut(pid)?.retrap = Some(address);
        super::breakpoints::restore_active_breakpoints(ctrl)?;
    }

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let thread = inferior.thread_mut(pid)?;
    thread.expected = ExpectedStop::None;
    thread.pending_signal = Some(pending);
    begin_visible_stop(
        ctrl,
        pid,
        StopReason::Exception(pending_exception_info(pending)),
    )
}
fn signal_during_repair<P: LinuxTraceOps>(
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
fn signal_during_step<P: LinuxTraceOps>(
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

    let execution = super::stepping::active_execution(ctrl)?;
    super::breakpoints::install_additional_plan_breakpoints(
        ctrl,
        execution,
        &BTreeSet::from([guard.address]),
    )?;
    if let Some(start) = super::stepping::active_step_mut(ctrl) {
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
fn reach_waypoint<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<bool> {
    if super::new_task::reach_new_task(ctrl, pid, address)? {
        return Ok(true);
    }

    retire_escape(ctrl, address)?;
    reach_resume_guard(ctrl, pid, address)
}
fn retire_escape<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    address: VirtualAddress,
) -> Result<()> {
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
            super::breakpoints::remove_breakpoint_owner(ctrl, site, owner)?;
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
fn reach_resume_guard<P: LinuxTraceOps>(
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

        super::internal_stops::repair_when_alone(ctrl, pid, address)?;
        return Ok(true);
    }

    if let Some(start) = super::stepping::active_step_mut(ctrl) {
        start.resume_guard = None;
    }

    if planned {
        return Ok(false);
    }

    super::breakpoints::remove_breakpoint_owner(ctrl, address, BreakpointOwner::Plan(execution))?;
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
            && let Some(reason) = super::stepping::user_step_stop(ctrl, pid, kind)?
        {
            begin_visible_stop(ctrl, pid, reason)?;
            return Ok(true);
        }

        super::internal_stops::repair_when_alone(ctrl, pid, address)?;
    } else if barrier_active(ctrl) {
        if guard.call {
            super::internal_stops::note_step_progress(ctrl, pid);
        }
        finish_barrier_if_ready(ctrl)?;
    } else if guard.call {
        super::stepping::complete_user_step(ctrl, pid, kind)?;
    } else {
        super::stepping::start_user_step(ctrl, pid, kind)?;
    }

    Ok(true)
}

pub(super) fn repairs<P: LinuxTraceOps>(ctrl: &Controller<P>, pid: Pid) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.threads.get(&pid))
        .is_some_and(|thread| thread.trap.repairing().is_some())
}
fn complete_repair<P: LinuxTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    ctrl.session
        .inferior_mut()
        .ok_or(Error::NotRunning)?
        .trap_event(pid, TrapEvent::Stepped)?;

    super::internal_stops::note_step_progress(ctrl, pid);
    start_next_repair(ctrl)
}
pub(super) fn begin_visible_stop<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    reason: StopReason,
) -> Result<()> {
    let reason = super::awaits::dropped_step_reason(
        ctrl,
        super::new_task::requested_step_reason(ctrl, reason),
    );
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let thread = inferior.thread_mut(pid)?;
    thread.state = NativeThreadState::Stopped;
    thread.reason = Some(reason.clone());
    thread.expected = ExpectedStop::None;

    raise_barrier(ctrl, pid, reason)
}
pub(super) fn raise_barrier<P: LinuxTraceOps>(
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
fn recover_partial_resume<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    super::breakpoints::restore_active_breakpoints(ctrl)?;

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
pub(super) fn request_stops<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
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
fn presenting_thread<P: LinuxTraceOps>(ctrl: &Controller<P>, triggering_thread: Pid) -> Pid {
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
fn apply_pending_edits<P: LinuxTraceOps>(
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
        super::internal_stops::apply_edit(ctrl, edit);
    }

    super::internal_stops::settle_edited_reasons(ctrl)?;
    Ok(stepping_hit.filter(|(pid, _)| {
        ctrl.session
            .inferior()
            .and_then(|inferior| inferior.threads.get(pid))
            .is_some_and(|thread| thread.reason.is_none())
    }))
}
fn stepping_thread_hit<P: LinuxTraceOps>(ctrl: &Controller<P>) -> Option<(Pid, VirtualAddress)> {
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
pub(super) fn finish_barrier_if_ready<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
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

    if super::lifecycle::settle_vfork_windows(ctrl)? {
        return Ok(());
    }

    let _span = crate::span!("stop");
    if ctrl.session.attaching() {
        if super::lifecycle::seize_untraced_threads(ctrl)? {
            return Ok(());
        }

        super::lifecycle::initialize_attached_inferior(ctrl)?;
    } else if super::lifecycle::drain_queued_traps(ctrl)? {
        return Ok(());
    }

    super::breakpoints::restore_active_breakpoints(ctrl)?;

    if let Some((pid, address)) = apply_pending_edits(ctrl)? {
        return arrive_unstopped(ctrl, pid, address);
    }

    if super::inspector::teardown::inspector_cleanup_barrier(ctrl)? {
        return Ok(());
    }

    if ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.barrier())
        .is_some_and(|barrier| barrier.reason().is_none())
    {
        return super::internal_stops::resume_after_internal_stop(ctrl);
    }

    if let Some(execution) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .map(|active| active.id)
    {
        super::breakpoints::cleanup_plan_breakpoints(ctrl, execution)?;
    }

    super::runtime_steps::end_runtime_step(ctrl);
    super::assignments::end_runtime_assignment(ctrl);

    let exec_replaced = ctrl
        .session
        .inferior()
        .is_some_and(|inferior| inferior.unfollowed_exec.is_some());
    if !exec_replaced {
        super::libraries::refresh_libraries(ctrl)?;
    }

    super::watchpoints::evaluate_watchpoints(ctrl)?;
    refresh_thread_names(ctrl);

    let (triggering_thread, reason) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.barrier())
        .and_then(StopBarrier::publishable)
        .ok_or_else(|| Error::internal("ready barrier publishes a reason"))?;
    publish_stop(ctrl, triggering_thread, reason)
}
fn publish_stop<P: LinuxTraceOps>(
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
    let returned = super::returns::capture_returned(ctrl, triggering_thread, &reason);

    let temporaries_removed = super::breakpoints::remove_stopped_temporaries(ctrl)?;
    super::inspector::pauses::mark_published_pause(ctrl, triggering_thread, &reason);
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
    let reported =
        super::inspector::pauses::inspector_holds(ctrl, debug_thread_id(triggering_thread))
            || match reason {
                StopReason::LanguageException(_) | StopReason::Breakpoint { address: None, .. } => {
                    true
                }
                StopReason::Step { .. } | StopReason::StepIncomplete { .. } => {
                    super::language_exceptions::agent_hook(ctrl, triggering_thread).is_some()
                }
                _ => false,
            };

    let watched = match reason {
        StopReason::Watchpoint { ref hits } => hits.first().and_then(|hit| {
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
        super::language_exceptions::select_blamed_frame(ctrl, triggering_thread);
    } else if let Some(frame) = watched {
        super::language_exceptions::select_interpreted_frame(ctrl, triggering_thread, frame);
    }

    super::assignments::select_assigned_frame(ctrl, &reason);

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
        super::breakpoints::publish_breakpoints_changed(ctrl);
    }

    if let Some(reply) = ctrl.session.take_attach() {
        let _ = reply.send(Ok(stop_id));
    }

    super::assignments::answer_assignment(ctrl, stop_id, &reason_published);

    Ok(())
}
pub(super) fn refresh_thread_names<P: LinuxTraceOps>(ctrl: &mut Controller<P>) {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };

    for (&pid, thread) in &mut inferior.threads {
        thread.name = ctrl.ptrace.thread_name(inferior.tgid, pid);
    }
}
pub(super) fn restart_after_internal<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
) -> Result<()> {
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
        ExpectedStop::UserStep { kind } => super::stepping::start_user_step(ctrl, pid, kind),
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
