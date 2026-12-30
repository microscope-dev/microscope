//! Layer-0 shared primitives, string pools, span hooks, and static SQL/telemetry
//! catalog metadata shared across native and `wasm32` Microscope crates.

#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

pub mod catalog;
#[cfg(not(target_arch = "wasm32"))]
pub mod dlang;
pub mod encoding;
pub mod model;
pub mod rust_names;
pub mod rust_std;
pub mod spans;
pub mod strings;
pub mod target_path;
pub mod time;

#[cfg(all(not(target_arch = "wasm32"), any(test, feature = "test-strategies")))]
pub mod test_strategies;

#[doc(hidden)]
pub use microscope_probes;

pub use catalog::{
    AttrScope, CATALOG_QUERIES, CatalogQuery, ColumnSpec, ColumnType, FunctionSpec, MetricKind,
    Severity, SignalKind, SpanKind, SpanStatus, TableName, TableSpec,
};
pub use model::{
    Architecture, ByteOrder, CallingConvention, CodeRole, ObjectFormat, Pid, PointerWidth,
    TargetDescription, TargetOs, Tid, Truncation, role_number, role_of,
};
#[cfg(not(target_arch = "wasm32"))]
pub use strings::{PathId, Paths, PathsBuilder};
pub use strings::{StrId, Strings, StringsBuilder, valid_pool, valid_reference};
pub use target_path::{TargetComponent, TargetPath, TargetRoot};

/// Sentinel index for absent optional row or string references.
///
/// Reserving `u32::MAX` keeps `MAX_ROWS` strictly below `2^32` so every valid
/// index is distinct from `NONE`.
pub const NONE: u32 = u32::MAX;
