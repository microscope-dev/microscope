//! `microscope sql` subcommand.

use std::{io::Read as _, process::ExitCode};

use clap::{Args, Subcommand};

use super::super::{EXIT_ERR, EXIT_USAGE, QueryTargetArgs};
use super::{SchemaArgs, run_schema, run_single_sql};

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

/// Runs `microscope sql`.
#[must_use]
pub fn run_sql(args: &SqlArgs) -> ExitCode {
    if let Some(SqlCommand::Schema(schema_args)) = &args.subcommand {
        return run_schema(schema_args);
    }
    if let Some(mode) = args.target.visual
        && !args.target.explain
        && let Err(code) = super::super::visual::require_visual_or_exit(mode)
    {
        return code;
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
