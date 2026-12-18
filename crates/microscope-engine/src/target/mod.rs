//! Platform-neutral target traits, capabilities, and signal tables.

pub mod capability;
pub mod errno;
pub mod events;
pub mod perf_decode;
pub mod perf_types;
pub mod signals;
pub mod syscall_sink;
pub mod tls;

pub use capability::{
    HardwareLayout, MacosVersionTier, PlatformCapabilities, Support, WatchTiming,
    classify_macos_version,
};
pub use errno::TargetErrno;
pub use events::{
    AUDIT_ARCH_X86_64, EVENT_CLONE, EVENT_EXEC, EVENT_EXIT, EVENT_FORK, EVENT_SECCOMP, EVENT_STOP,
    EVENT_VFORK, EVENT_VFORK_DONE, LINUX_X86_64_SYS_EXIT, LINUX_X86_64_SYS_FUTEX, OP_ENTRY,
    OP_EXIT, OP_SECCOMP, SI_KERNEL, SI_SIGIO, SI_TIMER, SI_TKILL, SI_USER, SignalMetadata,
    SyscallInfo, TRAP_BRKPT, TRAP_HWBKPT, TRAP_TRACE, TRAP_UNKNOWN, call_id, decode_siginfo,
    siginfo_has_fault_address, siginfo_names_sender, syscall_from_registers,
};
pub use signals::{Signal, SignalPolicies, describe, describe_for};
pub use tls::{CLibrary, DESCRIPTOR_SIZE, ProcessServices, TlsError, TlsModule};
