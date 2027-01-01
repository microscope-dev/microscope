//! `microscope logs` subcommand.

use std::process::ExitCode;

use anyhow::Result;
use clap::Args;
use microscope_sql::Severity;

use super::super::{
    EXIT_ERR, EXIT_USAGE, QueryTargetArgs, execute_query, sql_quote, validate_field_expr,
};
use super::{render_and_finish, resolve_target_and_window, run_follow_sql, run_single_sql};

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
    if let Some(mode) = args.target.visual
        && !args.target.explain
        && let Err(code) = super::super::visual::require_visual_or_exit(mode)
    {
        return code;
    }
    if (args.target.visual.is_some() || args.target.selection_json) && !args.target.explain {
        let mut vis_args = args.clone();
        for extra in ["trace_id", "span_id"] {
            if !vis_args.target.fields.iter().any(|f| f == extra) {
                vis_args.target.fields.push(extra.to_owned());
            }
        }
        let sql = match build_logs_sql(&vis_args) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error: {e:#}");
                return ExitCode::from(EXIT_USAGE);
            }
        };
        let (target, from_ns, to_ns) = match resolve_target_and_window(&args.target) {
            Ok(v) => v,
            Err(code) => return code,
        };
        if args.follow && matches!(target, super::super::QueryTarget::LocalDuckDb { .. }) {
            eprintln!(
                "error: cannot follow a finished local run (no live query.sock); omit -f to query it"
            );
            return ExitCode::from(EXIT_ERR);
        }
        let res = match execute_query(&target, &sql, from_ns, to_ns) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("error: {e:#}");
                return ExitCode::from(EXIT_ERR);
            }
        };
        let follow_sql = args.follow.then_some(sql.as_str());
        match super::super::visual::handle_logs_visual_or_selection(
            &target,
            (from_ns, to_ns),
            &res,
            follow_sql,
            &args.target,
        ) {
            Ok(Some(code)) => return code,
            Ok(None) if args.follow => return run_follow_sql(&sql, &args.target),
            Ok(None) => return render_and_finish(&res, args.target.output_format()),
            Err(e) => {
                eprintln!("error: {e:#}");
                return ExitCode::from(EXIT_ERR);
            }
        }
    }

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
