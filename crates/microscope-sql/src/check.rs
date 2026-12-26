//! Static type checker, enum validator, and function allowlist verifier for Microscope SQL.

use std::collections::{BTreeMap, BTreeSet};

use crate::ast::{
    BinaryOp, Expr, ExprKind, GroupItem, Interval, Literal, OrderExpr, Query, Span, TableName,
    TypeName, UnaryOp,
};
use crate::catalog::{
    AttrScope, ColumnType, FUNCTIONS, MetricKind, Severity, SignalKind, SpanKind, SpanStatus,
    function_spec, table_spec,
};
use crate::error::{SqlError, did_you_mean};
use crate::interp::{ColumnMeta, expr_contains_aggregate};

/// Result of checking a parsed query against the Microscope SQL catalog.
#[derive(Clone, Debug)]
pub struct CheckedQuery {
    pub query: Query,
    pub columns: Vec<ColumnMeta>,
    pub referenced_columns: BTreeSet<String>,
    pub uses_raw_only: bool,
    pub is_aggregate: bool,
    pub uses_rate_or_increase: bool,
    pub uses_quantile: bool,
    pub uses_histogram_value: bool,
    pub uses_search: bool,
    pub has_explicit_ts: bool,
    pub has_explicit_counter_filter: bool,
    pub time_bucket_ns: Option<i64>,
    pub aliases: BTreeMap<String, Expr>,
}

/// Validates `query` against the catalog and returns a `CheckedQuery`.
pub fn check(query: Query) -> Result<CheckedQuery, SqlError> {
    let mut checker = Checker {
        table: query.from,
        referenced_columns: BTreeSet::new(),
        uses_raw_only: false,
        uses_rate_or_increase: false,
        uses_quantile: false,
        uses_histogram_value: false,
        uses_search: false,
        has_explicit_ts: false,
        whole_column: false,
        aliases: BTreeMap::new(),
        alias_types: BTreeMap::new(),
    };

    // Check WHERE clause (no aggregates allowed).
    if let Some(ref pred) = query.where_clause {
        let ty = checker.check_expr(pred, false, false)?;
        if ty != ColumnType::Bool {
            return Err(SqlError::new(
                Some(pred.span),
                format!("WHERE clause must evaluate to bool, got {}", ty.as_str()),
            ));
        }
        checker.has_explicit_ts = crate::interp::expr_mentions_ts(pred);
    }

    // Check SELECT list and collect aliases.
    let mut out_cols = Vec::with_capacity(query.select.len());
    let mut has_agg = false;
    let mut nested = None;
    for (idx, item) in query.select.iter().enumerate() {
        if expr_contains_aggregate(&item.expr) {
            has_agg = true;
        }
        checker.whole_column = matches!(item.expr.kind, ExprKind::Column(_));
        let ty = checker.check_expr(&item.expr, true, false)?;
        checker.whole_column = false;
        if ty == ColumnType::Distribution {
            return Err(SqlError::new(
                Some(item.span),
                "histogram column 'value' can only be used inside quantile(q, value)",
            ));
        }
        if ty.is_nested() {
            nested = nested.or(Some((item.span, ty)));
        }
        let col_name = item
            .alias
            .clone()
            .unwrap_or_else(|| default_col_name(&item.expr, idx));
        if let Some(ref alias) = item.alias {
            let lower = alias.to_ascii_lowercase();
            checker.aliases.insert(lower.clone(), item.expr.clone());
            checker.alias_types.insert(lower, ty);
        }
        out_cols.push(ColumnMeta { name: col_name, ty });
    }

    // Check GROUP BY.
    let mut time_bucket_ns = None;
    for item in &query.group_by {
        match item {
            GroupItem::Ordinal(ord, span) => {
                let idx = usize::try_from(*ord).unwrap_or(0).saturating_sub(1);
                let Some(sel) = query.select.get(idx) else {
                    return Err(SqlError::new(
                        Some(*span),
                        format!(
                            "GROUP BY ordinal {ord} is out of range (SELECT has {} items)",
                            query.select.len()
                        ),
                    ));
                };
                if expr_contains_aggregate(&sel.expr) {
                    return Err(SqlError::new(
                        Some(*span),
                        "GROUP BY cannot reference an aggregate expression",
                    ));
                }
                if let Some(iv) = extract_time_bucket_ns(&sel.expr) {
                    time_bucket_ns = Some(iv);
                }
            }
            GroupItem::Expr(expr) => {
                let resolved = resolve_alias_expr(expr, &checker.aliases);
                if expr_contains_aggregate(&resolved) {
                    return Err(SqlError::new(
                        Some(expr.span),
                        "GROUP BY cannot contain aggregate functions",
                    ));
                }
                let _ = checker.check_expr(&resolved, false, false)?;
                if let Some(iv) = extract_time_bucket_ns(&resolved) {
                    time_bucket_ns = Some(iv);
                }
            }
        }
    }

    // Check HAVING.
    if let Some(ref having) = query.having {
        has_agg = true;
        let ty = checker.check_expr(having, true, true)?;
        if ty != ColumnType::Bool {
            return Err(SqlError::new(
                Some(having.span),
                format!("HAVING clause must evaluate to bool, got {}", ty.as_str()),
            ));
        }
    }

    let is_aggregate = has_agg || !query.group_by.is_empty();
    if let Some((span, ty)) = nested
        && (is_aggregate || query.distinct)
    {
        return Err(nested_misuse(span, ty));
    }

    // Check ORDER BY.
    for item in &query.order_by {
        match &item.expr {
            OrderExpr::Ordinal(ord) => {
                let idx = usize::try_from(*ord).unwrap_or(0).saturating_sub(1);
                if idx >= query.select.len() {
                    return Err(SqlError::new(
                        Some(item.span),
                        format!(
                            "ORDER BY ordinal {ord} is out of range (SELECT has {} items)",
                            query.select.len()
                        ),
                    ));
                }
                if let Some(ty) = out_cols.get(idx).map(|col| col.ty)
                    && ty.is_nested()
                {
                    return Err(nested_misuse(item.span, ty));
                }
            }
            OrderExpr::Expr(expr) => {
                let _ = checker.check_expr(expr, is_aggregate, true)?;
            }
        }
    }

    let has_explicit_counter_filter = query
        .where_clause
        .as_ref()
        .is_some_and(expr_filters_kind_counter);

    Ok(CheckedQuery {
        query,
        columns: out_cols,
        referenced_columns: checker.referenced_columns,
        uses_raw_only: checker.uses_raw_only,
        is_aggregate,
        uses_rate_or_increase: checker.uses_rate_or_increase,
        uses_quantile: checker.uses_quantile,
        uses_histogram_value: checker.uses_histogram_value,
        uses_search: checker.uses_search,
        has_explicit_ts: checker.has_explicit_ts,
        has_explicit_counter_filter,
        time_bucket_ns,
        aliases: checker.aliases,
    })
}

fn nested_misuse(span: Span, ty: ColumnType) -> SqlError {
    let hint = if ty == ColumnType::Map {
        "; index a key like attrs['user.id']"
    } else {
        ""
    };
    SqlError::new(
        Some(span),
        format!(
            "{} columns can only be selected as they are, without grouping{hint}",
            ty.as_str()
        ),
    )
}

struct Checker {
    table: TableName,
    referenced_columns: BTreeSet<String>,
    uses_raw_only: bool,
    uses_rate_or_increase: bool,
    uses_quantile: bool,
    uses_histogram_value: bool,
    uses_search: bool,
    has_explicit_ts: bool,
    /// Set while checking a SELECT item that is just a column.
    whole_column: bool,
    aliases: BTreeMap<String, Expr>,
    alias_types: BTreeMap<String, ColumnType>,
}

impl Checker {
    fn check_expr(
        &mut self,
        expr: &Expr,
        allow_agg: bool,
        allow_alias: bool,
    ) -> Result<ColumnType, SqlError> {
        let spec = table_spec(self.table);
        match &expr.kind {
            ExprKind::Literal(lit) => Ok(match lit {
                Literal::Bool(_) => ColumnType::Bool,
                Literal::Int(_) => ColumnType::Int,
                Literal::Float(_) => ColumnType::Float,
                Literal::Null | Literal::String(_) => ColumnType::String,
                Literal::Interval(_) => ColumnType::Duration,
            }),
            ExprKind::Column(name) => {
                let lower = name.to_ascii_lowercase();
                if let Some(col) = spec.column(&lower) {
                    if col.ty.is_nested() && !self.whole_column {
                        return Err(nested_misuse(expr.span, col.ty));
                    }
                    self.referenced_columns.insert(col.name.to_owned());
                    if col.raw_only {
                        self.uses_raw_only = true;
                    }
                    return Ok(col.ty);
                }
                if allow_alias && let Some(&ty) = self.alias_types.get(&lower) {
                    if ty.is_nested() {
                        return Err(nested_misuse(expr.span, ty));
                    }
                    return Ok(ty);
                }
                let cols = spec.column_names();
                let mut err = SqlError::new(
                    Some(expr.span),
                    format!("unknown column '{name}' on table '{}'", self.table.as_str()),
                );
                if let Some(suggestion) = did_you_mean(name, &cols) {
                    err = err.with_hint(format!(
                        "did you mean '{suggestion}'? (run `microscope sql schema {}` for all columns)",
                        self.table.as_str()
                    ));
                } else {
                    err = err.with_hint(format!("available columns: {}", cols.join(", ")));
                }
                Err(err)
            }
            ExprKind::MapIndex { map, .. } => {
                let lower = map.to_ascii_lowercase();
                let Some(col) = spec.column(&lower) else {
                    let cols = spec.column_names();
                    let mut err = SqlError::new(
                        Some(expr.span),
                        format!(
                            "unknown map column '{map}' on table '{}'",
                            self.table.as_str()
                        ),
                    );
                    if let Some(s) = did_you_mean(map, &cols) {
                        err = err.with_hint(format!("did you mean '{s}'?"));
                    }
                    return Err(err);
                };
                if col.ty != ColumnType::Map {
                    return Err(SqlError::new(
                        Some(expr.span),
                        format!("column '{}' is {}, not a map", col.name, col.ty.as_str()),
                    ));
                }
                self.referenced_columns.insert(col.name.to_owned());
                if col.raw_only {
                    self.uses_raw_only = true;
                }
                Ok(ColumnType::String)
            }
            ExprKind::Unary { op, expr: inner } => {
                let ty = self.check_expr(inner, allow_agg, allow_alias)?;
                match op {
                    UnaryOp::Not => {
                        if ty != ColumnType::Bool {
                            return Err(SqlError::new(
                                Some(expr.span),
                                format!("NOT expects bool, got {}", ty.as_str()),
                            ));
                        }
                        Ok(ColumnType::Bool)
                    }
                    UnaryOp::Neg => {
                        if !ty.is_numeric() && ty != ColumnType::Duration {
                            return Err(SqlError::new(
                                Some(expr.span),
                                format!(
                                    "unary '-' expects numeric or duration, got {}",
                                    ty.as_str()
                                ),
                            ));
                        }
                        Ok(ty)
                    }
                }
            }
            ExprKind::Binary { left, op, right } => {
                let lt = self.check_expr(left, allow_agg, allow_alias)?;
                let rt = self.check_expr(right, allow_agg, allow_alias)?;
                Self::check_binary(expr.span, *op, left, lt, right, rt)
            }
            ExprKind::IsNull { expr: inner, .. } => {
                let _ = self.check_expr(inner, allow_agg, allow_alias)?;
                Ok(ColumnType::Bool)
            }
            ExprKind::Between {
                expr: inner,
                low,
                high,
                ..
            } => {
                let vt = self.check_expr(inner, allow_agg, allow_alias)?;
                let lt = self.check_expr(low, allow_agg, allow_alias)?;
                let ht = self.check_expr(high, allow_agg, allow_alias)?;
                validate_enum_literal(vt, low)?;
                validate_enum_literal(vt, high)?;
                if !types_comparable(vt, lt) || !types_comparable(vt, ht) {
                    return Err(SqlError::new(
                        Some(expr.span),
                        format!(
                            "incompatible types in BETWEEN: {}, {}, {}",
                            vt.as_str(),
                            lt.as_str(),
                            ht.as_str()
                        ),
                    ));
                }
                Ok(ColumnType::Bool)
            }
            ExprKind::InList {
                expr: inner, list, ..
            } => {
                let vt = self.check_expr(inner, allow_agg, allow_alias)?;
                for item in list {
                    let it = self.check_expr(item, allow_agg, allow_alias)?;
                    validate_enum_literal(vt, item)?;
                    if !types_comparable(vt, it) {
                        return Err(SqlError::new(
                            Some(item.span),
                            format!(
                                "incompatible type in IN list: expected {}, got {}",
                                vt.as_str(),
                                it.as_str()
                            ),
                        ));
                    }
                }
                Ok(ColumnType::Bool)
            }
            ExprKind::Case {
                operand,
                branches,
                else_expr,
            } => {
                let op_ty = match operand {
                    Some(op) => Some(self.check_expr(op, allow_agg, allow_alias)?),
                    None => None,
                };
                let mut result_ty: Option<ColumnType> = None;
                for b in branches {
                    let wt = self.check_expr(&b.when, allow_agg, allow_alias)?;
                    if let Some(ot) = op_ty {
                        validate_enum_literal(ot, &b.when)?;
                        if !types_comparable(ot, wt) {
                            return Err(SqlError::new(
                                Some(b.when.span),
                                format!(
                                    "CASE WHEN type {} does not match operand type {}",
                                    wt.as_str(),
                                    ot.as_str()
                                ),
                            ));
                        }
                    } else if wt != ColumnType::Bool {
                        return Err(SqlError::new(
                            Some(b.when.span),
                            format!("CASE WHEN condition must be bool, got {}", wt.as_str()),
                        ));
                    }
                    let tt = self.check_expr(&b.then, allow_agg, allow_alias)?;
                    if result_ty.is_none() {
                        result_ty = Some(tt);
                    }
                }
                if let Some(e) = else_expr {
                    let et = self.check_expr(e, allow_agg, allow_alias)?;
                    if result_ty.is_none() {
                        result_ty = Some(et);
                    }
                }
                Ok(result_ty.unwrap_or(ColumnType::String))
            }
            ExprKind::Cast {
                expr: inner,
                target,
            } => {
                let _ = self.check_expr(inner, allow_agg, allow_alias)?;
                Ok(match target {
                    TypeName::Int => ColumnType::Int,
                    TypeName::Float => ColumnType::Float,
                    TypeName::String => ColumnType::String,
                    TypeName::Bool => ColumnType::Bool,
                    TypeName::Timestamp => ColumnType::Timestamp,
                    TypeName::Duration => ColumnType::Duration,
                })
            }
            ExprKind::Function {
                name,
                distinct,
                star,
                args,
                filter,
            } => self.check_function(
                expr.span,
                name,
                *distinct,
                *star,
                args,
                filter.as_deref(),
                allow_agg,
                allow_alias,
            ),
        }
    }

    fn check_binary(
        span: crate::ast::Span,
        op: BinaryOp,
        left: &Expr,
        lt: ColumnType,
        right: &Expr,
        rt: ColumnType,
    ) -> Result<ColumnType, SqlError> {
        match op {
            BinaryOp::And | BinaryOp::Or => {
                if lt != ColumnType::Bool || rt != ColumnType::Bool {
                    return Err(SqlError::new(
                        Some(span),
                        format!(
                            "logical operator requires bool operands, got {} and {}",
                            lt.as_str(),
                            rt.as_str()
                        ),
                    ));
                }
                Ok(ColumnType::Bool)
            }
            BinaryOp::Like | BinaryOp::ILike => {
                if !is_string_like(lt) || !is_string_like(rt) {
                    return Err(SqlError::new(
                        Some(span),
                        format!(
                            "LIKE/ILIKE requires string operands, got {} and {}",
                            lt.as_str(),
                            rt.as_str()
                        ),
                    ));
                }
                Ok(ColumnType::Bool)
            }
            BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Lte
            | BinaryOp::Gt
            | BinaryOp::Gte => {
                validate_enum_literal(lt, right)?;
                validate_enum_literal(rt, left)?;
                validate_id_literal(lt, right)?;
                validate_id_literal(rt, left)?;
                if !types_comparable(lt, rt) {
                    return Err(SqlError::new(
                        Some(span),
                        format!("cannot compare {} and {}", lt.as_str(), rt.as_str()),
                    ));
                }
                Ok(ColumnType::Bool)
            }
            BinaryOp::Add | BinaryOp::Sub => {
                if lt == ColumnType::Timestamp && rt == ColumnType::Duration {
                    return Ok(ColumnType::Timestamp);
                }
                if op == BinaryOp::Add && lt == ColumnType::Duration && rt == ColumnType::Timestamp
                {
                    return Ok(ColumnType::Timestamp);
                }
                if op == BinaryOp::Sub && lt == ColumnType::Timestamp && rt == ColumnType::Timestamp
                {
                    return Ok(ColumnType::Duration);
                }
                if lt == ColumnType::Duration && rt == ColumnType::Duration {
                    return Ok(ColumnType::Duration);
                }
                if lt.is_numeric() && rt.is_numeric() {
                    if lt == ColumnType::Float || rt == ColumnType::Float {
                        return Ok(ColumnType::Float);
                    }
                    return Ok(ColumnType::Int);
                }
                Err(SqlError::new(
                    Some(span),
                    format!(
                        "cannot apply arithmetic to {} and {}",
                        lt.as_str(),
                        rt.as_str()
                    ),
                ))
            }
            BinaryOp::Mul => {
                if lt.is_numeric() && rt.is_numeric() {
                    if lt == ColumnType::Float || rt == ColumnType::Float {
                        Ok(ColumnType::Float)
                    } else {
                        Ok(ColumnType::Int)
                    }
                } else {
                    Err(SqlError::new(
                        Some(span),
                        format!("cannot multiply {} and {}", lt.as_str(), rt.as_str()),
                    ))
                }
            }
            BinaryOp::Div => {
                if (lt.is_numeric() || lt == ColumnType::Duration)
                    && (rt.is_numeric() || rt == ColumnType::Duration)
                {
                    Ok(ColumnType::Float)
                } else {
                    Err(SqlError::new(
                        Some(span),
                        format!("cannot divide {} and {}", lt.as_str(), rt.as_str()),
                    ))
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn check_function(
        &mut self,
        span: crate::ast::Span,
        name: &str,
        distinct: bool,
        star: bool,
        args: &[Expr],
        filter: Option<&Expr>,
        allow_agg: bool,
        allow_alias: bool,
    ) -> Result<ColumnType, SqlError> {
        let lower = name.to_ascii_lowercase();
        let Some(spec) = function_spec(&lower) else {
            let names: Vec<&str> = FUNCTIONS.iter().map(|f| f.name).collect();
            let mut err = SqlError::new(Some(span), format!("unknown function '{name}'"));
            if let Some(s) = did_you_mean(name, &names) {
                err = err.with_hint(format!("did you mean '{s}'?"));
            } else {
                err = err.with_hint(format!("supported functions: {}", names.join(", ")));
            }
            return Err(err);
        };

        if spec.is_aggregate && !allow_agg {
            return Err(SqlError::new(
                Some(span),
                format!("aggregate function '{name}()' is not allowed here"),
            ));
        }

        if !spec.is_aggregate && filter.is_some() {
            return Err(SqlError::new(
                Some(span),
                format!(
                    "FILTER (WHERE ...) is only allowed on aggregate functions, not '{name}()'"
                ),
            ));
        }

        if let Some(pred) = filter {
            let pt = self.check_expr(pred, false, false)?;
            if pt != ColumnType::Bool {
                return Err(SqlError::new(
                    Some(pred.span),
                    format!("FILTER predicate must be bool, got {}", pt.as_str()),
                ));
            }
        }

        if star && lower != "count" {
            return Err(SqlError::new(
                Some(span),
                format!("'*' argument is only allowed in count(*), not '{name}(*)'"),
            ));
        }
        if distinct && lower != "count" {
            return Err(SqlError::new(
                Some(span),
                format!("DISTINCT is only supported in count(DISTINCT x), not '{name}()'"),
            ));
        }

        let num_args = if star { 0 } else { args.len() };
        if !star && (num_args < spec.min_args || num_args > spec.max_args) {
            return Err(SqlError::new(
                Some(span),
                format!(
                    "{}() expects {}{} argument(s), got {num_args}",
                    spec.name,
                    spec.min_args,
                    if spec.max_args > spec.min_args {
                        format!("..={}", spec.max_args)
                    } else {
                        String::new()
                    }
                ),
            )
            .with_hint(format!("signature: {}", spec.signature)));
        }

        // Prevent nested aggregates inside aggregate arguments.
        let child_allow_agg = if spec.is_aggregate { false } else { allow_agg };

        match lower.as_str() {
            "count" => {
                for arg in args {
                    let _ = self.check_expr(arg, child_allow_agg, allow_alias)?;
                }
                Ok(ColumnType::Int)
            }
            "sum" | "avg" => {
                let at = self.check_expr(&args[0], child_allow_agg, allow_alias)?;
                if !at.is_numeric() && at != ColumnType::Duration {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("{lower}() expects numeric or duration, got {}", at.as_str()),
                    ));
                }
                if lower == "avg" && at == ColumnType::Int {
                    Ok(ColumnType::Float)
                } else {
                    Ok(at)
                }
            }
            "min" | "max" => {
                let at = self.check_expr(&args[0], child_allow_agg, allow_alias)?;
                if matches!(
                    at,
                    ColumnType::Map | ColumnType::Distribution | ColumnType::StringList
                ) {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("{lower}() cannot be applied to {}", at.as_str()),
                    ));
                }
                Ok(at)
            }
            "rate" | "increase" => {
                if self.table != TableName::Metrics {
                    return Err(SqlError::new(
                        Some(span),
                        format!("{lower}() is only valid on the metrics table"),
                    ));
                }
                if !matches!(&args[0].kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("value"))
                {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("{lower}() must be called as {lower}(value)"),
                    ));
                }
                let _ = self.check_expr(&args[0], false, false)?;
                self.uses_rate_or_increase = true;
                Ok(ColumnType::Float)
            }
            "last" => {
                if !table_spec(self.table).has_ts {
                    return Err(SqlError::new(
                        Some(span),
                        format!(
                            "last() requires a timestamped table, not '{}'",
                            self.table.as_str()
                        ),
                    ));
                }
                self.check_expr(&args[0], false, false)
            }
            "quantile" => {
                self.uses_quantile = true;
                let q = match &args[0].kind {
                    ExprKind::Literal(Literal::Float(f)) => *f,
                    ExprKind::Literal(Literal::Int(i)) => *i as f64,
                    _ => {
                        return Err(SqlError::new(
                            Some(args[0].span),
                            "quantile(q, expr) requires a float literal q in (0, 1)",
                        ));
                    }
                };
                if !(0.0 < q && q < 1.0) {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("quantile q must be strictly between 0 and 1, got {q}"),
                    ));
                }
                let vt = self.check_expr(&args[1], false, false)?;
                match vt {
                    ColumnType::Duration => Ok(ColumnType::Duration),
                    ColumnType::Int | ColumnType::Float => Ok(ColumnType::Float),
                    ColumnType::Distribution => {
                        self.uses_histogram_value = true;
                        Ok(ColumnType::Float)
                    }
                    _ => Err(SqlError::new(
                        Some(args[1].span),
                        format!(
                            "quantile() expects duration, numeric, or histogram value, got {}",
                            vt.as_str()
                        ),
                    )),
                }
            }
            "now" => Ok(ColumnType::Timestamp),
            "time_bucket" => {
                let t0 = self.check_expr(&args[0], child_allow_agg, allow_alias)?;
                if t0 != ColumnType::Timestamp {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!(
                            "time_bucket() first argument must be timestamp, got {}",
                            t0.as_str()
                        ),
                    ));
                }
                match &args[1].kind {
                    ExprKind::Literal(Literal::String(s)) => {
                        Interval::parse(s).map_err(|m| SqlError::new(Some(args[1].span), m))?;
                    }
                    ExprKind::Literal(Literal::Interval(_)) => {}
                    _ => {
                        return Err(SqlError::new(
                            Some(args[1].span),
                            "time_bucket() second argument must be an interval string literal, e.g. '5 minutes'",
                        ));
                    }
                }
                Ok(ColumnType::Timestamp)
            }
            "search" => {
                let t0 = self.check_expr(&args[0], child_allow_agg, allow_alias)?;
                if !is_string_like(t0) {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!(
                            "search() first argument must be string, got {}",
                            t0.as_str()
                        ),
                    ));
                }
                if !matches!(&args[1].kind, ExprKind::Literal(Literal::String(_))) {
                    return Err(SqlError::new(
                        Some(args[1].span),
                        "search() second argument must be a string literal",
                    ));
                }
                self.uses_search = true;
                self.uses_raw_only = true;
                Ok(ColumnType::Bool)
            }
            "lower" | "upper" => {
                let t = self.check_expr(&args[0], child_allow_agg, allow_alias)?;
                if !is_string_like(t) {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("{lower}() expects string, got {}", t.as_str()),
                    ));
                }
                Ok(ColumnType::String)
            }
            "length" => {
                let t = self.check_expr(&args[0], child_allow_agg, allow_alias)?;
                if !is_string_like(t) {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("length() expects string, got {}", t.as_str()),
                    ));
                }
                Ok(ColumnType::Int)
            }
            "substr" => {
                let t0 = self.check_expr(&args[0], child_allow_agg, allow_alias)?;
                let t1 = self.check_expr(&args[1], child_allow_agg, allow_alias)?;
                if !is_string_like(t0) || t1 != ColumnType::Int {
                    return Err(SqlError::new(
                        Some(span),
                        "substr(s, start[, len]) expects (string, int[, int])",
                    ));
                }
                if let Some(a2) = args.get(2) {
                    let t2 = self.check_expr(a2, child_allow_agg, allow_alias)?;
                    if t2 != ColumnType::Int {
                        return Err(SqlError::new(Some(a2.span), "substr() length must be int"));
                    }
                }
                Ok(ColumnType::String)
            }
            "split_part" => {
                let t0 = self.check_expr(&args[0], child_allow_agg, allow_alias)?;
                let t1 = self.check_expr(&args[1], child_allow_agg, allow_alias)?;
                let t2 = self.check_expr(&args[2], child_allow_agg, allow_alias)?;
                if !is_string_like(t0) || !is_string_like(t1) || t2 != ColumnType::Int {
                    return Err(SqlError::new(
                        Some(span),
                        "split_part(s, delim, index) expects (string, string, int)",
                    ));
                }
                Ok(ColumnType::String)
            }
            "abs" => {
                let t = self.check_expr(&args[0], child_allow_agg, allow_alias)?;
                if !t.is_numeric() && t != ColumnType::Duration {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("abs() expects numeric or duration, got {}", t.as_str()),
                    ));
                }
                Ok(t)
            }
            "round" | "floor" | "ceil" => {
                let t0 = self.check_expr(&args[0], child_allow_agg, allow_alias)?;
                if !t0.is_numeric() {
                    return Err(SqlError::new(
                        Some(args[0].span),
                        format!("{lower}() expects numeric, got {}", t0.as_str()),
                    ));
                }
                if let Some(a1) = args.get(1) {
                    let t1 = self.check_expr(a1, child_allow_agg, allow_alias)?;
                    if t1 != ColumnType::Int {
                        return Err(SqlError::new(
                            Some(a1.span),
                            "round() digits argument must be int",
                        ));
                    }
                }
                Ok(ColumnType::Float)
            }
            "coalesce" | "nullif" => {
                let mut ty = ColumnType::String;
                for (i, arg) in args.iter().enumerate() {
                    let t = self.check_expr(arg, child_allow_agg, allow_alias)?;
                    if (i == 0 && !matches!(arg.kind, ExprKind::Literal(Literal::Null)))
                        || (ty == ColumnType::String
                            && matches!(args[0].kind, ExprKind::Literal(Literal::Null)))
                    {
                        ty = t;
                    }
                }
                Ok(ty)
            }
            _ => Err(SqlError::new(
                Some(span),
                format!("unsupported function '{name}'"),
            )),
        }
    }
}

const fn is_string_like(ty: ColumnType) -> bool {
    matches!(
        ty,
        ColumnType::String
            | ColumnType::TraceId
            | ColumnType::SpanId
            | ColumnType::Severity
            | ColumnType::SpanKind
            | ColumnType::SpanStatus
            | ColumnType::MetricKind
            | ColumnType::SignalKind
            | ColumnType::AttrScope
    )
}

fn types_comparable(a: ColumnType, b: ColumnType) -> bool {
    if a == b {
        return true;
    }
    if a.is_numeric() && b.is_numeric() {
        return true;
    }
    matches!(
        (a, b),
        (
            ColumnType::Timestamp
                | ColumnType::Severity
                | ColumnType::SpanKind
                | ColumnType::SpanStatus
                | ColumnType::MetricKind
                | ColumnType::SignalKind
                | ColumnType::AttrScope
                | ColumnType::TraceId
                | ColumnType::SpanId,
            ColumnType::String
        ) | (
            ColumnType::String,
            ColumnType::Timestamp
                | ColumnType::Severity
                | ColumnType::SpanKind
                | ColumnType::SpanStatus
                | ColumnType::MetricKind
                | ColumnType::SignalKind
                | ColumnType::AttrScope
                | ColumnType::TraceId
                | ColumnType::SpanId
        )
    )
}

fn validate_enum_literal(ty: ColumnType, expr: &Expr) -> Result<(), SqlError> {
    let ExprKind::Literal(Literal::String(s)) = &expr.kind else {
        return Ok(());
    };
    let (valid, names, label) = match ty {
        ColumnType::Severity => (Severity::parse(s).is_some(), Severity::NAMES, "severity"),
        ColumnType::SpanKind => (SpanKind::parse(s).is_some(), SpanKind::NAMES, "span kind"),
        ColumnType::SpanStatus => (
            SpanStatus::parse(s).is_some(),
            SpanStatus::NAMES,
            "span status",
        ),
        ColumnType::MetricKind => (
            MetricKind::parse(s).is_some(),
            MetricKind::NAMES,
            "metric kind",
        ),
        ColumnType::SignalKind => (SignalKind::parse(s).is_some(), SignalKind::NAMES, "signal"),
        ColumnType::AttrScope => (AttrScope::parse(s).is_some(), AttrScope::NAMES, "scope"),
        _ => return Ok(()),
    };
    if !valid {
        let mut err = SqlError::new(Some(expr.span), format!("invalid {label} '{s}'"));
        if let Some(hint) = did_you_mean(s, names) {
            err = err.with_hint(format!(
                "did you mean '{hint}'? (valid values: {})",
                names.join(", ")
            ));
        } else {
            err = err.with_hint(format!("valid values: {}", names.join(", ")));
        }
        return Err(err);
    }
    Ok(())
}

fn validate_id_literal(ty: ColumnType, expr: &Expr) -> Result<(), SqlError> {
    let ExprKind::Literal(Literal::String(s)) = &expr.kind else {
        return Ok(());
    };
    match ty {
        ColumnType::TraceId => {
            if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(SqlError::new(
                    Some(expr.span),
                    format!("invalid trace_id '{s}': expected 32 hex characters"),
                ));
            }
        }
        ColumnType::SpanId if s.len() != 16 || !s.bytes().all(|b| b.is_ascii_hexdigit()) => {
            return Err(SqlError::new(
                Some(expr.span),
                format!("invalid span_id '{s}': expected 16 hex characters"),
            ));
        }
        _ => {}
    }
    Ok(())
}

fn resolve_alias_expr(expr: &Expr, aliases: &BTreeMap<String, Expr>) -> Expr {
    if let ExprKind::Column(c) = &expr.kind
        && let Some(aliased) = aliases.get(&c.to_ascii_lowercase())
    {
        return aliased.clone();
    }
    expr.clone()
}

fn extract_time_bucket_ns(expr: &Expr) -> Option<i64> {
    if let ExprKind::Function { name, args, .. } = &expr.kind
        && name.eq_ignore_ascii_case("time_bucket")
        && args.len() == 2
    {
        match &args[1].kind {
            ExprKind::Literal(Literal::String(s)) => Interval::parse(s).ok().map(|i| i.nanos),
            ExprKind::Literal(Literal::Interval(iv)) => Some(iv.nanos),
            _ => None,
        }
    } else {
        None
    }
}

fn default_col_name(expr: &Expr, idx: usize) -> String {
    match &expr.kind {
        ExprKind::Column(c) => c.clone(),
        ExprKind::MapIndex { map, key } => format!("{map}['{key}']"),
        ExprKind::Function { name, .. } => name.clone(),
        _ => format!("col_{}", idx + 1),
    }
}

fn expr_filters_kind_counter(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Binary {
            left,
            op: BinaryOp::And,
            right,
        } => expr_filters_kind_counter(left) || expr_filters_kind_counter(right),
        ExprKind::Binary {
            left,
            op: BinaryOp::Eq,
            right,
        } => {
            (matches!(&left.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("kind"))
                && matches!(&right.kind, ExprKind::Literal(Literal::String(s)) if s.eq_ignore_ascii_case("counter")))
                || (matches!(&right.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("kind"))
                    && matches!(&left.kind, ExprKind::Literal(Literal::String(s)) if s.eq_ignore_ascii_case("counter")))
        }
        _ => false,
    }
}
