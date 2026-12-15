//! Shared binary formats, capture tables, columnar object containers, and
//! sanitization used across the recorder, debugger, and analysis layers.

pub mod analysis;
pub mod capture;
pub mod image;
pub mod model;
pub mod object;
#[cfg(not(target_arch = "wasm32"))]
pub mod sanitize;
pub mod spans;
#[cfg(not(target_arch = "wasm32"))]
pub mod symbols;
pub mod syscalls;
pub mod view;

pub use model::{Architecture, ByteOrder, CodeRole, PointerWidth, TargetDescription};

#[cfg(all(not(target_arch = "wasm32"), any(test, feature = "test-strategies")))]
pub mod test_strategies;
