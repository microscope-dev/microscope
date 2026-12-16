//! String pool re-exports kept at `microscope_data::image` for compatibility.

pub use microscope_primitives::NONE;
pub use microscope_primitives::strings;

#[cfg(not(target_arch = "wasm32"))]
pub use strings::{PathId, Paths, PathsBuilder};
pub use strings::{StrId, Strings, StringsBuilder, valid_pool, valid_reference};

pub const MAX_ROWS: u64 = NONE as u64;
