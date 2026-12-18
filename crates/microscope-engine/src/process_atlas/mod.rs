//! Shared Linux process-mapping, interval, live-memory, and symbolization primitives.
//!
//! Used by the live debugger (`backend/linux/`), the sampling profiler (`profiler/`),
//! and the syscall tracer (`backend/linux/syscalls/`), breaking the old
//! `backend/linux -> profiler` reverse dependency.

pub mod access;
pub mod interpreted_walk;
pub mod intervals;
pub mod maps;
pub mod memory;
pub mod sampler_wire;
pub mod symbols;
pub mod syscall_stacks;

pub use access::ProcessAccess;

pub use intervals::{IntervalMapped, uncover};
pub use maps::mapped_executable_paths;
pub use memory::{LiveProcessMemory, LiveStop, process_threads};
#[cfg(test)]
pub use symbols::OwnedLine;
pub use symbols::{
    InterpretedWait, PlacedFrame, Sampled, hex, line_input, locate, positions, read_record,
    read_record_with, symbolize_lines,
};
