//! Hardware PMU counter extraction and diffing for profile text and JSON reports.

use microscope_engine::profiler::{Profile, RunRecord, pmu_keys};
use serde::Serialize;

#[derive(Debug, Default, Clone, Serialize)]
pub struct HardwareCounters {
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
    pub topdown: Option<TopDown>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct TopDown {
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
pub struct CounterDelta {
    pub before: u64,
    pub after: u64,
    pub delta: i128,
    pub pct_change: Option<f64>,
}

#[derive(Debug, Serialize)]
pub struct FloatDelta {
    pub before: f64,
    pub after: f64,
    pub delta: f64,
    pub pct_change: Option<f64>,
}

#[derive(Debug, Default, Serialize)]
pub struct HardwareCountersDiff {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycles: Option<CounterDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycles_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<CounterDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ipc: Option<FloatDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branches: Option<CounterDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_misses: Option<CounterDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_misses_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_references: Option<CounterDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_misses: Option<CounterDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_misses_pct: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topdown: Option<TopDownDiff>,
}

#[derive(Debug, Serialize)]
pub struct TopDownDiff {
    pub retiring: FloatDelta,
    pub bad_speculation: FloatDelta,
    pub frontend_bound: FloatDelta,
    pub backend_bound: FloatDelta,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smt_contention: Option<FloatDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_memory_bound: Option<FloatDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backend_cpu_bound: Option<FloatDelta>,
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
pub(super) fn pct_change_u64(before: u64, after: u64) -> Option<f64> {
    (before > 0).then(|| (i128::from(after) - i128::from(before)) as f64 * 100.0 / before as f64)
}

pub(super) fn pct_change_f64(before: f64, after: f64) -> Option<f64> {
    (before != 0.0 && before.is_finite() && after.is_finite())
        .then(|| (after - before) * 100.0 / before)
}

fn counter_delta(before: Option<u64>, after: Option<u64>) -> Option<CounterDelta> {
    let (b, a) = (before?, after?);
    Some(CounterDelta {
        before: b,
        after: a,
        delta: i128::from(a) - i128::from(b),
        pct_change: pct_change_u64(b, a),
    })
}

fn float_delta_pair(before: f64, after: f64) -> FloatDelta {
    FloatDelta {
        before,
        after,
        delta: after - before,
        pct_change: pct_change_f64(before, after),
    }
}

fn float_delta(before: Option<f64>, after: Option<f64>) -> Option<FloatDelta> {
    let (b, a) = (before?, after?);
    (b.is_finite() && a.is_finite()).then(|| float_delta_pair(b, a))
}

impl HardwareCounters {
    #[expect(
        clippy::cast_precision_loss,
        reason = "ratios and rates need no more precision than f64's"
    )]
    pub(super) fn from_profile_with_run(
        profile: &Profile,
        selected_run: Option<&RunRecord>,
    ) -> Self {
        if let Some(rec) = selected_run {
            let cycles = rec.cycles;
            let instructions = rec.instructions;
            let ipc = match (cycles, instructions) {
                (Some(c), Some(i)) if c > 0 => Some(i as f64 / c as f64),
                _ => None,
            };
            let unavailable_reason = match (cycles, instructions) {
                (None, None) => Some(format!(
                    "hardware counters were not recorded for repetition {}",
                    rec.index
                )),
                (None, Some(_)) => Some(format!(
                    "hardware cycles counter was not recorded for repetition {}",
                    rec.index
                )),
                (Some(_), None) => Some(format!(
                    "hardware instructions counter was not recorded for repetition {}",
                    rec.index
                )),
                (Some(_), Some(_)) => None,
            };
            return Self {
                cycles,
                instructions,
                ipc,
                branches: None,
                branch_misses: None,
                branch_miss_rate_pct: None,
                cache_references: None,
                cache_misses: None,
                cache_miss_rate_pct: None,
                topdown: None,
                unavailable_reason,
            };
        }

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
                Some(TopDown {
                    retiring,
                    bad_speculation,
                    frontend_bound,
                    backend_bound,
                    smt_contention: parse_f64(profile, pmu_keys::TOPDOWN_SMT_CONTENTION),
                    backend_memory_bound: parse_f64(
                        profile,
                        pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND,
                    ),
                    backend_cpu_bound: parse_f64(profile, pmu_keys::TOPDOWN_BACKEND_CPU_BOUND),
                })
            }
            _ => None,
        };

        Self {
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
            unavailable_reason: None,
        }
    }
}

impl HardwareCountersDiff {
    pub(super) fn between(before: &HardwareCounters, after: &HardwareCounters) -> Self {
        let cycles = counter_delta(before.cycles, after.cycles);
        let instructions = counter_delta(before.instructions, after.instructions);
        let branches = counter_delta(before.branches, after.branches);
        let branch_misses = counter_delta(before.branch_misses, after.branch_misses);
        let cache_references = counter_delta(before.cache_references, after.cache_references);
        let cache_misses = counter_delta(before.cache_misses, after.cache_misses);
        let topdown = match (before.topdown, after.topdown) {
            (Some(b), Some(a)) => Some(TopDownDiff {
                retiring: float_delta_pair(b.retiring, a.retiring),
                bad_speculation: float_delta_pair(b.bad_speculation, a.bad_speculation),
                frontend_bound: float_delta_pair(b.frontend_bound, a.frontend_bound),
                backend_bound: float_delta_pair(b.backend_bound, a.backend_bound),
                smt_contention: float_delta(b.smt_contention, a.smt_contention),
                backend_memory_bound: float_delta(b.backend_memory_bound, a.backend_memory_bound),
                backend_cpu_bound: float_delta(b.backend_cpu_bound, a.backend_cpu_bound),
            }),
            _ => None,
        };
        Self {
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
}
