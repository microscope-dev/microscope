//! Inferior launch, `PTRACE_SEIZE` attach, `fork`/`vfork`/`exec` tracking, detach, and shutdown.
//!
//! Multi-thread attach loops over `/proc/<pid>/task` until no unseized threads remain and
//! verifies `process_start_time` to reject PID reuse during attach.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::super::signals::Signal;
use crate::ThreadId as Pid;
use crate::target::events::WaitEvent;

use crate::protocol::{
    DebuggerEvent, ExceptionDisposition, ExitStatus, ProcessId, Reply, ResumeScope, StopReason,
};

use crate::{Error, Result};

use super::super::breakpoints::{lift_all_traps, reinstall_all_traps};
use super::super::session::{Ended, Session, Shutdown, Traced};
use super::super::trap::{AtTrap, Lift, Trap};
use super::super::{
    ActiveKind, ClassifiedStop, Controller, ExpectedStop, InferiorOrigin, NativeThreadState,
    Orphans, Start, TargetError, Terminating, TraceThread, Tracked, VforkWindow, backend_error,
    debug_thread_id, exception_info, process_id,
};
use crate::target::traits::{LiveTraceOps, is_vanished_tracee};

use super::{
    adopt_unannounced_fork_children, event_message_of, executable_load_bias, handle_initial_stop,
    load_main_image, release_exiting_thread, replace_main_program, scrub_and_settle,
    seize_untraced_threads, settle_fork_child, start, track_fork_child,
};

pub fn handle_orphan_wait<P: LiveTraceOps>(ctrl: &mut Controller<P>, status: WaitEvent) -> bool {
    let pid = status.pid();
    let Some(orphans) = ctrl.session.orphans_mut() else {
        return !ctrl.session.is_idle();
    };

    match status {
        WaitEvent::Stopped(..)
        | WaitEvent::PtraceEvent(_, _, crate::target::events::EVENT_STOP) => {
            let parent = orphans.parent;
            let sites = orphans.children.remove(&pid);
            if let Some(sites) = sites
                && !scrub_and_settle(ctrl, parent, pid, &sites, false)
                && let Some(orphans) = ctrl.session.orphans_mut()
            {
                orphans.killed.insert(pid);
            }
        }
        WaitEvent::PtraceEvent(_, _, crate::target::events::EVENT_EXIT) => {
            let _ = release_exiting_thread(ctrl, pid);
        }
        WaitEvent::Exited(..) | WaitEvent::Signaled(..) => {
            orphans.children.remove(&pid);
            orphans.killed.remove(&pid);
        }
        _ => {}
    }

    if ctrl
        .session
        .orphans_mut()
        .is_some_and(|orphans| !orphans.children.is_empty() || !orphans.killed.is_empty())
    {
        return true;
    }

    let Session::Draining {
        orphans,
        deferred,
        ended,
        cleanup_error,
    } = std::mem::replace(&mut ctrl.session, Session::idle())
    else {
        return true;
    };

    if orphans
        .waiter
        .is_some_and(|waiter| ctrl.join_waiter(waiter).is_err())
    {
        record!("the waiter of the orphaned children panicked");
    }

    if ctrl.shutdown.is_some() {
        ctrl.session = Session::Idle {
            ended: Some(ended),
            cleanup_error: None,
        };
        finish_shutdown(ctrl, cleanup_result(cleanup_error));
        return false;
    }

    ctrl.session = Session::Idle {
        ended: Some(ended),
        cleanup_error,
    };
    if let Some(pending_start) = deferred {
        start(ctrl, pending_start);
    }

    true
}
#[expect(
    clippy::too_many_lines,
    reason = "one reset per piece of state an exec replaces"
)]
pub fn handle_exec_event<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    let Some(old_tid) = event_message_of(ctrl, pid)? else {
        return super::super::run_control::handle_classified_stop(
            ctrl,
            pid,
            ClassifiedStop::Superseded,
        );
    };

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let mut survivor = inferior
        .threads
        .remove(&old_tid)
        .or_else(|| inferior.threads.remove(&pid))
        .unwrap_or_else(|| TraceThread::starting(ExpectedStop::None));

    let tgid = inferior.tgid;
    if matches!(survivor.expected, ExpectedStop::AdoptedExec) {
        if old_tid != pid {
            inferior.tracked.insert(old_tid, Tracked::Retired);
        }
        for other in std::mem::take(&mut inferior.threads).into_keys() {
            inferior.tracked.insert(other, Tracked::Retired);
        }
        inferior.tracked.remove(&pid);
        inferior.main_thread = pid;
        survivor.expected = ExpectedStop::InitialExec;
        inferior.threads.insert(pid, survivor);
        if let Some(active) = inferior.run.execution_mut() {
            if !active.resume_threads.is_empty() {
                active.resume_threads = BTreeSet::from([pid]);
            }
            if matches!(active.scope, ResumeScope::Thread(_)) {
                active.scope = ResumeScope::Thread(pid);
            }
        }
        if let Some(barrier) = inferior.run.barrier_mut() {
            let trigger = barrier.triggering_thread();
            if trigger != pid {
                barrier.replace_triggering_thread(trigger, pid);
            }
        }
        if executable_load_bias(ctrl, tgid).is_err() {
            return Err(backend_error(TargetError::ExecutedAnotherProgram(
                ctrl.modules.main.executable.to_path_buf(),
            )));
        }

        return handle_initial_stop(ctrl, pid);
    }

    if old_tid != pid {
        inferior.tracked.insert(old_tid, Tracked::Retired);
    }
    for other in std::mem::take(&mut inferior.threads).into_keys() {
        inferior.tracked.insert(other, Tracked::Retired);
    }
    survivor.state = NativeThreadState::Stopped;
    survivor.expected = ExpectedStop::None;
    survivor.pending_signal = None;
    survivor.held_signal = None;
    survivor.trap = AtTrap::Clear;
    survivor.retrap = None;
    survivor.stack_start = ctrl
        .ptrace
        .registers(pid)
        .ok()
        .map(|registers| registers.stack_pointer());

    inferior.tracked.remove(&pid);
    inferior.main_thread = pid;
    inferior.threads.insert(pid, survivor);
    if let Some(active) = inferior.run.execution_mut() {
        if !active.resume_threads.is_empty() {
            active.resume_threads = BTreeSet::from([pid]);
        }
        if matches!(active.scope, ResumeScope::Thread(_)) {
            active.scope = ResumeScope::Thread(pid);
        }
    }
    if let Some(barrier) = inferior.run.barrier_mut() {
        let trigger = barrier.triggering_thread();
        if trigger != pid {
            barrier.replace_triggering_thread(trigger, pid);
        }
    }
    if let Some(stop) = inferior.run.stop_mut() {
        stop.presentations.clear();
        stop.selected_thread = Some(pid);
    }
    inferior.traps.breakpoints.clear();
    inferior.traps.former_sites.clear();
    inferior.traps.plan_sites.clear();
    inferior.traps.loader_site = None;
    inferior.runtimes.hooks.clear();
    let agent_cleanup = inferior.retire_agents_after_exit();
    if let Some(Ok(launch)) = inferior.runtimes.python_launch.as_ref()
        && launch.still_in_environment(tgid)
    {
        launch.drain();
    } else {
        inferior.runtimes.python_launch = None;
    }
    let had_arming_reasons = !inferior.traps.managed.unarmed.is_empty();
    inferior.traps.managed = super::super::managed::ManagedSites::default();
    inferior.traps.stack_moves.clear();
    inferior.traps.interpreted_moves.clear();
    inferior.steps.indirect = super::super::indirect::IndirectFunctions::default();
    inferior.runtimes.inspectors = super::super::inspector::Inspectors::default();

    super::super::watchpoints::discard_watchpoints(ctrl);

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let generation = inferior.traps.watch.generation;
    if let Some(thread) = inferior.threads.get_mut(&pid) {
        thread.armed = Some(generation);
        thread.watch_hits.clear();
    }

    if ctrl.group.is_some()
        && let Ok(program) = ctrl.ptrace.process_program(tgid).map(|p| p.path)
        && super::super::follow::demotes_at_exec(ctrl, &program)
    {
        leave_for_watching(ctrl, program);
        return Ok(());
    }

    super::super::modules::reset_runtime_modules(ctrl);
    super::super::run_control::refresh_thread_names(ctrl);

    let load_bias = executable_load_bias(ctrl, tgid).or_else(|_| replace_main_program(ctrl, tgid));
    let followed = load_bias.is_ok();

    match load_bias {
        Ok(load_bias) => load_main_image(ctrl, load_bias)?,
        Err(error) => {
            ctrl.session
                .inferior_mut()
                .ok_or(Error::NotRunning)?
                .unfollowed_exec = Some(error.to_string());
        }
    }
    if had_arming_reasons
        && ctrl
            .session
            .inferior()
            .is_some_and(|inferior| inferior.traps.managed.unarmed.is_empty())
    {
        super::super::breakpoints::publish_breakpoints_changed(ctrl);
    }

    let continued = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .is_some_and(|active| {
            matches!(
                active.kind,
                super::super::ActiveKind::Continue | super::super::ActiveKind::Launch
            )
        });
    if followed && agent_cleanup.is_ok() && continued && !ctrl.traps.exec_stops {
        return super::super::run_control::restart_after_internal(ctrl, pid);
    }

    let reason = agent_cleanup.map_or_else(
        |description| StopReason::RuntimeEvent { description },
        |()| StopReason::Exec { followed },
    );

    super::super::run_control::begin_visible_stop(ctrl, pid, reason)
}

pub fn drain_queued_traps<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<bool> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if !inferior.origin.seized() {
        return Ok(false);
    }

    let candidates = inferior
        .threads
        .iter()
        .filter(|(_, thread)| {
            matches!(thread.state, NativeThreadState::Stopped) && thread.pending_signal.is_none()
        })
        .map(|(&pid, _)| pid)
        .collect::<Vec<_>>();

    let mut queued = Vec::new();
    for pid in candidates {
        if ctrl.ptrace.queued_signal(pid, Signal::SIGTRAP)? {
            queued.push(pid);
        }
    }
    let resumed = !queued.is_empty();

    for pid in queued {
        resume_to_drain(ctrl, pid)?;
    }

    Ok(resumed)
}
pub fn drain_requested_stops<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<bool> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if inferior.origin.seized() {
        return Ok(false);
    }

    let candidates = inferior
        .threads
        .iter()
        .filter(|(_, thread)| {
            matches!(thread.state, NativeThreadState::Stopped) && thread.debugger_stop_pending
        })
        .map(|(&pid, _)| pid)
        .collect::<Vec<_>>();

    let mut queued = Vec::new();
    for pid in candidates {
        if ctrl
            .ptrace
            .queued_signal(pid, Signal::sigstop(ctrl.ptrace.target().os))?
        {
            queued.push(pid);
        } else {
            inferior.thread_mut(pid)?.debugger_stop_pending = false;
        }
    }
    let resumed = !queued.is_empty();

    for pid in queued {
        resume_to_drain(ctrl, pid)?;
    }

    Ok(resumed)
}
fn resume_to_drain<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let thread = inferior.thread_mut(pid)?;
    let signal = thread
        .pending_signal
        .take()
        .map(|pending| pending.signal)
        .filter(|signal| ctrl.traps.signals.get(*signal).pass);
    match ctrl.ptrace.continue_execution(pid, signal) {
        Err(error) if !is_vanished_tracee(&error) => return Err(error),
        _ => {}
    }

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    inferior.thread_mut(pid)?.state = NativeThreadState::Running;
    if inferior.run.release() {
        ctrl.bump_revision();
    }

    Ok(())
}

pub fn handle_terminal<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    mut status: ExitStatus,
) -> Result<()> {
    let thread_id = debug_thread_id(pid);
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if pid == inferior.main_thread
        && let ExitStatus::Code(code) = status
        && let Some(raw) = inferior.raw_exit_code
        && i64::from(raw & 0xff) == code
    {
        status = ExitStatus::CodeWithRaw {
            code,
            raw: i64::from(raw),
        };
    }
    let exited = inferior
        .threads
        .remove(&pid)
        .ok_or(Error::UnknownThread(thread_id))?;
    if pid == inferior.main_thread {
        for other in std::mem::take(&mut inferior.threads).into_keys() {
            inferior.tracked.insert(other, Tracked::Retired);
        }
    }

    let process_id = process_id(inferior.tgid);
    let execution = inferior.run.execution().map(|active| active.id);
    let leader_exited = pid == inferior.main_thread;

    if inferior.threads.is_empty()
        && !leader_exited
        && ctrl.session.attaching()
        && seize_threads_left(ctrl)?
    {
        return thread_exited(ctrl, pid, status, exited.holds_siblings());
    }

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    if inferior.threads.is_empty() {
        super::super::watchpoints::discard_watchpoints(ctrl);
        super::super::runtime_agents::note_unread_bootstrap_on_exit(ctrl);
        super::super::breakpoints::freeze_pending_on_exit(ctrl);
        let orphans = settle_stopped_fork_children(ctrl).ok_or(Error::NotRunning)?;
        let ended = Ended::Exited(process_id, status.clone());
        let Traced {
            mut inferior,
            startup,
            kill,
        } = ctrl
            .session
            .take_traced(|_| ended.clone())
            .ok_or(Error::NotRunning)?;
        super::super::assignments::abandon_assignment(&mut inferior);
        super::super::eval_call::abandon_eval_call(&mut inferior);
        let mut cleanup_error = inferior.retire_agents_after_exit().err();
        let edits = inferior.take_pending_edits();

        let (joined, orphans) = if orphans.children.is_empty() && orphans.killed.is_empty() {
            let joined = (orphans.waiter).map_or(Ok(()), |waiter| ctrl.join_waiter(waiter));
            (joined, None)
        } else {
            (Ok(()), Some(orphans))
        };

        super::super::modules::reset_runtime_modules(ctrl);
        ctrl.bump_revision();
        let _ = ctrl.events.send(DebuggerEvent::InferiorExited {
            revision: ctrl.revision,
            process_id,
            execution_id: execution,
            status: status.clone(),
        });

        if let Some(startup) = startup {
            startup.fail(backend_error(TargetError::ExitedBeforeStop(status)));
        }

        if ctrl
            .shutdown
            .as_ref()
            .is_some_and(|shutdown| shutdown.reply.is_some())
        {
            finish_shutdown(ctrl, cleanup_result(cleanup_error.take()));
        }

        if let Some(reply) = kill {
            let _ = reply.send(cleanup_result(cleanup_error.take()));
        }

        ctrl.session = match orphans {
            Some(orphans) => Session::Draining {
                orphans,
                deferred: None,
                ended,
                cleanup_error,
            },
            None => Session::Idle {
                ended: Some(ended),
                cleanup_error,
            },
        };
        super::super::internal_stops::settle_pending_edits(ctrl, edits);
        return joined;
    }

    thread_exited(ctrl, pid, status, exited.holds_siblings())
}
fn seize_threads_left<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<bool> {
    match seize_untraced_threads(ctrl) {
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        seized => seized,
    }
}
pub fn thread_exited<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    status: ExitStatus,
    held_siblings: bool,
) -> Result<()> {
    let thread_id = debug_thread_id(pid);
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let process_id = process_id(inferior.tgid);
    let owned_execution = inferior.run.execution().is_some_and(|active| {
        matches!(active.scope, ResumeScope::Thread(thread) if thread == thread_id)
            || matches!(
                active.kind,
                ActiveKind::Step { owner, .. } | ActiveKind::RuntimeStep { owner, .. }
                    if owner.thread == pid
            )
    });

    let held_siblings = held_siblings && inferior.run.execution().is_some();
    inferior.forget_thread(pid, &status);
    let barrier_active = inferior.run.barrier().is_some();
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::ThreadExited {
        revision: ctrl.revision,
        process_id,
        thread_id,
        status: status.clone(),
    });

    if ctrl.shutdown.is_some() {
        if barrier_active && super::super::inspector::teardown::inspector_cleanup_running(ctrl) {
            return super::super::run_control::finish_barrier_if_ready(ctrl);
        }
        return Ok(());
    }

    if ctrl
        .session
        .traced()
        .is_some_and(|traced| traced.kill.is_some())
    {
        return Ok(());
    }

    if barrier_active {
        if owned_execution
            && let Some(barrier) = ctrl
                .session
                .inferior_mut()
                .and_then(|inferior| inferior.run.barrier_mut())
        {
            barrier.end_execution(StopReason::ThreadExited { thread_id, status });
        }

        return super::super::run_control::finish_barrier_if_ready(ctrl);
    }

    if owned_execution {
        let reason = StopReason::ThreadExited { thread_id, status };
        let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;

        if let Some(stopped) = inferior.threads.iter().find_map(|(&pid, thread)| {
            matches!(thread.state, NativeThreadState::Stopped).then_some(pid)
        }) {
            return super::super::run_control::begin_visible_stop(ctrl, stopped, reason);
        }

        let running = inferior
            .threads
            .iter()
            .find(|&(&pid, thread)| !inferior.exited_leader(pid, thread))
            .map(|(&pid, _)| pid)
            .ok_or(Error::NotRunning)?;

        return super::super::run_control::raise_barrier(ctrl, running, reason);
    }

    if held_siblings {
        return super::super::run_control::advance_execution(ctrl);
    }

    Ok(())
}

pub fn begin_shutdown<P: LiveTraceOps>(ctrl: &mut Controller<P>, reply: Option<Reply<()>>) {
    debug_assert!(
        ctrl.shutdown.is_none(),
        "shutdown began twice, which drops the first shutdown's reply"
    );
    ctrl.shutdown = Some(Shutdown { reply });

    match &mut ctrl.session {
        Session::Idle { cleanup_error, .. } => {
            let outcome = cleanup_result(cleanup_error.take());
            finish_shutdown(ctrl, outcome);
            return;
        }

        Session::Draining { deferred, .. } => {
            if let Some(start) = deferred.take() {
                start.fail(Error::RequestCancelled);
            }
            return;
        }
        Session::Traced(traced) => {
            if let Some(startup) = traced.startup.take() {
                startup.fail(Error::RequestCancelled);
            }
        }
    }

    let Some(inferior) = ctrl.session.inferior() else {
        return;
    };

    if inferior.origin != InferiorOrigin::Attached && ctrl.ending == super::super::Ending::Kill {
        if let Err(error) = kill_inferior(ctrl) {
            finish_shutdown(ctrl, Err(error));
        }

        return;
    }

    let running = inferior
        .threads
        .iter()
        .filter_map(|(&pid, thread)| {
            (!matches!(thread.state, NativeThreadState::Stopped)).then_some(pid)
        })
        .collect::<Vec<_>>();

    for tid in running {
        if let Err(error) = ctrl.ptrace.interrupt(tid) {
            finish_shutdown(ctrl, Err(error));
            return;
        }
    }

    if let Err(error) = detach_when_stopped(ctrl) {
        finish_shutdown(ctrl, Err(error));
    }
}
fn finish_shutdown<P: LiveTraceOps>(ctrl: &mut Controller<P>, result: Result<()>) {
    if let Some(reply) = ctrl
        .shutdown
        .as_mut()
        .and_then(|shutdown| shutdown.reply.take())
    {
        let _ = reply.send(result);
    }
}
pub fn absorb_untracked_wait<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    status: &WaitEvent,
) -> bool {
    let pid = status.pid();
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return false;
    };

    if inferior.threads.contains_key(&pid) {
        return false;
    }

    match status {
        WaitEvent::ThreadDiscovered(child) => super::register_new_thread(inferior, *child),
        WaitEvent::Exited(..) | WaitEvent::Signaled(..) => match inferior.tracked.remove(&pid) {
            Some(Tracked::Retired | Tracked::Killed | Tracked::ForkChild { .. }) => {}
            None
            | Some(
                Tracked::Vanished | Tracked::Unseized | Tracked::EarlyStop(_) | Tracked::HandedOver,
            ) => {
                inferior.tracked.insert(pid, Tracked::Vanished);
            }
        },
        WaitEvent::PtraceEvent(_, _, crate::target::events::EVENT_EXIT) => {
            let record = inferior.tracked.entry(pid).or_insert(Tracked::Vanished);
            if matches!(record, Tracked::EarlyStop(_)) {
                *record = Tracked::Vanished;
            }
            return release_exiting_thread(ctrl, pid).is_ok();
        }
        WaitEvent::Stopped(..)
        | WaitEvent::PtraceEvent(_, _, crate::target::events::EVENT_STOP) => {
            match inferior.tracked.remove(&pid) {
                Some(Tracked::ForkChild { sites, vfork }) => {
                    settle_fork_child(ctrl, pid, &sites, vfork);
                }
                None
                | Some(
                    Tracked::Retired
                    | Tracked::Vanished
                    | Tracked::Unseized
                    | Tracked::EarlyStop(_)
                    | Tracked::Killed
                    | Tracked::HandedOver,
                ) => {
                    inferior.tracked.insert(pid, Tracked::EarlyStop(*status));
                }
            }
        }
        _ => return false,
    }

    true
}
fn settle_stopped_fork_children<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Option<Orphans> {
    let inferior = ctrl.session.inferior_mut()?;

    let sites = inferior.inherited_sites();
    let mut stopped = Vec::new();
    let mut pending = BTreeMap::new();
    inferior.tracked.retain(|&pid, record| match record {
        Tracked::EarlyStop(_) => {
            stopped.push(pid);
            false
        }
        Tracked::ForkChild { sites, .. } => {
            pending.insert(pid, std::mem::take(sites));
            false
        }
        Tracked::Retired
        | Tracked::Vanished
        | Tracked::Unseized
        | Tracked::Killed
        | Tracked::HandedOver => true,
    });

    for pid in stopped {
        settle_fork_child(ctrl, pid, &sites, false);
    }

    let inferior = ctrl.session.inferior_mut()?;
    let killed = (inferior.tracked.iter())
        .filter(|(_, record)| **record == Tracked::Killed)
        .map(|(&pid, _)| pid)
        .collect();
    Some(Orphans {
        parent: inferior.tgid,
        children: pending,
        killed,
        waiter: inferior.waiter.take(),
    })
}
pub fn handle_shutdown_wait<P: LiveTraceOps>(ctrl: &mut Controller<P>, status: WaitEvent) -> bool {
    let attached = ctrl.session.inferior().is_some_and(|inferior| {
        inferior.origin == InferiorOrigin::Attached || ctrl.ending == super::super::Ending::Release
    });
    if absorb_untracked_wait(ctrl, &status) {
        if attached && let Err(error) = detach_when_stopped(ctrl) {
            finish_shutdown(ctrl, Err(error));
            return false;
        }

        return !ctrl.session.is_idle();
    }

    if attached {
        return handle_detach_wait(ctrl, status);
    }

    let result = match status {
        WaitEvent::Exited(pid, code) => {
            handle_terminal(ctrl, pid, ExitStatus::Code(i64::from(code)))
        }
        WaitEvent::Signaled(pid, signal, _) => {
            let os = ctrl.ptrace.target().os;
            handle_terminal(
                ctrl,
                pid,
                ExitStatus::Terminated(exception_info(os, signal)),
            )
        }
        WaitEvent::PtraceEvent(pid, _, event) if event == crate::target::events::EVENT_EXIT => {
            adopt_unannounced_fork_children(ctrl, pid);
            ctrl.ptrace.continue_during_shutdown(pid)
        }

        WaitEvent::Stopped(pid, _)
        | WaitEvent::PtraceEvent(pid, _, _)
        | WaitEvent::PtraceSyscall(pid) => {
            adopt_unannounced_fork_children(ctrl, pid);
            kill_inferior(ctrl).and_then(|()| ctrl.ptrace.continue_during_shutdown(pid))
        }
        other @ (WaitEvent::Continued(_) | WaitEvent::ThreadDiscovered(_)) => Err(backend_error(
            TargetError::UnexpectedWait(format!("{other:?}")),
        )),
    };

    if let Err(error) = result {
        finish_shutdown(ctrl, Err(error));
        return false;
    }

    !ctrl.session.is_idle()
}
pub fn handle_detach_wait<P: LiveTraceOps>(ctrl: &mut Controller<P>, status: WaitEvent) -> bool {
    let result = match status {
        WaitEvent::Exited(pid, code) => {
            handle_terminal(ctrl, pid, ExitStatus::Code(i64::from(code)))
        }
        WaitEvent::Signaled(pid, signal, _) => {
            let os = ctrl.ptrace.target().os;
            handle_terminal(
                ctrl,
                pid,
                ExitStatus::Terminated(exception_info(os, signal)),
            )
        }
        WaitEvent::PtraceEvent(pid, _, event) if event == crate::target::events::EVENT_EXIT => {
            adopt_unannounced_fork_children(ctrl, pid);

            if let Some(thread) = ctrl
                .session
                .inferior_mut()
                .and_then(|inferior| inferior.threads.get_mut(&pid))
            {
                thread.state = NativeThreadState::Exiting;
            }

            release_exiting_thread(ctrl, pid)
        }
        WaitEvent::PtraceEvent(pid, _, event) if event == crate::target::events::EVENT_CLONE => {
            handle_clone_during_detach(ctrl, pid)
        }
        WaitEvent::PtraceEvent(pid, _, event) if event == crate::target::events::EVENT_FORK => {
            handle_fork_during_detach(ctrl, pid)
        }
        WaitEvent::PtraceEvent(pid, _, event) if event == crate::target::events::EVENT_VFORK => {
            handle_vfork_during_detach(ctrl, pid)
        }
        WaitEvent::Stopped(pid, signal) => {
            let stop = super::super::classify::classify_stop(ctrl, pid, signal);
            let requested = matches!(stop, ClassifiedStop::DebuggerRequested);
            let pending = match stop {
                ClassifiedStop::SignalDelivery(pending) => Some(pending),
                _ => None,
            };

            let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning);
            inferior.and_then(|inferior| {
                let thread = inferior.thread_mut(pid)?;
                thread.state = NativeThreadState::Stopped;
                if requested {
                    thread.debugger_stop_pending = false;
                }
                if pending.is_some() {
                    thread.pending_signal = pending;
                }

                Ok(())
            })
        }

        WaitEvent::PtraceEvent(pid, _, _) | WaitEvent::PtraceSyscall(pid) => {
            let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning);
            inferior.and_then(|inferior| {
                inferior.thread_mut(pid)?.state = NativeThreadState::Stopped;
                Ok(())
            })
        }
        other @ (WaitEvent::Continued(_) | WaitEvent::ThreadDiscovered(_)) => Err(backend_error(
            TargetError::UnexpectedWait(format!("{other:?}")),
        )),
    };

    if let Err(error) = result.and_then(|()| detach_when_stopped(ctrl)) {
        finish_shutdown(ctrl, Err(error));
        return false;
    }

    !ctrl.session.is_idle()
}
pub fn detach_when_stopped<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };

    if inferior.threads.is_empty() {
        let due = (inferior.tracked.values())
            .any(|record| matches!(record, Tracked::Retired | Tracked::ForkChild { .. }));
        if !due {
            forget_vanished_inferior(ctrl);
        }

        return Ok(());
    }

    let ready = !(inferior.tracked.values())
        .any(|record| matches!(record, Tracked::ForkChild { .. }))
        && inferior
            .threads
            .iter()
            .all(|(&pid, thread)| inferior.settled(pid, thread));
    if ready {
        let drained =
            drain_requested_stops(ctrl).and_then(|stops| Ok(drain_queued_traps(ctrl)? || stops));
        match drained {
            Ok(false) => match super::super::inspector::teardown::begin_inspector_cleanup(ctrl) {
                Ok(true) => {}
                Ok(false) => detach_inferior(ctrl),
                Err(error) => detach_inferior_reporting(ctrl, Some(error)),
            },
            Ok(true) => {}
            Err(error) if super::super::internal_stops::sites_live(ctrl) => {
                detach_inferior_reporting(ctrl, Some(error));
            }
            Err(error) => return Err(error),
        }
    }

    Ok(())
}
fn leave_for_watching<P: LiveTraceOps>(ctrl: &mut Controller<P>, program: std::path::PathBuf) {
    let Some(Traced {
        mut inferior,
        startup,
        kill,
    }) = ctrl.session.take_traced(Ended::Detached)
    else {
        return;
    };

    if let Some(startup) = startup {
        startup.fail(Error::RequestCancelled);
    }
    if let Some(reply) = kill {
        let _ = reply.send(Ok(()));
    }

    if let Some(waiter) = inferior.waiter.take() {
        match ctrl.join_waiter(waiter) {
            Ok(()) => {}
            #[cfg_attr(
                not(debug_assertions),
                expect(unused_variables, reason = "only recorded")
            )]
            Err(error) => record!("the waiter did not stop: {error}"),
        }
    }

    let parent = ctrl.group.as_ref().and_then(|group| group.parent);
    if let Some(following) = super::super::follow::following(ctrl) {
        following.demote(inferior.tgid, parent, inferior.origin.owned(), program);
    }

    super::super::modules::reset_runtime_modules(ctrl);
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::InferiorDetached {
        revision: ctrl.revision,
        process_id: process_id(inferior.tgid),
    });
    super::super::internal_stops::settle_pending_edits(ctrl, inferior.take_pending_edits());
}
fn forget_vanished_inferior<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let Some(orphans) = settle_stopped_fork_children(ctrl) else {
        return;
    };
    let Some(Traced {
        mut inferior,
        startup,
        kill,
    }) = ctrl.session.take_traced(Ended::Detached)
    else {
        return;
    };
    debug_assert!(startup.is_none(), "a shutdown cancels the startup");

    let outcome = if orphans.children.is_empty() && orphans.killed.is_empty() {
        (orphans.waiter).map_or(Ok(()), |waiter| ctrl.join_waiter(waiter))
    } else {
        ctrl.session = Session::Draining {
            orphans,
            deferred: None,
            ended: Ended::Detached(process_id(inferior.tgid)),
            cleanup_error: None,
        };
        Ok(())
    };

    super::super::modules::reset_runtime_modules(ctrl);
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::InferiorDetached {
        revision: ctrl.revision,
        process_id: process_id(inferior.tgid),
    });
    super::super::internal_stops::settle_pending_edits(ctrl, inferior.take_pending_edits());
    answer_overtaken_kill(kill);
    finish_shutdown(ctrl, outcome);
}
fn handle_fork_during_detach<P: LiveTraceOps>(ctrl: &mut Controller<P>, parent: Pid) -> Result<()> {
    let event = event_message_of(ctrl, parent)?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    let Some(child) = event else {
        inferior.thread_mut(parent)?.state = NativeThreadState::Running;
        return Ok(());
    };

    inferior.thread_mut(parent)?.state = NativeThreadState::Stopped;
    let sites = inferior.inherited_sites();
    track_fork_child(ctrl, child, sites, false);
    Ok(())
}
pub fn handle_vfork_event<P: LiveTraceOps>(ctrl: &mut Controller<P>, parent: Pid) -> Result<()> {
    let Some(child) = event_message_of(ctrl, parent)? else {
        return super::super::run_control::handle_classified_stop(
            ctrl,
            parent,
            ClassifiedStop::Superseded,
        );
    };

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    inferior.vfork_windows.insert(
        parent,
        VforkWindow {
            child,
            resumed: false,
        },
    );

    super::super::internal_stops::begin_internal_stop(ctrl)?;
    super::super::run_control::restart_after_internal(ctrl, parent)
}
pub fn handle_vfork_done<P: LiveTraceOps>(ctrl: &mut Controller<P>, parent: Pid) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    if inferior.vfork_windows.remove(&parent).is_some() {
        close_vfork_windows_if_empty(ctrl)?;
    }

    if !super::super::run_control::barrier_active(ctrl) {
        super::super::internal_stops::begin_internal_stop(ctrl)?;
    }

    super::super::run_control::restart_after_internal(ctrl, parent)
}
pub fn end_vfork_window_of<P: LiveTraceOps>(ctrl: &mut Controller<P>, thread: Pid) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };

    if inferior.vfork_windows.remove(&thread).is_some() {
        close_vfork_windows_if_empty(ctrl)?;
    }

    Ok(())
}
fn close_vfork_windows_if_empty<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if inferior.vfork_windows.is_empty() {
        reinstall_all_traps(&ctrl.ptrace, inferior)?;
    }

    Ok(())
}
/// Lifts all parent `0xCC` traps before resuming a vforking parent because the `vfork` child
/// shares the parent's `mm_struct` until `exec` or `_exit`.
pub fn settle_vfork_windows<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<bool> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(false);
    };

    if inferior.vfork_windows.is_empty() {
        return Ok(false);
    }

    if inferior.vfork_windows.values().all(|window| window.resumed) {
        return Ok(true);
    }

    super::super::breakpoints::restore_active_breakpoints(ctrl)?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    lift_all_traps(&ctrl.ptrace, inferior)?;

    let unresumed: Vec<(Pid, VforkWindow)> = inferior
        .vfork_windows
        .iter()
        .filter(|(_, window)| !window.resumed)
        .map(|(&parent, &window)| (parent, window))
        .collect();
    for (parent, window) in unresumed {
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        debug_assert!(
            inferior
                .traps
                .breakpoints
                .values()
                .all(|site| site.trap == Trap::Lifted(Lift::Vfork)),
            "resuming vforking thread {parent} while its child {} shares memory \
             that still holds traps",
            window.child
        );
        inferior.vfork_windows.insert(
            parent,
            VforkWindow {
                resumed: true,
                ..window
            },
        );

        track_fork_child(ctrl, window.child, Vec::new(), true);
        super::super::run_control::continue_thread(ctrl, parent)?;
    }

    Ok(true)
}
fn handle_vfork_during_detach<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    parent: Pid,
) -> Result<()> {
    let event = event_message_of(ctrl, parent)?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let Some(child) = event else {
        inferior.thread_mut(parent)?.state = NativeThreadState::Running;
        return Ok(());
    };

    inferior.thread_mut(parent)?.state = NativeThreadState::Stopped;
    lift_all_traps(&ctrl.ptrace, inferior)?;
    track_fork_child(ctrl, child, Vec::new(), true);
    Ok(())
}
fn handle_clone_during_detach<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    parent: Pid,
) -> Result<()> {
    let event = event_message_of(ctrl, parent)?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    let Some(child) = event else {
        inferior.thread_mut(parent)?.state = NativeThreadState::Running;
        return Ok(());
    };

    inferior.thread_mut(parent)?.state = NativeThreadState::Stopped;

    let stopped = matches!(inferior.tracked.remove(&child), Some(Tracked::EarlyStop(_)));
    let thread = inferior
        .threads
        .entry(child)
        .or_insert_with(|| TraceThread::starting(ExpectedStop::None));
    if stopped {
        thread.state = NativeThreadState::Stopped;
    }

    Ok(())
}
pub fn detach_inferior<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    detach_inferior_reporting(ctrl, None);
}
pub fn detach_inferior_reporting<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    mut first_error: Option<Error>,
) {
    debug_assert!(
        ctrl.session.inferior().is_some_and(|inferior| {
            inferior
                .threads
                .iter()
                .all(|(&pid, thread)| inferior.settled(pid, thread))
        }),
        "detaching an inferior with a thread that is not stopped"
    );

    if let Err(reason) = super::super::runtime_agents::prepare_agents_for_detach(ctrl) {
        first_error.get_or_insert(Error::RuntimeAgent(reason));
    }
    if let Err(error) = super::super::watchpoints::disarm_for_detach(ctrl)
        && !is_vanished_tracee(&error)
    {
        first_error.get_or_insert(error);
    }
    let Some(Traced {
        mut inferior,
        startup,
        kill,
    }) = ctrl.session.take_traced(Ended::Detached)
    else {
        finish_shutdown(ctrl, first_error.map_or(Err(Error::NotRunning), Err));
        return;
    };
    debug_assert!(startup.is_none(), "a shutdown cancels the startup");

    let mut record = |result: Result<()>| {
        if let Err(error) = result
            && !is_vanished_tracee(&error)
        {
            first_error.get_or_insert(error);
        }
    };

    let installed = inferior
        .traps
        .breakpoints
        .iter()
        .filter_map(|(&address, site)| (site.trap == Trap::Installed).then_some(address))
        .collect::<Vec<_>>();
    let pid = inferior.memory_thread();
    for address in installed {
        record(
            ctrl.ptrace
                .remove_breakpoint(pid, &mut inferior.traps.breakpoints, address)
                .map(drop),
        );
    }

    if let Some(waiter) = inferior.waiter.take() {
        record(ctrl.join_waiter(waiter));
    }

    for (&pid, thread) in &inferior.threads {
        let signal = thread
            .pending_signal
            .or(thread.held_signal)
            .map(|pending| pending.signal)
            .filter(|signal| ctrl.traps.signals.get(*signal).pass);
        record(ctrl.ptrace.detach(pid, signal).map(drop));
    }

    if !inferior.traps.watch.watchpoints.is_empty() {
        super::super::watchpoints::publish_watchpoints_changed(ctrl);
    }

    super::super::modules::reset_runtime_modules(ctrl);
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::InferiorDetached {
        revision: ctrl.revision,
        process_id: process_id(inferior.tgid),
    });
    super::super::internal_stops::settle_pending_edits(ctrl, inferior.take_pending_edits());
    answer_overtaken_kill(kill);
    finish_shutdown(ctrl, first_error.map_or(Ok(()), Err));
}
pub fn kill<P: LiveTraceOps>(ctrl: &mut Controller<P>, reply: Reply<()>) {
    match ctrl.session.traced() {
        None => {
            let _ = reply.send(Err(Error::NotRunning));
            return;
        }
        Some(Traced { kill: Some(_), .. }) => {
            let _ = reply.send(Err(Error::RequestCancelled));
            return;
        }
        Some(_) => {}
    }

    match kill_inferior(ctrl) {
        Ok(()) => {
            if let Some(traced) = ctrl.session.traced_mut() {
                traced.kill = Some(reply);
            }
        }
        Err(error) => {
            let _ = reply.send(Err(error));
        }
    }
}
pub fn terminate<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let signal = Signal::SIGTERM;
    inferior.terminating = Some(Terminating {
        signal,
        delivered: false,
    });
    let (tgid, stop) = (inferior.tgid, inferior.run.stop().map(|stop| stop.id));
    ctrl.ptrace.kill(tgid, signal)?;
    let Some(stop) = stop else {
        return Ok(());
    };

    let process = process_id(tgid);
    let scope = ResumeScope::Process(process);
    let execution = super::super::run_control::begin_execution(
        ctrl,
        process,
        stop,
        scope,
        ActiveKind::Continue,
        ExceptionDisposition::Pass,
    )?;
    let _ = ctrl.events.send(DebuggerEvent::InferiorContinued {
        revision: ctrl.revision,
        process_id: process,
        execution_id: execution,
        resumed: scope,
    });

    Ok(())
}
pub fn kill_inferior<P: LiveTraceOps>(ctrl: &Controller<P>) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };

    ctrl.ptrace.kill(inferior.tgid, Signal::SIGKILL)
}
pub fn fail_inferior<P: LiveTraceOps>(ctrl: &mut Controller<P>, error: Error) {
    record!("inferior failed: {error}");
    if let Some(reply) = ctrl.session.take_launch() {
        let _ = reply.send(Err(error));
    } else if let Some(reply) = ctrl.session.take_attach() {
        let _ = reply.send(Err(error));
        begin_shutdown(ctrl, None);
        return;
    }

    if ctrl
        .session
        .inferior()
        .is_some_and(|inferior| inferior.origin == InferiorOrigin::Attached)
    {
        if ctrl.shutdown.is_none() {
            begin_shutdown(ctrl, None);
        }
    } else {
        let _ = kill_inferior(ctrl);
    }
}

impl Start {
    pub(super) fn fail(self, error: Error) {
        match self {
            Self::Launch(_, reply)
            | Self::LaunchByExec { reply, .. }
            | Self::AdoptExec { reply, .. } => {
                let _ = reply.send(Err(error));
            }
            Self::Attach { reply, .. } | Self::Adopt { reply, .. } => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

fn cleanup_result(cleanup_error: Option<Arc<str>>) -> Result<()> {
    cleanup_error.map_or(Ok(()), |reason| Err(Error::RuntimeAgent(reason)))
}

fn answer_overtaken_kill(kill: Option<Reply<()>>) {
    if let Some(reply) = kill {
        let _ = reply.send(Ok(()));
    }
}

pub fn requested_pid(requested: ProcessId) -> Result<Pid> {
    i32::try_from(requested.get())
        .ok()
        .filter(|raw| *raw > 0)
        .map(|raw| Pid::new(u64::from(raw.unsigned_abs())))
        .ok_or(Error::InvalidProcessId(requested.get()))
}
