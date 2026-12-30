//! Host implementation of `microscope_visual_v1`: binary input encoding (with
//! columnar tables), untrusted display-list decoding and validation, custom
//! section inspection, and sandboxed `wasmi` execution.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used,
    )
)]

pub mod decode;
pub mod runtime;
pub mod section;
pub mod value;

#[path = "../../../sdk/rust-visualizer/src/wire_spec.rs"]
mod wire_spec;

#[cfg(test)]
mod tests;

pub use decode::{
    Anchor, Answer, Band, Color, Control, Drawing, Payload, Shape, ShapeBody, TimeAxis,
    decode_answer, is_path_data, is_select_path,
};
pub use runtime::{CompiledVisualModule, VisualEngine};
pub use section::{SECTION_NAME, is_visualizer_name, visualizer_names};
pub use value::{ArrayKind, Column, ColumnData, HostValue, Table, decode_value, encode_value};

/// Built-in Microscope visualizers compiled from `views/visualizers-wasm` at build time.
pub const BUILT_IN_VISUALIZERS_WASM: &[u8] =
    include_bytes!(concat!(env!("OUT_DIR"), "/visualizers.wasm"));

pub const MAX_MODULE_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_MEMORY_BYTES: usize = 64 << 20;
pub const DEFAULT_FUEL: u64 = 2_000_000_000;

pub const MAX_SHAPES: usize = 100_000;
pub const MAX_DEPTH: usize = 32;
pub const MAX_SIDE: f64 = wire_spec::MAX_SIDE_U32 as f64;
pub const MAX_TEXT: usize = 4_096;
pub const MAX_PIXELS: usize = 16 * 1024 * 1024;
pub const MAX_POINTS: usize = 4_000_000;
pub const MAX_PATH: usize = 4 * 1024 * 1024;
pub const MAX_CHARACTERS: usize = 8 * 1024 * 1024;
pub const MAX_CONTROLS: usize = 32;
pub const MAX_CHOICES: usize = 32;
pub const MAX_CONTROL_NAME: usize = 128;
pub const MAX_SELECT_PATH: usize = 1_024;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("visualizer module error: {0}")]
    Module(String),
    #[error("visualizer execution failed: {0}")]
    Runtime(String),
}
