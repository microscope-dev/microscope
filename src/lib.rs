//! Umbrella facade crate re-exporting Microscope's engine and agent APIs for
//! binaries, fuzz targets, and integration tests.

pub use microscope_agent as agent;
pub use microscope_engine::*;
#[cfg(feature = "sim")]
#[doc(hidden)]
pub use microscope_sim::sim;
pub use microscope_sql as sql;
#[cfg(feature = "tools")]
#[doc(hidden)]
pub use microscope_tools as tools;
