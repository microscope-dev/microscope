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
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileDeltaRow {
    pub function: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub base_name: Option<String>,
    pub status: &'static str,
    pub before_own_ns: u64,
    pub after_own_ns: u64,
    pub delta_own_ns: i128,
    pub share_before_pct: f64,
    pub share_after_pct: f64,
    pub sampled_estimate: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ProfileExplanation {
    pub baseline_profile: String,
    pub candidate_profile: String,
    pub unit: String,
    pub work_denominator: u64,
    pub total_before_ns: u64,
    pub total_after_ns: u64,
    pub total_delta_ns: i128,
    pub unmatched_symbols: usize,
    pub note: &'static str,
    pub top_changes: Vec<ProfileDeltaRow>,
}

#[derive(Debug, Clone, Serialize)]
pub struct CandidateBenchReport {
    pub candidate_index: usize,
    pub candidate: ExecutableIdentity,
    pub stats: PairedComparisonStats,
    pub pairs: Vec<PairObservation>,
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
    pub candidates: Vec<CandidateBenchReport>,
    pub overall_verdict: Verdict,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub winner_note: Option<String>,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "share percentages need f64 precision"
)]
pub(crate) fn explain_profile_diff(
    base: &Profile,
    cand: &Profile,
    base_path: &Path,
    cand_path: &Path,
    work_denominator: u64,
) -> ProfileExplanation {
    let denom = work_denominator.max(1);
    let query = Query {
        source: Source::Samples,
        look: Look::Code,
        ..Query::default()
    };
    let base_keys = base.keys(Granularity::Function);
    let cand_keys = cand.keys(Granularity::Function);
    let mut base_costs = base_keys.functions(&query);
    let mut cand_costs = cand_keys.functions(&query);

    let div = |v: u64| {
        if denom <= 1 {
            v
        } else {
            u64::try_from((u128::from(v) + u128::from(denom) / 2) / u128::from(denom))
                .unwrap_or(u64::MAX)
        }
    };
    base_costs.weight = div(base_costs.weight);
    for row in &mut base_costs.rows {
        row.own = div(row.own);
        row.total = div(row.total);
    }
    cand_costs.weight = div(cand_costs.weight);
    for row in &mut cand_costs.rows {
        row.own = div(row.own);
        row.total = div(row.total);
    }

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
            top_changes.push(ProfileDeltaRow {
                function,
                base_name,
                status,
                before_own_ns: row.base_own,
                after_own_ns: row.own,
                delta_own_ns: i128::from(row.own) - i128::from(row.base_own),
                share_before_pct: row.base_own as f64 * 100.0 / base_total,
                share_after_pct: row.own as f64 * 100.0 / cand_total,
                sampled_estimate: true,
            });
        }
    }

    ProfileExplanation {
        baseline_profile: base_path.to_string_lossy().into_owned(),
        candidate_profile: cand_path.to_string_lossy().into_owned(),
        unit: "nanoseconds".to_owned(),
        work_denominator: denom,
        total_before_ns: base_costs.weight,
        total_after_ns: cand_costs.weight,
        total_delta_ns: i128::from(cand_costs.weight) - i128::from(base_costs.weight),
        unmatched_symbols,
        note: "Follow-up profiles were recorded in a separate phase after timing; function costs are sampled estimates ranked by absolute own-cost change.",
        top_changes,
    }
}

pub(crate) fn fmt_ns(ns: f64) -> String {
    if ns >= 1_000_000_000.0 {
        format!("{:.3} s", ns / 1e9)
    } else if ns >= 1_000_000.0 {
        format!("{:.2} ms", ns / 1e6)
    } else if ns >= 1_000.0 {
        format!("{:.1} us", ns / 1e3)
    } else {
        format!("{ns:.0} ns")
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "formats summary header, per-candidate tables, verdicts, and optional profile diff"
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
    if report.environment.work_count_per_pair_side > 1 {
        writeln!(
            out,
            "Calibrated batch  {} sequential invocations per pair side ({})",
            report.environment.work_count_per_pair_side, report.environment.startup_note
        )?;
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
        if s.invalid_pairs > 0 {
            for pair in cand.pairs.iter().filter(|p| !p.usable).take(5) {
                if let Some(reason) = &pair.exclusion_reason {
                    writeln!(out, "  Invalid pair {}: {reason}", pair.pair_index)?;
                }
            }
        }
        if let Some(exp) = &cand.profile_explanation {
            writeln!(out)?;
            writeln!(
                out,
                "Follow-up profile diff (saved: {} vs {}):",
                exp.baseline_profile, exp.candidate_profile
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
                let sign = if row.delta_own_ns < 0 { "-" } else { "+" };
                #[expect(clippy::cast_precision_loss, reason = "display nanoseconds")]
                let delta_abs = fmt_ns(row.delta_own_ns.unsigned_abs() as f64);
                #[expect(clippy::cast_precision_loss, reason = "display nanoseconds")]
                ptable.row(vec![
                    fmt_ns(row.before_own_ns as f64),
                    fmt_ns(row.after_own_ns as f64),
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
        }
        writeln!(out)?;
    }

    if let Some(note) = &report.winner_note {
        writeln!(out, "Multi-candidate summary: {note}")?;
    }
    Ok(())
}
