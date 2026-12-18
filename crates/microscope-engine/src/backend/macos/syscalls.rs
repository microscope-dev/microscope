//! Phase 2 placeholder for syscall tracing engines on macOS (replaced by the
//! stub-breakpoint syscall tracer in Phase 8).

#![allow(clippy::missing_const_for_fn, clippy::unused_self)]

pub use crate::process_atlas::syscall_stacks as stacks;
pub use crate::target::syscall_sink::Sink;
pub use ptrace::{Finished, Target, TraceOptions, monotonic};

pub mod seccomp {
    use crate::syscalls::CallSet;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Instruction {
        pub code: u16,
        pub jt: u8,
        pub jf: u8,
        pub k: u32,
    }

    #[must_use]
    pub fn filter(_calls: &CallSet) -> Vec<Instruction> {
        Vec::new()
    }

    #[must_use]
    pub fn filter_with_fd(_calls: &CallSet, _fd: Option<u32>) -> Vec<Instruction> {
        Vec::new()
    }
}

pub mod bpf {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use super::{Finished, Sink, TraceOptions};

    pub const SMALLEST_RING: u32 = 256 << 10;

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct Shed(pub u8);

    impl Shed {
        pub const STACKS: Self = Self(1);
        pub const STRINGS: Self = Self(2);
        pub const SAMPLED: Self = Self(4);
        pub const STREAM: Self = Self(8);

        #[must_use]
        pub const fn has(self, other: Self) -> bool {
            self.0 & other.0 == other.0
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Exceptions {
        pub slow: Duration,
        pub per_second: u32,
        pub examples_per_minute: Option<u32>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
    pub struct BpfOptions {
        pub count_only: bool,
        pub thread_stats: bool,
        pub stack_copy: bool,
        pub exceptions: Option<Exceptions>,
        pub streamed_per_second: Option<u32>,
        pub max_ring_bytes: Option<u32>,
        pub initial_go_layout: Option<super::super::bpf::sampler::RawGoLayout>,
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Missing {
        Kernel(String),
        Btf,
        Privileges(&'static str),
        UserNamespace,
        Lockdown,
    }

    impl std::fmt::Display for Missing {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Kernel(release) => write!(f, "Linux eBPF is unavailable on {release}"),
                Self::Btf => write!(f, "Linux BTF is unavailable on macOS"),
                Self::Privileges(missing) => write!(f, "this process {missing}"),
                Self::UserNamespace => write!(f, "Linux user namespaces are unavailable on macOS"),
                Self::Lockdown => write!(f, "the kernel is locked down"),
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct Attachment {
        pub functions: Vec<String>,
        pub reason: String,
    }

    impl Attachment {
        #[must_use]
        pub const fn name(&self) -> &'static str {
            if self.functions.is_empty() {
                "tp_btf"
            } else {
                "fentry"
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
                release: format!(
                    "macOS {}",
                    super::super::sys::os_product_version().unwrap_or_else(|| "unknown".to_owned())
                ),
            }
        }

        #[must_use]
        pub fn missing(&self) -> Option<Missing> {
            Some(Missing::Kernel(self.release.clone()))
        }

        pub fn check(&self) -> Result<(), BpfError> {
            Err(BpfError::Unavailable(
                "Linux eBPF syscall tracing is not available on macOS".to_owned(),
            ))
        }
    }

    #[must_use]
    pub fn setcap_command() -> String {
        String::new()
    }

    #[derive(Debug, thiserror::Error)]
    pub enum BpfError {
        #[error("{0}")]
        Unavailable(String),
        #[error("process {0} does not exist")]
        NoProcess(u32),
        #[error("loading the BPF programs failed: {0}")]
        Load(String),
        #[error("following what the program maps, for its stacks, failed: {0}")]
        Mappings(super::super::perf::OpenError),
    }

    #[derive(Debug)]
    pub struct Engine;

    impl Engine {
        pub fn load(_options: &TraceOptions, _engine: BpfOptions) -> Result<Self, BpfError> {
            Err(BpfError::Unavailable(
                "Linux eBPF syscall tracing is not available on macOS".to_owned(),
            ))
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
            Err(BpfError::Unavailable(
                "Linux eBPF syscall tracing is not available on macOS".to_owned(),
            ))
        }

        pub fn trace_running_many(
            &mut self,
            _pids: &[u32],
            _options: &TraceOptions,
            _engine: BpfOptions,
            _stop: &AtomicBool,
            _sink: &mut dyn Sink,
        ) -> Result<Finished, BpfError> {
            Err(BpfError::Unavailable(
                "Linux eBPF syscall tracing is not available on macOS".to_owned(),
            ))
        }

        pub fn trace_held(
            &mut self,
            _pid: u32,
            _options: &TraceOptions,
            _engine: BpfOptions,
            _stop: &AtomicBool,
            _sink: &mut dyn Sink,
        ) -> Result<Finished, BpfError> {
            Err(BpfError::Unavailable(
                "Linux eBPF syscall tracing is not available on macOS".to_owned(),
            ))
        }
    }

    pub fn trace_running(
        _pid: u32,
        _options: &TraceOptions,
        _engine: BpfOptions,
        _stop: &AtomicBool,
        _sink: &mut dyn Sink,
    ) -> Result<Finished, BpfError> {
        Err(BpfError::Unavailable(
            "Linux eBPF syscall tracing is not available on macOS".to_owned(),
        ))
    }

    pub fn trace_running_many(
        _pids: &[u32],
        _options: &TraceOptions,
        _engine: BpfOptions,
        _stop: &AtomicBool,
        _sink: &mut dyn Sink,
    ) -> Result<Finished, BpfError> {
        Err(BpfError::Unavailable(
            "Linux eBPF syscall tracing is not available on macOS".to_owned(),
        ))
    }

    pub fn trace_held(
        _pid: u32,
        _options: &TraceOptions,
        _engine: BpfOptions,
        _stop: &AtomicBool,
        _sink: &mut dyn Sink,
    ) -> Result<Finished, BpfError> {
        Err(BpfError::Unavailable(
            "Linux eBPF syscall tracing is not available on macOS".to_owned(),
        ))
    }
}

pub mod ptrace {
    use std::process::Command;
    use std::sync::atomic::AtomicBool;

    use super::Sink;
    use crate::syscalls::captures::Limits;
    use crate::syscalls::{CallSet, ProcessEnd};

    #[derive(Debug, Clone)]
    pub struct TraceOptions {
        pub calls: CallSet,
        pub limits: Limits,
        pub verbose: bool,
        pub follow: bool,
        pub stacks: Option<super::stacks::SharedStacks>,
        pub kept_per_second: Option<u32>,
    }

    pub enum Target {
        Launch(Command),
        Attach(Vec<u32>),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Finished {
        pub end: Option<ProcessEnd>,
    }

    #[derive(Debug, thiserror::Error)]
    pub enum TraceError {
        #[error("starting the program failed: {0}")]
        Spawn(#[source] std::io::Error),
        #[error("{0}")]
        Unsupported(&'static str),
    }

    #[must_use]
    pub fn monotonic() -> u64 {
        super::super::sys::monotonic_ns()
    }

    pub fn trace(
        _target: Target,
        _options: &TraceOptions,
        _stop: &AtomicBool,
        _sink: &mut impl Sink,
    ) -> Result<Finished, TraceError> {
        Err(TraceError::Unsupported(
            "ptrace syscall tracing is Linux-only",
        ))
    }

    pub fn trace_held(
        _pid: u32,
        _options: &TraceOptions,
        _stop: &AtomicBool,
        _sink: &mut impl Sink,
    ) -> Result<Finished, TraceError> {
        Err(TraceError::Unsupported(
            "ptrace syscall tracing is Linux-only",
        ))
    }
}

pub mod proc {
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;

    use super::{Sink, TraceOptions};

    pub const DEFAULT_INTERVAL: Duration = Duration::from_millis(50);

    pub fn sample_running(
        _pids: &[u32],
        _interval: Duration,
        _trace: &TraceOptions,
        _stop: &AtomicBool,
        _sink: &mut impl Sink,
    ) -> Result<(), String> {
        Err("proc syscall sampling is Linux-only".to_owned())
    }
}
