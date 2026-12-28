//! OS-neutral syscall tracing configuration, load-shedding, attachment, and
//! launch-filter types shared across all host backends.

use std::process::Command;
use std::time::Duration;

use crate::process_atlas::sampler_wire::RawGoLayout;
use crate::process_atlas::syscall_stacks::SharedStacks;
use crate::syscalls::captures::Limits;
use crate::syscalls::{CallSet, ProcessEnd};

pub const SMALLEST_BPF_RING: u32 = 256 << 10;

pub const DEFAULT_PROC_INTERVAL: Duration = Duration::from_millis(50);

/// Syscall filter specification passed into `perf::LaunchOptions` so OS-neutral
/// profiler session code never constructs Linux-only `seccomp::Instruction`s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyscallLaunchFilter {
    pub calls: CallSet,
    pub single_fd: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct TraceOptions {
    pub calls: CallSet,
    pub limits: Limits,
    pub verbose: bool,
    pub follow: bool,
    pub stacks: Option<SharedStacks>,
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

/// Progressive load-shedding flags (`STACKS` -> `STRINGS` -> `SAMPLED` -> `STREAM`)
/// applied to keep syscall tracing overhead bounded under high call rates.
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
    pub initial_go_layout: Option<RawGoLayout>,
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
