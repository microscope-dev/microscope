//! Regression tests for Round 2 items D (selected repetition population) and
//! F (consistent normalization, noise warnings, and fractional precision across
//! default, `--tree`, `--focus`, and `--json` views).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use clap::Parser as _;
use microscope_data::capture::fixture::CaptureFixture;
use microscope_engine::profiler::{Profile, RunMeta};

use super::super::terminal::ColorChoice;
use super::ReportArgs;

static SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(clap::Parser)]
struct ReportWrap {
    #[command(flatten)]
    args: ReportArgs,
}

fn parse_report(argv: &[&str]) -> ReportArgs {
    ReportWrap::try_parse_from(argv).expect("parse report").args
}

fn temp_dir(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "microscope-profile-r2-{tag}-{}-{id}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct RunSpec<'a> {
    fn_name: &'a str,
    weight_ns: u64,
    samples: u64,
    sampled_cpu_ns: u64,
    counted_cpu_ns: u64,
    cycles: Option<u64>,
    instructions: Option<u64>,
    cpus: Option<&'a str>,
}

fn build_multi_run_file(dir: &Path, name: &str, specs: &[RunSpec<'_>]) -> PathBuf {
    use microscope_data::capture::records::AccountKind;

    let mut profiles = Vec::with_capacity(specs.len());
    let mut metas = Vec::with_capacity(specs.len());
    for spec in specs {
        let mut cap = CaptureFixture::new();
        cap.setting("weight", "nanoseconds");
        cap.setting("source", "cpu-clock at 1000 Hz");
        if let Some(cpus) = spec.cpus {
            cap.setting("cpus", cpus);
        }
        if let Some(c) = spec.cycles {
            cap.setting("pmu cycles", &c.to_string());
        }
        if let Some(i) = spec.instructions {
            cap.setting("pmu instructions", &i.to_string());
        }
        cap.builder_mut()
            .count(AccountKind::Counted as u32, spec.counted_cpu_ns);
        cap.builder_mut()
            .count(AccountKind::SampledCpu as u32, spec.sampled_cpu_ns);
        // Distribute total weight across `samples` samples so sample counts match exactly.
        let per_sample = spec.weight_ns / spec.samples.max(1);
        let rem = spec.weight_ns % spec.samples.max(1);
        for s in 0..spec.samples.max(1) {
            let w = per_sample + u64::from(s == 0) * rem;
            cap.sample_stack(&[spec.fn_name, "main"], w);
        }
        let mut bytes = Vec::new();
        microscope_data::capture::file::write(&cap.finish(), &mut bytes).unwrap();
        let prof = Profile::from_bytes(&bytes).unwrap().profile;
        profiles.push(prof);
        metas.push(RunMeta {
            wall_ns: Some(spec.weight_ns),
            exit_code: Some(0),
            signal: None,
            interrupted: false,
        });
    }
    let pairs: Vec<(&Profile, RunMeta)> = profiles.iter().zip(metas).collect();
    let merged = Profile::merge_runs_with_meta(&pairs).unwrap();
    let path = dir.join(name);
    merged.write(&path).unwrap();
    path
}

fn render_text(cli_args: &[&str]) -> String {
    let parsed = parse_report(cli_args);
    let mut out = Vec::new();
    super::render::render_report(&parsed, ColorChoice::Never, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn render_json(argv: &[&str]) -> serde_json::Value {
    let text = render_text(argv);
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("invalid JSON ({e}):\n{text}"))
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers two-file selected iterations, instructions metric, one-sided/reversed selection, and missing counters"
)]
fn round2_d_selected_repetitions_use_single_run_population_and_counters() {
    let dir = temp_dir("selected-pop");
    // 2-run base: run 1 = 144.75 ms (800M insns), run 2 = 200 ms (1,200M insns).
    let base_2 = build_multi_run_file(
        &dir,
        "lean.usprof",
        &[
            RunSpec {
                fn_name: "hot_work",
                weight_ns: 144_750_000,
                samples: 145,
                sampled_cpu_ns: 144_750_000,
                counted_cpu_ns: 180_000_000,
                cycles: Some(400_000_000),
                instructions: Some(800_000_000),
                cpus: Some("2"),
            },
            RunSpec {
                fn_name: "hot_work",
                weight_ns: 200_000_000,
                samples: 200,
                sampled_cpu_ns: 200_000_000,
                counted_cpu_ns: 200_000_000,
                cycles: Some(600_000_000),
                instructions: Some(1_200_000_000),
                cpus: Some("2"),
            },
        ],
    );
    // 3-run current: run 1 = 125.87 ms (795M insns), runs 2 & 3 = 180 ms (1,000M insns each).
    let cur_3 = build_multi_run_file(
        &dir,
        "portable.usprof",
        &[
            RunSpec {
                fn_name: "hot_work",
                weight_ns: 125_870_000,
                samples: 126,
                sampled_cpu_ns: 125_870_000,
                counted_cpu_ns: 168_000_000,
                cycles: Some(350_000_000),
                instructions: Some(795_000_000),
                cpus: Some("2"),
            },
            RunSpec {
                fn_name: "hot_work",
                weight_ns: 180_000_000,
                samples: 180,
                sampled_cpu_ns: 180_000_000,
                counted_cpu_ns: 180_000_000,
                cycles: Some(500_000_000),
                instructions: Some(1_000_000_000),
                cpus: Some("2"),
            },
            RunSpec {
                fn_name: "hot_work",
                weight_ns: 180_000_000,
                samples: 180,
                sampled_cpu_ns: 180_000_000,
                counted_cpu_ns: 180_000_000,
                cycles: Some(500_000_000),
                instructions: Some(1_000_000_000),
                cpus: Some("2"),
            },
        ],
    );

    // 1. Compare run 1 from 2-run base vs run 1 from 3-run current -> ~-13.0% (NOT -42.0%!).
    let doc = render_json(&[
        "microscope",
        "--base",
        base_2.to_str().unwrap(),
        "--base-iteration",
        "1",
        "--iteration",
        "1",
        cur_3.to_str().unwrap(),
        "--json",
    ]);
    let cmp = &doc["diff"]["comparison"];
    assert_eq!(cmp["normalization"], "aggregate");
    assert_eq!(cmp["base_runs"], 1);
    assert_eq!(cmp["current_runs"], 1);
    assert_eq!(cmp["base_selected_iteration"], 1);
    assert_eq!(cmp["current_selected_iteration"], 1);
    assert_eq!(cmp["base_source_file_runs"], 2);
    assert_eq!(cmp["current_source_file_runs"], 3);
    let pct = cmp["normalized_pct_change"].as_f64().unwrap();
    assert!(
        (pct - (-13.043_177_89)).abs() < 0.05,
        "expected ~-13.04%, got {pct}"
    );
    // Coverage, samples, and counters match `--runs` row 1 (not whole-file totals).
    assert_eq!(doc["diff"]["base_metadata"]["samples"], 145);
    assert_eq!(doc["metadata"]["samples"], 126);
    assert_eq!(doc["diff"]["base_hardware_counters"]["cycles"], 400_000_000);
    assert_eq!(doc["hardware_counters"]["cycles"], 350_000_000);
    assert_eq!(
        doc["diff"]["base_hardware_counters"]["instructions"],
        800_000_000
    );
    assert_eq!(doc["hardware_counters"]["instructions"], 795_000_000);

    let txt = render_text(&[
        "microscope",
        "--base",
        base_2.to_str().unwrap(),
        "--base-iteration",
        "1",
        "--iteration",
        "1",
        cur_3.to_str().unwrap(),
    ]);
    assert!(txt.contains("-13.0%"), "{txt}");
    assert!(txt.contains("run 1 of 2 (1 observation)"), "{txt}");
    assert!(txt.contains("run 1 of 3 (1 observation)"), "{txt}");

    // 2. Compare run 1 vs run 1 with --metric instructions: 800M -> 795M (-0.6%, NOT -34.4%!).
    let insn_doc = render_json(&[
        "microscope",
        "--base",
        base_2.to_str().unwrap(),
        "--base-iteration",
        "1",
        "--iteration",
        "1",
        cur_3.to_str().unwrap(),
        "--metric",
        "instructions",
        "--json",
    ]);
    let insn_pct = insn_doc["diff"]["comparison"]["normalized_pct_change"]
        .as_f64()
        .unwrap();
    assert!(
        (insn_pct - (-0.625)).abs() < 0.05,
        "expected ~-0.625%, got {insn_pct}"
    );
    assert_eq!(insn_doc["diff"]["total_before"], 800_000_000);
    assert_eq!(insn_doc["diff"]["total_after"], 795_000_000);

    // 3. One side selected vs unselected other side (and reversed sides flip denominator).
    let one_sel = render_json(&[
        "microscope",
        "--base",
        base_2.to_str().unwrap(),
        "--base-iteration",
        "1",
        cur_3.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(one_sel["diff"]["comparison"]["normalization"], "per_run");
    assert_eq!(one_sel["diff"]["comparison"]["base_runs"], 1);
    assert_eq!(one_sel["diff"]["comparison"]["current_runs"], 3);
    assert!(
        (one_sel["diff"]["comparison"]["normalized_before"]
            .as_f64()
            .unwrap()
            - 144_750_000.0)
            .abs()
            < 1.0
    );
    let expected_cur_mean = (125_870_000.0 + 180_000_000.0 + 180_000_000.0) / 3.0;
    assert!(
        (one_sel["diff"]["comparison"]["normalized_after"]
            .as_f64()
            .unwrap()
            - expected_cur_mean)
            .abs()
            < 1.0
    );

    // Reverse sides: unselected 3-run base vs selected run 1 of 2-run current.
    let rev = render_json(&[
        "microscope",
        "--base",
        cur_3.to_str().unwrap(),
        "--iteration",
        "1",
        base_2.to_str().unwrap(),
        "--json",
    ]);
    assert_eq!(rev["diff"]["comparison"]["normalization"], "per_run");
    assert_eq!(rev["diff"]["comparison"]["base_runs"], 3);
    assert_eq!(rev["diff"]["comparison"]["current_runs"], 1);
    assert!(
        (rev["diff"]["comparison"]["normalized_before"]
            .as_f64()
            .unwrap()
            - expected_cur_mean)
            .abs()
            < 1.0
    );
    assert!(
        (rev["diff"]["comparison"]["normalized_after"]
            .as_f64()
            .unwrap()
            - 144_750_000.0)
            .abs()
            < 1.0
    );

    // 4. Missing counter on selected repetition must fail explicitly, never substitute whole-file PMU.
    let no_pmu_run = build_multi_run_file(
        &dir,
        "no-pmu-run1.usprof",
        &[
            RunSpec {
                fn_name: "hot_work",
                weight_ns: 100_000_000,
                samples: 100,
                sampled_cpu_ns: 100_000_000,
                counted_cpu_ns: 100_000_000,
                cycles: None,
                instructions: None,
                cpus: None,
            },
            RunSpec {
                fn_name: "hot_work",
                weight_ns: 100_000_000,
                samples: 100,
                sampled_cpu_ns: 100_000_000,
                counted_cpu_ns: 100_000_000,
                cycles: Some(500_000_000),
                instructions: Some(900_000_000),
                cpus: None,
            },
        ],
    );
    let mut err_buf = Vec::new();
    let err = super::render::render_report(
        &parse_report(&[
            "microscope",
            no_pmu_run.to_str().unwrap(),
            "--iteration",
            "1",
            "--metric",
            "instructions",
        ]),
        ColorChoice::Never,
        &mut err_buf,
    )
    .expect_err("missing per-run instructions must fail explicitly");
    let err_msg = err.to_string();
    assert!(
        err_msg.contains("repetition 1") && err_msg.contains("unavailable"),
        "unexpected error: {err_msg}"
    );
    let no_pmu_json = render_json(&[
        "microscope",
        no_pmu_run.to_str().unwrap(),
        "--iteration",
        "1",
        "--json",
    ]);
    assert!(no_pmu_json["hardware_counters"]["instructions"].is_null());
    assert!(
        no_pmu_json["hardware_counters"]["unavailable_reason"]
            .as_str()
            .is_some_and(|s| s.contains("repetition 1"))
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn round2_d_exact_1_1_10_weights_selecting_run_3_and_within_file_comparison() {
    let dir = temp_dir("weights-1-1-10");
    let file = build_multi_run_file(
        &dir,
        "skewed.usprof",
        &[
            RunSpec {
                fn_name: "work_a",
                weight_ns: 1_000_000_000,
                samples: 100,
                sampled_cpu_ns: 1_000_000_000,
                counted_cpu_ns: 1_000_000_000,
                cycles: None,
                instructions: None,
                cpus: None,
            },
            RunSpec {
                fn_name: "work_a",
                weight_ns: 1_000_000_000,
                samples: 100,
                sampled_cpu_ns: 1_000_000_000,
                counted_cpu_ns: 1_000_000_000,
                cycles: None,
                instructions: None,
                cpus: None,
            },
            RunSpec {
                fn_name: "work_a",
                weight_ns: 10_000_000_000,
                samples: 1000,
                sampled_cpu_ns: 10_000_000_000,
                counted_cpu_ns: 10_000_000_000,
                cycles: None,
                instructions: None,
                cpus: None,
            },
        ],
    );

    // Unfiltered view reports total 12 s, mean 4 s, median 1 s.
    let all_json = render_json(&["microscope", file.to_str().unwrap(), "--json"]);
    assert_eq!(all_json["runs"]["runs"], 3);
    assert_eq!(all_json["runs"]["total"], 12_000_000_000_u64);
    assert!((all_json["runs"]["mean"].as_f64().unwrap() - 4_000_000_000.0).abs() < 1.0);
    assert!((all_json["runs"]["median"].as_f64().unwrap() - 1_000_000_000.0).abs() < 1.0);
    assert!(all_json["runs"]["stddev"].as_f64().unwrap() > 0.0);

    // Selecting run 3 yields a single 10 s observation with mean 10 s and no estimated spread.
    let run3_json = render_json(&[
        "microscope",
        file.to_str().unwrap(),
        "--iteration",
        "3",
        "--json",
    ]);
    assert_eq!(run3_json["runs"]["runs"], 1);
    assert_eq!(run3_json["runs"]["selected_iteration"], 3);
    assert_eq!(run3_json["runs"]["source_file_runs"], 3);
    assert_eq!(run3_json["runs"]["total"], 10_000_000_000_u64);
    assert!((run3_json["runs"]["mean"].as_f64().unwrap() - 10_000_000_000.0).abs() < 1.0);
    assert!(run3_json["runs"]["stddev"].is_null());

    let run3_txt = render_text(&["microscope", file.to_str().unwrap(), "--iteration", "3"]);
    assert!(run3_txt.contains("run 3 of 3"), "{run3_txt}");
    assert!(run3_txt.contains("10.000 s"), "{run3_txt}");
    assert!(run3_txt.contains("no spread estimate"), "{run3_txt}");

    // Within-file comparison: --base-iteration 1 --iteration 3 -> 1.000 s -> 10.000 s (+900.0%).
    let within_json = render_json(&[
        "microscope",
        file.to_str().unwrap(),
        "--base-iteration",
        "1",
        "--iteration",
        "3",
        "--json",
    ]);
    assert_eq!(within_json["diff"]["comparison"]["base_runs"], 1);
    assert_eq!(within_json["diff"]["comparison"]["current_runs"], 1);
    assert_eq!(within_json["diff"]["total_before"], 1_000_000_000_u64);
    assert_eq!(within_json["diff"]["total_after"], 10_000_000_000_u64);
    assert!(
        (within_json["diff"]["comparison"]["normalized_pct_change"]
            .as_f64()
            .unwrap()
            - 900.0)
            .abs()
            < 1e-6
    );
    let fn_row = within_json["diff"]["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "work_a")
        .expect("work_a row");
    assert_eq!(fn_row["before_own"], 1_000_000_000_u64);
    assert_eq!(fn_row["after_own"], 10_000_000_000_u64);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "checks default, tree, focus, focus+tree, work-unit sub-nanosecond precision, and JSON parity"
)]
fn round2_f_consistent_denominators_warnings_and_fractional_precision_across_all_views() {
    let dir = temp_dir("views-and-precision");

    // 1. Default, --tree, and --focus all use the exact same per-run denominator,
    // compatibility findings, and noise warning (stating the evaluated quantity).
    let base_2 = build_multi_run_file(
        &dir,
        "base2.usprof",
        &[
            RunSpec {
                fn_name: "hot_fn",
                weight_ns: 3_000_000_000,
                samples: 300,
                sampled_cpu_ns: 3_000_000_000,
                counted_cpu_ns: 3_000_000_000,
                cycles: None,
                instructions: None,
                cpus: Some("0"),
            },
            RunSpec {
                fn_name: "hot_fn",
                weight_ns: 3_715_000_000,
                samples: 371,
                sampled_cpu_ns: 3_715_000_000,
                counted_cpu_ns: 3_715_000_000,
                cycles: None,
                instructions: None,
                cpus: Some("0"),
            },
        ],
    );
    let cur_3 = build_multi_run_file(
        &dir,
        "cur3.usprof",
        &[
            RunSpec {
                fn_name: "hot_fn",
                weight_ns: 2_900_000_000,
                samples: 290,
                sampled_cpu_ns: 2_900_000_000,
                counted_cpu_ns: 2_900_000_000,
                cycles: None,
                instructions: None,
                cpus: Some("1"),
            },
            RunSpec {
                fn_name: "hot_fn",
                weight_ns: 3_200_000_000,
                samples: 320,
                sampled_cpu_ns: 3_200_000_000,
                counted_cpu_ns: 3_200_000_000,
                cycles: None,
                instructions: None,
                cpus: Some("1"),
            },
            RunSpec {
                fn_name: "hot_fn",
                weight_ns: 3_526_000_000,
                samples: 352,
                sampled_cpu_ns: 3_526_000_000,
                counted_cpu_ns: 3_526_000_000,
                cycles: None,
                instructions: None,
                cpus: Some("1"),
            },
        ],
    );

    let default_txt = render_text(&[
        "microscope",
        "--base",
        base_2.to_str().unwrap(),
        cur_3.to_str().unwrap(),
    ]);
    let tree_txt = render_text(&[
        "microscope",
        "--base",
        base_2.to_str().unwrap(),
        "--tree",
        cur_3.to_str().unwrap(),
    ]);
    let focus_txt = render_text(&[
        "microscope",
        "--base",
        base_2.to_str().unwrap(),
        "--focus",
        "hot_fn",
        cur_3.to_str().unwrap(),
    ]);
    let focus_tree_txt = render_text(&[
        "microscope",
        "--base",
        base_2.to_str().unwrap(),
        "--focus",
        "hot_fn",
        "--tree",
        cur_3.to_str().unwrap(),
    ]);

    for (label, text) in [
        ("default", &default_txt),
        ("tree", &tree_txt),
        ("focus", &focus_txt),
        ("focus --tree", &focus_tree_txt),
    ] {
        assert!(
            text.contains("Per run (before: 2 runs, after: 3 runs):") && text.contains("-4.4%"),
            "{label} missing per-run -4.4%:\n{text}"
        );
        assert!(
            text.contains("Aggregate total:") && text.contains("+43.4%"),
            "{label} missing aggregate +43.4%:\n{text}"
        );
        assert!(
            text.contains("within run-to-run variance")
                && text.contains("evaluating per-run mean nanoseconds total"),
            "{label} missing noise warning with evaluated quantity:\n{text}"
        );
        assert!(
            text.contains("CPU affinity differs"),
            "{label} missing compatibility warning:\n{text}"
        );
    }

    // 2. Exact Round 2 F sub-nanosecond precision test:
    // 276,230,571 ns divided by 500,000,000 vs 1,000,000,000 -> 0.55246 ns vs 0.27623 ns (-50.0%).
    let mut single_cap = CaptureFixture::new();
    single_cap.setting("weight", "nanoseconds");
    single_cap.sample_stack(&["fast_memcmp", "main"], 276_230_571);
    let mut raw_bytes = Vec::new();
    microscope_data::capture::file::write(&single_cap.finish(), &mut raw_bytes).unwrap();
    let single_path = dir.join("single.usprof");
    std::fs::write(&single_path, &raw_bytes).unwrap();

    for extra in [&[][..], &["--tree"], &["--focus", "fast_memcmp"]] {
        let mut argv = vec![
            "microscope",
            "--base",
            single_path.to_str().unwrap(),
            "--base-work",
            "500000000",
            "--work",
            "1000000000",
            single_path.to_str().unwrap(),
        ];
        argv.extend_from_slice(extra);
        let txt = render_text(&argv);
        assert!(txt.contains("0.55246 ns"), "extra={extra:?}:\n{txt}");
        assert!(txt.contains("0.27623 ns"), "extra={extra:?}:\n{txt}");
        assert!(txt.contains("-50.0%"), "extra={extra:?}:\n{txt}");
        assert!(
            !txt.contains("gone"),
            "positive symbol must never become gone:\n{txt}"
        );
    }

    let work_json = render_json(&[
        "microscope",
        "--base",
        single_path.to_str().unwrap(),
        "--base-work",
        "500000000",
        "--work",
        "1000000000",
        single_path.to_str().unwrap(),
        "--json",
    ]);
    let cmp = &work_json["diff"]["comparison"];
    assert!((cmp["normalized_before"].as_f64().unwrap() - 0.552_461_142).abs() < 1e-9);
    assert!((cmp["normalized_after"].as_f64().unwrap() - 0.276_230_571).abs() < 1e-9);
    assert!((cmp["normalized_pct_change"].as_f64().unwrap() - (-50.0)).abs() < 1e-9);
    assert_eq!(cmp["aggregate_before"], 276_230_571_u64);
    assert_eq!(cmp["aggregate_after"], 276_230_571_u64);

    let fn_row = work_json["diff"]["functions"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["name"] == "fast_memcmp")
        .expect("fast_memcmp must stay present in JSON");
    assert_eq!(fn_row["status"], "changed");
    assert_eq!(fn_row["before_own"], 276_230_571_u64);
    assert_eq!(fn_row["after_own"], 276_230_571_u64);
    assert!((fn_row["normalized_before_own"].as_f64().unwrap() - 0.552_461_142).abs() < 1e-9);
    assert!((fn_row["normalized_after_own"].as_f64().unwrap() - 0.276_230_571).abs() < 1e-9);
    assert!((fn_row["pct_change"].as_f64().unwrap() - (-50.0)).abs() < 1e-9);
    assert!((fn_row["share_before_pct"].as_f64().unwrap() - 100.0).abs() < 1e-6);
    assert!((fn_row["share_after_pct"].as_f64().unwrap() - 100.0).abs() < 1e-6);

    // 3. Sub-millisecond values like 307 ns and 271 ns never collapse to "0.000 s".
    assert_eq!(
        super::report::format_weight(307, "nanoseconds", false),
        "307 ns"
    );
    assert_eq!(
        super::report::format_weight(271, "nanoseconds", false),
        "271 ns"
    );
    assert_eq!(
        super::report::format_weight_f64(0.552_461_142, "nanoseconds", false),
        "0.55246 ns"
    );
    assert_eq!(
        super::report::format_weight_f64(0.276_230_571, "nanoseconds", false),
        "0.27623 ns"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
