//! Capture records, `USCOPEOB` columnar containers, profile analysis, and
//! capture query views (`wasm32`-clean).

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

pub mod analysis;
pub mod capture;
pub mod object;
pub mod view;

pub(crate) mod image {
    pub use microscope_primitives::NONE;
    pub use microscope_primitives::strings::{
        StrId, Strings, StringsBuilder, valid_pool, valid_reference,
    };
}

pub(crate) use microscope_primitives::{CodeRole, model, span};
pub(crate) use microscope_syscalls as syscalls;

#[cfg(all(not(target_arch = "wasm32"), test))]
pub(crate) use microscope_primitives::test_strategies;
