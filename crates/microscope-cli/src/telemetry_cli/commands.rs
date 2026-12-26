//! The telemetry query commands: `sql`, `logs`, `traces`, `metrics`, and
//! `schema`.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read as _, Write},
    path::Path,
    process::ExitCode,
};

use anyhow::Result;
use clap::{Args, Subcommand};
use microscope_cloud_wire::wire::Server;
use microscope_data::capture::Capture;
use microscope_sql::{Severity, TableName, catalog};
use microscope_telemetry::normalizer::unix_now_ns;
use serde::Serialize;

use super::uds_server::SCHEMA_VERSION;
use super::{
    CliNdjsonHeader, CliNdjsonRow, EXIT_EMPTY, EXIT_ERR, EXIT_OK, EXIT_USAGE, ExecutedQuery,
    FollowStreamEvent, OutputFormat, QueryTarget, QueryTargetArgs, WindowRfc3339, execute_query,
    exit_code_for_rows, explain_query, follow_query, format_cell, format_duration_human,
    format_rfc3339_ns, render_explain, render_query_result, resolve_query_target,
    resolve_time_window, row_to_object, sql_quote, validate_field_expr,
};
use crate::cli::{
    auth::http_agent,
    cloud::{CONTROL_TIMEOUT, fetch_projects, post_json_authed, resolve_org_id},
};

const SQL_EXAMPLES: &str = "\
Examples:
  microscope sql \"SELECT service, count(*) AS n FROM logs GROUP BY service\"
  microscope sql --json \"SELECT name, quantile(0.99, duration) AS p99 FROM spans GROUP BY name\"
  microscope sql --remote --project checkout --since 15m \"SELECT count(*) FROM spans\"
  microscope sql - < query.sql
  microscope sql --explain \"SELECT ts, service, severity, body FROM logs LIMIT 10\"
  microscope sql schema
  microscope sql schema logs

`microscope sql schema` lists the tables, columns, and functions.
Reads the latest local `microscope run` unless --run, --remote, or --project
says otherwise. Exits 3 when the query finds nothing.";

const LOGS_EXAMPLES: &str = "\
Examples:
  microscope logs --level error --since 15m
  microscope logs -s checkout --grep 'connection refused'
  microscope logs --follow
  microscope logs --event oom_kill --json
  microscope logs --event any --remote --since 24h
  microscope logs --run ./run --fields pod,trace_id

Reads the latest local `microscope run` unless --run, --remote, or --project
says otherwise. Exits 3 when the query finds nothing.";

const TRACES_EXAMPLES: &str = "\
Examples:
  microscope traces --errors
  microscope traces -s checkout --slow --since 30m
  microscope traces 4bf92f3577b34da6a3ce929d0e0e4736
  microscope traces 4bf92f3577b34da6a3ce929d0e0e4736 --json

Reads the latest local `microscope run` unless --run, --remote, or --project
says otherwise. Exits 3 when the query finds nothing.";

const METRICS_EXAMPLES: &str = "\
Examples:
  microscope metrics
  microscope metrics http_requests_total --by code
  microscope metrics process_cpu_seconds_total --since 15m --json

Reads the latest local `microscope run` unless --run, --remote, or --project
says otherwise. Exits 3 when the query finds nothing.";

const SCHEMA_EXAMPLES: &str = "\
Examples:
  microscope sql schema
  microscope sql schema logs
  microscope sql schema spans --json";

#[derive(Subcommand, Clone, Debug)]
pub enum SqlCommand {
    /// Print the SQL tables, columns, and functions.
    Schema(SchemaArgs),
}

/// Run any Microscope SQL query (reads stdin when given `-`), or inspect the schema.
#[derive(Args, Clone, Debug)]
#[command(after_help = SQL_EXAMPLES, args_conflicts_with_subcommands = true)]
pub struct SqlArgs {
    #[command(subcommand)]
    pub subcommand: Option<SqlCommand>,

    /// Microscope SQL query string, or `-` to read from stdin.
    #[arg(value_name = "QUERY|-")]
    pub query: Option<String>,

    /// Keep only this service's rows, before aggregation.
    #[arg(short = 's', long, value_name = "SERVICE")]
    pub service: Option<String>,

    /// Keep only this environment's rows, before aggregation.
    #[arg(long, value_name = "ENVIRONMENT")]
    pub environment: Option<String>,

    #[command(flatten)]
    pub target: QueryTargetArgs,
}

/// Query or follow logs, or the events among them.
#[derive(Args, Clone, Debug)]
#[command(after_help = LOGS_EXAMPLES)]
pub struct LogsArgs {
    /// Keep only this service's logs.
    #[arg(short = 's', long, value_name = "SERVICE")]
    pub service: Option<String>,

    /// Keep only logs at LEVEL or above: trace, debug, info, warn, error, or fatal.
    #[arg(long, value_name = "LEVEL")]
    pub level: Option<String>,

    /// Keep only logs whose body holds these words, whatever their case.
    #[arg(long, value_name = "WORDS")]
    pub grep: Option<String>,

    /// Show events instead of log lines: `any`, or one kind, such as
    /// `oom_kill`, `crash`, `process_exec`, `container_restart`, or `k8s_event`.
    #[arg(long, value_name = "KIND")]
    pub event: Option<String>,

    /// Print logs as they arrive, until Ctrl-C.
    #[arg(short = 'f', long)]
    pub follow: bool,

    /// Print at most N rows, unless following.
    #[arg(long, value_name = "N", default_value_t = 200)]
    pub limit: u64,

    #[command(flatten)]
    pub target: QueryTargetArgs,
}

/// Find slow or failing spans, or show one whole trace.
#[derive(Args, Clone, Debug)]
#[command(after_help = TRACES_EXAMPLES)]
pub struct TracesArgs {
    /// Show this trace whole: its span tree, its logs, and the profile
    /// samples its spans cover. A 32-character hex id.
    #[arg(value_name = "TRACE_ID", conflicts_with_all = ["service", "slow", "errors"])]
    pub trace_id: Option<String>,

    /// Keep only this service's spans.
    #[arg(short = 's', long, value_name = "SERVICE")]
    pub service: Option<String>,

    /// Show the slowest spans first, rather than the latest.
    #[arg(long)]
    pub slow: bool,

    /// Keep only spans that failed.
    #[arg(long)]
    pub errors: bool,

    /// Print at most N spans.
    #[arg(long, value_name = "N", default_value_t = 50)]
    pub limit: u64,

    #[command(flatten)]
    pub target: QueryTargetArgs,
}

/// List available metric series or inspect values/rates of a specific metric.
#[derive(Args, Clone, Debug)]
#[command(after_help = METRICS_EXAMPLES)]
pub struct MetricsArgs {
    /// The metric to show; every metric series is listed when none is given.
    #[arg(value_name = "NAME")]
    pub name: Option<String>,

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

/// Print Microscope SQL tables, columns, functions, catalog examples, and live attribute keys.
#[derive(Args, Clone, Debug)]
#[command(after_help = SCHEMA_EXAMPLES)]
pub struct SchemaArgs {
    /// Optional table name (`logs`, `spans`, `metrics`, `histograms`, `series`, `attributes`).
    #[arg(value_name = "TABLE")]
    pub table: Option<String>,

    #[command(flatten)]
    pub target: QueryTargetArgs,
}

/// Runs `microscope sql`.
#[must_use]
pub fn run_sql(args: &SqlArgs) -> ExitCode {
    if let Some(SqlCommand::Schema(schema_args)) = &args.subcommand {
        return run_schema(schema_args);
    }
    let Some(raw_query) = args.query.as_deref() else {
        eprintln!("error: provide a SQL query (or `-` for stdin), or run `microscope sql schema`");
        return ExitCode::from(EXIT_USAGE);
    };
    let sql = if raw_query == "-" {
        let mut buf = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
            eprintln!("error: failed to read SQL from stdin: {e}");
            return ExitCode::from(EXIT_ERR);
        }
        buf
    } else {
        raw_query.to_owned()
    };
    if sql.trim().is_empty() {
        eprintln!("error: SQL query is empty");
        return ExitCode::from(EXIT_USAGE);
    }
    if args.service.is_some() || args.environment.is_some() {
        let mut query = match microscope_sql::parse(&sql) {
            Ok(query) => query,
            Err(error) => {
                eprintln!("error: {error}");
                return ExitCode::from(EXIT_USAGE);
            }
        };
        query.narrow(
            args.service.as_deref(),
            args.environment.as_deref(),
            None,
            None,
            None,
        );
        return run_single_sql(&microscope_sql::format_query(&query), &args.target);
    }
    run_single_sql(&sql, &args.target)
}

/// Builds the Microscope SQL query for `microscope logs`.
pub fn build_logs_sql(args: &LogsArgs) -> Result<String> {
    let mut cols: Vec<String> = vec!["ts".to_owned()];
    if args.event.is_some() {
        cols.push("event".to_owned());
    }
    cols.extend(["service", "severity", "body"].map(str::to_owned));
    for f in &args.target.fields {
        let valid = validate_field_expr(f)?;
        if !cols.contains(&valid) {
            cols.push(valid);
        }
    }
    let mut conds: Vec<String> = Vec::new();
    match args
        .event
        .as_deref()
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("any") => conds.push("event != ''".to_owned()),
        Some("oom") => conds.push("event = 'oom_kill'".to_owned()),
        Some(kind) => conds.push(format!("event = {}", sql_quote(kind))),
        None => {}
    }
    if let Some(svc) = &args.service {
        conds.push(format!("service = {}", sql_quote(svc)));
    }
    if let Some(level) = &args.level {
        let sev = Severity::parse(level).ok_or_else(|| {
            anyhow::anyhow!(
                "invalid --level '{level}'; expected one of: {}",
                Severity::NAMES.join(", ")
            )
        })?;
        conds.push(format!("severity >= {}", sql_quote(sev.as_str())));
    }
    if let Some(grep) = &args.grep {
        conds.push(format!("search(body, {})", sql_quote(grep)));
    }
    let where_clause = if conds.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conds.join(" AND "))
    };
    let order = if args.follow {
        "ORDER BY ts ASC"
    } else {
        "ORDER BY ts DESC"
    };
    Ok(format!(
        "SELECT {} FROM logs{where_clause} {order} LIMIT {}",
        cols.join(", "),
        args.limit.max(1)
    ))
}

/// Runs `microscope logs`.
#[must_use]
pub fn run_logs(args: &LogsArgs) -> ExitCode {
    let sql = match build_logs_sql(args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    if args.follow && !args.target.explain {
        return run_follow_sql(&sql, &args.target);
    }
    run_single_sql(&sql, &args.target)
}

/// Builds the Microscope SQL query for `microscope traces`.
pub fn build_traces_sql(args: &TracesArgs) -> Result<String> {
    let mut cols: Vec<String> = vec![
        "ts".to_owned(),
        "service".to_owned(),
        "name".to_owned(),
        "duration".to_owned(),
        "status".to_owned(),
        "trace_id".to_owned(),
    ];
    for f in &args.target.fields {
        let valid = validate_field_expr(f)?;
        if !cols.contains(&valid) {
            cols.push(valid);
        }
    }
    let mut conds: Vec<String> = Vec::new();
    if let Some(svc) = &args.service {
        conds.push(format!("service = {}", sql_quote(svc)));
    }
    if args.errors {
        conds.push("status = 'error'".to_owned());
    }
    let where_clause = if conds.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", conds.join(" AND "))
    };
    let order = if args.slow {
        "ORDER BY duration DESC"
    } else {
        "ORDER BY ts DESC"
    };
    Ok(format!(
        "SELECT {} FROM spans{where_clause} {order} LIMIT {}",
        cols.join(", "),
        args.limit.max(1)
    ))
}

/// Runs `microscope traces`.
#[must_use]
pub fn run_traces(args: &TracesArgs) -> ExitCode {
    if let Some(trace_id) = &args.trace_id {
        return run_trace(trace_id, &args.target);
    }

    let sql = match build_traces_sql(args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    run_single_sql(&sql, &args.target)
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
pub(crate) fn detect_histogram_series(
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
#[must_use]
pub fn run_metrics(args: &MetricsArgs) -> ExitCode {
    let Ok(metrics_sql) = build_metrics_sql(args).inspect_err(|e| eprintln!("error: {e:#}")) else {
        return ExitCode::from(EXIT_USAGE);
    };
    let Some(name) = args.name.as_deref() else {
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

/// Structured trace view (`schemas/trace-view.schema.json`).
#[derive(Debug, Serialize)]
pub struct TraceViewOutput {
    pub schema_version: u32,
    pub trace_id: String,
    pub span_count: usize,
    pub log_count: usize,
    pub spans: Vec<TraceSpanNode>,
    pub logs: Vec<BTreeMap<String, serde_json::Value>>,
    pub profile_samples: Vec<TraceProfileSample>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TraceSpanNode {
    pub span_id: String,
    pub parent_id: String,
    pub depth: usize,
    pub service: String,
    pub name: String,
    pub ts_ns: i64,
    pub duration_ns: i64,
    pub status: String,
    pub status_message: String,
    pub pid: i64,
    pub tid: i64,
    #[serde(skip)]
    pub host: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TraceProfileSample {
    pub function: String,
    pub samples: u64,
    pub weight: u64,
    pub tid: u32,
}

/// Runs `microscope traces <TRACE_ID>`.
#[allow(clippy::too_many_lines)]
fn run_trace(trace_id: &str, target: &QueryTargetArgs) -> ExitCode {
    let tid_clean = trace_id.trim();
    if tid_clean.len() != 32 || !tid_clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        eprintln!("error: trace_id must be a 32-character hex string, got '{tid_clean}'");
        return ExitCode::from(EXIT_USAGE);
    }

    let spans_sql = format!(
        "SELECT ts, duration, service, name, status, status_message, span_id, parent_id, pid, tid, host \
         FROM spans WHERE trace_id = {} ORDER BY ts ASC LIMIT 1000",
        sql_quote(tid_clean)
    );
    let logs_sql = format!(
        "SELECT ts, service, severity, span_id, body \
         FROM logs WHERE trace_id = {} ORDER BY ts ASC LIMIT 1000",
        sql_quote(tid_clean)
    );

    // Default trace lookup window to 24h when user didn't pass --since/--from.
    let fmt = target.output_format();
    let mut target_args = target.clone();
    if target_args.since.is_none() && target_args.from.is_none() && target_args.to.is_none() {
        target_args.since = Some("24h".to_owned());
    }
    let (target, from_ns, to_ns) = match resolve_target_and_window(&target_args) {
        Ok(v) => v,
        Err(code) => return code,
    };
    if target_args.explain {
        return run_resolved_sql(&target, &spans_sql, from_ns, to_ns, &target_args);
    }

    let spans_res = match execute_query(&target, &spans_sql, from_ns, to_ns) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_ERR);
        }
    };
    let logs_res =
        execute_query(&target, &logs_sql, from_ns, to_ns).unwrap_or_else(|_| ExecutedQuery {
            engine: spans_res.engine.clone(),
            table: "logs".to_owned(),
            window: None,
            columns: Vec::new(),
            rows: Vec::new(),
            truncated: false,
        });

    let span_nodes = build_span_tree(&spans_res);
    let log_objs: Vec<BTreeMap<String, serde_json::Value>> = logs_res
        .rows
        .iter()
        .map(|r| row_to_object(&logs_res.columns, r))
        .collect();

    let is_remote = matches!(target, QueryTarget::Remote { .. });
    let profile_samples = match &target {
        QueryTarget::LocalUds { run_dir, .. } | QueryTarget::LocalDuckDb { run_dir, .. } => {
            correlate_profile_samples(run_dir, &span_nodes)
        }
        QueryTarget::Remote {
            server,
            token,
            ca_file,
            org,
            project,
        } => match fetch_remote_profile_samples(
            server,
            token,
            ca_file.as_deref(),
            org.as_deref(),
            *project,
            &span_nodes,
        ) {
            Ok(samples) => samples,
            Err(e) => {
                eprintln!("warning: could not fetch remote profile samples: {e:#}");
                Vec::new()
            }
        },
    };

    let view = TraceViewOutput {
        schema_version: SCHEMA_VERSION,
        trace_id: tid_clean.to_owned(),
        span_count: span_nodes.len(),
        log_count: log_objs.len(),
        spans: span_nodes,
        logs: log_objs,
        profile_samples,
    };

    let mut stdout = std::io::stdout().lock();
    let res = match fmt {
        OutputFormat::Json | OutputFormat::Ndjson => {
            serde_json::to_writer_pretty(&mut stdout, &view)
                .map_err(anyhow::Error::from)
                .and_then(|()| stdout.write_all(b"\n").map_err(anyhow::Error::from))
        }
        OutputFormat::Table | OutputFormat::Tsv => render_trace_text(&view, is_remote, &mut stdout),
    };
    let ok_code = if view.span_count == 0 && view.log_count == 0 {
        ExitCode::from(EXIT_EMPTY)
    } else {
        ExitCode::from(EXIT_OK)
    };
    finish_stdout(res, ok_code)
}

fn build_span_tree(res: &ExecutedQuery) -> Vec<TraceSpanNode> {
    let mut raw: Vec<TraceSpanNode> = Vec::with_capacity(res.rows.len());
    for row in &res.rows {
        let obj = row_to_object(&res.columns, row);
        let get_str = |k: &str| {
            obj.get(k)
                .and_then(serde_json::Value::as_str)
                .unwrap_or("")
                .to_owned()
        };
        let get_i64 = |k: &str| obj.get(k).and_then(serde_json::Value::as_i64).unwrap_or(0);
        raw.push(TraceSpanNode {
            span_id: get_str("span_id"),
            parent_id: get_str("parent_id"),
            depth: 0,
            service: get_str("service"),
            name: get_str("name"),
            ts_ns: get_i64("ts"),
            duration_ns: get_i64("duration"),
            status: get_str("status"),
            status_message: get_str("status_message"),
            pid: get_i64("pid"),
            tid: get_i64("tid"),
            host: get_str("host"),
        });
    }

    let id_set: BTreeSet<String> = raw.iter().map(|s| s.span_id.clone()).collect();
    let mut children: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    let mut roots: Vec<usize> = Vec::new();
    for (idx, sp) in raw.iter().enumerate() {
        if sp.parent_id.is_empty() || !id_set.contains(&sp.parent_id) {
            roots.push(idx);
        } else {
            children.entry(sp.parent_id.clone()).or_default().push(idx);
        }
    }

    let mut ordered = Vec::with_capacity(raw.len());
    let mut visited = BTreeSet::new();
    let mut stack: Vec<(usize, usize)> = roots.into_iter().rev().map(|i| (i, 0)).collect();
    while let Some((idx, depth)) = stack.pop() {
        if !visited.insert(idx) {
            continue;
        }
        if let Some(mut node) = raw.get(idx).cloned() {
            node.depth = depth;
            if let Some(kids) = children.get(&node.span_id) {
                for &kid in kids.iter().rev() {
                    stack.push((kid, depth + 1));
                }
            }
            ordered.push(node);
        }
    }
    for (idx, sp) in raw.into_iter().enumerate() {
        if visited.insert(idx) {
            ordered.push(sp);
        }
    }
    ordered
}

const MAX_REMOTE_TRACE_GROUPS: usize = 8;
const MAX_REMOTE_PIDS_PER_GROUP: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteTraceGroup {
    pub service: String,
    pub host: String,
    pub start_ns: i64,
    pub end_ns: i64,
    pub total_duration_ns: i64,
    pub pids: BTreeSet<i64>,
}

pub(crate) fn remote_trace_groups(spans: &[TraceSpanNode]) -> Vec<RemoteTraceGroup> {
    let mut by_key: BTreeMap<(String, String), RemoteTraceGroup> = BTreeMap::new();
    for span in spans {
        if span.duration_ns <= 0 {
            continue;
        }
        let end_ns = span.ts_ns.saturating_add(span.duration_ns);
        if end_ns <= span.ts_ns {
            continue;
        }
        let key = (span.service.clone(), span.host.clone());
        let entry = by_key.entry(key).or_insert_with(|| RemoteTraceGroup {
            service: span.service.clone(),
            host: span.host.clone(),
            start_ns: span.ts_ns,
            end_ns,
            total_duration_ns: 0,
            pids: BTreeSet::new(),
        });
        entry.start_ns = entry.start_ns.min(span.ts_ns);
        entry.end_ns = entry.end_ns.max(end_ns);
        entry.total_duration_ns = entry.total_duration_ns.saturating_add(span.duration_ns);
        if span.pid > 0 {
            entry.pids.insert(span.pid);
        }
    }
    let mut groups: Vec<RemoteTraceGroup> = by_key.into_values().collect();
    groups.sort_by(|a, b| {
        b.total_duration_ns
            .cmp(&a.total_duration_ns)
            .then_with(|| a.service.cmp(&b.service))
            .then_with(|| a.host.cmp(&b.host))
    });
    groups.truncate(MAX_REMOTE_TRACE_GROUPS);
    groups
}

pub(crate) fn build_remote_flame_request(
    org_id: Option<i64>,
    project_id: Option<i64>,
    group: &RemoteTraceGroup,
    include_pids: bool,
) -> serde_json::Value {
    let mut filters = Vec::new();
    if !group.service.is_empty() {
        filters.push(serde_json::json!({
            "dimension": "service.name",
            "value": group.service,
        }));
    }
    if !group.host.is_empty() {
        filters.push(serde_json::json!({
            "dimension": "host.name",
            "value": group.host,
        }));
    }
    if include_pids {
        for &pid in group.pids.iter().take(MAX_REMOTE_PIDS_PER_GROUP) {
            filters.push(serde_json::json!({
                "dimension": "process.pid",
                "value": pid.to_string(),
            }));
        }
    }

    let mut scope = serde_json::Map::new();
    if let Some(oid) = org_id {
        scope.insert("org_id".into(), serde_json::json!(oid));
    }
    if let Some(pid) = project_id {
        scope.insert("project_ids".into(), serde_json::json!([pid]));
    }
    scope.insert("filters".into(), serde_json::json!(filters));
    scope.insert(
        "time_range".into(),
        serde_json::json!({
            "kind": "absolute",
            "start_time": group.start_ns,
            "end_time": group.end_ns,
        }),
    );
    serde_json::json!({ "scope": scope })
}

#[expect(
    clippy::cast_precision_loss,
    reason = "flame response weights and sample estimates use f64 ratios"
)]
pub(crate) fn accumulate_flame_samples(
    resp: &serde_json::Value,
    agg: &mut BTreeMap<String, (f64, f64)>,
) -> bool {
    if resp.get("locked").and_then(serde_json::Value::as_bool) == Some(true) {
        return false;
    }
    let total_weight = resp
        .get("weight")
        .and_then(serde_json::Value::as_f64)
        .unwrap_or(0.0);
    if !total_weight.is_finite() || total_weight <= 0.0 {
        return false;
    }
    let total_samples = resp
        .get("samples")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(0);
    let Some(keys) = resp.get("keys").and_then(serde_json::Value::as_array) else {
        return false;
    };
    let Some(own) = resp.get("own").and_then(serde_json::Value::as_array) else {
        return false;
    };
    let Some(key_idx) = resp.get("key").and_then(serde_json::Value::as_array) else {
        return false;
    };

    let mut any = false;
    for i in 0..key_idx.len().min(own.len()) {
        let own_v = own
            .get(i)
            .and_then(serde_json::Value::as_f64)
            .unwrap_or(0.0);
        if !own_v.is_finite() || own_v <= 0.0 {
            continue;
        }
        let k = key_idx
            .get(i)
            .and_then(serde_json::Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(usize::MAX);
        let name = keys
            .get(k)
            .and_then(|entry| entry.get("name"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("<unknown>")
            .to_owned();
        let est_samples = if total_samples > 0 {
            (own_v / total_weight) * (total_samples as f64)
        } else {
            0.0
        };
        let slot = agg.entry(name).or_insert((0.0, 0.0));
        slot.0 += est_samples;
        slot.1 += own_v;
        any = true;
    }
    any
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "non-negative finite f64 weights and sample estimates are clamped before u64 cast"
)]
pub(crate) fn finalize_remote_samples(
    agg: BTreeMap<String, (f64, f64)>,
) -> Vec<TraceProfileSample> {
    let mut out: Vec<TraceProfileSample> = agg
        .into_iter()
        .filter_map(|(function, (est_samples, own_weight))| {
            if !own_weight.is_finite() || own_weight <= 0.0 {
                return None;
            }
            let weight = own_weight.round().clamp(0.0, u64::MAX as f64) as u64;
            let samples = if est_samples.is_finite() && est_samples > 0.0 {
                est_samples.round().clamp(1.0, u64::MAX as f64) as u64
            } else {
                0
            };
            Some(TraceProfileSample {
                function,
                samples,
                weight,
                tid: 0,
            })
        })
        .collect();
    out.sort_by(|a, b| {
        b.weight
            .cmp(&a.weight)
            .then_with(|| a.function.cmp(&b.function))
    });
    out.truncate(20);
    out
}

fn fetch_remote_profile_samples(
    server_raw: &str,
    token: &str,
    ca_file: Option<&Path>,
    org: Option<&str>,
    project_id: Option<i64>,
    spans: &[TraceSpanNode],
) -> Result<Vec<TraceProfileSample>> {
    let groups = remote_trace_groups(spans);
    if groups.is_empty() {
        return Ok(Vec::new());
    }
    let (server, _) = Server::parse(server_raw).map_err(|e| anyhow::anyhow!("{e}"))?;
    let agent = http_agent(CONTROL_TIMEOUT, ca_file)?;
    let org_id = match org.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => {
            if let Ok(id) = raw.parse::<i64>() {
                Some(id)
            } else {
                let projects = fetch_projects(&agent, &server, token)?;
                Some(resolve_org_id(&projects, raw)?)
            }
        }
        None => None,
    };

    let mut agg: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    for group in &groups {
        let matched = if !group.pids.is_empty() && group.pids.len() <= MAX_REMOTE_PIDS_PER_GROUP {
            let body = build_remote_flame_request(org_id, project_id, group, true);
            let resp = post_json_authed(&agent, &server, token, "/api/query/flame", &body)?;
            accumulate_flame_samples(&resp, &mut agg)
        } else {
            false
        };
        if !matched {
            let body = build_remote_flame_request(org_id, project_id, group, false);
            let resp = post_json_authed(&agent, &server, token, "/api/query/flame", &body)?;
            let _ = accumulate_flame_samples(&resp, &mut agg);
        }
    }

    Ok(finalize_remote_samples(agg))
}

/// Merges overlapping or nested `[start, end)` span intervals into disjoint
/// sorted windows so nested child spans never lose or double-count samples.
fn merge_span_intervals(spans: &[&TraceSpanNode]) -> Vec<(i64, i64)> {
    let mut intervals: Vec<(i64, i64)> = spans
        .iter()
        .filter_map(|span| {
            let end = span.ts_ns.saturating_add(span.duration_ns.max(0));
            (end > span.ts_ns).then_some((span.ts_ns, end))
        })
        .collect();
    intervals.sort_unstable();
    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(intervals.len());
    for (start, end) in intervals {
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

fn correlate_profile_samples(run_dir: &Path, spans: &[TraceSpanNode]) -> Vec<TraceProfileSample> {
    if spans.is_empty() {
        return Vec::new();
    }
    let prof_path = run_dir.join("profile.usprof");
    let Ok(bytes) = std::fs::read(&prof_path) else {
        return Vec::new();
    };
    let Ok(read) = microscope_data::capture::file::read(&bytes) else {
        return Vec::new();
    };
    correlate_capture_samples(&read.capture, spans)
}

pub(crate) fn correlate_capture_samples(
    cap: &Capture,
    spans: &[TraceSpanNode],
) -> Vec<TraceProfileSample> {
    if spans.is_empty() {
        return Vec::new();
    }

    // Aggregate top leaf functions from matching samples across merged per-thread span windows.
    let mut agg: BTreeMap<(u32, String), (u64, u64)> = BTreeMap::new();
    for range in &cap.sample_ranges {
        let Some(thread) = cap.threads.get(range.thread as usize) else {
            continue;
        };
        let Some(process) = cap.processes.get(thread.process as usize) else {
            continue;
        };
        let tid = thread.tid;
        let pid = process.pid;
        let matching: Vec<&TraceSpanNode> = spans
            .iter()
            .filter(|span| {
                (span.pid <= 0 || span.pid == i64::from(pid))
                    && (span.tid <= 0 || span.tid == i64::from(tid))
            })
            .collect();
        if matching.is_empty() {
            continue;
        }
        let windows = merge_span_intervals(&matching);
        let samples = cap.thread_samples(range);
        let mut cursor = 0_usize;
        for (start, end) in windows {
            let tail = samples.slice(cursor..samples.len());
            let first = tail.time.partition_point(|&t| t < start);
            let candidates = tail.slice(first..tail.len());
            let last = candidates.time.partition_point(|&t| t < end);
            let overlap = candidates.slice(0..last);
            cursor = cursor.saturating_add(first).saturating_add(last);
            for sample in overlap {
                let leaf_name = cap
                    .stacks
                    .frame
                    .get(sample.stack as usize)
                    .and_then(|&frame| cap.frame_lines(frame).first())
                    .and_then(|line| cap.functions.name.get(line.function as usize))
                    .map(|&name| cap.string(name))
                    .filter(|s| !s.is_empty())
                    .unwrap_or("<unknown>")
                    .to_owned();
                let entry = agg.entry((tid, leaf_name)).or_insert((0, 0));
                entry.0 = entry.0.saturating_add(1);
                entry.1 = entry.1.saturating_add(sample.weight);
            }
        }
    }

    let mut out: Vec<TraceProfileSample> = agg
        .into_iter()
        .map(|((tid, function), (samples, weight))| TraceProfileSample {
            function,
            samples,
            weight,
            tid,
        })
        .collect();
    out.sort_by(|a, b| {
        b.weight
            .cmp(&a.weight)
            .then_with(|| a.function.cmp(&b.function))
    });
    out.truncate(20);
    out
}

pub(crate) fn render_trace_text<W: Write>(
    view: &TraceViewOutput,
    is_remote: bool,
    out: &mut W,
) -> Result<()> {
    writeln!(
        out,
        "Trace {} ({} spans, {} logs, {} profile hotspots)",
        view.trace_id,
        view.span_count,
        view.log_count,
        view.profile_samples.len()
    )?;
    if !view.spans.is_empty() {
        writeln!(out, "\nSpans:")?;
        for sp in &view.spans {
            let indent = "  ".repeat(sp.depth.min(16));
            let err_tag = if sp.status == "error" { " [ERROR]" } else { "" };
            writeln!(
                out,
                "  {indent}{} {} ({}){}  [{}]",
                sp.service,
                sp.name,
                format_duration_human(sp.duration_ns),
                err_tag,
                sp.span_id
            )?;
        }
    }
    if !view.logs.is_empty() {
        writeln!(out, "\nLogs:")?;
        for log in &view.logs {
            let ts = log
                .get("ts")
                .and_then(serde_json::Value::as_i64)
                .map_or_else(|| "-".to_owned(), format_rfc3339_ns);
            let svc = log
                .get("service")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-");
            let sev = log
                .get("severity")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("-");
            let body = log
                .get("body")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            writeln!(out, "  {ts}  {svc}  {sev}  {body}")?;
        }
    }
    super::format::render_trace_profile_samples(&view.profile_samples, is_remote, out)?;
    Ok(())
}

/// Structured output for `microscope sql schema` (`schemas/schema-output.schema.json`).
pub type SchemaOutput = catalog::SchemaOutput<BTreeMap<String, serde_json::Value>>;

pub(crate) fn schema_output(
    filter_table: Option<TableName>,
    attributes: Option<&ExecutedQuery>,
) -> SchemaOutput {
    catalog::schema_output(
        filter_table,
        attributes
            .map(|res| {
                res.rows
                    .iter()
                    .map(|r| row_to_object(&res.columns, r))
                    .collect()
            })
            .unwrap_or_default(),
    )
}

pub(crate) fn attributes_sql(filter_table: Option<TableName>) -> String {
    match filter_table {
        Some(TableName::Logs | TableName::Spans | TableName::Metrics | TableName::Histograms) => {
            let sig = filter_table.map_or("logs", TableName::as_str);
            format!(
                "SELECT signal, scope, key, count, examples FROM attributes WHERE signal = {} ORDER BY count DESC LIMIT 30",
                sql_quote(sig)
            )
        }
        _ => "SELECT signal, scope, key, count, examples FROM attributes ORDER BY count DESC LIMIT 30".to_owned(),
    }
}

/// Runs `microscope sql schema [TABLE]`.
#[must_use]
pub fn run_schema(args: &SchemaArgs) -> ExitCode {
    let filter_table = match &args.table {
        Some(t) => {
            if let Some(tn) = TableName::parse(t) {
                Some(tn)
            } else {
                eprintln!(
                    "error: unknown table '{t}'; valid tables: logs, spans, metrics, histograms, series, attributes"
                );
                return ExitCode::from(EXIT_USAGE);
            }
        }
        None => None,
    };
    let attr_sql = attributes_sql(filter_table);

    if args.target.explain {
        let now_ns = unix_now_ns();
        let (from_ns, to_ns) = resolve_time_window(&args.target, now_ns)
            .unwrap_or_else(|_| (now_ns.saturating_sub(3600 * 1_000_000_000), now_ns));
        if let Ok(target) = resolve_query_target(&args.target)
            && let Ok(exp) = explain_query(&target, &attr_sql, from_ns, to_ns)
        {
            let fmt = args.target.output_format();
            let mut stdout = std::io::stdout().lock();
            return finish_stdout(
                render_explain(&exp, fmt, &mut stdout),
                ExitCode::from(EXIT_OK),
            );
        }
        println!("sql: {attr_sql}");
        return ExitCode::from(EXIT_OK);
    }

    let attributes = resolve_query_target(&args.target).ok().and_then(|target| {
        let (from, to) = resolve_time_window(&args.target, unix_now_ns()).ok()?;
        execute_query(&target, &attr_sql, from, to).ok()
    });
    let payload = schema_output(filter_table, attributes.as_ref());

    let fmt = args.target.output_format();
    let mut stdout = std::io::stdout().lock();
    let res = match fmt {
        OutputFormat::Json | OutputFormat::Ndjson => {
            serde_json::to_writer_pretty(&mut stdout, &payload)
                .map_err(anyhow::Error::from)
                .and_then(|()| stdout.write_all(b"\n").map_err(anyhow::Error::from))
        }
        OutputFormat::Table | OutputFormat::Tsv => render_schema_text(&payload, &mut stdout),
    };
    finish_stdout(res, ExitCode::from(EXIT_OK))
}

fn finish_stdout(res: Result<()>, ok_code: ExitCode) -> ExitCode {
    match res {
        Ok(()) => ok_code,
        Err(e) if crate::cli::is_broken_pipe(&e) => ExitCode::from(EXIT_OK),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(EXIT_ERR)
        }
    }
}

fn render_schema_text<W: Write>(schema: &SchemaOutput, out: &mut W) -> Result<()> {
    for t in &schema.tables {
        writeln!(out, "TABLE {} — {}", t.name, t.summary)?;
        for c in t.columns {
            let note = if c.raw_only { " [raw only]" } else { "" };
            writeln!(
                out,
                "  {:<18} {:<20} {}{}",
                c.name,
                c.ty.as_str(),
                c.description,
                note
            )?;
        }
        writeln!(out)?;
    }
    writeln!(out, "FUNCTIONS:")?;
    for f in schema.functions {
        let kind = if f.is_aggregate { "agg" } else { "fn " };
        writeln!(out, "  [{kind}] {:<32} {}", f.signature, f.description)?;
    }
    if !schema.examples.is_empty() {
        writeln!(out, "\nEXAMPLES:")?;
        for ex in schema.examples.iter().take(10) {
            writeln!(out, "  -- {}. {}\n  {}\n", ex.id, ex.title, ex.sql)?;
        }
    }
    if !schema.live_attributes.is_empty() {
        writeln!(out, "RECENTLY SEEN ATTRIBUTES:")?;
        for a in &schema.live_attributes {
            let sig = a
                .get("signal")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let scope = a
                .get("scope")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let key = a
                .get("key")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("");
            let cnt = a
                .get("count")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            writeln!(out, "  {sig}.{scope}.{key} ({cnt})")?;
        }
    }
    Ok(())
}

fn resolve_target_and_window(
    target_args: &QueryTargetArgs,
) -> std::result::Result<(QueryTarget, i64, i64), ExitCode> {
    let (from_ns, to_ns) = resolve_time_window(target_args, unix_now_ns()).map_err(|e| {
        eprintln!("error: {e:#}");
        ExitCode::from(EXIT_USAGE)
    })?;
    let target = resolve_query_target(target_args).map_err(|e| {
        eprintln!("error: {e:#}");
        ExitCode::from(EXIT_ERR)
    })?;
    Ok((target, from_ns, to_ns))
}

fn render_and_finish(res: &ExecutedQuery, fmt: OutputFormat) -> ExitCode {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    finish_stdout(
        render_query_result(res, fmt, &mut stdout, &mut stderr),
        exit_code_for_rows(res.rows.len()),
    )
}

fn run_single_sql(sql: &str, target_args: &QueryTargetArgs) -> ExitCode {
    match resolve_target_and_window(target_args) {
        Ok((target, from_ns, to_ns)) => run_resolved_sql(&target, sql, from_ns, to_ns, target_args),
        Err(code) => code,
    }
}

fn run_resolved_sql(
    target: &QueryTarget,
    sql: &str,
    from_ns: i64,
    to_ns: i64,
    target_args: &QueryTargetArgs,
) -> ExitCode {
    let fmt = target_args.output_format();
    if target_args.explain {
        return match explain_query(target, sql, from_ns, to_ns) {
            Ok(exp) => {
                let mut stdout = std::io::stdout().lock();
                finish_stdout(
                    render_explain(&exp, fmt, &mut stdout),
                    ExitCode::from(EXIT_OK),
                )
            }
            Err(e) => {
                eprintln!("error: {e:#}");
                ExitCode::from(EXIT_ERR)
            }
        };
    }
    match execute_query(target, sql, from_ns, to_ns) {
        Ok(res) => render_and_finish(&res, fmt),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(EXIT_ERR)
        }
    }
}

fn run_follow_sql(sql: &str, target_args: &QueryTargetArgs) -> ExitCode {
    let (target, from_ns, _) = match resolve_target_and_window(target_args) {
        Ok(v) => v,
        Err(code) => return code,
    };
    let fmt = target_args.output_format();
    let mut columns = Vec::new();
    let mut row_count = 0usize;

    let res = follow_query(&target, sql, from_ns, |ev| {
        let mut stdout = std::io::stdout().lock();
        match ev {
            FollowStreamEvent::Meta(meta) => {
                columns.clone_from(&meta.columns);
                if matches!(fmt, OutputFormat::Ndjson) {
                    let hdr = CliNdjsonHeader {
                        schema_version: SCHEMA_VERSION,
                        kind: "header",
                        engine: &meta.engine,
                        table: &meta.physical_table,
                        columns: &meta.columns,
                        window: meta.window.as_ref().map(WindowRfc3339::from),
                        rows_read: 0,
                        truncated: false,
                    };
                    serde_json::to_writer(&mut stdout, &hdr)?;
                    stdout.write_all(b"\n")?;
                    stdout.flush()?;
                }
            }
            FollowStreamEvent::Row(values) => {
                row_count += 1;
                match fmt {
                    OutputFormat::Ndjson | OutputFormat::Json => {
                        let line = CliNdjsonRow {
                            schema_version: SCHEMA_VERSION,
                            kind: "row",
                            row: row_to_object(&columns, &values),
                        };
                        serde_json::to_writer(&mut stdout, &line)?;
                        stdout.write_all(b"\n")?;
                    }
                    OutputFormat::Tsv => {
                        let cells: Vec<String> = columns
                            .iter()
                            .enumerate()
                            .map(|(i, c)| {
                                let v = values.get(i).unwrap_or(&serde_json::Value::Null);
                                format_cell(&c.ty, v).replace(['\t', '\n', '\r'], " ")
                            })
                            .collect();
                        writeln!(stdout, "{}", cells.join("\t"))?;
                    }
                    OutputFormat::Table => {
                        let cells: Vec<String> = columns
                            .iter()
                            .enumerate()
                            .map(|(i, c)| {
                                let v = values.get(i).unwrap_or(&serde_json::Value::Null);
                                format_cell(&c.ty, v).replace(['\n', '\r'], " ")
                            })
                            .collect();
                        writeln!(stdout, "{}", cells.join("  "))?;
                    }
                }
                stdout.flush()?;
            }
        }
        Ok(true)
    });

    match res {
        Ok(()) => {
            if row_count == 0 {
                ExitCode::from(EXIT_EMPTY)
            } else {
                ExitCode::from(EXIT_OK)
            }
        }
        Err(e) if crate::cli::is_broken_pipe(&e) => ExitCode::from(EXIT_OK),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(EXIT_ERR)
        }
    }
}
