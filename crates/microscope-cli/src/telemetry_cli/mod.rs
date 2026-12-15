//! Telemetry query CLI (`sql`, `logs`, `traces`, `metrics`, `schema`) and
//! local collection mode (`run`).

pub mod commands;
pub mod run_local;
#[cfg(test)]
mod tests;
pub mod uds_server;

use std::{
    collections::BTreeMap,
    io::{BufRead, BufReader, IsTerminal as _, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use clap::{Args, ValueEnum};
use microscope_agent::telemetry::normalizer::unix_now_ns;
use microscope_sql::{PlanOptions, TimeWindow, check, parse, plan};
use serde::{Deserialize, Serialize};

use crate::{
    cli::{
        auth::http_agent,
        cloud::{CONTROL_TIMEOUT, ca_file, resolve_project_id, signed_in},
        config::state_directory,
    },
    local_store::LocalStore,
};
use uds_server::{
    ColumnJson, SCHEMA_VERSION, SqlApiRequest, WindowJson, WireError, WireExplain, WireMeta,
    WireRow, value_to_json,
};

/// Exit code when query succeeded with >= 1 row.
pub const EXIT_OK: u8 = 0;
/// Exit code on runtime or query error.
pub const EXIT_ERR: u8 = 1;
/// Exit code on CLI usage error.
pub const EXIT_USAGE: u8 = 2;
/// Exit code when query succeeded with 0 rows.
pub const EXIT_EMPTY: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum OutputFormat {
    /// Aligned columns (default on a TTY).
    Table,
    /// Newline-delimited JSON with header line (default when piped).
    Ndjson,
    /// Tab-separated values with column header row.
    Tsv,
    /// Single JSON document with `schema_version: 1` and `rows` array.
    Json,
}

impl OutputFormat {
    #[must_use]
    pub fn resolve(explicit: Option<Self>) -> Self {
        explicit.unwrap_or_else(|| {
            if std::io::stdout().is_terminal() {
                Self::Table
            } else {
                Self::Ndjson
            }
        })
    }
}

/// Where a query reads, the time it covers, and how it prints. Shared by
/// every telemetry query command.
#[derive(Args, Clone, Debug, Default)]
pub struct QueryTargetArgs {
    /// Read this local run, by its id or its directory, instead of the
    /// latest `microscope run`.
    #[arg(
        long,
        value_name = "ID|DIR",
        conflicts_with_all = ["remote", "project", "org"],
        help_heading = "Source"
    )]
    pub run: Option<String>,

    /// Query the Microscope server you are signed in to, instead of a local run.
    #[arg(long, help_heading = "Source")]
    pub remote: bool,

    /// Query this project of the server, by name or numeric id. Implies --remote.
    #[arg(long, value_name = "PROJECT", help_heading = "Source")]
    pub project: Option<String>,

    /// Query this organization of the server, by name or numeric id. Implies --remote.
    #[arg(long, value_name = "ORG", help_heading = "Source")]
    pub org: Option<String>,

    /// Look back this far, such as 15m, 1h, or 1d12h. By default all of a
    /// local run, and 1h of the server.
    #[arg(
        long,
        value_name = "DURATION",
        conflicts_with_all = ["from", "to"],
        help_heading = "Time"
    )]
    pub since: Option<String>,

    /// Start of the window, as RFC 3339 (2026-12-11T12:00:00Z) or Unix nanoseconds.
    #[arg(long, value_name = "TIME", help_heading = "Time")]
    pub from: Option<String>,

    /// End of the window, as RFC 3339 or Unix nanoseconds. Now by default.
    #[arg(long, value_name = "TIME", help_heading = "Time")]
    pub to: Option<String>,

    /// Output format: `table` on a terminal and `ndjson` in a pipe by default.
    #[arg(long, value_enum, help_heading = "Output")]
    pub format: Option<OutputFormat>,

    /// Print one JSON document, as `--format json`.
    #[arg(long, conflicts_with = "format", help_heading = "Output")]
    pub json: bool,

    /// More columns to print, separated by commas.
    #[arg(
        long,
        value_name = "COLUMNS",
        value_delimiter = ',',
        help_heading = "Output"
    )]
    pub fields: Vec<String>,

    /// Print the SQL the command runs and its plan, without running it.
    #[arg(long, help_heading = "Output")]
    pub explain: bool,
}

impl QueryTargetArgs {
    #[must_use]
    pub fn output_format(&self) -> OutputFormat {
        if self.json {
            OutputFormat::Json
        } else {
            OutputFormat::resolve(self.format)
        }
    }

    const fn is_remote(&self) -> bool {
        self.remote || self.project.is_some() || self.org.is_some()
    }
}

/// Resolved execution target for telemetry queries.
#[derive(Debug, Clone)]
pub enum QueryTarget {
    /// Live local `microscope run` process serving HTTP-over-UDS.
    LocalUds {
        run_dir: PathBuf,
        sock_path: PathBuf,
        run_id: String,
    },
    /// Finished local run opened read-only via `DuckDB`.
    LocalDuckDb {
        run_dir: PathBuf,
        db_path: PathBuf,
        run_id: String,
    },
    /// Remote `services` HTTP API.
    Remote {
        server: String,
        token: String,
        ca_file: Option<PathBuf>,
        org: Option<String>,
        project: Option<i64>,
    },
}

impl QueryTarget {
    /// Returns the local run directory when targeting a local run.
    #[must_use]
    pub fn local_run_dir(&self) -> Option<&Path> {
        match self {
            Self::LocalUds { run_dir, .. } | Self::LocalDuckDb { run_dir, .. } => Some(run_dir),
            Self::Remote { .. } => None,
        }
    }
}

/// Directory storing local runs: `$XDG_STATE_HOME/microscope/runs`.
pub fn runs_root_dir() -> Result<PathBuf> {
    let base = state_directory()
        .context("cannot determine XDG state directory (neither XDG_STATE_HOME nor HOME is set)")?;
    Ok(base.join("runs"))
}

/// Finds the latest run directory under `$XDG_STATE_HOME/microscope/runs`.
#[must_use]
pub fn find_latest_run(runs_dir: &Path) -> Option<PathBuf> {
    let rd = std::fs::read_dir(runs_dir).ok()?;
    let mut best: Option<(std::time::SystemTime, String, PathBuf)> = None;
    for entry in rd.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        if !path.join("telemetry.duckdb").exists() && !path.join("query.sock").exists() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let name = entry.file_name().to_string_lossy().into_owned();
        let better = match &best {
            None => true,
            Some((bm, bn, _)) => (mtime, &name) > (*bm, bn),
        };
        if better {
            best = Some((mtime, name, path));
        }
    }
    best.map(|(_, _, p)| p)
}

/// The longest path a Unix socket address holds, without its NUL.
const MAX_SOCKET_PATH: usize = 107;

/// A path the kernel accepts for the socket at `path`, however long `path`
/// is: a longer one is named through its directory, held open for as long
/// as the returned file lives.
pub(crate) fn socket_address(path: &Path) -> std::io::Result<(PathBuf, Option<std::fs::File>)> {
    use std::os::fd::AsRawFd as _;

    if path.as_os_str().len() <= MAX_SOCKET_PATH {
        return Ok((path.to_path_buf(), None));
    }

    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok((path.to_path_buf(), None));
    };

    let directory = std::fs::File::open(parent)?;
    let short = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd())).join(name);
    Ok((short, Some(directory)))
}

/// Connects to the Unix socket at `path`, however long the path is.
pub(crate) fn connect_socket(path: &Path) -> std::io::Result<UnixStream> {
    let (address, _directory) = socket_address(path)?;
    UnixStream::connect(address)
}

pub(crate) fn target_for_run_dir(run_dir: PathBuf) -> Result<QueryTarget> {
    let run_id = run_dir
        .file_name()
        .map_or_else(|| "local".to_owned(), |n| n.to_string_lossy().into_owned());
    let sock_path = run_dir.join("query.sock");
    if sock_path.exists() && connect_socket(&sock_path).is_ok() {
        return Ok(QueryTarget::LocalUds {
            run_dir,
            sock_path,
            run_id,
        });
    }
    let db_path = run_dir.join("telemetry.duckdb");
    if db_path.is_file() {
        return Ok(QueryTarget::LocalDuckDb {
            run_dir,
            db_path,
            run_id,
        });
    }
    bail!(
        "run directory {} contains neither a live query.sock nor telemetry.duckdb",
        run_dir.display()
    );
}

/// The run a query reads: the one `--run` names, by directory or by id,
/// or the latest.
pub fn local_run_dir(run: Option<&str>) -> Result<PathBuf> {
    let Some(run) = run else {
        let root = runs_root_dir()?;
        return find_latest_run(&root).with_context(|| {
            format!(
                "no local run in {}: start one with `microscope run -- COMMAND`, or query the server with --remote",
                root.display()
            )
        });
    };

    let as_path = PathBuf::from(run);
    if as_path.is_dir() {
        return Ok(as_path);
    }

    // Only a bare id is looked up among the runs.
    if run.contains('/') {
        bail!("local run directory {run} does not exist");
    }

    let candidate = runs_root_dir()?.join(run);
    if candidate.is_dir() {
        return Ok(candidate);
    }

    bail!(
        "local run '{run}' not found: neither a directory nor a run in {}",
        candidate.parent().unwrap_or(&candidate).display()
    );
}

/// Resolves where a query reads: a local run unless the server is asked for.
pub fn resolve_query_target(args: &QueryTargetArgs) -> Result<QueryTarget> {
    if !args.is_remote() {
        return target_for_run_dir(local_run_dir(args.run.as_deref())?);
    }

    let (server, token) = signed_in()?;
    let ca_file = ca_file();
    let project = match args.project.as_deref() {
        Some(project) => {
            let agent = http_agent(CONTROL_TIMEOUT, ca_file.as_deref())?;
            let org_id = args.org.as_deref().and_then(|org| org.parse().ok());
            Some(resolve_project_id(
                &agent, &server, &token, org_id, project,
            )?)
        }
        None => None,
    };

    Ok(QueryTarget::Remote {
        server: server.to_string(),
        token,
        ca_file,
        org: args.org.clone(),
        project,
    })
}

/// Parses compound durations like `15m`, `1h`, `1d12h`, `2w3d4h5m6s`, `500ms`.
pub fn parse_compound_duration_ns(input: &str) -> Result<i64> {
    let s = input.trim();
    if s.is_empty() {
        bail!("empty duration");
    }
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut total_ns: i64 = 0;
    while i < bytes.len() {
        let start_num = i;
        while i < bytes.len() && bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start_num {
            bail!("invalid duration '{input}': expected digits before unit");
        }
        let num_str = s
            .get(start_num..i)
            .ok_or_else(|| anyhow::anyhow!("invalid duration '{input}'"))?;
        let val: i64 = num_str
            .parse()
            .with_context(|| format!("invalid number in duration '{input}'"))?;
        let start_unit = i;
        while i < bytes.len() && bytes.get(i).is_some_and(u8::is_ascii_alphabetic) {
            i += 1;
        }
        let unit = s
            .get(start_unit..i)
            .ok_or_else(|| anyhow::anyhow!("invalid unit in duration '{input}'"))?;
        let mult: i64 = match unit {
            "ns" => 1,
            "us" | "µs" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60 * 1_000_000_000,
            "h" => 3600 * 1_000_000_000,
            "d" => 86_400 * 1_000_000_000,
            "w" => 7 * 86_400 * 1_000_000_000,
            "" => bail!("missing unit in duration '{input}' (use s, m, h, d, w)"),
            other => bail!("unknown duration unit '{other}' in '{input}' (use ms, s, m, h, d, w)"),
        };
        let part = val
            .checked_mul(mult)
            .ok_or_else(|| anyhow::anyhow!("duration overflow in '{input}'"))?;
        total_ns = total_ns
            .checked_add(part)
            .ok_or_else(|| anyhow::anyhow!("duration overflow in '{input}'"))?;
    }
    if total_ns <= 0 {
        bail!("duration must be positive, got '{input}'");
    }
    Ok(total_ns)
}

/// Parses byte sizes like `2GB`, `512MB`, `100MiB`, `1024`.
pub fn parse_byte_size(input: &str) -> Result<u64> {
    let s = input.trim();
    if s.is_empty() {
        bail!("empty byte size");
    }
    let idx = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let num_part = s
        .get(..idx)
        .ok_or_else(|| anyhow::anyhow!("invalid byte size '{input}'"))?;
    let unit_part = s.get(idx..).unwrap_or("").trim().to_ascii_uppercase();
    let val: u64 = num_part
        .parse()
        .with_context(|| format!("invalid byte size '{input}'"))?;
    let mult: u64 = match unit_part.as_str() {
        "" | "B" => 1,
        "K" | "KB" => 1_000,
        "KI" | "KIB" => 1_024,
        "M" | "MB" => 1_000_000,
        "MI" | "MIB" => 1_024 * 1_024,
        "G" | "GB" => 1_000_000_000,
        "GI" | "GIB" => 1_024 * 1_024 * 1_024,
        "T" | "TB" => 1_000_000_000_000,
        "TI" | "TIB" => 1_024 * 1_024 * 1_024 * 1_024,
        other => bail!("unknown size unit '{other}' in '{input}'"),
    };
    val.checked_mul(mult)
        .ok_or_else(|| anyhow::anyhow!("byte size overflow in '{input}'"))
}

/// Converts civil date (UTC) to days since 1970-01-01 (Howard Hinnant's algorithm).
#[allow(clippy::cast_possible_wrap, clippy::cast_sign_loss)]
const fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400).cast_unsigned();
    let m = month as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + (day as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe.cast_signed() - 719_468
}

/// Converts days since 1970-01-01 back to `(year, month, day)`.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss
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
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

/// Formats Unix nanoseconds as RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SS.mmmZ`).
#[must_use]
pub fn format_rfc3339_ns(ns: i64) -> String {
    let secs = ns.div_euclid(1_000_000_000);
    let sub_ns = ns.rem_euclid(1_000_000_000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = sod / 3600;
    let min = (sod % 3600) / 60;
    let sec = sod % 60;
    let ms = sub_ns / 1_000_000;
    if ms == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{ms:03}Z")
    }
}

/// Parses RFC 3339 timestamps (or raw integer Unix nanoseconds) to Unix nanoseconds.
pub fn parse_rfc3339_ns(input: &str) -> Result<i64> {
    let s = input.trim();
    if let Ok(raw) = s.parse::<i64>() {
        return Ok(raw);
    }
    // Format: YYYY-MM-DD[T| ]HH:MM:SS[.frac](Z|+HH:MM|-HH:MM)
    let min_len = 20;
    if s.len() < min_len {
        bail!("invalid RFC 3339 timestamp '{input}'");
    }
    let year: i64 = s
        .get(0..4)
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid year in '{input}'"))?;
    let month: u32 = s
        .get(5..7)
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid month in '{input}'"))?;
    let day: u32 = s
        .get(8..10)
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid day in '{input}'"))?;
    let hour: i64 = s
        .get(11..13)
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid hour in '{input}'"))?;
    let min: i64 = s
        .get(14..16)
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid minute in '{input}'"))?;
    let sec: i64 = s
        .get(17..19)
        .and_then(|p| p.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("invalid second in '{input}'"))?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        bail!("out-of-range date/time component in '{input}'");
    }

    let mut rest = s.get(19..).unwrap_or("");
    let mut sub_ns: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits_end = after_dot
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(after_dot.len());
        let frac = after_dot.get(..digits_end).unwrap_or("");
        if !frac.is_empty() {
            let mut padded = String::with_capacity(9);
            for ch in frac.chars().take(9) {
                padded.push(ch);
            }
            while padded.len() < 9 {
                padded.push('0');
            }
            sub_ns = padded.parse().unwrap_or(0);
        }
        rest = after_dot.get(digits_end..).unwrap_or("");
    }

    let tz_offset_secs: i64 = if rest.eq_ignore_ascii_case("Z") {
        0
    } else if (rest.starts_with('+') || rest.starts_with('-')) && rest.len() == 6 {
        let sign = if rest.starts_with('-') { -1 } else { 1 };
        let th: i64 = rest
            .get(1..3)
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| anyhow::anyhow!("invalid tz hour in '{input}'"))?;
        let tm: i64 = rest
            .get(4..6)
            .and_then(|p| p.parse().ok())
            .ok_or_else(|| anyhow::anyhow!("invalid tz minute in '{input}'"))?;
        sign * (th * 3600 + tm * 60)
    } else {
        bail!("invalid timezone suffix '{rest}' in '{input}' (expected Z or +/-HH:MM)");
    };

    let days = days_from_civil(year, month, day);
    let total_secs = days
        .checked_mul(86_400)
        .and_then(|d| d.checked_add(hour * 3600 + min * 60 + sec))
        .and_then(|d| d.checked_sub(tz_offset_secs))
        .ok_or_else(|| anyhow::anyhow!("timestamp overflow in '{input}'"))?;
    total_secs
        .checked_mul(1_000_000_000)
        .and_then(|n| n.checked_add(sub_ns))
        .ok_or_else(|| anyhow::anyhow!("timestamp overflow in '{input}'"))
}

/// Resolves `--since` / `--from` / `--to` into `(from_ns, to_ns)`.
pub fn resolve_time_window(args: &QueryTargetArgs, now_ns: i64) -> Result<(i64, i64)> {
    if args.from.is_some() || args.to.is_some() {
        let to = match &args.to {
            Some(t) => parse_rfc3339_ns(t)?,
            None => now_ns,
        };
        let from = match &args.from {
            Some(f) => parse_rfc3339_ns(f)?,
            None => to.saturating_sub(3600 * 1_000_000_000),
        };
        if to < from {
            bail!("--to must be >= --from");
        }
        return Ok((from, to));
    }
    let dur_ns = match &args.since {
        Some(s) => parse_compound_duration_ns(s)?,
        // Recorded samples can predate the recorder, and a run can be reopened days later.
        None if !args.is_remote() => return Ok((0, now_ns)),
        None => 3600 * 1_000_000_000, // default 1h
    };
    Ok((now_ns.saturating_sub(dur_ns), now_ns))
}

/// Structured result returned from any query backend (local `DuckDB`, local UDS, or remote server).
#[derive(Debug, Clone)]
pub struct ExecutedQuery {
    pub engine: String,
    pub table: String,
    pub window: Option<WindowJson>,
    pub columns: Vec<ColumnJson>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub truncated: bool,
}

/// Structured explain response.
#[derive(Debug, Clone, Serialize)]
pub struct ExplainOutput {
    pub schema_version: u32,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub sql: String,
    pub engine: String,
    pub table: String,
    pub translated_sql: String,
    pub params: Vec<String>,
    pub estimated_rows: u64,
    pub window: Option<WindowJson>,
}

/// Runs a Microscope SQL query against the resolved target.
pub fn execute_query(
    target: &QueryTarget,
    sql: &str,
    from_ns: i64,
    to_ns: i64,
) -> Result<ExecutedQuery> {
    match target {
        QueryTarget::LocalDuckDb { db_path, .. } => {
            let store = LocalStore::open_read_only(db_path)?;
            let now_ns = unix_now_ns();
            let parsed = parse(sql).map_err(|e| anyhow::anyhow!("{e}"))?;
            let checked = check(parsed).map_err(|e| anyhow::anyhow!("{e}"))?;
            let table_name = checked.query.from.as_str().to_owned();
            let opts = PlanOptions {
                now_ns,
                window: Some(TimeWindow { from_ns, to_ns }),
                enforce_raw_retention: false,
            };
            let planned = plan(checked, opts).map_err(|e| anyhow::anyhow!("{e}"))?;
            let res = store.execute_plan(&planned)?;
            Ok(ExecutedQuery {
                engine: "duckdb".to_owned(),
                table: table_name,
                window: res.window.map(|w| WindowJson {
                    from_ns: w.from_ns,
                    to_ns: w.to_ns,
                }),
                columns: res
                    .columns
                    .into_iter()
                    .map(|c| ColumnJson {
                        name: c.name,
                        ty: c.ty.as_str().to_owned(),
                    })
                    .collect(),
                rows: res
                    .rows
                    .iter()
                    .map(|r| r.iter().map(value_to_json).collect())
                    .collect(),
                truncated: false,
            })
        }
        QueryTarget::LocalUds { sock_path, .. } => {
            let req = SqlApiRequest {
                sql: sql.to_owned(),
                org: None,
                project_id: None,
                from_ns: Some(from_ns),
                to_ns: Some(to_ns),
                explain: false,
            };
            uds_post_ndjson(sock_path, "/api/query/sql", &req)
        }
        QueryTarget::Remote {
            server,
            token,
            ca_file,
            org,
            project,
        } => {
            let req = SqlApiRequest {
                sql: sql.to_owned(),
                org: org.clone(),
                project_id: *project,
                from_ns: Some(from_ns),
                to_ns: Some(to_ns),
                explain: false,
            };
            remote_post_ndjson(server, token, ca_file.as_deref(), &req)
        }
    }
}

/// Explains a Microscope SQL query against the resolved target.
pub fn explain_query(
    target: &QueryTarget,
    sql: &str,
    from_ns: i64,
    to_ns: i64,
) -> Result<ExplainOutput> {
    match target {
        QueryTarget::LocalDuckDb { db_path, .. } => {
            let store = LocalStore::open_read_only(db_path)?;
            let now_ns = unix_now_ns();
            let parsed = parse(sql).map_err(|e| anyhow::anyhow!("{e}"))?;
            let checked = check(parsed).map_err(|e| anyhow::anyhow!("{e}"))?;
            let opts = PlanOptions {
                now_ns,
                window: Some(TimeWindow { from_ns, to_ns }),
                enforce_raw_retention: false,
            };
            let planned = plan(checked, opts).map_err(|e| anyhow::anyhow!("{e}"))?;
            let info = store.explain_plan(&planned)?;
            Ok(ExplainOutput {
                schema_version: SCHEMA_VERSION,
                kind: "explain",
                sql: sql.to_owned(),
                engine: "duckdb".to_owned(),
                table: info.table,
                translated_sql: info.translated_sql,
                params: info.param_types,
                estimated_rows: 0,
                window: info.window.map(|w| WindowJson {
                    from_ns: w.from_ns,
                    to_ns: w.to_ns,
                }),
            })
        }
        QueryTarget::LocalUds { sock_path, .. } => {
            let req = SqlApiRequest {
                sql: sql.to_owned(),
                org: None,
                project_id: None,
                from_ns: Some(from_ns),
                to_ns: Some(to_ns),
                explain: true,
            };
            let wire: WireExplain = uds_post_json(sock_path, "/api/query/sql", &req)?;
            Ok(ExplainOutput {
                schema_version: wire.schema_version,
                kind: "explain",
                sql: sql.to_owned(),
                engine: wire.engine,
                table: wire.physical_table,
                translated_sql: wire.translated_sql,
                params: wire.params,
                estimated_rows: wire.estimated_rows,
                window: wire.window,
            })
        }
        QueryTarget::Remote {
            server,
            token,
            ca_file,
            org,
            project,
        } => {
            let req = SqlApiRequest {
                sql: sql.to_owned(),
                org: org.clone(),
                project_id: *project,
                from_ns: Some(from_ns),
                to_ns: Some(to_ns),
                explain: true,
            };
            let wire: WireExplain = remote_post_json(server, token, ca_file.as_deref(), &req)?;
            Ok(ExplainOutput {
                schema_version: wire.schema_version,
                kind: "explain",
                sql: sql.to_owned(),
                engine: wire.engine,
                table: wire.physical_table,
                translated_sql: wire.translated_sql,
                params: wire.params,
                estimated_rows: wire.estimated_rows,
                window: wire.window,
            })
        }
    }
}

/// Streams live rows from `POST /api/query/sql/follow` (local UDS or remote server).
pub fn follow_query<F>(target: &QueryTarget, sql: &str, from_ns: i64, mut on_event: F) -> Result<()>
where
    F: FnMut(FollowStreamEvent) -> Result<bool>,
{
    match target {
        QueryTarget::LocalDuckDb { .. } => {
            bail!("cannot follow a finished local run (no live query.sock); omit -f to query it");
        }
        QueryTarget::LocalUds { sock_path, .. } => {
            let (reader, _) = local_follow(sock_path, sql, from_ns)?;
            consume_ndjson_stream(reader, &mut on_event)
        }
        QueryTarget::Remote {
            server,
            token,
            ca_file,
            org,
            project,
        } => {
            let req = SqlApiRequest {
                sql: sql.to_owned(),
                org: org.clone(),
                project_id: *project,
                from_ns: Some(from_ns),
                to_ns: None,
                explain: false,
            };
            let agent = http_agent(Duration::from_hours(24), ca_file.as_deref())?;
            let url = format!("{}/api/query/sql/follow", server.trim_end_matches('/'));
            let body = serde_json::to_vec(&req)?;
            let resp = agent
                .post(&url)
                .header("Authorization", &format!("Bearer {token}"))
                .header("Content-Type", "application/json")
                .send(body.as_slice())
                .with_context(|| format!("POST {url} failed"))?;
            let status = resp.status().as_u16();
            if status >= 400 {
                let text = resp.into_body().read_to_string().unwrap_or_default();
                return Err(server_error(&url, status, &text));
            }
            let reader = BufReader::new(resp.into_body().into_reader());
            consume_ndjson_stream(reader, &mut on_event)
        }
    }
}

/// Parsed event from a streaming NDJSON query response.
#[derive(Debug)]
pub enum FollowStreamEvent {
    Meta(WireMeta),
    Row(Vec<serde_json::Value>),
}

pub(crate) fn consume_ndjson_stream<R: BufRead, F>(mut reader: R, on_event: &mut F) -> Result<()>
where
    F: FnMut(FollowStreamEvent) -> Result<bool>,
{
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line)?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let val: serde_json::Value =
            serde_json::from_str(trimmed).context("invalid NDJSON frame from query server")?;
        let kind = val
            .get("type")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        match kind {
            "meta" => {
                let meta: WireMeta = serde_json::from_value(val)?;
                if !on_event(FollowStreamEvent::Meta(meta))? {
                    break;
                }
            }
            "row" => {
                let row: WireRow = serde_json::from_value(val)?;
                if !on_event(FollowStreamEvent::Row(row.values))? {
                    break;
                }
            }
            "heartbeat" => {}
            other => {
                if let Some(err) = val.get("error").and_then(serde_json::Value::as_str) {
                    bail!("query stream error: {err}");
                }
                let _ = other;
            }
        }
    }
    Ok(())
}

/// Reads an HTTP/1.1 response from a Unix domain socket, handling both
/// `Content-Length` and `Transfer-Encoding: chunked`.
struct HttpChunkedReader<R: BufRead> {
    inner: R,
    chunked: bool,
    chunk_remaining: usize,
    eof: bool,
    buf: Vec<u8>,
    pos: usize,
}

impl<R: BufRead> HttpChunkedReader<R> {
    const fn new(inner: R, chunked: bool) -> Self {
        Self {
            inner,
            chunked,
            chunk_remaining: 0,
            eof: false,
            buf: Vec::new(),
            pos: 0,
        }
    }
}

impl<R: BufRead> std::io::Read for HttpChunkedReader<R> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if !self.chunked {
            return self.inner.read(out);
        }
        if self.eof {
            return Ok(0);
        }
        if self.pos < self.buf.len() {
            let avail = self.buf.len() - self.pos;
            let n = avail.min(out.len());
            if let (Some(dst), Some(src)) = (out.get_mut(..n), self.buf.get(self.pos..self.pos + n))
            {
                dst.copy_from_slice(src);
                self.pos += n;
                return Ok(n);
            }
        }
        if self.chunk_remaining == 0 {
            let mut size_line = String::new();
            let read = self.inner.read_line(&mut size_line)?;
            if read == 0 {
                self.eof = true;
                return Ok(0);
            }
            let hex = size_line.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(hex, 16).map_err(|e| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("invalid chunk size '{hex}': {e}"),
                )
            })?;
            if size == 0 {
                self.eof = true;
                return Ok(0);
            }
            self.chunk_remaining = size;
        }
        let to_read = self.chunk_remaining.min(out.len());
        let Some(dst) = out.get_mut(..to_read) else {
            return Ok(0);
        };
        let n = self.inner.read(dst)?;
        self.chunk_remaining = self.chunk_remaining.saturating_sub(n);
        if self.chunk_remaining == 0 {
            // Consume trailing CRLF after chunk payload.
            let mut crlf = [0u8; 2];
            let _ = self.inner.read_exact(&mut crlf);
        }
        Ok(n)
    }
}

fn uds_send_request(
    sock_path: &Path,
    path: &str,
    body: &[u8],
    read_timeout: Option<Duration>,
) -> Result<(u16, bool, BufReader<UnixStream>)> {
    let mut stream = connect_socket(sock_path)
        .with_context(|| format!("failed to connect to {}", sock_path.display()))?;
    stream.set_read_timeout(read_timeout)?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let header = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    reader.read_line(&mut status_line)?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| anyhow::anyhow!("malformed HTTP status from UDS: {status_line:?}"))?;

    let mut chunked = false;
    let mut hdr = String::new();
    loop {
        hdr.clear();
        let n = reader.read_line(&mut hdr)?;
        if n == 0 || hdr == "\r\n" || hdr == "\n" {
            break;
        }
        if hdr.to_ascii_lowercase().starts_with("transfer-encoding:")
            && hdr.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }
    Ok((status, chunked, reader))
}

fn uds_post_json<T: for<'de> Deserialize<'de>>(
    sock_path: &Path,
    path: &str,
    req: &SqlApiRequest,
) -> Result<T> {
    let body = serde_json::to_vec(req)?;
    let (status, chunked, reader) =
        uds_send_request(sock_path, path, &body, Some(CONTROL_TIMEOUT))?;
    let mut body_reader = HttpChunkedReader::new(reader, chunked);
    let mut resp_bytes = Vec::new();
    std::io::Read::read_to_end(&mut body_reader, &mut resp_bytes)?;
    if status >= 400 {
        let msg = serde_json::from_slice::<WireError>(&resp_bytes).map_or_else(
            |_| String::from_utf8_lossy(&resp_bytes).into_owned(),
            |e| e.error,
        );
        bail!("query error (HTTP {status}): {msg}");
    }
    serde_json::from_slice(&resp_bytes).context("invalid JSON response from local query socket")
}

fn uds_post_ndjson(sock_path: &Path, path: &str, req: &SqlApiRequest) -> Result<ExecutedQuery> {
    let body = serde_json::to_vec(req)?;
    let (status, chunked, reader) =
        uds_send_request(sock_path, path, &body, Some(CONTROL_TIMEOUT))?;
    let body_reader = BufReader::new(HttpChunkedReader::new(reader, chunked));
    if status >= 400 {
        let mut text = String::new();
        let mut r = body_reader;
        let _ = std::io::Read::read_to_string(&mut r, &mut text);
        let msg = serde_json::from_str::<WireError>(&text).map_or(text, |e| e.error);
        bail!("query error (HTTP {status}): {msg}");
    }
    collect_ndjson(body_reader)
}

/// The second handle lets a disconnected web client interrupt an idle read.
pub(crate) fn local_follow(
    sock_path: &Path,
    sql: &str,
    from_ns: i64,
) -> Result<(impl BufRead + use<>, UnixStream)> {
    let body = serde_json::to_vec(&SqlApiRequest {
        sql: sql.to_owned(),
        org: None,
        project_id: None,
        from_ns: Some(from_ns),
        to_ns: None,
        explain: false,
    })?;
    let (status, chunked, reader) =
        uds_send_request(sock_path, "/api/query/sql/follow", &body, None)?;
    let cancel = reader.get_ref().try_clone()?;
    let body_reader = BufReader::new(HttpChunkedReader::new(reader, chunked));
    if status >= 400 {
        let mut text = String::new();
        let mut r = body_reader;
        let _ = std::io::Read::read_to_string(&mut r, &mut text);
        let msg = serde_json::from_str::<WireError>(&text).map_or(text, |e| e.error);
        bail!("query follow error (HTTP {status}): {msg}");
    }
    Ok((body_reader, cancel))
}

/// What a server's refusal means, with the request it refused and what to
/// do about it.
fn server_error(url: &str, status: u16, body: &str) -> anyhow::Error {
    let said = serde_json::from_str::<WireError>(body)
        .map_or_else(|_| body.trim().to_owned(), |e| e.error);
    let said = if said.is_empty() {
        String::new()
    } else {
        format!(": {said}")
    };

    let advice = match status {
        401 | 403 => "; sign in again with `microscope auth login`",
        404 => {
            "; this server answers no telemetry queries. Without --remote the latest local `microscope run` is read"
        }
        _ => "",
    };

    anyhow::anyhow!("POST {url} failed (HTTP {status}){said}{advice}")
}

fn remote_post_json<T: for<'de> Deserialize<'de>>(
    server: &str,
    token: &str,
    ca_file: Option<&Path>,
    req: &SqlApiRequest,
) -> Result<T> {
    let agent = http_agent(CONTROL_TIMEOUT, ca_file)?;
    let url = format!("{}/api/query/sql", server.trim_end_matches('/'));
    let body = serde_json::to_vec(req)?;
    let resp = agent
        .post(&url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .send(body.as_slice())
        .with_context(|| format!("POST {url} failed"))?;
    let status = resp.status().as_u16();
    let text = resp.into_body().read_to_string().unwrap_or_default();
    if status >= 400 {
        return Err(server_error(&url, status, &text));
    }
    serde_json::from_str(&text).context("invalid JSON response from server")
}

fn remote_post_ndjson(
    server: &str,
    token: &str,
    ca_file: Option<&Path>,
    req: &SqlApiRequest,
) -> Result<ExecutedQuery> {
    let agent = http_agent(CONTROL_TIMEOUT, ca_file)?;
    let url = format!("{}/api/query/sql", server.trim_end_matches('/'));
    let body = serde_json::to_vec(req)?;
    let resp = agent
        .post(&url)
        .header("Authorization", &format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .send(body.as_slice())
        .with_context(|| format!("POST {url} failed"))?;
    let status = resp.status().as_u16();
    if status >= 400 {
        let text = resp.into_body().read_to_string().unwrap_or_default();
        return Err(server_error(&url, status, &text));
    }
    let reader = BufReader::new(resp.into_body().into_reader());
    collect_ndjson(reader)
}

fn collect_ndjson<R: BufRead>(reader: R) -> Result<ExecutedQuery> {
    let mut meta: Option<WireMeta> = None;
    let mut rows: Vec<Vec<serde_json::Value>> = Vec::new();
    consume_ndjson_stream(reader, &mut |ev| {
        match ev {
            FollowStreamEvent::Meta(m) => meta = Some(m),
            FollowStreamEvent::Row(r) => rows.push(r),
        }
        Ok(true)
    })?;
    let m = meta.ok_or_else(|| anyhow::anyhow!("missing metadata header in query response"))?;
    Ok(ExecutedQuery {
        engine: m.engine,
        table: m.physical_table,
        window: m.window,
        columns: m.columns,
        rows,
        truncated: false,
    })
}

/// CLI NDJSON header line (`schemas/sql-meta.schema.json`).
#[derive(Debug, Serialize)]
pub struct CliNdjsonHeader<'a> {
    pub schema_version: u32,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub engine: &'a str,
    pub table: &'a str,
    pub columns: &'a [ColumnJson],
    pub window: Option<WindowRfc3339>,
    pub rows_read: usize,
    pub truncated: bool,
}

/// CLI NDJSON row line (`schemas/sql-row.schema.json`).
#[derive(Debug, Serialize)]
pub struct CliNdjsonRow {
    pub schema_version: u32,
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub row: BTreeMap<String, serde_json::Value>,
}

/// CLI `--format json` envelope (`schemas/sql-json.schema.json`).
#[derive(Debug, Serialize)]
pub struct CliJsonEnvelope<'a> {
    pub schema_version: u32,
    pub engine: &'a str,
    pub table: &'a str,
    pub columns: &'a [ColumnJson],
    pub window: Option<WindowRfc3339>,
    pub rows_read: usize,
    pub truncated: bool,
    pub rows: Vec<BTreeMap<String, serde_json::Value>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WindowRfc3339 {
    pub from: String,
    pub to: String,
    pub from_ns: i64,
    pub to_ns: i64,
}

impl From<&WindowJson> for WindowRfc3339 {
    fn from(w: &WindowJson) -> Self {
        Self {
            from: format_rfc3339_ns(w.from_ns),
            to: format_rfc3339_ns(w.to_ns),
            from_ns: w.from_ns,
            to_ns: w.to_ns,
        }
    }
}

/// Converts a positional row into a keyed JSON map using `columns`.
#[must_use]
pub fn row_to_object(
    columns: &[ColumnJson],
    values: &[serde_json::Value],
) -> BTreeMap<String, serde_json::Value> {
    let mut map = BTreeMap::new();
    for (idx, col) in columns.iter().enumerate() {
        let v = values.get(idx).cloned().unwrap_or(serde_json::Value::Null);
        map.insert(col.name.clone(), v);
    }
    map
}

/// Formats one cell for human-readable table or TSV output.
#[must_use]
pub fn format_cell(col_ty: &str, val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::Null => "-".to_owned(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Number(n) => {
            if col_ty == "timestamp"
                && let Some(ns) = n.as_i64()
            {
                return format_rfc3339_ns(ns);
            }
            if col_ty == "duration"
                && let Some(ns) = n.as_i64()
            {
                return format_duration_human(ns);
            }
            if let Some(f) = n.as_f64()
                && n.as_i64().is_none()
            {
                return format!("{f:.4}");
            }
            n.to_string()
        }
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Array(arr) => {
            let parts: Vec<String> = arr
                .iter()
                .map(|v| match v {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .collect();
            format!("[{}]", parts.join(", "))
        }
        serde_json::Value::Object(_) => val.to_string(),
    }
}

#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn format_duration_human(ns: i64) -> String {
    let abs = ns.unsigned_abs();
    let sign = if ns < 0 { "-" } else { "" };
    if abs < 1_000 {
        format!("{sign}{abs}ns")
    } else if abs < 1_000_000 {
        format!("{sign}{:.1}us", (abs as f64) / 1_000.0)
    } else if abs < 1_000_000_000 {
        format!("{sign}{:.2}ms", (abs as f64) / 1_000_000.0)
    } else {
        format!("{sign}{:.3}s", (abs as f64) / 1_000_000_000.0)
    }
}

/// Prints an `ExecutedQuery` to `out` in `format`, emitting window/table metadata to `err`.
#[allow(clippy::too_many_lines)]
pub fn render_query_result<W: Write, E: Write>(
    result: &ExecutedQuery,
    format: OutputFormat,
    out: &mut W,
    err: &mut E,
) -> Result<()> {
    if let Some(w) = &result.window {
        let _ = writeln!(
            err,
            "table={} engine={} rows={} window={}..{}",
            result.table,
            result.engine,
            result.rows.len(),
            format_rfc3339_ns(w.from_ns),
            format_rfc3339_ns(w.to_ns),
        );
    } else {
        let _ = writeln!(
            err,
            "table={} engine={} rows={}",
            result.table,
            result.engine,
            result.rows.len(),
        );
    }
    if result.truncated {
        let _ = writeln!(
            err,
            "warning: result was truncated; narrow the window or add LIMIT"
        );
    }

    match format {
        OutputFormat::Ndjson => {
            let hdr = CliNdjsonHeader {
                schema_version: SCHEMA_VERSION,
                kind: "header",
                engine: &result.engine,
                table: &result.table,
                columns: &result.columns,
                window: result.window.as_ref().map(WindowRfc3339::from),
                rows_read: result.rows.len(),
                truncated: result.truncated,
            };
            serde_json::to_writer(&mut *out, &hdr)?;
            out.write_all(b"\n")?;
            for r in &result.rows {
                let row_obj = CliNdjsonRow {
                    schema_version: SCHEMA_VERSION,
                    kind: "row",
                    row: row_to_object(&result.columns, r),
                };
                serde_json::to_writer(&mut *out, &row_obj)?;
                out.write_all(b"\n")?;
            }
        }
        OutputFormat::Json => {
            let rows = result
                .rows
                .iter()
                .map(|r| row_to_object(&result.columns, r))
                .collect();
            let env = CliJsonEnvelope {
                schema_version: SCHEMA_VERSION,
                engine: &result.engine,
                table: &result.table,
                columns: &result.columns,
                window: result.window.as_ref().map(WindowRfc3339::from),
                rows_read: result.rows.len(),
                truncated: result.truncated,
                rows,
            };
            serde_json::to_writer_pretty(&mut *out, &env)?;
            out.write_all(b"\n")?;
        }
        OutputFormat::Tsv => {
            let names: Vec<&str> = result.columns.iter().map(|c| c.name.as_str()).collect();
            writeln!(out, "{}", names.join("\t"))?;
            for r in &result.rows {
                let cells: Vec<String> = result
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let v = r.get(i).unwrap_or(&serde_json::Value::Null);
                        format_cell(&c.ty, v).replace(['\t', '\n', '\r'], " ")
                    })
                    .collect();
                writeln!(out, "{}", cells.join("\t"))?;
            }
        }
        OutputFormat::Table => {
            let mut widths: Vec<usize> = result.columns.iter().map(|c| c.name.len()).collect();
            let mut rendered: Vec<Vec<String>> = Vec::with_capacity(result.rows.len());
            for r in &result.rows {
                let mut cells = Vec::with_capacity(result.columns.len());
                for (i, c) in result.columns.iter().enumerate() {
                    let v = r.get(i).unwrap_or(&serde_json::Value::Null);
                    let cell = format_cell(&c.ty, v).replace(['\n', '\r'], " ");
                    if let Some(w) = widths.get_mut(i) {
                        *w = (*w).max(cell.chars().count().min(80));
                    }
                    cells.push(cell);
                }
                rendered.push(cells);
            }
            for (i, c) in result.columns.iter().enumerate() {
                if i > 0 {
                    write!(out, "  ")?;
                }
                let w = widths.get(i).copied().unwrap_or(c.name.len());
                write!(out, "{:<width$}", c.name, width = w)?;
            }
            writeln!(out)?;
            for cells in &rendered {
                for (i, cell) in cells.iter().enumerate() {
                    if i > 0 {
                        write!(out, "  ")?;
                    }
                    let w = widths.get(i).copied().unwrap_or(cell.len());
                    write!(out, "{cell:<w$}")?;
                }
                writeln!(out)?;
            }
        }
    }
    Ok(())
}

/// Prints an `ExplainOutput` in JSON/NDJSON or human-readable form.
pub fn render_explain<W: Write>(
    explain: &ExplainOutput,
    format: OutputFormat,
    out: &mut W,
) -> Result<()> {
    match format {
        OutputFormat::Json | OutputFormat::Ndjson => {
            serde_json::to_writer_pretty(&mut *out, explain)?;
            out.write_all(b"\n")?;
        }
        OutputFormat::Table | OutputFormat::Tsv => {
            writeln!(out, "sql: {}", explain.sql)?;
            writeln!(out, "engine: {}", explain.engine)?;
            writeln!(out, "table: {}", explain.table)?;
            if let Some(w) = &explain.window {
                writeln!(
                    out,
                    "window: {} .. {}",
                    format_rfc3339_ns(w.from_ns),
                    format_rfc3339_ns(w.to_ns)
                )?;
            }
            writeln!(out, "translated_sql: {}", explain.translated_sql)?;
            if !explain.params.is_empty() {
                writeln!(out, "params: [{}]", explain.params.join(", "))?;
            }
        }
    }
    Ok(())
}

/// Converts a query execution exit status into `ExitCode`.
#[must_use]
pub fn exit_code_for_rows(row_count: usize) -> ExitCode {
    if row_count == 0 {
        ExitCode::from(EXIT_EMPTY)
    } else {
        ExitCode::from(EXIT_OK)
    }
}

/// Escapes a string literal for embedding inside single quotes in Microscope SQL.
#[must_use]
pub fn sql_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push('\'');
        }
        out.push(ch);
    }
    out.push('\'');
    out
}

/// Validates that an extra `--fields` column name is a simple identifier or `map['key']`.
pub fn validate_field_expr(field: &str) -> Result<String> {
    let trimmed = field.trim();
    if trimmed.is_empty() {
        bail!("empty column name in --fields");
    }
    // Allow simple identifier (`service`, `pod`, `pid`) or `attrs['k']` / `labels['k']` / `resource['k']`.
    if trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Ok(trimmed.to_owned());
    }
    for prefix in ["attrs[", "labels[", "resource["] {
        if let Some(rest) = trimmed.strip_prefix(prefix)
            && let Some(inner) = rest.strip_suffix(']')
            && inner.len() >= 2
            && inner.starts_with('\'')
            && inner.ends_with('\'')
        {
            return Ok(trimmed.to_owned());
        }
    }
    bail!(
        "invalid --fields entry '{trimmed}': expected column identifier or attrs['key']/labels['key']/resource['key']"
    );
}
