//! Shared OS-neutral syscall tracing helpers used by Linux (`bpf`, `ptrace`)
//! and macOS (`breakpoints`) backends.

#[cfg(any(target_os = "linux", test))]
use microscope_primitives::encoding::read_i32_le;

#[cfg(any(target_os = "linux", test))]
use crate::model::Pid;
#[cfg(any(target_os = "linux", test))]
use crate::syscalls::SyscallId;

const RATE_LIMIT_WINDOW_NS: u64 = 1_000_000_000;

/// Per-second tumbling-window rate limiter for `--syscall-cap`.
#[derive(Debug, Clone, Copy)]
pub struct RateLimiter {
    limit: u32,
    window_start_ns: u64,
    kept_in_window: u32,
    dropped_in_window: u64,
}

impl RateLimiter {
    #[must_use]
    pub const fn new(limit: u32) -> Self {
        Self {
            limit,
            window_start_ns: 0,
            kept_in_window: 0,
            dropped_in_window: 0,
        }
    }

    /// Evaluates an event at `now_ns`, returning `(keep, flushed_dropped_count)`
    /// where `flushed_dropped_count` is non-zero when a prior 1-second window
    /// closed with dropped events.
    pub fn allow(&mut self, now_ns: u64) -> (bool, u64) {
        if self.window_start_ns == 0 {
            self.window_start_ns = now_ns;
        }
        let mut flushed = 0;
        if now_ns.saturating_sub(self.window_start_ns) >= RATE_LIMIT_WINDOW_NS {
            flushed = std::mem::take(&mut self.dropped_in_window);
            self.window_start_ns = now_ns;
            self.kept_in_window = 0;
        }
        if self.kept_in_window < self.limit {
            self.kept_in_window += 1;
            (true, flushed)
        } else {
            self.dropped_in_window = self.dropped_in_window.saturating_add(1);
            (false, flushed)
        }
    }

    /// Drains any remaining dropped count in the current window (e.g. on detach/exit).
    #[cfg(any(target_os = "linux", test))]
    pub const fn flush(&mut self) -> u64 {
        std::mem::replace(&mut self.dropped_in_window, 0)
    }
}

/// Returns `true` for syscalls whose normal termination exits or replaces the
/// calling process image (`exit`, `exit_group`, `execve`, `execveat`).
#[cfg(any(target_os = "linux", test))]
#[must_use]
pub fn is_process_exiting_syscall(call: SyscallId) -> bool {
    call.name()
        .is_some_and(|name| matches!(name, "exit" | "exit_group" | "execve" | "execveat"))
}

/// Extracts `(si_code, sender_pid)` from a raw Linux `siginfo_t` prefix (at
/// least 20 bytes: `si_code` at byte offset 8, `si_pid` at byte offset 16 when
/// `si_code <= 0 && si_code != SI_TKILL_UNSPEC` / `-2`).
#[cfg(any(target_os = "linux", test))]
#[must_use]
pub fn decode_siginfo_code_and_sender(info: &[u8]) -> (Option<i32>, Option<Pid>) {
    let code = read_i32_le(info, 8);
    let sender = code
        .filter(|&code| code <= 0 && code != -2)
        .and_then(|_| read_i32_le(info, 16))
        .and_then(|pid| u32::try_from(pid).ok())
        .map(Pid::new);
    (code, sender)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syscalls::Abi;

    #[test]
    fn rate_limiter_caps_within_window_and_flushes_on_rollover() {
        let mut limiter = RateLimiter::new(2);
        assert_eq!(limiter.allow(100), (true, 0));
        assert_eq!(limiter.allow(200), (true, 0));
        assert_eq!(limiter.allow(300), (false, 0));
        assert_eq!(limiter.allow(400), (false, 0));
        assert_eq!(limiter.allow(100 + RATE_LIMIT_WINDOW_NS), (true, 2));
        assert_eq!(limiter.allow(100 + RATE_LIMIT_WINDOW_NS + 1), (true, 0));
        assert_eq!(limiter.allow(100 + RATE_LIMIT_WINDOW_NS + 2), (false, 0));
        assert_eq!(limiter.flush(), 1);
        assert_eq!(limiter.flush(), 0);
    }

    #[test]
    fn decode_siginfo_extracts_user_sender_and_ignores_kernel_codes() {
        let mut buf = [0_u8; 48];
        buf[8..12].copy_from_slice(&0_i32.to_le_bytes()); // SI_USER
        buf[16..20].copy_from_slice(&4242_i32.to_le_bytes());
        assert_eq!(
            decode_siginfo_code_and_sender(&buf),
            (Some(0), Some(Pid::new(4242)))
        );

        // Positive si_code (kernel-generated signal) has no user sender PID.
        buf[8..12].copy_from_slice(&1_i32.to_le_bytes());
        assert_eq!(decode_siginfo_code_and_sender(&buf), (Some(1), None));

        // SI_TIMER (-2) does not carry a sender PID at offset 16.
        buf[8..12].copy_from_slice(&(-2_i32).to_le_bytes());
        assert_eq!(decode_siginfo_code_and_sender(&buf), (Some(-2), None));

        assert_eq!(decode_siginfo_code_and_sender(&[0_u8; 4]), (None, None));
    }

    #[test]
    fn process_exiting_syscalls_classified() {
        assert!(is_process_exiting_syscall(SyscallId::new(Abi::X86_64, 59))); // execve
        assert!(is_process_exiting_syscall(SyscallId::new(Abi::X86_64, 60))); // exit
        assert!(is_process_exiting_syscall(SyscallId::new(Abi::X86_64, 231))); // exit_group
        assert!(!is_process_exiting_syscall(SyscallId::new(Abi::X86_64, 0))); // read
    }
}
