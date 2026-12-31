//! Tests for `microscope bench` toolchain integration: local run directories
//! and next-step hints, `[bench]` config settings, lifecycle hooks
//! (`--setup`/`--prepare`/`--cleanup`), and `--input <FILE>`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Parser as _;

use super::args::BenchArgs;
use super::export::write_text_styled;
use super::runner::{execute_bench, execute_bench_in_store};
use super::stats::Verdict;
use super::store;

static INTEG_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, clap::Parser)]
struct BenchWrap {
    #[command(flatten)]
    args: BenchArgs,
}

fn parse_bench(argv: &[&str]) -> BenchArgs {
    BenchWrap::try_parse_from(argv).expect("parse bench").args
}

fn temp_dir(tag: &str) -> PathBuf {
    let seq = INTEG_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "microscope-bench-integ-{tag}-{}-{seq}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut perms = std::fs::metadata(&path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&path, perms).unwrap();
    }
    path
}

#[test]
fn local_run_directory_and_next_step_hints() {
    let dir = temp_dir("store");
    let state_root = dir.join("state-bench");
    let a = make_script(&dir, "a.sh", "printf 'ok\\n'");
    let b = make_script(&dir, "b.sh", "printf 'ok\\n'");

    let args = parse_bench(&[
        "microscope",
        a.to_str().unwrap(),
        b.to_str().unwrap(),
        "-w",
        "0",
        "-r",
        "2",
    ]);
    let report = execute_bench_in_store(&args, Some(&state_root)).unwrap();

    let run_dir = PathBuf::from(report.environment.run_dir.as_deref().expect("run_dir set"));
    let report_path = PathBuf::from(
        report
            .environment
            .report_path
            .as_deref()
            .expect("report_path set"),
    );
    assert!(run_dir.starts_with(&state_root));
    assert!(report_path.is_file(), "bench.json saved inside run_dir");

    // `resolve_bench_report_in` resolves by path, dir, run ID, and "latest".
    let run_id = run_dir.file_name().unwrap().to_str().unwrap();
    assert_eq!(
        store::resolve_bench_report_in("latest", Some(&state_root)).unwrap(),
        report_path
    );
    assert_eq!(
        store::resolve_bench_report_in(run_id, Some(&state_root)).unwrap(),
        report_path
    );
    assert_eq!(
        store::resolve_bench_report_in(run_dir.to_str().unwrap(), Some(&state_root)).unwrap(),
        report_path
    );

    // Rendered text includes copy-pasteable `microscope bench show` and `microscope web` hints.
    let mut rendered = Vec::new();
    write_text_styled(
        &report,
        &crate::present::terminal::Renderer::new(false),
        &mut rendered,
    )
    .unwrap();
    let text = String::from_utf8(rendered).unwrap();
    assert!(text.contains("Next steps:"), "{text}");
    assert!(text.contains("microscope bench show "), "{text}");
    assert!(text.contains("microscope web "), "{text}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_file_and_set_override_defaults() {
    let dir = temp_dir("config");
    let cfg_path = dir.join("config.toml");
    std::fs::write(
        &cfg_path,
        "[bench]\nwarmup = 1\nrepeat = 4\nthreshold = 7.5\ncheck-output = true\n",
    )
    .unwrap();

    let a = make_script(&dir, "a.sh", "printf 'same\\n'");
    let ok_b = make_script(&dir, "ok-b.sh", "printf 'same\\n'");
    let diff_b = make_script(&dir, "diff-b.sh", "printf 'diff\\n'");

    // Config supplies repeat=4, warmup=1, threshold=7.5, check-output=true.
    let report = execute_bench(&parse_bench(&[
        "microscope",
        a.to_str().unwrap(),
        ok_b.to_str().unwrap(),
        "--config",
        cfg_path.to_str().unwrap(),
    ]))
    .unwrap();
    assert_eq!(report.environment.warmup_per_build, 1);
    assert_eq!(report.candidates[0].stats.total_pairs, 4);
    assert!((report.candidates[0].stats.threshold_pct - 7.5).abs() < 1e-9);
    assert_eq!(
        report.environment.workload_equivalence,
        "verified_by_stdout_sha256"
    );

    // check-output=true from config catches stdout mismatch during warmup.
    let mismatch = execute_bench(&parse_bench(&[
        "microscope",
        a.to_str().unwrap(),
        diff_b.to_str().unwrap(),
        "--config",
        cfg_path.to_str().unwrap(),
    ]))
    .unwrap();
    assert_eq!(mismatch.overall_verdict, Verdict::Invalid);
    assert_eq!(
        mismatch.environment.workload_equivalence,
        "verification_failed"
    );

    // Explicit CLI flags and --set override config file values.
    let overridden = execute_bench(&parse_bench(&[
        "microscope",
        a.to_str().unwrap(),
        ok_b.to_str().unwrap(),
        "--config",
        cfg_path.to_str().unwrap(),
        "--set",
        "bench.threshold=12.0",
        "-w",
        "0",
        "-r",
        "2",
    ]))
    .unwrap();
    assert_eq!(overridden.environment.warmup_per_build, 0);
    assert_eq!(overridden.candidates[0].stats.total_pairs, 2);
    assert!((overridden.candidates[0].stats.threshold_pct - 12.0).abs() < 1e-9);
    assert_eq!(
        overridden.environment.workload_equivalence,
        "verified_by_stdout_sha256"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers setup, prepare, cleanup, failure paths, and stdin input"
)]
fn lifecycle_hooks_and_stdin_input_file() {
    let dir = temp_dir("hooks");
    let log = dir.join("hooks.log");
    let input = dir.join("payload.txt");
    std::fs::write(&input, "line-one\nline-two\n").unwrap();

    // Both targets read stdin and echo it so --check-output proves stdin is re-opened every run.
    let reader_a = make_script(&dir, "cat-a.sh", "cat");
    let reader_b = make_script(&dir, "cat-b.sh", "cat");

    let setup_cmd = format!("echo setup >> '{}'", log.display());
    let prepare_cmd = format!(
        "echo \"prepare:$MICROSCOPE_BENCH_ROLE\" >> '{}'",
        log.display()
    );
    let cleanup_cmd = format!("echo cleanup >> '{}'", log.display());

    let report = execute_bench(&parse_bench(&[
        "microscope",
        reader_a.to_str().unwrap(),
        reader_b.to_str().unwrap(),
        "--no-config",
        "-w",
        "1",
        "-r",
        "2",
        "--check-output",
        "--input",
        input.to_str().unwrap(),
        "--setup",
        &setup_cmd,
        "--prepare",
        &prepare_cmd,
        "--cleanup",
        &cleanup_cmd,
    ]))
    .unwrap();
    assert_eq!(report.candidates[0].stats.usable_pairs, 2);
    assert_eq!(
        report.environment.workload_equivalence,
        "verified_by_stdout_sha256"
    );
    assert_eq!(
        report.environment.input_file.as_deref(),
        Some(input.to_str().unwrap())
    );

    let entries: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(entries.first().map(String::as_str), Some("setup"));
    assert_eq!(entries.last().map(String::as_str), Some("cleanup"));
    // 1 warmup * 2 builds + 2 pairs * 2 builds = 6 prepare calls.
    let prepare_count = entries.iter().filter(|l| l.starts_with("prepare:")).count();
    assert_eq!(prepare_count, 6, "entries: {entries:?}");

    // Failing --setup prevents measurements and still runs --cleanup.
    let setup_fail_log = dir.join("setup-fail.log");
    let setup_fail = execute_bench(&parse_bench(&[
        "microscope",
        reader_a.to_str().unwrap(),
        reader_b.to_str().unwrap(),
        "--no-config",
        "-w",
        "0",
        "-r",
        "2",
        "--setup",
        "echo setup-boom >&2; exit 3",
        "--cleanup",
        &format!("echo ran-cleanup > '{}'", setup_fail_log.display()),
    ]))
    .unwrap();
    assert_eq!(setup_fail.overall_verdict, Verdict::Invalid);
    assert_eq!(setup_fail.phase_failures[0].phase, "setup");
    assert!(setup_fail.candidates[0].pairs.is_empty());
    assert!(
        setup_fail_log.exists(),
        "--cleanup must run even when --setup fails"
    );

    // Failing --cleanup downgrades verdict to Invalid and records cleanup phase failure.
    let cleanup_fail = execute_bench(&parse_bench(&[
        "microscope",
        reader_a.to_str().unwrap(),
        reader_b.to_str().unwrap(),
        "--no-config",
        "-w",
        "0",
        "-r",
        "2",
        "--cleanup",
        "exit 9",
    ]))
    .unwrap();
    assert_eq!(cleanup_fail.overall_verdict, Verdict::Invalid);
    assert!(
        cleanup_fail
            .phase_failures
            .iter()
            .any(|f| f.phase == "cleanup" && f.exit_code == Some(9))
    );

    // Failing --prepare invalidates pairs and prevents speedup verdict.
    let prep_fail = execute_bench(&parse_bench(&[
        "microscope",
        reader_a.to_str().unwrap(),
        reader_b.to_str().unwrap(),
        "--no-config",
        "-w",
        "0",
        "-r",
        "2",
        "--prepare",
        "exit 5",
    ]))
    .unwrap();
    assert_eq!(prep_fail.overall_verdict, Verdict::Invalid);
    assert_eq!(prep_fail.candidates[0].stats.usable_pairs, 0);

    // Missing --input file fails cleanly before measuring.
    let missing_in = execute_bench(&parse_bench(&[
        "microscope",
        reader_a.to_str().unwrap(),
        reader_b.to_str().unwrap(),
        "--no-config",
        "--input",
        dir.join("does-not-exist.bin").to_str().unwrap(),
    ]));
    assert!(missing_in.is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bench_show_rerenders_and_reevaluates_threshold_offline() {
    let dir = temp_dir("show");
    let state_root = dir.join("state-bench");

    // Slowdown ~40ms vs ~1ms -> huge positive percentage; test synthetic saved JSON
    // with exact 10% slowdown pairs to verify deterministic threshold crossings.
    let base = make_script(&dir, "base.sh", "printf 'ok\\n'");
    let cand = make_script(&dir, "cand.sh", "printf 'ok\\n'");
    let args = parse_bench(&[
        "microscope",
        base.to_str().unwrap(),
        cand.to_str().unwrap(),
        "--no-config",
        "-w",
        "0",
        "-r",
        "8",
    ]);
    let mut report = execute_bench_in_store(&args, Some(&state_root)).unwrap();
    // Overwrite pairs with deterministic -10.0% speedup so 95% CI is exactly [-10%, -10%].
    for pair in &mut report.candidates[0].pairs {
        pair.usable = true;
        pair.exclusion_reason = None;
        pair.baseline.wall_ns = 10_000_000;
        pair.candidate.wall_ns = 9_000_000;
        pair.paired_wall_pct_change = Some(-10.0);
    }
    super::show::reevaluate_report(&mut report, 2.0);
    assert_eq!(report.overall_verdict, Verdict::Faster);

    let saved_path = PathBuf::from(report.environment.report_path.as_deref().unwrap());
    std::fs::write(&saved_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();

    // Re-evaluate via `bench show latest --threshold 15.0` -> PracticallyEquivalent (CI [-10%,-10%] within [-15%,+15%]).
    let show_args = parse_bench(&["microscope", "show", "latest", "--threshold", "15.0"]);
    let Some(super::BenchCommand::Show(s)) = show_args.subcommand else {
        panic!("expected Show subcommand");
    };
    let loaded = super::show::load_and_prepare(&s, Some(&state_root)).unwrap();
    assert_eq!(loaded.overall_verdict(), Verdict::PracticallyEquivalent);

    // Re-evaluate at threshold 10.0% -> boundary crosses (CI [-10%,-10%] is NOT strictly < -10%),
    // and at 5.0% -> Faster.
    let show_fast = parse_bench(&[
        "microscope",
        "show",
        saved_path.to_str().unwrap(),
        "--threshold",
        "5.0",
        "--markdown",
    ]);
    let Some(super::BenchCommand::Show(sf)) = show_fast.subcommand else {
        panic!("expected Show subcommand");
    };
    let loaded_fast = super::show::load_and_prepare(&sf, None).unwrap();
    assert_eq!(loaded_fast.overall_verdict(), Verdict::Faster);

    // Regression: reports containing ProfileExplanation with signed i128 deltas round-trip cleanly.
    report.candidates[0].profile_explanation = Some(super::report::ProfileExplanation {
        available: true,
        status: "available".to_owned(),
        phase: "profile".to_owned(),
        failure: None,
        baseline_profile: Some("/tmp/base.usprof".to_owned()),
        candidate_profile: Some("/tmp/cand.usprof".to_owned()),
        unit: "nanoseconds".to_owned(),
        work_denominator: 1,
        total_before_ns: 20_000_000.0,
        total_after_ns: 14_000_000.0,
        total_delta_ns: -6_000_000.0,
        raw_total_before_ns: 20_000_000,
        raw_total_after_ns: 14_000_000,
        raw_total_delta_ns: -6_000_000,
        unmatched_symbols: 0,
        note: "synthetic".to_owned(),
        top_changes: vec![super::report::ProfileDeltaRow {
            function: "hot_fn".to_owned(),
            base_name: None,
            status: "changed".to_owned(),
            before_own_ns: 10_000_000.0,
            after_own_ns: 4_000_000.0,
            delta_own_ns: -6_000_000.0,
            raw_before_own_ns: 10_000_000,
            raw_after_own_ns: 4_000_000,
            raw_delta_own_ns: -6_000_000,
            share_before_pct: 50.0,
            share_after_pct: 28.6,
            sampled_estimate: true,
        }],
    });
    std::fs::write(&saved_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    let with_prof = super::show::load_artifact(&saved_path).unwrap();
    assert!(matches!(with_prof, super::report::BenchArtifact::Single(_)));

    let mut md = Vec::new();
    super::show::write_artifact_markdown(&loaded_fast, &mut md).unwrap();
    let md_text = String::from_utf8(md).unwrap();
    assert!(md_text.contains("Faster"), "{md_text}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parameter_sweep_runs_cartesian_product_and_renders_matrix() {
    let dir = temp_dir("sweep");
    let state_root = dir.join("state-sweep");

    // Baseline sleeps 0.04s when mode=heavy, 0s when mode=light; candidate is always fast.
    let base = make_script(
        &dir,
        "base.sh",
        // sleep-ok: workload (controlled 40ms slowdown for heavy sweep case)
        "if [ \"$1\" = \"heavy\" ]; then sleep 0.04; fi; printf '%s:%s\\n' \"$1\" \"$2\"",
    );
    let cand = make_script(&dir, "cand.sh", "printf '%s:%s\\n' \"$1\" \"$2\"");

    let args = parse_bench(&[
        "microscope",
        base.to_str().unwrap(),
        cand.to_str().unwrap(),
        "--no-config",
        "-n",
        "before",
        "-n",
        "after",
        "-L",
        "mode=light,heavy",
        "-L",
        "n=1,2",
        "-w",
        "0",
        "-r",
        "6",
        "--check-output",
        "--",
        "{mode}",
        "{n}",
    ]);
    let sweep = super::sweep::execute_sweep_in_store(&args, Some(&state_root)).unwrap();
    assert_eq!(sweep.kind, "bench_sweep");
    assert_eq!(sweep.parameters.len(), 2);
    assert_eq!(sweep.cases.len(), 4);
    assert_eq!(sweep.cases[0].label, "mode=light, n=1");
    assert_eq!(sweep.cases[3].label, "mode=heavy, n=2");
    // Both heavy cases must be clearly Faster.
    assert_eq!(sweep.cases[2].report.overall_verdict, Verdict::Faster);
    assert_eq!(sweep.cases[3].report.overall_verdict, Verdict::Faster);

    // Saved sweep JSON round-trips through `bench show` as BenchArtifact::Sweep.
    let report_path = PathBuf::from(sweep.report_path.as_deref().expect("sweep report_path"));
    assert!(report_path.is_file());
    let loaded = super::show::load_artifact(&report_path).unwrap();
    assert!(matches!(loaded, super::report::BenchArtifact::Sweep(_)));

    let mut text_buf = Vec::new();
    super::show::write_artifact_text(
        &loaded,
        &crate::present::terminal::Renderer::new(false),
        &mut text_buf,
    )
    .unwrap();
    let text = String::from_utf8(text_buf).unwrap();
    assert!(text.contains("parameter sweep: 4 cases"), "{text}");
    assert!(text.contains("heavy"), "{text}");
    assert!(text.contains("light"), "{text}");
    assert!(text.contains("Next steps:"), "{text}");

    let mut md_buf = Vec::new();
    super::show::write_artifact_markdown(&loaded, &mut md_buf).unwrap();
    let md = String::from_utf8(md_buf).unwrap();
    assert!(md.contains("| mode | n | Candidate |"), "{md}");
    assert!(md.contains("| `heavy` | `2` | `after` |"), "{md}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tui_formatting_helpers_sparkline_si_and_verbose_toggle() {
    use super::export::{RenderOptions, fmt_si, render_pairs_sparkline, write_text_styled_with};
    use super::stats::{PairObservation, PairOrder, SideMeasurement};
    use crate::present::terminal::Renderer;

    assert_eq!(fmt_si(850.0), "850");
    assert_eq!(fmt_si(4_200.0), "4.20K");
    assert_eq!(fmt_si(18_300.0), "18.3K");
    assert_eq!(fmt_si(214_000_000.0), "214.0M");
    assert_eq!(fmt_si(1_500_000_000.0), "1.50G");

    let mk_side = |wall_ns: u64| SideMeasurement {
        wall_ns,
        cpu_ns: None,
        cycles: None,
        instructions: None,
        pmu_unavailable_reason: None,
        exit_code: Some(0),
        signal: None,
        timed_out: false,
        output_sha256: None,
        invocation_output_sha256: Vec::new(),
        failed_invocation: None,
        check_ok: true,
        failure_detail: None,
    };
    let pairs = vec![
        PairObservation {
            pair_index: 1,
            order: PairOrder::AB,
            work_count: 1,
            baseline: mk_side(10_000_000),
            candidate: mk_side(7_000_000),
            usable: true,
            paired_wall_pct_change: Some(-30.0),
            exclusion_reason: None,
        },
        PairObservation {
            pair_index: 2,
            order: PairOrder::BA,
            work_count: 1,
            baseline: mk_side(10_000_000),
            candidate: mk_side(12_000_000),
            usable: true,
            paired_wall_pct_change: Some(20.0),
            exclusion_reason: None,
        },
        PairObservation {
            pair_index: 3,
            order: PairOrder::AB,
            work_count: 1,
            baseline: mk_side(10_000_000),
            candidate: mk_side(10_000_000),
            usable: false,
            paired_wall_pct_change: None,
            exclusion_reason: Some("mismatch".to_owned()),
        },
    ];
    let spark = render_pairs_sparkline(&pairs, &Renderer::new(false)).unwrap();
    assert_eq!(spark.chars().count(), 3, "{spark}");
    assert!(spark.ends_with('×'), "{spark}");

    // Default vs --verbose rendering on a live report.
    let dir = temp_dir("verbose");
    let a = make_script(&dir, "a.sh", "printf 'ok\\n'");
    let b = make_script(&dir, "b.sh", "printf 'ok\\n'");
    let report = execute_bench(&parse_bench(&[
        "microscope",
        a.to_str().unwrap(),
        b.to_str().unwrap(),
        "--no-config",
        "-w",
        "0",
        "-r",
        "2",
    ]))
    .unwrap();

    let mut compact = Vec::new();
    write_text_styled_with(
        &report,
        &Renderer::new(false),
        RenderOptions { verbose: false },
        &mut compact,
    )
    .unwrap();
    let compact_text = String::from_utf8(compact).unwrap();
    assert!(compact_text.contains("Pairs"), "{compact_text}");
    assert!(compact_text.contains("Provenance"), "{compact_text}");
    assert!(
        !compact_text.contains("Primary metric"),
        "compact output should omit methodology preamble: {compact_text}"
    );

    let mut verbose = Vec::new();
    write_text_styled_with(
        &report,
        &Renderer::new(false),
        RenderOptions { verbose: true },
        &mut verbose,
    )
    .unwrap();
    let verbose_text = String::from_utf8(verbose).unwrap();
    assert!(verbose_text.contains("Primary metric"), "{verbose_text}");
    assert!(verbose_text.contains("Decision"), "{verbose_text}");

    let _ = std::fs::remove_dir_all(&dir);
}
