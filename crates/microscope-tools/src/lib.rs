//! Developer benchmarking, measurement, and oracle tools for Microscope.

#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

pub use microscope_core::{
    CodeRole, DebugFileOptions, Error, ImageAddress, LoadBias, LoadedModule, ModuleId,
    ModuleImageId, Result, VirtualAddress,
};
pub use microscope_data::{capture, syscalls};
pub use microscope_debuginfo::{ModuleImage, cache, debug_info, disassembly, image, model, unwind};
pub use microscope_engine::{backend, profiler, protocol, syscall_engines};
pub use microscope_infra::{pool, timings};

pub mod tools;
pub use tools::*;
