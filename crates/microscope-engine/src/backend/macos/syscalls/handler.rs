//! Inline `MachExceptionSession` syscall tracer (`SyscallBreakerHandler`) for
//! macOS arm64.
//!
//! Patches `brk #0` onto selected `svc #0x80` stub entry/exit instructions in
//! `libsystem_kernel.dylib` and `/usr/lib/dyld`, emulates each replaced
//! instruction inline via MIG 2407/2507 `ReplyNow` (~45–50 µs/call), forwards
//! BSD signals via `PT_THUPDATE`, tracks `fork`/`execve`/`siglongjmp`, and
//! restores all modified bytes and exception ports on clean detach.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::sync::mpsc::Sender;

use crate::model::{Pid, Tid};
use crate::syscalls::captures::{self, Limits, Memory};
use crate::syscalls::{
    Abi, CallSet, Capture, EventFlags, Loss, Outcome, ProcessEnd, ReadAt, SyscallEvent, SyscallId,
    TraceEvent,
};

use super::super::ProcessAccessTable;
use super::super::exceptions::{
    ExcDisposition, ExceptionHandler, PendingException, ProcessExit, REPLY_HANDLED,
    REPLY_NOT_HANDLED, drain_pending_exceptions, install_syscall_ports_send_right,
    restore_exception_ports,
};
use super::super::sys::{self, ReceiveRight, SavedExceptionPorts, SendRight, SuspendToken};
use super::super::task::MacosTask;
use super::super::tid_map::DarwinTidMap;
use super::super::wire::{ArmThreadState64, EXC_BREAKPOINT, EXC_SOFTWARE};
use super::stubs::{EntryInsn, ExitInsn, StubKind, SyscallStub, cpsr_carry, scan_process_stubs};

/// ARM64 `brk #0` instruction encoding (`0xd420_0000`).
const BRK_0: [u8; 4] = 0xd420_0000_u32.to_le_bytes();

/// XNU `EXC_SOFT_SIGNAL` exception subcode (`codes[0]`).
const EXC_SOFT_SIGNAL: i64 = 0x10003;

const DARWIN_SIGTRAP: i32 = 5;
const DARWIN_SIGSTOP: i32 = 17;
const DARWIN_EBUSY: i32 = 16;

/// Darwin BSD syscall numbers with special control-flow semantics.
const BSD_SYS_EXIT: u32 = 1;
const BSD_SYS_EXECVE: u32 = 59;
const BSD_SYS_SIGRETURN: u32 = 184;
const BSD_SYS_POSIX_SPAWN: u32 = 244;

/// Mach traps that return a port handle or timestamp rather than `kern_return_t`.
const fn mach_returns_kern_return(trap: u32) -> bool {
    !matches!(trap, 26 | 27 | 28 | 29 | 92)
}

#[derive(Debug, Clone, Copy)]
pub(super) enum TrapSite {
    Entry { kind: StubKind, insn: EntryInsn },
    Exit { insn: ExitInsn },
}

#[derive(Debug)]
struct InFlightCall {
    call: SyscallId,
    args: [u64; 6],
    entered_ns: u64,
    sp: u64,
    captured: Vec<Capture>,
    returns_kern_return: bool,
}

struct TaskPortMemory<'a>(&'a SendRight);

impl Memory for TaskPortMemory<'_> {
    fn read(&mut self, address: u64, buffer: &mut [u8]) -> std::io::Result<usize> {
        sys::mach_vm_read(self.0, address, buffer)
            .map_err(|e| std::io::Error::other(format!("mach_vm_read({address:#x}): {e}")))
    }
}

/// Patched stub state for one traced macOS process.
pub(super) struct TracedProcess {
    pub task: Arc<MacosTask>,
    pub saved_ports: Option<SavedExceptionPorts>,
    pub sites: HashMap<u64, TrapSite>,
    pub patched_originals: Vec<(u64, [u8; 4])>,
    pub tid_map: Arc<DarwinTidMap>,
    pub expect_attach_sigstop: bool,
    pub ptraced: bool,
    pub pending_exec_path: Option<Arc<str>>,
    pub last_task_port_raw: u32,
    pub exited: bool,
}

impl TracedProcess {
    pub fn seed_leader_thread(&self) {
        let pid = self.task.pid();
        let _ = self.task.with_port(|tp| {
            if let Ok(threads) = sys::task_threads(tp)
                && let Some(first) = threads.first()
                && let Ok((tid, _)) = sys::thread_identifier_info(first)
            {
                let _ = self.tid_map.map(pid, tid, true);
            }
        });
    }
}

/// Output of [`scan_and_patch_stubs`]: `(trap_sites, patched_originals, unmatched)`.
pub(super) type PatchedStubs = (HashMap<u64, TrapSite>, Vec<(u64, [u8; 4])>, u64);

/// Scans `task` for `svc #0x80` stubs matching `calls` and patches them in one
/// 16 KiB page-batched pass.
pub(super) fn scan_and_patch_stubs(
    task: &MacosTask,
    calls: &CallSet,
) -> crate::Result<PatchedStubs> {
    let scan = scan_process_stubs(task);
    let any_bsd = any_bsd_selected(calls);

    let mut sites = HashMap::new();
    let mut originals = Vec::new();
    let mut patches: Vec<(u64, &[u8])> = Vec::new();

    for stub in scan.stubs {
        if !stub_selected(stub, calls, any_bsd) {
            continue;
        }
        if sites.contains_key(&stub.entry_addr) || sites.contains_key(&stub.exit_addr) {
            continue;
        }
        sites.insert(
            stub.entry_addr,
            TrapSite::Entry {
                kind: stub.kind,
                insn: stub.entry_insn,
            },
        );
        originals.push((stub.entry_addr, stub.entry_orig));
        patches.push((stub.entry_addr, &BRK_0));

        // Non-returning syscalls (`exit`, `sigreturn`) never reach `exit_addr`.
        let skip_exit = matches!(
            stub.kind,
            StubKind::BsdDirect(nr)
                if u32::from(nr) == BSD_SYS_EXIT || u32::from(nr) == BSD_SYS_SIGRETURN
        );
        if !skip_exit {
            sites.insert(
                stub.exit_addr,
                TrapSite::Exit {
                    insn: stub.exit_insn,
                },
            );
            originals.push((stub.exit_addr, stub.exit_orig));
            patches.push((stub.exit_addr, &BRK_0));
        }
    }

    if !patches.is_empty() {
        task.patch_instructions(&patches)?;
    }

    Ok((sites, originals, scan.unmatched))
}

fn any_bsd_selected(calls: &CallSet) -> bool {
    calls.iter().any(|id| id.abi == Abi::DarwinBsd)
}

fn stub_selected(stub: SyscallStub, calls: &CallSet, any_bsd: bool) -> bool {
    match stub.kind {
        StubKind::BsdDirect(nr) => calls.contains(SyscallId::new(Abi::DarwinBsd, u32::from(nr))),
        StubKind::MachDirect(nr) => calls.contains(SyscallId::new(Abi::DarwinMach, u32::from(nr))),
        StubKind::BsdIndirect => any_bsd || calls.contains(SyscallId::new(Abi::DarwinBsd, 0)),
    }
}

/// Configuration passed into [`SyscallBreakerHandler`].
pub(super) struct BreakerConfig {
    pub calls: CallSet,
    pub limits: Limits,
    pub verbose: bool,
    pub follow: bool,
    pub stacks: Option<super::stacks::SharedStacks>,
    pub kept_per_second: Option<u32>,
}

/// Per-second simple rate-limiter for `--syscall-cap`.
struct RateLimiter {
    limit: u32,
    window_start_ns: u64,
    kept_in_window: u32,
    dropped_in_window: u64,
}

impl RateLimiter {
    const fn new(limit: u32) -> Self {
        Self {
            limit,
            window_start_ns: 0,
            kept_in_window: 0,
            dropped_in_window: 0,
        }
    }

    /// Returns `(keep, flushed_loss_count)` for an event at `now_ns`.
    fn allow(&mut self, now_ns: u64) -> (bool, u64) {
        if self.window_start_ns == 0 {
            self.window_start_ns = now_ns;
        }
        let mut flushed = 0;
        if now_ns.saturating_sub(self.window_start_ns) >= 1_000_000_000 {
            flushed = std::mem::take(&mut self.dropped_in_window);
            self.window_start_ns = now_ns;
            self.kept_in_window = 0;
        }
        if self.kept_in_window < self.limit {
            self.kept_in_window += 1;
            (true, flushed)
        } else {
            self.dropped_in_window += 1;
            (false, flushed)
        }
    }
}

/// Raw stack snapshot captured while a thread is stopped on syscall exit,
/// unwound asynchronously on the consumer thread so target threads resume
/// immediately after `ReplyNow`.
pub(super) struct RawSyscallStack {
    pub pid: u32,
    pub state: ArmThreadState64,
    pub bytes: Vec<u8>,
}

/// Event queued from the Mach exception thread to the consumer drain loop.
pub(super) struct QueuedEvent {
    pub event: TraceEvent,
    pub raw_stack: Option<RawSyscallStack>,
}

/// Unwinds a [`RawSyscallStack`] on the consumer thread using `stacks`.
pub(super) fn unwind_raw_stack(
    stacks: &super::stacks::SharedStacks,
    raw: &RawSyscallStack,
) -> crate::syscalls::CallStack {
    let regs_obj = crate::arch::Registers::Aarch64(raw.state.to_registers(0));
    let registers: Vec<_> = regs_obj.register_file().iter().collect();
    let sample = crate::unwind::sample::SampledState {
        registers: &registers,
        stack: &raw.bytes,
        chain: &[],
        others: None,
    };
    let mut guard = stacks
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.unwind_sampled(Pid::new(raw.pid), sample, None)
}

/// Inline Mach exception handler for macOS arm64 syscall tracing.
pub(super) struct SyscallBreakerHandler {
    root_pid: u32,
    exc_send: SendRight,
    access_table: ProcessAccessTable,
    processes: BTreeMap<u32, TracedProcess>,
    in_flight: HashMap<(u32, u64), Vec<InFlightCall>>,
    config: BreakerConfig,
    limiter: Option<RateLimiter>,
    events: Sender<QueuedEvent>,
    detached: bool,
}

impl SyscallBreakerHandler {
    pub fn new(
        root_pid: u32,
        exc_send: SendRight,
        initial: TracedProcess,
        access_table: ProcessAccessTable,
        config: BreakerConfig,
        events: Sender<QueuedEvent>,
    ) -> Self {
        let limiter = config.kept_per_second.map(RateLimiter::new);
        let mut processes = BTreeMap::new();
        processes.insert(root_pid, initial);
        Self {
            root_pid,
            exc_send,
            access_table,
            processes,
            in_flight: HashMap::new(),
            config,
            limiter,
            events,
            detached: false,
        }
    }

    fn map_tid(&self, pid: u32, darwin_tid: u64) -> Tid {
        self.processes.get(&pid).map_or_else(
            || Tid::new(pid),
            |proc| proc.tid_map.map(pid, darwin_tid, false),
        )
    }

    fn capture_raw_stack(
        &self,
        pid: u32,
        task_port: &SendRight,
        state: &ArmThreadState64,
    ) -> Option<RawSyscallStack> {
        self.config.stacks.as_ref()?;
        let mut stack_buf = [0_u8; 4096];
        let copied = MacosTask::read_stack_from_port(task_port, state.sp, &mut stack_buf);
        let bytes = stack_buf.get(..copied).unwrap_or_default().to_vec();
        Some(RawSyscallStack {
            pid,
            state: *state,
            bytes,
        })
    }

    fn try_follow_spawned_child(&mut self, child_pid: u32, now: u64) {
        if !self.config.follow || self.processes.contains_key(&child_pid) {
            return;
        }
        let Some(child_task) = self
            .access_table
            .lookup_task(child_pid)
            .or_else(|| MacosTask::attach_pid(child_pid).ok().map(Arc::new))
        else {
            return;
        };
        self.access_table.register_task(&child_task);
        let Ok(raw_tp) = child_task.with_port(SendRight::as_raw) else {
            return;
        };
        let Ok(saved_ports) = install_syscall_ports_send_right(&child_task, &self.exc_send) else {
            return;
        };
        let suspend = child_task.suspend().ok();
        let Ok((sites, originals, unmatched)) =
            scan_and_patch_stubs(&child_task, &self.config.calls)
        else {
            drop(suspend);
            restore_exception_ports(&child_task, &saved_ports);
            return;
        };
        let tid_map = self.access_table.tid_map();
        let child_proc = TracedProcess {
            task: Arc::clone(&child_task),
            saved_ports: Some(saved_ports),
            sites,
            patched_originals: originals,
            tid_map,
            expect_attach_sigstop: false,
            ptraced: false,
            pending_exec_path: None,
            last_task_port_raw: raw_tp,
            exited: false,
        };
        child_proc.seed_leader_thread();
        drop(suspend);
        if unmatched > 0 {
            self.emit(TraceEvent::Lost {
                time: now,
                count: unmatched,
                why: Loss::Unseen,
            });
        }
        self.processes.insert(child_pid, child_proc);
    }

    fn emit(&self, event: TraceEvent) {
        let _ = self.events.send(QueuedEvent {
            event,
            raw_stack: None,
        });
    }

    fn allow_call(&mut self, now: u64) -> bool {
        if let Some(ref mut limiter) = self.limiter {
            let (keep, flushed) = limiter.allow(now);
            if flushed > 0 {
                self.emit(TraceEvent::Lost {
                    time: now,
                    count: flushed,
                    why: Loss::Capped,
                });
            }
            return keep;
        }
        true
    }

    fn emit_call(&mut self, event: SyscallEvent) {
        if self.allow_call(event.time()) {
            self.emit(TraceEvent::Call(event));
        }
    }

    fn handle_unknown_child_breakpoint(
        &mut self,
        exc: &PendingException,
        child_pid: u32,
    ) -> ExcDisposition {
        let Some(mut state) = exc.inline_state else {
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_NOT_HANDLED,
                updated_state: None,
                bsd_signal: None,
            };
        };

        // Forked child inherited parent's COW patched pages and task exception port.
        let parent_template = self
            .processes
            .get(&self.root_pid)
            .or_else(|| self.processes.values().next());
        let Some(template) = parent_template else {
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_NOT_HANDLED,
                updated_state: None,
                bsd_signal: None,
            };
        };

        let sites_clone = template.sites.clone();
        let originals_clone = template.patched_originals.clone();

        if !self.config.follow {
            // Unpatch child's COW pages and clear its exception ports so it runs untraced.
            if let Ok(cloned_tp) = exc.task_port.try_clone() {
                let child_task = MacosTask::from_handoff(child_pid, cloned_tp, None, None);
                let restore: Vec<(u64, &[u8])> = originals_clone
                    .iter()
                    .map(|(addr, bytes)| (*addr, bytes.as_slice()))
                    .collect();
                let _ = child_task.patch_instructions(&restore);
                let _ = child_task.with_port(|tp| {
                    let _ = sys::set_exception_ports(
                        tp,
                        super::super::exceptions::SYSCALL_EXCEPTION_MASKS,
                        None,
                        super::super::exceptions::EXC_DEFAULT_BEHAVIOR,
                        super::super::exceptions::THREAD_STATE_NONE,
                    );
                });
            }
            // Leave `state.pc` unchanged so the child re-executes the restored instruction.
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_HANDLED,
                updated_state: Some(state),
                bsd_signal: None,
            };
        }

        // Adopt the forked child into `self.processes`.
        let Ok(cloned_tp) = exc.task_port.try_clone() else {
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_HANDLED,
                updated_state: Some(state),
                bsd_signal: None,
            };
        };
        let raw_tp = cloned_tp.as_raw();
        let child_task = Arc::new(MacosTask::from_handoff(child_pid, cloned_tp, None, None));
        self.access_table.register_task(&child_task);
        let tid_map = self.access_table.tid_map();
        let child_proc = TracedProcess {
            task: child_task,
            saved_ports: None,
            sites: sites_clone,
            patched_originals: originals_clone,
            tid_map,
            expect_attach_sigstop: false,
            ptraced: false,
            pending_exec_path: None,
            last_task_port_raw: raw_tp,
            exited: false,
        };
        child_proc.seed_leader_thread();
        self.processes.insert(child_pid, child_proc);

        self.emit(TraceEvent::Spawn {
            parent_thread: Tid::new(self.root_pid),
            parent: Pid::new(self.root_pid),
            child: Tid::new(child_pid),
            thread: false,
            time: sys::monotonic_ns(),
        });

        // Now handle the child's breakpoint trap normally.
        self.handle_known_breakpoint(exc, child_pid, &mut state)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "handles entry and exit syscall breakpoint emulation, argument capture, and event emission inline"
    )]
    fn handle_known_breakpoint(
        &mut self,
        exc: &PendingException,
        pid: u32,
        state: &mut ArmThreadState64,
    ) -> ExcDisposition {
        let pc = state.pc;
        let site = self
            .processes
            .get(&pid)
            .and_then(|p| p.sites.get(&pc).copied());

        let Some(site) = site else {
            // Not one of our patched syscall stubs — forward to OS/debugger.
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_NOT_HANDLED,
                updated_state: None,
                bsd_signal: None,
            };
        };

        let now = sys::monotonic_ns();
        let thread = self.map_tid(pid, exc.thread_id);
        let process = Pid::new(pid);

        match site {
            TrapSite::Entry { kind, insn } => {
                insn.emulate(state, pc);
                let (call, args, returns_kern_return) = match kind {
                    StubKind::BsdDirect(nr) => (
                        SyscallId::new(Abi::DarwinBsd, u32::from(nr)),
                        [
                            state.x[0], state.x[1], state.x[2], state.x[3], state.x[4], state.x[5],
                        ],
                        false,
                    ),
                    StubKind::MachDirect(nr) => (
                        SyscallId::new(Abi::DarwinMach, u32::from(nr)),
                        [
                            state.x[0], state.x[1], state.x[2], state.x[3], state.x[4], state.x[5],
                        ],
                        mach_returns_kern_return(u32::from(nr)),
                    ),
                    StubKind::BsdIndirect => {
                        let real_nr = u32::try_from(state.x[0]).unwrap_or(u32::MAX);
                        let call = SyscallId::new(Abi::DarwinBsd, real_nr);
                        if !self.config.calls.contains(call) {
                            return ExcDisposition::ReplyNow {
                                kern_return: REPLY_HANDLED,
                                updated_state: Some(*state),
                                bsd_signal: None,
                            };
                        }
                        (
                            call,
                            [
                                state.x[1], state.x[2], state.x[3], state.x[4], state.x[5],
                                state.x[6],
                            ],
                            false,
                        )
                    }
                };

                let mut mem = TaskPortMemory(&exc.task_port);
                let mut captured = captures::capture(
                    call,
                    &args,
                    ReadAt::Entry,
                    None,
                    self.config.limits,
                    self.config.verbose,
                    &mut mem,
                );

                // `posix_spawn(pid_t *pid, const char *path, ...)`: capture `path` at arg 1
                // if `specs` didn't already capture it.
                if call == SyscallId::new(Abi::DarwinBsd, BSD_SYS_POSIX_SPAWN)
                    && args[1] != 0
                    && !captured.iter().any(|c| c.arg == 1)
                {
                    let (bytes, cstate) =
                        read_c_string(&mut mem, args[1], self.config.limits.string.max(256));
                    captured.push(Capture {
                        arg: 1,
                        when: ReadAt::Entry,
                        state: cstate,
                        bytes: Arc::from(bytes),
                    });
                }

                // Track `execve` path for `TraceEvent::Exec` on post-exec SIGTRAP.
                if call == SyscallId::new(Abi::DarwinBsd, BSD_SYS_EXECVE)
                    && let Some(path_cap) = captured.iter().find(|c| c.arg == 0)
                    && let Some(proc) = self.processes.get_mut(&pid)
                {
                    let path_str = String::from_utf8_lossy(&path_cap.bytes).into_owned();
                    proc.pending_exec_path = Some(Arc::from(path_str));
                }

                // Non-returning syscalls emit immediately without pushing onto `in_flight`.
                if call.abi == Abi::DarwinBsd
                    && (call.number == BSD_SYS_SIGRETURN || call.number == BSD_SYS_EXIT)
                {
                    let outcome = if call.number == BSD_SYS_EXIT {
                        Outcome::ProcessExited
                    } else {
                        Outcome::Returned(0)
                    };
                    self.emit_call(SyscallEvent {
                        thread,
                        process,
                        call,
                        args,
                        captured,
                        outcome,
                        entered: Some(now),
                        exited: (call.number == BSD_SYS_SIGRETURN).then_some(now),
                        stack: None,
                        flags: EventFlags::default(),
                    });
                    return ExcDisposition::ReplyNow {
                        kern_return: REPLY_HANDLED,
                        updated_state: Some(*state),
                        bsd_signal: None,
                    };
                }

                self.in_flight
                    .entry((pid, exc.thread_id))
                    .or_default()
                    .push(InFlightCall {
                        call,
                        args,
                        entered_ns: now,
                        sp: state.sp,
                        captured,
                        returns_kern_return,
                    });

                ExcDisposition::ReplyNow {
                    kern_return: REPLY_HANDLED,
                    updated_state: Some(*state),
                    bsd_signal: None,
                }
            }
            TrapSite::Exit { insn } => {
                let carry = cpsr_carry(state.cpsr);
                let ret_x0 = state.x[0];
                let sp = state.sp;
                insn.emulate(state, pc);

                let frame = self
                    .in_flight
                    .get_mut(&(pid, exc.thread_id))
                    .and_then(|stack| {
                        // Prune deeper frames abandoned by `siglongjmp`.
                        while stack.last().is_some_and(|top| top.sp < sp) {
                            stack.pop();
                        }
                        stack.pop()
                    });

                let Some(mut frame) = frame else {
                    return ExcDisposition::ReplyNow {
                        kern_return: REPLY_HANDLED,
                        updated_state: Some(*state),
                        bsd_signal: None,
                    };
                };

                let outcome = match frame.call.abi {
                    Abi::DarwinBsd => Outcome::of_darwin_bsd(ret_x0, carry),
                    Abi::DarwinMach => {
                        Outcome::of_darwin_mach(ret_x0.cast_signed(), frame.returns_kern_return)
                    }
                    _ => Outcome::of_return(ret_x0.cast_signed()),
                };

                let mut mem = TaskPortMemory(&exc.task_port);
                let exit_captures = captures::capture(
                    frame.call,
                    &frame.args,
                    ReadAt::Exit,
                    Some(outcome),
                    self.config.limits,
                    self.config.verbose,
                    &mut mem,
                );
                frame.captured.extend(exit_captures);

                // On successful `posix_spawn`, read `*arg0` (`pid_t`) and emit `TraceEvent::Spawn`.
                if frame.call == SyscallId::new(Abi::DarwinBsd, BSD_SYS_POSIX_SPAWN)
                    && matches!(outcome, Outcome::Returned(0))
                    && frame.args[0] != 0
                {
                    let mut pid_buf = [0_u8; 4];
                    if sys::mach_vm_read(&exc.task_port, frame.args[0], &mut pid_buf)
                        .is_ok_and(|n| n == 4)
                    {
                        let child_pid = i32::from_le_bytes(pid_buf);
                        if let Ok(child_u32) = u32::try_from(child_pid)
                            && child_u32 > 0
                        {
                            self.emit(TraceEvent::Spawn {
                                parent_thread: thread,
                                parent: process,
                                child: Tid::new(child_u32),
                                thread: false,
                                time: now,
                            });
                            self.try_follow_spawned_child(child_u32, now);
                        }
                    }
                }

                if self.allow_call(now) {
                    let raw_stack = self.capture_raw_stack(pid, &exc.task_port, state);
                    let _ = self.events.send(QueuedEvent {
                        event: TraceEvent::Call(SyscallEvent {
                            thread,
                            process,
                            call: frame.call,
                            args: frame.args,
                            captured: frame.captured,
                            outcome,
                            entered: Some(frame.entered_ns),
                            exited: Some(now),
                            stack: None,
                            flags: EventFlags::default(),
                        }),
                        raw_stack,
                    });
                }

                ExcDisposition::ReplyNow {
                    kern_return: REPLY_HANDLED,
                    updated_state: Some(*state),
                    bsd_signal: None,
                }
            }
        }
    }

    fn handle_software_exception(&mut self, exc: &PendingException, pid: u32) -> ExcDisposition {
        if exc.code_count < 2 || exc.codes[0] != EXC_SOFT_SIGNAL {
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_NOT_HANDLED,
                updated_state: None,
                bsd_signal: None,
            };
        }

        let sig = i32::try_from(exc.codes[1]).unwrap_or(0);
        let pid_i32 = i32::try_from(pid).unwrap_or(0);
        let now = sys::monotonic_ns();

        // 1. Swallow initial `PT_ATTACHEXC` `SIGSTOP`.
        if let Some(proc) = self.processes.get_mut(&pid)
            && proc.expect_attach_sigstop
            && sig == DARWIN_SIGSTOP
        {
            proc.expect_attach_sigstop = false;
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_HANDLED,
                updated_state: None,
                bsd_signal: Some((pid_i32, 0)),
            };
        }

        // 2. Handle post-`execve` `SIGTRAP` on replaced task port: re-arm exception
        // ports and re-scan/re-patch stubs in the new image!
        let is_exec_trap = sig == DARWIN_SIGTRAP
            && self.processes.get(&pid).is_some_and(|p| {
                p.pending_exec_path.is_some() || exc.task_port.as_raw() != p.last_task_port_raw
            });
        if is_exec_trap {
            self.handle_exec_rearm(exc, pid, now);
            return ExcDisposition::ReplyNow {
                kern_return: REPLY_HANDLED,
                updated_state: None,
                bsd_signal: Some((pid_i32, 0)),
            };
        }

        // 3. Emit and forward every real BSD signal cleanly (preserving SA_RESTART, EINTR, etc.).
        let thread = self.map_tid(pid, exc.thread_id);
        self.emit(TraceEvent::Signal {
            thread,
            process: Pid::new(pid),
            time: now,
            signal: sig,
            code: None,
            sender: None,
            info: None,
            stack: None,
        });

        ExcDisposition::ReplyNow {
            kern_return: REPLY_HANDLED,
            updated_state: None,
            bsd_signal: Some((pid_i32, sig)),
        }
    }

    fn handle_exec_rearm(&mut self, exc: &PendingException, pid: u32, now: u64) {
        let thread = self.map_tid(pid, exc.thread_id);
        let Some(proc) = self.processes.get_mut(&pid) else {
            return;
        };
        let path = proc
            .pending_exec_path
            .take()
            .or_else(|| sys::process_path(pid).map(|p| Arc::from(p.to_string_lossy().into_owned())))
            .unwrap_or_else(|| Arc::from(""));

        self.in_flight.retain(|&(p, _), _| p != pid);

        if let Ok(new_tp) = exc.task_port.try_clone() {
            let raw = new_tp.as_raw();
            let _ = proc.task.swap_task_port(new_tp);
            proc.last_task_port_raw = raw;
            if let Ok(saved) = install_syscall_ports_send_right(&proc.task, &self.exc_send) {
                proc.saved_ports = Some(saved);
            }
            if let Ok((sites, originals, unmatched)) =
                scan_and_patch_stubs(&proc.task, &self.config.calls)
            {
                proc.sites = sites;
                proc.patched_originals = originals;
                if unmatched > 0 {
                    self.emit(TraceEvent::Lost {
                        time: now,
                        count: unmatched,
                        why: Loss::Unseen,
                    });
                }
            }
        }

        self.emit(TraceEvent::Exec {
            thread,
            process: Pid::new(pid),
            time: now,
            path,
        });
    }

    /// Clean, zero-sleep detach for every traced process:
    /// 1. Suspend task
    /// 2. Page-batch restore every patched instruction
    /// 3. Drain any already-queued exceptions while `exc_port` is still alive
    /// 4. Resume task + `PT_DETACH` (using zero-sleep `SIGSTOP` sync on `EBUSY`)
    /// 5. Restore original exception ports
    fn restore_and_detach_all(&mut self, exc_port: &ReceiveRight) {
        if self.detached {
            return;
        }
        self.detached = true;

        let pids: Vec<u32> = self.processes.keys().copied().collect();
        for pid in pids {
            let Some(mut proc) = self.processes.remove(&pid) else {
                continue;
            };
            if proc.exited || sys::process_exited(pid) {
                continue;
            }

            let suspend = proc.task.suspend().ok();
            if !proc.patched_originals.is_empty() {
                let restore: Vec<(u64, &[u8])> = proc
                    .patched_originals
                    .iter()
                    .map(|(addr, bytes)| (*addr, bytes.as_slice()))
                    .collect();
                let _ = proc.task.patch_instructions(&restore);
                proc.patched_originals.clear();
            }
            proc.sites.clear();

            // Drain any exceptions queued before `task.suspend()`, replying so no
            // thread stays blocked waiting on our soon-to-be-closed `exc_port`.
            drain_pending_exceptions(exc_port, |exc| {
                let ep = exc.task_pid.unwrap_or(pid);
                let ep_i32 = i32::try_from(ep).unwrap_or(0);
                if exc.exception == EXC_SOFTWARE
                    && exc.code_count >= 2
                    && exc.codes[0] == EXC_SOFT_SIGNAL
                {
                    let sig = i32::try_from(exc.codes[1]).unwrap_or(0);
                    let fwd = if proc.expect_attach_sigstop && sig == DARWIN_SIGSTOP {
                        proc.expect_attach_sigstop = false;
                        0
                    } else {
                        sig
                    };
                    let _ = exc.reply(REPLY_HANDLED, None, Some((ep_i32, fwd)));
                } else {
                    // Original instruction is now restored at `state.pc`; resume there.
                    let _ = exc.reply(REPLY_HANDLED, None, None);
                }
            });

            if proc.ptraced {
                let pid_i32 = i32::try_from(pid).unwrap_or(0);
                drop(suspend);
                detach_ptraced_zero_sleep(pid_i32, &proc.task, proc.saved_ports.as_ref(), exc_port);
            } else {
                if let Some(ref saved) = proc.saved_ports {
                    restore_exception_ports(&proc.task, saved);
                }
                drop(suspend);
            }
        }

        // Final drain so no stray reply port is ever dropped without reply.
        drain_pending_exceptions(exc_port, |exc| {
            let _ = exc.reply(REPLY_HANDLED, None, None);
        });
    }
}

/// Detaches a `P_TRACED` process cleanly with zero `thread::sleep`:
/// tries `ptrace(PT_DETACH)` first; if XNU returns `EBUSY` because the target
/// is running (not `SSTOP`), delivers `SIGSTOP`, awaits `EXC_SOFT_SIGNAL` on
/// `exc_port`, restores exception ports, calls `PT_DETACH(0)`, and replies.
fn detach_ptraced_zero_sleep(
    pid: i32,
    task: &MacosTask,
    saved_ports: Option<&SavedExceptionPorts>,
    exc_port: &ReceiveRight,
) {
    match sys::ptrace_detach(pid, 0) {
        Err(err) if err.raw_os_error() == Some(DARWIN_EBUSY) => {}
        Ok(()) | Err(_) => {
            if let Some(saved) = saved_ports {
                restore_exception_ports(task, saved);
            }
            return;
        }
    }

    // Target is running under ptrace: stop it deterministically via SIGSTOP -> EXC_SOFT_SIGNAL.
    if sys::kill_process(pid, DARWIN_SIGSTOP).is_err() {
        if let Some(saved) = saved_ports {
            restore_exception_ports(task, saved);
        }
        return;
    }

    let mut buf = [0_u8; 1024];
    for _ in 0..32 {
        match sys::mach_msg_recv(exc_port, &mut buf, Some(100)) {
            Ok(n) => {
                let slice = buf.get(..n).unwrap_or_default();
                if let Ok(super::super::wire::DecodedMessage::Exception(decoded)) =
                    super::super::wire::decode_message(slice)
                    && let Some(exc) = PendingException::from_decoded(&decoded)
                {
                    if exc.exception == EXC_SOFTWARE
                        && exc.code_count >= 2
                        && exc.codes[0] == EXC_SOFT_SIGNAL
                    {
                        let sig = i32::try_from(exc.codes[1]).unwrap_or(0);
                        if sig == DARWIN_SIGSTOP {
                            if let Some(saved) = saved_ports {
                                restore_exception_ports(task, saved);
                            }
                            let _ = exc.reply(REPLY_HANDLED, None, Some((pid, 0)));
                            drain_pending_exceptions(exc_port, |extra| {
                                let _ = extra.reply(REPLY_HANDLED, None, None);
                            });
                            super::super::debug_handler::park_and_ptrace_detach(pid, 0);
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
    let _ = sys::ptrace_detach(pid, 0);
}

fn read_c_string(
    mem: &mut dyn Memory,
    address: u64,
    limit: usize,
) -> (Vec<u8>, crate::syscalls::CaptureState) {
    let mut out = Vec::new();
    let mut at = address;
    while out.len() < limit {
        let to_page = 4096 - usize::try_from(at % 4096).unwrap_or(0);
        let take = to_page.min(limit - out.len() + 1);
        let mut chunk = vec![0_u8; take];
        let Ok(n) = mem.read(at, &mut chunk) else {
            return if out.is_empty() {
                (Vec::new(), crate::syscalls::CaptureState::Unreadable)
            } else {
                (
                    out,
                    crate::syscalls::CaptureState::Truncated { wanted: u32::MAX },
                )
            };
        };
        chunk.truncate(n);
        if let Some(pos) = chunk.iter().position(|&b| b == 0) {
            if let Some(prefix) = chunk.get(..pos) {
                out.extend_from_slice(prefix);
            }
            return (out, crate::syscalls::CaptureState::Complete);
        }
        out.extend_from_slice(&chunk);
        if n < take {
            return (
                out,
                crate::syscalls::CaptureState::Truncated { wanted: u32::MAX },
            );
        }
        at = at.saturating_add(n as u64);
    }
    out.truncate(limit);
    (
        out,
        crate::syscalls::CaptureState::Truncated { wanted: u32::MAX },
    )
}

impl ExceptionHandler for SyscallBreakerHandler {
    fn on_exception(&mut self, exc: &PendingException) -> ExcDisposition {
        let pid = exc.task_pid.unwrap_or(self.root_pid);

        if exc.exception == EXC_BREAKPOINT {
            if !self.processes.contains_key(&pid) {
                return self.handle_unknown_child_breakpoint(exc, pid);
            }
            let Some(mut state) = exc.inline_state else {
                return ExcDisposition::ReplyNow {
                    kern_return: REPLY_NOT_HANDLED,
                    updated_state: None,
                    bsd_signal: None,
                };
            };
            return self.handle_known_breakpoint(exc, pid, &mut state);
        }

        if exc.exception == EXC_SOFTWARE {
            return self.handle_software_exception(exc, pid);
        }

        ExcDisposition::ReplyNow {
            kern_return: REPLY_NOT_HANDLED,
            updated_state: None,
            bsd_signal: None,
        }
    }

    fn on_batch_ready(&mut self, batch: Vec<PendingException>, _suspend: Option<SuspendToken>) {
        // SyscallBreakerHandler never requests `SuspendAndBatch`; reply defensively if called.
        for exc in batch {
            let _ = exc.reply(REPLY_NOT_HANDLED, None, None);
        }
    }

    fn on_process_exit(&mut self, pid: u32, exit: ProcessExit) {
        if let Some(proc) = self.processes.get_mut(&pid) {
            proc.exited = true;
        }
        self.in_flight.retain(|&(p, _), _| p != pid);
        let end = match exit {
            ProcessExit::Exited(code) => ProcessEnd::Exited(code),
            ProcessExit::Signaled(signal, core) => ProcessEnd::Killed { signal, core },
        };
        self.emit(TraceEvent::Exit {
            process: Pid::new(pid),
            time: sys::monotonic_ns(),
            end,
        });
    }

    fn on_stop(&mut self, exc_port: &ReceiveRight) {
        self.restore_and_detach_all(exc_port);
    }
}
