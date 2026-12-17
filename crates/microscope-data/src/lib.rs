//! Thin compatibility facade re-exporting Microscope's split data crates
//! (`microscope-primitives`, `microscope-syscalls`, `microscope-capture`,
//! `microscope-sanitize`, and `microscope-symbols`).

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

pub mod image;

pub use microscope_capture::{analysis, capture, object, view};
pub use microscope_primitives::{
    Architecture, ByteOrder, CodeRole, PointerWidth, TargetDescription, TargetOs, model, span,
    spans,
};
#[cfg(not(target_arch = "wasm32"))]
pub use microscope_sanitize as sanitize;
#[cfg(not(target_arch = "wasm32"))]
pub use microscope_symbols as symbols;
pub use microscope_syscalls as syscalls;

#[cfg(all(not(target_arch = "wasm32"), any(test, feature = "test-strategies")))]
pub use microscope_primitives::test_strategies;
