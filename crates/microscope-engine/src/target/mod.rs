//! Platform-neutral target traits, capabilities, and signal tables.

pub mod capability;
pub mod errno;
pub mod events;
#[cfg(test)]
pub(crate) mod fake;
pub mod perf_decode;
pub mod perf_types;
pub mod sample_event;
pub mod signals;
pub mod syscall_sink;
pub mod syscall_types;
pub mod tls;
pub mod traits;

pub use capability::{
    HardwareLayout, MacosVersionTier, PlatformCapabilities, Support, WatchTiming,
    classify_macos_version,
};
pub use errno::TargetErrno;
pub use events::{
    AUDIT_ARCH_AARCH64, AUDIT_ARCH_X86_64, EVENT_CLONE, EVENT_EXEC, EVENT_EXIT, EVENT_FORK,
    EVENT_SECCOMP, EVENT_STOP, EVENT_VFORK, EVENT_VFORK_DONE, LINUX_AARCH64_SYS_EXIT,
    LINUX_AARCH64_SYS_FUTEX, LINUX_X86_64_SYS_EXIT, LINUX_X86_64_SYS_FUTEX, OP_ENTRY, OP_EXIT,
    OP_SECCOMP, PendingSignal, SI_KERNEL, SI_SIGIO, SI_TIMER, SI_TKILL, SI_USER, SignalMetadata,
    SyscallInfo, TRAP_BRKPT, TRAP_HARDWARE_BREAKPOINT, TRAP_HWBKPT, TRAP_TRACE, TRAP_UNKNOWN,
    WaitEvent, call_id, decode_siginfo, siginfo_has_fault_address, siginfo_names_sender,
    syscall_from_registers,
};
pub use signals::{Signal, SignalPolicies, describe, describe_for};
pub use tls::{CLibrary, DESCRIPTOR_SIZE, ProcessServices, TlsError, TlsModule};
pub use traits::{
    AgentFiles, AnonymousCode, ControlOps, InspectionOps, LiveTraceOps, ModuleMapping,
    ProcessDiscovery, ProcessMappings, ProcessProgram, RuntimeEnvOps, TargetRead, Waiter,
    WaiterDriver,
};
