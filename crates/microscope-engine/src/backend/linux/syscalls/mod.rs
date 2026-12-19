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
    use std::fmt;
    use std::sync::atomic::AtomicBool;

    use super::{Finished, Sink, TraceOptions};

    #[derive(Debug)]
    pub struct BreakpointError(&'static str);

    impl fmt::Display for BreakpointError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(self.0)
        }
    }

    pub fn trace_held(
        pid: u32,
        options: &TraceOptions,
        stop: &AtomicBool,
        sink: &mut impl Sink,
    ) -> Result<Finished, BreakpointError> {
        trace_held_with(
            pid,
            options,
            &crate::backend::ProcessAccessTable::new_session(),
            stop,
            sink,
        )
    }

    pub fn trace_held_with(
        _pid: u32,
        _options: &TraceOptions,
        _access_table: &crate::backend::ProcessAccessTable,
        _stop: &AtomicBool,
        _sink: &mut impl Sink,
    ) -> Result<Finished, BreakpointError> {
        Err(BreakpointError(
            "breakpoint syscall tracing is only supported on macOS",
        ))
    }

    pub fn trace_running(
        pid: u32,
        options: &TraceOptions,
        stop: &AtomicBool,
        sink: &mut impl Sink,
    ) -> Result<Finished, BreakpointError> {
        trace_running_with(
            pid,
            options,
            &crate::backend::ProcessAccessTable::new_session(),
            stop,
            sink,
        )
    }

    pub fn trace_running_with(
        _pid: u32,
        _options: &TraceOptions,
        _access_table: &crate::backend::ProcessAccessTable,
        _stop: &AtomicBool,
        _sink: &mut impl Sink,
    ) -> Result<Finished, BreakpointError> {
        Err(BreakpointError(
            "breakpoint syscall tracing is only supported on macOS",
        ))
    }

    pub fn trace_running_many(
        pids: &[u32],
        options: &TraceOptions,
        stop: &AtomicBool,
        sink: &mut impl Sink,
    ) -> Result<Finished, BreakpointError> {
        trace_running_many_with(
            pids,
            options,
            &crate::backend::ProcessAccessTable::new_session(),
            stop,
            sink,
        )
    }

    pub fn trace_running_many_with(
        _pids: &[u32],
        _options: &TraceOptions,
        _access_table: &crate::backend::ProcessAccessTable,
        _stop: &AtomicBool,
        _sink: &mut impl Sink,
    ) -> Result<Finished, BreakpointError> {
        Err(BreakpointError(
            "breakpoint syscall tracing is only supported on macOS",
        ))
    }
}
