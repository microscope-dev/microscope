//! Pure-Rust `DuckDB` SQL translator (emits SQL strings and typed positional parameters only).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::ast::{Expr, ExprKind, Interval, Literal, Span, TableName, TypeName};
use crate::catalog::{ColumnType, tokenize_search};
use crate::dialect::{
    SqlDialect, emit_expr, emit_query, emit_time_bucket, infer_expr_type, parse_quantile_arg,
};
use crate::error::SqlError;
use crate::interp::{ColumnMeta, TimeWindow};
use crate::plan::Plan;

/// Local `DuckDB` schema created by `microscope run` and used in differential tests.
pub const DUCKDB_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS logs (
    project VARCHAR NOT NULL,
    service VARCHAR NOT NULL,
    env VARCHAR NOT NULL,
    version VARCHAR NOT NULL,
    host VARCHAR NOT NULL,
    process VARCHAR NOT NULL,
    container VARCHAR NOT NULL,
    namespace VARCHAR NOT NULL,
    pod VARCHAR NOT NULL,
    ts_ns BIGINT NOT NULL,
    observed_ts_ns BIGINT NOT NULL,
    severity UTINYINT NOT NULL,
    body VARCHAR NOT NULL,
    event VARCHAR NOT NULL,
    trace_id VARCHAR NOT NULL,
    span_id VARCHAR NOT NULL,
    pid BIGINT NOT NULL,
    tid BIGINT NOT NULL,
    attrs MAP(VARCHAR, VARCHAR) NOT NULL,
    resource MAP(VARCHAR, VARCHAR) NOT NULL
);

CREATE TABLE IF NOT EXISTS spans (
    project VARCHAR NOT NULL,
    service VARCHAR NOT NULL,
    env VARCHAR NOT NULL,
    version VARCHAR NOT NULL,
    host VARCHAR NOT NULL,
    process VARCHAR NOT NULL,
    container VARCHAR NOT NULL,
    namespace VARCHAR NOT NULL,
    pod VARCHAR NOT NULL,
    ts_ns BIGINT NOT NULL,
    duration_ns BIGINT NOT NULL,
    name VARCHAR NOT NULL,
    kind UTINYINT NOT NULL,
    status UTINYINT NOT NULL,
    status_message VARCHAR NOT NULL,
    trace_id VARCHAR NOT NULL,
    span_id VARCHAR NOT NULL,
    parent_id VARCHAR NOT NULL,
    pid BIGINT NOT NULL,
    tid BIGINT NOT NULL,
    attrs MAP(VARCHAR, VARCHAR) NOT NULL,
    events STRUCT(ts_ns BIGINT, name VARCHAR, attrs MAP(VARCHAR, VARCHAR))[] NOT NULL,
    resource MAP(VARCHAR, VARCHAR) NOT NULL
);

CREATE TABLE IF NOT EXISTS metric_series (
    series UBIGINT NOT NULL,
    project VARCHAR NOT NULL,
    service VARCHAR NOT NULL,
    env VARCHAR NOT NULL,
    version VARCHAR NOT NULL,
    host VARCHAR NOT NULL,
    process VARCHAR NOT NULL,
    container VARCHAR NOT NULL,
    namespace VARCHAR NOT NULL,
    pod VARCHAR NOT NULL,
    name VARCHAR NOT NULL,
    kind VARCHAR NOT NULL,
    unit VARCHAR NOT NULL,
    bounds DOUBLE[] NOT NULL,
    labels MAP(VARCHAR, VARCHAR) NOT NULL,
    first_seen_ns BIGINT NOT NULL,
    last_seen_ns BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS metric_points (
    series UBIGINT NOT NULL,
    project VARCHAR NOT NULL,
    service VARCHAR NOT NULL,
    env VARCHAR NOT NULL,
    version VARCHAR NOT NULL,
    host VARCHAR NOT NULL,
    process VARCHAR NOT NULL,
    container VARCHAR NOT NULL,
    namespace VARCHAR NOT NULL,
    pod VARCHAR NOT NULL,
    name VARCHAR NOT NULL,
    kind VARCHAR NOT NULL,
    unit VARCHAR NOT NULL,
    labels MAP(VARCHAR, VARCHAR) NOT NULL,
    ts_ns BIGINT NOT NULL,
    value DOUBLE NOT NULL,
    increase DOUBLE NOT NULL
);

CREATE TABLE IF NOT EXISTS metric_histograms (
    series UBIGINT NOT NULL,
    project VARCHAR NOT NULL,
    service VARCHAR NOT NULL,
    env VARCHAR NOT NULL,
    version VARCHAR NOT NULL,
    host VARCHAR NOT NULL,
    process VARCHAR NOT NULL,
    container VARCHAR NOT NULL,
    namespace VARCHAR NOT NULL,
    pod VARCHAR NOT NULL,
    name VARCHAR NOT NULL,
    unit VARCHAR NOT NULL,
    labels MAP(VARCHAR, VARCHAR) NOT NULL,
    ts_ns BIGINT NOT NULL,
    count BIGINT NOT NULL,
    sum DOUBLE NOT NULL,
    scale TINYINT NOT NULL,
    bounds DOUBLE[] NOT NULL,
    counts_increase UBIGINT[] NOT NULL,
    zero_count_increase UBIGINT NOT NULL,
    positive_offset INTEGER NOT NULL,
    negative_offset INTEGER NOT NULL,
    negative_counts_increase UBIGINT[] NOT NULL
);

CREATE TABLE IF NOT EXISTS attribute_keys (
    project VARCHAR NOT NULL,
    service VARCHAR NOT NULL,
    signal VARCHAR NOT NULL,
    scope VARCHAR NOT NULL,
    key VARCHAR NOT NULL,
    count BIGINT NOT NULL,
    examples VARCHAR[] NOT NULL
);
";

#[derive(Clone, Debug, PartialEq)]
pub enum DuckParam {
    String(String),
    Int(i64),
    Float(f64),
    Bool(bool),
}

#[derive(Clone, Debug)]
pub struct GaugeCheck {
    pub sql: String,
    pub params: Vec<DuckParam>,
}

/// Translated `DuckDB` query ready for execution.
#[derive(Clone, Debug)]
pub struct DuckQuery {
    pub sql: String,
    pub params: Vec<DuckParam>,
    pub columns: Vec<ColumnMeta>,
    pub window: Option<TimeWindow>,
    pub gauge_check: Option<GaugeCheck>,
    /// True when the query computes `quantile(q, value)` over `histograms`,
    /// which fetches raw histogram buckets for Rust-side exact interpolation.
    pub histogram_post_eval: bool,
}

/// Translates a planned Microscope SQL query into parameterized `DuckDB` SQL.
pub fn translate(plan: &Plan) -> Result<DuckQuery, SqlError> {
    let q = &plan.checked.query;
    let table_sql = duck_table_name(q.from);

    if q.from == TableName::Histograms && plan.checked.uses_histogram_value {
        return translate_histogram_fetch(plan, table_sql);
    }

    let mut dialect = DuckDialect::new(plan);
    let sql = emit_query(&mut dialect, plan)?;
    let gauge_check = build_gauge_check(plan, table_sql)?;

    Ok(DuckQuery {
        sql,
        params: dialect.params,
        columns: plan.checked.columns.clone(),
        window: plan.window,
        gauge_check,
        histogram_post_eval: false,
    })
}

fn build_gauge_check(plan: &Plan, table_sql: &str) -> Result<Option<GaugeCheck>, SqlError> {
    let q = &plan.checked.query;
    if q.from != TableName::Metrics
        || !plan.checked.uses_rate_or_increase
        || plan.checked.has_explicit_counter_filter
    {
        return Ok(None);
    }
    let mut dialect = DuckDialect::new(plan);
    let gw = dialect.emit_where_clause(plan)?;
    let gsql = gw.map_or_else(
        || format!("SELECT name FROM {table_sql} WHERE kind = 'gauge' LIMIT 1"),
        |w| format!("SELECT name FROM {table_sql} WHERE ({w}) AND kind = 'gauge' LIMIT 1"),
    );
    Ok(Some(GaugeCheck {
        sql: gsql,
        params: dialect.params,
    }))
}

fn translate_histogram_fetch(plan: &Plan, table_sql: &str) -> Result<DuckQuery, SqlError> {
    let mut dialect = DuckDialect::new(plan);
    let mut sql = format!(
        "SELECT project, service, env, version, host, process, container, namespace, pod, \
         name, unit, labels, ts_ns, count, sum, scale, bounds, counts_increase, \
         zero_count_increase, positive_offset, negative_offset, negative_counts_increase \
         FROM {table_sql}"
    );
    if let Some(w) = dialect.emit_where_clause(plan)? {
        let _ = write!(sql, " WHERE {w}");
    }
    Ok(DuckQuery {
        sql,
        params: dialect.params,
        columns: plan.checked.columns.clone(),
        window: plan.window,
        gauge_check: None,
        histogram_post_eval: true,
    })
}

const fn duck_table_name(table: TableName) -> &'static str {
    match table {
        TableName::Logs => "logs",
        TableName::Spans => "spans",
        TableName::Metrics => "metric_points",
        TableName::Histograms => "metric_histograms",
        TableName::Series => "metric_series",
        TableName::Attributes => "attribute_keys",
    }
}

struct DuckDialect<'a> {
    table: TableName,
    now_ns: i64,
    window: Option<TimeWindow>,
    bucket_ns: Option<i64>,
    aliases: &'a BTreeMap<String, Expr>,
    params: Vec<DuckParam>,
}

impl<'a> DuckDialect<'a> {
    const fn new(plan: &'a Plan) -> Self {
        Self {
            table: plan.checked.query.from,
            now_ns: plan.now_ns,
            window: plan.window,
            bucket_ns: plan.checked.time_bucket_ns,
            aliases: &plan.checked.aliases,
            params: Vec::new(),
        }
    }

    fn push_param(&mut self, p: DuckParam) -> &'static str {
        self.params.push(p);
        "?"
    }

    fn emit_search(&mut self, args: &[Expr], allow_alias: bool) -> Result<String, SqlError> {
        let body_sql = emit_expr(self, &args[0], allow_alias, None)?;
        let ExprKind::Literal(Literal::String(words)) = &args[1].kind else {
            return Err(SqlError::new(
                Some(args[1].span),
                "search() expects a string literal",
            ));
        };
        let tokens = tokenize_search(words);
        if tokens.is_empty() {
            return Ok(format!("(({body_sql}) IS NOT NULL)"));
        }
        let mut checks = Vec::with_capacity(tokens.len());
        for tok in tokens {
            let pattern = format!("(^|[^0-9a-z]){tok}($|[^0-9a-z])");
            let p = self.push_param(DuckParam::String(pattern));
            checks.push(format!("regexp_matches(lower({body_sql}), {p})"));
        }
        Ok(format!("COALESCE(({}), FALSE)", checks.join(" AND ")))
    }

    fn emit_quantile(
        &mut self,
        args: &[Expr],
        filter_sql: &str,
        allow_alias: bool,
    ) -> Result<String, SqlError> {
        let q = parse_quantile_arg(&args[0]).map_err(|m| SqlError::new(Some(args[0].span), m))?;
        let expr_sql = emit_expr(self, &args[1], allow_alias, None)?;
        let pq = self.push_param(DuckParam::Float(q));
        let is_dur =
            infer_expr_type(&args[1], self.table, self.aliases) == Some(ColumnType::Duration);
        if is_dur {
            Ok(format!(
                "CAST(ROUND(quantile_cont({expr_sql}, {pq}){filter_sql}) AS BIGINT)"
            ))
        } else {
            Ok(format!("quantile_cont({expr_sql}, {pq}){filter_sql}"))
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "nanosecond duration converted to floating-point seconds for rate denominator"
    )]
    fn emit_rate_denom_secs(&mut self) -> String {
        let Some(w) = self.window else {
            let secs = self.bucket_ns.unwrap_or(Interval::HOUR) as f64 / 1e9;
            return self.push_param(DuckParam::Float(secs)).to_owned();
        };
        if let Some(iv) = self.bucket_ns {
            let p_iv1 = self.push_param(DuckParam::Int(iv));
            let p_iv2 = self.push_param(DuckParam::Int(iv));
            let p_iv3 = self.push_param(DuckParam::Int(iv));
            let p_iv4 = self.push_param(DuckParam::Int(iv));
            let p_to = self.push_param(DuckParam::Int(w.to_ns));
            let p_iv5 = self.push_param(DuckParam::Int(iv));
            let p_iv6 = self.push_param(DuckParam::Int(iv));
            let p_iv7 = self.push_param(DuckParam::Int(iv));
            let p_from = self.push_param(DuckParam::Int(w.from_ns));
            let bucket_start = format!(
                "(ANY_VALUE(ts_ns) - (((ANY_VALUE(ts_ns) % {p_iv1}) + {p_iv2}) % {p_iv3}))"
            );
            let bucket_start_2 = format!(
                "(ANY_VALUE(ts_ns) - (((ANY_VALUE(ts_ns) % {p_iv5}) + {p_iv6}) % {p_iv7}))"
            );
            format!(
                "(GREATEST(0, LEAST({bucket_start} + {p_iv4}, {p_to}) - GREATEST({bucket_start_2}, {p_from})) / 1e9)"
            )
        } else {
            let secs = (w.to_ns.saturating_sub(w.from_ns).max(0)) as f64 / 1e9;
            self.push_param(DuckParam::Float(secs)).to_owned()
        }
    }
}

impl SqlDialect for DuckDialect<'_> {
    type Error = SqlError;

    fn table(&self) -> TableName {
        self.table
    }

    fn aliases(&self) -> &BTreeMap<String, Expr> {
        self.aliases
    }

    fn error(&self, span: Option<Span>, msg: impl Into<String>) -> SqlError {
        SqlError::new(span, msg)
    }

    fn emit_from_clause(&mut self, plan: &Plan) -> Result<String, SqlError> {
        Ok(duck_table_name(plan.checked.query.from).to_owned())
    }

    fn emit_where_clause(&mut self, plan: &Plan) -> Result<Option<String>, SqlError> {
        let mut parts = Vec::new();
        if let Some(w) = plan.window
            && (plan.default_window_applied || !plan.checked.has_explicit_ts)
        {
            let p1 = self.push_param(DuckParam::Int(w.from_ns));
            let p2 = self.push_param(DuckParam::Int(w.to_ns));
            parts.push(format!("(ts_ns >= {p1} AND ts_ns <= {p2})"));
        }
        if let Some(ref pred) = plan.checked.query.where_clause {
            parts.push(format!("({})", emit_expr(self, pred, false, None)?));
        }
        Ok((!parts.is_empty()).then(|| parts.join(" AND ")))
    }

    fn emit_literal(&mut self, lit: &Literal) -> String {
        match lit {
            Literal::Null => "NULL".to_owned(),
            Literal::Bool(b) => self.push_param(DuckParam::Bool(*b)).to_owned(),
            Literal::Int(i) => self.push_param(DuckParam::Int(*i)).to_owned(),
            Literal::Float(f) => self.push_param(DuckParam::Float(*f)).to_owned(),
            Literal::String(s) => self.push_param(DuckParam::String(s.clone())).to_owned(),
            Literal::Interval(iv) => self.push_param(DuckParam::Int(iv.nanos)).to_owned(),
        }
    }

    fn bind_u64(&mut self, value: u64) -> String {
        self.push_param(DuckParam::Int(value.cast_signed()))
            .to_owned()
    }

    fn bind_i64(&mut self, value: i64) -> String {
        self.push_param(DuckParam::Int(value)).to_owned()
    }

    fn bind_str(&mut self, value: String) -> String {
        self.push_param(DuckParam::String(value)).to_owned()
    }

    fn emit_column(&mut self, lower: &str) -> String {
        match (self.table, lower) {
            (_, "ts") => "ts_ns".to_owned(),
            // Group and sort by the named level, not the four OTel sublevels.
            (TableName::Logs, "severity") => "CAST(CASE WHEN severity = 0 THEN 0 ELSE 1 + 4 * ((least(severity, 24) - 1) // 4) END AS UTINYINT)".to_owned(),
            (TableName::Logs, "observed_ts") => "observed_ts_ns".to_owned(),
            (TableName::Logs | TableName::Spans, "pod") => {
                "COALESCE(element_at(resource, 'k8s.pod.name')[1], pod)".to_owned()
            }
            (TableName::Spans, "duration") => "duration_ns".to_owned(),
            (TableName::Series, "first_seen") => "first_seen_ns".to_owned(),
            (TableName::Series, "last_seen") => "last_seen_ns".to_owned(),
            (_, col) => col.to_owned(),
        }
    }

    fn severity_column_sql(&self) -> &'static str {
        "severity"
    }

    fn emit_map_index(
        &mut self,
        map_lower: &str,
        key: &str,
        span: Span,
    ) -> Result<String, SqlError> {
        let col = match map_lower {
            "attrs" => "attrs",
            "resource" => "resource",
            "labels" => "labels",
            other => {
                return Err(SqlError::new(
                    Some(span),
                    format!("unsupported map column '{other}'"),
                ));
            }
        };
        let p = self.push_param(DuckParam::String(key.to_owned()));
        Ok(format!("element_at({col}, {p})[1]"))
    }

    fn type_name(&self, target: TypeName) -> &'static str {
        match target {
            TypeName::Int | TypeName::Timestamp | TypeName::Duration => "BIGINT",
            TypeName::Float => "DOUBLE",
            TypeName::String => "VARCHAR",
            TypeName::Bool => "BOOLEAN",
        }
    }

    fn emit_div(&self, left: &str, right: &str) -> String {
        format!("(CAST(({left}) AS DOUBLE) / NULLIF(CAST(({right}) AS DOUBLE), 0.0))")
    }

    fn emit_typed_string_literal(&mut self, col_ty: ColumnType, literal: &str) -> Option<String> {
        match col_ty {
            ColumnType::TraceId | ColumnType::SpanId => {
                Some(self.bind_str(literal.to_ascii_lowercase()))
            }
            ColumnType::SpanKind | ColumnType::SpanStatus | ColumnType::Timestamp => match col_ty {
                ColumnType::SpanKind => crate::catalog::SpanKind::parse(literal)
                    .map(|k| self.bind_i64(i64::from(k as u8))),
                ColumnType::SpanStatus => crate::catalog::SpanStatus::parse(literal)
                    .map(|st| self.bind_i64(i64::from(st as u8))),
                ColumnType::Timestamp => {
                    crate::interp::parse_rfc3339_ns(literal).map(|ns| self.bind_i64(ns))
                }
                _ => None,
            },
            _ => None,
        }
    }

    fn emit_function(
        &mut self,
        name: &str,
        distinct: bool,
        star: bool,
        args: &[Expr],
        filter: Option<&Expr>,
        allow_alias: bool,
        _select_idx: Option<usize>,
    ) -> Result<String, SqlError> {
        let lower = name.to_ascii_lowercase();
        let filter_sql = if let Some(pred) = filter {
            format!(" FILTER (WHERE {})", emit_expr(self, pred, false, None)?)
        } else {
            String::new()
        };

        match lower.as_str() {
            "now" => Ok(self.push_param(DuckParam::Int(self.now_ns)).to_owned()),
            "time_bucket" => emit_time_bucket(self, args, allow_alias),
            "search" => self.emit_search(args, allow_alias),
            "count" => {
                if star || args.is_empty() {
                    Ok(format!("CAST(COUNT(*){filter_sql} AS BIGINT)"))
                } else {
                    let a = emit_expr(self, &args[0], allow_alias, None)?;
                    if distinct {
                        Ok(format!("CAST(COUNT(DISTINCT {a}){filter_sql} AS BIGINT)"))
                    } else {
                        Ok(format!("CAST(COUNT({a}){filter_sql} AS BIGINT)"))
                    }
                }
            }
            "sum" => {
                let a = emit_expr(self, &args[0], allow_alias, None)?;
                let is_dur = infer_expr_type(&args[0], self.table, self.aliases)
                    == Some(ColumnType::Duration);
                if is_dur {
                    Ok(format!("CAST(SUM({a}){filter_sql} AS BIGINT)"))
                } else {
                    Ok(format!("SUM({a}){filter_sql}"))
                }
            }
            "avg" => {
                let a = emit_expr(self, &args[0], allow_alias, None)?;
                let is_dur = infer_expr_type(&args[0], self.table, self.aliases)
                    == Some(ColumnType::Duration);
                if is_dur {
                    Ok(format!("CAST(ROUND(AVG({a}){filter_sql}) AS BIGINT)"))
                } else {
                    Ok(format!("AVG({a}){filter_sql}"))
                }
            }
            "min" => {
                let a = emit_expr(self, &args[0], allow_alias, None)?;
                Ok(format!("MIN({a}){filter_sql}"))
            }
            "max" => {
                let a = emit_expr(self, &args[0], allow_alias, None)?;
                Ok(format!("MAX({a}){filter_sql}"))
            }
            "increase" => Ok(format!("SUM(increase){filter_sql}")),
            "rate" => {
                let num = format!("SUM(increase){filter_sql}");
                let denom_secs = self.emit_rate_denom_secs();
                Ok(format!("(({num}) / NULLIF(({denom_secs}), 0.0))"))
            }
            "last" => {
                let a = emit_expr(self, &args[0], allow_alias, None)?;
                Ok(format!("arg_max({a}, ts_ns){filter_sql}"))
            }
            "quantile" => self.emit_quantile(args, &filter_sql, allow_alias),
            "lower" | "upper" | "abs" | "floor" | "ceil" | "nullif" => {
                let emitted: Result<Vec<_>, _> = args
                    .iter()
                    .map(|a| emit_expr(self, a, allow_alias, None))
                    .collect();
                Ok(format!(
                    "{}({})",
                    lower.to_ascii_uppercase(),
                    emitted?.join(", ")
                ))
            }
            "length" => {
                let a = emit_expr(self, &args[0], allow_alias, None)?;
                Ok(format!("CAST(length({a}) AS BIGINT)"))
            }
            "round" => {
                let a0 = emit_expr(self, &args[0], allow_alias, None)?;
                if args.len() == 2 {
                    let a1 = emit_expr(self, &args[1], allow_alias, None)?;
                    Ok(format!("round({a0}, CAST({a1} AS INTEGER))"))
                } else {
                    Ok(format!("round({a0})"))
                }
            }
            "substr" | "split_part" | "coalesce" => {
                let emitted: Result<Vec<_>, _> = args
                    .iter()
                    .map(|a| emit_expr(self, a, allow_alias, None))
                    .collect();
                Ok(format!("{lower}({})", emitted?.join(", ")))
            }
            _ => Err(SqlError::new(
                None,
                format!("unsupported function '{name}'"),
            )),
        }
    }
}
