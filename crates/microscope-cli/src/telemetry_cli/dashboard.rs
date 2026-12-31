//! Dashboard JSON (`service-health.json`) loading and panel rendering.
//!
//! Narrows panel SQL by service and renders across all five shared projections
//! (`series`, `latency-budget`, `events`, `summary`, `profile`).

use std::collections::BTreeMap;
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use microscope_visual::project::{DataResult, Projection, RowsData};
use microscope_visual::selection::{Selection, TimeIntervalNs};
use microscope_visual::{
    BUILT_IN_VISUALIZERS_WASM, HostValue, ResolvedScene, ThemeMode, VisualEngine,
};
use serde::Deserialize;

use crate::present::kitty::{InteractiveOutcome, inline_tty_preflight, run_interactive_viewer};

use super::cross_signal::{
    DEFAULT_LIVE_TAIL_CAPACITY, LiveTailBuffer, executed_query_to_rows, load_correlated_profile,
    logs_from_query, logs_to_rows, selection_for_log, selection_for_profile_tree,
    selection_for_query_row, selection_for_span, spans_from_query, spans_to_waterfall_rows,
    target_has_profile,
};
use super::visual::{
    TelemetryView, TelemetryVisualController, build_projection_scene, try_render_inline_projection,
    write_selection_json,
};
use super::{EXIT_EMPTY, EXIT_OK, QueryTarget, QueryTargetArgs, VisualMode, execute_query};

/// Embedded `web/src/dashboards/service-health.json` dashboard definition.
pub const SERVICE_HEALTH_JSON: &str =
    include_str!("../../../../web/src/dashboards/service-health.json");

/// JSON specification matching `web/src/dashboards/service-health.json`.
#[derive(Clone, Debug, Deserialize)]
pub struct DashboardSpec {
    pub version: u32,
    pub title: String,
    pub panels: Vec<DashboardPanelSpec>,
}

/// One panel inside a dashboard JSON file (e.g. `service-health.json`).
#[derive(Clone, Debug, Deserialize)]
pub struct DashboardPanelSpec {
    pub id: String,
    pub title: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub sql: Option<String>,
    #[serde(default)]
    pub profile: Option<String>,
    pub view: String,
    #[serde(default)]
    pub options: BTreeMap<String, serde_json::Value>,
}

/// Parses the embedded `service-health.json` dashboard specification.
pub fn load_service_health_dashboard() -> Result<DashboardSpec> {
    serde_json::from_str(SERVICE_HEALTH_JSON).context("invalid embedded service-health.json")
}

/// Narrows a dashboard panel's SQL query by `service` using `microscope_sql`.
fn narrow_panel_sql(sql: &str, service: Option<&str>) -> Result<String> {
    let Some(svc) = service.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(sql.to_owned());
    };
    let mut query = microscope_sql::parse(sql).map_err(|e| anyhow::anyhow!("{e}"))?;
    query.narrow(Some(svc), None, None, None, None);
    Ok(microscope_sql::format_query(&query))
}

fn panel_host_options(panel: &DashboardPanelSpec) -> BTreeMap<String, HostValue> {
    panel
        .options
        .iter()
        .filter_map(|(k, v)| match v {
            serde_json::Value::Number(n) => n.as_f64().map(|f| (k.clone(), HostValue::Num(f))),
            serde_json::Value::String(s) => Some((k.clone(), HostValue::Str(s.clone()))),
            serde_json::Value::Bool(b) => Some((k.clone(), HostValue::Bool(*b))),
            _ => None,
        })
        .collect()
}

/// Renders one [`DashboardPanelSpec`] through shared visual projections.
///
/// Supports `service-health.json` panels across `series`, `latency-budget`,
/// `events`, `summary`, and `profile`, narrowing SQL by `service` when given
/// and returning `(Option<ResolvedScene>, Option<Selection>)`.
pub fn render_dashboard_panel(
    target: &QueryTarget,
    panel: &DashboardPanelSpec,
    interval: TimeIntervalNs,
    service: Option<&str>,
    theme: ThemeMode,
    width: f64,
    height: f64,
) -> Result<(Option<ResolvedScene>, Option<Selection>)> {
    let projection = Projection::parse(&panel.view)
        .with_context(|| format!("unknown dashboard view '{}'", panel.view))?;
    let engine = VisualEngine::new();
    let compiled = engine
        .compile(BUILT_IN_VISUALIZERS_WASM)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let options = panel_host_options(panel);

    if panel.profile.is_some() || projection.as_profile_mark().is_some() {
        let Some(correlated) = load_correlated_profile(target, service, None, None, interval)
        else {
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
            &compiled,
            projection,
            &BTreeMap::new(),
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
    let has_prof = target_has_profile(target);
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
        &compiled,
        projection,
        &BTreeMap::new(),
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

/// Runs `microscope metrics --service-health` for a single selected (or first
/// populated) panel from `service-health.json`, supporting `--selection-json`,
/// `--visual=inline|interactive`, and text fallback.
#[expect(
    clippy::too_many_lines,
    reason = "dispatches service-health.json panels across selection-json, inline, interactive, and text output"
)]
pub fn run_service_health_panels(
    target: &QueryTarget,
    service: Option<&str>,
    window: (i64, i64),
    args: &QueryTargetArgs,
) -> Result<ExitCode> {
    let spec = load_service_health_dashboard()?;
    let interval =
        TimeIntervalNs::new(i128::from(window.0), i128::from(window.1)).unwrap_or_else(|| {
            TimeIntervalNs {
                from_ns: i128::from(window.0),
                to_ns: i128::from(window.0).saturating_add(1),
            }
        });
    let panel = if let Some(sel_id) = args
        .select
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        spec.panels
            .iter()
            .find(|p| p.id == sel_id || p.title.eq_ignore_ascii_case(sel_id))
            .with_context(|| {
                let ids: Vec<&str> = spec.panels.iter().map(|p| p.id.as_str()).collect();
                format!(
                    "unknown service-health panel '{sel_id}'; available: {}",
                    ids.join(", ")
                )
            })?
    } else {
        spec.panels
            .iter()
            .find(|p| p.id == "spans")
            .or_else(|| spec.panels.first())
            .context("service-health.json defines no panels")?
    };

    if args.selection_json {
        let (_, sel) = render_dashboard_panel(
            target,
            panel,
            interval,
            service,
            ThemeMode::Dark,
            800.0,
            260.0,
        )?;
        let Some(selection) = sel else {
            return Ok(ExitCode::from(EXIT_EMPTY));
        };
        write_selection_json(&selection)?;
        return Ok(ExitCode::from(EXIT_OK));
    }

    let projection = Projection::parse(&panel.view)
        .with_context(|| format!("unknown dashboard view '{}'", panel.view))?;
    let options = panel_host_options(panel);

    if let Some(mode) = args.visual {
        if panel.profile.is_some() || projection.as_profile_mark().is_some() {
            let Some(correlated) = load_correlated_profile(target, service, None, None, interval)
            else {
                return Ok(ExitCode::from(EXIT_EMPTY));
            };
            match mode {
                VisualMode::Inline => {
                    if try_render_inline_projection(
                        projection,
                        &BTreeMap::new(),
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
                        &BTreeMap::new(),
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
                                fields: BTreeMap::new(),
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
    }

    // Text fallback: print panel summary.
    for p in &spec.panels {
        println!("{:<16} {:<10} {}", p.id, p.view, p.title);
    }
    Ok(ExitCode::from(EXIT_OK))
}
