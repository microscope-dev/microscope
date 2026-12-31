//! Shared coverage accounting, repetition spread, normalization, and
//! compatibility diagnostics for both terminal text and `--json` reports.

use microscope_data::capture::records::NONE;
use microscope_engine::profiler::{CallTree, Costs, Metric, Profile, RunRecord, Source, pmu_keys};
use serde::Serialize;

use super::report::{effective_clock_ghz_for_run, format_weight, format_weight_f64};

pub const FEWEST_JUDGED_SAMPLES: u64 = 50;
pub const LEAST_JUDGED_CPU_NS: u64 = 50_000_000;
const UNCERTAIN_COVERAGE_THRESHOLD_PCT: f64 = 95.0;
const COVERAGE_MISMATCH_THRESHOLD_PCT: f64 = 10.0;
const CLOCK_SHIFT_THRESHOLD_PCT: f64 = 3.0;
pub const UNSA_KERNEL_ROW_NAME: &str = "[kernel, not sampled]";

#[derive(Debug, Clone, Serialize)]
pub struct Diagnostic {
    pub code: &'static str,
    pub severity: &'static str,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<serde_json::Value>,
}

impl Diagnostic {
    pub fn warning(
        code: &'static str,
        message: impl Into<String>,
        details: Option<serde_json::Value>,
    ) -> Self {
        Self {
            code,
            severity: "warning",
            message: message.into(),
            details,
        }
    }

    pub fn info(
        code: &'static str,
        message: impl Into<String>,
        details: Option<serde_json::Value>,
    ) -> Self {
        Self {
            code,
            severity: "info",
            message: message.into(),
            details,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CoverageAccounting {
    pub observed_samples: u64,
    pub sampled_weight: u64,
    pub counted_weight: u64,
    pub total_weight: u64,
    pub unit: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage_pct: Option<f64>,
    pub coverage_method: &'static str,
    pub unsampled_handling: &'static str,
    pub has_unsampled_kernel_row: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsampled_kernel_weight: Option<u64>,
    pub lost_samples: u64,
    pub lost_records: u64,
    pub truncated_stacks: u64,
    pub unsymbolized_frames: u64,
    pub recorder_cpu_ns: u64,
    pub recorder_loading_ns: u64,
    pub recorder_setup_ns: u64,
    pub estimated_per_function_metric: bool,
}

/// Checks whether the capture contains a `[kernel, not sampled]` function entry.
#[must_use]
pub fn has_unsampled_kernel_row(profile: &Profile) -> bool {
    let capture = profile.capture();
    capture
        .functions
        .name
        .iter()
        .any(|&id| id != NONE && capture.string(id) == UNSA_KERNEL_ROW_NAME)
}

fn unsampled_kernel_weight(
    profile: &Profile,
    selected_event: Option<u32>,
    threads: Option<&[u32]>,
) -> Option<u64> {
    if !has_unsampled_kernel_row(profile) {
        return None;
    }
    let keys = profile.keys(microscope_engine::profiler::Granularity::Function);
    let query = microscope_engine::profiler::Query {
        source: Source::Samples,
        look: microscope_engine::profiler::Look::Native,
        threads: threads.map(<[u32]>::to_vec),
        event: selected_event,
        ..microscope_engine::profiler::Query::default()
    };
    let costs = keys.functions(&query);
    let weight: u64 = costs
        .rows
        .iter()
        .filter(|row| keys.name(row.key) == UNSA_KERNEL_ROW_NAME)
        .map(|row| row.own)
        .sum();
    (weight > 0).then_some(weight)
}

impl CoverageAccounting {
    #[expect(
        clippy::cast_precision_loss,
        reason = "coverage percentage needs no more precision than f64's"
    )]
    #[must_use]
    pub fn from_profile_with_run(
        profile: &Profile,
        observed_samples: u64,
        total_weight: u64,
        unit: &str,
        selected_event: Option<u32>,
        estimated_per_function_metric: bool,
        selected_run: Option<&RunRecord>,
    ) -> Self {
        let (sampled_weight, counted_weight) = selected_run.map_or_else(
            || (profile.sampled_cpu(), profile.counted()),
            |rec| (rec.sampled_cpu_ns, rec.counted_cpu_ns),
        );
        let is_exact_source = unit == "executions"
            || (matches!(unit, "page faults" | "minor faults" | "major faults")
                && profile
                    .setting("source")
                    .is_some_and(|src| src.contains("(every fault)")));
        let coverage_applicable =
            !is_exact_source && matches!(unit, "nanoseconds" | "cycles") && counted_weight > 0;
        let coverage_pct = coverage_applicable
            .then(|| (sampled_weight as f64 * 100.0 / counted_weight as f64).min(100.0));
        let coverage_method = if coverage_applicable && unit == "nanoseconds" {
            "sampled_cpu_ns / counted_cpu_ns"
        } else if coverage_applicable {
            "sampled_weight / counted_weight"
        } else {
            "not_applicable"
        };

        let kernel_row_weight = unsampled_kernel_weight(
            profile,
            selected_event,
            selected_run.map(|r| r.thread_rows.as_slice()),
        );
        let has_kernel_row = kernel_row_weight.is_some();
        let below_full = coverage_applicable && sampled_weight < counted_weight / 1000 * 995;
        let unsampled_handling = if !coverage_applicable || !below_full {
            "complete"
        } else if has_kernel_row {
            "kernel_row"
        } else if total_weight >= counted_weight / 1000 * 995 {
            "scaled"
        } else {
            "unknown"
        };

        let truncated_stacks: u64 = profile.truncations().into_iter().map(|(_, c)| c).sum();
        let (recorder_cpu_ns, recorder_loading_ns) = profile.recorder_cpu();
        let recorder_setup_ns = profile.recorder_setup().min(recorder_cpu_ns);

        Self {
            observed_samples,
            sampled_weight,
            counted_weight,
            total_weight,
            unit: unit.to_owned(),
            coverage_pct,
            coverage_method,
            unsampled_handling,
            has_unsampled_kernel_row: has_kernel_row,
            unsampled_kernel_weight: kernel_row_weight,
            lost_samples: profile.lost_samples(),
            lost_records: profile.lost_records(),
            truncated_stacks,
            unsymbolized_frames: profile.unsymbolized_frames(),
            recorder_cpu_ns,
            recorder_loading_ns,
            recorder_setup_ns,
            estimated_per_function_metric,
        }
    }

    #[must_use]
    pub fn diagnostics(&self, profile: &Profile) -> Vec<Diagnostic> {
        let mut out = Vec::new();
        let is_exact = self.coverage_method == "not_applicable"
            && (self.unit == "executions" || self.unit.contains("faults"));
        if is_exact {
            return out;
        }
        let judged = self.observed_samples >= FEWEST_JUDGED_SAMPLES
            && (self.unit != "nanoseconds"
                || self.counted_weight == 0
                || self.counted_weight >= LEAST_JUDGED_CPU_NS);
        if !judged {
            out.push(Diagnostic::warning(
                "low_sample_count",
                format!(
                    "Only {} samples collected; per-function percentages have high variance and cannot support tight confidence intervals. Record with --preset max, a higher --rate, or --repeat N.",
                    self.observed_samples
                ),
                Some(serde_json::json!({
                    "observed_samples": self.observed_samples,
                    "counted_weight": self.counted_weight,
                    "unit": self.unit,
                })),
            ));
            return out;
        }
        if let Some(pct) = self.coverage_pct
            && pct < UNCERTAIN_COVERAGE_THRESHOLD_PCT
        {
            let unsampled_pct = (100.0 - pct).max(0.0);
            let paused = !profile.gaps().is_empty();
            let kernel_off = profile.setting("kernel stacks") == Some("off");
            if kernel_off && !paused {
                let handling_desc = match self.unsampled_handling {
                    "kernel_row" => "shown separately as [kernel, not sampled]",
                    "scaled" => {
                        "scaled into user-space totals (legacy capture without a separate kernel row)"
                    }
                    _ => "not attributed to a specific row in this capture",
                };
                out.push(Diagnostic::warning(
                    "kernel_stacks_unsampled",
                    format!(
                        "Sampled {pct:.0}% of CPU time ({unsampled_pct:.0}% unsampled kernel time is {handling_desc}); function totals reflect user-space samples only. Grant CAP_BPF/CAP_PERFMON or record with --kernel-stacks to attribute kernel time to callers."
                    ),
                    Some(serde_json::json!({
                        "coverage_pct": pct,
                        "unsampled_pct": unsampled_pct,
                        "unsampled_handling": self.unsampled_handling,
                        "lost_samples": self.lost_samples,
                    })),
                ));
            } else {
                out.push(Diagnostic::warning(
                    "low_coverage",
                    format!(
                        "Sampled {pct:.0}% of counted {} ({unsampled_pct:.0}% unsampled, handled as {}); record with --preset max or --repeat N for tighter attribution.",
                        self.unit, self.unsampled_handling
                    ),
                    Some(serde_json::json!({
                        "coverage_pct": pct,
                        "unsampled_pct": unsampled_pct,
                        "unsampled_handling": self.unsampled_handling,
                        "lost_samples": self.lost_samples,
                    })),
                ));
            }
        }
        out
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RunSpread {
    pub runs: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub selected_iteration: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_file_runs: Option<usize>,
    pub unit: String,
    pub per_run_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub values: Vec<u64>,
    pub total: u64,
    pub mean: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stddev: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub median: Option<f64>,
}

fn parse_u64_csv(profile: &Profile, key: &str) -> Option<Vec<u64>> {
    let raw = profile.setting(key)?;
    let parsed: Option<Vec<u64>> = raw
        .split(',')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u64>().ok())
        .collect();
    parsed.filter(|values| !values.is_empty())
}

#[must_use]
pub fn run_count(profile: &Profile) -> usize {
    parse_u64_csv(profile, "run weights")
        .filter(|w| w.len() >= 2)
        .map(|w| w.len())
        .or_else(|| {
            profile
                .setting("runs")
                .and_then(|r| r.parse::<usize>().ok())
                .filter(|&r| r >= 1)
        })
        .unwrap_or(1)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "spread statistics format summary mean/stddev/median from u64 weights"
)]
fn spread_stats(values: &[u64]) -> (f64, Option<f64>, u64, u64, f64) {
    let n = values.len() as f64;
    let sum: f64 = values.iter().map(|&w| w as f64).sum();
    let mean = sum / n;
    let stddev = if values.len() > 1 {
        let variance = values
            .iter()
            .map(|&w| {
                let d = w as f64 - mean;
                d * d
            })
            .sum::<f64>()
            / (n - 1.0);
        Some(variance.sqrt())
    } else {
        None
    };
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    let min = sorted.first().copied().unwrap_or(0);
    let max = sorted.last().copied().unwrap_or(0);
    let mid = sorted.len() / 2;
    let median = if sorted.is_empty() {
        0.0
    } else if sorted.len() % 2 == 1 {
        sorted.get(mid).copied().unwrap_or(0) as f64
    } else {
        let a = sorted.get(mid - 1).copied().unwrap_or(0) as f64;
        let b = sorted.get(mid).copied().unwrap_or(0) as f64;
        f64::midpoint(a, b)
    };
    (mean, stddev, min, max, median)
}

impl RunSpread {
    #[must_use]
    pub fn for_profile(
        profile: &Profile,
        unit: &str,
        total: u64,
        source: Source,
        selected_event: Option<u32>,
        metric: Option<Metric>,
        thread_filtered: bool,
    ) -> Self {
        Self::for_profile_with_run(
            profile,
            unit,
            total,
            source,
            selected_event,
            metric,
            thread_filtered,
            None,
        )
    }

    #[expect(
        clippy::cast_precision_loss,
        clippy::too_many_arguments,
        reason = "mean calculation needs f64 precision and optional selected repetition context"
    )]
    #[must_use]
    pub fn for_profile_with_run(
        profile: &Profile,
        unit: &str,
        total: u64,
        source: Source,
        selected_event: Option<u32>,
        metric: Option<Metric>,
        thread_filtered: bool,
        selected_run: Option<&RunRecord>,
    ) -> Self {
        let source_runs = run_count(profile);
        if let Some(rec) = selected_run {
            return Self {
                runs: 1,
                selected_iteration: Some(rec.index),
                source_file_runs: Some(source_runs),
                unit: unit.to_owned(),
                per_run_available: true,
                unavailable_reason: None,
                values: vec![total],
                total,
                mean: total as f64,
                stddev: None,
                min: Some(total),
                max: Some(total),
                median: Some(total as f64),
            };
        }

        let runs = source_runs;
        let native_unit = profile.setting("weight").unwrap_or("nanoseconds");
        let is_primary_native = source == Source::Samples
            && selected_event.is_none()
            && !thread_filtered
            && (metric.is_none()
                || (metric == Some(Metric::Time) && native_unit == "nanoseconds")
                || (metric == Some(Metric::Cycles) && native_unit == "cycles")
                || (metric == Some(Metric::Instructions) && native_unit == "instructions"));

        if runs <= 1 {
            return Self {
                runs: 1,
                selected_iteration: None,
                source_file_runs: None,
                unit: unit.to_owned(),
                per_run_available: true,
                unavailable_reason: None,
                values: vec![total],
                total,
                mean: total as f64,
                stddev: None,
                min: Some(total),
                max: Some(total),
                median: Some(total as f64),
            };
        }

        let candidate_values = if is_primary_native {
            parse_u64_csv(profile, "run weights")
        } else if !thread_filtered && source == Source::Samples {
            match metric {
                Some(Metric::Cycles) => parse_u64_csv(profile, "run cycles"),
                Some(Metric::Instructions) => parse_u64_csv(profile, "run instructions"),
                _ => None,
            }
        } else {
            None
        };

        candidate_values.filter(|v| v.len() == runs).map_or_else(
            || {
                let reason = if thread_filtered {
                    "per-run spread is unavailable when filtered by thread or process".to_owned()
                } else if selected_event.is_some() {
                    format!(
                        "per-run spread is unavailable for secondary event metric {unit}; aggregate totals are divided by run count without substituting primary-event variance"
                    )
                } else {
                    format!(
                        "per-run {unit} were not recorded separately in this capture; time variance is not substituted"
                    )
                };
                Self {
                    runs,
                    selected_iteration: None,
                    source_file_runs: None,
                    unit: unit.to_owned(),
                    per_run_available: false,
                    unavailable_reason: Some(reason),
                    values: Vec::new(),
                    total,
                    mean: total as f64 / runs as f64,
                    stddev: None,
                    min: None,
                    max: None,
                    median: None,
                }
            },
            |values| {
                let (mean, stddev, min, max, median) = spread_stats(&values);
                Self {
                    runs,
                    selected_iteration: None,
                    source_file_runs: None,
                    unit: unit.to_owned(),
                    per_run_available: true,
                    unavailable_reason: None,
                    values,
                    total,
                    mean,
                    stddev,
                    min: Some(min),
                    max: Some(max),
                    median: Some(median),
                }
            },
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NormalizationKind {
    Aggregate,
    PerRun,
    PerWorkUnit,
}

impl NormalizationKind {
    #[must_use]
    pub const fn table_suffix(self) -> &'static str {
        match self {
            Self::Aggregate => "",
            Self::PerRun => " per run",
            Self::PerWorkUnit => " per unit of work",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct NormalizationBasis {
    pub kind: NormalizationKind,
    pub base_divisor: u64,
    pub current_divisor: u64,
}

impl NormalizationBasis {
    #[must_use]
    pub fn resolve(
        base_runs: usize,
        current_runs: usize,
        base_work: Option<u64>,
        current_work: Option<u64>,
    ) -> Self {
        if let (Some(bw), Some(cw)) = (base_work, current_work) {
            return Self {
                kind: NormalizationKind::PerWorkUnit,
                base_divisor: bw.max(1),
                current_divisor: cw.max(1),
            };
        }
        if base_runs != current_runs {
            return Self {
                kind: NormalizationKind::PerRun,
                base_divisor: u64::try_from(base_runs.max(1)).unwrap_or(u64::MAX),
                current_divisor: u64::try_from(current_runs.max(1)).unwrap_or(u64::MAX),
            };
        }
        Self {
            kind: NormalizationKind::Aggregate,
            base_divisor: 1,
            current_divisor: 1,
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "normalized per-run and per-work-unit costs preserve fractional precision in f64"
    )]
    #[must_use]
    pub fn divide_f64(value: u64, divisor: u64) -> f64 {
        value as f64 / divisor.max(1) as f64
    }

    #[allow(dead_code, reason = "kept for legacy integer normalization callers")]
    #[must_use]
    pub fn divide(value: u64, divisor: u64) -> u64 {
        if divisor <= 1 {
            return value;
        }
        let rounded = (u128::from(value) + u128::from(divisor) / 2) / u128::from(divisor);
        u64::try_from(rounded).unwrap_or(u64::MAX)
    }

    #[allow(
        dead_code,
        reason = "superseded by fractional normalization in display/JSON"
    )]
    pub fn normalize_costs(costs: &mut Costs, divisor: u64) {
        if divisor <= 1 {
            return;
        }
        costs.weight = Self::divide(costs.weight, divisor);
        for row in &mut costs.rows {
            row.own = Self::divide(row.own, divisor);
            row.total = Self::divide(row.total, divisor);
        }
    }

    #[allow(
        dead_code,
        reason = "superseded by fractional normalization in display/JSON"
    )]
    pub fn normalize_tree(tree: &mut CallTree, divisor: u64) {
        if divisor <= 1 {
            return;
        }
        tree.weight = Self::divide(tree.weight, divisor);
        for own in &mut tree.own {
            *own = Self::divide(*own, divisor);
        }
        for total in &mut tree.total {
            *total = Self::divide(*total, divisor);
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NoiseEvaluation {
    pub basis: &'static str,
    pub evaluated_quantity: String,
    pub evaluated_metric: String,
    pub mean_before: f64,
    pub mean_after: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mean_pct_change: Option<f64>,
    pub standard_error: f64,
    pub within_variance: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct CompatibilityFinding {
    pub code: &'static str,
    pub field: &'static str,
    pub before: String,
    pub after: String,
    pub consequence: String,
    pub remedy: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ComparisonAnalysis {
    pub normalization: NormalizationKind,
    pub unit: String,
    pub base_runs: usize,
    pub current_runs: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_selected_iteration: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_selected_iteration: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_source_file_runs: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_source_file_runs: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_work: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_work: Option<u64>,
    pub aggregate_before: u64,
    pub aggregate_after: u64,
    pub aggregate_delta: i128,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aggregate_pct_change: Option<f64>,
    pub normalized_before: f64,
    pub normalized_after: f64,
    pub normalized_delta: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normalized_pct_change: Option<f64>,
    pub base_spread: RunSpread,
    pub current_spread: RunSpread,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub noise_evaluation: Option<NoiseEvaluation>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub compatibility: Vec<CompatibilityFinding>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<Diagnostic>,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "percentage change needs no more precision than f64's"
)]
fn pct_change_u64(before: u64, after: u64) -> Option<f64> {
    (before > 0).then(|| (i128::from(after) - i128::from(before)) as f64 * 100.0 / before as f64)
}

fn pct_change_f64(before: f64, after: f64) -> Option<f64> {
    (before != 0.0 && before.is_finite() && after.is_finite())
        .then(|| (after - before) * 100.0 / before)
}

pub struct ComparisonInput<'a> {
    pub base: &'a Profile,
    pub current: &'a Profile,
    pub unit: &'a str,
    pub aggregate_before: u64,
    pub aggregate_after: u64,
    pub source: Source,
    pub event: Option<u32>,
    pub base_event: Option<u32>,
    pub metric: Option<Metric>,
    pub threads_filtered: bool,
    pub base_threads_filtered: bool,
    pub base_work: Option<u64>,
    pub current_work: Option<u64>,
    pub base_run: Option<&'a RunRecord>,
    pub current_run: Option<&'a RunRecord>,
}

impl ComparisonAnalysis {
    #[expect(
        clippy::cast_precision_loss,
        clippy::too_many_lines,
        reason = "computes unified spread, fractional normalization, noise, and compatibility findings"
    )]
    #[must_use]
    pub fn compute(input: &ComparisonInput<'_>) -> Self {
        let base_spread = RunSpread::for_profile_with_run(
            input.base,
            input.unit,
            input.aggregate_before,
            input.source,
            input.base_event,
            input.metric,
            input.base_threads_filtered,
            input.base_run,
        );
        let current_spread = RunSpread::for_profile_with_run(
            input.current,
            input.unit,
            input.aggregate_after,
            input.source,
            input.event,
            input.metric,
            input.threads_filtered,
            input.current_run,
        );
        let basis = NormalizationBasis::resolve(
            base_spread.runs,
            current_spread.runs,
            input.base_work,
            input.current_work,
        );

        let normalized_before =
            NormalizationBasis::divide_f64(input.aggregate_before, basis.base_divisor);
        let normalized_after =
            NormalizationBasis::divide_f64(input.aggregate_after, basis.current_divisor);

        let mut diagnostics = Vec::new();
        let mut noise_evaluation = None;

        if base_spread.runs >= 2 && current_spread.runs >= 2 {
            if let (Some(sd_b), Some(sd_a)) = (base_spread.stddev, current_spread.stddev) {
                let se = (sd_b * sd_b / base_spread.runs as f64
                    + sd_a * sd_a / current_spread.runs as f64)
                    .sqrt();
                let mean_pct = pct_change_f64(base_spread.mean, current_spread.mean);
                let within_variance =
                    se > 0.0 && (current_spread.mean - base_spread.mean).abs() < 2.0 * se;
                let evaluated_quantity = if basis.kind == NormalizationKind::PerWorkUnit {
                    format!(
                        "unnormalized per-run {} totals (not scaled by --work/--base-work)",
                        input.unit
                    )
                } else {
                    format!("per-run mean {} total", input.unit)
                };
                noise_evaluation = Some(NoiseEvaluation {
                    basis: "per_run_mean",
                    evaluated_quantity: evaluated_quantity.clone(),
                    evaluated_metric: input.unit.to_owned(),
                    mean_before: base_spread.mean,
                    mean_after: current_spread.mean,
                    mean_pct_change: mean_pct,
                    standard_error: se,
                    within_variance,
                });
                if within_variance {
                    let pct_str =
                        mean_pct.map_or_else(|| "n/a".to_owned(), |p| format!("{p:+.1}%"));
                    diagnostics.push(Diagnostic::warning(
                        "within_run_variance",
                        format!(
                            "Note: the per-run mean change ({pct_str}, evaluating {evaluated_quantity}) is within run-to-run variance; record more runs (--repeat N) to confirm."
                        ),
                        Some(serde_json::json!({
                            "basis": "per_run_mean",
                            "evaluated_quantity": evaluated_quantity,
                            "mean_before": base_spread.mean,
                            "mean_after": current_spread.mean,
                            "mean_pct_change": mean_pct,
                            "standard_error": se,
                            "unit": input.unit,
                        })),
                    ));
                }
            } else {
                let reason = base_spread
                    .unavailable_reason
                    .as_deref()
                    .or(current_spread.unavailable_reason.as_deref())
                    .unwrap_or("per-run spread is unavailable for the selected metric");
                diagnostics.push(Diagnostic::info(
                    "metric_spread_unavailable",
                    format!("Note: {reason}."),
                    Some(serde_json::json!({
                        "unit": input.unit,
                        "base_runs": base_spread.runs,
                        "current_runs": current_spread.runs,
                    })),
                ));
            }
        } else if base_spread.runs <= 1 && current_spread.runs <= 1 {
            diagnostics.push(Diagnostic::warning(
                "single_run_comparison",
                format!(
                    "Note: comparing single runs ({} total) with no run-to-run noise estimate; record with --repeat N (e.g. --repeat 5) to measure spread.",
                    input.unit
                ),
                Some(serde_json::json!({
                    "base_runs": base_spread.runs,
                    "current_runs": current_spread.runs,
                    "evaluated_quantity": format!("single-run {} total", input.unit),
                })),
            ));
        } else {
            diagnostics.push(Diagnostic::warning(
                "one_sided_repetitions",
                format!(
                    "Note: only one side has repeated runs (before: {}, after: {}); evaluating {} totals—record both with --repeat N to estimate noise.",
                    base_spread.runs, current_spread.runs, input.unit
                ),
                Some(serde_json::json!({
                    "base_runs": base_spread.runs,
                    "current_runs": current_spread.runs,
                    "evaluated_quantity": format!("per-run {} total", input.unit),
                })),
            ));
        }

        let compatibility = collect_compatibility(
            input.base,
            input.current,
            input.metric,
            input.base_run,
            input.current_run,
        );
        for finding in &compatibility {
            diagnostics.push(Diagnostic::warning(
                finding.code,
                format!(
                    "Note: {} differs (before: {}, after: {}); {}. {}",
                    finding.field,
                    finding.before,
                    finding.after,
                    finding.consequence,
                    finding.remedy
                ),
                Some(serde_json::json!({
                    "field": finding.field,
                    "before": finding.before,
                    "after": finding.after,
                    "consequence": finding.consequence,
                    "remedy": finding.remedy,
                })),
            ));
        }

        Self {
            normalization: basis.kind,
            unit: input.unit.to_owned(),
            base_runs: base_spread.runs,
            current_runs: current_spread.runs,
            base_selected_iteration: base_spread.selected_iteration,
            current_selected_iteration: current_spread.selected_iteration,
            base_source_file_runs: base_spread.source_file_runs,
            current_source_file_runs: current_spread.source_file_runs,
            base_work: input.base_work,
            current_work: input.current_work,
            aggregate_before: input.aggregate_before,
            aggregate_after: input.aggregate_after,
            aggregate_delta: i128::from(input.aggregate_after) - i128::from(input.aggregate_before),
            aggregate_pct_change: pct_change_u64(input.aggregate_before, input.aggregate_after),
            normalized_before,
            normalized_after,
            normalized_delta: normalized_after - normalized_before,
            normalized_pct_change: pct_change_f64(normalized_before, normalized_after),
            base_spread,
            current_spread,
            noise_evaluation,
            compatibility,
            diagnostics,
        }
    }

    #[must_use]
    pub fn basis(&self) -> NormalizationBasis {
        NormalizationBasis::resolve(
            self.base_runs,
            self.current_runs,
            self.base_work,
            self.current_work,
        )
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "summary spread values are non-negative display approximations"
    )]
    pub fn format_spread_line(&self) -> Option<String> {
        let (Some(sd_b), Some(min_b), Some(max_b)) = (
            self.base_spread.stddev,
            self.base_spread.min,
            self.base_spread.max,
        ) else {
            return None;
        };
        let (Some(sd_a), Some(min_a), Some(max_a)) = (
            self.current_spread.stddev,
            self.current_spread.min,
            self.current_spread.max,
        ) else {
            return None;
        };
        let fmt = |v: f64| format_weight_f64(v, &self.unit, false);
        Some(format!(
            "Spread across runs: before {} runs (mean {} ± {}, range {}..{}), after {} runs (mean {} ± {}, range {}..{}).",
            self.base_spread.runs,
            fmt(self.base_spread.mean),
            fmt(sd_b),
            format_weight(min_b.into(), &self.unit, false),
            format_weight(max_b.into(), &self.unit, false),
            self.current_spread.runs,
            fmt(self.current_spread.mean),
            fmt(sd_a),
            format_weight(min_a.into(), &self.unit, false),
            format_weight(max_a.into(), &self.unit, false),
        ))
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    reason = "checks all recorded compatibility dimensions between base and current captures"
)]
fn collect_compatibility(
    base: &Profile,
    current: &Profile,
    metric: Option<Metric>,
    base_run: Option<&RunRecord>,
    current_run: Option<&RunRecord>,
) -> Vec<CompatibilityFinding> {
    let mut findings = Vec::new();

    // Arguments mismatch (ignoring the executable path itself, which commonly differs between before/after builds).
    let args_of = |p: &Profile| -> Option<Vec<String>> {
        p.recorded_command()
            .and_then(|c| c.arguments)
            .map(|mut argv| {
                if !argv.is_empty() {
                    argv.remove(0);
                }
                argv
            })
    };
    if let (Some(a), Some(b)) = (args_of(base), args_of(current))
        && a != b
    {
        findings.push(CompatibilityFinding {
            code: "arguments_mismatch",
            field: "workload arguments",
            before: if a.is_empty() {
                "(none)".to_owned()
            } else {
                a.join(" ")
            },
            after: if b.is_empty() {
                "(none)".to_owned()
            } else {
                b.join(" ")
            },
            consequence: "the two recordings may have executed different workloads".to_owned(),
            remedy: "Record both builds with identical arguments or pass --work / --base-work to normalize.".to_owned(),
        });
    }

    // CPU model mismatch.
    let model_b = base.setting("cpu model");
    let model_a = current.setting("cpu model");
    if let (Some(b), Some(a)) = (model_b, model_a)
        && b != a
    {
        findings.push(CompatibilityFinding {
            code: "cpu_model_mismatch",
            field: "CPU model",
            before: b.to_owned(),
            after: a.to_owned(),
            consequence: "microarchitectural differences can dominate timing and cycle counts"
                .to_owned(),
            remedy: "Record both builds on the same machine.".to_owned(),
        });
    }

    // CPU affinity mismatch.
    let cpus_b = base.setting("cpus");
    let cpus_a = current.setting("cpus");
    if cpus_b != cpus_a {
        findings.push(CompatibilityFinding {
            code: "cpu_affinity_mismatch",
            field: "CPU affinity",
            before: cpus_b.unwrap_or("unpinned").to_owned(),
            after: cpus_a.unwrap_or("unpinned").to_owned(),
            consequence: "core placement and turbo headroom may differ between runs".to_owned(),
            remedy: "Pin both recordings to the same CPU set with --cpu.".to_owned(),
        });
    }

    // Effective clock shift when comparing in time.
    if let (Some(ghz0), Some(ghz1)) = (
        effective_clock_ghz_for_run(base, base_run),
        effective_clock_ghz_for_run(current, current_run),
    ) && ghz0 > 0.0
    {
        let shift_pct = (ghz1 - ghz0) * 100.0 / ghz0;
        if shift_pct.abs() > CLOCK_SHIFT_THRESHOLD_PCT
            && matches!(metric, None | Some(Metric::Time))
        {
            findings.push(CompatibilityFinding {
                code: "effective_clock_divergence",
                field: "effective clock",
                before: format!("{ghz0:.2} GHz"),
                after: format!("{ghz1:.2} GHz ({shift_pct:+.1}%)"),
                consequence:
                    "CPU frequency scaling affects elapsed time independently of code efficiency"
                        .to_owned(),
                remedy: "Use --metric cycles for frequency-independent per-function deltas."
                    .to_owned(),
            });
        }
    }

    // Sampling source / rate mismatch.
    let src_b = base.setting("source");
    let src_a = current.setting("source");
    if let (Some(b), Some(a)) = (src_b, src_a)
        && b != a
    {
        findings.push(CompatibilityFinding {
            code: "sampling_source_mismatch",
            field: "sampling source",
            before: b.to_owned(),
            after: a.to_owned(),
            consequence: "different sampling events or rates change precision and overhead"
                .to_owned(),
            remedy: "Record both builds with the same --event and --rate/--preset.".to_owned(),
        });
    }

    // Kernel stacks setting mismatch.
    let ks_b = base.setting("kernel stacks");
    let ks_a = current.setting("kernel stacks");
    if let (Some(b), Some(a)) = (ks_b, ks_a)
        && b != a
    {
        findings.push(CompatibilityFinding {
            code: "kernel_stacks_mismatch",
            field: "kernel stacks",
            before: b.to_owned(),
            after: a.to_owned(),
            consequence: "kernel time attribution differs between the two captures".to_owned(),
            remedy: "Record both builds with matching --kernel-stacks / --no-kernel-stacks."
                .to_owned(),
        });
    }

    // Coverage divergence (>10 percentage points).
    let cov = |p: &Profile, run: Option<&RunRecord>| -> Option<f64> {
        let (sampled, counted) = run.map_or_else(
            || (p.sampled_cpu(), p.counted()),
            |r| (r.sampled_cpu_ns, r.counted_cpu_ns),
        );
        (counted > 0).then(|| (sampled as f64 * 100.0 / counted as f64).min(100.0))
    };
    if let (Some(c0), Some(c1)) = (cov(base, base_run), cov(current, current_run))
        && (c1 - c0).abs() > COVERAGE_MISMATCH_THRESHOLD_PCT
    {
        findings.push(CompatibilityFinding {
            code: "coverage_mismatch",
            field: "CPU sampling coverage",
            before: format!("{c0:.0}%"),
            after: format!("{c1:.0}%"),
            consequence: "one recording sampled substantially less of total CPU time".to_owned(),
            remedy: "Check kernel stack settings and lost samples, and re-record under matching conditions.".to_owned(),
        });
    }

    // PMU cycles available on only one side.
    let has_cycles = |p: &Profile, run: Option<&RunRecord>| -> bool {
        run.map_or_else(
            || p.setting(pmu_keys::CYCLES).is_some(),
            |r| r.cycles.is_some(),
        )
    };
    let b_has_cycles = has_cycles(base, base_run);
    let c_has_cycles = has_cycles(current, current_run);
    if b_has_cycles != c_has_cycles {
        findings.push(CompatibilityFinding {
            code: "hw_counters_mismatch",
            field: "hardware counters",
            before: if b_has_cycles {
                "recorded".to_owned()
            } else {
                "unavailable".to_owned()
            },
            after: if c_has_cycles {
                "recorded".to_owned()
            } else {
                "unavailable".to_owned()
            },
            consequence: "frequency and IPC comparisons are unavailable".to_owned(),
            remedy: "Record both builds with matching --hw-counters settings.".to_owned(),
        });
    }

    findings
}

#[derive(Debug, Clone, Serialize)]
pub struct RepetitionRow {
    pub index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wall_ns: Option<u64>,
    pub weight: u64,
    pub unit: String,
    pub samples: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub coverage_pct: Option<f64>,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub interrupted: bool,
    pub included: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cycles: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RepetitionsReport {
    pub runs: usize,
    pub recoverable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unavailable_reason: Option<String>,
    pub unit: String,
    pub total: u64,
    pub mean: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub median: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stddev: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max: Option<u64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub contributing_runs: Vec<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed_runs: Vec<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub interrupted_runs: Vec<u32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub records: Vec<RepetitionRow>,
}

pub fn run_status_label(exit_code: Option<i32>, signal: Option<i32>, interrupted: bool) -> String {
    let base = match (exit_code, signal) {
        (Some(0), _) => "ok (0)".to_owned(),
        (Some(code), _) => format!("exit {code}"),
        (None, Some(sig)) => format!("signal {sig}"),
        (None, None) => "unknown".to_owned(),
    };
    if interrupted {
        format!("{base}, interrupted")
    } else {
        base
    }
}

impl RepetitionsReport {
    #[expect(
        clippy::cast_precision_loss,
        reason = "summary coverage and spread statistics need f64 precision"
    )]
    #[must_use]
    pub fn from_profile(profile: &Profile, unit: &str) -> Option<Self> {
        let count = run_count(profile);
        let records = profile.run_records();
        if count <= 1 && records.is_none() {
            return None;
        }
        let spread = RunSpread::for_profile(
            profile,
            unit,
            profile.total_weight(),
            Source::Samples,
            None,
            None,
            false,
        );
        let Some(raw_records) = records else {
            return Some(Self {
                runs: count,
                recoverable: false,
                unavailable_reason: Some(
                    "individual repetitions cannot be recovered from this older merged recording \
                     (it stores only aggregate run weights); re-record with a current build of \
                     microscope to inspect or select individual runs"
                        .to_owned(),
                ),
                unit: unit.to_owned(),
                total: spread.total,
                mean: spread.mean,
                median: spread.median,
                stddev: spread.stddev,
                min: spread.min,
                max: spread.max,
                contributing_runs: Vec::new(),
                failed_runs: Vec::new(),
                interrupted_runs: Vec::new(),
                records: Vec::new(),
            });
        };

        let mut contributing_runs = Vec::new();
        let mut failed_runs = Vec::new();
        let mut interrupted_runs = Vec::new();
        let mut rows = Vec::with_capacity(raw_records.len());
        for rec in raw_records {
            if rec.included {
                contributing_runs.push(rec.index);
            }
            if rec.exit_code.is_some_and(|c| c != 0) || rec.signal.is_some() {
                failed_runs.push(rec.index);
            }
            if rec.interrupted {
                interrupted_runs.push(rec.index);
            }
            let coverage_pct = (rec.counted_cpu_ns > 0).then(|| {
                (rec.sampled_cpu_ns as f64 * 100.0 / rec.counted_cpu_ns as f64).min(100.0)
            });
            rows.push(RepetitionRow {
                index: rec.index,
                wall_ns: rec.wall_ns,
                weight: rec.weight,
                unit: unit.to_owned(),
                samples: rec.samples,
                coverage_pct,
                status: run_status_label(rec.exit_code, rec.signal, rec.interrupted),
                exit_code: rec.exit_code,
                signal: rec.signal,
                interrupted: rec.interrupted,
                included: rec.included,
                cycles: rec.cycles,
                instructions: rec.instructions,
            });
        }
        let weights: Vec<u64> = rows.iter().map(|r| r.weight).collect();
        let total: u64 = weights.iter().copied().sum();
        let (mean, stddev, min, max, median) = spread_stats(&weights);
        Some(Self {
            runs: rows.len(),
            recoverable: true,
            unavailable_reason: None,
            unit: unit.to_owned(),
            total,
            mean,
            median: Some(median),
            stddev,
            min: Some(min),
            max: Some(max),
            contributing_runs,
            failed_runs,
            interrupted_runs,
            records: rows,
        })
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "summary display values are non-negative"
    )]
    pub fn write_text(&self, out: &mut impl std::io::Write) -> anyhow::Result<()> {
        let fmt = |v: u64| format_weight(v.into(), &self.unit, false);
        let fmt_f = |v: f64| format_weight((v.round() as u64).into(), &self.unit, false);
        writeln!(
            out,
            "Repetitions: {} runs (total {}, mean {}, median {}{})",
            self.runs,
            fmt(self.total),
            fmt_f(self.mean),
            self.median.map_or_else(|| "n/a".to_owned(), fmt_f),
            match (self.min, self.max) {
                (Some(lo), Some(hi)) => format!(", range {}..{}", fmt(lo), fmt(hi)),
                _ => String::new(),
            }
        )?;
        if let Some(reason) = &self.unavailable_reason {
            writeln!(out, "Note: {reason}.")?;
            return Ok(());
        }
        let contrib = self
            .contributing_runs
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        writeln!(out, "Contributing runs: [{contrib}]")?;
        if !self.failed_runs.is_empty() {
            let failed = self
                .failed_runs
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(out, "Failed runs: [{failed}]")?;
        }
        if !self.interrupted_runs.is_empty() {
            let interrupted = self
                .interrupted_runs
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            writeln!(out, "Interrupted runs: [{interrupted}]")?;
        }
        writeln!(out)?;
        let mut table = crate::present::table::Table::new(vec![
            crate::present::table::Column::right("run"),
            crate::present::table::Column::right("wall"),
            crate::present::table::Column::right("cpu/weight"),
            crate::present::table::Column::right("samples"),
            crate::present::table::Column::right("coverage"),
            crate::present::table::Column::right("cycles"),
            crate::present::table::Column::right("instructions"),
            crate::present::table::Column::left("status"),
        ]);
        for row in &self.records {
            let wall = row.wall_ns.map_or_else(
                || "-".to_owned(),
                |ns| format_weight(ns.into(), "nanoseconds", false),
            );
            let cov = row
                .coverage_pct
                .map_or_else(|| "-".to_owned(), |p| format!("{p:.0}%"));
            let cycles = row
                .cycles
                .map_or_else(|| "-".to_owned(), |c| super::report::grouped(u128::from(c)));
            let insns = row
                .instructions
                .map_or_else(|| "-".to_owned(), |i| super::report::grouped(u128::from(i)));
            table.row(vec![
                row.index.to_string(),
                wall,
                fmt(row.weight),
                row.samples.to_string(),
                cov,
                cycles,
                insns,
                row.status.clone(),
            ]);
        }
        writeln!(out, "{}", table.render())?;
        Ok(())
    }
}
