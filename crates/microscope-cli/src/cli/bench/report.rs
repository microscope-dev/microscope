//! Report types, follow-up profile diff formatting, and text rendering for `microscope bench`.

use std::io::Write;
use std::path::Path;

use anyhow::Result;
use microscope_engine::profiler::{
    Granularity, Look, Profile, Query, Side, Source, diff_costs, symbol_norm,
};
use serde::Serialize;

use super::stats::{PairObservation, PairedComparisonStats, Verdict};

pub const BENCH_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize)]
pub struct ExecutableIdentity {
    pub command: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PhaseFailure {
    pub phase: &'static str,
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

#[derive(Debug, Clone, Serialize)]
pub struct BuildCalibration {
    pub build: String,
    pub command: String,
    pub achieved_wall_ns: u64,
    pub met_target: bool,
    pub shortfall_ns: u64,
}

#[derive(Debug, Clone, Serialize)]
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

#[derive(Debug, Clone, Serialize)]
pub struct BenchEnvironmentMeta {
    pub cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requested_cpu: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effective_cpu: Option<String>,
    pub cpu_model: String,
    pub os: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kernel_release: Option<String>,
    pub process_startup_included: bool,
    pub startup_note: &'static str,
    pub workload_equivalence: &'static str,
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

#[derive(Debug, Clone, Serialize)]
pub struct ProfileDeltaRow {
    pub function: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_name: Option<String>,
    pub status: &'static str,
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

#[derive(Debug, Clone, Serialize)]
pub struct ProfileExplanation {
    pub available: bool,
    pub status: &'static str,
    pub phase: &'static str,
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
            status: "unavailable",
            phase: "profile",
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
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CandidateBenchReport {
    pub candidate_index: usize,
    pub candidate: ExecutableIdentity,
    pub stats: PairedComparisonStats,
    pub pairs: Vec<PairObservation>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub phase_failures: Vec<PhaseFailure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_explanation: Option<ProfileExplanation>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BenchReport {
    pub schema_version: u32,
    pub reader_version: String,
    pub reader_build_id: String,
    pub baseline: ExecutableIdentity,
    pub environment: BenchEnvironmentMeta,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub phase_failures: Vec<PhaseFailure>,
    pub candidates: Vec<CandidateBenchReport>,
    pub overall_verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winner_note: Option<String>,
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
                status,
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
        status: "available",
        phase: "profile",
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
    }
}

pub fn fmt_ns(ns: f64) -> String {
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

fn format_phase_failure(failure: &PhaseFailure) -> String {
    let mut parts = vec![format!("phase {}", failure.phase), failure.build.clone()];
    if let Some(round) = failure.round {
        parts.push(format!("round {round}"));
    }
    if let Some(inv) = failure.invocation {
        parts.push(format!("invocation {inv}"));
    }
    if failure.timed_out {
        parts.push("timed out".to_owned());
    } else if let Some(sig) = failure.signal {
        parts.push(format!("signal {sig}"));
    } else if let Some(code) = failure.exit_code
        && code != 0
    {
        parts.push(format!("exit {code}"));
    }
    format!("{} — {}", parts.join(", "), failure.detail)
}

#[expect(
    clippy::too_many_lines,
    reason = "formats summary header, calibration details, per-candidate tables, verdicts, and follow-up profile status"
)]
pub fn write_text(report: &BenchReport, out: &mut impl Write) -> Result<()> {
    writeln!(
        out,
        "Microscope bench  {} ({})",
        report.reader_version, report.reader_build_id
    )?;
    writeln!(
        out,
        "Primary metric    wall time per completed process (process startup included)"
    )?;
    writeln!(out, "Baseline          {}", report.baseline.command)?;
    if let Some(cpu) = &report.environment.effective_cpu {
        writeln!(
            out,
            "CPU affinity      {} (requested: {})",
            cpu,
            report
                .environment
                .requested_cpu
                .as_deref()
                .unwrap_or("inherited")
        )?;
    }
    writeln!(
        out,
        "Workload check    {}",
        report.environment.workload_equivalence
    )?;
    if let Some(cal) = &report.environment.calibration {
        #[expect(clippy::cast_precision_loss, reason = "display nanoseconds")]
        let target = fmt_ns(cal.target_ns as f64);
        writeln!(
            out,
            "Calibration       work_count={} (target >= {target} for fastest build{})",
            cal.chosen_work_count,
            if cal.capped {
                format!(", capped at {}", cal.max_work_count)
            } else if cal.shortfall {
                ", short of target".to_owned()
            } else {
                String::new()
            }
        )?;
        for b in &cal.builds {
            #[expect(clippy::cast_precision_loss, reason = "display nanoseconds")]
            let achieved = fmt_ns(b.achieved_wall_ns as f64);
            if b.met_target {
                writeln!(out, "  {:<14}  {} (met target)", b.build, achieved)?;
            } else {
                #[expect(clippy::cast_precision_loss, reason = "display nanoseconds")]
                let short = fmt_ns(b.shortfall_ns as f64);
                writeln!(out, "  {:<14}  {} (shortfall: {short})", b.build, achieved)?;
            }
        }
        if let Some(note) = &cal.note {
            writeln!(out, "  Note: {note}")?;
        }
    } else if report.environment.work_count_per_pair_side > 1 {
        writeln!(
            out,
            "Calibrated batch  {} sequential invocations per pair side ({})",
            report.environment.work_count_per_pair_side, report.environment.startup_note
        )?;
    }
    if !report.phase_failures.is_empty() {
        writeln!(out, "Phase failures:")?;
        for failure in &report.phase_failures {
            writeln!(out, "  - {}", format_phase_failure(failure))?;
        }
    }
    writeln!(out)?;

    for cand in &report.candidates {
        let s = &cand.stats;
        if report.candidates.len() > 1 {
            writeln!(
                out,
                "=== Candidate {}: {} ===",
                cand.candidate_index, cand.candidate.command
            )?;
        } else {
            writeln!(out, "Candidate         {}", cand.candidate.command)?;
        }
        writeln!(
            out,
            "Measured pairs    {} of {} usable       Warmups excluded    {} per build",
            s.usable_pairs, s.total_pairs, report.environment.warmup_per_build
        )?;
        writeln!(
            out,
            "Order             {} AB, {} BA          Outlier removal     {}",
            s.ab_pairs, s.ba_pairs, s.outlier_removal
        )?;
        writeln!(out)?;

        let mut table = crate::present::table::Table::new(vec![
            crate::present::table::Column::left("Metric"),
            crate::present::table::Column::right("Baseline median (IQR)"),
            crate::present::table::Column::right("Candidate median (IQR)"),
        ]);
        if let (Some(bw), Some(cw)) = (&s.baseline_wall, &s.candidate_wall) {
            table.row(vec![
                "Wall time".to_owned(),
                format!("{} ({})", fmt_ns(bw.median), fmt_ns(bw.iqr)),
                format!("{} ({})", fmt_ns(cw.median), fmt_ns(cw.iqr)),
            ]);
        }
        if let (Some(bc), Some(cc)) = (&s.baseline_cpu, &s.candidate_cpu) {
            table.row(vec![
                "CPU time".to_owned(),
                format!("{} ({})", fmt_ns(bc.median), fmt_ns(bc.iqr)),
                format!("{} ({})", fmt_ns(cc.median), fmt_ns(cc.iqr)),
            ]);
        }
        if let (Some(bc), Some(cc)) = (&s.baseline_cycles, &s.candidate_cycles) {
            table.row(vec![
                "Cycles".to_owned(),
                format!("{:.0} ({:.0})", bc.median, bc.iqr),
                format!("{:.0} ({:.0})", cc.median, cc.iqr),
            ]);
        }
        if let (Some(bi), Some(ci)) = (&s.baseline_instructions, &s.candidate_instructions) {
            table.row(vec![
                "Instructions".to_owned(),
                format!("{:.0} ({:.0})", bi.median, bi.iqr),
                format!("{:.0} ({:.0})", ci.median, ci.iqr),
            ]);
        }
        if let (Some(bi), Some(ci)) = (s.baseline_ipc_median, s.candidate_ipc_median) {
            table.row(vec![
                "IPC".to_owned(),
                format!("{bi:.2}"),
                format!("{ci:.2}"),
            ]);
        }
        writeln!(out, "{}", table.render())?;
        if let Some(reason) = &s.pmu_unavailable_reason {
            writeln!(out, "PMU counters      unavailable ({reason})")?;
        }
        writeln!(out)?;

        if let Some(pct) = s.paired_wall_pct_median {
            let ci_text = s.paired_wall_pct_ci.as_ref().map_or_else(
                || "95% interval unavailable (< 6 usable pairs)".to_owned(),
                |ci| {
                    format!(
                        "95% interval [{:+.2}%, {:+.2}%] ({}; achieved {:.1}%)",
                        ci.low_pct,
                        ci.high_pct,
                        ci.method,
                        ci.achieved_coverage * 100.0
                    )
                },
            );
            writeln!(out, "Paired wall-time change  {pct:+.2}%    {ci_text}")?;
        }
        writeln!(
            out,
            "Decision                 {}    Practical threshold ±{:.1}%",
            s.verdict.label(),
            s.threshold_pct
        )?;
        writeln!(out, "Basis                    {}", s.verdict_reason)?;
        for failure in &cand.phase_failures {
            writeln!(out, "  Failed phase: {}", format_phase_failure(failure))?;
        }
        if s.invalid_pairs > 0 {
            for pair in cand.pairs.iter().filter(|p| !p.usable).take(5) {
                if let Some(reason) = &pair.exclusion_reason {
                    writeln!(out, "  Invalid pair {}: {reason}", pair.pair_index)?;
                }
            }
        }
        if let Some(exp) = &cand.profile_explanation {
            writeln!(out)?;
            if exp.available {
                writeln!(
                    out,
                    "Follow-up profile diff (saved: {} vs {}, unit: {}):",
                    exp.baseline_profile.as_deref().unwrap_or("none"),
                    exp.candidate_profile.as_deref().unwrap_or("none"),
                    exp.unit
                )?;
                writeln!(out, "  {}", exp.note)?;
                let mut ptable = crate::present::table::Table::new(vec![
                    crate::present::table::Column::right("before"),
                    crate::present::table::Column::right("after"),
                    crate::present::table::Column::right("delta"),
                    crate::present::table::Column::right("share"),
                    crate::present::table::Column::left("function (sampled estimate)"),
                ]);
                for row in &exp.top_changes {
                    let sign = if row.delta_own_ns < 0.0 { "-" } else { "+" };
                    let delta_abs = fmt_ns(row.delta_own_ns.abs());
                    ptable.row(vec![
                        fmt_ns(row.before_own_ns),
                        fmt_ns(row.after_own_ns),
                        format!("{sign}{delta_abs}"),
                        format!(
                            "{:.1}% -> {:.1}%",
                            row.share_before_pct, row.share_after_pct
                        ),
                        if row.status == "changed" {
                            row.function.clone()
                        } else {
                            format!("{} [{}]", row.function, row.status)
                        },
                    ]);
                }
                writeln!(out, "{}", ptable.render())?;
            } else {
                writeln!(out, "Follow-up profile diff   unavailable ({})", exp.note)?;
            }
        }
        writeln!(out)?;
    }

    if let Some(note) = &report.winner_note {
        writeln!(out, "Multi-candidate summary: {note}")?;
    }
    Ok(())
}
