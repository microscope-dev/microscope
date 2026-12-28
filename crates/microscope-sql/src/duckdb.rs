//! Pure-Rust `DuckDB` SQL translator (emits SQL strings and typed positional parameters only).

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::ast::{
    BinaryOp, Expr, ExprKind, GroupItem, Interval, Literal, OrderDir, OrderExpr, TableName,
    TypeName, UnaryOp,
};
use crate::catalog::{ColumnType, Severity, SpanKind, SpanStatus, table_spec, tokenize_search};
use crate::error::SqlError;
use crate::interp::{ColumnMeta, TimeWindow, parse_rfc3339_ns};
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

    let mut ctx = EmitCtx {
        table: q.from,
        now_ns: plan.now_ns,
        window: plan.window,
        bucket_ns: plan.checked.time_bucket_ns,
        aliases: &plan.checked.aliases,
        params: Vec::new(),
    };

    let mut sql = String::from("SELECT ");
    if q.distinct {
        sql.push_str("DISTINCT ");
    }
    for (i, item) in q.select.iter().enumerate() {
        if i > 0 {
            sql.push_str(", ");
        }
        let expr_sql = ctx.emit_expr(&item.expr, false)?;
        sql.push_str(&expr_sql);
        if let Some(ref alias) = item.alias {
            sql.push_str(" AS ");
            sql.push_str(&quote_ident(alias));
        }
    }

    let _ = write!(sql, " FROM {table_sql}");

    if let Some(ref w) = ctx.build_where(plan)? {
        let _ = write!(sql, " WHERE {w}");
    }

    emit_group_having_order(&mut ctx, plan, &mut sql)?;

    if let Some(limit) = q.limit {
        let _ = write!(sql, " LIMIT {limit}");
    }
    if let Some(offset) = q.offset {
        let _ = write!(sql, " OFFSET {offset}");
    }

    let gauge_check = build_gauge_check(plan, table_sql)?;

    Ok(DuckQuery {
        sql,
        params: ctx.params,
        columns: plan.checked.columns.clone(),
        window: plan.window,
        gauge_check,
        histogram_post_eval: false,
    })
}

fn emit_group_having_order(
    ctx: &mut EmitCtx<'_>,
    plan: &Plan,
    sql: &mut String,
) -> Result<(), SqlError> {
    let q = &plan.checked.query;
    if !q.group_by.is_empty() {
        sql.push_str(" GROUP BY ");
        for (i, item) in q.group_by.iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            match item {
                GroupItem::Ordinal(ord, _) => {
                    let _ = write!(sql, "{ord}");
                }
                GroupItem::Expr(expr) => {
                    // Use 1-based SELECT ordinal when GROUP BY references an alias or matches a SELECT expr,
                    // because DuckDB cannot match expressions containing distinct positional `?` parameters.
                    if let Some(ord) = find_matching_select_ordinal(expr, &q.select) {
                        let _ = write!(sql, "{ord}");
                    } else {
                        let resolved = resolve_alias(expr, &plan.checked.aliases);
                        sql.push_str(&ctx.emit_expr(&resolved, false)?);
                    }
                }
            }
        }
    }

    if let Some(ref having) = q.having {
        sql.push_str(" HAVING ");
        sql.push_str(&ctx.emit_expr(having, true)?);
    }

    if !q.order_by.is_empty() {
        sql.push_str(" ORDER BY ");
        for (i, item) in q.order_by.iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            match &item.expr {
                OrderExpr::Ordinal(ord) => {
                    let _ = write!(sql, "{ord}");
                }
                OrderExpr::Expr(expr) => {
                    if let Some(ord) = find_matching_select_ordinal(expr, &q.select) {
                        let _ = write!(sql, "{ord}");
                    } else {
                        sql.push_str(&ctx.emit_expr(expr, true)?);
                    }
                }
            }
            match item.dir {
                OrderDir::Asc => sql.push_str(" ASC NULLS LAST"),
                OrderDir::Desc => sql.push_str(" DESC NULLS LAST"),
            }
        }
    }
    Ok(())
}

fn build_gauge_check(plan: &Plan, table_sql: &str) -> Result<Option<GaugeCheck>, SqlError> {
    let q = &plan.checked.query;
    if q.from != TableName::Metrics
        || !plan.checked.uses_rate_or_increase
        || plan.checked.has_explicit_counter_filter
    {
        return Ok(None);
    }
    let mut gctx = EmitCtx {
        table: q.from,
        now_ns: plan.now_ns,
        window: plan.window,
        bucket_ns: plan.checked.time_bucket_ns,
        aliases: &plan.checked.aliases,
        params: Vec::new(),
    };
    let gw = gctx.build_where(plan)?;
    let gsql = gw.map_or_else(
        || format!("SELECT name FROM {table_sql} WHERE kind = 'gauge' LIMIT 1"),
        |w| format!("SELECT name FROM {table_sql} WHERE ({w}) AND kind = 'gauge' LIMIT 1"),
    );
    Ok(Some(GaugeCheck {
        sql: gsql,
        params: gctx.params,
    }))
}

fn translate_histogram_fetch(plan: &Plan, table_sql: &str) -> Result<DuckQuery, SqlError> {
    let mut ctx = EmitCtx {
        table: TableName::Histograms,
        now_ns: plan.now_ns,
        window: plan.window,
        bucket_ns: plan.checked.time_bucket_ns,
        aliases: &plan.checked.aliases,
        params: Vec::new(),
    };
    let mut sql = format!(
        "SELECT project, service, env, version, host, process, container, namespace, pod, \
         name, unit, labels, ts_ns, count, sum, scale, bounds, counts_increase, \
         zero_count_increase, positive_offset, negative_offset, negative_counts_increase \
         FROM {table_sql}"
    );
    if let Some(w) = ctx.build_where(plan)? {
        let _ = write!(sql, " WHERE {w}");
    }
    Ok(DuckQuery {
        sql,
        params: ctx.params,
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

struct EmitCtx<'a> {
    table: TableName,
    now_ns: i64,
    window: Option<TimeWindow>,
    bucket_ns: Option<i64>,
    aliases: &'a BTreeMap<String, Expr>,
    params: Vec<DuckParam>,
}

impl EmitCtx<'_> {
    fn push_param(&mut self, p: DuckParam) -> &'static str {
        self.params.push(p);
        "?"
    }

    fn build_where(&mut self, plan: &Plan) -> Result<Option<String>, SqlError> {
        let mut parts = Vec::new();
        if let Some(w) = plan.window
            && (plan.default_window_applied || !plan.checked.has_explicit_ts)
        {
            let p1 = self.push_param(DuckParam::Int(w.from_ns));
            let p2 = self.push_param(DuckParam::Int(w.to_ns));
            parts.push(format!("(ts_ns >= {p1} AND ts_ns <= {p2})"));
        }
        if let Some(ref pred) = plan.checked.query.where_clause {
            parts.push(format!("({})", self.emit_expr(pred, false)?));
        }
        if parts.is_empty() {
            Ok(None)
        } else {
            Ok(Some(parts.join(" AND ")))
        }
    }

    fn emit_expr(&mut self, expr: &Expr, allow_alias: bool) -> Result<String, SqlError> {
        match &expr.kind {
            ExprKind::Literal(lit) => Ok(self.emit_literal(lit)),
            ExprKind::Column(name) => {
                let lower = name.to_ascii_lowercase();
                if allow_alias
                    && let Some(aliased) = self.aliases.get(&lower)
                    && !matches!(&aliased.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case(name))
                {
                    return self.emit_expr(aliased, false);
                }
                Ok(self.emit_column(&lower))
            }
            ExprKind::MapIndex { map, key } => {
                let col = match map.to_ascii_lowercase().as_str() {
                    "attrs" => "attrs",
                    "resource" => "resource",
                    "labels" => "labels",
                    other => {
                        return Err(SqlError::new(
                            Some(expr.span),
                            format!("unsupported map column '{other}'"),
                        ));
                    }
                };
                let p = self.push_param(DuckParam::String(key.clone()));
                Ok(format!("element_at({col}, {p})[1]"))
            }
            ExprKind::Unary { op, expr } => {
                let inner = self.emit_expr(expr, allow_alias)?;
                Ok(match op {
                    UnaryOp::Not => format!("(NOT ({inner}))"),
                    UnaryOp::Neg => format!("(-({inner}))"),
                })
            }
            ExprKind::IsNull { expr, negated } => {
                let inner = self.emit_expr(expr, allow_alias)?;
                Ok(if *negated {
                    format!("(({inner}) IS NOT NULL)")
                } else {
                    format!("(({inner}) IS NULL)")
                })
            }
            ExprKind::Between {
                expr,
                low,
                high,
                negated,
            } => {
                let v = self.emit_expr(expr, allow_alias)?;
                let lo = self.emit_typed_rhs(expr, low, allow_alias)?;
                let hi = self.emit_typed_rhs(expr, high, allow_alias)?;
                Ok(if *negated {
                    format!("(({v}) NOT BETWEEN ({lo}) AND ({hi}))")
                } else {
                    format!("(({v}) BETWEEN ({lo}) AND ({hi}))")
                })
            }
            ExprKind::InList {
                expr,
                list,
                negated,
            } => self.emit_in_list(expr, list, *negated, allow_alias),
            ExprKind::Binary { left, op, right } => self.emit_binary(left, *op, right, allow_alias),
            ExprKind::Case {
                operand,
                branches,
                else_expr,
            } => self.emit_case(
                operand.as_deref(),
                branches,
                else_expr.as_deref(),
                allow_alias,
            ),
            ExprKind::Cast { expr, target } => {
                let inner = self.emit_expr(expr, allow_alias)?;
                let duck_ty = match target {
                    TypeName::Int | TypeName::Timestamp | TypeName::Duration => "BIGINT",
                    TypeName::Float => "DOUBLE",
                    TypeName::String => "VARCHAR",
                    TypeName::Bool => "BOOLEAN",
                };
                Ok(format!("CAST(({inner}) AS {duck_ty})"))
            }
            ExprKind::Function {
                name,
                distinct,
                star,
                args,
                filter,
            } => self.emit_function(name, *distinct, *star, args, filter.as_deref(), allow_alias),
        }
    }

    fn emit_in_list(
        &mut self,
        expr: &Expr,
        list: &[Expr],
        negated: bool,
        allow_alias: bool,
    ) -> Result<String, SqlError> {
        if self.is_severity_col(expr) {
            return self.emit_severity_in_list(list, negated);
        }
        let v = self.emit_expr(expr, allow_alias)?;
        let mut items = Vec::with_capacity(list.len());
        for item in list {
            items.push(self.emit_typed_rhs(expr, item, allow_alias)?);
        }
        Ok(if negated {
            format!("(({v}) NOT IN ({}))", items.join(", "))
        } else {
            format!("(({v}) IN ({}))", items.join(", "))
        })
    }

    fn emit_case(
        &mut self,
        operand: Option<&Expr>,
        branches: &[crate::ast::CaseBranch],
        else_expr: Option<&Expr>,
        allow_alias: bool,
    ) -> Result<String, SqlError> {
        let mut s = String::from("CASE");
        if let Some(op) = operand {
            let _ = write!(s, " {}", self.emit_expr(op, allow_alias)?);
        }
        for b in branches {
            let w = if let Some(op) = operand {
                self.emit_typed_rhs(op, &b.when, allow_alias)?
            } else {
                self.emit_expr(&b.when, allow_alias)?
            };
            let t = self.emit_expr(&b.then, allow_alias)?;
            let _ = write!(s, " WHEN {w} THEN {t}");
        }
        if let Some(e) = else_expr {
            let _ = write!(s, " ELSE {}", self.emit_expr(e, allow_alias)?);
        }
        s.push_str(" END");
        Ok(s)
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

    fn emit_column(&self, lower: &str) -> String {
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

    fn column_type_of(&self, expr: &Expr) -> Option<ColumnType> {
        match &expr.kind {
            ExprKind::Literal(lit) => Some(match lit {
                Literal::Bool(_) => ColumnType::Bool,
                Literal::Int(_) => ColumnType::Int,
                Literal::Float(_) => ColumnType::Float,
                Literal::Null | Literal::String(_) => ColumnType::String,
                Literal::Interval(_) => ColumnType::Duration,
            }),
            ExprKind::Column(c) => {
                let lower = c.to_ascii_lowercase();
                table_spec(self.table)
                    .column(&lower)
                    .map(|col| col.ty)
                    .or_else(|| {
                        self.aliases
                            .get(&lower)
                            .filter(|aliased| {
                                !matches!(&aliased.kind, ExprKind::Column(ac) if ac.eq_ignore_ascii_case(c))
                            })
                            .and_then(|aliased| self.column_type_of(aliased))
                    })
            }
            ExprKind::MapIndex { .. } => Some(ColumnType::String),
            ExprKind::Unary {
                op: UnaryOp::Not, ..
            } => Some(ColumnType::Bool),
            ExprKind::Unary {
                op: UnaryOp::Neg,
                expr: inner,
            } => self.column_type_of(inner),
            ExprKind::IsNull { .. } | ExprKind::Between { .. } | ExprKind::InList { .. } => {
                Some(ColumnType::Bool)
            }
            ExprKind::Binary { left, op, right } => self.column_type_of_binary(left, *op, right),
            ExprKind::Case {
                branches,
                else_expr,
                ..
            } => branches
                .iter()
                .find_map(|b| self.column_type_of(&b.then))
                .or_else(|| else_expr.as_deref().and_then(|e| self.column_type_of(e))),
            ExprKind::Cast { target, .. } => Some(match target {
                TypeName::Int => ColumnType::Int,
                TypeName::Float => ColumnType::Float,
                TypeName::String => ColumnType::String,
                TypeName::Bool => ColumnType::Bool,
                TypeName::Timestamp => ColumnType::Timestamp,
                TypeName::Duration => ColumnType::Duration,
            }),
            ExprKind::Function { name, args, .. } => self.column_type_of_function(name, args),
        }
    }

    fn column_type_of_binary(&self, left: &Expr, op: BinaryOp, right: &Expr) -> Option<ColumnType> {
        match op {
            BinaryOp::And
            | BinaryOp::Or
            | BinaryOp::Like
            | BinaryOp::ILike
            | BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Lte
            | BinaryOp::Gt
            | BinaryOp::Gte => Some(ColumnType::Bool),
            BinaryOp::Add | BinaryOp::Sub => {
                let lt = self.column_type_of(left)?;
                let rt = self.column_type_of(right)?;
                if (lt == ColumnType::Timestamp && rt == ColumnType::Duration)
                    || (op == BinaryOp::Add
                        && lt == ColumnType::Duration
                        && rt == ColumnType::Timestamp)
                {
                    Some(ColumnType::Timestamp)
                } else if (op == BinaryOp::Sub
                    && lt == ColumnType::Timestamp
                    && rt == ColumnType::Timestamp)
                    || (lt == ColumnType::Duration && rt == ColumnType::Duration)
                {
                    Some(ColumnType::Duration)
                } else if lt.is_numeric() && rt.is_numeric() {
                    Some(if lt == ColumnType::Float || rt == ColumnType::Float {
                        ColumnType::Float
                    } else {
                        ColumnType::Int
                    })
                } else {
                    None
                }
            }
            BinaryOp::Mul => {
                let lt = self.column_type_of(left)?;
                let rt = self.column_type_of(right)?;
                (lt.is_numeric() && rt.is_numeric()).then_some(
                    if lt == ColumnType::Float || rt == ColumnType::Float {
                        ColumnType::Float
                    } else {
                        ColumnType::Int
                    },
                )
            }
            BinaryOp::Div => Some(ColumnType::Float),
        }
    }

    fn column_type_of_function(&self, name: &str, args: &[Expr]) -> Option<ColumnType> {
        match name.to_ascii_lowercase().as_str() {
            "count" | "length" => Some(ColumnType::Int),
            "rate" | "increase" | "round" | "floor" | "ceil" => Some(ColumnType::Float),
            "now" | "time_bucket" => Some(ColumnType::Timestamp),
            "search" => Some(ColumnType::Bool),
            "lower" | "upper" | "substr" | "split_part" => Some(ColumnType::String),
            "abs" | "min" | "max" | "last" | "sum" => {
                args.first().and_then(|a| self.column_type_of(a))
            }
            "avg" => match args.first().and_then(|a| self.column_type_of(a)) {
                Some(ColumnType::Int) => Some(ColumnType::Float),
                other => other,
            },
            "quantile" => match args.get(1).and_then(|a| self.column_type_of(a)) {
                Some(ColumnType::Duration) => Some(ColumnType::Duration),
                Some(_) => Some(ColumnType::Float),
                None => None,
            },
            "coalesce" | "nullif" => args
                .iter()
                .find(|a| !matches!(a.kind, ExprKind::Literal(Literal::Null)))
                .or_else(|| args.first())
                .and_then(|a| self.column_type_of(a)),
            _ => None,
        }
    }

    fn is_severity_col(&self, expr: &Expr) -> bool {
        matches!(
            &expr.kind,
            ExprKind::Column(c)
                if table_spec(self.table).column(c).map(|col| col.ty)
                    == Some(ColumnType::Severity)
        )
    }

    fn emit_typed_rhs(
        &mut self,
        lhs: &Expr,
        rhs: &Expr,
        allow_alias: bool,
    ) -> Result<String, SqlError> {
        if let ExprKind::Literal(Literal::String(s)) = &rhs.kind {
            match self.column_type_of(lhs) {
                Some(ColumnType::SpanKind) => {
                    if let Some(k) = SpanKind::parse(s) {
                        return Ok(self
                            .push_param(DuckParam::Int(i64::from(k as u8)))
                            .to_owned());
                    }
                }
                Some(ColumnType::SpanStatus) => {
                    if let Some(st) = SpanStatus::parse(s) {
                        return Ok(self
                            .push_param(DuckParam::Int(i64::from(st as u8)))
                            .to_owned());
                    }
                }
                Some(ColumnType::Timestamp) => {
                    if let Some(ns) = parse_rfc3339_ns(s) {
                        return Ok(self.push_param(DuckParam::Int(ns)).to_owned());
                    }
                }
                Some(ColumnType::TraceId | ColumnType::SpanId) => {
                    return Ok(self
                        .push_param(DuckParam::String(s.to_ascii_lowercase()))
                        .to_owned());
                }
                _ => {}
            }
        }
        self.emit_expr(rhs, allow_alias)
    }

    fn emit_severity_cmp(&mut self, op: BinaryOp, level: &str) -> Result<String, SqlError> {
        let sev = Severity::parse(level)
            .ok_or_else(|| SqlError::new(None, format!("invalid severity '{level}'")))?;
        let (lo, hi) = sev.range();
        Ok(match op {
            BinaryOp::Eq => {
                let p1 = self.push_param(DuckParam::Int(i64::from(lo)));
                let p2 = self.push_param(DuckParam::Int(i64::from(hi)));
                format!("(severity BETWEEN {p1} AND {p2})")
            }
            BinaryOp::Neq => {
                let p1 = self.push_param(DuckParam::Int(i64::from(lo)));
                let p2 = self.push_param(DuckParam::Int(i64::from(hi)));
                format!("(NOT (severity BETWEEN {p1} AND {p2}))")
            }
            BinaryOp::Gte => {
                let p = self.push_param(DuckParam::Int(i64::from(lo)));
                format!("(severity >= {p})")
            }
            BinaryOp::Gt => {
                let p = self.push_param(DuckParam::Int(i64::from(hi)));
                format!("(severity > {p})")
            }
            BinaryOp::Lte => {
                let p = self.push_param(DuckParam::Int(i64::from(hi)));
                format!("(severity <= {p})")
            }
            BinaryOp::Lt => {
                let p = self.push_param(DuckParam::Int(i64::from(lo)));
                format!("(severity < {p})")
            }
            _ => return Err(SqlError::new(None, "unsupported severity comparison")),
        })
    }

    fn emit_severity_in_list(&mut self, list: &[Expr], negated: bool) -> Result<String, SqlError> {
        let mut clauses = Vec::with_capacity(list.len());
        for item in list {
            let ExprKind::Literal(Literal::String(s)) = &item.kind else {
                return Err(SqlError::new(
                    Some(item.span),
                    "severity IN list expects string level literals",
                ));
            };
            clauses.push(self.emit_severity_cmp(BinaryOp::Eq, s)?);
        }
        let joined = clauses.join(" OR ");
        Ok(if negated {
            format!("(NOT ({joined}))")
        } else {
            format!("({joined})")
        })
    }

    fn emit_binary(
        &mut self,
        left: &Expr,
        op: BinaryOp,
        right: &Expr,
        allow_alias: bool,
    ) -> Result<String, SqlError> {
        if self.is_severity_col(left)
            && let ExprKind::Literal(Literal::String(s)) = &right.kind
            && matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::Neq
                    | BinaryOp::Lt
                    | BinaryOp::Lte
                    | BinaryOp::Gt
                    | BinaryOp::Gte
            )
        {
            return self.emit_severity_cmp(op, s);
        }
        if self.is_severity_col(right)
            && let ExprKind::Literal(Literal::String(s)) = &left.kind
            && matches!(
                op,
                BinaryOp::Eq
                    | BinaryOp::Neq
                    | BinaryOp::Lt
                    | BinaryOp::Lte
                    | BinaryOp::Gt
                    | BinaryOp::Gte
            )
        {
            let flipped = match op {
                BinaryOp::Lt => BinaryOp::Gt,
                BinaryOp::Lte => BinaryOp::Gte,
                BinaryOp::Gt => BinaryOp::Lt,
                BinaryOp::Gte => BinaryOp::Lte,
                other => other,
            };
            return self.emit_severity_cmp(flipped, s);
        }

        let l = self.emit_typed_rhs(right, left, allow_alias)?;
        let r = self.emit_typed_rhs(left, right, allow_alias)?;
        Ok(match op {
            BinaryOp::Or => format!("(({l}) OR ({r}))"),
            BinaryOp::And => format!("(({l}) AND ({r}))"),
            BinaryOp::Eq => format!("(({l}) = ({r}))"),
            BinaryOp::Neq => format!("(({l}) != ({r}))"),
            BinaryOp::Lt => format!("(({l}) < ({r}))"),
            BinaryOp::Lte => format!("(({l}) <= ({r}))"),
            BinaryOp::Gt => format!("(({l}) > ({r}))"),
            BinaryOp::Gte => format!("(({l}) >= ({r}))"),
            BinaryOp::Add => format!("(({l}) + ({r}))"),
            BinaryOp::Sub => format!("(({l}) - ({r}))"),
            BinaryOp::Mul => format!("(({l}) * ({r}))"),
            BinaryOp::Div => {
                format!("(CAST(({l}) AS DOUBLE) / NULLIF(CAST(({r}) AS DOUBLE), 0.0))")
            }
            BinaryOp::Like => format!("(({l}) LIKE ({r}))"),
            BinaryOp::ILike => format!("(({l}) ILIKE ({r}))"),
        })
    }

    fn emit_function(
        &mut self,
        name: &str,
        distinct: bool,
        star: bool,
        args: &[Expr],
        filter: Option<&Expr>,
        allow_alias: bool,
    ) -> Result<String, SqlError> {
        let lower = name.to_ascii_lowercase();
        let filter_sql = if let Some(pred) = filter {
            format!(" FILTER (WHERE {})", self.emit_expr(pred, false)?)
        } else {
            String::new()
        };

        match lower.as_str() {
            "now" => Ok(self.push_param(DuckParam::Int(self.now_ns)).to_owned()),
            "time_bucket" => self.emit_time_bucket(args, allow_alias),
            "search" => self.emit_search(args, allow_alias),
            "count" => {
                if star || args.is_empty() {
                    Ok(format!("CAST(COUNT(*){filter_sql} AS BIGINT)"))
                } else {
                    let a = self.emit_expr(&args[0], allow_alias)?;
                    if distinct {
                        Ok(format!("CAST(COUNT(DISTINCT {a}){filter_sql} AS BIGINT)"))
                    } else {
                        Ok(format!("CAST(COUNT({a}){filter_sql} AS BIGINT)"))
                    }
                }
            }
            "sum" => {
                let a = self.emit_expr(&args[0], allow_alias)?;
                let is_dur = self.column_type_of(&args[0]) == Some(ColumnType::Duration);
                if is_dur {
                    Ok(format!("CAST(SUM({a}){filter_sql} AS BIGINT)"))
                } else {
                    Ok(format!("SUM({a}){filter_sql}"))
                }
            }
            "avg" => {
                let a = self.emit_expr(&args[0], allow_alias)?;
                let is_dur = self.column_type_of(&args[0]) == Some(ColumnType::Duration);
                if is_dur {
                    Ok(format!("CAST(ROUND(AVG({a}){filter_sql}) AS BIGINT)"))
                } else {
                    Ok(format!("AVG({a}){filter_sql}"))
                }
            }
            "min" => {
                let a = self.emit_expr(&args[0], allow_alias)?;
                Ok(format!("MIN({a}){filter_sql}"))
            }
            "max" => {
                let a = self.emit_expr(&args[0], allow_alias)?;
                Ok(format!("MAX({a}){filter_sql}"))
            }
            "increase" => Ok(format!("SUM(increase){filter_sql}")),
            "rate" => {
                let num = format!("SUM(increase){filter_sql}");
                let denom_secs = self.emit_rate_denom_secs();
                Ok(format!("(({num}) / NULLIF(({denom_secs}), 0.0))"))
            }
            "last" => {
                let a = self.emit_expr(&args[0], allow_alias)?;
                Ok(format!("arg_max({a}, ts_ns){filter_sql}"))
            }
            "quantile" => self.emit_quantile(args, &filter_sql, allow_alias),
            "lower" | "upper" | "abs" | "floor" | "ceil" | "nullif" => {
                let emitted: Result<Vec<_>, _> = args
                    .iter()
                    .map(|a| self.emit_expr(a, allow_alias))
                    .collect();
                Ok(format!(
                    "{}({})",
                    lower.to_ascii_uppercase(),
                    emitted?.join(", ")
                ))
            }
            "length" => {
                let a = self.emit_expr(&args[0], allow_alias)?;
                Ok(format!("CAST(length({a}) AS BIGINT)"))
            }
            "round" => {
                let a0 = self.emit_expr(&args[0], allow_alias)?;
                if args.len() == 2 {
                    let a1 = self.emit_expr(&args[1], allow_alias)?;
                    Ok(format!("round({a0}, CAST({a1} AS INTEGER))"))
                } else {
                    Ok(format!("round({a0})"))
                }
            }
            "substr" | "split_part" | "coalesce" => {
                let emitted: Result<Vec<_>, _> = args
                    .iter()
                    .map(|a| self.emit_expr(a, allow_alias))
                    .collect();
                Ok(format!("{lower}({})", emitted?.join(", ")))
            }
            _ => Err(SqlError::new(
                None,
                format!("unsupported function '{name}'"),
            )),
        }
    }

    fn emit_time_bucket(&mut self, args: &[Expr], allow_alias: bool) -> Result<String, SqlError> {
        let ts_sql = self.emit_expr(&args[0], allow_alias)?;
        let iv_ns = match &args[1].kind {
            ExprKind::Literal(Literal::String(s)) => {
                Interval::parse(s)
                    .map_err(|m| SqlError::new(Some(args[1].span), m))?
                    .nanos
            }
            ExprKind::Literal(Literal::Interval(iv)) => iv.nanos,
            _ => {
                return Err(SqlError::new(
                    Some(args[1].span),
                    "time_bucket expects interval literal",
                ));
            }
        };
        let p1 = self.push_param(DuckParam::Int(iv_ns));
        let p2 = self.push_param(DuckParam::Int(iv_ns));
        let p3 = self.push_param(DuckParam::Int(iv_ns));
        Ok(format!(
            "(({ts_sql}) - (((({ts_sql}) % {p1}) + {p2}) % {p3}))"
        ))
    }

    fn emit_search(&mut self, args: &[Expr], allow_alias: bool) -> Result<String, SqlError> {
        let body_sql = self.emit_expr(&args[0], allow_alias)?;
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

    #[expect(
        clippy::cast_precision_loss,
        reason = "SQL quantile parameter promoted to f64 for DuckDB"
    )]
    fn emit_quantile(
        &mut self,
        args: &[Expr],
        filter_sql: &str,
        allow_alias: bool,
    ) -> Result<String, SqlError> {
        let q = match &args[0].kind {
            ExprKind::Literal(Literal::Float(f)) => *f,
            ExprKind::Literal(Literal::Int(i)) => *i as f64,
            _ => return Err(SqlError::new(Some(args[0].span), "invalid quantile q")),
        };
        let expr_sql = self.emit_expr(&args[1], allow_alias)?;
        let pq = self.push_param(DuckParam::Float(q));
        let is_dur = self.column_type_of(&args[1]) == Some(ColumnType::Duration);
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

fn find_matching_select_ordinal(expr: &Expr, select: &[crate::ast::SelectItem]) -> Option<usize> {
    if let ExprKind::Column(name) = &expr.kind {
        for (idx, item) in select.iter().enumerate() {
            if item
                .alias
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(name))
            {
                return Some(idx + 1);
            }
        }
    }
    let printed = crate::print::format_expr(expr);
    for (idx, item) in select.iter().enumerate() {
        if crate::print::format_expr(&item.expr) == printed {
            return Some(idx + 1);
        }
    }
    None
}

fn resolve_alias(expr: &Expr, aliases: &BTreeMap<String, Expr>) -> Expr {
    if let ExprKind::Column(c) = &expr.kind
        && let Some(aliased) = aliases.get(&c.to_ascii_lowercase())
    {
        return aliased.clone();
    }
    expr.clone()
}

fn quote_ident(name: &str) -> String {
    let escaped = name.replace('"', "\"\"");
    format!("\"{escaped}\"")
}
