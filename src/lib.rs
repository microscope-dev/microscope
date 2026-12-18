//! Umbrella facade crate re-exporting Microscope's engine and agent APIs for
//! binaries, fuzz targets, and integration tests.

#[cfg(target_os = "linux")]
pub use microscope_agent as agent;
pub use microscope_engine::*;
pub use microscope_sql as sql;
#[doc(hidden)]
pub use microscope_tools as tools;
