use std::collections::BTreeSet;

use super::signals::Signal;
use crate::ThreadId as Pid;

use crate::protocol::{
    DebuggerEvent, ExceptionDisposition, ExecutionId, ProcessId, Reply, ResumeScope, StepKind,
    StopId, StopReason,
};

use crate::{Error, Result, StackFrameId, VirtualAddress};

use super::breakpoints::{
    install_plan_breakpoint, remove_breakpoint_owner_from, runtime_breakpoint_address,
};

use super::new_task::NewTask;
use super::trap::{AtTrap, Lift, Trap, TrapEvent};
use super::{
    ActiveExecution, ActiveKind, BreakpointOwner, Controller, ExpectedStop, NativeThreadState,
    PendingSignal, Resume, StepOwner, StopBarrier, TargetError, backend_error, debug_thread_id,
    process_id, scoped_threads, validate_process, validate_public_stop, validate_resumable,
    validate_stopped_thread,
};
use crate::target::traits::{LiveTraceOps, is_vanished_tracee};

mod stops;
pub(crate) use stops::{
    barrier_active, begin_visible_stop, finish_barrier_if_ready, go_on_without_plan,
    handle_classified_stop, raise_barrier, reach_advance_target, refresh_thread_names, repairs,
    request_stops, restart_after_internal,
};
use stops::{recover_partial_resume, step_runs_to_guard};

pub(super) fn resume<P: LiveTraceOps>(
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
fn resolve_step_frame<P: LiveTraceOps>(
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
            None => Ok(super::language_exceptions::native_paused_interpreted_frame(
                ctrl, stop_id, pid,
            )
            .unwrap_or(frame)),
        };
    }
    Ok(frame)
}

#[expect(
    clippy::too_many_arguments,
    reason = "a step request names its stop, thread, frame, kind, scope, and exception disposition"
)]
pub(super) fn step<P: LiveTraceOps>(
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

    let frame = if matches!(kind, StepKind::Instruction | StepKind::OverInstruction)
        && frame != StackFrameId::INNERMOST
        && runtime_steps::interpreted_frame(ctrl, stop_id, pid, frame).is_some()
    {
        StackFrameId::INNERMOST
    } else {
        frame
    };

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
fn validate_step<P: LiveTraceOps>(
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
pub(super) fn advance<P: LiveTraceOps>(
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
pub(super) fn advance_targets<P: LiveTraceOps>(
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
pub(crate) fn begin_execution<P: LiveTraceOps>(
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
            return Err(backend_error(TargetError::ResumeRecovery {
                cause,
                recovery: recovery.to_string(),
            }));
        }

        return Err(error);
    }

    ctrl.bump_revision();
    Ok(execution_id)
}
fn install_plan<P: LiveTraceOps>(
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
            return Err(backend_error(TargetError::ResumeRecovery {
                cause: error.to_string(),
                recovery: recovery.to_string(),
            }));
        }
    }

    Err(error)
}
fn restore_unconsumed_signals<P: LiveTraceOps>(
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
pub(super) fn reply_execution<P: LiveTraceOps>(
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
pub(crate) fn begin_pause<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    requested_process: ProcessId,
) -> Result<ExecutionId> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    validate_process(inferior, requested_process)?;
    let execution_id = inferior.run.execution().ok_or(Error::AlreadyStopped)?.id;

    if super::inspector::interrupts::interrupt_javascript(ctrl) {
        return Ok(execution_id);
    }
    if super::runtime_agents::interrupt_agents(ctrl) {
        return Ok(execution_id);
    }
    pause_natively(ctrl)?;
    Ok(execution_id)
}
pub(super) fn pause_natively<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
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

pub(super) fn advance_execution<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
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
        | ActiveKind::RuntimeAssignment { .. }
        | ActiveKind::RuntimeEval { .. } => {
            for &pid in &resume_threads {
                continue_thread(ctrl, pid)?;
            }

            super::inspector::pauses::resume_inspectors(ctrl, &resume_threads)
        }
    }
}
pub(super) fn start_next_repair<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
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
        return Err(backend_error(TargetError::UnexpectedWait(format!(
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
fn resume_awaiting_thread<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    debug_assert!(
        ctrl.session
            .inferior()
            .and_then(|inferior| inferior.threads.get(&pid))
            .is_some_and(|thread| thread.retrap.is_some()),
        "thread {pid} runs alone with no trap to return to"
    );
    resume_native(ctrl, pid, Resume::Continue, true, ExpectedStop::None)
}
pub(super) fn continue_thread<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    if !matches!(inferior.thread(pid)?.state, NativeThreadState::Stopped) {
        return Ok(());
    }

    if super::inspector::steps::step_gate_holds(ctrl, pid) {
        return Ok(());
    }

    resume_native(ctrl, pid, Resume::Continue, true, ExpectedStop::None)
}
pub(super) fn resume_native<P: LiveTraceOps>(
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
