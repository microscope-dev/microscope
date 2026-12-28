//! OS-neutral syscall tracing engine dispatch seam.
//!
//! Routes each engine (`bpf`, `ptrace`, `proc`, `breakpoints`) to the host OS
//! implementation when supported on the target platform, and returns explicit
//! unsupported errors otherwise — so individual OS backends only implement
//! engines they genuinely support.

pub use crate::process_atlas::syscall_stacks as stacks;
pub use crate::target::syscall_sink::Sink;
pub use crate::target::syscall_types::{Finished, Target, TraceOptions};

#[must_use]
pub fn monotonic() -> u64 {
    super::monotonic_ns()
}

pub mod bpf {
    pub use crate::target::syscall_types::{
        Attachment, BpfOptions, Exceptions, SMALLEST_BPF_RING as SMALLEST_RING, Shed,
    };

    #[cfg(target_os = "linux")]
    pub use super::super::linux::syscalls::bpf::{
        BpfError, Engine, Missing, Probe, fdinfo, setcap_command, trace_held, trace_running,
        trace_running_many, verified_instructions,
    };

    #[cfg(not(target_os = "linux"))]
    mod unsupported {
        use std::sync::atomic::AtomicBool;

        use super::super::{Finished, Sink, TraceOptions};
        use super::BpfOptions;

        const UNAVAILABLE: &str = "Linux eBPF syscall tracing is not available on this platform";

        #[derive(Debug, Clone, PartialEq, Eq)]
        pub enum Missing {
            Unsupported(String),
        }

        impl Missing {
            #[must_use]
            pub const fn needs_capabilities(&self) -> bool {
                let _ = self;
                false
            }
        }

        impl std::fmt::Display for Missing {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    Self::Unsupported(platform) => {
                        write!(f, "Linux eBPF is unavailable on {platform}")
                    }
                }
            }
        }

        #[derive(Debug, Clone, PartialEq, Eq)]
        pub struct Probe {
            pub release: String,
        }

        impl Probe {
            #[must_use]
            pub fn read() -> Self {
                Self {
                    release: super::super::super::os_product_version()
                        .unwrap_or_else(|| "this platform".to_owned()),
                }
            }

            #[must_use]
            pub fn missing(&self) -> Option<Missing> {
                Some(Missing::Unsupported(self.release.clone()))
            }

            pub fn check(&self) -> Result<(), BpfError> {
                Err(BpfError::Unavailable(UNAVAILABLE.to_owned()))
            }
        }

        #[must_use]
        pub const fn setcap_command() -> String {
            String::new()
        }

        #[derive(Debug, thiserror::Error)]
        pub enum BpfError {
            #[error("{0}")]
            Unavailable(String),
        }

        #[derive(Debug)]
        pub struct Engine;

        impl Engine {
            pub fn load(_options: &TraceOptions, _engine: BpfOptions) -> Result<Self, BpfError> {
                Err(BpfError::Unavailable(UNAVAILABLE.to_owned()))
            }

            #[must_use]
            pub const fn session(&self) -> Option<u32> {
                None
            }

            #[must_use]
            pub const fn compatible(&self, _options: &TraceOptions, _engine: BpfOptions) -> bool {
                false
            }

            pub fn trace_running(
                &mut self,
                _pid: u32,
                _options: &TraceOptions,
                _engine: BpfOptions,
                _stop: &AtomicBool,
                _sink: &mut dyn Sink,
            ) -> Result<Finished, BpfError> {
                Err(BpfError::Unavailable(UNAVAILABLE.to_owned()))
            }

            pub fn trace_running_many(
                &mut self,
                _pids: &[u32],
                _options: &TraceOptions,
                _engine: BpfOptions,
                _stop: &AtomicBool,
                _sink: &mut dyn Sink,
            ) -> Result<Finished, BpfError> {
                Err(BpfError::Unavailable(UNAVAILABLE.to_owned()))
            }

            pub fn trace_held(
                &mut self,
                _pid: u32,
                _options: &TraceOptions,
                _engine: BpfOptions,
                _stop: &AtomicBool,
                _sink: &mut dyn Sink,
            ) -> Result<Finished, BpfError> {
                Err(BpfError::Unavailable(UNAVAILABLE.to_owned()))
            }
        }

        pub fn trace_running(
            _pid: u32,
            _options: &TraceOptions,
            _engine: BpfOptions,
            _stop: &AtomicBool,
            _sink: &mut dyn Sink,
        ) -> Result<Finished, BpfError> {
            Err(BpfError::Unavailable(UNAVAILABLE.to_owned()))
        }

        pub fn trace_running_many(
            _pids: &[u32],
            _options: &TraceOptions,
            _engine: BpfOptions,
            _stop: &AtomicBool,
            _sink: &mut dyn Sink,
        ) -> Result<Finished, BpfError> {
            Err(BpfError::Unavailable(UNAVAILABLE.to_owned()))
        }

        pub fn trace_held(
            _pid: u32,
            _options: &TraceOptions,
            _engine: BpfOptions,
            _stop: &AtomicBool,
            _sink: &mut dyn Sink,
        ) -> Result<Finished, BpfError> {
            Err(BpfError::Unavailable(UNAVAILABLE.to_owned()))
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub use unsupported::*;
}

pub mod ptrace {
    pub use super::{Finished, Target, TraceOptions, monotonic};

    #[cfg(target_os = "linux")]
    pub use super::super::linux::syscalls::ptrace::{TraceError, trace, trace_held};

    #[cfg(not(target_os = "linux"))]
    #[derive(Debug, thiserror::Error)]
    pub enum TraceError {
        #[error("{0}")]
        Unsupported(&'static str),
    }

    #[cfg(not(target_os = "linux"))]
    pub fn trace(
        _target: Target,
        _options: &TraceOptions,
        _stop: &std::sync::atomic::AtomicBool,
        _sink: &mut impl super::Sink,
    ) -> Result<Finished, TraceError> {
        Err(TraceError::Unsupported(
            "ptrace syscall tracing is Linux-only",
        ))
    }

    #[cfg(not(target_os = "linux"))]
    pub const fn trace_held(
        _pid: u32,
        _options: &TraceOptions,
        _stop: &std::sync::atomic::AtomicBool,
        _sink: &mut impl super::Sink,
    ) -> Result<Finished, TraceError> {
        Err(TraceError::Unsupported(
            "ptrace syscall tracing is Linux-only",
        ))
    }
}

pub mod proc {
    pub use crate::target::syscall_types::DEFAULT_PROC_INTERVAL as DEFAULT_INTERVAL;

    #[cfg(target_os = "linux")]
    pub use super::super::linux::syscalls::proc::sample_running;

    #[cfg(not(target_os = "linux"))]
    pub fn sample_running(
        _pids: &[u32],
        _interval: std::time::Duration,
        _trace: &super::TraceOptions,
        _stop: &std::sync::atomic::AtomicBool,
        _sink: &mut impl super::Sink,
    ) -> Result<(), String> {
        Err("proc syscall sampling is Linux-only".to_owned())
    }
}

pub mod breakpoints {
    #[cfg(target_os = "macos")]
    pub use super::super::macos::syscalls::breakpoints::*;

    #[cfg(not(target_os = "macos"))]
    mod unsupported {
        use std::fmt;
        use std::sync::atomic::AtomicBool;

        use super::super::{Finished, Sink, TraceOptions};

        const UNSUPPORTED: &str = "breakpoint syscall tracing is only supported on macOS";

        #[derive(Debug)]
        pub struct BreakpointError(&'static str);

        impl fmt::Display for BreakpointError {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.0)
            }
        }

        pub const fn trace_held_with(
            _pid: u32,
            _options: &TraceOptions,
            _access_table: &crate::backend::ProcessAccessTable,
            _stop: &AtomicBool,
            _sink: &mut impl Sink,
        ) -> Result<Finished, BreakpointError> {
            Err(BreakpointError(UNSUPPORTED))
        }

        pub const fn trace_running_with(
            _pid: u32,
            _options: &TraceOptions,
            _access_table: &crate::backend::ProcessAccessTable,
            _stop: &AtomicBool,
            _sink: &mut impl Sink,
        ) -> Result<Finished, BreakpointError> {
            Err(BreakpointError(UNSUPPORTED))
        }

        pub const fn trace_running_many_with(
            _pids: &[u32],
            _options: &TraceOptions,
            _access_table: &crate::backend::ProcessAccessTable,
            _stop: &AtomicBool,
            _sink: &mut impl Sink,
        ) -> Result<Finished, BreakpointError> {
            Err(BreakpointError(UNSUPPORTED))
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub use unsupported::*;
}
