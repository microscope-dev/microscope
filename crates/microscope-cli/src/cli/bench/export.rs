//! Colored terminal rendering and GitHub-flavored Markdown export for `microscope bench`.

use std::io::Write;

use anyhow::Result;

use crate::present::terminal::{Renderer, Role};

use super::report::{BenchReport, PhaseFailure, fmt_ns};
use super::stats::{ConfidenceInterval, Verdict};

const FAST_INVOCATION_WARNING_NS: f64 = 5_000_000.0;

pub(super) const fn verdict_role(verdict: Verdict) -> Role {
    match verdict {
        Verdict::Faster => Role::Success,
        Verdict::Slower | Verdict::Invalid => Role::Error,
        Verdict::Inconclusive => Role::Warning,
        Verdict::PracticallyEquivalent => Role::Muted,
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

/// Renders a compact ASCII bar showing the 95% confidence interval (`[===*===]`)
/// relative to `0%` (`|`) so outliers and practical threshold crossings stand out.
#[must_use]
pub fn render_ci_bar(median_pct: f64, ci: &ConfidenceInterval, threshold_pct: f64) -> String {
    const WIDTH: usize = 29;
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
    let mut chars = vec!['.'; WIDTH];
    let zero = pos(0.0);
    if let Some(slot) = chars.get_mut(zero) {
        *slot = '│';
    }
    let lo = pos(ci.low_pct);
    let hi = pos(ci.high_pct);
    for idx in lo..=hi {
        if let Some(slot) = chars.get_mut(idx) {
            *slot = if idx == lo && idx == hi {
                '◆'
            } else if idx == lo {
                '['
            } else if idx == hi {
                ']'
            } else {
                '─'
            };
        }
    }
    let med = pos(median_pct);
    if let Some(slot) = chars.get_mut(med) {
        *slot = '◆';
    }
    let bar: String = chars.into_iter().collect();
    format!("-{max_abs:.0}% {bar} +{max_abs:.0}%")
}

#[expect(
    clippy::too_many_lines,
    reason = "renders styled header, calibration, per-candidate tables, CI bar, verdicts, and follow-up diffs"
)]
pub fn write_text_styled(
    report: &BenchReport,
    renderer: &Renderer<'_>,
    out: &mut impl Write,
) -> Result<()> {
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
    writeln!(
        out,
        "Baseline          {}",
        renderer.paint(Role::Name, report.baseline.display())
    )?;
    if let Some(shell) = &report.environment.shell {
        writeln!(out, "Shell             {shell}")?;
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
    } else if report.environment.work_count_per_pair_side > 1 {
        writeln!(
            out,
            "Calibrated batch  {} sequential invocations per pair side ({})",
            report.environment.work_count_per_pair_side, report.environment.startup_note
        )?;
    }
    if !report.phase_failures.is_empty() {
        writeln!(out, "{}", renderer.paint(Role::Error, "Phase failures:"))?;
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
                "{}",
                renderer.paint(
                    Role::Name,
                    format!(
                        "=== Candidate {}: {} ===",
                        cand.candidate_index,
                        cand.candidate.display()
                    )
                )
            )?;
        } else {
            writeln!(
                out,
                "Candidate         {}",
                renderer.paint(Role::Name, cand.candidate.display())
            )?;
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
            writeln!(
                out,
                "PMU counters      {}",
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
            writeln!(
                out,
                "Paired wall-time change  {}    {ci_text}",
                renderer.paint(verdict_role(s.verdict), format!("{pct:+.2}%"))
            )?;
            if let Some(ci) = &s.paired_wall_pct_ci {
                writeln!(
                    out,
                    "Distribution             {}",
                    render_ci_bar(pct, ci, s.threshold_pct)
                )?;
            }
        }
        writeln!(
            out,
            "Decision                 {}    Practical threshold ±{:.1}%",
            renderer.paint(verdict_role(s.verdict), s.verdict.label()),
            s.threshold_pct
        )?;
        writeln!(out, "Basis                    {}", s.verdict_reason)?;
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
                writeln!(
                    out,
                    "Follow-up profile diff   {}",
                    renderer.paint(Role::Warning, format!("unavailable ({})", exp.note))
                )?;
            }
        }
        writeln!(out)?;
    }

    if let Some(note) = &report.winner_note {
        writeln!(out, "Multi-candidate summary: {note}")?;
    }
    write_next_steps(report, renderer, out)?;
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
            if let Some(top) = exp.top_changes.first() {
                let q_fn = shell_quote(&top.function);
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
    if raw
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'+'))
    {
        raw.to_owned()
    } else {
        format!("'{}'", raw.replace('\'', "'\\''"))
    }
}

/// Renders a GitHub-flavored Markdown report suitable for PR descriptions.
#[expect(
    clippy::too_many_lines,
    reason = "formats Markdown summary header, metrics table, CI/verdict, and optional profile deltas"
)]
pub fn write_markdown(report: &BenchReport, out: &mut impl Write) -> Result<()> {
    writeln!(
        out,
        "## Microscope bench (`{}`, `{}`)",
        report.reader_version, report.reader_build_id
    )?;
    writeln!(out)?;
    writeln!(out, "- **Baseline:** `{}`", report.baseline.display())?;
    if let Some(cpu) = &report.environment.effective_cpu {
        writeln!(
            out,
            "- **CPU affinity:** `{cpu}` ({})",
            report.environment.cpu_model
        )?;
    } else {
        writeln!(out, "- **CPU:** {}", report.environment.cpu_model)?;
    }
    writeln!(
        out,
        "- **Workload check:** `{}` | **Batch:** {} invocation(s)/side | **Warmup:** {}",
        report.environment.workload_equivalence,
        report.environment.work_count_per_pair_side,
        report.environment.warmup_per_build
    )?;
    writeln!(out)?;

    writeln!(
        out,
        "| Candidate | Paired Wall Δ | 95% CI | Baseline median | Candidate median | Pairs (AB/BA) | Decision |"
    )?;
    writeln!(out, "| :--- | ---: | ---: | ---: | ---: | :---: | :--- |")?;
    for cand in &report.candidates {
        let s = &cand.stats;
        let pct = s
            .paired_wall_pct_median
            .map_or_else(|| "n/a".to_owned(), |p| format!("**{p:+.2}%**"));
        let ci = s.paired_wall_pct_ci.as_ref().map_or_else(
            || "n/a".to_owned(),
            |c| format!("[{:+.2}%, {:+.2}%]", c.low_pct, c.high_pct),
        );
        let bw = s
            .baseline_wall
            .as_ref()
            .map_or_else(|| "n/a".to_owned(), |m| fmt_ns(m.median));
        let cw = s
            .candidate_wall
            .as_ref()
            .map_or_else(|| "n/a".to_owned(), |m| fmt_ns(m.median));
        writeln!(
            out,
            "| `{}` | {pct} | {ci} | {bw} | {cw} | {}/{} ({}/{}) | {} |",
            cand.candidate.display(),
            s.usable_pairs,
            s.total_pairs,
            s.ab_pairs,
            s.ba_pairs,
            s.verdict.label()
        )?;
    }
    writeln!(out)?;

    if let Some(note) = &report.winner_note {
        writeln!(out, "> **Multi-candidate summary:** {note}")?;
        writeln!(out)?;
    }

    for cand in &report.candidates {
        let Some(exp) = &cand.profile_explanation else {
            continue;
        };
        if !exp.available {
            writeln!(
                out,
                "### Follow-up profile (`{}`): unavailable\n\n{}",
                cand.candidate.display(),
                exp.note
            )?;
            writeln!(out)?;
            continue;
        }
        if exp.top_changes.is_empty() {
            continue;
        }
        writeln!(
            out,
            "### Top sampled function changes (`{}`)",
            cand.candidate.display()
        )?;
        writeln!(out)?;
        writeln!(out, "| Function | Before | After | Delta | Share |")?;
        writeln!(out, "| :--- | ---: | ---: | ---: | ---: |")?;
        for row in exp.top_changes.iter().take(10) {
            let sign = if row.delta_own_ns < 0.0 { "-" } else { "+" };
            let delta = format!("{sign}{}", fmt_ns(row.delta_own_ns.abs()));
            writeln!(
                out,
                "| `{}` | {} | {} | {} | {:.1}% → {:.1}% |",
                row.function,
                fmt_ns(row.before_own_ns),
                fmt_ns(row.after_own_ns),
                delta,
                row.share_before_pct,
                row.share_after_pct
            )?;
        }
        writeln!(out)?;
    }
    Ok(())
}
