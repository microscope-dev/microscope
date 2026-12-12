//! AST for Microscope SQL.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Byte/line/column location in a query string.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Span {
    pub offset: usize,
    pub len: usize,
    pub line: u32,
    pub col: u32,
}

impl Span {
    #[must_use]
    pub const fn new(offset: usize, len: usize, line: u32, col: u32) -> Self {
        Self {
            offset,
            len,
            line,
            col,
        }
    }
}

/// Logical tables exposed by Microscope SQL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TableName {
    Logs,
    Spans,
    Metrics,
    Histograms,
    Series,
    Attributes,
}

impl TableName {
    pub const ALL: &'static [Self] = &[
        Self::Logs,
        Self::Spans,
        Self::Metrics,
        Self::Histograms,
        Self::Series,
        Self::Attributes,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Logs => "logs",
            Self::Spans => "spans",
            Self::Metrics => "metrics",
            Self::Histograms => "histograms",
            Self::Series => "series",
            Self::Attributes => "attributes",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "logs" => Some(Self::Logs),
            "spans" => Some(Self::Spans),
            "metrics" => Some(Self::Metrics),
            "histograms" => Some(Self::Histograms),
            "series" => Some(Self::Series),
            "attributes" => Some(Self::Attributes),
            _ => None,
        }
    }
}

impl fmt::Display for TableName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Top-level `SELECT` query.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Query {
    pub distinct: bool,
    pub select: Vec<SelectItem>,
    pub from: TableName,
    pub from_span: Span,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<GroupItem>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<u64>,
    pub offset: Option<u64>,
}

impl Query {
    /// Bind source and investigation filters before checking, aggregation and LIMIT.
    pub fn narrow(
        &mut self,
        service: Option<&str>,
        environment: Option<&str>,
        trace_id: Option<&str>,
        from_ns: Option<i64>,
        to_ns: Option<i64>,
    ) {
        let explicit = self
            .where_clause
            .as_ref()
            .is_some_and(crate::interp::expr_mentions_ts);
        let node = |kind| Expr::new(kind, self.from_span);
        let binary = |left, op, right| {
            node(ExprKind::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            })
        };
        let mut and = |column: &str, op, value| {
            let predicate = binary(node(ExprKind::Column(column.to_owned())), op, node(value));
            self.where_clause = Some(match self.where_clause.take() {
                Some(existing) => binary(existing, BinaryOp::And, predicate),
                None => predicate,
            });
        };
        for (column, value) in [
            ("service", service),
            ("env", environment),
            ("trace_id", trace_id),
        ] {
            if let Some(value) = value {
                and(
                    column,
                    BinaryOp::Eq,
                    ExprKind::Literal(Literal::String(value.to_owned())),
                );
            }
        }
        // An explicit timestamp predicate suppresses the planner's window filter.
        if explicit {
            for (bound, op) in [(from_ns, BinaryOp::Gte), (to_ns, BinaryOp::Lte)] {
                if let Some(ns) = bound {
                    and(
                        "ts",
                        op,
                        ExprKind::Cast {
                            expr: Box::new(node(ExprKind::Literal(Literal::Int(ns)))),
                            target: TypeName::Timestamp,
                        },
                    );
                }
            }
        }
    }
}

/// One projected expression in a `SELECT` list.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SelectItem {
    pub expr: Expr,
    pub alias: Option<String>,
    pub span: Span,
}

/// One item in `GROUP BY` (either an expression or a 1-based select-list ordinal).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum GroupItem {
    Expr(Expr),
    Ordinal(u32, Span),
}

/// One item in `ORDER BY`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OrderItem {
    pub expr: OrderExpr,
    pub dir: OrderDir,
    pub span: Span,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum OrderExpr {
    Expr(Expr),
    Ordinal(u32),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OrderDir {
    #[default]
    Asc,
    Desc,
}

/// Target type for `CAST(expr AS type)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TypeName {
    Int,
    Float,
    String,
    Bool,
    Timestamp,
    Duration,
}

impl TypeName {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Int => "INT",
            Self::Float => "FLOAT",
            Self::String => "STRING",
            Self::Bool => "BOOL",
            Self::Timestamp => "TIMESTAMP",
            Self::Duration => "DURATION",
        }
    }

    #[must_use]
    pub fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "int" | "integer" | "bigint" | "int64" | "i64" => Some(Self::Int),
            "float" | "double" | "float64" | "f64" | "real" => Some(Self::Float),
            "string" | "text" | "varchar" => Some(Self::String),
            "bool" | "boolean" => Some(Self::Bool),
            "timestamp" | "datetime" => Some(Self::Timestamp),
            "duration" | "interval" => Some(Self::Duration),
            _ => None,
        }
    }
}

/// Positive duration represented in nanoseconds, preserving its canonical text if needed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Interval {
    pub nanos: i64,
}

impl Interval {
    pub const NANOSECOND: i64 = 1;
    pub const MICROSECOND: i64 = 1_000;
    pub const MILLISECOND: i64 = 1_000_000;
    pub const SECOND: i64 = 1_000_000_000;
    pub const MINUTE: i64 = 60 * Self::SECOND;
    pub const HOUR: i64 = 60 * Self::MINUTE;
    pub const DAY: i64 = 24 * Self::HOUR;
    pub const WEEK: i64 = 7 * Self::DAY;

    #[must_use]
    pub const fn from_nanos(nanos: i64) -> Self {
        Self { nanos }
    }

    /// Parses SQL / CLI duration strings such as `'15 minutes'`, `'500 ms'`, `'1 day'`, `'1d12h'`, `'5m'`.
    pub fn parse(input: &str) -> Result<Self, String> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err("empty interval".to_owned());
        }

        // First try compound compact durations like "1d12h30m" or single "15 minutes".
        let bytes = trimmed.as_bytes();
        let mut idx = 0;
        let mut total_ns: i128 = 0;
        let mut parsed_any = false;

        while idx < bytes.len() {
            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            if idx >= bytes.len() {
                break;
            }
            let num_start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii_digit() {
                idx += 1;
            }
            if idx == num_start {
                return Err(format!("invalid interval '{input}': expected number"));
            }
            let amount: i128 = trimmed[num_start..idx]
                .parse()
                .map_err(|_| format!("invalid interval '{input}': number out of range"))?;

            while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                idx += 1;
            }
            let unit_start = idx;
            while idx < bytes.len() && bytes[idx].is_ascii_alphabetic() {
                idx += 1;
            }
            if idx == unit_start {
                return Err(format!("invalid interval '{input}': missing unit"));
            }
            let unit = trimmed[unit_start..idx].to_ascii_lowercase();
            let mult: i128 = match unit.as_str() {
                "ns" | "nanosecond" | "nanoseconds" => i128::from(Self::NANOSECOND),
                "us" | "usec" | "microsecond" | "microseconds" => i128::from(Self::MICROSECOND),
                "ms" | "msec" | "millisecond" | "milliseconds" => i128::from(Self::MILLISECOND),
                "s" | "sec" | "secs" | "second" | "seconds" => i128::from(Self::SECOND),
                "m" | "min" | "mins" | "minute" | "minutes" => i128::from(Self::MINUTE),
                "h" | "hr" | "hrs" | "hour" | "hours" => i128::from(Self::HOUR),
                "d" | "day" | "days" => i128::from(Self::DAY),
                "w" | "wk" | "wks" | "week" | "weeks" => i128::from(Self::WEEK),
                _ => {
                    return Err(format!(
                        "invalid interval '{input}': unknown unit '{unit}' (use ns, us, ms, s, m, h, d, or w)"
                    ));
                }
            };
            total_ns = total_ns
                .checked_add(
                    amount
                        .checked_mul(mult)
                        .ok_or_else(|| format!("interval '{input}' overflows"))?,
                )
                .ok_or_else(|| format!("interval '{input}' overflows"))?;
            parsed_any = true;
        }

        if !parsed_any || total_ns <= 0 {
            return Err(format!("interval '{input}' must be positive"));
        }
        let nanos =
            i64::try_from(total_ns).map_err(|_| format!("interval '{input}' overflows i64"))?;
        Ok(Self { nanos })
    }

    /// Formats the interval in canonical SQL form (e.g. `15 minutes`, `500 ms`).
    #[must_use]
    pub fn format_sql(self) -> String {
        let ns = self.nanos;
        if ns % Self::DAY == 0 {
            let v = ns / Self::DAY;
            if v == 1 {
                "1 day".to_owned()
            } else {
                format!("{v} days")
            }
        } else if ns % Self::HOUR == 0 {
            let v = ns / Self::HOUR;
            if v == 1 {
                "1 hour".to_owned()
            } else {
                format!("{v} hours")
            }
        } else if ns % Self::MINUTE == 0 {
            let v = ns / Self::MINUTE;
            if v == 1 {
                "1 minute".to_owned()
            } else {
                format!("{v} minutes")
            }
        } else if ns % Self::SECOND == 0 {
            let v = ns / Self::SECOND;
            if v == 1 {
                "1 second".to_owned()
            } else {
                format!("{v} seconds")
            }
        } else if ns % Self::MILLISECOND == 0 {
            format!("{} ms", ns / Self::MILLISECOND)
        } else if ns % Self::MICROSECOND == 0 {
            format!("{} us", ns / Self::MICROSECOND)
        } else {
            format!("{ns} ns")
        }
    }

    /// Formats a duration compactly for human display (e.g. `512ms`, `1.25s`, `420us`).
    #[must_use]
    pub fn format_human(nanos: i64) -> String {
        let sign = if nanos < 0 { "-" } else { "" };
        let abs = nanos.unsigned_abs();
        if abs >= 1_000_000_000 {
            let secs = abs as f64 / 1e9;
            if abs.is_multiple_of(1_000_000_000) {
                format!("{sign}{}s", abs / 1_000_000_000)
            } else {
                format!("{sign}{secs:.2}s")
            }
        } else if abs >= 1_000_000 {
            if abs.is_multiple_of(1_000_000) {
                format!("{sign}{}ms", abs / 1_000_000)
            } else {
                format!("{sign}{:.2}ms", abs as f64 / 1e6)
            }
        } else if abs >= 1_000 {
            if abs.is_multiple_of(1_000) {
                format!("{sign}{}us", abs / 1_000)
            } else {
                format!("{sign}{:.2}us", abs as f64 / 1e3)
            }
        } else {
            format!("{sign}{abs}ns")
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Literal {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    Interval(Interval),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UnaryOp {
    Not,
    Neg,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BinaryOp {
    Or,
    And,
    Eq,
    Neq,
    Lt,
    Lte,
    Gt,
    Gte,
    Add,
    Sub,
    Mul,
    Div,
    Like,
    ILike,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaseBranch {
    pub when: Expr,
    pub then: Expr,
}

/// Expression node.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Expr {
    pub kind: ExprKind,
    pub span: Span,
}

impl Expr {
    #[must_use]
    pub const fn new(kind: ExprKind, span: Span) -> Self {
        Self { kind, span }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum ExprKind {
    Literal(Literal),
    Column(String),
    MapIndex {
        map: String,
        key: String,
    },
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
    },
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    Case {
        operand: Option<Box<Expr>>,
        branches: Vec<CaseBranch>,
        else_expr: Option<Box<Expr>>,
    },
    Cast {
        expr: Box<Expr>,
        target: TypeName,
    },
    Function {
        name: String,
        distinct: bool,
        star: bool,
        args: Vec<Expr>,
        filter: Option<Box<Expr>>,
    },
}
