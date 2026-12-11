//! Implementations of the 7 telemetry CLI query commands:
//! `sql`, `logs`, `traces`, `trace`, `metrics`, `events`, and `schema`.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{Read as _, Write},
    path::Path,
    process::ExitCode,
};

use anyhow::Result;
use clap::Args;
use microscope_agent::telemetry::normalizer::unix_now_ns;
use microscope_sql::{
    CATALOG_QUERIES, Severity, TableName,
    catalog::{FUNCTIONS, TABLES},
};
use serde::Serialize;

use super::uds_server::SCHEMA_VERSION;
use super::{
    CliNdjsonHeader, CliNdjsonRow, EXIT_EMPTY, EXIT_ERR, EXIT_OK, EXIT_USAGE, ExecutedQuery,
    FollowStreamEvent, OutputFormat, QueryTargetArgs, WindowRfc3339, execute_query,
    exit_code_for_rows, explain_query, follow_query, format_cell, format_duration_human,
    format_rfc3339_ns, render_explain, render_query_result, resolve_query_target,
    resolve_time_window, row_to_object, sql_quote, validate_field_expr,
};

const SQL_EXAMPLES: &str = "\
Examples:
  microscope sql \"SELECT service, count(*) AS n FROM logs WHERE severity >= 'error' GROUP BY service\"
  microscope sql --run \"SELECT name, quantile(0.99, duration) AS p99 FROM spans GROUP BY name\"
  microscope sql - < query.sql
  microscope sql --explain \"SELECT * FROM logs LIMIT 10\"";

const LOGS_EXAMPLES: &str = "\
Examples:
  microscope logs --run --level error --since 15m
  microscope logs -s checkout --grep 'connection refused'
  microscope logs --run -f
  microscope logs --run --fields pod,trace_id --format json";

const TRACES_EXAMPLES: &str = "\
Examples:
  microscope traces --run --errors
  microscope traces -s checkout --slow --since 30m
  microscope traces --run --fields status_message --format table";

const TRACE_EXAMPLES: &str = "\
Examples:
  microscope trace --run 4bf92f3577b34da6a3ce929d0e0e4736
  microscope trace 4bf92f3577b34da6a3ce929d0e0e4736 --format json
  microscope trace --run 4bf92f3577b34da6a3ce929d0e0e4736 --explain";

const METRICS_EXAMPLES: &str = "\
Examples:
  microscope metrics --run
  microscope metrics --run http_requests_total --by code
  microscope metrics --run process_cpu_seconds_total --since 15m";

const EVENTS_EXAMPLES: &str = "\
Examples:
  microscope events --run
  microscope events --kind oom_kill --since 24h
  microscope events --run --kind container_restart --format json";

const SCHEMA_EXAMPLES: &str = "\
Examples:
  microscope schema
  microscope schema logs
  microscope schema spans --run --format json";

/// Run any Microscope SQL query (reads stdin when given `-`).
#[derive(Args, Clone, Debug)]
#[command(after_help = SQL_EXAMPLES)]
pub struct SqlArgs {
    /// Microscope SQL query string, or `-` to read from stdin.
    #[arg(value_name = "QUERY|-")]
    pub query: String,

    #[command(flatten)]
    pub target: QueryTargetArgs,
}

/// Query or follow structured logs.
#[derive(Args, Clone, Debug)]
#[command(after_help = LOGS_EXAMPLES)]
pub struct LogsArgs {
    /// Filter by service name.
    #[arg(short = 's', long, value_name = "SERVICE")]
    pub service: Option<String>,

    /// Case-insensitive token search over log body (`search(body, ...)`).
    #[arg(long, value_name = "WORDS")]
    pub grep: Option<String>,

    /// Minimum severity level (`trace`, `debug`, `info`, `warn`, `error`, `fatal`).
    #[arg(long, value_name = "LEVEL")]
    pub level: Option<String>,

    /// Follow live logs as they arrive (streams over UDS or `/api/query/sql/follow`).
    #[arg(short = 'f', long)]
    pub follow: bool,

    /// Maximum rows to return (non-follow mode).
    #[arg(long, default_value_t = 200)]
    pub limit: u64,

    #[command(flatten)]
    pub target: QueryTargetArgs,
}

/// Query slow or failing trace spans.
#[derive(Args, Clone, Debug)]
#[command(after_help = TRACES_EXAMPLES)]
pub struct TracesArgs {
    /// Filter by service name.
    #[arg(short = 's', long, value_name = "SERVICE")]
    pub service: Option<String>,

    /// Sort by duration descending and show slowest spans.
    #[arg(long)]
    pub slow: bool,

    /// Only return spans with `status = 'error'`.
    #[arg(long)]
    pub errors: bool,

    /// Maximum spans to return.
    #[arg(long, default_value_t = 50)]
    pub limit: u64,

    #[command(flatten)]
    pub target: QueryTargetArgs,
}

/// Show a full distributed trace: span tree, correlated logs, and matching profile samples.
#[derive(Args, Clone, Debug)]
#[command(after_help = TRACE_EXAMPLES)]
pub struct TraceArgs {
    /// 32-character hex trace ID.
    #[arg(value_name = "TRACE_ID")]
    pub trace_id: String,

    #[command(flatten)]
    pub target: QueryTargetArgs,
}

/// List available metric series or inspect values/rates of a specific metric.
#[derive(Args, Clone, Debug)]
#[command(after_help = METRICS_EXAMPLES)]
pub struct MetricsArgs {
    /// Metric name to inspect (omit to list discovered metric series).
    #[arg(value_name = "NAME")]
    pub name: Option<String>,

    /// Filter by service name.
    #[arg(short = 's', long, value_name = "SERVICE")]
    pub service: Option<String>,

    /// Label key to group by (e.g. `code`, `method`, `host`).
    #[arg(long, value_name = "LABEL")]
    pub by: Option<String>,

    /// Time bucket interval when querying a metric (default `1 minute`).
    #[arg(long, value_name = "INTERVAL", default_value = "1 minute")]
    pub bucket: String,

    /// Maximum rows to return.
    #[arg(long, default_value_t = 100)]
    pub limit: u64,

    #[command(flatten)]
    pub target: QueryTargetArgs,
}

/// Query system, kernel, process-lifecycle, and Kubernetes events.
#[derive(Args, Clone, Debug)]
#[command(after_help = EVENTS_EXAMPLES)]
pub struct EventsArgs {
    /// Event kind filter (e.g. `oom`, `oom_kill`, `crash`, `process_exec`, `container_restart`, `k8s_event`).
    #[arg(long, value_name = "KIND")]
    pub kind: Option<String>,

    /// Filter by service name.
    #[arg(short = 's', long, value_name = "SERVICE")]
    pub service: Option<String>,

    /// Maximum events to return.
    #[arg(long, default_value_t = 100)]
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
    let sql = if args.query == "-" {
        let mut buf = String::new();
        if let Err(e) = std::io::stdin().read_to_string(&mut buf) {
            eprintln!("error: failed to read SQL from stdin: {e}");
            return ExitCode::from(EXIT_ERR);
        }
        buf
    } else {
        args.query.clone()
    };
    if sql.trim().is_empty() {
        eprintln!("error: SQL query is empty");
        return ExitCode::from(EXIT_USAGE);
    }
    run_single_sql(&sql, &args.target)
}

/// Builds the Microscope SQL query for `microscope logs`.
pub fn build_logs_sql(args: &LogsArgs) -> Result<String> {
    let mut cols: Vec<String> = vec![
        "ts".to_owned(),
        "service".to_owned(),
        "severity".to_owned(),
        "body".to_owned(),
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
        select_cols.push("avg(value) AS avg_value".to_owned());
        select_cols.push("last(value) AS last_value".to_owned());
        select_cols.push("count(*) AS samples".to_owned());
        for f in &args.target.fields {
            let valid = validate_field_expr(f)?;
            if !select_cols.contains(&valid) {
                select_cols.push(valid.clone());
                group_cols.push(valid);
            }
        }
        Ok(format!(
            "SELECT {} FROM metrics WHERE {} GROUP BY {} ORDER BY t ASC LIMIT {}",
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

/// Runs `microscope metrics`.
#[must_use]
pub fn run_metrics(args: &MetricsArgs) -> ExitCode {
    let sql = match build_metrics_sql(args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    run_single_sql(&sql, &args.target)
}

/// Builds the Microscope SQL query for `microscope events`.
pub fn build_events_sql(args: &EventsArgs) -> Result<String> {
    let mut cols: Vec<String> = vec![
        "ts".to_owned(),
        "event".to_owned(),
        "service".to_owned(),
        "severity".to_owned(),
        "body".to_owned(),
    ];
    for f in &args.target.fields {
        let valid = validate_field_expr(f)?;
        if !cols.contains(&valid) {
            cols.push(valid);
        }
    }
    let mut conds: Vec<String> = Vec::new();
    if let Some(kind) = &args.kind {
        let lower = kind.to_ascii_lowercase();
        let normalized = match lower.as_str() {
            "oom" => "oom_kill",
            other => other,
        };
        conds.push(format!("event = {}", sql_quote(normalized)));
    } else {
        conds.push("event != ''".to_owned());
    }
    if let Some(svc) = &args.service {
        conds.push(format!("service = {}", sql_quote(svc)));
    }
    Ok(format!(
        "SELECT {} FROM logs WHERE {} ORDER BY ts DESC LIMIT {}",
        cols.join(", "),
        conds.join(" AND "),
        args.limit.max(1)
    ))
}

/// Runs `microscope events`.
#[must_use]
pub fn run_events(args: &EventsArgs) -> ExitCode {
    let sql = match build_events_sql(args) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    run_single_sql(&sql, &args.target)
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
}

#[derive(Debug, Clone, Serialize)]
pub struct TraceProfileSample {
    pub function: String,
    pub samples: u64,
    pub weight: u64,
    pub tid: u32,
}

/// Runs `microscope trace <TRACE_ID>`.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn run_trace(args: &TraceArgs) -> ExitCode {
    let tid_clean = args.trace_id.trim();
    if tid_clean.len() != 32 || !tid_clean.bytes().all(|b| b.is_ascii_hexdigit()) {
        eprintln!("error: trace_id must be a 32-character hex string, got '{tid_clean}'");
        return ExitCode::from(EXIT_USAGE);
    }

    let spans_sql = format!(
        "SELECT ts, duration, service, name, status, status_message, span_id, parent_id, pid, tid \
         FROM spans WHERE trace_id = {} ORDER BY ts ASC LIMIT 1000",
        sql_quote(tid_clean)
    );
    let logs_sql = format!(
        "SELECT ts, service, severity, span_id, body \
         FROM logs WHERE trace_id = {} ORDER BY ts ASC LIMIT 1000",
        sql_quote(tid_clean)
    );

    let now_ns = unix_now_ns();
    // Default trace lookup window to 24h when user didn't pass --since/--from.
    let mut target_args = args.target.clone();
    if target_args.since.is_none() && target_args.from.is_none() && target_args.to.is_none() {
        target_args.since = Some("24h".to_owned());
    }
    let (from_ns, to_ns) = match resolve_time_window(&target_args, now_ns) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let target = match resolve_query_target(&target_args) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_ERR);
        }
    };
    let fmt = OutputFormat::resolve(args.target.format);

    if args.target.explain {
        match explain_query(&target, &spans_sql, from_ns, to_ns) {
            Ok(exp) => {
                let mut stdout = std::io::stdout().lock();
                if let Err(e) = render_explain(&exp, fmt, &mut stdout) {
                    eprintln!("error: {e:#}");
                    return ExitCode::from(EXIT_ERR);
                }
                return ExitCode::from(EXIT_OK);
            }
            Err(e) => {
                eprintln!("error: {e:#}");
                return ExitCode::from(EXIT_ERR);
            }
        }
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

    let profile_samples = target
        .local_run_dir()
        .map(|dir| correlate_profile_samples(dir, &span_nodes))
        .unwrap_or_default();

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
        OutputFormat::Table | OutputFormat::Tsv => render_trace_text(&view, &mut stdout),
    };
    if let Err(e) = res {
        eprintln!("error: {e:#}");
        return ExitCode::from(EXIT_ERR);
    }

    if view.span_count == 0 && view.log_count == 0 {
        ExitCode::from(EXIT_EMPTY)
    } else {
        ExitCode::from(EXIT_OK)
    }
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
    let cap = &read.capture;

    // Collect trace time window and optional TIDs from spans.
    let mut min_ts = i64::MAX;
    let mut max_ts = i64::MIN;
    let mut tids = BTreeSet::new();
    for sp in spans {
        min_ts = min_ts.min(sp.ts_ns);
        max_ts = max_ts.max(sp.ts_ns.saturating_add(sp.duration_ns));
        if sp.tid > 0
            && let Ok(t) = u32::try_from(sp.tid)
        {
            tids.insert(t);
        }
    }

    // Aggregate top leaf functions from matching samples.
    let mut agg: BTreeMap<(u32, String), (u64, u64)> = BTreeMap::new();
    for range in &cap.sample_ranges {
        let t_idx = range.thread.get() as usize;
        let tid = cap.threads.get(t_idx).map_or(0, |t| t.tid.get());
        if !tids.is_empty() && !tids.contains(&tid) {
            continue;
        }
        let start = range.start.get() as usize;
        let count = range.count.get() as usize;
        let Some(samples) = cap.samples.get(start..start.saturating_add(count)) else {
            continue;
        };
        for sample in samples {
            let st = sample.time.get();
            if st < min_ts || st > max_ts {
                continue;
            }
            let stack_idx = sample.stack.get() as usize;
            let leaf_name = cap
                .stacks
                .get(stack_idx)
                .and_then(|st_rec| {
                    let frame_idx = st_rec.frame.get() as usize;
                    cap.frame_symbols
                        .get(frame_idx)
                        .and_then(|range| cap.lines.get(range.start.get() as usize))
                        .and_then(|line| cap.functions.get(line.function.get() as usize))
                        .map(|f| cap.string(f.name.get()))
                })
                .filter(|s| !s.is_empty())
                .unwrap_or("<unknown>")
                .to_owned();
            let entry = agg.entry((tid, leaf_name)).or_insert((0, 0));
            entry.0 = entry.0.saturating_add(1);
            entry.1 = entry.1.saturating_add(sample.weight.get());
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

fn render_trace_text<W: Write>(view: &TraceViewOutput, out: &mut W) -> Result<()> {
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
    if !view.profile_samples.is_empty() {
        writeln!(out, "\nProfile samples:")?;
        for s in &view.profile_samples {
            writeln!(
                out,
                "  tid={}  samples={}  weight={}  {}",
                s.tid, s.samples, s.weight, s.function
            )?;
        }
    }
    Ok(())
}

/// Structured output for `microscope schema` (`schemas/schema-output.schema.json`).
#[derive(Debug, Serialize)]
pub struct SchemaOutput {
    pub schema_version: u32,
    pub tables: Vec<SchemaTableJson>,
    pub functions: Vec<SchemaFunctionJson>,
    pub examples: Vec<SchemaExampleJson>,
    pub live_attributes: Vec<BTreeMap<String, serde_json::Value>>,
}

#[derive(Debug, Serialize)]
pub struct SchemaTableJson {
    pub name: String,
    pub summary: String,
    pub has_ts: bool,
    pub columns: Vec<SchemaColumnJson>,
}

#[derive(Debug, Serialize)]
pub struct SchemaColumnJson {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    pub raw_only: bool,
    pub description: String,
}

#[derive(Debug, Serialize)]
pub struct SchemaFunctionJson {
    pub name: String,
    pub is_aggregate: bool,
    pub signature: String,
    pub description: String,
}

#[derive(Debug, Serialize)]
pub struct SchemaExampleJson {
    pub id: u8,
    pub title: String,
    pub sql: String,
}

/// Runs `microscope schema [TABLE]`.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn run_schema(args: &SchemaArgs) -> ExitCode {
    let filter_table: Option<TableName> = match &args.table {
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

    let tables: Vec<SchemaTableJson> = TABLES
        .iter()
        .filter(|t| filter_table.is_none_or(|ft| t.name == ft))
        .map(|t| SchemaTableJson {
            name: t.name.as_str().to_owned(),
            summary: t.summary.to_owned(),
            has_ts: t.has_ts,
            columns: t
                .columns
                .iter()
                .map(|c| SchemaColumnJson {
                    name: c.name.to_owned(),
                    ty: c.ty.as_str().to_owned(),
                    raw_only: c.raw_only,
                    description: c.description.to_owned(),
                })
                .collect(),
        })
        .collect();

    let functions: Vec<SchemaFunctionJson> = FUNCTIONS
        .iter()
        .map(|f| SchemaFunctionJson {
            name: f.name.to_owned(),
            is_aggregate: f.is_aggregate,
            signature: f.signature.to_owned(),
            description: f.description.to_owned(),
        })
        .collect();

    let examples: Vec<SchemaExampleJson> = CATALOG_QUERIES
        .iter()
        .filter(|q| filter_table.is_none_or(|ft| q.sql.to_ascii_lowercase().contains(ft.as_str())))
        .map(|q| SchemaExampleJson {
            id: q.id,
            title: q.title.to_owned(),
            sql: q.sql.to_owned(),
        })
        .collect();

    // Best-effort live attribute discovery if a target is available.
    let attr_sql = match filter_table {
        Some(TableName::Logs | TableName::Spans | TableName::Metrics | TableName::Histograms) => {
            let sig = filter_table.map_or("logs", TableName::as_str);
            format!(
                "SELECT signal, scope, key, count, examples FROM attributes WHERE signal = {} ORDER BY count DESC LIMIT 30",
                sql_quote(sig)
            )
        }
        _ => "SELECT signal, scope, key, count, examples FROM attributes ORDER BY count DESC LIMIT 30".to_owned(),
    };

    if args.target.explain {
        let now_ns = unix_now_ns();
        let (from_ns, to_ns) = resolve_time_window(&args.target, now_ns)
            .unwrap_or_else(|_| (now_ns.saturating_sub(3600 * 1_000_000_000), now_ns));
        if let Ok(target) = resolve_query_target(&args.target)
            && let Ok(exp) = explain_query(&target, &attr_sql, from_ns, to_ns)
        {
            let fmt = OutputFormat::resolve(args.target.format);
            let mut stdout = std::io::stdout().lock();
            if let Err(e) = render_explain(&exp, fmt, &mut stdout) {
                eprintln!("error: {e:#}");
                return ExitCode::from(EXIT_ERR);
            }
            return ExitCode::from(EXIT_OK);
        }
        println!("sql: {attr_sql}");
        return ExitCode::from(EXIT_OK);
    }

    let mut live_attributes = Vec::new();
    if let Ok(target) = resolve_query_target(&args.target) {
        let now_ns = unix_now_ns();
        if let Ok((from_ns, to_ns)) = resolve_time_window(&args.target, now_ns)
            && let Ok(res) = execute_query(&target, &attr_sql, from_ns, to_ns)
        {
            live_attributes = res
                .rows
                .iter()
                .map(|r| row_to_object(&res.columns, r))
                .collect();
        }
    }

    let payload = SchemaOutput {
        schema_version: SCHEMA_VERSION,
        tables,
        functions,
        examples,
        live_attributes,
    };

    let fmt = OutputFormat::resolve(args.target.format);
    let mut stdout = std::io::stdout().lock();
    let res = match fmt {
        OutputFormat::Json | OutputFormat::Ndjson => {
            serde_json::to_writer_pretty(&mut stdout, &payload)
                .map_err(anyhow::Error::from)
                .and_then(|()| stdout.write_all(b"\n").map_err(anyhow::Error::from))
        }
        OutputFormat::Table | OutputFormat::Tsv => render_schema_text(&payload, &mut stdout),
    };
    if let Err(e) = res {
        eprintln!("error: {e:#}");
        return ExitCode::from(EXIT_ERR);
    }
    ExitCode::from(EXIT_OK)
}

fn render_schema_text<W: Write>(schema: &SchemaOutput, out: &mut W) -> Result<()> {
    for t in &schema.tables {
        writeln!(out, "TABLE {} — {}", t.name, t.summary)?;
        for c in &t.columns {
            let note = if c.raw_only { " [raw only]" } else { "" };
            writeln!(
                out,
                "  {:<18} {:<20} {}{}",
                c.name, c.ty, c.description, note
            )?;
        }
        writeln!(out)?;
    }
    writeln!(out, "FUNCTIONS:")?;
    for f in &schema.functions {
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

fn run_single_sql(sql: &str, target_args: &QueryTargetArgs) -> ExitCode {
    let now_ns = unix_now_ns();
    let (from_ns, to_ns) = match resolve_time_window(target_args, now_ns) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let target = match resolve_query_target(target_args) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_ERR);
        }
    };
    let fmt = OutputFormat::resolve(target_args.format);

    if target_args.explain {
        match explain_query(&target, sql, from_ns, to_ns) {
            Ok(exp) => {
                let mut stdout = std::io::stdout().lock();
                if let Err(e) = render_explain(&exp, fmt, &mut stdout) {
                    eprintln!("error: {e:#}");
                    return ExitCode::from(EXIT_ERR);
                }
                return ExitCode::from(EXIT_OK);
            }
            Err(e) => {
                eprintln!("error: {e:#}");
                return ExitCode::from(EXIT_ERR);
            }
        }
    }

    match execute_query(&target, sql, from_ns, to_ns) {
        Ok(res) => {
            let count = res.rows.len();
            let mut stdout = std::io::stdout().lock();
            let mut stderr = std::io::stderr().lock();
            if let Err(e) = render_query_result(&res, fmt, &mut stdout, &mut stderr) {
                if crate::cli::is_broken_pipe(&e) {
                    return ExitCode::from(EXIT_OK);
                }
                eprintln!("error: {e:#}");
                return ExitCode::from(EXIT_ERR);
            }
            exit_code_for_rows(count)
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(EXIT_ERR)
        }
    }
}

fn run_follow_sql(sql: &str, target_args: &QueryTargetArgs) -> ExitCode {
    let now_ns = unix_now_ns();
    let (from_ns, _) = match resolve_time_window(target_args, now_ns) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let target = match resolve_query_target(target_args) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_ERR);
        }
    };
    let fmt = OutputFormat::resolve(target_args.format);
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
