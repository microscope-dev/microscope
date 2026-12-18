pub mod bpf;
pub mod info;
pub mod launch;
pub mod pairs;
pub mod proc;
pub mod ptrace;
pub mod rings;
pub mod seccomp;
pub mod unwinder;

pub use crate::process_atlas::syscall_stacks as stacks;
pub use crate::target::syscall_sink::Sink;
pub use ptrace::{Finished, Target, TraceOptions, monotonic};

pub mod breakpoints {
    use std::sync::atomic::AtomicBool;

    use super::{Finished, Sink, TraceOptions};

    pub fn trace_held(
        _pid: u32,
        _options: &TraceOptions,
        _stop: &AtomicBool,
        _sink: &mut impl Sink,
    ) -> Result<Finished, String> {
        Err("breakpoint syscall tracing is only supported on macOS".to_owned())
    }

    pub fn trace_running(
        _pid: u32,
        _options: &TraceOptions,
        _stop: &AtomicBool,
        _sink: &mut impl Sink,
    ) -> Result<Finished, String> {
        Err("breakpoint syscall tracing is only supported on macOS".to_owned())
    }

    pub fn trace_running_many(
        _pids: &[u32],
        _options: &TraceOptions,
        _stop: &AtomicBool,
        _sink: &mut impl Sink,
    ) -> Result<Finished, String> {
        Err("breakpoint syscall tracing is only supported on macOS".to_owned())
    }
}
