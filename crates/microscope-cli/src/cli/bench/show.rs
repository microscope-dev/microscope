//! Offline re-rendering and threshold re-evaluation (`microscope bench show <FILE>`).

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result};

use crate::present::terminal::ColorChoice;

use super::args::non_negative_threshold;
use super::export;
use super::followup::summarize_overall;
use super::report::{BenchArtifact, BenchReport};
use super::stats::{Verdict, evaluate_pairs};
use super::store;
use super::sweep;

#[derive(Debug, Clone, clap::Args)]
#[expect(clippy::struct_excessive_bools, reason = "clap CLI flag struct")]
pub struct ShowArgs {
    /// Benchmark JSON file, local bench run directory, run ID, or `latest`
    /// (default: `latest`).
    #[arg(value_name = "FILE|RUN", default_value = "latest")]
    pub report: String,

    /// Re-evaluate every candidate's verdict against a new practical
    /// equivalence threshold percentage without re-running benchmarks.
    #[arg(
        long,
        value_name = "PERCENT",
        value_parser = non_negative_threshold
    )]
    pub threshold: Option<f64>,

    /// Print full calibration breakdown, CI methodology, and environment
    /// diagnostics in text output.
    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// Include a hierarchical call-tree diff from saved follow-up profiles.
    #[arg(long)]
    pub tree: bool,

    /// Include an annotated disassembly diff from saved follow-up profiles.
    /// Omit `=SYMBOL` to automatically disassemble the top changed function.
    #[arg(
        long,
        value_name = "SYMBOL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = ""
    )]
    pub disassemble: Option<String>,

    /// Print the (possibly re-evaluated) report as JSON to stdout.
    #[arg(long)]
    pub json: bool,

    /// Print a GitHub-flavored Markdown summary table to stdout.
    #[arg(long, conflicts_with = "json")]
    pub markdown: bool,

    /// Write the (possibly re-evaluated) JSON report to FILE.
    #[arg(short = 'o', long = "output", value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Write a Markdown summary table to FILE.
    #[arg(long = "export-markdown", value_name = "FILE")]
    pub export_markdown: Option<PathBuf>,

    #[command(flatten)]
    pub web: crate::web::WebOptArgs,
}

#[derive(serde::Deserialize)]
struct KindProbe {
    kind: Option<String>,
}

/// Loads a `BenchArtifact` (`BenchReport` or `BenchSweepReport`) from disk.
///
/// Dispatches explicitly on `"kind": "bench_sweep"` rather than `#[serde(untagged)]`
/// deserialization so `i128` delta fields round-trip cleanly and parse errors name
/// the exact offending field.
pub fn load_artifact(path: &Path) -> Result<BenchArtifact> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading benchmark report {}", path.display()))?;
    let probe: KindProbe = serde_json::from_str(&text)
        .with_context(|| format!("parsing benchmark report JSON {}", path.display()))?;
    if probe.kind.as_deref() == Some("bench_sweep") {
        let sweep: super::report::BenchSweepReport = serde_json::from_str(&text)
            .with_context(|| format!("parsing benchmark sweep JSON {}", path.display()))?;
        Ok(BenchArtifact::Sweep(sweep))
    } else {
        let report: BenchReport = serde_json::from_str(&text)
            .with_context(|| format!("parsing benchmark report JSON {}", path.display()))?;
        Ok(BenchArtifact::Single(Box::new(report)))
    }
}

/// Applies a candidate's first phase failure onto its stats without discarding
/// measured timing pairs.
pub(super) fn invalidate_candidate_on_phase_failure(
    stats: &mut super::stats::PairedComparisonStats,
    first: &super::report::PhaseFailure,
) {
    stats.verdict = Verdict::Invalid;
    stats.verdict_reason = format!(
        "phase {} failed on {} (exit {:?}, signal {:?}, timed_out={}): {}; measured timings retained for diagnosis",
        first.phase, first.build, first.exit_code, first.signal, first.timed_out, first.detail
    );
}

/// Computes report-level overall verdict and winner, overriding to `Invalid`
/// whenever any top-level phase failure occurred.
pub(super) fn summarize_report_verdict(
    candidates: &[super::report::CandidateBenchReport],
    top_phase_failures: &[super::report::PhaseFailure],
) -> (Verdict, Option<String>, Option<String>) {
    let (mut overall_verdict, mut winner, mut winner_note) = summarize_overall(candidates);
    if !top_phase_failures.is_empty() {
        overall_verdict = Verdict::Invalid;
        winner = None;
        if winner_note.is_none() && candidates.len() > 1 {
            winner_note =
                Some("A benchmark phase failed before completion; no winner named.".to_owned());
        }
    }
    (overall_verdict, winner, winner_note)
}

/// Re-evaluates all raw pair observations in `report` against `threshold_pct`
/// without re-running any benchmarked binaries. Preserves phase-failure invalidation.
pub fn reevaluate_report(report: &mut BenchReport, threshold_pct: f64) {
    for cand in &mut report.candidates {
        let mut stats = evaluate_pairs(&cand.pairs, threshold_pct);
        if let Some(first) = cand.phase_failures.first() {
            invalidate_candidate_on_phase_failure(&mut stats, first);
        } else if let Some(first) = report.phase_failures.first()
            && cand.pairs.is_empty()
        {
            invalidate_candidate_on_phase_failure(&mut stats, first);
        }
        cand.stats = stats;
    }
    let (overall_verdict, winner, winner_note) =
        summarize_report_verdict(&report.candidates, &report.phase_failures);
    report.overall_verdict = overall_verdict;
    report.winner = winner;
    report.winner_note = winner_note;
}

/// Re-evaluates a single or sweep artifact against `threshold_pct`.
pub fn reevaluate_artifact(artifact: &mut BenchArtifact, threshold_pct: f64) {
    match artifact {
        BenchArtifact::Single(rep) => reevaluate_report(rep, threshold_pct),
        BenchArtifact::Sweep(sw) => {
            for case in &mut sw.cases {
                reevaluate_report(&mut case.report, threshold_pct);
            }
            sw.overall_verdict = sweep::aggregate_sweep_verdict(&sw.cases);
        }
    }
}

/// Loads and optionally re-evaluates a benchmark artifact from `args`.
#[cfg(test)]
pub fn load_and_prepare(args: &ShowArgs, runs_root: Option<&Path>) -> Result<BenchArtifact> {
    let path = store::resolve_bench_report_in(&args.report, runs_root)?;
    let mut artifact = load_artifact(&path)?;
    if let Some(threshold) = args.threshold {
        reevaluate_artifact(&mut artifact, threshold);
    }
    Ok(artifact)
}

/// Shared output pipeline for `microscope bench` and `microscope bench show`:
/// enriches optional JSON diffs, writes `-o`/`--export-markdown` files, and
/// emits JSON, Markdown, or styled text to stdout.
pub(super) fn emit_artifact(
    artifact: &mut BenchArtifact,
    output: Option<&Path>,
    export_markdown: Option<&Path>,
    json: bool,
    markdown: bool,
    color: Option<ColorChoice>,
    render_opts: export::RenderOptions<'_>,
) -> Result<()> {
    if json || output.is_some() {
        super::inspect::enrich_artifact(artifact, render_opts);
    }
    if let Some(path) = output {
        let text = serde_json::to_string_pretty(artifact)?;
        std::fs::write(path, format!("{text}\n"))
            .with_context(|| format!("writing benchmark JSON {}", path.display()))?;
    }
    if let Some(md_path) = export_markdown {
        let mut md = Vec::new();
        write_artifact_markdown(artifact, &mut md)?;
        std::fs::write(md_path, md)
            .with_context(|| format!("writing benchmark Markdown {}", md_path.display()))?;
    }
    if json {
        let text = serde_json::to_string_pretty(artifact)?;
        crate::cli::print(&text)?;
    } else if markdown {
        let mut out = std::io::stdout().lock();
        write_artifact_markdown(artifact, &mut out)?;
    } else {
        let renderers = crate::cli::Renderers::detect(color.unwrap_or_default(), false);
        let mut out = std::io::stdout().lock();
        write_artifact_text_with(artifact, &renderers.stdout(), render_opts, &mut out)?;
    }
    Ok(())
}

/// Writes `artifact` to a temporary JSON file so `--web` can serve an in-memory
/// or re-evaluated report without modifying saved run files on disk.
pub(super) fn write_temp_web_artifact(artifact: &BenchArtifact) -> Option<PathBuf> {
    let tmp = std::env::temp_dir().join(format!(
        "microscope-bench-web-{}-{}.json",
        std::process::id(),
        super::runner::next_temp_seq()
    ));
    let json = serde_json::to_string_pretty(artifact).ok()?;
    std::fs::write(&tmp, format!("{json}\n")).ok()?;
    Some(tmp)
}

#[must_use]
pub fn run_show_with_path(
    args: &ShowArgs,
    color: Option<ColorChoice>,
) -> (ExitCode, Option<PathBuf>) {
    let resolved_path =
        match store::resolve_bench_report_in(&args.report, store::bench_runs_root().as_deref()) {
            Ok(p) => p,
            Err(error) => return (crate::cli::failed(&error), None),
        };
    let mut artifact = match load_artifact(&resolved_path) {
        Ok(a) => a,
        Err(error) => return (crate::cli::failed(&error), None),
    };
    if let Some(threshold) = args.threshold {
        reevaluate_artifact(&mut artifact, threshold);
    }

    let render_opts = export::RenderOptions {
        verbose: args.verbose,
        tree: args.tree,
        disassemble: args.disassemble.as_deref(),
    };
    if let Err(error) = emit_artifact(
        &mut artifact,
        args.output.as_deref(),
        args.export_markdown.as_deref(),
        args.json,
        args.markdown,
        color,
        render_opts,
    ) {
        return (crate::cli::failed(&error), None);
    }
    let web_path = args.output.clone().unwrap_or_else(|| {
        if args.web.web && args.threshold.is_some() {
            write_temp_web_artifact(&artifact).unwrap_or(resolved_path)
        } else {
            resolved_path
        }
    });
    (
        ExitCode::from(artifact.overall_verdict().exit_code()),
        Some(web_path),
    )
}

#[cfg(test)]
pub fn write_artifact_text(
    artifact: &BenchArtifact,
    renderer: &crate::present::terminal::Renderer<'_>,
    out: &mut impl std::io::Write,
) -> Result<()> {
    write_artifact_text_with(artifact, renderer, export::RenderOptions::default(), out)
}

pub fn write_artifact_text_with(
    artifact: &BenchArtifact,
    renderer: &crate::present::terminal::Renderer<'_>,
    opts: export::RenderOptions<'_>,
    out: &mut impl std::io::Write,
) -> Result<()> {
    match artifact {
        BenchArtifact::Single(rep) => export::write_text_styled_with(rep, renderer, opts, out),
        BenchArtifact::Sweep(sw) => sweep::write_sweep_text_styled(sw, renderer, opts, out),
    }
}

pub fn write_artifact_markdown(
    artifact: &BenchArtifact,
    out: &mut impl std::io::Write,
) -> Result<()> {
    match artifact {
        BenchArtifact::Single(rep) => export::write_markdown(rep, out),
        BenchArtifact::Sweep(sw) => sweep::write_sweep_markdown(sw, out),
    }
}
