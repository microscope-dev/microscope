//! Shared Linux process-mapping, interval, live-memory, and symbolization primitives.
//!
//! Used by the live debugger (`backend/linux/`), the sampling profiler (`profiler/`),
//! and the syscall tracer (`backend/linux/syscalls/`), breaking the old
//! `backend/linux -> profiler` reverse dependency.

pub mod access;
pub mod image_map;
pub mod interpreted_walk;
pub mod intervals;
pub mod maps;
pub mod memory;
pub mod sampler_wire;
pub mod symbols;
pub mod syscall_stacks;

pub use access::{ProcessAccess, ProcessAccessTable};
pub use image_map::{MappedEntry, SampleUnwinder, VdsoCache, cached_stored_code};

pub use intervals::{IntervalMapped, uncover};
pub use memory::{LiveProcessMemory, LiveStop};
pub use symbols::{
    InterpretedWait, NativeV8, OwnedLine, PlacedFrame, Sampled, hex, is_v8_entry_builtin,
    line_input, positions, read_record, read_record_with, symbolize_lines, v8_unreadable_truncated,
};
