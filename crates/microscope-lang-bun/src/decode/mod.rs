//! Pure, bounds-checked decoders for `JavaScriptCore` and Bun in-memory tables.
//!
//! All functions in this module take raw byte slices copied from another
//! process's memory and are safe against arbitrary, racing, or truncated bytes.

pub mod code_origin;
pub mod expression_info;
pub mod pc_map;
pub mod source_map;
