//! Aggregate, scalar, and sort-key evaluation helpers for the reference interpreter.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::ast::{
    BinaryOp, Expr, ExprKind, Interval, Literal, OrderDir, OrderExpr, TableName, TypeName, UnaryOp,
};
use crate::catalog::{ColumnType, Severity, table_spec, tokenize_search};
use crate::quantile::{
    EXPLICIT_HISTOGRAM_SCALE, downscale_exp_buckets, exact_quantile_cont,
    explicit_histogram_quantile, exponential_histogram_quantile,
};

use super::{EvalError, RowRef, TimeWindow, Value, parse_rfc3339_ns};

pub(super) struct GroupCtx<'a> {
    pub(super) rows: &'a [RowRef<'a>],
    pub(super) now_ns: i64,
    pub(super) window: Option<TimeWindow>,
    pub(super) bucket_interval: Option<i64>,
    pub(super) bucket_ts: Option<i64>,
}

enum EvalScope<'a> {
    Row {
        row: RowRef<'a>,
        now_ns: i64,
        aliases: Option<&'a BTreeMap<String, Expr>>,
    },
    Group {
        group: &'a GroupCtx<'a>,
        aliases: Option<&'a BTreeMap<String, Expr>>,
    },
}

impl<'a> EvalScope<'a> {
    const fn now_ns(&self) -> i64 {
        match self {
            Self::Row { now_ns, .. } => *now_ns,
            Self::Group { group, .. } => group.now_ns,
        }
    }

    const fn first_row(&self) -> Option<RowRef<'a>> {
        match self {
            Self::Row { row, .. } => Some(*row),
            Self::Group { group, .. } => group.rows.first().copied(),
        }
    }

    const fn aliases(&self) -> Option<&'a BTreeMap<String, Expr>> {
        match self {
            Self::Row { aliases, .. } | Self::Group { aliases, .. } => *aliases,
        }
    }

    const fn without_aliases(&self) -> Self {
        match *self {
            Self::Row { row, now_ns, .. } => Self::Row {
                row,
                now_ns,
                aliases: None,
            },
            Self::Group { group, .. } => Self::Group {
                group,
                aliases: None,
            },
        }
    }
}

fn eval_expr(expr: &Expr, scope: &EvalScope<'_>) -> Result<Value, EvalError> {
    match &expr.kind {
        ExprKind::Literal(lit) => Ok(eval_literal(lit)),
        ExprKind::Column(name) => {
            if let Some(aliases) = scope.aliases()
                && let Some(aliased) = aliases.get(&name.to_ascii_lowercase())
                && !matches!(&aliased.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case(name))
            {
                return eval_expr(aliased, &scope.without_aliases());
            }
            scope
                .first_row()
                .map_or(Ok(Value::Null), |row| row.column(name))
        }
        ExprKind::MapIndex { map, key } => scope
            .first_row()
            .map_or(Ok(Value::Null), |row| row.map_index(map, key)),
        ExprKind::Unary { op, expr } => apply_unary(*op, eval_expr(expr, scope)?),
        ExprKind::Binary { left, op, right } => {
            // Short-circuit boolean AND/OR with SQL 3-valued NULL logic.
            match op {
                BinaryOp::And => {
                    let l = eval_expr(left, scope)?;
                    if matches!(l, Value::Bool(false)) {
                        return Ok(Value::Bool(false));
                    }
                    let r = eval_expr(right, scope)?;
                    return apply_binary(BinaryOp::And, l, r);
                }
                BinaryOp::Or => {
                    let l = eval_expr(left, scope)?;
                    if matches!(l, Value::Bool(true)) {
                        return Ok(Value::Bool(true));
                    }
                    let r = eval_expr(right, scope)?;
                    return apply_binary(BinaryOp::Or, l, r);
                }
                _ => {}
            }
            let l = eval_expr(left, scope)?;
            let r = eval_expr(right, scope)?;
            apply_binary(*op, l, r)
        }
        ExprKind::IsNull { expr, negated } => {
            let v = eval_expr(expr, scope)?;
            Ok(Value::Bool(v.is_null() ^ *negated))
        }
        ExprKind::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = eval_expr(expr, scope)?;
            let lo = eval_expr(low, scope)?;
            let hi = eval_expr(high, scope)?;
            apply_between(v, lo, hi, *negated)
        }
        ExprKind::InList {
            expr,
            list,
            negated,
        } => {
            let v = eval_expr(expr, scope)?;
            let mut vals = Vec::with_capacity(list.len());
            for item in list {
                vals.push(eval_expr(item, scope)?);
            }
            apply_in_list(&v, &vals, *negated)
        }
        ExprKind::Case {
            operand,
            branches,
            else_expr,
        } => eval_case(operand.as_deref(), branches, else_expr.as_deref(), scope),
        ExprKind::Cast { expr, target } => apply_cast(eval_expr(expr, scope)?, *target),
        ExprKind::Function {
            name,
            distinct,
            star,
            args,
            filter,
        } => {
            let lower = name.to_ascii_lowercase();
            if let EvalScope::Group { group, .. } = scope
                && crate::catalog::function_spec(&lower).is_some_and(|f| f.is_aggregate)
            {
                return eval_agg_func(&lower, *distinct, *star, args, filter.as_deref(), group);
            }
            let mut evaluated = Vec::with_capacity(args.len());
            for arg in args {
                evaluated.push(eval_expr(arg, scope)?);
            }
            eval_scalar_func(&lower, &evaluated, scope.now_ns())
        }
    }
}

fn eval_case(
    operand: Option<&Expr>,
    branches: &[crate::ast::CaseBranch],
    else_expr: Option<&Expr>,
    scope: &EvalScope<'_>,
) -> Result<Value, EvalError> {
    let op_val = operand.map(|op| eval_expr(op, scope)).transpose()?;
    for branch in branches {
        let cond = eval_expr(&branch.when, scope)?;
        let matched = match op_val {
            Some(ref ov) => matches!(
                apply_binary(BinaryOp::Eq, ov.clone(), cond)?,
                Value::Bool(true)
            ),
            None => matches!(cond, Value::Bool(true)),
        };
        if matched {
            return eval_expr(&branch.then, scope);
        }
    }
    else_expr.map_or(Ok(Value::Null), |e| eval_expr(e, scope))
}

pub(super) fn eval_scalar(expr: &Expr, row: RowRef<'_>, now_ns: i64) -> Result<Value, EvalError> {
    eval_expr(
        expr,
        &EvalScope::Row {
            row,
            now_ns,
            aliases: None,
        },
    )
}

pub(super) fn eval_aggregate(
    expr: &Expr,
    g: &GroupCtx<'_>,
    aliases: &BTreeMap<String, Expr>,
) -> Result<Value, EvalError> {
    eval_expr(
        expr,
        &EvalScope::Group {
            group: g,
            aliases: Some(aliases),
        },
    )
}

fn filter_group_rows<'a>(
    rows: &[RowRef<'a>],
    filter: Option<&Expr>,
    now_ns: i64,
) -> Result<Vec<RowRef<'a>>, EvalError> {
    let Some(pred) = filter else {
        return Ok(rows.to_vec());
    };
    let mut out = Vec::new();
    for &row in rows {
        if matches!(eval_scalar(pred, row, now_ns)?, Value::Bool(true)) {
            out.push(row);
        }
    }
    Ok(out)
}

fn eval_agg_func(
    name: &str,
    distinct: bool,
    star: bool,
    args: &[Expr],
    filter: Option<&Expr>,
    g: &GroupCtx<'_>,
) -> Result<Value, EvalError> {
    let rows = filter_group_rows(g.rows, filter, g.now_ns)?;
    match name {
        "count" => eval_count(&rows, distinct, star, args, g.now_ns),
        "sum" => eval_sum(&rows, &args[0], g.now_ns),
        "avg" => eval_avg(&rows, &args[0], g.now_ns),
        "min" | "max" => eval_min_max(&rows, &args[0], name == "min", g.now_ns),
        "increase" => eval_increase(&rows),
        "rate" => eval_rate(&rows, g),
        "last" => eval_last(&rows, &args[0], g.now_ns),
        "quantile" => eval_quantile(&rows, args, g.now_ns),
        _ => Err(EvalError::new(format!(
            "unknown aggregate function '{name}'"
        ))),
    }
}

fn eval_count(
    rows: &[RowRef<'_>],
    distinct: bool,
    star: bool,
    args: &[Expr],
    now_ns: i64,
) -> Result<Value, EvalError> {
    if star || args.is_empty() {
        return Ok(Value::Int(i64::try_from(rows.len()).unwrap_or(i64::MAX)));
    }
    if distinct {
        let mut seen = BTreeSet::new();
        for &row in rows {
            let v = eval_scalar(&args[0], row, now_ns)?;
            if !v.is_null() {
                seen.insert(v.canonical_key());
            }
        }
        Ok(Value::Int(i64::try_from(seen.len()).unwrap_or(i64::MAX)))
    } else {
        let mut count = 0_i64;
        for &row in rows {
            let v = eval_scalar(&args[0], row, now_ns)?;
            if !v.is_null() {
                count += 1;
            }
        }
        Ok(Value::Int(count))
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "SQL mixed int/float sum widens integer operands to f64"
)]
fn eval_sum(rows: &[RowRef<'_>], arg: &Expr, now_ns: i64) -> Result<Value, EvalError> {
    let mut any = false;
    let mut is_duration = false;
    let mut is_float = false;
    let mut int_sum = 0_i64;
    let mut float_sum = 0.0_f64;
    for &row in rows {
        let v = eval_scalar(arg, row, now_ns)?;
        match v {
            Value::Null => {}
            Value::Duration(d) => {
                any = true;
                is_duration = true;
                int_sum = int_sum.saturating_add(d);
            }
            Value::Int(n) => {
                any = true;
                int_sum = int_sum.saturating_add(n);
                float_sum += n as f64;
            }
            Value::Float(f) => {
                any = true;
                is_float = true;
                float_sum += f;
            }
            _ => return Err(EvalError::new("sum() expects numeric or duration values")),
        }
    }
    if !any {
        Ok(Value::Null)
    } else if is_duration {
        Ok(Value::Duration(int_sum))
    } else if is_float {
        Ok(Value::Float(float_sum))
    } else {
        Ok(Value::Int(int_sum))
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "SQL avg computes floating-point mean and rounds duration results back to i64"
)]
fn eval_avg(rows: &[RowRef<'_>], arg: &Expr, now_ns: i64) -> Result<Value, EvalError> {
    let mut count = 0_u64;
    let mut sum = 0.0_f64;
    let mut is_duration = false;
    for &row in rows {
        let v = eval_scalar(arg, row, now_ns)?;
        match v {
            Value::Null => {}
            Value::Duration(d) => {
                is_duration = true;
                sum += d as f64;
                count += 1;
            }
            Value::Int(n) => {
                sum += n as f64;
                count += 1;
            }
            Value::Float(f) => {
                sum += f;
                count += 1;
            }
            _ => return Err(EvalError::new("avg() expects numeric or duration values")),
        }
    }
    if count == 0 {
        Ok(Value::Null)
    } else if is_duration {
        Ok(Value::Duration((sum / count as f64).round() as i64))
    } else {
        Ok(Value::Float(sum / count as f64))
    }
}

fn eval_min_max(
    rows: &[RowRef<'_>],
    arg: &Expr,
    is_min: bool,
    now_ns: i64,
) -> Result<Value, EvalError> {
    let mut best: Option<Value> = None;
    for &row in rows {
        let v = eval_scalar(arg, row, now_ns)?;
        if v.is_null() {
            continue;
        }
        let replace = best.as_ref().is_none_or(|cur| {
            let cmp = v.canonical_key().cmp(&cur.canonical_key());
            if is_min {
                cmp == Ordering::Less
            } else {
                cmp == Ordering::Greater
            }
        });
        if replace {
            best = Some(v);
        }
    }
    Ok(best.unwrap_or(Value::Null))
}

fn eval_increase(rows: &[RowRef<'_>]) -> Result<Value, EvalError> {
    if rows.is_empty() {
        return Ok(Value::Null);
    }
    let mut total = 0.0_f64;
    for &row in rows {
        match row {
            RowRef::Metric(m) => total += m.increase,
            _ => return Err(EvalError::new("increase() is only supported on metrics")),
        }
    }
    Ok(Value::Float(total))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "nanosecond denominator converted to floating-point seconds for rate()"
)]
fn eval_rate(rows: &[RowRef<'_>], g: &GroupCtx<'_>) -> Result<Value, EvalError> {
    if rows.is_empty() {
        return Ok(Value::Null);
    }
    let mut total = 0.0_f64;
    for &row in rows {
        match row {
            RowRef::Metric(m) => total += m.increase,
            _ => return Err(EvalError::new("rate() is only supported on metrics")),
        }
    }
    let denom_ns = rate_denom_ns(g);
    if denom_ns <= 0 {
        return Ok(Value::Null);
    }
    Ok(Value::Float(total / (denom_ns as f64 / 1e9)))
}

fn eval_last(rows: &[RowRef<'_>], arg: &Expr, now_ns: i64) -> Result<Value, EvalError> {
    let mut latest: Option<(i64, Value)> = None;
    for &row in rows {
        let ts = row
            .ts_ns()
            .ok_or_else(|| EvalError::new("last() requires a timestamped table"))?;
        let v = eval_scalar(arg, row, now_ns)?;
        if v.is_null() {
            continue;
        }
        if latest.as_ref().is_none_or(|(prev_ts, _)| ts >= *prev_ts) {
            latest = Some((ts, v));
        }
    }
    Ok(latest.map_or(Value::Null, |(_, v)| v))
}

fn rate_denom_ns(g: &GroupCtx<'_>) -> i64 {
    let Some(w) = g.window else {
        return g.bucket_interval.unwrap_or(Interval::HOUR);
    };
    if let (Some(bucket_start), Some(bucket_len)) = (g.bucket_ts, g.bucket_interval) {
        let bucket_end = bucket_start.saturating_add(bucket_len);
        let eff_start = bucket_start.max(w.from_ns);
        let eff_end = bucket_end.min(w.to_ns);
        eff_end.saturating_sub(eff_start).max(0)
    } else {
        w.to_ns.saturating_sub(w.from_ns).max(0)
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "quantile interpolation operates in f64 and rounds duration results back to i64"
)]
fn eval_quantile(rows: &[RowRef<'_>], args: &[Expr], now_ns: i64) -> Result<Value, EvalError> {
    if args.len() != 2 {
        return Err(EvalError::new("quantile(q, expr) expects 2 arguments"));
    }
    let q = match &args[0].kind {
        ExprKind::Literal(Literal::Float(f)) => *f,
        ExprKind::Literal(Literal::Int(i)) => *i as f64,
        _ => {
            return Err(EvalError::new(
                "quantile q must be a numeric literal in (0, 1)",
            ));
        }
    };
    if !(0.0 < q && q < 1.0) {
        return Err(EvalError::new(
            "quantile q must be strictly between 0 and 1",
        ));
    }

    if rows.is_empty() {
        return Ok(Value::Null);
    }

    // Histogram distribution quantile: quantile(q, value) on `histograms`.
    if let RowRef::Histogram(_) = rows[0]
        && matches!(&args[1].kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("value"))
    {
        return eval_histogram_quantile(rows, q);
    }

    let mut is_duration = false;
    let mut vals = Vec::with_capacity(rows.len());
    for &row in rows {
        let v = eval_scalar(&args[1], row, now_ns)?;
        match v {
            Value::Null => {}
            Value::Duration(d) => {
                is_duration = true;
                vals.push(d as f64);
            }
            Value::Int(i) => vals.push(i as f64),
            Value::Float(f) => vals.push(f),
            _ => {
                return Err(EvalError::new(
                    "quantile() expects numeric, duration, or histogram value",
                ));
            }
        }
    }
    match exact_quantile_cont(&mut vals, q) {
        None => Ok(Value::Null),
        Some(v) if is_duration => Ok(Value::Duration(v.round() as i64)),
        Some(v) => Ok(Value::Float(v)),
    }
}

fn eval_histogram_quantile(rows: &[RowRef<'_>], q: f64) -> Result<Value, EvalError> {
    let mut hist_rows = Vec::with_capacity(rows.len());
    for &row in rows {
        if let RowRef::Histogram(h) = row {
            hist_rows.push(h);
        }
    }
    if hist_rows.is_empty() {
        return Ok(Value::Null);
    }
    let all_explicit = hist_rows
        .iter()
        .all(|h| h.scale == EXPLICIT_HISTOGRAM_SCALE);
    if all_explicit {
        let bounds = &hist_rows[0].bounds;
        let mut counts = vec![0_u64; bounds.len() + 1];
        for h in &hist_rows {
            if h.bounds != *bounds {
                return Err(EvalError::new(
                    "cannot merge explicit histograms with different bucket bounds",
                ));
            }
            for (dst, &src) in counts.iter_mut().zip(&h.counts_increase) {
                *dst = dst.saturating_add(src);
            }
        }
        return Ok(
            explicit_histogram_quantile(bounds, &counts, q).map_or(Value::Null, Value::Float)
        );
    }

    // Exponential histograms: rescale all rows to min(scale).
    let target_scale = hist_rows
        .iter()
        .filter(|h| h.scale != EXPLICIT_HISTOGRAM_SCALE)
        .map(|h| h.scale)
        .min()
        .ok_or_else(|| EvalError::new("mixed explicit and exponential histograms"))?;

    let mut zero_count = 0_u64;
    let mut pos_merged: BTreeMap<i32, u64> = BTreeMap::new();
    let mut neg_merged: BTreeMap<i32, u64> = BTreeMap::new();

    for h in &hist_rows {
        if h.scale == EXPLICIT_HISTOGRAM_SCALE {
            return Err(EvalError::new(
                "cannot merge explicit and exponential histograms in one group",
            ));
        }
        zero_count = zero_count.saturating_add(h.zero_count_increase);
        merge_exp_side(
            &h.counts_increase,
            h.positive_offset,
            h.scale,
            target_scale,
            &mut pos_merged,
        );
        merge_exp_side(
            &h.negative_counts_increase,
            h.negative_offset,
            h.scale,
            target_scale,
            &mut neg_merged,
        );
    }

    Ok(
        exponential_histogram_quantile(target_scale, zero_count, &pos_merged, &neg_merged, q)
            .map_or(Value::Null, Value::Float),
    )
}

fn merge_exp_side(
    counts: &[u64],
    offset: i32,
    scale: i8,
    target_scale: i8,
    merged: &mut BTreeMap<i32, u64>,
) {
    let mut local = BTreeMap::new();
    for (i, &c) in counts.iter().enumerate() {
        if c > 0 {
            let idx = offset.saturating_add(i32::try_from(i).unwrap_or(0));
            *local.entry(idx).or_insert(0) += c;
        }
    }
    for (idx, c) in downscale_exp_buckets(&local, scale, target_scale) {
        *merged.entry(idx).or_insert(0) += c;
    }
}

fn eval_literal(lit: &Literal) -> Value {
    match lit {
        Literal::Null => Value::Null,
        Literal::Bool(b) => Value::Bool(*b),
        Literal::Int(i) => Value::Int(*i),
        Literal::Float(f) => Value::Float(*f),
        Literal::String(s) => Value::String(s.clone()),
        Literal::Interval(iv) => Value::Duration(iv.nanos),
    }
}

fn apply_unary(op: UnaryOp, v: Value) -> Result<Value, EvalError> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    match (op, v) {
        (UnaryOp::Not, Value::Bool(b)) => Ok(Value::Bool(!b)),
        (UnaryOp::Neg, Value::Int(i)) => Ok(Value::Int(i.wrapping_neg())),
        (UnaryOp::Neg, Value::Float(f)) => Ok(Value::Float(-f)),
        (UnaryOp::Neg, Value::Duration(d)) => Ok(Value::Duration(d.wrapping_neg())),
        _ => Err(EvalError::new("invalid unary operand type")),
    }
}

fn apply_binary(op: BinaryOp, left: Value, right: Value) -> Result<Value, EvalError> {
    match op {
        BinaryOp::And => {
            return Ok(match (left, right) {
                (Value::Bool(false), _) | (_, Value::Bool(false)) => Value::Bool(false),
                (Value::Bool(true), Value::Bool(true)) => Value::Bool(true),
                _ => Value::Null,
            });
        }
        BinaryOp::Or => {
            return Ok(match (left, right) {
                (Value::Bool(true), _) | (_, Value::Bool(true)) => Value::Bool(true),
                (Value::Bool(false), Value::Bool(false)) => Value::Bool(false),
                _ => Value::Null,
            });
        }
        _ => {}
    }

    if left.is_null() || right.is_null() {
        return Ok(Value::Null);
    }

    // Special ordered severity comparison rules against string level literals.
    if let (Value::Severity(num), Value::String(level)) = (&left, &right) {
        return compare_severity(*num, level, op);
    }
    if let (Value::String(level), Value::Severity(num)) = (&left, &right) {
        return compare_severity(*num, level, flip_cmp(op));
    }

    // Timestamp +/- Duration or Timestamp comparison against RFC 3339 string.
    if let (Value::Timestamp(ts), Value::String(s)) = (&left, &right)
        && let Some(other) = parse_rfc3339_ns(s)
    {
        return apply_binary(op, Value::Timestamp(*ts), Value::Timestamp(other));
    }
    if let (Value::String(s), Value::Timestamp(ts)) = (&left, &right)
        && let Some(other) = parse_rfc3339_ns(s)
    {
        return apply_binary(op, Value::Timestamp(other), Value::Timestamp(*ts));
    }

    match op {
        BinaryOp::Eq
        | BinaryOp::Neq
        | BinaryOp::Lt
        | BinaryOp::Lte
        | BinaryOp::Gt
        | BinaryOp::Gte => {
            let ord = compare_values(&left, &right)?;
            let res = match op {
                BinaryOp::Eq => ord == Ordering::Equal,
                BinaryOp::Neq => ord != Ordering::Equal,
                BinaryOp::Lt => ord == Ordering::Less,
                BinaryOp::Lte => ord != Ordering::Greater,
                BinaryOp::Gt => ord == Ordering::Greater,
                BinaryOp::Gte => ord != Ordering::Less,
                _ => false,
            };
            Ok(Value::Bool(res))
        }
        BinaryOp::Like => match (left.as_str(), right.as_str()) {
            (Some(s), Some(pat)) => Ok(Value::Bool(sql_like(s, pat, false))),
            _ => Err(EvalError::new("LIKE expects string operands")),
        },
        BinaryOp::ILike => match (left.as_str(), right.as_str()) {
            (Some(s), Some(pat)) => Ok(Value::Bool(sql_like(s, pat, true))),
            _ => Err(EvalError::new("ILIKE expects string operands")),
        },
        BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div => {
            apply_arithmetic(op, left, right)
        }
        BinaryOp::And | BinaryOp::Or => Ok(Value::Null),
    }
}

fn apply_arithmetic(op: BinaryOp, left: Value, right: Value) -> Result<Value, EvalError> {
    match op {
        BinaryOp::Add => match (left, right) {
            (Value::Timestamp(t), Value::Duration(d))
            | (Value::Duration(d), Value::Timestamp(t)) => {
                Ok(Value::Timestamp(t.saturating_add(d)))
            }
            (Value::Duration(a), Value::Duration(b)) => Ok(Value::Duration(a.saturating_add(b))),
            (Value::Int(a), Value::Int(b)) => Ok(Value::Int(a.saturating_add(b))),
            (a, b) => match (a.as_f64(), b.as_f64()) {
                (Some(x), Some(y)) => Ok(Value::Float(x + y)),
                _ => Err(EvalError::new("invalid operands for '+'")),
            },
        },
        BinaryOp::Sub => match (left, right) {
            (Value::Timestamp(t), Value::Duration(d)) => Ok(Value::Timestamp(t.saturating_sub(d))),
            (Value::Timestamp(a), Value::Timestamp(b))
            | (Value::Duration(a), Value::Duration(b)) => Ok(Value::Duration(a.saturating_sub(b))),
            (Value::Int(a), Value::Int(b)) => Ok(Value::Int(a.saturating_sub(b))),
            (a, b) => match (a.as_f64(), b.as_f64()) {
                (Some(x), Some(y)) => Ok(Value::Float(x - y)),
                _ => Err(EvalError::new("invalid operands for '-'")),
            },
        },
        BinaryOp::Mul => match (left, right) {
            (Value::Int(a), Value::Int(b)) => Ok(Value::Int(a.saturating_mul(b))),
            (a, b) => match (a.as_f64(), b.as_f64()) {
                (Some(x), Some(y)) => Ok(Value::Float(x * y)),
                _ => Err(EvalError::new("invalid operands for '*'")),
            },
        },
        BinaryOp::Div => {
            // Division is always Float64; division by zero yields NULL.
            match (left.as_f64(), right.as_f64()) {
                (Some(x), Some(y)) => {
                    if y == 0.0 {
                        Ok(Value::Null)
                    } else {
                        Ok(Value::Float(x / y))
                    }
                }
                _ => Err(EvalError::new("invalid operands for '/'")),
            }
        }
        _ => Err(EvalError::new("unsupported arithmetic operator")),
    }
}

const fn flip_cmp(op: BinaryOp) -> BinaryOp {
    match op {
        BinaryOp::Lt => BinaryOp::Gt,
        BinaryOp::Lte => BinaryOp::Gte,
        BinaryOp::Gt => BinaryOp::Lt,
        BinaryOp::Gte => BinaryOp::Lte,
        other => other,
    }
}

fn compare_severity(num: u8, level: &str, op: BinaryOp) -> Result<Value, EvalError> {
    let sev = Severity::parse(level).ok_or_else(|| {
        EvalError::new(format!(
            "unknown severity '{level}' (expected one of: {})",
            Severity::NAMES.join(", ")
        ))
    })?;
    let (lo, hi) = sev.range();
    let matched = match op {
        BinaryOp::Eq => num >= lo && num <= hi,
        BinaryOp::Neq => !(num >= lo && num <= hi),
        BinaryOp::Gte => num >= lo,
        BinaryOp::Gt => num > hi,
        BinaryOp::Lte => num <= hi,
        BinaryOp::Lt => num < lo,
        _ => return Err(EvalError::new("unsupported operator on severity")),
    };
    Ok(Value::Bool(matched))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "SQL cross-type int/float comparison promotes integer operand to f64"
)]
fn compare_values(a: &Value, b: &Value) -> Result<Ordering, EvalError> {
    match (a, b) {
        (Value::Bool(x), Value::Bool(y)) => Ok(x.cmp(y)),
        (Value::Int(x), Value::Int(y))
        | (Value::Timestamp(x), Value::Timestamp(y))
        | (Value::Duration(x), Value::Duration(y)) => Ok(x.cmp(y)),
        (Value::Float(x), Value::Float(y)) => Ok(x.total_cmp(y)),
        (Value::Int(x), Value::Float(y)) => Ok((*x as f64).total_cmp(y)),
        (Value::Float(x), Value::Int(y)) => Ok(x.total_cmp(&(*y as f64))),
        (Value::Severity(x), Value::Severity(y)) => Ok(x.cmp(y)),
        (Value::String(x), Value::String(y)) => Ok(x.cmp(y)),
        _ => Err(EvalError::new(format!(
            "cannot compare incompatible values {a:?} and {b:?}"
        ))),
    }
}

fn apply_between(v: Value, lo: Value, hi: Value, negated: bool) -> Result<Value, EvalError> {
    let gte = apply_binary(BinaryOp::Gte, v.clone(), lo)?;
    let lte = apply_binary(BinaryOp::Lte, v, hi)?;
    let inside = apply_binary(BinaryOp::And, gte, lte)?;
    if negated {
        apply_unary(UnaryOp::Not, inside)
    } else {
        Ok(inside)
    }
}

fn apply_in_list(v: &Value, list: &[Value], negated: bool) -> Result<Value, EvalError> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    let mut saw_null = false;
    for item in list {
        if item.is_null() {
            saw_null = true;
            continue;
        }
        if matches!(
            apply_binary(BinaryOp::Eq, v.clone(), item.clone())?,
            Value::Bool(true)
        ) {
            return Ok(Value::Bool(!negated));
        }
    }
    if saw_null {
        Ok(Value::Null)
    } else {
        Ok(Value::Bool(negated))
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "explicit SQL CAST converts between i64 and f64 with standard truncation/precision rules"
)]
fn apply_cast(v: Value, target: TypeName) -> Result<Value, EvalError> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    match target {
        TypeName::Int => match v {
            Value::Int(i) | Value::Duration(i) | Value::Timestamp(i) => Ok(Value::Int(i)),
            Value::Float(f) if f.is_finite() => Ok(Value::Int(f.trunc() as i64)),
            Value::Bool(b) => Ok(Value::Int(i64::from(b))),
            Value::String(s) => s
                .trim()
                .parse::<i64>()
                .map(Value::Int)
                .map_err(|_| EvalError::new(format!("cannot cast '{s}' to INT"))),
            _ => Err(EvalError::new("cannot cast value to INT")),
        },
        TypeName::Float => match v {
            Value::Float(f) => Ok(Value::Float(f)),
            Value::Int(i) | Value::Duration(i) | Value::Timestamp(i) => Ok(Value::Float(i as f64)),
            Value::Bool(b) => Ok(Value::Float(if b { 1.0 } else { 0.0 })),
            Value::String(s) => s
                .trim()
                .parse::<f64>()
                .map(Value::Float)
                .map_err(|_| EvalError::new(format!("cannot cast '{s}' to FLOAT"))),
            _ => Err(EvalError::new("cannot cast value to FLOAT")),
        },
        TypeName::String => Ok(Value::String(match v {
            Value::String(s) => s,
            Value::Int(i) => i.to_string(),
            Value::Float(f) => f.to_string(),
            Value::Bool(b) => b.to_string(),
            Value::Timestamp(t) => t.to_string(),
            Value::Duration(d) => Interval::format_human(d),
            Value::Severity(n) => Severity::from_number(n).as_str().to_owned(),
            Value::StringList(list) => list.join(","),
            Value::Map(_) | Value::Events(_) => {
                return Err(EvalError::new("cannot cast value to STRING"));
            }
            Value::Null => String::new(),
        })),
        TypeName::Bool => match v {
            Value::Bool(b) => Ok(Value::Bool(b)),
            Value::Int(i) => Ok(Value::Bool(i != 0)),
            Value::String(s) => match s.to_ascii_lowercase().as_str() {
                "true" | "1" => Ok(Value::Bool(true)),
                "false" | "0" => Ok(Value::Bool(false)),
                _ => Err(EvalError::new(format!("cannot cast '{s}' to BOOL"))),
            },
            _ => Err(EvalError::new("cannot cast value to BOOL")),
        },
        TypeName::Timestamp => match v {
            Value::Timestamp(t) | Value::Int(t) => Ok(Value::Timestamp(t)),
            Value::String(s) => parse_rfc3339_ns(&s)
                .map(Value::Timestamp)
                .ok_or_else(|| EvalError::new(format!("cannot cast '{s}' to TIMESTAMP"))),
            _ => Err(EvalError::new("cannot cast value to TIMESTAMP")),
        },
        TypeName::Duration => match v {
            Value::Duration(d) | Value::Int(d) => Ok(Value::Duration(d)),
            Value::String(s) => Interval::parse(&s)
                .map(|iv| Value::Duration(iv.nanos))
                .map_err(EvalError::new),
            _ => Err(EvalError::new("cannot cast value to DURATION")),
        },
    }
}

fn eval_scalar_func(name: &str, args: &[Value], now_ns: i64) -> Result<Value, EvalError> {
    match name {
        "now" => Ok(Value::Timestamp(now_ns)),
        "time_bucket" => eval_time_bucket(args),
        "search" => eval_search(args),
        "lower" => Ok(match args.first() {
            Some(Value::Null) | None => Value::Null,
            Some(v) => Value::String(
                v.as_str()
                    .ok_or_else(|| EvalError::new("lower() expects string"))?
                    .to_lowercase(),
            ),
        }),
        "upper" => Ok(match args.first() {
            Some(Value::Null) | None => Value::Null,
            Some(v) => Value::String(
                v.as_str()
                    .ok_or_else(|| EvalError::new("upper() expects string"))?
                    .to_uppercase(),
            ),
        }),
        "length" => Ok(match args.first() {
            Some(Value::Null) | None => Value::Null,
            Some(v) => {
                let s = v
                    .as_str()
                    .ok_or_else(|| EvalError::new("length() expects string"))?;
                Value::Int(i64::try_from(s.chars().count()).unwrap_or(i64::MAX))
            }
        }),
        "substr" => eval_substr(args),
        "split_part" => eval_split_part(args),
        "abs" => match args.first() {
            Some(Value::Null) | None => Ok(Value::Null),
            Some(Value::Int(i)) => Ok(Value::Int(i.saturating_abs())),
            Some(Value::Float(f)) => Ok(Value::Float(f.abs())),
            Some(Value::Duration(d)) => Ok(Value::Duration(d.saturating_abs())),
            _ => Err(EvalError::new("abs() expects numeric argument")),
        },
        "round" => eval_round(args),
        "floor" => match args.first() {
            Some(Value::Null) | None => Ok(Value::Null),
            Some(v) => Ok(Value::Float(
                v.as_f64()
                    .ok_or_else(|| EvalError::new("floor() expects numeric argument"))?
                    .floor(),
            )),
        },
        "ceil" => match args.first() {
            Some(Value::Null) | None => Ok(Value::Null),
            Some(v) => Ok(Value::Float(
                v.as_f64()
                    .ok_or_else(|| EvalError::new("ceil() expects numeric argument"))?
                    .ceil(),
            )),
        },
        "coalesce" => {
            for arg in args {
                if !arg.is_null() {
                    return Ok(arg.clone());
                }
            }
            Ok(Value::Null)
        }
        "nullif" => {
            if args.len() != 2 {
                return Err(EvalError::new("nullif() expects 2 arguments"));
            }
            if args[0].is_null() {
                return Ok(Value::Null);
            }
            if !args[1].is_null()
                && matches!(
                    apply_binary(BinaryOp::Eq, args[0].clone(), args[1].clone())?,
                    Value::Bool(true)
                )
            {
                Ok(Value::Null)
            } else {
                Ok(args[0].clone())
            }
        }
        _ => Err(EvalError::new(format!("unknown function '{name}'"))),
    }
}

fn eval_time_bucket(args: &[Value]) -> Result<Value, EvalError> {
    if args.len() != 2 {
        return Err(EvalError::new("time_bucket(ts, 'interval') expects 2 args"));
    }
    if args[0].is_null() || args[1].is_null() {
        return Ok(Value::Null);
    }
    let Value::Timestamp(ts) = args[0] else {
        return Err(EvalError::new(
            "time_bucket first argument must be timestamp",
        ));
    };
    let iv = match &args[1] {
        Value::String(s) => Interval::parse(s).map_err(EvalError::new)?.nanos,
        Value::Duration(d) => *d,
        _ => {
            return Err(EvalError::new(
                "time_bucket second argument must be interval string",
            ));
        }
    };
    if iv <= 0 {
        return Err(EvalError::new("time_bucket interval must be positive"));
    }
    let aligned = ts - ts.rem_euclid(iv);
    Ok(Value::Timestamp(aligned))
}

fn eval_search(args: &[Value]) -> Result<Value, EvalError> {
    if args.len() != 2 {
        return Err(EvalError::new("search(body, 'words') expects 2 args"));
    }
    if args[0].is_null() || args[1].is_null() {
        return Ok(Value::Bool(false));
    }
    let (Some(body), Some(query)) = (args[0].as_str(), args[1].as_str()) else {
        return Err(EvalError::new("search() expects string arguments"));
    };
    let needles = tokenize_search(query);
    if needles.is_empty() {
        return Ok(Value::Bool(true));
    }
    let hay: BTreeSet<String> = tokenize_search(body).into_iter().collect();
    Ok(Value::Bool(needles.iter().all(|n| hay.contains(n))))
}

fn eval_substr(args: &[Value]) -> Result<Value, EvalError> {
    if args.len() < 2 || args.len() > 3 {
        return Err(EvalError::new("substr() expects 2 or 3 arguments"));
    }
    if args.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let s = args[0]
        .as_str()
        .ok_or_else(|| EvalError::new("substr() first arg must be string"))?;
    let start_1 = args[1]
        .as_i64()
        .ok_or_else(|| EvalError::new("substr() start must be int"))?;
    let start_0 = usize::try_from((start_1 - 1).max(0)).unwrap_or(0);
    let chars: Vec<char> = s.chars().collect();
    if start_0 >= chars.len() {
        return Ok(Value::String(String::new()));
    }
    let slice = if args.len() == 3 {
        let len = args[2]
            .as_i64()
            .ok_or_else(|| EvalError::new("substr() length must be int"))?;
        let len = usize::try_from(len.max(0)).unwrap_or(0);
        &chars[start_0..(start_0.saturating_add(len)).min(chars.len())]
    } else {
        &chars[start_0..]
    };
    Ok(Value::String(slice.iter().collect()))
}

fn eval_split_part(args: &[Value]) -> Result<Value, EvalError> {
    if args.len() != 3 {
        return Err(EvalError::new("split_part() expects 3 arguments"));
    }
    if args.iter().any(Value::is_null) {
        return Ok(Value::Null);
    }
    let s = args[0]
        .as_str()
        .ok_or_else(|| EvalError::new("split_part() arg 1 must be string"))?;
    let delim = args[1]
        .as_str()
        .ok_or_else(|| EvalError::new("split_part() arg 2 must be string"))?;
    let idx = args[2]
        .as_i64()
        .ok_or_else(|| EvalError::new("split_part() arg 3 must be int"))?;
    if idx <= 0 {
        return Ok(Value::String(String::new()));
    }
    let part = usize::try_from(idx - 1)
        .ok()
        .and_then(|i| s.split(delim).nth(i))
        .unwrap_or("");
    Ok(Value::String(part.to_owned()))
}

fn eval_round(args: &[Value]) -> Result<Value, EvalError> {
    if args.is_empty() || args.len() > 2 {
        return Err(EvalError::new("round() expects 1 or 2 arguments"));
    }
    if args[0].is_null() {
        return Ok(Value::Null);
    }
    let x = args[0]
        .as_f64()
        .ok_or_else(|| EvalError::new("round() expects numeric argument"))?;
    let digits = if args.len() == 2 {
        if args[1].is_null() {
            return Ok(Value::Null);
        }
        i32::try_from(
            args[1]
                .as_i64()
                .ok_or_else(|| EvalError::new("round() digits must be int"))?,
        )
        .unwrap_or(0)
    } else {
        0
    };
    let factor = 10.0_f64.powi(digits);
    Ok(Value::Float((x * factor).round() / factor))
}

/// Standard SQL LIKE / ILIKE matcher (`%` = any sequence, `_` = any single char, `\` = escape).
#[must_use]
pub fn sql_like(text: &str, pattern: &str, case_insensitive: bool) -> bool {
    let t: Vec<char> = if case_insensitive {
        text.to_lowercase().chars().collect()
    } else {
        text.chars().collect()
    };
    let p: Vec<char> = if case_insensitive {
        pattern.to_lowercase().chars().collect()
    } else {
        pattern.chars().collect()
    };

    let (mut text_idx, mut pat_idx) = (0_usize, 0_usize);
    let mut wildcard_pat: Option<usize> = None;
    let mut wildcard_text: usize = 0;

    while text_idx < t.len() {
        if pat_idx < p.len() && p[pat_idx] == '\\' && pat_idx + 1 < p.len() {
            if t[text_idx] == p[pat_idx + 1] {
                text_idx += 1;
                pat_idx += 2;
                continue;
            }
        } else if pat_idx < p.len() && p[pat_idx] == '%' {
            wildcard_pat = Some(pat_idx);
            wildcard_text = text_idx;
            pat_idx += 1;
            continue;
        } else if pat_idx < p.len() && (p[pat_idx] == '_' || p[pat_idx] == t[text_idx]) {
            text_idx += 1;
            pat_idx += 1;
            continue;
        }

        if let Some(wp) = wildcard_pat {
            wildcard_text += 1;
            text_idx = wildcard_text;
            pat_idx = wp + 1;
        } else {
            return false;
        }
    }

    while pat_idx < p.len() && p[pat_idx] == '%' {
        pat_idx += 1;
    }
    pat_idx == p.len()
}

fn eval_order_values(
    order_by: &[crate::ast::OrderItem],
    projected: &[Value],
    scope: &EvalScope<'_>,
) -> Result<Vec<Value>, EvalError> {
    let mut out = Vec::with_capacity(order_by.len());
    for item in order_by {
        let v = match &item.expr {
            OrderExpr::Ordinal(ord) => {
                let idx = usize::try_from(*ord)
                    .ok()
                    .and_then(|v| v.checked_sub(1))
                    .ok_or_else(|| EvalError::new(format!("invalid ORDER BY ordinal {ord}")))?;
                projected
                    .get(idx)
                    .cloned()
                    .ok_or_else(|| EvalError::new(format!("ORDER BY ordinal {ord} out of range")))?
            }
            OrderExpr::Expr(expr) => eval_expr(expr, scope)?,
        };
        out.push(v);
    }
    Ok(out)
}

pub(super) fn eval_order_values_scalar(
    order_by: &[crate::ast::OrderItem],
    projected: &[Value],
    row: RowRef<'_>,
    now_ns: i64,
    aliases: &BTreeMap<String, Expr>,
) -> Result<Vec<Value>, EvalError> {
    eval_order_values(
        order_by,
        projected,
        &EvalScope::Row {
            row,
            now_ns,
            aliases: Some(aliases),
        },
    )
}

pub(super) fn eval_order_values_agg(
    order_by: &[crate::ast::OrderItem],
    projected: &[Value],
    g: &GroupCtx<'_>,
    aliases: &BTreeMap<String, Expr>,
) -> Result<Vec<Value>, EvalError> {
    eval_order_values(
        order_by,
        projected,
        &EvalScope::Group {
            group: g,
            aliases: Some(aliases),
        },
    )
}

pub(super) fn compare_sort_keys(
    a: &[Value],
    b: &[Value],
    order_by: &[crate::ast::OrderItem],
) -> Ordering {
    for ((av, bv), item) in a.iter().zip(b.iter()).zip(order_by.iter()) {
        // NULLS LAST in both ASC and DESC for deterministic parity.
        let ord = match (av.is_null(), bv.is_null()) {
            (true, true) => Ordering::Equal,
            (true, false) => Ordering::Greater,
            (false, true) => Ordering::Less,
            (false, false) => {
                let base = av.canonical_key().cmp(&bv.canonical_key());
                match item.dir {
                    OrderDir::Asc => base,
                    OrderDir::Desc => base.reverse(),
                }
            }
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

pub(super) fn default_column_name(expr: &Expr, idx: usize) -> String {
    match &expr.kind {
        ExprKind::Column(c) => c.clone(),
        ExprKind::MapIndex { map, key } => format!("{map}['{key}']"),
        ExprKind::Function { name, .. } => name.clone(),
        _ => format!("col_{}", idx + 1),
    }
}

pub(super) fn infer_output_type(expr: &Expr, table: TableName) -> ColumnType {
    match &expr.kind {
        ExprKind::Column(c) => table_spec(table)
            .column(c)
            .map_or(ColumnType::String, |col| col.ty),
        ExprKind::MapIndex { .. } | ExprKind::Literal(Literal::String(_) | Literal::Null) => {
            ColumnType::String
        }
        ExprKind::Literal(Literal::Bool(_))
        | ExprKind::Unary {
            op: UnaryOp::Not, ..
        }
        | ExprKind::IsNull { .. }
        | ExprKind::Between { .. }
        | ExprKind::InList { .. } => ColumnType::Bool,
        ExprKind::Literal(Literal::Int(_)) => ColumnType::Int,
        ExprKind::Literal(Literal::Float(_)) => ColumnType::Float,
        ExprKind::Literal(Literal::Interval(_)) => ColumnType::Duration,
        ExprKind::Cast { target, .. } => match target {
            TypeName::Int => ColumnType::Int,
            TypeName::Float => ColumnType::Float,
            TypeName::String => ColumnType::String,
            TypeName::Bool => ColumnType::Bool,
            TypeName::Timestamp => ColumnType::Timestamp,
            TypeName::Duration => ColumnType::Duration,
        },
        ExprKind::Binary { op, left, .. } => match op {
            BinaryOp::Div => ColumnType::Float,
            BinaryOp::And
            | BinaryOp::Or
            | BinaryOp::Eq
            | BinaryOp::Neq
            | BinaryOp::Lt
            | BinaryOp::Lte
            | BinaryOp::Gt
            | BinaryOp::Gte
            | BinaryOp::Like
            | BinaryOp::ILike => ColumnType::Bool,
            _ => infer_output_type(left, table),
        },
        ExprKind::Function { name, args, .. } => match name.to_ascii_lowercase().as_str() {
            "count" | "length" => ColumnType::Int,
            "rate" | "increase" | "round" | "floor" | "ceil" => ColumnType::Float,
            "now" | "time_bucket" => ColumnType::Timestamp,
            "search" => ColumnType::Bool,
            "quantile" => {
                if let Some(arg) = args.get(1)
                    && matches!(infer_output_type(arg, table), ColumnType::Duration)
                {
                    ColumnType::Duration
                } else {
                    ColumnType::Float
                }
            }
            "avg" | "sum" | "min" | "max" | "last" | "abs" | "coalesce" | "nullif" => args
                .first()
                .map_or(ColumnType::Float, |a| infer_output_type(a, table)),
            _ => ColumnType::String,
        },
        ExprKind::Unary { expr, .. } => infer_output_type(expr, table),
        ExprKind::Case { branches, .. } => branches
            .first()
            .map_or(ColumnType::String, |b| infer_output_type(&b.then, table)),
    }
}
