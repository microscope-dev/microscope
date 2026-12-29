//! OS-neutral stop event constants, signal metadata, Linux `siginfo_t` decoding,
//! and syscall-entry/exit info structures shared across debugger and core-dump code.

use std::fmt;

use crate::ThreadId;
use crate::arch::Registers;
use crate::syscalls::table::X32_SYSCALL_BIT;
use crate::syscalls::{Abi, SyscallId};
use crate::target::signals::Signal;

/// Linux x86-64 `AUDIT_ARCH_X86_64` value (`0xc000_003e`).
pub const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
/// Linux `AArch64` `AUDIT_ARCH_AARCH64` value (`0xc000_00b7`).
pub const AUDIT_ARCH_AARCH64: u32 = 0xc000_00b7;

// Ptrace event codes (matching Linux `PTRACE_EVENT_*` constants).
pub const EVENT_FORK: i32 = 1;
pub const EVENT_VFORK: i32 = 2;
pub const EVENT_CLONE: i32 = 3;
pub const EVENT_EXEC: i32 = 4;
pub const EVENT_VFORK_DONE: i32 = 5;
pub const EVENT_EXIT: i32 = 6;
pub const EVENT_SECCOMP: i32 = 7;
pub const EVENT_STOP: i32 = 128;

// Linux `si_code` constants used to classify hardware/software traps and core-dump `siginfo_t`.
pub const SI_USER: i32 = 0;
pub const SI_TIMER: i32 = -2;
pub const SI_SIGIO: i32 = -5;
pub const SI_TKILL: i32 = -6;
pub const SI_KERNEL: i32 = 128;
pub const TRAP_BRKPT: i32 = 1;
pub const TRAP_TRACE: i32 = 2;
pub const TRAP_HWBKPT: i32 = 4;
pub const TRAP_HARDWARE_BREAKPOINT: i32 = TRAP_HWBKPT;
pub const TRAP_UNKNOWN: i32 = 5;

/// Linux x86-64 and `AArch64` `SYS_exit` and `SYS_futex` syscall numbers used when
/// inspecting Linux targets or ELF core dumps on any host OS.
pub const LINUX_X86_64_SYS_EXIT: u64 = 60;
pub const LINUX_X86_64_SYS_FUTEX: u64 = 202;
pub const LINUX_AARCH64_SYS_EXIT: u64 = 93;
pub const LINUX_AARCH64_SYS_FUTEX: u64 = 98;

pub const OP_ENTRY: u8 = 1;
pub const OP_EXIT: u8 = 2;
pub const OP_SECCOMP: u8 = 3;

#[derive(Debug, Clone, Copy)]
pub struct SyscallInfo {
    pub op: u8,
    pub arch: u32,
    pub number: u64,
    pub args: [u64; 6],
    pub value: i64,
}

#[must_use]
pub const fn syscall_from_registers(arch: u32, registers: &Registers) -> (SyscallId, [u64; 6]) {
    let info = SyscallInfo {
        op: OP_EXIT,
        arch,
        number: registers.syscall_number(crate::TargetOs::Linux),
        args: registers.syscall_arguments(arch),
        value: 0,
    };

    (call_id(&info), info.args)
}

#[must_use]
pub const fn call_id(info: &SyscallInfo) -> SyscallId {
    #[expect(clippy::cast_possible_truncation, reason = "call numbers are small")]
    let number = info.number as u32;
    if info.arch == AUDIT_ARCH_X86_64 {
        if number & X32_SYSCALL_BIT != 0 {
            SyscallId::new(Abi::X32, number & !X32_SYSCALL_BIT)
        } else {
            SyscallId::new(Abi::X86_64, number)
        }
    } else {
        SyscallId::new(Abi::X86_32, number)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct SignalMetadata {
    pub code: i32,
    pub sender: Option<i32>,
    pub fault_address: Option<u64>,
}

impl std::fmt::Debug for SignalMetadata {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        struct HexAddress(Option<u64>);
        impl std::fmt::Debug for HexAddress {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self.0 {
                    Some(address) => write!(f, "Some({address:#x})"),
                    None => f.write_str("None"),
                }
            }
        }
        f.debug_struct("SignalMetadata")
            .field("code", &self.code)
            .field("sender", &self.sender)
            .field("fault_address", &HexAddress(self.fault_address))
            .finish()
    }
}

/// Decodes a 128-byte Linux little-endian `siginfo_t` (used by both live Linux
/// `PTRACE_GETSIGINFO` and cross-platform Linux ELF `NT_SIGINFO` core dumps).
#[must_use]
pub const fn decode_siginfo(bytes: &[u8; 128]) -> (i32, SignalMetadata) {
    let [
        n0,
        n1,
        n2,
        n3,
        _,
        _,
        _,
        _,
        c0,
        c1,
        c2,
        c3,
        _,
        _,
        _,
        _,
        u0,
        u1,
        u2,
        u3,
        u4,
        u5,
        u6,
        u7,
        ..,
    ] = *bytes;
    let number = i32::from_le_bytes([n0, n1, n2, n3]);
    let code = i32::from_le_bytes([c0, c1, c2, c3]);
    let metadata = SignalMetadata {
        code,
        sender: if siginfo_names_sender(code) {
            Some(i32::from_le_bytes([u0, u1, u2, u3]))
        } else {
            None
        },
        fault_address: if siginfo_has_fault_address(number, code) {
            Some(u64::from_le_bytes([u0, u1, u2, u3, u4, u5, u6, u7]))
        } else {
            None
        },
    };

    (number, metadata)
}

#[must_use]
pub const fn siginfo_names_sender(code: i32) -> bool {
    code == SI_USER || (code < 0 && code != SI_TIMER && code != SI_SIGIO)
}

/// Returns whether a Linux `siginfo_t` populates `si_addr` for `(number, code)`.
///
/// Uses fixed Linux signal numbers (`SIGILL=4, SIGTRAP=5, SIGBUS=7, SIGFPE=8, SIGSEGV=11`)
/// so Linux ELF core dumps decode identically on macOS hosts.
#[must_use]
pub const fn siginfo_has_fault_address(number: i32, code: i32) -> bool {
    matches!(number, 4 | 5 | 7 | 8 | 11) && code > 0 && code != SI_KERNEL
}

#[derive(Clone, Copy)]
pub struct PendingSignal {
    pub signal: Signal,
    pub code: i32,
    pub sender: Option<i32>,
    pub fault_address: Option<u64>,
}

impl fmt::Debug for PendingSignal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        struct HexAddress(Option<u64>);
        impl fmt::Debug for HexAddress {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                match self.0 {
                    Some(address) => write!(f, "Some({address:#x})"),
                    None => f.write_str("None"),
                }
            }
        }
        f.debug_struct("PendingSignal")
            .field("signal", &self.signal)
            .field("code", &self.code)
            .field("sender", &self.sender)
            .field("fault_address", &HexAddress(self.fault_address))
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitEvent {
    Exited(ThreadId, i32),
    Signaled(ThreadId, Signal, bool),
    Stopped(ThreadId, Signal),
    PtraceEvent(ThreadId, Signal, i32),
    PtraceSyscall(ThreadId),
    /// A new thread will report its birth stop without a corresponding parent stop.
    ThreadDiscovered(ThreadId),
    Continued(ThreadId),
}

impl WaitEvent {
    #[must_use]
    pub const fn pid(&self) -> ThreadId {
        match *self {
            Self::Exited(tid, _)
            | Self::Signaled(tid, _, _)
            | Self::Stopped(tid, _)
            | Self::PtraceEvent(tid, _, _)
            | Self::PtraceSyscall(tid)
            | Self::ThreadDiscovered(tid)
            | Self::Continued(tid) => tid,
        }
    }
}

impl fmt::Display for WaitEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Exited(tid, code) => write!(f, "{tid} exited {code}"),
            Self::Signaled(tid, signal, core) => {
                let core = if core { ", core dumped" } else { "" };
                write!(f, "{tid} killed by {signal}{core}")
            }
            Self::Stopped(tid, signal) => write!(f, "{tid} stopped by {signal}"),
            Self::PtraceEvent(tid, signal, event) => {
                let name = match event {
                    EVENT_FORK => "FORK",
                    EVENT_VFORK => "VFORK",
                    EVENT_CLONE => "CLONE",
                    EVENT_EXEC => "EXEC",
                    EVENT_VFORK_DONE => "VFORK_DONE",
                    EVENT_EXIT => "EXIT",
                    EVENT_SECCOMP => "SECCOMP",
                    EVENT_STOP => "STOP",
                    _ => {
                        return write!(f, "{tid} stopped by ptrace event {event} with {signal}");
                    }
                };
                write!(f, "{tid} stopped by PTRACE_EVENT_{name}")
            }
            Self::PtraceSyscall(tid) => write!(f, "{tid} stopped at syscall"),
            Self::ThreadDiscovered(tid) => write!(f, "discovered thread {tid}"),
            Self::Continued(tid) => write!(f, "{tid} continued"),
        }
    }
}
