//! Inferior launch, `PTRACE_SEIZE` attach, `fork`/`vfork`/`exec` tracking, detach, and shutdown.
//!
//! Multi-thread attach loops over `/proc/<pid>/task` until no unseized threads remain and
//! verifies `process_start_time` to reject PID reuse during attach.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::signals::Signal;
use crate::ThreadId as Pid;
use crate::target::errno::TargetErrno as Errno;
use crate::target::events::WaitEvent;

use crate::protocol::{
    DebuggerEvent, ExecutionId, ExitStatus, LaunchOptions, ProcessId, Reply, ResumeScope, StopId,
    StopReason,
};

use crate::{Error, Result, VirtualAddress};

use super::RunPhase;
use super::breakpoints::install_logical_breakpoint;
use super::memory::holding_word;
use super::session::{Session, Startup, Traced};
use super::{
    ActiveExecution, ActiveKind, BREAKPOINT_OPCODE, ClassifiedStop, Controller, ExpectedStop,
    Inferior, InferiorOrigin, LinuxError, MemoryAccessError, NativeThreadState, Start, StopBarrier,
    TraceThread, Tracked, Waiter, backend_error, debug_thread_id, is_superseded, process_id,
};
use crate::target::traits::{LiveTraceOps, is_vanished_tracee};

mod shutdown;
pub(crate) use shutdown::{
    absorb_untracked_wait, begin_shutdown, detach_inferior, detach_inferior_reporting,
    drain_queued_traps, drain_requested_stops, fail_inferior, handle_orphan_wait,
    handle_shutdown_wait, handle_terminal, kill, kill_inferior, requested_pid,
    settle_vfork_windows, terminate, thread_exited,
};
#[cfg(test)]
pub(crate) use shutdown::{detach_when_stopped, handle_detach_wait};
use shutdown::{end_vfork_window_of, handle_exec_event, handle_vfork_done, handle_vfork_event};

const MAX_ATTACH_RESCANS: u32 = 128;

pub(crate) fn start<P: LiveTraceOps>(ctrl: &mut Controller<P>, start: Start) {
    match &mut ctrl.session {
        Session::Idle { .. } => {}
        Session::Draining {
            deferred: deferred @ None,
            ..
        } if ctrl.shutdown.is_none() => {
            *deferred = Some(start);
            return;
        }
        Session::Traced(_) | Session::Draining { .. } => {
            start.fail(Error::AlreadyRunning);
            return;
        }
    }

    match start {
        Start::Launch(options, reply) => launch(ctrl, options, reply),
        Start::Attach {
            requested,
            observe,
            reply,
        } => attach(ctrl, requested, observe, reply),
        Start::LaunchByExec {
            requested,
            stop_at_entry,
            release,
            reply,
        } => launch_by_exec(ctrl, requested, stop_at_entry, release, reply),
        Start::Adopt {
            pid,
            launched,
            reply,
        } => adopt(ctrl, pid, launched, reply),
        Start::AdoptExec {
            pid,
            launched,
            reply,
        } => adopt_exec(ctrl, pid, launched, reply),
    }
}
pub(super) fn trace<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    inferior: Inferior,
    startup: Startup,
) {
    debug_assert!(
        ctrl.session.is_idle(),
        "a process is traced while the session is not idle"
    );
    ctrl.session = Session::Traced(Traced::starting(inferior, startup));
}
pub(super) fn adopt_exec<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: ProcessId,
    launched: bool,
    reply: Reply<ExecutionId>,
) {
    match ctrl.ptrace.spawn_waiter(pid, ctrl.message_sender.clone()) {
        Ok(waiter) => {
            let origin = if launched {
                InferiorOrigin::Launched
            } else {
                InferiorOrigin::Attached
            };
            begin_launch(
                ctrl,
                origin,
                ExpectedStop::AdoptedExec,
                pid,
                true,
                waiter,
                reply,
            );
            join_python_bootstrap(ctrl, pid);
        }
        Err(error) => {
            let _ = reply.send(Err(error));
        }
    }
}
fn join_python_bootstrap<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: ProcessId) {
    let python = ctrl
        .ptrace
        .python_join(&ctrl.modules.main.executable, pid)
        .transpose();
    if let Some(inferior) = ctrl.session.inferior_mut() {
        inferior.runtimes.python_launch = python;
    }
}
fn adopt<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: ProcessId,
    launched: bool,
    reply: Reply<StopId>,
) {
    let waiter = match ctrl.ptrace.spawn_waiter(pid, ctrl.message_sender.clone()) {
        Ok(waiter) => waiter,
        Err(error) => {
            let _ = reply.send(Err(error));
            return;
        }
    };

    let main_thread = ctrl.ptrace.main_thread(pid);
    let mut thread = TraceThread::starting(ExpectedStop::None);
    thread.state = NativeThreadState::Stopped;
    super::breakpoints::reset_breakpoint_hit_counts(ctrl);
    let inferior = Inferior::new(
        if launched {
            InferiorOrigin::Launched
        } else {
            InferiorOrigin::Attached
        },
        pid,
        main_thread,
        ctrl.modules.main.loaded(crate::LoadBias::default()),
        BTreeMap::from([(main_thread, thread)]),
        Some(waiter),
        RunPhase::gathering(None, StopBarrier::visible(main_thread, StopReason::Attach)),
    );
    trace(ctrl, inferior, Startup::Attach { reply, rescans: 0 });
    join_python_bootstrap(ctrl, pid);

    if let Err(error) = super::run_control::finish_barrier_if_ready(ctrl) {
        fail_inferior(ctrl, error);
    }
}
pub(super) fn launch<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    mut options: LaunchOptions,
    reply: Reply<ExecutionId>,
) {
    restore_launched_program(ctrl);
    if let Err(error) = crate::debug_info::check_architecture_for(
        ctrl.modules.main.image.target(),
        ctrl.ptrace.target().architecture,
    ) {
        let _ = reply.send(Err(error));
        return;
    }
    let stop_at_entry = options.stop_at_entry;
    let follows = ctrl
        .group
        .as_ref()
        .is_some_and(|group| group.following.follows());
    let python = ctrl
        .ptrace
        .python_launch(
            &ctrl.modules.main.executable,
            &mut options.environment,
            follows,
        )
        .transpose();
    let node = ctrl
        .ptrace
        .node_launch(
            &ctrl.modules.main.executable,
            &mut options.environment,
            follows,
            crate::backend::current_thread_id(),
        )
        .transpose();
    let started = ctrl
        .ptrace
        .spawn(&ctrl.modules.launch_path, options)
        .and_then(|pid| {
            ctrl.ptrace
                .spawn_waiter(pid, ctrl.message_sender.clone())
                .map(|waiter| (pid, waiter))
                .inspect_err(|_| {
                    let _ = ctrl.ptrace.kill(pid, Signal::SIGKILL);
                    let _ = ctrl.ptrace.reap(pid);
                })
        });

    match started {
        Ok((pid, waiter)) => {
            let expected = ExpectedStop::InitialExec;
            begin_launch(
                ctrl,
                InferiorOrigin::Launched,
                expected,
                pid,
                stop_at_entry,
                waiter,
                reply,
            );
            let python = python
                .map(|launch| launch.and_then(|launch| launch.launched(pid).map(|()| launch)));

            if let Some(inferior) = ctrl.session.inferior_mut() {
                inferior.runtimes.python_launch = python;
                inferior.runtimes.node_launch = node;
            }
        }
        Err(error) => {
            let _ = reply.send(Err(error));
        }
    }
}
fn launch_by_exec<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    requested: ProcessId,
    stop_at_entry: bool,
    release: Box<dyn FnOnce() + Send>,
    reply: Reply<ExecutionId>,
) {
    restore_launched_program(ctrl);
    match seize_exec_target(ctrl, requested) {
        Ok((pid, waiter)) => {
            let origin = InferiorOrigin::LaunchedByExec;
            let expected = ExpectedStop::AdoptedExec;
            begin_launch(ctrl, origin, expected, pid, stop_at_entry, waiter, reply);
            release();
        }
        Err(error) => {
            let _ = reply.send(Err(error));
        }
    }
}
fn seize_exec_target<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    requested: ProcessId,
) -> Result<(ProcessId, Waiter)> {
    let main = ctrl.ptrace.main_thread(requested);
    if ctrl.ptrace.thread_group_id(main)? != requested {
        return Err(Error::InvalidProcessId(requested.get()));
    }

    if !ctrl.ptrace.seize(main, true)? {
        return Err(Error::NotRunning);
    }

    if ctrl.ptrace.process_threads(requested)? != [main] {
        rollback_seized(ctrl, &BTreeSet::from([main]));
        return Err(Error::ProcessHasThreads(requested.get()));
    }

    ctrl.ptrace
        .spawn_waiter(requested, ctrl.message_sender.clone())
        .inspect_err(|_| rollback_seized(ctrl, &BTreeSet::from([main])))
        .map(|waiter| (requested, waiter))
}
fn begin_launch<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    origin: InferiorOrigin,
    expected: ExpectedStop,
    pid: ProcessId,
    stop_at_entry: bool,
    waiter: Waiter,
    reply: Reply<ExecutionId>,
) {
    let process_id = pid;
    let main_thread = ctrl.ptrace.main_thread(pid);
    let execution_id = ExecutionId::new(1);
    super::breakpoints::reset_breakpoint_hit_counts(ctrl);
    let launch = ActiveExecution {
        id: execution_id,
        kind: ActiveKind::Launch,
        scope: ResumeScope::Process(process_id),
        resume_threads: BTreeSet::from([main_thread]),
    };
    let run = if stop_at_entry {
        RunPhase::gathering(
            Some(launch),
            StopBarrier::visible(main_thread, StopReason::Entry),
        )
    } else {
        RunPhase::running(launch)
    };
    let inferior = Inferior {
        next_execution: 1,
        ..Inferior::new(
            origin,
            pid,
            main_thread,
            ctrl.modules.main.loaded(crate::LoadBias::default()),
            BTreeMap::from([(main_thread, TraceThread::starting(expected))]),
            Some(waiter),
            run,
        )
    };
    trace(ctrl, inferior, Startup::Launch(reply));
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::InferiorLaunched {
        revision: ctrl.revision,
        process_id,
        execution_id,
    });
}
pub(super) fn attach<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    requested: ProcessId,
    observe: bool,
    reply: Reply<StopId>,
) {
    restore_launched_program(ctrl);
    if let Err(error) = crate::debug_info::check_architecture_for(
        ctrl.modules.main.image.target(),
        ctrl.ptrace.target().architecture,
    ) {
        let _ = reply.send(Err(error));
        return;
    }
    let (tgid, seized, unseized, waiter) = match seize_process(ctrl, requested) {
        Ok(seized) => seized,
        Err(error) => {
            let _ = reply.send(Err(error));
            return;
        }
    };

    let threads: BTreeMap<Pid, TraceThread> = seized
        .iter()
        .map(|&pid| (pid, TraceThread::starting(ExpectedStop::InitialAttach)))
        .collect();
    let preferred_main = ctrl.ptrace.main_thread(tgid);
    let main_thread = threads
        .contains_key(&preferred_main)
        .then_some(preferred_main)
        .or_else(|| threads.keys().next().copied())
        .unwrap_or(preferred_main);

    super::breakpoints::reset_breakpoint_hit_counts(ctrl);
    let mut inferior = Inferior::new(
        InferiorOrigin::Attached,
        tgid,
        main_thread,
        ctrl.modules.main.loaded(crate::LoadBias::default()),
        threads,
        Some(waiter),
        RunPhase::idle(),
    );
    inferior
        .tracked
        .extend(unseized.into_iter().map(|tid| (tid, Tracked::Unseized)));
    inferior.observer = observe;
    trace(ctrl, inferior, Startup::Attach { reply, rescans: 0 });

    for tid in seized {
        if let Err(error) = interrupt_or_retire(ctrl, tid) {
            fail_inferior(ctrl, error);
            return;
        }
    }

    let Some(inferior) = ctrl.session.inferior_mut() else {
        fail_inferior(ctrl, Error::NotRunning);
        return;
    };

    let Some(triggering_thread) = inferior
        .threads
        .contains_key(&inferior.main_thread)
        .then_some(inferior.main_thread)
        .or_else(|| inferior.threads.keys().next().copied())
    else {
        fail_inferior(ctrl, Error::NotRunning);
        return;
    };

    if let Err(error) = inferior
        .run
        .gather(StopBarrier::visible(triggering_thread, StopReason::Attach))
    {
        fail_inferior(ctrl, error);
    }
}
fn seize_process<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    requested: ProcessId,
) -> Result<(ProcessId, BTreeSet<Pid>, BTreeSet<Pid>, Waiter)> {
    let _span = crate::span!("attach seize");
    let tgid = ctrl.ptrace.thread_group_id(requested_pid(requested)?)?;
    let (seized, unseized) = seize_listed_threads(ctrl, tgid)?;
    if ctrl
        .modules
        .expected_process_start_time
        .is_some_and(|expected| ctrl.ptrace.process_start_time(tgid) != Some(expected))
    {
        rollback_seized(ctrl, &seized);
        return Err(Error::TargetChangedDuringAttach);
    }

    if seized.is_empty() {
        return Err(Error::NotRunning);
    }

    let waiter = ctrl
        .ptrace
        .spawn_waiter(tgid, ctrl.message_sender.clone())
        .inspect_err(|_| rollback_seized(ctrl, &seized))?;
    Ok((tgid, seized, unseized, waiter))
}
fn interrupt_or_retire<P: LiveTraceOps>(ctrl: &mut Controller<P>, tid: Pid) -> Result<()> {
    if !ctrl.ptrace.interrupt(tid)? {
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior.threads.remove(&tid);
        inferior.tracked.insert(tid, Tracked::Retired);
    }

    Ok(())
}
fn seize_listed_threads<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    tgid: ProcessId,
) -> Result<(BTreeSet<Pid>, BTreeSet<Pid>)> {
    let mut seized = BTreeSet::new();
    let mut unseized = BTreeSet::new();
    let result = (|| -> Result<()> {
        loop {
            let mut tried = false;
            for tid in ctrl.ptrace.process_threads(tgid)? {
                if seized.contains(&tid) || unseized.contains(&tid) {
                    continue;
                }

                tried = true;
                if ctrl.ptrace.seize(tid, false)? {
                    seized.insert(tid);
                } else {
                    unseized.insert(tid);
                }
            }

            if !seized.is_empty() || !tried {
                return Ok(());
            }
        }
    })();
    if let Err(error) = result {
        rollback_seized(ctrl, &seized);
        return Err(error);
    }

    Ok((seized, unseized))
}
fn rollback_seized<P: LiveTraceOps>(ctrl: &Controller<P>, seized: &BTreeSet<Pid>) {
    for &pid in seized {
        let _ = ctrl.ptrace.interrupt(pid);
    }

    for &pid in seized {
        loop {
            match ctrl.ptrace.wait_status(pid) {
                Ok(WaitEvent::Stopped(..) | WaitEvent::PtraceEvent(..)) => {
                    let _ = ctrl.ptrace.detach(pid, None);
                    break;
                }
                Ok(WaitEvent::Exited(..) | WaitEvent::Signaled(..)) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }
}
pub(super) fn handle_initial_stop<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
) -> Result<()> {
    let owned = ctrl
        .session
        .inferior()
        .is_none_or(|inferior| inferior.origin.owned());
    ctrl.ptrace.set_options(pid, owned)?;
    super::run_control::refresh_thread_names(ctrl);
    let tgid = ctrl.session.inferior().ok_or(Error::NotRunning)?.tgid;
    let load_bias = executable_load_bias(ctrl, tgid)?;
    load_main_image(ctrl, load_bias)?;
    let stack_start = ctrl
        .ptrace
        .registers(pid)
        .ok()
        .map(|registers| registers.stack_pointer());
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    let execution_id = inferior
        .run
        .execution()
        .ok_or_else(|| Error::internal("launch is active"))?
        .id;
    let process_id = process_id(inferior.tgid);
    let pause_requested = inferior.run.barrier().is_some();
    let generation = inferior.traps.watch.generation;
    let thread = inferior.thread_mut(pid)?;
    thread.expected = ExpectedStop::None;
    thread.stack_start = stack_start;

    thread.armed = Some(generation);
    if pause_requested {
        thread.state = NativeThreadState::Stopped;
        if let Some(reply) = ctrl.session.take_launch() {
            let _ = reply.send(Ok(execution_id));
        }

        return super::run_control::finish_barrier_if_ready(ctrl);
    }

    if ctrl.traps.catchpoints.is_empty() {
        ctrl.ptrace.continue_execution(pid, None)?;
    } else {
        ctrl.ptrace.continue_to_syscall(pid, None)?;
    }

    thread.state = NativeThreadState::Running;
    ctrl.bump_revision();
    if let Some(reply) = ctrl.session.take_launch() {
        let _ = reply.send(Ok(execution_id));
    }

    let _ = ctrl.events.send(DebuggerEvent::InferiorContinued {
        revision: ctrl.revision,
        process_id,
        execution_id,
        resumed: ResumeScope::Process(process_id),
    });

    Ok(())
}
fn executable_load_bias<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: ProcessId,
) -> Result<crate::LoadBias> {
    ctrl.ptrace.load_bias(
        pid,
        &ctrl.modules.main.executable,
        ctrl.modules.main.image.address_range().start.get(),
        ctrl.modules.main.identity,
    )
}
fn replace_main_program<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: ProcessId,
) -> Result<crate::LoadBias> {
    let program = ctrl.ptrace.process_program(pid)?;
    let unloadable = |reason: String| {
        backend_error(LinuxError::ProgramUnreadable {
            path: program.path.clone(),
            reason,
        })
    };
    let image_id = crate::ModuleImageId::new(ctrl.modules.next_image_id);
    let debug = ctrl
        .ptrace
        .load_modules(
            &[(program.path.clone(), image_id)],
            &ctrl.modules.debug_files,
        )
        .into_iter()
        .next()
        .ok_or_else(|| Error::internal("a load for the program"))?
        .map_err(|error| unloadable(error.to_string()))?;
    crate::debug_info::check_architecture_for(
        debug.image.target(),
        ctrl.ptrace.target().architecture,
    )
    .map_err(|error| unloadable(error.to_string()))?;
    let image_base = debug.image.address_range().start.get();
    let load_bias = ctrl
        .ptrace
        .load_bias(pid, &program.path, image_base, program.identity)?;

    let module_id = crate::ModuleId::new(ctrl.modules.next_module_id);
    ctrl.modules.next_module_id = ctrl
        .modules
        .next_module_id
        .checked_add(1)
        .ok_or_else(|| backend_error(LinuxError::ModuleIdExhausted))?;
    ctrl.modules.next_image_id = ctrl
        .modules
        .next_image_id
        .checked_add(1)
        .ok_or_else(|| backend_error(LinuxError::ModuleImageIdExhausted))?;

    install_main_program(
        ctrl,
        super::MainProgram {
            id: module_id,
            variables: debug.variables,
            executable: Arc::new(program.path),
            identity: program.identity,
            c_library: program.c_library,
            image: debug.image,
            unwind: debug.unwind,
        },
        load_bias,
        Some(process_id(pid)),
    );

    Ok(load_bias)
}
fn restore_launched_program<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    if ctrl.modules.main.id == ctrl.modules.launched.id {
        return;
    }

    install_main_program(
        ctrl,
        ctrl.modules.launched.clone(),
        crate::LoadBias::default(),
        None,
    );

    for breakpoint in &mut ctrl.traps.breakpoints {
        if let crate::BreakpointSpec::Address(address) = breakpoint.spec {
            breakpoint.locations = Arc::from([crate::ResolvedBreakpointLocation {
                location: crate::BreakpointLocation::Virtual(address),
                code_instances: Arc::from([]),
                library: None,
            }]);
        }
    }
}
fn install_main_program<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    main: super::MainProgram,
    load_bias: crate::LoadBias,
    process: Option<ProcessId>,
) {
    let previous = crate::LoadedModuleRecord {
        module: ctrl.modules.main.loaded(
            ctrl.modules
                .loaded
                .get(&ctrl.modules.main.id)
                .map_or_else(crate::LoadBias::default, |module| module.loaded.load_bias),
        ),
        path: Arc::clone(&ctrl.modules.main.executable),
    };
    super::modules::unregister_module(ctrl, ctrl.modules.main.id);
    ctrl.runtimes
        .models
        .borrow_mut()
        .remove(&previous.module.image);

    let mut cleared = false;
    for breakpoint in &mut ctrl.traps.breakpoints {
        if !breakpoint.locations.is_empty() {
            breakpoint.locations = Arc::from([]);
            cleared = true;
        }
    }
    if cleared {
        super::breakpoints::publish_breakpoints_changed(ctrl);
    }

    ctrl.modules.main = main;
    let loaded = ctrl.modules.main.loaded(load_bias);
    ctrl.modules.loaded.insert(
        ctrl.modules.main.id,
        super::RuntimeModule {
            loaded,
            image: Arc::clone(&ctrl.modules.main.image),
            unwind: Arc::clone(&ctrl.modules.main.unwind),
            variables: Arc::clone(&ctrl.modules.main.variables),
            tls: None,
        },
    );
    let record = crate::LoadedModuleRecord {
        module: loaded,
        path: Arc::clone(&ctrl.modules.main.executable),
    };
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::ModuleLoaded {
        revision: ctrl.revision,
        module: record.clone(),
    });
    ctrl.modules
        .program
        .send_replace(Arc::clone(&ctrl.modules.main.image));
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::ProgramChanged {
        revision: ctrl.revision,
        process_id: process,
        previous,
        program: record,
    });
}
fn load_main_image<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    load_bias: crate::LoadBias,
) -> Result<()> {
    place_main_image(ctrl, load_bias)?;
    super::libraries::refresh_libraries(ctrl)
}
fn place_main_image<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    load_bias: crate::LoadBias,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let main = ctrl
        .modules
        .loaded
        .get_mut(&ctrl.modules.main.id)
        .ok_or_else(|| Error::internal("main module is registered"))?;
    inferior.loaded_module = ctrl.modules.main.loaded(load_bias);
    main.loaded = inferior.loaded_module;

    for breakpoint in ctrl
        .traps
        .breakpoints
        .iter()
        .filter(|breakpoint| breakpoint.enabled)
    {
        install_logical_breakpoint(&ctrl.ptrace, inferior, breakpoint)?;
    }

    Ok(())
}
pub(super) fn handle_initial_attach_stop<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let thread = inferior.thread_mut(pid)?;
    thread.state = NativeThreadState::Stopped;
    thread.expected = ExpectedStop::None;
    super::run_control::finish_barrier_if_ready(ctrl)
}
pub(super) fn seize_untraced_threads<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<bool> {
    loop {
        let Some(Traced {
            inferior,
            startup: Some(Startup::Attach { rescans, .. }),
            ..
        }) = ctrl.session.traced_mut()
        else {
            return Err(Error::internal("an attach is starting"));
        };
        let untraced = ctrl
            .ptrace
            .process_threads(inferior.tgid)?
            .into_iter()
            .filter(|tid| {
                !inferior.threads.contains_key(tid) && !inferior.tracked.contains_key(tid)
            })
            .collect::<Vec<_>>();

        if untraced.is_empty() {
            return Ok(false);
        }

        *rescans += 1;
        if *rescans > MAX_ATTACH_RESCANS {
            return Err(backend_error(LinuxError::AttachThreadsUnstable));
        }

        let mut waiting = false;

        for tid in untraced {
            if !ctrl.ptrace.seize(tid, false)? {
                inferior.tracked.insert(tid, Tracked::Unseized);
                continue;
            }

            if ctrl.ptrace.interrupt(tid)? {
                inferior
                    .threads
                    .insert(tid, TraceThread::starting(ExpectedStop::InitialAttach));
                waiting = true;
            } else {
                inferior.tracked.insert(tid, Tracked::Retired);
            }
        }

        if waiting {
            return Ok(true);
        }
    }
}

pub(super) fn handle_thread_start<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
) -> Result<()> {
    let exit_kill = ctrl
        .session
        .inferior()
        .is_some_and(|inferior| inferior.origin.owned());

    let vanished = match ctrl.ptrace.set_options(pid, exit_kill) {
        Ok(()) => false,
        Err(error) if is_vanished_tracee(&error) => true,
        Err(error) => return Err(error),
    };

    let arm_failure = if vanished {
        None
    } else {
        super::watchpoints::arm_new_thread(ctrl, pid)
    };

    let stack_start = if vanished {
        None
    } else {
        ctrl.ptrace
            .registers(pid)
            .ok()
            .map(|registers| registers.stack_pointer())
    };

    if let Some(inferior) = ctrl.session.inferior_mut() {
        let name = ctrl.ptrace.thread_name(inferior.tgid, pid);
        let thread = inferior.thread_mut(pid)?;
        thread.name = name;
        thread.stack_start = stack_start;
    }

    let (process_id, barrier_active, should_resume) = {
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        let thread = inferior.thread_mut(pid)?;
        thread.state = if vanished {
            NativeThreadState::Exiting
        } else {
            NativeThreadState::Stopped
        };

        thread.expected = ExpectedStop::None;

        let should_resume = !inferior.repair_under_way()
            && inferior
                .run
                .execution()
                .is_some_and(|active| active.resume_threads.contains(&pid));
        (
            process_id(inferior.tgid),
            inferior.run.barrier().is_some(),
            should_resume,
        )
    };

    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::ThreadStarted {
        revision: ctrl.revision,
        process_id,
        thread_id: debug_thread_id(pid),
    });

    if let Some(error) = arm_failure {
        return super::run_control::begin_visible_stop(
            ctrl,
            pid,
            StopReason::WatchpointArmFailed {
                thread_id: debug_thread_id(pid),
                description: error.to_string().into(),
            },
        );
    }

    if barrier_active {
        super::run_control::finish_barrier_if_ready(ctrl)
    } else if should_resume {
        super::run_control::continue_thread(ctrl, pid)
    } else {
        Ok(())
    }
}
pub(super) fn initialize_attached_inferior<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
) -> Result<()> {
    let tgid = ctrl.session.inferior().ok_or(Error::NotRunning)?.tgid;
    let load_bias = executable_load_bias(ctrl, tgid)?;
    place_main_image(ctrl, load_bias)?;
    super::watchpoints::clear_attached_debug_registers(ctrl)
}
pub(super) fn handle_ptrace_event<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    event: i32,
) -> Result<()> {
    if event != crate::target::events::EVENT_EXIT
        && is_superseded(&ctrl.ptrace.signal_metadata(pid))
    {
        return super::run_control::handle_classified_stop(ctrl, pid, ClassifiedStop::Superseded);
    }

    let thread = ctrl
        .session
        .inferior_mut()
        .ok_or(Error::NotRunning)?
        .thread_mut(pid)?;

    match event {
        crate::target::events::EVENT_CLONE => {
            thread.state = NativeThreadState::Stopped;
            thread.call.at_event();
            handle_clone_event(ctrl, pid)
        }
        crate::target::events::EVENT_FORK => {
            thread.state = NativeThreadState::Stopped;
            thread.call.at_event();
            handle_fork_event(ctrl, pid)
        }
        crate::target::events::EVENT_VFORK => {
            thread.state = NativeThreadState::Stopped;
            thread.call.at_event();
            handle_vfork_event(ctrl, pid)
        }
        crate::target::events::EVENT_VFORK_DONE => {
            thread.state = NativeThreadState::Stopped;
            thread.call.at_event();
            handle_vfork_done(ctrl, pid)
        }
        crate::target::events::EVENT_EXEC => {
            thread.state = NativeThreadState::Stopped;
            thread.call.at_event();
            handle_exec_event(ctrl, pid)
        }
        crate::target::events::EVENT_EXIT => {
            thread.state = NativeThreadState::Exiting;
            record_raw_exit_code(ctrl, pid);
            let alone = leader_exiting_alone(ctrl, pid)?;
            adopt_unannounced_fork_children(ctrl, pid);
            release_exiting_thread(ctrl, pid)?;
            end_vfork_window_of(ctrl, pid)?;
            if let Some(status) = alone {
                let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
                let held = inferior.thread(pid)?.holds_siblings();
                return thread_exited(ctrl, pid, status, held);
            }

            super::run_control::finish_barrier_if_ready(ctrl)
        }
        other => super::run_control::begin_visible_stop(
            ctrl,
            pid,
            StopReason::Unclassifiable {
                description: format!("unsupported ptrace event {other}").into(),
            },
        ),
    }
}
fn record_raw_exit_code<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) {
    if let Ok(registers) = ctrl.ptrace.registers(pid)
        && let Some(raw) = registers.exit_syscall_code()
        && let Some(inferior) = ctrl.session.inferior_mut()
        && pid == inferior.main_thread
    {
        inferior.raw_exit_code = Some(raw);
    }
}
fn leader_exiting_alone<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
) -> Result<Option<ExitStatus>> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;

    let others_live = inferior.threads.iter().any(|(&other, thread)| {
        other != pid && !matches!(thread.state, NativeThreadState::Exiting)
    });

    if pid != inferior.main_thread || !others_live {
        return Ok(None);
    }

    let (registers, message) = match ctrl
        .ptrace
        .registers(pid)
        .and_then(|registers| Ok((registers, ctrl.ptrace.event_message(pid)?)))
    {
        Err(error) if is_vanished_tracee(&error) => return Ok(None),
        result => result?,
    };

    let Ok(word) = i32::try_from(message) else {
        return Ok(None);
    };

    if registers.syscall_number().cast_signed()
        != crate::target::events::LINUX_X86_64_SYS_EXIT.cast_signed()
        || word & 0x7f != 0
    {
        return Ok(None);
    }

    Ok(Some(ExitStatus::Code(i64::from((word >> 8) & 0xff))))
}
fn release_exiting_thread<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Result<()> {
    match ctrl.ptrace.continue_execution(pid, None) {
        Err(error) if is_vanished_tracee(&error) => Ok(()),
        result => result,
    }
}
fn event_message_of<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Result<Option<Pid>> {
    let message = match ctrl.ptrace.event_message(pid) {
        Ok(message) => message,
        Err(error) if is_vanished_tracee(&error) => return Ok(None),
        Err(error) => return Err(error),
    };

    if is_superseded(&ctrl.ptrace.signal_metadata(pid)) {
        return Ok(None);
    }

    let message = u64::try_from(message).map_err(|_| Error::AddressOverflow)?;
    Ok(Some(Pid::new(message)))
}
fn handle_clone_event<P: LiveTraceOps>(ctrl: &mut Controller<P>, parent: Pid) -> Result<()> {
    let Some(child) = event_message_of(ctrl, parent)? else {
        return super::run_control::handle_classified_stop(
            ctrl,
            parent,
            ClassifiedStop::Superseded,
        );
    };

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    let record = inferior.tracked.remove(&child);
    let child_tgid = if record == Some(Tracked::Vanished) {
        None
    } else {
        match ctrl.ptrace.thread_group_id(child) {
            Ok(tgid) => Some(tgid),
            Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => {
                inferior.tracked.insert(child, Tracked::Retired);
                None
            }
            Err(error) => return Err(error),
        }
    };

    let Some(child_tgid) = child_tgid else {
        return super::run_control::restart_after_internal(ctrl, parent);
    };

    if child_tgid != inferior.tgid {
        inferior.tracked.insert(child, Tracked::Retired);
        let _ = ctrl.ptrace.kill(child_tgid, Signal::SIGKILL);
        return super::run_control::begin_visible_stop(
            ctrl,
            parent,
            StopReason::Unclassifiable {
                description: backend_error(LinuxError::UnsupportedClone(child_tgid.get()))
                    .to_string()
                    .into(),
            },
        );
    }

    let previous = inferior
        .threads
        .insert(child, TraceThread::starting(ExpectedStop::None));
    debug_assert!(
        previous.is_none(),
        "a clone event of {parent} names thread {child}, which is already live"
    );

    if let Some(active) = inferior.run.execution_mut()
        && matches!(active.scope, ResumeScope::Process(_))
    {
        active.resume_threads.insert(child);
    }

    let pending = match record {
        Some(Tracked::EarlyStop(status)) => Some(status),
        _ => None,
    };

    super::run_control::restart_after_internal(ctrl, parent)?;
    if let Some(status) = pending {
        ctrl.process_wait(status)?;
    }

    Ok(())
}
fn handle_fork_event<P: LiveTraceOps>(ctrl: &mut Controller<P>, parent: Pid) -> Result<()> {
    let Some(child) = event_message_of(ctrl, parent)? else {
        return super::run_control::handle_classified_stop(
            ctrl,
            parent,
            ClassifiedStop::Superseded,
        );
    };

    let sites = ctrl
        .session
        .inferior()
        .ok_or(Error::NotRunning)?
        .inherited_sites();

    track_fork_child(ctrl, child, sites, false);
    super::run_control::restart_after_internal(ctrl, parent)
}
fn track_fork_child<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    child: Pid,
    sites: Vec<(VirtualAddress, crate::arch::SavedTrap)>,
    vfork: bool,
) {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };

    match inferior.tracked.remove(&child) {
        Some(Tracked::EarlyStop(_)) => settle_fork_child(ctrl, child, &sites, vfork),
        _ => {
            inferior
                .tracked
                .insert(child, Tracked::ForkChild { sites, vfork });
        }
    }
}
fn settle_fork_child<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    child: Pid,
    sites: &[(VirtualAddress, crate::arch::SavedTrap)],
    vfork: bool,
) {
    let Some(parent) = ctrl.session.inferior().map(|inferior| inferior.tgid) else {
        return;
    };

    if !scrub_and_settle(ctrl, parent, child, sites, vfork)
        && let Some(inferior) = ctrl.session.inferior_mut()
    {
        inferior.tracked.insert(child, Tracked::Killed);
    }
}
pub(super) fn scrub_and_settle<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    parent: ProcessId,
    child: Pid,
    sites: &[(VirtualAddress, crate::arch::SavedTrap)],
    vfork: bool,
) -> bool {
    let child_process = ProcessId::new(child.get());
    if ctrl.shutdown.is_none()
        && let Some(following) = super::follow::following(ctrl)
    {
        let following = Arc::clone(following);
        if scrub(ctrl, child, sites).is_err() {
            let _ = ctrl.ptrace.kill(child_process, Signal::SIGKILL);
            return false;
        }

        if let Some(inferior) = ctrl.session.inferior_mut() {
            inferior.tracked.insert(child, Tracked::HandedOver);
        }
        following.transfer(super::follow::Transfer {
            child: child_process,
            parent,
            vfork,
            program: super::follow::forked_program(ctrl, child_process),
            launched: ctrl
                .session
                .inferior()
                .is_some_and(|inferior| inferior.origin != InferiorOrigin::Attached),
        });
        return true;
    }

    let Ok(detached) = scrub(ctrl, child, sites).and_then(|()| ctrl.ptrace.detach(child, None))
    else {
        let _ = ctrl.ptrace.kill(child_process, Signal::SIGKILL);
        return false;
    };

    if detached {
        let _ = ctrl.events.send(DebuggerEvent::ChildReleased {
            revision: ctrl.revision,
            process_id: parent,
            child: child_process,
        });
    }

    detached
}
fn scrub<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    child: Pid,
    sites: &[(VirtualAddress, crate::arch::SavedTrap)],
) -> Result<()> {
    let mut cleaned = Ok(());

    for &(address, saved) in sites {
        let (word_address, offset) = holding_word(address.get());
        let word = match ctrl.ptrace.read_memory_word(child, word_address) {
            Ok(word) => word,
            Err(MemoryAccessError::Inaccessible) => continue,
            Err(MemoryAccessError::Fatal(error)) => {
                cleaned = Err(error);
                break;
            }

            Err(MemoryAccessError::Partial { .. }) => {
                cleaned = Err(backend_error(LinuxError::System(Errno::EIO)));
                break;
            }
        };

        let mut bytes = word.to_ne_bytes();

        let byte = offset.of(&mut bytes);
        if *byte != BREAKPOINT_OPCODE {
            continue;
        }

        *byte = saved.first_byte();
        cleaned = ctrl
            .ptrace
            .write_word(child, word_address, u64::from_ne_bytes(bytes));
        if cleaned.is_err() {
            break;
        }
    }

    cleaned
}
fn adopt_unannounced_fork_children<P: LiveTraceOps>(ctrl: &mut Controller<P>, thread: Pid) {
    let Some(inferior) = ctrl.session.inferior() else {
        return;
    };

    let sites = inferior.inherited_sites();

    for child in ctrl.ptrace.traced_children(inferior.tgid, thread) {
        let Some(inferior) = ctrl.session.inferior() else {
            return;
        };

        let settled = matches!(
            inferior.tracked.get(&child),
            Some(Tracked::ForkChild { .. } | Tracked::Killed | Tracked::HandedOver)
        );
        if !settled && !inferior.threads.contains_key(&child) {
            track_fork_child(ctrl, child, sites.clone(), false);
        }
    }
}
