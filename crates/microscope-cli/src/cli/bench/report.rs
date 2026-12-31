//! Report types, follow-up profile diff formatting, and text rendering for `microscope bench`.

use std::collections::BTreeMap;
#[cfg(test)]
use std::io::Write;
use std::path::Path;

#[cfg(test)]
use anyhow::Result;
use microscope_engine::profiler::{
    Granularity, Look, Profile, Query, Side, Source, diff_costs, symbol_norm,
};
use serde::{Deserialize, Serialize};

use super::stats::{PairObservation, PairedComparisonStats, Verdict};

pub const BENCH_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutableIdentity {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

impl ExecutableIdentity {
    #[must_use]
    pub fn display(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.command)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PhaseFailure {
    pub phase: String,
    pub build: String,
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invocation: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildCalibration {
    pub build: String,
    pub command: String,
    pub achieved_wall_ns: u64,
    pub met_target: bool,
    pub shortfall_ns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationSummary {
    pub target_ns: u64,
    pub chosen_work_count: u64,
    pub max_work_count: u64,
    pub capped: bool,
    pub shortfall: bool,
    pub builds: Vec<BuildCalibration>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchEnvironmentMeta {
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shell: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub input_file: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_cpu: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_cpu: Option<String>,
    pub cpu_model: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel_release: Option<String>,
    pub process_startup_included: bool,
    pub startup_note: String,
    pub workload_equivalence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workload_label: Option<String>,
    pub shared_args: Vec<String>,
    pub shared_args_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub declared_work_per_invocation: Option<u64>,
    pub work_count_per_pair_side: u64,
    pub warmup_per_build: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calibration: Option<CalibrationSummary>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileDeltaRow {
    pub function: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_name: Option<String>,
    pub status: String,
    pub before_own_ns: f64,
    pub after_own_ns: f64,
    pub delta_own_ns: f64,
    pub raw_before_own_ns: u64,
    pub raw_after_own_ns: u64,
    pub raw_delta_own_ns: i128,
    pub share_before_pct: f64,
    pub share_after_pct: f64,
    pub sampled_estimate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProfileExplanation {
    pub available: bool,
    pub status: String,
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<PhaseFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate_profile: Option<String>,
    pub unit: String,
    pub work_denominator: u64,
    pub total_before_ns: f64,
    pub total_after_ns: f64,
    pub total_delta_ns: f64,
    pub raw_total_before_ns: u64,
    pub raw_total_after_ns: u64,
    pub raw_total_delta_ns: i128,
    pub unmatched_symbols: usize,
    pub note: String,
    pub top_changes: Vec<ProfileDeltaRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_tree_diff: Option<super::inspect::CallTreeDiffJson>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disassembly_diff: Option<super::inspect::DisassemblyDiffJson>,
}

impl ProfileExplanation {
    pub(crate) fn unavailable(work_denominator: u64, failure: PhaseFailure) -> Self {
        let denom = work_denominator.max(1);
        let note = format!(
            "Follow-up profile explanation unavailable (phase: {}, build: {}): {}",
            failure.phase, failure.build, failure.detail
        );
        Self {
            available: false,
            status: "unavailable".to_owned(),
            phase: "profile".to_owned(),
            failure: Some(failure),
            baseline_profile: None,
            candidate_profile: None,
            unit: if denom > 1 {
                "nanoseconds per unit".to_owned()
            } else {
                "nanoseconds".to_owned()
            },
            work_denominator: denom,
            total_before_ns: 0.0,
            total_after_ns: 0.0,
            total_delta_ns: 0.0,
            raw_total_before_ns: 0,
            raw_total_after_ns: 0,
            raw_total_delta_ns: 0,
            unmatched_symbols: 0,
            note,
            top_changes: Vec::new(),
            call_tree_diff: None,
            disassembly_diff: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CandidateBenchReport {
    pub candidate_index: usize,
    pub candidate: ExecutableIdentity,
    pub stats: PairedComparisonStats,
    pub pairs: Vec<PairObservation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phase_failures: Vec<PhaseFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_explanation: Option<ProfileExplanation>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchReport {
    pub schema_version: u32,
    pub reader_version: String,
    pub reader_build_id: String,
    pub baseline: ExecutableIdentity,
    pub environment: BenchEnvironmentMeta,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub phase_failures: Vec<PhaseFailure>,
    pub candidates: Vec<CandidateBenchReport>,
    pub overall_verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winner_note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SweepParameter {
    pub name: String,
    pub values: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchSweepCase {
    pub case_index: usize,
    pub parameters: BTreeMap<String, String>,
    pub label: String,
    pub report: BenchReport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchSweepReport {
    pub schema_version: u32,
    pub kind: String,
    pub reader_version: String,
    pub reader_build_id: String,
    pub parameters: Vec<SweepParameter>,
    pub cases: Vec<BenchSweepCase>,
    pub overall_verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_dir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
}

/// Persisted benchmark artifact: either a `-L` parameter sweep or a single paired comparison.
///
/// Deserialized explicitly via `show::load_artifact` rather than `#[serde(untagged)]`
/// so signed `i128` delta fields round-trip reliably.
#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum BenchArtifact {
    Sweep(BenchSweepReport),
    Single(Box<BenchReport>),
}

impl BenchArtifact {
    #[must_use]
    pub const fn overall_verdict(&self) -> Verdict {
        match self {
            Self::Sweep(s) => s.overall_verdict,
            Self::Single(r) => r.overall_verdict,
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::too_many_lines,
    reason = "normalized per-unit costs, symbol pairing, and share percentages are built together"
)]
pub fn explain_profile_diff(
    base: &Profile,
    cand: &Profile,
    base_path: &Path,
    cand_path: &Path,
    work_denominator: u64,
) -> ProfileExplanation {
    let denom = work_denominator.max(1);
    let denom_f = denom as f64;
    let query = Query {
        source: Source::Samples,
        look: Look::Code,
        ..Query::default()
    };
    let base_keys = base.keys(Granularity::Function);
    let cand_keys = cand.keys(Granularity::Function);
    let base_costs = base_keys.functions(&query);
    let cand_costs = cand_keys.functions(&query);

    // Always diff, filter, and rank on unrounded raw nanosecond weights so
    // large `--work` denominators never truncate sub-nanosecond symbols to 0.
    let mut paired = symbol_norm::pair_normalized_diffs(
        diff_costs((&cand_keys, &cand_costs), (&base_keys, &base_costs)),
        &cand_keys,
        &base_keys,
        true,
    );
    paired.retain(|row| row.cost.own > 0 || row.cost.base_own > 0);
    paired.sort_by_key(|row| {
        (
            std::cmp::Reverse(row.cost.own.abs_diff(row.cost.base_own)),
            std::cmp::Reverse(row.cost.own),
        )
    });

    let mut unmatched_symbols = 0usize;
    let base_total = base_costs.weight.max(1) as f64;
    let cand_total = cand_costs.weight.max(1) as f64;
    let mut top_changes = Vec::new();
    for entry in paired {
        let row = entry.cost;
        let status = if row.base_own == 0 && row.base_total == 0 {
            unmatched_symbols += 1;
            "new"
        } else if row.side == Side::Base || (row.own == 0 && row.total == 0) {
            unmatched_symbols += 1;
            "gone"
        } else {
            "changed"
        };
        if top_changes.len() < 15 {
            let owner = match row.side {
                Side::Current => &cand_keys,
                Side::Base => &base_keys,
            };
            let (function, base_name) = match &entry.matched {
                symbol_norm::PairedMatch::Exact => (owner.exact_name(row.key), None),
                symbol_norm::PairedMatch::Renamed { base_key } => {
                    (owner.exact_name(row.key), Some(base_keys.name(*base_key)))
                }
                symbol_norm::PairedMatch::Grouped {
                    normalized_name,
                    before_count,
                    after_count,
                } => (
                    symbol_norm::grouped_display_name(normalized_name, *before_count, *after_count),
                    None,
                ),
            };
            let raw_delta = i128::from(row.own) - i128::from(row.base_own);
            let before_norm = row.base_own as f64 / denom_f;
            let after_norm = row.own as f64 / denom_f;
            top_changes.push(ProfileDeltaRow {
                function,
                base_name,
                status: status.to_owned(),
                before_own_ns: before_norm,
                after_own_ns: after_norm,
                delta_own_ns: after_norm - before_norm,
                raw_before_own_ns: row.base_own,
                raw_after_own_ns: row.own,
                raw_delta_own_ns: raw_delta,
                share_before_pct: row.base_own as f64 * 100.0 / base_total,
                share_after_pct: row.own as f64 * 100.0 / cand_total,
                sampled_estimate: true,
            });
        }
    }

    let raw_total_before = base_costs.weight;
    let raw_total_after = cand_costs.weight;
    let total_before_ns = raw_total_before as f64 / denom_f;
    let total_after_ns = raw_total_after as f64 / denom_f;
    ProfileExplanation {
        available: true,
        status: "available".to_owned(),
        phase: "profile".to_owned(),
        failure: None,
        baseline_profile: Some(base_path.to_string_lossy().into_owned()),
        candidate_profile: Some(cand_path.to_string_lossy().into_owned()),
        unit: if denom > 1 {
            "nanoseconds per unit".to_owned()
        } else {
            "nanoseconds".to_owned()
        },
        work_denominator: denom,
        total_before_ns,
        total_after_ns,
        total_delta_ns: total_after_ns - total_before_ns,
        raw_total_before_ns: raw_total_before,
        raw_total_after_ns: raw_total_after,
        raw_total_delta_ns: i128::from(raw_total_after) - i128::from(raw_total_before),
        unmatched_symbols,
        note: "Follow-up profiles were recorded in a separate phase after timing; function costs are sampled estimates ranked by absolute own-cost change.".to_owned(),
        top_changes,
        call_tree_diff: None,
        disassembly_diff: None,
    }
}

pub fn fmt_ns(ns: f64) -> String {
    if !ns.is_finite() {
        return "n/a".to_owned();
    }
    let abs = ns.abs();
    if abs == 0.0 {
        return "0 ns".to_owned();
    }
    let sign = if ns.is_sign_negative() { "-" } else { "" };
    if abs >= 1_000_000_000.0 {
        format!("{sign}{:.3} s", abs / 1e9)
    } else if abs >= 1_000_000.0 {
        format!("{sign}{:.2} ms", abs / 1e6)
    } else if abs >= 1_000.0 {
        format!("{sign}{:.1} us", abs / 1e3)
    } else if abs >= 10.0 {
        if (abs - abs.round()).abs() < 1e-6 {
            format!("{sign}{abs:.0} ns")
        } else {
            format!("{sign}{abs:.2} ns")
        }
    } else if abs >= 1e-4 {
        format!("{sign}{abs:.5} ns")
    } else {
        format!("{sign}{abs:.3e} ns")
    }
}

#[cfg(test)]
pub fn write_text(report: &BenchReport, out: &mut impl Write) -> Result<()> {
    super::export::write_text_styled(report, &crate::present::terminal::Renderer::new(false), out)
}
