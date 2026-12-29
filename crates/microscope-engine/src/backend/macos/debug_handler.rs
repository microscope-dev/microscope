//! Native macOS arm64 [`MacosDebugBackend`] implementing `TargetRead`,
//! `ControlOps`, `ProcessDiscovery`, and `RuntimeEnvOps` on top of the shared
//! [`MacosTask`] and [`MachExceptionSession`] primitives.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::process::Child;
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex};

use crate::arch::aarch64::{
    BREAKPOINT_OPCODE_BYTES, MDSCR_EL1_SS, encode_watchpoint, find_watchpoint_exclusive_end,
};
use crate::arch::debug_registers;
use crate::control::{TargetError, backend_error};
use crate::target::errno::TargetErrno;
use crate::target::events::{
    EVENT_CLONE, EVENT_EXEC, EVENT_STOP, SI_KERNEL, SI_TKILL, SI_USER, SignalMetadata,
    TRAP_HARDWARE_BREAKPOINT, TRAP_TRACE, WaitEvent,
};
use crate::target::signals::Signal;
use crate::{Result, TargetOs, ThreadId};

use super::dyld::DyldHeaderKey;
use super::exceptions::{
    EXC_DEFAULT_BEHAVIOR, ExcDisposition, ExceptionHandler, PendingException, ProcessExit,
    REPLY_HANDLED, REPLY_NOT_HANDLED, THREAD_STATE_NONE, drain_pending_exceptions,
    install_dual_mask_send_right, restore_exception_ports,
};
use super::group::MacosGroupHub;
use super::sys::{
    self, ArmDebugState64, ReceiveRight, SavedExceptionPorts, SendOnceRight, SendRight,
    SuspendToken, ThreadSuspendGuard,
};
use super::task::MacosTask;
use super::threads;
use super::wire::{
    EXC_ARITHMETIC, EXC_BAD_ACCESS, EXC_BAD_INSTRUCTION, EXC_BREAKPOINT, EXC_CRASH,
    EXC_SOFT_SIGNAL, EXC_SOFTWARE, PreloadHandoff, encode_preload_go_ahead,
};

const WATCH_SUBCODE_EXC: i64 = 2;
const WATCH_SUBCODE_ARM: i64 = 0x102;

pub(super) struct HeldStop {
    pub(super) exc: PendingException,
    pub(super) is_bsd_signal: bool,
}

pub(super) enum WatchStep {
    SingleStep {
        fault_address: u64,
    },
    Atomic {
        temp_addr: u64,
        orig_bytes: [u8; 4],
        fault_address: u64,
    },
}

#[derive(Default)]
pub(super) struct DebugRegShadow {
    /// Cached portable DR0..DR3 + DR7 values so `verify_watchpoints` passes cleanly.
    pub(super) raw: [u64; 8],
    /// Materialized arm64 `ARM_DEBUG_STATE64` watchpoint registers.
    pub(super) arm: ArmDebugState64,
}

impl DebugRegShadow {
    pub(super) fn write(&mut self, index: usize, value: u64) {
        if let Some(slot) = self.raw.get_mut(index) {
            *slot = value;
        }
        self.rebuild_arm();
    }

    fn rebuild_arm(&mut self) {
        let dr7 = self.raw[debug_registers::CONTROL_REGISTER];
        self.arm.wvr = [0; 16];
        self.arm.wcr = [0; 16];
        for slot in 0..4 {
            let enabled = ((dr7 >> (2 * slot)) & 1) != 0;
            if !enabled {
                continue;
            }
            let fields = (dr7 >> (16 + 4 * slot)) & 0xf;
            let rw = fields & 0x3;
            let len_bits = (fields >> 2) & 0x3;
            let byte_len: u64 = match len_bits {
                0b00 => 1,
                0b01 => 2,
                0b11 => 4,
                _ => 8,
            };
            let read = rw == 0b11;
            let write = rw == 0b01 || rw == 0b11;
            let addr = self.raw.get(slot).copied().unwrap_or(0);
            if let Some((wvr, wcr)) = encode_watchpoint(addr, byte_len, read, write)
                && let (Some(wvr_slot), Some(wcr_slot)) =
                    (self.arm.wvr.get_mut(slot), self.arm.wcr.get_mut(slot))
            {
                *wvr_slot = wvr;
                *wcr_slot = wcr;
            }
        }
    }
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "tracks independent BSD attach, preload launch, initial stop, and detach lifecycle flags"
)]
pub(super) struct ProcessState {
    pub(super) pid: u32,
    pub(super) task: Arc<MacosTask>,
    pub(super) child: Option<Child>,
    pub(super) launched: bool,
    pub(super) initial_stop_seen: bool,
    pub(super) swallow_attach_sigstop: bool,
    pub(super) main_tid: ThreadId,
    pub(super) saved_exc_ports: Option<SavedExceptionPorts>,
    pub(super) exc_port: Option<ReceiveRight>,
    pub(super) exc_send_right: Option<SendRight>,
    pub(super) handoff_port: Option<Arc<ReceiveRight>>,
    /// Active task-wide `task_suspend2` token while target is stopped.
    pub(super) suspend: Option<SuspendToken>,
    /// Transient `thread_suspend` guards held on still-stopped siblings during a
    /// single-thread resume/step.
    pub(super) sibling_guards: BTreeMap<ThreadId, ThreadSuspendGuard>,
    /// Known live threads: `ThreadId` -> `(SendRight, tsd_base, name)`.
    pub(super) threads: BTreeMap<ThreadId, (SendRight, u64, Option<String>)>,
    /// Threads that a stop found but has not reported yet.
    pub(super) unreported_threads: Vec<ThreadId>,
    /// Held Mach exceptions waiting for `continue_execution`/`step`/`detach`.
    pub(super) held: BTreeMap<ThreadId, HeldStop>,
    /// Threads currently considered stopped by `Controller`.
    pub(super) stopped: BTreeSet<ThreadId>,
    /// Newly discovered Darwin threads whose synthetic birth `SIGSTOP` is in
    /// flight to `Controller`; resuming them must not touch `stopped`/`suspend`.
    /// Newly discovered Darwin threads whose synthetic `EVENT_CLONE` + `SIGSTOP`
    /// resume ack should not drop `SuspendToken`.
    pub(super) starting_threads: BTreeSet<ThreadId>,
    /// Synthetic `EVENT_CLONE` acks queued on `anchor` (`main_tid`) so
    /// `Controller`'s `continue_execution(anchor)` after each synthetic clone
    /// event does not prematurely reply to `anchor`'s real held exception.
    pub(super) pending_clone_acks: BTreeMap<ThreadId, usize>,
    /// Last `SignalMetadata` delivered to `Controller` for each thread.
    pub(super) siginfo: BTreeMap<ThreadId, SignalMetadata>,
    /// Stops of threads that have reported one already. As under ptrace, a
    /// thread has one stop at a time, and reports the next when it goes on.
    pub(super) late_stops: BTreeMap<ThreadId, VecDeque<(WaitEvent, SignalMetadata)>>,
    /// Queued `event_message` values (e.g. `EVENT_CLONE` new thread IDs).
    pub(super) event_messages: BTreeMap<ThreadId, VecDeque<i64>>,
    /// Threads currently executing a hardware single-step (`MDSCR_EL1.SS`).
    pub(super) stepping: BTreeMap<ThreadId, u64>,
    /// Last PC where a thread completed a single-step (for spurious trap filtering).
    pub(super) last_step_pc: BTreeMap<ThreadId, u64>,
    /// Active atomic `ldxr`..`stxr` step-over temporary breakpoint per thread: `(addr, orig_bytes)`.
    pub(super) atomic_step: BTreeMap<ThreadId, (u64, [u8; 4])>,
    /// Active pre-access watchpoint step-over per thread.
    pub(super) watch_step: BTreeMap<ThreadId, WatchStep>,
    /// Per-thread watchpoint shadow state.
    pub(super) debug_regs: BTreeMap<ThreadId, DebugRegShadow>,
    /// Currently installed 4-byte `brk #0` software traps: `address -> original_bytes`.
    /// Used to restore COW-inherited traps when a `fork()` child reports in.
    pub(super) installed_traps: BTreeMap<u64, [u8; 4]>,
    /// Cached `dyld_all_image_infos` header key + converted mappings so hot
    /// single-step stops avoid re-reading unchanged dyld entries.
    pub(super) dyld_mappings_cache: Option<(DyldHeaderKey, crate::target::traits::ProcessMappings)>,
    /// Last shared-cache slide observed from `dyld_all_image_infos`.
    pub(super) shared_cache_slide: u64,
    /// Pending signals to forward on resume via `PT_THUPDATE` (or `KERN_FAILURE`
    /// conversion on hardware Mach exceptions).
    pub(super) pending_forward_sig: BTreeMap<ThreadId, i32>,
    /// Hardware Mach faults (`EXC_BAD_ACCESS`, `EXC_BAD_INSTRUCTION`, `EXC_ARITHMETIC`)
    /// replied with `REPLY_NOT_HANDLED` so XNU `ux_exception` converts them into a
    /// fatal BSD signal whose follow-up `EXC_SOFT_SIGNAL` must be passed straight through.
    pub(super) forwarding_hw_fault: BTreeMap<ThreadId, i32>,
    /// Whether `PT_DETACH` has already been called.
    pub(super) detached: bool,
    /// Non-blocking wait events buffered for `poll_status`.
    pub(super) polled_events: BTreeMap<ThreadId, VecDeque<WaitEvent>>,
    /// Unbounded FIFO channel forwarding `WaitEvent`s to `Controller` so
    /// 64+ thread `request_stop` bursts never overflow or reorder.
    pub(super) messages: Option<std_mpsc::Sender<WaitEvent>>,
}

/// Parks a `P_TRACED` process (whose Mach exception ports have already been
/// restored) in classic BSD `SSTOP` and calls `PT_DETACH(pid, forward_sig)`.
///
/// Waiting for `waitpid(WNOHANG | WUNTRACED)` guarantees XNU has exited its
/// unlocked `bsd_exception()` call and entered `stop(p)` before `PT_DETACH`
/// clears `P_LTRACED`; calling `PT_DETACH` earlier leaves `issignal_locked`
/// falling through to untraced `SIGSTOP` delivery and freezing the target in `T`.
pub(super) fn park_and_ptrace_detach(pid: i32, forward_sig: i32) {
    if !u32::try_from(pid).is_ok_and(sys::is_process_ptraced) {
        return;
    }
    let sigstop = Signal::MACOS_SIGSTOP.number();
    if sys::kill_process(pid, sigstop).is_ok() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        while std::time::Instant::now() < deadline {
            match sys::waitpid_stopped(pid) {
                Ok(Some(nix::sys::wait::WaitStatus::Stopped(_, _))) => break,
                Ok(Some(
                    nix::sys::wait::WaitStatus::Exited(_, _)
                    | nix::sys::wait::WaitStatus::Signaled(_, _, _),
                ))
                | Err(_) => return,
                Ok(_) => std::thread::yield_now(),
            }
        }
    }
    let _ = sys::ptrace_detach(pid, forward_sig);
}

/// Detaches a `P_TRACED` process cleanly when `exc_port` is still owned by the
/// caller (no waiter thread running yet): awaits `EXC_SOFT_SIGNAL` (if queued),
/// restores exception ports, swallows the pending `SIGSTOP` via `PT_THUPDATE`,
/// then parks in classic BSD `SSTOP` via `waitpid` before `PT_DETACH`.
pub(super) fn detach_with_owned_exc_port(
    pid: i32,
    task: &MacosTask,
    saved_ports: Option<&SavedExceptionPorts>,
    exc_port: &ReceiveRight,
    forward_sig: i32,
) {
    let sigstop = Signal::MACOS_SIGSTOP.number();
    let mut buf = [0_u8; 1024];

    // Check `exc_port` FIRST, because immediately after `PT_ATTACHEXC` an
    // `EXC_SOFT_SIGNAL(SIGSTOP)` is queued on `exc_port`; restoring ports and
    // swallowing it with `PT_THUPDATE(0)` before parking and detaching prevents
    // XNU from re-delivering `SIGSTOP` to the untraced target.
    for _ in 0..32 {
        match sys::mach_msg_recv(exc_port, &mut buf, Some(20)) {
            Ok(n) => {
                let slice = buf.get(..n).unwrap_or_default();
                if let Ok(super::wire::DecodedMessage::Exception(decoded)) =
                    super::wire::decode_message(slice)
                    && let Some(exc) = PendingException::from_decoded(&decoded)
                {
                    if exc.exception == EXC_SOFTWARE
                        && exc.code_count >= 2
                        && exc.codes[0] == EXC_SOFT_SIGNAL
                    {
                        let sig = i32::try_from(exc.codes[1]).unwrap_or(0);
                        if sig == sigstop {
                            if let Some(saved) = saved_ports {
                                restore_exception_ports(task, saved);
                            }
                            let _ = exc.reply(REPLY_HANDLED, None, Some((pid, 0)));
                            drain_pending_exceptions(exc_port, |extra| {
                                let _ = extra.reply(REPLY_HANDLED, None, None);
                            });
                            park_and_ptrace_detach(pid, forward_sig);
                            return;
                        }
                        let _ = exc.reply(REPLY_HANDLED, None, Some((pid, sig)));
                    } else {
                        let _ = exc.reply(REPLY_HANDLED, None, None);
                    }
                }
            }
            Err(_) => break,
        }
    }

    if let Some(saved) = saved_ports {
        restore_exception_ports(task, saved);
    }
    drain_pending_exceptions(exc_port, |extra| {
        let _ = extra.reply(REPLY_HANDLED, None, None);
    });
    park_and_ptrace_detach(pid, forward_sig);
}

impl Drop for ProcessState {
    fn drop(&mut self) {
        if self.detached {
            return;
        }
        if self.launched {
            self.detached = true;
            if let Some(saved) = self.saved_exc_ports.take() {
                restore_exception_ports(&self.task, &saved);
            }
            self.sibling_guards.clear();
            let pid_i32 = i32::try_from(self.pid).unwrap_or(0);
            let held = std::mem::take(&mut self.held);
            for (_, stop) in held {
                let bsd = stop.is_bsd_signal.then_some((pid_i32, 0));
                let _ = stop.exc.reply(REPLY_HANDLED, None, bsd);
            }
            let _ = self.task.release_preload();
            self.suspend = None;
        } else {
            self.detach_cleanup(None, true);
        }
    }
}

impl ProcessState {
    /// Restores temporary/installed traps, debug registers, and exception ports,
    /// replies to any held Mach exception stops, releases `SuspendToken`, and
    /// detaches BSD ptrace with `SIGCONT` so the target resumes cleanly.
    pub(super) fn detach_cleanup(&mut self, signal: Option<Signal>, restore_installed_traps: bool) {
        if self.detached {
            return;
        }
        self.detached = true;

        // 1. Restore any in-flight atomic step-over temporary breakpoints and,
        //    on unsolicited Drop cleanup, any remaining software traps so an
        //    attached target never crashes on leftover `brk #0` opcodes.
        if restore_installed_traps {
            let traps = std::mem::take(&mut self.installed_traps);
            if !traps.is_empty() {
                let patches: Vec<(u64, &[u8])> = traps
                    .iter()
                    .map(|(&addr, orig)| (addr, orig.as_slice()))
                    .collect();
                let _ = self.task.patch_instructions(&patches);
            }
        }
        let atomic = std::mem::take(&mut self.atomic_step);
        for (_, (addr, orig)) in atomic {
            let _ = self.task.patch_instructions(&[(addr, &orig)]);
        }
        let watch_steps = std::mem::take(&mut self.watch_step);
        for (_, step) in watch_steps {
            if let WatchStep::Atomic {
                temp_addr,
                orig_bytes,
                ..
            } = step
            {
                let _ = self.task.patch_instructions(&[(temp_addr, &orig_bytes)]);
            }
        }

        // 2. Clear all hardware breakpoints/watchpoints on every thread + task.
        self.clear_all_debug_state();

        // 3. If `exc_port` is still owned directly by `ProcessState` (no waiter
        //    thread has started draining it yet, e.g. Drop immediately after
        //    `ensure_attached_state`), follow XNU's synchronous PT_DETACH flow:
        //    drain the pending EXC_SOFT_SIGNAL(SIGSTOP), restore exception ports,
        //    call PT_DETACH while at SSTOP, then reply so the target resumes.
        let pid_i32 = i32::try_from(self.pid).unwrap_or(0);
        let forward_sig = signal.map_or(0, Signal::number);
        let _ = self.task.release_preload();
        self.sibling_guards.clear();
        self.suspend = None;
        if let Some(exc_port) = self.exc_port.take() {
            self.exc_send_right = None;
            let saved = self.saved_exc_ports.take();
            detach_with_owned_exc_port(pid_i32, &self.task, saved.as_ref(), &exc_port, forward_sig);
            return;
        }

        // 4. Otherwise a waiter thread owns `exc_port`. Restore exception ports
        //    first, swallow/release any held Mach exceptions, then park in BSD
        //    `SSTOP` via `waitpid` before `PT_DETACH`.
        if let Some(saved) = self.saved_exc_ports.take() {
            restore_exception_ports(&self.task, &saved);
        }

        let held = std::mem::take(&mut self.held);
        for (_, stop) in held {
            let bsd = stop.is_bsd_signal.then_some((pid_i32, 0));
            let _ = stop.exc.reply(REPLY_HANDLED, None, bsd);
        }

        park_and_ptrace_detach(pid_i32, forward_sig);
    }

    pub(super) fn refresh_threads_locked(&mut self) -> (Vec<ThreadId>, Vec<ThreadId>) {
        let Ok(live) = threads::list_threads(&self.task) else {
            return (Vec::new(), Vec::new());
        };
        let mut seen = BTreeSet::new();
        let mut added = Vec::new();
        for t in live {
            let tid = ThreadId::new(t.thread_id);
            seen.insert(tid);
            if !self.threads.contains_key(&tid) {
                added.push(tid);
            }
            self.threads.insert(tid, (t.port, t.tsd_base, t.name));
        }
        let removed: Vec<ThreadId> = self
            .threads
            .keys()
            .copied()
            .filter(|tid| !seen.contains(tid))
            .collect();
        for tid in &removed {
            self.threads.remove(tid);
            self.stopped.remove(tid);
            self.held.remove(tid);
            self.late_stops.remove(tid);
            self.sibling_guards.remove(tid);
            self.stepping.remove(tid);
            self.watch_step.remove(tid);
            self.forwarding_hw_fault.remove(tid);
        }
        (added, removed)
    }

    /// Stops `thread` and reports it as `stop`. Returns false if the thread has exited.
    ///
    /// Darwin does not say when a thread starts or exits, so the first request of a stop looks.
    /// It reports each new thread as a clone of `thread`, and its stop last, because
    /// `Controller` ends the stop as soon as every thread it knows of has stopped.
    pub(super) fn request_thread_stop(&mut self, thread: ThreadId, stop: WaitEvent) -> bool {
        let mut events = Vec::new();
        if self.suspend.is_none() {
            self.suspend = self.task.suspend().ok();
            let (added, removed) = self.refresh_threads_locked();
            self.unreported_threads.extend(added);
            events.extend(removed.into_iter().map(|gone| WaitEvent::Exited(gone, 0)));
        }

        let live = self.threads.contains_key(&thread);
        if live {
            let new_threads = std::mem::take(&mut self.unreported_threads);
            for new in &new_threads {
                self.event_messages
                    .entry(thread)
                    .or_default()
                    .push_back(new.get().cast_signed());
                events.push(WaitEvent::PtraceEvent(thread, Signal::SIGTRAP, EVENT_CLONE));
            }
            let siginfo = SignalMetadata {
                code: SI_TKILL,
                sender: Some(i32::try_from(std::process::id()).unwrap_or(0)),
                fault_address: None,
            };
            if self.stopped.insert(thread) {
                self.siginfo.insert(thread, siginfo);
                events.push(stop);
            } else {
                self.late_stops
                    .entry(thread)
                    .or_default()
                    .push_back((stop, siginfo));
            }
            for &new in &new_threads {
                events.push(WaitEvent::Stopped(new, Signal::MACOS_SIGSTOP));
            }
            self.stopped.extend(new_threads);
        }

        if let Some(messages) = &self.messages {
            for event in events {
                let _ = messages.send(event);
            }
        }
        live
    }

    pub(super) fn thread_port(&self, tid: ThreadId) -> Result<&SendRight> {
        self.threads
            .get(&tid)
            .map(|(p, _, _)| p)
            .ok_or_else(|| backend_error(TargetError::System(TargetErrno::ESRCH)))
    }

    pub(super) fn thread_tsd(&self, tid: ThreadId) -> u64 {
        self.threads.get(&tid).map_or(0, |(_, tsd, _)| *tsd)
    }

    pub(super) fn arm_thread_debug_state(&self, tid: ThreadId, single_step: bool) -> Result<()> {
        let port = self.thread_port(tid)?;
        let mut arm = self.debug_regs.get(&tid).map(|s| s.arm).unwrap_or_default();
        if single_step {
            arm.mdscr_el1 |= MDSCR_EL1_SS;
        } else {
            arm.mdscr_el1 &= !MDSCR_EL1_SS;
        }
        threads::write_debug_state(port, &arm)
    }

    pub(super) fn clear_all_debug_state(&self) {
        let zero = ArmDebugState64::default();
        let _ = self
            .task
            .with_port(|t| sys::task_set_debug_state64(t, &zero));
        for (port, _, _) in self.threads.values() {
            let _ = sys::thread_set_debug_state64(port, &zero);
        }
    }

    fn reply_held_stop(&mut self, tid: ThreadId, stop: HeldStop) {
        let pid_i32 = i32::try_from(self.pid).unwrap_or(0);
        let sig = self.pending_forward_sig.remove(&tid).unwrap_or(0);
        if stop.is_bsd_signal {
            let _ = stop.exc.reply(REPLY_HANDLED, None, Some((pid_i32, sig)));
        } else if sig != 0 {
            self.forwarding_hw_fault.insert(tid, sig);
            let _ = stop.exc.reply(REPLY_NOT_HANDLED, None, None);
        } else {
            let _ = stop.exc.reply(REPLY_HANDLED, None, None);
        }
    }

    /// Reports the next stop of a thread that is about to go on, if it has one.
    pub(super) fn report_late_stop(&mut self, thread: ThreadId) -> bool {
        let Some((event, siginfo)) = self
            .late_stops
            .get_mut(&thread)
            .and_then(VecDeque::pop_front)
        else {
            return false;
        };

        self.siginfo.insert(thread, siginfo);
        if let Some(messages) = &self.messages {
            let _ = messages.send(event);
        }
        true
    }

    pub(super) fn maybe_resume_target(&mut self, resumed_tid: ThreadId, single_step: bool) {
        let started = !single_step && self.starting_threads.remove(&resumed_tid);
        if !single_step
            && let Some(count) = self.pending_clone_acks.get_mut(&resumed_tid)
            && *count > 0
        {
            *count -= 1;
            if *count == 0 {
                self.pending_clone_acks.remove(&resumed_tid);
            }
            return;
        }
        if !single_step && let Some(late) = self.late_stops.get_mut(&resumed_tid) {
            // The thread finished a step after another stop ended that step. Nobody waits for it.
            late.retain(|(_, siginfo)| siginfo.code != TRAP_TRACE);
        }
        if self.report_late_stop(resumed_tid) || started {
            return;
        }
        self.stopped.remove(&resumed_tid);
        let _ = self.task.release_preload();
        if self.stopped.is_empty() && !single_step {
            // Every live thread is now running: drop sibling guards, reply to all held
            // Mach exceptions, and release task_suspend2.
            self.sibling_guards.clear();
            let held = std::mem::take(&mut self.held);
            for (tid, stop) in held {
                self.reply_held_stop(tid, stop);
            }
        } else {
            // Single-thread resume or step while sibling threads must remain stopped:
            // temporarily `thread_suspend` every still-stopped sibling, reply to
            // `resumed_tid`, and drop `SuspendToken` so only `resumed_tid` runs.
            let still_stopped: Vec<ThreadId> = self.stopped.iter().copied().collect();
            for sib in still_stopped {
                if !self.sibling_guards.contains_key(&sib)
                    && let Some((port, _, _)) = self.threads.get(&sib)
                    && let Ok(guard) = ThreadSuspendGuard::suspend(port)
                {
                    self.sibling_guards.insert(sib, guard);
                }
            }
            self.sibling_guards.remove(&resumed_tid);
            if let Some(stop) = self.held.remove(&resumed_tid) {
                self.reply_held_stop(resumed_tid, stop);
            }
        }
        self.suspend = None;
    }
}

pub(super) struct DebugExceptionHandler {
    pub(super) state: Arc<Mutex<Option<ProcessState>>>,
    pub(super) messages: std_mpsc::Sender<WaitEvent>,
    pub(super) tracer_pid: i32,
    pub(super) group_hub: Option<Arc<MacosGroupHub>>,
}

impl DebugExceptionHandler {
    fn emit(&self, event: WaitEvent) {
        let _ = self.messages.send(event);
    }
}

impl ExceptionHandler for DebugExceptionHandler {
    #[expect(
        clippy::too_many_lines,
        reason = "fast-path inline Mach exception filter for child tasks, execve, SIGKILL, fault forwarding, and watchpoint step-overs"
    )]
    fn on_exception(&mut self, exc: &PendingException) -> ExcDisposition {
        let Ok(mut guard) = self.state.lock() else {
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_HANDLED,
                updated_state: None,
                bsd_signal: None,
            };
        };
        let Some(st) = guard.as_mut() else {
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_HANDLED,
                updated_state: None,
                bsd_signal: None,
            };
        };

        // 1. Unknown task port (forked child inherited our exception ports):
        // clear its exception ports and let it run free.
        if let Some(exc_pid) = exc.task_pid
            && exc_pid != st.pid
        {
            let _ = sys::set_exception_ports(
                &exc.task_port,
                super::exceptions::ALL_EXCEPTION_MASKS,
                None,
                EXC_DEFAULT_BEHAVIOR,
                THREAD_STATE_NONE,
            );
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_HANDLED,
                updated_state: None,
                bsd_signal: None,
            };
        }

        // 1b. Pre-dyld kernel `execve` SIGTRAP arrives with the replacement task
        // port before `dyld` runs `libmicroscope_preload.dylib`. When preload
        // handoff is active, swallow it inline so `dyld` initializes and delivers
        // the post-dyld preload handoff; otherwise (`launch_by_exec` / attached
        // `execve`), stop in `on_exception_batch` to swap `st.task` directly.
        let cur_raw = st.task.with_port(SendRight::as_raw).unwrap_or(0);
        if exc.task_pid == Some(st.pid) && exc.task_port.as_raw() != cur_raw {
            if st.handoff_port.is_some() {
                let pid_i32 = i32::try_from(st.pid).unwrap_or(0);
                let bsd_signal = (exc.exception == EXC_SOFTWARE && exc.codes[0] == EXC_SOFT_SIGNAL)
                    .then_some((pid_i32, 0));
                return ExcDisposition::ReplyNow {
                    kern_return: REPLY_HANDLED,
                    updated_state: None,
                    bsd_signal,
                };
            }
            return ExcDisposition::SuspendAndBatch;
        }

        let tid = ThreadId::new(exc.thread_id);

        if exc.exception == EXC_CRASH {
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_HANDLED,
                updated_state: None,
                bsd_signal: None,
            };
        }

        // Under XNU `PT_ATTACHEXC`, even `SIGKILL` arrives as `EXC_SOFT_SIGNAL`
        // before terminating the process; pass it straight through via `PT_THUPDATE`
        // so `SIGKILL` never turns into a stoppable exception stop.
        if exc.exception == EXC_SOFTWARE
            && exc.codes[0] == EXC_SOFT_SIGNAL
            && exc.codes[1] == i64::from(Signal::SIGKILL.number())
        {
            let pid_i32 = i32::try_from(st.pid).unwrap_or(0);
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_HANDLED,
                updated_state: None,
                bsd_signal: Some((pid_i32, Signal::SIGKILL.number())),
            };
        }

        if st.swallow_attach_sigstop
            && exc.exception == EXC_SOFTWARE
            && exc.codes[0] == EXC_SOFT_SIGNAL
            && exc.codes[1] == i64::from(Signal::MACOS_SIGSTOP.number())
        {
            st.swallow_attach_sigstop = false;
            let pid_i32 = i32::try_from(st.pid).unwrap_or(0);
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_HANDLED,
                updated_state: None,
                bsd_signal: Some((pid_i32, 0)),
            };
        }

        if exc.exception == EXC_SOFTWARE
            && exc.codes[0] == EXC_SOFT_SIGNAL
            && let Some(fwd_sig) = st.forwarding_hw_fault.remove(&tid)
        {
            let pid_i32 = i32::try_from(st.pid).unwrap_or(0);
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_HANDLED,
                updated_state: None,
                bsd_signal: Some((pid_i32, fwd_sig)),
            };
        }

        // 2. Spurious post-continue single-step trap on Apple Silicon XNU.
        if exc.exception == EXC_BREAKPOINT
            && exc.codes[0] == 1
            && !st.stepping.contains_key(&tid)
            && !st.watch_step.contains_key(&tid)
            && !st.atomic_step.contains_key(&tid)
            && let Some(inline) = &exc.inline_state
            && st.last_step_pc.get(&tid) == Some(&inline.pc)
        {
            // Verify there is NOT a `brk #0` instruction at `pc`.
            if st.task.read_u32(inline.pc).ok() != Some(u32::from_le_bytes(BREAKPOINT_OPCODE_BYTES))
            {
                st.last_step_pc.remove(&tid);
                return ExcDisposition::ReplyNow {
                    kern_return: REPLY_HANDLED,
                    updated_state: None,
                    bsd_signal: None,
                };
            }
        }

        // 3. Pre-access ARM64 hardware watchpoint: disarm WCR on this thread and
        // execute past the faulting access so memory holds the new value and PC
        // advances. When the fault lands inside an `ldxr`..`stxr` exclusive loop,
        // use a temporary breakpoint outside the retry branch instead of
        // `MDSCR_EL1.SS` (which would clear the exclusive monitor and livelock).
        if exc.exception == EXC_BREAKPOINT
            && (exc.codes[0] == WATCH_SUBCODE_EXC || exc.codes[0] == WATCH_SUBCODE_ARM)
            && !st.watch_step.contains_key(&tid)
        {
            let far = exc.codes[1].cast_unsigned();
            if !st.atomic_step.contains_key(&tid)
                && let Some(inline) = &exc.inline_state
            {
                let mut insn_bytes = [0_u8; 64];
                if st
                    .task
                    .read_memory(inline.pc, &mut insn_bytes)
                    .is_ok_and(|n| n >= 8)
                {
                    let words: Vec<u32> = insn_bytes
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|c| u32::from_le_bytes(*c))
                        .collect();
                    if let Some(end_pc) = find_watchpoint_exclusive_end(inline.pc, &words)
                        && let Ok(orig) = st.task.read_u32(end_pc)
                        && st
                            .task
                            .patch_instructions(&[(end_pc, &BREAKPOINT_OPCODE_BYTES)])
                            .is_ok()
                    {
                        if sys::thread_set_debug_state64(
                            &exc.thread_port,
                            &ArmDebugState64::default(),
                        )
                        .is_ok()
                        {
                            st.watch_step.insert(
                                tid,
                                WatchStep::Atomic {
                                    temp_addr: end_pc,
                                    orig_bytes: orig.to_le_bytes(),
                                    fault_address: far,
                                },
                            );
                            return ExcDisposition::ReplyNow {
                                kern_return: REPLY_HANDLED,
                                updated_state: None,
                                bsd_signal: None,
                            };
                        }
                        let _ = st.task.patch_instructions(&[(end_pc, &orig.to_le_bytes())]);
                    }
                }
            }
            let disarmed = ArmDebugState64 {
                mdscr_el1: MDSCR_EL1_SS,
                ..ArmDebugState64::default()
            };
            if sys::thread_set_debug_state64(&exc.thread_port, &disarmed).is_ok() {
                st.watch_step
                    .insert(tid, WatchStep::SingleStep { fault_address: far });
                return ExcDisposition::ReplyNow {
                    kern_return: REPLY_HANDLED,
                    updated_state: None,
                    bsd_signal: None,
                };
            }
        }

        ExcDisposition::SuspendAndBatch
    }

    #[expect(
        clippy::too_many_lines,
        reason = "processes a batched Mach exception stop atomically under the process state lock"
    )]
    fn on_batch_ready(&mut self, batch: Vec<PendingException>, suspend: Option<SuspendToken>) {
        let mut events = Vec::new();
        {
            let Ok(mut guard) = self.state.lock() else {
                return;
            };
            let Some(st) = guard.as_mut() else {
                return;
            };

            let cur_task_raw = st.task.with_port(SendRight::as_raw).unwrap_or(0);
            let has_exec_swap = batch
                .iter()
                .any(|e| e.task_pid == Some(st.pid) && e.task_port.as_raw() != cur_task_raw);

            // A thread can trap just before it is stopped, and the trap can arrive while
            // another thread steps alone. `Controller` hears of it only when its own thread
            // goes on, so the step has to go on too.
            let only_late = st.suspend.is_none()
                && !has_exec_swap
                && batch
                    .iter()
                    .all(|e| st.stopped.contains(&ThreadId::new(e.thread_id)));

            if !only_late {
                // A lifted trap can span several steps. Keep guards on threads the controller
                // hasn't seen yet until a full resume or their own stop and resume.
                st.sibling_guards
                    .retain(|tid, _| !st.threads.contains_key(tid));
                if suspend.is_some() {
                    st.suspend = suspend;
                }
            }

            // Reconcile live Darwin threads (silent creation & exit).
            // Skip the `task_threads` + `proc_pidinfo` scan on the hot single-step
            // fast path when only one known thread is stepping, or when `batch`
            // carries an `execve` replacement task port (the pre-`exec` `st.task`
            // has already been torn down by XNU and must not emit spurious thread
            // exits before `EVENT_EXEC`).
            let hot_single_step = batch.len() == 1
                && batch
                    .first()
                    .is_some_and(|e| st.stepping.contains_key(&ThreadId::new(e.thread_id)));
            let (added, removed) = if hot_single_step || has_exec_swap || only_late {
                (Vec::new(), Vec::new())
            } else {
                st.refresh_threads_locked()
            };
            // Anchor silent Darwin thread discoveries on an already-tracked thread
            // (`main_tid`) so `Controller::handle_clone_event` always finds `parent`.
            let anchor = st.main_tid;
            if !added.is_empty() && st.initial_stop_seen {
                st.siginfo.insert(
                    anchor,
                    SignalMetadata {
                        code: SI_KERNEL,
                        sender: None,
                        fault_address: None,
                    },
                );
            }
            for new_tid in added {
                if st.initial_stop_seen {
                    st.starting_threads.insert(new_tid);
                    *st.pending_clone_acks.entry(anchor).or_insert(0) += 1;
                    st.event_messages
                        .entry(anchor)
                        .or_default()
                        .push_back(new_tid.get().cast_signed());
                    events.push(WaitEvent::PtraceEvent(anchor, Signal::SIGTRAP, EVENT_CLONE));
                    events.push(WaitEvent::Stopped(new_tid, Signal::MACOS_SIGSTOP));
                }
            }
            for gone in removed {
                events.push(WaitEvent::Exited(gone, 0));
            }

            let late: Vec<_> = batch
                .iter()
                .map(|exc| ThreadId::new(exc.thread_id))
                .filter(|tid| st.stopped.contains(tid) || st.starting_threads.contains(tid))
                .map(|tid| (tid, st.siginfo.remove(&tid)))
                .collect();

            for exc in batch {
                let tid = ThreadId::new(exc.thread_id);
                st.stopped.insert(tid);

                // Pre-dyld kernel `execve` SIGTRAP arrives with the replacement task
                // port. When preload handoff is active, swallow it inline so `dyld`
                // runs and delivers `on_preload_handoff`; when attached without
                // preload (`launch_by_exec` / `Debugger::attach`), swap `st.task`
                // directly to `exc.task_port` and emit `EVENT_EXEC`.
                let cur_raw = st.task.with_port(SendRight::as_raw).unwrap_or(0);
                if exc.task_pid == Some(st.pid) && exc.task_port.as_raw() != cur_raw {
                    let is_bsd_signal =
                        exc.exception == EXC_SOFTWARE && exc.codes[0] == EXC_SOFT_SIGNAL;
                    if st.handoff_port.is_none()
                        && let Ok(new_task_port) = exc.task_port.try_clone()
                    {
                        let old_main = st.main_tid;
                        let _ = st.task.swap_exec_handoff(new_task_port, None);
                        st.dyld_mappings_cache = None;
                        st.held.clear();
                        st.stepping.clear();
                        st.last_step_pc.clear();
                        st.atomic_step.clear();
                        st.watch_step.clear();
                        st.debug_regs.clear();
                        st.forwarding_hw_fault.clear();
                        st.sibling_guards.clear();
                        st.suspend = st.task.suspend().ok();
                        st.stopped.clear();
                        st.late_stops.clear();
                        st.starting_threads.clear();
                        st.threads.clear();
                        if let Some(ref send) = st.exc_send_right
                            && let Ok(saved) = install_dual_mask_send_right(&st.task, send)
                        {
                            st.saved_exc_ports = Some(saved);
                        }
                        let _ = st.refresh_threads_locked();
                        let new_main = if st.threads.contains_key(&tid) {
                            tid
                        } else {
                            st.threads.keys().next().copied().unwrap_or(tid)
                        };
                        st.main_tid = new_main;
                        st.stopped.insert(new_main);
                        st.siginfo.insert(
                            new_main,
                            SignalMetadata {
                                code: SI_KERNEL,
                                sender: None,
                                fault_address: None,
                            },
                        );
                        st.held.insert(new_main, HeldStop { exc, is_bsd_signal });
                        st.event_messages
                            .entry(new_main)
                            .or_default()
                            .push_back(old_main.get().cast_signed());
                        events.push(WaitEvent::PtraceEvent(
                            new_main,
                            Signal::SIGTRAP,
                            EVENT_EXEC,
                        ));
                        continue;
                    }
                    let pid_i32 = i32::try_from(st.pid).unwrap_or(0);
                    let bsd = is_bsd_signal.then_some((pid_i32, 0));
                    let _ = exc.reply(REPLY_HANDLED, None, bsd);
                    continue;
                }

                // Classify Mach exception into OS-neutral `WaitEvent` + `SignalMetadata`.
                match exc.exception {
                    EXC_SOFTWARE if exc.codes[0] == EXC_SOFT_SIGNAL => {
                        let sig_num =
                            i32::try_from(exc.codes[1]).unwrap_or(Signal::MACOS_SIGSTOP.number());
                        let signal = Signal::new_for(TargetOs::Macos, sig_num)
                            .unwrap_or(Signal::MACOS_SIGSTOP);
                        if !st.initial_stop_seen && signal == Signal::MACOS_SIGSTOP {
                            st.initial_stop_seen = true;
                            st.held.insert(
                                tid,
                                HeldStop {
                                    exc,
                                    is_bsd_signal: true,
                                },
                            );
                            if st.launched {
                                st.siginfo.insert(
                                    tid,
                                    SignalMetadata {
                                        code: SI_KERNEL,
                                        sender: None,
                                        fault_address: None,
                                    },
                                );
                                events.push(WaitEvent::Stopped(tid, Signal::SIGTRAP));
                            } else {
                                st.siginfo.insert(
                                    tid,
                                    SignalMetadata {
                                        code: SI_TKILL,
                                        sender: Some(self.tracer_pid),
                                        fault_address: None,
                                    },
                                );
                                events.push(WaitEvent::PtraceEvent(
                                    tid,
                                    Signal::SIGTRAP,
                                    EVENT_STOP,
                                ));
                                // Also report every sibling thread stopped for initial attach barrier.
                                let siblings: Vec<ThreadId> = st
                                    .threads
                                    .keys()
                                    .copied()
                                    .filter(|&other| other != tid)
                                    .collect();
                                for sib in siblings {
                                    st.stopped.insert(sib);
                                    st.siginfo.insert(
                                        sib,
                                        SignalMetadata {
                                            code: SI_TKILL,
                                            sender: Some(self.tracer_pid),
                                            fault_address: None,
                                        },
                                    );
                                    events.push(WaitEvent::PtraceEvent(
                                        sib,
                                        Signal::SIGTRAP,
                                        EVENT_STOP,
                                    ));
                                }
                            }
                            continue;
                        }
                        st.siginfo.insert(
                            tid,
                            SignalMetadata {
                                code: SI_USER,
                                sender: None,
                                fault_address: None,
                            },
                        );
                        st.held.insert(
                            tid,
                            HeldStop {
                                exc,
                                is_bsd_signal: true,
                            },
                        );
                        events.push(WaitEvent::Stopped(tid, signal));
                    }
                    EXC_BREAKPOINT => {
                        // 1. Completion of a pre-access watchpoint step-over?
                        if let Some(step) = st.watch_step.remove(&tid) {
                            let far = match step {
                                WatchStep::SingleStep { fault_address } => fault_address,
                                WatchStep::Atomic {
                                    temp_addr,
                                    orig_bytes,
                                    fault_address,
                                } => {
                                    let _ = st.task.patch_instructions(&[(temp_addr, &orig_bytes)]);
                                    fault_address
                                }
                            };
                            st.stepping.remove(&tid);
                            if let Some(inline) = &exc.inline_state {
                                st.last_step_pc.insert(tid, inline.pc);
                            }
                            let _ = st.arm_thread_debug_state(tid, false);
                            st.siginfo.insert(
                                tid,
                                SignalMetadata {
                                    code: TRAP_HARDWARE_BREAKPOINT,
                                    sender: None,
                                    fault_address: Some(far),
                                },
                            );
                            st.held.insert(
                                tid,
                                HeldStop {
                                    exc,
                                    is_bsd_signal: false,
                                },
                            );
                            events.push(WaitEvent::Stopped(tid, Signal::SIGTRAP));
                            continue;
                        }

                        // 2. Completion of an atomic `ldxr`..`stxr` step-over temporary breakpoint?
                        if let Some((temp_addr, orig_bytes)) = st.atomic_step.remove(&tid) {
                            let _ = st.task.patch_instructions(&[(temp_addr, &orig_bytes)]);
                            st.stepping.remove(&tid);
                            if let Some(inline) = &exc.inline_state {
                                st.last_step_pc.insert(tid, inline.pc);
                            }
                            st.siginfo.insert(
                                tid,
                                SignalMetadata {
                                    code: TRAP_TRACE,
                                    sender: None,
                                    fault_address: None,
                                },
                            );
                            st.held.insert(
                                tid,
                                HeldStop {
                                    exc,
                                    is_bsd_signal: false,
                                },
                            );
                            events.push(WaitEvent::Stopped(tid, Signal::SIGTRAP));
                            continue;
                        }

                        // 3. Hardware single-step completion (`MDSCR_EL1.SS`)?
                        let cur_pc = exc.inline_state.as_ref().map(|s| s.pc);
                        let stepped_from = st.stepping.remove(&tid);
                        // A step from a breakpoint's address runs its `brk`,
                        // which leaves the program counter where it was.
                        let hit = stepped_from.is_some()
                            && stepped_from == cur_pc
                            && cur_pc.and_then(|pc| st.task.read_u32(pc).ok())
                                == Some(u32::from_le_bytes(BREAKPOINT_OPCODE_BYTES));
                        if hit {
                            let _ = st.arm_thread_debug_state(tid, false);
                        }
                        let was_stepping = stepped_from.is_some() && !hit;
                        if was_stepping {
                            if let Some(pc) = cur_pc {
                                st.last_step_pc.insert(tid, pc);
                            }
                            let _ = st.arm_thread_debug_state(tid, false);
                            st.siginfo.insert(
                                tid,
                                SignalMetadata {
                                    code: TRAP_TRACE,
                                    sender: None,
                                    fault_address: None,
                                },
                            );
                        } else {
                            st.siginfo.insert(
                                tid,
                                SignalMetadata {
                                    code: SI_KERNEL,
                                    sender: None,
                                    fault_address: None,
                                },
                            );
                        }
                        st.held.insert(
                            tid,
                            HeldStop {
                                exc,
                                is_bsd_signal: false,
                            },
                        );
                        events.push(WaitEvent::Stopped(tid, Signal::SIGTRAP));
                    }
                    other => {
                        let (sig, code, fault_addr) = translate_mach_fault(other, exc.codes);
                        st.siginfo.insert(
                            tid,
                            SignalMetadata {
                                code,
                                sender: None,
                                fault_address: fault_addr,
                            },
                        );
                        st.held.insert(
                            tid,
                            HeldStop {
                                exc,
                                is_bsd_signal: false,
                            },
                        );
                        events.push(WaitEvent::Stopped(tid, sig));
                    }
                }
            }

            for (tid, reported) in late {
                let found = st.siginfo.remove(&tid);
                st.siginfo.extend(reported.map(|siginfo| (tid, siginfo)));

                let own =
                    |event: &WaitEvent| matches!(event, WaitEvent::Stopped(of, _) if *of == tid);
                if let Some(siginfo) = found
                    && let Some(at) = events.iter().rposition(own)
                {
                    let stop = (events.remove(at), siginfo);
                    st.late_stops.entry(tid).or_default().push_back(stop);
                }
            }
        }

        for ev in events {
            self.emit(ev);
        }
    }

    fn on_preload_handoff(
        &mut self,
        handoff: PreloadHandoff,
        task_port: SendRight,
        reply_port: Option<SendOnceRight>,
    ) {
        let is_same_pid = self
            .state
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|s| s.pid))
            == Some(handoff.pid);
        if is_same_pid {
            deliver_exec_handoff(&self.state, task_port, reply_port);
            return;
        }

        if let Some(ref hub) = self.group_hub {
            hub.handle_handoff(handoff, task_port, reply_port);
            return;
        }
        // Non-followed child (`--follow none`): if it came from `fork()`, clear
        // inherited Mach task exception ports and restore any COW-inherited
        // `brk #0` traps so it runs cleanly without trapping.
        if handoff.is_fork {
            let traps = self
                .state
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|s| s.installed_traps.clone()))
                .unwrap_or_default();
            cleanup_unfollowed_fork_child(handoff.pid, task_port, &traps);
        }
        if let Some(reply) = reply_port {
            let msg = encode_preload_go_ahead(reply.as_raw());
            if sys::mach_msg_send(&msg).is_ok() {
                let _ = reply.into_raw();
            }
        }
    }

    fn on_process_exiting(&mut self) {
        if let Ok(mut guard) = self.state.lock()
            && let Some(st) = guard.as_mut()
        {
            super::exceptions::clear_exception_ports(&st.task);
            st.sibling_guards.clear();
            let pid_i32 = i32::try_from(st.pid).unwrap_or(0);
            let held = std::mem::take(&mut st.held);
            for (_, stop) in held {
                let bsd = stop.is_bsd_signal.then_some((pid_i32, 0));
                let _ = stop.exc.reply(REPLY_HANDLED, None, bsd);
            }
            let _ = st.task.release_preload();
            st.suspend = None;
        }
    }

    fn on_process_exit(&mut self, pid: u32, exit: ProcessExit) {
        if let Some(ref hub) = self.group_hub {
            hub.unregister_member(pid);
        }
        let (main_tid, other_tids) = self
            .state
            .lock()
            .ok()
            .and_then(|g| {
                g.as_ref().map(|s| {
                    let others: Vec<ThreadId> = s
                        .threads
                        .keys()
                        .copied()
                        .filter(|&tid| tid != s.main_tid)
                        .collect();
                    (s.main_tid, others)
                })
            })
            .unwrap_or_else(|| (ThreadId::new(0), Vec::new()));
        // Darwin threads exit silently without per-thread exit events; retire
        // any remaining secondary threads before emitting the leader's exit.
        for tid in other_tids {
            self.emit(WaitEvent::Exited(tid, 0));
        }
        let event = match exit {
            ProcessExit::Exited(code) => WaitEvent::Exited(main_tid, code),
            ProcessExit::Signaled(sig, core) => WaitEvent::Signaled(
                main_tid,
                Signal::new_for(TargetOs::Macos, sig).unwrap_or(Signal::SIGKILL),
                core,
            ),
        };
        self.emit(event);
    }
}

/// Swaps in a post-`execve` task port on an existing debugged process,
/// re-installs its dual-mask Mach exception ports, and emits `EVENT_EXEC`.
pub(super) fn deliver_exec_handoff(
    state: &Arc<Mutex<Option<ProcessState>>>,
    task_port: SendRight,
    reply_port: Option<SendOnceRight>,
) {
    let delivered = {
        if let Ok(mut guard) = state.lock()
            && let Some(st) = guard.as_mut()
        {
            let old_main = st.main_tid;
            let _ = st.task.swap_exec_handoff(task_port, reply_port);
            st.dyld_mappings_cache = None;
            st.installed_traps.clear();
            st.held.clear();
            st.stepping.clear();
            st.last_step_pc.clear();
            st.atomic_step.clear();
            st.watch_step.clear();
            st.debug_regs.clear();
            st.forwarding_hw_fault.clear();
            st.sibling_guards.clear();
            st.suspend = None;
            st.stopped.clear();
            st.late_stops.clear();
            st.starting_threads.clear();
            st.threads.clear();
            if let Some(ref send) = st.exc_send_right
                && let Ok(saved) = install_dual_mask_send_right(&st.task, send)
            {
                st.saved_exc_ports = Some(saved);
            }
            let _ = st.refresh_threads_locked();
            let new_main = st
                .threads
                .keys()
                .next()
                .copied()
                .unwrap_or_else(|| ThreadId::new(u64::from(st.pid)));
            st.main_tid = new_main;
            st.stopped.insert(new_main);
            st.siginfo.insert(
                new_main,
                SignalMetadata {
                    code: SI_KERNEL,
                    sender: None,
                    fault_address: None,
                },
            );
            st.event_messages
                .entry(new_main)
                .or_default()
                .push_back(old_main.get().cast_signed());
            st.messages.clone().map(|tx| {
                (
                    tx,
                    WaitEvent::PtraceEvent(new_main, Signal::SIGTRAP, EVENT_EXEC),
                )
            })
        } else {
            None
        }
    };
    if let Some((tx, ev)) = delivered {
        let _ = tx.send(ev);
    }
}

/// Restores all software `brk #0` traps inherited via COW into a `fork()` child.
pub(super) fn restore_traps_in_forked_child(
    child_task: &MacosTask,
    traps: &BTreeMap<u64, [u8; 4]>,
) {
    if traps.is_empty() {
        return;
    }
    let patches: Vec<(u64, &[u8])> = traps
        .iter()
        .map(|(&addr, bytes)| (addr, bytes.as_slice()))
        .collect();
    let _ = child_task.patch_instructions(&patches);
}

/// Clears inherited Mach exception ports and restores COW-inherited software
/// breakpoints on an unfollowed `fork()` child before releasing it.
pub(super) fn cleanup_unfollowed_fork_child(
    pid: u32,
    task_port: SendRight,
    traps: &BTreeMap<u64, [u8; 4]>,
) {
    let child_task = MacosTask::from_handoff(pid, task_port, None, None);
    restore_traps_in_forked_child(&child_task, traps);
    super::exceptions::clear_exception_ports(&child_task);
}

/// Maps a Darwin Mach hardware exception `(exception, codes)` to `(Signal, si_code, fault_addr)`
/// matching XNU ARM64 `ux_exception` / `<mach/arm/exception.h>` / `<sys/signal.h>`.
const fn translate_mach_fault(exc: i32, codes: [i64; 2]) -> (Signal, i32, Option<u64>) {
    // `<mach/kern_return.h>` and `<mach/arm/exception.h>` constants.
    const KERN_PROTECTION_FAILURE: i64 = 2;
    const KERN_CODESIGN_ERROR: i64 = 50;
    const EXC_ARM_DA_ALIGN: i64 = 0x101;
    const EXC_ARM_SP_ALIGN: i64 = 0x103;
    const EXC_ARM_PAC_FAIL: i64 = 0x105;
    const EXC_ARM_MTE_TAGCHECK_FAIL: i64 = 0x106;
    const EXC_ARM_MTE_CANONICAL_FAIL: i64 = 0x107;

    match exc {
        EXC_BAD_ACCESS => {
            let addr = Some(codes[1].cast_unsigned());
            match codes[0] {
                // `BUS_ADRERR = 2` on Darwin.
                KERN_PROTECTION_FAILURE | KERN_CODESIGN_ERROR => (Signal::MACOS_SIGBUS, 2, addr),
                // `BUS_ADRALN = 1` on Darwin.
                EXC_ARM_DA_ALIGN | EXC_ARM_SP_ALIGN => (Signal::MACOS_SIGBUS, 1, addr),
                // `SEGV_ACCERR = 2` on Darwin.
                EXC_ARM_PAC_FAIL | EXC_ARM_MTE_TAGCHECK_FAIL | EXC_ARM_MTE_CANONICAL_FAIL => {
                    (Signal::SIGSEGV, 2, addr)
                }
                // `KERN_INVALID_ADDRESS = 1` and all other VM faults -> `SEGV_MAPERR = 1`.
                _ => (Signal::SIGSEGV, 1, addr),
            }
        }
        // `ILL_ILLOPC = 1` on Darwin.
        EXC_BAD_INSTRUCTION => (Signal::SIGILL, 1, None),
        EXC_ARITHMETIC => {
            // `<mach/arm/exception.h>` `EXC_ARM_FP_*` -> Darwin `FPE_*`.
            let fpe_code = match codes[0] {
                2 => 1, // EXC_ARM_FP_DZ -> FPE_FLTDIV
                3 => 2, // EXC_ARM_FP_OF -> FPE_FLTOVF
                4 => 3, // EXC_ARM_FP_UF -> FPE_FLTUND
                5 => 4, // EXC_ARM_FP_IX -> FPE_FLTRES
                _ => 5, // EXC_ARM_FP_IO / other -> FPE_FLTINV
            };
            (Signal::SIGFPE, fpe_code, None)
        }
        EXC_CRASH => (Signal::SIGABRT, SI_USER, None),
        _ => (Signal::SIGTRAP, 1, None),
    }
}

#[cfg(test)]
mod fault_tests {
    use super::*;
    use crate::target::signals::describe_for;

    #[test]
    fn mach_fault_translation_matches_darwin_xnu_si_codes() {
        let (sig, code, addr) = translate_mach_fault(EXC_BAD_ACCESS, [1, 0xdead]);
        assert_eq!((sig, code, addr), (Signal::SIGSEGV, 1, Some(0xdead)));
        assert_eq!(
            describe_for(
                TargetOs::Macos,
                &sig.name_for(TargetOs::Macos),
                sig.number(),
                code,
                addr,
                None
            ),
            "SIGSEGV (SEGV_MAPERR) at 0xdead"
        );

        let (sig, code, addr) = translate_mach_fault(EXC_BAD_ACCESS, [2, 0x2000]);
        assert_eq!((sig, code, addr), (Signal::MACOS_SIGBUS, 2, Some(0x2000)));
        assert_eq!(
            describe_for(
                TargetOs::Macos,
                &sig.name_for(TargetOs::Macos),
                sig.number(),
                code,
                addr,
                None
            ),
            "SIGBUS (BUS_ADRERR) at 0x2000"
        );

        let (sig, code, addr) = translate_mach_fault(EXC_BAD_ACCESS, [0x101, 0x2003]);
        assert_eq!((sig, code, addr), (Signal::MACOS_SIGBUS, 1, Some(0x2003)));
        assert_eq!(
            describe_for(
                TargetOs::Macos,
                &sig.name_for(TargetOs::Macos),
                sig.number(),
                code,
                addr,
                None
            ),
            "SIGBUS (BUS_ADRALN) at 0x2003"
        );

        let (sig, code, _) = translate_mach_fault(EXC_ARITHMETIC, [2, 0]);
        assert_eq!((sig, code), (Signal::SIGFPE, 1));
        assert_eq!(
            describe_for(
                TargetOs::Macos,
                &sig.name_for(TargetOs::Macos),
                sig.number(),
                code,
                None,
                None
            ),
            "SIGFPE (FPE_FLTDIV)"
        );
    }
}
