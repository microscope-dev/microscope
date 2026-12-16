//! Shared binary formats, capture tables, columnar object containers, and
//! sanitization used across the recorder, debugger, and analysis layers.

pub mod analysis;
pub mod capture;
pub mod image;
pub use microscope_primitives::model;
pub mod object;
#[cfg(not(target_arch = "wasm32"))]
pub mod sanitize;
pub use microscope_primitives::span;
pub use microscope_primitives::spans;
#[cfg(not(target_arch = "wasm32"))]
pub mod symbols;
pub mod syscalls;
pub mod view;

pub use model::{Architecture, ByteOrder, CodeRole, PointerWidth, TargetDescription};

#[cfg(all(not(target_arch = "wasm32"), any(test, feature = "test-strategies")))]
pub use microscope_primitives::test_strategies;
