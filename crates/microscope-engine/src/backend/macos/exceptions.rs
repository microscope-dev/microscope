//! Shared [`MachExceptionSession`] primitive powering both Phase 4 debugging
//! (`SuspendAndBatch` + `ReplyNow` signal pass-through) and Phase 8 syscall
//! tracing (`ReplyNow` 100% inline at ~12–14 µs/call).
//!
//! Manages dual-mask Mach exception ports (MIG 2407/2507 with inline arm64
//! state for `EXC_MASK_BREAKPOINT`, MIG 2405/2505 for remaining masks),
//! strict RAII port `urefs` accounting, `kqueue` `NOTE_EXIT` monitoring, and
//! preload child handoff reception.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use nix::sys::wait::WaitStatus;

use crate::{Error, Result};

use super::sys::{
    self, EXC_MASK_ARITHMETIC, EXC_MASK_BAD_ACCESS, EXC_MASK_BAD_INSTRUCTION, EXC_MASK_BREAKPOINT,
    EXC_MASK_SOFTWARE, KERN_SUCCESS, KernError, MACH_RCV_TIMED_OUT, ReceiveRight,
    SavedExceptionPorts, SendOnceRight, SendRight, SuspendToken,
};
use super::task::MacosTask;
use super::wire::{
    ARM_THREAD_STATE64_FLAVOR, ArmThreadState64, DecodedException, DecodedMessage,
    EXCEPTION_DEFAULT, EXCEPTION_STATE_IDENTITY, MACH_EXCEPTION_CODES,
    MSG_ID_EXCEPTION_RAISE_STATE_IDENTITY, PreloadHandoff, decode_message, encode_reply_2505,
    encode_reply_2507,
};

pub const EXC_DEFAULT_BEHAVIOR: u32 = EXCEPTION_DEFAULT | MACH_EXCEPTION_CODES;
pub const EXC_STATE_IDENTITY_BEHAVIOR: u32 = EXCEPTION_STATE_IDENTITY | MACH_EXCEPTION_CODES;
/// `THREAD_STATE_NONE` from Apple SDK `<mach/arm/thread_status.h>` (5 on arm64).
pub const THREAD_STATE_NONE: i32 = 5;

// Never include `EXC_MASK_CRASH`: XNU delivers `EXC_CRASH` synchronously inside
// `exit1()` when a process terminates from any fatal signal (including external
// `SIGKILL` or forwarded `SIGTERM`/`SIGSEGV`), which would block process exit on
// the debugger's exception port instead of letting `waitpid`/`kqueue` observe it.
pub const OTHER_EXCEPTION_MASKS: u32 =
    EXC_MASK_BAD_ACCESS | EXC_MASK_BAD_INSTRUCTION | EXC_MASK_ARITHMETIC | EXC_MASK_SOFTWARE;

pub const ALL_EXCEPTION_MASKS: u32 = EXC_MASK_BREAKPOINT | OTHER_EXCEPTION_MASKS;

/// Owned Mach exception message with RAII port guards so every received
/// complex message releases its +1 kernel `urefs` on `thread_port` and
/// `task_port` even if dropped early.
#[derive(Debug)]
pub struct PendingException {
    pub msg_id: i32,
    pub reply_port: Option<SendOnceRight>,
    pub thread_port: SendRight,
    pub task_port: SendRight,
    pub exception: i32,
    pub code_count: usize,
    pub codes: [i64; 2],
    pub inline_state: Option<ArmThreadState64>,
    pub thread_id: u64,
    pub task_pid: Option<u32>,
}

impl PendingException {
    pub(super) fn from_decoded(decoded: &DecodedException) -> Option<Self> {
        // Wrap all three raw port names into RAII handles before returning early
        // so a malformed/dead port never leaks the sibling kernel urefs.
        let thread_port = SendRight::from_raw(decoded.thread_port);
        let task_port = SendRight::from_raw(decoded.task_port);
        let reply_port = SendOnceRight::from_raw(decoded.reply_port);
        let (Some(thread_port), Some(task_port)) = (thread_port, task_port) else {
            return None;
        };
        let thread_id = sys::thread_identifier_info(&thread_port).map_or(0, |(tid, _)| tid);
        let task_pid = sys::pid_for_task_port(&task_port).ok();
        Some(Self {
            msg_id: decoded.msg_id,
            reply_port,
            thread_port,
            task_port,
            exception: decoded.exception,
            code_count: decoded.code_count,
            codes: decoded.code,
            inline_state: decoded.inline_state,
            thread_id,
            task_pid,
        })
    }

    /// Sends the MIG 2505 or 2507 reply, optionally forwarding/swallowing a BSD
    /// signal via `ptrace(PT_THUPDATE)` first. Consumes `self`, releasing the
    /// thread/task send-right `urefs`.
    pub fn reply(
        mut self,
        kern_return: i32,
        updated_state: Option<&ArmThreadState64>,
        bsd_signal: Option<(i32, i32)>,
    ) -> std::result::Result<(), KernError> {
        if let Some((pid, sig)) = bsd_signal {
            let _ = sys::ptrace_thupdate(pid, self.thread_port.as_raw(), sig);
        }
        let Some(reply_port) = self.reply_port.take() else {
            return Ok(());
        };
        let result = if self.msg_id == MSG_ID_EXCEPTION_RAISE_STATE_IDENTITY {
            let state = updated_state
                .copied()
                .or(self.inline_state)
                .unwrap_or_default();
            let buf = encode_reply_2507(reply_port.as_raw(), kern_return, &state);
            sys::mach_msg_send(&buf)
        } else {
            let buf = encode_reply_2505(reply_port.as_raw(), kern_return);
            sys::mach_msg_send(&buf)
        };
        if result.is_ok() {
            // `MACH_MSG_TYPE_MOVE_SEND_ONCE` moved the send-once right to the kernel.
            let _ = reply_port.into_raw();
        } else {
            drop(reply_port);
        }
        result
    }
}

/// Fast-path vs. batched-stop decision returned by [`ExceptionHandler::on_exception`].
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "stack-allocated zero-heap exception reply disposition on hot Mach IPC path"
)]
pub enum ExcDisposition {
    /// Reply immediately on the receiver thread without `task_suspend2`.
    ReplyNow {
        kern_return: i32,
        updated_state: Option<ArmThreadState64>,
        bsd_signal: Option<(i32, i32)>,
    },
    /// Acquire `task_suspend2`, drain concurrent exceptions for up to 1 ms,
    /// and deliver the batch to [`ExceptionHandler::on_batch_ready`].
    SuspendAndBatch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessExit {
    Exited(i32),
    Signaled(i32, bool),
}

pub trait ExceptionHandler: Send + 'static {
    fn on_exception(&mut self, exc: &PendingException) -> ExcDisposition;

    fn on_batch_ready(&mut self, batch: Vec<PendingException>, suspend: Option<SuspendToken>);

    fn on_preload_handoff(
        &mut self,
        handoff: PreloadHandoff,
        task_port: SendRight,
        reply_port: Option<SendOnceRight>,
    ) {
        let _ = (handoff, task_port);
        if let Some(reply) = reply_port {
            let msg = super::wire::encode_preload_go_ahead(reply.as_raw());
            if sys::mach_msg_send(&msg).is_ok() {
                let _ = reply.into_raw();
            }
        }
    }

    fn on_process_exit(&mut self, pid: u32, exit: ProcessExit);

    /// Invoked once `P_LEXIT` / `SZOMB` is observed so any held Mach exceptions or
    /// `task_suspend2` tokens are released before waiting for final exit status.
    fn on_process_exiting(&mut self) {}

    /// Invoked on the exception thread when `stop` is requested while `exc_port`
    /// is still alive, allowing clean detach (restore bytes/ports + drain queued
    /// exceptions before closing `exc_port`).
    fn on_stop(&mut self, _exc_port: &ReceiveRight) {}
}

/// Mask used by Phase 8 syscall tracing (`EXC_MASK_BREAKPOINT` + `EXC_MASK_SOFTWARE`).
pub const SYSCALL_EXCEPTION_MASKS: u32 = EXC_MASK_BREAKPOINT | EXC_MASK_SOFTWARE;

/// Installs minimal syscall-tracing exception ports on `task`:
/// - `EXC_MASK_BREAKPOINT` -> 2407/2507 (`ARM_THREAD_STATE64` inline)
/// - `EXC_MASK_SOFTWARE` -> 2405/2505 (for BSD `EXC_SOFT_SIGNAL` forwarding)
pub fn install_syscall_ports(
    task: &MacosTask,
    exc_port: &ReceiveRight,
) -> Result<SavedExceptionPorts> {
    let send = exc_port
        .make_send_right()
        .map_err(|e| Error::internal(format!("make_send_right(exc_port) failed: {e}")))?;
    install_syscall_ports_send_right(task, &send)
}

/// Installs minimal syscall-tracing exception ports using an existing send right.
pub fn install_syscall_ports_send_right(
    task: &MacosTask,
    send: &SendRight,
) -> Result<SavedExceptionPorts> {
    let saved = task
        .with_port(|t| sys::get_exception_ports(t, SYSCALL_EXCEPTION_MASKS))?
        .map_err(|e| Error::internal(format!("task_get_exception_ports failed: {e}")))?;

    task.with_port(|t| -> Result<()> {
        sys::set_exception_ports(
            t,
            EXC_MASK_BREAKPOINT,
            Some(send),
            EXC_STATE_IDENTITY_BEHAVIOR,
            ARM_THREAD_STATE64_FLAVOR,
        )
        .map_err(|e| {
            Error::internal(format!("task_set_exception_ports(BREAKPOINT) failed: {e}"))
        })?;
        sys::set_exception_ports(
            t,
            EXC_MASK_SOFTWARE,
            Some(send),
            EXC_DEFAULT_BEHAVIOR,
            THREAD_STATE_NONE,
        )
        .map_err(|e| Error::internal(format!("task_set_exception_ports(SOFTWARE) failed: {e}")))?;
        Ok(())
    })??;
    Ok(saved)
}

/// Drains and handles any already-queued exception messages on `exc_port`
/// non-blockingly using `callback` (used during clean detach after restoring
/// code bytes and exception ports).
pub fn drain_pending_exceptions(exc_port: &ReceiveRight, mut on_exc: impl FnMut(PendingException)) {
    let mut buf = [0_u8; 1024];
    for _ in 0..256 {
        match sys::mach_msg_recv(exc_port, &mut buf, Some(0)) {
            Ok(n) => {
                let slice = buf.get(..n).unwrap_or_default();
                if let Ok(DecodedMessage::Exception(decoded)) = decode_message(slice)
                    && let Some(exc) = PendingException::from_decoded(&decoded)
                {
                    on_exc(exc);
                }
            }
            Err(_) => break,
        }
    }
}

/// Installs dual-mask exception ports on `task`:
/// - `EXC_MASK_BREAKPOINT` -> 2407/2507 (`EXCEPTION_STATE_IDENTITY | MACH_EXCEPTION_CODES`, `ARM_THREAD_STATE64`)
/// - Remaining masks -> 2405/2505 (`EXCEPTION_DEFAULT | MACH_EXCEPTION_CODES`)
pub fn install_dual_mask_ports(
    task: &MacosTask,
    exc_port: &ReceiveRight,
) -> Result<SavedExceptionPorts> {
    let send = exc_port
        .make_send_right()
        .map_err(|e| Error::internal(format!("make_send_right(exc_port) failed: {e}")))?;
    install_dual_mask_send_right(task, &send)
}

/// Installs dual-mask exception ports on `task` using an existing send right to
/// the exception port (used when re-arming a freshly replaced `execve` task).
pub fn install_dual_mask_send_right(
    task: &MacosTask,
    send: &SendRight,
) -> Result<SavedExceptionPorts> {
    let saved = task
        .with_port(|t| sys::get_exception_ports(t, ALL_EXCEPTION_MASKS))?
        .map_err(|e| Error::internal(format!("task_get_exception_ports failed: {e}")))?;

    task.with_port(|t| -> Result<()> {
        sys::set_exception_ports(
            t,
            EXC_MASK_BREAKPOINT,
            Some(send),
            EXC_STATE_IDENTITY_BEHAVIOR,
            ARM_THREAD_STATE64_FLAVOR,
        )
        .map_err(|e| {
            Error::internal(format!("task_set_exception_ports(BREAKPOINT) failed: {e}"))
        })?;
        sys::set_exception_ports(
            t,
            OTHER_EXCEPTION_MASKS,
            Some(send),
            EXC_DEFAULT_BEHAVIOR,
            THREAD_STATE_NONE,
        )
        .map_err(|e| Error::internal(format!("task_set_exception_ports(OTHER) failed: {e}")))?;
        Ok(())
    })??;
    Ok(saved)
}

/// Clears all debugger-managed Mach exception ports on `task` to `MACH_PORT_NULL`
/// so a `SIGKILL`ed or exiting inferior never forwards residual `brk #0` traps to
/// macOS `ReportCrash`.
pub fn clear_exception_ports(task: &MacosTask) {
    let _ = task.with_port(|t| {
        let _ = sys::set_exception_ports(
            t,
            ALL_EXCEPTION_MASKS,
            None,
            EXC_DEFAULT_BEHAVIOR,
            THREAD_STATE_NONE,
        );
    });
}

/// Restores previously saved exception ports on `task` during clean detach.
pub fn restore_exception_ports(task: &MacosTask, saved: &SavedExceptionPorts) {
    let _ = task.with_port(|t| {
        let _ = sys::set_exception_ports(
            t,
            ALL_EXCEPTION_MASKS,
            None,
            EXC_DEFAULT_BEHAVIOR,
            THREAD_STATE_NONE,
        );
        for idx in 0..saved.masks.len() {
            if let (Some(&mask), Some(port), Some(&behavior), Some(&flavor)) = (
                saved.masks.get(idx),
                saved.ports.get(idx),
                saved.behaviors.get(idx),
                saved.flavors.get(idx),
            ) && mask != 0
            {
                let _ = sys::set_exception_ports(
                    t,
                    mask,
                    port.as_ref(),
                    behavior.cast_unsigned(),
                    flavor,
                );
            }
        }
    });
}

/// Dedicated Mach exception receiver thread handle.
pub struct MachExceptionSession {
    stop: Arc<AtomicBool>,
    failed: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl MachExceptionSession {
    pub fn spawn<H: ExceptionHandler>(
        task: Arc<MacosTask>,
        exc_port: ReceiveRight,
        handoff_port: Option<Arc<ReceiveRight>>,
        handler: H,
    ) -> Result<Self> {
        Self::spawn_with_reap(task, exc_port, handoff_port, handler, true)
    }

    /// Spawns an exception receiver loop that monitors process exit via `kqueue`
    /// `NOTE_EXIT` and `process_exited` WITHOUT calling `waitpid(WNOHANG)` (so a
    /// sibling `Child::wait()` reaper keeps ownership of the exit status).
    pub fn spawn_non_reaping<H: ExceptionHandler>(
        task: Arc<MacosTask>,
        exc_port: ReceiveRight,
        handoff_port: Option<Arc<ReceiveRight>>,
        handler: H,
    ) -> Result<Self> {
        Self::spawn_with_reap(task, exc_port, handoff_port, handler, false)
    }

    fn spawn_with_reap<H: ExceptionHandler>(
        task: Arc<MacosTask>,
        exc_port: ReceiveRight,
        handoff_port: Option<Arc<ReceiveRight>>,
        mut handler: H,
        reap_waitpid: bool,
    ) -> Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let failed = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let failed_flag = Arc::clone(&failed);

        let thread = thread::Builder::new()
            .name(format!("microscope-mach-exc-{}", task.pid()))
            .spawn(move || {
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_exception_loop(
                        &task,
                        &exc_port,
                        handoff_port.as_deref(),
                        &stop_flag,
                        &mut handler,
                        reap_waitpid,
                    );
                }));
                if run.is_err() {
                    failed_flag.store(true, Ordering::Release);
                }
            })
            .map_err(|e| Error::internal(format!("failed to spawn Mach exception thread: {e}")))?;

        Ok(Self {
            stop,
            failed,
            thread: Some(thread),
        })
    }

    #[must_use]
    pub fn failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    pub fn stop_and_join(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for MachExceptionSession {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

fn run_exception_loop<H: ExceptionHandler>(
    task: &MacosTask,
    exc_port: &ReceiveRight,
    handoff_port: Option<&ReceiveRight>,
    stop: &AtomicBool,
    handler: &mut H,
    reap_waitpid: bool,
) {
    let pid = task.pid();
    let kq = sys::kqueue_create().ok();
    if let Some(ref kq) = kq {
        let _ = sys::kqueue_watch_exit(kq, pid);
    }

    let mut buf = [0_u8; 1024];

    while !stop.load(Ordering::Acquire) {
        // 1. Poll optional preload handoff port non-blockingly for spawned children.
        if let Some(hport) = handoff_port {
            drain_handoff_port(hport, handler);
        }

        // 2. Receive next Mach exception message (short timeout so stop/exit checks stay snappy).
        match sys::mach_msg_recv(exc_port, &mut buf, Some(10)) {
            Ok(n) => {
                let slice = buf.get(..n).unwrap_or_default();
                match decode_message(slice) {
                    Ok(DecodedMessage::Exception(decoded)) => {
                        let Some(exc) = PendingException::from_decoded(&decoded) else {
                            continue;
                        };
                        match handler.on_exception(&exc) {
                            ExcDisposition::ReplyNow {
                                kern_return,
                                updated_state,
                                bsd_signal,
                            } => {
                                let _ = exc.reply(kern_return, updated_state.as_ref(), bsd_signal);
                            }
                            ExcDisposition::SuspendAndBatch => {
                                let suspend = task.suspend().ok();
                                let mut batch = vec![exc];
                                drain_concurrent_exceptions(exc_port, &mut batch, &mut buf);
                                handler.on_batch_ready(batch, suspend);
                            }
                        }
                    }
                    Ok(DecodedMessage::PreloadHandoff(handoff)) => {
                        let tp = SendRight::from_raw(handoff.task_port);
                        let rp = SendOnceRight::from_raw(handoff.reply_port);
                        if let Some(tp) = tp {
                            handler.on_preload_handoff(handoff, tp, rp);
                        }
                    }
                    Err(_) => {}
                }
            }
            Err(KernError(code)) if code == MACH_RCV_TIMED_OUT => {}
            Err(_) => break,
        }

        // 3. Check for target process exit via waitpid(WNOHANG) or kqueue NOTE_EXIT.
        if let Some(exit) = poll_process_exit(pid, kq.as_ref(), reap_waitpid, handler) {
            handler.on_process_exit(pid, exit);
            break;
        }
    }

    handler.on_stop(exc_port);
}

fn drain_concurrent_exceptions(
    exc_port: &ReceiveRight,
    batch: &mut Vec<PendingException>,
    buf: &mut [u8],
) {
    // `task_suspend2` has already frozen every thread in the task; drain any
    // concurrent exceptions already queued on `exc_port` without sleeping.
    while batch.len() < 64 {
        match sys::mach_msg_recv(exc_port, buf, Some(0)) {
            Ok(n) => {
                let slice = buf.get(..n).unwrap_or_default();
                if let Ok(DecodedMessage::Exception(decoded)) = decode_message(slice)
                    && let Some(exc) = PendingException::from_decoded(&decoded)
                {
                    batch.push(exc);
                }
            }
            Err(_) => break,
        }
    }
}

fn drain_handoff_port<H: ExceptionHandler>(hport: &ReceiveRight, handler: &mut H) {
    let mut buf = [0_u8; 256];
    for _ in 0..16 {
        match sys::mach_msg_recv(hport, &mut buf, Some(0)) {
            Ok(n) => {
                let slice = buf.get(..n).unwrap_or_default();
                if let Ok(DecodedMessage::PreloadHandoff(handoff)) = decode_message(slice) {
                    let tp = SendRight::from_raw(handoff.task_port);
                    let rp = SendOnceRight::from_raw(handoff.reply_port);
                    if let Some(tp) = tp {
                        handler.on_preload_handoff(handoff, tp, rp);
                    }
                }
            }
            Err(_) => break,
        }
    }
}

fn poll_process_exit<H: ExceptionHandler>(
    pid: u32,
    kq: Option<&nix::sys::event::Kqueue>,
    reap_waitpid: bool,
    handler: &mut H,
) -> Option<ProcessExit> {
    let check_wait_and_kqueue = || -> Option<ProcessExit> {
        if reap_waitpid
            && let Ok(raw_pid) = i32::try_from(pid)
            && let Ok(Some(status)) = sys::waitpid_status(raw_pid, true)
        {
            match status {
                WaitStatus::Exited(_, code) => return Some(ProcessExit::Exited(code)),
                WaitStatus::Signaled(_, sig, core) => {
                    return Some(ProcessExit::Signaled(sig as i32, core));
                }
                _ => {}
            }
        }
        if let Some(kq) = kq
            && let Ok(Some((exited_pid, raw_status))) = sys::kqueue_poll_exit(kq, Duration::ZERO)
            && exited_pid == pid
        {
            if reap_waitpid
                && let Ok(raw_pid) = i32::try_from(pid)
                && let Ok(Some(status)) = sys::waitpid_status(raw_pid, true)
            {
                return match status {
                    WaitStatus::Exited(_, code) => Some(ProcessExit::Exited(code)),
                    WaitStatus::Signaled(_, sig, core) => {
                        Some(ProcessExit::Signaled(sig as i32, core))
                    }
                    _ => Some(decode_wait4_status(raw_status)),
                };
            }
            return Some(decode_wait4_status(raw_status));
        }
        None
    };

    if let Some(exit) = check_wait_and_kqueue() {
        return Some(exit);
    }
    if sys::process_exited(pid) {
        // Release any held Mach exception replies and `task_suspend2` guard first so
        // a dying inferior can complete `exit1()`.
        handler.on_process_exiting();
        // In XNU, `proc_pidinfo(PROC_PIDTBSDINFO)` returns `None` as soon as
        // `exit1()` sets `P_LEXIT`—before VM teardown finishes setting `SZOMB`,
        // posting `NOTE_EXIT`, or waking `waitpid(WNOHANG)`. Wait for the kernel
        // exit status to publish (returns `ECHILD` immediately if already reaped)
        // so we never clobber a real signal or exit code with `Exited(0)`.
        if reap_waitpid
            && let Ok(raw_pid) = i32::try_from(pid)
            && let Ok(Some(status)) = sys::waitpid_status(raw_pid, false)
        {
            match status {
                WaitStatus::Exited(_, code) => return Some(ProcessExit::Exited(code)),
                WaitStatus::Signaled(_, sig, core) => {
                    return Some(ProcessExit::Signaled(sig as i32, core));
                }
                _ => {}
            }
        }
        if let Some(kq) = kq
            && let Ok(Some((exited_pid, raw_status))) =
                sys::kqueue_poll_exit(kq, Duration::from_millis(250))
            && exited_pid == pid
        {
            return Some(decode_wait4_status(raw_status));
        }
        return Some(check_wait_and_kqueue().unwrap_or(ProcessExit::Exited(0)));
    }
    None
}

pub const fn decode_wait4_status(raw_status: i32) -> ProcessExit {
    let term_sig = raw_status & 0x7f;
    if term_sig == 0 {
        ProcessExit::Exited((raw_status >> 8) & 0xff)
    } else if term_sig != 0x7f {
        ProcessExit::Signaled(term_sig, (raw_status & 0x80) != 0)
    } else {
        ProcessExit::Exited(0)
    }
}

/// Ensures `KERN_SUCCESS` constant is exported cleanly for callers.
pub const REPLY_HANDLED: i32 = KERN_SUCCESS;
/// Kernel return indicating the exception was not handled (e.g., forward crash to OS).
pub const REPLY_NOT_HANDLED: i32 = 5; // KERN_FAILURE
