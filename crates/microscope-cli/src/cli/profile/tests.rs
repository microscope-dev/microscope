use std::path::PathBuf;
use std::time::Duration;

use clap::Parser as _;
use microscope_data::capture::builder::LineInput;
use microscope_data::capture::fixture::CaptureFixture;
use microscope_data::capture::records::{
    AccountKind, CallOutcome, FrameKind, NONE, Syscall, SyscallStat, Truncation, Zone,
};
use microscope_data::model::{CodeRole, Pid, Tid, role_number};
use microscope_engine::profiler::{Profile, ProfileEvent, pmu_keys};
use microscope_engine::syscalls::{Abi, SyscallId};

#[derive(clap::Parser)]
struct ReportWrapper {
    #[command(flatten)]
    args: super::ReportArgs,
}

#[derive(clap::Parser)]
struct RecordWrapper {
    #[command(flatten)]
    args: super::RecordArgs,
}

fn to_profile(cap: CaptureFixture) -> Profile {
    let mut bytes = Vec::new();
    microscope_data::capture::file::write(&cap.finish(), &mut bytes).unwrap();
    Profile::from_bytes(&bytes).unwrap().profile
}

fn write_profile_file(cap: CaptureFixture, dir: &std::path::Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    let mut raw = Vec::new();
    microscope_data::capture::file::write(&cap.finish(), &mut raw).unwrap();
    std::fs::write(&path, raw).unwrap();
    path
}

fn parse_report(argv: &[&str]) -> super::ReportArgs {
    ReportWrapper::try_parse_from(argv)
        .expect("parse report args")
        .args
}

fn render_ordinary(profile: &Profile, extra: &[&str]) -> String {
    let args = parse_report(&[&["microscope", "a.usprof"], extra].concat());
    let mut out = Vec::new();
    super::render::ordinary_report(profile, &args, &mut out).unwrap();
    String::from_utf8(out).unwrap()
}

fn make_syscall(
    thread: u32,
    stack: u32,
    name: &str,
    entered: i64,
    duration: i64,
    ret: i64,
) -> Syscall {
    let id = SyscallId::named(Abi::X86_64, name).expect(name);
    Syscall {
        entered,
        exited: entered + duration,
        ret,
        args: [3, 0, ret.max(0).cast_unsigned(), 0, 0, 0],
        thread,
        captures: 0,
        captures_len: 0,
        stack,
        number: id.number,
        abi: id.abi as u8,
        outcome: CallOutcome::Returned as u8,
        flags: 0,
    }
}

fn make_syscall_stat(
    process: u32,
    thread: u32,
    name: &str,
    calls: u64,
    errors: u64,
    total_ns: u64,
) -> SyscallStat {
    let id = SyscallId::named(Abi::X86_64, name).expect(name);
    SyscallStat {
        calls,
        errors,
        timed: calls,
        total_ns,
        min_ns: 1_000,
        max_ns: 10_000,
        bytes: 0,
        log2_ns: [0; 40],
        process,
        thread,
        errnos: 0,
        errno_count: 0,
        number: id.number,
        abi: id.abi as u8,
    }
}

#[test]
fn parsers_and_helpers_validate_durations_env_program_ring_and_debug_dirs() {
    for (text, secs) in [
        ("250ms", 0.25),
        ("1.5", 1.5),
        ("2m", 120.0),
        ("7d", 604_800.0),
        ("10us", 1e-5),
        ("40ns", 4e-8),
    ] {
        assert_eq!(
            super::duration(text),
            Ok(Duration::from_secs_f64(secs)),
            "{text}"
        );
    }
    for bad in ["soon", "5x", "", "ms", "-1s"] {
        assert!(super::duration(bad).is_err(), "{bad}");
    }
    assert!(super::positive_duration("0s").is_err() && super::positive_duration("1ms").is_ok());

    for (raw, k, v) in [
        ("FOO=bar", "FOO", "bar"),
        ("FLAGS=a=1,b=2", "FLAGS", "a=1,b=2"),
        ("EMPTY=", "EMPTY", ""),
    ] {
        let parsed: super::EnvVar = raw.parse().unwrap();
        assert_eq!(parsed.key, k);
        assert_eq!(parsed.value, v);
    }
    for bad in ["NOEQUALS", "=missing", "", "BAD\0=1", "OK=bad\0"] {
        assert!(bad.parse::<super::EnvVar>().is_err(), "{bad:?}");
    }

    let base = Profile::of_stacks("nanoseconds", &[]);
    assert_eq!(super::display_program(&base), "the program");
    assert_eq!(
        super::display_program(&base.with_settings(&[("program", "target/out/ops_bench-123")])),
        "ops_bench-123"
    );
    assert_eq!(
        super::display_program(
            &base.with_settings(&[("program", "/usr/bin/env"), ("executed", "ops_bench")])
        ),
        "ops_bench"
    );
    assert!(!super::should_show_ring_warning(&base.with_settings(&[
        ("ring pages", "128"),
        ("ring warning", "shrank")
    ])));
    assert!(super::should_show_ring_warning(&base.with_settings(&[
        ("ring pages", "32"),
        ("ring warning", "shrank")
    ])));

    let parsed = RecordWrapper::try_parse_from([
        "microscope",
        "--debug-dir",
        "/cli/a",
        "--debug-dir",
        "/cli/b",
        "--debuginfod",
        "--",
        "true",
    ])
    .unwrap()
    .args;
    let cfg = crate::cli::config::DebugInfo {
        directories: vec![PathBuf::from("/cfg/c")],
        debuginfod: false,
        jobs: None,
    };
    let merged = super::debug_file_options(&parsed.debug_files, &cfg);
    assert_eq!(
        merged.directories,
        vec![
            PathBuf::from("/cli/a"),
            PathBuf::from("/cli/b"),
            PathBuf::from("/cfg/c")
        ]
    );
    assert!(merged.debuginfod);
}

#[test]
fn stack_copy_hint_and_repeat_early_stop_note_tables() {
    use microscope_engine::profiler::{DEV_STACK_COPY, MOST_STACK_COPY};
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    assert_eq!(super::stack_copy_hint(0, 512), None);
    assert!(
        super::stack_copy_hint(1, 4096)
            .unwrap()
            .contains("record.stack-bytes=8192")
    );
    assert!(
        super::stack_copy_hint(3, 32_768)
            .unwrap()
            .contains("record.stack-bytes=63488")
    );
    for max_bytes in [DEV_STACK_COPY, MOST_STACK_COPY] {
        let hint = super::stack_copy_hint(2, max_bytes).unwrap();
        assert!(!hint.contains("stack-bytes") && hint.contains("-C force-frame-pointers=yes"));
    }

    let exited = |code: i32| ExitStatus::from_raw(code << 8);
    let signaled = |sig: i32| ExitStatus::from_raw(sig);
    for (repeat, ran, elapsed_ms, status, expected) in [
        (
            Some(super::Repeat::Times(5)),
            1,
            20,
            exited(1),
            Some("stopped after 1 of 5 runs: program exited with code 1"),
        ),
        (
            Some(super::Repeat::Times(3)),
            1,
            15,
            signaled(9),
            Some("stopped after 1 of 3 runs: program killed by signal 9 (SIGKILL)"),
        ),
        (
            Some(super::Repeat::For(Duration::from_secs(5))),
            2,
            250,
            signaled(15),
            Some(
                "stopped after 2 runs (0.250 s of 5.000 s): program killed by signal 15 (SIGTERM)",
            ),
        ),
        (
            Some(super::Repeat::For(Duration::from_secs(5))),
            2,
            250,
            exited(2),
            Some("stopped after 2 runs (0.250 s of 5.000 s): program exited with code 2"),
        ),
        (Some(super::Repeat::Times(5)), 5, 100, exited(1), None),
        (Some(super::Repeat::Times(5)), 1, 20, exited(0), None),
        (
            Some(super::Repeat::For(Duration::from_secs(1))),
            2,
            2000,
            exited(2),
            None,
        ),
        (None, 1, 10, exited(1), None),
    ] {
        assert_eq!(
            super::repeat_early_stop_note(repeat, ran, Duration::from_millis(elapsed_ms), status)
                .as_deref(),
            expected
        );
    }
}

#[test]
fn record_and_report_arg_parsing_for_events_and_exact_symbols() {
    let parse = |argv: &[&str]| RecordWrapper::try_parse_from(argv).unwrap().args;
    for (argv, expected_events, explicit) in [
        (
            &["microscope", "--event", "topdown", "--", "true"][..],
            vec![ProfileEvent::Cycles],
            false,
        ),
        (
            &["microscope", "--event", "cpu-clock,topdown", "--", "true"],
            vec![ProfileEvent::CpuClock],
            true,
        ),
        (
            &["microscope", "--event", "cycles,topdown", "--", "true"],
            vec![ProfileEvent::Cycles],
            true,
        ),
        (
            &["microscope", "--event", "r0224,cycles", "--", "true"],
            vec![ProfileEvent::Raw(0x224), ProfileEvent::Cycles],
            true,
        ),
        (&["microscope", "--", "true"], vec![], false),
    ] {
        let a = parse(argv);
        assert_eq!(
            (a.sampled_events(), a.has_explicit_sampled_event()),
            (expected_events, explicit),
            "{argv:?}"
        );
    }
    assert!(
        RecordWrapper::try_parse_from(["microscope", "--event", "rxyz", "--", "true"]).is_err()
    );

    for flag in ["--exact-symbols", "--no-normalize-symbols"] {
        assert!(parse_report(&["microscope", "a.usprof", flag]).exact_symbols);
    }
}

#[test]
fn syscall_overhead_lost_records_and_zero_samples_notes() {
    let mut cap = CaptureFixture::new();
    cap.setting("syscalls", "calls");
    cap.builder_mut()
        .count(AccountKind::SyscallsOverflowed as u32, 13_900_000);
    let mut out = Vec::new();
    super::syscall_overhead_note(&to_profile(cap), &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("13,900,000") && text.contains("--syscalls counts"),
        "{text}"
    );

    let quiet = Profile::of_stacks("nanoseconds", &[]).with_settings(&[("syscalls", "counts")]);
    let mut q_out = Vec::new();
    super::syscall_overhead_note(&quiet, &mut q_out).unwrap();
    assert!(q_out.is_empty());

    let lost_case = |unsymbolized: usize, off_cpu: bool, dropped: u64| {
        let mut cap = CaptureFixture::new();
        if off_cpu {
            cap.setting("off-CPU", "on");
        }
        cap.frame("main", Some("main.go"), 1);
        cap.builder_mut().frame(FrameKind::Truncated, NONE, 0, 0);
        for i in 0..unsymbolized {
            cap.builder_mut()
                .frame(FrameKind::Native, NONE, 0x2000 + i as u64, 0);
        }
        super::lost_records_note(&to_profile(cap), dropped)
    };
    assert!(
        lost_case(0, false, 42).contains("42 records")
            && lost_case(0, false, 42).contains("all frames were symbolized")
    );
    assert!(
        lost_case(0, true, 1).contains("1 record")
            && lost_case(0, true, 1).contains("off-CPU totals may be low")
    );
    assert!(lost_case(2, false, 100).contains("2 frames left unsymbolized"));

    let zero_case = |settings: &[(&str, &str)], counted: u64, samples: u32| {
        let mut cap = CaptureFixture::new();
        for &(k, v) in settings {
            cap.setting(k, v);
        }
        if counted > 0 {
            cap.builder_mut()
                .count(AccountKind::Counted as u32, counted);
        }
        let thread = cap.default_thread();
        for t in 0..samples {
            cap.sample(thread, i64::from(t), 100_000, NONE);
        }
        super::zero_samples_warning(&to_profile(cap))
    };
    let affinity = zero_case(&[(pmu_keys::CYCLES, "50000000")], 0, 0).expect("warn");
    assert!(affinity.contains("CPU affinity") && affinity.contains("taskset"));
    assert!(zero_case(&[], 5_000_000, 0).is_some());
    assert!(zero_case(&[(pmu_keys::INSTRUCTIONS, "1000")], 0, 0).is_some());
    assert!(zero_case(&[(pmu_keys::TASK_CLOCK_NS, "25000000")], 0, 0).is_some());
    for (settings, counted, samples) in [
        (&[(pmu_keys::TASK_CLOCK_NS, "0")][..], 0, 0),
        (&[], 0, 0),
        (&[(pmu_keys::CYCLES, "50000000")], 5_000_000, 1),
        (
            &[(pmu_keys::CYCLES, "50000000"), ("sampled share", "0")],
            0,
            0,
        ),
        (&[("weight", "executions")], 10, 0),
        (&[("weight", "page faults")], 10, 0),
    ] {
        assert_eq!(zero_case(settings, counted, samples), None, "{settings:?}");
    }
}

#[test]
fn report_pprof_writes_decodable_gzip_protobuf() {
    let mut cap = CaptureFixture::new();
    cap.sample_stack(&["work"], 1_000_000);
    let dir =
        std::env::temp_dir().join(format!("microscope-pprof-cli-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = write_profile_file(cap, &dir, "in.usprof");
    let output = dir.join("out.pb.gz");

    let parsed = crate::args::Args::try_parse_from([
        "microscope",
        "profile",
        "--pprof",
        output.to_str().unwrap(),
        input.to_str().unwrap(),
    ])
    .unwrap();
    let crate::args::Tool::Profile(profile_args) = parsed.tool else {
        panic!("expected profile")
    };
    let mut stdout = Vec::new();
    super::report(
        &profile_args.report,
        crate::cli::terminal::ColorChoice::Never,
        &mut stdout,
    )
    .unwrap();
    assert!(stdout.is_empty());

    let pprof =
        microscope_data::capture::pprof::decode_gz(&std::fs::read(&output).unwrap()).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(
        (pprof.sample.len(), pprof.sample[0].value.as_slice()),
        (1, &[1_i64, 1_000_000][..])
    );
    assert!(pprof.string_table.iter().any(|s| s == "work"));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "consolidated PMU summary, header, counter, and coverage assertions"
)]
fn pmu_summary_headers_coverage_and_starved_counters() {
    // 1. TopDown L1+L2 summary, diff, filtered "(all processes)" tag, and L1-only omission.
    let base = Profile::of_stacks("cycles", &[]).with_settings(&[
        (pmu_keys::TOPDOWN_RETIRING, "29.10"),
        (pmu_keys::TOPDOWN_BAD_SPECULATION, "2.50"),
        (pmu_keys::TOPDOWN_FRONTEND_BOUND, "4.60"),
        (pmu_keys::TOPDOWN_BACKEND_BOUND, "63.80"),
        (pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND, "49.20"),
        (pmu_keys::TOPDOWN_BACKEND_CPU_BOUND, "14.60"),
        (pmu_keys::CYCLES, "1000"),
        (pmu_keys::BRANCH_MISSES, "10"),
    ]);
    let after = Profile::of_stacks("cycles", &[]).with_settings(&[
        (pmu_keys::TOPDOWN_RETIRING, "40.00"),
        (pmu_keys::TOPDOWN_BAD_SPECULATION, "2.00"),
        (pmu_keys::TOPDOWN_FRONTEND_BOUND, "5.00"),
        (pmu_keys::TOPDOWN_BACKEND_BOUND, "53.00"),
        (pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND, "35.00"),
        (pmu_keys::TOPDOWN_BACKEND_CPU_BOUND, "18.00"),
        (pmu_keys::CYCLES, "800"),
        (pmu_keys::BRANCH_MISSES, "10"),
    ]);
    let mut buf = Vec::new();
    super::pmu_summary(&base, "cycles", false, &mut buf).unwrap();
    let single = String::from_utf8(buf).unwrap();
    assert!(single.contains("Memory 49.2%, Core 14.6%"), "{single}");

    let mut diff_buf = Vec::new();
    super::pmu_diff_summary(&base, &after, None, true, true, &mut diff_buf).unwrap();
    let diff = String::from_utf8(diff_buf).unwrap();
    assert!(diff.contains("Backend 63.8% → 53.0% (Memory 49.2% → 35.0%, Core 14.6% → 18.0%)"));
    assert!(diff.contains("TopDown L1 (all processes):"));

    let l1_only = Profile::of_stacks("cycles", &[]).with_settings(&[
        (pmu_keys::TOPDOWN_RETIRING, "40.00"),
        (pmu_keys::TOPDOWN_BAD_SPECULATION, "2.00"),
        (pmu_keys::TOPDOWN_FRONTEND_BOUND, "5.00"),
        (pmu_keys::TOPDOWN_BACKEND_BOUND, "53.00"),
    ]);
    let mut l1_buf = Vec::new();
    super::pmu_summary(&l1_only, "cycles", false, &mut l1_buf).unwrap();
    assert!(!String::from_utf8(l1_buf).unwrap().contains("Memory"));

    // 2. Summary header precision per event.
    let p_hdr = Profile::of_stacks("nanoseconds", &[]).with_settings(&[
        ("program", "app"),
        ("precision", "software-clock"),
        ("precision 1", "amd-ibs"),
    ]);
    for (ev, expected) in [
        (None, "app: 2 samples (software-clock), 1.500 s\n"),
        (Some(1), "app: 2 samples (amd-ibs), 1.500 s\n"),
    ] {
        let mut out = Vec::new();
        super::summary::write_summary_header(
            &p_hdr,
            2,
            1_500_000_000,
            ev,
            "nanoseconds",
            false,
            &mut out,
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), expected);
    }

    // 3. Multiplexed / starved counter notes.
    let mut cap = CaptureFixture::new();
    for (k, v) in [
        ("weight", "instructions"),
        (
            "events",
            "instructions,cycles,branch-misses,cache-misses,branches",
        ),
        ("sampled share", "70"),
        ("sampled share 2", "57"),
        ("sampled share 3", "16"),
        ("sampled share 4", "0"),
    ] {
        cap.setting(k, v);
    }
    let thread = cap.default_thread();
    for ev in [0, 1, 2] {
        cap.builder_mut()
            .sample_with_event(thread, 100, 1_000, NONE, NONE, ev);
    }
    let mux = to_profile(cap);
    let counter_line = |ev| {
        let mut out = Vec::new();
        super::summary::summary(&mux, ev, None, None, 10, &mut out).unwrap();
        String::from_utf8(out)
            .unwrap()
            .lines()
            .find(|l| l.contains("counter"))
            .map(str::to_owned)
    };
    assert!(counter_line(None).unwrap().contains("Sampled 70%"));
    assert_eq!(counter_line(Some(1)), None);
    assert!(counter_line(Some(2)).unwrap().contains("Sampled 57%"));
    assert!(counter_line(Some(4)).unwrap().contains("no counter free"));

    // 4. CPU time coverage scaling note.
    let cov_note = |samples: u32| {
        let mut cap = CaptureFixture::new();
        let thread = cap.default_thread();
        for t in 0..samples {
            cap.sample(thread, i64::from(t), 100_000, NONE);
        }
        cap.builder_mut()
            .count(AccountKind::Counted as u32, 100_000_000);
        let mut out = Vec::new();
        super::summary::coverage(
            &to_profile(cap),
            u64::from(samples),
            "nanoseconds",
            0,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    };
    assert_eq!(
        cov_note(970),
        "Sampled 97% of 0.100 s CPU time. Totals are scaled up.\n"
    );
    assert_eq!(cov_note(996), "");
}

#[test]
fn ordinary_report_footer_line_table_folding_and_runtime_omission() {
    // 1. Recorder CPU + off-CPU + SDK footer.
    let mut cap = CaptureFixture::new();
    cap.setting("off-CPU", "on");
    cap.builder_mut()
        .count(AccountKind::RecorderCpu as u32, 2_000_000);
    let t1 = cap.default_thread();
    let t2 = cap.builder_mut().thread(Pid::new(100), Tid::new(102), 0);
    cap.builder_mut().thread_name(t2, "microscope-sdk");
    cap.sample(t1, 100, 1_000, NONE);
    cap.sample(t2, 100, 1_000, NONE);
    cap.builder_mut().off_cpu(t1, 200, 1_000_000, false, 0);
    cap.builder_mut().off_cpu(t2, 200, 400_000_000, false, 0);
    let footer = render_ordinary(&to_profile(cap), &[]);
    assert!(
        footer.contains("Recording took 0.002 s")
            && footer.contains("1 thread was off its CPU for 0.001 s")
            && footer.contains("SDK thread was off its CPU for 0.400 s")
    );

    // 2. Line-tables-only inlined folding vs explicit --lines / --focus vs declared file.
    let make_inlined = |inlined: &str, declared: Option<(&str, u32)>| {
        let mut cap = CaptureFixture::new();
        let b = cap.builder_mut();
        let f = b.frame(FrameKind::Native, NONE, 0x1000, 0);
        b.symbolize(
            f,
            NONE,
            &[
                LineInput {
                    function: inlined,
                    file: Some("app.rs"),
                    line: 7,
                    column: 0,
                    declared,
                    role: 0,
                },
                LineInput {
                    function: "app::step",
                    file: Some("app.rs"),
                    line: 7,
                    column: 0,
                    declared: None,
                    role: 0,
                },
            ],
        );
        let s = b.stack(&[f]);
        let t = cap.default_thread();
        cap.sample(t, 100, 1_000, s);
        to_profile(cap)
    };
    let folded_p = make_inlined("rotate_left<core::Wide>", None);
    let folded = render_ordinary(&folded_p, &[]);
    assert!(
        folded.contains("app::step")
            && !folded.contains("rotate_left")
            && folded.contains("line tables only")
    );
    assert!(render_ordinary(&folded_p, &["--lines"]).contains("rotate_left"));
    assert!(
        render_ordinary(&folded_p, &["--focus", "rotate_left<core::Wide>"]).contains("rotate_left")
    );
    assert!(render_ordinary(&make_inlined("next", Some(("app.c", 3))), &[]).contains("next"));

    // 3. Runtime-internal frames without own time are omitted unless `--stacks native`.
    let mut rcap = CaptureFixture::new();
    let mut role_frame = |name: &str, role: CodeRole, addr: u64| {
        let b = rcap.builder_mut();
        let f = b.frame(FrameKind::Native, NONE, addr, 0);
        b.symbolize(
            f,
            NONE,
            &[LineInput {
                function: name,
                file: Some("app.rs"),
                line: 7,
                column: 0,
                declared: None,
                role: role_number(role),
            }],
        );
        f
    };
    let alloc = role_frame("std::alloc", CodeRole::RuntimeInternal, 0x1000);
    let work = role_frame("app::work", CodeRole::Ordinary, 0x2000);
    let sort = role_frame("std::sort", CodeRole::Library, 0x2800);
    let main = role_frame("app::main", CodeRole::Ordinary, 0x3000);
    let start = role_frame("std::start", CodeRole::RuntimeInternal, 0x4000);
    let s1 = rcap.builder_mut().stack(&[work, main, start]);
    let s2 = rcap.builder_mut().stack(&[alloc, sort, work, main, start]);
    let t = rcap.default_thread();
    rcap.sample(t, 100, 3_000, s1);
    rcap.sample(t, 200, 1_000, s2);
    let rp = to_profile(rcap);
    let default_tbl = render_ordinary(&rp, &[]);
    assert!(
        !default_tbl.contains("std::start")
            && default_tbl.contains("Left out: 1 function of the runtime")
    );
    assert!(render_ordinary(&rp, &["--stacks", "native"]).contains("std::start"));
}

#[test]
fn comparison_unit_mismatch_suggests_shared_event_across_all_modes() {
    let dir = std::env::temp_dir().join(format!("microscope-unit-cmp-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let make_file = |name: &str, settings: &[(&str, &str)]| {
        let mut cap = CaptureFixture::new();
        for &(k, v) in settings {
            cap.setting(k, v);
        }
        let count = settings
            .iter()
            .find(|(k, _)| *k == "events")
            .map_or(1, |(_, v)| v.split(',').count());
        let t = cap.default_thread();
        for ev in 0..count {
            cap.builder_mut().sample_with_event(
                t,
                100,
                1_000,
                NONE,
                NONE,
                u32::try_from(ev).unwrap(),
            );
        }
        write_profile_file(cap, &dir, name)
    };
    let after = make_file("after", &[("events", "cpu-clock,cycles,tagged-cycles")]);
    let old = make_file(
        "old",
        &[("weight", "cycles"), ("events", "cycles,tagged-cycles")],
    );
    let other = make_file(
        "other",
        &[("weight", "instructions"), ("events", "instructions")],
    );

    let run = |a: &PathBuf, b: &PathBuf, opts: &[&str]| {
        let args = parse_report(
            &[
                &[
                    "microscope",
                    a.to_str().unwrap(),
                    "--base",
                    b.to_str().unwrap(),
                ],
                opts,
            ]
            .concat(),
        );
        let mut out = Vec::new();
        super::report(&args, crate::cli::terminal::ColorChoice::Never, &mut out)
            .map(|()| String::from_utf8(out).unwrap())
    };
    for opts in [
        &[][..],
        &["--tree"],
        &["--json"],
        &["--disassemble", "main"],
    ] {
        assert!(
            run(&after, &old, opts)
                .unwrap_err()
                .to_string()
                .contains("add --event cycles"),
            "{opts:?}"
        );
        assert!(
            run(&after, &other, opts)
                .unwrap_err()
                .to_string()
                .contains("record again with --event instructions"),
            "{opts:?}"
        );
    }
    assert!(
        run(&after, &old, &["--event", "cycles"])
            .unwrap()
            .contains(" cycles → ")
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "consolidated pid/tid filtering across ordinary, syscall, and JSON reports"
)]
fn pid_and_tid_filter_ordinary_syscalls_json_and_per_process_totals() {
    let dir = std::env::temp_dir().join(format!("microscope-tid-filter-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. Per-thread samples + syscall events + syscall stats across two processes.
    let mut cap = CaptureFixture::new();
    cap.setting("program", "multi-worker");
    let proc1 = cap.default_process();
    let t1 = cap.default_thread(); // Pid(100), Tid(100)
    let p2 = Pid::new(200);
    let proc2 = cap.builder_mut().process(p2, 0);
    let t2 = cap.builder_mut().thread(Pid::new(100), Tid::new(102), 0);
    let t3 = cap.builder_mut().thread(p2, Tid::new(201), 0);
    let f1 = cap.frame("worker_one", Some("worker.c"), 10);
    let f2 = cap.frame("worker_two", Some("worker.c"), 20);
    let f3 = cap.frame("other_proc", Some("worker.c"), 30);
    let s1 = cap.builder_mut().stack(&[f1]);
    let s2 = cap.builder_mut().stack(&[f2]);
    let s3 = cap.builder_mut().stack(&[f3]);
    cap.sample(t1, 100, 100_000_000, s1);
    cap.sample(t1, 200, 100_000_000, s1);
    cap.sample(t2, 300, 300_000_000, s2);
    cap.sample(t3, 400, 500_000_000, s3);
    cap.builder_mut()
        .syscall(make_syscall(t1, s1, "read", 10, 1_000, 4), &[]);
    cap.builder_mut()
        .syscall(make_syscall(t2, s2, "write", 20, 2_000, 8), &[]);
    cap.builder_mut()
        .syscall_stat(make_syscall_stat(proc1, t1, "read", 2, 1, 4_000), &[]);
    cap.builder_mut()
        .syscall_stat(make_syscall_stat(proc2, t3, "getpid", 5, 0, 5_000), &[]);
    let path = write_profile_file(cap, &dir, "threads.usprof");
    let p_str = path.to_str().unwrap();

    let try_run = |extra: &[&str]| -> anyhow::Result<String> {
        let args = parse_report(&[&["microscope", p_str], extra].concat());
        let mut out = Vec::new();
        super::report(&args, crate::cli::terminal::ColorChoice::Never, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    };
    let sys_t1 = try_run(&["--syscalls", "--summary", "--tid", "100"]).unwrap();
    assert!(
        sys_t1.contains("3 system calls, 1 failed")
            && sys_t1.contains("worker_one")
            && !sys_t1.contains("write")
    );
    assert!(
        try_run(&["--syscalls", "--tid", "102"])
            .unwrap()
            .contains("write(")
    );
    assert!(
        try_run(&["--pid", "200"])
            .unwrap()
            .contains("5 system calls, 0 failed")
    );
    for bad in [
        &["--tid", "999999"][..],
        &["--pid", "999999"],
        &["--json", "--tid", "999999"],
    ] {
        assert!(
            try_run(bad)
                .unwrap_err()
                .to_string()
                .contains("no thread of the profile")
        );
    }
    let j: serde_json::Value =
        serde_json::from_str(&try_run(&["--json", "--tid", "100"]).unwrap()).unwrap();
    assert_eq!(
        (
            &j["metadata"]["samples"],
            &j["metadata"]["weight"],
            &j["syscalls"]["total_calls"],
            &j["syscalls"]["failed_calls"]
        ),
        (&2.into(), &200_000_000_u64.into(), &3.into(), &1.into())
    );

    // 2. Per-process syscall stats explain why --tid cannot split them.
    let mut pcap = CaptureFixture::new();
    let proc_row = pcap.default_process();
    let pt1 = pcap.default_thread();
    let pt2 = pcap.builder_mut().thread(Pid::new(100), Tid::new(102), 0);
    let pf = pcap.frame("worker_loop", Some("w.js"), 5);
    let ps = pcap.builder_mut().stack(&[pf]);
    pcap.sample(pt1, 100, 500_000_000, ps);
    pcap.sample(pt2, 200, 500_000_000, ps);
    pcap.builder_mut().syscall_stat(
        make_syscall_stat(proc_row, NONE, "read", 400, 2, 4_000_000),
        &[],
    );
    pcap.builder_mut()
        .syscall(make_syscall(pt2, ps, "read", 10, 10_000, 8), &[]);
    let p_path = write_profile_file(pcap, &dir, "prod.usprof");
    let run_p = |extra: &[&str]| -> String {
        let args = parse_report(&[&["microscope", p_path.to_str().unwrap()], extra].concat());
        let mut out = Vec::new();
        super::report(&args, crate::cli::terminal::ColorChoice::Never, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    assert!(run_p(&["--tid", "100"]).contains("recorded per-process"));
    assert!(run_p(&["--pid", "100"]).contains("401 system calls"));
    let pj: serde_json::Value = serde_json::from_str(&run_p(&["--json", "--tid", "100"])).unwrap();
    assert!(pj["warnings"].as_array().unwrap().iter().any(|w| {
        w.as_str()
            .is_some_and(|s| s.contains("recorded per-process"))
    }));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "consolidated report warnings, truncations, layout, and JSON completeness checks"
)]
fn warnings_truncations_layout_and_json_completeness() {
    let dir = std::env::temp_dir().join(format!("microscope-rich-report-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();

    // 1. ChainLimit truncation does not suggest --set record.stack-bytes.
    let mut chain_cap = CaptureFixture::new();
    chain_cap.sample_stack(&["py_fn"], 1_000_000);
    chain_cap.builder_mut().count(
        AccountKind::Truncated as u32 + Truncation::ChainLimit as u32,
        7,
    );
    let ctext = render_ordinary(&to_profile(chain_cap), &[]);
    assert!(ctext.contains("7 stacks went past the") && !ctext.contains("stack-bytes"));

    // 2. Rich capture: 7 syscalls, sampled call sites, off-CPU, labels, plots, throttles, truncations, setcap note.
    let mut cap = CaptureFixture::new();
    cap.setting("program", "node")
        .setting("off-CPU", "on")
        .setting(
            "interpreted frames",
            "not walked: this process lacks CAP_BPF, which naming them needs; run `sudo setcap cap_bpf=ep microscope` or record with --snapshots 10ms to read them as the program runs",
        );
    let proc_row = cap.default_process();
    let thread = cap.default_thread();
    let f = cap.frame("hot_handler", Some("server.cjs"), 42);
    let stack = cap.builder_mut().stack(&[f]);
    cap.sample(thread, 100, 500_000_000, stack);
    cap.builder_mut().count(AccountKind::Throttles as u32, 3);
    cap.builder_mut().count(
        AccountKind::Truncated as u32 + Truncation::InterpretedEnded as u32,
        12,
    );
    cap.builder_mut()
        .off_cpu(thread, 200, 250_000_000, false, 0);
    cap.builder_mut().off_cpu(thread, 500, 50_000_000, true, 0);
    let site = cap.builder_mut().site("route", "", 0, NONE, 0);
    let val = cap.builder_mut().string("/orders");
    cap.builder_mut().zone(
        thread,
        Zone {
            start: 100,
            end: 400_000_100,
            site,
            flags: 0,
            value: val,
        },
    );
    let mod_id = cap.default_module();
    let plot_site = cap
        .builder_mut()
        .site("heap_mb", "server.cjs", 10, mod_id, 0);
    cap.builder_mut().plot(thread, plot_site, 100, 64.0);
    cap.builder_mut().plot(thread, plot_site, 200, 96.0);
    for (idx, name) in [
        "read",
        "write",
        "openat",
        "close",
        "statx",
        "futex",
        "epoll_wait",
    ]
    .iter()
    .enumerate()
    {
        let calls = if idx == 0 { 40 } else { 10 };
        cap.builder_mut().syscall_stat(
            make_syscall_stat(proc_row, thread, name, calls, 0, (7 - idx as u64) * 100_000),
            &[],
        );
    }
    for t in [10_i64, 20] {
        cap.builder_mut()
            .syscall(make_syscall(thread, stack, "read", t, 5_000, 16), &[]);
    }
    let path = write_profile_file(cap, &dir, "rich.usprof");
    let run = |extra: &[&str]| -> String {
        let args = parse_report(&[&["microscope", path.to_str().unwrap()], extra].concat());
        let mut out = Vec::new();
        super::report(&args, crate::cli::terminal::ColorChoice::Never, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };

    let ord = run(&[]);
    assert!(ord.find("hot_handler") < ord.find("102 system calls, 0 failed"));
    assert!(
        ord.contains("and 2 more system calls")
            && ord.contains("By call site (2 of 102 calls sampled):")
    );
    assert!(!ord.contains("--snapshots"));
    assert!(run(&["--syscalls", "--summary"]).contains("epoll_wait"));

    let doc: serde_json::Value = serde_json::from_str(&run(&["--json"])).unwrap();
    assert_eq!(doc["metadata"]["throttles"], 3);
    assert_eq!(
        (
            &doc["syscalls"]["total_calls"],
            &doc["syscalls"]["sites_sampled_calls"]
        ),
        (&102.into(), &2.into())
    );
    assert_eq!(doc["syscalls"]["calls"].as_array().unwrap().len(), 7);
    assert_eq!(
        (
            &doc["off_cpu"]["blocked_ns"],
            &doc["off_cpu"]["preempted_ns"]
        ),
        (&250_000_000_u64.into(), &50_000_000_u64.into())
    );
    assert_eq!(
        (&doc["labels"][0]["key"], &doc["labels"][0]["value"]),
        (&"route".into(), &"/orders".into())
    );
    assert_eq!(
        (&doc["plots"][0]["name"], &doc["plots"][0]["mean"]),
        (&"heap_mb".into(), &80.0.into())
    );
    assert!(
        doc["truncations"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["count"] == 12)
    );
    assert!(doc["warnings"].as_array().unwrap().len() >= 3);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn base_diff_single_run_warning_and_repeated_run_spread() {
    let make_run = |weight_ns: u64| {
        let mut cap = CaptureFixture::new();
        cap.sample_stack(&["work"], weight_ns);
        to_profile(cap)
    };
    let render_diff = |base: &Profile, current: &Profile| {
        let mut out = Vec::new();
        super::report::write(
            current,
            Some(base),
            &super::report::Options {
                tree: false,
                limit: 20,
                min_percent: 0.0,
                max_depth: None,
                granularity: microscope_engine::profiler::Granularity::Function,
                source: microscope_engine::profiler::Source::Samples,
                look: microscope_engine::profiler::Look::default(),
                focus: None,
                invert: false,
                reshapes: &[],
                threads: None,
                base_threads: None,
                metric: None,
                event: None,
                base_event: None,
                normalize_symbols: true,
                work: None,
                base_work: None,
                current_run: None,
                base_run: None,
            },
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    };

    assert!(
        render_diff(&make_run(1_000_000_000), &make_run(900_000_000))
            .contains("comparing single runs")
    );

    let noisy_base = Profile::merge_runs(&[
        make_run(900_000_000),
        make_run(1_000_000_000),
        make_run(1_100_000_000),
    ])
    .unwrap();
    let noisy_after = Profile::merge_runs(&[
        make_run(880_000_000),
        make_run(980_000_000),
        make_run(1_080_000_000),
    ])
    .unwrap();
    let noisy = render_diff(&noisy_base, &noisy_after);
    assert!(
        noisy.contains("Spread across runs: before 3 runs")
            && noisy.contains("within run-to-run variance")
    );

    let clean_base = Profile::merge_runs(&[
        make_run(990_000_000),
        make_run(1_000_000_000),
        make_run(1_010_000_000),
    ])
    .unwrap();
    let clean_after = Profile::merge_runs(&[
        make_run(490_000_000),
        make_run(500_000_000),
        make_run(510_000_000),
    ])
    .unwrap();
    let clean = render_diff(&clean_base, &clean_after);
    assert!(
        clean.contains("Spread across runs: before 3 runs")
            && !clean.contains("within run-to-run variance")
    );
}

#[test]
fn build_id_separates_reader_and_recorder_and_reports_unknown_for_legacy() {
    let dir = std::env::temp_dir().join(format!("microscope-build-id-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Legacy capture with no recorder version/build metadata.
    let mut legacy = CaptureFixture::new();
    legacy.sample_stack(&["work"], 1_000_000);
    let legacy_path = write_profile_file(legacy, &dir, "legacy.usprof");

    // Capture recorded by a distinct earlier build.
    let mut recorded = CaptureFixture::new();
    recorded.setting("recorder version", "0.0.9");
    recorded.setting("recorder build", "deadbeefcafe");
    recorded.sample_stack(&["work"], 1_000_000);
    let recorded_path = write_profile_file(recorded, &dir, "recorded.usprof");

    let run_json = |path: &std::path::Path| -> serde_json::Value {
        let args = parse_report(&["microscope", path.to_str().unwrap(), "--json"]);
        let mut out = Vec::new();
        super::render::render_report(&args, super::super::terminal::ColorChoice::Never, &mut out)
            .unwrap();
        serde_json::from_slice(&out).unwrap()
    };

    let legacy_doc = run_json(&legacy_path);
    assert_eq!(legacy_doc["reader_version"], microscope_engine::VERSION);
    assert_eq!(legacy_doc["reader_build_id"], microscope_engine::BUILD_ID);
    assert_eq!(legacy_doc["metadata"]["recorder_version"], "unknown");
    assert_eq!(legacy_doc["metadata"]["recorder_build_id"], "unknown");

    let recorded_doc = run_json(&recorded_path);
    assert_eq!(recorded_doc["reader_version"], microscope_engine::VERSION);
    assert_eq!(recorded_doc["reader_build_id"], microscope_engine::BUILD_ID);
    assert_eq!(recorded_doc["metadata"]["recorder_version"], "0.0.9");
    assert_eq!(
        recorded_doc["metadata"]["recorder_build_id"],
        "deadbeefcafe"
    );

    // CLI --version includes both semantic version and build ID.
    let cmd = crate::args::command(clap::ColorChoice::Never);
    let ver = cmd.get_version().expect("CLI version");
    assert!(ver.contains(microscope_engine::VERSION), "{ver}");
    assert!(ver.contains(microscope_engine::BUILD_ID), "{ver}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers 1v3, 2v3, metric parity, work normalization, and JSON parity"
)]
fn comparison_normalization_metric_time_parity_and_json_diagnostics() {
    let dir = std::env::temp_dir().join(format!(
        "microscope-compare-norm-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let make_run = |weight_ns: u64, cycles: u64, insns: u64| {
        let mut cap = CaptureFixture::new();
        cap.setting("weight", "nanoseconds");
        cap.setting(pmu_keys::CYCLES, &cycles.to_string());
        cap.setting(pmu_keys::INSTRUCTIONS, &insns.to_string());
        cap.setting("source", "cpu-clock at 999 Hz");
        cap.setting("cpus", "2");
        cap.sample_stack(&["work"], weight_ns);
        to_profile(cap)
    };

    let run1 = make_run(1_990_000_000, 4_000_000_000, 8_000_000_000);
    let run2 = Profile::merge_runs(&[
        make_run(3_150_000_000, 6_000_000_000, 12_000_000_000),
        make_run(3_565_000_000, 6_200_000_000, 12_000_000_000),
    ])
    .unwrap();
    let run3 = Profile::merge_runs(&[
        make_run(3_000_000_000, 6_050_000_000, 11_999_000_000),
        make_run(3_209_000_000, 6_100_000_000, 12_000_000_000),
        make_run(3_417_000_000, 6_150_000_000, 12_001_000_000),
    ])
    .unwrap();

    let p1 = dir.join("1.usprof");
    let p2 = dir.join("2.usprof");
    let p3 = dir.join("3.usprof");
    run1.write(&p1).unwrap();
    run2.write(&p2).unwrap();
    run3.write(&p3).unwrap();

    let run_cli = |extra: &[&str]| -> String {
        let mut argv = vec!["microscope"];
        argv.extend_from_slice(extra);
        let parsed = parse_report(&argv);
        let mut out = Vec::new();
        super::render::render_report(
            &parsed,
            super::super::terminal::ColorChoice::Never,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    };

    // Regression case 1: default and explicit --metric time produce identical spread & warnings.
    let diff_2_3_default = run_cli(&["--base", p2.to_str().unwrap(), p3.to_str().unwrap()]);
    let diff_2_3_time = run_cli(&[
        "--base",
        p2.to_str().unwrap(),
        p3.to_str().unwrap(),
        "--metric",
        "time",
    ]);
    assert_eq!(diff_2_3_default, diff_2_3_time);
    assert!(
        diff_2_3_default.contains("Per run (before: 2 runs, after: 3 runs):"),
        "{diff_2_3_default}"
    );
    assert!(
        diff_2_3_default.contains("-4.4%") && diff_2_3_default.contains("+43.4%"),
        "{diff_2_3_default}"
    );
    assert!(
        diff_2_3_default.contains("Own cost per run (after - before):"),
        "{diff_2_3_default}"
    );
    assert!(
        diff_2_3_default.contains("within run-to-run variance"),
        "{diff_2_3_default}"
    );

    // 1 vs 3 warns one-sided repetitions and normalizes per run.
    let diff_1_3 = run_cli(&["--base", p1.to_str().unwrap(), p3.to_str().unwrap()]);
    assert!(
        diff_1_3.contains("only one side has repeated runs (before: 1, after: 3)"),
        "{diff_1_3}"
    );
    assert!(
        diff_1_3.contains("Per run (before: 1 runs, after: 3 runs):"),
        "{diff_1_3}"
    );

    // Instructions metric preserves run counts and computes real per-run spread when present.
    let diff_insns = run_cli(&[
        "--base",
        p2.to_str().unwrap(),
        p3.to_str().unwrap(),
        "--metric",
        "instructions",
    ]);
    assert!(
        diff_insns.contains("Per run (before: 2 runs, after: 3 runs):"),
        "{diff_insns}"
    );
    assert!(
        diff_insns.contains("Spread across runs: before 2 runs"),
        "{diff_insns}"
    );

    // Legacy merged capture without per-run counter arrays explains unavailability without substituting time variance.
    let mut legacy_2 = CaptureFixture::new();
    legacy_2.setting("weight", "nanoseconds");
    legacy_2.setting("runs", "2");
    legacy_2.setting("run weights", "3000000000,3200000000");
    legacy_2.setting(pmu_keys::CYCLES, "12000000000");
    legacy_2.sample_stack(&["work"], 6_200_000_000);
    let legacy_2_path = write_profile_file(legacy_2, &dir, "legacy2.usprof");
    let mut legacy_3 = CaptureFixture::new();
    legacy_3.setting("weight", "nanoseconds");
    legacy_3.setting("runs", "3");
    legacy_3.setting("run weights", "3000000000,3100000000,3200000000");
    legacy_3.setting(pmu_keys::CYCLES, "18000000000");
    legacy_3.sample_stack(&["work"], 9_300_000_000);
    let legacy_3_path = write_profile_file(legacy_3, &dir, "legacy3.usprof");
    let legacy_cycles = run_cli(&[
        "--base",
        legacy_2_path.to_str().unwrap(),
        legacy_3_path.to_str().unwrap(),
        "--metric",
        "cycles",
    ]);
    assert!(
        legacy_cycles.contains("Per run (before: 2 runs, after: 3 runs):")
            && legacy_cycles.contains("time variance is not substituted"),
        "{legacy_cycles}"
    );

    // Work-unit normalization via --work and --base-work.
    let diff_work = run_cli(&[
        "--base",
        p1.to_str().unwrap(),
        p3.to_str().unwrap(),
        "--base-work",
        "100",
        "--work",
        "300",
    ]);
    assert!(
        diff_work.contains("Per unit of work (before: 100, after: 300):")
            && diff_work.contains("Own cost per unit of work (after - before):"),
        "{diff_work}"
    );

    // Regression case 3: JSON parity for 1v3, 2v3, and single reports.
    let j_1_3: serde_json::Value = serde_json::from_str(&run_cli(&[
        "--base",
        p1.to_str().unwrap(),
        p3.to_str().unwrap(),
        "--json",
    ]))
    .unwrap();
    assert_eq!(j_1_3["diff"]["comparison"]["base_runs"], 1);
    assert_eq!(j_1_3["diff"]["comparison"]["current_runs"], 3);
    assert_eq!(j_1_3["diff"]["comparison"]["normalization"], "per_run");
    assert!(
        j_1_3["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "one_sided_repetitions"),
        "{j_1_3}"
    );

    let j_2_3: serde_json::Value = serde_json::from_str(&run_cli(&[
        "--base",
        p2.to_str().unwrap(),
        p3.to_str().unwrap(),
        "--json",
    ]))
    .unwrap();
    assert_eq!(j_2_3["diff"]["comparison"]["base_runs"], 2);
    assert_eq!(j_2_3["diff"]["comparison"]["current_runs"], 3);
    assert_eq!(
        j_2_3["diff"]["comparison"]["noise_evaluation"]["within_variance"],
        true
    );
    assert!(
        j_2_3["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "within_run_variance"),
        "{j_2_3}"
    );
    assert_eq!(
        j_2_3["diff"]["comparison"]["base_spread"]["values"]
            .as_array()
            .unwrap()
            .len(),
        2
    );

    let j_single: serde_json::Value =
        serde_json::from_str(&run_cli(&[p3.to_str().unwrap(), "--json"])).unwrap();
    assert_eq!(j_single["runs"]["runs"], 3);
    assert!(j_single["coverage"]["observed_samples"].as_u64().unwrap() >= 3);
    assert!(j_single["coverage"]["recorder_cpu_ns"].is_u64());

    // Incompatible units explain mismatch with raw totals and no misleading percentage.
    let mut cycles_only = CaptureFixture::new();
    cycles_only.setting("weight", "cycles");
    cycles_only.sample_stack(&["work"], 500_000);
    let cycles_path = write_profile_file(cycles_only, &dir, "cycles.usprof");
    let mismatch_args = parse_report(&[
        "microscope",
        "--base",
        p1.to_str().unwrap(),
        cycles_path.to_str().unwrap(),
    ]);
    let mut mismatch_out = Vec::new();
    let err = super::render::render_report(
        &mismatch_args,
        super::super::terminal::ColorChoice::Never,
        &mut mismatch_out,
    )
    .unwrap_err()
    .to_string();
    assert!(
        err.contains("different units") && err.contains("500,000 cycles"),
        "{err}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn coverage_message_matches_legacy_scaled_and_fresh_kernel_row_captures() {
    let dir = std::env::temp_dir().join(format!(
        "microscope-coverage-regression-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // Regression case 2 (old): kernel stacks off, 67% sampled, 0 lost, NO [kernel, not sampled] row.
    let mut legacy = CaptureFixture::new();
    legacy.setting("weight", "nanoseconds");
    legacy.setting("kernel stacks", "off");
    legacy
        .builder_mut()
        .count(AccountKind::Counted as u32, 1_000_000_000);
    legacy
        .builder_mut()
        .count(AccountKind::SampledCpu as u32, 670_000_000);
    legacy
        .builder_mut()
        .count(AccountKind::RecorderCpu as u32, 12_000_000);
    for _ in 0..60 {
        legacy.sample_stack(&["work"], 1_000_000_000 / 60);
    }
    let legacy_path = write_profile_file(legacy, &dir, "old.usprof");

    // Fresh control: kernel stacks off, 69% sampled, WITH [kernel, not sampled] row at 31%.
    let mut fresh = CaptureFixture::new();
    fresh.setting("weight", "nanoseconds");
    fresh.setting("kernel stacks", "off");
    fresh
        .builder_mut()
        .count(AccountKind::Counted as u32, 1_000_000_000);
    fresh
        .builder_mut()
        .count(AccountKind::SampledCpu as u32, 690_000_000);
    for _ in 0..60 {
        fresh.sample_stack(&["work"], 690_000_000 / 60);
    }
    fresh.sample_stack(&["[kernel, not sampled]"], 310_000_000);
    let fresh_path = write_profile_file(fresh, &dir, "fresh.usprof");

    let run = |path: &std::path::Path, extra: &[&str]| -> String {
        let mut argv = vec!["microscope", path.to_str().unwrap()];
        argv.extend_from_slice(extra);
        let parsed = parse_report(&argv);
        let mut out = Vec::new();
        super::render::render_report(
            &parsed,
            super::super::terminal::ColorChoice::Never,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    };

    let legacy_text = run(&legacy_path, &["--stacks", "native"]);
    assert!(
        !legacy_text.contains("shown as [kernel, not sampled]"),
        "legacy capture must not promise missing kernel row:\n{legacy_text}"
    );
    assert!(
        legacy_text.contains("Sampled 67%") && legacy_text.contains("--kernel-stacks"),
        "legacy capture should explain scaling and suggest next step even with 0 lost:\n{legacy_text}"
    );

    let fresh_text = run(&fresh_path, &["--stacks", "native"]);
    assert!(
        fresh_text.contains("Sampled 69%")
            && fresh_text.contains("shown as [kernel, not sampled]")
            && fresh_text.contains("31.00%"),
        "fresh capture should promise and show kernel row:\n{fresh_text}"
    );

    let legacy_json: serde_json::Value =
        serde_json::from_str(&run(&legacy_path, &["--json"])).unwrap();
    assert_eq!(legacy_json["coverage"]["unsampled_handling"], "scaled");
    assert_eq!(legacy_json["coverage"]["has_unsampled_kernel_row"], false);
    assert_eq!(legacy_json["coverage"]["recorder_cpu_ns"], 12_000_000);
    assert!(
        legacy_json["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "kernel_stacks_unsampled"),
        "{legacy_json}"
    );

    let fresh_json: serde_json::Value =
        serde_json::from_str(&run(&fresh_path, &["--json"])).unwrap();
    assert_eq!(fresh_json["coverage"]["unsampled_handling"], "kernel_row");
    assert_eq!(fresh_json["coverage"]["has_unsampled_kernel_row"], true);
    assert_eq!(
        fresh_json["coverage"]["unsampled_kernel_weight"],
        310_000_000
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers 1s/1s/10s outlier, selection, same-file diff, failures, and legacy"
)]
fn inspect_and_select_individual_repetitions_including_outliers_failures_and_legacy() {
    use microscope_engine::profiler::RunMeta;

    let dir = std::env::temp_dir().join(format!(
        "microscope-repetitions-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let make_run = |func: &str, addr: u64, weight_ns: u64, cycles: u64| {
        let mut cap = CaptureFixture::new();
        cap.setting("weight", "nanoseconds");
        cap.setting(pmu_keys::CYCLES, &cycles.to_string());
        cap.builder_mut()
            .count(AccountKind::Counted as u32, weight_ns);
        cap.builder_mut()
            .count(AccountKind::SampledCpu as u32, weight_ns);
        let thread = cap.default_thread();
        let module = cap.module("/app/workload", None, [0xab; 16], 4096);
        let frame = cap.builder_mut().frame(FrameKind::Native, module, addr, 0);
        cap.builder_mut().symbolize(
            frame,
            module,
            &[LineInput {
                function: func,
                file: Some("workload.rs"),
                line: 10,
                column: 0,
                declared: None,
                role: role_number(CodeRole::Ordinary),
            }],
        );
        let stack = cap.stack(&[frame]);
        cap.sample(thread, 1_000, weight_ns, stack);
        to_profile(cap)
    };

    // Fixture with runs of 1s, 1s, and 10s (third run slow & exited non-zero).
    let r1 = make_run("fast_path", 0x1000, 1_000_000_000, 2_000_000_000);
    let r2 = make_run("fast_path", 0x1000, 1_000_000_000, 2_000_000_000);
    let r3 = make_run("slow_spike", 0x2000, 10_000_000_000, 20_000_000_000);

    let merged = Profile::merge_runs_with_meta(&[
        (
            &r1,
            RunMeta {
                wall_ns: Some(1_050_000_000),
                exit_code: Some(0),
                signal: None,
                interrupted: false,
            },
        ),
        (
            &r2,
            RunMeta {
                wall_ns: Some(1_020_000_000),
                exit_code: Some(0),
                signal: None,
                interrupted: false,
            },
        ),
        (
            &r3,
            RunMeta {
                wall_ns: Some(10_100_000_000),
                exit_code: Some(2),
                signal: None,
                interrupted: true,
            },
        ),
    ])
    .unwrap();
    let multi_path = dir.join("multi.usprof");
    merged.write(&multi_path).unwrap();

    let run_cli = |extra: &[&str]| -> String {
        let mut argv = vec!["microscope", multi_path.to_str().unwrap()];
        argv.extend_from_slice(extra);
        let parsed = parse_report(&argv);
        let mut out = Vec::new();
        super::render::render_report(
            &parsed,
            super::super::terminal::ColorChoice::Never,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    };

    // --runs lists all 3 runs, 12s total, 4s mean, 1s median, failed & interrupted run 3.
    let runs_text = run_cli(&["--runs"]);
    assert!(
        runs_text.contains("total 12.000 s")
            && runs_text.contains("mean 4.000 s")
            && runs_text.contains("median 1.000 s")
            && runs_text.contains("10.000 s")
            && runs_text.contains("exit 2, interrupted")
            && runs_text.contains("Contributing runs: [1, 2, 3]")
            && runs_text.contains("Failed runs: [3]"),
        "{runs_text}"
    );

    // Selecting --iteration 3 isolates slow_spike (10s) and excludes fast_path.
    let iter3 = run_cli(&["--iteration", "3"]);
    assert!(
        iter3.contains("slow_spike") && !iter3.contains("fast_path"),
        "{iter3}"
    );

    // Comparing two repetitions within the same file (--base-iteration 1 --iteration 3).
    let cmp_1_3 = run_cli(&["--base-iteration", "1", "--iteration", "3"]);
    assert!(
        cmp_1_3.contains("slow_spike") && cmp_1_3.contains("fast_path"),
        "{cmp_1_3}"
    );

    // JSON exposes repetitions array with exact stats and statuses.
    let doc: serde_json::Value = serde_json::from_str(&run_cli(&["--json"])).unwrap();
    assert_eq!(doc["repetitions"]["recoverable"], true);
    assert_eq!(doc["repetitions"]["total"], 12_000_000_000_u64);
    assert_eq!(doc["repetitions"]["mean"], 4_000_000_000.0);
    assert_eq!(doc["repetitions"]["median"], 1_000_000_000.0);
    assert_eq!(doc["repetitions"]["records"].as_array().unwrap().len(), 3);
    assert_eq!(doc["repetitions"]["failed_runs"], serde_json::json!([3]));
    assert_eq!(
        doc["repetitions"]["interrupted_runs"],
        serde_json::json!([3])
    );

    // Legacy merged recording without "run records" reports unrecoverability explicitly.
    let mut legacy = CaptureFixture::new();
    legacy.setting("weight", "nanoseconds");
    legacy.setting("runs", "3");
    legacy.setting("run weights", "1000000000,1000000000,10000000000");
    legacy.sample_stack(&["work"], 12_000_000_000);
    let legacy_path = write_profile_file(legacy, &dir, "legacy_multi.usprof");
    let legacy_args = parse_report(&["microscope", legacy_path.to_str().unwrap(), "--runs"]);
    let mut legacy_out = Vec::new();
    super::render::render_report(
        &legacy_args,
        super::super::terminal::ColorChoice::Never,
        &mut legacy_out,
    )
    .unwrap();
    let legacy_text = String::from_utf8(legacy_out).unwrap();
    assert!(
        legacy_text.contains("cannot be recovered") && legacy_text.contains("mean 4.000 s"),
        "{legacy_text}"
    );
    let select_err = super::render::render_report(
        &parse_report(&[
            "microscope",
            legacy_path.to_str().unwrap(),
            "--iteration",
            "1",
        ]),
        super::super::terminal::ColorChoice::Never,
        &mut Vec::new(),
    )
    .unwrap_err()
    .to_string();
    assert!(select_err.contains("cannot be recovered"), "{select_err}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "covers display, focus on both aliases, diff, and JSON schema"
)]
fn shared_code_symbol_aliases_display_focus_diff_and_json_count_once() {
    use microscope_engine::profiler::{
        SYMBOL_ALIASES_SETTING, SymbolAliasGroup, merge_symbol_aliases,
    };

    let dir = std::env::temp_dir().join(format!("microscope-aliases-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let alias_setting = merge_symbol_aliases(
        None,
        &[SymbolAliasGroup {
            primary: "candidate_memcpy".to_owned(),
            aliases: vec!["candidate_memmove".to_owned()],
            module: "/app/bench".to_owned(),
            module_build_id: Some("deadbeef".to_owned()),
            start: 0x17d0,
            end: 0x1850,
        }],
    )
    .unwrap();

    let make_cap = |weight_ns: u64| {
        let mut cap = CaptureFixture::new();
        cap.setting("weight", "nanoseconds");
        cap.setting(SYMBOL_ALIASES_SETTING, &alias_setting);
        let thread = cap.default_thread();
        let module = cap.module("/app/bench", Some("deadbeef"), [0x22; 16], 4096);
        let frame = cap
            .builder_mut()
            .frame(FrameKind::Native, module, 0x17d0, 0);
        cap.builder_mut().symbolize(
            frame,
            module,
            &[LineInput {
                function: "candidate_memcpy",
                file: Some("mem.rs"),
                line: 42,
                column: 0,
                declared: None,
                role: role_number(CodeRole::Ordinary),
            }],
        );
        let stack = cap.stack(&[frame]);
        cap.sample(thread, 1_000, weight_ns, stack);
        cap
    };

    let after_path = write_profile_file(make_cap(2_000_000_000), &dir, "candidate.usprof");
    let before_path = write_profile_file(make_cap(3_000_000_000), &dir, "base.usprof");

    let run_cli = |extra: &[&str]| -> String {
        let mut argv = vec!["microscope"];
        argv.extend_from_slice(extra);
        let parsed = parse_report(&argv);
        let mut out = Vec::new();
        super::render::render_report(
            &parsed,
            super::super::terminal::ColorChoice::Never,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    };

    // Single report displays one row with both names and an explanation, counting cost once.
    let single = run_cli(&[after_path.to_str().unwrap()]);
    assert!(
        single.contains("candidate_memcpy (= candidate_memmove)")
            && single.contains("100.00%")
            && single.contains("never split"),
        "{single}"
    );

    // Focusing on either alias works and produces identical totals.
    let focus_primary = run_cli(&[after_path.to_str().unwrap(), "--focus", "candidate_memcpy"]);
    let focus_alias = run_cli(&[after_path.to_str().unwrap(), "--focus", "candidate_memmove"]);
    assert!(
        focus_alias.contains("Total: 2.000 s (100.0% of total)")
            && focus_alias.contains("0x17d0..0x1850")
            && focus_alias.contains("candidate_memmove"),
        "{focus_alias}"
    );
    assert!(
        focus_primary.contains("Total: 2.000 s (100.0% of total)"),
        "{focus_primary}"
    );

    // Diffs pair the aliased function once with identical totals.
    let diff = run_cli(&[
        "--base",
        before_path.to_str().unwrap(),
        after_path.to_str().unwrap(),
    ]);
    assert!(
        diff.contains("candidate_memcpy (= candidate_memmove)") && diff.contains("-33.3%"),
        "{diff}"
    );

    // JSON exposes shared range, module identity, and known aliases without splitting cost.
    let doc: serde_json::Value =
        serde_json::from_str(&run_cli(&[after_path.to_str().unwrap(), "--json"])).unwrap();
    assert_eq!(doc["functions"][0]["own_weight"], 2_000_000_000_u64);
    assert_eq!(
        doc["functions"][0]["aliases"],
        serde_json::json!(["candidate_memmove"])
    );
    assert_eq!(doc["functions"][0]["shared_code"]["start"], 0x17d0);
    assert_eq!(doc["functions"][0]["shared_code"]["end"], 0x1850);
    assert_eq!(
        doc["functions"][0]["shared_code"]["module_build_id"],
        "deadbeef"
    );
    assert_eq!(doc["shared_code_aliases"].as_array().unwrap().len(), 1);
    assert!(
        doc["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["code"] == "shared_code_alias"),
        "{doc}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
