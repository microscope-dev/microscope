//! Umbrella facade crate re-exporting Microscope's engine and agent APIs for
//! binaries, fuzz targets, and integration tests.

pub use microscope_agent as agent;
pub use microscope_engine::*;
