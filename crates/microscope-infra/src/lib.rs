//! Process-level infrastructure: self-profiling (`timings`), rayon loader pools (`pool`),
//! saved credentials (`credentials`), and shared perf ring memory (`ring`).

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

#[doc(hidden)]
pub use microscope_probes;

pub mod credentials;
pub mod fs;
pub mod pool;
#[doc(hidden)]
pub mod ring;
pub mod timings;
