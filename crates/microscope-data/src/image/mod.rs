//! Zero-copy, 64-byte-aligned binary table container (`USCOPEIM`) for cached
//! per-binary debug indexes.

// The browser build only reads capture string pools, not mapped image files.
#[cfg(not(target_arch = "wasm32"))]
pub mod backing;
#[cfg(not(target_arch = "wasm32"))]
pub mod container;
#[cfg(not(target_arch = "wasm32"))]
pub mod format;
pub use microscope_primitives::strings;
#[cfg(not(target_arch = "wasm32"))]
mod validate;

#[cfg(not(target_arch = "wasm32"))]
pub use backing::AlignedBytes;
#[cfg(not(target_arch = "wasm32"))]
pub use strings::{PathId, Paths, PathsBuilder};
pub use strings::{StrId, Strings, StringsBuilder, valid_pool, valid_reference};
#[cfg(not(target_arch = "wasm32"))]
pub use validate::{ImageError, Limits};

pub use microscope_primitives::NONE;

pub const MAX_ROWS: u64 = NONE as u64;

#[derive(Debug, Clone, Copy)]
pub struct Placed {
    pub offset: usize,
    pub length: usize,
}
