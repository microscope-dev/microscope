//! Native macOS arm64 [`MacosDebugBackend`] implementing `TargetRead`,
//! `ControlOps`, `ProcessDiscovery`, and `RuntimeEnvOps` on top of the shared
//! [`MacosTask`] and [`MachExceptionSession`] primitives.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;

use crate::arch::aarch64::{BREAKPOINT_OPCODE_BYTES, MDSCR_EL1_SS, find_exclusive_sequence_end};
use crate::arch::debug_registers;
use crate::arch::{FloatingRegisters, Registers, SavedTrap};
use crate::backend::{ControllerMessage, FileIdentity};
use crate::control::trap::{Lift, Trap};
use crate::control::{BreakpointOwner, BreakpointSite, TargetError, backend_error};
use crate::debug_info::{DebugFileSearch, DebugInfo};
use crate::inspect::allocate_stop_id;
use crate::inspect::memory::MemoryAccessError;
use crate::protocol::{LaunchOptions, StopId};
use crate::target::errno::TargetErrno;
use crate::target::events::{EVENT_STOP, SignalMetadata, SyscallInfo, WaitEvent};
use crate::target::signals::Signal;
use crate::target::tls::{self, TlsModule};
use crate::target::traits::{
    ControlOps, ModuleMapping, ProcessDiscovery, ProcessMappings, ProcessProgram, RuntimeEnvOps,
    TargetRead, Waiter, WaiterDriver,
};
use crate::{
    Error, LoadBias, ModuleImageId, ProcessId, Result, TargetDescription, ThreadId, VirtualAddress,
};

use super::debug_handler::{DebugExceptionHandler, ProcessState, WatchStep};
use super::debug_modules;
use super::dyld::{read_dyld_header_key, read_dyld_snapshot};
use super::exceptions::{
    MachExceptionSession, REPLY_HANDLED, clear_exception_ports, install_dual_mask_ports,
    restore_exception_ports,
};
use super::group::MacosGroupHub;
use super::sys::{self, ReceiveRight};
use super::task::{MacosTask, PreloadSpawn};
use super::threads;

#[derive(Clone, Default)]
pub struct MacosDebugBackend {
    state: Arc<Mutex<Option<ProcessState>>>,
    last_main_thread: Arc<Mutex<Option<(ProcessId, ThreadId)>>>,
    group_hub: Option<Arc<MacosGroupHub>>,
}

impl MacosDebugBackend {
    #[must_use]
    pub fn open() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn open_with_group(group_hub: Option<Arc<MacosGroupHub>>) -> Self {
        Self {
            state: Arc::new(Mutex::new(None)),
            last_main_thread: Arc::new(Mutex::new(None)),
            group_hub,
        }
    }

    /// Creates a live backend for a child process adopted from a preload
    /// handoff, already paused before `main()` inside `libmicroscope_preload.dylib`.
    pub fn from_adopted_handoff(
        task: MacosTask,
        group_hub: Option<Arc<MacosGroupHub>>,
    ) -> Result<(Self, ThreadId)> {
        let pid = task.pid();
        let task = Arc::new(task);
        let exc_port = ReceiveRight::allocate()
            .map_err(|e| Error::internal(format!("allocate Mach exception port failed: {e}")))?;
        let exc_send_right = exc_port.make_send_right().ok();
        let saved_exc_ports = install_dual_mask_ports(&task, &exc_port)?;
        // Direct children called `PT_TRACE_ME` inside `libmicroscope_preload.dylib`,
        // whereas grandchildren (`ppid != tracer_pid`) are not yet `P_TRACED`.
        let swallow_attach_sigstop = !sys::is_process_ptraced(pid)
            && i32::try_from(pid).is_ok_and(|pid_i32| sys::ptrace_attachexc(pid_i32).is_ok());
        let live = threads::list_threads(&task)?;
        let main_tid = live.first().map_or_else(
            || ThreadId::new(u64::from(pid)),
            |t| ThreadId::new(t.thread_id),
        );
        let mut thread_map = BTreeMap::new();
        for t in live {
            thread_map.insert(ThreadId::new(t.thread_id), (t.port, t.tsd_base, t.name));
        }
        let slide = read_dyld_snapshot(&task, false).map_or(0, |s| s.shared_cache_slide);
        let mut event_messages = BTreeMap::new();
        event_messages.insert(main_tid, VecDeque::from([main_tid.get().cast_signed()]));
        let mut siginfo = BTreeMap::new();
        siginfo.insert(
            main_tid,
            SignalMetadata {
                code: crate::target::events::SI_KERNEL,
                sender: None,
                fault_address: None,
            },
        );
        let state = ProcessState {
            pid,
            task,
            child: None,
            launched: true,
            initial_stop_seen: true,
            swallow_attach_sigstop,
            main_tid,
            saved_exc_ports: Some(saved_exc_ports),
            exc_port: Some(exc_port),
            exc_send_right,
            handoff_port: group_hub.as_ref().map(|h| Arc::clone(&h.handoff_port)),
            suspend: None,
            sibling_guards: BTreeMap::new(),
            threads: thread_map,
            unreported_threads: Vec::new(),
            held: BTreeMap::new(),
            stopped: BTreeSet::from([main_tid]),
            starting_threads: BTreeSet::new(),
            pending_clone_acks: BTreeMap::new(),
            siginfo,
            event_messages,
            stepping: BTreeMap::new(),
            last_step_pc: BTreeMap::new(),
            atomic_step: BTreeMap::new(),
            watch_step: BTreeMap::new(),
            debug_regs: BTreeMap::new(),
            installed_traps: BTreeMap::new(),
            dyld_mappings_cache: None,
            shared_cache_slide: slide,
            pending_forward_sig: BTreeMap::new(),
            forwarding_hw_fault: BTreeMap::new(),
            detached: false,
            polled_events: BTreeMap::new(),
            messages: None,
        };
        Ok((
            Self {
                state: Arc::new(Mutex::new(Some(state))),
                last_main_thread: Arc::new(Mutex::new(Some((
                    ProcessId::new(u64::from(pid)),
                    main_tid,
                )))),
                group_hub,
            },
            main_tid,
        ))
    }

    fn with_state<R>(&self, f: impl FnOnce(&ProcessState) -> Result<R>) -> Result<R> {
        let guard = self
            .state
            .lock()
            .map_err(|_| Error::internal("macOS backend state lock poisoned"))?;
        let res = f(guard.as_ref().ok_or(Error::NotRunning)?);
        drop(guard);
        res
    }

    fn with_state_mut<R>(&self, f: impl FnOnce(&mut ProcessState) -> Result<R>) -> Result<R> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| Error::internal("macOS backend state lock poisoned"))?;
        let res = f(guard.as_mut().ok_or(Error::NotRunning)?);
        drop(guard);
        res
    }

    fn ensure_attached_state(&self, pid: u32) -> Result<()> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| Error::internal("macOS backend state lock poisoned"))?;
        if guard.as_ref().is_some_and(|s| s.pid == pid) {
            return Ok(());
        }
        let task = Arc::new(MacosTask::attach_pid(pid)?);
        let exc_port = ReceiveRight::allocate()
            .map_err(|e| Error::internal(format!("allocate Mach exception port failed: {e}")))?;
        let exc_send_right = exc_port.make_send_right().ok();
        let saved_exc_ports = install_dual_mask_ports(&task, &exc_port)?;
        let pid_i32 = i32::try_from(pid).map_err(|_| Error::InvalidProcessId(u64::from(pid)))?;
        if let Err(err) = sys::ptrace_attachexc(pid_i32) {
            restore_exception_ports(&task, &saved_exc_ports);
            return Err(Error::internal(format!(
                "ptrace(PT_ATTACHEXC, {pid}) failed: {err}"
            )));
        }

        let live = threads::list_threads(&task)?;
        let main_tid = live.first().map_or_else(
            || ThreadId::new(u64::from(pid)),
            |t| ThreadId::new(t.thread_id),
        );
        let mut thread_map = BTreeMap::new();
        for t in live {
            thread_map.insert(ThreadId::new(t.thread_id), (t.port, t.tsd_base, t.name));
        }
        let slide = read_dyld_snapshot(&task, false).map_or(0, |s| s.shared_cache_slide);

        *guard = Some(ProcessState {
            pid,
            task,
            child: None,
            launched: false,
            initial_stop_seen: true,
            swallow_attach_sigstop: true,
            main_tid,
            saved_exc_ports: Some(saved_exc_ports),
            exc_port: Some(exc_port),
            exc_send_right,
            handoff_port: None,
            suspend: None,
            sibling_guards: BTreeMap::new(),
            threads: thread_map,
            unreported_threads: Vec::new(),
            held: BTreeMap::new(),
            stopped: BTreeSet::new(),
            starting_threads: BTreeSet::new(),
            pending_clone_acks: BTreeMap::new(),
            siginfo: BTreeMap::new(),
            event_messages: BTreeMap::new(),
            stepping: BTreeMap::new(),
            last_step_pc: BTreeMap::new(),
            atomic_step: BTreeMap::new(),
            watch_step: BTreeMap::new(),
            debug_regs: BTreeMap::new(),
            installed_traps: BTreeMap::new(),
            dyld_mappings_cache: None,
            shared_cache_slide: slide,
            pending_forward_sig: BTreeMap::new(),
            forwarding_hw_fault: BTreeMap::new(),
            detached: false,
            polled_events: BTreeMap::new(),
            messages: None,
        });
        drop(guard);
        Ok(())
    }
}

struct MachWaiterDriver {
    session: Option<MachExceptionSession>,
    state: Arc<Mutex<Option<ProcessState>>>,
    relay: Option<std::thread::JoinHandle<()>>,
    relay_done: Arc<std::sync::atomic::AtomicBool>,
}

impl WaiterDriver for MachWaiterDriver {
    fn failed(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(MachExceptionSession::failed)
    }

    fn stop_and_join(mut self: Box<Self>, serve: &mut dyn FnMut()) -> Result<()> {
        if let Some(session) = self.session.take() {
            session.stop_and_join();
        }
        if let Ok(mut guard) = self.state.lock()
            && let Some(st) = guard.as_mut()
        {
            st.messages = None;
        }
        if let Some(relay) = self.relay.take() {
            while !self.relay_done.load(std::sync::atomic::Ordering::Acquire) {
                serve();
                std::thread::yield_now();
            }
            let _ = relay.join();
        }
        Ok(())
    }
}

struct LiveTlsServices<'a> {
    backend: &'a MacosDebugBackend,
}

impl tls::ProcessServices for LiveTlsServices<'_> {
    fn read(&self, address: u64, output: &mut [u8]) -> bool {
        let Ok(guard) = self.backend.state.lock() else {
            return false;
        };
        let Some(st) = guard.as_ref() else {
            return false;
        };
        st.task.read_memory_exact(address, output).is_ok()
    }

    fn registers(&self, thread: ThreadId) -> Option<Registers> {
        self.backend.registers(thread).ok()
    }

    fn lookup_symbol(&self, _object: Option<&str>, _symbol: &str) -> Option<u64> {
        None
    }
}

impl TargetRead for MacosDebugBackend {
    fn target(&self) -> TargetDescription {
        TargetDescription::AARCH64_MACOS
    }

    fn target_thread_id(
        &self,
        _process: ProcessId,
        thread: ThreadId,
    ) -> Option<crate::runtime_model::TargetThreadId> {
        crate::runtime_model::TargetThreadId::new(thread.get())
    }

    fn target_process_id(
        &self,
        process: ProcessId,
        _main_thread: ThreadId,
    ) -> std::result::Result<crate::runtime_model::TargetProcessId, &'static str> {
        crate::runtime_model::TargetProcessId::new(process.get())
            .ok_or("the target process id is invalid")
    }

    fn read_word(&self, _thread: ThreadId, address: u64) -> Result<u64> {
        self.with_state(|st| {
            st.task
                .read_u64(address)
                .map_err(|_| backend_error(TargetError::System(TargetErrno::EIO)))
        })
    }

    fn read_memory_word(
        &self,
        _thread: ThreadId,
        address: u64,
    ) -> std::result::Result<u64, MemoryAccessError> {
        let task = {
            let guard = self
                .state
                .lock()
                .map_err(|_| MemoryAccessError::Fatal(Error::internal("state lock poisoned")))?;
            let Some(st) = guard.as_ref() else {
                return Err(MemoryAccessError::Fatal(backend_error(
                    TargetError::System(TargetErrno::ESRCH),
                )));
            };
            let t = Arc::clone(&st.task);
            drop(guard);
            t
        };
        let mut buf = [0_u8; 8];
        match task.read_memory(address, &mut buf) {
            Ok(8) => Ok(u64::from_le_bytes(buf)),
            Ok(n) if n > 0 => Err(MemoryAccessError::Partial {
                word: u64::from_le_bytes(buf),
                readable: n,
            }),
            _ => Err(MemoryAccessError::Inaccessible),
        }
    }

    fn read_block(&self, _thread: ThreadId, address: u64, size: usize) -> Option<Vec<u8>> {
        let task = {
            let guard = self.state.lock().ok()?;
            let t = Arc::clone(&guard.as_ref()?.task);
            drop(guard);
            t
        };
        let mut buf = vec![0_u8; size];
        let n = task.read_memory(address, &mut buf).ok()?;
        buf.truncate(n);
        Some(buf)
    }

    fn registers(&self, thread: ThreadId) -> Result<Registers> {
        self.with_state(|st| {
            if let Some(stop) = st.held.get(&thread)
                && let Some(inline) = &stop.exc.inline_state
            {
                return Ok(Registers::Aarch64(
                    inline.to_registers(st.thread_tsd(thread)),
                ));
            }
            let port = st.thread_port(thread)?;
            threads::read_registers(port)
        })
    }

    fn floating_registers(&self, thread: ThreadId) -> Result<FloatingRegisters> {
        self.with_state(|st| {
            let port = st.thread_port(thread)?;
            threads::read_floating_registers(port)
        })
    }

    fn tls_address(
        &self,
        thread: ThreadId,
        module: TlsModule,
        offset: u64,
    ) -> std::result::Result<VirtualAddress, Arc<str>> {
        let services = LiveTlsServices { backend: self };
        tls::tls_address(&services, thread, module, offset)
    }
}

impl ControlOps for MacosDebugBackend {
    fn signal_ignored(&self, process: ProcessId, _thread: ThreadId, signal: Signal) -> bool {
        let Ok(pid) = u32::try_from(process.get()) else {
            return false;
        };
        let Some(shift) = signal
            .number()
            .checked_sub(1)
            .and_then(|n| u32::try_from(n).ok())
        else {
            return false;
        };
        let Some(bit) = 1_u32.checked_shl(shift) else {
            return false;
        };
        super::sys::process_sigignore(pid).is_some_and(|mask| mask & bit != 0)
    }

    fn seize(&self, process: ProcessId, _thread: ThreadId, _exit_kill: bool) -> Result<bool> {
        let pid =
            u32::try_from(process.get()).map_err(|_| Error::InvalidProcessId(process.get()))?;
        if self
            .state
            .lock()
            .ok()
            .is_none_or(|g| g.as_ref().is_none_or(|s| s.pid != pid))
        {
            self.ensure_attached_state(pid)?;
        }
        Ok(true)
    }

    fn interrupt(&self, thread: ThreadId) -> Result<bool> {
        self.with_state_mut(|st| {
            let stop = WaitEvent::PtraceEvent(thread, Signal::SIGTRAP, EVENT_STOP);
            Ok(st.request_thread_stop(thread, stop))
        })
    }

    fn detach(&self, _thread: ThreadId, signal: Option<Signal>) -> Result<bool> {
        let mut guard = self
            .state
            .lock()
            .map_err(|_| Error::internal("macOS backend state lock poisoned"))?;
        let Some(st) = guard.as_mut() else {
            return Ok(false);
        };
        if st.detached {
            return Ok(true);
        }
        st.detached = true;

        // 1. Restore any in-flight atomic step-over temporary breakpoint.
        let atomic = std::mem::take(&mut st.atomic_step);
        for (_, (addr, orig)) in atomic {
            let _ = st.task.patch_instructions(&[(addr, &orig)]);
        }
        let watch_steps = std::mem::take(&mut st.watch_step);
        for (_, step) in watch_steps {
            if let WatchStep::Atomic {
                temp_addr,
                orig_bytes,
                ..
            } = step
            {
                let _ = st.task.patch_instructions(&[(temp_addr, &orig_bytes)]);
            }
        }

        // 2. Clear all hardware breakpoints/watchpoints on every thread + task.
        st.clear_all_debug_state();

        // 3. Ensure target is at a BSD signal stop before `ptrace(PT_DETACH)`,
        //    since XNU returns EBUSY if PT_DETACH is invoked at a Mach exception stop.
        let pid_i32 = i32::try_from(st.pid).unwrap_or(0);
        let at_bsd_stop = st.held.values().any(|h| h.is_bsd_signal);
        let forward_sig = signal.map_or(0, Signal::number);

        if let Some(saved) = st.saved_exc_ports.take() {
            restore_exception_ports(&st.task, &saved);
        }

        st.sibling_guards.clear();
        if !at_bsd_stop {
            // Send SIGSTOP so XNU enters a BSD signal stop after we reply to held Mach traps.
            let _ = sys::kill_process(pid_i32, Signal::MACOS_SIGSTOP.number());
        }

        let held = std::mem::take(&mut st.held);
        for (_, stop) in held {
            let bsd = stop.is_bsd_signal.then_some((pid_i32, forward_sig));
            let _ = stop.exc.reply(REPLY_HANDLED, None, bsd);
        }

        let _ = st.task.release_preload();
        st.suspend = None;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(50);
        loop {
            match sys::ptrace_detach(pid_i32, forward_sig) {
                Err(err)
                    if !at_bsd_stop
                        && err.raw_os_error() == Some(16) // EBUSY while XNU transitions into BSD SIGSTOP
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::yield_now();
                }
                Ok(()) | Err(_) => break,
            }
        }
        let _ = sys::kill_process(pid_i32, Signal::MACOS_SIGCONT.number());
        drop(guard);
        Ok(true)
    }

    fn kill(&self, process: ProcessId, signal: Signal) -> Result<()> {
        let pid =
            i32::try_from(process.get()).map_err(|_| Error::InvalidProcessId(process.get()))?;
        if signal != Signal::SIGKILL {
            // For catchable signals like `SIGTERM` (`DebuggerHandle::terminate`), leave
            // `st.held` and `st.suspend` intact so `Controller` repairs any active `brk #0`
            // trap via `begin_execution` before resuming.
            let _ = sys::kill_process(pid, signal.number());
            return Ok(());
        }

        // For `SIGKILL`:
        // 1. Queue `SIGKILL` in the kernel FIRST while threads remain held/suspended so
        //    `AST_BSD` terminates every thread before returning to EL0 user instructions.
        // 2. Clear task exception ports to `MACH_PORT_NULL` instead of restoring
        //    `saved_exc_ports` (`ReportCrash`), preventing any residual `brk #0` trap
        //    from blocking inside a `ReportCrash` Mach exception RPC.
        // 3. Release held Mach exception RPCs and `task_suspend2` so `exit1()` completes.
        let _ = sys::kill_process(pid, signal.number());
        let mut detach_after_sigkill = false;
        if let Ok(mut guard) = self.state.lock()
            && let Some(st) = guard.as_mut()
        {
            clear_exception_ports(&st.task);
            detach_after_sigkill = !st.launched && !st.detached;
            if detach_after_sigkill {
                st.detached = true;
            }
            st.sibling_guards.clear();
            let held = std::mem::take(&mut st.held);
            for (_, stop) in held {
                let bsd = stop.is_bsd_signal.then_some((pid, signal.number()));
                let _ = stop.exc.reply(REPLY_HANDLED, None, bsd);
            }
            let _ = st.task.release_preload();
            st.suspend = None;
        }
        if detach_after_sigkill {
            let _ = sys::ptrace_detach(pid, 0);
        }
        Ok(())
    }

    fn reap(&self, process: ProcessId) -> Result<()> {
        let should_waitpid = if let Ok(mut guard) = self.state.lock()
            && let Some(st) = guard.as_mut()
        {
            if let Some(mut child) = st.child.take() {
                let _ = child.wait();
                return Ok(());
            }
            st.launched
        } else {
            true
        };
        if should_waitpid && let Ok(pid) = i32::try_from(process.get()) {
            let _ = sys::waitpid_status(pid, true);
        }
        Ok(())
    }

    fn wait_status(&self, thread: ThreadId) -> std::result::Result<WaitEvent, TargetErrno> {
        if let Ok(mut guard) = self.state.lock()
            && let Some(st) = guard.as_mut()
            && let Some(ev) = st
                .polled_events
                .get_mut(&thread)
                .and_then(VecDeque::pop_front)
        {
            return Ok(ev);
        }
        Ok(WaitEvent::Stopped(thread, Signal::MACOS_SIGSTOP))
    }

    fn poll_status(&self, thread: ThreadId) -> Option<WaitEvent> {
        let mut guard = self.state.lock().ok()?;
        let ev = guard.as_mut()?.polled_events.get_mut(&thread)?.pop_front();
        drop(guard);
        ev
    }

    fn write_word(&self, _thread: ThreadId, address: u64, value: u64) -> Result<()> {
        self.with_state(|st| {
            st.task
                .write_memory(address, &value.to_le_bytes())
                .map_err(|_| backend_error(TargetError::System(TargetErrno::EIO)))
        })
    }

    fn continue_execution(&self, thread: ThreadId, signal: Option<Signal>) -> Result<()> {
        self.with_state_mut(|st| {
            st.stepping.remove(&thread);
            let _ = st.arm_thread_debug_state(thread, false);
            if let Some(sig) = signal {
                st.pending_forward_sig.insert(thread, sig.number());
            } else {
                st.pending_forward_sig.remove(&thread);
            }
            st.maybe_resume_target(thread, false);
            Ok(())
        })
    }

    fn continue_during_shutdown(&self, thread: ThreadId) -> Result<()> {
        self.continue_execution(thread, None)
    }

    fn step(&self, thread: ThreadId, signal: Option<Signal>) -> Result<()> {
        self.with_state_mut(|st| {
            if let Some(sig) = signal {
                st.pending_forward_sig.insert(thread, sig.number());
            } else {
                st.pending_forward_sig.remove(&thread);
            }

            // Read current PC to detect arm64 `ldxr`..`stxr` exclusive sequences.
            let pc = if let Some(stop) = st.held.get(&thread)
                && let Some(inline) = &stop.exc.inline_state
            {
                inline.pc
            } else {
                let port = st.thread_port(thread)?;
                threads::read_registers(port)?.program_counter().get()
            };

            let mut insn_bytes = [0_u8; 64];
            if st
                .task
                .read_memory(pc, &mut insn_bytes)
                .is_ok_and(|n| n >= 8)
            {
                let words: Vec<u32> = insn_bytes
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|c| u32::from_le_bytes(*c))
                    .collect();
                if let Some(end_pc) = find_exclusive_sequence_end(pc, &words)
                    && let Ok(orig) = st.task.read_u32(end_pc)
                {
                    st.task
                        .patch_instructions(&[(end_pc, &BREAKPOINT_OPCODE_BYTES)])?;
                    st.atomic_step.insert(thread, (end_pc, orig.to_le_bytes()));
                    st.stepping.insert(thread, pc);
                    st.arm_thread_debug_state(thread, false)?;
                    st.maybe_resume_target(thread, true);
                    return Ok(());
                }
            }

            st.stepping.insert(thread, pc);
            st.arm_thread_debug_state(thread, true)?;
            st.maybe_resume_target(thread, true);
            Ok(())
        })
    }

    fn continue_to_syscall(&self, thread: ThreadId, signal: Option<Signal>) -> Result<()> {
        self.continue_execution(thread, signal)
    }

    fn syscall_info(&self, _thread: ThreadId) -> std::result::Result<SyscallInfo, TargetErrno> {
        Err(TargetErrno::EIO)
    }

    fn set_registers(&self, thread: ThreadId, registers: Registers) -> Result<()> {
        self.with_state_mut(|st| {
            if let Some(stop) = st.held.get_mut(&thread)
                && let Some(arm) = registers.as_aarch64()
                && stop.exc.inline_state.is_some()
            {
                stop.exc.inline_state = Some(super::wire::ArmThreadState64::from_registers(arm));
            }
            let port = st.thread_port(thread)?;
            threads::write_registers(port, &registers)
        })
    }

    fn set_options(&self, _thread: ThreadId, _exit_kill: bool) -> Result<()> {
        Ok(())
    }

    fn event_message(&self, thread: ThreadId) -> Result<i64> {
        self.with_state_mut(|st| {
            st.event_messages
                .get_mut(&thread)
                .and_then(VecDeque::pop_front)
                .ok_or_else(|| backend_error(TargetError::System(TargetErrno::EIO)))
        })
    }

    fn signal_metadata(
        &self,
        thread: ThreadId,
    ) -> std::result::Result<SignalMetadata, TargetErrno> {
        let guard = self.state.lock().map_err(|_| TargetErrno::EIO)?;
        let res = guard
            .as_ref()
            .ok_or(TargetErrno::ESRCH)?
            .siginfo
            .get(&thread)
            .copied()
            .ok_or(TargetErrno::EINVAL);
        drop(guard);
        res
    }

    fn request_stop(&self, _process: ProcessId, thread: ThreadId) -> Result<()> {
        self.with_state_mut(|st| {
            let stop = WaitEvent::Stopped(thread, Signal::MACOS_SIGSTOP);
            if st.request_thread_stop(thread, stop) {
                Ok(())
            } else {
                Err(backend_error(TargetError::System(TargetErrno::ESRCH)))
            }
        })
    }

    fn executable(&self, _thread: ThreadId, address: VirtualAddress) -> Result<bool> {
        self.with_state(|st| st.task.is_executable(address.get()))
    }

    fn read_debug_register(
        &self,
        thread: ThreadId,
        index: usize,
    ) -> std::result::Result<u64, TargetErrno> {
        let default_val = if index == debug_registers::STATUS_REGISTER {
            debug_registers::STATUS_IDLE
        } else {
            0
        };
        let guard = self.state.lock().map_err(|_| TargetErrno::EIO)?;
        let st = guard.as_ref().ok_or(TargetErrno::ESRCH)?;
        if !st.threads.contains_key(&thread) {
            return Err(TargetErrno::ESRCH);
        }
        let val = st
            .debug_regs
            .get(&thread)
            .and_then(|s| s.raw.get(index).copied())
            .unwrap_or(default_val);
        drop(guard);
        Ok(val)
    }

    fn write_debug_register(
        &self,
        thread: ThreadId,
        index: usize,
        value: u64,
    ) -> std::result::Result<(), TargetErrno> {
        let mut guard = self.state.lock().map_err(|_| TargetErrno::EIO)?;
        let st = guard.as_mut().ok_or(TargetErrno::ESRCH)?;
        if !st.threads.contains_key(&thread) {
            return Err(TargetErrno::ESRCH);
        }
        let shadow = st.debug_regs.entry(thread).or_default();
        shadow.write(index, value);
        if index == debug_registers::CONTROL_REGISTER {
            let arm = shadow.arm;
            let stepping = st.stepping.contains_key(&thread);
            let mut thread_arm = arm;
            if stepping {
                thread_arm.mdscr_el1 |= MDSCR_EL1_SS;
            }
            if let Some((port, _, _)) = st.threads.get(&thread) {
                sys::thread_set_debug_state64(port, &thread_arm).map_err(|_| TargetErrno::EIO)?;
            }
            // Mirror watchpoints to task-level state so newly created threads inherit them.
            let _ = st.task.with_port(|t| sys::task_set_debug_state64(t, &arm));
        }
        drop(guard);
        Ok(())
    }

    fn install_breakpoint(
        &self,
        _thread: ThreadId,
        sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
        address: VirtualAddress,
        owner: BreakpointOwner,
    ) -> Result<()> {
        if let Some(site) = sites.get_mut(&address) {
            site.owners.insert(owner);
            return Ok(());
        }
        self.with_state_mut(|st| {
            let orig = st
                .task
                .read_u32(address.get())
                .map_err(|_| backend_error(TargetError::System(TargetErrno::EIO)))?;
            st.task
                .patch_instructions(&[(address.get(), &BREAKPOINT_OPCODE_BYTES)])?;
            let saved_bytes = orig.to_le_bytes();
            st.installed_traps.insert(address.get(), saved_bytes);
            sites.insert(
                address,
                BreakpointSite {
                    saved: SavedTrap::from_bytes_4(saved_bytes),
                    trap: Trap::Installed,
                    owners: BTreeSet::from([owner]),
                },
            );
            Ok(())
        })
    }

    fn lift_breakpoint(
        &self,
        _thread: ThreadId,
        sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
        address: VirtualAddress,
        lift: Lift,
    ) -> Result<()> {
        self.with_state_mut(|st| {
            let site = sites
                .get_mut(&address)
                .ok_or_else(|| Error::internal("lift unknown breakpoint site"))?;
            st.task
                .patch_instructions(&[(address.get(), site.saved.as_slice())])?;
            st.installed_traps.remove(&address.get());
            site.trap = Trap::Lifted(lift);
            Ok(())
        })
    }

    fn reinstall_breakpoint(
        &self,
        _thread: ThreadId,
        sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
        address: VirtualAddress,
    ) -> Result<()> {
        self.with_state_mut(|st| {
            let site = sites
                .get_mut(&address)
                .ok_or_else(|| Error::internal("reinstall unknown breakpoint site"))?;
            st.task
                .patch_instructions(&[(address.get(), &BREAKPOINT_OPCODE_BYTES)])?;
            if let Ok(saved_bytes) = <[u8; 4]>::try_from(site.saved.as_slice()) {
                st.installed_traps.insert(address.get(), saved_bytes);
            }
            site.trap = Trap::Installed;
            Ok(())
        })
    }

    fn remove_breakpoint(
        &self,
        _thread: ThreadId,
        sites: &mut BTreeMap<VirtualAddress, BreakpointSite>,
        address: VirtualAddress,
    ) -> Result<BreakpointSite> {
        self.with_state_mut(|st| {
            let site = sites
                .remove(&address)
                .ok_or_else(|| Error::internal("remove unknown breakpoint site"))?;
            if site.trap == Trap::Installed {
                st.task
                    .patch_instructions(&[(address.get(), site.saved.as_slice())])?;
            }
            st.installed_traps.remove(&address.get());
            Ok(site)
        })
    }

    fn restore_trap_bytes(
        &self,
        _thread: ThreadId,
        address: VirtualAddress,
        original: SavedTrap,
    ) -> Result<()> {
        self.with_state(|st| {
            if st.task.read_u32(address.get()).ok()
                == Some(u32::from_le_bytes(BREAKPOINT_OPCODE_BYTES))
            {
                st.task
                    .patch_instructions(&[(address.get(), original.as_slice())])?;
            }
            Ok(())
        })
    }
}

impl ProcessDiscovery for MacosDebugBackend {
    fn spawn(&self, executable: &Path, options: LaunchOptions) -> Result<ProcessId> {
        let (handoff_port, release_others) = if let Some(ref hub) = self.group_hub {
            (Arc::clone(&hub.handoff_port), false)
        } else {
            (
                Arc::new(ReceiveRight::allocate_handoff().map_err(|e| {
                    Error::internal(format!("allocate preload handoff port failed: {e}"))
                })?),
                true,
            )
        };
        let tracer_ppid = std::process::id().to_string();
        let PreloadSpawn {
            child,
            task,
            other_handoffs,
        } = MacosTask::spawn_with_preload(
            executable,
            options,
            &handoff_port,
            &[("MICROSCOPE_PRELOAD_TRACE_PPID", &tracer_ppid)],
            release_others,
        )?;
        if let Some(ref hub) = self.group_hub {
            for (h, tp, rp) in other_handoffs {
                hub.handle_handoff(h, tp, rp);
            }
        }
        let pid = task.pid();
        let task = Arc::new(task);

        let exc_port = ReceiveRight::allocate()
            .map_err(|e| Error::internal(format!("allocate Mach exception port failed: {e}")))?;
        let exc_send_right = exc_port.make_send_right().ok();
        let saved_exc_ports = install_dual_mask_ports(&task, &exc_port)?;

        let live = threads::list_threads(&task)?;
        let main_tid = live.first().map_or_else(
            || ThreadId::new(u64::from(pid)),
            |t| ThreadId::new(t.thread_id),
        );
        let mut thread_map = BTreeMap::new();
        for t in live {
            thread_map.insert(ThreadId::new(t.thread_id), (t.port, t.tsd_base, t.name));
        }
        let slide = read_dyld_snapshot(&task, false).map_or(0, |s| s.shared_cache_slide);

        {
            let mut guard = self
                .state
                .lock()
                .map_err(|_| Error::internal("macOS backend state lock poisoned"))?;
            *guard = Some(ProcessState {
                pid,
                task: Arc::clone(&task),
                child: Some(child),
                launched: true,
                initial_stop_seen: false,
                swallow_attach_sigstop: false,
                main_tid,
                saved_exc_ports: Some(saved_exc_ports),
                exc_port: Some(exc_port),
                exc_send_right,
                handoff_port: Some(handoff_port),
                suspend: None,
                sibling_guards: BTreeMap::new(),
                threads: thread_map,
                unreported_threads: Vec::new(),
                held: BTreeMap::new(),
                stopped: BTreeSet::new(),
                starting_threads: BTreeSet::new(),
                pending_clone_acks: BTreeMap::new(),
                siginfo: BTreeMap::new(),
                event_messages: BTreeMap::new(),
                stepping: BTreeMap::new(),
                last_step_pc: BTreeMap::new(),
                atomic_step: BTreeMap::new(),
                watch_step: BTreeMap::new(),
                debug_regs: BTreeMap::new(),
                installed_traps: BTreeMap::new(),
                dyld_mappings_cache: None,
                shared_cache_slide: slide,
                pending_forward_sig: BTreeMap::new(),
                forwarding_hw_fault: BTreeMap::new(),
                detached: false,
                polled_events: BTreeMap::new(),
                messages: None,
            });
        }

        // Release preload constructor barrier so child hits initial SIGSTOP.
        task.release_preload_with_stop()?;
        Ok(ProcessId::new(u64::from(pid)))
    }

    fn spawn_waiter(
        &self,
        process: ProcessId,
        messages: mpsc::Sender<ControllerMessage>,
    ) -> Result<Waiter> {
        let pid =
            u32::try_from(process.get()).map_err(|_| Error::InvalidProcessId(process.get()))?;
        self.ensure_attached_state(pid)?;
        let (wait_tx, wait_rx) = std::sync::mpsc::channel::<WaitEvent>();
        let relay_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let relay_done_flag = Arc::clone(&relay_done);
        let relay = std::thread::Builder::new()
            .name(format!("microscope-wait-relay-{pid}"))
            .spawn(move || {
                while let Ok(ev) = wait_rx.recv() {
                    if messages.blocking_send(ControllerMessage::Wait(ev)).is_err() {
                        break;
                    }
                }
                relay_done_flag.store(true, std::sync::atomic::Ordering::Release);
            })
            .map_err(|e| Error::internal(format!("failed to spawn wait relay thread: {e}")))?;

        let (task, exc_port, handoff_port, reap_waitpid) = self.with_state_mut(|st| {
            st.messages = Some(wait_tx.clone());
            let exc_port = st
                .exc_port
                .take()
                .ok_or_else(|| Error::internal("Mach exception port already consumed"))?;
            Ok((
                Arc::clone(&st.task),
                exc_port,
                st.handoff_port.clone(),
                st.launched,
            ))
        })?;
        if let Some(ref hub) = self.group_hub {
            hub.register_member(pid, Arc::clone(&self.state));
        }
        let handler = DebugExceptionHandler {
            state: Arc::clone(&self.state),
            messages: wait_tx,
            tracer_pid: i32::try_from(std::process::id()).unwrap_or(0),
            group_hub: self.group_hub.clone(),
        };
        let session = if reap_waitpid {
            MachExceptionSession::spawn(task, exc_port, handoff_port, handler)?
        } else {
            MachExceptionSession::spawn_non_reaping(task, exc_port, handoff_port, handler)?
        };
        Ok(Waiter::new(Box::new(MachWaiterDriver {
            session: Some(session),
            state: Arc::clone(&self.state),
            relay: Some(relay),
            relay_done,
        })))
    }

    fn process_threads(&self, process: ProcessId) -> Result<Vec<ThreadId>> {
        let pid =
            u32::try_from(process.get()).map_err(|_| Error::InvalidProcessId(process.get()))?;
        if sys::process_exited(pid) {
            return Err(Error::NotRunning);
        }
        self.ensure_attached_state(pid)?;
        self.with_state_mut(|st| {
            let _ = st.refresh_threads_locked();
            if st.threads.is_empty() {
                return Err(Error::NotRunning);
            }
            Ok(st.threads.keys().copied().collect())
        })
    }

    fn main_thread(&self, process: ProcessId) -> ThreadId {
        if let Ok(guard) = self.state.lock()
            && let Some(st) = guard.as_ref()
            && u64::from(st.pid) == process.get()
        {
            return st.main_tid;
        }
        if let Ok(pid) = u32::try_from(process.get())
            && let Some(&first) = sys::process_threads(pid).first()
        {
            let tid = ThreadId::new(first);
            if let Ok(mut last) = self.last_main_thread.lock() {
                *last = Some((process, tid));
            }
            return tid;
        }
        ThreadId::new(process.get())
    }

    fn traced_children(&self, _process: ProcessId, _thread: ThreadId) -> Vec<ThreadId> {
        Vec::new()
    }

    fn thread_name(&self, _process: ProcessId, thread: ThreadId) -> Option<Arc<str>> {
        let guard = self.state.lock().ok()?;
        let name = guard
            .as_ref()?
            .threads
            .get(&thread)
            .and_then(|(_, _, name)| name.as_deref().map(Arc::from));
        drop(guard);
        name
    }

    fn thread_group_id(&self, thread: ThreadId) -> Result<ProcessId> {
        if let Ok(guard) = self.state.lock()
            && let Some(st) = guard.as_ref()
            && (st.threads.contains_key(&thread) || u64::from(st.pid) == thread.get())
        {
            return Ok(ProcessId::new(u64::from(st.pid)));
        }
        if let Ok(guard) = self.last_main_thread.lock()
            && let Some((proc, main)) = *guard
            && main == thread
        {
            return Ok(proc);
        }
        Ok(ProcessId::new(thread.get()))
    }

    fn process_start_time(&self, process: ProcessId) -> Option<u64> {
        i32::try_from(process.get())
            .ok()
            .and_then(sys::process_start_time)
    }

    fn tracer_process(&self) -> i32 {
        i32::try_from(std::process::id()).unwrap_or(0)
    }

    fn allocate_stop_id(&self) -> Result<StopId> {
        allocate_stop_id()
    }

    fn identify_module(&self, mapping: &ModuleMapping) -> Option<(PathBuf, LoadBias)> {
        let slide = self
            .state
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.shared_cache_slide))
            .unwrap_or(0);
        Some(debug_modules::identify_macho_module(mapping, slide))
    }

    fn load_modules(
        &self,
        modules: &[(PathBuf, ModuleImageId)],
        search: &DebugFileSearch,
    ) -> Vec<Result<DebugInfo>> {
        debug_modules::load_macho_modules(modules, search)
    }

    fn load_bias(
        &self,
        _process: ProcessId,
        executable: &Path,
        image_base: u64,
        _identity: FileIdentity,
    ) -> Result<LoadBias> {
        self.with_state(|st| {
            debug_modules::main_executable_load_bias(&st.task, executable, image_base)
        })
    }

    fn module_mappings(&self, _thread: ThreadId) -> Result<ProcessMappings> {
        self.with_state_mut(|st| {
            let key = read_dyld_header_key(&st.task)?;
            let mut mappings = if let (Some(k), Some((cached_k, cached_maps))) =
                (key, &st.dyld_mappings_cache)
                && *cached_k == k
            {
                cached_maps.clone()
            } else {
                let snap = read_dyld_snapshot(&st.task, false)?;
                st.shared_cache_slide = snap.shared_cache_slide;
                let m = debug_modules::dyld_to_process_mappings(&snap);
                if let Some(k) = key {
                    st.dyld_mappings_cache = Some((k, m.clone()));
                }
                m
            };
            mappings.anonymous_code =
                debug_modules::anonymous_code_mappings(&st.task, &mappings.files);
            Ok(mappings)
        })
    }

    fn loader_hook_address(&self, _process: ProcessId) -> Option<VirtualAddress> {
        let task = {
            let guard = self.state.lock().ok()?;
            Arc::clone(&guard.as_ref()?.task)
        };
        debug_modules::dyld_notifier_address(&task)
    }

    fn process_program(&self, process: ProcessId) -> Result<ProcessProgram> {
        let pid =
            u32::try_from(process.get()).map_err(|_| Error::InvalidProcessId(process.get()))?;
        debug_modules::read_process_program(pid)
    }
}

impl RuntimeEnvOps for MacosDebugBackend {
    fn agent_files(
        &self,
        _process: ProcessId,
        library: &[u8],
    ) -> std::result::Result<Box<dyn crate::target::traits::AgentFiles>, Arc<str>> {
        super::agent_files::create(library)
    }

    fn python_launch(
        &self,
        executable: &Path,
        environment: &mut Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
        follows: bool,
    ) -> std::result::Result<Option<crate::control::python_launch::PythonLaunch>, Arc<str>> {
        crate::control::python_launch::PythonLaunch::prepare(executable, environment, follows)
    }

    fn node_launch(
        &self,
        executable: &Path,
        environment: &mut Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
        follows: bool,
        _tracer: u32,
    ) -> std::result::Result<Option<crate::control::node_launch::NodeLaunch>, Arc<str>> {
        crate::control::node_launch::NodeLaunch::prepare(
            executable,
            environment,
            follows,
            std::process::id(),
        )
    }

    fn loopback_listeners(
        &self,
        process: ProcessId,
    ) -> std::result::Result<Vec<std::net::SocketAddr>, Arc<str>> {
        crate::backend::loopback_listeners(process)
    }

    fn python_join(
        &self,
        executable: &Path,
        process: ProcessId,
    ) -> std::result::Result<Option<crate::control::python_launch::PythonLaunch>, Arc<str>> {
        crate::control::python_launch::PythonLaunch::join(executable, process)
    }
}
