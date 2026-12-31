//! Verdict-first colored terminal rendering, sparklines, visual bars, and
//! GitHub-flavored Markdown export for `microscope bench`.

use std::io::Write;

use anyhow::Result;

use crate::present::terminal::{Renderer, Role};

use super::report::{BenchReport, CandidateBenchReport, PhaseFailure, fmt_ns};
use super::stats::{ConfidenceInterval, PairObservation, PairedComparisonStats, Verdict};

const FAST_INVOCATION_WARNING_NS: f64 = 5_000_000.0;
const SPARK_CHARS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

#[derive(Debug, Clone, Copy, Default)]
pub struct RenderOptions<'a> {
    pub verbose: bool,
    pub tree: bool,
    /// `None` = disabled, `Some("")` = auto-pick top changed disassemblable symbol, `Some(sym)` = explicit symbol.
    pub disassemble: Option<&'a str>,
}

pub(super) const fn verdict_role(verdict: Verdict) -> Role {
    match verdict {
        Verdict::Faster => Role::Success,
        Verdict::Slower | Verdict::Invalid => Role::Error,
        Verdict::Inconclusive => Role::Warning,
        Verdict::PracticallyEquivalent => Role::Metadata,
    }
}

pub(super) fn format_speedup_short(pct: f64) -> String {
    let ratio = 1.0 + pct / 100.0;
    if !ratio.is_finite() || ratio <= 0.0 {
        return String::new();
    }
    if pct < -0.5 {
        format!("{:.2}x", 1.0 / ratio)
    } else if pct > 0.5 {
        format!("{ratio:.2}x")
    } else {
        "1.00x".to_owned()
    }
}

pub(super) fn format_speedup_phrase(pct: f64) -> String {
    let ratio = 1.0 + pct / 100.0;
    if !ratio.is_finite() || ratio <= 0.0 {
        return format!("{pct:+.2}%");
    }
    if pct < -0.5 {
        format!("{:.2}x faster ({pct:+.1}%)", 1.0 / ratio)
    } else if pct > 0.5 {
        format!("{ratio:.2}x slower ({pct:+.1}%)")
    } else {
        format!("~same ({pct:+.2}%)")
    }
}

pub(super) fn format_pct_with_ratio(pct: f64) -> String {
    let ratio = format_speedup_short(pct);
    if ratio.is_empty() {
        format!("{pct:+.1}%")
    } else {
        format!("{pct:+.1}% ({ratio})")
    }
}

/// Formats large hardware counters cleanly (e.g. `214M`, `4.2M`, `18.3K`, `850`).
#[must_use]
pub fn fmt_si(value: f64) -> String {
    if !value.is_finite() {
        return "n/a".to_owned();
    }
    let abs = value.abs();
    if abs == 0.0 {
        return "0".to_owned();
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    if abs >= 1_000_000_000.0 {
        format!("{sign}{:.2}G", abs / 1e9)
    } else if abs >= 1_000_000.0 {
        format!("{sign}{:.1}M", abs / 1e6)
    } else if abs >= 10_000.0 {
        format!("{sign}{:.1}K", abs / 1e3)
    } else if abs >= 1_000.0 {
        format!("{sign}{:.2}K", abs / 1e3)
    } else {
        format!("{sign}{abs:.0}")
    }
}

pub(super) fn render_bar(fraction: f64, width: usize) -> String {
    let clamped = fraction.clamp(0.0, 1.0);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "bounded horizontal bar cells"
    )]
    let filled = (clamped * width as f64).round() as usize;
    let full = "█".repeat(filled.min(width));
    let empty = "░".repeat(width.saturating_sub(filled));
    format!("{full}{empty}")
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

/// Renders a plain (uncolored) confidence interval bar relative to `0%` (`│`).
#[cfg(test)]
#[must_use]
pub fn render_ci_bar(median_pct: f64, ci: &ConfidenceInterval, threshold_pct: f64) -> String {
    render_ci_bar_styled(
        median_pct,
        ci,
        threshold_pct,
        Verdict::PracticallyEquivalent,
        &Renderer::new(false),
    )
}

/// Renders a colored confidence interval bar (`[━━◆━━]`) relative to `0%` (`│`).
#[must_use]
pub fn render_ci_bar_styled(
    median_pct: f64,
    ci: &ConfidenceInterval,
    threshold_pct: f64,
    verdict: Verdict,
    renderer: &Renderer<'_>,
) -> String {
    const WIDTH: usize = 33;
    let max_abs = ci
        .low_pct
        .abs()
        .max(ci.high_pct.abs())
        .max(threshold_pct * 2.0)
        .max(5.0);
    let pos = |val: f64| -> usize {
        let clamped = (val / max_abs).clamp(-1.0, 1.0);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "clamped in [0, WIDTH - 1]"
        )]
        let idx = (f64::midpoint(clamped, 1.0) * (WIDTH - 1) as f64).round() as usize;
        idx.min(WIDTH - 1)
    };
    let zero = pos(0.0);
    let lo = pos(ci.low_pct);
    let hi = pos(ci.high_pct);
    let med = pos(median_pct);
    let role = verdict_role(verdict);

    let mut bar = String::new();
    for idx in 0..WIDTH {
        if idx == med {
            bar.push_str(&renderer.paint(role, "◆").to_string());
        } else if idx >= lo && idx <= hi {
            let ch = if idx == lo && idx == hi {
                "◆"
            } else if idx == lo {
                "["
            } else if idx == hi {
                "]"
            } else if idx == zero {
                "┼"
            } else {
                "━"
            };
            bar.push_str(&renderer.paint(role, ch).to_string());
        } else if idx == zero {
            bar.push_str(&renderer.paint(Role::Metadata, "│").to_string());
        } else {
            bar.push_str(&renderer.paint(Role::Muted, ".").to_string());
        }
    }
    let left_tick = renderer.paint(Role::Muted, format!("-{max_abs:.0}%"));
    let right_tick = renderer.paint(Role::Muted, format!("+{max_abs:.0}%"));
    format!("{left_tick} {bar} {right_tick}")
}

/// Renders a per-pair sparkline (`▁▂▃▄▅▆▇█`, `×` for invalid pairs) across pair
/// order `1..N` so drift, thermal throttling, or spikes stand out immediately.
#[must_use]
pub fn render_pairs_sparkline(
    pairs: &[PairObservation],
    renderer: &Renderer<'_>,
) -> Option<String> {
    if pairs.is_empty() {
        return None;
    }
    let usable: Vec<f64> = pairs
        .iter()
        .filter(|p| p.usable)
        .filter_map(|p| p.paired_wall_pct_change)
        .collect();
    if usable.is_empty() {
        let crosses = "×".repeat(pairs.len().min(60));
        return Some(renderer.paint(Role::Error, crosses).to_string());
    }
    let mut min_v = f64::INFINITY;
    let mut max_v = f64::NEG_INFINITY;
    for &v in &usable {
        if v < min_v {
            min_v = v;
        }
        if v > max_v {
            max_v = v;
        }
    }
    let span = (max_v - min_v).max(1e-6);
    let mut out = String::new();
    for pair in pairs {
        if !pair.usable {
            out.push_str(&renderer.paint(Role::Error, "×").to_string());
            continue;
        }
        let Some(val) = pair.paired_wall_pct_change else {
            out.push_str(&renderer.paint(Role::Muted, ".").to_string());
            continue;
        };
        let norm = if (max_v - min_v).abs() < 1e-6 {
            0.5
        } else {
            ((val - min_v) / span).clamp(0.0, 1.0)
        };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "clamped in 0..=7"
        )]
        let bucket = (norm * (SPARK_CHARS.len() - 1) as f64).round() as usize;
        let ch = SPARK_CHARS
            .get(bucket.min(SPARK_CHARS.len() - 1))
            .copied()
            .unwrap_or('▄');
        let role = if val < -0.5 {
            Role::Success
        } else if val > 0.5 {
            Role::Error
        } else {
            Role::Metadata
        };
        out.push_str(&renderer.paint(role, ch.to_string()).to_string());
    }
    Some(out)
}

fn format_delta_cell(
    base: f64,
    cand: f64,
    lower_is_better: bool,
    renderer: &Renderer<'_>,
) -> String {
    if base <= 0.0 || !base.is_finite() || !cand.is_finite() {
        return renderer.paint(Role::Muted, "n/a").to_string();
    }
    let pct = (cand - base) * 100.0 / base;
    let role = if pct.abs() < 0.5 {
        Role::Metadata
    } else if (lower_is_better && pct < 0.0) || (!lower_is_better && pct > 0.0) {
        Role::Success
    } else {
        Role::Error
    };
    renderer.paint(role, format!("{pct:+.1}%")).to_string()
}

#[cfg(test)]
pub fn write_text_styled(
    report: &BenchReport,
    renderer: &Renderer<'_>,
    out: &mut impl Write,
) -> Result<()> {
    write_text_styled_with(report, renderer, RenderOptions::default(), out)
}

pub fn write_text_styled_with(
    report: &BenchReport,
    renderer: &Renderer<'_>,
    opts: RenderOptions<'_>,
    out: &mut impl Write,
) -> Result<()> {
    if opts.verbose {
        writeln!(
            out,
            "{}  {} ({})",
            renderer.paint(Role::Command, "Microscope bench"),
            report.reader_version,
            renderer.paint(Role::Metadata, &report.reader_build_id)
        )?;
        writeln!(
            out,
            "Primary metric    wall time per completed process (process startup included)"
        )?;
        if let Some(shell) = &report.environment.shell {
            writeln!(out, "Shell             {shell}")?;
        }
        if let Some(input) = &report.environment.input_file {
            writeln!(out, "Stdin input       {input}")?;
        }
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
            write_calibration_verbose(cal, renderer, out)?;
        }
        writeln!(out)?;
    }

    if !report.phase_failures.is_empty() {
        writeln!(out, "{}", renderer.paint(Role::Error, "Phase failures:"))?;
        for failure in &report.phase_failures {
            writeln!(out, "  - {}", format_phase_failure(failure))?;
        }
        writeln!(out)?;
    }

    // Multi-candidate leaderboard at the top for instant visual comparison.
    if report.candidates.len() > 1 {
        write_multi_candidate_leaderboard(report, renderer, out)?;
    }

    let base_name = report.baseline.display();
    for cand in &report.candidates {
        write_candidate_block(report, base_name, cand, renderer, opts, out)?;
    }

    if let Some(note) = &report.winner_note {
        writeln!(out, "Multi-candidate summary: {note}")?;
    }

    // Compact one-line provenance footer in default mode.
    write_provenance_footer(report, renderer, out)?;
    write_next_steps(report, renderer, out)?;
    Ok(())
}

fn write_calibration_verbose(
    cal: &super::report::CalibrationSummary,
    renderer: &Renderer<'_>,
    out: &mut impl Write,
) -> Result<()> {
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
        writeln!(
            out,
            "  {}",
            renderer.paint(Role::Warning, format!("Note: {note}"))
        )?;
    }
    Ok(())
}

struct LeaderboardEntry {
    name: String,
    wall: Option<f64>,
    pct: Option<f64>,
    verdict: Option<Verdict>,
    is_winner: bool,
    is_base: bool,
}

fn write_multi_candidate_leaderboard(
    report: &BenchReport,
    renderer: &Renderer<'_>,
    out: &mut impl Write,
) -> Result<()> {
    let base_name = report.baseline.display();
    let base_wall = report
        .candidates
        .iter()
        .find_map(|c| c.stats.baseline_wall.as_ref().map(|w| w.median));

    let mut entries: Vec<LeaderboardEntry> = Vec::with_capacity(1 + report.candidates.len());
    for cand in &report.candidates {
        let name = cand.candidate.display().to_owned();
        let is_winner = report.winner.as_deref() == Some(name.as_str());
        entries.push(LeaderboardEntry {
            name,
            wall: cand.stats.candidate_wall.as_ref().map(|w| w.median),
            pct: cand.stats.paired_wall_pct_median,
            verdict: Some(cand.stats.verdict),
            is_winner,
            is_base: false,
        });
    }
    entries.push(LeaderboardEntry {
        name: base_name.to_owned(),
        wall: base_wall,
        pct: Some(0.0),
        verdict: None,
        is_winner: false,
        is_base: true,
    });
    entries.sort_by(|a, b| {
        let aw = a.wall.unwrap_or(f64::INFINITY);
        let bw = b.wall.unwrap_or(f64::INFINITY);
        aw.total_cmp(&bw)
    });

    let max_wall = entries
        .iter()
        .filter_map(|e| e.wall)
        .fold(0.0_f64, f64::max)
        .max(1.0);

    writeln!(
        out,
        "{}",
        renderer.paint(Role::Command, format!("Summary (vs {base_name} baseline)"))
    )?;
    let mut table = crate::present::table::Table::new(vec![
        crate::present::table::Column::left("Build"),
        crate::present::table::Column::right("Median wall"),
        crate::present::table::Column::left("Relative"),
        crate::present::table::Column::left("vs Baseline"),
        crate::present::table::Column::left("Decision"),
    ]);
    for entry in entries {
        let build_cell = if entry.is_winner {
            renderer
                .paint(Role::Success, format!("★ {}", entry.name))
                .to_string()
        } else if entry.is_base {
            renderer
                .paint(Role::Metadata, format!("  {}", entry.name))
                .to_string()
        } else {
            format!("  {}", renderer.paint(Role::Name, &entry.name))
        };
        let wall_cell = entry.wall.map_or_else(|| "n/a".to_owned(), fmt_ns);
        let bar_cell = entry.wall.map_or_else(String::new, |w| {
            let bar = render_bar(w / max_wall, 18);
            let role = if entry.is_winner {
                Role::Success
            } else if entry.is_base {
                Role::Metadata
            } else {
                entry.verdict.map_or(Role::Name, verdict_role)
            };
            renderer.paint(role, bar).to_string()
        });
        let delta_cell = if entry.is_base {
            renderer
                .paint(Role::Metadata, "1.00x (baseline)")
                .to_string()
        } else {
            entry.pct.map_or_else(
                || "n/a".to_owned(),
                |pct| {
                    let role = entry.verdict.map_or(Role::Metadata, verdict_role);
                    renderer.paint(role, format_speedup_phrase(pct)).to_string()
                },
            )
        };
        let decision_cell = entry.verdict.map_or_else(
            || renderer.paint(Role::Metadata, "baseline").to_string(),
            |v| renderer.paint(verdict_role(v), v.label()).to_string(),
        );
        table.row(vec![
            build_cell,
            wall_cell,
            bar_cell,
            delta_cell,
            decision_cell,
        ]);
    }
    writeln!(out, "{}", table.render())?;
    writeln!(out)?;
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "formats a single candidate's verdict banner, CI bar, sparkline, metrics table, failures, and profile diff"
)]
fn write_candidate_block(
    report: &BenchReport,
    base_name: &str,
    cand: &CandidateBenchReport,
    renderer: &Renderer<'_>,
    opts: RenderOptions<'_>,
    out: &mut impl Write,
) -> Result<()> {
    let s = &cand.stats;
    let cand_name = cand.candidate.display();
    let v_role = verdict_role(s.verdict);

    // 1. Punchy verdict-first headline banner.
    let speedup_part = s.paired_wall_pct_median.map_or_else(String::new, |pct| {
        format!("  {}", renderer.paint(v_role, format_speedup_phrase(pct)))
    });
    let ci_part = s.paired_wall_pct_ci.as_ref().map_or_else(
        || {
            format!(
                "  {}",
                renderer.paint(Role::Muted, "(95% CI needs >= 6 usable pairs)")
            )
        },
        |ci| {
            format!(
                "  {}",
                renderer.paint(
                    Role::Metadata,
                    format!("95% CI [{:+.2}%, {:+.2}%]", ci.low_pct, ci.high_pct)
                )
            )
        },
    );
    writeln!(
        out,
        "{} vs {}   {}{}{}",
        renderer.paint(Role::Name, cand_name),
        renderer.paint(Role::Metadata, base_name),
        renderer.paint(v_role, s.verdict.label()),
        speedup_part,
        ci_part,
    )?;
    writeln!(out, "{}", renderer.paint(Role::Muted, "─".repeat(72)))?;

    // 2. Distribution CI bar + per-pair sparkline (Option A).
    if let Some(pct) = s.paired_wall_pct_median
        && let Some(ci) = &s.paired_wall_pct_ci
    {
        writeln!(
            out,
            "{}  {}",
            renderer.paint(Role::Metadata, "Distribution "),
            render_ci_bar_styled(pct, ci, s.threshold_pct, s.verdict, renderer)
        )?;
    }
    if let Some(spark) = render_pairs_sparkline(&cand.pairs, renderer) {
        writeln!(
            out,
            "{}  {}  {}",
            renderer.paint(Role::Metadata, "Pairs        "),
            spark,
            renderer.paint(
                Role::Muted,
                format!(
                    "({}/{} usable, {} AB / {} BA)",
                    s.usable_pairs, s.total_pairs, s.ab_pairs, s.ba_pairs
                )
            )
        )?;
    }
    writeln!(out)?;

    // 3. Humanized metrics table with delta column.
    write_metrics_table(base_name, cand_name, s, renderer, out)?;

    if let Some(reason) = &s.pmu_unavailable_reason
        && opts.verbose
    {
        writeln!(
            out,
            "PMU counters  {}",
            renderer.paint(Role::Muted, format!("unavailable ({reason})"))
        )?;
    }
    if report.environment.calibration.is_none()
        && report.environment.work_count_per_pair_side == 1
        && let (Some(bw), Some(cw)) = (&s.baseline_wall, &s.candidate_wall)
        && bw.median.min(cw.median) < FAST_INVOCATION_WARNING_NS
    {
        writeln!(
            out,
            "{}",
            renderer.paint(
                Role::Warning,
                "Note: median wall time is under 5 ms (process startup jitter may dominate); consider --min-duration 100ms."
            )
        )?;
    }

    if opts.verbose {
        writeln!(out)?;
        writeln!(
            out,
            "Decision      {} (threshold ±{:.1}%)",
            renderer.paint(v_role, s.verdict.label()),
            s.threshold_pct
        )?;
        writeln!(out, "Basis         {}", s.verdict_reason)?;
        if let Some(ci) = &s.paired_wall_pct_ci {
            writeln!(
                out,
                "CI method     {} (achieved {:.1}%), outlier removal: {}",
                ci.method,
                ci.achieved_coverage * 100.0,
                s.outlier_removal
            )?;
        }
    } else if matches!(s.verdict, Verdict::Inconclusive | Verdict::Invalid) {
        writeln!(
            out,
            "Basis         {}",
            renderer.paint(v_role, &s.verdict_reason)
        )?;
    }

    for failure in &cand.phase_failures {
        writeln!(
            out,
            "  {}",
            renderer.paint(
                Role::Error,
                format!("Failed phase: {}", format_phase_failure(failure))
            )
        )?;
    }
    if s.invalid_pairs > 0 {
        for pair in cand.pairs.iter().filter(|p| !p.usable).take(5) {
            if let Some(reason) = &pair.exclusion_reason {
                writeln!(
                    out,
                    "  {}",
                    renderer.paint(
                        Role::Error,
                        format!("Invalid pair {}: {reason}", pair.pair_index)
                    )
                )?;
            }
        }
    }

    // 4. Follow-up profile diff with colored deltas and impact bars.
    if let Some(exp) = &cand.profile_explanation {
        writeln!(out)?;
        if exp.available {
            writeln!(
                out,
                "{} {}",
                renderer.paint(Role::Command, "Top profile changes"),
                renderer.paint(
                    Role::Muted,
                    format!(
                        "(sampled follow-up, {base_name} -> {cand_name}, {})",
                        exp.unit
                    )
                )
            )?;
            if opts.verbose {
                writeln!(
                    out,
                    "  saved: {} vs {}",
                    exp.baseline_profile.as_deref().unwrap_or("none"),
                    exp.candidate_profile.as_deref().unwrap_or("none")
                )?;
                writeln!(out, "  {}", exp.note)?;
            }
            let max_share = exp
                .top_changes
                .iter()
                .map(|r| r.share_before_pct.max(r.share_after_pct))
                .fold(0.0_f64, f64::max)
                .max(1.0);
            let mut ptable = crate::present::table::Table::new(vec![
                crate::present::table::Column::left("Function"),
                crate::present::table::Column::right("Before"),
                crate::present::table::Column::right("After"),
                crate::present::table::Column::right("Delta"),
                crate::present::table::Column::left("Share"),
            ]);
            for row in &exp.top_changes {
                let sign = if row.delta_own_ns < 0.0 { "-" } else { "+" };
                let delta_abs = fmt_ns(row.delta_own_ns.abs());
                let delta_role = if row.delta_own_ns < 0.0 {
                    Role::Success
                } else if row.delta_own_ns > 0.0 {
                    Role::Error
                } else {
                    Role::Metadata
                };
                let bar = render_bar(
                    row.share_before_pct.max(row.share_after_pct) / max_share,
                    12,
                );
                let fn_cell = if row.status == "changed" {
                    row.function.clone()
                } else {
                    format!(
                        "{} {}",
                        row.function,
                        renderer.paint(Role::Metadata, format!("[{}]", row.status))
                    )
                };
                ptable.row(vec![
                    fn_cell,
                    fmt_ns(row.before_own_ns),
                    fmt_ns(row.after_own_ns),
                    renderer
                        .paint(delta_role, format!("{sign}{delta_abs}"))
                        .to_string(),
                    format!(
                        "{}  {:.1}% -> {:.1}%",
                        renderer.paint(delta_role, bar),
                        row.share_before_pct,
                        row.share_after_pct
                    ),
                ]);
            }
            writeln!(out, "{}", ptable.render())?;
        } else {
            writeln!(
                out,
                "Follow-up profile diff   {}",
                renderer.paint(Role::Warning, format!("unavailable ({})", exp.note))
            )?;
        }
    }

    if opts.tree {
        super::inspect::write_call_tree_diff(
            cand.profile_explanation.as_ref(),
            base_name,
            cand_name,
            renderer,
            out,
        )?;
    }
    if let Some(sym) = opts.disassemble {
        let requested = (!sym.is_empty()).then_some(sym);
        super::inspect::write_disassembly_diff(
            cand.profile_explanation.as_ref(),
            requested,
            base_name,
            cand_name,
            renderer,
            out,
        )?;
    }

    writeln!(out)?;
    Ok(())
}

fn write_metrics_table(
    base_name: &str,
    cand_name: &str,
    s: &PairedComparisonStats,
    renderer: &Renderer<'_>,
    out: &mut impl Write,
) -> Result<()> {
    let mut table = crate::present::table::Table::new(vec![
        crate::present::table::Column::left("Metric"),
        crate::present::table::Column::right(format!("{base_name} (median ±IQR)")),
        crate::present::table::Column::right(format!("{cand_name} (median ±IQR)")),
        crate::present::table::Column::right("Δ"),
    ]);
    if let (Some(bw), Some(cw)) = (&s.baseline_wall, &s.candidate_wall) {
        let wall_delta = s.paired_wall_pct_median.map_or_else(
            || format_delta_cell(bw.median, cw.median, true, renderer),
            |pct| {
                renderer
                    .paint(verdict_role(s.verdict), format_pct_with_ratio(pct))
                    .to_string()
            },
        );
        table.row(vec![
            "Wall time".to_owned(),
            format!("{} ±{}", fmt_ns(bw.median), fmt_ns(bw.iqr)),
            format!("{} ±{}", fmt_ns(cw.median), fmt_ns(cw.iqr)),
            wall_delta,
        ]);
    }
    if let (Some(bc), Some(cc)) = (&s.baseline_cpu, &s.candidate_cpu) {
        table.row(vec![
            "CPU time".to_owned(),
            format!("{} ±{}", fmt_ns(bc.median), fmt_ns(bc.iqr)),
            format!("{} ±{}", fmt_ns(cc.median), fmt_ns(cc.iqr)),
            format_delta_cell(bc.median, cc.median, true, renderer),
        ]);
    }
    if let (Some(bc), Some(cc)) = (&s.baseline_cycles, &s.candidate_cycles) {
        table.row(vec![
            "Cycles".to_owned(),
            format!("{} ±{}", fmt_si(bc.median), fmt_si(bc.iqr)),
            format!("{} ±{}", fmt_si(cc.median), fmt_si(cc.iqr)),
            format_delta_cell(bc.median, cc.median, true, renderer),
        ]);
    }
    if let (Some(bi), Some(ci)) = (&s.baseline_instructions, &s.candidate_instructions) {
        table.row(vec![
            "Instructions".to_owned(),
            format!("{} ±{}", fmt_si(bi.median), fmt_si(bi.iqr)),
            format!("{} ±{}", fmt_si(ci.median), fmt_si(ci.iqr)),
            format_delta_cell(bi.median, ci.median, true, renderer),
        ]);
    }
    if let (Some(bi), Some(ci)) = (s.baseline_ipc_median, s.candidate_ipc_median) {
        table.row(vec![
            "IPC".to_owned(),
            format!("{bi:.2}"),
            format!("{ci:.2}"),
            format_delta_cell(bi, ci, false, renderer),
        ]);
    }
    writeln!(out, "{}", table.render())?;
    Ok(())
}

fn write_provenance_footer(
    report: &BenchReport,
    renderer: &Renderer<'_>,
    out: &mut impl Write,
) -> Result<()> {
    let mut items = Vec::new();
    if let Some(cpu) = &report.environment.effective_cpu {
        items.push(format!("cpu {cpu}"));
    }
    items.push(format!("check {}", report.environment.workload_equivalence));
    if report.environment.work_count_per_pair_side > 1 {
        items.push(format!(
            "work={}",
            report.environment.work_count_per_pair_side
        ));
    }
    items.push(format!("warmup={}", report.environment.warmup_per_build));
    if let Some(first) = report.candidates.first() {
        items.push(format!("threshold ±{:.1}%", first.stats.threshold_pct));
    }
    if let Some(shell) = &report.environment.shell {
        items.push(format!("shell={shell}"));
    }
    writeln!(
        out,
        "{}  {}",
        renderer.paint(Role::Metadata, "Provenance"),
        renderer.paint(Role::Muted, items.join(", "))
    )?;
    Ok(())
}

fn write_next_steps(
    report: &BenchReport,
    renderer: &Renderer<'_>,
    out: &mut impl Write,
) -> Result<()> {
    let mut hints: Vec<String> = Vec::new();
    if let Some(report_path) = &report.environment.report_path {
        let quoted = shell_quote(report_path);
        hints.push(format!("microscope bench show {quoted}"));
        hints.push(format!("microscope web {quoted}"));
    }
    for cand in &report.candidates {
        if let Some(exp) = &cand.profile_explanation
            && exp.available
            && let (Some(base), Some(after)) = (&exp.baseline_profile, &exp.candidate_profile)
        {
            let q_base = shell_quote(base);
            let q_after = shell_quote(after);
            hints.push(format!("microscope profile --base {q_base} {q_after}"));
            if let Some((top_fn, _)) = super::inspect::pick_disassemble_target(exp, None) {
                let q_fn = shell_quote(&top_fn);
                hints.push(format!(
                    "microscope profile --base {q_base} {q_after} --disassemble {q_fn}"
                ));
            }
            break;
        }
    }
    if !hints.is_empty() {
        writeln!(out, "{}", renderer.paint(Role::Metadata, "Next steps:"))?;
        for hint in hints {
            writeln!(out, "  {}", renderer.paint(Role::Command, hint))?;
        }
    }
    Ok(())
}

pub(super) fn shell_quote(raw: &str) -> String {
    if !raw.is_empty()
        && raw.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'+')
        })
    {
        raw.to_owned()
    } else {
        format!("'{}'", raw.replace('\'', "'\\''"))
    }
}

/// Renders a GitHub-flavored Markdown report suitable for PR descriptions.
pub fn write_markdown(report: &BenchReport, out: &mut impl Write) -> Result<()> {
    writeln!(
        out,
        "## Microscope bench (`{}`, `{}`)",
        report.reader_version, report.reader_build_id
    )?;
    writeln!(out)?;
    writeln!(out, "- **Baseline:** `{}`", report.baseline.display())?;
    if let Some(shell) = &report.environment.shell {
        writeln!(out, "- **Shell:** `{shell}`")?;
    }
    if let Some(cpu) = &report.environment.effective_cpu {
        writeln!(out, "- **CPU affinity:** `{cpu}`")?;
    }
    writeln!(
        out,
        "- **Workload check:** `{}` (warmups: {}, batch: {})",
        report.environment.workload_equivalence,
        report.environment.warmup_per_build,
        report.environment.work_count_per_pair_side,
    )?;
    writeln!(out)?;

    writeln!(
        out,
        "| Candidate | Paired Wall Δ | 95% CI | Baseline | Candidate | Pairs | Decision |"
    )?;
    writeln!(out, "| :--- | ---: | ---: | ---: | ---: | ---: | :--- |")?;
    for cand in &report.candidates {
        let s = &cand.stats;
        let pct_str = s
            .paired_wall_pct_median
            .map_or_else(|| "n/a".to_owned(), |v| format!("**{v:+.2}%**"));
        let ci_str = s.paired_wall_pct_ci.as_ref().map_or_else(
            || "n/a".to_owned(),
            |ci| format!("[{:+.2}%, {:+.2}%]", ci.low_pct, ci.high_pct),
        );
        let base_w = s
            .baseline_wall
            .as_ref()
            .map_or_else(|| "n/a".to_owned(), |m| fmt_ns(m.median));
        let cand_w = s
            .candidate_wall
            .as_ref()
            .map_or_else(|| "n/a".to_owned(), |m| fmt_ns(m.median));
        writeln!(
            out,
            "| `{}` | {pct_str} | {ci_str} | {base_w} | {cand_w} | {}/{} | **{}** |",
            cand.candidate.display(),
            s.usable_pairs,
            s.total_pairs,
            s.verdict.label()
        )?;
    }

    if let Some(note) = &report.winner_note {
        writeln!(out)?;
        writeln!(out, "> {note}")?;
    }

    for cand in &report.candidates {
        if let Some(exp) = &cand.profile_explanation
            && exp.available
            && !exp.top_changes.is_empty()
        {
            writeln!(out)?;
            writeln!(
                out,
                "### Top changed functions (`{}` vs `{}`)",
                report.baseline.display(),
                cand.candidate.display()
            )?;
            writeln!(out)?;
            writeln!(out, "| Function | Before | After | Delta | Share |")?;
            writeln!(out, "| :--- | ---: | ---: | ---: | ---: |")?;
            for row in exp.top_changes.iter().take(10) {
                let sign = if row.delta_own_ns < 0.0 { "-" } else { "+" };
                let delta_abs = fmt_ns(row.delta_own_ns.abs());
                writeln!(
                    out,
                    "| `{}` | {} | {} | {sign}{delta_abs} | {:.1}% → {:.1}% |",
                    row.function,
                    fmt_ns(row.before_own_ns),
                    fmt_ns(row.after_own_ns),
                    row.share_before_pct,
                    row.share_after_pct
                )?;
            }
        }
    }
    Ok(())
}
