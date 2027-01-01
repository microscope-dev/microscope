//! Safe macOS arm64 `PT_DETACH` coordination.
//!
//! XNU requires a `P_LTRACED` target to be stopped in classic BSD `SSTOP`
//! before `ptrace(PT_DETACH, pid, NULL, sig)` will succeed (otherwise it
//! fails with `EBUSY`). Sending `kill(pid, SIGSTOP)` while threads are frozen
//! under `task_suspend2` or blocked in `mach_msg_rpc_from_kernel_body()` often
//! queues `SIGSTOP` on `p->p_siglist` without taking `AST_BSD` before EL0
//! return. Without a PC pin, a target stopped just before `_exit(code)` can
//! execute straight into `SYS_exit(code)`, where `exit1_internal()` sets
//! `p_xstat = W_EXITCODE(code, 0)` and then `unix_syscall_return` -> `bsd_ast()`
//! parks it in `SSTOP` for `SIGSTOP`; calling `PT_DETACH(pid, 0)` then clobbers
//! `p_xstat = 0` so the real parent reaps `0` instead of `code`.
//!
//! [`DetachPin`] eliminates that race without mutating target code pages by
//! arming an ARM64 hardware breakpoint (`BVR0`/`BCR0`) at each live thread's
//! stopped PC on a temporary `EXC_MASK_BREAKPOINT`-only exception port (with
//! `OTHER_EXCEPTION_MASKS` cleared to `MACH_PORT_NULL`). Any thread that
//! returns to EL0 before `SIGSTOP` takes effect traps before executing a single
//! user instruction, letting the detach loop re-deliver `SIGSTOP` and park the
//! process in `SSTOP` at its exact stopped PC.

use std::collections::BTreeMap;

use crate::ThreadId;
use crate::arch::aarch64::encode_bcr_enabled;
use crate::target::signals::Signal;

use super::debug_handler::HeldStop;
use super::exceptions::{
    EXC_DEFAULT_BEHAVIOR, OTHER_EXCEPTION_MASKS, PendingException, REPLY_HANDLED,
    THREAD_STATE_NONE, clear_exception_ports, drain_pending_exceptions, restore_exception_ports,
};
use super::sys::{self, ArmDebugState64, ReceiveRight, SavedExceptionPorts, SendRight};
use super::task::MacosTask;
use super::threads;
use super::wire::{EXC_SOFT_SIGNAL, EXC_SOFTWARE};

/// Temporary per-thread `BVR0` hardware breakpoint pin active while parking a
/// `P_LTRACED` target in BSD `SSTOP` for `PT_DETACH`.
pub(super) struct DetachPin {
    port: ReceiveRight,
    pinned_threads: Vec<SendRight>,
}

impl DetachPin {
    pub(super) fn arm(task: &MacosTask, held: &BTreeMap<ThreadId, HeldStop>) -> Option<Self> {
        let port = ReceiveRight::allocate().ok()?;
        let send = port.make_send_right().ok()?;
        task.with_port(|t| {
            let _ = sys::set_exception_ports(
                t,
                OTHER_EXCEPTION_MASKS,
                None,
                EXC_DEFAULT_BEHAVIOR,
                THREAD_STATE_NONE,
            );
            let _ = sys::set_exception_ports(
                t,
                sys::EXC_MASK_BREAKPOINT,
                Some(&send),
                EXC_DEFAULT_BEHAVIOR,
                THREAD_STATE_NONE,
            );
        })
        .ok()?;

        let mut pinned_threads = Vec::new();
        if let Ok(live) = threads::list_threads(task) {
            for thread in live {
                let tid = ThreadId::new(thread.thread_id);
                let pc = held
                    .get(&tid)
                    .and_then(|stop| stop.exc.inline_state.as_ref().map(|st| st.pc))
                    .or_else(|| {
                        threads::read_registers(&thread.port)
                            .ok()
                            .map(|regs| regs.program_counter().get())
                    });
                if let Some(pc) = pc {
                    let mut dbg = ArmDebugState64::default();
                    dbg.bvr[0] = pc & !3;
                    dbg.bcr[0] = encode_bcr_enabled();
                    if sys::thread_set_debug_state64(&thread.port, &dbg).is_ok() {
                        pinned_threads.push(thread.port);
                    }
                }
            }
        }
        Some(Self {
            port,
            pinned_threads,
        })
    }

    fn disarm(self, task: &MacosTask, saved_ports: Option<&SavedExceptionPorts>) {
        let zero = ArmDebugState64::default();
        for port in &self.pinned_threads {
            let _ = sys::thread_set_debug_state64(port, &zero);
        }
        if let Some(saved) = saved_ports {
            restore_exception_ports(task, saved);
        } else {
            clear_exception_ports(task);
        }
        drain_pending_exceptions(&self.port, |extra| {
            let _ = extra.reply(REPLY_HANDLED, None, None);
        });
    }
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
    wait_stopped_and_ptrace_detach(pid, None, None, None, forward_sig, false);
}

pub(super) fn wait_stopped_and_ptrace_detach(
    pid: i32,
    task: Option<&MacosTask>,
    saved_ports: Option<&SavedExceptionPorts>,
    pin: Option<DetachPin>,
    forward_sig: i32,
    already_signaled: bool,
) {
    let sigstop = Signal::MACOS_SIGSTOP.number();
    let mut should_detach = true;
    if already_signaled || sys::kill_process(pid, sigstop).is_ok() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(200);
        let mut buf = [0_u8; 1024];
        let mut spins: u32 = 0;
        while std::time::Instant::now() < deadline {
            match sys::waitpid_stopped(pid) {
                Ok(Some(nix::sys::wait::WaitStatus::Stopped(_, _))) => break,
                Ok(Some(
                    nix::sys::wait::WaitStatus::Exited(_, _)
                    | nix::sys::wait::WaitStatus::Signaled(_, _, _),
                ))
                | Err(_) => {
                    should_detach = false;
                    break;
                }
                Ok(_) => {}
            }
            if let Some(ref pin) = pin {
                let timeout_ms = u32::from(spins >= 4);
                spins = spins.saturating_add(1);
                if let Ok(n) = sys::mach_msg_recv(&pin.port, &mut buf, Some(timeout_ms)) {
                    let slice = buf.get(..n).unwrap_or_default();
                    if let Ok(super::wire::DecodedMessage::Exception(decoded)) =
                        super::wire::decode_message(slice)
                        && let Some(exc) = PendingException::from_decoded(&decoded)
                    {
                        let _ = sys::kill_process(pid, sigstop);
                        let _ = exc.reply(REPLY_HANDLED, None, None);
                        continue;
                    }
                }
                if timeout_ms == 0 {
                    std::thread::yield_now();
                }
            } else {
                std::thread::yield_now();
            }
        }
    }
    // Freeze the task via `task_suspend2` *before* clearing `BVR0`, draining
    // `pin.port`, and calling `PT_DETACH`. Under `P_LSIGEXC`, XNU can report
    // `Stopped(SIGSTOP)` via `waitpid` while the thread is still held only on
    // our `BVR0` Mach exception; holding `task_suspend2` across `disarm()` and
    // `PT_DETACH` guarantees zero user instructions execute until `PT_DETACH`
    // has cleared `P_LTRACED` and reparented the target back to its real parent.
    let hold = task.and_then(|t| t.suspend().ok());
    if let (Some(pin), Some(task)) = (pin, task) {
        pin.disarm(task, saved_ports);
    }
    if should_detach {
        let _ = sys::ptrace_detach(pid, forward_sig);
    }
    drop(hold);
}

/// Detaches a `P_TRACED` process cleanly when `exc_port` is still owned by the
/// caller (no waiter thread running yet): awaits `EXC_SOFT_SIGNAL` (if queued),
/// swaps in [`DetachPin`], swallows the pending `SIGSTOP` via `PT_THUPDATE`,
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
    // `EXC_SOFT_SIGNAL(SIGSTOP)` is queued on `exc_port`; installing `DetachPin`
    // and swallowing it with `PT_THUPDATE(0)` before parking and detaching
    // prevents XNU from re-delivering `SIGSTOP` to the untraced target or
    // letting the target advance into `SYS_exit` before `SSTOP`.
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
                            let ptraced = u32::try_from(pid).is_ok_and(sys::is_process_ptraced);
                            let pin = ptraced
                                .then(|| DetachPin::arm(task, &BTreeMap::new()))
                                .flatten();
                            if pin.is_none()
                                && let Some(saved) = saved_ports
                            {
                                restore_exception_ports(task, saved);
                            }
                            let _ = exc.reply(REPLY_HANDLED, None, Some((pid, 0)));
                            drain_pending_exceptions(exc_port, |extra| {
                                let _ = extra.reply(REPLY_HANDLED, None, None);
                            });
                            if ptraced {
                                wait_stopped_and_ptrace_detach(
                                    pid,
                                    Some(task),
                                    saved_ports,
                                    pin,
                                    forward_sig,
                                    false,
                                );
                            }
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
