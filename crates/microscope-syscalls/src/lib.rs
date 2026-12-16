#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

mod argnames;
pub mod blobs;
pub mod captures;
pub mod fds;
pub mod filter;
pub mod model;
pub mod present;
pub mod procs;
pub mod sockaddr;
pub mod specs;
pub mod stats;
pub mod table;

pub use filter::{CallSet, Filter, FilterError, StatusSet};
pub use model::{
    Abi, CallStack, Capture, CaptureState, Device, Errno, EventFlags, InFlight, InterpretedCall,
    Loss, Losses, Outcome, Pid, ProcessEnd, ReadAt, SyscallEvent, SyscallId, Tid, TraceEvent,
};

pub use stats::SyscallStats;

#[cfg(test)]
mod tests;
