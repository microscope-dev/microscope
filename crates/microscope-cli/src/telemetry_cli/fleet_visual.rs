//! Shared visual rendering and typed [`Selection`] extraction for fleet
//! profile commands (`flame`, `over-time`, `by-machine`, `breakdown`).

use std::collections::BTreeMap;

use anyhow::Result;
use microscope_visual::selection::{
    Selection, SelectionValue, TimeIntervalNs, sanitize_display_text,
};
use microscope_visual::{ColumnSpec, DataResult, ProfileFrame, ProfileTree, Projection, RowsData};
use serde_json::{Value, json};

use crate::present::kitty::{InteractiveOutcome, inline_tty_preflight, run_interactive_viewer};

use super::cross_signal::{CorrelatedProfile, selection_for_profile_tree};
use super::uds_server::ColumnJson;
use super::visual::{TelemetryView, TelemetryVisualController, try_render_inline_projection};
use super::{ExecutedQuery, QueryTarget, VisualMode};

/// Fleet profile command kind for shared visual/selection rendering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FleetVisualKind {
    Flame { tree: bool },
    OverTime,
    ByMachine,
    Breakdown,
    Dimensions,
}

/// Converts a fleet `/api/query/flame` JSON response into a [`ProfileTree`].
#[must_use]
pub fn fleet_flame_tree(resp: &Value) -> ProfileTree {
    let keys = resp.get("keys").and_then(Value::as_array);
    let own = resp.get("own").and_then(Value::as_array);
    let total = resp.get("total").and_then(Value::as_array);
    let base_total = resp.get("baseTotal").and_then(Value::as_array);
    let key_idx = resp.get("key").and_then(Value::as_array);
    let depth_arr = resp.get("depth").and_then(Value::as_array);
    let unit = resp
        .get("unit")
        .and_then(Value::as_str)
        .unwrap_or("nanoseconds")
        .to_owned();
    let n = key_idx.map_or(0, Vec::len);
    let mut frames = Vec::with_capacity(n);
    let mut parent_stack: Vec<usize> = Vec::new();
    for i in 0..n {
        let d = usize::try_from(
            depth_arr
                .and_then(|a| a.get(i))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )
        .unwrap_or(0);
        parent_stack.truncate(d);
        let parent = parent_stack.last().copied();
        let k = usize::try_from(
            key_idx
                .and_then(|a| a.get(i))
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )
        .unwrap_or(0);
        let name = keys
            .and_then(|a| a.get(k))
            .and_then(|e| e.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_owned();
        let idx = frames.len();
        frames.push(ProfileFrame {
            key: format!("f{idx}"),
            name: sanitize_display_text(&name),
            parent,
            depth: d,
            self_weight: own
                .and_then(|a| a.get(i))
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            inclusive: total
                .and_then(|a| a.get(i))
                .and_then(Value::as_f64)
                .unwrap_or(0.0),
            baseline: base_total.and_then(|a| a.get(i)).and_then(Value::as_f64),
        });
        parent_stack.push(idx);
    }
    ProfileTree {
        frames,
        unit,
        from_ns: None,
        to_ns: None,
        resolution: None,
        truncated: resp
            .get("truncated")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    }
}

/// Converts a fleet profile response into `(Projection, DataResult)` for `microscope-visual`.
#[expect(
    clippy::too_many_lines,
    reason = "maps all five fleet profile subcommand JSON schemas into shared projections"
)]
#[must_use]
pub fn fleet_projection_data(
    kind: FleetVisualKind,
    resp: &Value,
) -> Option<(Projection, DataResult)> {
    match kind {
        FleetVisualKind::Flame { tree } => {
            let prof = fleet_flame_tree(resp);
            if prof.frames.is_empty() {
                return None;
            }
            let has_base = prof.frames.iter().any(|f| f.baseline.is_some());
            let mark = if has_base {
                Projection::Differential
            } else if tree {
                Projection::Tree
            } else {
                Projection::Flame
            };
            Some((mark, DataResult::Tree(prof)))
        }
        FleetVisualKind::OverTime => {
            let ts = resp.get("timestampsNs").and_then(Value::as_array)?;
            let first = resp.get("series").and_then(Value::as_array)?.first()?;
            let vals = first.get("values").and_then(Value::as_array)?;
            let rows: Vec<Vec<Value>> = ts
                .iter()
                .zip(vals.iter())
                .map(|(t, v)| vec![t.clone(), v.clone()])
                .collect();
            Some((
                Projection::Line,
                DataResult::Rows(RowsData {
                    columns: vec![
                        ColumnSpec {
                            name: "ts".into(),
                            col_type: "timestamp".into(),
                            unit: Some("ns".into()),
                        },
                        ColumnSpec {
                            name: "value".into(),
                            col_type: "f64".into(),
                            unit: resp.get("unit").and_then(Value::as_str).map(str::to_owned),
                        },
                    ],
                    rows,
                    from_ns: None,
                    to_ns: None,
                    resolution: None,
                    truncated: false,
                }),
            ))
        }
        FleetVisualKind::ByMachine => {
            let machines = resp.get("machines").and_then(Value::as_array)?;
            let rows: Vec<Vec<Value>> = machines
                .iter()
                .map(|m| {
                    vec![
                        m.get("hostname").cloned().unwrap_or_else(|| json!("?")),
                        m.get("overall").cloned().unwrap_or_else(|| json!(0.0)),
                    ]
                })
                .collect();
            Some((
                Projection::Ranked,
                DataResult::Rows(RowsData {
                    columns: vec![
                        ColumnSpec {
                            name: "label".into(),
                            col_type: "string".into(),
                            unit: None,
                        },
                        ColumnSpec {
                            name: "value".into(),
                            col_type: "f64".into(),
                            unit: resp.get("unit").and_then(Value::as_str).map(str::to_owned),
                        },
                    ],
                    rows,
                    from_ns: None,
                    to_ns: None,
                    resolution: None,
                    truncated: false,
                }),
            ))
        }
        FleetVisualKind::Breakdown => {
            let items = resp.get("rows").and_then(Value::as_array)?;
            let rows: Vec<Vec<Value>> = items
                .iter()
                .map(|r| {
                    vec![
                        r.get("value").cloned().unwrap_or_else(|| json!("?")),
                        r.get("total").cloned().unwrap_or_else(|| json!(0.0)),
                    ]
                })
                .collect();
            Some((
                Projection::Breakdown,
                DataResult::Rows(RowsData {
                    columns: vec![
                        ColumnSpec {
                            name: "label".into(),
                            col_type: "string".into(),
                            unit: None,
                        },
                        ColumnSpec {
                            name: "value".into(),
                            col_type: "f64".into(),
                            unit: resp.get("unit").and_then(Value::as_str).map(str::to_owned),
                        },
                    ],
                    rows,
                    from_ns: None,
                    to_ns: None,
                    resolution: None,
                    truncated: false,
                }),
            ))
        }
        FleetVisualKind::Dimensions => None,
    }
}

/// Builds a typed [`Selection`] for a fleet profile server response.
#[expect(
    clippy::too_many_lines,
    reason = "builds canonical Selection payloads for all five fleet profile subcommands"
)]
#[must_use]
pub fn fleet_selection(
    kind: FleetVisualKind,
    resp: &Value,
    select: Option<&str>,
) -> Option<Selection> {
    match kind {
        FleetVisualKind::Flame { tree } => {
            let prof = fleet_flame_tree(resp);
            let idx = select
                .and_then(|q| {
                    prof.frames
                        .iter()
                        .position(|f| f.key == q || f.name == q)
                        .or_else(|| q.parse::<usize>().ok().filter(|&i| i < prof.frames.len()))
                })
                .unwrap_or(0);
            let view_id = if tree {
                "fleet.profile.tree"
            } else {
                "fleet.profile.flame"
            };
            selection_for_profile_tree(&prof, idx, None, None, view_id, 1)
        }
        FleetVisualKind::ByMachine => {
            let machines = resp.get("machines").and_then(Value::as_array)?;
            let idx = select
                .and_then(|q| {
                    machines
                        .iter()
                        .position(|m| m.get("hostname").and_then(Value::as_str) == Some(q))
                        .or_else(|| q.parse::<usize>().ok().filter(|&i| i < machines.len()))
                })
                .unwrap_or(0);
            let m = machines.get(idx)?;
            let host = m.get("hostname").and_then(Value::as_str)?.to_owned();
            let overall = m.get("overall").and_then(Value::as_f64).unwrap_or(0.0);
            Some(Selection {
                dataset_revision: 1,
                view_id: "fleet.profile.by_machine".into(),
                key: host.clone(),
                caller_chain: Vec::new(),
                values: vec![SelectionValue {
                    label: "overall".into(),
                    value: overall,
                    unit: resp.get("unit").and_then(Value::as_str).map(str::to_owned),
                }],
                interval_ns: None,
                actions: Vec::new(),
                title: Some(host),
                cell: None,
                row_index: Some(idx),
            })
        }
        FleetVisualKind::Breakdown => {
            let rows = resp.get("rows").and_then(Value::as_array)?;
            let idx = select
                .and_then(|q| {
                    rows.iter()
                        .position(|r| r.get("value").and_then(Value::as_str) == Some(q))
                        .or_else(|| q.parse::<usize>().ok().filter(|&i| i < rows.len()))
                })
                .unwrap_or(0);
            let r = rows.get(idx)?;
            let key = r.get("value").and_then(Value::as_str)?.to_owned();
            let total = r.get("total").and_then(Value::as_f64).unwrap_or(0.0);
            Some(Selection {
                dataset_revision: 1,
                view_id: "fleet.profile.breakdown".into(),
                key: key.clone(),
                caller_chain: Vec::new(),
                values: vec![SelectionValue {
                    label: "total".into(),
                    value: total,
                    unit: resp.get("unit").and_then(Value::as_str).map(str::to_owned),
                }],
                interval_ns: None,
                actions: Vec::new(),
                title: Some(key),
                cell: None,
                row_index: Some(idx),
            })
        }
        FleetVisualKind::OverTime => {
            let series = resp.get("series").and_then(Value::as_array)?;
            let idx = select
                .and_then(|q| {
                    series
                        .iter()
                        .position(|s| s.get("label").and_then(Value::as_str) == Some(q))
                        .or_else(|| q.parse::<usize>().ok().filter(|&i| i < series.len()))
                })
                .unwrap_or(0);
            let s = series.get(idx)?;
            let label = s.get("label").and_then(Value::as_str)?.to_owned();
            let peak = s.get("values").and_then(Value::as_array).map_or(0.0, |vs| {
                vs.iter().filter_map(Value::as_f64).fold(0.0_f64, f64::max)
            });
            Some(Selection {
                dataset_revision: 1,
                view_id: "fleet.profile.over_time".into(),
                key: label.clone(),
                caller_chain: Vec::new(),
                values: vec![SelectionValue {
                    label: "peak".into(),
                    value: peak,
                    unit: resp.get("unit").and_then(Value::as_str).map(str::to_owned),
                }],
                interval_ns: None,
                actions: Vec::new(),
                title: Some(label),
                cell: None,
                row_index: Some(idx),
            })
        }
        FleetVisualKind::Dimensions => None,
    }
}

/// Renders a fleet profile response inline or interactively via `microscope-visual`.
pub fn try_render_fleet_visual(
    kind: FleetVisualKind,
    resp: &Value,
    mode: VisualMode,
) -> Result<bool> {
    let Some((mark, data)) = fleet_projection_data(kind, resp) else {
        return Ok(false);
    };
    if mode == VisualMode::Interactive && inline_tty_preflight() {
        let view = match data {
            DataResult::Tree(tree) => TelemetryView::Profile {
                correlated: CorrelatedProfile {
                    sample_count: resp.get("samples").and_then(Value::as_u64).unwrap_or(0),
                    tree,
                    service: None,
                    interval_ns: TimeIntervalNs {
                        from_ns: 0,
                        to_ns: 1,
                    },
                },
                selected: 0,
            },
            DataResult::Rows(rows) => TelemetryView::Query {
                view_id: format!("fleet.{}", mark.as_str()),
                projection: mark,
                query: ExecutedQuery {
                    engine: "fleet".to_owned(),
                    table: mark.as_str().to_owned(),
                    window: None,
                    columns: rows
                        .columns
                        .into_iter()
                        .map(|c| ColumnJson {
                            name: c.name,
                            ty: c.col_type,
                        })
                        .collect(),
                    rows: rows.rows,
                    truncated: rows.truncated,
                },
                options: BTreeMap::new(),
                selected: 0,
                scroll_px: 0.0,
            },
        };
        let dummy_target = QueryTarget::Remote {
            server: String::new(),
            token: String::new(),
            ca_file: None,
            org: None,
            project: None,
        };
        let mut ctrl = TelemetryVisualController::new(dummy_target, view)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        return Ok(run_interactive_viewer(&mut ctrl)? == InteractiveOutcome::Completed);
    }
    try_render_inline_projection(mark, &BTreeMap::new(), &data, &BTreeMap::new(), 14)
}
