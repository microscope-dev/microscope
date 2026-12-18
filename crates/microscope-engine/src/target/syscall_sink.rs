//! OS-neutral sink trait for syscall tracing backends (Linux eBPF/ptrace/proc
//! and macOS stub breakpoints).

use crate::syscalls::stats::Folded;
use crate::syscalls::{InFlight, TraceEvent};

pub trait Sink {
    fn event(&mut self, event: TraceEvent);

    fn attached(&mut self, _process: u32) {}

    #[cfg(target_os = "linux")]
    fn attached_by(&mut self, _attachment: &crate::backend::syscall_engines::bpf::Attachment) {}

    fn in_flight(&mut self, _calls: &[InFlight]) {}

    fn tick(&mut self, _time: u64) {}

    fn segment_due(&mut self, _time: u64) -> bool {
        false
    }

    fn end_segment(&mut self, _time: u64) {}

    #[cfg(target_os = "linux")]
    fn shed(&self) -> crate::backend::syscall_engines::bpf::Shed {
        crate::backend::syscall_engines::bpf::Shed::default()
    }

    fn cost(&mut self, _calls: u64, _nanoseconds: u64) {}

    fn in_flight_after(&self) -> Option<u64> {
        None
    }

    fn counted(&mut self, _stats: Folded) {}
}
