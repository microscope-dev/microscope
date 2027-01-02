//! Dashboard JSON loading, validation, local bucket adaptation, remote
//! `/api/dashboards` fetching, and panel rendering across all shared projections.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use microscope_visual::project::{DataResult, Projection, RowsData};
use microscope_visual::selection::{Selection, TimeIntervalNs};
use microscope_visual::{
    BUILT_IN_VISUALIZERS_WASM, CompiledVisualModule, HostValue, ResolvedScene, ThemeMode,
    VisualEngine,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use microscope_cloud_wire::wire::Server;

use crate::cli::auth::http_agent;
use crate::cli::cloud::{CONTROL_TIMEOUT, get_json_authed, post_json_authed};
use crate::cli::profile::StacksArg;
use crate::present::kitty::{InteractiveOutcome, inline_tty_preflight, run_interactive_viewer};

use super::cross_signal::{
    CorrelatedProfile, DEFAULT_LIVE_TAIL_CAPACITY, LiveTailBuffer, executed_query_to_rows,
    load_correlated_profile_with_look, logs_from_query, logs_to_rows, selection_for_log,
    selection_for_profile_tree, selection_for_query_row, selection_for_span, spans_from_query,
    spans_to_waterfall_rows, target_has_profile,
};
use super::fleet_visual::fleet_flame_tree;
use super::visual::{
    TelemetryView, TelemetryVisualController, build_projection_scene, require_visual_or_exit,
    try_render_inline_projection, write_selection_json,
};
use super::{EXIT_EMPTY, EXIT_OK, QueryTarget, QueryTargetArgs, VisualMode, execute_query};

/// Embedded `web/src/dashboards/service-health.json` dashboard definition.
pub const SERVICE_HEALTH_JSON: &str =
    include_str!("../../../../web/src/dashboards/service-health.json");

/// Embedded `web/src/dashboards/profile-comparison.json` dashboard definition.
pub const PROFILE_COMPARISON_JSON: &str =
    include_str!("../../../../web/src/dashboards/profile-comparison.json");

/// Embedded `web/src/dashboards/capture.json` dashboard definition.
pub const CAPTURE_DASHBOARD_JSON: &str =
    include_str!("../../../../web/src/dashboards/capture.json");

/// Names of built-in portable dashboard templates bundled in the CLI.
pub const BUILTIN_DASHBOARD_NAMES: &[&str] = &["service-health", "profile-comparison", "capture"];

/// Panel view specification: either a bare mark name (`"bars"`) or an object
/// (`{ "mark": "latency", "fields": {...}, "panelHeight": 280, "above": 200 }`).
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum ViewSpec {
    Short(String),
    Full(ViewObject),
}

/// Object form of a dashboard panel's `view` field.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct ViewObject {
    pub mark: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, String>,
    #[serde(
        default,
        rename = "panelHeight",
        skip_serializing_if = "Option::is_none"
    )]
    pub panel_height: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explorer: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl ViewSpec {
    #[must_use]
    pub const fn mark(&self) -> &str {
        match self {
            Self::Short(m) => m.as_str(),
            Self::Full(obj) => obj.mark.as_str(),
        }
    }

    #[must_use]
    pub fn fields(&self) -> BTreeMap<String, String> {
        match self {
            Self::Short(_) => BTreeMap::new(),
            Self::Full(obj) => obj.fields.clone(),
        }
    }

    #[must_use]
    pub fn panel_height(&self) -> Option<f64> {
        match self {
            Self::Short(_) => None,
            Self::Full(obj) => obj.panel_height.map(|h| h.clamp(120.0, 1200.0)),
        }
    }

    #[must_use]
    pub fn focus(&self) -> Option<&str> {
        match self {
            Self::Short(_) => None,
            Self::Full(obj) => obj.focus.as_deref(),
        }
    }

    #[must_use]
    pub fn digest(&self) -> Option<&str> {
        match self {
            Self::Short(_) => None,
            Self::Full(obj) => obj.digest.as_deref(),
        }
    }

    #[must_use]
    pub fn host_options(&self) -> BTreeMap<String, HostValue> {
        let mut out = BTreeMap::new();
        if let Self::Full(obj) = self {
            for (k, v) in &obj.extra {
                match v {
                    Value::Number(n) => {
                        if let Some(f) = n.as_f64() {
                            out.insert(k.clone(), HostValue::Num(f));
                        }
                    }
                    Value::String(s) => {
                        out.insert(k.clone(), HostValue::Str(s.clone()));
                    }
                    Value::Bool(b) => {
                        out.insert(k.clone(), HostValue::Bool(*b));
                    }
                    _ => {}
                }
            }
        }
        out
    }
}

/// JSON specification matching `web/src/dashboards/schema.json` (version 1).
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct DashboardSpec {
    pub version: u32,
    pub title: String,
    pub panels: Vec<DashboardPanelSpec>,
}

/// One panel inside a dashboard JSON file (e.g. `service-health.json`).
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct DashboardPanelSpec {
    pub id: String,
    pub title: String,
    #[serde(default = "default_panel_width")]
    pub width: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sql: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub view: ViewSpec,
}

const fn default_panel_width() -> u32 {
    12
}

impl DashboardPanelSpec {
    #[must_use]
    pub fn is_profile(&self) -> bool {
        self.profile.is_some()
            || Projection::parse(self.view.mark()).is_some_and(|p| p.as_profile_mark().is_some())
    }
}

/// Summary row returned by `GET /api/dashboards`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDashboardRecord {
    pub id: String,
    pub builtin: bool,
    pub org_id: i64,
    #[serde(default)]
    pub project_id: Option<i64>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub owner_username: Option<String>,
    #[serde(default)]
    pub updated_at: Option<i64>,
}

/// Response body of `GET /api/dashboards`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteDashboardsList {
    pub org_id: i64,
    pub dashboards: Vec<RemoteDashboardRecord>,
}

/// Bucket interval spec matching `web/src/dashboards/bucket.ts`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BucketSpec {
    pub interval: &'static str,
    pub per_label: &'static str,
}

const BUCKET_LADDER: &[(i128, &str, &str)] = &[
    (100_000_000, "100 milliseconds", "per 100 ms"),
    (250_000_000, "250 milliseconds", "per 250 ms"),
    (500_000_000, "500 milliseconds", "per 500 ms"),
    (1_000_000_000, "1 second", "per second"),
    (2_000_000_000, "2 seconds", "per 2 seconds"),
    (5_000_000_000, "5 seconds", "per 5 seconds"),
    (10_000_000_000, "10 seconds", "per 10 seconds"),
    (15_000_000_000, "15 seconds", "per 15 seconds"),
    (30_000_000_000, "30 seconds", "per 30 seconds"),
    (60_000_000_000, "1 minute", "per minute"),
    (300_000_000_000, "5 minutes", "per 5 minutes"),
    (900_000_000_000, "15 minutes", "per 15 minutes"),
    (3_600_000_000_000, "1 hour", "per hour"),
];

const DEFAULT_BUCKET: BucketSpec = BucketSpec {
    interval: "1 minute",
    per_label: "per minute",
};

/// Picks a `time_bucket` interval targeting ~15 bars across `duration_ns`.
#[must_use]
pub fn pick_bucket(duration_ns: Option<i128>) -> BucketSpec {
    let Some(span) = duration_ns.filter(|&d| d > 0) else {
        return DEFAULT_BUCKET;
    };
    let target = span / 15;
    for &(ns, interval, per_label) in BUCKET_LADDER {
        if ns >= target {
            return BucketSpec {
                interval,
                per_label,
            };
        }
    }
    let &(_, interval, per_label) = BUCKET_LADDER.last().unwrap_or(&(0, "1 hour", "per hour"));
    BucketSpec {
        interval,
        per_label,
    }
}

/// Adapts default `'1 minute'` `time_bucket(ts, '1 minute')` SQL queries and
/// trailing `"per minute"` panel titles to a local run's duration.
#[must_use]
pub fn adapt_dashboard_buckets(spec: &DashboardSpec, duration_ns: Option<i128>) -> DashboardSpec {
    let bucket = pick_bucket(duration_ns);
    if bucket.interval == DEFAULT_BUCKET.interval {
        return spec.clone();
    }
    let mut out = spec.clone();
    for panel in &mut out.panels {
        let Some(sql) = panel.sql.as_deref() else {
            continue;
        };
        if let Some(rewritten) = replace_one_minute_bucket(sql, bucket.interval) {
            panel.sql = Some(rewritten);
            panel.title = replace_trailing_per_minute(&panel.title, bucket.per_label);
        }
    }
    out
}

fn replace_one_minute_bucket(sql: &str, interval: &str) -> Option<String> {
    let lower = sql.to_ascii_lowercase();
    let needle = "time_bucket";
    let mut out = String::with_capacity(sql.len() + 16);
    let mut pos = 0;
    let mut changed = false;

    while let Some(rel) = lower[pos..].find(needle) {
        let start = pos + rel;
        let after_name = start + needle.len();
        let rest = &lower[after_name..];
        let ws1 = rest.len() - rest.trim_start().len();
        let Some(open_paren) = rest[ws1..].strip_prefix('(') else {
            out.push_str(&sql[pos..after_name]);
            pos = after_name;
            continue;
        };
        let Some(close_rel) = open_paren.find(')') else {
            out.push_str(&sql[pos..after_name]);
            pos = after_name;
            continue;
        };
        let args_lower = &open_paren[..close_rel];
        let parts: Vec<&str> = args_lower.split(',').map(str::trim).collect();
        if parts.as_slice() == ["ts", "'1 minute'"] {
            out.push_str(&sql[pos..start]);
            out.push_str("time_bucket(ts, '");
            out.push_str(interval);
            out.push_str("')");
            pos = after_name + ws1 + 1 + close_rel + 1;
            changed = true;
        } else {
            out.push_str(&sql[pos..after_name]);
            pos = after_name;
        }
    }

    if !changed {
        return None;
    }
    out.push_str(&sql[pos..]);
    Some(out)
}

fn replace_trailing_per_minute(title: &str, per_label: &str) -> String {
    let lower = title.to_ascii_lowercase();
    let suffix = "per minute";
    if lower.ends_with(suffix) {
        let prefix_len = title.len().saturating_sub(suffix.len());
        let prev = prefix_len
            .checked_sub(1)
            .and_then(|i| title.as_bytes().get(i))
            .copied();
        let boundary = prev.is_none_or(|b| !b.is_ascii_alphanumeric() && b != b'_');
        if boundary {
            return format!("{}{per_label}", &title[..prefix_len]);
        }
    }
    title.to_owned()
}

/// Parses and validates a portable dashboard JSON string against
/// `microscope_data::view::validate_dashboard`.
pub fn parse_and_validate_dashboard(raw: &str) -> Result<DashboardSpec> {
    let val: Value = serde_json::from_str(raw).context("invalid dashboard JSON")?;
    microscope_data::view::validate_dashboard(&val)
        .map_err(|err| anyhow::anyhow!("invalid dashboard: {err}"))?;
    serde_json::from_value(val).context("failed to deserialize validated dashboard")
}

/// Loads a built-in portable dashboard template by name.
#[must_use]
pub fn load_builtin_dashboard(name: &str) -> Option<Result<DashboardSpec>> {
    let raw = match name {
        "service-health" => SERVICE_HEALTH_JSON,
        "profile-comparison" => PROFILE_COMPARISON_JSON,
        "capture" => CAPTURE_DASHBOARD_JSON,
        _ => return None,
    };
    Some(parse_and_validate_dashboard(raw))
}

/// Parses the embedded `service-health.json` dashboard specification.
pub fn load_service_health_dashboard() -> Result<DashboardSpec> {
    parse_and_validate_dashboard(SERVICE_HEALTH_JSON)
        .context("invalid embedded service-health.json")
}

/// Discovers repo-local `.microscope/dashboards/*.json` files sorted by stem.
#[must_use]
pub fn discover_project_dashboards(project_root: &Path) -> Vec<(String, PathBuf)> {
    let dir = project_root.join(".microscope/dashboards");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("json")
            && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
        {
            found.push((stem.to_owned(), path));
        }
    }
    found.sort_by(|a, b| a.0.cmp(&b.0));
    found
}

/// Fetches the list of dashboards (`GET /api/dashboards`) from a Microscope server.
pub fn fetch_remote_dashboards_list(
    server: &Server,
    token: &str,
    ca_file: Option<&Path>,
    org_id: Option<i64>,
) -> Result<RemoteDashboardsList> {
    let agent = http_agent(CONTROL_TIMEOUT, ca_file)?;
    let path = org_id.map_or_else(
        || "/api/dashboards".to_owned(),
        |org| format!("/api/dashboards?org={org}"),
    );
    let val = get_json_authed(&agent, server, token, &path)?;
    serde_json::from_value(val).context("unexpected /api/dashboards response")
}

fn encode_path_segment(raw: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// Fetches and validates one dashboard (`GET /api/dashboards/{id}`) from a server.
pub fn fetch_remote_dashboard(
    server: &Server,
    token: &str,
    ca_file: Option<&Path>,
    id: &str,
    org_id: Option<i64>,
) -> Result<DashboardSpec> {
    let agent = http_agent(CONTROL_TIMEOUT, ca_file)?;
    let encoded_id = encode_path_segment(id);
    let path = org_id.map_or_else(
        || format!("/api/dashboards/{encoded_id}"),
        |org| format!("/api/dashboards/{encoded_id}?org={org}"),
    );
    let val = get_json_authed(&agent, server, token, &path)?;
    microscope_data::view::validate_dashboard(&val)
        .map_err(|err| anyhow::anyhow!("server returned invalid dashboard '{id}': {err}"))?;
    serde_json::from_value(val)
        .with_context(|| format!("failed to deserialize remote dashboard '{id}'"))
}

/// Narrows a dashboard panel's SQL query by `service` using `microscope_sql`.
pub fn narrow_panel_sql(sql: &str, service: Option<&str>) -> Result<String> {
    let Some(svc) = service.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(sql.to_owned());
    };
    let mut query = microscope_sql::parse(sql).map_err(|e| anyhow::anyhow!("{e}"))?;
    query.narrow(Some(svc), None, None, None, None);
    Ok(microscope_sql::format_query(&query))
}

/// Loads a `profile: "cpu"` panel's tree from either a local `.usprof` run or a
/// remote Microscope server (`POST /api/query/flame`).
pub fn load_panel_profile(
    target: &QueryTarget,
    service: Option<&str>,
    interval: TimeIntervalNs,
    selection_fn: Option<&str>,
    stacks: StacksArg,
) -> Result<Option<CorrelatedProfile>> {
    match target {
        QueryTarget::LocalUds { .. } | QueryTarget::LocalDuckDb { .. } => Ok(
            load_correlated_profile_with_look(target, service, None, None, interval, stacks.look()),
        ),
        QueryTarget::Remote {
            server,
            token,
            ca_file,
            org,
            project,
        } => {
            let (srv, _) = Server::parse(server)?;
            let agent = http_agent(CONTROL_TIMEOUT, ca_file.as_deref())?;
            let mut filters = Vec::new();
            if let Some(svc) = service.map(str::trim).filter(|s| !s.is_empty()) {
                filters.push(json!({ "dimension": "service.name", "value": svc }));
            }
            let start_ns = i64::try_from(interval.from_ns).unwrap_or(0);
            let end_ns = i64::try_from(interval.to_ns).unwrap_or(i64::MAX);
            let mut scope = serde_json::Map::new();
            if let Some(org_id) = org.as_deref().and_then(|s| s.parse::<i64>().ok()) {
                scope.insert("org_id".to_owned(), json!(org_id));
            }
            if let Some(pid) = project {
                scope.insert("project_ids".to_owned(), json!([pid]));
            }
            scope.insert("filters".to_owned(), Value::Array(filters));
            scope.insert(
                "time_range".to_owned(),
                json!({
                    "kind": "absolute",
                    "start_time": start_ns,
                    "end_time": end_ns,
                }),
            );
            if let Some(fn_name) = selection_fn.map(str::trim).filter(|s| !s.is_empty()) {
                scope.insert(
                    "selection".to_owned(),
                    json!({ "kind": "function", "name": fn_name }),
                );
            }
            let req_body = json!({ "scope": Value::Object(scope) });
            let resp = post_json_authed(&agent, &srv, token, "/api/query/flame", &req_body)?;
            let tree = fleet_flame_tree(&resp);
            if tree.frames.is_empty() {
                return Ok(None);
            }
            let samples = resp.get("samples").and_then(Value::as_u64).unwrap_or(0);
            Ok(Some(CorrelatedProfile {
                tree,
                sample_count: samples,
                service: service.map(str::to_owned),
                interval_ns: interval,
            }))
        }
    }
}

/// Renders one [`DashboardPanelSpec`] using a pre-compiled built-in visualizers module.
#[expect(
    clippy::too_many_arguments,
    reason = "single authoritative panel renderer shared by inline, selection-json, and board"
)]
pub fn render_dashboard_panel_with(
    compiled: &CompiledVisualModule,
    target: &QueryTarget,
    panel: &DashboardPanelSpec,
    interval: TimeIntervalNs,
    service: Option<&str>,
    theme: ThemeMode,
    width: f64,
    height: f64,
    stacks: StacksArg,
) -> Result<(Option<ResolvedScene>, Option<Selection>)> {
    let projection = Projection::parse(panel.view.mark())
        .with_context(|| format!("unknown dashboard view '{}'", panel.view.mark()))?;
    let options = panel.view.host_options();
    let fields = panel.view.fields();

    if panel.is_profile() {
        let Some(correlated) = load_panel_profile(target, service, interval, None, stacks)? else {
            return Ok((None, None));
        };
        let sel = selection_for_profile_tree(
            &correlated.tree,
            0,
            Some(interval),
            Some(correlated.sample_count),
            &format!("dashboard.{}", panel.id),
            1,
        );
        let scene = build_projection_scene(
            compiled,
            projection,
            &fields,
            &DataResult::Tree(correlated.tree),
            width,
            0.0,
            height,
            &options,
            theme,
        )
        .map_err(|e| anyhow::anyhow!("{e}"))?
        .map(|(s, _, _)| s);
        return Ok((scene, sel));
    }

    let raw_sql = panel
        .sql
        .as_deref()
        .with_context(|| format!("panel '{}' has neither sql nor profile", panel.id))?;
    let sql = narrow_panel_sql(raw_sql, service)?;
    let from_i64 = i64::try_from(interval.from_ns).unwrap_or(0);
    let to_i64 = i64::try_from(interval.to_ns).unwrap_or(i64::MAX);
    let executed = execute_query(target, &sql, from_i64, to_i64)?;
    if executed.rows.is_empty() {
        return Ok((None, None));
    }
    let has_prof = target_has_profile(target) || matches!(target, QueryTarget::Remote { .. });
    let (rows, sel): (RowsData, Option<Selection>) = match projection {
        Projection::Waterfall | Projection::Traces => {
            let spans = spans_from_query(&executed, Some(interval));
            let s = spans
                .first()
                .map(|sp| selection_for_span(sp, 0, Some(interval), has_prof, 1));
            let r = if projection == Projection::Waterfall {
                spans_to_waterfall_rows(&spans, Some(interval))
            } else {
                executed_query_to_rows(&executed)
            };
            (r, s)
        }
        Projection::Logs => {
            let logs = logs_from_query(&executed, Some(interval));
            let s = logs.first().map(|l| selection_for_log(l, 0, 1));
            (logs_to_rows(&logs, Some(interval)), s)
        }
        _ => {
            let s = selection_for_query_row(
                &format!("dashboard.{}", panel.id),
                &executed,
                0,
                Some(interval),
                1,
            );
            (executed_query_to_rows(&executed), s)
        }
    };
    let scene = build_projection_scene(
        compiled,
        projection,
        &fields,
        &DataResult::Rows(rows),
        width,
        0.0,
        height,
        &options,
        theme,
    )
    .map_err(|e| anyhow::anyhow!("{e}"))?
    .map(|(s, _, _)| s);
    Ok((scene, sel))
}

/// Renders one [`DashboardPanelSpec`] through shared visual projections.
pub fn render_dashboard_panel(
    target: &QueryTarget,
    panel: &DashboardPanelSpec,
    interval: TimeIntervalNs,
    service: Option<&str>,
    theme: ThemeMode,
    width: f64,
    height: f64,
) -> Result<(Option<ResolvedScene>, Option<Selection>)> {
    let engine = VisualEngine::new();
    let compiled = engine
        .compile(BUILT_IN_VISUALIZERS_WASM)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    render_dashboard_panel_with(
        &compiled,
        target,
        panel,
        interval,
        service,
        theme,
        width,
        height,
        StacksArg::Code,
    )
}

/// Runs a single selected panel from `spec` in `--selection-json`, `--visual=inline`,
/// `--visual=interactive`, or text summary mode.
#[expect(
    clippy::too_many_lines,
    reason = "dispatches dashboard panels across selection-json, inline, interactive, and text output"
)]
pub fn run_dashboard_panels(
    spec: &DashboardSpec,
    target: &QueryTarget,
    service: Option<&str>,
    window: (i64, i64),
    panel_selector: Option<&str>,
    stacks: StacksArg,
    args: &QueryTargetArgs,
) -> Result<ExitCode> {
    if let Some(mode) = args.visual
        && let Err(code) = require_visual_or_exit(mode)
    {
        return Ok(code);
    }
    let interval =
        TimeIntervalNs::new(i128::from(window.0), i128::from(window.1)).unwrap_or_else(|| {
            TimeIntervalNs {
                from_ns: i128::from(window.0),
                to_ns: i128::from(window.0).saturating_add(1),
            }
        });
    let selected_id = panel_selector
        .or(args.select.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let panel = if let Some(sel_id) = selected_id {
        spec.panels
            .iter()
            .find(|p| p.id == sel_id || p.title.eq_ignore_ascii_case(sel_id))
            .with_context(|| {
                let ids: Vec<&str> = spec.panels.iter().map(|p| p.id.as_str()).collect();
                format!(
                    "unknown dashboard panel '{sel_id}'; available: {}",
                    ids.join(", ")
                )
            })?
    } else {
        spec.panels
            .iter()
            .find(|p| p.id == "spans")
            .or_else(|| spec.panels.first())
            .context("dashboard defines no panels")?
    };

    if args.selection_json {
        let engine = VisualEngine::new();
        let compiled = engine
            .compile(BUILT_IN_VISUALIZERS_WASM)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let (_, sel) = render_dashboard_panel_with(
            &compiled,
            target,
            panel,
            interval,
            service,
            ThemeMode::Dark,
            800.0,
            260.0,
            stacks,
        )?;
        let Some(selection) = sel else {
            return Ok(ExitCode::from(EXIT_EMPTY));
        };
        write_selection_json(&selection)?;
        return Ok(ExitCode::from(EXIT_OK));
    }

    let projection = Projection::parse(panel.view.mark())
        .with_context(|| format!("unknown dashboard view '{}'", panel.view.mark()))?;
    let options = panel.view.host_options();
    let fields = panel.view.fields();

    if let Some(mode) = args.visual {
        if panel.is_profile() {
            let Some(correlated) = load_panel_profile(target, service, interval, None, stacks)?
            else {
                return Ok(ExitCode::from(EXIT_EMPTY));
            };
            match mode {
                VisualMode::Inline => {
                    if try_render_inline_projection(
                        projection,
                        &fields,
                        &DataResult::Tree(correlated.tree),
                        &options,
                        14,
                    )? {
                        return Ok(ExitCode::from(EXIT_OK));
                    }
                }
                VisualMode::Interactive => {
                    if inline_tty_preflight() {
                        let mut ctrl = TelemetryVisualController::new(
                            target.clone(),
                            TelemetryView::Profile {
                                projection,
                                correlated,
                                selected: 0,
                            },
                        )
                        .map_err(|e| anyhow::anyhow!("{e}"))?;
                        if run_interactive_viewer(&mut ctrl)? == InteractiveOutcome::Completed {
                            return Ok(ExitCode::from(EXIT_OK));
                        }
                    }
                }
            }
        } else if let Some(raw_sql) = panel.sql.as_deref() {
            let sql = narrow_panel_sql(raw_sql, service)?;
            let executed = execute_query(target, &sql, window.0, window.1)?;
            if executed.rows.is_empty() {
                return Ok(ExitCode::from(EXIT_EMPTY));
            }
            match mode {
                VisualMode::Inline => {
                    let rows = match projection {
                        Projection::Waterfall => spans_to_waterfall_rows(
                            &spans_from_query(&executed, Some(interval)),
                            Some(interval),
                        ),
                        Projection::Logs => logs_to_rows(
                            &logs_from_query(&executed, Some(interval)),
                            Some(interval),
                        ),
                        _ => executed_query_to_rows(&executed),
                    };
                    if try_render_inline_projection(
                        projection,
                        &fields,
                        &DataResult::Rows(rows),
                        &options,
                        14,
                    )? {
                        return Ok(ExitCode::from(EXIT_OK));
                    }
                }
                VisualMode::Interactive => {
                    if inline_tty_preflight() {
                        let view = match projection {
                            Projection::Waterfall => TelemetryView::Waterfall {
                                spans: spans_from_query(&executed, Some(interval)),
                                selected: 0,
                                scope_interval: Some(interval),
                                scroll_px: 0.0,
                            },
                            Projection::Logs => TelemetryView::Logs {
                                buffer: LiveTailBuffer::from_initial(
                                    DEFAULT_LIVE_TAIL_CAPACITY,
                                    logs_from_query(&executed, Some(interval)),
                                ),
                                selected: 0,
                                scope_interval: Some(interval),
                                scroll_px: 0.0,
                            },
                            _ => TelemetryView::Query {
                                view_id: format!("dashboard.{}", panel.id),
                                projection,
                                query: executed,
                                fields,
                                options,
                                selected: 0,
                                scroll_px: 0.0,
                            },
                        };
                        let mut ctrl = TelemetryVisualController::new(target.clone(), view)
                            .map_err(|e| anyhow::anyhow!("{e}"))?;
                        if run_interactive_viewer(&mut ctrl)? == InteractiveOutcome::Completed {
                            return Ok(ExitCode::from(EXIT_OK));
                        }
                    }
                }
            }
        }
        eprintln!("error: terminal could not complete --visual rendering");
        return Ok(ExitCode::from(
            crate::present::kitty::EXIT_UNSUPPORTED_VISUAL,
        ));
    }

    // Text summary output (default when --visual is not passed).
    println!("{} ({} panels)", spec.title, spec.panels.len());
    for p in &spec.panels {
        println!("  {:<18} {:<12} {}", p.id, p.view.mark(), p.title);
    }
    Ok(ExitCode::from(EXIT_OK))
}

/// Runs `microscope metrics --service-health` for a single selected panel from `service-health.json`.
pub fn run_service_health_panels(
    target: &QueryTarget,
    service: Option<&str>,
    window: (i64, i64),
    args: &QueryTargetArgs,
) -> Result<ExitCode> {
    let spec = load_service_health_dashboard()?;
    run_dashboard_panels(&spec, target, service, window, None, StacksArg::Code, args)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    const VALIDATION_CORPUS_JSON: &str =
        include_str!("../../../../web/src/dashboards/validation.json");

    fn gzip_bytes(raw: &[u8]) -> Vec<u8> {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(raw).expect("gzip write");
        enc.finish().expect("gzip finish")
    }

    fn read_full_http_request(stream: &mut std::net::TcpStream) -> String {
        let mut raw = Vec::with_capacity(4_096);
        let mut chunk = [0u8; 4_096];
        let mut header_end = None;
        let mut content_len = 0usize;
        loop {
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => break,
                Ok(n) => raw.extend_from_slice(&chunk[..n]),
            }
            if header_end.is_none()
                && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let end = pos + 4;
                header_end = Some(end);
                let headers = String::from_utf8_lossy(&raw[..end]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("content-length")
                    {
                        content_len = v.trim().parse::<usize>().unwrap_or(0);
                    }
                }
            }
            if let Some(end) = header_end
                && raw.len() >= end + content_len
            {
                break;
            }
        }
        String::from_utf8_lossy(&raw).into_owned()
    }

    fn spawn_mock_http(
        handler: impl Fn(String, String) -> (u16, &'static str, bool, Vec<u8>) + Send + 'static,
        max_requests: usize,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock http");
        let addr = listener.local_addr().expect("local addr");
        std::thread::spawn(move || {
            for _ in 0..max_requests {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let req = read_full_http_request(&mut stream);
                let first_line = req.lines().next().unwrap_or_default().to_owned();
                let (status, ctype, gz, body) = handler(first_line, req);
                let payload = if gz { gzip_bytes(&body) } else { body };
                let enc_hdr = if gz { "Content-Encoding: gzip\r\n" } else { "" };
                let head = format!(
                    "HTTP/1.1 {status} OK\r\nContent-Type: {ctype}\r\n{enc_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&payload);
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });
        format!("http://{addr}")
    }

    #[test]
    fn validation_corpus_and_object_view_specs_match_web_contract() {
        let corpus: Vec<Value> =
            serde_json::from_str(VALIDATION_CORPUS_JSON).expect("parse corpus");
        assert!(!corpus.is_empty());
        for (idx, case) in corpus.iter().enumerate() {
            let raw = serde_json::to_string(&case["file"]).expect("serialize");
            if case["error"].is_null() {
                let parsed = parse_and_validate_dashboard(&raw)
                    .unwrap_or_else(|e| panic!("valid case #{idx} failed: {e}"));
                assert_eq!(parsed.version, 1);
            } else {
                assert!(
                    parse_and_validate_dashboard(&raw).is_err(),
                    "invalid case #{idx} unexpectedly passed (expected {:?})",
                    case["error"]
                );
            }
        }

        // Verify all 3 embedded templates validate cleanly.
        for &name in BUILTIN_DASHBOARD_NAMES {
            let spec = load_builtin_dashboard(name)
                .expect("builtin present")
                .expect("builtin valid");
            assert!(!spec.panels.is_empty(), "{name} should have panels");
        }

        // Object ViewSpec preserves fields, panelHeight, focus, and extra options.
        let obj_json = r#"{
            "version": 1,
            "title": "Custom",
            "panels": [{
                "id": "lat",
                "title": "Latency",
                "width": 6,
                "sql": "SELECT ts, duration FROM spans",
                "view": {
                    "mark": "latency",
                    "fields": { "time": "ts", "value": "duration" },
                    "panelHeight": 320,
                    "above": 250
                }
            }]
        }"#;
        let spec = parse_and_validate_dashboard(obj_json).expect("object view valid");
        let view = &spec.panels[0].view;
        assert_eq!(view.mark(), "latency");
        assert_eq!(view.panel_height(), Some(320.0));
        assert_eq!(
            view.fields().get("value").map(String::as_str),
            Some("duration")
        );
        assert_eq!(
            view.host_options().get("above"),
            Some(&HostValue::Num(250.0))
        );
    }

    #[test]
    fn adapt_dashboard_buckets_and_project_discovery() {
        let base = load_service_health_dashboard().expect("service-health");
        let short = adapt_dashboard_buckets(&base, Some(15_000_000_000));
        assert_eq!(short.panels[0].title, "Requests per second");
        assert!(
            short.panels[0]
                .sql
                .as_deref()
                .unwrap_or_default()
                .contains("time_bucket(ts, '1 second')")
        );
        let unchanged = adapt_dashboard_buckets(&base, Some(900_000_000_000));
        assert_eq!(unchanged.panels[0].title, "Requests per minute");

        let dir =
            std::env::temp_dir().join(format!("microscope-dash-discover-{}", std::process::id()));
        let sub = dir.join(".microscope/dashboards");
        std::fs::create_dir_all(&sub).expect("mkdir");
        std::fs::write(sub.join("zebra.json"), SERVICE_HEALTH_JSON).expect("write zebra");
        std::fs::write(sub.join("alpha.json"), CAPTURE_DASHBOARD_JSON).expect("write alpha");
        std::fs::write(sub.join("ignore.txt"), "nope").expect("write txt");
        let found = discover_project_dashboards(&dir);
        let names: Vec<&str> = found.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["alpha", "zebra"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_dashboards_gzip_sql_and_flame_profile_roundtrip() {
        let base_url = spawn_mock_http(
            |first_line, req| {
                assert!(
                    req.to_ascii_lowercase()
                        .contains("authorization: bearer tok-test"),
                    "missing bearer auth in {req}"
                );
                assert!(
                    req.to_ascii_lowercase().contains("accept-encoding: gzip"),
                    "missing gzip accept in {req}"
                );
                if first_line.starts_with("GET /api/dashboards?org=7 ") {
                    let body = json!({
                        "orgId": 7,
                        "dashboards": [
                            { "id": "fleet-overview", "builtin": true, "orgId": 7, "projectId": null, "name": "Fleet overview", "description": "Built-in" },
                            { "id": "42", "builtin": false, "orgId": 7, "projectId": 3, "name": "Prod API", "description": "Saved" }
                        ]
                    });
                    (200, "application/json", true, body.to_string().into_bytes())
                } else if first_line.starts_with("GET /api/dashboards/42?org=7 ") {
                    (
                        200,
                        "application/json",
                        true,
                        CAPTURE_DASHBOARD_JSON.as_bytes().to_vec(),
                    )
                } else if first_line.starts_with("POST /api/query/sql ") {
                    let ndjson = concat!(
                        r#"{"type":"meta","schema_version":1,"engine":"clickhouse","physical_table":"spans","columns":[{"name":"t","type":"timestamp"},{"name":"value","type":"u64"}],"estimated_rows":1}"#,
                        "\n",
                        r#"{"type":"row","values":[1700000000000000000,42]}"#,
                        "\n"
                    );
                    (
                        200,
                        "application/x-ndjson",
                        true,
                        ndjson.as_bytes().to_vec(),
                    )
                } else if first_line.starts_with("POST /api/query/flame ") {
                    let flame = json!({
                        "nodes": 2,
                        "weight": 1000,
                        "samples": 10,
                        "unit": "nanoseconds",
                        "truncated": false,
                        "keys": [{ "name": "main" }, { "name": "serve_http" }],
                        "own": [100.0, 900.0],
                        "total": [1000.0, 900.0],
                        "key": [0, 1],
                        "depth": [0, 1]
                    });
                    (
                        200,
                        "application/json",
                        true,
                        flame.to_string().into_bytes(),
                    )
                } else {
                    (
                        404,
                        "application/json",
                        false,
                        b"{\"error\":\"not found\"}".to_vec(),
                    )
                }
            },
            4,
        );

        let (srv, _) = Server::parse(&base_url).expect("parse mock server");
        let listed = fetch_remote_dashboards_list(&srv, "tok-test", None, Some(7)).expect("list");
        assert_eq!(listed.org_id, 7);
        assert_eq!(listed.dashboards.len(), 2);
        assert_eq!(listed.dashboards[1].id, "42");

        let spec = fetch_remote_dashboard(&srv, "tok-test", None, "42", Some(7)).expect("get");
        assert_eq!(spec.version, 1);
        assert_eq!(spec.panels.len(), 2);

        let target = QueryTarget::Remote {
            server: base_url,
            token: "tok-test".to_owned(),
            ca_file: None,
            org: Some("7".to_owned()),
            project: Some(3),
        };
        let q = execute_query(
            &target,
            "SELECT ts AS t, count(*) AS value FROM spans",
            0,
            100,
        )
        .expect("gzip ndjson sql");
        assert_eq!(q.rows.len(), 1);
        assert_eq!(q.rows[0][1], json!(42));

        let interval = TimeIntervalNs::new(1_000, 2_000).expect("interval");
        let prof = load_panel_profile(&target, Some("api"), interval, None, StacksArg::Code)
            .expect("remote flame")
            .expect("non-empty profile");
        assert_eq!(prof.tree.frames.len(), 2);
        assert_eq!(prof.sample_count, 10);
    }
}
