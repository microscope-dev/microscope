use std::time::Duration;

#[cfg(target_os = "linux")]
#[test]
fn a_program_ending_before_its_first_task_snapshot_explains_the_empty_result() {
    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/profile-kernel");
    let mut command = std::process::Command::new(program);
    command.arg("2000000");
    let recording = crate::profiler::record(
        command,
        &super::RecordOptions {
            snapshots: Some(Duration::from_secs(60)),
            stopping: super::super::Stopping::Allowed,
            ..super::RecordOptions::default()
        },
    )
    .expect("record short target");
    assert!(recording.status.success());
    let (taken, _, failed) = recording.profile.task_snapshots();
    assert_eq!((taken, failed), (0, 0));
    let notes = recording.profile.task_snapshot_problems();
    assert!(
        notes
            .iter()
            .any(|(_, note)| note.contains("no task snapshot was taken before recording ended")),
        "{notes:?}"
    );
}

#[cfg(target_os = "linux")]
struct Caller {
    asking: std::io::PipeWriter,
    answers: std::io::BufReader<std::io::PipeReader>,
}

#[cfg(target_os = "linux")]
impl Caller {
    fn launch(ring_pages: usize) -> (super::perf::Launched, Self, super::perf::EventOptions) {
        use nix::sched::{CpuSet, sched_getaffinity, sched_setaffinity};
        use nix::unistd::Pid;

        let allowed = sched_getaffinity(Pid::from_raw(0)).expect("read allowed CPUs");
        let cpu = (0..CpuSet::count())
            .find(|&cpu| allowed.is_set(cpu).unwrap_or(false))
            .expect("an allowed CPU");
        let mut affinity = CpuSet::new();
        affinity.set(cpu).expect("select one CPU");
        let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/profile-calls");
        let (source, _) = super::perf_source(
            &program,
            &super::SampleSource::Function {
                symbol: "hot".into(),
            },
            None,
            1,
        )
        .expect("find hot");
        let options = super::perf::EventOptions {
            source,
            extra_sources: Vec::new(),
            stack_bytes: 32768,
            bpf_stacks: false,
            kernel: false,
            ring_pages,
            switches: false,
        };
        let (asked, asking) = std::io::pipe().expect("a pipe");
        let (answers, answering) = std::io::pipe().expect("a pipe");
        let mut command = std::process::Command::new(program);
        command.arg("-").stdin(asked).stdout(answering);
        let launched = super::perf::launch(
            command,
            &options,
            &super::perf::LaunchOptions {
                no_address_randomization: true,
                syscall_filter: None,
                cpus: None,
            },
            |pid, _| {
                sched_setaffinity(Pid::from_raw(pid.cast_signed()), &affinity)
                    .map_err(|error| error.to_string())
            },
        )
        .expect("launch the program");
        let caller = Self {
            asking,
            answers: std::io::BufReader::new(answers),
        };

        (launched, caller, options)
    }

    fn call(&mut self, events: &super::perf::Events, calls: u64) {
        use std::io::{BufRead as _, Write as _};

        events.holding_the_reader(|| {
            writeln!(self.asking, "{calls}").expect("ask for calls");
            let mut answer = String::new();
            self.answers
                .read_line(&mut answer)
                .expect("hear the calls end");
            assert_eq!(answer, "called\n", "{calls} calls");
        });
    }
}

#[cfg(target_os = "linux")]
fn read_everything(events: &super::perf::Events) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !events.rings_read() {
        assert!(
            std::time::Instant::now() < deadline,
            "the reader left records in the rings: {} bytes queued, {:?}",
            events.queued(),
            events.counts()
        );
        std::thread::sleep(Duration::from_micros(100)); // sleep-ok: poll
    }
}

#[cfg(target_os = "linux")]
#[test]
fn breakpoint_samples_are_read_while_processing_is_busy() {
    let (
        super::perf::Launched {
            events, exit, gate, ..
        },
        mut caller,
        _,
    ) = Caller::launch(32);
    let status = events
        .read_while(|| {
            gate.open().expect("open the gate");
            for _ in 0..6 {
                caller.call(&events, 1);
                read_everything(&events);
            }
            drop(caller);
            exit.join()
        })
        .expect("the waiter ends")
        .expect("the program exits");
    assert!(status.success(), "{status}");
    let counts = events.counts();
    assert_eq!(counts.counted, 6, "every call is counted: {counts:?}");
    assert_eq!(counts.lost_samples, 0, "{counts:?}");
    assert_eq!(events.behind(Some(super::monotonic())), []);

    let mut records = Vec::new();
    events.drain(&mut records);
    let mut remaining = records.as_slice();
    let mut samples = 0;
    while let Some(record) = super::perf::decode::next(remaining) {
        let (record, bytes) = record.expect("a whole perf record");
        if matches!(record, super::perf::decode::Record::Sample(_)) {
            samples += 1;
        }
        remaining = &remaining[bytes..];
    }
    assert!(remaining.is_empty(), "no partial record remains");
    assert_eq!(samples, 6, "every counted call has its sample");
}

#[cfg(target_os = "linux")]
#[test]
fn collection_at_a_low_rate_stops_at_once() {
    let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/profile-calls");
    let options = super::perf::EventOptions {
        source: super::perf::Source::Clock {
            period: Duration::from_millis(20),
        },
        extra_sources: Vec::new(),
        stack_bytes: 1024,
        bpf_stacks: false,
        kernel: false,
        ring_pages: 8,
        switches: false,
    };
    let mut command = std::process::Command::new(program);
    command.arg("1000000000");
    let super::perf::Launched {
        events,
        exit,
        killer,
        gate,
        ..
    } = super::perf::launch(
        command,
        &options,
        &super::perf::LaunchOptions {
            no_address_randomization: true,
            syscall_filter: None,
            cpus: None,
        },
        |_, _| Ok(()),
    )
    .expect("launch the program");
    let stopping = events.read_while(|| {
        gate.open().expect("open the gate");
        std::thread::sleep(Duration::from_millis(30)); // sleep-ok: workload
        std::time::Instant::now()
    });
    let stopped = stopping.elapsed();
    killer.kill();
    let _ = exit.join();
    assert!(stopped < Duration::from_millis(20), "took {stopped:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_full_breakpoint_queue_keeps_counting_calls() {
    let (
        super::perf::Launched {
            mut events,
            exit,
            gate,
            ..
        },
        mut caller,
        options,
    ) = Caller::launch(128);
    let queue = 256 * 1024;
    events.set_queue_bytes(queue);
    let status = events
        .read_while(|| {
            gate.open().expect("open the gate");
            let mut calls = 0;
            while events.queued() < queue {
                caller.call(&events, 1);
                calls += 1;
                read_everything(&events);
            }
            caller.call(&events, 20000 - calls);
            drop(caller);
            exit.join()
        })
        .expect("the waiter ends")
        .expect("the program exits");
    assert!(status.success(), "{status}");
    let counts = events.counts();
    assert_eq!(counts.counted, 20000, "{counts:?}");
    assert!(counts.lost_samples > 0, "the queue overflows: {counts:?}");
    assert_eq!(events.behind(Some(super::monotonic())), []);
    let mut records = Vec::new();
    events.drain(&mut records);
    assert!(
        records.len() >= queue,
        "the queue filled: {} bytes, {counts:?}",
        records.len()
    );
    let ring = options.ring_pages * 4096;
    assert!(
        records.len() <= queue + 2 * ring,
        "collection is bounded: {}",
        records.len()
    );
}

#[test]
fn jsc_command_detection_and_jitdump_dir_cleanup() {
    use std::process::Command;

    assert!(super::is_jsc_command(&Command::new("jsc")));
    assert!(super::is_jsc_command(&Command::new("/opt/bin/jsc-debug")));
    let mut wrapped_jsc = Command::new("taskset");
    wrapped_jsc.args(["-c", "2", "/opt/bin/jsc", "bench.js"]);
    assert!(super::is_jsc_command(&wrapped_jsc));
    assert!(!super::is_jsc_command(&Command::new("python3")));
    // Non-existent paths named "bun" are not trusted by filename alone.
    assert!(!super::is_jsc_command(&Command::new(
        "/nonexistent/path/bun"
    )));
    let mut non_jsc_wrapped = Command::new("taskset");
    non_jsc_wrapped.args(["-c", "2", "/bin/true"]);
    assert!(!super::is_jsc_command(&non_jsc_wrapped));

    if let Some(bun_root) = std::env::var_os("MICROSCOPE_BUN") {
        let bun = std::path::PathBuf::from(bun_root).join("1.5.0/bun");
        if bun.is_file() {
            assert!(super::is_jsc_command(&Command::new(&bun)));
            assert!(super::is_bun_command(&Command::new(&bun)));

            let mut wrapped = Command::new("env");
            wrapped.args(["FOO=1", &bun.to_string_lossy(), "run", "bench.js"]);
            assert!(super::is_jsc_command(&wrapped));
            assert!(super::is_bun_command(&wrapped));

            // Renamed hardlink / copy and shebang script pointing to Bun.
            let tmp =
                std::env::temp_dir().join(format!("microscope-bun-detect-{}", std::process::id()));
            let _ = std::fs::create_dir_all(&tmp);
            let script = tmp.join("run-app");
            std::fs::write(&script, format!("#!{}\nconsole.log(1);\n", bun.display()))
                .expect("write shebang script");
            assert!(super::is_jsc_command(&Command::new(&script)));
            assert!(super::is_bun_command(&Command::new(&script)));
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }

    let dir = super::JitDumpDir::create().expect("create temp jitdump dir");
    let path = dir.path.clone();
    assert!(path.is_dir());
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .expect("utf-8 jitdump dir name");
    let suffix = name
        .strip_prefix("microscope-jitdump-")
        .expect("jitdump prefix");
    assert_eq!(
        suffix.len(),
        32,
        "expected 128-bit random hex suffix: {name}"
    );
    assert!(suffix.bytes().all(|b| b.is_ascii_hexdigit()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&path)
                .expect("jitdump metadata")
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }
    let dir2 = super::JitDumpDir::create().expect("create second temp jitdump dir");
    assert_ne!(dir.path, dir2.path);
    drop(dir2);
    drop(dir);
    assert!(!path.exists(), "JitDumpDir must clean up on drop");
}

#[test]
fn layout_refusal_classifies_python_v8_and_go_by_typed_runtime() {
    use super::super::interpreted::WalkedRuntime;

    assert_eq!(
        super::layout_refusal_setting(WalkedRuntime::Go, 42, "map update failed"),
        ("go 42".to_owned(), "not read: map update failed".to_owned())
    );
    assert_eq!(
        super::layout_refusal_setting(WalkedRuntime::V8, 99, "bpf map full"),
        (
            "v8 runtime pid 99".to_owned(),
            "unsupported: bpf map full".to_owned()
        )
    );
    assert_eq!(
        super::layout_refusal_setting(WalkedRuntime::Python, 7, "unsupported version"),
        (
            "python 7".to_owned(),
            "not read: unsupported version".to_owned()
        )
    );
}

#[test]
fn a_live_read_that_ends_after_the_next_was_due_says_so() {
    let ms = Duration::from_millis;
    let every = ms(1);
    assert!(super::fell_behind(ms(0), Duration::from_micros(300), every).is_none());
    assert!(
        super::fell_behind(ms(0), ms(3), every).is_some(),
        "took long"
    );
    let late = super::fell_behind(ms(3), Duration::from_micros(200), every);
    assert!(
        late.is_some_and(|note| note.starts_with("a live read took")),
        "began late"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn opportunistic_cycles_falls_back_to_cpu_clock_on_permission_or_missing_pmu() {
    use super::super::{PreciseLevel, ProfileEvent, RecordNote, RecordOptions, SampleSource};
    use super::perf::SamplingPrecision;

    for errno in [
        nix::libc::EACCES,
        nix::libc::EPERM,
        nix::libc::ENOENT,
        nix::libc::EOPNOTSUPP,
    ] {
        let mut opts = RecordOptions {
            source: SampleSource::Event {
                event: ProfileEvent::Cycles,
                period: None,
                rate: 999,
            },
            fallback_to_clock: true,
            ..RecordOptions::default()
        };
        let note = opts
            .resolve_cycles_fallback_with(|_| Err(std::io::Error::from_raw_os_error(errno)))
            .expect("fallback note");
        assert_eq!(opts.source, SampleSource::Clock { rate: 999 });
        assert!(!opts.fallback_to_clock);
        let reason = opts
            .cycles_fallback_reason
            .as_deref()
            .expect("recorded fallback reason");
        assert!(reason.contains("fell back to cpu-clock"), "{reason}");
        assert_eq!(
            note,
            RecordNote::CyclesFallback {
                why: reason.to_owned()
            }
        );
    }

    // A probe that opens keeps hardware cycles, unless they are IBS's.
    let opened = |precision, period| {
        let mut opts = RecordOptions {
            source: SampleSource::Event {
                event: ProfileEvent::Cycles,
                period,
                rate: 999,
            },
            fallback_to_clock: true,
            ..RecordOptions::default()
        };
        let note = opts.resolve_cycles_fallback_with(|_| Ok(precision));
        assert_eq!((note, &opts.cycles_fallback_reason), (None, &None));
        assert!(!opts.fallback_to_clock);
        (opts.source, opts.extra_events)
    };
    let cycles = |period| SampleSource::Event {
        event: ProfileEvent::Cycles,
        period,
        rate: 999,
    };
    let (ibs, pebs) = (
        SamplingPrecision::AmdIbs,
        SamplingPrecision::PreciseIp(PreciseLevel::Three),
    );
    assert_eq!(opened(pebs, None), (cycles(None), vec![]));
    assert_eq!(
        opened(ibs, None),
        (SampleSource::Clock { rate: 999 }, vec![])
    );
    // A clock has no cycles to count a period of.
    assert_eq!(opened(ibs, Some(100_000)), (cycles(Some(100_000)), vec![]));

    // Explicit cycles (fallback_to_clock = false) does not fall back.
    let mut explicit = RecordOptions {
        source: SampleSource::Event {
            event: ProfileEvent::Cycles,
            period: None,
            rate: 999,
        },
        fallback_to_clock: false,
        ..RecordOptions::default()
    };
    assert!(
        explicit
            .resolve_cycles_fallback_with(|_| {
                Err(std::io::Error::from_raw_os_error(nix::libc::ENOENT))
            })
            .is_none()
    );
    assert_eq!(
        explicit.source,
        SampleSource::Event {
            event: ProfileEvent::Cycles,
            period: None,
            rate: 999,
        }
    );
}

#[test]
fn the_dev_preset_stack_copy_matches_each_platform() {
    use super::super::{DEEP_STACK_COPY, DEV_STACK_COPY, MAX_RATE_STACK_COPY, Preset, StackCopy};
    use crate::TargetOs::{Linux, Macos};

    for (preset, os, expected) in [
        (Preset::Development, Linux, StackCopy::Bytes(DEV_STACK_COPY)),
        (
            Preset::Development,
            Macos,
            StackCopy::Bytes(DEEP_STACK_COPY),
        ),
        (Preset::Production, Linux, StackCopy::Auto),
        (Preset::Production, Macos, StackCopy::Auto),
        (
            Preset::Maximum,
            Linux,
            StackCopy::Bytes(MAX_RATE_STACK_COPY),
        ),
    ] {
        assert_eq!(preset.stack_copy_for(os), expected, "{preset:?} on {os:?}");
    }
}

#[test]
fn raw_events_read_like_perfs_and_keep_their_names() {
    use super::super::ProfileEvent;

    for (text, config, name) in [
        ("r0224", 0x224, "r0224"),
        ("r00c3", 0xc3, "r00c3"),
        ("rC3", 0xc3, "r00c3"),
        ("rffffffffffffffff", u64::MAX, "rffffffffffffffff"),
    ] {
        let event = ProfileEvent::from_name(text);
        assert_eq!(event, Some(ProfileEvent::Raw(config)), "{text}");
        assert_eq!(ProfileEvent::Raw(config).name(), name);
        assert_eq!(ProfileEvent::from_name(name), event);
    }

    for wrong in ["r", "rxyz", "r+224", "r 224", "0224", "r00000000000000224"] {
        assert_eq!(ProfileEvent::from_name(wrong), None, "{wrong}");
    }
}

#[test]
fn only_a_rate_the_kernel_would_refuse_is_lowered_to_its_limit() {
    use super::super::{ProfileEvent, RecordNote, RecordOptions, SampleSource};

    let event = |event, period, rate| SampleSource::Event {
        event,
        period,
        rate,
    };
    let cycles = |rate| event(ProfileEvent::Cycles, None, rate);
    let limited = |source: SampleSource, limit| {
        let mut options = RecordOptions {
            source,
            ..RecordOptions::default()
        };
        let note = options.limit_rate(limit);
        (options.source, note)
    };

    // 80% safe headroom below kernel.perf_event_max_sample_rate: 2000 -> 1600, 6000 -> 4800.
    let note = RecordNote::RateLimited {
        asked: 4999,
        limit: 1600,
    };
    assert_eq!(
        limited(cycles(4999), Some(2000)),
        (cycles(1600), Some(note.clone()))
    );
    assert_eq!(
        limited(event(ProfileEvent::CpuClock, None, 4999), Some(2000)),
        (
            event(ProfileEvent::CpuClock, None, 1600),
            Some(note.clone())
        )
    );
    assert_eq!(
        limited(SampleSource::Clock { rate: 4999 }, Some(2000)),
        (SampleSource::Clock { rate: 1600 }, Some(note))
    );
    assert_eq!(
        limited(cycles(9999), Some(6000)),
        (
            cycles(4800),
            Some(RecordNote::RateLimited {
                asked: 9999,
                limit: 4800,
            })
        )
    );
    // Tiny kernel ceiling never caps to 0 Hz.
    assert_eq!(
        limited(cycles(10), Some(1)),
        (
            cycles(1),
            Some(RecordNote::RateLimited {
                asked: 10,
                limit: 1,
            })
        )
    );

    for (source, limit) in [
        (cycles(1600), Some(2000)),
        (SampleSource::Clock { rate: 1600 }, Some(2000)),
        (event(ProfileEvent::CpuClock, None, 1600), Some(2000)),
        (cycles(4999), None),
        (SampleSource::Clock { rate: 4999 }, None),
        (event(ProfileEvent::Cycles, Some(4999), 4999), Some(2000)),
        (event(ProfileEvent::CpuClock, Some(4999), 4999), Some(2000)),
        (event(ProfileEvent::PageFaults, None, 4999), Some(2000)),
    ] {
        assert_eq!(limited(source.clone(), limit), (source, None));
    }
}

#[test]
fn syscalls_unavailable_note_prints_setcap_only_when_privileges_missing() {
    let missing_caps = super::RecordNote::SyscallsUnavailable {
        why: "this process has neither CAP_BPF nor CAP_PERFMON".into(),
        needs_capabilities: true,
    }
    .to_string();
    assert!(
        missing_caps.contains(&crate::backend::syscall_engines::bpf::setcap_command()),
        "{missing_caps}"
    );

    let missing_btf = super::RecordNote::SyscallsUnavailable {
        why: "the kernel's BTF, /sys/kernel/btf/vmlinux, is missing".into(),
        needs_capabilities: false,
    }
    .to_string();
    assert!(!missing_btf.contains("setcap"), "{missing_btf}");
}

#[test]
fn attached_perf_source_applies_live_program_bias_for_function_breakpoints() {
    use super::super::{RecordOptions, SampleSource};

    let pid = std::process::id();
    let Some(live_bias) = super::perf::program_bias(pid) else {
        return;
    };
    let options = RecordOptions {
        source: SampleSource::Function {
            symbol: "main".into(),
        },
        ..RecordOptions::default()
    };
    let (_program, source, calls) =
        super::attached_perf_source(pid, &options).expect("resolve main in current test binary");
    let calls = calls.expect("breakpoint plan");
    assert_eq!(calls.bias, live_bias);
    assert!(matches!(
        source,
        super::perf::Source::Breakpoint { address, .. } if address == calls.loaded().get()
    ));
}

#[test]
fn macos_record_options_resolution_matches_platform_contract() {
    use super::super::{
        Preset, ProfileEvent, RecordOptions, SampleSource, Stopping, SyscallLevel, Walk,
    };
    use crate::target::capability::PlatformCapabilities;

    let macos = PlatformCapabilities::for_os(crate::TargetOs::Macos);

    // 1. Default record on macOS: opportunistic cycles silently switches to clock
    //    without printing a hardware PMU warning; explicit `--event cycles` fails.
    let mut default_opts = RecordOptions {
        source: SampleSource::Event {
            event: ProfileEvent::Cycles,
            period: None,
            rate: 999,
        },
        fallback_to_clock: true,
        ..RecordOptions::preset(Preset::Development)
    };
    default_opts.syscalls.level = SyscallLevel::of_for(Preset::Development, &macos);
    let notes = default_opts
        .resolve_for(&macos)
        .expect("default macOS options resolve cleanly");
    assert_eq!(default_opts.source, SampleSource::Clock { rate: 999 });
    assert_eq!(default_opts.syscalls.level, SyscallLevel::Off);
    assert_eq!(default_opts.walk, Walk::IfAble);
    assert_eq!(default_opts.cycles_fallback_reason, None);
    assert!(
        !notes
            .iter()
            .any(|n| matches!(n, super::RecordNote::CyclesFallback { .. })),
        "default macOS record must not emit hardware PMU cycle warning: {notes:?}"
    );

    let mut explicit_cycles = RecordOptions {
        source: SampleSource::Event {
            event: ProfileEvent::Cycles,
            period: None,
            rate: 999,
        },
        fallback_to_clock: false,
        ..RecordOptions::preset(Preset::Development)
    };
    let cycles_err = explicit_cycles
        .resolve_for(&macos)
        .expect_err("explicit --event cycles rejected on macOS")
        .to_string();
    assert!(
        cycles_err.contains("hardware PMU cycle sampling is not supported on macOS"),
        "unexpected error: {cycles_err}"
    );

    // 2. Explicit --syscalls counts fails with exact Section 2 wording.
    let mut counts_opts = RecordOptions::preset(Preset::Development);
    counts_opts.syscalls.level = SyscallLevel::Counts;
    counts_opts.syscalls.asked = true;
    let err = counts_opts
        .resolve_for(&macos)
        .expect_err("explicit counts rejected on macOS")
        .to_string();
    assert!(
        err.contains(
            "--syscalls counts is not supported on macOS: low-overhead syscall counting requires Linux eBPF; use --syscalls calls (or --syscall-filter) instead"
        ),
        "unexpected error: {err}"
    );

    // 3. --function is refused by name, not for what it would need of the launch.
    let mut function_opts = RecordOptions {
        source: SampleSource::Function {
            symbol: "main".into(),
        },
        ..RecordOptions::preset(Preset::Development)
    };
    let err = function_opts
        .resolve_for(&macos)
        .expect_err("--function rejected on macOS")
        .to_string();
    assert!(
        err.starts_with("--function is not supported on macOS"),
        "unexpected error: {err}"
    );

    // 4. Explicit --syscalls calls + --snapshots works without --allow-stopping.
    let mut calls_opts = RecordOptions::preset(Preset::Development);
    calls_opts.syscalls.level = SyscallLevel::Calls;
    calls_opts.syscalls.asked = true;
    calls_opts.snapshots = Some(std::time::Duration::from_millis(50));
    calls_opts.stopping = Stopping::Never;
    let notes = calls_opts
        .resolve_for(&macos)
        .expect("calls + snapshots allowed on macOS without --allow-stopping");
    assert_eq!(
        calls_opts.syscalls.engine,
        super::super::syscall_trace::SyscallEngine::Breakpoints
    );
    assert!(notes.contains(&super::RecordNote::SyscallsBreakpoints));
    let breakpoint_note = super::RecordNote::SyscallsBreakpoints.to_string();
    assert!(
        breakpoint_note.contains("~45-50 us per traced call"),
        "unexpected macOS syscall overhead note: {breakpoint_note}"
    );

    // 5. --preset prod allows 99 Hz sampling, rejects explicit --syscalls.
    assert_eq!(Preset::Production.rate_for(crate::TargetOs::Macos), 99);
    let mut prod_opts = RecordOptions::preset(Preset::Production);
    prod_opts.syscalls.level = SyscallLevel::Off;
    prod_opts
        .resolve_for(&macos)
        .expect("prod preset without syscalls succeeds on macOS");

    let mut prod_syscalls = RecordOptions::preset(Preset::Production);
    prod_syscalls.syscalls.level = SyscallLevel::Calls;
    prod_syscalls.syscalls.asked = true;
    assert!(prod_syscalls.resolve_for(&macos).is_err());
}

#[test]
fn attached_events_are_only_held_on_linux() {
    use super::super::{Preset, RecordOptions, Walk};

    let prod = RecordOptions::preset(Preset::Production);
    assert!(super::should_hold_attached_events_for(
        crate::TargetOs::Linux,
        &prod
    ));
    assert!(!super::should_hold_attached_events_for(
        crate::TargetOs::Macos,
        &prod
    ));

    let plain = RecordOptions {
        kernel_stacks: super::super::KernelStacks::Off,
        walk: Walk::Never,
        ..RecordOptions::default()
    };
    assert!(!super::should_hold_attached_events_for(
        crate::TargetOs::Linux,
        &plain
    ));
    assert!(!super::should_hold_attached_events_for(
        crate::TargetOs::Macos,
        &plain
    ));
}

#[test]
fn exec_forgets_pre_exec_early_python_layout_and_picks_up_new_image() {
    use crate::debug_info::DebugFileSearch;
    use crate::model::{Pid, Tid};
    use crate::profiler::record::Processor;
    use crate::target::sample_event::SampleEvent;
    use object::{Object as _, ObjectSegment as _};
    use std::os::unix::ffi::OsStrExt as _;
    use std::os::unix::fs::MetadataExt as _;

    let lib = std::env::var_os("MICROSCOPE_CPYTHON")
        .and_then(|dir| {
            std::fs::canonicalize(std::path::PathBuf::from(dir).join("3.12/python")).ok()
        })
        .and_then(|py| {
            py.parent()?
                .parent()
                .map(|root| root.join("lib/libpython3.12.so.1.0"))
        })
        .filter(|path| path.is_file());
    let Some(lib) = lib else {
        return;
    };
    let Ok(meta) = std::fs::metadata(&lib) else {
        return;
    };
    let bytes = std::fs::read(&lib).expect("read libpython");
    let elf = object::File::parse(bytes.as_slice()).expect("parse libpython");
    let text_offset = elf
        .segments()
        .find(
            |seg| matches!(seg.flags(), object::SegmentFlags::Elf { p_flags } if p_flags & 1 != 0),
        )
        .expect("executable segment")
        .file_range()
        .0;

    let mut processor = Processor::new(DebugFileSearch::default(), 64);
    processor.interpret(vec![42]);
    let pid = std::process::id();
    let path_bytes = lib.as_os_str().as_bytes().to_vec();
    let len = meta.len().saturating_sub(text_offset);

    // Pre-exec Python image mapped at t = 1_000.
    processor.ingest_events(
        vec![SampleEvent::Mmap {
            pid: Pid::new(pid),
            start: 0x7f00_0000_0000 + text_offset,
            length: len,
            file_offset: text_offset,
            inode: Some(meta.ino()),
            executable: true,
            path: path_bytes.clone(),
            time: 1_000,
        }],
        None,
    );
    let first = processor.walked_early();
    assert_eq!(first.len(), 1, "expected pre-exec early Python layout");

    // Process calls exec at t = 2_000 and maps Python at a new base address.
    processor.ingest_events(
        vec![
            SampleEvent::Comm {
                pid: Pid::new(pid),
                tid: Tid::new(pid),
                name: b"python3.12".to_vec(),
                exec: true,
                time: 2_000,
            },
            SampleEvent::Mmap {
                pid: Pid::new(pid),
                start: 0x7f01_0000_0000 + text_offset,
                length: len,
                file_offset: text_offset,
                inode: Some(meta.ino()),
                executable: true,
                path: path_bytes,
                time: 2_000,
            },
        ],
        None,
    );
    let second = processor.walked_early();
    assert_eq!(
        second.len(),
        1,
        "exec must forget pre-exec early layout so post-exec mmap emits a new layout"
    );
    let runtime_addr = |walked: &crate::profiler::interpreted::Walked| match &walked.layout {
        Ok(crate::profiler::interpreted::Layout::Python(layout)) => layout.runtime,
        other => panic!("expected Python layout, got {other:?}"),
    };
    assert_ne!(
        runtime_addr(&first[0]),
        runtime_addr(&second[0]),
        "post-exec layout must reflect the new image load address"
    );
}
