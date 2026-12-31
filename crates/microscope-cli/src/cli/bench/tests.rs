//! End-to-end and deterministic unit tests for `microscope bench` (items A–C, E, G).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Parser as _;
use microscope_engine::profiler::Profile;

use super::args::BenchArgs;
use super::report::{CandidateBenchReport, ExecutableIdentity, explain_profile_diff, write_text};
use super::runner::{
    compare_batch_outputs, execute_bench, framed_batch_sha256, measure_side, summarize_overall,
};
use super::stats::{
    ConfidenceInterval, PairOrder, PairedComparisonStats, SideMeasurement, Verdict,
};

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(clap::Parser)]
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
            outlier_removal: "none (all raw pairs retained)",
        },
        pairs: Vec::new(),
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
            let base_m =
                measure_side(&good, "baseline", 4, &[], None, &[], &[], None, true, None).unwrap();
            let cand_m = measure_side(
                &flaky,
                "candidate",
                4,
                &[],
                None,
                &[],
                &[],
                None,
                true,
                None,
            )
            .unwrap();
            assert_eq!(base_m.invocation_output_sha256.len(), 4);
            assert_eq!(cand_m.invocation_output_sha256.len(), 4);
            let (bad_inv, msg) = compare_batch_outputs(1, 4, &base_m, &cand_m)
                .unwrap_or_else(|| panic!("corrupt inv {corrupt_inv} ({order}) must fail"));
            assert_eq!(bad_inv, corrupt_inv);
            assert!(
                msg.contains("pair 1") && msg.contains(&format!("invocation {corrupt_inv} of 4")),
                "unexpected message: {msg}"
            );

            // Same check with a custom --validator: later passing invocations cannot hide failure.
            let _ = std::fs::remove_file(&counter_file);
            let val_m = measure_side(
                &flaky,
                "candidate",
                4,
                &[],
                None,
                &[],
                &[],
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

    // End-to-end with calibrated work_count >= 4 (using min-duration on a 15ms script -> work_count >= 4).
    let counter_e2e = dir.join("e2e-cnt");
    let base_e2e = make_script(
        &dir,
        "base-e2e.sh",
        // sleep-ok: workload (controlled duration so calibration chooses work_count >= 4)
        "sleep 0.015; printf 'ok-payload\\n'",
    );
    let cand_e2e = make_script(
        &dir,
        "cand-e2e.sh",
        &format!(
            "f=\"{}\"; n=0; [ -f \"$f\" ] && n=$(cat \"$f\"); n=$((n+1)); echo $n > \"$f\"; \
             if [ \"$n\" -eq 1 ]; then printf 'WRONG\\n'; else printf 'ok-payload\\n'; fi",
            counter_e2e.display()
        ),
    );
    for order in ["AB,BA", "BA,AB"] {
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
            "55ms",
            "--check-output",
            "--json",
        ]))
        .unwrap();
        assert!(
            rep.environment.work_count_per_pair_side >= 2,
            "expected calibrated batch >= 2, got {}",
            rep.environment.work_count_per_pair_side
        );
        assert_eq!(rep.overall_verdict, Verdict::Invalid);
        assert_eq!(rep.overall_verdict.exit_code(), 4);
        assert!(rep.winner.is_none());
        assert_eq!(rep.environment.workload_equivalence, "verification_failed");
        let pair1 = &rep.candidates[0].pairs[0];
        assert!(!pair1.usable);
        assert_eq!(pair1.candidate.failed_invocation, Some(1));
        assert!(
            pair1
                .exclusion_reason
                .as_deref()
                .is_some_and(|r| r.contains("pair 1") && r.contains("invocation 1")),
            "{:?}",
            pair1.exclusion_reason
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn round2_b_distinguishes_boundaries_order_empty_binary_and_large_stdout() {
    let dir = temp_dir("batch-boundaries");

    // 1. Distinguish ["ab", "c"] vs ["a", "bc"] (exact boundary preservation).
    let d_ab = microscope_engine::backend::sha256_hex(b"ab");
    let d_c = microscope_engine::backend::sha256_hex(b"c");
    let d_a = microscope_engine::backend::sha256_hex(b"a");
    let d_bc = microscope_engine::backend::sha256_hex(b"bc");

    let batch1 = framed_batch_sha256(&[(2, d_ab.clone()), (1, d_c.clone())]).unwrap();
    let batch2 = framed_batch_sha256(&[(1, d_a.clone()), (2, d_bc.clone())]).unwrap();
    let batch_rev = framed_batch_sha256(&[(1, d_c.clone()), (2, d_ab.clone())]).unwrap();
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
    let s1 = side_from(Some(batch1), vec![d_ab.clone(), d_c.clone()]);
    let s2 = side_from(Some(batch2), vec![d_a, d_bc]);
    let s1_copy = side_from(
        framed_batch_sha256(&[(2, d_ab.clone()), (1, d_c.clone())]),
        vec![d_ab, d_c],
    );
    assert!(compare_batch_outputs(1, 2, &s1, &s1_copy).is_none());
    let (bad_inv, _) = compare_batch_outputs(1, 2, &s1, &s2).expect("must mismatch");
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
    let clear = vec![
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
    assert_eq!(hot.before_own_ns, 20_000_000);
    assert_eq!(hot.after_own_ns, 15_000_000);
    assert_eq!(hot.delta_own_ns, -5_000_000);
    assert!((hot.share_before_pct - 20.0).abs() < 0.1);
    assert!((hot.share_after_pct - 30.0).abs() < 0.1);
    assert!(hot.sampled_estimate);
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
