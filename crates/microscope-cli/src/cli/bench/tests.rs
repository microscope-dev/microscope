//! End-to-end and deterministic unit tests for `microscope bench` (items A–C, E, G).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Parser as _;
use microscope_engine::profiler::Profile;

use super::args::{BenchArgs, ShellSpec};
use super::export::{render_ci_bar, write_markdown, write_text_styled};
use super::report::{CandidateBenchReport, ExecutableIdentity, explain_profile_diff, write_text};
use super::runner::{
    MAX_CALIBRATION_WORK_COUNT, TargetExec, calibrate_all_builds, compare_batch_outputs,
    execute_bench, framed_batch_sha256, measure_side, summarize_overall,
};
use super::stats::{
    ConfidenceInterval, PairOrder, PairedComparisonStats, SideMeasurement, Verdict,
};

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

/// Runs `path` once to clear cold OS/dyld/AMFI script-launch overhead (macOS)
/// and returns the wall-clock duration in milliseconds of a second warm run.
fn probe_warm_wall_ms(path: &Path) -> u64 {
    let run_once = || {
        measure_side(
            &TargetExec::Direct(path.to_path_buf()),
            &ShellSpec::None,
            "probe",
            1,
            &[],
            None,
            &[],
            &[],
            None,
            None,
            None,
            false,
            None,
        )
        .unwrap()
    };
    let _cold = run_once();
    run_once().wall_ns / 1_000_000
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
#[expect(clippy::too_many_lines, reason = "end-to-end trust test matrix")]
fn end_to_end_bench_self_slowdown_broken_candidate_and_replay_order() {
    let dir = temp_dir("e2e");

    let fast = make_script(&dir, "fast.sh", "printf 'checksum-ok\\n'");
    // sleep-ok: workload (controlled 50ms slowdown for paired bench verdict test)
    let slow = make_script(&dir, "slow.sh", "sleep 0.05; printf 'checksum-ok\\n'");
    let wrong_out = make_script(&dir, "wrong.sh", "printf 'checksum-BAD\\n'");
    let crashing = make_script(&dir, "crash.sh", "echo boom >&2; exit 7");

    // 1. Controlled slowdown (fast vs slow -> Slower; slow vs fast -> Faster).
    let slower_report = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        fast.to_str().unwrap(),
        "--candidate",
        slow.to_str().unwrap(),
        "--warmup",
        "1",
        "--repeat",
        "6",
        "--check-output",
        "--json",
    ]))
    .unwrap();
    assert_eq!(slower_report.overall_verdict, Verdict::Slower);
    assert_eq!(
        slower_report.environment.workload_equivalence,
        "verified_by_stdout_sha256"
    );
    assert_eq!(slower_report.reader_version, microscope_engine::VERSION);
    assert_eq!(slower_report.reader_build_id, microscope_engine::BUILD_ID);

    let faster_report = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        slow.to_str().unwrap(),
        "--candidate",
        fast.to_str().unwrap(),
        "--warmup",
        "0",
        "--repeat",
        "6",
        "--check-output",
    ]))
    .unwrap();
    assert_eq!(faster_report.overall_verdict, Verdict::Faster);

    // Save JSON and replay its exact recorded pair order.
    let saved_json = dir.join("prior.json");
    std::fs::write(
        &saved_json,
        serde_json::to_string_pretty(&slower_report).unwrap(),
    )
    .unwrap();
    let replayed = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        fast.to_str().unwrap(),
        "--candidate",
        fast.to_str().unwrap(),
        "--warmup",
        "0",
        "--replay-order",
        saved_json.to_str().unwrap(),
    ]))
    .unwrap();
    let orig_order: Vec<PairOrder> = slower_report.candidates[0]
        .pairs
        .iter()
        .map(|p| p.order)
        .collect();
    let rep_order: Vec<PairOrder> = replayed.candidates[0]
        .pairs
        .iter()
        .map(|p| p.order)
        .collect();
    assert_eq!(orig_order, rep_order);
    assert_eq!(replayed.environment.workload_equivalence, "unverified");

    // 2. Trust test 3: candidate returning wrong output is caught by --check-output
    // and never retains a successful verification label.
    let bad_out = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        slow.to_str().unwrap(),
        "--candidate",
        wrong_out.to_str().unwrap(),
        "--warmup",
        "0",
        "--repeat",
        "6",
        "--check-output",
    ]))
    .unwrap();
    assert_eq!(bad_out.overall_verdict, Verdict::Invalid);
    assert_eq!(bad_out.overall_verdict.exit_code(), 4);
    assert_eq!(
        bad_out.environment.workload_equivalence,
        "verification_failed"
    );

    // 3. Crashing candidate preserves diagnostics and prevents speedup verdict.
    let crashed = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        slow.to_str().unwrap(),
        "--candidate",
        crashing.to_str().unwrap(),
        "--warmup",
        "0",
        "--repeat",
        "2",
    ]))
    .unwrap();
    assert_eq!(crashed.overall_verdict, Verdict::Invalid);
    assert!(
        crashed.candidates[0].pairs[0]
            .exclusion_reason
            .as_deref()
            .is_some_and(|r| r.contains("boom") && r.contains("Some(7)")),
        "{:?}",
        crashed.candidates[0].pairs[0].exclusion_reason
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "tests every batch invocation 1..4 in AB/BA order plus calibrated e2e"
)]
fn round2_b_every_invocation_in_batch_is_checked_for_sha256_and_validator() {
    let dir = temp_dir("batch-check");
    let good = make_script(&dir, "good.sh", "printf 'ok-payload\\n'");

    // Corrupt invocation 1, 2, 3, or 4 out of a 4-invocation batch in both AB and BA order.
    for corrupt_inv in 1..=4_u64 {
        let counter_file = dir.join(format!("cnt-{corrupt_inv}"));
        let flaky = make_script(
            &dir,
            &format!("flaky-{corrupt_inv}.sh"),
            &format!(
                "f=\"{}\"; n=0; [ -f \"$f\" ] && n=$(cat \"$f\"); n=$((n+1)); echo $n > \"$f\"; \
                 if [ \"$n\" -eq {corrupt_inv} ]; then printf 'WRONG\\n'; else printf 'ok-payload\\n'; fi",
                counter_file.display()
            ),
        );

        for order in ["AB", "BA"] {
            let _ = std::fs::remove_file(&counter_file);
            let good_exec = TargetExec::Direct(good.clone());
            let flaky_exec = TargetExec::Direct(flaky.clone());
            let base_m = measure_side(
                &good_exec,
                &ShellSpec::None,
                "baseline",
                4,
                &[],
                None,
                &[],
                &[],
                None,
                None,
                None,
                true,
                None,
            )
            .unwrap();
            let cand_m = measure_side(
                &flaky_exec,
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
                true,
                None,
            )
            .unwrap();
            assert_eq!(base_m.invocation_output_sha256.len(), 4);
            assert_eq!(cand_m.invocation_output_sha256.len(), 4);
            let (bad_inv, msg) = compare_batch_outputs("pair 1", 4, &base_m, &cand_m)
                .unwrap_or_else(|| panic!("corrupt inv {corrupt_inv} ({order}) must fail"));
            assert_eq!(bad_inv, corrupt_inv);
            assert!(
                msg.contains("pair 1") && msg.contains(&format!("invocation {corrupt_inv} of 4")),
                "unexpected message: {msg}"
            );

            // Same check with a custom --validator: later passing invocations cannot hide failure.
            let _ = std::fs::remove_file(&counter_file);
            let val_m = measure_side(
                &flaky_exec,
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
                Some("grep -qx 'ok-payload' \"$MICROSCOPE_BENCH_OUTPUT_FILE\""),
            )
            .unwrap();
            assert!(!val_m.succeeded());
            assert!(!val_m.check_ok);
            assert_eq!(val_m.failed_invocation, Some(corrupt_inv));
            assert!(
                val_m
                    .failure_detail
                    .as_deref()
                    .is_some_and(|d| d.contains(&format!("invocation {corrupt_inv} of 4"))),
                "unexpected detail: {:?}",
                val_m.failure_detail
            );
        }
    }

    // End-to-end with calibrated batch (work_count >= 2):
    // Use pure POSIX shell state (no extra `cat` subprocess), warm each script once to
    // clear macOS first-exec AMFI/dyld overhead, and target ~2.5x the warm 25ms
    // invocation time so calibration reliably finishes in 2 rounds with work_count in
    // 2..=4 (total calibration calls <= 5). With 6 pairs (>= 12 measured calls, >= 15
    // total calls), call #11 always lands inside a measured pair rather than calibration.
    let counter_e2e = dir.join("e2e-cnt");
    let base_e2e = make_script(
        &dir,
        "base-e2e.sh",
        // sleep-ok: workload (controlled 25ms duration for calibrated batch test)
        "sleep 0.025; printf 'ok-payload\\n'",
    );
    let cand_e2e = make_script(
        &dir,
        "cand-e2e.sh",
        &format!(
            // sleep-ok: workload (matches baseline duration so calibration finishes in <= 5 calls)
            "sleep 0.025; f=\"{}\"; n=0; [ -f \"$f\" ] && read -r n < \"$f\"; n=$((n+1)); echo $n > \"$f\"; \
             if [ \"$n\" -eq 11 ]; then printf 'WRONG\\n'; else printf 'ok-payload\\n'; fi",
            counter_e2e.display()
        ),
    );
    let warm_ms = probe_warm_wall_ms(&base_e2e)
        .max(probe_warm_wall_ms(&cand_e2e))
        .max(25);
    let target_ms = (warm_ms * 2 + 15).clamp(70, 250);
    let min_dur_arg = format!("{target_ms}ms");
    for order in ["AB,BA,AB,BA,AB,BA", "BA,AB,BA,AB,BA,AB"] {
        let _ = std::fs::remove_file(&counter_e2e);
        let rep = execute_bench(&parse_bench(&[
            "microscope",
            "--baseline",
            base_e2e.to_str().unwrap(),
            "--candidate",
            cand_e2e.to_str().unwrap(),
            "--warmup",
            "0",
            "--order",
            order,
            "--min-duration",
            &min_dur_arg,
            "--check-output",
            "--json",
        ]))
        .unwrap();
        assert!(
            rep.phase_failures.is_empty(),
            "calibration should succeed: {:?}",
            rep.phase_failures
        );
        assert!(
            rep.environment.work_count_per_pair_side >= 2,
            "expected calibrated batch >= 2, got {}",
            rep.environment.work_count_per_pair_side
        );
        assert_eq!(rep.overall_verdict, Verdict::Invalid);
        assert_eq!(rep.overall_verdict.exit_code(), 4);
        assert!(rep.winner.is_none());
        assert_eq!(rep.environment.workload_equivalence, "verification_failed");
        let bad_pair = rep.candidates[0]
            .pairs
            .iter()
            .find(|p| !p.usable)
            .expect("corrupted invocation must invalidate its pair");
        assert!(bad_pair.candidate.failed_invocation.is_some());
        assert!(
            bad_pair
                .exclusion_reason
                .as_deref()
                .is_some_and(|r| r.contains("pair ") && r.contains("invocation ")),
            "{:?}",
            bad_pair.exclusion_reason
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn round2_b_distinguishes_boundaries_order_empty_binary_and_large_stdout() {
    let dir = temp_dir("batch-boundaries");

    // 1. Distinguish ["ab", "c"] vs ["a", "bc"] (exact boundary preservation).
    let digest_left = microscope_engine::backend::sha256_hex(b"ab");
    let digest_right = microscope_engine::backend::sha256_hex(b"c");
    let alt_left = microscope_engine::backend::sha256_hex(b"a");
    let alt_right = microscope_engine::backend::sha256_hex(b"bc");

    let batch1 =
        framed_batch_sha256(&[(2, digest_left.clone()), (1, digest_right.clone())]).unwrap();
    let batch2 = framed_batch_sha256(&[(1, alt_left.clone()), (2, alt_right.clone())]).unwrap();
    let batch_rev =
        framed_batch_sha256(&[(1, digest_right.clone()), (2, digest_left.clone())]).unwrap();
    assert_ne!(batch1, batch2, "['ab','c'] must differ from ['a','bc']");
    assert_ne!(
        batch1, batch_rev,
        "order must matter: ['ab','c'] vs ['c','ab']"
    );

    let side_from = |out: Option<String>, invs: Vec<String>| SideMeasurement {
        wall_ns: 1000,
        cpu_ns: None,
        cycles: None,
        instructions: None,
        pmu_unavailable_reason: None,
        exit_code: Some(0),
        signal: None,
        timed_out: false,
        output_sha256: out,
        invocation_output_sha256: invs,
        failed_invocation: None,
        check_ok: true,
        failure_detail: None,
    };
    let s1 = side_from(
        Some(batch1),
        vec![digest_left.clone(), digest_right.clone()],
    );
    let s2 = side_from(Some(batch2), vec![alt_left, alt_right]);
    let s1_copy = side_from(
        framed_batch_sha256(&[(2, digest_left.clone()), (1, digest_right.clone())]),
        vec![digest_left, digest_right],
    );
    assert!(compare_batch_outputs("pair 1", 2, &s1, &s1_copy).is_none());
    let (bad_inv, _) = compare_batch_outputs("pair 1", 2, &s1, &s2).expect("must mismatch");
    assert_eq!(bad_inv, 1);

    // 2. Empty, binary (NUL bytes + non-UTF-8), and large (~256 KiB) stdout all serialize cleanly to JSON.
    let empty_sh = make_script(&dir, "empty.sh", "true");
    let binary_sh = make_script(
        &dir,
        "binary.sh",
        "printf '\\000\\377\\200\\001\\376binary\\000'",
    );
    let large_sh = make_script(
        &dir,
        "large.sh",
        "dd if=/dev/zero bs=4096 count=64 2>/dev/null",
    );

    for prog in [&empty_sh, &binary_sh, &large_sh] {
        let rep = execute_bench(&parse_bench(&[
            "microscope",
            "--baseline",
            prog.to_str().unwrap(),
            "--candidate",
            prog.to_str().unwrap(),
            "--warmup",
            "0",
            "--repeat",
            "2",
            "--check-output",
            "--json",
        ]))
        .unwrap();
        assert_eq!(rep.candidates[0].stats.invalid_pairs, 0);
        assert_eq!(
            rep.environment.workload_equivalence,
            "verified_by_stdout_sha256"
        );
        // Must serialize as valid JSON without corrupting the JSON stream.
        let json_text = serde_json::to_string_pretty(&rep).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json_text).unwrap();
        assert_eq!(parsed["schema_version"], 1);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn round2_c_multi_candidate_compares_winner_against_every_contender() {
    // Exact Round 2 C regression: [-86, -83] (-84), [-69, -66] (-67), [-91, -49] (-50).
    let make_trio = || {
        vec![
            synthetic_candidate(1, "cand-1", -84.0, Some((-86.0, -83.0)), Verdict::Faster),
            synthetic_candidate(2, "cand-2", -67.0, Some((-69.0, -66.0)), Verdict::Faster),
            synthetic_candidate(3, "cand-3", -50.0, Some((-91.0, -49.0)), Verdict::Faster),
        ]
    };

    let (verdict, winner, note) = summarize_overall(&make_trio());
    assert_eq!(verdict, Verdict::Faster);
    assert!(winner.is_none(), "wide contender overlaps leader");
    let note = note.expect("overlap note");
    assert!(
        note.contains("cand-1") && note.contains("cand-3"),
        "note should explain overlap with cand-3: {note}"
    );

    // All 6 permutations produce the same unset-winner decision.
    let perms = [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ];
    let base = make_trio();
    for perm in perms {
        let reordered: Vec<CandidateBenchReport> = perm
            .iter()
            .enumerate()
            .map(|(new_idx, &old_idx)| {
                let mut c = base[old_idx].clone();
                c.candidate_index = new_idx + 1;
                c
            })
            .collect();
        let (v, w, n) = summarize_overall(&reordered);
        assert_eq!(v, Verdict::Faster);
        assert!(w.is_none(), "perm {perm:?} must not name a winner");
        assert!(n.is_some());
    }

    // Touching bounds ([-86, -83] vs [-83, -70]): NOT strictly disjoint -> no winner.
    let touching = vec![
        synthetic_candidate(1, "cand-1", -84.0, Some((-86.0, -83.0)), Verdict::Faster),
        synthetic_candidate(2, "cand-2", -75.0, Some((-83.0, -70.0)), Verdict::Faster),
    ];
    let (_, touch_winner, _) = summarize_overall(&touching);
    assert!(
        touch_winner.is_none(),
        "touching bounds must not name a winner"
    );

    // Exact tie: no winner.
    let tied = vec![
        synthetic_candidate(1, "cand-1", -50.0, Some((-55.0, -45.0)), Verdict::Faster),
        synthetic_candidate(2, "cand-2", -50.0, Some((-55.0, -45.0)), Verdict::Faster),
    ];
    let (_, tie_winner, _) = summarize_overall(&tied);
    assert!(
        tie_winner.is_none(),
        "tied intervals must not name a winner"
    );

    // Moving third interval to [-55, -49]: cand-1 is strictly below both cand-2 and cand-3!
    let clear = [
        synthetic_candidate(1, "cand-1", -84.0, Some((-86.0, -83.0)), Verdict::Faster),
        synthetic_candidate(2, "cand-2", -67.0, Some((-69.0, -66.0)), Verdict::Faster),
        synthetic_candidate(3, "cand-3", -50.0, Some((-55.0, -49.0)), Verdict::Faster),
    ];
    for perm in perms {
        let reordered: Vec<CandidateBenchReport> = perm
            .iter()
            .enumerate()
            .map(|(new_idx, &old_idx)| {
                let mut c = clear[old_idx].clone();
                c.candidate_index = new_idx + 1;
                c
            })
            .collect();
        let (v, w, _) = summarize_overall(&reordered);
        assert_eq!(v, Verdict::Faster);
        assert_eq!(w.as_deref(), Some("cand-1"), "perm {perm:?}");
    }

    // Invalid contender still prevents any winner even when cand-1 is clearly faster.
    let with_invalid = vec![
        synthetic_candidate(1, "cand-1", -84.0, Some((-86.0, -83.0)), Verdict::Faster),
        synthetic_candidate(2, "cand-2", -10.0, Some((-12.0, -8.0)), Verdict::Invalid),
    ];
    let (v_inv, w_inv, _) = summarize_overall(&with_invalid);
    assert_eq!(v_inv, Verdict::Invalid);
    assert!(w_inv.is_none());
}

#[test]
fn bench_profile_explanation_ranks_absolute_own_cost_even_when_share_rises() {
    use microscope_data::capture::fixture::CaptureFixture;

    // Baseline: hot_fn = 20ms (20% of 100ms), other_fn = 80ms (80%).
    let mut base_cap = CaptureFixture::new();
    base_cap.setting("weight", "nanoseconds");
    base_cap.sample_stack(&["hot_fn"], 20_000_000);
    base_cap.sample_stack(&["other_fn"], 80_000_000);
    let mut base_bytes = Vec::new();
    microscope_data::capture::file::write(&base_cap.finish(), &mut base_bytes).unwrap();
    let base_prof = Profile::from_bytes(&base_bytes).unwrap().profile;

    // Candidate: hot_fn = 15ms (30% of 50ms — share rose, but absolute cost dropped 5ms!),
    // other_fn = 35ms (70%).
    let mut cand_cap = CaptureFixture::new();
    cand_cap.setting("weight", "nanoseconds");
    cand_cap.sample_stack(&["hot_fn"], 15_000_000);
    cand_cap.sample_stack(&["other_fn"], 35_000_000);
    let mut cand_bytes = Vec::new();
    microscope_data::capture::file::write(&cand_cap.finish(), &mut cand_bytes).unwrap();
    let cand_prof = Profile::from_bytes(&cand_bytes).unwrap().profile;

    let exp = explain_profile_diff(
        &base_prof,
        &cand_prof,
        Path::new("base.usprof"),
        Path::new("cand.usprof"),
        1,
    );
    let hot = exp
        .top_changes
        .iter()
        .find(|r| r.function == "hot_fn")
        .expect("hot_fn row");
    assert!((hot.before_own_ns - 20_000_000.0).abs() < 1e-6);
    assert!((hot.after_own_ns - 15_000_000.0).abs() < 1e-6);
    assert!((hot.delta_own_ns - (-5_000_000.0)).abs() < 1e-6);
    assert_eq!(hot.raw_before_own_ns, 20_000_000);
    assert_eq!(hot.raw_after_own_ns, 15_000_000);
    assert_eq!(hot.raw_delta_own_ns, -5_000_000);
    assert!((hot.share_before_pct - 20.0).abs() < 0.1);
    assert!((hot.share_after_pct - 30.0).abs() < 0.1);
    assert!(hot.sampled_estimate);
}

#[test]
fn round2_f_bench_large_work_preserves_sub_nanosecond_functions_in_explanation() {
    use microscope_data::capture::fixture::CaptureFixture;

    let mut base_cap = CaptureFixture::new();
    base_cap.setting("weight", "nanoseconds");
    base_cap.sample_stack(&["hot_memcmp"], 276_230_571);
    let mut base_bytes = Vec::new();
    microscope_data::capture::file::write(&base_cap.finish(), &mut base_bytes).unwrap();
    let base_prof = Profile::from_bytes(&base_bytes).unwrap().profile;

    let mut cand_cap = CaptureFixture::new();
    cand_cap.setting("weight", "nanoseconds");
    cand_cap.sample_stack(&["hot_memcmp"], 138_115_285);
    let mut cand_bytes = Vec::new();
    microscope_data::capture::file::write(&cand_cap.finish(), &mut cand_bytes).unwrap();
    let cand_prof = Profile::from_bytes(&cand_bytes).unwrap().profile;

    let exp = explain_profile_diff(
        &base_prof,
        &cand_prof,
        Path::new("base.usprof"),
        Path::new("cand.usprof"),
        1_000_000_000,
    );
    assert!(exp.available);
    assert_eq!(exp.unit, "nanoseconds per unit");
    let row = exp
        .top_changes
        .iter()
        .find(|r| r.function == "hot_memcmp")
        .expect("sub-nanosecond function must remain in explanation");
    assert_eq!(row.status, "changed");
    assert!((row.before_own_ns - 0.276_230_571).abs() < 1e-9);
    assert!((row.after_own_ns - 0.138_115_285).abs() < 1e-9);
    assert_eq!(row.raw_before_own_ns, 276_230_571);
    assert_eq!(row.raw_after_own_ns, 138_115_285);
    assert_eq!(super::report::fmt_ns(row.before_own_ns), "0.27623 ns");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers deterministic and live multi-build calibration"
)]
fn round2_e_calibration_uses_fastest_build_and_reports_cap_and_shortfall() {
    let ok_with_wall = |wall_ns: u64| SideMeasurement {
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

    // Deterministic case 1: baseline = 100ms, candidate = 40ms, target = 90ms.
    // Must calibrate to work_count = 3 (candidate reaches 120ms >= 90ms).
    let builds = vec![
        ("baseline".to_owned(), "./base".to_owned()),
        ("candidate-1".to_owned(), "./fast".to_owned()),
    ];
    let (work, summary) = calibrate_all_builds(
        90_000_000,
        MAX_CALIBRATION_WORK_COUNT,
        &builds,
        false,
        |w| {
            Ok(vec![
                ok_with_wall(100_000_000 * w),
                ok_with_wall(40_000_000 * w),
            ])
        },
    )
    .unwrap()
    .expect("calibration succeeds");
    assert_eq!(work, 3);
    assert!(!summary.capped);
    assert!(!summary.shortfall);
    assert_eq!(summary.builds.len(), 2);
    assert_eq!(summary.builds[0].achieved_wall_ns, 300_000_000);
    assert!(summary.builds[0].met_target);
    assert_eq!(summary.builds[1].achieved_wall_ns, 120_000_000);
    assert!(summary.builds[1].met_target);

    // Deterministic case 2: very fast candidate (50us) hits cap 1024 -> reports cap & shortfall.
    let (capped_work, capped_summary) = calibrate_all_builds(
        90_000_000,
        MAX_CALIBRATION_WORK_COUNT,
        &builds,
        false,
        |w| Ok(vec![ok_with_wall(1_000_000 * w), ok_with_wall(50_000 * w)]),
    )
    .unwrap()
    .expect("capped calibration still returns summary");
    assert_eq!(capped_work, MAX_CALIBRATION_WORK_COUNT);
    assert!(capped_summary.capped);
    assert!(capped_summary.shortfall);
    assert!(!capped_summary.builds[1].met_target);
    assert_eq!(
        capped_summary.builds[1].shortfall_ns,
        90_000_000 - 50_000 * MAX_CALIBRATION_WORK_COUNT
    );
    assert!(
        capped_summary
            .note
            .as_deref()
            .is_some_and(|n| n.contains("cap"))
    );

    // Live fast/slow pair: slow baseline already meets target at work=1,
    // while fast candidate forces multi-build calibration to raise work_count >= 2.
    // Give fast.sh a 15ms floor and warm both scripts once to clear macOS cold-start
    // latency so calibration reliably picks work_count in 2..=4 and finishes in <1s.
    let dir = temp_dir("cal-live");
    // sleep-ok: workload (controlled 15ms floor so warm work_count stays in 2..=4)
    let fast = make_script(&dir, "fast.sh", "sleep 0.015; printf 'ok\\n'");
    let fast_ms = probe_warm_wall_ms(&fast).max(15);
    let cal_target_ms = (fast_ms * 2 + 15).clamp(50, 250);
    let slow_ms = u32::try_from(cal_target_ms + 25).unwrap_or(275);
    let slow_secs = format!("{:.3}", f64::from(slow_ms) / 1000.0);
    let slow = make_script(
        &dir,
        "slow.sh",
        // sleep-ok: workload (controlled slow baseline exceeding cal_target_ms at work=1)
        &format!("sleep {slow_secs}; printf 'ok\\n'"),
    );
    let _ = probe_warm_wall_ms(&slow);
    let cal_target_arg = format!("{cal_target_ms}ms");
    let rep = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        slow.to_str().unwrap(),
        "--candidate",
        fast.to_str().unwrap(),
        "--warmup",
        "0",
        "--repeat",
        "1",
        "--min-duration",
        &cal_target_arg,
    ]))
    .unwrap();
    let cal = rep
        .environment
        .calibration
        .as_ref()
        .expect("calibration summary");
    assert!(
        cal.chosen_work_count >= 2,
        "expected work_count >= 2, got {}",
        cal.chosen_work_count
    );
    assert_eq!(cal.builds.len(), 2);
    assert!(cal.builds.iter().all(|b| b.met_target), "{cal:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn round2_e_warmup_and_calibration_failures_are_visible_and_prevent_success() {
    let dir = temp_dir("phase-failures");
    let good = make_script(&dir, "good.sh", "printf 'good\\n'");

    // 1. Warmup exit 12 on call #1 only, then succeeds on calls #2+.
    let cnt1 = dir.join("cnt-exit");
    let warmup_exit = make_script(
        &dir,
        "warmup-exit.sh",
        &format!(
            "f=\"{}\"; n=0; [ -f \"$f\" ] && n=$(cat \"$f\"); n=$((n+1)); echo $n > \"$f\"; \
             if [ \"$n\" -eq 1 ]; then echo fail-warmup >&2; exit 12; fi; printf 'good\\n'",
            cnt1.display()
        ),
    );
    let rep_exit = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        good.to_str().unwrap(),
        "--candidate",
        warmup_exit.to_str().unwrap(),
        "--warmup",
        "1",
        "--repeat",
        "6",
    ]))
    .unwrap();
    assert_eq!(rep_exit.overall_verdict, Verdict::Invalid);
    assert_eq!(rep_exit.overall_verdict.exit_code(), 4);
    let f = rep_exit.phase_failures.first().expect("warmup failure");
    assert_eq!(f.phase, "warmup");
    assert_eq!(f.build, "candidate-1");
    assert_eq!(f.exit_code, Some(12));
    assert_eq!(f.invocation, Some(1));
    let mut rendered = Vec::new();
    write_text(&rep_exit, &mut rendered).unwrap();
    let txt = String::from_utf8(rendered).unwrap();
    assert!(txt.contains("phase warmup") && txt.contains("candidate-1") && txt.contains("exit 12"));

    // 2. Warmup wrong stdout on call #1 with --check-output.
    let cnt2 = dir.join("cnt-out");
    let warmup_wrong = make_script(
        &dir,
        "warmup-wrong.sh",
        &format!(
            "f=\"{}\"; n=0; [ -f \"$f\" ] && n=$(cat \"$f\"); n=$((n+1)); echo $n > \"$f\"; \
             if [ \"$n\" -eq 1 ]; then printf 'WRONG\\n'; else printf 'good\\n'; fi",
            cnt2.display()
        ),
    );
    let rep_wrong = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        good.to_str().unwrap(),
        "--candidate",
        warmup_wrong.to_str().unwrap(),
        "--warmup",
        "1",
        "--repeat",
        "6",
        "--check-output",
    ]))
    .unwrap();
    assert_eq!(rep_wrong.overall_verdict, Verdict::Invalid);
    assert_eq!(rep_wrong.overall_verdict.exit_code(), 4);
    assert_eq!(
        rep_wrong.environment.workload_equivalence,
        "verification_failed"
    );
    assert_eq!(rep_wrong.phase_failures[0].phase, "warmup");
    assert_eq!(rep_wrong.phase_failures[0].build, "candidate-1");
    assert_eq!(rep_wrong.phase_failures[0].invocation, Some(1));

    // 3. Calibration timeout on candidate.
    // sleep-ok: workload (intentional hang caught by 30ms bench --timeout)
    let hang = make_script(&dir, "hang.sh", "sleep 2; printf 'good\\n'");
    let rep_cal_to = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        good.to_str().unwrap(),
        "--candidate",
        hang.to_str().unwrap(),
        "--warmup",
        "0",
        "--repeat",
        "2",
        "--min-duration",
        "10ms",
        "--timeout",
        "30ms",
    ]))
    .unwrap();
    assert_eq!(rep_cal_to.overall_verdict, Verdict::Invalid);
    assert_eq!(rep_cal_to.overall_verdict.exit_code(), 4);
    let f_cal = rep_cal_to
        .phase_failures
        .first()
        .expect("calibration failure");
    assert_eq!(f_cal.phase, "calibration");
    assert_eq!(f_cal.build, "candidate-1");
    assert!(f_cal.timed_out);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies 7th-execution profile failure preserves 6 timings plus timeout bounding"
)]
fn round2_e_seventh_execution_failing_in_profile_keeps_six_timings_and_marks_explanation_unavailable()
 {
    let dir = temp_dir("profile-7th-fail");
    // sleep-ok: workload (slower baseline so 6 pairs would otherwise be Faster)
    let base = make_script(&dir, "base.sh", "sleep 0.04; printf 'ok\\n'");
    let cnt = dir.join("cand-calls");
    let cand = make_script(
        &dir,
        "cand.sh",
        &format!(
            "f=\"{}\"; n=0; [ -f \"$f\" ] && n=$(cat \"$f\"); n=$((n+1)); echo $n > \"$f\"; \
             if [ \"$n\" -eq 7 ]; then echo 'profile-boom' >&2; exit 18; fi; printf 'ok\\n'",
            cnt.display()
        ),
    );
    let prof_dir = dir.join("profiles");

    let rep = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        base.to_str().unwrap(),
        "--candidate",
        cand.to_str().unwrap(),
        "--warmup",
        "0",
        "--repeat",
        "6",
        "--profile",
        "--profile-dir",
        prof_dir.to_str().unwrap(),
    ]))
    .unwrap();

    // All 6 measured pairs and timing statistics stay completely intact.
    let c = &rep.candidates[0];
    assert_eq!(c.pairs.len(), 6);
    assert_eq!(c.stats.usable_pairs, 6);
    assert_eq!(c.stats.invalid_pairs, 0);
    assert!(c.stats.paired_wall_pct_median.is_some());
    assert!(c.stats.paired_wall_pct_ci.is_some());

    // Never attribute a speedup to a failed workload.
    assert_eq!(c.stats.verdict, Verdict::Invalid);
    assert_eq!(rep.overall_verdict, Verdict::Invalid);
    assert_eq!(rep.overall_verdict.exit_code(), 4);

    // Follow-up explanation is explicitly unavailable with phase="profile" and exit_code=18
    // (or a profiler error if perf_event_open is restricted on this host).
    let exp = c
        .profile_explanation
        .as_ref()
        .expect("profile_explanation present");
    assert!(!exp.available);
    assert_eq!(exp.status, "unavailable");
    assert_eq!(exp.phase, "profile");
    let failure = exp.failure.as_ref().expect("profile failure details");
    assert_eq!(failure.phase, "profile");
    if failure.build == "candidate-1" && failure.exit_code.is_some() {
        assert_eq!(failure.exit_code, Some(18));
    }

    // Both text and JSON preserve the phase and status clearly.
    let json = serde_json::to_value(&rep).unwrap();
    assert_eq!(json["candidates"][0]["pairs"].as_array().unwrap().len(), 6);
    assert_eq!(
        json["candidates"][0]["profile_explanation"]["available"],
        false
    );
    assert_eq!(
        json["candidates"][0]["profile_explanation"]["status"],
        "unavailable"
    );
    assert_eq!(
        json["candidates"][0]["profile_explanation"]["phase"],
        "profile"
    );

    let mut rendered = Vec::new();
    write_text(&rep, &mut rendered).unwrap();
    let txt = String::from_utf8(rendered).unwrap();
    assert!(
        txt.contains("Follow-up profile diff   unavailable"),
        "{txt}"
    );
    assert!(txt.contains("phase: profile"), "{txt}");

    // Also verify `--timeout` bounds a hanging follow-up profiling invocation promptly.
    // sleep-ok: workload (intentional hang bounded by 150ms bench --timeout in profile phase)
    let prof_hang = make_script(&dir, "prof-hang.sh", "sleep 5; printf 'ok\\n'");
    let cnt_hang = dir.join("hang-calls");
    let cand_hang = make_script(
        &dir,
        "cand-hang.sh",
        &format!(
            "f=\"{}\"; n=0; [ -f \"$f\" ] && n=$(cat \"$f\"); n=$((n+1)); echo $n > \"$f\"; \
             if [ \"$n\" -ge 2 ]; then exec \"{}\"; fi; printf 'ok\\n'",
            cnt_hang.display(),
            prof_hang.display()
        ),
    );
    let started = std::time::Instant::now();
    let rep_to = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        base.to_str().unwrap(),
        "--candidate",
        cand_hang.to_str().unwrap(),
        "--warmup",
        "0",
        "--repeat",
        "1",
        "--timeout",
        "150ms",
        "--profile",
        "--profile-dir",
        dir.join("profiles-to").to_str().unwrap(),
    ]))
    .unwrap();
    assert!(
        started.elapsed() < std::time::Duration::from_secs(3),
        "profiling timeout must bound hanging child promptly, took {:?}",
        started.elapsed()
    );
    assert_eq!(rep_to.overall_verdict, Verdict::Invalid);
    assert_eq!(rep_to.candidates[0].pairs.len(), 1);
    assert!(
        !rep_to.candidates[0]
            .profile_explanation
            .as_ref()
            .expect("profile_explanation")
            .available
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "checks paths/args with spaces, exit code 2, help text, and live JSON schema key parity"
)]
fn round2_g_spaces_in_paths_and_args_bad_order_exits_2_and_schema_keys_match() {
    use microscope_data::capture::fixture::CaptureFixture;
    use microscope_engine::profiler::{Granularity, Query};

    let dir = temp_dir("spaces-and-cli");
    let spaced_dir = dir.join("dir with spaces");
    let prog = make_script(
        &spaced_dir,
        "my bench prog.sh",
        "printf 'argc=%d arg1=[%s] arg2=[%s]\\n' \"$#\" \"$1\" \"$2\"",
    );

    // 1. Paths and arguments containing spaces work directly without implicit shell evaluation.
    let rep = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        prog.to_str().unwrap(),
        "--candidate",
        prog.to_str().unwrap(),
        "--warmup",
        "0",
        "--repeat",
        "2",
        "--check-output",
        "--",
        "--flag",
        "hello world; echo INJECTED",
    ]))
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

    // 2. Malformed `--order AB,wrong` is rejected during CLI parsing (clap exit code 2)
    // before launching either program.
    let sentinel = dir.join("must-not-run");
    let trap = make_script(
        &dir,
        "trap.sh",
        &format!("touch \"{}\"", sentinel.display()),
    );
    let err = BenchWrap::try_parse_from([
        "microscope",
        "--baseline",
        trap.to_str().unwrap(),
        "--candidate",
        trap.to_str().unwrap(),
        "--order",
        "AB,wrong",
    ])
    .expect_err("invalid --order must fail CLI parsing");
    assert_eq!(err.exit_code(), 2);
    assert!(
        !sentinel.exists(),
        "must not launch either program on usage error"
    );

    // 3. Help text accurately describes direct executable paths (no "command string").
    let help = <BenchWrap as clap::CommandFactory>::command()
        .term_width(0)
        .render_long_help()
        .to_string();
    assert!(
        !help.contains("command string"),
        "help must not claim command string parsing:\n{help}"
    );
    assert!(help.contains("without shell evaluation"), "{help}");

    // 4. Schema/version key alignment across compact help, single profile, diff, and bench JSON.
    let help_doc = crate::cli::help::describe_with_depth(
        &crate::args::command(clap::ColorChoice::Never),
        Some(1),
    );
    assert_eq!(help_doc["schema_version"], 1);
    assert_eq!(help_doc["version"], microscope_engine::VERSION);
    assert_eq!(help_doc["build_id"], microscope_engine::BUILD_ID);

    let bench_doc = serde_json::to_value(&rep).unwrap();
    assert_eq!(bench_doc["schema_version"], 1);
    assert_eq!(bench_doc["reader_version"], microscope_engine::VERSION);
    assert_eq!(bench_doc["reader_build_id"], microscope_engine::BUILD_ID);

    // Single profile & diff JSON also expose reader_version/reader_build_id and
    // separate metadata.recorder_version/recorder_build_id.
    let mut cap = CaptureFixture::new();
    cap.setting("weight", "nanoseconds");
    cap.setting("recorder version", "0.9.9-rec");
    cap.setting("recorder build", "abc123rec");
    cap.sample_stack(&["work"], 10_000_000);
    let mut bytes = Vec::new();
    microscope_data::capture::file::write(&cap.finish(), &mut bytes).unwrap();
    let sample_profile = Profile::from_bytes(&bytes).unwrap().profile;
    let keys = sample_profile.keys(Granularity::Function);
    let query = Query::default();
    let opts = crate::cli::profile::json::JsonOptions {
        limit: 10,
        metric: None,
        event: None,
        base_event: None,
        exact_symbols: false,
        work: None,
        base_work: None,
        threads: None,
        current_run: None,
        base_run: None,
        current: crate::cli::profile::json::JsonSideMeta::default(),
        base: crate::cli::profile::json::JsonSideMeta::default(),
    };
    let mut single_buf = Vec::new();
    crate::cli::profile::json::write_report(
        &sample_profile,
        "prog",
        &keys,
        &query,
        None,
        opts,
        &mut single_buf,
    )
    .unwrap();
    let single_doc: serde_json::Value = serde_json::from_slice(&single_buf).unwrap();
    assert_eq!(single_doc["schema_version"], 1);
    assert_eq!(single_doc["reader_version"], microscope_engine::VERSION);
    assert_eq!(single_doc["reader_build_id"], microscope_engine::BUILD_ID);
    assert_eq!(single_doc["metadata"]["recorder_version"], "0.9.9-rec");
    assert_eq!(single_doc["metadata"]["recorder_build_id"], "abc123rec");

    let diff_opts = crate::cli::profile::json::JsonOptions {
        limit: 10,
        metric: None,
        event: None,
        base_event: None,
        exact_symbols: false,
        work: None,
        base_work: None,
        threads: None,
        current_run: None,
        base_run: None,
        current: crate::cli::profile::json::JsonSideMeta::default(),
        base: crate::cli::profile::json::JsonSideMeta::default(),
    };
    let mut diff_buf = Vec::new();
    crate::cli::profile::json::write_report(
        &sample_profile,
        "prog",
        &keys,
        &query,
        Some((&sample_profile, "base_prog", &keys, &query)),
        diff_opts,
        &mut diff_buf,
    )
    .unwrap();
    let diff_doc: serde_json::Value = serde_json::from_slice(&diff_buf).unwrap();
    assert_eq!(diff_doc["schema_version"], 1);
    assert_eq!(diff_doc["reader_version"], microscope_engine::VERSION);
    assert_eq!(diff_doc["reader_build_id"], microscope_engine::BUILD_ID);
    assert_eq!(diff_doc["metadata"]["recorder_version"], "0.9.9-rec");
    assert_eq!(diff_doc["metadata"]["recorder_build_id"], "abc123rec");
    assert_eq!(
        diff_doc["diff"]["base_metadata"]["recorder_version"],
        "0.9.9-rec"
    );
    assert_eq!(
        diff_doc["diff"]["base_metadata"]["recorder_build_id"],
        "abc123rec"
    );

    let schema_doc = std::fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/reference/json-schemas.md"),
    )
    .expect("read docs/reference/json-schemas.md");
    assert!(
        schema_doc.contains("\"version\""),
        "schema doc documents help version key"
    );
    assert!(
        schema_doc.contains("\"build_id\""),
        "schema doc documents help build_id key"
    );
    assert!(schema_doc.contains("\"reader_version\""));
    assert!(schema_doc.contains("\"reader_build_id\""));
    assert!(schema_doc.contains("\"recorder_version\""));
    assert!(schema_doc.contains("\"recorder_build_id\""));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bench_multi_candidate_declines_winner_on_overlapping_intervals_and_validator_works() {
    let dir = temp_dir("multi");
    let ok = make_script(&dir, "ok.sh", "printf '42\\n'");
    let bad = make_script(&dir, "bad.sh", "printf '99\\n'");

    // Multi-candidate self-comparison declines to name a winner.
    let multi = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        ok.to_str().unwrap(),
        "--candidate",
        ok.to_str().unwrap(),
        "--candidate",
        ok.to_str().unwrap(),
        "--warmup",
        "0",
        "--repeat",
        "6",
    ]))
    .unwrap();
    assert_eq!(multi.candidates.len(), 2);
    assert!(multi.winner.is_none());
    assert!(multi.winner_note.is_some());

    // Render text to verify write_text works cleanly.
    let mut rendered = Vec::new();
    write_text(&multi, &mut rendered).unwrap();
    let text = String::from_utf8(rendered).unwrap();
    assert!(text.contains("Multi-candidate summary:"));

    // Custom --validator catches incorrect output even when exit code is 0,
    // and marks workload_equivalence as verification_failed (no successful label survives).
    let validated = execute_bench(&parse_bench(&[
        "microscope",
        "--baseline",
        ok.to_str().unwrap(),
        "--candidate",
        bad.to_str().unwrap(),
        "--warmup",
        "0",
        "--repeat",
        "2",
        "--validator",
        "grep -qx 42 \"$MICROSCOPE_BENCH_OUTPUT_FILE\"",
    ]))
    .unwrap();
    assert_eq!(validated.overall_verdict, Verdict::Invalid);
    assert_eq!(
        validated.environment.workload_equivalence,
        "verification_failed"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "Phase 1 ergonomics end-to-end coverage"
)]
fn phase1_positional_names_shell_order_profile_export_and_styled() {
    let dir = temp_dir("phase1");
    let fast = make_script(&dir, "fast.sh", "printf 'arg=%s\\n' \"$*\"");
    // sleep-ok: workload (controlled 40ms slowdown for paired bench verdict test)
    let slow = make_script(&dir, "slow.sh", "sleep 0.04; printf 'arg=%s\\n' \"$*\"");
    let mode_script = make_script(
        &dir,
        "app.sh",
        // sleep-ok: workload (controlled 40ms slowdown when --mode=slow is passed via --shell)
        "if [ \"$1\" = \"--mode=slow\" ]; then sleep 0.04; fi; printf 'tail=%s\\n' \"$2\"",
    );

    // 1. Positional targets + -n/--name + -w/-r + shared args + -o + --export-markdown.
    let out_json = dir.join("out.json");
    let out_md = dir.join("out.md");
    let args = parse_bench(&[
        "microscope",
        fast.to_str().unwrap(),
        slow.to_str().unwrap(),
        "-n",
        "scalar",
        "-n",
        "avx2",
        "-w",
        "0",
        "-r",
        "6",
        "--check-output",
        "-o",
        out_json.to_str().unwrap(),
        "--export-markdown",
        out_md.to_str().unwrap(),
        "--",
        "--flag",
        "hello",
    ]);
    let report = execute_bench(&args).unwrap();
    assert_eq!(report.baseline.display(), "scalar");
    assert_eq!(report.candidates[0].candidate.display(), "avx2");
    assert_eq!(report.environment.shared_args, vec!["--flag", "hello"]);
    assert_eq!(report.overall_verdict, Verdict::Slower);

    // Verify styled ANSI rendering + plain rendering + CI bar + Markdown export.
    let mut ansi = Vec::new();
    let color_renderer = crate::present::terminal::Renderer::new(true);
    write_text_styled(&report, &color_renderer, &mut ansi).unwrap();
    let ansi_text = String::from_utf8(ansi).unwrap();
    assert!(
        ansi_text.contains("\x1b["),
        "expected ANSI escapes: {ansi_text}"
    );
    assert!(ansi_text.contains("scalar"));
    assert!(ansi_text.contains("avx2"));
    assert!(ansi_text.contains("Distribution"));

    let mut md = Vec::new();
    write_markdown(&report, &mut md).unwrap();
    let md_text = String::from_utf8(md).unwrap();
    assert!(md_text.contains("| Candidate | Paired Wall"));
    assert!(md_text.contains("`avx2`"));
    assert!(md_text.contains("Slower"));

    // Run through run_bench to verify -o and --export-markdown files are actually written.
    let exit_code = super::run_bench(&args, Some(crate::present::terminal::ColorChoice::Never));
    assert_eq!(
        exit_code,
        std::process::ExitCode::from(6),
        "Slower verdict exits with 6"
    );
    assert!(out_json.exists(), "-o should write JSON file");
    assert!(
        out_md.exists(),
        "--export-markdown should write Markdown file"
    );
    let json_val: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&out_json).unwrap()).unwrap();
    assert_eq!(json_val["baseline"]["display_name"], "scalar");
    assert_eq!(
        json_val["candidates"][0]["candidate"]["display_name"],
        "avx2"
    );
    assert!(
        std::fs::read_to_string(&out_md)
            .unwrap()
            .contains("| Candidate |")
    );

    // 2. Unified --order <FILE> replays the saved JSON order!
    let replayed = execute_bench(&parse_bench(&[
        "microscope",
        fast.to_str().unwrap(),
        slow.to_str().unwrap(),
        "-w",
        "0",
        "-r",
        "6",
        "--order",
        out_json.to_str().unwrap(),
    ]))
    .unwrap();
    let orig_orders: Vec<PairOrder> = report.candidates[0].pairs.iter().map(|p| p.order).collect();
    let replay_orders: Vec<PairOrder> = replayed.candidates[0]
        .pairs
        .iter()
        .map(|p| p.order)
        .collect();
    assert_eq!(orig_orders, replay_orders);

    // 3. Invalid inline --order (not a file, bad token) fails CLI parsing with exit code 2.
    let bad_err = BenchWrap::try_parse_from([
        "microscope",
        fast.to_str().unwrap(),
        slow.to_str().unwrap(),
        "-w",
        "0",
        "-r",
        "2",
        "--order",
        "AB,not-a-valid-order",
    ])
    .expect_err("invalid --order must fail CLI parsing");
    assert_eq!(bad_err.exit_code(), 2);

    // 4. --shell mode compares two invocations of one command with different flags + `--` args!
    let shell_report = execute_bench(&parse_bench(&[
        "microscope",
        "--shell",
        &format!("{} --mode=slow", mode_script.display()),
        &format!("{} --mode=fast", mode_script.display()),
        "-n",
        "slow-mode",
        "-n",
        "fast-mode",
        "-w",
        "0",
        "-r",
        "6",
        "--check-output",
        "--",
        "payload-42",
    ]))
    .unwrap();
    assert_eq!(shell_report.overall_verdict, Verdict::Faster);
    assert!(shell_report.environment.shell.is_some());
    assert_eq!(shell_report.baseline.display(), "slow-mode");
    assert_eq!(shell_report.candidates[0].candidate.display(), "fast-mode");

    // 5. Missing targets exits with code 2 (usage error).
    let missing = parse_bench(&["microscope", fast.to_str().unwrap()]);
    assert!(missing.resolve_targets().is_err());
    let code = super::run_bench(&missing, Some(crate::present::terminal::ColorChoice::Never));
    assert_eq!(code, std::process::ExitCode::from(2));

    // 6. Unified --profile=<DIR> parses cleanly without needing --profile-dir.
    let prof_dir = dir.join("custom-prof");
    let prof_args = parse_bench(&[
        "microscope",
        fast.to_str().unwrap(),
        slow.to_str().unwrap(),
        &format!("--profile={}", prof_dir.display()),
    ]);
    assert!(prof_args.profile_enabled());
    assert_eq!(prof_args.explicit_profile_dir(), Some(prof_dir));

    // 7. render_ci_bar produces a non-empty bounded visual bar.
    let ci = ConfidenceInterval {
        low_pct: -18.0,
        high_pct: -7.0,
        nominal_level: 0.95,
        achieved_coverage: 0.97,
        method: "exact_binomial_sign_test_95".to_owned(),
    };
    let bar = render_ci_bar(-12.5, &ci, 2.0);
    assert!(bar.contains('│') && bar.contains('◆') && bar.contains('[') && bar.contains(']'));

    let _ = std::fs::remove_dir_all(&dir);
}
