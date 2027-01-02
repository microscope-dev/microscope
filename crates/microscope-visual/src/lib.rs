//! Host implementation of `microscope_visual_v1`: binary input encoding (with
//! columnar tables), profile/table/time-series projections, canonical palettes
//! and `ResolvedScene`, untrusted display-list decoding and validation, custom
//! section inspection, SVG preview rendering, and native `wasmi` execution.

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

pub mod decimate;
pub mod decode;
pub mod hit;
pub mod palette;
#[cfg(not(target_arch = "wasm32"))]
pub mod png;
pub mod project;
#[cfg(not(target_arch = "wasm32"))]
pub mod raster;
#[cfg(not(target_arch = "wasm32"))]
pub mod runtime;
pub mod scene;
pub mod section;
pub mod selection;
#[cfg(not(target_arch = "wasm32"))]
pub mod svg;
pub mod tree;
pub mod value;

#[path = "../../../sdk/rust-visualizer/src/wire_spec.rs"]
mod wire_spec;

#[cfg(test)]
mod projection_tests;
#[cfg(all(test, not(target_arch = "wasm32")))]
mod raster_tests;
#[cfg(test)]
mod tests;

pub use decimate::{Decimated, decimate, lower_bound, upper_bound};
pub use decode::{
    Anchor, Answer, Band, Color, Control, Drawing, Payload, Shape, ShapeBody, TimeAxis,
    decode_answer, is_path_data, is_select_path,
};
pub use hit::{Hit, HitKind, MIN_STROKE_HIT_WIDTH, hit_at, navigate_band_vertical, pixel_tooltip};
pub use palette::{Palette, ThemeMode, parse_hex_rgb};
#[cfg(not(target_arch = "wasm32"))]
pub use png::{PngEncoder, decode_rgba_png, decode_rgba_zlib, encode_rgba_png, encode_rgba_zlib};
pub use project::{
    ColumnSpec, DataResult, FitProblem, FitResult, MAX_MARKS, ProjectedSlice, Projection,
    ROW_HEIGHT, RowsData, fit, prepare_custom_input, project, rows_to_columnar,
};
#[cfg(not(target_arch = "wasm32"))]
pub use raster::{
    CompositeFrame, CompositePanel, FaceId, RasterImage, RasterOptions, RasterSession,
    gpos_pair_kern_fu, gpos_pair_kern_px, measure_text_bounds, rasterize_drawing, rasterize_scene,
    resolve_glyph, shape_text, truncate_to_width,
};
#[cfg(not(target_arch = "wasm32"))]
pub use runtime::{CompiledVisualModule, VisualEngine};
pub use scene::{
    MAX_PATH_SEGMENTS, PathCmd, ResolvedBody, ResolvedScene, ResolvedShape, parse_svg_path,
    resolve_scene,
};
pub use section::{SECTION_NAME, is_visualizer_name, visualizer_names};
pub use selection::{
    DrillDownAction, Selection, SelectionValue, TimeIntervalNs, apply_path_offset,
    join_expression_path, parse_row_index, strip_path_offset,
};
#[cfg(not(target_arch = "wasm32"))]
pub use svg::{render_drawing_svg, render_scene_svg};
pub use tree::{
    LEVEL_HEIGHT, MAX_FRAMES, ProfileFrame, ProfileFunction, ProfileMark, ProfileTotals,
    ProfileTree, TreeSlice, tree_slice, tree_to_columnar,
};
pub use value::{ArrayKind, Column, ColumnData, HostValue, Table, decode_value, encode_value};

/// Built-in Microscope visualizers compiled from `views/visualizers-wasm` at build time.
#[cfg(not(target_arch = "wasm32"))]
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
    #[error("visualizer work cap exceeded: {0}")]
    WorkCapExceeded(String),
}
