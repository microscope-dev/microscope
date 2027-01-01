//! `microscope metrics` subcommand.

use std::process::ExitCode;

use anyhow::Result;
use clap::Args;

use super::super::{
    EXIT_ERR, EXIT_USAGE, QueryTarget, QueryTargetArgs, execute_query, sql_quote,
    validate_field_expr,
};
use super::{render_and_finish, resolve_target_and_window, run_resolved_sql, run_single_sql};

const METRICS_EXAMPLES: &str = "\
Examples:
  microscope metrics
  microscope metrics http_requests_total --by code
  microscope metrics process_cpu_seconds_total --since 15m --json

Reads the latest local `microscope run` unless --run, --remote, or --project
says otherwise. Exits 3 when the query finds nothing.";

/// List available metric series or inspect values/rates of a specific metric.
#[derive(Args, Clone, Debug)]
#[command(after_help = METRICS_EXAMPLES)]
pub struct MetricsArgs {
    /// The metric to show; every metric series is listed when none is given.
    #[arg(value_name = "NAME", conflicts_with = "service_health")]
    pub name: Option<String>,

    /// Inspect panels from the built-in `service-health.json` dashboard
    /// (use `--select <PANEL_ID>` with `--visual` or `--selection-json`).
    #[arg(long = "service-health")]
    pub service_health: bool,

    /// Keep only this service's metrics.
    #[arg(short = 's', long, value_name = "SERVICE")]
    pub service: Option<String>,

    /// Group values by this label, such as `code`, `method`, or `host`.
    #[arg(long, value_name = "LABEL")]
    pub by: Option<String>,

    /// The width of each time bucket of a metric's values.
    #[arg(long, value_name = "INTERVAL", default_value = "1 minute")]
    pub bucket: String,

    /// Print at most N rows.
    #[arg(long, value_name = "N", default_value_t = 100)]
    pub limit: u64,

    #[command(flatten)]
    pub target: QueryTargetArgs,
}

/// Builds the Microscope SQL query for `microscope metrics`.
pub fn build_metrics_sql(args: &MetricsArgs) -> Result<String> {
    build_metrics_query_sql(args, false)
}

/// Builds the Microscope SQL query for `microscope metrics <HISTOGRAM>`.
pub fn build_histograms_sql(args: &MetricsArgs) -> Result<String> {
    build_metrics_query_sql(args, true)
}

fn build_metrics_query_sql(args: &MetricsArgs, histogram: bool) -> Result<String> {
    if let Some(name) = &args.name {
        let mut conds = vec![format!("name = {}", sql_quote(name))];
        if let Some(svc) = &args.service {
            conds.push(format!("service = {}", sql_quote(svc)));
        }
        let mut select_cols = vec![format!("time_bucket(ts, {}) AS t", sql_quote(&args.bucket))];
        let mut group_cols = vec!["t".to_owned()];
        if let Some(by) = &args.by {
            if matches!(
                by.as_str(),
                "project"
                    | "service"
                    | "env"
                    | "version"
                    | "host"
                    | "process"
                    | "container"
                    | "namespace"
                    | "pod"
            ) {
                select_cols.push(by.clone());
                group_cols.push(by.clone());
            } else {
                select_cols.push(format!("labels[{}] AS grp", sql_quote(by)));
                group_cols.push("grp".to_owned());
            }
        } else {
            select_cols.push("service".to_owned());
            group_cols.push("service".to_owned());
        }
        if histogram {
            select_cols.extend([
                "sum(count) AS count".to_owned(),
                "sum(sum) AS sum".to_owned(),
                "quantile(0.5, value) AS p50".to_owned(),
                "quantile(0.95, value) AS p95".to_owned(),
                "quantile(0.99, value) AS p99".to_owned(),
            ]);
        } else {
            select_cols.extend([
                "avg(value) AS avg_value".to_owned(),
                "last(value) AS last_value".to_owned(),
                "count(*) AS samples".to_owned(),
            ]);
        }
        for f in &args.target.fields {
            let valid = validate_field_expr(f)?;
            if !select_cols.contains(&valid) {
                select_cols.push(valid.clone());
                group_cols.push(valid);
            }
        }
        let table = if histogram { "histograms" } else { "metrics" };
        Ok(format!(
            "SELECT {} FROM {table} WHERE {} GROUP BY {} ORDER BY t ASC LIMIT {}",
            select_cols.join(", "),
            conds.join(" AND "),
            group_cols.join(", "),
            args.limit.max(1)
        ))
    } else {
        let mut cols = vec![
            "name".to_owned(),
            "kind".to_owned(),
            "unit".to_owned(),
            "count(*) AS series".to_owned(),
        ];
        for f in &args.target.fields {
            let valid = validate_field_expr(f)?;
            if !cols.contains(&valid) {
                cols.push(valid);
            }
        }
        let where_clause = args.service.as_deref().map_or_else(String::new, |svc| {
            format!(" WHERE service = {}", sql_quote(svc))
        });
        Ok(format!(
            "SELECT {} FROM series{where_clause} GROUP BY name, kind, unit ORDER BY name ASC LIMIT {}",
            cols.join(", "),
            args.limit.max(1)
        ))
    }
}

/// Checks `series.kind` for `name`: `Some(true)` if only histogram series match,
/// `Some(false)` if any non-histogram series matches, or `None` if empty/unknown.
pub fn detect_histogram_series(
    target: &QueryTarget,
    name: &str,
    service: Option<&str>,
    from_ns: i64,
    to_ns: i64,
) -> Option<bool> {
    let mut conds = vec![format!("name = {}", sql_quote(name))];
    if let Some(svc) = service {
        conds.push(format!("service = {}", sql_quote(svc)));
    }
    let sql = format!(
        "SELECT DISTINCT kind FROM series WHERE {} LIMIT 5",
        conds.join(" AND ")
    );
    let res = execute_query(target, &sql, from_ns, to_ns).ok()?;
    let (mut saw_hist, mut saw_other) = (false, false);
    for row in &res.rows {
        match row.first().and_then(serde_json::Value::as_str) {
            Some("histogram") => saw_hist = true,
            Some(_) => saw_other = true,
            None => {}
        }
    }
    match (saw_hist, saw_other) {
        (true, false) => Some(true),
        (_, true) => Some(false),
        _ => None,
    }
}

/// Runs `microscope metrics`.
#[expect(
    clippy::too_many_lines,
    reason = "dispatches series listing, histogram auto-detection, visual/selection modes, and SQL rendering"
)]
#[must_use]
pub fn run_metrics(args: &MetricsArgs) -> ExitCode {
    if let Some(mode) = args.target.visual
        && !args.target.explain
        && let Err(code) = super::super::visual::require_visual_or_exit(mode)
    {
        return code;
    }
    if args.service_health {
        let (target, from_ns, to_ns) = match resolve_target_and_window(&args.target) {
            Ok(v) => v,
            Err(code) => return code,
        };
        return match super::super::dashboard::run_service_health_panels(
            &target,
            args.service.as_deref(),
            (from_ns, to_ns),
            &args.target,
        ) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("error: {e:#}");
                ExitCode::from(EXIT_ERR)
            }
        };
    }
    let Ok(metrics_sql) = build_metrics_sql(args).inspect_err(|e| eprintln!("error: {e:#}")) else {
        return ExitCode::from(EXIT_USAGE);
    };
    let Some(name) = args.name.as_deref() else {
        if args.target.visual.is_some() || args.target.selection_json {
            let (target, from_ns, to_ns) = match resolve_target_and_window(&args.target) {
                Ok(v) => v,
                Err(code) => return code,
            };
            let res = match execute_query(&target, &metrics_sql, from_ns, to_ns) {
                Ok(r) => r,
                Err(e) => {
                    eprintln!("error: {e:#}");
                    return ExitCode::from(EXIT_ERR);
                }
            };
            match super::super::visual::handle_metrics_visual_or_selection(
                &target,
                None,
                args.service.as_deref(),
                (from_ns, to_ns),
                false,
                Some(&res),
                &args.target,
            ) {
                Ok(Some(code)) => return code,
                Ok(None) => return render_and_finish(&res, args.target.output_format()),
                Err(e) => {
                    eprintln!("error: {e:#}");
                    return ExitCode::from(EXIT_ERR);
                }
            }
        }
        return run_single_sql(&metrics_sql, &args.target);
    };
    let Ok(hist_sql) = build_histograms_sql(args).inspect_err(|e| eprintln!("error: {e:#}")) else {
        return ExitCode::from(EXIT_USAGE);
    };
    let (target, from_ns, to_ns) = match resolve_target_and_window(&args.target) {
        Ok(v) => v,
        Err(code) => return code,
    };
    let kind_is_hist =
        detect_histogram_series(&target, name, args.service.as_deref(), from_ns, to_ns);
    if args.target.visual.is_some() || args.target.selection_json {
        let is_hist = kind_is_hist == Some(true);
        let fallback = if is_hist {
            execute_query(&target, &hist_sql, from_ns, to_ns).ok()
        } else {
            match execute_query(&target, &metrics_sql, from_ns, to_ns) {
                Ok(r) if r.rows.is_empty() && kind_is_hist != Some(false) => {
                    execute_query(&target, &hist_sql, from_ns, to_ns)
                        .ok()
                        .or(Some(r))
                }
                Ok(r) => Some(r),
                Err(e) => {
                    eprintln!("error: {e:#}");
                    return ExitCode::from(EXIT_ERR);
                }
            }
        };
        let treat_as_hist = is_hist || fallback.as_ref().is_some_and(|r| r.table == "histograms");
        match super::super::visual::handle_metrics_visual_or_selection(
            &target,
            Some(name),
            args.service.as_deref(),
            (from_ns, to_ns),
            treat_as_hist,
            fallback.as_ref(),
            &args.target,
        ) {
            Ok(Some(code)) => return code,
            Ok(None) => {
                if let Some(res) = fallback {
                    return render_and_finish(&res, args.target.output_format());
                }
            }
            Err(e) => {
                eprintln!("error: {e:#}");
                return ExitCode::from(EXIT_ERR);
            }
        }
    }
    if args.target.explain || kind_is_hist == Some(true) {
        let sql = if kind_is_hist == Some(true) {
            &hist_sql
        } else {
            &metrics_sql
        };
        return run_resolved_sql(&target, sql, from_ns, to_ns, &args.target);
    }
    match execute_query(&target, &metrics_sql, from_ns, to_ns) {
        Ok(r) if r.rows.is_empty() && kind_is_hist != Some(false) => {
            let chosen = match execute_query(&target, &hist_sql, from_ns, to_ns) {
                Ok(h) if !h.rows.is_empty() => h,
                _ => r,
            };
            render_and_finish(&chosen, args.target.output_format())
        }
        Ok(r) => render_and_finish(&r, args.target.output_format()),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(EXIT_ERR)
        }
    }
}
