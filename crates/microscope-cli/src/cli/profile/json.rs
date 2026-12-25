//! Machine-readable JSON renderer for `microscope report --json`.

use std::io::Write;

use anyhow::Result;
use microscope_engine::profiler::symbol_norm::{
    PairedDiffCost, PairedMatch, grouped_display_name, pair_normalized_diffs,
};
use microscope_engine::profiler::{
    Costs, Keys, Metric, Profile, Query, Side, Source, diff_costs, pmu_keys,
};
use serde::Serialize;

use super::report::{MetricScale, effective_clock_ghz, ensure_same_unit};
use super::summary::filtered_event_totals;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, Default)]
pub struct JsonSideMeta<'a> {
    pub truncated: bool,
    pub symbolized: bool,
    pub notes: &'a [String],
}

#[derive(Debug, Clone, Copy, Default)]
pub struct JsonOptions<'a> {
    pub limit: usize,
    pub metric: Option<Metric>,
    pub event: Option<u32>,
    pub base_event: Option<u32>,
    pub exact_symbols: bool,
    pub current: JsonSideMeta<'a>,
    pub base: JsonSideMeta<'a>,
}

#[derive(Debug, Serialize)]
pub struct JsonReport {
    pub schema_version: u32,
    pub metadata: JsonMetadata,
    pub hardware_counters: JsonHardwareCounters,
    pub functions: Vec<JsonFunction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff: Option<JsonDiff>,
}

#[derive(Debug, Serialize)]
pub struct JsonMetadata {
    pub program: String,
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argv: Option<Vec<String>>,
    pub samples: u64,
    pub weight: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_weight: Option<u64>,
    pub weight_unit: String,
    pub metric_unit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpu_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_clock_ghz: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub precision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exact_ip_samples: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_event: Option<String>,
    pub recorded_events: Vec<JsonRecordedEvent>,
    pub lost_samples: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dropped_samples: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topdown_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycles_fallback: Option<String>,
    pub symbolized: bool,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct JsonRecordedEvent {
    pub index: u32,
    pub name: String,
    pub unit: String,
    pub samples: u64,
    pub weight: u64,
}

#[derive(Debug, Default, Serialize)]
pub struct JsonHardwareCounters {
    pub cycles: Option<u64>,
    pub instructions: Option<u64>,
    pub ipc: Option<f64>,
    pub branches: Option<u64>,
    pub branch_misses: Option<u64>,
    pub branch_miss_rate_pct: Option<f64>,
    pub cache_references: Option<u64>,
    pub cache_misses: Option<u64>,
    pub cache_miss_rate_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topdown: Option<JsonTopDown>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct JsonTopDown {
    pub retiring: f64,
    pub bad_speculation: f64,
    pub frontend_bound: f64,
    pub backend_bound: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smt_contention: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_memory_bound: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_cpu_bound: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct JsonFunction {
    pub name: String,
    pub qualified_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    pub own_weight: u64,
    pub total_weight: u64,
    pub own_pct: f64,
    pub total_pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own_cycles: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_cycles: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub own_instructions: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_instructions: Option<u64>,
}

#[derive(Debug, Serialize)]
pub struct JsonDiff {
    pub base_metadata: JsonMetadata,
    pub base_hardware_counters: JsonHardwareCounters,
    pub unit: String,
    pub total_before: u64,
    pub total_after: u64,
    pub total_delta: i128,
    pub total_pct_change: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_clock_before_ghz: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_clock_after_ghz: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_clock_pct_change: Option<f64>,
    pub hardware_counters: JsonHardwareCountersDiff,
    pub functions: Vec<JsonDiffFunction>,
}

#[derive(Debug, Serialize)]
pub struct JsonCounterDelta {
    pub before: u64,
    pub after: u64,
    pub delta: i128,
    pub pct_change: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct JsonFloatDelta {
    pub before: f64,
    pub after: f64,
    pub delta: f64,
    pub pct_change: Option<f64>,
}

#[derive(Debug, Default, Serialize)]
pub struct JsonHardwareCountersDiff {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycles: Option<JsonCounterDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycles_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<JsonCounterDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipc: Option<JsonFloatDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branches: Option<JsonCounterDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_misses: Option<JsonCounterDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_misses_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_references: Option<JsonCounterDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_misses: Option<JsonCounterDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_misses_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topdown: Option<JsonTopDownDiff>,
}

#[derive(Debug, Serialize)]
pub struct JsonTopDownDiff {
    pub retiring: JsonFloatDelta,
    pub bad_speculation: JsonFloatDelta,
    pub frontend_bound: JsonFloatDelta,
    pub backend_bound: JsonFloatDelta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smt_contention: Option<JsonFloatDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_memory_bound: Option<JsonFloatDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_cpu_bound: Option<JsonFloatDelta>,
}

#[derive(Debug, Serialize)]
pub struct JsonDiffFunction {
    pub name: String,
    pub qualified_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub module: Option<String>,
    pub before_own: u64,
    pub after_own: u64,
    pub delta_own: i128,
    pub pct_change: Option<f64>,
    pub before_total: u64,
    pub after_total: u64,
    pub delta_total: i128,
    pub status: &'static str,
}

fn parse_u64(profile: &Profile, key: &str) -> Option<u64> {
    profile.setting(key)?.parse::<u64>().ok()
}

fn parse_f64(profile: &Profile, key: &str) -> Option<f64> {
    profile
        .setting(key)?
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "percentages and ratios need no more precision than f64's"
)]
fn pct_change_u64(before: u64, after: u64) -> Option<f64> {
    if before == 0 {
        return None;
    }
    Some((i128::from(after) - i128::from(before)) as f64 * 100.0 / before as f64)
}

fn pct_change_f64(before: f64, after: f64) -> Option<f64> {
    if before == 0.0 || !before.is_finite() || !after.is_finite() {
        return None;
    }
    Some((after - before) * 100.0 / before)
}

fn counter_delta(before: Option<u64>, after: Option<u64>) -> Option<JsonCounterDelta> {
    let (b, a) = (before?, after?);
    Some(JsonCounterDelta {
        before: b,
        after: a,
        delta: i128::from(a) - i128::from(b),
        pct_change: pct_change_u64(b, a),
    })
}

fn float_delta(before: Option<f64>, after: Option<f64>) -> Option<JsonFloatDelta> {
    let (b, a) = (before?, after?);
    if !b.is_finite() || !a.is_finite() {
        return None;
    }
    Some(JsonFloatDelta {
        before: b,
        after: a,
        delta: a - b,
        pct_change: pct_change_f64(b, a),
    })
}

#[expect(
    clippy::cast_precision_loss,
    reason = "ratios and rates need no more precision than f64's"
)]
fn hardware_counters(profile: &Profile) -> JsonHardwareCounters {
    let cycles = parse_u64(profile, pmu_keys::CYCLES);
    let instructions = parse_u64(profile, pmu_keys::INSTRUCTIONS);
    let ipc = match (cycles, instructions) {
        (Some(c), Some(i)) if c > 0 => Some(i as f64 / c as f64),
        _ => None,
    };
    let branches = parse_u64(profile, pmu_keys::BRANCHES);
    let branch_misses = parse_u64(profile, pmu_keys::BRANCH_MISSES);
    let branch_miss_rate_pct = match (branches, branch_misses) {
        (Some(b), Some(m)) if b > 0 => Some(m as f64 * 100.0 / b as f64),
        _ => None,
    };
    let cache_references = parse_u64(profile, pmu_keys::CACHE_REFERENCES);
    let cache_misses = parse_u64(profile, pmu_keys::CACHE_MISSES);
    let cache_miss_rate_pct = match (cache_references, cache_misses) {
        (Some(r), Some(m)) if r > 0 => Some(m as f64 * 100.0 / r as f64),
        _ => None,
    };
    let topdown = match (
        parse_f64(profile, pmu_keys::TOPDOWN_RETIRING),
        parse_f64(profile, pmu_keys::TOPDOWN_BAD_SPECULATION),
        parse_f64(profile, pmu_keys::TOPDOWN_FRONTEND_BOUND),
        parse_f64(profile, pmu_keys::TOPDOWN_BACKEND_BOUND),
    ) {
        (Some(retiring), Some(bad_speculation), Some(frontend_bound), Some(backend_bound)) => {
            Some(JsonTopDown {
                retiring,
                bad_speculation,
                frontend_bound,
                backend_bound,
                smt_contention: parse_f64(profile, pmu_keys::TOPDOWN_SMT_CONTENTION),
                backend_memory_bound: parse_f64(profile, pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND),
                backend_cpu_bound: parse_f64(profile, pmu_keys::TOPDOWN_BACKEND_CPU_BOUND),
            })
        }
        _ => None,
    };

    JsonHardwareCounters {
        cycles,
        instructions,
        ipc,
        branches,
        branch_misses,
        branch_miss_rate_pct,
        cache_references,
        cache_misses,
        cache_miss_rate_pct,
        topdown,
    }
}

struct MetadataContext<'a> {
    program: &'a str,
    source: Source,
    selected_event: Option<u32>,
    threads: Option<&'a [u32]>,
    metric_unit: &'a str,
    selected_weight: Option<u64>,
    waits_weight: u64,
    symbolized: bool,
    truncated: bool,
    notes: Vec<String>,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds need no more precision than f64's"
)]
fn metadata(profile: &Profile, ctx: MetadataContext<'_>) -> JsonMetadata {
    let recorded_events: Vec<JsonRecordedEvent> = profile
        .recorded_events()
        .into_iter()
        .map(|ev| {
            let (samples, weight) = filtered_event_totals(profile, Some(ev.index), ctx.threads);
            JsonRecordedEvent {
                index: ev.index,
                name: ev.name,
                unit: ev.unit,
                samples,
                weight,
            }
        })
        .collect();

    let (samples, weight, weight_unit, selected_event_name) = match ctx.source {
        Source::Waits => (0, ctx.waits_weight, "nanoseconds".to_owned(), None),
        Source::Samples => {
            let (count, weight) = filtered_event_totals(profile, ctx.selected_event, ctx.threads);
            ctx.selected_event.map_or_else(
                || {
                    (
                        count,
                        weight,
                        profile
                            .setting("weight")
                            .unwrap_or("nanoseconds")
                            .to_owned(),
                        recorded_events.first().map(|info| info.name.clone()),
                    )
                },
                |ev| {
                    let found = recorded_events.iter().find(|info| info.index == ev);
                    let unit = found.map_or_else(
                        || {
                            profile
                                .setting("weight")
                                .unwrap_or("nanoseconds")
                                .to_owned()
                        },
                        |info| info.unit.clone(),
                    );
                    let name = found.map(|info| info.name.clone());
                    (count, weight, unit, name)
                },
            )
        }
    };

    let cpu_seconds = (ctx.source == Source::Samples && weight_unit == "nanoseconds")
        .then(|| weight as f64 / 1e9);
    let precision = if ctx.source == Source::Waits {
        Some("exact".to_owned())
    } else {
        let key = match ctx.selected_event {
            Some(idx) if idx > 0 => format!("precision {idx}"),
            _ => "precision".to_owned(),
        };
        profile.setting(&key).map(str::to_owned)
    };
    let (command, argv) = match profile.recorded_command() {
        Some(cmd) => (Some(cmd.text), cmd.arguments),
        None => (None, None),
    };

    JsonMetadata {
        program: ctx.program.to_owned(),
        source: match ctx.source {
            Source::Samples => "samples",
            Source::Waits => "waits",
        },
        command,
        argv,
        samples,
        weight,
        selected_weight: ctx.selected_weight,
        weight_unit,
        metric_unit: ctx.metric_unit.to_owned(),
        cpu_seconds,
        effective_clock_ghz: (ctx.source == Source::Samples)
            .then(|| effective_clock_ghz(profile))
            .flatten(),
        precision,
        exact_ip_samples: (ctx.source == Source::Samples)
            .then(|| profile.setting("exact ip samples").map(str::to_owned))
            .flatten(),
        selected_event: selected_event_name,
        recorded_events,
        lost_samples: profile.lost_samples(),
        dropped_samples: profile.dropped_samples(),
        topdown_note: profile.setting(pmu_keys::TOPDOWN_NOTE).map(str::to_owned),
        cycles_fallback: profile
            .setting(pmu_keys::CYCLES_FALLBACK)
            .map(str::to_owned),
        symbolized: ctx.symbolized,
        truncated: ctx.truncated,
        notes: ctx.notes,
    }
}

struct FunctionScales<'a> {
    raw_unit: &'a str,
    denominator: u64,
    cycles: Option<MetricScale<'a>>,
    instructions: Option<MetricScale<'a>>,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "converting nanosecond shares into seconds/percentages for JSON output"
)]
fn build_functions(
    keys: &Keys<'_>,
    raw_costs: &Costs,
    scaled_costs: &Costs,
    scales: &FunctionScales<'_>,
    limit: usize,
) -> Vec<JsonFunction> {
    let denom = scales.denominator.max(1) as f64;
    let mut pairs: Vec<(usize, u64, u64)> = scaled_costs
        .rows
        .iter()
        .enumerate()
        .map(|(idx, row)| (idx, row.own, row.total))
        .collect();
    pairs.sort_by_key(|&(idx, own, total)| {
        (
            std::cmp::Reverse(own),
            std::cmp::Reverse(total),
            scaled_costs.rows.get(idx).map_or(u32::MAX, |r| r.key),
        )
    });

    let mut out = Vec::new();
    for (idx, own_weight, total_weight) in pairs.into_iter().take(limit) {
        let Some(scaled_row) = scaled_costs.rows.get(idx) else {
            continue;
        };
        let Some(raw_row) = raw_costs.rows.get(idx) else {
            continue;
        };
        let own_pct = own_weight as f64 * 100.0 / denom;
        let total_pct = total_weight as f64 * 100.0 / denom;

        let (file, line) = match keys.location(scaled_row.key) {
            Some((file, line)) if line > 0 => (Some(file.to_owned()), Some(line)),
            Some((file, _)) => (Some(file.to_owned()), None),
            None => (None, None),
        };
        let own_seconds = (scales.raw_unit == "nanoseconds").then(|| raw_row.own as f64 / 1e9);
        let total_seconds = (scales.raw_unit == "nanoseconds").then(|| raw_row.total as f64 / 1e9);

        out.push(JsonFunction {
            name: keys.name(scaled_row.key),
            qualified_name: keys.exact_name(scaled_row.key),
            file,
            line,
            module: keys.module(scaled_row.key).map(str::to_owned),
            own_weight,
            total_weight,
            own_pct,
            total_pct,
            own_seconds,
            total_seconds,
            own_cycles: scales.cycles.as_ref().map(|s| s.scale(raw_row.own)),
            total_cycles: scales.cycles.as_ref().map(|s| s.scale(raw_row.total)),
            own_instructions: scales.instructions.as_ref().map(|s| s.scale(raw_row.own)),
            total_instructions: scales.instructions.as_ref().map(|s| s.scale(raw_row.total)),
        });
    }
    out
}

fn build_counters_diff(
    before: &JsonHardwareCounters,
    after: &JsonHardwareCounters,
) -> JsonHardwareCountersDiff {
    let cycles = counter_delta(before.cycles, after.cycles);
    let instructions = counter_delta(before.instructions, after.instructions);
    let branches = counter_delta(before.branches, after.branches);
    let branch_misses = counter_delta(before.branch_misses, after.branch_misses);
    let cache_references = counter_delta(before.cache_references, after.cache_references);
    let cache_misses = counter_delta(before.cache_misses, after.cache_misses);
    let topdown = match (before.topdown, after.topdown) {
        (Some(b), Some(a)) => Some(JsonTopDownDiff {
            retiring: JsonFloatDelta {
                before: b.retiring,
                after: a.retiring,
                delta: a.retiring - b.retiring,
                pct_change: pct_change_f64(b.retiring, a.retiring),
            },
            bad_speculation: JsonFloatDelta {
                before: b.bad_speculation,
                after: a.bad_speculation,
                delta: a.bad_speculation - b.bad_speculation,
                pct_change: pct_change_f64(b.bad_speculation, a.bad_speculation),
            },
            frontend_bound: JsonFloatDelta {
                before: b.frontend_bound,
                after: a.frontend_bound,
                delta: a.frontend_bound - b.frontend_bound,
                pct_change: pct_change_f64(b.frontend_bound, a.frontend_bound),
            },
            backend_bound: JsonFloatDelta {
                before: b.backend_bound,
                after: a.backend_bound,
                delta: a.backend_bound - b.backend_bound,
                pct_change: pct_change_f64(b.backend_bound, a.backend_bound),
            },
            smt_contention: float_delta(b.smt_contention, a.smt_contention),
            backend_memory_bound: float_delta(b.backend_memory_bound, a.backend_memory_bound),
            backend_cpu_bound: float_delta(b.backend_cpu_bound, a.backend_cpu_bound),
        }),
        _ => None,
    };

    JsonHardwareCountersDiff {
        cycles_pct: cycles.as_ref().and_then(|d| d.pct_change),
        cycles,
        instructions_pct: instructions.as_ref().and_then(|d| d.pct_change),
        instructions,
        ipc: float_delta(before.ipc, after.ipc),
        branches,
        branch_misses_pct: branch_misses.as_ref().and_then(|d| d.pct_change),
        branch_misses,
        cache_references,
        cache_misses_pct: cache_misses.as_ref().and_then(|d| d.pct_change),
        cache_misses,
        topdown,
    }
}

fn build_diff_functions(
    keys: &Keys<'_>,
    base_keys: &Keys<'_>,
    diff: &[PairedDiffCost],
    limit: usize,
) -> Vec<JsonDiffFunction> {
    let mut rows: Vec<&PairedDiffCost> = diff
        .iter()
        .filter(|row| row.cost.own > 0 || row.cost.base_own > 0)
        .collect();
    rows.sort_by_key(|row| {
        let delta = (i128::from(row.cost.own) - i128::from(row.cost.base_own)).unsigned_abs();
        (std::cmp::Reverse(delta), std::cmp::Reverse(row.cost.own))
    });

    rows.into_iter()
        .take(limit)
        .map(|paired| {
            let row = paired.cost;
            let owner = match row.side {
                Side::Current => keys,
                Side::Base => base_keys,
            };
            let (file, line) = match owner.location(row.key) {
                Some((file, line)) if line > 0 => (Some(file.to_owned()), Some(line)),
                Some((file, _)) => (Some(file.to_owned()), None),
                None => (None, None),
            };
            let status = if row.base_own == 0 && row.base_total == 0 {
                "new"
            } else if row.side == Side::Base || (row.own == 0 && row.total == 0) {
                "gone"
            } else {
                "changed"
            };
            let (name, qualified_name, base_name) = match &paired.matched {
                PairedMatch::Exact => (owner.name(row.key), owner.exact_name(row.key), None),
                PairedMatch::Renamed { base_key } => (
                    owner.name(row.key),
                    owner.exact_name(row.key),
                    Some(base_keys.name(*base_key)),
                ),
                PairedMatch::Grouped {
                    normalized_name,
                    before_count,
                    after_count,
                } => (
                    format!("{normalized_name}*"),
                    grouped_display_name(normalized_name, *before_count, *after_count),
                    None,
                ),
            };
            JsonDiffFunction {
                name,
                qualified_name,
                base_name,
                file,
                line,
                module: owner.module(row.key).map(str::to_owned),
                before_own: row.base_own,
                after_own: row.own,
                delta_own: i128::from(row.own) - i128::from(row.base_own),
                pct_change: pct_change_u64(row.base_own, row.own),
                before_total: row.base_total,
                after_total: row.total,
                delta_total: i128::from(row.total) - i128::from(row.base_total),
                status,
            }
        })
        .collect()
}

fn raw_unit_for(profile: &Profile, source: Source, event: Option<u32>) -> String {
    match source {
        Source::Waits => "nanoseconds".to_owned(),
        Source::Samples => event.map_or_else(
            || {
                profile
                    .setting("weight")
                    .unwrap_or("nanoseconds")
                    .to_owned()
            },
            |ev| {
                profile
                    .recorded_events()
                    .into_iter()
                    .find(|info| info.index == ev)
                    .map_or_else(
                        || {
                            profile
                                .setting("weight")
                                .unwrap_or("nanoseconds")
                                .to_owned()
                        },
                        |info| info.unit,
                    )
            },
        ),
    }
}

/// Renders a single profile or `--base` diff as formatted JSON.
pub fn write_report(
    profile: &Profile,
    program: &str,
    keys: &Keys<'_>,
    query: &Query,
    base: Option<(&Profile, &str, &Keys<'_>, &Query)>,
    options: JsonOptions<'_>,
    out: &mut impl Write,
) -> Result<()> {
    let source = query.source;
    let raw_unit = raw_unit_for(profile, source, options.event);
    let scale = MetricScale::resolve_for_event(profile, source, options.metric, options.event)?;
    let raw_costs = keys.functions(query);
    let untransformed_weight = if query.transforms.is_empty() {
        raw_costs.weight
    } else {
        let plain = Query {
            transforms: Vec::new(),
            ..query.clone()
        };
        keys.functions(&plain).weight
    };
    let mut scaled_costs = raw_costs.clone();
    scale.scale_costs(&mut scaled_costs);
    let denominator = scale.scale(untransformed_weight);

    // PMU cycle/instruction totals are process-wide and only apply to CPU samples
    // without thread/process subset filtering.
    let allow_pmu_scaling = source == Source::Samples && query.threads.is_none();
    let cycles_scale = allow_pmu_scaling
        .then(|| {
            MetricScale::resolve_for_event(profile, source, Some(Metric::Cycles), options.event)
                .ok()
        })
        .flatten();
    let instructions_scale = allow_pmu_scaling
        .then(|| {
            MetricScale::resolve_for_event(
                profile,
                source,
                Some(Metric::Instructions),
                options.event,
            )
            .ok()
        })
        .flatten();

    let hw = hardware_counters(profile);
    let meta = metadata(
        profile,
        MetadataContext {
            program,
            source,
            selected_event: options.event,
            threads: query.threads.as_deref(),
            metric_unit: &scale.unit,
            selected_weight: (query.threads.is_some() || !query.transforms.is_empty())
                .then_some(denominator),
            waits_weight: untransformed_weight,
            symbolized: options.current.symbolized,
            truncated: options.current.truncated,
            notes: options.current.notes.to_vec(),
        },
    );
    let functions = build_functions(
        keys,
        &raw_costs,
        &scaled_costs,
        &FunctionScales {
            raw_unit: &raw_unit,
            denominator,
            cycles: cycles_scale,
            instructions: instructions_scale,
        },
        options.limit,
    );

    let diff = base
        .map(|(base_profile, base_program, base_keys, base_query)| {
            build_diff(
                (profile, keys, &scaled_costs, &scale, &meta, &hw),
                (base_profile, base_program, base_keys, base_query),
                source,
                options,
            )
        })
        .transpose()?;

    let doc = JsonReport {
        schema_version: SCHEMA_VERSION,
        metadata: meta,
        hardware_counters: hw,
        functions,
        diff,
    };
    let bytes = serde_json::to_vec_pretty(&doc)?;
    out.write_all(&bytes)?;
    writeln!(out)?;
    Ok(())
}

fn build_diff(
    (profile, keys, scaled_costs, scale, meta, hw): (
        &Profile,
        &Keys<'_>,
        &Costs,
        &MetricScale<'_>,
        &JsonMetadata,
        &JsonHardwareCounters,
    ),
    (base_profile, base_program, base_keys, base_query): (&Profile, &str, &Keys<'_>, &Query),
    source: Source,
    options: JsonOptions<'_>,
) -> Result<JsonDiff> {
    let base_scale =
        MetricScale::resolve_for_event(base_profile, source, options.metric, options.base_event)?;
    ensure_same_unit((profile, scale), (base_profile, &base_scale))?;
    let base_raw = base_keys.functions(base_query);
    let base_untransformed = if base_query.transforms.is_empty() {
        base_raw.weight
    } else {
        let plain = Query {
            transforms: Vec::new(),
            ..base_query.clone()
        };
        base_keys.functions(&plain).weight
    };
    let mut base_costs = base_raw;
    base_scale.scale_costs(&mut base_costs);
    let base_hw = hardware_counters(base_profile);
    let base_meta = metadata(
        base_profile,
        MetadataContext {
            program: base_program,
            source,
            selected_event: options.base_event,
            threads: base_query.threads.as_deref(),
            metric_unit: &base_scale.unit,
            selected_weight: (base_query.threads.is_some() || !base_query.transforms.is_empty())
                .then_some(base_scale.scale(base_untransformed)),
            waits_weight: base_untransformed,
            symbolized: options.base.symbolized,
            truncated: options.base.truncated,
            notes: options.base.notes.to_vec(),
        },
    );
    let diff_rows = pair_normalized_diffs(
        diff_costs((keys, scaled_costs), (base_keys, &base_costs)),
        keys,
        base_keys,
        !options.exact_symbols,
    );
    let diff_functions = build_diff_functions(keys, base_keys, &diff_rows, options.limit);
    let clock_before = base_meta.effective_clock_ghz;
    let clock_after = meta.effective_clock_ghz;
    let clock_pct = match (clock_before, clock_after) {
        (Some(b), Some(a)) => pct_change_f64(b, a),
        _ => None,
    };
    let hw_diff = build_counters_diff(&base_hw, hw);

    Ok(JsonDiff {
        base_metadata: base_meta,
        base_hardware_counters: base_hw,
        unit: scale.unit.to_string(),
        total_before: base_costs.weight,
        total_after: scaled_costs.weight,
        total_delta: i128::from(scaled_costs.weight) - i128::from(base_costs.weight),
        total_pct_change: pct_change_u64(base_costs.weight, scaled_costs.weight),
        effective_clock_before_ghz: clock_before,
        effective_clock_after_ghz: clock_after,
        effective_clock_pct_change: clock_pct,
        hardware_counters: hw_diff,
        functions: diff_functions,
    })
}
