use std::time::Duration;

#[test]
fn durations_read_in_each_unit_and_bare_numbers_are_seconds() {
    for (text, seconds) in [
        ("250ms", 0.25),
        ("1.5", 1.5),
        ("2m", 120.0),
        ("7d", 604_800.0),
        ("10us", 0.000_01),
        ("40ns", 0.000_000_04),
    ] {
        assert_eq!(
            super::duration(text),
            Ok(Duration::from_secs_f64(seconds)),
            "{text}"
        );
    }

    for wrong in ["soon", "5x", "", "ms", "-1s"] {
        assert!(super::duration(wrong).is_err(), "{wrong}");
    }

    assert!(super::positive_duration("0s").is_err());
    assert!(super::positive_duration("1ms").is_ok());
}

#[test]
fn exhausted_stack_copies_suggest_copying_more_until_perf_cannot() {
    use microscope_engine::profiler::{DEV_STACK_COPY, MOST_STACK_COPY};
    let frame_pointers = "-C force-frame-pointers=yes / -fno-omit-frame-pointer";

    assert_eq!(super::stack_copy_hint(0, 512), None);

    let small = super::stack_copy_hint(1, 4096).unwrap();
    assert!(
        small.starts_with(
            "1 stack ran out of copied stack (4096 bytes); record with --set record.stack-bytes=8192 "
        ),
        "{small}"
    );
    assert!(small.contains(frame_pointers), "{small}");

    let capped = super::stack_copy_hint(3, 32_768).unwrap();
    assert!(capped.contains("record.stack-bytes=63488 "), "{capped}");

    for copied in [DEV_STACK_COPY, MOST_STACK_COPY] {
        let most = super::stack_copy_hint(2, copied).unwrap();
        assert!(
            most.starts_with(&format!(
                "2 stacks ran out of copied stack ({copied} bytes), the most perf copies; "
            )),
            "{most}"
        );
        assert!(
            !most.contains("stack-bytes"),
            "nothing larger worth suggesting: {most}"
        );
        assert!(most.contains(frame_pointers), "{most}");
    }
}

#[test]
fn env_var_parser_validates_key_value_pairs() {
    let simple: super::EnvVar = "FOO=bar".parse().unwrap();
    assert_eq!(simple.key, "FOO");
    assert_eq!(simple.value, "bar");

    let with_equals: super::EnvVar = "FLAGS=a=1,b=2".parse().unwrap();
    assert_eq!(with_equals.key, "FLAGS");
    assert_eq!(with_equals.value, "a=1,b=2");

    let empty_val: super::EnvVar = "EMPTY=".parse().unwrap();
    assert_eq!(empty_val.key, "EMPTY");
    assert_eq!(empty_val.value, "");

    for bad in ["NOEQUALS", "=missing_key", "", "BAD\0=1", "OK=bad\0"] {
        assert!(bad.parse::<super::EnvVar>().is_err(), "{bad:?}");
    }
}

#[test]
fn display_program_uses_basename_and_unwraps_exec_wrappers() {
    use microscope_engine::profiler::Profile;

    let base = Profile::of_stacks("nanoseconds", &[]);
    assert_eq!(super::display_program(&base), "the program");

    let long_path = base.with_settings(&[(
        "program",
        "target/x86_64-unknown-linux-gnu/profiling/build/rcore-ops/abc/out/ops_bench-123",
    )]);
    assert_eq!(super::display_program(&long_path), "ops_bench-123");

    let wrapped = base.with_settings(&[("program", "/usr/bin/env"), ("executed", "ops_bench")]);
    assert_eq!(super::display_program(&wrapped), "ops_bench");
}

#[test]
fn ring_warning_shown_only_when_dropped_or_below_threshold() {
    use microscope_engine::profiler::Profile;

    let base = Profile::of_stacks("nanoseconds", &[]);
    let ample = base.with_settings(&[("ring pages", "128"), ("ring warning", "shrank")]);
    assert!(!super::should_show_ring_warning(&ample));

    let tight = base.with_settings(&[("ring pages", "32"), ("ring warning", "shrank")]);
    assert!(super::should_show_ring_warning(&tight));
}

#[test]
fn syscall_overhead_note_warns_on_overflow_or_heavy_stream() {
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::records::AccountKind;
    use microscope_engine::profiler::Profile;

    let quiet = Profile::of_stacks("nanoseconds", &[]).with_settings(&[("syscalls", "counts")]);
    let mut out = Vec::new();
    super::syscall_overhead_note(&quiet, &mut out).unwrap();
    assert!(out.is_empty(), "quiet profile should not warn: {out:?}");

    let mut builder = CaptureBuilder::new();
    builder.setting("syscalls", "calls");
    builder.count(AccountKind::SyscallsOverflowed as u32, 13_900_000);
    let mut bytes = Vec::new();
    microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
    let overflowed = Profile::from_bytes(&bytes).unwrap().profile;
    super::syscall_overhead_note(&overflowed, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("13,900,000 arrived while the ring was full"),
        "{text}"
    );
    assert!(text.contains("--syscalls counts"), "{text}");
}

#[test]
fn lost_records_note_reports_unsymbolized_frames_and_off_cpu_impact() {
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::builder::LineInput;
    use microscope_data::capture::records::{FrameKind, NONE};
    use microscope_engine::profiler::Profile;

    let build = |unsymbolized: usize, off_cpu: bool| {
        let mut builder = CaptureBuilder::new();
        if off_cpu {
            builder.setting("off-CPU", "on");
        }
        let module = builder.module("/bin/app", None, [0; 16], 0);
        let sym = builder.frame(FrameKind::Native, module, 0x100, 0);
        builder.symbolize(
            sym,
            module,
            &[LineInput {
                function: "main",
                file: Some("main.go"),
                line: 1,
                column: 0,
                declared: None,
                role: 0,
            }],
        );
        let _truncated = builder.frame(FrameKind::Truncated, NONE, 0, 0);
        for index in 0..unsymbolized {
            builder.frame(FrameKind::Native, NONE, 0x2000 + index as u64, 0);
        }
        let mut bytes = Vec::new();
        microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
        Profile::from_bytes(&bytes).unwrap().profile
    };

    assert_eq!(
        super::lost_records_note(&build(0, false), 42),
        "the kernel dropped 42 records of mappings, thread names, and context switches (all frames were symbolized)"
    );
    assert_eq!(
        super::lost_records_note(&build(0, true), 1),
        "the kernel dropped 1 record of mappings, thread names, and context switches (all frames were symbolized; off-CPU totals may be low)"
    );
    assert_eq!(
        super::lost_records_note(&build(2, false), 100),
        "the kernel dropped 100 records of mappings, thread names, and context switches (2 frames left unsymbolized)"
    );
    assert_eq!(
        super::lost_records_note(&build(1, true), 5),
        "the kernel dropped 5 records of mappings, thread names, and context switches (1 frame left unsymbolized; off-CPU totals may be low)"
    );
}

#[test]
fn report_pprof_writes_decodable_gzip_protobuf() {
    use clap::Parser as _;
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::builder::LineInput;
    use microscope_data::capture::records::{FrameKind, NONE};
    use microscope_data::model::{Pid, Tid};

    let mut builder = CaptureBuilder::new();
    builder.setting("weight", "nanoseconds");
    let module = builder.module("/bin/app", None, [0; 16], 0x1000);
    let pid = Pid::new(42);
    let proc_row = builder.process(pid, 0);
    builder.process_name(proc_row, "app");
    let thread = builder.thread(pid, Tid::new(43), 0);
    builder.thread_name(thread, "main");
    let frame = builder.frame(FrameKind::Native, module, 0x100, 0);
    builder.symbolize(
        frame,
        module,
        &[LineInput {
            function: "work",
            file: Some("app.go"),
            line: 7,
            column: 0,
            declared: None,
            role: 0,
        }],
    );
    let stack = builder.stack(&[frame]);
    builder.sample(thread, 100, 1_000_000, stack, NONE);

    let dir =
        std::env::temp_dir().join(format!("microscope-pprof-cli-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let input = dir.join("in.usprof");
    let output = dir.join("out.pb.gz");
    let mut raw = Vec::new();
    microscope_data::capture::file::write(&builder.finish(), &mut raw).unwrap();
    std::fs::write(&input, raw).unwrap();

    let parsed = crate::args::Args::try_parse_from([
        "microscope",
        "profile",
        "--pprof",
        output.to_str().unwrap(),
        input.to_str().unwrap(),
    ])
    .expect("parse profile --pprof");
    let crate::args::Tool::Profile(profile_args) = parsed.tool else {
        panic!("expected profile subcommand");
    };
    let report_args = profile_args.report;
    let mut stdout = Vec::new();
    super::report(
        &report_args,
        crate::cli::terminal::ColorChoice::Never,
        &mut stdout,
    )
    .expect("export pprof");
    assert!(stdout.is_empty(), "file export should not write to stdout");

    let gz = std::fs::read(&output).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    let pprof = microscope_data::capture::pprof::decode_gz(&gz).unwrap();
    assert_eq!(pprof.sample.len(), 1);
    assert_eq!(pprof.sample[0].value, vec![1, 1_000_000]);
    assert!(pprof.string_table.iter().any(|s| s == "work"));
}

#[test]
fn record_args_sampled_events_selects_cycles_for_topdown_and_preserves_explicit_cpu_clock() {
    use clap::Parser as _;
    use microscope_engine::profiler::ProfileEvent;

    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: super::RecordArgs,
    }

    #[derive(clap::Parser)]
    struct ReportWrapper {
        #[command(flatten)]
        args: super::ReportArgs,
    }

    let parse = |argv: &[&str]| {
        Wrapper::try_parse_from(argv)
            .expect("valid record args")
            .args
    };

    let topdown = parse(&["microscope", "--event", "topdown", "--", "true"]);
    assert_eq!(topdown.sampled_events(), vec![ProfileEvent::Cycles]);
    assert!(!topdown.has_explicit_sampled_event());

    let clock_topdown = parse(&["microscope", "--event", "cpu-clock,topdown", "--", "true"]);
    assert_eq!(clock_topdown.sampled_events(), vec![ProfileEvent::CpuClock]);
    assert!(clock_topdown.has_explicit_sampled_event());

    let cycles_topdown = parse(&["microscope", "--event", "cycles,topdown", "--", "true"]);
    assert_eq!(cycles_topdown.sampled_events(), vec![ProfileEvent::Cycles]);
    assert!(cycles_topdown.has_explicit_sampled_event());

    let raw = parse(&["microscope", "--event", "r0224,cycles", "--", "true"]);
    assert_eq!(
        raw.sampled_events(),
        vec![ProfileEvent::Raw(0x224), ProfileEvent::Cycles]
    );
    let wrong = Wrapper::try_parse_from(["microscope", "--event", "rxyz", "--", "true"]);
    let error = wrong.err().expect("no such event").to_string();
    assert!(error.contains("major-faults, topdown, or rNNNN"), "{error}");

    let plain = parse(&["microscope", "--", "true"]);
    assert!(plain.sampled_events().is_empty());
    assert!(!plain.has_explicit_sampled_event());

    let exact = ReportWrapper::try_parse_from(["microscope", "a.usprof", "--exact-symbols"])
        .expect("parse --exact-symbols");
    assert!(exact.args.exact_symbols);
    let alias = ReportWrapper::try_parse_from(["microscope", "a.usprof", "--no-normalize-symbols"])
        .expect("parse --no-normalize-symbols");
    assert!(alias.args.exact_symbols);
}

#[test]
fn pmu_summary_and_diff_render_topdown_l2_and_omit_when_absent() {
    use microscope_engine::profiler::{Profile, pmu_keys};

    let base = Profile::of_stacks("cycles", &[]).with_settings(&[
        (pmu_keys::TOPDOWN_RETIRING, "29.10"),
        (pmu_keys::TOPDOWN_BAD_SPECULATION, "2.50"),
        (pmu_keys::TOPDOWN_FRONTEND_BOUND, "4.60"),
        (pmu_keys::TOPDOWN_BACKEND_BOUND, "63.80"),
        (pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND, "49.20"),
        (pmu_keys::TOPDOWN_BACKEND_CPU_BOUND, "14.60"),
    ]);
    let after = Profile::of_stacks("cycles", &[]).with_settings(&[
        (pmu_keys::TOPDOWN_RETIRING, "40.00"),
        (pmu_keys::TOPDOWN_BAD_SPECULATION, "2.00"),
        (pmu_keys::TOPDOWN_FRONTEND_BOUND, "5.00"),
        (pmu_keys::TOPDOWN_BACKEND_BOUND, "53.00"),
        (pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND, "35.00"),
        (pmu_keys::TOPDOWN_BACKEND_CPU_BOUND, "18.00"),
    ]);

    let mut single = Vec::new();
    super::pmu_summary(&base, "cycles", false, &mut single).expect("summary");
    let single_text = String::from_utf8(single).expect("utf8");
    assert!(
        single_text.contains(
            "TopDown L1: Retiring 29.1%, Bad Speculation 2.5%, Frontend Bound 4.6%, Backend Bound 63.8% (Memory 49.2%, Core 14.6%)"
        ),
        "{single_text}"
    );

    let mut diff = Vec::new();
    super::pmu_diff_summary(&base, &after, None, false, &mut diff).expect("diff summary");
    let diff_text = String::from_utf8(diff).expect("utf8");
    assert!(
        diff_text.contains("Backend 63.8% → 53.0% (Memory 49.2% → 35.0%, Core 14.6% → 18.0%)"),
        "{diff_text}"
    );
    assert!(!diff_text.contains("(all processes)"), "{diff_text}");

    let mut filtered_diff = Vec::new();
    let with_counters = |profile: &Profile, cycles: &str| {
        profile
            .clone()
            .with_settings(&[(pmu_keys::CYCLES, cycles), (pmu_keys::BRANCH_MISSES, "10")])
    };
    super::pmu_diff_summary(
        &with_counters(&base, "1000"),
        &with_counters(&after, "800"),
        None,
        true,
        &mut filtered_diff,
    )
    .expect("filtered diff summary");
    let filtered_text = String::from_utf8(filtered_diff).expect("utf8");
    assert!(
        filtered_text.contains("Hardware counters (all processes):")
            && filtered_text.contains("Hardware events (all processes):")
            && filtered_text.contains("TopDown L1 (all processes):"),
        "{filtered_text}"
    );

    // Graceful omission when L2 counters are absent.
    let l1_only = Profile::of_stacks("cycles", &[]).with_settings(&[
        (pmu_keys::TOPDOWN_RETIRING, "40.00"),
        (pmu_keys::TOPDOWN_BAD_SPECULATION, "2.00"),
        (pmu_keys::TOPDOWN_FRONTEND_BOUND, "5.00"),
        (pmu_keys::TOPDOWN_BACKEND_BOUND, "53.00"),
    ]);
    let mut l1_out = Vec::new();
    super::pmu_summary(&l1_only, "cycles", false, &mut l1_out).expect("l1 summary");
    let l1_text = String::from_utf8(l1_out).expect("utf8");
    assert!(!l1_text.contains("Memory"), "{l1_text}");
}

#[test]
fn a_report_starts_with_how_its_samples_were_taken() {
    use microscope_engine::profiler::Profile;

    let header = |settings: &[(&str, &str)], event| {
        let profile = Profile::of_stacks("nanoseconds", &[]).with_settings(settings);
        let mut out = Vec::new();
        let (samples, total) = (2, 1_500_000_000);
        super::summary::write_summary_header(
            &profile,
            samples,
            total,
            event,
            "nanoseconds",
            false,
            &mut out,
        )
        .unwrap();
        String::from_utf8(out).unwrap()
    };
    let both = [
        ("program", "app"),
        ("precision", "software-clock"),
        ("precision 1", "amd-ibs"),
    ];

    assert_eq!(
        header(&both, None),
        "app: 2 samples (software-clock), 1.500 s\n"
    );
    assert_eq!(
        header(&both, Some(1)),
        "app: 2 samples (amd-ibs), 1.500 s\n"
    );
    assert_eq!(header(&both[..1], None), "app: 2 samples, 1.500 s\n");
}

#[test]
fn a_report_says_how_much_of_the_run_an_event_without_a_counter_missed() {
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::records::NONE;
    use microscope_data::model::{Pid, Tid};
    use microscope_engine::profiler::Profile;

    let mut builder = CaptureBuilder::new();
    for (key, value) in [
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
        builder.setting(key, value);
    }
    let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
    for event in [0, 1, 2] {
        builder.sample_with_event(thread, 100, 1_000, NONE, NONE, event);
    }
    let mut bytes = Vec::new();
    microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
    let profile = Profile::from_bytes(&bytes).unwrap().profile;

    let notes = [None, Some(1), Some(2), Some(3), Some(4)].map(|event| {
        let mut out = Vec::new();
        super::summary::summary(&profile, event, None, 10, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        text.lines()
            .find(|line| line.contains("counter"))
            .map(str::to_owned)
    });

    let note = |percent| {
        Some(format!(
            "Sampled {percent}% of the run: not enough CPU counters. Totals are scaled up."
        ))
    };
    let starved = "The CPU had no counter free to sample with, so samples are missing; stop other \
                   profilers or use --event cpu-clock.";
    assert_eq!(
        notes,
        [note(70), None, note(57), None, Some(starved.to_owned())]
    );
}

#[test]
fn a_report_says_how_much_of_the_cpu_time_was_sampled() {
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::records::{AccountKind, NONE};
    use microscope_data::model::{Pid, Tid};
    use microscope_engine::profiler::Profile;

    let note = |samples: u32| {
        let mut builder = CaptureBuilder::new();
        let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
        for time in 0..samples {
            builder.sample(thread, time.into(), 100_000, NONE, NONE);
        }
        builder.count(AccountKind::Counted as u32, 100_000_000);
        let mut bytes = Vec::new();
        microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
        let profile = Profile::from_bytes(&bytes).unwrap().profile;

        let mut out = Vec::new();
        super::summary::coverage(&profile, samples.into(), "nanoseconds", 0, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };

    assert_eq!(
        note(970),
        "Sampled 97% of 0.100 s CPU time. Totals are scaled up.\n"
    );
    assert_eq!(note(996), "", "that rounds to all of it");
}

#[test]
fn a_report_ends_with_what_the_recording_cost() {
    use clap::Parser as _;
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::records::{AccountKind, NONE};
    use microscope_data::model::{Pid, Tid};
    use microscope_engine::profiler::Profile;

    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: super::ReportArgs,
    }

    let after_the_table = |cost: u64, blocked: u64, sdk: u64| {
        let mut builder = CaptureBuilder::new();
        builder.setting("off-CPU", "on");
        builder.count(AccountKind::RecorderCpu as u32, cost);
        for (tid, name, off) in [(1, "app", blocked), (2, "microscope-sdk", sdk)] {
            let thread = builder.thread(Pid::new(1), Tid::new(tid), 0);
            builder.thread_name(thread, name);
            builder.sample(thread, 100, 1_000, NONE, NONE);
            builder.off_cpu(thread, 200, off, false, 0);
        }
        let mut bytes = Vec::new();
        microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
        let profile = Profile::from_bytes(&bytes).unwrap().profile;

        let args = Wrapper::try_parse_from(["microscope", "a.usprof"])
            .unwrap()
            .args;
        let mut out = Vec::new();
        super::render::ordinary_report(&profile, &args, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        let (before, table) = text.split_once("    own   total  function\n").unwrap();
        assert!(!before.contains("CPU"), "{text}");
        table.to_owned()
    };

    assert_eq!(after_the_table(0, 999_999, 0), "");
    assert_eq!(
        after_the_table(2_000_000, 1_000_000, 400_000_000),
        "\n\
         Recording took 0.002 s of microscope's CPU time including processing after exit, \
         0.000 s of it reading debug information.\n\
         1 thread was off its CPU for 0.001 s: 0.001 s blocked, 0.000 s preempted; \
         longest: app 1, 0.001 s.\n\
         microscope's SDK thread was off its CPU for 0.400 s more, \
         waiting to restart traced calls.\n"
    );
}

/// With line tables only, an inlined function has neither a path nor a place
/// where it is declared, and std's look like the program's own.
#[test]
fn inlined_functions_fold_when_the_program_has_line_tables_only() {
    use clap::Parser as _;
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::builder::LineInput;
    use microscope_data::capture::records::{FrameKind, NONE};
    use microscope_data::model::{Pid, Tid};
    use microscope_engine::profiler::Profile;

    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: super::ReportArgs,
    }

    let report = |inlined: &str, declared: Option<(&str, u32)>, options: &[&str]| {
        let line = |function, declared| LineInput {
            function,
            file: Some("app.rs"),
            line: 7,
            column: 0,
            declared,
            role: 0,
        };
        let mut builder = CaptureBuilder::new();
        let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
        let frame = builder.frame(FrameKind::Native, NONE, 0x1000, 0);
        let lines = [line(inlined, declared), line("app::step", None)];
        builder.symbolize(frame, NONE, &lines);
        let stack = builder.stack(&[frame]);
        builder.sample(thread, 100, 1_000, stack, NONE);
        let mut bytes = Vec::new();
        microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
        let profile = Profile::from_bytes(&bytes).unwrap().profile;

        let args = Wrapper::try_parse_from([&["microscope", "a.usprof"], options].concat())
            .unwrap()
            .args;
        let mut out = Vec::new();
        super::render::ordinary_report(&profile, &args, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };

    let folded = report("rotate_left<core::Wide>", None, &[]);
    assert!(folded.contains("100.00% 100.00%  app::step\n"), "{folded}");
    assert!(!folded.contains("rotate_left"), "{folded}");
    assert!(folded.contains("line tables only"), "{folded}");

    // Asking for a place shows what is inlined there.
    for options in [&["--lines"][..], &["--focus", "rotate_left<core::Wide>"]] {
        let asked = report("rotate_left<core::Wide>", None, options);
        assert!(asked.contains("rotate_left"), "{options:?}: {asked}");
    }

    // Full debug information says where a function is declared, and Go's tables
    // its package.
    for (inlined, declared) in [("next", Some(("app.c", 3))), ("main.next", None)] {
        let whole = report(inlined, declared, &[]);
        let row = format!("100.00% 100.00%  {inlined}\n");
        assert!(whole.contains(&row), "{whole}");
        assert!(!whole.contains("line tables only"), "{whole}");
    }
}

#[test]
fn the_table_leaves_out_runtime_code_without_own_time() {
    use clap::Parser as _;
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::builder::LineInput;
    use microscope_data::capture::records::{FrameKind, NONE};
    use microscope_data::model::{CodeRole, Pid, Tid, role_number};
    use microscope_engine::profiler::Profile;

    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: super::ReportArgs,
    }

    let mut builder = CaptureBuilder::new();
    let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
    let mut frame = |function, role, address| {
        let line = LineInput {
            function,
            file: Some("app.rs"),
            line: 7,
            column: 0,
            declared: None,
            role: role_number(role),
        };
        let frame = builder.frame(FrameKind::Native, NONE, address, 0);
        builder.symbolize(frame, NONE, &[line]);
        frame
    };
    let alloc = frame("std::alloc", CodeRole::RuntimeInternal, 0x1000);
    let work = frame("app::work", CodeRole::Ordinary, 0x2000);
    let sort = frame("std::sort", CodeRole::Library, 0x2800);
    let main = frame("app::main", CodeRole::Ordinary, 0x3000);
    let start = frame("std::start", CodeRole::RuntimeInternal, 0x4000);
    let working = builder.stack(&[work, main, start]);
    let allocating = builder.stack(&[alloc, sort, work, main, start]);
    builder.sample(thread, 100, 3_000, working, NONE);
    builder.sample(thread, 200, 1_000, allocating, NONE);
    let mut bytes = Vec::new();
    microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
    let profile = Profile::from_bytes(&bytes).unwrap().profile;

    let table = |options: &[&str]| {
        let args = Wrapper::try_parse_from([&["microscope", "a.usprof"], options].concat())
            .unwrap()
            .args;
        let mut out = Vec::new();
        super::render::ordinary_report(&profile, &args, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        let (_, table) = out.split_once("function\n").unwrap();
        table.to_owned()
    };

    let shown = concat!(
        " 75.00% 100.00%  app::work\n",
        " 25.00%  25.00%  std::alloc\n",
        "  0.00% 100.00%  app::main\n",
        "  0.00%  25.00%  std::sort\n",
    );
    let left_out = "Left out: 1 function of the runtime without own time; \
                    `--stacks native` lists every function.\n";
    assert_eq!(table(&[]), format!("{shown}{left_out}"));
    let every = shown.replace(
        "  0.00%  25.00%",
        "  0.00% 100.00%  std::start\n  0.00%  25.00%",
    );
    assert_eq!(table(&["--stacks", "native"]), every);
}

/// Writes a profile with one sample of each event listed in `events`, and reports it
/// against another, both with the settings given.
fn compared(
    name: &str,
    [after, before]: [&[(&str, &str)]; 2],
    options: &[&str],
) -> anyhow::Result<String> {
    use clap::Parser as _;
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::records::NONE;
    use microscope_data::model::{Pid, Tid};

    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: super::ReportArgs,
    }

    let dir = std::env::temp_dir().join(format!("microscope-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let files = [("after", after), ("before", before)].map(|(side, settings)| {
        let mut builder = CaptureBuilder::new();
        for (key, value) in settings {
            builder.setting(key, value);
        }
        let events = settings.iter().find(|(key, _)| *key == "events");
        let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
        for event in 0..events.map_or(1, |(_, names)| names.split(',').count()) {
            let event = u32::try_from(event).unwrap();
            builder.sample_with_event(thread, 100, 1_000, NONE, NONE, event);
        }

        let file = dir.join(side);
        let mut bytes = Vec::new();
        microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
        std::fs::write(&file, bytes).unwrap();
        file.to_str().unwrap().to_owned()
    });

    let given = ["microscope", &files[0], "--base", &files[1]];
    let args = Wrapper::try_parse_from([&given, options].concat())
        .unwrap()
        .args;
    let mut out = Vec::new();
    let color = crate::cli::terminal::ColorChoice::Never;
    let reported = super::report(&args, color, &mut out);
    std::fs::remove_dir_all(&dir).unwrap();
    reported.map(|()| String::from_utf8(out).unwrap())
}

const CLOCK_AND_CYCLES: &[(&str, &str)] =
    &[("events", "cpu-clock,cycles,tagged-cycles,ibs-stalls")];

#[test]
fn a_comparison_of_different_units_names_an_event_that_both_recorded() {
    let old: &[_] = &[
        ("weight", "cycles"),
        ("events", "cycles,tagged-cycles,ibs-stalls"),
    ];
    let lone: &[_] = &[("weight", "cycles")];
    let none_shared: &[_] = &[
        ("weight", "instructions"),
        ("events", "instructions,tagged-cycles,ibs-stalls"),
    ];

    for (name, options) in [
        ("units", &[][..]),
        ("units-tree", &["--tree"]),
        ("units-json", &["--json"]),
        ("units-disassemble", &["--disassemble", "main"]),
    ] {
        let error = |before| {
            compared(name, [CLOCK_AND_CYCLES, before], options)
                .unwrap_err()
                .to_string()
        };
        let differ =
            "cannot compare profiles with different units: after is nanoseconds, before is";
        let hint = "; both recorded cycles: add --event cycles";
        assert_eq!(error(old), format!("{differ} cycles{hint}"), "{name}");
        assert_eq!(error(lone), format!("{differ} cycles{hint}"), "{name}");
        assert_eq!(
            error(none_shared),
            format!("{differ} instructions; record again with --event instructions"),
            "{name}"
        );
        assert_eq!(
            compared(name, [&[], old], options).unwrap_err().to_string(),
            format!("{differ} cycles; record again with --event cycles"),
            "{name}"
        );
    }

    let followed = compared(
        "units-hint",
        [CLOCK_AND_CYCLES, lone],
        &["--event", "cycles"],
    );
    let followed = followed.unwrap();
    assert!(followed.contains(" cycles → "), "{followed}");
}

#[test]
fn zero_samples_warning_fires_when_target_used_cpu_and_skips_other_cases() {
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::records::{AccountKind, NONE};
    use microscope_data::model::{Pid, Tid};
    use microscope_engine::profiler::{Profile, pmu_keys};

    let build = |settings: &[(&str, &str)], counted: u64, samples: u32| {
        let mut builder = CaptureBuilder::new();
        for &(key, value) in settings {
            builder.setting(key, value);
        }
        if counted > 0 {
            builder.count(AccountKind::Counted as u32, counted);
        }
        if samples > 0 {
            let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
            for time in 0..samples {
                builder.sample(thread, time.into(), 100_000, NONE, NONE);
            }
        }
        let mut bytes = Vec::new();
        microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
        Profile::from_bytes(&bytes).unwrap().profile
    };

    // Disjoint CPU affinity (e.g. `taskset -c 1 microscope record -- taskset -c 0 ...`):
    // 0 samples and 0 counted on sampled CPUs, but per-task PMU cycles > 0.
    let affinity_mismatch = build(&[(pmu_keys::CYCLES, "50000000")], 0, 0);
    let warning = super::zero_samples_warning(&affinity_mismatch).expect("should warn");
    assert!(
        warning.contains("CPU affinity") && warning.contains("taskset"),
        "{warning}"
    );
    let mut out = Vec::new();
    super::summary::summary(&affinity_mismatch, None, None, 10, &mut out).unwrap();
    let report_text = String::from_utf8(out).unwrap();
    assert!(
        report_text.contains("Warning: captured 0 samples even though the target used CPU"),
        "{report_text}"
    );

    // Counted CPU time, instructions, or software/rusage target CPU time (no hardware PMU)
    // with 0 samples also warn.
    assert!(super::zero_samples_warning(&build(&[], 5_000_000, 0)).is_some());
    assert!(
        super::zero_samples_warning(&build(&[(pmu_keys::INSTRUCTIONS, "1000")], 0, 0)).is_some()
    );
    assert!(
        super::zero_samples_warning(&build(&[(pmu_keys::TASK_CLOCK_NS, "25000000")], 0, 0))
            .is_some()
    );
    assert_eq!(
        super::zero_samples_warning(&build(&[(pmu_keys::TASK_CLOCK_NS, "0")], 0, 0)),
        None
    );

    // Idle/empty profiles, non-empty profiles, starved-counter profiles, and exact
    // function/fault profiles do not emit this warning.
    assert_eq!(super::zero_samples_warning(&build(&[], 0, 0)), None);
    assert_eq!(
        super::zero_samples_warning(&build(&[(pmu_keys::CYCLES, "50000000")], 5_000_000, 1)),
        None
    );
    assert_eq!(
        super::zero_samples_warning(&build(
            &[(pmu_keys::CYCLES, "50000000"), ("sampled share", "0")],
            0,
            0,
        )),
        None
    );
    assert_eq!(
        super::zero_samples_warning(&build(&[("weight", "executions")], 10, 0)),
        None
    );
    assert_eq!(
        super::zero_samples_warning(&build(&[("weight", "page faults")], 10, 0)),
        None
    );
}

#[test]
fn repeat_early_stop_note_reports_early_nonzero_exit_and_ignores_full_or_zero_runs() {
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    let exited = |code: i32| ExitStatus::from_raw(code << 8);
    let signaled = |sig: i32| ExitStatus::from_raw(sig);

    assert_eq!(
        super::repeat_early_stop_note(
            Some(super::Repeat::Times(5)),
            1,
            Duration::from_millis(20),
            exited(1),
        ),
        Some("stopped after 1 of 5 runs: program exited with code 1".to_owned())
    );
    assert_eq!(
        super::repeat_early_stop_note(
            Some(super::Repeat::Times(5)),
            3,
            Duration::from_millis(80),
            exited(42),
        ),
        Some("stopped after 3 of 5 runs: program exited with code 42".to_owned())
    );
    assert_eq!(
        super::repeat_early_stop_note(
            Some(super::Repeat::Times(3)),
            1,
            Duration::from_millis(15),
            signaled(9),
        ),
        Some("stopped after 1 of 3 runs: program killed by signal 9 (SIGKILL)".to_owned())
    );
    assert_eq!(
        super::repeat_early_stop_note(
            Some(super::Repeat::For(Duration::from_secs(5))),
            2,
            Duration::from_millis(250),
            signaled(15),
        ),
        Some(
            "stopped after 2 runs (0.250 s of 5.000 s): program killed by signal 15 (SIGTERM)"
                .to_owned()
        )
    );
    assert_eq!(
        super::repeat_early_stop_note(
            Some(super::Repeat::Times(5)),
            5,
            Duration::from_millis(100),
            exited(1),
        ),
        None
    );
    assert_eq!(
        super::repeat_early_stop_note(
            Some(super::Repeat::Times(5)),
            1,
            Duration::from_millis(20),
            exited(0),
        ),
        None
    );
    assert_eq!(
        super::repeat_early_stop_note(
            Some(super::Repeat::For(Duration::from_secs(5))),
            2,
            Duration::from_millis(250),
            exited(2),
        ),
        Some("stopped after 2 runs (0.250 s of 5.000 s): program exited with code 2".to_owned())
    );
    assert_eq!(
        super::repeat_early_stop_note(
            Some(super::Repeat::For(Duration::from_secs(1))),
            2,
            Duration::from_secs(2),
            exited(2),
        ),
        None
    );
    assert_eq!(
        super::repeat_early_stop_note(None, 1, Duration::from_millis(10), exited(1)),
        None
    );
}

#[test]
fn record_debug_file_options_merges_cli_flags_and_config() {
    use clap::Parser as _;
    use std::path::PathBuf;

    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: super::RecordArgs,
    }

    let parsed = Wrapper::try_parse_from([
        "microscope",
        "--debug-dir",
        "/cli/debug-a",
        "--debug-dir",
        "/cli/debug-b",
        "--debuginfod",
        "--",
        "true",
    ])
    .expect("parse record with debug file flags")
    .args;

    let config = crate::cli::config::DebugInfo {
        directories: vec![PathBuf::from("/cfg/debug-c")],
        debuginfod: false,
        jobs: None,
    };
    let merged = super::debug_file_options(&parsed.debug_files, &config);
    assert_eq!(
        merged.directories,
        vec![
            PathBuf::from("/cli/debug-a"),
            PathBuf::from("/cli/debug-b"),
            PathBuf::from("/cfg/debug-c"),
        ]
    );
    assert!(merged.debuginfod);

    let plain = Wrapper::try_parse_from(["microscope", "--", "true"])
        .expect("parse plain record")
        .args;
    let cfg_enabled = crate::cli::config::DebugInfo {
        directories: vec![PathBuf::from("/cfg/only")],
        debuginfod: true,
        jobs: None,
    };
    let merged_cfg = super::debug_file_options(&plain.debug_files, &cfg_enabled);
    assert_eq!(merged_cfg.directories, vec![PathBuf::from("/cfg/only")]);
    assert!(merged_cfg.debuginfod);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end verification of --pid/--tid filtering across ordinary, syscall summary/log, and --json reports"
)]
fn pid_and_tid_filter_syscalls_headers_and_json_totals() {
    use clap::Parser as _;
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::builder::LineInput;
    use microscope_data::capture::records::{CallOutcome, FrameKind, NONE, Syscall, SyscallStat};
    use microscope_data::model::{Pid, Tid};
    use microscope_engine::syscalls::{Abi, SyscallId};

    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: super::ReportArgs,
    }

    let mut builder = CaptureBuilder::new();
    builder.setting("program", "multi-worker");
    builder.setting("weight", "nanoseconds");
    builder.setting("start", "0");
    builder.setting("end", "1000000000");

    let module = builder.module("/bin/multi-worker", None, [0; 16], 0x1000);
    let make_stack = |b: &mut CaptureBuilder, name: &str, addr: u64| {
        let frame = b.frame(FrameKind::Native, module, addr, 0);
        b.symbolize(
            frame,
            module,
            &[LineInput {
                function: name,
                file: Some("worker.c"),
                line: 10,
                column: 0,
                declared: None,
                role: 0,
            }],
        );
        b.stack(&[frame])
    };

    let p1 = Pid::new(100);
    let p2 = Pid::new(200);
    let proc1 = builder.process(p1, 0);
    let proc2 = builder.process(p2, 0);
    let t1 = builder.thread(p1, Tid::new(101), 0);
    let t2 = builder.thread(p1, Tid::new(102), 0);
    let t3 = builder.thread(p2, Tid::new(201), 0);

    let s1 = make_stack(&mut builder, "worker_one", 0x100);
    let s2 = make_stack(&mut builder, "worker_two", 0x200);
    let s3 = make_stack(&mut builder, "other_proc", 0x300);

    // CPU samples: t1=200ms (2 samples), t2=300ms (1 sample), t3=500ms (1 sample)
    builder.sample(t1, 100, 100_000_000, s1, NONE);
    builder.sample(t1, 200, 100_000_000, s1, NONE);
    builder.sample(t2, 300, 300_000_000, s2, NONE);
    builder.sample(t3, 400, 500_000_000, s3, NONE);

    // Syscall events + kernel stats on distinct threads
    let read_id = SyscallId::named(Abi::X86_64, "read").expect("read");
    let write_id = SyscallId::named(Abi::X86_64, "write").expect("write");
    let getpid_id = SyscallId::named(Abi::X86_64, "getpid").expect("getpid");

    builder.syscall(
        Syscall {
            entered: 10,
            exited: 1_010,
            ret: 4,
            args: [3, 0, 4, 0, 0, 0],
            thread: t1,
            captures: 0,
            captures_len: 0,
            stack: s1,
            number: read_id.number,
            abi: read_id.abi as u8,
            outcome: CallOutcome::Returned as u8,
            flags: 0,
        },
        &[],
    );
    builder.syscall(
        Syscall {
            entered: 20,
            exited: 2_020,
            ret: 8,
            args: [1, 0, 8, 0, 0, 0],
            thread: t2,
            captures: 0,
            captures_len: 0,
            stack: s2,
            number: write_id.number,
            abi: write_id.abi as u8,
            outcome: CallOutcome::Returned as u8,
            flags: 0,
        },
        &[],
    );
    builder.syscall_stat(
        SyscallStat {
            calls: 5,
            errors: 0,
            timed: 5,
            total_ns: 5_000,
            min_ns: 1_000,
            max_ns: 1_000,
            bytes: 0,
            log2_ns: [0; 40],
            process: proc2,
            thread: t3,
            errnos: 0,
            errno_count: 0,
            number: getpid_id.number,
            abi: getpid_id.abi as u8,
        },
        &[],
    );
    // Also add a kernel stat on proc1/t1 to verify both counted stats and events filter.
    builder.syscall_stat(
        SyscallStat {
            calls: 2,
            errors: 1,
            timed: 2,
            total_ns: 4_000,
            min_ns: 2_000,
            max_ns: 2_000,
            bytes: 0,
            log2_ns: [0; 40],
            process: proc1,
            thread: t1,
            errnos: 0,
            errno_count: 0,
            number: read_id.number,
            abi: read_id.abi as u8,
        },
        &[],
    );

    let dir = std::env::temp_dir().join(format!(
        "microscope-bug17-filter-test-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("threads.usprof");
    let mut raw = Vec::new();
    microscope_data::capture::file::write(&builder.finish(), &mut raw).unwrap();
    std::fs::write(&path, raw).unwrap();
    let path_str = path.to_str().unwrap();

    let try_run = |extra: &[&str]| -> anyhow::Result<String> {
        let mut cmd_args = vec!["microscope", path_str];
        cmd_args.extend_from_slice(extra);
        let parsed = Wrapper::try_parse_from(cmd_args).expect("parse args").args;
        let mut out = Vec::new();
        super::report(&parsed, crate::cli::terminal::ColorChoice::Never, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    };
    let run = |extra: &[&str]| -> String { try_run(extra).expect("render report") };

    // 1. --syscalls --summary --tid 101: only TID 101's 3 read calls (1 event + 2 stats), 1 failed.
    let sys_t1 = run(&["--syscalls", "--summary", "--tid", "101"]);
    assert!(
        sys_t1.contains("multi-worker: 3 system calls, 1 failed"),
        "{sys_t1}"
    );
    assert!(
        sys_t1.contains("read") && !sys_t1.contains("write") && !sys_t1.contains("getpid"),
        "{sys_t1}"
    );
    assert!(
        sys_t1.contains("worker_one") && !sys_t1.contains("worker_two"),
        "{sys_t1}"
    );

    // 2. Nonexistent --tid / --pid must return an error across all report modes.
    for args in [
        &["--tid", "999999"][..],
        &["--pid", "999999"][..],
        &["--syscalls", "--summary", "--tid", "999999"][..],
        &["--syscalls", "--tid", "999999"][..],
        &["--json", "--tid", "999999"][..],
    ] {
        let err = try_run(args).expect_err(&format!("expected error for {args:?}"));
        assert!(
            err.to_string().contains("no thread of the profile"),
            "{args:?}: {err}"
        );
    }

    // 3. --syscalls (log) --tid 102 shows only TID 102's calls.
    let log_t2 = run(&["--syscalls", "--tid", "102"]);
    assert!(
        log_t2.contains("write(") && !log_t2.contains("read("),
        "{log_t2}"
    );

    // 4. Ordinary report --tid 101: header, functions, and syscalls all filtered.
    let ord_t1 = run(&["--tid", "101"]);
    assert!(
        ord_t1.starts_with("multi-worker: 2 samples, 0.200 s\n"),
        "{ord_t1}"
    );
    assert!(ord_t1.contains("3 system calls, 1 failed"), "{ord_t1}");
    assert!(
        ord_t1.contains("worker_one")
            && !ord_t1.contains("worker_two")
            && !ord_t1.contains("other_proc"),
        "{ord_t1}"
    );
    assert!(ord_t1.contains("Selected: 0.200 s of 1.000 s."), "{ord_t1}");

    // 5. --pid 200 filters to proc2 only.
    let pid_report = run(&["--pid", "200"]);
    assert!(
        pid_report.starts_with("multi-worker: 1 samples, 0.500 s\n"),
        "{pid_report}"
    );
    assert!(
        pid_report.contains("5 system calls, 0 failed"),
        "{pid_report}"
    );
    assert!(
        pid_report.contains("getpid")
            && !pid_report.contains("read")
            && !pid_report.contains("write"),
        "{pid_report}"
    );

    // 6. --json --tid 101: metadata totals match filtered thread.
    let json_t1: serde_json::Value =
        serde_json::from_str(&run(&["--json", "--tid", "101"])).expect("json t1");
    assert_eq!(json_t1["metadata"]["samples"], 2);
    assert_eq!(json_t1["metadata"]["weight"], 200_000_000_u64);
    assert_eq!(json_t1["metadata"]["selected_weight"], 200_000_000_u64);
    assert_eq!(json_t1["metadata"]["cpu_seconds"], 0.2);
    let funcs_t1 = json_t1["functions"].as_array().unwrap();
    assert_eq!(funcs_t1.len(), 1);
    assert_eq!(funcs_t1[0]["name"], "worker_one");
    assert_eq!(json_t1["syscalls"]["total_calls"], 3);
    assert_eq!(json_t1["syscalls"]["failed_calls"], 1);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "builds a multi-thread capture with per-process syscall stats and verifies text and JSON report modes"
)]
fn report_tid_explains_when_syscall_totals_were_recorded_per_process() {
    use clap::Parser as _;
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::builder::LineInput;
    use microscope_data::capture::records::{CallOutcome, FrameKind, NONE, Syscall, SyscallStat};
    use microscope_data::model::{Pid, Tid};
    use microscope_engine::syscalls::{Abi, SyscallId};

    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: super::ReportArgs,
    }

    let mut builder = CaptureBuilder::new();
    builder.setting("program", "node");
    builder.setting("weight", "nanoseconds");
    builder.setting("start", "0");
    builder.setting("end", "1000000000");

    let module = builder.module("/usr/bin/node", None, [0; 16], 0x1000);
    let p = Pid::new(400);
    let proc_row = builder.process(p, 0);
    let t1 = builder.thread(p, Tid::new(401), 0);
    let t2 = builder.thread(p, Tid::new(402), 0);
    let frame = builder.frame(FrameKind::Native, module, 0x100, 0);
    builder.symbolize(
        frame,
        module,
        &[LineInput {
            function: "worker_loop",
            file: Some("worker.cjs"),
            line: 5,
            column: 0,
            declared: None,
            role: 0,
        }],
    );
    let stack = builder.stack(&[frame]);
    builder.sample(t1, 100, 500_000_000, stack, NONE);
    builder.sample(t2, 200, 500_000_000, stack, NONE);

    // Process-aggregated syscall totals (`thread: NONE`, as recorded in prod/fleet mode).
    let read_id = SyscallId::named(Abi::X86_64, "read").expect("read");
    builder.syscall_stat(
        SyscallStat {
            calls: 400,
            errors: 2,
            timed: 400,
            total_ns: 4_000_000,
            min_ns: 1_000,
            max_ns: 50_000,
            bytes: 0,
            log2_ns: [0; 40],
            process: proc_row,
            thread: NONE,
            errnos: 0,
            errno_count: 0,
            number: read_id.number,
            abi: read_id.abi as u8,
        },
        &[],
    );
    // One individually captured syscall on t2 only.
    builder.syscall(
        Syscall {
            entered: 10,
            exited: 10_010,
            ret: 8,
            args: [3, 0, 8, 0, 0, 0],
            thread: t2,
            captures: 0,
            captures_len: 0,
            stack,
            number: read_id.number,
            abi: read_id.abi as u8,
            outcome: CallOutcome::Returned as u8,
            flags: 0,
        },
        &[],
    );

    let dir = std::env::temp_dir().join(format!(
        "microscope-bug17-per-proc-test-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("prod.usprof");
    let mut raw = Vec::new();
    microscope_data::capture::file::write(&builder.finish(), &mut raw).unwrap();
    std::fs::write(&path, raw).unwrap();
    let path_str = path.to_str().unwrap();

    let run = |extra: &[&str]| -> String {
        let mut cmd_args = vec!["microscope", path_str];
        cmd_args.extend_from_slice(extra);
        let parsed = Wrapper::try_parse_from(cmd_args).expect("parse args").args;
        let mut out = Vec::new();
        super::report(&parsed, crate::cli::terminal::ColorChoice::Never, &mut out)
            .expect("render report");
        String::from_utf8(out).unwrap()
    };

    // t1 has 0 individual events and per-process totals -> explains per-process instead of `0 system calls`.
    let t1_out = run(&["--tid", "401"]);
    assert!(
        t1_out.contains("syscall totals were recorded per-process"),
        "{t1_out}"
    );
    assert!(!t1_out.contains("0 system calls"), "{t1_out}");

    // t2 has 1 individual event plus per-process totals -> notes per-process totals.
    let t2_out = run(&["--tid", "402"]);
    assert!(
        t2_out.contains("1 system calls")
            && t2_out.contains("syscall totals were recorded per-process"),
        "{t2_out}"
    );

    // --pid 400 still shows the full process total (400 counted + 1 event = 401).
    let pid_out = run(&["--pid", "400"]);
    assert!(pid_out.contains("401 system calls"), "{pid_out}");
    assert!(!pid_out.contains("recorded per-process"), "{pid_out}");

    // --json --tid 401 includes the warning.
    let json_t1: serde_json::Value =
        serde_json::from_str(&run(&["--json", "--tid", "401"])).expect("json");
    let warnings = json_t1["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w
            .as_str()
            .is_some_and(|s| s.contains("recorded per-process"))),
        "{warnings:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn report_warns_on_kernel_throttles_and_interpreted_stack_truncations() {
    use clap::Parser as _;
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::records::{AccountKind, NONE, Truncation};
    use microscope_data::model::{Pid, Tid};
    use microscope_engine::profiler::Profile;

    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: super::ReportArgs,
    }

    let build = |throttles: u64, interpreted_ended: u64| -> Profile {
        let mut builder = CaptureBuilder::new();
        builder.setting("program", "node");
        builder.setting("weight", "nanoseconds");
        let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
        builder.sample(thread, 100, 1_000_000, NONE, NONE);
        if throttles > 0 {
            builder.count(AccountKind::Throttles as u32, throttles);
        }
        if interpreted_ended > 0 {
            builder.count(
                AccountKind::Truncated as u32 + Truncation::InterpretedEnded as u32,
                interpreted_ended,
            );
        }
        let mut bytes = Vec::new();
        microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
        Profile::from_bytes(&bytes).unwrap().profile
    };

    let render = |profile: &Profile| -> String {
        let args = Wrapper::try_parse_from(["microscope", "a.usprof"])
            .unwrap()
            .args;
        let mut out = Vec::new();
        super::render::ordinary_report(profile, &args, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };

    // Clean profile emits neither warning.
    let clean = render(&build(0, 0));
    assert!(!clean.contains("throttled"), "{clean}");
    assert!(!clean.contains("interpreted stack frame limit"), "{clean}");

    // Singular counts format cleanly.
    let one = render(&build(1, 1));
    assert!(
        one.contains("Warning: the kernel throttled sampling 1 time during the recording (perf interrupt CPU limit); reported CPU time may be under-counted (use a lower --rate)."),
        "{one}"
    );
    assert!(
        one.contains("Warning: 1 sample hit the interpreted stack frame limit or ended early; outer-caller totals may be under-reported."),
        "{one}"
    );

    // Plural counts format cleanly and appear alongside the truncation table entry.
    let many = render(&build(14, 942));
    assert!(
        many.contains("Warning: the kernel throttled sampling 14 times"),
        "{many}"
    );
    assert!(
        many.contains("942  interpreted frames ended early"),
        "{many}"
    );
    assert!(
        many.contains("Warning: 942 samples hit the interpreted stack frame limit or ended early; outer-caller totals may be under-reported."),
        "{many}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "verifies record/report papercuts: brief omission, setcap-only note, functions-first top-5 syscall preview, sampled call-site header, and complete --json fields"
)]
fn record_and_report_papercuts_cover_layout_brief_hints_and_json_completeness() {
    use clap::Parser as _;
    use microscope_data::capture::CaptureBuilder;
    use microscope_data::capture::builder::LineInput;
    use microscope_data::capture::records::{
        AccountKind, CallOutcome, FrameKind, NONE, Syscall, SyscallStat, Truncation,
    };
    use microscope_data::model::{Pid, Tid};
    use microscope_engine::profiler::Profile;
    use microscope_engine::syscalls::{Abi, SyscallId};

    #[derive(clap::Parser)]
    struct Wrapper {
        #[command(flatten)]
        args: super::ReportArgs,
    }

    // 1. calls::brief omits `slowest: no stack 0 ns p99` when sites have no stack / 0 ns p99.
    let mut nostack_builder = CaptureBuilder::new();
    let p_ns = Pid::new(10);
    let t_ns = nostack_builder.thread(p_ns, Tid::new(10), 0);
    let read_id = SyscallId::named(Abi::X86_64, "read").expect("read");
    nostack_builder.syscall(
        Syscall {
            entered: 0,
            exited: 0,
            ret: 0,
            args: [0; 6],
            thread: t_ns,
            captures: 0,
            captures_len: 0,
            stack: NONE,
            number: read_id.number,
            abi: read_id.abi as u8,
            outcome: CallOutcome::Returned as u8,
            flags: 0,
        },
        &[],
    );
    let mut ns_bytes = Vec::new();
    microscope_data::capture::file::write(&nostack_builder.finish(), &mut ns_bytes).unwrap();
    let nostack_profile = Profile::from_bytes(&ns_bytes).unwrap().profile;
    let mut brief_out = Vec::new();
    super::calls::brief(&nostack_profile, &mut brief_out).unwrap();
    let brief_text = String::from_utf8(brief_out).unwrap();
    assert!(
        !brief_text.contains("slowest:") && !brief_text.contains("no stack"),
        "brief must omit empty/no-stack slowest line:\n{brief_text}"
    );

    // 2. recording_notes strips unhelpful `--snapshots 10ms` advice and keeps the `setcap` hint.
    let unwalked_profile = Profile::of_stacks("nanoseconds", &[]).with_settings(&[(
        "interpreted frames",
        "not walked: this process lacks CAP_BPF and CAP_PERFMON, which naming them needs; run `sudo setcap cap_bpf,cap_perfmon=ep /usr/bin/microscope` or record with --snapshots 10ms to read them as the program runs",
    )]);
    let notes = super::summary::recording_notes(&unwalked_profile);
    assert_eq!(notes.len(), 1);
    assert!(notes[0].contains("setcap"), "{notes:?}");
    assert!(!notes[0].contains("--snapshots"), "{notes:?}");

    // 3. Build a rich profile with 7 distinct syscalls, sampled call site (2 of 102 calls),
    //    off-CPU time, runtime label, probe plot, broken-stack truncation, throttle, and
    //    unnamed JS warning.
    let mut builder = CaptureBuilder::new();
    builder.setting("program", "node");
    builder.setting("weight", "nanoseconds");
    builder.setting("off-CPU", "on");
    builder.setting("start", "0");
    builder.setting("end", "1000000000");
    builder.setting(
        "interpreted frames",
        "not walked: this process lacks CAP_BPF, which naming them needs; run `sudo setcap cap_bpf=ep microscope` or record with --snapshots 10ms to read them as the program runs",
    );
    builder.count(AccountKind::Throttles as u32, 3);
    builder.count(
        AccountKind::Truncated as u32 + Truncation::InterpretedEnded as u32,
        12,
    );

    let module = builder.module("/usr/bin/node", None, [0; 16], 0x1000);
    let pid = Pid::new(50);
    let proc_row = builder.process(pid, 0);
    let thread = builder.thread(pid, Tid::new(51), 0);
    builder.thread_name(thread, "main");
    let frame = builder.frame(FrameKind::Native, module, 0x100, 0);
    builder.symbolize(
        frame,
        module,
        &[LineInput {
            function: "hot_handler",
            file: Some("server.cjs"),
            line: 42,
            column: 0,
            declared: None,
            role: 0,
        }],
    );
    let stack = builder.stack(&[frame]);
    builder.sample(thread, 100, 500_000_000, stack, NONE);
    builder.off_cpu(thread, 200, 250_000_000, false, 0);
    builder.off_cpu(thread, 500, 50_000_000, true, 0);

    // Runtime label zone + probe plot
    let label_site = builder.site("route", "", 0, NONE, 0);
    let label_value = builder.string("/orders");
    builder.zone(
        thread,
        microscope_data::capture::records::Zone {
            start: 100,
            end: 400_000_100,
            site: label_site,
            flags: 0,
            value: label_value,
        },
    );
    let plot_site = builder.site("heap_mb", "server.cjs", 10, module, 0);
    builder.plot(thread, plot_site, 100, 64.0);
    builder.plot(thread, plot_site, 200, 96.0);

    // 7 distinct syscalls via syscall_stats (total 100 calls) + 2 sampled call events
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
        let id = SyscallId::named(Abi::X86_64, name).expect(name);
        let ns = (7 - idx as u64) * 100_000;
        builder.syscall_stat(
            SyscallStat {
                calls: if idx == 0 { 40 } else { 10 },
                errors: 0,
                timed: if idx == 0 { 40 } else { 10 },
                total_ns: ns,
                min_ns: 1_000,
                max_ns: 10_000,
                bytes: 0,
                log2_ns: [0; 40],
                process: proc_row,
                thread,
                errnos: 0,
                errno_count: 0,
                number: id.number,
                abi: id.abi as u8,
            },
            &[],
        );
    }
    for t in [10_i64, 20] {
        builder.syscall(
            Syscall {
                entered: t,
                exited: t + 5_000,
                ret: 16,
                args: [3, 0, 16, 0, 0, 0],
                thread,
                captures: 0,
                captures_len: 0,
                stack,
                number: read_id.number,
                abi: read_id.abi as u8,
                outcome: CallOutcome::Returned as u8,
                flags: 0,
            },
            &[],
        );
    }

    let dir =
        std::env::temp_dir().join(format!("microscope-papercuts-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("rich.usprof");
    let mut raw = Vec::new();
    microscope_data::capture::file::write(&builder.finish(), &mut raw).unwrap();
    std::fs::write(&path, raw).unwrap();
    let path_str = path.to_str().unwrap();

    let run = |extra: &[&str]| -> String {
        let mut cmd_args = vec!["microscope", path_str];
        cmd_args.extend_from_slice(extra);
        let parsed = Wrapper::try_parse_from(cmd_args).expect("parse").args;
        let mut out = Vec::new();
        super::report(&parsed, crate::cli::terminal::ColorChoice::Never, &mut out).expect("report");
        String::from_utf8(out).unwrap()
    };

    // 3a. Ordinary report prints functions BEFORE syscalls, caps inline syscalls to top 5,
    //     and shows sampled count on "By call site".
    let ordinary = run(&[]);
    let fn_pos = ordinary.find("hot_handler").expect("hot_handler present");
    let sys_pos = ordinary
        .find("102 system calls, 0 failed")
        .expect("syscalls header present");
    assert!(
        fn_pos < sys_pos,
        "functions must appear before syscalls table:\n{ordinary}"
    );
    assert!(
        ordinary.contains(
            "and 2 more system calls, counted in the total; --syscalls --summary shows all"
        ),
        "ordinary report should cap inline syscalls to top 5:\n{ordinary}"
    );
    assert!(
        ordinary.contains("By call site (2 of 102 calls sampled):"),
        "expected sampled call-site count:\n{ordinary}"
    );
    assert!(!ordinary.contains("--snapshots"), "{ordinary}");

    // 3b. Explicit --syscalls --summary shows all 7 syscalls without the 5-row cap.
    let full_sys = run(&["--syscalls", "--summary"]);
    assert!(
        full_sys.contains("epoll_wait") && !full_sys.contains("more system call"),
        "explicit --syscalls --summary should show all calls:\n{full_sys}"
    );
    assert!(
        full_sys.contains("By call site (2 of 102 calls sampled):"),
        "{full_sys}"
    );

    // 3b'. In default `counts` mode, the call-site header clarifies that only slow or failed
    //      calls were captured with stacks (not all calls).
    let counts_profile = Profile::read(&path)
        .expect("read profile")
        .profile
        .with_settings(&[("syscalls", "counts")]);
    let mut counts_out = Vec::new();
    super::calls::summary(&counts_profile, None, Some(5), 10, &mut counts_out)
        .expect("counts summary");
    let counts_report = String::from_utf8(counts_out).unwrap();
    assert!(
        counts_report.contains(
            "By call site (2 slow or failed calls of 102; --syscalls calls attributes every call):"
        ),
        "expected counts-mode call-site header:\n{counts_report}"
    );

    // 3c. --json includes syscalls, off_cpu, labels, plots, truncations, and warnings.
    let doc: serde_json::Value = serde_json::from_str(&run(&["--json"])).expect("valid json");
    assert_eq!(doc["metadata"]["throttles"], 3);
    assert_eq!(doc["syscalls"]["total_calls"], 102);
    assert_eq!(doc["syscalls"]["calls"].as_array().unwrap().len(), 7);
    assert_eq!(doc["syscalls"]["sites_sampled_calls"], 2);
    assert_eq!(doc["off_cpu"]["blocked_ns"], 250_000_000_u64);
    assert_eq!(doc["off_cpu"]["preempted_ns"], 50_000_000_u64);
    assert_eq!(doc["off_cpu"]["total_ns"], 300_000_000_u64);
    assert_eq!(doc["off_cpu"]["threads"][0]["tid"], 51);
    assert_eq!(doc["labels"][0]["key"], "route");
    assert_eq!(doc["labels"][0]["value"], "/orders");
    assert_eq!(doc["labels"][0]["spans"], 1);
    assert_eq!(doc["plots"][0]["name"], "heap_mb");
    assert_eq!(doc["plots"][0]["count"], 2);
    assert_eq!(doc["plots"][0]["min"], 64.0);
    assert_eq!(doc["plots"][0]["max"], 96.0);
    assert_eq!(doc["plots"][0]["mean"], 80.0);
    assert_eq!(doc["plots"][0]["last"], 96.0);
    let truncs = doc["truncations"].as_array().unwrap();
    assert!(
        truncs
            .iter()
            .any(|t| t["reason"] == "interpreted frames ended early" && t["count"] == 12),
        "{truncs:?}"
    );
    let warnings = doc["warnings"].as_array().unwrap();
    assert!(
        warnings.iter().any(|w| w
            .as_str()
            .is_some_and(|s| s.contains("throttled sampling 3 times"))),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w
            .as_str()
            .is_some_and(|s| s.contains("12 samples hit the interpreted stack frame limit"))),
        "{warnings:?}"
    );
    assert!(
        warnings.iter().any(|w| w.as_str().is_some_and(|s| s
            .contains("Python and JavaScript functions are unnamed")
            && s.contains("setcap")
            && !s.contains("--snapshots"))),
        "{warnings:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn chain_limit_truncation_does_not_suggest_larger_stack_bytes() {
    use microscope_data::capture::builder::CaptureBuilder;
    use microscope_data::capture::records::{AccountKind, FrameKind, NONE, Truncation};
    use microscope_engine::model::{Pid, Tid};
    use microscope_engine::profiler::Profile;

    let mut builder = CaptureBuilder::new();
    builder.setting("program", "python3");
    builder.setting("weight", "nanoseconds");
    let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
    let frame = builder.frame(FrameKind::Native, NONE, 0x1000, 0);
    let stack = builder.stack(&[frame]);
    builder.sample(thread, 100, 1_000_000, stack, NONE);
    builder.count(
        AccountKind::Truncated as u32 + Truncation::ChainLimit as u32,
        7,
    );
    let mut bytes = Vec::new();
    microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
    let profile = Profile::from_bytes(&bytes).unwrap().profile;

    let mut out = Vec::new();
    super::render::ordinary_report(
        &profile,
        &super::args::ReportArgs::default_for(std::path::PathBuf::new()),
        &mut out,
    )
    .expect("report");
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("7 stacks went past the"),
        "expected chain-limit note:\n{text}"
    );
    assert!(
        !text.contains("stack-bytes"),
        "chain-limit note must not suggest stack-bytes:\n{text}"
    );
}

#[test]
fn base_diff_warns_on_single_runs_and_shows_spread_for_repeated_runs() {
    use microscope_data::capture::builder::{CaptureBuilder, LineInput};
    use microscope_data::capture::records::{FrameKind, NONE};
    use microscope_engine::model::{Pid, Tid};
    use microscope_engine::profiler::Profile;

    let make_run = |pid: u32, weight_ns: u64| -> Profile {
        let mut builder = CaptureBuilder::new();
        builder.setting("weight", "nanoseconds");
        let module = builder.module("/usr/bin/app", None, [0; 16], 0x1000);
        let thread = builder.thread(Pid::new(pid), Tid::new(pid), 0);
        let frame = builder.frame(FrameKind::Native, module, 0x100, 0);
        builder.symbolize(
            frame,
            module,
            &[LineInput {
                function: "work",
                file: None,
                line: 0,
                column: 0,
                declared: None,
                role: 0,
            }],
        );
        let stack = builder.stack(&[frame]);
        builder.sample(thread, 10, weight_ns, stack, NONE);
        let mut bytes = Vec::new();
        microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
        Profile::from_bytes(&bytes).unwrap().profile
    };

    let render_diff = |base: &Profile, current: &Profile| -> String {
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
            },
            &mut out,
        )
        .expect("write diff");
        String::from_utf8(out).unwrap()
    };

    // 1. Single runs warn that there is no noise estimate.
    let single = render_diff(&make_run(1, 1_000_000_000), &make_run(2, 900_000_000));
    assert!(
        single.contains("comparing single runs with no run-to-run noise estimate"),
        "expected single-run noise warning:\n{single}"
    );

    // 2. Repeated runs with noisy overlapping distributions report spread AND warn within variance.
    let noisy_base = Profile::merge_runs(&[
        make_run(1, 900_000_000),
        make_run(2, 1_000_000_000),
        make_run(3, 1_100_000_000),
    ])
    .expect("merge noisy base");
    let noisy_after = Profile::merge_runs(&[
        make_run(4, 880_000_000),
        make_run(5, 980_000_000),
        make_run(6, 1_080_000_000),
    ])
    .expect("merge noisy after");
    let noisy_diff = render_diff(&noisy_base, &noisy_after);
    assert!(
        noisy_diff.contains("Spread across runs: before 3 runs")
            && noisy_diff.contains("after 3 runs")
            && noisy_diff.contains("within run-to-run variance"),
        "expected spread and within-variance note:\n{noisy_diff}"
    );

    // 3. Repeated runs with clearly separated means report spread WITHOUT the within-variance note.
    let clean_base = Profile::merge_runs(&[
        make_run(1, 990_000_000),
        make_run(2, 1_000_000_000),
        make_run(3, 1_010_000_000),
    ])
    .expect("merge clean base");
    let clean_after = Profile::merge_runs(&[
        make_run(4, 490_000_000),
        make_run(5, 500_000_000),
        make_run(6, 510_000_000),
    ])
    .expect("merge clean after");
    let clean_diff = render_diff(&clean_base, &clean_after);
    assert!(
        clean_diff.contains("Spread across runs: before 3 runs")
            && !clean_diff.contains("within run-to-run variance"),
        "expected spread without within-variance note:\n{clean_diff}"
    );
}
