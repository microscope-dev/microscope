use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::http_agent;
use super::cloud::{
    CONTROL_TIMEOUT, ca_file, fetch_projects, post_json_authed, resolve_org_id, signed_in,
};
use crate::present::table::{Column, Table};
use crate::present::units::format_duration_compact_ns as format_ns;
use crate::telemetry_cli::{parse_compound_duration_ns, parse_rfc3339_ns};

#[derive(Subcommand)]
pub enum ProfilesCommand {
    /// Show the functions the fleet spends its CPU time in.
    #[command(
        after_help = "Example:\n  microscope profile flame --project checkout --since 15m --tree"
    )]
    Flame {
        #[command(flatten)]
        scope: ScopeArgs,

        /// Print the call tree instead of the most expensive functions.
        #[arg(long)]
        tree: bool,

        /// Nest each function's callers under it, rather than its callees.
        #[arg(long)]
        invert: bool,

        /// Print at most N rows.
        #[arg(long, value_name = "N", default_value_t = 30)]
        limit: usize,

        /// Hide rows below this percentage of the total.
        #[arg(long, value_name = "PERCENT", default_value_t = 0.5)]
        min_percent: f64,
    },

    /// Show CPU use over time, a series for each value of a dimension.
    #[command(
        after_help = "Example:\n  microscope profile over-time --by service.version --since 6h"
    )]
    OverTime {
        #[command(flatten)]
        scope: ScopeArgs,

        /// The dimension to group by, such as process.name.
        #[arg(long, value_name = "DIMENSION", default_value = "service.name")]
        by: String,
    },

    /// Show each machine's CPU use, the ones furthest from the median first.
    #[command(after_help = "Example:\n  microscope profile by-machine --filter service.name=api")]
    ByMachine {
        #[command(flatten)]
        scope: ScopeArgs,

        /// Print at most N machines.
        #[arg(long, value_name = "N", default_value_t = 30)]
        limit: usize,
    },

    /// Show total CPU use for each value of a dimension.
    #[command(after_help = "Example:\n  microscope profile breakdown --by process.name --json")]
    Breakdown {
        #[command(flatten)]
        scope: ScopeArgs,

        /// The dimension to break down by, such as service.name or process.name.
        #[arg(long, value_name = "DIMENSION", default_value = "service.name")]
        by: String,

        /// Print at most N rows.
        #[arg(long, value_name = "N", default_value_t = 30)]
        limit: usize,
    },

    /// List the projects, machines, and dimensions there are to query.
    #[command(after_help = "Example:\n  microscope profile dimensions --project checkout")]
    Dimensions {
        #[command(flatten)]
        scope: ScopeArgs,
    },
}

impl ProfilesCommand {
    const fn scope(&self) -> &ScopeArgs {
        match self {
            Self::Flame { scope, .. }
            | Self::OverTime { scope, .. }
            | Self::ByMachine { scope, .. }
            | Self::Breakdown { scope, .. }
            | Self::Dimensions { scope } => scope,
        }
    }
}

/// Which profiles a query reads, the time it covers, and how it prints.
/// The names and meanings are those of the telemetry query commands.
#[derive(Args, Clone, Default)]
pub struct ScopeArgs {
    /// Query this project, by name or numeric id. May be repeated.
    #[arg(long = "project", value_name = "PROJECT", help_heading = "Source")]
    pub projects: Vec<String>,

    /// Query this organization, by name or numeric id.
    #[arg(long, value_name = "ORG", help_heading = "Source")]
    pub org: Option<String>,

    /// Keep only profiles where DIMENSION is VALUE, as service.name=api.
    /// May be repeated.
    #[arg(
        long = "filter",
        value_name = "DIMENSION=VALUE",
        help_heading = "Source"
    )]
    pub filters: Vec<String>,

    /// Flush the agents' unsent profiles to the server first.
    #[arg(long, help_heading = "Source")]
    pub fresh: bool,

    /// Look back this far, such as 15m, 1h, or 7d. 1h by default.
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

    /// Compare with other profiles: previous-period, previous-version,
    /// rest-of-group, or shift:DURATION, the same window that much earlier.
    #[arg(long, value_name = "MODE", help_heading = "Time")]
    pub compare: Option<String>,

    /// Print the server's answer as JSON.
    #[arg(long, conflicts_with_all = ["visual", "selection_json"], help_heading = "Output")]
    pub json: bool,

    /// Render the fleet profile graphically (`inline` or `interactive`).
    #[arg(
        long,
        value_enum,
        value_name = "MODE",
        conflicts_with_all = ["json", "selection_json"],
        help_heading = "Output"
    )]
    pub visual: Option<crate::telemetry_cli::VisualMode>,

    /// Emit the active fleet profile `Selection` as typed JSON to stdout
    /// without requiring a TTY (leaves `--json` server schemas unchanged).
    #[arg(
        long = "selection-json",
        conflicts_with_all = ["json", "visual"],
        help_heading = "Output"
    )]
    pub selection_json: bool,

    /// Target a specific frame, series, machine, or dimension row for `--selection-json`.
    #[arg(long, value_name = "KEY", help_heading = "Output")]
    pub select: Option<String>,
}

pub fn run_command(command: &ProfilesCommand) -> ExitCode {
    match execute(command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => super::failed(&error),
    }
}

fn execute(command: &ProfilesCommand) -> Result<()> {
    let scope_args = command.scope();
    if let Some(mode) = scope_args.visual {
        crate::present::kitty::require_visual_terminal(mode.as_str())?;
    }
    let (server, token) = signed_in()?;
    let agent = http_agent(CONTROL_TIMEOUT, ca_file().as_deref())?;

    let mut body = serde_json::Map::new();
    body.insert(
        "scope".into(),
        build_scope(&agent, &server, &token, scope_args)?,
    );
    body.insert("fresh".into(), json!(scope_args.fresh));

    let path = match command {
        ProfilesCommand::Flame { invert, .. } => {
            body.insert("invert".into(), json!(*invert));
            "/api/query/flame"
        }
        ProfilesCommand::OverTime { by, .. } => {
            body.insert("group_by".into(), json!(by));
            "/api/query/over-time"
        }
        ProfilesCommand::ByMachine { .. } => "/api/query/by-machine",
        ProfilesCommand::Breakdown { by, .. } => {
            body.insert("dimension".into(), json!(by));
            "/api/query/breakdown"
        }
        ProfilesCommand::Dimensions { .. } => "/api/query/dimensions",
    };

    let resp = post_json_authed(&agent, &server, &token, path, &Value::Object(body))?;
    let kind = fleet_visual_kind(command);
    if scope_args.selection_json {
        let sel = crate::telemetry_cli::fleet_visual::fleet_selection(
            kind,
            &resp,
            scope_args.select.as_deref(),
        )
        .ok_or_else(|| anyhow::anyhow!("no fleet profile data available to select"))?;
        return crate::telemetry_cli::visual::write_selection_json(&sel);
    }
    if let Some(mode) = scope_args.visual
        && crate::telemetry_cli::fleet_visual::try_render_fleet_visual(
            kind,
            &resp,
            mode,
            scope_args.select.as_deref(),
        )?
    {
        return Ok(());
    }
    let text = if scope_args.json {
        serde_json::to_string_pretty(&resp)?
    } else {
        match command {
            ProfilesCommand::Flame {
                tree,
                limit,
                min_percent,
                ..
            } => format_flame(&resp, *tree, *limit, *min_percent),
            ProfilesCommand::OverTime { .. } => format_over_time(&resp),
            ProfilesCommand::ByMachine { limit, .. } => format_by_machine(&resp, *limit),
            ProfilesCommand::Breakdown { limit, .. } => format_breakdown(&resp, *limit),
            ProfilesCommand::Dimensions { .. } => format_dimensions(&resp),
        }
    };

    Ok(super::print(text.trim_end_matches('\n'))?)
}

fn build_scope(
    agent: &ureq::Agent,
    server: &microscope_cloud_wire::wire::Server,
    token: &str,
    args: &ScopeArgs,
) -> Result<Value> {
    let mut scope = serde_json::Map::new();

    let by_name = |raw: &String| raw.trim().parse::<i64>().is_err();
    let projects = if args.org.iter().chain(&args.projects).any(by_name) {
        fetch_projects(agent, server, token)?
    } else {
        Vec::new()
    };

    let org_id = match args.org.as_deref() {
        Some(org) => Some(resolve_org_id(&projects, org)?),
        None => None,
    };
    if let Some(org_id) = org_id {
        scope.insert("org_id".into(), json!(org_id));
    }

    if !args.projects.is_empty() {
        let ids = resolve_project_ids(&projects, org_id, &args.projects)?;
        scope.insert("project_ids".into(), json!(ids));
    }

    apply_scope_args(&mut scope, args, unix_now_ns())?;
    Ok(Value::Object(scope))
}

fn apply_scope_args(
    base_scope: &mut serde_json::Map<String, Value>,
    args: &ScopeArgs,
    now_ns: i64,
) -> Result<()> {
    if !args.filters.is_empty() {
        let mut parsed = Vec::with_capacity(args.filters.len());
        for raw in &args.filters {
            parsed.push(parse_filter(raw)?);
        }
        base_scope.insert("filters".into(), json!(parsed));
    }

    if args.from.is_some() || args.to.is_some() {
        let end_time = match args.to.as_deref() {
            Some(raw) => parse_rfc3339_ns(raw)?,
            None => now_ns,
        };
        let start_time = match args.from.as_deref() {
            Some(raw) => parse_rfc3339_ns(raw)?,
            None => end_time.saturating_sub(3600_i64.saturating_mul(1_000_000_000)),
        };
        if start_time >= end_time {
            bail!("--from must be earlier than --to");
        }
        base_scope.insert(
            "time_range".into(),
            json!({
                "kind": "absolute",
                "start_time": start_time,
                "end_time": end_time,
            }),
        );
    } else if let Some(since) = args.since.as_deref() {
        let duration_secs = parse_duration_secs(since)?;
        base_scope.insert(
            "time_range".into(),
            json!({
                "kind": "relative",
                "duration_secs": duration_secs,
            }),
        );
    } else if !base_scope.contains_key("time_range") {
        base_scope.insert(
            "time_range".into(),
            json!({
                "kind": "relative",
                "duration_secs": 3600_i64,
            }),
        );
    }

    if let Some(compare) = args.compare.as_deref() {
        let compare_val = parse_compare_for_scope(compare, base_scope, now_ns)?;
        base_scope.insert("compare".into(), compare_val);
    }

    Ok(())
}

const MAX_SHIFT_SECS: i64 = 366 * 86_400;
const RELATIVE_END_BUFFER_SECS: i64 = 60;

fn previous_period_compare(
    scope: &mut serde_json::Map<String, Value>,
    now_ns: i64,
) -> Result<Value> {
    let Some(range) = scope.get("time_range").and_then(Value::as_object) else {
        return Ok(json!({ "kind": "shift", "offset_secs": 3600 + RELATIVE_END_BUFFER_SECS }));
    };
    match range.get("kind").and_then(Value::as_str) {
        Some("absolute") => {
            let start = range.get("start_time").and_then(Value::as_i64).unwrap_or(0);
            let end = range.get("end_time").and_then(Value::as_i64).unwrap_or(0);
            let span = end.saturating_sub(start).max(1);
            Ok(json!({
                "kind": "custom",
                "filters": [],
                "time_range": {
                    "kind": "absolute",
                    "start_time": start.saturating_sub(span),
                    "end_time": start,
                }
            }))
        }
        Some("relative") => {
            let duration_secs = range
                .get("duration_secs")
                .and_then(Value::as_i64)
                .unwrap_or(3600);
            if !(60..=MAX_SHIFT_SECS).contains(&duration_secs) {
                bail!("relative duration must be between 60 seconds and 366 days");
            }
            let shifted = duration_secs.saturating_add(RELATIVE_END_BUFFER_SECS);
            if shifted <= MAX_SHIFT_SECS {
                Ok(json!({
                    "kind": "shift",
                    "offset_secs": shifted,
                }))
            } else {
                let span = duration_secs.saturating_mul(1_000_000_000).max(1);
                let start = now_ns.saturating_sub(span);
                scope.insert(
                    "time_range".into(),
                    json!({
                        "kind": "absolute",
                        "start_time": start,
                        "end_time": now_ns,
                    }),
                );
                Ok(json!({
                    "kind": "custom",
                    "filters": [],
                    "time_range": {
                        "kind": "absolute",
                        "start_time": start.saturating_sub(span),
                        "end_time": start,
                    }
                }))
            }
        }
        _ => Ok(json!({ "kind": "shift", "offset_secs": 3600 + RELATIVE_END_BUFFER_SECS })),
    }
}

fn parse_compare_for_scope(
    raw: &str,
    scope: &mut serde_json::Map<String, Value>,
    now_ns: i64,
) -> Result<Value> {
    let trimmed = raw.trim();
    if trimmed == "previous-period" {
        return previous_period_compare(scope, now_ns);
    }
    parse_compare(trimmed, 3600 + RELATIVE_END_BUFFER_SECS)
}

fn parse_compare(raw: &str, window_secs: i64) -> Result<Value> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("shift:") {
        let offset_secs = parse_duration_secs(rest)?;
        if !(60..=366 * 86_400).contains(&offset_secs) {
            bail!("shift compare offset must be between 60s and 366d");
        }
        return Ok(json!({
            "kind": "shift",
            "offset_secs": offset_secs,
        }));
    }
    match trimmed {
        "previous-period" => Ok(json!({
            "kind": "shift",
            "offset_secs": window_secs.clamp(60, 366 * 86_400),
        })),
        "previous-version" => Ok(json!({ "kind": "previous_version" })),
        "rest-of-group" => Ok(json!({ "kind": "rest_of_group" })),
        other => bail!(
            "unsupported --compare value {other:?}; use previous-period, previous-version, rest-of-group, or shift:DURATION"
        ),
    }
}

fn resolve_project_ids(
    projects: &[super::cloud::ApiProject],
    org_id: Option<i64>,
    names_or_ids: &[String],
) -> Result<Vec<i64>> {
    let mut ids = Vec::with_capacity(names_or_ids.len());
    for raw in names_or_ids {
        let trimmed = raw.trim();
        if let Ok(id) = trimmed.parse::<i64>() {
            ids.push(id);
            continue;
        }
        let matches: Vec<i64> = projects
            .iter()
            .filter(|p| {
                p.name.eq_ignore_ascii_case(trimmed)
                    && org_id.is_none_or(|oid| p.org_id() == Some(oid))
            })
            .map(|p| p.id)
            .collect();
        match matches.as_slice() {
            [only] => ids.push(*only),
            [] => bail!("no readable project named {trimmed:?}"),
            _ => {
                bail!("multiple projects match {trimmed:?}; pass --org or the project's numeric id")
            }
        }
    }
    Ok(ids)
}

/// Whole seconds of a duration such as 15m, 1h, or 1d12h.
fn parse_duration_secs(raw: &str) -> Result<i64> {
    let secs = parse_compound_duration_ns(raw)? / 1_000_000_000;
    if secs <= 0 {
        bail!("duration {raw:?} must be at least a second");
    }
    Ok(secs)
}

fn parse_filter(raw: &str) -> Result<Value> {
    let Some((lhs, val)) = raw.split_once('=') else {
        bail!("invalid filter {raw:?}; expected DIMENSION=VALUE");
    };
    if lhs.ends_with('!') {
        bail!("exclusion filter {raw:?} is not supported by the server; use DIMENSION=VALUE");
    }
    let dim = lhs.trim();
    let val = val.trim();
    if dim.is_empty() || val.is_empty() {
        bail!("invalid filter {raw:?}; expected DIMENSION=VALUE");
    }
    Ok(json!({
        "dimension": dim,
        "value": val,
    }))
}

use microscope_cloud_wire::unix_now_ns;

#[expect(
    clippy::too_many_lines,
    reason = "flame summary formatting handles tree, flat, and compare modes"
)]
fn format_flame(resp: &Value, tree: bool, limit: usize, min_percent: f64) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    if resp.get("locked").and_then(Value::as_bool) == Some(true) {
        let _ = writeln!(
            out,
            "Scope is locked (missing read permission on one or more projects)."
        );
        return out;
    }
    let total_weight = resp.get("weight").and_then(Value::as_f64).unwrap_or(0.0);
    let base_weight = resp.get("baseWeight").and_then(Value::as_f64);
    let samples = resp.get("samples").and_then(Value::as_u64).unwrap_or(0);
    if total_weight <= 0.0 && base_weight.unwrap_or(0.0) <= 0.0 {
        let _ = writeln!(out, "No samples in scope.");
        return out;
    }

    let keys = resp
        .get("keys")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let own = resp
        .get("own")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = resp
        .get("total")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let base_own = resp.get("baseOwn").and_then(Value::as_array).cloned();
    let base_total = resp.get("baseTotal").and_then(Value::as_array).cloned();
    let has_compare = base_weight.is_some() || base_total.is_some() || base_own.is_some();
    let bw = base_weight.unwrap_or(0.0);
    let key_idx = resp
        .get("key")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let depth = resp
        .get("depth")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let key_name = |idx: usize| -> String {
        keys.get(idx)
            .and_then(|k| k.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_owned()
    };

    let blocks = resp.get("blocks").and_then(Value::as_u64).unwrap_or(0);
    if has_compare {
        let delta = total_weight - bw;
        let delta_pct = percent_change(total_weight, bw);
        let _ = writeln!(
            out,
            "Total: {} (before: {}, change: {}) ({samples} samples, {blocks} blocks)",
            format_ns(total_weight),
            format_ns(bw),
            format_change(delta, Some(delta_pct), "nanoseconds"),
        );
    } else {
        let _ = writeln!(
            out,
            "Total: {} ({samples} samples, {blocks} blocks)",
            format_ns(total_weight),
        );
    }

    if tree {
        let columns = if has_compare {
            vec![
                Column::right("Total%").min_width(7),
                Column::right("Own%").min_width(7),
                Column::right("Before%").min_width(7),
                Column::right("Change").min_width(9),
                Column::left("Function"),
            ]
        } else {
            vec![
                Column::right("Total%").min_width(7),
                Column::right("Own%").min_width(7),
                Column::left("Function"),
            ]
        };
        let mut table = Table::new(columns);
        let mut shown = 0_usize;
        for i in 0..key_idx.len() {
            if shown >= limit {
                break;
            }
            let tot = total.get(i).and_then(Value::as_f64).unwrap_or(0.0);
            let tot_pct = share_pct(tot, total_weight);
            let before_tot = base_total
                .as_ref()
                .and_then(|arr| arr.get(i))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let before_pct = share_pct(before_tot, bw);
            let visible_pct = if has_compare {
                tot_pct.max(before_pct)
            } else {
                tot_pct
            };
            if visible_pct < min_percent {
                continue;
            }
            let own_v = own.get(i).and_then(Value::as_f64).unwrap_or(0.0);
            let own_pct = share_pct(own_v, total_weight);
            let d = usize::try_from(depth.get(i).and_then(Value::as_u64).unwrap_or(0))
                .unwrap_or(0)
                .min(24);
            let k =
                usize::try_from(key_idx.get(i).and_then(Value::as_u64).unwrap_or(0)).unwrap_or(0);
            let func = format!("{}{}", "  ".repeat(d), key_name(k));
            if has_compare {
                let diff_pp = tot_pct - before_pct;
                table.row(vec![
                    format!("{tot_pct:.2}%"),
                    format!("{own_pct:.2}%"),
                    format!("{before_pct:.2}%"),
                    format!("{diff_pp:+.2}pp"),
                    func,
                ]);
            } else {
                table.row(vec![
                    format!("{tot_pct:.2}%"),
                    format!("{own_pct:.2}%"),
                    func,
                ]);
            }
            shown += 1;
        }
        let _ = writeln!(out, "{}", table.render());
        return out;
    }

    // (own, total, base_own, base_total)
    // Prefer exact unpruned per-function totals computed before `[other]` folding when provided.
    let mut by_fn: BTreeMap<String, (f64, f64, f64, f64)> = BTreeMap::new();
    if let (Some(fn_keys), Some(fn_own), Some(fn_total)) = (
        resp.get("fnKey").and_then(Value::as_array),
        resp.get("fnOwn").and_then(Value::as_array),
        resp.get("fnTotal").and_then(Value::as_array),
    ) {
        let fn_base_own = resp.get("fnBaseOwn").and_then(Value::as_array);
        let fn_base_total = resp.get("fnBaseTotal").and_then(Value::as_array);
        for i in 0..fn_keys.len().min(fn_own.len()).min(fn_total.len()) {
            let k =
                usize::try_from(fn_keys.get(i).and_then(Value::as_u64).unwrap_or(0)).unwrap_or(0);
            let name = key_name(k);
            let own_v = fn_own.get(i).and_then(Value::as_f64).unwrap_or(0.0);
            let tot_v = fn_total.get(i).and_then(Value::as_f64).unwrap_or(0.0);
            let b_own_v = fn_base_own
                .and_then(|arr| arr.get(i))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let b_tot_v = fn_base_total
                .and_then(|arr| arr.get(i))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let entry = by_fn.entry(name).or_insert((0.0, 0.0, 0.0, 0.0));
            entry.0 += own_v;
            entry.1 += tot_v;
            entry.2 += b_own_v;
            entry.3 += b_tot_v;
        }
    } else {
        let mut stack: Vec<String> = Vec::new();
        for i in 0..key_idx.len() {
            let d = usize::try_from(depth.get(i).and_then(Value::as_u64).unwrap_or(0)).unwrap_or(0);
            stack.truncate(d);
            let k =
                usize::try_from(key_idx.get(i).and_then(Value::as_u64).unwrap_or(0)).unwrap_or(0);
            let name = key_name(k);
            let own_v = own.get(i).and_then(Value::as_f64).unwrap_or(0.0);
            let tot_v = total.get(i).and_then(Value::as_f64).unwrap_or(0.0);
            let b_own_v = base_own
                .as_ref()
                .and_then(|arr| arr.get(i))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let b_tot_v = base_total
                .as_ref()
                .and_then(|arr| arr.get(i))
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            let recursive = stack.iter().any(|ancestor| ancestor == &name);
            let entry = by_fn.entry(name.clone()).or_insert((0.0, 0.0, 0.0, 0.0));
            entry.0 += own_v;
            entry.2 += b_own_v;
            if !recursive {
                entry.1 += tot_v;
                entry.3 += b_tot_v;
            }
            stack.push(name);
        }
    }

    let mut rows: Vec<(String, f64, f64, f64, f64)> = by_fn
        .into_iter()
        .filter(|(_, (_, t, _, bt))| {
            let pct = share_pct(*t, total_weight);
            let bpct = share_pct(*bt, bw);
            let visible = if has_compare { pct.max(bpct) } else { pct };
            visible >= min_percent
        })
        .map(|(name, (o, t, bo, bt))| (name, o, t, bo, bt))
        .collect();
    rows.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| b.3.total_cmp(&a.3))
            .then_with(|| b.2.total_cmp(&a.2))
            .then_with(|| a.0.cmp(&b.0))
    });

    let columns = if has_compare {
        vec![
            Column::right("Own%").min_width(7),
            Column::right("Total%").min_width(7),
            Column::right("Before%").min_width(7),
            Column::right("Change").min_width(9),
            Column::left("Function"),
        ]
    } else {
        vec![
            Column::right("Own%").min_width(7),
            Column::right("Total%").min_width(7),
            Column::left("Function"),
        ]
    };
    let mut table = Table::new(columns);
    for (name, o, t, bo, _) in rows.into_iter().take(limit) {
        let tot_pct = share_pct(t, total_weight);
        let own_pct = share_pct(o, total_weight);
        if has_compare {
            let before_pct = share_pct(bo, bw);
            let diff_pp = own_pct - before_pct;
            table.row(vec![
                format!("{own_pct:.2}%"),
                format!("{tot_pct:.2}%"),
                format!("{before_pct:.2}%"),
                format!("{diff_pp:+.2}pp"),
                name,
            ]);
        } else {
            table.row(vec![
                format!("{own_pct:.2}%"),
                format!("{tot_pct:.2}%"),
                name,
            ]);
        }
    }
    let _ = writeln!(out, "{}", table.render());
    out
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OverTimeSeriesResp {
    label: String,
    #[serde(default)]
    values: Vec<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OverTimeResp {
    #[serde(default)]
    locked: bool,
    #[serde(default)]
    unit: String,
    #[serde(default)]
    group_by: String,
    #[serde(default)]
    series: Vec<OverTimeSeriesResp>,
    #[serde(default)]
    compare_series: Option<Vec<OverTimeSeriesResp>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MachineRowResp {
    hostname: String,
    #[serde(default)]
    environment: String,
    #[serde(default)]
    overall: f64,
    #[serde(default)]
    distance_from_median: f64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ByMachineResp {
    #[serde(default)]
    locked: bool,
    #[serde(default)]
    unit: String,
    #[serde(default)]
    median: f64,
    #[serde(default)]
    machines: Vec<MachineRowResp>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BreakdownRowResp {
    value: String,
    #[serde(default)]
    total: f64,
    #[serde(default)]
    share: f64,
    #[serde(default)]
    base_total: Option<f64>,
    #[serde(default)]
    delta: Option<f64>,
    #[serde(default)]
    delta_pct: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BreakdownResp {
    #[serde(default)]
    locked: bool,
    #[serde(default)]
    dimension: String,
    #[serde(default)]
    unit: String,
    #[serde(default)]
    total: f64,
    #[serde(default)]
    base_total: Option<f64>,
    #[serde(default)]
    rows: Vec<BreakdownRowResp>,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "bucket counts are small integers converted for average calculation"
)]
fn format_over_time(resp: &Value) -> String {
    let Ok(parsed) = serde_json::from_value::<OverTimeResp>(resp.clone()) else {
        return "Unexpected over-time response.\n".to_owned();
    };
    if parsed.locked {
        return "Scope is locked (missing read permission on one or more projects).\n".to_owned();
    }
    if parsed.series.is_empty() {
        return "No time-series data in scope.\n".to_owned();
    }
    let mut out = String::new();
    let group_by = if parsed.group_by.is_empty() {
        "all"
    } else {
        parsed.group_by.as_str()
    };
    let is_ns = matches!(parsed.unit.as_str(), "nanoseconds" | "ns");
    let _ = writeln!(
        out,
        "Grouped by {group_by} ({} series, unit: {}):",
        parsed.series.len(),
        if parsed.unit.is_empty() {
            "raw"
        } else {
            parsed.unit.as_str()
        }
    );
    let summary_col = if is_ns { "Total" } else { "Avg" };
    let mut table = Table::new(vec![
        Column::left("Series").min_width(32),
        Column::right(summary_col).min_width(14),
        Column::right("Peak").min_width(14),
    ]);
    let mut current_total = 0.0_f64;
    for s in &parsed.series {
        let count = s.values.len();
        let sum: f64 = s.values.iter().copied().sum();
        let summary_val = if is_ns || count == 0 {
            sum
        } else {
            sum / count as f64
        };
        current_total += summary_val;
        let peak: f64 = s.values.iter().copied().fold(0.0_f64, f64::max);
        table.row(vec![
            s.label.clone(),
            format_metric(summary_val, &parsed.unit),
            format_metric(peak, &parsed.unit),
        ]);
    }
    let _ = writeln!(out, "{}", table.render());
    if let Some(cmp) = parsed.compare_series.as_deref().and_then(|s| s.first()) {
        let count = cmp.values.len();
        let sum: f64 = cmp.values.iter().copied().sum();
        let before_val = if is_ns || count == 0 {
            sum
        } else {
            sum / count as f64
        };
        let before_peak: f64 = cmp.values.iter().copied().fold(0.0_f64, f64::max);
        let delta = current_total - before_val;
        let delta_pct = percent_change(current_total, before_val);
        let _ = writeln!(
            out,
            "Before (compare): {} (peak: {})  Change: {}",
            format_metric(before_val, &parsed.unit),
            format_metric(before_peak, &parsed.unit),
            format_change(delta, Some(delta_pct), &parsed.unit),
        );
    }
    out
}

fn format_by_machine(resp: &Value, limit: usize) -> String {
    let Ok(parsed) = serde_json::from_value::<ByMachineResp>(resp.clone()) else {
        return "Unexpected by-machine response.\n".to_owned();
    };
    if parsed.locked {
        return "Scope is locked (missing read permission on one or more projects).\n".to_owned();
    }
    if parsed.machines.is_empty() {
        return "No machines in scope.\n".to_owned();
    }
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Median: {}",
        format_metric(parsed.median, &parsed.unit)
    );
    let mut table = Table::new(vec![
        Column::left("Hostname").min_width(28),
        Column::left("Environment").min_width(12),
        Column::right("Overall").min_width(14),
        Column::right("Dist/Median").min_width(14),
    ]);
    for m in parsed.machines.into_iter().take(limit) {
        table.row(vec![
            m.hostname,
            m.environment,
            format_metric(m.overall, &parsed.unit),
            format_metric(m.distance_from_median, &parsed.unit),
        ]);
    }
    let _ = writeln!(out, "{}", table.render());
    out
}

fn format_breakdown(resp: &Value, limit: usize) -> String {
    let Ok(parsed) = serde_json::from_value::<BreakdownResp>(resp.clone()) else {
        return "Unexpected breakdown response.\n".to_owned();
    };
    if parsed.locked {
        return "Scope is locked (missing read permission on one or more projects).\n".to_owned();
    }
    let dim = if parsed.dimension.is_empty() {
        "dimension"
    } else {
        parsed.dimension.as_str()
    };
    if parsed.rows.is_empty() {
        return format!("No breakdown data for {dim}.\n");
    }
    let mut out = String::new();
    let has_compare =
        parsed.base_total.is_some() || parsed.rows.iter().any(|row| row.base_total.is_some());
    let columns = if has_compare {
        if let Some(base_total) = parsed.base_total {
            let delta = parsed.total - base_total;
            let delta_pct = percent_change(parsed.total, base_total);
            let _ = writeln!(
                out,
                "Total: {} (before: {}, change: {})",
                format_metric(parsed.total, &parsed.unit),
                format_metric(base_total, &parsed.unit),
                format_change(delta, Some(delta_pct), &parsed.unit),
            );
        }
        vec![
            Column::right("Share%").min_width(7),
            Column::right("Value").min_width(14),
            Column::right("Before").min_width(14),
            Column::right("Change").min_width(22),
            Column::left(dim),
        ]
    } else {
        vec![
            Column::right("Share%").min_width(7),
            Column::right("Value").min_width(14),
            Column::left(dim),
        ]
    };
    let mut table = Table::new(columns);
    for row in parsed.rows.into_iter().take(limit) {
        let pct = if row.share > 0.0 {
            row.share * 100.0
        } else if parsed.total > 0.0 {
            row.total * 100.0 / parsed.total
        } else {
            0.0
        };
        if has_compare {
            let before = row.base_total.unwrap_or(0.0);
            let delta = row.delta.unwrap_or(row.total - before);
            let delta_pct = row
                .delta_pct
                .unwrap_or_else(|| percent_change(row.total, before));
            table.row(vec![
                format!("{pct:.2}%"),
                format_metric(row.total, &parsed.unit),
                format_metric(before, &parsed.unit),
                format_change(delta, Some(delta_pct), &parsed.unit),
                row.value,
            ]);
        } else {
            table.row(vec![
                format!("{pct:.2}%"),
                format_metric(row.total, &parsed.unit),
                row.value,
            ]);
        }
    }
    let _ = writeln!(out, "{}", table.render());
    out
}

fn format_dimensions(resp: &Value) -> String {
    let mut out = String::new();
    if let Some(projects) = resp.get("projects").and_then(Value::as_array) {
        let _ = writeln!(out, "Projects ({}):", projects.len());
        for p in projects {
            let id = p.get("id").and_then(Value::as_i64).unwrap_or(0);
            let name = p.get("name").and_then(Value::as_str).unwrap_or("?");
            let _ = writeln!(out, "  {id}: {name}");
        }
    }
    if let Some(machines) = resp.get("machines").and_then(Value::as_array) {
        let _ = writeln!(out, "Machines ({}):", machines.len());
        for m in machines {
            let host = m.get("hostname").and_then(Value::as_str).unwrap_or("?");
            let env = m.get("environment").and_then(Value::as_str).unwrap_or("");
            let _ = writeln!(out, "  {host} ({env})");
        }
    }
    for section in ["indexed", "adhoc"] {
        if let Some(map) = resp.get(section).and_then(Value::as_object) {
            for (dim, vals) in map {
                let items: Vec<&str> = vals
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                if !items.is_empty() {
                    let _ = writeln!(out, "{dim}: {}", items.join(", "));
                }
            }
        }
    }
    out
}

fn share_pct(part: f64, whole: f64) -> f64 {
    if whole > 0.0 {
        part * 100.0 / whole
    } else {
        0.0
    }
}

fn percent_change(current: f64, before: f64) -> f64 {
    if before > 0.0 {
        (current - before) / before * 100.0
    } else if current > 0.0 {
        100.0
    } else {
        0.0
    }
}

fn format_signed_metric(delta: f64, unit: &str) -> String {
    let rendered = format_metric(delta.abs(), unit);
    if delta > 0.0 {
        format!("+{rendered}")
    } else if delta < 0.0 {
        format!("-{rendered}")
    } else {
        rendered
    }
}

fn format_change(delta: f64, delta_pct: Option<f64>, unit: &str) -> String {
    let signed = format_signed_metric(delta, unit);
    match delta_pct {
        Some(pct) => format!("{signed} ({pct:+.1}%)"),
        None => signed,
    }
}

fn format_metric(val: f64, unit: &str) -> String {
    match unit {
        "nanoseconds" | "ns" => format_ns(val),
        "percent" | "%" => format!("{val:.2}%"),
        "cores" => format!("{val:.3} cores"),
        "" => format!("{val:.2}"),
        other => format!("{val:.2} {other}"),
    }
}

const fn fleet_visual_kind(
    command: &ProfilesCommand,
) -> crate::telemetry_cli::fleet_visual::FleetVisualKind {
    use crate::telemetry_cli::fleet_visual::FleetVisualKind;
    match command {
        ProfilesCommand::Flame { tree, .. } => FleetVisualKind::Flame { tree: *tree },
        ProfilesCommand::OverTime { .. } => FleetVisualKind::OverTime,
        ProfilesCommand::ByMachine { .. } => FleetVisualKind::ByMachine,
        ProfilesCommand::Breakdown { .. } => FleetVisualKind::Breakdown,
        ProfilesCommand::Dimensions { .. } => FleetVisualKind::Dimensions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_durations_filters_and_compare() {
        assert_eq!(parse_duration_secs("30s").unwrap(), 30);
        assert_eq!(parse_duration_secs("15m").unwrap(), 900);
        assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
        assert_eq!(parse_duration_secs("7d").unwrap(), 604_800);
        assert!(parse_duration_secs("0h").is_err());

        let inc = parse_filter("service.name=checkout").unwrap();
        assert_eq!(
            inc,
            json!({ "dimension": "service.name", "value": "checkout" })
        );
        assert!(inc.get("exclude").is_none());
        let val_with_bang = parse_filter("service.name=a!=b").unwrap();
        assert_eq!(
            val_with_bang,
            json!({ "dimension": "service.name", "value": "a!=b" })
        );
        assert!(parse_filter("host.name!=canary-1").is_err());

        let args = ScopeArgs {
            since: Some("2h".into()),
            filters: vec!["service.name=checkout".into()],
            compare: Some("previous-period".into()),
            ..ScopeArgs::default()
        };
        let mut scope = serde_json::Map::new();
        apply_scope_args(&mut scope, &args, 1_000_000_000_000).unwrap();
        assert_eq!(
            scope["compare"],
            json!({ "kind": "shift", "offset_secs": 7260 })
        );
        assert_eq!(parse_duration_secs("1d12h").unwrap(), 129_600);
        assert!(parse_compare("custom:{}", 3600).is_err());
    }

    #[test]
    fn previous_period_compare_handles_short_and_boundary_ranges() {
        let short_abs = ScopeArgs {
            from: Some("1970-01-01T00:16:40Z".into()),
            to: Some("1030000000000".into()),
            compare: Some("previous-period".into()),
            ..ScopeArgs::default()
        };
        let mut short_scope = serde_json::Map::new();
        apply_scope_args(&mut short_scope, &short_abs, 2_000_000_000_000).unwrap();
        assert_eq!(
            short_scope["compare"],
            json!({
                "kind": "custom",
                "filters": [],
                "time_range": {
                    "kind": "absolute",
                    "start_time": 970_000_000_000_i64,
                    "end_time": 1_000_000_000_000_i64,
                }
            })
        );

        let max_rel = ScopeArgs {
            since: Some("366d".into()),
            compare: Some("previous-period".into()),
            ..ScopeArgs::default()
        };
        let mut max_scope = serde_json::Map::new();
        let now_ns = 2_000_000_000_000_000_000_i64;
        apply_scope_args(&mut max_scope, &max_rel, now_ns).unwrap();
        let dur_ns = 366_i64 * 86_400 * 1_000_000_000;
        let start = now_ns - dur_ns;
        assert_eq!(
            max_scope["time_range"],
            json!({
                "kind": "absolute",
                "start_time": start,
                "end_time": now_ns,
            })
        );
        assert_eq!(
            max_scope["compare"],
            json!({
                "kind": "custom",
                "filters": [],
                "time_range": {
                    "kind": "absolute",
                    "start_time": start - dur_ns,
                    "end_time": start,
                }
            })
        );

        let over_max = ScopeArgs {
            since: Some("367d".into()),
            compare: Some("previous-period".into()),
            ..ScopeArgs::default()
        };
        assert!(apply_scope_args(&mut serde_json::Map::new(), &over_max, now_ns).is_err());

        let under_min = ScopeArgs {
            since: Some("30s".into()),
            compare: Some("previous-period".into()),
            ..ScopeArgs::default()
        };
        assert!(apply_scope_args(&mut serde_json::Map::new(), &under_min, now_ns).is_err());

        assert_eq!(
            parse_compare("rest-of-group", 3600).unwrap(),
            json!({ "kind": "rest_of_group" })
        );
        assert_eq!(
            parse_compare("shift:30m", 3600).unwrap(),
            json!({ "kind": "shift", "offset_secs": 1800 })
        );
    }

    #[test]
    fn formats_services_by_machine_and_over_time_responses() {
        let by_machine = json!({
            "timestampsNs": [1000, 2000],
            "bucketNs": 60_000_000_000_i64,
            "unit": "percent",
            "median": 12.5,
            "machines": [{
                "machineId": 7,
                "hostname": "co-us1-c19",
                "environment": "prod",
                "overall": 42.25,
                "distanceFromMedian": 29.75,
                "values": [40.0, 44.5]
            }],
            "blocks": 1,
            "prunedBlocks": 0,
            "cacheHits": 0,
            "locked": false
        });
        let rendered_machine = format_by_machine(&by_machine, 10);
        assert!(
            rendered_machine.contains("co-us1-c19"),
            "{rendered_machine}"
        );
        assert!(rendered_machine.contains("42.25%"), "{rendered_machine}");
        assert!(rendered_machine.contains("29.75%"), "{rendered_machine}");
        assert!(!rendered_machine.contains("0ns"), "{rendered_machine}");

        let over_time = json!({
            "timestampsNs": [1000, 2000],
            "bucketNs": 60_000_000_000_i64,
            "unit": "cores",
            "groupBy": "service.version",
            "series": [{
                "label": "v2.4.1",
                "values": [1.5, 2.5]
            }],
            "deploys": [],
            "blocks": 1,
            "prunedBlocks": 0,
            "cacheHits": 0,
            "locked": false
        });
        let rendered_ot = format_over_time(&over_time);
        assert!(
            rendered_ot.contains("Grouped by service.version"),
            "{rendered_ot}"
        );
        assert!(rendered_ot.contains("2.000 cores"), "{rendered_ot}");
        assert!(rendered_ot.contains("2.500 cores"), "{rendered_ot}");
        assert!(!rendered_ot.contains("ns"), "{rendered_ot}");
    }

    #[test]
    fn flat_flame_does_not_double_count_recursion_and_formats_negative_ns() {
        let flame = json!({
            "weight": 100.0,
            "samples": 10,
            "unit": "nanoseconds",
            "keys": [{ "name": "recur" }, { "name": "leaf" }],
            "own": [10.0, 20.0, 70.0],
            "total": [100.0, 90.0, 70.0],
            "key": [0, 0, 1],
            "depth": [0, 1, 2],
            "blocks": 1,
            "prunedBlocks": 0,
            "cacheHits": 0,
            "locked": false,
            "truncated": false
        });
        let rendered = format_flame(&flame, false, 10, 0.0);
        assert!(rendered.contains("100.00%"), "{rendered}");
        assert!(
            !rendered.contains("190.00%"),
            "must not double-count recursion: {rendered}"
        );
        assert_eq!(format_ns(-5_000_000.0), "-5.0ms");
    }

    #[test]
    fn compare_text_mode_prints_before_and_change_columns_across_profile_queries() {
        let flame = json!({
            "weight": 200_000_000.0,
            "baseWeight": 100_000_000.0,
            "samples": 20,
            "unit": "nanoseconds",
            "keys": [{ "name": "main" }, { "name": "hot" }, { "name": "gone" }],
            "own": [0.0, 200_000_000.0, 0.0],
            "total": [200_000_000.0, 200_000_000.0, 0.0],
            "baseOwn": [0.0, 50_000_000.0, 50_000_000.0],
            "baseTotal": [100_000_000.0, 50_000_000.0, 50_000_000.0],
            "key": [0, 1, 2],
            "depth": [0, 1, 1],
            "blocks": 2,
            "locked": false
        });
        let flat = format_flame(&flame, false, 10, 0.5);
        assert!(flat.contains("Before%"), "{flat}");
        assert!(flat.contains("Change"), "{flat}");
        assert!(flat.contains("+50.00pp  hot"), "{flat}");
        assert!(flat.contains("-50.00pp  gone"), "{flat}");
        assert!(flat.contains("before: 100.0ms"), "{flat}");

        let tree = format_flame(&flame, true, 10, 0.5);
        assert!(tree.contains("Before%"), "{tree}");
        assert!(tree.contains("Change"), "{tree}");
        assert!(tree.contains("+50.00pp    hot"), "{tree}");
        assert!(tree.contains("-50.00pp    gone"), "{tree}");

        let breakdown = json!({
            "dimension": "service.name",
            "unit": "nanoseconds",
            "total": 150_000_000.0,
            "baseTotal": 100_000_000.0,
            "rows": [
                {
                    "value": "orders",
                    "total": 150_000_000.0,
                    "share": 1.0,
                    "baseTotal": 100_000_000.0,
                    "delta": 50_000_000.0,
                    "deltaPct": 50.0
                }
            ],
            "locked": false
        });
        let rendered_bd = format_breakdown(&breakdown, 10);
        assert!(rendered_bd.contains("Before"), "{rendered_bd}");
        assert!(rendered_bd.contains("Change"), "{rendered_bd}");
        assert!(rendered_bd.contains("100.0ms"), "{rendered_bd}");
        assert!(rendered_bd.contains("+50.0ms (+50.0%)"), "{rendered_bd}");

        let over_time = json!({
            "unit": "cores",
            "groupBy": "service.name",
            "series": [{ "label": "api", "values": [2.0, 4.0] }],
            "compareSeries": [{ "label": "compare", "values": [1.0, 3.0] }],
            "locked": false
        });
        let rendered_ot = format_over_time(&over_time);
        assert!(
            rendered_ot.contains("Before (compare): 2.000 cores"),
            "{rendered_ot}"
        );
        assert!(
            rendered_ot.contains("Change: +1.000 cores (+50.0%)"),
            "{rendered_ot}"
        );
    }

    #[test]
    fn breakdown_400_unknown_dimension_error_is_extracted_cleanly() {
        let body = r#"{"error":"unknown breakdown dimension \"nope.dim\"; valid built-in dimensions are: service.name"}"#;
        let msg = super::super::cloud::extract_error(body);
        assert!(msg.contains("unknown breakdown dimension"), "{msg}");
        assert!(msg.contains("nope.dim"), "{msg}");
    }

    #[test]
    fn format_flame_prefers_exact_unpruned_function_totals_over_folded_tree() {
        // Folded flame tree lost 60% of `hot_leaf` into `[other]`, but exact fn* arrays retain 100%.
        let flame = json!({
            "weight": 1_000_000_000.0,
            "samples": 100,
            "unit": "nanoseconds",
            "keys": [
                { "name": "main" },
                { "name": "hot_leaf" },
                { "name": "[other]" },
                { "name": "folded_only" }
            ],
            "own": [0.0, 200_000_000.0, 800_000_000.0],
            "total": [1_000_000_000.0, 200_000_000.0, 800_000_000.0],
            "key": [0, 1, 2],
            "depth": [0, 1, 1],
            "fnKey": [1, 3, 0],
            "fnOwn": [700_000_000.0, 300_000_000.0, 0.0],
            "fnTotal": [700_000_000.0, 300_000_000.0, 1_000_000_000.0],
            "blocks": 1,
            "locked": false
        });
        let flat = format_flame(&flame, false, 10, 0.5);
        assert!(flat.contains("70.00%   70.00%  hot_leaf"), "{flat}");
        assert!(flat.contains("30.00%   30.00%  folded_only"), "{flat}");
        assert!(!flat.contains("[other]"), "{flat}");

        let mut agg = BTreeMap::new();
        assert!(crate::telemetry_cli::commands::accumulate_flame_samples(
            &flame, &mut agg
        ));
        assert_eq!(agg.get("hot_leaf").map(|v| v.1), Some(700_000_000.0));
        assert_eq!(agg.get("folded_only").map(|v| v.1), Some(300_000_000.0));
        assert!(!agg.contains_key("[other]"));
    }
}
