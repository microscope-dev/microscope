use crate::support;

use std::process::{Command, Stdio};

use microscope::profiler::{CallTree, Granularity, Keys, Profile, Query, StackView};
use microscope::syscalls::TraceEvent;
use support::{Scenario, ScratchDir};

/// Whether we have `CAP_SYS_ADMIN`, or both `CAP_PERFMON` and `CAP_BPF`.
fn may_sample_the_kernel() -> bool {
    let status = std::fs::read_to_string("/proc/self/status").expect("own capabilities");
    let caps = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:\t"))
        .and_then(|value| u64::from_str_radix(value, 16).ok())
        .expect("capability bits");
    caps & (1 << 21) != 0 || caps & ((1 << 38) | (1 << 39)) == ((1 << 38) | (1 << 39))
}

#[test]
fn kernel_sampling_without_privileges_explains_how_to_enable_it() {
    if may_sample_the_kernel() {
        return;
    }
    let scratch = ScratchDir::new("profiler-kernel-denied");
    let bin = crate::support::microscope_bin();
    let expected_exe = std::fs::canonicalize(&bin).unwrap_or_else(|_| bin.clone());
    let output = Command::new(&bin)
        .args([
            "record",
            "--kernel-stacks",
            "-o",
            "denied.usprof",
            "--",
            "/bin/true",
        ])
        .current_dir(scratch.path())
        .stdin(Stdio::null())
        .output()
        .expect("request kernel sampling without privileges");
    assert!(!output.status.success());
    let message = String::from_utf8_lossy(&output.stderr);
    assert!(message.contains("CAP_PERFMON"), "{message}");
    assert!(
        message.contains("perf_event_paranoid") || message.contains("CAP_BPF"),
        "{message}"
    );
    assert!(
        message.contains(&format!(
            "sudo setcap cap_bpf,cap_perfmon+ep {}",
            expected_exe.display()
        )),
        "{message}"
    );
    assert!(!message.contains("microscope-bpf"), "{message}");
    assert!(!scratch.path().join("denied.usprof").exists());
}

/// By default, `kernel.perf_event_paranoid` is 2, which refuses an unprivileged event that
/// covers the kernel or every process.
#[cfg(debug_assertions)]
#[test]
fn recording_without_kernel_stacks_opens_only_what_an_unprivileged_user_may() {
    const EXCLUDE_KERNEL: u64 = 1 << 5;

    if may_sample_the_kernel() {
        return;
    }
    let scratch = ScratchDir::new("profiler-unprivileged");
    let mut idle = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("start a program to attach to");
    let pid = idle.id().to_string();

    let targets: [(&str, &[&str]); 3] = [
        ("launch", &["--", "/bin/true"]),
        ("launch-cycles", &["--event", "cycles", "--", "/bin/true"]),
        (
            "attach",
            &["--preset", "prod", "--duration", "1ms", "-p", &pid],
        ),
    ];
    for (name, target) in targets {
        let log = scratch.path().join(name);
        let output = Command::new(crate::support::microscope_bin())
            .env("MICROSCOPE_FLIGHT_RECORDING", &log)
            .args(["record", "-o", "out.usprof"])
            .args(target)
            .current_dir(scratch.path())
            .stdin(Stdio::null())
            .output()
            .expect("run microscope record");
        let optional = name == "launch-cycles";
        if !optional {
            assert!(output.status.success(), "{name}: {output:?}");
        }

        let log = std::fs::read_to_string(&log).expect("read the flight recording");
        let opens: Vec<_> = log
            .lines()
            .filter_map(|line| line.split_once("perf open: "))
            .map(|(_, open)| open)
            .collect();
        if !optional || output.status.success() {
            assert!(
                opens.len() >= 2,
                "{name}: a sampler and its sideband: {log}"
            );
        }
        for open in opens {
            let flags = open
                .split_once("flags 0x")
                .and_then(|(_, rest)| u64::from_str_radix(rest.split(' ').next()?, 16).ok())
                .expect("the event's flags");
            assert_ne!(flags & EXCLUDE_KERNEL, 0, "{name}: {open}");
            assert!(!open.contains("pid -1 "), "{name}: {open}");
        }
    }

    drop(idle.stdin.take());
    idle.wait().expect("the program ends");
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; use MICROSCOPE_BPF_LAUNCHER"]
#[expect(clippy::too_many_lines)]
fn kernel_read_samples_cover_cpu_time_and_keep_the_calling_user_stack() {
    let launcher = std::env::var_os("MICROSCOPE_BPF_LAUNCHER").expect("the BPF launcher");
    let scratch = ScratchDir::new("profiler-kernel");
    let mut profiles = Vec::new();
    for kernel in [false, true] {
        let path = scratch.path().join(format!("{kernel}.usprof"));
        let mut command = Command::new(&launcher);
        command
            .arg(crate::support::microscope_bin())
            .args(["record", "--preset", "dev", "-o"])
            .arg(&path);
        if !kernel {
            command.arg("--no-kernel-stacks");
        }
        let output = command
            .arg("--")
            .arg(Scenario::fixture("profile-kernel"))
            .args(["200000", "65536"])
            .stdin(Stdio::null())
            .output()
            .expect("record the read loop");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let profile = Profile::read(&path).expect("read the recording").profile;
        support::profile::assert_loss_explained(&profile);
        profiles.push(profile);
    }

    let without_kernel = &profiles[0];
    assert!(without_kernel.stacks().iter().all(|stack| {
        stack
            .functions
            .iter()
            .all(|name| !name.starts_with("[kernel:"))
    }));
    assert!(
        without_kernel.stacks().iter().any(|stack| {
            stack
                .functions
                .iter()
                .any(|name| name == "[kernel, not sampled]")
        }),
        "missing kernel time must be attributed to [kernel, not sampled]"
    );
    let kernel = &profiles[1];
    let stacks = kernel.stacks();
    let reads: Vec<_> = stacks
        .iter()
        .filter(|stack| {
            stack
                .functions
                .first()
                .is_some_and(|name| name == "[kernel: read]")
        })
        .collect();
    assert!(!reads.is_empty(), "no kernel read stacks: {stacks:?}");
    assert!(
        reads.iter().all(|stack| {
            stack
                .functions
                .iter()
                .any(|name| name == "main" || name == "dl_main")
        }),
        "kernel samples lost user caller: {reads:?}"
    );
    let main_reads = reads
        .iter()
        .filter(|stack| stack.functions.iter().any(|name| name == "main"))
        .count();
    assert!(
        main_reads * 20 >= reads.len() * 19,
        "too few kernel reads from main ({main_reads} of {}): {reads:?}",
        reads.len()
    );
    assert_eq!(kernel.top(StackView::Tasks)[0].name, "[kernel: read]");
    assert_eq!(kernel.top(StackView::Native)[0].name, "[kernel: read]");
    let sampled: u64 = stacks.iter().map(|stack| stack.weight).sum();
    let counted = kernel.counted();
    assert!(counted > 0);
    assert!(
        u128::from(sampled) * 10 >= u128::from(counted) * 9,
        "sampled {sampled} of {counted} ns"
    );
    let callers = Command::new(crate::support::microscope_bin())
        .args(["profile", "--focus", "[kernel: read]", "--invert", "--tree"])
        .arg(scratch.path().join("true.usprof"))
        .output()
        .expect("report the read's callers");
    let callers = String::from_utf8_lossy(&callers.stdout);
    assert!(
        callers.lines().any(|line| line.ends_with(" main")),
        "{callers}"
    );

    let (used, _) = kernel.recorder_cpu();
    let setup = kernel.recorder_setup();
    assert!(
        setup > 0 && setup < used,
        "{setup} of {used} ns starting up"
    );
    eprintln!(
        "kernel coverage: {sampled}/{counted} ns, {} samples, {} kernel reads",
        stacks.len(),
        reads.len()
    );
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; use MICROSCOPE_BPF_LAUNCHER"]
fn a_budget_keeps_a_share_of_each_process_samples_and_scales_them_to_its_cpu_time() {
    let launcher = std::env::var_os("MICROSCOPE_BPF_LAUNCHER").expect("the BPF launcher");
    let scratch = ScratchDir::new("profiler-kept-share");
    let path = scratch.path().join("kept.usprof");
    let output = Command::new(&launcher)
        .arg(crate::support::microscope_bin())
        .args(["record", "--preset", "prod", "--rate", "9999"])
        .args(["--set", "record.budget=0.001"])
        .args(["--syscalls", "off", "-o"])
        .arg(&path)
        .args(["--", "sh", "-c"])
        .arg("for child in 1 2 3; do timeout 2.5 sh -c 'while :; do :; done' & done; wait")
        .stdin(Stdio::null())
        .output()
        .expect("record three spinning children");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let profile = Profile::read(&path).expect("read the recording").profile;
    assert!(
        profile.gaps().is_empty(),
        "sampling paused: {:?}",
        profile.gaps()
    );
    let (raised, kept) = profile.kept_share().expect("the budget kept a share");
    assert!(kept * 3 < raised * 2, "kept {kept} of {raised} samples");
    let (total, counted) = (profile.total_weight(), profile.counted());
    assert!(
        total.abs_diff(counted) * 100 < counted,
        "scaled to {total} ns of {counted} ns"
    );
}

fn ending_paths(tree: &CallTree, keys: &Keys<'_>) -> Vec<(Vec<String>, u64)> {
    (0..tree.key.len())
        .filter(|&node| tree.own[node] > 0)
        .map(|node| {
            let mut path = Vec::new();
            let mut at = u32::try_from(node).expect("a node");
            while at != u32::MAX {
                path.push(keys.name(tree.key[at as usize]));
                at = tree.parent[at as usize];
            }
            path.reverse();
            (path, tree.own[node])
        })
        .collect()
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; use MICROSCOPE_BPF_LAUNCHER"]
fn samples_during_calls_and_calls_as_leaves_account_for_each_others_time() {
    let launcher = std::env::var_os("MICROSCOPE_BPF_LAUNCHER").expect("the BPF launcher");
    let scratch = ScratchDir::new("profiler-kernel-calls");
    let path = scratch.path().join("work.usprof");
    let output = Command::new(&launcher)
        .arg(crate::support::microscope_bin())
        .args([
            "record",
            "--preset",
            "dev",
            "--syscalls",
            "calls",
            "--kernel-stacks",
            "-o",
        ])
        .arg(&path)
        .arg("--")
        .arg(Scenario::fixture("syscalls"))
        .arg("work")
        .stdin(Stdio::null())
        .output()
        .expect("record the work loop");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let profile = Profile::read(&path).expect("read the recording").profile;
    let keys = profile.keys(Granularity::Function);
    let calls: Vec<(String, Vec<String>)> = profile
        .syscalls()
        .events
        .iter()
        .filter_map(|event| match &event.event {
            TraceEvent::Call(call) => Some((
                call.call.display_name().into_owned(),
                event
                    .stack
                    .map(|stack| profile.syscall_stack(stack).0)
                    .unwrap_or_default(),
            )),
            _ => None,
        })
        .collect();
    let rows = |name: &str, caller: &str| -> Vec<u32> {
        (0u32..)
            .zip(&calls)
            .filter(|(_, (call, stack))| call == name && stack.iter().any(|frame| frame == caller))
            .map(|(row, _)| row)
            .collect()
    };
    let randoms = rows("getrandom", "draw");
    let rests = rows("clock_nanosleep", "rest");
    assert_eq!((randoms.len(), rests.len()), (25, 25), "{calls:?}");

    let during = |rows: Vec<u32>| {
        ending_paths(
            &keys.aggregate(&Query {
                during: Some(rows),
                ..Query::default()
            }),
            &keys,
        )
    };
    let drawn = during(randoms);
    assert!(!drawn.is_empty(), "no samples during getrandom");
    for (path, _) in &drawn {
        assert!(path.iter().any(|name| name == "draw"), "{path:?}");
        assert!(!path.iter().any(|name| name == "burn"), "{path:?}");
    }
    for (path, _) in during(rests) {
        assert!(path.iter().any(|name| name == "rest"), "{path:?}");
    }

    let leaves = ending_paths(
        &keys.aggregate(&Query {
            calls: true,
            ..Query::default()
        }),
        &keys,
    );
    let leaf = |name: &str| -> u64 {
        leaves
            .iter()
            .filter(|(path, _)| path.last().is_some_and(|last| last == name))
            .map(|(_, weight)| weight)
            .sum()
    };
    let slept = leaf("[syscall] clock_nanosleep");
    assert!(slept >= 25 * 2_000_000 * 9 / 10, "slept {slept} ns");
    for (path, _) in &leaves {
        if path
            .last()
            .is_some_and(|last| last == "[syscall] clock_nanosleep")
        {
            assert!(path.iter().any(|name| name == "rest"), "{path:?}");
        }
    }
    eprintln!(
        "slept {slept} ns; getrandom leaves {} ns beside {} ns sampled",
        leaf("[syscall] getrandom"),
        drawn.iter().map(|(_, weight)| weight).sum::<u64>()
    );
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; use MICROSCOPE_BPF_LAUNCHER"]
fn shared_bpf_engine_resets_cleanly_across_multiple_sessions() {
    use microscope::profiler::{Preset, RecordOptions, SharedBpfEngine, record};

    if std::env::var_os("MICROSCOPE_IN_BPF_WRAPPER").is_none() {
        let launcher = std::env::var_os("MICROSCOPE_BPF_LAUNCHER").expect("the BPF launcher");
        let exe = std::env::current_exe().expect("test executable");
        let output = Command::new(launcher)
            .arg(exe)
            .args([
                "--exact",
                "shared_bpf_engine_resets_cleanly_across_multiple_sessions",
                "--ignored",
                "--nocapture",
            ])
            .env("MICROSCOPE_IN_BPF_WRAPPER", "1")
            .stdin(Stdio::null())
            .output()
            .expect("run test inside BPF wrapper");
        assert!(
            output.status.success(),
            "stdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let shared = SharedBpfEngine::load(true).expect("load shared BPF engine");
    assert_eq!(shared.session(), Some(1));

    let mut options = RecordOptions::preset(Preset::Production);
    options.syscalls.shared_bpf = Some(shared.clone());

    let run_exceptions = |getppids: &str, bad_closes: &str| -> Profile {
        let mut command = Command::new(Scenario::fixture("syscall-exceptions"));
        command.args([getppids, bad_closes, "0"]);
        let recorded = record(command, &options).expect("record with shared BPF engine");
        assert!(recorded.status.success());
        recorded.profile
    };

    let first = run_exceptions("250", "25");
    assert!(!shared.load_failed());
    assert_eq!(
        shared.session(),
        Some(3),
        "engine persisted across first reset"
    );

    let second = run_exceptions("75", "0");
    assert!(!shared.load_failed());
    assert_eq!(
        shared.session(),
        Some(5),
        "engine persisted across second reset"
    );

    let third = run_exceptions("120", "25");
    assert!(!shared.load_failed());
    assert_eq!(
        shared.session(),
        Some(7),
        "engine persisted across third reset"
    );

    let count_of = |profile: &Profile, name: &str| -> (u64, u64) {
        profile
            .syscalls()
            .stats()
            .per_call()
            .into_iter()
            .find(|(call, _)| call.name() == Some(name))
            .map_or((0, 0), |(_, s)| (s.calls, s.errors))
    };
    assert_eq!(count_of(&first, "getppid"), (250, 0));
    assert_eq!(count_of(&first, "close").1, 25);

    assert_eq!(
        count_of(&second, "getppid"),
        (75, 0),
        "stale STATS must not leak from session 1"
    );
    assert_eq!(
        count_of(&second, "close").1,
        0,
        "stale ERRNOS must not leak from session 1"
    );

    assert_eq!(count_of(&third, "getppid"), (120, 0));
    assert_eq!(count_of(&third, "close").1, 25);
    let third_examples = third
        .syscalls()
        .events
        .iter()
        .filter(|e| matches!(&e.event, TraceEvent::Call(c) if c.call.name() == Some("close")))
        .count();
    assert!(
        (10..=20).contains(&third_examples),
        "EXAMPLES session tag must admit fresh examples in session 3, got {third_examples}"
    );
}

#[cfg(target_os = "linux")]
fn parse_status_cap(output: &str, field: &str) -> u64 {
    let prefix = format!("{field}:\t");
    output
        .lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
        .unwrap_or_else(|| panic!("missing {field} in output:\n{output}"))
}

#[cfg(target_os = "linux")]
fn probe_wrapper_has_ambient_caps(wrapper: &std::path::Path, cap_script: &str) {
    let direct = Command::new(wrapper)
        .args(["sh", "-c", cap_script])
        .stdin(Stdio::null())
        .output()
        .expect("probe wrapper capabilities");
    assert!(
        direct.status.success(),
        "wrapper probe failed: {}",
        String::from_utf8_lossy(&direct.stderr)
    );
    let direct_out = String::from_utf8_lossy(&direct.stdout);
    assert_ne!(
        parse_status_cap(&direct_out, "CapAmb"),
        0,
        "wrapper must set ambient capabilities for this regression test: {direct_out}"
    );
    assert_ne!(
        parse_status_cap(&direct_out, "CapEff"),
        0,
        "wrapper must set effective capabilities for this regression test: {direct_out}"
    );
}

#[cfg(target_os = "linux")]
fn assert_children_clear_ambient_caps(launcher: Option<&std::path::Path>) {
    use std::io::Write as _;
    use std::os::unix::net::UnixListener;

    let cap_script = "grep -E '^Cap(Eff|Amb):' /proc/self/status";
    let scratch = ScratchDir::new("clear-ambient-caps");
    let bin = crate::support::microscope_bin();

    if let Some(wrapper) = launcher {
        probe_wrapper_has_ambient_caps(wrapper, cap_script);
    }

    let make_cmd = || -> Command {
        launcher.map_or_else(
            || Command::new(&bin),
            |wrapper| {
                let mut cmd = Command::new(wrapper);
                cmd.arg(&bin);
                cmd
            },
        )
    };

    let check_output = |label: &str, out: &std::process::Output| {
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "{label} failed (status={}): stdout={stdout:?} stderr={stderr:?}",
            out.status
        );
        let cap_amb = parse_status_cap(&stdout, "CapAmb");
        assert_eq!(
            cap_amb, 0,
            "{label}: child inherited non-empty CapAmb:\n{stdout}"
        );
        if launcher.is_some() {
            let cap_eff = parse_status_cap(&stdout, "CapEff");
            assert_eq!(
                cap_eff, 0,
                "{label}: child inherited non-empty CapEff:\n{stdout}"
            );
        }
    };

    // 1. `microscope record` (backend/linux/perf/target.rs -> sys::before_exec)
    let prof_path = scratch.path().join("caps.usprof");
    let record_out = make_cmd()
        .args(["record", "--preset", "dev", "-o"])
        .arg(&prof_path)
        .args(["--", "sh", "-c", cap_script])
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record");
    check_output("record", &record_out);

    // 2. `microscope run --collect output` (run_local.rs direct Command::spawn)
    let run_out_dir = scratch.path().join("run-output");
    let run_no_profile = make_cmd()
        .args(["run", "--collect", "output", "-o"])
        .arg(&run_out_dir)
        .args(["--", "sh", "-c", cap_script])
        .stdin(Stdio::null())
        .output()
        .expect("run microscope run --collect output");
    check_output("run --collect output", &run_no_profile);

    // 3. `microscope run` default with profiling (run_local.rs profiled path)
    let run_prof_dir = scratch.path().join("run-profile");
    let run_with_profile = make_cmd()
        .args(["run", "-o"])
        .arg(&run_prof_dir)
        .args(["--", "sh", "-c", cap_script])
        .stdin(Stdio::null())
        .output()
        .expect("run microscope run");
    check_output("run (profiled)", &run_with_profile);

    // 4. `microscope debug` launch (backend/linux/native.rs -> sys::before_exec)
    let debug_out = make_cmd()
        .args(["debug", "-e", "run", "--", "sh", "-c", cap_script])
        .stdin(Stdio::null())
        .output()
        .expect("run microscope debugger");
    check_output("debugger", &debug_out);

    // 5. `microscope dap-launcher` (dap/launcher.rs -> clear_ambient_caps_on_exec + exec)
    let sock_path = scratch.path().join("dap.sock");
    let listener = UnixListener::bind(&sock_path).expect("bind dap launcher socket");
    let ack_thread = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept dap launcher");
        stream.write_all(&[1]).expect("write dap launcher ack");
    });
    let dap_out = make_cmd()
        .arg("dap-launcher")
        .arg("--connect")
        .arg(&sock_path)
        .args(["--", "sh", "-c", cap_script])
        .stdin(Stdio::null())
        .output()
        .expect("run microscope dap-launcher");
    ack_thread.join().expect("join dap launcher ack thread");
    check_output("dap-launcher", &dap_out);
}

#[test]
#[cfg(target_os = "linux")]
fn launched_children_clear_ambient_capabilities() {
    assert_children_clear_ambient_caps(None);

    let wrapper = std::path::Path::new("/run/wrappers/bin/microscope-bpf");
    if Command::new(wrapper)
        .arg("/bin/true")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        assert_children_clear_ambient_caps(Some(wrapper));
    }
}

#[test]
#[cfg(target_os = "linux")]
#[ignore = "needs CAP_BPF and CAP_PERFMON; use MICROSCOPE_BPF_LAUNCHER"]
fn bpf_launched_children_do_not_inherit_ambient_capabilities() {
    let launcher = std::env::var_os("MICROSCOPE_BPF_LAUNCHER").expect("the BPF launcher");
    assert_children_clear_ambient_caps(Some(std::path::Path::new(&launcher)));
}

#[test]
#[cfg(target_os = "linux")]
fn hw_counters_follow_preset_defaults_and_flag_override() {
    use microscope::profiler::pmu_keys;
    let scratch = ScratchDir::new("profiler-hw-counters");

    let run = |name: &str, extra: &[&str]| -> Profile {
        let out = scratch.path().join(format!("{name}.usprof"));
        let output = Command::new(crate::support::microscope_bin())
            .args(["record", "--syscalls", "off", "-o"])
            .arg(&out)
            .args(extra)
            .args([
                "--",
                "sh",
                "-c",
                "i=0; while [ $i -lt 2000 ]; do i=$((i+1)); done",
            ])
            .stdin(Stdio::null())
            .output()
            .expect("run record");
        assert!(
            output.status.success(),
            "{name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Profile::read(&out).expect("read profile").profile
    };

    // prod disables hardware PMU counters by default (zero context-switch overhead).
    let prod = run("prod", &["--preset", "prod"]);
    assert_eq!(prod.setting(pmu_keys::CYCLES), None);
    assert_eq!(prod.setting(pmu_keys::INSTRUCTIONS), None);
    assert_eq!(prod.setting(pmu_keys::BRANCH_MISSES), None);
    assert_eq!(prod.setting(pmu_keys::CACHE_MISSES), None);

    // dev opens only minimal basic counters (cycles + instructions) when available,
    // never branch/cache counters unless `--hw-counters all` or `--preset max`.
    let dev = run("dev", &["--preset", "dev"]);
    assert_eq!(dev.setting(pmu_keys::BRANCH_MISSES), None);
    assert_eq!(dev.setting(pmu_keys::CACHE_MISSES), None);

    // Explicit `--hw-counters off` disables all PMU counters in dev too.
    let dev_off = run("dev-off", &["--preset", "dev", "--hw-counters", "off"]);
    assert_eq!(dev_off.setting(pmu_keys::CYCLES), None);
    assert_eq!(dev_off.setting(pmu_keys::INSTRUCTIONS), None);
    assert_eq!(dev_off.setting(pmu_keys::BRANCH_MISSES), None);
    assert_eq!(dev_off.setting(pmu_keys::CACHE_MISSES), None);
}

#[test]
fn page_faults_honors_period_avoids_drops_and_reports_true_count() {
    let dir = crate::support::ScratchDir::new("page-faults-period");
    let script = dir.path().join("alloc.py");
    std::fs::write(
        &script,
        "keep = []\nfor _ in range(40000):\n    keep.append(bytearray(1000))\n",
    )
    .expect("write alloc.py");

    let run = |name: &str, extra: &[&str]| -> (Profile, String) {
        let out = dir.path().join(format!("{name}.usprof"));
        let mut cmd = Command::new(crate::support::microscope_bin());
        cmd.args(["record", "--event", "page-faults", "--syscalls", "off"])
            .args(extra)
            .args(["-o"])
            .arg(&out)
            .args(["--", "python3"])
            .arg(&script);
        let status = cmd.output().expect("run microscope record");
        assert!(
            status.status.success(),
            "record {name} failed: {}",
            String::from_utf8_lossy(&status.stderr)
        );
        let profile = Profile::read(&out).expect("read profile").profile;
        let report = Command::new(crate::support::microscope_bin())
            .args(["profile"])
            .arg(&out)
            .output()
            .expect("run microscope profile");
        assert!(
            report.status.success(),
            "profile {name} failed: {}",
            String::from_utf8_lossy(&report.stderr)
        );
        (
            profile,
            String::from_utf8_lossy(&report.stdout).into_owned(),
        )
    };

    // 1. Default period (100): ~10k+ minor faults -> ~100-500 samples, zero drops,
    //    and true counted faults printed in the profile header.
    let (def, def_report) = run("default", &[]);
    assert_eq!(def.lost_samples(), 0, "default page-faults dropped samples");
    assert!(
        def.counted() >= 8_000,
        "expected >=8,000 counted page faults, got {}",
        def.counted()
    );
    assert!(
        def.samples() >= 50 && (def.samples() as u64) * 20 < def.counted(),
        "default period should subsample (~1/100): samples={} counted={}",
        def.samples(),
        def.counted()
    );
    assert!(
        def_report.contains(&format!("{} page faults", grouped_u64(def.counted()))),
        "header should report true counted page faults:\n{def_report}"
    );

    // 2. Explicit `--period 1000`: ~10x fewer samples than default, still zero drops.
    let (p1000, p1000_report) = run("p1000", &["--period", "1000"]);
    assert_eq!(
        p1000.lost_samples(),
        0,
        "--period 1000 page-faults dropped samples"
    );
    assert!(
        p1000.samples() >= 5 && p1000.samples() * 4 < def.samples(),
        "--period 1000 must reduce sample count vs default: p1000={} def={}",
        p1000.samples(),
        def.samples()
    );
    assert!(
        p1000_report.contains(&format!("{} page faults", grouped_u64(p1000.counted()))),
        "header should report true counted page faults for --period 1000:\n{p1000_report}"
    );
}

fn grouped_u64(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().enumerate() {
        let remaining = s.len() - idx;
        if idx > 0 && remaining.is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[test]
fn function_mode_keeps_first_stacks_under_default_period_and_explains_native_only_on_python() {
    let dir = crate::support::ScratchDir::new("function-first-stacks");

    // 1. Default `--function leaf` (period 1024) on a program that calls `leaf`
    //    only 6 times must still capture caller stacks AND exact execution count.
    let out = dir.path().join("few-calls.usprof");
    let status = Command::new(crate::support::microscope_bin())
        .args(["record", "--function", "leaf", "--syscalls", "off", "-o"])
        .arg(&out)
        .args(["--"])
        .arg(crate::support::Scenario::fixture("profile-stacks-gcc-o0"))
        .arg("1")
        .output()
        .expect("run microscope record --function leaf");
    assert!(
        status.status.success(),
        "record --function leaf failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let profile = Profile::read(&out).expect("read profile").profile;
    assert_eq!(
        profile.counted(),
        6,
        "exact execution count must stay 6 (companion must not double-count)"
    );
    assert!(
        profile.samples() > 0,
        "expected first stacks even though 6 < default function_period (1024)"
    );
    assert!(
        profile
            .stacks()
            .iter()
            .any(|stack| stack.functions.iter().any(|f| f == "leaf")),
        "expected leaf in captured stacks: {:?}",
        profile.stacks()
    );

    // 2. Giving a Python function name to `--function` on python3 must state
    //    clearly that only native functions can be counted.
    let py_out = dir.path().join("py-func.usprof");
    let py_res = Command::new(crate::support::microscope_bin())
        .args(["record", "--function", "my_py_func", "-o"])
        .arg(&py_out)
        .args(["--", "python3", "-c", "pass"])
        .output()
        .expect("run microscope record --function my_py_func");
    assert!(!py_res.status.success());
    let stderr = String::from_utf8_lossy(&py_res.stderr);
    assert!(
        stderr.contains("only counts native") && stderr.contains("Python"),
        "expected native-only explanation on Python target, got:\n{stderr}"
    );
}
