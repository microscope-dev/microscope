//! The telemetry query commands: `sql`, `logs`, `traces`, `metrics`, and
//! `schema`.

mod dashboard;
mod logs;
mod metrics;
mod schema;
mod sql;
mod traces;

use std::{io::Write, process::ExitCode};

use anyhow::Result;
use microscope_telemetry::normalizer::unix_now_ns;

use super::uds_server::SCHEMA_VERSION;
use super::{
    CliNdjsonHeader, CliNdjsonRow, EXIT_EMPTY, EXIT_ERR, EXIT_OK, EXIT_USAGE, ExecutedQuery,
    FollowStreamEvent, OutputFormat, QueryTarget, QueryTargetArgs, WindowRfc3339, execute_query,
    exit_code_for_rows, explain_query, follow_query, format_cell, render_explain,
    render_query_result, resolve_query_target, resolve_time_window, row_to_object,
};

#[cfg(test)]
pub(crate) use super::format::render_trace_text;
pub use dashboard::{DashboardArgs, DashboardCommand, DashboardListArgs, run_dashboard};
pub use logs::{LogsArgs, build_logs_sql, run_logs};
#[cfg(test)]
pub(crate) use metrics::detect_histogram_series;
pub use metrics::{MetricsArgs, build_histograms_sql, build_metrics_sql, run_metrics};
pub use schema::{SchemaArgs, SchemaOutput, run_schema};
pub(crate) use schema::{attributes_sql, schema_output};
pub use sql::{SqlArgs, SqlCommand, run_sql};
pub use traces::{
    TraceProfileSample, TraceSpanException, TraceSpanNode, TraceViewOutput, TracesArgs,
    build_traces_sql, run_traces,
};
#[cfg(test)]
pub(crate) use traces::{
    accumulate_flame_samples, build_remote_flame_request, correlate_capture_samples,
    finalize_remote_samples, remote_trace_groups,
};

pub(super) fn finish_stdout(res: Result<()>, ok_code: ExitCode) -> ExitCode {
    match res {
        Ok(()) => ok_code,
        Err(e) if crate::cli::is_broken_pipe(&e) => ExitCode::from(EXIT_OK),
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(EXIT_ERR)
        }
    }
}

pub(super) fn resolve_target_and_window(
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

pub(super) fn render_and_finish(res: &ExecutedQuery, fmt: OutputFormat) -> ExitCode {
    let mut stdout = std::io::stdout().lock();
    let mut stderr = std::io::stderr().lock();
    finish_stdout(
        render_query_result(res, fmt, &mut stdout, &mut stderr),
        exit_code_for_rows(res.rows.len()),
    )
}

pub(super) fn run_single_sql(sql: &str, target_args: &QueryTargetArgs) -> ExitCode {
    match resolve_target_and_window(target_args) {
        Ok((target, from_ns, to_ns)) => run_resolved_sql(&target, sql, from_ns, to_ns, target_args),
        Err(code) => code,
    }
}

pub(super) fn run_resolved_sql(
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
        Ok(res) => {
            if target_args.visual.is_some() || target_args.selection_json {
                match super::visual::handle_sql_visual_or_selection(
                    target,
                    (from_ns, to_ns),
                    &res,
                    target_args,
                ) {
                    Ok(Some(code)) => return code,
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("error: {e:#}");
                        return ExitCode::from(EXIT_ERR);
                    }
                }
            }
            render_and_finish(&res, fmt)
        }
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(EXIT_ERR)
        }
    }
}

pub(super) fn run_follow_sql(sql: &str, target_args: &QueryTargetArgs) -> ExitCode {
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
