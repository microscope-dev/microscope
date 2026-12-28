//! Logical planner: window resolution, retention validation, and physical table routing.

use crate::ast::{Expr, ExprKind, Interval, TableName};
use crate::catalog::table_spec;
use crate::check::CheckedQuery;
use crate::error::SqlError;
use crate::interp::{EvalContext, TimeWindow, resolve_window};

/// Physical table choice used by `ClickHouse` (and surfaced in `--explain`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PhysicalTable {
    Logs,
    LogStats1m,
    Spans,
    SpanStats1m,
    SpanStats1h,
    MetricPoints,
    Metric1h,
    MetricHistograms,
    MetricHistograms1h,
    MetricSeries,
    AttributeKeys1h,
}

impl PhysicalTable {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Logs => "ms.logs",
            Self::LogStats1m => "ms.log_stats_1m",
            Self::Spans => "ms.spans",
            Self::SpanStats1m => "ms.span_stats_1m",
            Self::SpanStats1h => "ms.span_stats_1h",
            Self::MetricPoints => "ms.metric_points",
            Self::Metric1h => "ms.metric_1h",
            Self::MetricHistograms => "ms.metric_histograms",
            Self::MetricHistograms1h => "ms.metric_histograms_1h",
            Self::MetricSeries => "ms.metric_series",
            Self::AttributeKeys1h => "ms.attribute_keys_1h",
        }
    }

    #[must_use]
    pub const fn is_summary(self) -> bool {
        matches!(
            self,
            Self::LogStats1m
                | Self::SpanStats1m
                | Self::SpanStats1h
                | Self::Metric1h
                | Self::MetricHistograms1h
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PlanOptions {
    pub now_ns: i64,
    pub window: Option<TimeWindow>,
    pub enforce_raw_retention: bool,
}

#[derive(Clone, Debug)]
pub struct Plan {
    pub checked: CheckedQuery,
    pub now_ns: i64,
    pub window: Option<TimeWindow>,
    pub default_window_applied: bool,
    pub physical: PhysicalTable,
}

/// Plans a checked query, resolving the effective time window and target physical table.
pub fn plan(checked: CheckedQuery, opts: PlanOptions) -> Result<Plan, SqlError> {
    let spec = table_spec(checked.query.from);
    let default_window_applied = spec.has_ts && opts.window.is_none() && !checked.has_explicit_ts;

    let window = if spec.has_ts {
        Some(resolve_window(
            &checked.query,
            EvalContext {
                now_ns: opts.now_ns,
                window: opts.window,
            },
        ))
    } else {
        None
    };

    if let Some(w) = window
        && w.from_ns > w.to_ns
    {
        return Err(SqlError::new(
            None,
            "query time window start is after window end",
        ));
    }

    let physical = choose_physical_table(&checked, window, opts.now_ns);

    if opts.enforce_raw_retention
        && !physical.is_summary()
        && let (Some(w), Some(ret_days)) = (window, spec.raw_retention_days)
    {
        let cutoff = opts
            .now_ns
            .saturating_sub(i64::from(ret_days).saturating_mul(Interval::DAY));
        if w.from_ns < cutoff {
            return Err(SqlError::new(
                None,
                format!(
                    "query requests raw {} data older than the {ret_days}-day raw retention cutoff ({}Z)",
                    checked.query.from.as_str(),
                    format_utc_secs(cutoff / 1_000_000_000)
                ),
            )
            .with_hint(
                "narrow the time window or aggregate without raw-only columns so summary tables can answer",
            ));
        }
    }

    Ok(Plan {
        checked,
        now_ns: opts.now_ns,
        window,
        default_window_applied,
        physical,
    })
}

fn choose_physical_table(
    checked: &CheckedQuery,
    window: Option<TimeWindow>,
    now_ns: i64,
) -> PhysicalTable {
    let span_ns = window.map_or(Interval::HOUR, |w| w.to_ns.saturating_sub(w.from_ns));
    let age_ns = window.map_or(0, |w| now_ns.saturating_sub(w.from_ns));
    let bucket = checked.time_bucket_ns;

    match checked.query.from {
        TableName::Logs => {
            let outside_raw = age_ns > 7 * Interval::DAY;
            if checked.is_aggregate
                && !checked.uses_raw_only
                && !checked.uses_search
                && bucket.is_none_or(|b| b >= Interval::MINUTE)
                && (outside_raw || span_ns >= Interval::HOUR)
                && log_aggs_only_count(&checked.query)
                && log_cols_in_summary(&checked.referenced_columns)
            {
                PhysicalTable::LogStats1m
            } else {
                PhysicalTable::Logs
            }
        }
        TableName::Spans => {
            let summary_eligible = checked.is_aggregate
                && !checked.uses_raw_only
                && span_aggs_in_summary(&checked.query)
                && span_cols_in_summary(&checked.referenced_columns);
            if summary_eligible {
                let outside_raw = age_ns > 7 * Interval::DAY;
                if checked.uses_quantile && !outside_raw {
                    // Inside 7-day raw retention, quantile reads raw spans for exact answers.
                    PhysicalTable::Spans
                } else if age_ns > 60 * Interval::DAY
                    || span_ns > 60 * Interval::DAY
                    || (bucket.is_some_and(|b| b >= Interval::HOUR)
                        && (outside_raw || span_ns >= 6 * Interval::HOUR))
                {
                    PhysicalTable::SpanStats1h
                } else if bucket.is_none_or(|b| b >= Interval::MINUTE)
                    && (outside_raw || span_ns >= Interval::HOUR)
                {
                    PhysicalTable::SpanStats1m
                } else {
                    PhysicalTable::Spans
                }
            } else {
                PhysicalTable::Spans
            }
        }
        TableName::Metrics => {
            let can_use_1h = checked.is_aggregate
                && !checked.uses_quantile
                && bucket.is_none_or(|b| b >= Interval::HOUR)
                && (age_ns > 60 * Interval::DAY || span_ns > 6 * Interval::HOUR)
                && metric_no_filter_clause(&checked.query);
            if can_use_1h {
                PhysicalTable::Metric1h
            } else {
                PhysicalTable::MetricPoints
            }
        }
        TableName::Histograms => {
            let can_use_1h = checked.is_aggregate
                && bucket.is_none_or(|b| b >= Interval::HOUR)
                && (age_ns > 60 * Interval::DAY || span_ns > 6 * Interval::HOUR);
            if can_use_1h {
                PhysicalTable::MetricHistograms1h
            } else {
                PhysicalTable::MetricHistograms
            }
        }
        TableName::Series => PhysicalTable::MetricSeries,
        TableName::Attributes => PhysicalTable::AttributeKeys1h,
    }
}

fn log_cols_in_summary(cols: &std::collections::BTreeSet<String>) -> bool {
    const ALLOWED: &[&str] = &[
        "project",
        "service",
        "env",
        "version",
        "process",
        "container",
        "namespace",
        "severity",
        "event",
        "ts",
    ];
    cols.iter().all(|c| ALLOWED.contains(&c.as_str()))
}

fn log_aggs_only_count(q: &crate::ast::Query) -> bool {
    q.select.iter().all(|s| expr_only_count_star(&s.expr))
        && q.having.as_ref().is_none_or(expr_only_count_star)
}

fn expr_only_count_star(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Function {
            name,
            star,
            distinct,
            args,
            filter,
        } => {
            let lower = name.to_ascii_lowercase();
            if crate::catalog::function_spec(&lower).is_some_and(|f| f.is_aggregate) {
                lower == "count" && *star && !*distinct && filter.is_none()
            } else {
                args.iter().all(expr_only_count_star)
            }
        }
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. } => expr_only_count_star(expr),
        ExprKind::Binary { left, right, .. } => {
            expr_only_count_star(left) && expr_only_count_star(right)
        }
        ExprKind::Between {
            expr, low, high, ..
        } => expr_only_count_star(expr) && expr_only_count_star(low) && expr_only_count_star(high),
        ExprKind::InList { expr, list, .. } => {
            expr_only_count_star(expr) && list.iter().all(expr_only_count_star)
        }
        ExprKind::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_none_or(expr_only_count_star)
                && branches
                    .iter()
                    .all(|b| expr_only_count_star(&b.when) && expr_only_count_star(&b.then))
                && else_expr.as_deref().is_none_or(expr_only_count_star)
        }
        ExprKind::Literal(_) | ExprKind::Column(_) | ExprKind::MapIndex { .. } => true,
    }
}

fn span_cols_in_summary(cols: &std::collections::BTreeSet<String>) -> bool {
    const ALLOWED: &[&str] = &[
        "project",
        "service",
        "env",
        "version",
        "process",
        "container",
        "namespace",
        "name",
        "kind",
        "status",
        "duration",
        "ts",
    ];
    cols.iter().all(|c| ALLOWED.contains(&c.as_str()))
}

fn span_aggs_in_summary(q: &crate::ast::Query) -> bool {
    // status is only representable in span_stats via count(*) FILTER (WHERE status = 'error'),
    // not arbitrary WHERE status = ... or GROUP BY status.
    if q.where_clause
        .as_ref()
        .is_some_and(|e| expr_mentions_col(e, "status") || expr_mentions_col(e, "duration"))
    {
        return false;
    }
    if q.group_by.iter().any(|g| match g {
        crate::ast::GroupItem::Expr(e) => {
            expr_mentions_col(e, "status") || expr_mentions_col(e, "duration")
        }
        crate::ast::GroupItem::Ordinal(_, _) => false,
    }) {
        return false;
    }
    q.select.iter().all(|s| expr_span_summary_ok(&s.expr))
        && q.having.as_ref().is_none_or(expr_span_summary_ok)
}

fn expr_span_summary_ok(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Function {
            name,
            distinct,
            star,
            args,
            filter,
        } => {
            let lower = name.to_ascii_lowercase();
            if crate::catalog::function_spec(&lower).is_some_and(|f| f.is_aggregate) {
                if *distinct {
                    return false;
                }
                match lower.as_str() {
                    "count" => {
                        if !*star {
                            return false;
                        }
                        filter.as_deref().is_none_or(is_status_eq_error)
                    }
                    "avg" | "sum" => {
                        filter.is_none()
                            && args.first().is_some_and(|a| {
                                matches!(&a.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("duration"))
                            })
                    }
                    "quantile" => {
                        filter.is_none()
                            && args.get(1).is_some_and(|a| {
                                matches!(&a.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("duration"))
                            })
                    }
                    _ => false,
                }
            } else {
                args.iter().all(expr_span_summary_ok)
            }
        }
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. } => expr_span_summary_ok(expr),
        ExprKind::Binary { left, right, .. } => {
            expr_span_summary_ok(left) && expr_span_summary_ok(right)
        }
        ExprKind::Between {
            expr, low, high, ..
        } => expr_span_summary_ok(expr) && expr_span_summary_ok(low) && expr_span_summary_ok(high),
        ExprKind::InList { expr, list, .. } => {
            expr_span_summary_ok(expr) && list.iter().all(expr_span_summary_ok)
        }
        ExprKind::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_none_or(expr_span_summary_ok)
                && branches
                    .iter()
                    .all(|b| expr_span_summary_ok(&b.when) && expr_span_summary_ok(&b.then))
                && else_expr.as_deref().is_none_or(expr_span_summary_ok)
        }
        // span_stats keeps neither column as a key, so an alias such as GROUP BY bucket must not
        // carry one in.
        ExprKind::Column(c) => {
            !c.eq_ignore_ascii_case("duration") && !c.eq_ignore_ascii_case("status")
        }
        ExprKind::Literal(_) | ExprKind::MapIndex { .. } => true,
    }
}

fn is_status_eq_error(expr: &Expr) -> bool {
    matches!(
        &expr.kind,
        ExprKind::Binary {
            left,
            op: crate::ast::BinaryOp::Eq,
            right,
        } if (matches!(&left.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("status"))
            && matches!(&right.kind, ExprKind::Literal(crate::ast::Literal::String(s)) if s.eq_ignore_ascii_case("error")))
            || (matches!(&right.kind, ExprKind::Column(c) if c.eq_ignore_ascii_case("status"))
                && matches!(&left.kind, ExprKind::Literal(crate::ast::Literal::String(s)) if s.eq_ignore_ascii_case("error")))
    )
}

fn expr_mentions_col(expr: &Expr, target: &str) -> bool {
    match &expr.kind {
        ExprKind::Column(c) => c.eq_ignore_ascii_case(target),
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. } => expr_mentions_col(expr, target),
        ExprKind::Binary { left, right, .. } => {
            expr_mentions_col(left, target) || expr_mentions_col(right, target)
        }
        ExprKind::Between {
            expr, low, high, ..
        } => {
            expr_mentions_col(expr, target)
                || expr_mentions_col(low, target)
                || expr_mentions_col(high, target)
        }
        ExprKind::InList { expr, list, .. } => {
            expr_mentions_col(expr, target) || list.iter().any(|e| expr_mentions_col(e, target))
        }
        ExprKind::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_deref()
                .is_some_and(|e| expr_mentions_col(e, target))
                || branches.iter().any(|b| {
                    expr_mentions_col(&b.when, target) || expr_mentions_col(&b.then, target)
                })
                || else_expr
                    .as_deref()
                    .is_some_and(|e| expr_mentions_col(e, target))
        }
        ExprKind::Function { args, filter, .. } => {
            args.iter().any(|e| expr_mentions_col(e, target))
                || filter
                    .as_deref()
                    .is_some_and(|e| expr_mentions_col(e, target))
        }
        ExprKind::Literal(_) | ExprKind::MapIndex { .. } => false,
    }
}

fn metric_no_filter_clause(q: &crate::ast::Query) -> bool {
    !q.select.iter().any(|s| expr_has_filter(&s.expr))
        && !q.having.as_ref().is_some_and(expr_has_filter)
}

fn expr_has_filter(expr: &Expr) -> bool {
    match &expr.kind {
        ExprKind::Function { args, filter, .. } => {
            filter.is_some() || args.iter().any(expr_has_filter)
        }
        ExprKind::Unary { expr, .. }
        | ExprKind::IsNull { expr, .. }
        | ExprKind::Cast { expr, .. } => expr_has_filter(expr),
        ExprKind::Binary { left, right, .. } => expr_has_filter(left) || expr_has_filter(right),
        ExprKind::Between {
            expr, low, high, ..
        } => expr_has_filter(expr) || expr_has_filter(low) || expr_has_filter(high),
        ExprKind::InList { expr, list, .. } => {
            expr_has_filter(expr) || list.iter().any(expr_has_filter)
        }
        ExprKind::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand.as_deref().is_some_and(expr_has_filter)
                || branches
                    .iter()
                    .any(|b| expr_has_filter(&b.when) || expr_has_filter(&b.then))
                || else_expr.as_deref().is_some_and(expr_has_filter)
        }
        ExprKind::Literal(_) | ExprKind::Column(_) | ExprKind::MapIndex { .. } => false,
    }
}

fn format_utc_secs(unix_secs: i64) -> String {
    let days = unix_secs.div_euclid(86_400);
    let secs_of_day = unix_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}")
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "calendar month 1..=12 and day 1..=31 fit in u32"
)]
const fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097).cast_unsigned();
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}
