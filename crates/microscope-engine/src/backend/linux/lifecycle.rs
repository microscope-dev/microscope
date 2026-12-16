//! Inferior launch, `PTRACE_SEIZE` attach, `fork`/`vfork`/`exec` tracking, detach, and shutdown.
//!
//! Multi-thread attach loops over `/proc/<pid>/task` until no unseized threads remain and
//! verifies `process_start_time` to reject PID reuse during attach.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::signals::{Signal, WaitEvent};
use nix::errno::Errno;
use nix::libc;
use nix::unistd::Pid;

use crate::protocol::{
    DebuggerEvent, ExceptionDisposition, ExecutionId, ExitStatus, LaunchOptions, ProcessId, Reply,
    ResumeScope, StopId, StopReason,
};

use crate::{Error, Result, VirtualAddress};

use super::RunPhase;
use super::breakpoints::{install_logical_breakpoint, lift_all_traps, reinstall_all_traps};
use super::memory::holding_word;
use super::native::{LinuxTraceOps, is_vanished_tracee};
use super::session::{Ended, Session, Shutdown, Startup, Traced};
use super::trap::{AtTrap, Lift, Trap};
use super::{
    ActiveExecution, ActiveKind, BREAKPOINT_OPCODE, ClassifiedStop, Controller, ExpectedStop,
    Inferior, InferiorOrigin, LinuxError, MemoryAccessError, NativeThreadState, Orphans, Start,
    StopBarrier, Terminating, TraceThread, Tracked, VforkWindow, Waiter, backend_error,
    debug_thread_id, exception_info, is_superseded, process_id,
};

const MAX_ATTACH_RESCANS: u32 = 128;

pub(super) fn start<P: LinuxTraceOps>(ctrl: &mut Controller<P>, start: Start) {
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
pub(super) fn trace<P: LinuxTraceOps>(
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
pub(super) fn adopt_exec<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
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
fn join_python_bootstrap<P: LinuxTraceOps>(ctrl: &mut Controller<P>, pid: Pid) {
    let python = ctrl
        .ptrace
        .python_join(&ctrl.modules.main.executable, pid)
        .transpose();
    if let Some(inferior) = ctrl.session.inferior_mut() {
        inferior.runtimes.python_launch = python;
    }
}
fn adopt<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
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
        ctrl.modules.main.loaded(crate::LoadBias::default()),
        BTreeMap::from([(pid, thread)]),
        Some(waiter),
        RunPhase::gathering(None, StopBarrier::visible(pid, StopReason::Attach)),
    );
    trace(ctrl, inferior, Startup::Attach { reply, rescans: 0 });
    join_python_bootstrap(ctrl, pid);

    if let Err(error) = super::run_control::finish_barrier_if_ready(ctrl) {
        fail_inferior(ctrl, error);
    }
}
pub(super) fn launch<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    mut options: LaunchOptions,
    reply: Reply<ExecutionId>,
) {
    restore_launched_program(ctrl);
    if let Err(error) =
        crate::debug_info::check_architecture_target(ctrl.modules.main.image.target())
    {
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
            rustix::thread::gettid()
                .as_raw_nonzero()
                .get()
                .unsigned_abs(),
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
fn launch_by_exec<P: LinuxTraceOps>(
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
fn seize_exec_target<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    requested: ProcessId,
) -> Result<(Pid, Waiter)> {
    let pid = requested_pid(requested)?;
    if ctrl.ptrace.thread_group_id(pid)? != pid {
        return Err(Error::InvalidProcessId(requested.get()));
    }

    if !ctrl.ptrace.seize(pid, true)? {
        return Err(Error::NotRunning);
    }

    if ctrl.ptrace.process_threads(pid)? != [pid] {
        rollback_seized(ctrl, &BTreeSet::from([pid]));
        return Err(Error::ProcessHasThreads(requested.get()));
    }

    ctrl.ptrace
        .spawn_waiter(pid, ctrl.message_sender.clone())
        .inspect_err(|_| rollback_seized(ctrl, &BTreeSet::from([pid])))
        .map(|waiter| (pid, waiter))
}
fn begin_launch<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    origin: InferiorOrigin,
    expected: ExpectedStop,
    pid: Pid,
    stop_at_entry: bool,
    waiter: Waiter,
    reply: Reply<ExecutionId>,
) {
    let process_id = process_id(pid);
    let execution_id = ExecutionId::new(1);
    super::breakpoints::reset_breakpoint_hit_counts(ctrl);
    let launch = ActiveExecution {
        id: execution_id,
        kind: ActiveKind::Launch,
        scope: ResumeScope::Process(process_id),
        resume_threads: BTreeSet::from([pid]),
    };
    let run = if stop_at_entry {
        RunPhase::gathering(Some(launch), StopBarrier::visible(pid, StopReason::Entry))
    } else {
        RunPhase::running(launch)
    };
    let inferior = Inferior {
        next_execution: 1,
        ..Inferior::new(
            origin,
            pid,
            ctrl.modules.main.loaded(crate::LoadBias::default()),
            BTreeMap::from([(pid, TraceThread::starting(expected))]),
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
pub(super) fn attach<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    requested: ProcessId,
    observe: bool,
    reply: Reply<StopId>,
) {
    restore_launched_program(ctrl);
    if let Err(error) =
        crate::debug_info::check_architecture_target(ctrl.modules.main.image.target())
    {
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

    let threads = seized
        .iter()
        .map(|&pid| (pid, TraceThread::starting(ExpectedStop::InitialAttach)))
        .collect();

    super::breakpoints::reset_breakpoint_hit_counts(ctrl);
    let mut inferior = Inferior::new(
        InferiorOrigin::Attached,
        tgid,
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
        .contains_key(&tgid)
        .then_some(tgid)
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
fn seize_process<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    requested: ProcessId,
) -> Result<(Pid, BTreeSet<Pid>, BTreeSet<Pid>, Waiter)> {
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
fn interrupt_or_retire<P: LinuxTraceOps>(ctrl: &mut Controller<P>, tid: Pid) -> Result<()> {
    if !ctrl.ptrace.interrupt(tid)? {
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior.threads.remove(&tid);
        inferior.tracked.insert(tid, Tracked::Retired);
    }

    Ok(())
}
fn seize_listed_threads<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    tgid: Pid,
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
fn rollback_seized<P: LinuxTraceOps>(ctrl: &Controller<P>, seized: &BTreeSet<Pid>) {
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
pub(super) fn handle_initial_stop<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
) -> Result<()> {
    let owned = ctrl
        .session
        .inferior()
        .is_none_or(|inferior| inferior.origin.owned());
    ctrl.ptrace.set_options(pid, owned)?;
    super::run_control::refresh_thread_names(ctrl);
    let load_bias = executable_load_bias(ctrl, pid)?;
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
fn executable_load_bias<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
) -> Result<crate::LoadBias> {
    ctrl.ptrace.load_bias(
        pid,
        &ctrl.modules.main.executable,
        ctrl.modules.main.image.address_range().start.get(),
        ctrl.modules.main.identity,
    )
}
fn replace_main_program<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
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
    crate::debug_info::check_architecture(&debug).map_err(|error| unloadable(error.to_string()))?;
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
fn restore_launched_program<P: LinuxTraceOps>(ctrl: &mut Controller<P>) {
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
fn install_main_program<P: LinuxTraceOps>(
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
fn load_main_image<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    load_bias: crate::LoadBias,
) -> Result<()> {
    place_main_image(ctrl, load_bias)?;
    super::libraries::refresh_libraries(ctrl)
}
fn place_main_image<P: LinuxTraceOps>(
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
pub(super) fn handle_initial_attach_stop<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let thread = inferior.thread_mut(pid)?;
    thread.state = NativeThreadState::Stopped;
    thread.expected = ExpectedStop::None;
    super::run_control::finish_barrier_if_ready(ctrl)
}
pub(super) fn seize_untraced_threads<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<bool> {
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

pub(super) fn handle_thread_start<P: LinuxTraceOps>(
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
pub(super) fn initialize_attached_inferior<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
) -> Result<()> {
    let pid = ctrl.session.inferior().ok_or(Error::NotRunning)?.tgid;
    let load_bias = executable_load_bias(ctrl, pid)?;
    place_main_image(ctrl, load_bias)?;
    super::watchpoints::clear_attached_debug_registers(ctrl)
}
pub(super) fn handle_ptrace_event<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    event: i32,
) -> Result<()> {
    if event != libc::PTRACE_EVENT_EXIT && is_superseded(&ctrl.ptrace.signal_metadata(pid)) {
        return super::run_control::handle_classified_stop(ctrl, pid, ClassifiedStop::Superseded);
    }

    let thread = ctrl
        .session
        .inferior_mut()
        .ok_or(Error::NotRunning)?
        .thread_mut(pid)?;

    match event {
        libc::PTRACE_EVENT_CLONE => {
            thread.state = NativeThreadState::Stopped;
            thread.call.at_event();
            handle_clone_event(ctrl, pid)
        }
        libc::PTRACE_EVENT_FORK => {
            thread.state = NativeThreadState::Stopped;
            thread.call.at_event();
            handle_fork_event(ctrl, pid)
        }
        libc::PTRACE_EVENT_VFORK => {
            thread.state = NativeThreadState::Stopped;
            thread.call.at_event();
            handle_vfork_event(ctrl, pid)
        }
        libc::PTRACE_EVENT_VFORK_DONE => {
            thread.state = NativeThreadState::Stopped;
            thread.call.at_event();
            handle_vfork_done(ctrl, pid)
        }
        libc::PTRACE_EVENT_EXEC => {
            thread.state = NativeThreadState::Stopped;
            thread.call.at_event();
            handle_exec_event(ctrl, pid)
        }
        libc::PTRACE_EVENT_EXIT => {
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
fn record_raw_exit_code<P: LinuxTraceOps>(ctrl: &mut Controller<P>, pid: Pid) {
    if let Ok(registers) = ctrl.ptrace.registers(pid)
        && let Some(raw) = registers.exit_syscall_code()
        && let Some(inferior) = ctrl.session.inferior_mut()
        && pid == inferior.tgid
    {
        inferior.raw_exit_code = Some(raw);
    }
}
fn leader_exiting_alone<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
) -> Result<Option<ExitStatus>> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;

    let others_live = inferior.threads.iter().any(|(&other, thread)| {
        other != pid && !matches!(thread.state, NativeThreadState::Exiting)
    });

    if pid != inferior.tgid || !others_live {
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

    if registers.syscall_number().cast_signed() != libc::SYS_exit || word & 0x7f != 0 {
        return Ok(None);
    }

    Ok(Some(ExitStatus::Code(i64::from((word >> 8) & 0xff))))
}
fn release_exiting_thread<P: LinuxTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Result<()> {
    match ctrl.ptrace.continue_execution(pid, None) {
        Err(error) if is_vanished_tracee(&error) => Ok(()),
        result => result,
    }
}
fn event_message_of<P: LinuxTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Result<Option<Pid>> {
    let message = match ctrl.ptrace.event_message(pid) {
        Ok(message) => message,
        Err(error) if is_vanished_tracee(&error) => return Ok(None),
        Err(error) => return Err(error),
    };

    if is_superseded(&ctrl.ptrace.signal_metadata(pid)) {
        return Ok(None);
    }

    let message = i32::try_from(message).map_err(|_| Error::AddressOverflow)?;
    Ok(Some(Pid::from_raw(message)))
}
fn handle_clone_event<P: LinuxTraceOps>(ctrl: &mut Controller<P>, parent: Pid) -> Result<()> {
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
        let _ = ctrl.ptrace.kill(child, Signal::SIGKILL);
        return super::run_control::begin_visible_stop(
            ctrl,
            parent,
            StopReason::Unclassifiable {
                description: backend_error(LinuxError::UnsupportedClone(child_tgid.as_raw()))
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
fn handle_fork_event<P: LinuxTraceOps>(ctrl: &mut Controller<P>, parent: Pid) -> Result<()> {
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
fn track_fork_child<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    child: Pid,
    sites: Vec<(VirtualAddress, u8)>,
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
fn settle_fork_child<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    child: Pid,
    sites: &[(VirtualAddress, u8)],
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
pub(super) fn scrub_and_settle<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    parent: Pid,
    child: Pid,
    sites: &[(VirtualAddress, u8)],
    vfork: bool,
) -> bool {
    if ctrl.shutdown.is_none()
        && let Some(following) = super::follow::following(ctrl)
    {
        let following = Arc::clone(following);
        if scrub(ctrl, child, sites).is_err() {
            let _ = ctrl.ptrace.kill(child, Signal::SIGKILL);
            return false;
        }

        if let Some(inferior) = ctrl.session.inferior_mut() {
            inferior.tracked.insert(child, Tracked::HandedOver);
        }
        following.transfer(super::follow::Transfer {
            child,
            parent,
            vfork,
            program: super::follow::forked_program(ctrl, child),
            launched: ctrl
                .session
                .inferior()
                .is_some_and(|inferior| inferior.origin != InferiorOrigin::Attached),
        });
        return true;
    }

    let Ok(detached) = scrub(ctrl, child, sites).and_then(|()| ctrl.ptrace.detach(child, None))
    else {
        let _ = ctrl.ptrace.kill(child, Signal::SIGKILL);
        return false;
    };

    if detached {
        let _ = ctrl.events.send(DebuggerEvent::ChildReleased {
            revision: ctrl.revision,
            process_id: process_id(parent),
            child: process_id(child),
        });
    }

    detached
}
fn scrub<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    child: Pid,
    sites: &[(VirtualAddress, u8)],
) -> Result<()> {
    let mut cleaned = Ok(());

    for &(address, original_byte) in sites {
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

        *byte = original_byte;
        cleaned = ctrl
            .ptrace
            .write_word(child, word_address, u64::from_ne_bytes(bytes));
        if cleaned.is_err() {
            break;
        }
    }

    cleaned
}
fn adopt_unannounced_fork_children<P: LinuxTraceOps>(ctrl: &mut Controller<P>, thread: Pid) {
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
pub(super) fn handle_orphan_wait<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    status: WaitEvent,
) -> bool {
    let pid = status.pid();
    let Some(orphans) = ctrl.session.orphans_mut() else {
        return !ctrl.session.is_idle();
    };

    match status {
        WaitEvent::Stopped(..) | WaitEvent::PtraceEvent(_, _, libc::PTRACE_EVENT_STOP) => {
            let parent = orphans.parent;
            let sites = orphans.children.remove(&pid);
            if let Some(sites) = sites
                && !scrub_and_settle(ctrl, parent, pid, &sites, false)
                && let Some(orphans) = ctrl.session.orphans_mut()
            {
                orphans.killed.insert(pid);
            }
        }
        WaitEvent::PtraceEvent(_, _, libc::PTRACE_EVENT_EXIT) => {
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
fn handle_exec_event<P: LinuxTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    let Some(old_tid) = event_message_of(ctrl, pid)? else {
        return super::run_control::handle_classified_stop(ctrl, pid, ClassifiedStop::Superseded);
    };

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let mut survivor = inferior
        .threads
        .remove(&old_tid)
        .or_else(|| inferior.threads.remove(&pid))
        .unwrap_or_else(|| TraceThread::starting(ExpectedStop::None));

    if matches!(survivor.expected, ExpectedStop::AdoptedExec) {
        survivor.expected = ExpectedStop::InitialExec;
        inferior.threads.insert(pid, survivor);
        if executable_load_bias(ctrl, pid).is_err() {
            return Err(backend_error(LinuxError::ExecutedAnotherProgram(
                ctrl.modules.main.executable.to_path_buf(),
            )));
        }

        return handle_initial_stop(ctrl, pid);
    }

    for pid in std::mem::take(&mut inferior.threads).into_keys() {
        inferior.tracked.insert(pid, Tracked::Retired);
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
    inferior.threads.insert(pid, survivor);
    inferior.traps.breakpoints.clear();
    inferior.traps.former_sites.clear();
    inferior.traps.plan_sites.clear();
    inferior.traps.loader_site = None;
    inferior.runtimes.hooks.clear();
    let agent_cleanup = inferior.retire_agents_after_exit();
    inferior.runtimes.python_launch = None;
    let had_arming_reasons = !inferior.traps.managed.unarmed.is_empty();
    inferior.traps.managed = super::managed::ManagedSites::default();
    inferior.traps.stack_moves.clear();
    inferior.traps.interpreted_moves = super::interpreted_watches::InterpretedMoves::default();
    inferior.steps.indirect = super::indirect::IndirectFunctions::default();
    inferior.runtimes.inspectors = super::inspector::Inspectors::default();

    super::watchpoints::discard_watchpoints(ctrl);

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let generation = inferior.traps.watch.generation;
    if let Some(thread) = inferior.threads.get_mut(&pid) {
        thread.armed = Some(generation);
        thread.watch_hits.clear();
    }

    if ctrl.group.is_some()
        && let Ok(program) = std::fs::read_link(format!("/proc/{pid}/exe"))
        && super::follow::demotes_at_exec(ctrl, &program)
    {
        leave_for_watching(ctrl, pid, program);
        return Ok(());
    }

    super::modules::reset_runtime_modules(ctrl);
    super::run_control::refresh_thread_names(ctrl);

    let load_bias = executable_load_bias(ctrl, pid).or_else(|_| replace_main_program(ctrl, pid));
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
        super::breakpoints::publish_breakpoints_changed(ctrl);
    }

    let continued = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .is_some_and(|active| {
            matches!(
                active.kind,
                super::ActiveKind::Continue | super::ActiveKind::Launch
            )
        });
    if followed && agent_cleanup.is_ok() && continued && !ctrl.traps.exec_stops {
        return super::run_control::restart_after_internal(ctrl, pid);
    }

    let reason = agent_cleanup.map_or_else(
        |description| StopReason::RuntimeEvent { description },
        |()| StopReason::Exec { followed },
    );

    super::run_control::begin_visible_stop(ctrl, pid, reason)
}

pub(super) fn drain_queued_traps<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<bool> {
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
pub(super) fn drain_requested_stops<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<bool> {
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
        if ctrl.ptrace.queued_signal(pid, Signal::SIGSTOP)? {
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
fn resume_to_drain<P: LinuxTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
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

pub(super) fn handle_terminal<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    mut status: ExitStatus,
) -> Result<()> {
    let thread_id = debug_thread_id(pid);
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if pid == inferior.tgid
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
    if pid == inferior.tgid {
        for other in std::mem::take(&mut inferior.threads).into_keys() {
            inferior.tracked.insert(other, Tracked::Retired);
        }
    }

    let process_id = process_id(inferior.tgid);
    let execution = inferior.run.execution().map(|active| active.id);
    let leader_exited = pid == inferior.tgid;

    if inferior.threads.is_empty()
        && !leader_exited
        && ctrl.session.attaching()
        && seize_threads_left(ctrl)?
    {
        return thread_exited(ctrl, pid, status, exited.holds_siblings());
    }

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    if inferior.threads.is_empty() {
        super::watchpoints::discard_watchpoints(ctrl);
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
        super::assignments::abandon_assignment(&mut inferior);
        let mut cleanup_error = inferior.retire_agents_after_exit().err();
        let edits = inferior.take_pending_edits();

        let (joined, orphans) = if orphans.children.is_empty() && orphans.killed.is_empty() {
            let joined = (orphans.waiter).map_or(Ok(()), |waiter| ctrl.join_waiter(waiter));
            (joined, None)
        } else {
            (Ok(()), Some(orphans))
        };

        super::modules::reset_runtime_modules(ctrl);
        ctrl.bump_revision();
        let _ = ctrl.events.send(DebuggerEvent::InferiorExited {
            revision: ctrl.revision,
            process_id,
            execution_id: execution,
            status: status.clone(),
        });

        if let Some(startup) = startup {
            startup.fail(backend_error(LinuxError::ExitedBeforeStop(status)));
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
        super::internal_stops::settle_pending_edits(ctrl, edits);
        return joined;
    }

    thread_exited(ctrl, pid, status, exited.holds_siblings())
}
fn seize_threads_left<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<bool> {
    match seize_untraced_threads(ctrl) {
        Err(Error::Io(error)) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        seized => seized,
    }
}
pub(super) fn thread_exited<P: LinuxTraceOps>(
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
        if barrier_active && super::inspector::teardown::inspector_cleanup_running(ctrl) {
            return super::run_control::finish_barrier_if_ready(ctrl);
        }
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

        return super::run_control::finish_barrier_if_ready(ctrl);
    }

    if owned_execution {
        let reason = StopReason::ThreadExited { thread_id, status };
        let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;

        if let Some(stopped) = inferior.threads.iter().find_map(|(&pid, thread)| {
            matches!(thread.state, NativeThreadState::Stopped).then_some(pid)
        }) {
            return super::run_control::begin_visible_stop(ctrl, stopped, reason);
        }

        let running = inferior
            .threads
            .iter()
            .find(|&(&pid, thread)| !inferior.exited_leader(pid, thread))
            .map(|(&pid, _)| pid)
            .ok_or(Error::NotRunning)?;

        return super::run_control::raise_barrier(ctrl, running, reason);
    }

    if held_siblings {
        return super::run_control::advance_execution(ctrl);
    }

    Ok(())
}

pub(super) fn begin_shutdown<P: LinuxTraceOps>(ctrl: &mut Controller<P>, reply: Option<Reply<()>>) {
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

    if inferior.origin != InferiorOrigin::Attached && ctrl.ending == super::Ending::Kill {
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
fn finish_shutdown<P: LinuxTraceOps>(ctrl: &mut Controller<P>, result: Result<()>) {
    if let Some(reply) = ctrl
        .shutdown
        .as_mut()
        .and_then(|shutdown| shutdown.reply.take())
    {
        let _ = reply.send(result);
    }
}
pub(super) fn absorb_untracked_wait<P: LinuxTraceOps>(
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
        WaitEvent::Exited(..) | WaitEvent::Signaled(..) => match inferior.tracked.remove(&pid) {
            Some(Tracked::Retired | Tracked::Killed | Tracked::ForkChild { .. }) => {}
            None
            | Some(
                Tracked::Vanished | Tracked::Unseized | Tracked::EarlyStop(_) | Tracked::HandedOver,
            ) => {
                inferior.tracked.insert(pid, Tracked::Vanished);
            }
        },
        WaitEvent::PtraceEvent(_, _, libc::PTRACE_EVENT_EXIT) => {
            let record = inferior.tracked.entry(pid).or_insert(Tracked::Vanished);
            if matches!(record, Tracked::EarlyStop(_)) {
                *record = Tracked::Vanished;
            }
            return release_exiting_thread(ctrl, pid).is_ok();
        }
        WaitEvent::Stopped(..) | WaitEvent::PtraceEvent(_, _, libc::PTRACE_EVENT_STOP) => {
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
fn settle_stopped_fork_children<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Option<Orphans> {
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
pub(super) fn handle_shutdown_wait<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    status: WaitEvent,
) -> bool {
    let attached = ctrl.session.inferior().is_some_and(|inferior| {
        inferior.origin == InferiorOrigin::Attached || ctrl.ending == super::Ending::Release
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
            handle_terminal(ctrl, pid, ExitStatus::Terminated(exception_info(signal)))
        }
        WaitEvent::PtraceEvent(pid, _, event) if event == libc::PTRACE_EVENT_EXIT => {
            adopt_unannounced_fork_children(ctrl, pid);
            ctrl.ptrace.continue_during_shutdown(pid)
        }

        WaitEvent::Stopped(pid, _)
        | WaitEvent::PtraceEvent(pid, _, _)
        | WaitEvent::PtraceSyscall(pid) => {
            adopt_unannounced_fork_children(ctrl, pid);
            kill_inferior(ctrl).and_then(|()| ctrl.ptrace.continue_during_shutdown(pid))
        }
        other @ WaitEvent::Continued(_) => Err(backend_error(LinuxError::UnexpectedWait(format!(
            "{other:?}"
        )))),
    };

    if let Err(error) = result {
        finish_shutdown(ctrl, Err(error));
        return false;
    }

    !ctrl.session.is_idle()
}
pub(super) fn handle_detach_wait<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    status: WaitEvent,
) -> bool {
    let result = match status {
        WaitEvent::Exited(pid, code) => {
            handle_terminal(ctrl, pid, ExitStatus::Code(i64::from(code)))
        }
        WaitEvent::Signaled(pid, signal, _) => {
            handle_terminal(ctrl, pid, ExitStatus::Terminated(exception_info(signal)))
        }
        WaitEvent::PtraceEvent(pid, _, event) if event == libc::PTRACE_EVENT_EXIT => {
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
        WaitEvent::PtraceEvent(pid, _, event) if event == libc::PTRACE_EVENT_CLONE => {
            handle_clone_during_detach(ctrl, pid)
        }
        WaitEvent::PtraceEvent(pid, _, event) if event == libc::PTRACE_EVENT_FORK => {
            handle_fork_during_detach(ctrl, pid)
        }
        WaitEvent::PtraceEvent(pid, _, event) if event == libc::PTRACE_EVENT_VFORK => {
            handle_vfork_during_detach(ctrl, pid)
        }
        WaitEvent::Stopped(pid, signal) => {
            let stop = super::classify::classify_stop(ctrl, pid, signal);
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
        other @ WaitEvent::Continued(_) => Err(backend_error(LinuxError::UnexpectedWait(format!(
            "{other:?}"
        )))),
    };

    if let Err(error) = result.and_then(|()| detach_when_stopped(ctrl)) {
        finish_shutdown(ctrl, Err(error));
        return false;
    }

    !ctrl.session.is_idle()
}
pub(super) fn detach_when_stopped<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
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
            Ok(false) => match super::inspector::teardown::begin_inspector_cleanup(ctrl) {
                Ok(true) => {}
                Ok(false) => detach_inferior(ctrl),
                Err(error) => detach_inferior_reporting(ctrl, Some(error)),
            },
            Ok(true) => {}
            Err(error) if super::internal_stops::sites_live(ctrl) => {
                detach_inferior_reporting(ctrl, Some(error));
            }
            Err(error) => return Err(error),
        }
    }

    Ok(())
}
fn leave_for_watching<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    program: std::path::PathBuf,
) {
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
    if let Some(following) = super::follow::following(ctrl) {
        following.demote(pid, parent, inferior.origin.owned(), program);
    }

    super::modules::reset_runtime_modules(ctrl);
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::InferiorDetached {
        revision: ctrl.revision,
        process_id: process_id(inferior.tgid),
    });
    super::internal_stops::settle_pending_edits(ctrl, inferior.take_pending_edits());
}
fn forget_vanished_inferior<P: LinuxTraceOps>(ctrl: &mut Controller<P>) {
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

    super::modules::reset_runtime_modules(ctrl);
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::InferiorDetached {
        revision: ctrl.revision,
        process_id: process_id(inferior.tgid),
    });
    super::internal_stops::settle_pending_edits(ctrl, inferior.take_pending_edits());
    answer_overtaken_kill(kill);
    finish_shutdown(ctrl, outcome);
}
fn handle_fork_during_detach<P: LinuxTraceOps>(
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
    let sites = inferior.inherited_sites();
    track_fork_child(ctrl, child, sites, false);
    Ok(())
}
fn handle_vfork_event<P: LinuxTraceOps>(ctrl: &mut Controller<P>, parent: Pid) -> Result<()> {
    let Some(child) = event_message_of(ctrl, parent)? else {
        return super::run_control::handle_classified_stop(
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

    super::internal_stops::begin_internal_stop(ctrl)?;
    super::run_control::restart_after_internal(ctrl, parent)
}
fn handle_vfork_done<P: LinuxTraceOps>(ctrl: &mut Controller<P>, parent: Pid) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;

    if inferior.vfork_windows.remove(&parent).is_some() {
        close_vfork_windows_if_empty(ctrl)?;
    }

    if !super::run_control::barrier_active(ctrl) {
        super::internal_stops::begin_internal_stop(ctrl)?;
    }

    super::run_control::restart_after_internal(ctrl, parent)
}
fn end_vfork_window_of<P: LinuxTraceOps>(ctrl: &mut Controller<P>, thread: Pid) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };

    if inferior.vfork_windows.remove(&thread).is_some() {
        close_vfork_windows_if_empty(ctrl)?;
    }

    Ok(())
}
fn close_vfork_windows_if_empty<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if inferior.vfork_windows.is_empty() {
        reinstall_all_traps(&ctrl.ptrace, inferior)?;
    }

    Ok(())
}
/// Lifts all parent `0xCC` traps before resuming a vforking parent because the `vfork` child
/// shares the parent's `mm_struct` until `exec` or `_exit`.
pub(super) fn settle_vfork_windows<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<bool> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(false);
    };

    if inferior.vfork_windows.is_empty() {
        return Ok(false);
    }

    if inferior.vfork_windows.values().all(|window| window.resumed) {
        return Ok(true);
    }

    super::breakpoints::restore_active_breakpoints(ctrl)?;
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
        super::run_control::continue_thread(ctrl, parent)?;
    }

    Ok(true)
}
fn handle_vfork_during_detach<P: LinuxTraceOps>(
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
fn handle_clone_during_detach<P: LinuxTraceOps>(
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
pub(super) fn detach_inferior<P: LinuxTraceOps>(ctrl: &mut Controller<P>) {
    detach_inferior_reporting(ctrl, None);
}
pub(super) fn detach_inferior_reporting<P: LinuxTraceOps>(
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

    if let Err(reason) = super::runtime_agents::prepare_agents_for_detach(ctrl) {
        first_error.get_or_insert(Error::RuntimeAgent(reason));
    }
    if let Err(error) = super::watchpoints::disarm_for_detach(ctrl)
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
        super::watchpoints::publish_watchpoints_changed(ctrl);
    }

    super::modules::reset_runtime_modules(ctrl);
    ctrl.bump_revision();
    let _ = ctrl.events.send(DebuggerEvent::InferiorDetached {
        revision: ctrl.revision,
        process_id: process_id(inferior.tgid),
    });
    super::internal_stops::settle_pending_edits(ctrl, inferior.take_pending_edits());
    answer_overtaken_kill(kill);
    finish_shutdown(ctrl, first_error.map_or(Ok(()), Err));
}
pub(super) fn kill<P: LinuxTraceOps>(ctrl: &mut Controller<P>, reply: Reply<()>) {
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
pub(super) fn terminate<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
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
    let execution = super::run_control::begin_execution(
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
pub(super) fn kill_inferior<P: LinuxTraceOps>(ctrl: &Controller<P>) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };

    ctrl.ptrace.kill(inferior.tgid, Signal::SIGKILL)
}
pub(super) fn fail_inferior<P: LinuxTraceOps>(ctrl: &mut Controller<P>, error: Error) {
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
    fn fail(self, error: Error) {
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

pub(super) fn requested_pid(requested: ProcessId) -> Result<Pid> {
    i32::try_from(requested.get())
        .ok()
        .filter(|raw| *raw > 0)
        .map(Pid::from_raw)
        .ok_or(Error::InvalidProcessId(requested.get()))
}
