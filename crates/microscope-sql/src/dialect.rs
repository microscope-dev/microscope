//! Shared SQL dialect trait and AST-to-SQL query emitter.
//!
//! Centralizes Microscope SQL expression traversal, alias resolution, severity
//! range expansion, `CASE`/`BETWEEN`/`IN` emission, type inference, and query
//! assembly so backend emitters (`DuckDB`, `ClickHouse`) only supply
//! dialect-specific column mapping, parameter binding, and function translations.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use crate::ast::{
    BinaryOp, CaseBranch, Expr, ExprKind, GroupItem, Interval, Literal, OrderDir, OrderExpr,
    OrderItem, SelectItem, Span, TableName, TypeName, UnaryOp,
};
use crate::catalog::{
    AttrScope, ColumnType, Severity, SignalKind, SpanKind, SpanStatus, table_spec,
};
use crate::interp::parse_rfc3339_ns;
use crate::plan::Plan;

/// Backend-specific SQL code generation hooks consumed by [`emit_query`] and [`emit_expr`].
pub trait SqlDialect {
    type Error;

    fn table(&self) -> TableName;
    fn aliases(&self) -> &BTreeMap<String, Expr>;
    fn error(&self, span: Option<Span>, msg: impl Into<String>) -> Self::Error;

    /// Returns the SQL `FROM` target (e.g. `"logs"` or `"ms.logs AS _t LEFT JOIN ..."`).
    fn emit_from_clause(&mut self, plan: &Plan) -> Result<String, Self::Error>;

    /// Returns the optional SQL `WHERE` predicate body (without leading `WHERE`).
    fn emit_where_clause(&mut self, plan: &Plan) -> Result<Option<String>, Self::Error>;

    fn emit_literal(&mut self, lit: &Literal) -> String;
    fn bind_u64(&mut self, value: u64) -> String;
    fn bind_i64(&mut self, value: i64) -> String;
    fn bind_str(&mut self, value: String) -> String;

    fn emit_column(&mut self, lower_name: &str) -> String;
    fn severity_column_sql(&self) -> &'static str;
    fn emit_map_index(
        &mut self,
        map_lower: &str,
        key: &str,
        span: Span,
    ) -> Result<String, Self::Error>;
    fn type_name(&self, target: TypeName) -> &'static str;
    fn emit_div(&self, left: &str, right: &str) -> String;

    /// Dialect hook for encoding a string literal RHS against a known column type.
    /// Returning `None` falls back to normal [`emit_expr`].
    fn emit_typed_string_literal(&mut self, col_ty: ColumnType, literal: &str) -> Option<String> {
        match col_ty {
            ColumnType::SpanKind => {
                SpanKind::parse(literal).map(|k| self.bind_u64(u64::from(k as u8)))
            }
            ColumnType::SpanStatus => {
                SpanStatus::parse(literal).map(|st| self.bind_u64(u64::from(st as u8)))
            }
            ColumnType::SignalKind => {
                SignalKind::parse(literal).map(|sig| self.bind_u64(u64::from(sig as u8)))
            }
            ColumnType::AttrScope => {
                AttrScope::parse(literal).map(|sc| self.bind_u64(u64::from(sc as u8)))
            }
            ColumnType::Timestamp => parse_rfc3339_ns(literal).map(|ns| self.bind_i64(ns)),
            _ => None,
        }
    }

    /// Optional dialect override for `IN (...)` expressions (e.g. identity name-to-ID lookup).
    fn try_emit_in_list(
        &mut self,
        _expr: &Expr,
        _list: &[Expr],
        _negated: bool,
        _allow_alias: bool,
    ) -> Result<Option<String>, Self::Error> {
        Ok(None)
    }

    /// Optional dialect override for binary predicates (e.g. identity lookup or `unhex(trace_id)`).
    fn try_emit_binary(
        &mut self,
        _left: &Expr,
        _op: BinaryOp,
        _right: &Expr,
        _allow_alias: bool,
    ) -> Result<Option<String>, Self::Error> {
        Ok(None)
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "SQL function call AST carries distinct, star, args, filter, alias, and select slot"
    )]
    fn emit_function(
        &mut self,
        name: &str,
        distinct: bool,
        star: bool,
        args: &[Expr],
        filter: Option<&Expr>,
        allow_alias: bool,
        select_idx: Option<usize>,
    ) -> Result<String, Self::Error>;

    fn emit_group_item(&mut self, item: &GroupItem, plan: &Plan) -> Result<String, Self::Error> {
        let q = &plan.checked.query;
        match item {
            GroupItem::Ordinal(ord, _) => Ok(ord.to_string()),
            GroupItem::Expr(expr) => find_matching_select_ordinal(expr, &q.select).map_or_else(
                || {
                    let resolved = resolve_alias(expr, &plan.checked.aliases);
                    emit_expr(self, &resolved, false, None)
                },
                |ord| Ok(ord.to_string()),
            ),
        }
    }

    fn emit_order_item(&mut self, item: &OrderItem, plan: &Plan) -> Result<String, Self::Error> {
        let q = &plan.checked.query;
        let expr_sql = match &item.expr {
            OrderExpr::Ordinal(ord) => ord.to_string(),
            OrderExpr::Expr(expr) => {
                if let Some(ord) = find_matching_select_ordinal(expr, &q.select) {
                    ord.to_string()
                } else {
                    emit_expr(self, expr, true, None)?
                }
            }
        };
        let dir = match item.dir {
            OrderDir::Asc => "ASC NULLS LAST",
            OrderDir::Desc => "DESC NULLS LAST",
        };
        Ok(format!("{expr_sql} {dir}"))
    }

    fn quote_alias(&self, alias: &str) -> String {
        quote_ident(alias)
    }
}

/// Emits a complete `SELECT ... FROM ... [WHERE ...] [GROUP BY ...] [HAVING ...] [ORDER BY ...] [LIMIT ...] [OFFSET ...]`
/// statement for `plan` using `dialect`.
pub fn emit_query<D: SqlDialect + ?Sized>(
    dialect: &mut D,
    plan: &Plan,
) -> Result<String, D::Error> {
    let q = &plan.checked.query;
    let mut sql = String::from("SELECT ");
    if q.distinct {
        sql.push_str("DISTINCT ");
    }
    for (i, item) in q.select.iter().enumerate() {
        if i > 0 {
            sql.push_str(", ");
        }
        let expr_sql = emit_expr(dialect, &item.expr, false, Some(i))?;
        sql.push_str(&expr_sql);
        if let Some(ref alias) = item.alias {
            sql.push_str(" AS ");
            sql.push_str(&dialect.quote_alias(alias));
        }
    }

    let from = dialect.emit_from_clause(plan)?;
    let _ = write!(sql, " FROM {from}");

    if let Some(where_sql) = dialect.emit_where_clause(plan)? {
        let _ = write!(sql, " WHERE {where_sql}");
    }

    if !q.group_by.is_empty() {
        sql.push_str(" GROUP BY ");
        for (i, item) in q.group_by.iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&dialect.emit_group_item(item, plan)?);
        }
    }

    if let Some(ref having) = q.having {
        sql.push_str(" HAVING ");
        sql.push_str(&emit_expr(dialect, having, true, None)?);
    }

    if !q.order_by.is_empty() {
        sql.push_str(" ORDER BY ");
        for (i, item) in q.order_by.iter().enumerate() {
            if i > 0 {
                sql.push_str(", ");
            }
            sql.push_str(&dialect.emit_order_item(item, plan)?);
        }
    }

    if let Some(limit) = q.limit {
        let _ = write!(sql, " LIMIT {limit}");
    }
    if let Some(offset) = q.offset {
        let _ = write!(sql, " OFFSET {offset}");
    }

    Ok(sql)
}

/// Emits a single SQL expression using `dialect`.
pub fn emit_expr<D: SqlDialect + ?Sized>(
    dialect: &mut D,
    expr: &Expr,
    allow_alias: bool,
    select_idx: Option<usize>,
) -> Result<String, D::Error> {
    match &expr.kind {
        ExprKind::Literal(lit) => Ok(dialect.emit_literal(lit)),
        ExprKind::Column(name) => {
            let lower = name.to_ascii_lowercase();
            if allow_alias
                && let Some(aliased) = dialect.aliases().get(&lower).cloned()
                && !matches!(&aliased.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case(name))
            {
                return emit_expr(dialect, &aliased, false, select_idx);
            }
            Ok(dialect.emit_column(&lower))
        }
        ExprKind::MapIndex { map, key } => {
            dialect.emit_map_index(&map.to_ascii_lowercase(), key, expr.span)
        }
        ExprKind::Unary { op, expr } => {
            let inner = emit_expr(dialect, expr, allow_alias, None)?;
            Ok(match op {
                UnaryOp::Not => format!("(NOT ({inner}))"),
                UnaryOp::Neg => format!("(-({inner}))"),
            })
        }
        ExprKind::IsNull { expr, negated } => {
            let inner = emit_expr(dialect, expr, allow_alias, None)?;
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
            let v = emit_expr(dialect, expr, allow_alias, None)?;
            let lo = emit_typed_rhs(dialect, expr, low, allow_alias)?;
            let hi = emit_typed_rhs(dialect, expr, high, allow_alias)?;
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
        } => emit_in_list(dialect, expr, list, *negated, allow_alias),
        ExprKind::Binary { left, op, right } => emit_binary(dialect, left, *op, right, allow_alias),
        ExprKind::Case {
            operand,
            branches,
            else_expr,
        } => emit_case(
            dialect,
            operand.as_deref(),
            branches,
            else_expr.as_deref(),
            allow_alias,
        ),
        ExprKind::Cast { expr, target } => {
            let inner = emit_expr(dialect, expr, allow_alias, None)?;
            let ty = dialect.type_name(*target);
            Ok(format!("CAST(({inner}) AS {ty})"))
        }
        ExprKind::Function {
            name,
            distinct,
            star,
            args,
            filter,
        } => dialect.emit_function(
            name,
            *distinct,
            *star,
            args,
            filter.as_deref(),
            allow_alias,
            select_idx,
        ),
    }
}

/// Emits `rhs`, coercing string literals according to the inferred type of `lhs`.
pub fn emit_typed_rhs<D: SqlDialect + ?Sized>(
    dialect: &mut D,
    lhs: &Expr,
    rhs: &Expr,
    allow_alias: bool,
) -> Result<String, D::Error> {
    if let ExprKind::Literal(Literal::String(s)) = &rhs.kind
        && let Some(col_ty) = infer_expr_type(lhs, dialect.table(), dialect.aliases())
        && let Some(sql) = dialect.emit_typed_string_literal(col_ty, s)
    {
        return Ok(sql);
    }
    emit_expr(dialect, rhs, allow_alias, None)
}

fn emit_in_list<D: SqlDialect + ?Sized>(
    dialect: &mut D,
    expr: &Expr,
    list: &[Expr],
    negated: bool,
    allow_alias: bool,
) -> Result<String, D::Error> {
    if let Some(custom) = dialect.try_emit_in_list(expr, list, negated, allow_alias)? {
        return Ok(custom);
    }
    if is_severity_column(expr, dialect.table()) {
        let mut clauses = Vec::with_capacity(list.len());
        for item in list {
            let ExprKind::Literal(Literal::String(s)) = &item.kind else {
                return Err(dialect.error(
                    Some(item.span),
                    "severity IN list expects string level literals",
                ));
            };
            clauses.push(emit_severity_cmp(dialect, BinaryOp::Eq, s)?);
        }
        let joined = clauses.join(" OR ");
        return Ok(if negated {
            format!("(NOT ({joined}))")
        } else {
            format!("({joined})")
        });
    }
    let v = emit_expr(dialect, expr, allow_alias, None)?;
    let mut items = Vec::with_capacity(list.len());
    for item in list {
        items.push(emit_typed_rhs(dialect, expr, item, allow_alias)?);
    }
    Ok(if negated {
        format!("(({v}) NOT IN ({}))", items.join(", "))
    } else {
        format!("(({v}) IN ({}))", items.join(", "))
    })
}

fn emit_binary<D: SqlDialect + ?Sized>(
    dialect: &mut D,
    left: &Expr,
    op: BinaryOp,
    right: &Expr,
    allow_alias: bool,
) -> Result<String, D::Error> {
    if let Some(custom) = dialect.try_emit_binary(left, op, right, allow_alias)? {
        return Ok(custom);
    }

    let is_cmp = matches!(
        op,
        BinaryOp::Eq | BinaryOp::Neq | BinaryOp::Lt | BinaryOp::Lte | BinaryOp::Gt | BinaryOp::Gte
    );
    if is_cmp {
        if is_severity_column(left, dialect.table())
            && let ExprKind::Literal(Literal::String(s)) = &right.kind
        {
            return emit_severity_cmp(dialect, op, s);
        }
        if is_severity_column(right, dialect.table())
            && let ExprKind::Literal(Literal::String(s)) = &left.kind
        {
            return emit_severity_cmp(dialect, flip_comparison(op), s);
        }
    }

    let l = emit_typed_rhs(dialect, right, left, allow_alias)?;
    let r = emit_typed_rhs(dialect, left, right, allow_alias)?;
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
        BinaryOp::Div => dialect.emit_div(&l, &r),
        BinaryOp::Like => format!("(({l}) LIKE ({r}))"),
        BinaryOp::ILike => format!("(({l}) ILIKE ({r}))"),
    })
}

fn emit_case<D: SqlDialect + ?Sized>(
    dialect: &mut D,
    operand: Option<&Expr>,
    branches: &[CaseBranch],
    else_expr: Option<&Expr>,
    allow_alias: bool,
) -> Result<String, D::Error> {
    let mut s = String::from("CASE");
    if let Some(op) = operand {
        let _ = write!(s, " {}", emit_expr(dialect, op, allow_alias, None)?);
    }
    for b in branches {
        let w = if let Some(op) = operand {
            emit_typed_rhs(dialect, op, &b.when, allow_alias)?
        } else {
            emit_expr(dialect, &b.when, allow_alias, None)?
        };
        let t = emit_expr(dialect, &b.then, allow_alias, None)?;
        let _ = write!(s, " WHEN {w} THEN {t}");
    }
    if let Some(e) = else_expr {
        let _ = write!(s, " ELSE {}", emit_expr(dialect, e, allow_alias, None)?);
    }
    s.push_str(" END");
    Ok(s)
}

/// Emits an ordered severity comparison against the dialect's raw severity column.
pub fn emit_severity_cmp<D: SqlDialect + ?Sized>(
    dialect: &mut D,
    op: BinaryOp,
    level: &str,
) -> Result<String, D::Error> {
    let sev = Severity::parse(level)
        .ok_or_else(|| dialect.error(None, format!("invalid severity '{level}'")))?;
    let (lo, hi) = sev.range();
    let col = dialect.severity_column_sql().to_owned();
    Ok(match op {
        BinaryOp::Eq => {
            let p1 = dialect.bind_u64(u64::from(lo));
            let p2 = dialect.bind_u64(u64::from(hi));
            format!("({col} BETWEEN {p1} AND {p2})")
        }
        BinaryOp::Neq => {
            let p1 = dialect.bind_u64(u64::from(lo));
            let p2 = dialect.bind_u64(u64::from(hi));
            format!("(NOT ({col} BETWEEN {p1} AND {p2}))")
        }
        BinaryOp::Gte => {
            let p = dialect.bind_u64(u64::from(lo));
            format!("({col} >= {p})")
        }
        BinaryOp::Gt => {
            let p = dialect.bind_u64(u64::from(hi));
            format!("({col} > {p})")
        }
        BinaryOp::Lte => {
            let p = dialect.bind_u64(u64::from(hi));
            format!("({col} <= {p})")
        }
        BinaryOp::Lt => {
            let p = dialect.bind_u64(u64::from(lo));
            format!("({col} < {p})")
        }
        _ => return Err(dialect.error(None, "unsupported severity comparison")),
    })
}

/// Emits Euclidean `time_bucket(ts, interval)` SQL shared by `DuckDB` and `ClickHouse`.
pub fn emit_time_bucket<D: SqlDialect + ?Sized>(
    dialect: &mut D,
    args: &[Expr],
    allow_alias: bool,
) -> Result<String, D::Error> {
    let ts_sql = emit_expr(dialect, &args[0], allow_alias, None)?;
    let iv_ns = parse_interval_arg(&args[1]).map_err(|m| dialect.error(Some(args[1].span), m))?;
    let p1 = dialect.bind_i64(iv_ns);
    let p2 = dialect.bind_i64(iv_ns);
    let p3 = dialect.bind_i64(iv_ns);
    Ok(format!(
        "(({ts_sql}) - (((({ts_sql}) % {p1}) + {p2}) % {p3}))"
    ))
}

pub fn parse_interval_arg(arg: &Expr) -> Result<i64, String> {
    match &arg.kind {
        ExprKind::Literal(Literal::String(s)) => Interval::parse(s).map(|iv| iv.nanos),
        ExprKind::Literal(Literal::Interval(iv)) => Ok(iv.nanos),
        _ => Err("time_bucket expects interval literal".to_owned()),
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "SQL quantile literal promotes integer argument to f64"
)]
pub fn parse_quantile_arg(arg: &Expr) -> Result<f64, String> {
    match &arg.kind {
        ExprKind::Literal(Literal::Float(f)) => Ok(*f),
        ExprKind::Literal(Literal::Int(i)) => Ok(*i as f64),
        _ => Err("invalid quantile q".to_owned()),
    }
}

#[must_use]
pub const fn flip_comparison(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::Lte => BinaryOp::Gte,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::Gte => BinaryOp::Lte,
        other => other,
    }
}

#[must_use]
pub fn is_severity_column(expr: &Expr, table: TableName) -> bool {
    matches!(
        &expr.kind,
        ExprKind::Column(c)
            if table_spec(table).column(c).map(|col| col.ty) == Some(ColumnType::Severity)
    )
}

/// Infers the [`ColumnType`] of `expr` against `table` and `aliases`.
#[must_use]
pub fn infer_expr_type(
    expr: &Expr,
    table: TableName,
    aliases: &BTreeMap<String, Expr>,
) -> Option<ColumnType> {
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
            table_spec(table)
                .column(&lower)
                .map(|col| col.ty)
                .or_else(|| {
                    aliases
                        .get(&lower)
                        .filter(|aliased| {
                            !matches!(&aliased.kind, ExprKind::Column(ac) if ac.eq_ignore_ascii_case(c))
                        })
                        .and_then(|aliased| infer_expr_type(aliased, table, aliases))
                })
        }
        ExprKind::MapIndex { .. } => Some(ColumnType::String),
        ExprKind::Unary {
            op: UnaryOp::Not, ..
        }
        | ExprKind::IsNull { .. }
        | ExprKind::Between { .. }
        | ExprKind::InList { .. } => Some(ColumnType::Bool),
        ExprKind::Unary {
            op: UnaryOp::Neg,
            expr: inner,
        } => infer_expr_type(inner, table, aliases),
        ExprKind::Binary { left, op, right } => infer_binary_type(left, *op, right, table, aliases),
        ExprKind::Case {
            branches,
            else_expr,
            ..
        } => branches
            .iter()
            .find_map(|b| infer_expr_type(&b.then, table, aliases))
            .or_else(|| {
                else_expr
                    .as_deref()
                    .and_then(|e| infer_expr_type(e, table, aliases))
            }),
        ExprKind::Cast { target, .. } => Some(match target {
            TypeName::Int => ColumnType::Int,
            TypeName::Float => ColumnType::Float,
            TypeName::String => ColumnType::String,
            TypeName::Bool => ColumnType::Bool,
            TypeName::Timestamp => ColumnType::Timestamp,
            TypeName::Duration => ColumnType::Duration,
        }),
        ExprKind::Function { name, args, .. } => infer_function_type(name, args, table, aliases),
    }
}

fn infer_binary_type(
    left: &Expr,
    op: BinaryOp,
    right: &Expr,
    table: TableName,
    aliases: &BTreeMap<String, Expr>,
) -> Option<ColumnType> {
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
            let lt = infer_expr_type(left, table, aliases)?;
            let rt = infer_expr_type(right, table, aliases)?;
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
            let lt = infer_expr_type(left, table, aliases)?;
            let rt = infer_expr_type(right, table, aliases)?;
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

fn infer_function_type(
    name: &str,
    args: &[Expr],
    table: TableName,
    aliases: &BTreeMap<String, Expr>,
) -> Option<ColumnType> {
    match name.to_ascii_lowercase().as_str() {
        "count" | "length" => Some(ColumnType::Int),
        "rate" | "increase" | "round" | "floor" | "ceil" => Some(ColumnType::Float),
        "now" | "time_bucket" => Some(ColumnType::Timestamp),
        "search" => Some(ColumnType::Bool),
        "lower" | "upper" | "substr" | "split_part" => Some(ColumnType::String),
        "abs" | "min" | "max" | "last" | "sum" => args
            .first()
            .and_then(|a| infer_expr_type(a, table, aliases)),
        "avg" => match args
            .first()
            .and_then(|a| infer_expr_type(a, table, aliases))
        {
            Some(ColumnType::Int) => Some(ColumnType::Float),
            other => other,
        },
        "quantile" => match args.get(1).and_then(|a| infer_expr_type(a, table, aliases)) {
            Some(ColumnType::Duration) => Some(ColumnType::Duration),
            Some(_) => Some(ColumnType::Float),
            None => None,
        },
        "coalesce" | "nullif" => args
            .iter()
            .find(|a| !matches!(a.kind, ExprKind::Literal(Literal::Null)))
            .or_else(|| args.first())
            .and_then(|a| infer_expr_type(a, table, aliases)),
        _ => None,
    }
}

#[must_use]
pub fn find_matching_select_ordinal(expr: &Expr, select: &[SelectItem]) -> Option<usize> {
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

#[must_use]
pub fn resolve_alias(expr: &Expr, aliases: &BTreeMap<String, Expr>) -> Expr {
    if let ExprKind::Column(c) = &expr.kind
        && let Some(aliased) = aliases.get(&c.to_ascii_lowercase())
    {
        return aliased.clone();
    }
    expr.clone()
}

#[must_use]
pub fn quote_ident(name: &str) -> String {
    let escaped = name.replace('"', "\"\"");
    format!("\"{escaped}\"")
}
