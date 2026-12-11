//! Microscope SQL: one pure-Rust query language for `ClickHouse` and `DuckDB`.
//!
//! Keeps zero C++, `DuckDB`, or async dependencies so `services`, `microscope-cli`,
//! `miri`, and fuzzers all share the exact same AST, catalog, type checker, planner,
//! reference interpreter, and `DuckDB` SQL emitter.

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_possible_wrap,
    clippy::too_many_lines,
    clippy::struct_excessive_bools,
    clippy::fn_params_excessive_bools,
    clippy::doc_markdown
)]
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

pub mod ast;
pub mod catalog;
pub mod check;
pub mod duckdb;
pub mod error;
pub mod interp;
pub mod lexer;
pub mod parser;
pub mod plan;
pub mod print;
pub mod quantile;
pub mod querygen;

#[cfg(test)]
mod tests;

pub use ast::{
    BinaryOp, CaseBranch, Expr, ExprKind, GroupItem, Interval, Literal, OrderDir, OrderExpr,
    OrderItem, Query, SelectItem, Span, TableName, TypeName, UnaryOp,
};
pub use catalog::{
    AttrScope, CATALOG_QUERIES, CatalogQuery, ColumnSpec, ColumnType, FunctionSpec, MetricKind,
    Severity, SignalKind, SpanKind, SpanStatus, TableSpec,
};
pub use check::{CheckedQuery, check};
pub use duckdb::{DUCKDB_SCHEMA_SQL, DuckParam, DuckQuery};
pub use error::SqlError;
pub use interp::{
    AttributeRow, ColumnMeta, Dataset, EvalContext, EvalError, HistogramRow, Identity, LogRow,
    MetricRow, QueryResult, SeriesRow, SpanRow, TimeWindow, Value, eval_query,
};
pub use parser::parse;
pub use plan::{PhysicalTable, Plan, PlanOptions, plan};
pub use print::{format_expr, format_query};

/// Fuzz entry point for lexer + parser + printer + checker + planner + DuckDB translator.
#[cfg(feature = "fuzzing")]
pub fn fuzz_input(data: &[u8]) {
    let Ok(s) = std::str::from_utf8(data) else {
        return;
    };
    let Ok(q) = parse(s) else {
        return;
    };
    let printed = format_query(&q);
    let reparsed = parse(&printed);
    assert!(
        reparsed.is_ok(),
        "round-trip failed for printed SQL: {printed}"
    );
    if let Ok(checked) = check(q)
        && let Ok(planned) = plan(
            checked,
            PlanOptions {
                now_ns: 1_765_454_400_000_000_000,
                window: None,
                enforce_raw_retention: false,
            },
        )
    {
        let _ = duckdb::translate(&planned);
    }
}
