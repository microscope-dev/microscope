//! `microscope sql schema` subcommand.

use std::{collections::BTreeMap, io::Write, process::ExitCode};

use anyhow::Result;
use clap::Args;
use microscope_sql::{TableName, catalog};
use microscope_telemetry::normalizer::unix_now_ns;

use super::super::{
    EXIT_OK, EXIT_USAGE, ExecutedQuery, OutputFormat, QueryTargetArgs, execute_query,
    explain_query, render_explain, resolve_query_target, resolve_time_window, row_to_object,
    sql_quote,
};
use super::finish_stdout;

const SCHEMA_EXAMPLES: &str = "\
Examples:
  microscope sql schema
  microscope sql schema logs
  microscope sql schema spans --json";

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

/// Structured output for `microscope sql schema` (`schemas/schema-output.schema.json`).
pub type SchemaOutput = catalog::SchemaOutput<BTreeMap<String, serde_json::Value>>;

pub fn schema_output(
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

pub fn attributes_sql(filter_table: Option<TableName>) -> String {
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
    if args.target.visual.is_some() || args.target.selection_json || args.target.select.is_some() {
        eprintln!(
            "error: `microscope sql schema` does not support --visual, --selection-json, or --select"
        );
        return ExitCode::from(EXIT_USAGE);
    }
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
