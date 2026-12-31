//! Clock-independent acceptance tests for `microscope bench`.
//!
//! Timing-dependent paths (verdicts, calibration, multi-candidate winners,
//! parameter sweeps, threshold re-evaluation) run through the real pipeline
//! with a deterministic `SideMeasurer` so they never depend on host speed or
//! scheduler jitter. Real subprocess tests exercise process launch, args,
//! `--shell`, `--input`, hooks, `--check-output`, `--validator`, timeouts,
//! and `--profile` failure isolation without asserting wall-clock ratios.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Parser as _;
use microscope_data::capture::fixture::CaptureFixture;
use microscope_engine::backend::sha256_hex;
use microscope_engine::profiler::Profile;

use crate::present::terminal::{ColorChoice, Renderer};

use super::args::{BenchArgs, ShellSpec};
use super::export::{RenderOptions, write_markdown, write_text_styled, write_text_styled_with};
use super::inspect::enrich_artifact;
use super::report::{
    BenchArtifact, CandidateBenchReport, ExecutableIdentity, explain_profile_diff, write_text,
};
use super::runner::{
    MAX_CALIBRATION_WORK_COUNT, TargetExec, compare_batch_outputs, execute_bench_in_store,
    execute_bench_with_measurer, framed_batch_sha256, measure_side, summarize_overall,
};
use super::stats::{
    ConfidenceInterval, PairOrder, PairedComparisonStats, SideMeasurement, Verdict,
};
use super::store;
use super::sweep::execute_sweep_with_measurer;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, clap::Parser)]
struct BenchWrap {
    #[command(flatten)]
    args: BenchArgs,
}

fn parse_bench(argv: &[&str]) -> BenchArgs {
    BenchWrap::try_parse_from(argv).expect("parse bench").args
}

fn temp_dir(tag: &str) -> PathBuf {
    let seq = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "microscope-bench-{tag}-{}-{seq}",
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

fn synthetic_side(wall_ns: u64, payloads: Option<&[&[u8]]>) -> SideMeasurement {
    let (output_sha256, invocation_output_sha256) = payloads.map_or_else(
        || (None, Vec::new()),
        |items| {
            let digests: Vec<(usize, String)> = items
                .iter()
                .map(|bytes| (bytes.len(), sha256_hex(bytes)))
                .collect();
            let batch = framed_batch_sha256(&digests);
            let per_inv = digests.into_iter().map(|(_, h)| h).collect();
            (batch, per_inv)
        },
    );
    SideMeasurement {
        wall_ns,
        cpu_ns: None,
        cycles: None,
        instructions: None,
        pmu_unavailable_reason: None,
        exit_code: Some(0),
        signal: None,
        timed_out: false,
        output_sha256,
        invocation_output_sha256,
        failed_invocation: None,
        check_ok: true,
        failure_detail: None,
    }
}

fn synthetic_candidate(
    index: usize,
    name: &str,
    median: f64,
    ci: Option<(f64, f64)>,
    verdict: Verdict,
) -> CandidateBenchReport {
    CandidateBenchReport {
        candidate_index: index,
        candidate: ExecutableIdentity {
            display_name: None,
            command: name.to_owned(),
            resolved_path: None,
            sha256: None,
        },
        stats: PairedComparisonStats {
            primary_metric: "wall time per completed process".to_owned(),
            primary_unit: "nanoseconds".to_owned(),
            estimator: "median".to_owned(),
            interval_method: "exact_binomial_sign_test_95".to_owned(),
            threshold_pct: 2.0,
            total_pairs: 10,
            usable_pairs: if verdict == Verdict::Invalid { 9 } else { 10 },
            invalid_pairs: usize::from(verdict == Verdict::Invalid),
            ab_pairs: 5,
            ba_pairs: 5,
            baseline_wall: None,
            candidate_wall: None,
            baseline_cpu: None,
            candidate_cpu: None,
            baseline_cycles: None,
            candidate_cycles: None,
            baseline_instructions: None,
            candidate_instructions: None,
            baseline_ipc_median: None,
            candidate_ipc_median: None,
            pmu_unavailable_reason: None,
            paired_wall_pct_median: Some(median),
            paired_wall_pct_iqr: Some(2.0),
            paired_wall_pct_ci: ci.map(|(low_pct, high_pct)| ConfidenceInterval {
                low_pct,
                high_pct,
                nominal_level: 0.95,
                achieved_coverage: 0.9785,
                method: "exact_binomial_sign_test_95".to_owned(),
            }),
            verdict,
            verdict_reason: "synthetic".to_owned(),
            outlier_removal: "none (all raw pairs retained)".to_owned(),
        },
        pairs: Vec::new(),
        phase_failures: Vec::new(),
        profile_explanation: None,
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end acceptance flow covering verdicts, exit codes, replay, show, and export"
)]
fn deterministic_verdicts_exit_codes_replay_show_and_export() {
    let dir = temp_dir("det-pipeline");
    let state_root = dir.join("state");
    let before = make_script(&dir, "before.sh", "true");
    let after = make_script(&dir, "after.sh", "true");

    // 1. Faster (-20% -> exit 0) vs Slower (+25% -> exit 6) vs Equivalent (0% -> exit 0) vs Noisy (exit 5).
    for (case, base_ns, cand_ns_fn, expected_verdict, expected_exit) in [
        (
            "faster",
            100_000_000_u64,
            (|_: usize| 80_000_000_u64) as fn(usize) -> u64,
            Verdict::Faster,
            0_u8,
        ),
        ("slower", 80_000_000, |_| 100_000_000, Verdict::Slower, 6),
        (
            "equiv",
            100_000_000,
            |_| 100_000_000,
            Verdict::PracticallyEquivalent,
            0,
        ),
        (
            "noisy",
            100_000_000,
            |i| if i % 2 == 0 { 115_000_000 } else { 85_000_000 },
            Verdict::Inconclusive,
            5,
        ),
    ] {
        let mut pair_idx = 0usize;
        let args = parse_bench(&[
            "microscope",
            before.to_str().unwrap(),
            after.to_str().unwrap(),
            "-n",
            "scalar",
            "-n",
            "avx2",
            "--no-config",
            "-w",
            "1",
            "-r",
            "8",
            "--check-output",
        ]);
        let report = execute_bench_with_measurer(&args, Some(&state_root), &mut |req, _, _| {
            let wall = if req.role.starts_with("baseline") {
                base_ns
            } else {
                let w = cand_ns_fn(pair_idx);
                if req.role == "candidate" {
                    pair_idx += 1;
                }
                w
            };
            Ok(synthetic_side(wall, Some(&[b"ok\n"])))
        })
        .unwrap();
        assert_eq!(report.overall_verdict, expected_verdict, "{case}");
        assert_eq!(report.overall_verdict.exit_code(), expected_exit, "{case}");
        assert_eq!(
            report.environment.workload_equivalence, "verified_by_stdout_sha256",
            "{case}"
        );
        assert_eq!(report.baseline.display(), "scalar");
        assert_eq!(report.candidates[0].candidate.display(), "avx2");
    }

    // 2. Save report, verify ANSI/Markdown/compact/verbose exports, replay exact pair order,
    //    and re-evaluate offline via `bench show latest --threshold`.
    let args = parse_bench(&[
        "microscope",
        before.to_str().unwrap(),
        after.to_str().unwrap(),
        "-n",
        "scalar",
        "-n",
        "avx2",
        "--no-config",
        "-w",
        "0",
        "-r",
        "8",
        "--check-output",
    ]);
    let mut report = execute_bench_with_measurer(&args, Some(&state_root), &mut |req, _, _| {
        let wall = if req.role.starts_with("baseline") {
            100_000_000
        } else {
            90_000_000
        };
        Ok(synthetic_side(wall, Some(&[b"ok\n"])))
    })
    .unwrap();
    assert_eq!(report.overall_verdict, Verdict::Faster);

    let saved_path = PathBuf::from(report.environment.report_path.as_deref().unwrap());
    assert!(saved_path.is_file());
    assert_eq!(
        store::resolve_bench_report_in("latest", Some(&state_root)).unwrap(),
        saved_path
    );

    let mut ansi = Vec::new();
    write_text_styled(&report, &Renderer::new(true), &mut ansi).unwrap();
    let ansi_text = String::from_utf8(ansi).unwrap();
    assert!(
        ansi_text.contains("\x1b[") && ansi_text.contains("scalar") && ansi_text.contains("avx2")
    );

    let mut compact = Vec::new();
    write_text_styled_with(
        &report,
        &Renderer::new(false),
        RenderOptions::default(),
        &mut compact,
    )
    .unwrap();
    let compact_text = String::from_utf8(compact).unwrap();
    assert!(compact_text.contains("Next steps:") && !compact_text.contains("Primary metric"));

    let mut verbose = Vec::new();
    write_text_styled_with(
        &report,
        &Renderer::new(false),
        RenderOptions {
            verbose: true,
            ..Default::default()
        },
        &mut verbose,
    )
    .unwrap();
    assert!(
        String::from_utf8(verbose)
            .unwrap()
            .contains("Primary metric")
    );

    let mut md = Vec::new();
    write_markdown(&report, &mut md).unwrap();
    let md_text = String::from_utf8(md).unwrap();
    assert!(md_text.contains("| Candidate | Paired Wall") && md_text.contains("`avx2`"));

    // Replay order from saved JSON via `--order <file>` and `--replay-order <file>`.
    let orig_order: Vec<PairOrder> = report.candidates[0].pairs.iter().map(|p| p.order).collect();
    for flag in ["--order", "--replay-order"] {
        let replay_args = parse_bench(&[
            "microscope",
            before.to_str().unwrap(),
            after.to_str().unwrap(),
            "--no-config",
            "-w",
            "0",
            flag,
            saved_path.to_str().unwrap(),
        ]);
        let replayed = execute_bench_with_measurer(&replay_args, None, &mut |_, _, _| {
            Ok(synthetic_side(10_000_000, None))
        })
        .unwrap();
        let rep_order: Vec<PairOrder> = replayed.candidates[0]
            .pairs
            .iter()
            .map(|p| p.order)
            .collect();
        assert_eq!(orig_order, rep_order, "flag {flag}");
    }

    // Offline `bench show latest --threshold`: -10% CI is PracticallyEquivalent at 15%, Faster at 5%.
    let show_eq = parse_bench(&["microscope", "show", "latest", "--threshold", "15.0"]);
    let Some(super::BenchCommand::Show(eq_args)) = show_eq.subcommand else {
        panic!("expected Show");
    };
    assert_eq!(
        super::show::load_and_prepare(&eq_args, Some(&state_root))
            .unwrap()
            .overall_verdict(),
        Verdict::PracticallyEquivalent
    );

    let show_web = parse_bench(&[
        "microscope",
        "show",
        saved_path.to_str().unwrap(),
        "--threshold",
        "42.5",
        "--web",
    ]);
    let Some(super::BenchCommand::Show(web_args)) = show_web.subcommand else {
        panic!("expected Show");
    };
    let (_code, web_path) = super::show::run_show_with_path(&web_args, None);
    let web_path = web_path.expect("re-evaluated temp file for --web");
    assert_ne!(web_path, saved_path);
    let BenchArtifact::Single(served) = super::show::load_artifact(&web_path).unwrap() else {
        panic!("expected single report");
    };
    assert!((served.candidates[0].stats.threshold_pct - 42.5).abs() < 1e-6);
    let _ = std::fs::remove_file(&web_path);

    // Signed i128 deltas inside ProfileExplanation round-trip through JSON.
    let mut cap = CaptureFixture::new();
    cap.setting("weight", "nanoseconds");
    cap.sample_stack(&["hot_fn"], 20_000_000);
    let mut b1 = Vec::new();
    microscope_data::capture::file::write(&cap.finish(), &mut b1).unwrap();
    let p1 = Profile::from_bytes(&b1).unwrap().profile;
    let mut cap2 = CaptureFixture::new();
    cap2.setting("weight", "nanoseconds");
    cap2.sample_stack(&["hot_fn"], 14_000_000);
    let mut b2 = Vec::new();
    microscope_data::capture::file::write(&cap2.finish(), &mut b2).unwrap();
    let p2 = Profile::from_bytes(&b2).unwrap().profile;
    report.candidates[0].profile_explanation = Some(explain_profile_diff(
        &p1,
        &p2,
        Path::new("base.usprof"),
        Path::new("cand.usprof"),
        1,
    ));
    std::fs::write(&saved_path, serde_json::to_string_pretty(&report).unwrap()).unwrap();
    assert!(matches!(
        super::show::load_artifact(&saved_path).unwrap(),
        BenchArtifact::Single(_)
    ));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers multi-build calibration, cap/shortfall, and per-invocation batch checks"
)]
fn deterministic_calibration_and_per_invocation_batch_verification() {
    let dir = temp_dir("det-cal");
    let slow = make_script(&dir, "slow.sh", "true");
    let fast = make_script(&dir, "fast.sh", "true");

    // 1. Slow baseline (100ms) already meets 90ms at work=1, while fast candidate (35ms)
    //    forces multi-build calibration to pick work_count=3 (105ms >= 90ms).
    let cal_args = parse_bench(&[
        "microscope",
        slow.to_str().unwrap(),
        fast.to_str().unwrap(),
        "--no-config",
        "-w",
        "0",
        "-r",
        "6",
        "--min-duration",
        "90ms",
        "--check-output",
    ]);
    let rep = execute_bench_with_measurer(&cal_args, None, &mut |req, _, _| {
        let per_inv = if req.role.starts_with("baseline") {
            100_000_000
        } else {
            35_000_000
        };
        let payloads: Vec<&[u8]> = vec![b"ok\n"; usize::try_from(req.work_count).unwrap()];
        Ok(synthetic_side(per_inv * req.work_count, Some(&payloads)))
    })
    .unwrap();
    let cal = rep
        .environment
        .calibration
        .as_ref()
        .expect("calibration summary");
    assert_eq!(cal.chosen_work_count, 3);
    assert!(!cal.capped && !cal.shortfall);
    assert_eq!(cal.builds.len(), 2);
    assert!(cal.builds.iter().all(|b| b.met_target));
    assert_eq!(rep.overall_verdict, Verdict::Faster);

    // 2. Very fast candidate (50us) hits MAX_CALIBRATION_WORK_COUNT and reports cap + shortfall.
    let cap_rep = execute_bench_with_measurer(&cal_args, None, &mut |req, _, _| {
        let per_inv = if req.role.starts_with("baseline") {
            1_000_000
        } else {
            50_000
        };
        let payloads: Vec<&[u8]> = vec![b"ok\n"; usize::try_from(req.work_count).unwrap()];
        Ok(synthetic_side(per_inv * req.work_count, Some(&payloads)))
    })
    .unwrap();
    let cap = cap_rep.environment.calibration.as_ref().unwrap();
    assert_eq!(cap.chosen_work_count, MAX_CALIBRATION_WORK_COUNT);
    assert!(cap.capped && cap.shortfall);
    assert!(!cap.builds[1].met_target);
    assert_eq!(
        cap.builds[1].shortfall_ns,
        90_000_000 - 50_000 * MAX_CALIBRATION_WORK_COUNT
    );
    assert!(cap.note.as_deref().is_some_and(|n| n.contains("cap")));

    // 3. Corrupting ANY single invocation (1..=3) inside a calibrated batch invalidates the run
    //    in both AB and BA pair orders, naming the exact pair and invocation.
    for corrupt_inv in 1..=3_u64 {
        for order in ["AB,BA,AB,BA,AB,BA", "BA,AB,BA,AB,BA,AB"] {
            let mut cand_pairs = 0_u32;
            let batch_args = parse_bench(&[
                "microscope",
                slow.to_str().unwrap(),
                fast.to_str().unwrap(),
                "--no-config",
                "-w",
                "0",
                "--order",
                order,
                "--min-duration",
                "90ms",
                "--check-output",
            ]);
            let bad = execute_bench_with_measurer(&batch_args, None, &mut |req, _, _| {
                let per_inv = if req.role.starts_with("baseline") {
                    100_000_000
                } else {
                    35_000_000
                };
                let n = usize::try_from(req.work_count).unwrap();
                let mut payloads: Vec<&[u8]> = vec![b"ok\n"; n];
                if req.role == "candidate" {
                    cand_pairs += 1;
                    if cand_pairs == 2 {
                        payloads[usize::try_from(corrupt_inv - 1).unwrap()] = b"WRONG\n";
                    }
                }
                Ok(synthetic_side(per_inv * req.work_count, Some(&payloads)))
            })
            .unwrap();
            assert_eq!(bad.environment.work_count_per_pair_side, 3);
            assert_eq!(bad.overall_verdict, Verdict::Invalid);
            assert_eq!(bad.overall_verdict.exit_code(), 4);
            assert_eq!(bad.environment.workload_equivalence, "verification_failed");
            let bad_pair = bad.candidates[0]
                .pairs
                .iter()
                .find(|p| !p.usable)
                .expect("corrupted pair");
            assert_eq!(bad_pair.candidate.failed_invocation, Some(corrupt_inv));
            assert!(
                bad_pair
                    .exclusion_reason
                    .as_deref()
                    .is_some_and(|r| r.contains("pair 2")
                        && r.contains(&format!("invocation {corrupt_inv} of 3"))),
                "{:?}",
                bad_pair.exclusion_reason
            );
        }
    }

    // 4. Framed batch hashing preserves invocation boundaries and order: ["ab","c"] != ["a","bc"] != ["c","ab"].
    let ab_c = synthetic_side(1000, Some(&[b"ab", b"c"]));
    let a_bc = synthetic_side(1000, Some(&[b"a", b"bc"]));
    let c_ab = synthetic_side(1000, Some(&[b"c", b"ab"]));
    assert_ne!(ab_c.output_sha256, a_bc.output_sha256);
    assert_ne!(ab_c.output_sha256, c_ab.output_sha256);
    assert!(compare_batch_outputs("pair 1", 2, &ab_c, &ab_c).is_none());
    assert_eq!(
        compare_batch_outputs("pair 1", 2, &ab_c, &a_bc).map(|(i, _)| i),
        Some(1)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers multi-candidate winner invariance and -L parameter sweep end-to-end"
)]
fn deterministic_multi_candidate_winner_and_parameter_sweep() {
    // 1. Multi-candidate winner selection compares leader against EVERY contender across all 6 permutations.
    let perms = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let overlapping = [
        synthetic_candidate(1, "cand-1", -84.0, Some((-86.0, -83.0)), Verdict::Faster),
        synthetic_candidate(2, "cand-2", -67.0, Some((-69.0, -66.0)), Verdict::Faster),
        synthetic_candidate(3, "cand-3", -50.0, Some((-91.0, -49.0)), Verdict::Faster),
    ];
    let clear = [
        synthetic_candidate(1, "cand-1", -84.0, Some((-86.0, -83.0)), Verdict::Faster),
        synthetic_candidate(2, "cand-2", -67.0, Some((-69.0, -66.0)), Verdict::Faster),
        synthetic_candidate(3, "cand-3", -50.0, Some((-55.0, -49.0)), Verdict::Faster),
    ];
    for perm in perms {
        let reorder = |src: &[CandidateBenchReport; 3]| -> Vec<CandidateBenchReport> {
            perm.iter()
                .enumerate()
                .map(|(i, &old)| {
                    let mut c = src[old].clone();
                    c.candidate_index = i + 1;
                    c
                })
                .collect()
        };
        let (v, w, note) = summarize_overall(&reorder(&overlapping));
        assert_eq!(v, Verdict::Faster);
        assert!(w.is_none(), "wide contender overlaps leader: {perm:?}");
        assert!(note.is_some());

        let (v2, w2, _) = summarize_overall(&reorder(&clear));
        assert_eq!(v2, Verdict::Faster);
        assert_eq!(w2.as_deref(), Some("cand-1"), "perm {perm:?}");
    }

    // Touching bounds and invalid contenders decline to name a winner.
    let touching = vec![
        synthetic_candidate(1, "cand-1", -84.0, Some((-86.0, -83.0)), Verdict::Faster),
        synthetic_candidate(2, "cand-2", -75.0, Some((-83.0, -70.0)), Verdict::Faster),
    ];
    assert!(summarize_overall(&touching).1.is_none());
    let with_invalid = vec![
        synthetic_candidate(1, "cand-1", -84.0, Some((-86.0, -83.0)), Verdict::Faster),
        synthetic_candidate(2, "cand-2", -10.0, Some((-12.0, -8.0)), Verdict::Invalid),
    ];
    let (v_inv, w_inv, _) = summarize_overall(&with_invalid);
    assert_eq!(v_inv, Verdict::Invalid);
    assert!(w_inv.is_none());

    // 2. Full `-L mode=light,heavy -L n=1,2` cartesian sweep with mixed Slower + Faster verdicts.
    let dir = temp_dir("det-sweep");
    let state_root = dir.join("state");
    let base = make_script(&dir, "base.sh", "true");
    let cand = make_script(&dir, "cand.sh", "true");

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
    let sweep = execute_sweep_with_measurer(&args, Some(&state_root), &mut |req, _, _| {
        let mode = req.shared_args.first().map_or("", String::as_str);
        let is_base = req.role.starts_with("baseline");
        // light: candidate is Slower (+25%); heavy: candidate is Faster (-50%).
        let wall = match (mode, is_base) {
            ("light", true) => 80_000_000,
            ("light", false) | ("heavy", true) => 100_000_000,
            ("heavy", false) => 50_000_000,
            _ => 10_000_000,
        };
        let payload = req.shared_args.join(":");
        Ok(synthetic_side(wall, Some(&[payload.as_bytes()])))
    })
    .unwrap();
    assert_eq!(sweep.kind, "bench_sweep");
    assert_eq!(sweep.cases.len(), 4);
    assert_eq!(sweep.cases[0].label, "mode=light, n=1");
    assert_eq!(sweep.cases[3].label, "mode=heavy, n=2");
    assert_eq!(sweep.cases[0].report.overall_verdict, Verdict::Slower);
    assert_eq!(sweep.cases[2].report.overall_verdict, Verdict::Faster);
    assert_eq!(sweep.cases[3].report.overall_verdict, Verdict::Faster);
    // Any Slower case makes the aggregate sweep Slower (exit code 6).
    assert_eq!(sweep.overall_verdict, Verdict::Slower);
    assert_eq!(sweep.overall_verdict.exit_code(), 6);

    // Round-trip saved sweep JSON through `bench show` and text/Markdown renderers.
    let report_path = PathBuf::from(sweep.report_path.as_deref().unwrap());
    let loaded = super::show::load_artifact(&report_path).unwrap();
    assert!(matches!(loaded, BenchArtifact::Sweep(_)));
    let mut text_buf = Vec::new();
    super::show::write_artifact_text(&loaded, &Renderer::new(false), &mut text_buf).unwrap();
    let text = String::from_utf8(text_buf).unwrap();
    assert!(text.contains("parameter sweep: 4 cases") && text.contains("Next steps:"));
    let mut md_buf = Vec::new();
    super::show::write_artifact_markdown(&loaded, &mut md_buf).unwrap();
    let md = String::from_utf8(md_buf).unwrap();
    assert!(md.contains("| mode | n | Candidate |") && md.contains("| `heavy` | `2` | `after` |"));

    // Duplicate -L parameter name is rejected.
    let dup = parse_bench(&[
        "bench",
        base.to_str().unwrap(),
        cand.to_str().unwrap(),
        "-L",
        "size=1,2",
        "-L",
        "size=3,4",
        "--no-config",
        "-w",
        "0",
        "-r",
        "2",
    ]);
    let dup_err =
        execute_sweep_with_measurer(&dup, None, &mut |_, _, _| Ok(synthetic_side(1_000, None)))
            .unwrap_err();
    assert!(format!("{dup_err:#}").contains("duplicate --param"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "real subprocess E2E covering spaces, shell mode, binary/large output, validator, crashes, and CLI exit 2"
)]
fn real_process_args_shell_output_validation_and_error_handling() {
    let dir = temp_dir("real-proc");

    // 1. Paths and shared args with spaces/metacharacters run without shell evaluation.
    let spaced = make_script(
        &dir.join("dir with spaces"),
        "my bench prog.sh",
        "printf 'argc=%d arg1=[%s] arg2=[%s]\\n' \"$#\" \"$1\" \"$2\"",
    );
    let rep = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            spaced.to_str().unwrap(),
            spaced.to_str().unwrap(),
            "--no-config",
            "-w",
            "0",
            "-r",
            "2",
            "--check-output",
            "--",
            "--flag",
            "hello world; echo INJECTED",
        ]),
        None,
    )
    .unwrap();
    assert_eq!(rep.candidates[0].stats.usable_pairs, 2);
    assert_eq!(
        rep.environment.workload_equivalence,
        "verified_by_stdout_sha256"
    );
    assert_eq!(
        rep.environment.shared_args,
        vec!["--flag", "hello world; echo INJECTED"]
    );

    // 2. `--shell` mode passes command strings with flags plus `--` shared args.
    let mode_script = make_script(&dir, "app.sh", "printf 'mode=%s tail=%s\\n' \"$1\" \"$2\"");
    let shell_rep = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            "--shell",
            &format!("{} --mode=a", mode_script.display()),
            &format!("{} --mode=a", mode_script.display()),
            "--no-config",
            "-w",
            "0",
            "-r",
            "2",
            "--check-output",
            "--",
            "payload-42",
        ]),
        None,
    )
    .unwrap();
    assert!(shell_rep.environment.shell.is_some());
    assert_eq!(shell_rep.candidates[0].stats.usable_pairs, 2);
    assert_eq!(
        shell_rep.environment.workload_equivalence,
        "verified_by_stdout_sha256"
    );

    // 3. Empty, binary (NUL + non-UTF-8), and 256 KiB stdout verify and serialize as valid JSON.
    let empty_sh = make_script(&dir, "empty.sh", "true");
    let binary_sh = make_script(
        &dir,
        "binary.sh",
        "printf '\\000\\377\\200\\001\\376bin\\000'",
    );
    let large_sh = make_script(
        &dir,
        "large.sh",
        "dd if=/dev/zero bs=4096 count=64 2>/dev/null",
    );
    for prog in [&empty_sh, &binary_sh, &large_sh] {
        let out = execute_bench_in_store(
            &parse_bench(&[
                "microscope",
                prog.to_str().unwrap(),
                prog.to_str().unwrap(),
                "--no-config",
                "-w",
                "0",
                "-r",
                "2",
                "--check-output",
                "--json",
            ]),
            None,
        )
        .unwrap();
        assert_eq!(out.candidates[0].stats.invalid_pairs, 0);
        let parsed: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_eq!(parsed["schema_version"], 1);
    }

    // 4. Wrong stdout caught by `--check-output` AND `--validator` (including mid-batch).
    let good = make_script(&dir, "good.sh", "printf 'ok\\n'");
    let wrong = make_script(&dir, "wrong.sh", "printf 'BAD\\n'");
    let bad_out = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            good.to_str().unwrap(),
            wrong.to_str().unwrap(),
            "--no-config",
            "-w",
            "0",
            "-r",
            "2",
            "--check-output",
        ]),
        None,
    )
    .unwrap();
    assert_eq!(bad_out.overall_verdict, Verdict::Invalid);
    assert_eq!(bad_out.overall_verdict.exit_code(), 4);
    assert_eq!(
        bad_out.environment.workload_equivalence,
        "verification_failed"
    );

    let counter = dir.join("val-cnt");
    let flaky_inv3 = make_script(
        &dir,
        "flaky-3.sh",
        &format!(
            "f=\"{}\"; n=0; [ -f \"$f\" ] && read -r n < \"$f\"; n=$((n+1)); echo $n > \"$f\"; \
             if [ \"$n\" -eq 3 ]; then printf 'BAD\\n'; else printf 'ok\\n'; fi",
            counter.display()
        ),
    );
    let val_m = measure_side(
        &TargetExec::Direct(flaky_inv3),
        &ShellSpec::None,
        "candidate",
        4,
        &[],
        None,
        &[],
        &[],
        None,
        None,
        None,
        false,
        Some("grep -qx 'ok' \"$MICROSCOPE_BENCH_OUTPUT_FILE\""),
    )
    .unwrap();
    assert!(!val_m.succeeded() && !val_m.check_ok);
    assert_eq!(val_m.failed_invocation, Some(3));
    assert!(
        val_m
            .failure_detail
            .as_deref()
            .is_some_and(|d| d.contains("invocation 3 of 4"))
    );

    // 5. Crashing candidate preserves stderr and exit code in exclusion_reason.
    let crashing = make_script(&dir, "crash.sh", "echo boom >&2; exit 7");
    let crashed = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            good.to_str().unwrap(),
            crashing.to_str().unwrap(),
            "--no-config",
            "-w",
            "0",
            "-r",
            "2",
        ]),
        None,
    )
    .unwrap();
    assert_eq!(crashed.overall_verdict, Verdict::Invalid);
    assert!(
        crashed.candidates[0].pairs[0]
            .exclusion_reason
            .as_deref()
            .is_some_and(|r| r.contains("boom") && r.contains("Some(7)"))
    );

    // 6. CLI usage errors (malformed --order, missing targets) exit 2 without running scripts.
    let sentinel = dir.join("must-not-run");
    let trap = make_script(
        &dir,
        "trap.sh",
        &format!("touch \"{}\"", sentinel.display()),
    );
    let bad_order = BenchWrap::try_parse_from([
        "microscope",
        trap.to_str().unwrap(),
        trap.to_str().unwrap(),
        "--order",
        "AB,wrong",
    ])
    .expect_err("malformed --order");
    assert_eq!(bad_order.exit_code(), 2);
    assert!(!sentinel.exists());

    let missing = parse_bench(&["microscope", good.to_str().unwrap()]);
    assert_eq!(
        super::run_bench(&missing, Some(ColorChoice::Never)),
        std::process::ExitCode::from(2)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "real subprocess E2E covering hooks, stdin --input, config layering, and run store"
)]
fn real_lifecycle_hooks_stdin_config_and_store() {
    let dir = temp_dir("real-hooks-cfg");
    let state_root = dir.join("state");
    let log = dir.join("hooks.log");
    let input = dir.join("payload.txt");
    std::fs::write(&input, "line-one\nline-two\n").unwrap();

    let reader = make_script(&dir, "cat.sh", "cat");
    let setup_cmd = format!("echo setup >> '{}'", log.display());
    let prepare_cmd = format!(
        "echo \"prepare:$MICROSCOPE_BENCH_ROLE\" >> '{}'",
        log.display()
    );
    let cleanup_cmd = format!("echo cleanup >> '{}'", log.display());

    // 1. Setup -> (warmup + pairs) * prepare -> cleanup, with --input re-opened per invocation.
    let report = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            reader.to_str().unwrap(),
            reader.to_str().unwrap(),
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
        ]),
        Some(&state_root),
    )
    .unwrap();
    assert_eq!(report.candidates[0].stats.usable_pairs, 2);
    assert_eq!(
        report.environment.workload_equivalence,
        "verified_by_stdout_sha256"
    );
    let run_dir = PathBuf::from(report.environment.run_dir.as_deref().unwrap());
    let report_path = PathBuf::from(report.environment.report_path.as_deref().unwrap());
    assert!(run_dir.starts_with(&state_root) && report_path.is_file());
    let run_id = run_dir.file_name().unwrap().to_str().unwrap();
    assert_eq!(
        store::resolve_bench_report_in(run_id, Some(&state_root)).unwrap(),
        report_path
    );
    assert_eq!(
        store::resolve_bench_report_in(run_dir.to_str().unwrap(), Some(&state_root)).unwrap(),
        report_path
    );

    let entries: Vec<String> = std::fs::read_to_string(&log)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(entries.first().map(String::as_str), Some("setup"));
    assert_eq!(entries.last().map(String::as_str), Some("cleanup"));
    assert_eq!(
        entries.iter().filter(|l| l.starts_with("prepare:")).count(),
        6
    );

    // 2. Failing --setup skips pairs and still runs --cleanup; failing --prepare / --cleanup invalidate.
    let cleanup_ran = dir.join("cleanup-ran");
    let setup_fail = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            reader.to_str().unwrap(),
            reader.to_str().unwrap(),
            "--no-config",
            "-w",
            "0",
            "-r",
            "2",
            "--setup",
            "exit 3",
            "--cleanup",
            &format!("echo ok > '{}'", cleanup_ran.display()),
        ]),
        None,
    )
    .unwrap();
    assert_eq!(setup_fail.overall_verdict, Verdict::Invalid);
    assert_eq!(setup_fail.phase_failures[0].phase, "setup");
    assert!(setup_fail.candidates[0].pairs.is_empty());
    assert!(cleanup_ran.exists());

    let prep_fail = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            reader.to_str().unwrap(),
            reader.to_str().unwrap(),
            "--no-config",
            "-w",
            "0",
            "-r",
            "2",
            "--prepare",
            "exit 5",
        ]),
        None,
    )
    .unwrap();
    assert_eq!(prep_fail.overall_verdict, Verdict::Invalid);
    assert_eq!(prep_fail.candidates[0].stats.usable_pairs, 0);

    let cleanup_fail = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            reader.to_str().unwrap(),
            reader.to_str().unwrap(),
            "--no-config",
            "-w",
            "0",
            "-r",
            "2",
            "--cleanup",
            "exit 9",
        ]),
        None,
    )
    .unwrap();
    assert_eq!(cleanup_fail.overall_verdict, Verdict::Invalid);
    assert!(
        cleanup_fail
            .phase_failures
            .iter()
            .any(|f| f.phase == "cleanup" && f.exit_code == Some(9))
    );

    assert!(
        execute_bench_in_store(
            &parse_bench(&[
                "microscope",
                reader.to_str().unwrap(),
                reader.to_str().unwrap(),
                "--no-config",
                "--input",
                dir.join("missing.bin").to_str().unwrap(),
            ]),
            None,
        )
        .is_err()
    );

    // 3. `[bench]` config defaults and CLI / `--set` overrides.
    let cfg_path = dir.join("config.toml");
    std::fs::write(
        &cfg_path,
        "[bench]\nwarmup = 1\nrepeat = 3\nthreshold = 7.5\ncheck-output = true\n",
    )
    .unwrap();
    let ok = make_script(&dir, "ok.sh", "printf 'same\\n'");
    let cfg_rep = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            ok.to_str().unwrap(),
            ok.to_str().unwrap(),
            "--config",
            cfg_path.to_str().unwrap(),
        ]),
        None,
    )
    .unwrap();
    assert_eq!(cfg_rep.environment.warmup_per_build, 1);
    assert_eq!(cfg_rep.candidates[0].stats.total_pairs, 3);
    assert!((cfg_rep.candidates[0].stats.threshold_pct - 7.5).abs() < 1e-9);
    assert_eq!(
        cfg_rep.environment.workload_equivalence,
        "verified_by_stdout_sha256"
    );

    let overridden = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            ok.to_str().unwrap(),
            ok.to_str().unwrap(),
            "--config",
            cfg_path.to_str().unwrap(),
            "--set",
            "bench.threshold=12.0",
            "-w",
            "0",
            "-r",
            "2",
        ]),
        None,
    )
    .unwrap();
    assert_eq!(overridden.environment.warmup_per_build, 0);
    assert_eq!(overridden.candidates[0].stats.total_pairs, 2);
    assert!((overridden.candidates[0].stats.threshold_pct - 12.0).abs() < 1e-9);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "real subprocess E2E covering warmup failures, timeout termination, and follow-up profile failure isolation"
)]
fn real_phase_failures_warmup_timeout_and_profile_isolation() {
    let dir = temp_dir("real-phases");
    let good = make_script(&dir, "good.sh", "printf 'good\\n'");

    // 1. Warmup exit 12 on call #1 prevents success and reports phase=warmup.
    let cnt1 = dir.join("cnt-exit");
    let warmup_exit = make_script(
        &dir,
        "warmup-exit.sh",
        &format!(
            "f=\"{}\"; n=0; [ -f \"$f\" ] && read -r n < \"$f\"; n=$((n+1)); echo $n > \"$f\"; \
             if [ \"$n\" -eq 1 ]; then echo fail-warmup >&2; exit 12; fi; printf 'good\\n'",
            cnt1.display()
        ),
    );
    let rep_exit = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            good.to_str().unwrap(),
            warmup_exit.to_str().unwrap(),
            "--no-config",
            "-w",
            "1",
            "-r",
            "2",
        ]),
        None,
    )
    .unwrap();
    assert_eq!(rep_exit.overall_verdict, Verdict::Invalid);
    assert_eq!(rep_exit.overall_verdict.exit_code(), 4);
    assert_eq!(rep_exit.phase_failures[0].phase, "warmup");
    assert_eq!(rep_exit.phase_failures[0].exit_code, Some(12));
    let mut txt = Vec::new();
    write_text(&rep_exit, &mut txt).unwrap();
    let txt = String::from_utf8(txt).unwrap();
    assert!(txt.contains("phase warmup") && txt.contains("exit 12"));

    // 2. Warmup stdout mismatch with --check-output fails cleanly before pairs.
    let wrong = make_script(&dir, "wrong.sh", "printf 'WRONG\\n'");
    let rep_wrong = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            good.to_str().unwrap(),
            wrong.to_str().unwrap(),
            "--no-config",
            "-w",
            "1",
            "-r",
            "2",
            "--check-output",
        ]),
        None,
    )
    .unwrap();
    assert_eq!(rep_wrong.overall_verdict, Verdict::Invalid);
    assert_eq!(
        rep_wrong.environment.workload_equivalence,
        "verification_failed"
    );
    assert_eq!(rep_wrong.phase_failures[0].phase, "warmup");

    // 3. `--timeout` terminates a genuinely stuck child (`sleep 60`) while a fast sibling completes.
    //    Use a generous 500ms timeout so `good.sh` never times out even on slow/loaded CI hosts.
    // sleep-ok: workload (intentional 60s hang killed by 500ms bench --timeout)
    let hang = make_script(&dir, "hang.sh", "sleep 60; printf 'good\\n'");
    let rep_to = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            good.to_str().unwrap(),
            hang.to_str().unwrap(),
            "--no-config",
            "-w",
            "0",
            "-r",
            "1",
            "--timeout",
            "500ms",
        ]),
        None,
    )
    .unwrap();
    assert_eq!(rep_to.overall_verdict, Verdict::Invalid);
    assert_eq!(rep_to.overall_verdict.exit_code(), 4);
    assert!(rep_to.candidates[0].pairs[0].candidate.timed_out);

    // 4. Candidate failing only in follow-up `--profile` (call #7) keeps all 6 pairs intact
    //    and marks profile_explanation unavailable with phase="profile".
    let cnt7 = dir.join("cnt-7");
    let fail_in_prof = make_script(
        &dir,
        "fail-prof.sh",
        &format!(
            "f=\"{}\"; n=0; [ -f \"$f\" ] && read -r n < \"$f\"; n=$((n+1)); echo $n > \"$f\"; \
             if [ \"$n\" -eq 7 ]; then echo 'profile-boom' >&2; exit 18; fi; printf 'good\\n'",
            cnt7.display()
        ),
    );
    let rep_prof = execute_bench_in_store(
        &parse_bench(&[
            "microscope",
            good.to_str().unwrap(),
            fail_in_prof.to_str().unwrap(),
            "--no-config",
            "-w",
            "0",
            "-r",
            "6",
            "--profile",
            "--profile-dir",
            dir.join("profiles").to_str().unwrap(),
        ]),
        None,
    )
    .unwrap();
    let cand = &rep_prof.candidates[0];
    assert_eq!(cand.pairs.len(), 6);
    assert_eq!(cand.stats.usable_pairs, 6);
    assert_eq!(cand.stats.invalid_pairs, 0);
    assert_eq!(rep_prof.overall_verdict, Verdict::Invalid);
    assert_eq!(rep_prof.overall_verdict.exit_code(), 4);
    let exp = cand
        .profile_explanation
        .as_ref()
        .expect("profile_explanation");
    assert!(!exp.available && exp.status == "unavailable" && exp.phase == "profile");
    let failure = exp.failure.as_ref().expect("profile failure");
    if failure.build == "candidate-1" && failure.exit_code.is_some() {
        assert_eq!(failure.exit_code, Some(18));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers profile explanation ranking, sub-ns work scaling, and tree/disassembly enrichment"
)]
fn profile_explanation_tree_and_disassembly_enrichment() {
    let dir = temp_dir("prof-enrich");

    // 1. Absolute own-cost ranking holds even when relative share rises, and large --work
    //    preserves sub-nanosecond functions without truncating to zero.
    let mut base_cap = CaptureFixture::new();
    base_cap.setting("weight", "nanoseconds");
    base_cap.sample_stack(&["hot_fn", "main"], 20_000_000);
    base_cap.sample_stack(&["other_fn", "main"], 80_000_000);
    let mut base_bytes = Vec::new();
    microscope_data::capture::file::write(&base_cap.finish(), &mut base_bytes).unwrap();
    let base_usprof = dir.join("base.usprof");
    std::fs::write(&base_usprof, &base_bytes).unwrap();
    let base_prof = Profile::from_bytes(&base_bytes).unwrap().profile;

    let mut cand_cap = CaptureFixture::new();
    cand_cap.setting("weight", "nanoseconds");
    cand_cap.sample_stack(&["hot_fn", "main"], 15_000_000);
    cand_cap.sample_stack(&["other_fn", "main"], 35_000_000);
    let mut cand_bytes = Vec::new();
    microscope_data::capture::file::write(&cand_cap.finish(), &mut cand_bytes).unwrap();
    let cand_usprof = dir.join("cand.usprof");
    std::fs::write(&cand_usprof, &cand_bytes).unwrap();
    let cand_prof = Profile::from_bytes(&cand_bytes).unwrap().profile;

    let exp = explain_profile_diff(&base_prof, &cand_prof, &base_usprof, &cand_usprof, 1);
    let hot = exp
        .top_changes
        .iter()
        .find(|r| r.function == "hot_fn")
        .expect("hot_fn");
    assert!((hot.delta_own_ns - (-5_000_000.0)).abs() < 1e-6);
    assert!(hot.share_after_pct > hot.share_before_pct);

    let sub_ns = explain_profile_diff(
        &base_prof,
        &cand_prof,
        &base_usprof,
        &cand_usprof,
        1_000_000_000,
    );
    let sub_row = sub_ns
        .top_changes
        .iter()
        .find(|r| r.function == "hot_fn")
        .expect("sub-nanosecond row retained");
    assert!((sub_row.before_own_ns - 0.02).abs() < 1e-9);
    assert_eq!(sub_ns.unit, "nanoseconds per unit");

    // 2. `--tree` and `--disassemble` flag parsing (imply --profile; don't swallow targets)
    //    and offline JSON/text enrichment on a deterministic report.
    let disasm_args = parse_bench(&["bench", "--disassemble", "./before", "./after"]);
    assert_eq!(disasm_args.disassemble.as_deref(), Some(""));
    assert!(disasm_args.profile_enabled());
    let (b_t, c_t) = disasm_args.resolve_targets().unwrap();
    assert_eq!(
        (b_t.command.as_str(), c_t[0].command.as_str()),
        ("./before", "./after")
    );

    let prog = make_script(&dir, "p.sh", "true");
    let mut report = execute_bench_with_measurer(
        &parse_bench(&[
            "bench",
            prog.to_str().unwrap(),
            prog.to_str().unwrap(),
            "--no-config",
            "-w",
            "0",
            "-r",
            "2",
        ]),
        None,
        &mut |_, _, _| Ok(synthetic_side(10_000_000, None)),
    )
    .unwrap();

    let mut no_prof = Vec::new();
    write_text_styled_with(
        &report,
        &Renderer::new(false),
        RenderOptions {
            verbose: false,
            tree: true,
            disassemble: Some(""),
        },
        &mut no_prof,
    )
    .unwrap();
    assert!(
        String::from_utf8(no_prof)
            .unwrap()
            .contains("recorded without --profile")
    );

    report.candidates[0].profile_explanation = Some(exp);
    let mut artifact = BenchArtifact::Single(Box::new(report));
    enrich_artifact(
        &mut artifact,
        RenderOptions {
            verbose: false,
            tree: true,
            disassemble: Some(""),
        },
    );
    let json = serde_json::to_value(&artifact).unwrap();
    let tree_json = &json["candidates"][0]["profile_explanation"]["call_tree_diff"];
    assert_eq!(tree_json["available"], true);
    assert!(
        tree_json["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|n| n["function"] == "hot_fn")
    );
    assert_eq!(
        json["candidates"][0]["profile_explanation"]["disassembly_diff"]["symbol"],
        "other_fn"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_help_and_json_schema_version_contract() {
    let help = <BenchWrap as clap::CommandFactory>::command()
        .term_width(0)
        .render_long_help()
        .to_string();
    assert!(!help.contains("command string"));
    assert!(help.contains("without shell evaluation"));

    let help_doc = crate::cli::help::describe_with_depth(
        &crate::args::command(clap::ColorChoice::Never),
        Some(1),
    );
    assert_eq!(help_doc["schema_version"], 1);
    assert_eq!(help_doc["version"], microscope_engine::VERSION);
    assert_eq!(help_doc["build_id"], microscope_engine::BUILD_ID);

    let dir = temp_dir("schema");
    let prog = make_script(&dir, "p.sh", "true");
    let rep = execute_bench_with_measurer(
        &parse_bench(&[
            "microscope",
            prog.to_str().unwrap(),
            prog.to_str().unwrap(),
            "--no-config",
            "-w",
            "0",
            "-r",
            "2",
        ]),
        None,
        &mut |_, _, _| Ok(synthetic_side(10_000_000, None)),
    )
    .unwrap();
    let bench_doc = serde_json::to_value(&rep).unwrap();
    assert_eq!(bench_doc["schema_version"], 1);
    assert_eq!(bench_doc["reader_version"], microscope_engine::VERSION);
    assert_eq!(bench_doc["reader_build_id"], microscope_engine::BUILD_ID);

    let schema_doc = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/reference/json-schemas.md"),
    )
    .expect("read docs/reference/json-schemas.md");
    for key in [
        "\"version\"",
        "\"build_id\"",
        "\"reader_version\"",
        "\"reader_build_id\"",
        "\"recorder_version\"",
        "\"recorder_build_id\"",
    ] {
        assert!(schema_doc.contains(key), "missing {key} in json-schemas.md");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
