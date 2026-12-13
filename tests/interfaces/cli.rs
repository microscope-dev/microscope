use crate::support;

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use object::{Object, ObjectSymbol};
use support::profile::Snapshotting;

const BASIC: &str = "build/test-programs/basic";
const SEGV_CORE: &str = "build/test-programs/crash-gcc-o0-segv.core";
const FRAMES_CORE: &str = "build/test-programs/frames-gcc-o0.core";

#[cfg(feature = "tools")]
#[test]
fn tools_load_reports_failure_in_both_json_and_exit_status() {
    let scratch = support::ScratchDir::new("tools-load-failure");
    let input = scratch.path().join("not-an-elf");
    fs::write(&input, b"not an ELF file").unwrap();
    let output = Command::new(support::microscope_tools_bin())
        .args(["--jobs=1", "load"])
        .arg(input)
        .output()
        .unwrap();
    let measured: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(measured["outcome"]["Err"].as_str().is_some());
    assert!(!output.status.success(), "{output:?}");
}

#[cfg(feature = "tools")]
#[test]
fn tools_fail_when_the_cache_cannot_keep_an_image() {
    use std::os::unix::fs::PermissionsExt as _;

    let scratch = support::ScratchDir::new("tools-cache-unwritable");
    let cache = scratch.path().join("images");
    fs::create_dir(&cache).unwrap();
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o500)).unwrap();
    let run = |tool: &str| {
        Command::new(support::microscope_tools_bin())
            .arg("--cache")
            .arg(&cache)
            .arg(tool)
            .arg(fixture(BASIC))
            .output()
            .unwrap()
    };
    let loaded = run("load");
    let warmed = run("warm");
    fs::set_permissions(&cache, fs::Permissions::from_mode(0o700)).unwrap();

    let measured: serde_json::Value = serde_json::from_slice(&loaded.stdout).unwrap();
    assert!(measured["outcome"].get("Ok").is_some(), "{loaded:?}");
    assert!(!loaded.status.success(), "{loaded:?}");
    assert!(
        String::from_utf8_lossy(&loaded.stderr).contains("image not kept in the image cache"),
        "{loaded:?}"
    );

    let summary = String::from_utf8_lossy(&warmed.stdout);
    assert!(!warmed.status.success(), "{warmed:?}");
    assert!(
        summary.contains("image not kept in the image cache"),
        "{summary}"
    );
    assert!(
        summary.contains("0 modules in the image cache, 0 that do not load"),
        "{summary}"
    );
}

#[cfg(feature = "tools")]
#[test]
fn bench_smoke_checks_the_nix_corpus_without_host_worker_or_cache_settings() {
    let scratch = support::ScratchDir::new("bench-smoke");
    let report = scratch.path().join("measurements.json");
    let corpus = std::env::var_os("MICROSCOPE_BENCH_CORPUS").expect("Nix benchmark corpus");
    let output = Command::new(support::microscope_tools_bin())
        .env("MICROSCOPE_JOBS", "8")
        .env("MICROSCOPE_CACHE_DIR", scratch.path().join("cache"))
        .arg("bench-smoke")
        .arg("--corpus")
        .arg(corpus)
        .arg("--budgets")
        .arg(fixture("bench/smoke.json"))
        .arg("--out")
        .arg(&report)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let measured: serde_json::Value = serde_json::from_slice(&fs::read(report).unwrap()).unwrap();
    let workloads = measured["workloads"].as_object().unwrap();
    assert_eq!(
        workloads.keys().map(String::as_str).collect::<Vec<_>>(),
        ["cpp", "go", "rust", "zig"]
    );
    for usage in workloads.values() {
        assert!(usage["allocations"].as_u64().is_some_and(|n| n > 0));
        assert!(usage["allocated_bytes"].as_u64().is_some_and(|n| n > 0));
    }
    assert!(!scratch.path().join("cache").exists());
}

#[test]
fn symbolize_writes_in_symbols_a_recording_left_for_later() {
    let scratch = support::ScratchDir::new("cli-symbolize");
    let program = scratch.path().join("basic");
    std::fs::copy(
        fixture("build/test-programs/split/basic-build-id.full"),
        &program,
    )
    .expect("copy the program");
    let profile = scratch.path().join("basic.usprof");
    let recorded = microscope_command()
        .args([
            "record",
            "--symbolize",
            "later",
            "--function",
            "breakpoint_target",
            "--period",
            "1",
            "-o",
        ])
        .arg(&profile)
        .arg("--")
        .arg(&program)
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record");
    assert!(recorded.status.success(), "{recorded:?}");
    std::fs::remove_file(&program).expect("delete the program");
    let profile = profile.to_string_lossy().into_owned();

    let unnamed = assert_success(microscope(&["report", &profile]));
    assert!(
        unnamed.contains(
            "basic could not be symbolized, so its addresses stay: its file is gone, and no debug directory or server has \
             its build id"
        ),
        "{unnamed}"
    );
    assert!(!unnamed.contains("breakpoint_target"), "{unnamed}");

    let root = fixture("build/test-programs/split/debug-root");
    let symbolized = microscope(&[
        "symbolize",
        &profile,
        "--debug-dir",
        &root.to_string_lossy(),
    ]);
    assert!(symbolized.status.success(), "{symbolized:?}");
    let said = String::from_utf8_lossy(&symbolized.stderr);
    assert!(said.contains("basic: 4 frames from "), "{said}");
    let named = assert_success(microscope(&["report", &profile]));
    assert!(!named.contains("could not be symbolized"), "{named}");
    assert_in_order(&named, &["breakpoint_target", "main"]);
}

#[test]
fn a_recording_without_bpf_records_no_calls_unless_they_were_asked_for() {
    let scratch = support::ScratchDir::new("cli-record-unprivileged");
    let profile = scratch.path().join("plain.usprof");
    let recorded = microscope(&[
        "record",
        "-o",
        &profile.to_string_lossy(),
        "--",
        "build/test-programs/syscall-load",
        "1",
        "10",
    ]);
    assert!(recorded.status.success(), "{recorded:?}");
    let said = String::from_utf8_lossy(&recorded.stderr);
    assert!(
        !said.contains("system calls not recorded"),
        "non-TTY scripts should not be spammed with unprivileged syscall warnings: {said}"
    );
    let profile = microscope::profiler::Profile::read(&profile)
        .expect("read the profile")
        .profile;
    assert_eq!(profile.setting("syscalls"), Some("off"));
    assert!(
        profile
            .setting("syscalls not recorded")
            .is_some_and(|why| why.contains("CAP_")),
        "{:?}",
        profile.setting("syscalls not recorded")
    );

    let quiet = microscope(&[
        "record",
        "--syscalls",
        "off",
        "-o",
        &scratch.path().join("quiet.usprof").to_string_lossy(),
        "--",
        "true",
    ]);
    assert!(quiet.status.success(), "{quiet:?}");
    assert!(!String::from_utf8_lossy(&quiet.stderr).contains("system calls"));

    let asked = microscope(&[
        "record",
        "--syscalls",
        "calls",
        "-o",
        "/dev/null",
        "--",
        "true",
    ]);
    assert!(!asked.status.success());
    let said = String::from_utf8_lossy(&asked.stderr);
    assert!(said.contains("--allow-stopping"), "{said}");

    let unparsed = microscope(&[
        "record",
        "--syscall-filter",
        "trace=nosuchcall",
        "--",
        "true",
    ]);
    assert!(!unparsed.status.success());
    let said = String::from_utf8_lossy(&unparsed.stderr);
    assert!(said.contains("--syscall-filter"), "{said}");

    let counted = microscope(&[
        "record",
        "--preset",
        "prod",
        "--allow-stopping",
        "--",
        "true",
    ]);
    assert!(!counted.status.success());
    let said = String::from_utf8_lossy(&counted.stderr);
    assert!(said.contains("--preset prod never does"), "{said}");

    let counted = microscope(&[
        "record",
        "--syscalls",
        "counts",
        "--allow-stopping",
        "--",
        "true",
    ]);
    assert!(!counted.status.success());
    let said = String::from_utf8_lossy(&counted.stderr);
    assert!(said.contains("cannot count calls"), "{said}");
}

#[test]
fn unknown_tools_suggest_report_and_record() {
    let hotspots = microscope(&["hotspots", "foo.usprof"]);
    assert!(!hotspots.status.success());
    let said = String::from_utf8_lossy(&hotspots.stderr);
    assert!(
        said.contains("did you mean 'microscope report foo.usprof'?"),
        "{said}"
    );

    let bare_hotspots = microscope(&["hotspots"]);
    assert!(!bare_hotspots.status.success());
    let said = String::from_utf8_lossy(&bare_hotspots.stderr);
    assert!(said.contains("did you mean 'microscope report'?"), "{said}");

    let dash_i = microscope(&["-i", "foo.usprof"]);
    assert!(!dash_i.status.success());
    let said = String::from_utf8_lossy(&dash_i.stderr);
    assert!(
        said.contains("did you mean 'microscope report foo.usprof'?"),
        "{said}"
    );

    let bogus = microscope(&["--bogus", "./app"]);
    assert!(!bogus.status.success());
    let said = String::from_utf8_lossy(&bogus.stderr);
    assert!(!said.contains("microscope report"), "{said}");
    assert!(
        said.contains("did you mean 'microscope debug ./app'?"),
        "{said}"
    );
}

#[test]
fn help_documents_symbolize_later_base_workflow() {
    let record_help = assert_success(microscope(&["record", "--help"]));
    assert!(
        record_help.contains("--symbolize later") && record_help.contains("report --base"),
        "{record_help}"
    );
    let report_help = assert_success(microscope(&["report", "--help"]));
    assert!(
        report_help.contains("--symbolize later") && report_help.contains("report --base"),
        "{report_help}"
    );
}

#[test]
fn record_config_syscalls_setting_is_honored_and_user_only() {
    let scratch = support::ScratchDir::new("cli-record-config");
    let config = scratch.path().join("config.toml");
    std::fs::write(&config, "[record]\nsyscalls = \"off\"\n").expect("write config");
    let profile_path = scratch.path().join("cfg.usprof");

    let mut command = Command::new(support::microscope_bin());
    command.env("MICROSCOPE_CONFIG", &config).args([
        "record",
        "-o",
        &profile_path.to_string_lossy(),
        "--",
        "true",
    ]);
    let output = command.output().expect("run microscope record");
    assert!(output.status.success(), "{output:?}");
    let profile = microscope::profiler::Profile::read(&profile_path)
        .expect("read profile")
        .profile;
    assert_eq!(profile.setting("syscalls"), Some("off"));
    assert_eq!(profile.setting("syscalls not recorded"), None);

    // Invalid user config value fails cleanly instead of being silently ignored.
    std::fs::write(&config, "[record]\nsyscalls = \"cals\"\n").expect("write bad config");
    let mut bad = Command::new(support::microscope_bin());
    bad.env("MICROSCOPE_CONFIG", &config)
        .args(["record", "-o", "/dev/null", "--", "true"]);
    let bad_output = bad.output().expect("run bad config");
    assert!(!bad_output.status.success());
    let stderr = String::from_utf8_lossy(&bad_output.stderr);
    assert!(stderr.contains("cals"), "{stderr}");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end test verifies target CPU pinning, wrapper post-exec naming, and error cases"
)]
fn record_cpu_pins_only_target_and_taskset_labels_post_exec_binary() {
    let scratch = support::ScratchDir::new("cli-record-cpu");
    let status = std::fs::read_to_string("/proc/self/status").expect("read /proc/self/status");
    let allowed_str = status
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .expect("Cpus_allowed_list in /proc/self/status")
        .trim();
    let allowed = microscope::profiler::CpuList::parse(allowed_str).expect("parse allowed CPUs");
    let chosen_cpu = *allowed
        .as_slice()
        .first()
        .expect("at least one allowed CPU");
    let cpu_arg = chosen_cpu.to_string();

    let pinned_profile = scratch.path().join("pinned.usprof");
    let pinned_out = scratch.path().join("affinity.txt");
    let child_out = scratch.path().join("child-affinity.txt");
    let script = format!(
        "grep ^Cpus_allowed_list /proc/self/status > {} && sh -c 'grep ^Cpus_allowed_list /proc/self/status' > {}",
        pinned_out.display(),
        child_out.display()
    );

    let pinned = microscope(&[
        "record",
        "--syscalls",
        "off",
        "--cpu",
        &cpu_arg,
        "-o",
        &pinned_profile.to_string_lossy(),
        "--",
        "sh",
        "-c",
        &script,
    ]);
    assert!(pinned.status.success(), "{pinned:?}");
    let affinity = std::fs::read_to_string(&pinned_out).expect("read target affinity");
    assert_eq!(
        affinity.split_whitespace().nth(1),
        Some(cpu_arg.as_str()),
        "target should be pinned to CPU {cpu_arg}: {affinity}"
    );
    let child_affinity = std::fs::read_to_string(&child_out).expect("read child affinity");
    assert_eq!(
        child_affinity.split_whitespace().nth(1),
        Some(cpu_arg.as_str()),
        "child should inherit CPU pin {cpu_arg}: {child_affinity}"
    );
    let profile = microscope::profiler::Profile::read(&pinned_profile)
        .expect("read pinned profile")
        .profile;
    assert_eq!(profile.setting("cpus"), Some(cpu_arg.as_str()));

    // Non-wrapper `sh -c` keeps its own program title (not `grep`).
    let pinned_report = assert_success(microscope(&["report", &pinned_profile.to_string_lossy()]));
    assert!(
        pinned_report
            .lines()
            .next()
            .unwrap_or_default()
            .starts_with("sh:"),
        "non-wrapper sh should keep its label: {pinned_report}"
    );

    // Invalid CPU number and huge ranges fail cleanly with specific errors.
    let bad = microscope(&[
        "record",
        "--syscalls",
        "off",
        "--cpu",
        "99999",
        "-o",
        "/dev/null",
        "--",
        "true",
    ]);
    assert!(!bad.status.success());
    let bad_err = String::from_utf8_lossy(&bad.stderr);
    assert!(
        bad_err.contains("99999") && !bad_err.contains("reading the online CPUs"),
        "{bad_err}"
    );

    let huge = microscope(&[
        "record",
        "--syscalls",
        "off",
        "--cpu",
        "0-4294967295",
        "-o",
        "/dev/null",
        "--",
        "true",
    ]);
    assert!(!huge.status.success());
    let huge_err = String::from_utf8_lossy(&huge.stderr);
    assert!(huge_err.contains("exceeds CpuSet capacity"), "{huge_err}");

    // Wrapper exec (`taskset -c <cpu> <binary>`) labels the profile after the post-exec binary,
    // even when the binary name exceeds Linux's 15-byte TASK_COMM_LEN limit.
    if std::process::Command::new("taskset")
        .arg("--version")
        .output()
        .is_ok()
    {
        let long_bin = scratch.path().join("long-target-binary-name-12345");
        std::fs::copy(fixture("build/test-programs/basic"), &long_bin)
            .expect("copy fixture to long name");
        let wrapped_profile = scratch.path().join("taskset.usprof");
        let wrapped = microscope(&[
            "record",
            "--syscalls",
            "off",
            "-o",
            &wrapped_profile.to_string_lossy(),
            "--",
            "taskset",
            "-c",
            &cpu_arg,
            &long_bin.to_string_lossy(),
        ]);
        assert!(wrapped.status.success(), "{wrapped:?}");
        let report = assert_success(microscope(&["report", &wrapped_profile.to_string_lossy()]));
        let first_line = report.lines().next().unwrap_or_default();
        assert!(
            first_line.starts_with("long-target-binary-name-12345:"),
            "expected untruncated post-exec title, got: {first_line}"
        );
    }
}

fn record_zones(scratch: &support::ScratchDir) -> PathBuf {
    let mut command = Command::new(fixture("build/test-programs/probes"));
    command.arg("zones").stdout(Stdio::null());
    let recording =
        support::released::record_probed(command, &microscope::profiler::RecordOptions::default());
    let profile = scratch.path().join("zones.usprof");
    recording
        .profile
        .write(&profile)
        .expect("write the profile");
    profile
}

#[test]
fn report_lists_the_programs_messages_and_each_threads_zones() {
    let scratch = support::ScratchDir::new("cli-messages");
    let profile = record_zones(&scratch);
    let profile = profile.to_string_lossy();
    let report = assert_success(microscope(&["report", &profile]));
    let block = |heading: &str| -> Vec<Vec<String>> {
        let start = report
            .find(heading)
            .unwrap_or_else(|| panic!("no {heading} in {report}"));
        report[start..]
            .lines()
            .skip(2)
            .take_while(|line| line.starts_with("  ") && !line.trim().is_empty())
            .map(|line| line.split_whitespace().map(str::to_owned).collect())
            .collect()
    };

    assert!(report.contains("Messages: 7\n"), "{report}");
    let messages = block("Messages: 7");
    let seconds = |row: &Vec<String>| row[0].parse::<f64>().expect("a time");
    assert!(
        messages
            .windows(2)
            .all(|pair| seconds(&pair[0]) <= seconds(&pair[1])),
        "{report}"
    );
    let said: Vec<String> = messages
        .iter()
        .filter(|row| row.contains(&"message".to_owned()))
        .map(|row| row[row.len() - 4..].join(" "))
        .collect();
    assert_eq!(
        said,
        ["round 0 of 3", "round 1 of 3", "round 2 of 3"],
        "{report}"
    );
    let kinds = |kind: &str| {
        messages
            .iter()
            .filter(|row| row.contains(&kind.to_owned()))
            .count()
    };
    assert_eq!((kinds("frame"), kinds("trigger")), (3, 1), "{report}");
    assert!(
        messages
            .last()
            .is_some_and(|row| row.contains(&"done".to_owned())),
        "{report}"
    );

    let limited = assert_success(microscope(&["report", &profile, "--limit", "2"]));
    assert!(
        limited.contains("and 5 more; --limit shows more"),
        "{limited}"
    );

    assert!(report.contains("Zones by thread: 2\n"), "{report}");
    let threads = block("Zones by thread: 2");
    let zones = |name: &str| {
        threads
            .iter()
            .find(|row| row.get(7).is_some_and(|thread| thread == name))
            .map(|row| row[6].clone())
    };
    assert_eq!(zones("worker").as_deref(), Some("1"), "{report}");
    assert_eq!(zones("probes").as_deref(), Some("3"), "{report}");
    for row in &threads {
        let (first, last, inside) = (
            row[0].parse::<f64>().expect("a start"),
            row[2].parse::<f64>().expect("an end"),
            row[4].parse::<f64>().expect("a time"),
        );
        assert!(first <= last && inside <= last - first + 0.002, "{report}");
    }
}

fn record_probes_held(
    scratch: &support::ScratchDir,
    held: &str,
    arguments: &[&std::ffi::OsStr],
) -> (Child, BufReader<std::process::ChildStdout>) {
    let mut program = Command::new(fixture("build/test-programs/probes"));
    program.args(arguments);
    record_held(scratch, held, &program)
}

fn record_held(
    scratch: &support::ScratchDir,
    held: &str,
    program: &Command,
) -> (Child, BufReader<std::process::ChildStdout>) {
    fs::write(scratch.path().join(format!("{held}.hold")), "").expect("hold the load");
    let mut command = microscope_command();
    for (name, value) in program.get_envs() {
        if let Some(value) = value {
            command.env(name, value);
        }
    }
    let mut child = command
        .args(["record", "-o"])
        .arg(scratch.path().join("held.usprof"))
        .arg("--")
        .arg(program.get_program())
        .args(program.get_args())
        .env("MICROSCOPE_TEST_HOLD_LOADS", scratch.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start microscope record");
    let stdout = BufReader::new(child.stdout.take().expect("the program's output"));

    (child, stdout)
}

fn assert_probes_read(recorded: &Output) {
    let stderr = String::from_utf8_lossy(&recorded.stderr);
    assert!(
        !stderr.contains("microscope read its instrumentation")
            && !stderr.contains("microscope last read its instrumentation"),
        "{stderr}"
    );
}

fn cpython(version: &str) -> PathBuf {
    PathBuf::from(
        std::env::var_os("MICROSCOPE_CPYTHON").expect("MICROSCOPE_CPYTHON names the interpreters"),
    )
    .join(version)
    .join("python")
}

fn next_line(output: &mut BufReader<std::process::ChildStdout>) -> String {
    let mut line = String::new();
    output.read_line(&mut line).expect("read the program");
    assert!(!line.is_empty(), "the program ended its output early");
    line.trim_end().to_owned()
}

fn release_held_after_exit(
    scratch: &support::ScratchDir,
    held: &str,
    pid: u32,
    child: Child,
) -> (String, String) {
    support::wait_until("microscope holds the load", || {
        scratch.path().join(format!("{held}.held")).exists()
    });
    support::wait_until("the program exits", || {
        matches!(process_state(pid), None | Some('Z'))
    });
    fs::remove_file(scratch.path().join(format!("{held}.hold"))).expect("release the load");

    let output = child.wait_with_output().expect("wait for microscope");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success(), "{stderr}");
    let profile = scratch.path().join("held.usprof");
    let report = assert_success(microscope(&["report", &profile.to_string_lossy()]));

    (stderr, report)
}

#[test]
fn a_program_that_exits_before_its_instrumentation_is_read_is_reported() {
    let scratch = support::ScratchDir::new("cli-probes-unread");
    let python = cpython("3.14");
    // Microscope reads a module's probes only once it lets this hold go.
    let held = "libmicroscope_probes_c.so.read";
    let mut program = Command::new(&python);
    program
        .args([
            "-c",
            "import os, microscope\nprint('PID', os.getpid(), flush=True)\n\
             with microscope.zone('hasty'): pass\n",
        ])
        .env("PYTHONPATH", fixture("sdk/python"))
        .env(
            "MICROSCOPE_PROBES_LIBRARY",
            fixture("build/test-programs/libmicroscope_probes_c.so"),
        );
    let (child, mut output) = record_held(&scratch, held, &program);
    let pid: u32 = next_line(&mut output)
        .strip_prefix("PID ")
        .and_then(|pid| pid.parse().ok())
        .expect("the program's pid");

    let (stderr, report) = release_held_after_exit(&scratch, held, pid, child);
    let said = format!("pid {pid} exited before microscope read its instrumentation");
    assert!(stderr.contains(&said), "{stderr}");
    assert!(report.contains(&said), "{report}");
}

#[test]
fn a_program_that_exits_long_after_its_last_read_is_reported() {
    let scratch = support::ScratchDir::new("cli-probes-unread-tail");
    let code = scratch.path().join("late-code.so");
    fs::copy(fixture("build/test-programs/libelf-symbols-gcc.so"), &code)
        .expect("copy a library to load");
    let (mut child, mut output) = record_probes_held(
        &scratch,
        "late-code.so",
        &["late".as_ref(), code.as_os_str()],
    );
    let pid: u32 = next_line(&mut output)
        .strip_prefix("PID ")
        .and_then(|pid| pid.parse().ok())
        .expect("the program's pid");
    assert_eq!(next_line(&mut output), "MAPPED");

    support::wait_until("microscope holds the load", || {
        scratch.path().join("late-code.so.held").exists()
    });
    let mut stdin = child.stdin.take().expect("the program's input");
    writeln!(stdin, "go").expect("release the program");
    drop(stdin);

    let (stderr, report) = release_held_after_exit(&scratch, "late-code.so", pid, child);
    let said = format!("pid {pid} exited ");
    let line = stderr
        .lines()
        .find(|line| line.contains(&said))
        .unwrap_or_else(|| panic!("nothing said of pid {pid}: {stderr}"));
    let waited: u64 = line
        .split_once(&said)
        .and_then(|(_, rest)| rest.split_once(" ms after microscope last read"))
        .and_then(|(ms, _)| ms.parse().ok())
        .unwrap_or_else(|| panic!("{line}"));
    assert!(waited >= 1000, "{line}");
    assert!(
        line.ends_with("its instrumentation, so what it wrote after that is unread"),
        "{line}"
    );
    assert!(report.contains(&said), "{report}");
}

#[test]
fn a_program_is_found_before_its_debug_information_loads() {
    let scratch = support::ScratchDir::new("cli-probes-found-early");
    let library = scratch.path().join("library.so");
    fs::copy(
        fixture("build/test-programs/libelf-symbols-gcc.so"),
        &library,
    )
    .expect("copy a library to load");
    let (mut child, mut output) =
        record_probes_held(&scratch, "probes", &["late".as_ref(), library.as_os_str()]);

    assert!(next_line(&mut output).starts_with("PID "));
    assert!(
        scratch.path().join("probes.hold").exists(),
        "found only once the load was let go"
    );
    assert_eq!(next_line(&mut output), "MAPPED");

    support::wait_until("microscope holds the load", || {
        scratch.path().join("probes.held").exists()
    });
    fs::remove_file(scratch.path().join("probes.hold")).expect("release the load");
    let mut stdin = child.stdin.take().expect("the program's input");
    writeln!(stdin, "go").expect("release the program");
    drop(stdin);

    let recorded = child.wait_with_output().expect("wait for microscope");
    assert!(recorded.status.success(), "{recorded:?}");
    assert_probes_read(&recorded);
    let profile = scratch.path().join("held.usprof");
    let report = assert_success(microscope(&["report", &profile.to_string_lossy()]));
    assert!(report.contains("in 2 zones from 2 sites."), "{report}");
}

#[test]
fn report_reshapes_stacks_in_the_order_the_flags_are_given() {
    let scratch = support::ScratchDir::new("cli-reshapes");
    let profile = scratch.path().join("recursion.usprof");
    let recorded = microscope_command()
        .args(["record", "-o"])
        .arg(&profile)
        .arg("--")
        .arg(fixture("build/test-programs/profile-recursion"))
        .arg("300")
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record");
    assert!(recorded.status.success(), "{recorded:?}");
    let profile = profile.to_string_lossy();
    let tree = |flags: &[&str]| -> Vec<(String, String)> {
        let mut arguments = vec!["report", &*profile, "--tree", "--min-percent", "5"];
        arguments.extend_from_slice(flags);
        assert_success(microscope(&arguments))
            .lines()
            .filter_map(|line| {
                let (total, rest) = line.trim_start().split_once("% ")?;
                let (_, name) = rest.trim_start().split_once("%  ")?;
                total.parse::<f64>().ok()?;
                Some((total.to_owned(), name.to_owned()))
            })
            .collect()
    };
    let under_main = |rows: Vec<(String, String)>| -> std::collections::BTreeSet<String> {
        let mut stack: Vec<(usize, String)> = Vec::new();
        let mut paths = std::collections::BTreeSet::new();
        for (_, name) in rows {
            let depth = name.len() - name.trim_start().len();
            stack.retain(|(above, _)| *above < depth);
            stack.push((depth, name.trim().to_owned()));
            if let Some(main) = stack.iter().position(|(_, name)| name == "main") {
                let below: Vec<&str> = stack[main + 1..]
                    .iter()
                    .map(|(_, name)| name.as_str())
                    .collect();
                if !below.is_empty() {
                    paths.insert(below.join("/"));
                }
            }
        }
        paths
    };
    let set = |paths: &[&str]| {
        paths
            .iter()
            .map(|path| (*path).to_owned())
            .collect::<std::collections::BTreeSet<_>>()
    };

    let root = |rows: &[(String, String)]| rows[0].0.clone();
    let plain = tree(&[]);
    assert!(plain.len() > 20, "{plain:?}");
    let cycles = tree(&["--merge", "children", "--collapse-recursion"]);
    assert_eq!(root(&cycles), root(&plain));
    let merged = set(&["self", "self/work", "visit", "visit/work"]);
    assert_eq!(under_main(cycles), merged);
    assert_eq!(
        under_main(tree(&["--collapse-recursion", "--merge", "children"])),
        merged
    );
    assert_eq!(
        under_main(tree(&["--collapse-recursion"])),
        set(&[
            "self",
            "self/work",
            "visit",
            "visit/children",
            "visit/children/work"
        ])
    );

    let folded = under_main(tree(&["--collapse", "self"]));
    assert!(
        folded.contains("self/work") && !folded.contains("self/self"),
        "{folded:?}"
    );
    assert!(folded.contains("visit/children/visit"), "{folded:?}");
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(name)
}

fn microscope_command() -> Command {
    let mut command = Command::new(support::microscope_bin());
    command.env(
        "MICROSCOPE_CONFIG",
        fixture("tests/support/settings/ascii.toml"),
    );
    command
}

fn microscope(arguments: &[&str]) -> Output {
    microscope_command()
        .args(arguments)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope")
}

fn batch_output(arguments: &[&str], commands: &[&str]) -> Output {
    let mut all = vec!["debug", "--batch"];
    for command in commands {
        all.extend(["--eval", command]);
    }

    all.extend_from_slice(arguments);
    microscope(&all)
}

fn batch(arguments: &[&str], commands: &[&str]) -> String {
    assert_success(batch_output(arguments, commands))
}

fn piped(arguments: &[&str], commands: &[&str]) -> (String, String) {
    let output = piped_output(arguments, commands);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();

    (assert_success(output), stderr)
}

fn piped_output(arguments: &[&str], commands: &[&str]) -> Output {
    let mut child = microscope_command()
        .arg("debug")
        .args(arguments)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start microscope");
    let mut stdin = child.stdin.take().expect("microscope's stdin");
    for command in commands {
        writeln!(stdin, "{command}").expect("write a command");
    }

    drop(stdin);
    child.wait_with_output().expect("wait for microscope")
}

fn assert_success(output: Output) -> String {
    assert!(
        output.status.success(),
        "microscope failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).expect("UTF-8 output")
}

fn assert_failure(output: &Output, expected: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !output.status.success() && stderr.contains(expected),
        "expected failure containing {expected:?}:\nstdout:\n{}\nstderr:\n{stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn assert_no_sgr(output: &str) {
    assert!(
        !output.contains("\x1b["),
        "unexpected terminal styling in {output:?}"
    );
}

fn assert_in_order(output: &str, expected: &[&str]) {
    let mut rest = output;
    for text in expected {
        let found = rest
            .find(text)
            .unwrap_or_else(|| panic!("{text:?} does not follow in:\n{output}"));
        rest = &rest[found + text.len()..];
    }
}

fn line_index(lines: &[&str], from: usize, predicate: impl Fn(&str) -> bool) -> usize {
    lines[from..]
        .iter()
        .position(|line| predicate(line))
        .map_or_else(
            || panic!("no matching line after {from} in:\n{}", lines.join("\n")),
            |index| from + index,
        )
}

fn symbol_address(executable: &std::path::Path, name: &str) -> u64 {
    let data = fs::read(executable).expect("read fixture");
    let object = object::File::parse(data.as_slice()).expect("parse fixture");

    object
        .symbols()
        .find_map(|symbol| {
            (symbol.name().ok() == Some(name) && symbol.is_definition()).then(|| symbol.address())
        })
        .unwrap_or_else(|| panic!("fixture has no defined symbol named {name:?}"))
}

fn frames_line(needle: &str) -> usize {
    fs::read_to_string(fixture("tests/fixtures/c/frames.c"))
        .expect("read frames fixture")
        .lines()
        .position(|line| line.contains(needle))
        .unwrap_or_else(|| panic!("frames.c has no line containing {needle:?}"))
        + 1
}

fn process_state(pid: u32) -> Option<char> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;

    stat.rsplit_once(')')?.1.trim_start().chars().next()
}

const DEADLINE: Duration = Duration::from_secs(30);

struct Microscope {
    child: Child,
    stdout: mpsc::Receiver<String>,
    transcript: String,
    stderr: Option<thread::JoinHandle<String>>,
}

impl Microscope {
    fn spawn(command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("run microscope");
        let stdout = child.stdout.take().expect("stdout pipe");
        let mut stderr = child.stderr.take().expect("stderr pipe");
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let stderr = thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });

        Self {
            child,
            stdout: receiver,
            transcript: String::new(),
            stderr: Some(stderr),
        }
    }

    fn id(&self) -> u32 {
        self.child.id()
    }

    fn send(&mut self, text: &str) {
        self.child
            .stdin
            .as_mut()
            .expect("microscope stdin")
            .write_all(text.as_bytes())
            .expect("write to microscope");
    }

    fn close_stdin(&mut self) {
        drop(self.child.stdin.take());
    }

    fn line(&mut self, what: &str, predicate: impl Fn(&str) -> bool) -> String {
        let deadline = Instant::now() + DEADLINE;
        loop {
            let line = self
                .stdout
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| {
                    panic!(
                        "microscope never printed {what} ({error}):\n{}",
                        self.transcript
                    )
                });
            self.transcript.push_str(&line);
            self.transcript.push('\n');
            if predicate(&line) {
                return line;
            }
        }
    }

    fn finish(mut self) -> std::process::Output {
        let mut status = None;
        support::wait_until("microscope exits", || {
            status = self.child.try_wait().expect("poll microscope");
            status.is_some()
        });
        let deadline = Instant::now() + DEADLINE;
        loop {
            match self
                .stdout
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(line) => {
                    self.transcript.push_str(&line);
                    self.transcript.push('\n');
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    panic!("microscope's output never closed:\n{}", self.transcript)
                }
            }
        }

        let stderr = self
            .stderr
            .take()
            .expect("stderr reader")
            .join()
            .expect("read microscope stderr");

        std::process::Output {
            status: status.expect("exit status"),
            stdout: std::mem::take(&mut self.transcript).into_bytes(),
            stderr: stderr.into_bytes(),
        }
    }
}

impl Drop for Microscope {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn help_is_task_oriented_and_progressive() {
    let root = assert_success(microscope(&["-h"]));
    assert_in_order(
        &root,
        &[
            "Debug, profile, and query the telemetry of Linux x86-64 programs",
            "Usage:",
            "Debug:",
            "Profile:",
            "Telemetry:",
            "Cloud:",
            "Setup:",
            "Options:",
            "Exit codes:",
        ],
    );

    let short = assert_success(microscope(&["debug", "-h"]));
    assert_in_order(
        &short,
        &[
            "Debug a program, a running process, or a core dump",
            "Usage:",
            "Target:",
            "Commands:",
            "Settings:",
            "Examples:",
        ],
    );
    for invocation in [
        "microscope debug [OPTIONS] [PROGRAM] [-- <ARGS>...]",
        "microscope debug ./server -- --port 8080",
        "microscope debug --attach 1234",
        "microscope debug --core core.1234",
        "--launch <NAME>",
    ] {
        assert!(short.contains(invocation), "{short}");
    }

    for advanced in ["--sysroot", "--module-path", "--source-map"] {
        assert!(!short.contains(advanced), "{short}");
    }

    let long = assert_success(microscope(&["debug", "--help"]));
    assert_in_order(
        &long,
        &[
            "Target:",
            "Commands:",
            "Settings:",
            "Core dump files:",
            "Debug information:",
            "Launch environment:",
            "Examples:",
        ],
    );
    for advanced in ["--sysroot", "--module-path", "--source-map"] {
        assert!(long.contains(advanced), "{long}");
    }

    assert!(!root.contains("microscope dap ["), "{root}");
    assert!(!long.contains("microscope dap ["), "{long}");

    for subcommand in ["debug", "dap", "views", "config"] {
        assert!(root.contains(subcommand), "{root}");
        let own = assert_success(microscope(&[subcommand, "--help"]));
        assert!(own.contains(&format!("microscope {subcommand}")), "{own}");
    }
}

#[test]
fn an_empty_command_prints_short_help() {
    let empty = microscope(&[]);
    let short_help = microscope(&["-h"]);

    assert!(
        empty.status.success(),
        "{}",
        String::from_utf8_lossy(&empty.stderr)
    );
    assert_eq!(empty.stdout, short_help.stdout);
    assert_eq!(empty.stderr, short_help.stderr);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one case for each command-line mistake and its message"
)]
fn command_line_errors_explain_themselves() {
    let missing_process = i32::MAX.to_string();
    for (arguments, expected) in [
        (
            &["debug", "--attach", &missing_process, "--batch"][..],
            "pass PROGRAM explicitly",
        ),
        (
            &["debug", "--core", SEGV_CORE, "--attach", "1"],
            "cannot be used with",
        ),
        (
            &["debug", "--core", SEGV_CORE, "--cwd", "/", "--batch"],
            "cannot be used with",
        ),
        (
            &["debug", "--allow-module-mismatch", BASIC],
            "--core <CORE>",
        ),
        (&["debug", "--sysroot", "/", BASIC], "--core <CORE>"),
        (&["debug", "--module-path", "/", BASIC], "--core <CORE>"),
        (
            &["debug", "--env", "novalue", BASIC],
            "expected NAME=VALUE, found 'novalue'",
        ),
        (
            &["debug", BASIC, "--source-map", "/nonexistent"],
            "'--source-map <FROM=TO>': expected FROM=TO, found '/nonexistent'",
        ),
        (
            &[
                "debug",
                "--core",
                "build/test-programs/core-foreign/crash.core",
                "--module-path",
                "absent",
                "--batch",
            ],
            "cannot search absent for core dump modules: No such file or directory",
        ),
        (
            &[
                "debug",
                "--core",
                "build/test-programs/core-missing-executable/crash.core",
                "--batch",
            ],
            "no longer exists; supply the executable explicitly",
        ),
        (
            &[
                "debug",
                "--core",
                "build/test-programs/crash-gcc-o0",
                "--batch",
            ],
            "invalid core dump: the ELF file is not a core dump",
        ),
        (
            &[
                "debug",
                "--core",
                SEGV_CORE,
                "build/test-programs/crash-gcc-o0-rebuilt",
                "--batch",
            ],
            "does not match the image recorded in the core dump: the build-id note differs; allow module mismatches",
        ),
        (
            &["record", "--set", "record.stack-bytes=65536", "--", "true"],
            "stack-bytes is at most 65528, the most stack perf copies per sample",
        ),
        (
            &[
                "record",
                "--set",
                "record.stack-bytes=1000000",
                "--",
                "true",
            ],
            "stack-bytes is at most 65528, the most stack perf copies per sample",
        ),
        (
            &["record", "--save-on-slow", "10ms", "--", "true"],
            "save a window or end a segment: give --window or --continuous",
        ),
        (
            &[
                "record",
                "--window",
                "1s",
                "--save-on-errno",
                "ENOPE",
                "--",
                "true",
            ],
            "--save-on-errno: ENOPE is not an errno",
        ),
        (
            &[
                "record",
                "--window",
                "1s",
                "--syscalls",
                "off",
                "--save-on-errno",
                "EIO",
                "--",
                "true",
            ],
            "need system calls, which this recording does not keep",
        ),
    ] {
        assert_failure(&microscope(arguments), expected);
    }
}

#[test]
fn a_controller_panic_releases_an_attached_process_unharmed() {
    for (after, command) in [("backtrace", "backtrace"), ("continue", "continue")] {
        let mut target = support::ExternalProcess::spawn(&fixture("build/test-programs/attach"));
        let process = target.process_id().get().to_string();
        let output = microscope_command()
            .env("MICROSCOPE_TEST_PANIC_AFTER", after)
            .args(["debug", "--batch", "--attach", &process])
            .args(["--eval", "break attach_breakpoint"])
            .args(["--eval", "awatch attach_value"])
            .args(["--eval", command])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stdin(Stdio::null())
            .output()
            .expect("run microscope");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{after}: {stderr}");
        assert!(stderr.contains("a panic injected"), "{after}: {stderr}");
        target.release();
        assert_eq!(target.wait().code(), Some(23), "{after}: {stderr}");
    }
}

#[test]
fn a_waiter_panic_releases_an_attached_process_unharmed() {
    let mut target =
        support::ExternalProcess::spawn(&fixture("build/test-programs/attach-sleepers"));
    let process = target.process_id().get();
    let mut microscope = Microscope::spawn(
        microscope_command()
            .env("MICROSCOPE_TEST_WAITER_PANIC_AFTER", "continue")
            .args(["debug", "--batch", "--attach", &process.to_string()])
            .args(["--eval", "break attach_breakpoint"])
            .args(["--eval", "continue"])
            .current_dir(env!("CARGO_MANIFEST_DIR")),
    );
    microscope.close_stdin();
    microscope.line("the breakpoint", |line| {
        line.starts_with("breakpoint 1 set at attach_breakpoint")
    });

    let pid = u32::try_from(process).expect("PID fits u32");
    support::wait_until("the attached process runs", || {
        process_state(pid) == Some('S')
    });
    target.release();

    let output = microscope.finish();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("a panic injected by MICROSCOPE_TEST_WAITER_PANIC_AFTER"),
        "{stderr}"
    );
    assert!(
        stderr.contains("the session of [1] failed, so its process was released or killed"),
        "{stderr}"
    );
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert_eq!(target.wait().code(), Some(23), "{stderr}");
}

#[test]
fn termination_signals_release_an_attached_process_unharmed() {
    for signal in [Signal::SIGTERM, Signal::SIGHUP] {
        for running in [false, true] {
            let case = format!(
                "{signal} with the process {}",
                if running { "running" } else { "stopped" }
            );
            let mut target =
                support::ExternalProcess::spawn(&fixture("build/test-programs/attach"));
            let process = target.process_id().get();
            let mut microscope = Microscope::spawn(
                microscope_command()
                    .args(["debug", "--attach", &process.to_string()])
                    .current_dir(env!("CARGO_MANIFEST_DIR")),
            );
            microscope.send("break attach_breakpoint\n");
            microscope.line("the breakpoint", |line| {
                line.starts_with("breakpoint 1 set at attach_breakpoint")
            });

            if running {
                microscope.send("continue\n");
                let pid = u32::try_from(process).expect("PID fits u32");
                support::wait_until("the attached process runs", || {
                    process_state(pid) == Some('S')
                });
            }

            kill(
                Pid::from_raw(i32::try_from(microscope.id()).expect("debugger PID fits i32")),
                signal,
            )
            .expect("signal microscope");
            let output = microscope.finish();
            target.release();
            assert_eq!(target.wait().code(), Some(23), "{case}: {output:?}");
            assert_eq!(
                output.status.code(),
                Some(128 + signal as i32),
                "{case}: {output:?}"
            );
        }
    }
}

#[test]
fn a_cli_panic_releases_an_attached_process_unharmed() {
    let mut target =
        support::ExternalProcess::spawn(&fixture("build/test-programs/attach-sleepers"));
    let process = target.process_id().get().to_string();
    let output = microscope_command()
        .env("MICROSCOPE_TEST_CLI_PANIC", "1")
        .args(["debug", "--batch", "--attach", &process])
        .args(["--eval", "break attach_breakpoint"])
        .args(["--eval", "continue"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("a panic injected"), "{stderr}");

    target.release();
    assert_eq!(target.wait().code(), Some(23), "{stderr}");
    assert_eq!(output.status.code(), Some(1), "{stderr}");
}

#[test]
fn attach_by_name_needs_exactly_one_process_of_that_name() {
    let directory = support::ScratchDir::new("cli-attach-name");
    let name = format!("named-{}", std::process::id());
    let copy = directory.path().join(&name);
    fs::copy(fixture("build/test-programs/attach"), &copy).expect("copy the fixture");
    let mut target = support::ExternalProcess::spawn(&copy);
    let stdout = batch(&["--attach", &name], &["quit"]);
    assert!(stdout.is_empty(), "{stdout}");
    target.release();
    assert_eq!(target.wait().code(), Some(23));

    let script = format!("app-{}.js", std::process::id());
    let mut runner = support::ExternalProcess::spawn_command(
        Command::new(fixture("build/test-programs/attach")).arg(directory.path().join(&script)),
    );
    let stdout = batch(&["--attach", &script], &["quit"]);
    assert!(stdout.is_empty(), "{stdout}");
    runner.release();
    assert_eq!(runner.wait().code(), Some(23));

    let first = support::ExternalProcess::spawn(&copy);
    let second = support::ExternalProcess::spawn(&copy);
    let output = batch_output(&["--attach", &name], &["quit"]);

    for process in [&first, &second] {
        assert_failure(
            &output,
            &format!("  {}  {}  (command)", process.process_id(), copy.display()),
        );
    }

    assert_failure(
        &output,
        &format!("2 processes match '{name}'; attach to one by its id:\n"),
    );
    assert_failure(
        &batch_output(&["--attach", "no-such-process-name"], &["quit"]),
        "no process matches 'no-such-process-name'",
    );
}

#[test]
fn color_follows_the_choice_and_the_environment_on_both_streams() {
    assert_no_sgr(&batch(&[BASIC], &["help"]));
    let colored_help = assert_success(microscope(&["--color", "always", "-h"]));
    assert!(colored_help.contains("\x1b["), "{colored_help:?}");
    let plain_help = microscope_command()
        .env("CLICOLOR_FORCE", "1")
        .args(["--color", "never", "-h"])
        .output()
        .expect("run microscope help with color disabled");
    assert_no_sgr(&assert_success(plain_help));

    let never = microscope_command()
        .env("CLICOLOR_FORCE", "1")
        .args(["debug", "--batch", "--color", "never", "--eval", "help"])
        .arg(fixture(BASIC))
        .output()
        .expect("run microscope with color disabled");
    assert_no_sgr(&assert_success(never));

    let forced = batch_output(
        &["--color", "always", BASIC],
        &["help", "break breakpoint_target", "run", "invalid"],
    );
    let stdout = String::from_utf8_lossy(&forced.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&forced.stderr).into_owned();
    assert!(!forced.status.success(), "{stdout}");

    assert!(stdout.contains("\x1b[1m\x1b[94mbreak\x1b[0m"), "{stdout:?}");
    assert!(stdout.contains("\x1b[94mb\x1b[0m"), "{stdout:?}");
    assert!(
        !stdout.contains("\x1b[94m\x1b[0m"),
        "empty aliases emitted styling: {stdout:?}"
    );

    for plain in ["commands", "Set a breakpoint", "Use `help <command>`"] {
        assert!(!stdout.contains(&format!("\x1b[2m{plain}")), "{stdout:?}");
    }

    let current = stdout
        .lines()
        .find(|line| line.contains("uint64_t breakpoint_target("))
        .expect("current source line");
    let (margin, source) = current.split_once("| ").expect("source separator");
    assert!(
        margin.contains("\x1b["),
        "metadata was not styled: {current:?}"
    );
    assert!(
        source.contains("uint64_t breakpoint_target(\x1b[") && source.contains("void\x1b[0m)"),
        "the keyword was not highlighted: {current:?}"
    );

    assert!(
        stderr.contains("\x1b[1m\x1b[91merror\x1b[0m: --eval #4: unknown command 'invalid'"),
        "{stderr:?}"
    );
}

#[test]
fn batch_mode_streams_commands_from_stdin() {
    let output = piped_output(
        &["--batch", BASIC],
        &["break breakpoint_target", "invalid", "run", "quit"],
    );
    assert_failure(&output, "error: stdin:2: unknown command 'invalid'");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("breakpoint 1 set at breakpoint_target"),
        "{stdout}"
    );
    assert!(!stdout.contains("stopped at breakpoint"), "{stdout}");
}

#[test]
fn piped_input_reports_errors_and_runs_to_its_end() {
    let (stdout, stderr) = piped(
        &[BASIC],
        &["invalid", "break breakpoint_target", "run", "registers"],
    );
    assert!(
        stderr.contains("stdin:1: unknown command 'invalid'"),
        "{stderr}"
    );
    assert!(stdout.starts_with("debugging "), "{stdout}");
    assert!(stdout.lines().any(|line| line.starts_with("rax ")));
    assert!(stdout.lines().any(|line| line.starts_with("orig_rax ")));
}

#[test]
fn command_errors_show_the_usage_or_the_reason() {
    let (stdout, stderr) = piped(
        &[BASIC],
        &[
            "run ignored",
            "break",
            "info symbol",
            "info view",
            "info breakpoints 0x10",
            "info core",
            "handle SIGNOPE nostop",
            "handle SIGUSR1 sometimes",
            "handle",
            "clear",
            "cls",
        ],
    );

    let info =
        "usage: info breakpoints|watchpoints|signals|modules|calls|core|symbol|view [argument...]";
    let clear = "cannot clear screen: stdout is not an ANSI terminal";
    assert_in_order(
        &stderr,
        &[
            "usage: run\n",
            "no frame is selected to take a line from (the inferior has not been launched); \
             give a location",
            info,
            info,
            info,
            "no core dump is open",
            "unknown signal 'SIGNOPE'",
            "unknown signal action 'sometimes'",
            "usage: handle <signal> [action] [action] [action]",
            clear,
            clear,
        ],
    );
    assert!(!stdout.contains("\x1b[2J\x1b[H"), "{stdout:?}");
}

#[test]
fn help_lists_every_command_and_details_one_by_name_or_alias() {
    let stdout = batch(
        &[BASIC],
        &[
            "help",
            "help clear",
            "help del",
            "help fin",
            "help break",
            "help where",
            "help continue",
        ],
    );
    for expected in [
        "  Clear and redraw the terminal\n  aliases: cls",
        "delete <ids...>",
        "aliases: del, d",
        "  Run until the selected frame returns to its caller\n  aliases: fin, f",
        "  aliases: b\n  usage: break [location] [if condition...] [hits hit-condition] [log message] [disabled]",
        "  Show the selected frame's execution location",
        "  Continue execution\n  aliases: c",
    ] {
        assert!(stdout.contains(expected), "{expected:?} in:\n{stdout}");
    }

    let (overview, _) = stdout
        .split_once("Use `help <command>` for aliases and usage.")
        .expect("the overview's last line");
    assert!(!overview.contains("<function"), "{overview}");
    for absent in [
        "break\n  Set a breakpoint",
        "finish\n  Run until the selected frame returns",
        "usage: where",
        "  Show the selected frame's execution location\n  aliases:",
        "usage: continue",
    ] {
        assert!(!stdout.contains(absent), "{absent:?} in:\n{stdout}");
    }
}

#[test]
fn every_co_hit_prints_a_line_of_its_own() {
    let mut commands = vec!["break contended", "run", "threads"];
    for _ in 0..10 {
        commands.extend(["continue", "threads"]);
    }

    let stdout = batch(&["build/test-programs/hit-count-threads"], &commands);

    let header = stdout
        .lines()
        .find(|line| line.starts_with("stopped at breakpoint 1 (hit 1) in contended at "))
        .unwrap_or_else(|| panic!("no stop in:\n{stdout}"));
    assert!(
        header.contains("hit-count-threads.c:16 [thread ") && header.ends_with(" of 5]"),
        "{header}"
    );

    let place = " in contended at tests/fixtures/c/hit-count-threads.c:16";
    let mut co_hits = 0;
    for stop in stdout.split("\nstopped at breakpoint 1 ").skip(1) {
        let stopped = stop
            .split_once("[thread ")
            .and_then(|(_, rest)| rest.split_once(' '))
            .map(|(thread, _)| thread)
            .expect("the stop names its thread");
        let mut listed = BTreeSet::new();
        let mut reported = BTreeSet::new();
        for line in stop.lines() {
            if let Some(rest) = line.strip_prefix("thread ") {
                let (thread, rest) = rest.split_once(' ').expect("a co-hit names its thread");
                let hit = rest
                    .strip_prefix("also stopped at breakpoint 1 (hit ")
                    .and_then(|rest| rest.strip_suffix(&format!("){place}")))
                    .unwrap_or_else(|| panic!("{line:?}"));
                reported.insert((thread.to_owned(), hit.to_owned()));
            } else if let Some((thread, hit)) = line
                .strip_prefix("  ")
                .and_then(|rest| rest.split_once(' '))
                .and_then(|(thread, rest)| {
                    let (_, hit) = rest.split_once(": stopped at breakpoint 1 (hit ")?;
                    Some((thread, hit.strip_suffix(')')?))
                })
            {
                listed.insert((thread.to_owned(), hit.to_owned()));
            } else if let Some(selected) = line.strip_prefix("* ") {
                assert!(selected.starts_with(&format!("{stopped} ")), "{stop}");
            }
        }

        assert_eq!(reported, listed, "{stop}");
        co_hits += reported.len();
    }

    assert!(co_hits > 0, "{stdout}");
}

#[test]
fn threads_say_when_what_they_run_is_unknown() {
    let stdout = batch(
        &["build/test-programs/tokio-workers-lines"],
        &["break truth_reached", "run", "threads"],
    );
    let threads = stdout
        .lines()
        .filter(|line| line.contains(" stopped"))
        .filter(|line| line.starts_with("  ") || line.starts_with("* "))
        .collect::<Vec<_>>();
    assert_eq!(threads.len(), 5, "{stdout}");
    for thread in threads {
        assert!(
            thread.ends_with(
                " — unknown: what the thread does for tokio cannot be read: the program \
                 describes no type \
                 std::sys::thread_local::native::eager::Storage<tokio::runtime::context::Context>"
            ),
            "{stdout}"
        );
    }
}

#[test]
fn tokio_tasks_are_listed_by_number() {
    let stdout = batch(
        &["build/test-programs/tokio-workers-o0"],
        &["break truth_reached", "run", "tasks"],
    );
    let tasks = stdout
        .lines()
        .filter_map(|line| {
            line.strip_prefix("  [")
                .or_else(|| line.strip_prefix("* ["))
        })
        .map(|line| {
            let (number, rest) = line.split_once(']').expect("a task number");
            (number.parse::<u64>().expect("a number"), rest)
        })
        .collect::<Vec<_>>();
    let numbers = tasks.iter().map(|(number, _)| *number).collect::<Vec<_>>();
    assert_eq!(numbers, (3..=12).collect::<Vec<_>>(), "{stdout}");
    for (number, rest) in &tasks {
        let expected = match number {
            3 => " — receiving; senders: 1",
            4 => " — sleeping until +",
            11 => " — running a blocking closure (thread ",
            12 => " — queued in the blocking pool",
            _ => " — ",
        };

        assert!(rest.contains(expected), "{stdout}");
        if *number < 11 {
            assert!(
                rest.starts_with(" leaf at tests/fixtures/rust/tokio/workers/src/main.rs:"),
                "{stdout}"
            );
        }
    }
}

#[test]
fn a_task_without_user_code_is_placed_by_what_it_awaits() {
    let stdout = batch(
        &[
            "--core",
            "build/test-programs/tokio-values-o0.core",
            "build/test-programs/tokio-values-o0",
        ],
        &["tasks -g"],
    );
    assert!(
        stdout
            .lines()
            .any(|line| line
                .starts_with("3 tasks in awaiting core::future::pending::Pending<u32>: ")),
        "{stdout}"
    );
    assert!(!stdout.contains("<runtime code>"), "{stdout}");
}

#[test]
fn a_task_says_where_it_was_created() {
    let created = |program: &str, commands: &[&str], source: &str| {
        let stdout = batch(&[program], commands);
        let line = stdout
            .lines()
            .find_map(|line| line.strip_prefix("    created "))
            .unwrap_or_else(|| panic!("a creation: {stdout}"))
            .to_owned();
        let (place, number) = line
            .rsplit_once(':')
            .unwrap_or_else(|| panic!("a line: {line}"));
        let number = number.parse::<usize>().expect("a line number");
        let text = std::fs::read_to_string(fixture(source)).expect("the fixture's source");
        let creating = text.lines().nth(number - 1).expect("the line").to_owned();
        (place.to_owned(), creating)
    };

    let source = "tests/fixtures/rust/tokio/workers/src/main.rs";
    let (place, creating) = created(
        "build/test-programs/tokio-workers-unstable",
        &["break truth_reached", "run", "task 4", "task"],
        source,
    );
    assert_eq!(place, format!("at {source}"));
    assert!(creating.contains("tokio::spawn("), "{creating}");
    let source = "tests/fixtures/go/workers/main.go";
    let (place, creating) = created(
        "build/test-programs/workers-go-o0",
        &["break main.worker", "run", "goroutine"],
        source,
    );
    assert_eq!(place, format!("by main.main at {source}"));
    assert!(creating.trim_start().starts_with("go "), "{creating}");
}

#[test]
fn a_task_panic_says_where_and_in_which_task() {
    let stdout = batch(
        &["build/test-programs/tokio-panics-o0", "--", "format"],
        &["run", "threads"],
    );
    let (header, rest) = stdout
        .split_once(":\npanicked: formatted 7 times\n")
        .unwrap_or_else(|| panic!("a panic stop: {stdout}"));
    let header = header.lines().last().expect("the stop's header");
    let source = "tests/fixtures/rust/tokio/panics/src/main.rs";
    let line = support::source_line(source, "// PANIC: format");
    assert!(
        header.starts_with(&format!(
            "stopped as an exception was raised in formatted at {source}:{line} [thread "
        )),
        "{stdout}"
    );

    let (thread, task) = header
        .rsplit_once("[thread ")
        .and_then(|(_, rest)| rest.split_once(" of "))
        .and_then(|(thread, rest)| Some((thread, rest.split_once("] ")?.1)))
        .unwrap_or_else(|| panic!("a thread and task: {header}"));
    assert!(task.starts_with('[') && task.ends_with(']'), "{header}");
    assert!(
        rest.lines()
            .any(|line| line.starts_with(&format!("* {thread} "))
                && line.ends_with(&format!(" — {task}"))),
        "{stdout}"
    );
    assert!(
        rest.contains(&format!(
            "=> {line} |     panic!(\"formatted {{count}} times\");"
        )),
        "{stdout}"
    );
}

#[test]
fn finishing_a_tasks_function_says_the_task_finished() {
    let source = "tests/fixtures/rust/tokio/steps/src/main.rs";
    let line = support::source_line(source, "// STEP: task-last");
    let stdout = batch(
        &["build/test-programs/tokio-steps-o0"],
        &[
            &format!("break main.rs:{line}"),
            "run",
            "delete 1",
            "finish",
        ],
    );
    let (_, finished) = stdout
        .split_once("deleted breakpoint 1\n")
        .unwrap_or_else(|| panic!("a finish: {stdout}"));
    let header = finished.lines().next().expect("the stop's header");
    let task = header
        .strip_prefix("stopped as task ")
        .and_then(|rest| rest.split_once(" finished, after frame return in "))
        .map_or_else(|| panic!("the task finished: {stdout}"), |(task, _)| task);
    assert!(header.ends_with(&format!(" [{task}]")), "{stdout}");
    assert!(
        finished.contains("returned (Poll<u64>) task = Ready("),
        "{stdout}"
    );
}

#[test]
fn a_runtimes_frames_fold_into_a_line() {
    let stdout = batch(
        &["build/test-programs/tokio-workers-o0"],
        &["break task_reached", "run", "bt", "bt -r", "frame 20", "bt"],
    );

    let [folded, raw, selected, _] = stdout.split("\nunwind stopped").collect::<Vec<_>>()[..]
    else {
        panic!("three backtraces: {stdout}");
    };

    let selected = selected
        .split_once("=> ")
        .and_then(|(_, rest)| rest.split_once('\n'))
        .map_or(selected, |(_, rest)| rest);
    let frames = |text: &str| {
        text.lines()
            .filter(|line| line.starts_with('#') || line.starts_with("    … #"))
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };

    let (folded, raw, selected) = (frames(folded), frames(raw), frames(selected));
    let last = raw.len() - 1;
    assert!(raw.iter().all(|line| line.starts_with('#')), "{stdout}");
    assert!(
        raw.iter()
            .any(|line| line.contains(" in run<alloc::sync::Arc<")),
        "{stdout}"
    );
    assert_in_order(
        &folded.join("\n"),
        &[
            "#0 ",
            " in task_reached at ",
            "#1 ",
            " in leaf at ",
            "#2 ",
            " in middle at ",
            "#3 ",
            " in top at ",
            &format!(
                "\n    … #4–#{last}: {} frames of the runtime; `bt -r` shows them",
                last - 3
            ),
        ],
    );
    assert_eq!(folded.len(), 5, "{stdout}");

    assert!(
        selected.iter().any(|line| line.starts_with("#20 ")),
        "{stdout}"
    );
    assert!(
        selected.iter().any(|line| line.starts_with("    … #4–#")),
        "{stdout}"
    );
    assert!(selected.len() < raw.len(), "{stdout}");
}

#[test]
fn a_thread_blocked_on_a_future_shows_its_awaits() {
    let backtrace = |program: &str, mode: &str| {
        let mut microscope = Microscope::spawn(
            microscope_command()
                .arg("debug")
                .args([fixture(program).as_os_str(), "--".as_ref(), mode.as_ref()])
                .current_dir(env!("CARGO_MANIFEST_DIR")),
        );
        microscope.send("break truth_reached\nrun\n");
        let driver = microscope.line("the driving thread", |line| {
            line.starts_with("TRUTH\tdriver\t")
        });
        let driver = driver.rsplit('\t').next().expect("a thread id").to_owned();
        microscope.line("the checkpoint", |line| {
            line.starts_with("stopped at breakpoint 1")
        });
        microscope.send(&format!("thread {driver}\nbt\nquit\n"));
        microscope.close_stdin();
        let stdout = assert_success(microscope.finish());
        let (_, trace) = stdout
            .split_once(&format!("selected thread {driver}"))
            .unwrap_or_else(|| panic!("the driver's backtrace: {stdout}"));

        trace.to_owned()
    };

    let source = "at tests/fixtures/rust/tokio/drivers/src/main.rs:";
    let trace = backtrace("build/test-programs/tokio-drivers-o0", "current");
    assert_in_order(
        &trace,
        &[
            "\n    in the future the next frame drives:\n",
            " awaiting tokio::sync::oneshot::Receiver<u32> from tokio-drivers-o0 — empty\n",
            &format!(" in async waiting {source}28\n"),
            &format!(" in async driven {source}36\n"),
            "    on the thread's stack:\n#17 ",
            " in {closure#0}<…> at ",
            "\nunwind stopped",
        ],
    );
    let trace = backtrace("build/test-programs/tokio-drivers-o3", "handle");
    assert!(
        trace.contains(
            " drives is not shown in full: `f`, which holds the future, is unavailable: \
             the value is optimized out\n"
        ),
        "{trace}"
    );
}

#[test]
fn batch_mode_sets_skips_and_amends_breakpoint_hit_conditions() {
    let stdout = batch(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break counted ==3",
            "break shared %4",
            "run",
            "breakpoints",
            "continue",
            "ignore 1 5",
            "hits 2 always",
            "info breakpoints",
            "delete 2",
            "continue",
            "hits 1 ==2",
            "continue",
            "breakpoints",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "breakpoint 1 set at counted at tests/fixtures/c/hit-counts.c:11, stops at hits ==3\n",
            "breakpoint 2 set at 2 locations, stops at hits %4\n",
            "stopped at breakpoint 2 (hit 4) in ",
            "1   +      2  counted at tests/fixtures/c/hit-counts.c:11  hits ==3\n",
            "2   +      4  shared, 2 locations                          hits %4\n",
            "stopped at breakpoint 1 (hit 3) in ",
            "breakpoint 1 ignores its next 5 hits\n",
            "breakpoint 2 stops at every hit, hit 4 times so far\n",
            "1   +      3  counted at tests/fixtures/c/hit-counts.c:11  hits >=9\n",
            "2   +      4  shared, 2 locations\n",
            "deleted breakpoint 2\n",
            "stopped at breakpoint 1 (hit 9) in ",
            "breakpoint 1 stops at hits ==2 (no later hit can stop), hit 9 times so far\n",
            "inferior exited with status 0\n",
            "1   +     40  counted at tests/fixtures/c/hit-counts.c:11  hits ==2 (no later hit can stop)\n",
        ],
    );
}

fn batch_with_settings(settings: &str, arguments: &[&str], commands: &[&str]) -> String {
    let directory = support::ScratchDir::new("cli-settings");
    let path = directory.path().join("config.toml");

    let settings = match settings.split_once("[stop]\n") {
        Some((before, after)) => format!("{before}[stop]\nelapsed = false\n{after}"),
        None => format!("{settings}\n[stop]\nelapsed = false\n"),
    };

    std::fs::write(&path, settings).expect("write the settings");
    let mut all = vec!["debug", "--batch"];
    for command in commands {
        all.extend(["--eval", command]);
    }

    all.extend_from_slice(arguments);
    assert_success(
        microscope_command()
            .env("MICROSCOPE_CONFIG", &path)
            .args(all)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stdin(Stdio::null())
            .output()
            .expect("run microscope"),
    )
}

#[test]
fn words_c_reserves_for_types_name_a_rust_programs_variables() {
    let output = batch(
        &["build/test-programs/strings-rust-o0"],
        &["break strings_target", "run", "whatis long", "p *long"],
    );
    assert_in_order(
        &output,
        &["type = &alloc::string::String", "(String) *long = \"zzz"],
    );
}

#[test]
fn c_base_types_cast_in_a_program_that_describes_none() {
    let output = batch(
        &["build/test-programs/strings-go-o0"],
        &[
            "break main.stringsTarget",
            "run",
            "p (unsigned char)300",
            "p ((char*)name.str)[1]",
            "whatis (long long unsigned)1",
            "p sizeof(long double)",
        ],
    );
    assert_in_order(
        &output,
        &[
            "(unsigned char) (unsigned char)300 = 44 ','",
            "(char) ((char*)name.str)[1] = 111 'o'",
            "type = unsigned long long",
            "(integer) sizeof(long double) = 16",
        ],
    );
}

#[test]
fn function_pointers_name_the_function_they_enter_in_another_module() {
    let shared = batch(
        &["build/test-programs/globals-shared"],
        &["break after_load", "run", "up", "p touch", "whatis *touch"],
    );
    assert_in_order(
        &shared,
        &[
            "(touch_fn) touch = 0x",
            " <dso_touch>\n",
            "type = int32_t (void)\n",
        ],
    );
}

#[test]
fn function_types_read_as_gdb_reads_them() {
    let compact = |text: &str| text.split_whitespace().collect::<String>();
    for compiler in ["gcc", "clang"] {
        let program = format!("build/test-programs/function-types-{compiler}-o0");
        let oracle = std::fs::read_to_string(format!("{program}.gdb-function-types"))
            .expect("the gdb oracle; run `just build-test-programs`");
        let rows: Vec<Vec<&str>> = oracle
            .lines()
            .map(|line| line.split('\t').collect())
            .collect();
        let mut commands = vec!["break main".to_owned(), "run".to_owned()];
        for row in &rows {
            commands.push(format!("whatis {}", row[0]));
            commands.push(format!("print {}", row[0]));
        }

        let commands: Vec<&str> = commands.iter().map(String::as_str).collect();
        let output = batch(&[&program], &commands);
        let mut types = output
            .lines()
            .filter_map(|line| line.strip_prefix("type = "));
        let mut values = output
            .lines()
            .filter(|line| line.starts_with('(') && line.contains(" = "));
        for row in &rows {
            let [name, gdb_type, gdb_function] = row[..] else {
                panic!("malformed oracle row {row:?}");
            };

            let ours = types.next().expect("a type per whatis");
            assert_eq!(compact(ours), compact(gdb_type), "{compiler} whatis {name}");
            let value = values.next().expect("a value per print");
            let function = value
                .strip_suffix('>')
                .and_then(|value| value.rsplit_once(" <"))
                .map_or("", |(_, function)| function);

            let expected = if name == "unary_pointer" {
                ""
            } else {
                gdb_function
            };

            assert_eq!(function, expected, "{compiler} print {name}: {value}");
        }
    }
}

#[test]
fn backtraces_cross_plt_stubs_without_call_frame_information() {
    let output = batch(
        &["build/test-programs/disassembly-gcc-mold"],
        &["break printf@plt", "run", "bt", "stepi", "bt"],
    );
    assert_in_order(
        &output,
        &[
            "stopped at breakpoint 1 (hit 1) in printf@plt at 0x",
            "#0  0x",
            " in printf@plt from disassembly-gcc-mold\n#1  0x",
            " in main at tests/fixtures/c/disassembly/main.c:",
            " in _start+0x",
            "unwind stopped: the outermost frame has no caller",
            "stopped after instruction step in printf@plt+0x6 at 0x",
            " in printf@plt+0x6 from disassembly-gcc-mold\n#1  0x",
            " in main at tests/fixtures/c/disassembly/main.c:",
            " in _start+0x",
            "unwind stopped: the outermost frame has no caller",
        ],
    );
}

#[test]
fn symbol_versions_tell_apart_definitions_of_one_name() {
    let output = batch(
        &[BASIC],
        &[
            "break main",
            "run",
            "break timer_create",
            "break timer_create@GLIBC_2.2.5",
        ],
    );

    let location = |name: &str| {
        output
            .lines()
            .find_map(|line| {
                let rest = line.split(&format!("{name} at ")).nth(1)?;
                rest.split_whitespace().next().map(str::to_owned)
            })
            .unwrap_or_else(|| panic!("no {name:?} in {output}"))
    };

    let (current, old) = (
        location("timer_create"),
        location("timer_create@GLIBC_2.2.5"),
    );
    assert_ne!(current, old, "{output}");
    assert_in_order(
        &output,
        &[
            "breakpoint 2 set at 2 locations",
            &format!("\n  timer_create at {current} in libc.so.6"),
            &format!("\n  timer_create@GLIBC_2.2.5 at {old} in libc.so.6"),
            &format!("breakpoint 3 set at timer_create@GLIBC_2.2.5 at {old} in libc.so.6"),
        ],
    );
    let described = batch(
        &[BASIC],
        &[
            "break main",
            "run",
            &format!("info symbol {old}"),
            &format!("info symbol {current}"),
        ],
    );
    assert_in_order(
        &described,
        &[
            "\ntimer_create@GLIBC_2.2.5 in section .text",
            "\ntimer_create in section .text",
        ],
    );
}

#[test]
fn pending_rust_function_names_offer_loaded_spellings_without_selecting_them() {
    let output = batch(
        &["build/test-programs/probes"],
        &["break std::process::Command::exec", "breakpoints"],
    );
    assert_in_order(
        &output,
        &[
            "breakpoint 1 set, pending until a module with its code loads",
            "loaded names with the same final component (not selected):",
            "<std::process::Command as std::os::unix::process::CommandExt>::exec",
            "1   +      0  std::process::Command::exec  pending",
        ],
    );
    assert!(!output.contains("breakpoint 2"), "{output}");
}

#[test]
fn functions_without_debug_information_are_found_by_their_symbols() {
    const MEASURE: &str = "build/test-programs/measure-gcc-nodebug";
    let output = batch(
        &[MEASURE],
        &[
            "break printf",
            "break measure",
            "run",
            "address printf",
            "disassemble printf 1",
        ],
    );
    assert_in_order(
        &output,
        &[
            "breakpoint 1 set, pending until a module with its code loads",
            "breakpoint 2 set at measure at 0x",
            "stopped at breakpoint 2 (hit 1) in measure at 0x",
            "printf: 0x",
            " <printf>:",
        ],
    );

    let refused = batch_output(&[MEASURE], &["break printff"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("no function named 'printff' was found")
    );

    let output = batch(
        &["build/test-programs/overloads-cpp-gcc-nodebug"],
        &[
            "break pick",
            "break shapes::Widget::pick()",
            "break pick(double)",
        ],
    );
    assert_in_order(
        &output,
        &[
            "breakpoint 1 set at 3 locations",
            "\n  pick(int) at 0x",
            "\n  pick(double) at 0x",
            "\n  shapes::Widget::pick() const at 0x",
            "breakpoint 2 set at shapes::Widget::pick() const at 0x",
            "breakpoint 3 set at pick(double) at 0x",
        ],
    );
}

#[test]
fn pp_lays_values_out_to_the_width_and_print_formats_combine() {
    let records = ["build/test-programs/records-c-gcc-o0"];
    let commands = ["break inspect_records", "run", "pp *records", "up", "pp"];
    let wide = batch(&records, &commands);
    assert!(
        wide.contains(
            "(outer_record[2]) *records = [\n\
             \x20 {inner = {signed_value = 1, unsigned_value = 2}, values = [3, 4]},\n\
             \x20 {inner = {signed_value = 5, unsigned_value = 6}, values = [43, 44]},\n\
             ]\n"
        ),
        "{wide}"
    );

    assert!(
        wide.contains("(bit_fields) bits = {negative = -3, first = 5, second = 42}\n"),
        "{wide}"
    );
    let narrow = batch_with_settings("[print]\nwidth = 40\n", &records, &commands);
    assert!(
        narrow.contains(
            "(outer_record[2]) *records = [\n\
             \x20 {\n\
             \x20   inner = {\n\
             \x20     signed_value = 1,\n\
             \x20     unsigned_value = 2,\n\
             \x20   },\n\
             \x20   values = [3, 4],\n\
             \x20 },\n"
        ),
        "{narrow}"
    );

    let (stdout, stderr) = piped(
        &records,
        &[
            "break inspect_records",
            "run",
            "print/x *record",
            "pp/x record->values",
            "print/pl *record",
            "print/q *record",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "(outer_record) *record = {inner = {signed_value = 0xfffffff9, unsigned_value = 0x9}, \
             values = [0x14, 0x16]}\n",
            "(int32_t[2]) record->values = [0x14, 0x16]\n",
        ],
    );
    assert_in_order(
        &stderr,
        &[
            "/p prints a value laid out and /l on one line; choose one",
            "unknown format '/q'; print takes /x, /d, /r, /p, and /l",
        ],
    );

    let configured = batch_with_settings(
        "[print]\nstyle = \"pretty\"\nradix = \"hexadecimal\"\nwidth = 40\n",
        &records,
        &[
            "break inspect_records",
            "run",
            "print record->inner",
            "print/l record->inner",
            "print/d record->values",
        ],
    );
    assert_in_order(
        &configured,
        &[
            "(inner_record) record->inner = {\n  signed_value = 0xfffffff9,\n  unsigned_value = 0x9,\n}\n",
            "(inner_record) record->inner = {signed_value = 0xfffffff9, unsigned_value = 0x9}\n",
            "(int32_t[2]) record->values = [20, 22]\n",
        ],
    );
}

#[test]
fn catch_chooses_which_exceptions_stop() {
    let (stdout, stderr) = piped(
        &["build/test-programs/failing-go-o0", "--", "recovered"],
        &[
            "catch",
            "catch raised on",
            "run",
            "catch nope",
            "catch raised maybe",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "unhandled            on   Unhandled Go panics\n",
            "runtime-fatal        on   Fatal Go runtime errors\n",
            "raised               off  Every Go panic\n",
            "rust-panic           on   Rust panics\n",
            "python-raised        off  Every Python exception\n",
            "python-uncaught      off  Uncaught Python exceptions\n",
            "javascript-thrown    off  JavaScript: thrown\n",
            "javascript-uncaught  off  JavaScript: uncaught\n",
            "raised  on   Every Go panic\n",
            "as an exception was raised",
            "panic: runtime error: invalid memory address or nil pointer dereference",
        ],
    );
    assert_in_order(
        &stderr,
        &[
            "unknown exception 'nope'; runtimes report unhandled, runtime-fatal, raised",
            "usage: catch [exception] [on|off]",
        ],
    );
}

#[test]
fn print_x_writes_numbers_views_present_in_hexadecimal() {
    let stdout = batch(
        &["build/test-programs/containers-rust-o0"],
        &[
            "break barrier",
            "run",
            "up",
            "print/x counter",
            "print/x signed_counter",
            "print/x boxed",
            "print/x *rc",
            "print/x arc",
            "print counter",
            "print len(*arc)",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "(Atomic<u32>) counter = 0x5\n",
            "(Atomic<i64>) signed_counter = 0xfffffffffffffff7\n",
            "boxed = 0x2a\n",
            "(u64) *rc = 0x7\n",
            "arc = \"shared\"\n",
            "(Atomic<u32>) counter = 5\n",
            "(integer) len(*arc) = 6\n",
        ],
    );
}

#[test]
fn pp_fills_long_sequences_and_breaks_maps_by_width() {
    let commands = ["break barrier", "run", "up", "pp many"];
    let rust = ["build/test-programs/containers-rust-o0"];
    let cpp = ["build/test-programs/containers-cpp-gcc-o0"];
    let narrow = "[print]\nwidth = 30\n";
    assert!(batch_with_settings(narrow, &rust, &commands).contains(
        "(Vec<u32, alloc::alloc::Global>) many = len=300 [\n\
             \x20 0, 1, 2, 3, 4, 5, 6, 7, 8,\n\
             \x20 9, 10, 11, 12, 13, 14, 15,\n"
    ));
    let wide = batch(&rust, &commands);
    assert!(
        wide.contains(
            "  249, 250, 251, 252, 253, 254, 255, <44 omitted>,\n\
             ]\n"
        ),
        "{wide}"
    );

    let commands = ["break barrier", "run", "up", "pp ordered", "pp/x forward"];
    let ordered = "ordered = len=3 {\n  1: 10,\n  2: 20,\n  3: 30,\n}\n";
    let narrow = batch_with_settings(narrow, &cpp, &commands);
    assert_in_order(&narrow, &[ordered, "forward = len=2 [\n  0x4, 0x5,\n]\n"]);
    let wide = batch(&cpp, &commands);
    assert_in_order(&wide, &[ordered, "forward = len=2 [0x4, 0x5]\n"]);
}

#[test]
fn a_stop_prints_the_sections_its_settings_name_and_context_prints_them_again() {
    let settings = "[ui]\nunicode = \"never\"\n[stop]\n\
        show = [\"source\", \"locals\", \"displays\", \"registers\", \"disassembly\", \
        \"backtrace\", \"threads\"]\n\
        backtrace-frames = 1\n\
        disassembly-instructions = 2\n";
    let stdout = batch_with_settings(
        settings,
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break caller",
            "display/x call",
            "display missing + 1",
            "display",
            "run",
            "undisplay 2",
            "context",
        ],
    );
    let stop = [
        "stopped at breakpoint 1 (hit 1) in caller at tests/fixtures/c/hit-counts.c:20\n",
        "    19 | __attribute__((noinline)) void caller(uint64_t call) {\n\
         +=> 20 |     counted(call);\n",
        "(uint64_t) call = 1\n",
        "1: (uint64_t) call = 0x1\n",
        "2: missing + 1: ",
        "\nrip ",
        "=> 0x",
        "#0  ",
        " more frames; `bt` shows every one\n",
        "* ",
    ];

    let mut expected = vec![
        "breakpoint 1 set at caller at tests/fixtures/c/hit-counts.c:20\n",
        "display 1: /x call\n",
        "1: /x call\n2: missing + 1\n",
    ];
    expected.extend(stop);
    expected.extend([
        "removed 1 display\n",
        "tests/fixtures/c/hit-counts.c:20\n    17 | }\n",
        "(uint64_t) call = 1\n",
        "1: (uint64_t) call = 0x1\n",
        "\nrip ",
    ]);

    assert_in_order(&stdout, &expected);
    assert_eq!(stdout.matches("2: missing + 1:").count(), 1, "{stdout}");
}

#[test]
fn a_stop_marks_the_values_that_changed_in_the_same_activation() {
    let settings = "[stop]\nshow = [\"locals\"]\n";
    let program = ["build/test-programs/hit-counts-gcc-o0"];
    let stdout = batch_with_settings(
        settings,
        &program,
        &["break caller", "run", "continue", "up", "context"],
    );
    assert_in_order(
        &stdout,
        &[
            "(uint64_t) call = 1\n",
            "(uint64_t) call = 2*\n",
            "#1 ",
            "(uint64_t) call = 2\n",
        ],
    );

    let stdout = batch_with_settings(
        settings,
        &program,
        &["break hit-counts.c:27", "run", "next", "next"],
    );
    assert_in_order(
        &stdout,
        &["(uint64_t) call = 1\n", "(uint64_t) call = 2*\n"],
    );
    assert!(!stdout.contains("expected = 0*"), "{stdout}");
}

#[test]
fn unique_prefixes_run_their_command_and_aliases_win() {
    let directory = support::ScratchDir::new("cli-prefixes");
    let path = directory.path().join("config.toml");
    std::fs::write(&path, "[aliases]\nfini = \"info breakpoints\"\n").expect("write the settings");
    let mut child = microscope_command()
        .env("MICROSCOPE_CONFIG", &path)
        .args(["debug", BASIC])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start microscope");
    let mut stdin = child.stdin.take().expect("microscope's stdin");
    for command in ["break main", "fini", "watchp", "dis", "undisp all"] {
        writeln!(stdin, "{command}").expect("write a command");
    }

    drop(stdin);
    let output = child.wait_with_output().expect("wait for microscope");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = assert_success(output);
    assert_in_order(
        &stdout,
        &[
            "breakpoint 1 set",
            "Id  On",
            "no watchpoints",
            "removed 0 displays",
        ],
    );
    assert!(
        stderr.contains("ambiguous command 'dis': disable, disassemble, display"),
        "{stderr}"
    );
}

#[test]
fn edit_opens_the_editor_at_the_selected_line() {
    let stdout = batch_with_settings(
        "[ui]\neditor = \"echo editing {path} at {line}\"\n",
        &["build/test-programs/hit-counts-gcc-o0"],
        &["break counted", "run", "edit", "up", "edit"],
    );
    let source = format!(
        "{}/tests/fixtures/c/hit-counts.c",
        env!("CARGO_MANIFEST_DIR")
    );
    assert_in_order(
        &stdout,
        &[
            &format!("editing {source} at 11\n"),
            &format!("editing {source} at 20\n"),
        ],
    );
}

#[test]
fn saved_breakpoint_commands_recreate_the_breakpoints() {
    let directory = support::ScratchDir::new("cli-save-breakpoints");
    let file = directory.path().join("breakpoints.microscope");
    let file_name = file.to_str().expect("a UTF-8 path");
    let stdout = batch(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break counted hits ==3 if call > 1",
            r#"break shared log "total \"{shared_total}\"" disabled"#,
            "tbreak caller",
            &format!("save breakpoints {file_name}"),
        ],
    );
    assert!(
        stdout.contains(&format!("saved 3 breakpoints to {file_name}")),
        "{stdout}"
    );
    let text = std::fs::read_to_string(&file).expect("the file was written");
    assert_eq!(
        text,
        "break counted hits ==3 if call > 1\n\
         break shared log \"total \\\"{shared_total}\\\"\" disabled\n\
         tbreak caller\n"
    );

    let table = |stdout: String| stdout[stdout.find("Id  On").expect("a table")..].to_owned();
    let program = "build/test-programs/hit-counts-gcc-o0";
    let restored = table(batch(&["-s", file_name, program], &["breakpoints"]));
    let mut commands = text.lines().collect::<Vec<_>>();
    commands.push("breakpoints");
    assert_eq!(restored, table(batch(&[program], &commands)));
    assert!(
        restored.contains("2   -      0  shared, 2 locations"),
        "{restored}"
    );
}

#[test]
fn rbreak_breaks_at_matching_functions_and_misspelled_names_suggest_near_ones() {
    let (stdout, stderr) = piped(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "rbreak ^(counted|caller)$",
            "rbreak ^zzz",
            "rbreak (",
            "break countd",
            "break hit-count.c:11",
            "run",
            "rbreak .",
            "breakpoints",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "breakpoint 1 set at caller at tests/fixtures/c/hit-counts.c:20\n",
            "breakpoint 2 set at counted at tests/fixtures/c/hit-counts.c:11\n",
            "stopped at breakpoint 1 (hit 1) in ",
        ],
    );
    assert!(!stdout.contains("breakpoint 3 set"), "{stdout}");
    assert_in_order(
        &stderr,
        &[
            "no function matches '^zzz'",
            "invalid pattern '(': ",
            "no function named 'countd' was found; did you mean 'counted'?",
            "no source file matching 'hit-count.c' was found; did you mean 'hit-counts.c'?",
            "'.' matches ",
            " functions; rbreak sets at most 200, so narrow the pattern",
        ],
    );
}

#[test]
fn breakpoint_and_watchpoint_tables_show_each_ones_state_place_and_options() {
    let stdout = batch(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break counted hits ==3 if call > 1",
            "break shared log \"total {shared_total}\"",
            "break caller",
            "tbreak counted",
            "disable 2",
            "run",
            "watch last_call if last_call > 5",
            "disable w1",
            "breakpoints",
            "watchpoints",
        ],
    );
    let (_, tables) = stdout
        .split_once("disabled watchpoint 1\n")
        .expect("tables");
    let path = "tests/fixtures/c/hit-counts.c";
    let lines = tables.lines().collect::<Vec<_>>();
    assert_eq!(
        lines[..3],
        [
            "Id  On  Hits  Where                                        Options",
            &format!("1   +      0  counted at {path}:11  hits ==3  if call > 1"),
            "2   -      0  shared, 2 locations                          log \"total {shared_total}\"",
        ],
        "{tables}"
    );

    assert!(lines[3].starts_with("              |- 0x"), "{tables}");
    assert!(
        lines[3].ends_with(&format!("  shared at {path}:16")),
        "{tables}"
    );
    assert!(lines[4].starts_with("              `- 0x"), "{tables}");
    assert_eq!(
        lines[5..7],
        [
            format!("3   +      1  caller at {path}:20"),
            format!("4   +      0  counted at {path}:11  temporary"),
        ],
        "{tables}"
    );
    assert_eq!(
        lines[7], "Id  On  Hits  Watching   Where                      Options",
        "{tables}"
    );
    assert!(
        lines[8].starts_with("1   -      0  last_call  8 bytes at 0x"),
        "{tables}"
    );
    assert!(lines[8].ends_with("  change  if last_call > 5"), "{tables}");
}

#[test]
fn breakpoints_take_options_inline_and_lines_from_the_selected_frame() {
    let (stdout, stderr) = piped(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break counted hits ==3 if call > 1",
            "run",
            "break",
            "break +1",
            "break 20",
            "break counted if",
            "break +x",
            "break 0",
            "delete 9 2",
            "delete 2-3 4",
            "watch last_call",
            "watch shared_total",
            "unwatch 1-2",
            "break caller hits ==5 log \"caller {call} of {last_call}\"",
            "continue",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "breakpoint 1 set at ",
            ", stops at hits ==3 where call > 1\n",
            "stopped at breakpoint 1 (hit 3) in ",
            "breakpoint 2 set at counted at tests/fixtures/c/hit-counts.c:11\n",
            "breakpoint 3 set at counted at tests/fixtures/c/hit-counts.c:12\n",
            "breakpoint 4 set at caller at tests/fixtures/c/hit-counts.c:20\n",
            "deleted breakpoints 2, 3, 4\n",
            "deleted watchpoints 1, 2\n",
            "breakpoint 5 set at ",
            ", stops at hits ==5, logs \"caller {call} of {last_call}\"\n",
            "caller 8 of 7\n",
            "inferior exited with status 0\n",
        ],
    );
    assert_in_order(
        &stderr,
        &[
            "usage: break [location] [if condition...] [hits hit-condition] [log message] [disabled]",
            "invalid line offset '+x'",
            "source line numbers are one-based",
            "breakpoint 9 was not found",
        ],
    );
}

#[test]
fn breakpoints_and_watchpoints_are_disabled_enabled_and_advanced_past() {
    let (stdout, stderr) = piped(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "tbreak counted ==3",
            "break caller",
            "disable 2",
            "breakpoints",
            "run",
            "breakpoints",
            "enable 2",
            "continue",
            "adv counted",
            "print call",
            "watch last_call",
            "disable w1 2",
            "watchpoints",
            "enable all",
            "disable 9 w1",
            "disable 3-1",
            "disable x",
            "advance",
            "continue",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "temporary breakpoint 1 set at counted at tests/fixtures/c/hit-counts.c:11, stops at \
             hits ==3\n",
            "disabled breakpoint 2\n",
            "1   +      0  counted at tests/fixtures/c/hit-counts.c:11  hits ==3  temporary\n",
            "2   -      0  caller at tests/fixtures/c/hit-counts.c:20\n",
            "stopped at breakpoint 1 (hit 3) in ",
            "deleted temporary breakpoint 1\n",
            "2   -      0  caller at tests/fixtures/c/hit-counts.c:20\n",
            "enabled breakpoint 2\n",
            "stopped at breakpoint 2 (hit 1) in ",
            "stopped after advance in counted at tests/fixtures/c/hit-counts.c:11\n",
            "(uint64_t) call = 4\n",
            "disabled breakpoint 2 and watchpoint 1\n",
            "1   -      0  last_call  8 bytes at 0x",
            "  change\n",
            "enabled breakpoint 2 and watchpoint 1\n",
            "stopped by watchpoint 1 (change, hit 1) on last_call",
            "\n  old: 3\n  new: 4\n",
        ],
    );
    assert_in_order(
        &stderr,
        &[
            "breakpoint 9 was not found",
            "range 3-1 is empty",
            "usage: disable <ids...>",
            "usage: advance <function|0xaddress|file:line|file:function>",
        ],
    );
}

#[test]
fn batch_mode_sets_and_clears_breakpoint_conditions() {
    let stdout = batch(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break counted",
            "condition 1 call % 10 == 0 && last_call == call - 1",
            "run",
            "print call",
            "breakpoints",
            "condition 1",
            "continue",
            "print call",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "breakpoint 1 stops where call % 10 == 0 && last_call == call - 1 holds\n",
            "stopped at breakpoint 1 (hit 10) in ",
            "(uint64_t) call = 10\n",
            "1   +     10  counted at tests/fixtures/c/hit-counts.c:11  if call % 10 == 0 && last_call == call - 1\n",
            "breakpoint 1 stops unconditionally\n",
            "stopped at breakpoint 1 (hit 11) in ",
            "(uint64_t) call = 11\n",
        ],
    );
}

#[test]
fn batch_mode_sets_amends_and_skips_watchpoint_conditions() {
    let stdout = batch(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break caller",
            "run",
            "delete all",
            "watch last_call if call % 10 == 0",
            "continue",
            "ignore w1 15",
            "watchpoints",
            "continue",
            "condition w1",
            "hits w1 ==32",
            "continue",
            "hits w1 always",
            "condition w1 no_such_value > 1",
            "continue",
            "unwatch all",
            "continue",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "deleted 1 breakpoint\n",
            "watchpoint 1 set on last_call: 8 bytes at 0x",
            " using 1 hardware slot, stops where call % 10 == 0\n",
            "stopped by watchpoint 1 (change, hit 10) on last_call in counted at \
             tests/fixtures/c/hit-counts.c:12",
            "\n  old: 9\n  new: 10\n",
            "watchpoint 1 ignores its next 15 hits\n",
            "1   +     10  last_call  8 bytes at 0x",
            "  change  hits >=26  if call % 10 == 0\n",
            "stopped by watchpoint 1 (change, hit 30) on last_call",
            "\n  old: 29\n  new: 30\n",
            "watchpoint 1 stops unconditionally\n",
            "watchpoint 1 stops at hits ==32, hit 30 times so far\n",
            "stopped by watchpoint 1 (change, hit 32) on last_call",
            "\n  old: 31\n  new: 32\n",
            "watchpoint 1 stops at every hit, hit 32 times so far\n",
            "watchpoint 1 stops where no_such_value > 1 holds\n",
            "warning: the condition of watchpoint 1 could not be evaluated: \
             no variable is named `no_such_value` here\n",
            "stopped by watchpoint 1 (change, hit 33) on last_call",
            "deleted 1 watchpoint\n",
            "inferior exited with status 0\n",
        ],
    );
}

#[test]
fn watchpoint_condition_commands_explain_rejected_input() {
    let (_, stderr) = piped(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "break caller",
            "run",
            "condition w9 x > 1",
            "hits w9 >=2",
            "ignore w9 2",
            "hits wx >=2",
            "watch last_call if",
            "watch last_call when call > 2",
            "watch last_call if call = 3",
        ],
    );
    assert_in_order(
        &stderr,
        &[
            "watchpoint 9 was not found",
            "watchpoint 9 was not found",
            "watchpoint 9 was not found",
            "usage: hits <id> <hit-condition|always>",
            "usage: watch [-w] <expression|0xaddress:byte-count> [if condition...]",
            "usage: watch [-w] <expression|0xaddress:byte-count> [if condition...]",
            "invalid condition: conditions and log messages cannot assign; compare with `==`",
        ],
    );
}

#[test]
fn hit_condition_commands_explain_rejected_input() {
    let (stdout, stderr) = piped(
        &["build/test-programs/hit-counts-gcc-o0"],
        &[
            "hits 1 always",
            "ignore 1 2",
            "condition 4 x > 1",
            "condition",
            "break counted 5",
            "break counted =<5",
            "break counted",
            "hits 1 ==0",
            "ignore 1 many",
            "hits one >=2",
            "condition 1 call = 3",
            "hits 1 ==9",
            "ignore 1 0",
            "run",
        ],
    );
    assert_in_order(
        &stderr,
        &[
            "breakpoint 1 was not found",
            "breakpoint 1 was not found",
            "breakpoint 4 was not found",
            "usage: condition <id> [expression...]",
            "invalid hit condition: a bare count is ambiguous; write ==5 to stop only at that \
             hit or >=5 to stop at it and every later hit",
            "invalid hit condition: '=<5' is not an operator",
            "invalid hit condition: no hit can satisfy ==0",
            "usage: ignore <id> <count>",
            "usage: hits <id> <hit-condition|always>",
            "invalid condition: conditions and log messages cannot assign; compare with `==`",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "breakpoint 1 stops at its next hit\n",
            "stopped at breakpoint 1 (hit 1) in ",
        ],
    );
}

#[test]
fn strings_print_as_quoted_escaped_text() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c/strings.c");
    let line = std::fs::read_to_string(&path)
        .expect("source")
        .lines()
        .position(|line| line.contains("strings stop here"))
        .expect("marker")
        + 1;
    let stdout = batch(
        &["build/test-programs/strings-c-gcc-o0"],
        &[&format!("break strings.c:{line}"), "run", "print"],
    );
    assert_in_order(
        &stdout,
        &[
            "(const char *) greeting = 0x",
            " \"hello, world\"\n",
            "(const char *) escaped = 0x",
            r#" "tab\there \"quoted\" \\ é\x80""#,
            "(const char *) long_text = 0x",
            &format!(" \"{}\"...\n", "x".repeat(256)),
            "(const char *) edge = 0x",
            " \"eeeee\"... <unreadable at 0x",
            "(char[16]) buffer = \"abc\"\n",
            "(char[4]) unterminated = \"wxyz\"\n",
            "(const char *) null_text = 0x0000000000000000\n",
            "(const char *) invalid = 0x0000000000000001 \"\"... <unreadable at 0x1>\n",
            "(unsigned char[3]) bytes = \"A\\xff\"\n",
        ],
    );
}

#[test]
fn wide_characters_print_as_their_numbers_and_characters() {
    let path =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cpp/strings.cpp");
    let line = std::fs::read_to_string(&path)
        .expect("source")
        .lines()
        .position(|line| line.contains("strings stop here"))
        .expect("marker")
        + 1;
    let stdout = batch(
        &[
            "--color",
            "never",
            "build/test-programs/strings-cpp-clang-o0",
        ],
        &[&format!("break strings.cpp:{line}"), "run", "print"],
    );
    assert_in_order(
        &stdout,
        &[
            "(wchar_t) wide = 233 'é'\n",
            "(char8_t) eight = 97 'a'\n",
            "(char16_t) sixteen = 955 'λ'\n",
            "(char32_t) thirty_two = 129408 '🦀'\n",
            "(char16_t) surrogate = 55296\n",
            "(const char16_t *) sixteen_text = 0x",
            " \"λx\"\n",
            "(const char8_t *) eight_text = 0x",
            " \"éight\"\n",
        ],
    );
    let stdout = batch(
        &["--color", "never", "build/test-programs/strings-rust-o0"],
        &["break strings_target", "run", "print letter"],
    );
    assert!(stdout.contains("(char) letter = 955 'λ'\n"), "{stdout}");
}

#[test]
fn views_present_values_raw_is_one_step_away_and_info_view_explains() {
    let stdout = batch(
        &["--color", "never", "build/test-programs/containers-rust-o0"],
        &[
            "break barrier",
            "run",
            "up",
            "print ints",
            "print many",
            "print/r ints",
            "print words",
            "info view ints",
            "info view past_capacity.value.0",
            "set views off",
            "print ints",
            "info view ints",
            "set views on",
            "print ints[1] + len(ints)",
            "print",
        ],
    );

    let raw_ints = "(Vec<i32, alloc::alloc::Global>) ints = {buf = {inner = {ptr = ";
    assert_in_order(
        &stdout,
        &[
            "(Vec<i32, alloc::alloc::Global>) ints = len=3 [1, 2, 3]\n",
            "(Vec<u32, alloc::alloc::Global>) many = len=300 [0, 1, 2, 3, ",
            " 254, 255, <44 omitted>]\n",
            raw_ints,
            "}, len = 3}\n",
            "(Vec<alloc::string::String, alloc::alloc::Global>) words = len=2 [\"one\", \"two\"]\n",
            "`ints` has type Vec<i32, alloc::alloc::Global>\n",
            "presented by rust-std.views:",
            " `rust alloc::vec::Vec<T, _>`\nas len=3 [1, 2, 3]\nviews tried, in order:\n",
            "`past_capacity.value.0` has type Vec<i32, alloc::alloc::Global>\n",
            "binds, but shows the value as stored: check `len <= capacity` failed: \
             `len` is 9, `capacity` is 8\n",
            "values show as stored\n",
            raw_ints,
            "views are off, so it shows as stored; `set views on` turns them on\n",
            "values show as their views present them\n",
            "(integer) ints[1] + len(ints) = 5\n",
            "(PathBuf) path = \"/tmp/microscope\"\n",
            "(VecDeque<i32, alloc::alloc::Global>) ring = len=4 [1, 2, 3, 4]\n",
        ],
    );
}

#[test]
fn view_files_loaded_together_stack_as_on_the_command_line() {
    let directory = support::ScratchDir::new("cli-view-order");
    let first = directory.path().join("first.views");
    let second = directory.path().join("second.views");
    for path in [&first, &second] {
        fs::write(path, "microscope-views 1\n").expect("write a view file");
    }

    let (first, second) = (first.display().to_string(), second.display().to_string());
    let load_both = format!("views load {first} {second}");
    let output = batch(
        &[
            "--views",
            &first,
            "--views",
            &second,
            "build/test-programs/basic",
        ],
        &["views", "views clear", &load_both, "views"],
    );
    let listings = output
        .split("values are presented with, in order:")
        .skip(1)
        .map(|listing| listing.lines().take(3).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    assert_eq!(listings.len(), 2, "{output}");
    assert!(listings[0][1].contains("second.views"), "{output}");
    assert_eq!(listings[0], listings[1], "{output}");
}

#[test]
fn a_repository_inside_a_project_is_its_own_project() {
    let directory = support::ScratchDir::new("cli-project-root");
    let outer = directory.path().join("outer");
    let inner = outer.join("worktrees/inner");
    let subdirectory = inner.join("src");
    fs::create_dir_all(outer.join(".microscope/state")).expect("make the outer project");
    fs::create_dir_all(&subdirectory).expect("make the inner repository");

    fs::write(inner.join(".git"), "gitdir: elsewhere\n").expect("mark the repository");
    let root = |start: &std::path::Path| {
        let output = microscope_command()
            .current_dir(start)
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .args(["config", "path"])
            .output()
            .expect("run microscope");
        assert!(output.status.success(), "{output:?}");

        String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned()
    };

    assert_eq!(
        root(&subdirectory),
        format!("project root: {}", inner.display())
    );

    assert_eq!(
        root(&outer.join("worktrees")),
        format!("project root: {}", outer.display())
    );
}

#[test]
fn view_files_come_from_the_session_the_project_and_the_user() {
    let directory = support::ScratchDir::new("cli-view-files");
    let project = directory.path().join(".microscope/views");
    let user = directory.path().join("config/microscope/views");
    fs::create_dir_all(&project).expect("make the project's view directory");
    fs::create_dir_all(&user).expect("make the user's view directory");
    fs::write(
        project.join("points.views"),
        "microscope-views 1\nview c point {\n    format y as hex\n}\n",
    )
    .expect("write the project's views");
    fs::write(
        user.join("mine.views"),
        "microscope-views 1\nview c point {\n    show empty(\"the user's\")\n}\nview c intvec {\n    show empty(\"the user's vector\")\n}\n",
    )
    .expect("write the user's views");
    let session = directory.path().join("session.views");
    fs::write(
        &session,
        "microscope-views 1\nview c point {\n    show empty(\"the session's\")\n}\n",
    )
    .expect("write the session's views");
    let broken = directory.path().join("broken.views");
    fs::write(
        &broken,
        "microscope-views 1\nview c point {\n    show nothing\n}\n",
    )
    .expect("write a broken view file");
    let load_broken = format!("views load {}", broken.display());

    let subdirectory = directory.path().join("src");
    fs::create_dir_all(&subdirectory).expect("make a project subdirectory");
    let output = microscope_command()
        .current_dir(&subdirectory)
        .env("XDG_CONFIG_HOME", directory.path().join("config"))
        .args(["debug", "--batch"])
        .arg("--cwd")
        .arg("/")
        .arg("--views")
        .arg(&session)
        .args(["-e", "break barrier", "-e", "run", "-e", "up"])
        .args(["-e", "print here", "-e", "views clear", "-e", "print here"])
        .args([
            "-e",
            "print numbers",
            "-e",
            &load_broken,
            "-e",
            "print here",
        ])
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/build/test-programs/embedded-views"
        ))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = assert_success(output);
    assert_in_order(
        &stdout,
        &[
            "here = the session's",
            "forgot the loaded view files",
            "here = {x: 1, y: 0x2}",
            "numbers = the user's vector",
            "loaded 1 view file",
            "here = {x: 1, y: 0x2}",
        ],
    );
    assert!(
        stderr.contains("broken.views:3:10: expected a shape"),
        "{stderr}"
    );
}

#[test]
fn views_check_and_explain_a_programs_types_without_a_process() {
    let directory = support::ScratchDir::new("cli-views-check");
    let views = directory.path().join("app.views");
    fs::write(
        &views,
        "microscope-views 1\nview c point {\n    show value(z)\n}\nview c widget {\n    show empty(\"w\")\n}\n",
    )
    .expect("write the views to check");
    let program = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/build/test-programs/embedded-views"
    );
    let run = |arguments: &[&std::ffi::OsStr]| {
        microscope_command()
            .current_dir(directory.path())
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .arg("views")
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .expect("run microscope views")
    };

    let clean = run(&["check".as_ref(), program.as_ref()]);
    assert_in_order(
        &assert_success(clean),
        &[
            "presented:",
            "intvec by embedded-views.views[0]:4 `c intvec`",
        ],
    );
    let failed = run(&[
        "check".as_ref(),
        program.as_ref(),
        "--views".as_ref(),
        views.as_os_str(),
    ]);
    assert!(!failed.status.success(), "{failed:?}");
    let report = String::from_utf8_lossy(&failed.stdout).into_owned();
    assert_in_order(
        &report,
        &[
            "not presented, though views match them:",
            "point",
            "app.views:2 `c point`: line 3: `z`: `z` is neither a member",
            "views not tried for any type (absent or shadowed):",
            "app.views:5 `c widget`",
            "views that match types but bind none:",
            "app.views:2 `c point`",
        ],
    );

    let broken = directory.path().join("broken.views");
    fs::write(
        &broken,
        "microscope-views 1\nview c intvec {\n    show nothing\n}\n",
    )
    .expect("write a broken view file");
    let refused = run(&[
        "explain".as_ref(),
        program.as_ref(),
        "intvec".as_ref(),
        "--views".as_ref(),
        broken.as_os_str(),
    ]);
    assert!(!refused.status.success(), "{refused:?}");
    let explained = run(&["explain".as_ref(), program.as_ref(), "intvec".as_ref()]);
    assert_in_order(
        &assert_success(explained),
        &[
            "intvec in ",
            "presented by embedded-views.views[0]:4 `c intvec`",
            "views tried, in order:",
            "embedded-views.views[0]:4 `c intvec`: binds",
        ],
    );
}

#[test]
fn views_check_and_explain_show_drawings_and_their_renderers() {
    let directory = support::ScratchDir::new("cli-views-drawings");
    let views = directory.path().join("plots.views");
    fs::write(
        &views,
        "microscope-views 1\nextend rust chess::Board {\n    visualize \"plot\" { values = nothing }\n    visualize \"line-plot\" { values = colors }\n}\n",
    )
    .expect("write the views");
    fs::write(
        directory.path().join("plot.js"),
        "microscope.draw(() => null);\n",
    )
    .expect("write the renderer");
    let program = concat!(env!("CARGO_MANIFEST_DIR"), "/build/test-programs/chess");
    let run = |arguments: &[&std::ffi::OsStr]| {
        microscope_command()
            .current_dir(directory.path())
            .env("XDG_CONFIG_HOME", directory.path().join("config"))
            .arg("views")
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .expect("run microscope views")
    };

    let clean = run(&["check".as_ref(), program.as_ref()]);
    assert_in_order(
        &assert_success(clean),
        &[
            "extended, with no view presenting them:",
            "Board by chess.views[0]:4 `extend rust chess::Board`",
            "renderers, which only the web page runs:",
            "chess-board (chess.views[1]):",
            "    // Draws a chess position",
        ],
    );
    let explained = run(&[
        "explain".as_ref(),
        program.as_ref(),
        "chess::Board".as_ref(),
    ]);
    assert_in_order(
        &assert_success(explained),
        &[
            "no view presents it; an `extend` binds",
            "drawings, which only the web page draws:",
            "chess-board(squares, turn) by chess.views[0]:4 `extend rust chess::Board`, with the renderer from chess.views[1]",
            "bits(values, origin) by chess.views[0]:4 `extend rust chess::Board`, with the renderer from built-in",
        ],
    );
    let failed = run(&[
        "check".as_ref(),
        program.as_ref(),
        "--views".as_ref(),
        views.as_os_str(),
    ]);
    assert!(!failed.status.success(), "{failed:?}");
    assert_in_order(
        &String::from_utf8_lossy(&failed.stdout),
        &[
            "drawings that do not bind:",
            "plot by ",
            "plots.views:2 `extend rust chess::Board`, line 3: `nothing` is neither a member of `Board`",
            "renderers, which only the web page runs:",
            "plot (",
            "plot.js):",
            "    microscope.draw(() => null);",
            "chess-board (chess.views[1]):",
        ],
    );
}

#[test]
fn kernels_beside_view_files_present_values_and_their_runs_replay() {
    let directory = support::ScratchDir::new("cli-kernels");
    let root = env!("CARGO_MANIFEST_DIR");
    let views = directory.path().join("forest.views");
    fs::write(
        &views,
        "microscope-views 1\nview c tree {\n    show sequence(count) for at in kernel(\"preorder\", root, offsetof(node, child), offsetof(node, sibling))\n        => ((node *)at)->value * 10\n}\n",
    )
    .expect("write the views");
    fs::copy(
        format!("{root}/build/test-programs/tutorial-tree.wasm"),
        directory.path().join("preorder.wasm"),
    )
    .expect("put the kernel beside the views");
    let junk = directory.path().join("junk.views");
    fs::write(
        &junk,
        "microscope-views 1\nview c intvec {\n    show sequence(n) for at in kernel(\"junk\") => at\n}\n",
    )
    .expect("write views that call a broken kernel");
    fs::write(directory.path().join("junk.wasm"), b"\0asm junk").expect("write a broken kernel");
    let runs = directory.path().join("family.runs");
    let record = format!("views record {} family", runs.display());
    let load_junk = format!("views load {}", junk.display());
    let program = format!("{root}/build/test-programs/tutorial");
    let output = microscope_command()
        .current_dir(root)
        .env("XDG_CONFIG_HOME", directory.path().join("config"))
        .args(["debug", "--batch"])
        .arg("--views")
        .arg(&views)
        .args(["-e", "break barrier", "-e", "run", "-e", "up"])
        .args([
            "-e",
            "print family",
            "-e",
            &record,
            "-e",
            "info view family",
        ])
        .args(["-e", &load_junk])
        .arg(&program)
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = assert_success(output);
    assert_in_order(
        &stdout,
        &[
            "family = len=5 [10, 20, 30, 40, 50]",
            "recorded 2 kernel runs to",
            "presented by ",
            "forest.views:2 `c tree`",
        ],
    );
    assert!(
        stderr.contains("junk.wasm:0:0: kernel `junk`: it is not a module a kernel may be"),
        "{stderr}"
    );
    let replay = |arguments: &[&std::ffi::OsStr]| {
        microscope_command()
            .args(["views".as_ref(), "replay".as_ref(), runs.as_os_str()])
            .args(arguments)
            .stdin(Stdio::null())
            .output()
            .expect("run microscope views replay")
    };

    let kernel = directory.path().join("preorder.wasm");
    assert_in_order(
        &assert_success(replay(&["--kernel".as_ref(), kernel.as_os_str()])),
        &[
            "run 1: kernel `preorder` reproduced",
            "run 2: kernel `preorder` reproduced",
        ],
    );

    let unknown = replay(&[]);
    assert!(!unknown.status.success(), "{unknown:?}");
    assert!(
        String::from_utf8_lossy(&unknown.stderr).contains("no built-in kernel is named `preorder`"),
        "{unknown:?}"
    );
    let other = replay(&[
        "--kernel".as_ref(),
        format!("{root}/views/kernels/rust-btree.wasm").as_ref(),
    ]);
    assert!(!other.status.success(), "{other:?}");
    assert!(
        String::from_utf8_lossy(&other.stdout).contains("differs"),
        "{other:?}"
    );
    let check = microscope(&["views", "check", "build/test-programs/tutorial"]);
    assert_in_order(
        &assert_success(check),
        &[
            "kernels, and what they are built from:",
            "  tree (tutorial.views[1]):",
            "    // The values of a tree whose nodes keep their children in a list, each",
        ],
    );
}

#[test]
fn views_print_maps_and_linked_structures() {
    let stdout = batch(
        &[
            "--color",
            "never",
            "build/test-programs/containers-cpp-gcc-o0",
        ],
        &[
            "break barrier",
            "run",
            "up",
            "print ordered",
            "print named",
            "print linked_words",
            "print forward[1] * len(forward)",
            "print looped",
            "info view overcounted",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            ") ordered = len=3 {1: 10, 2: 20, 3: 30}\n",
            ") named = len=2 {\"one\": 1, \"two\": 2}\n",
            ") linked_words = len=2 [\"a\", \"b\"]\n",
            "(integer) forward[1] * len(forward) = 10\n",
            ") looped = {",
            " <view libstdc++.views:",
            "`c++ std::list<T, _>`: cycle at element 3: it leads back to a node already visited>\n",
            "binds, but shows the value as stored: the view declares 4 elements and generates 2\n",
        ],
    );
}

#[test]
fn ptype_shows_qualified_names_and_template_arguments() {
    for (program, commands, expected) in [
        (
            "build/test-programs/templates-cpp-clang-o0",
            &[
                "break templates_target",
                "run",
                "ptype std::`vector<int>`",
                "ptype `Fixed<3, short>`",
            ][..],
            &[
                "type = class std::vector<int, std::allocator<int> > {",
                "arguments: int, std::allocator<int>\n",
                "type = struct Fixed<3, short> {\n    short[3] items;\n}\narguments: 3, short\n",
            ][..],
        ),
        (
            "build/test-programs/generics-rust-o0",
            &[
                "break generics_target",
                "run",
                "ptype alloc::vec::`Vec<i32>`",
            ][..],
            &[
                "type = struct alloc::vec::Vec<i32, alloc::alloc::Global> {",
                "arguments: i32, alloc::alloc::Global\n",
            ][..],
        ),
    ] {
        let stdout = batch(&[program], commands);
        assert_in_order(&stdout, expected);
    }
}

#[test]
fn set_changes_values_the_program_then_uses() {
    let stdout = batch(
        &["build/test-programs/variables-gcc-o0"],
        &[
            "break pointer_target",
            "run",
            "up",
            "set signed_int = signed_int + 1",
            "set var boolean = false",
            "delete all",
            "continue",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "(int) signed_int = -1234566\n",
            "(_Bool) boolean = false\n",
            "inferior exited with status 1\n",
        ],
    );
}

#[test]
fn print_says_when_a_frame_has_no_variables() {
    let stdout = batch(
        &["build/test-programs/fatal-signal"],
        &["break main", "run", "print", "pp"],
    );
    assert_eq!(
        stdout.matches("no variables in scope").count(),
        2,
        "{stdout}"
    );
}

#[test]
fn arrays_of_several_dimensions_print_as_nested_rows() {
    let arguments = ["--color", "never", "build/test-programs/records-c-gcc-o0"];
    let commands = ["break main", "run", "print matrix"];
    assert!(
        batch(&arguments, &commands).contains("(int32_t[2][3]) matrix = [[1, 2, 3], [4, 5, 6]]\n")
    );

    let stdout = batch_with_settings("[print]\nmax-elements = 4\n", &arguments, &commands);
    assert!(
        stdout.contains("(int32_t[2][3]) matrix = [[1, 2, 3], [4], <2 omitted>]\n"),
        "{stdout}"
    );
}

#[test]
fn floats_of_every_format_print_exactly() {
    for fixture in ["floats-c-gcc", "floats-c-clang"] {
        let stdout = batch(
            &[&format!("build/test-programs/{fixture}")],
            &["break floats_target", "run", "up", "print"],
        );
        assert_in_order(
            &stdout,
            &[
                "(_Float16) half = 1.5\n",
                "(__bf16) brain = -3.14\n",
                "(float) single = 0.25\n",
                "(double) precision = 2.5\n",
                "(long double) extended = 3.125\n",
                "128) quad = 0.1\n",
            ],
        );
    }

    let stdout = batch(
        &["build/test-programs/floats-rust"],
        &["break floats_target", "run", "print half", "print quad"],
    );
    assert_in_order(&stdout, &["(f16) half = 1.5\n", "(f128) quad = 0.1\n"]);
    let stdout = batch(
        &["build/test-programs/floats-zig"],
        &["break floats.zig:8", "run", "print half", "print quad"],
    );
    assert_in_order(&stdout, &["(f16) half = 1.5\n", "(f128) quad = 0.1\n"]);
}

#[test]
fn info_symbol_and_x_describe_memory_by_address() {
    let executable = fixture("build/test-programs/variables-gcc-nopie");
    let main = symbol_address(&executable, "main");
    let data = symbol_address(&executable, "pointer_parameter_value");

    let padding = symbol_address(&executable, "_dl_relocate_static_pie") + 8;
    let commands = [
        "break main".to_owned(),
        "run".to_owned(),
        format!("info symbol {:#x}", main + 4),
        format!("info symbol {:#x}", data + 2),
        format!("info symbol {padding:#x}"),
        "info symbol 0x8".to_owned(),
        format!("x {data:#x} 4"),
    ];
    let commands = commands.iter().map(String::as_str).collect::<Vec<_>>();
    let stdout = batch(&["build/test-programs/variables-gcc-nopie"], &commands);
    let path = executable.canonicalize().expect("canonical fixture path");
    let path = path.display();
    for expected in [
        format!("main+0x4 in section .text of {path}"),
        format!("pointer_parameter_value+0x2 in section .data of {path}"),
        format!("no symbol contains {padding:#x} in section .text of {path}"),
        "no loaded module contains 0x8".to_owned(),
    ] {
        assert!(
            stdout.lines().any(|line| line == expected),
            "missing {expected:?} in:\n{stdout}"
        );
    }

    assert!(
        stdout.contains(&format!("{data:#018x}: 2a 00 00 00")),
        "{stdout}"
    );
    assert!(stdout.contains("|*...            |"), "{stdout}");
}

#[test]
fn print_dereferences_pointer_chains_and_points_at_what_cannot_be() {
    let (stdout, stderr) = piped(
        &["build/test-programs/variables-gcc-o0"],
        &[
            "break variables.c:68",
            "run",
            "p pointer",
            "p *pointer",
            "p **pointer_pointer",
            "p *null_pointer",
            "p *invalid_pointer",
            "p *void_pointer",
            "p *pointee",
            "p **pointer",
        ],
    );
    assert!(stdout.contains("(int *) pointer = 0x"), "{stdout}");
    assert!(stdout.contains("(int) *pointer = 42"), "{stdout}");
    assert!(stdout.contains("(int) **pointer_pointer = 42"), "{stdout}");

    assert!(
        stdout.contains("(int) *null_pointer = <unavailable: cannot dereference a null pointer>"),
        "{stdout}"
    );
    assert!(
        !stdout.contains("(int *) *null_pointer"),
        "failed dereference must not render the pointer's own type: {stdout}"
    );
    assert!(
        stdout.contains("*invalid_pointer = <unavailable:"),
        "{stdout}"
    );

    assert_in_order(
        &stderr,
        &[
            "`void_pointer` points at void",
            "\n     ^^^^^^^^^^^^\n",
            "`pointee` is not a pointer",
            "\n     ^^^^^^^\n",
            "`*pointer` is not a pointer",
            "\n     ^^^^^^^^\n",
        ],
    );
}

#[test]
fn print_resolves_recursive_types_from_dwarf_four_and_five_type_units() {
    for program in [
        "build/test-programs/types-cpp-gcc-dwarf4",
        "build/test-programs/types-cpp-gcc-dwarf5",
    ] {
        let stdout = batch(
            &[program],
            &[
                "break types.cpp:31",
                "run",
                "p recursive.value",
                "p mutual.peer",
            ],
        );
        assert!(
            stdout.contains("(volatile alias_chain) recursive.value = 9"),
            "{program}: {stdout}"
        );
        assert!(
            stdout.contains("(right *) mutual.peer = 0x"),
            "{program}: {stdout}"
        );
    }
}

#[test]
fn print_renders_symbolic_enums_variants_and_raw_unions() {
    let stdout = batch(
        &["build/test-programs/enums-rust-o0"],
        &[
            "break inspect_enum",
            "run",
            "print *value",
            "print *fieldless",
            "print *wide",
            "frame 1",
            "print",
        ],
    );

    for expected in [
        "*value = Integer(42)",
        "*fieldless = Negative (-3)",
        "*wide = Huge (1267650600228229401496703205385)",
        "value = Integer(42)",
        "optional = Some(0x",
        "empty = None",
        "done = Ok(())",
        "failed = Err(5)",
    ] {
        assert!(stdout.contains(expected), "{expected:?} in:\n{stdout}");
    }

    let stdout = batch(
        &["build/test-programs/enums-c-gcc-o0"],
        &["break inspect_enums", "run", "print *raw"],
    );
    assert!(
        stdout.contains("*raw = {integer = 42, floating = ")
            && stdout.contains("} <active member unknown>"),
        "{stdout}"
    );
}

#[test]
fn globals_lists_metadata_and_print_accepts_exact_qualification() {
    let stdout = batch(
        &["build/test-programs/globals-c-gcc-o0"],
        &[
            "globals duplicate",
            "globals no_such_global",
            "break main.c:9",
            "run",
            "print one.c::duplicate",
            "print two.c::duplicate",
        ],
    );

    assert!(
        stdout.starts_with(
            "one.c::duplicate (volatile int32_t)\ntwo.c::duplicate (volatile int32_t)\nno matching globals\n"
        ),
        "{stdout}"
    );
    assert!(
        stdout.ends_with(
            "(volatile int32_t) one.c::duplicate = 201\n(volatile int32_t) two.c::duplicate = 202\n"
        ),
        "{stdout}"
    );
}

fn at_go_checkpoint(commands: &[&str]) -> String {
    let mut all = vec!["break main.reached", "run"];
    all.extend_from_slice(commands);
    batch(&["build/test-programs/workers-go-o0"], &all)
}

#[test]
fn goroutines_are_listed_by_the_code_the_program_wrote_and_inspected_by_id() {
    const WORKERS: &str = "tests/fixtures/go/workers/main.go";
    let worker = support::source_line(WORKERS, "for job := range jobs");
    let reached = support::source_line(WORKERS, "func reached(");
    let stdout = at_go_checkpoint(&[
        "goroutines",
        "tasks -a",
        "goroutines -g",
        "goroutines -t",
        "goroutine 1 backtrace",
        "threads",
        "goroutine 1",
        "goroutine",
    ]);

    let (listing, rest) = stdout
        .split_once("`goroutines -a` lists them\n")
        .unwrap_or_else(|| panic!("{stdout}"));
    let (all, rest) = rest
        .split_once("1 goroutine in main.reached at ")
        .unwrap_or_else(|| panic!("{stdout}"));
    let lines = listing.lines().collect::<Vec<_>>();

    let main = lines
        .iter()
        .find(|line| line.starts_with("* [1] main.reached at "))
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(
        main.contains(&format!("workers/main.go:{reached} — running (thread ")),
        "{main}"
    );

    let workers = lines
        .iter()
        .filter(|line| line.contains("main.worker at "))
        .collect::<Vec<_>>();
    assert_eq!(workers.len(), 4, "{stdout}");
    for line in workers {
        assert!(line.starts_with("  ["), "{line}");
        assert!(
            line.ends_with(&format!("workers/main.go:{worker} — chan receive")),
            "{line}"
        );
    }
    assert!(!listing.contains("in runtime.gopark"), "{stdout}");

    let listed = |output: &str| {
        output
            .lines()
            .filter(|line| line.starts_with("  [") || line.starts_with("* ["))
            .count()
    };
    assert!(listed(all) > listed(listing), "{stdout}");
    assert!(!all.contains("lists them"), "{stdout}");

    assert!(
        rest.lines()
            .any(|line| line.starts_with("4 goroutines in main.worker at ")
                && line.contains(&format!("workers/main.go:{worker}: "))),
        "{stdout}"
    );

    assert_in_order(
        rest,
        &[
            "main.worker at ",
            "\n    #0 ",
            "in runtime.gopark",
            "\n        … #1–#2: 2 frames of the runtime",
            "\n    #3 ",
            "in main.worker at ",
            "unwind stopped",
        ],
    );

    assert_in_order(
        rest,
        &[
            "\n#0 ",
            "in main.reached",
            "in main.checkpoint",
            "in runtime.main",
        ],
    );
    let threads = rest
        .lines()
        .filter(|line| line.contains(" stopped"))
        .collect::<Vec<_>>();
    assert!(
        threads
            .iter()
            .any(|line| line.starts_with("* ") && line.ends_with(" — [1]")),
        "{stdout}"
    );
    assert!(
        threads.iter().any(|line| line.ends_with(" — idle")),
        "{stdout}"
    );
    assert_in_order(rest, &["selected goroutine 1", "* [1] main.reached at "]);

    let failure = batch_output(
        &["build/test-programs/workers-go-o0"],
        &["break main.reached", "run", "goroutine 1 next"],
    );
    assert_failure(&failure, "goroutine 1 can only run commands that inspect");
}

#[test]
fn step_goroutine_enters_the_goroutine_the_line_starts() {
    const STEPS: &str = "tests/fixtures/go/steps/main.go";
    let go = support::source_line(STEPS, "// STEP: go");
    let spawned = support::source_line(STEPS, "// STEP: spawned");
    let stdout = batch(
        &["build/test-programs/steps-go-o0"],
        &[
            &format!("break main.go:{go}"),
            "run",
            "delete 1",
            "step goroutine",
            "goroutine",
        ],
    );
    assert_in_order(
        &stdout,
        &[&format!(
            "stopped after new task step in main.spawned at {STEPS}:{spawned} "
        )],
    );
    let selected = stdout
        .lines()
        .find(|line| line.starts_with("* [") && line.contains("main.spawned at "))
        .unwrap_or_else(|| panic!("{stdout}"));
    assert!(!selected.starts_with("* [1] "), "{selected}");

    let failure = batch_output(
        &["build/test-programs/steps-go-o0"],
        &[&format!("break main.go:{go}"), "run", "step sideways"],
    );
    assert_failure(&failure, "no call on this line calls sideways");
}

#[test]
fn a_trimpath_programs_sources_say_why_they_are_missing() {
    const SERVER: &str = "tests/fixtures/go/server/main.go";
    let stdout = batch(
        &["build/test-programs/server-go-trimpath"],
        &["break main.greet", "run"],
    );

    let greet = support::source_line(SERVER, "func greet(");
    let recorded = "./microscope.test/server/main.go";
    assert!(
        stdout.contains(&format!(
            "source unavailable: source file {recorded} does not exist; it was recorded \
             without the directory the program was built in, as `-trimpath` builds record \
             paths, so it was looked for in the current directory; a source map can say where \
             it is"
        )),
        "{stdout}"
    );

    let rule = concat!(
        "microscope.test/server=",
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/go/server"
    );
    let mapped = batch(
        &[
            "--source-map",
            rule,
            "build/test-programs/server-go-trimpath",
        ],
        &["break main.greet", "run"],
    );
    assert!(mapped.contains(&format!("=> {greet} |")), "{mapped}");
}

#[test]
fn a_cores_goroutines_show_their_labels_and_the_runtimes_their_entries() {
    let stdout = batch(
        &[
            "--core",
            "build/test-programs/panic-go-o0.core",
            "build/test-programs/panic-go-o0",
        ],
        &["goroutines -a"],
    );
    assert!(
        stdout.lines().any(|line| line.contains("] main.worker at ")
            && line.ends_with(r#"— chan receive {job: resize, tenant: "a b"}"#)),
        "{stdout}"
    );

    assert!(
        stdout.lines().any(|line| line.starts_with("  [")
            && line.ends_with("] runtime.forcegchelper — force gc (idle)")),
        "{stdout}"
    );
}

#[test]
fn backtraces_say_whose_stack_each_run_of_frames_is_on() {
    let stdout = batch(
        &["build/test-programs/stacks-go-o0"],
        &["break runtime.readmemstats_m", "run", "backtrace"],
    );
    assert_in_order(
        &stdout,
        &[
            "\n    on the runtime's stack:\n#0 ",
            "in runtime.readmemstats_m",
            "in runtime.systemstack",
            "\n    on the task's stack:\n#3 ",
            "in runtime.ReadMemStats",
            "in main.stats",
            "unwind stopped: the outermost frame has no caller",
        ],
    );
}

#[test]
fn a_watched_goroutine_local_names_its_goroutine_until_its_frame_returns() {
    let stdout = batch(
        &["build/test-programs/watched-go-o0"],
        &[
            "break main.bump",
            "run",
            "up",
            "watch counter",
            "delete 1",
            "continue",
            "continue",
            "continue",
            "continue",
            "info watchpoints",
            "continue",
            "continue",
        ],
    );

    for prefix in ["watchpoint 1 set on counter: ", "1 "] {
        let line = stdout
            .lines()
            .find(|line| line.starts_with(prefix) && line.contains("counter"))
            .unwrap_or_else(|| panic!("no {prefix:?}:\n{stdout}"));
        assert!(line.contains(" below the top of task "), "{line}");
    }

    assert_in_order(
        &stdout,
        &[
            "new: 10",
            "deleted watchpoint 1 counter: its frame or block is no longer active",
            "inferior exited with status 0",
        ],
    );
}

#[test]
fn backtraces_mark_the_iterators_of_a_loop_whose_body_runs() {
    let stdout = batch(
        &["build/test-programs/ranges-go-o0"],
        &["break main.counted-range1", "run", "backtrace", "frame 1"],
    );
    assert_in_order(
        &stdout,
        &[
            "in main.counted-range1 at",
            "#1 ",
            "in main.Count.func1 (the iterator of #2's loop) at",
            "#2 ",
            "in main.counted at",
            "#1 ",
            "in main.Count.func1 (the iterator of #2's loop) at",
        ],
    );
}

#[test]
fn stops_and_list_show_source_from_any_working_directory() {
    let output = microscope_command()
        .current_dir("/")
        .args([
            "debug",
            "--batch",
            "--eval",
            "break breakpoint_target",
            "--eval",
            "run",
            "--eval",
            "l",
        ])
        .arg(fixture(BASIC))
        .output()
        .expect("run microscope");
    let stdout = assert_success(output);
    let line = format!("{}:6", fixture("tests/fixtures/c/basic.c").display());

    assert_eq!(stdout.matches(&line).count(), 3, "{stdout}");
    assert_eq!(
        stdout
            .matches("=> 6 |     return microscope_value;")
            .count(),
        2,
        "{stdout}"
    );
    assert!(stdout.contains("   8 |"), "{stdout}");
}

#[test]
fn ctrl_c_pauses_a_running_inferior_before_accepting_more_commands() {
    let mut microscope = Microscope::spawn(
        microscope_command()
            .arg("debug")
            .arg(fixture("build/test-programs/spin")),
    );
    microscope.send("break main\nrun\nthreads\n");
    microscope.line("the breakpoint stop", |line| {
        line.starts_with("stopped at breakpoint 1")
    });
    let thread = microscope.line("the stopped thread", |line| line.starts_with("* "));
    let inferior: u32 = thread
        .split_whitespace()
        .nth(1)
        .and_then(|id| id.parse().ok())
        .unwrap_or_else(|| panic!("no thread ID in {thread:?}"));

    microscope.send("delete 1\ncontinue\n");
    support::wait_until("the inferior runs main's loop", || {
        process_state(inferior) == Some('R')
    });
    kill(
        Pid::from_raw(i32::try_from(microscope.id()).expect("debugger PID fits i32")),
        Signal::SIGINT,
    )
    .expect("pause microscope");
    microscope.line("the pause", |line| {
        line.starts_with("inferior paused in main at ")
    });

    microscope.send("where\n");
    microscope.close_stdin();
    let stdout = assert_success(microscope.finish());
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("main at ") && line.contains("spin.c:10 ")),
        "the pause did not land in main's loop:\n{stdout}"
    );
    assert_eq!(
        process_state(inferior),
        None,
        "inferior {inferior} survived debugger shutdown"
    );
}

#[test]
fn continuing_past_a_sigint_stop_discards_the_interrupt() {
    let stdout = batch(&["build/test-programs/interrupt"], &["run", "continue"]);
    assert!(stdout.contains("stopped by SIGINT"), "{stdout}");
    assert!(stdout.contains("inferior exited with status 0"), "{stdout}");
}

#[test]
fn core_dumps_are_inspected_in_batch_mode_without_executing() {
    let output = batch_output(
        &["--core", SEGV_CORE],
        &[
            "where",
            "bt",
            "threads",
            "print depth",
            "print crash_library_tls",
            "info core",
        ],
    );
    assert!(
        output.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = assert_success(output);
    assert!(stdout.starts_with("crash_segv at "), "{stdout}");
    assert!(stdout.contains("#1 "), "{stdout}");
    assert!(stdout.contains("in main at "), "{stdout}");
    assert!(
        stdout.contains("unwind stopped: the outermost frame has no caller"),
        "{stdout}"
    );
    assert_eq!(
        stdout
            .matches("process terminated by SIGSEGV (SEGV_MAPERR) at 0x0 (0xb)")
            .count(),
        1,
        "only the faulting thread carries the reason: {stdout}"
    );
    assert!(stdout.contains("(int32_t) depth = 3"), "{stdout}");
    assert!(stdout.contains("crash_library_tls = 654"), "{stdout}");
    assert!(
        stdout.contains("signal: SIGSEGV (SEGV_MAPERR) at 0x0"),
        "{stdout}"
    );
    assert!(
        stdout.contains("crash-gcc-o0 module 0 verified by build-id"),
        "{stdout}"
    );
    assert_no_sgr(&stdout);

    let commands = [
        "run",
        "continue",
        "step",
        "next",
        "finish",
        "stepi",
        "break main",
    ];
    let (_, stderr) = piped(&["--core", SEGV_CORE], &commands);
    assert_eq!(
        stderr
            .matches("a core dump cannot run, be changed, or have breakpoints")
            .count(),
        commands.len(),
        "{stderr}"
    );
}

#[test]
fn core_banner_reports_the_signal_and_every_unproven_module() {
    let stdout = assert_success(microscope(&["debug", "--core", SEGV_CORE]));
    let mut lines = stdout.lines();
    let banner = lines.next().unwrap_or_default();
    assert!(
        banner.starts_with("opened core dump ") && banner.contains("of crash-gcc-o0 (process "),
        "{stdout}"
    );
    assert_eq!(
        lines.next(),
        Some("process terminated by SIGSEGV (SEGV_MAPERR) at 0x0 (0xb)")
    );
    assert!(!stdout.contains("warning"), "{stdout}");

    let missing = microscope(&[
        "debug",
        "--core",
        "build/test-programs/core-missing-library/crash.core",
    ]);
    let stderr = String::from_utf8_lossy(&missing.stderr).into_owned();
    assert!(
        stderr.contains("core-missing-library/libcrash.so is missing; its frames and unsaved memory are unavailable"),
        "{stderr}"
    );
    assert!(!assert_success(missing).contains("warning"));
    let batch = microscope(&[
        "debug",
        "--core",
        "build/test-programs/core-missing-library/crash.core",
        "--batch",
    ]);
    assert!(String::from_utf8_lossy(&batch.stderr).contains("libcrash.so is missing"));
    assert_eq!(assert_success(batch), "");
}

#[test]
fn allowed_module_mismatches_are_named_and_reported() {
    let allowed = batch_output(
        &[
            "--core",
            SEGV_CORE,
            "build/test-programs/crash-gcc-o0-rebuilt",
            "--allow-module-mismatch",
        ],
        &["info core"],
    );
    let stderr = String::from_utf8_lossy(&allowed.stderr).into_owned();
    assert!(
        stderr.contains("crash-gcc-o0-rebuilt does not match the dump (the build-id note differs); using its metadata anyway"),
        "{stderr}"
    );

    let stdout = assert_success(allowed);
    let rebuilt = fs::canonicalize(fixture("build/test-programs/crash-gcc-o0-rebuilt"))
        .expect("canonical fixture");
    assert!(
        stdout.contains(&format!(
            "crash-gcc-o0 module 0 from {} mismatched: the build-id note differs",
            rebuilt.display()
        )),
        "{stdout}"
    );
}

#[test]
fn core_module_searches_name_the_files_they_use_and_those_still_missing() {
    let directory = support::ScratchDir::new("cli-module-path");
    for name in ["crash-gcc-o0", "libcrash.so"] {
        fs::copy(
            fixture(&format!("build/test-programs/{name}")),
            directory.path().join(name),
        )
        .expect("copy module");
    }

    let module_path = directory.path().to_str().expect("UTF-8 scratch path");
    let partial = batch_output(
        &[
            "--core",
            "build/test-programs/core-foreign/crash.core",
            "--module-path",
            module_path,
        ],
        &["info core"],
    );
    let stderr = String::from_utf8_lossy(&partial.stderr).into_owned();
    let stdout = assert_success(partial);

    let libc = object::File::parse(
        fs::read(fixture("build/test-programs/libc-foreign.so.6"))
            .expect("read foreign C library")
            .as_slice(),
    )
    .expect("parse foreign C library")
    .build_id()
    .expect("read build-id")
    .expect("build-id note")
    .iter()
    .fold(String::new(), |mut text, byte| {
        write!(text, "{byte:02x}").expect("writing to a String cannot fail");
        text
    });
    assert!(
        stderr.contains(&format!(
            "core-foreign/libc.so.6 is missing; its frames and unsaved memory are unavailable (build-id {libc})"
        )),
        "{stderr}"
    );
    assert!(
        stdout.contains(&format!("core-foreign/libc.so.6 missing (build-id {libc})")),
        "{stdout}"
    );
    let canonical = directory
        .path()
        .canonicalize()
        .expect("canonical scratch path");
    for name in ["crash-gcc-o0", "libcrash.so"] {
        let line = stdout
            .lines()
            .find(|line| line.contains(&format!("core-foreign/{name} module")))
            .unwrap_or_else(|| panic!("no {name} line:\n{stdout}"));
        assert!(
            line.ends_with(&format!(
                " from {} verified by build-id",
                canonical.join(name).display()
            )),
            "{line}"
        );
    }
}

#[test]
fn backtraces_and_where_name_code_without_debug_info_by_symbol_and_module() {
    let stdout = batch(
        &["--core", "build/test-programs/elf-symbols-stripped.core"],
        &["bt", "where"],
    );
    let lines = stdout.lines().collect::<Vec<_>>();
    let frame = |needle: &str| {
        lines
            .iter()
            .find(|line| line.starts_with('#') && line.contains(needle))
            .unwrap_or_else(|| panic!("no frame containing {needle:?}:\n{stdout}"))
    };

    assert!(
        frame(" in asm_unsized+0x6 ")
            .ends_with(" (unsized symbol) from libelf-symbols-stripped.so"),
        "{stdout}"
    );
    assert!(frame(" in asm_sized+0x6 ").ends_with(" from libelf-symbols-stripped.so"));
    assert_eq!(
        lines
            .iter()
            .filter(|line| line.ends_with(" in <unknown> from libelf-symbols-stripped.so"))
            .count(),
        2,
        "{stdout}"
    );
    assert!(!stdout.contains("lib_static_helper"), "{stdout}");

    assert!(frame(" in chain_gap at ").ends_with("tests/fixtures/c/elf-symbols/main.c:69"));
    assert!(frame(" in _start+0x").ends_with(" from elf-symbols-stripped"));
    let location = lines.last().expect("where output");
    assert!(
        location.starts_with("lib_fault at 0x")
            && location.ends_with(" from libelf-symbols-stripped.so"),
        "{stdout}"
    );
}

#[test]
fn frame_commands_move_through_caller_frames_and_show_their_source() {
    let stdout = batch(
        &["--core", FRAMES_CORE],
        &[
            "frame 5",
            "print depth",
            "up",
            "print depth",
            "where",
            "down 2",
            "list",
            "frame",
            "up 100",
            "down",
        ],
    );
    let lines = stdout.lines().collect::<Vec<_>>();
    let recursive_call = format!(
        "frames.c:{}",
        frames_line("int64_t below = frames_recurse(depth - 1, seed);")
    );
    let innermost_call = frames_line("return frames_keep(seed) + level;");

    let frame = line_index(&lines, 0, |line| {
        line.starts_with("#5 ")
            && line.contains(" in frames_recurse at ")
            && line.ends_with(&recursive_call)
    });

    let marked = line_index(&lines, frame, |line| line.starts_with("=> "));
    assert!(lines[marked].contains("frames_recurse(depth - 1, seed)"));
    let depth = line_index(&lines, marked, |line| line == "(int64_t) depth = 1");
    let up = line_index(&lines, depth, |line| line.starts_with("#6 "));
    let depth = line_index(&lines, up, |line| line == "(int64_t) depth = 2");
    let location = line_index(&lines, depth, |line| {
        line.starts_with("frames_recurse at ") && line.contains(&format!("{recursive_call} (0x"))
    });
    let down = line_index(&lines, location, |line| {
        line.starts_with("#4 ") && line.ends_with(&format!("frames.c:{innermost_call}"))
    });
    let listed = line_index(&lines, down + 1, |line| {
        line.starts_with(&format!("=> {innermost_call} |"))
    });
    let shown = line_index(&lines, listed, |line| line.starts_with("#4 "));
    let outermost = line_index(&lines, shown, |line| {
        line.starts_with("#11 ") && line.contains(" in _start+0x")
    });
    line_index(&lines, outermost, |line| line.starts_with("#10 "));
}

#[test]
fn an_uncaught_python_exception_stops_where_it_leaves_the_program() {
    let interpreter = std::path::PathBuf::from(
        std::env::var_os("MICROSCOPE_CPYTHON")
            .expect("MICROSCOPE_CPYTHON names the interpreters; run tests in the dev shell"),
    )
    .join("3.14/python");
    let interpreter = interpreter.to_str().expect("a UTF-8 path");
    let source = "def boom():\n    raise ValueError('boom')\n\nboom()\n";
    let program = [interpreter, "--", "-I", "-B", "-c", source];
    let (stdout, stderr) = piped(
        &program,
        &["catch python-uncaught on", "run", "bt", "continue"],
    );
    let lines = stdout.lines().collect::<Vec<_>>();
    let stopped = line_index(&lines, 0, |line| {
        line == "stopped by an unhandled exception in <module> at <string>:4:"
    });
    let message = line_index(&lines, stopped, |line| {
        line == "ValueError: boom, raised in boom at <string>:2"
    });
    assert_eq!(message, stopped + 1, "{stdout}");
    line_index(&lines, message, |line| {
        line == "source unavailable: the code was compiled from <string>, which is not a file"
    });
    line_index(&lines, message, |line| {
        line.starts_with('#') && line.ends_with("in <module> at <string>:4")
    });
    line_index(&lines, message, |line| {
        line == "inferior exited with status 1"
    });
    assert!(stderr.contains("ValueError: boom"), "{stderr}");
    assert!(!stderr.contains("no debug information"), "{stderr}");
}

#[test]
fn python_breakpoints_wait_for_their_code_and_stop_in_the_programs_frame() {
    let interpreter = std::path::PathBuf::from(
        std::env::var_os("MICROSCOPE_CPYTHON")
            .expect("MICROSCOPE_CPYTHON names the interpreters; run tests in the dev shell"),
    )
    .join("3.14/python");
    let interpreter = interpreter.to_str().expect("a UTF-8 path");
    let program = [
        interpreter,
        "--",
        "-I",
        "-B",
        "tests/fixtures/python/breakpoints.py",
    ];
    let (stdout, stderr) = piped(
        &program,
        &[
            "break tests/fixtures/python/breakpoints.py:15 if index == 3",
            "break py:Shape.area",
            "break breakpoints_later.py:5",
            "break py:rea",
            "break missing.c:3",
            "break accumulate",
            "break mian",
            "run",
            "bt",
            "print total",
            "next",
            "print square",
            "continue",
            "continue",
            "info breakpoints",
            "continue",
        ],
    );
    let lines = stdout.lines().collect::<Vec<_>>();
    let mut at = 0;
    for number in 1..=4 {
        at = line_index(&lines, at, |line| {
            line.starts_with(&format!("breakpoint {number} set, pending until"))
        });
    }

    assert!(
        stderr.contains("no source file matching 'missing.c'"),
        "{stderr}"
    );
    assert!(
        stderr.contains("no function named 'accumulate' was found")
            && stderr.contains("`py:accumulate`"),
        "{stderr}"
    );
    assert!(
        stderr.contains("did you mean 'main'? Write a Python function with `py:`, as in `py:mian`"),
        "{stderr}"
    );

    let stopped = line_index(&lines, at, |line| {
        line == "stopped at breakpoint 1 (hit 4) in accumulate at tests/fixtures/python/breakpoints.py:15"
    });
    let folded = line_index(&lines, stopped, |line| {
        line.starts_with("    … #0–#")
            && line.ends_with("frames of the runtime; `bt -r` shows them")
    });
    let frame = line_index(&lines, folded, |line| {
        line.starts_with('#')
            && line.ends_with("in accumulate at tests/fixtures/python/breakpoints.py:15")
    });
    assert_eq!(
        frame,
        folded + 1,
        "only the folded hook is inner:
{stdout}"
    );
    let total = line_index(&lines, frame, |line| line == "(int) total = 3");
    let next = line_index(&lines, total, |line| {
        line == "stopped after source next in accumulate at tests/fixtures/python/breakpoints.py:16"
    });
    let square = line_index(&lines, next, |line| line == "(int) square = 4");
    let method = line_index(&lines, square, |line| {
        line.starts_with("stopped at breakpoint 2 (hit 1) in Shape.area at ")
    });
    let later = line_index(&lines, method, |line| {
        line == "stopped at breakpoint 3 (hit 1) in later at tests/fixtures/python/breakpoints_later.py:5"
    });
    let never = line_index(&lines, later, |line| {
        line.split_whitespace().collect::<Vec<_>>() == ["4", "+", "0", "function", "rea"]
    });
    let done = line_index(&lines, never, |line| line == "BREAKPOINTS DONE");
    line_index(&lines, done, |line| line == "inferior exited with status 0");
    assert!(!stdout.contains("microscope_python_hook"), "{stdout}");
}

#[test]
fn a_program_named_alone_is_found_on_path() {
    let interpreters = std::path::PathBuf::from(
        std::env::var_os("MICROSCOPE_CPYTHON")
            .expect("MICROSCOPE_CPYTHON names the interpreters; run tests in the dev shell"),
    )
    .join("3.14");
    let path = std::env::join_paths(std::iter::once(interpreters).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))
    .expect("a PATH");
    let found = microscope_command()
        .env("PATH", &path)
        .args([
            "debug",
            "--batch",
            "--eval",
            "run",
            "python",
            "--",
            "-c",
            "print('found on PATH')",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stdout = assert_success(found);
    assert!(stdout.contains("found on PATH"), "{stdout}");

    let directory = support::ScratchDir::new("cli-path-directory");
    std::fs::create_dir(directory.path().join("python")).expect("make a directory");
    let shadowed = microscope_command()
        .env("PATH", &path)
        .args([
            "debug",
            "--batch",
            "--eval",
            "run",
            "python",
            "--",
            "-c",
            "print('found on PATH')",
        ])
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stdout = assert_success(shadowed);
    assert!(stdout.contains("found on PATH"), "{stdout}");

    let missing = microscope_command()
        .env("PATH", &path)
        .args([
            "debug",
            "--batch",
            "--eval",
            "run",
            "no-such-program-anywhere",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(!missing.status.success(), "{stderr}");
    assert!(
        stderr.contains("no-such-program-anywhere")
            && stderr.contains("current directory")
            && stderr.contains("PATH"),
        "{stderr}"
    );
}

#[test]
fn a_link_to_a_multi_call_binary_runs_as_the_link_names() {
    let echo = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|directory| directory.join("echo"))
        .find(|candidate| candidate.is_file())
        .expect("echo on PATH");
    let binary = echo.canonicalize().expect("echo's file");
    let directory = support::ScratchDir::new("cli-multi-call");
    let link = directory.path().join("echo");
    std::os::unix::fs::symlink(&binary, &link).expect("link to echo's file");

    let output = microscope_command()
        .args(["debug", "--batch", "--eval", "run"])
        .arg(&link)
        .args(["--", "ran-as-echo"])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stdout = assert_success(output);
    assert!(
        stdout.contains("ran-as-echo"),
        "{} {stdout}",
        binary.display()
    );
}

#[test]
fn a_virtual_environments_python_runs_in_its_environment() {
    let directory = support::ScratchDir::new("cli-venv");
    let environment = directory.path().join("venv");
    let interpreter = std::path::PathBuf::from(
        std::env::var_os("MICROSCOPE_CPYTHON")
            .expect("MICROSCOPE_CPYTHON names the interpreters; run tests in the dev shell"),
    )
    .join("3.14/python");
    let made = Command::new(&interpreter)
        .args(["-I", "-m", "venv", "--without-pip"])
        .arg(&environment)
        .output()
        .expect("make a virtual environment");
    assert!(made.status.success(), "{made:?}");
    let path = std::env::join_paths(std::iter::once(environment.join("bin")).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .expect("a PATH");

    let output = microscope_command()
        .env("PATH", &path)
        .args([
            "debug",
            "--batch",
            "--eval",
            "run",
            "python",
            "--",
            "-c",
            "import sys; print('prefix', sys.prefix)",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stdout = assert_success(output);
    assert!(
        stdout.contains(&format!("prefix {}", environment.display())),
        "{stdout}"
    );
}

const PYTHON_CORE: &str = "build/test-programs/python-locals-3.14t.core";

#[test]
fn python_frames_show_their_source_and_fold_the_interpreters_frames() {
    let log = fs::read_to_string(format!("{PYTHON_CORE}.log"))
        .expect("the core's log; run `just build-test-programs`");
    let report = support::truth::Report::parse(&log);
    let parked = report.checkpoint("parked").expect("the core's checkpoint");
    let frame = parked
        .iter()
        .find(|fields| fields[0] == "frame" && fields[3] == "containers")
        .expect("the frame of containers");
    let (thread, line) = (&frame[1], &frame[5]);
    let place = format!("in containers at tests/fixtures/python/locals.py:{line}");

    let thread = format!("thread {thread}");
    let stdout = batch(&["--core", PYTHON_CORE], &[&thread, "bt"]);
    let lines = stdout.lines().collect::<Vec<_>>();
    let shown = line_index(&lines, 0, |shown| shown.ends_with(&place));
    let level = lines[shown]
        .split_whitespace()
        .next()
        .and_then(|level| level.strip_prefix('#'))
        .expect("the frame's level");
    line_index(&lines, 0, |line| {
        line.contains("frames of the runtime; `bt -r` shows them")
    });
    assert!(
        !stdout.contains("_PyEval_EvalFrameDefault"),
        "the interpreter's frames fold:\n{stdout}"
    );

    let frame = format!("frame {level}");
    let stdout = batch(
        &["--core", PYTHON_CORE],
        &[
            &thread,
            &frame,
            "where",
            "up",
            "up",
            "down",
            "set runtime-frames on",
            "up",
        ],
    );
    let lines = stdout.lines().collect::<Vec<_>>();
    let selected = line_index(&lines, 0, |shown| {
        shown.starts_with(&format!("#{level} ")) && shown.ends_with(&place)
    });
    let marked = line_index(&lines, selected, |shown| {
        shown.starts_with(&format!("=> {line} |"))
    });
    assert!(lines[marked].ends_with("gate.arrive()"), "{stdout}");
    let location = line_index(&lines, marked, |shown| {
        format!("in {shown}").ends_with(&place)
    });
    let run = line_index(&lines, location, |shown| {
        shown.contains(" in Thread.run at ")
    });
    let bootstrap = line_index(&lines, run, |shown| {
        shown.starts_with('#') && shown.contains(" in Thread._bootstrap_inner at ")
    });
    let back = line_index(&lines, bootstrap, |shown| {
        shown.starts_with('#') && shown.contains(" in Thread.run at ")
    });
    line_index(&lines, back, |shown| {
        shown.starts_with('#') && shown.contains(" in _PyEval_EvalFrameDefault+")
    });

    let stdout = batch(
        &["--core", PYTHON_CORE],
        &[
            &thread,
            &frame,
            "print numbers[-1]",
            "print by_name[\"b\"]",
            "print numbers[0] + len(by_name) * 10",
            "whatis numbers",
        ],
    );
    let lines = stdout.lines().collect::<Vec<_>>();
    let last = line_index(&lines, 0, |shown| shown == "(int) numbers[-1] = 3");
    let found = line_index(&lines, last, |shown| {
        shown == "(str) by_name[\"b\"] = 'two'"
    });
    let sum = line_index(&lines, found, |shown| {
        shown == "(int) numbers[0] + len(by_name) * 10 = 31"
    });
    line_index(&lines, sum, |shown| shown == "type = list");
}

#[test]
fn frame_commands_report_the_ends_of_the_stack() {
    let (_, stderr) = piped(
        &["--core", FRAMES_CORE],
        &["down", "frame 99", "up x", "up 100", "up"],
    );
    assert_in_order(
        &stderr,
        &[
            "the innermost frame is selected",
            "frame 99 does not exist; the backtrace has 12 frames",
            "usage: up [count]",
            "the outermost frame is selected",
        ],
    );
}

#[test]
fn disassembly_follows_the_selected_frame() {
    let stdout = batch(&["--core", FRAMES_CORE], &["frame 3", "disassemble"]);
    let lines = stdout.lines().collect::<Vec<_>>();
    let function = line_index(&lines, 0, |line| {
        line == "function frames_keep in frames-gcc-o0:"
    });
    let marked = line_index(&lines, function, |line| line.starts_with("=> "));
    assert!(
        lines[marked - 1].contains("call") && lines[marked - 1].ends_with("<frames_relay>"),
        "{stdout}"
    );
}

#[test]
fn where_reports_instructions_outside_every_module_by_address() {
    let stdout = batch(
        &["--core", "build/test-programs/null-call.core"],
        &["where"],
    );
    assert_eq!(
        stdout.trim_end(),
        "<unknown> at 0x0000000000000000 outside every loaded module"
    );
}

#[test]
fn access_and_location_watchpoints_render_their_kind_and_slots() {
    let stdout = batch(
        &["build/test-programs/watch-gcc-o0"],
        &[
            "break read_access",
            "run",
            "awatch watch_i32",
            "watch watch_packed.field",
            "info watchpoints",
            "continue",
            "unwatch all",
        ],
    );
    assert!(
        stdout
            .lines()
            .any(|line| line.starts_with("1   +      0  watch_i32 ")
                && line.ends_with("  read/write")),
        "{stdout}"
    );
    assert!(
        stdout.contains("watchpoint 2 set on watch_packed.field: 4 bytes at 0x")
            && stdout.contains("using 3 hardware slots"),
        "{stdout}"
    );
    assert!(
        stdout.contains("stopped by watchpoint 1 (read/write, hit 1) on watch_i32"),
        "{stdout}"
    );
    assert!(stdout.contains("\n  value: 42 (unchanged)\n"), "{stdout}");
    assert!(stdout.contains("deleted 2 watchpoints"), "{stdout}");
}

#[test]
fn signed_watched_values_render_with_their_sign() {
    let stdout = batch(
        &["build/test-programs/watch-gcc-o0"],
        &[
            "break read_access",
            "run",
            "watch watch_sink",
            "continue",
            "continue",
        ],
    );
    assert!(stdout.contains("\n  new: 42\n"), "{stdout}");
    assert!(stdout.contains("\n  old: 42\n  new: -42\n"), "{stdout}");
}

#[test]
fn watch_commands_explain_rejected_input() {
    let usage = "usage: watch [-w] <expression|0xaddress:byte-count>";
    let (_, stderr) = piped(
        &["build/test-programs/watch-gcc-o0"],
        &[
            "watch",
            "watch -w",
            "break scalar_stores",
            "run",
            "rwatch watch_i32",
            "watch 0x1000:many",
            "watch -x watch_i32",
            "watch watch_array[0..2]",
        ],
    );

    assert_in_order(
        &stderr,
        &[
            usage,
            usage,
            "read watchpoints are unsupported by this target's debug hardware",
            usage,
            usage,
            "a range cannot be watched; watch one element",
        ],
    );
}

#[test]
fn disassemble_renders_the_stopped_function_with_named_targets_and_source_lines() {
    let stdout = batch(
        &["build/test-programs/disassembly-gcc-o0"],
        &["break main", "run", "disassemble"],
    );
    let listing = stdout
        .split_once("function main in disassembly-gcc-o0:\n")
        .unwrap_or_else(|| panic!("no function header in:\n{stdout}"))
        .1;
    let lines = listing.lines().collect::<Vec<_>>();
    let stopped = lines
        .iter()
        .position(|line| line.starts_with("=> "))
        .unwrap_or_else(|| panic!("no stopped instruction in:\n{listing}"));

    assert!(lines[stopped].contains(" <main+0x4>: "), "{listing}");
    assert!(
        lines[stopped].ends_with(" <disasm_marked_data>") && lines[stopped].contains("call 0x"),
        "{listing}"
    );
    assert!(
        lines[stopped - 1].ends_with("tests/fixtures/c/disassembly/main.c:17"),
        "{listing}"
    );
    for expected in [
        "call 0x",
        " <disasm_helper>",
        "# 0x",
        " <disasm_counter>",
        " <printf@plt>",
        "push rbp",
    ] {
        assert!(
            listing.contains(expected),
            "missing {expected:?} in:\n{listing}"
        );
    }

    assert_no_sgr(&stdout);
}

#[test]
fn disassemble_reports_data_inside_code_and_unproven_addresses() {
    let executable = fixture("build/test-programs/disassembly-clang-o2-nopie");
    let hidden = symbol_address(&executable, "disasm_hidden_data");
    let inside = format!("disassemble {:#x} 2", hidden + 4);
    let stdout = batch(
        &[
            "--set",
            "disassembly.syntax=att",
            "build/test-programs/disassembly-clang-o2-nopie",
        ],
        &[
            "break main",
            "run",
            "disassemble disasm_marked_data",
            "disassemble disasm_hidden_data",
            &inside,
        ],
    );

    for expected in [
        format!(
            "this instruction overlaps {:#x}, where ",
            symbol_address(&executable, "disasm_marked_resume")
        ),
        "proves an instruction begins; decoding resumes there".to_owned(),
        format!(
            "this instruction extends past the end of the range at {:#x}",
            hidden + 10
        ),
        format!(
            "{:#x} lies inside the instruction at {:#x} when decoding from {hidden:#x}; it is probably not an instruction start",
            hidden + 4,
            hidden + 2
        ),
        "mov $1, %eax".to_owned(),
        "movabs".to_owned(),
    ] {
        assert!(
            stdout.contains(&expected),
            "missing {expected:?} in:\n{stdout}"
        );
    }
}

#[test]
fn disassemble_names_the_targets_indirect_branches_read_at_the_stop() {
    let executable = fixture("build/test-programs/disassembly-clang-o2-nopie");
    let address = |name| symbol_address(&executable, name);
    let commands = [
        format!("break {:#x}", address("disasm_call_method")),
        format!("break {:#x}", address("disasm_call_register")),
        "run\ndisassemble".to_owned(),
        "continue\ndisassemble".to_owned(),
        "disassemble disasm_indirect_forms".to_owned(),
    ];
    let commands = commands
        .iter()
        .flat_map(|command| command.lines())
        .collect::<Vec<_>>();
    let stdout = batch(
        &["build/test-programs/disassembly-clang-o2-nopie"],
        &commands,
    );
    let lines = stdout.lines().collect::<Vec<_>>();
    let find = |needle: &str, stopped: bool| {
        lines
            .iter()
            .find(|line| line.contains(needle) && line.starts_with("=> ") == stopped)
            .unwrap_or_else(|| panic!("no line with {needle:?} in:\n{stdout}"))
            .to_owned()
    };

    assert!(
        find("call qword ptr [rax+8]", true).ends_with(&format!(
            "  # {:#x} <disasm_methods+0x8> -> {:#x} <disasm_target_two>",
            address("disasm_methods") + 8,
            address("disasm_target_two")
        )),
        "{stdout}"
    );
    assert!(
        find("call rcx", true).ends_with(&format!(
            "call rcx  # -> {:#x} <disasm_target_four>",
            address("disasm_target_four")
        )),
        "{stdout}"
    );

    assert!(find("call rcx", false).ends_with("call rcx"), "{stdout}");
    let got = find(" <.got+0x", false);
    assert!(
        got.contains(" -> 0x7") && got.ends_with(" in libc.so.6>"),
        "{got}"
    );
    assert!(
        find("jmp qword ptr [0]", false).ends_with("  # 0x0 -> memory inaccessible at 0x0"),
        "{stdout}"
    );
    assert!(
        find("iretq", false).ends_with("iretq  # -> not computed for this form of branch"),
        "{stdout}"
    );

    assert_no_sgr(&stdout);
}

#[test]
fn disassemble_shows_a_stop_outside_every_function_and_rejects_bad_requests() {
    let stdout = batch(&["build/test-programs/null-call"], &["run", "disassemble"]);
    assert!(
        stdout.contains("memory inaccessible at 0x0"),
        "missing unreadable stop in:\n{stdout}"
    );

    let count = "instruction count must be between 1 and 4096";
    let (_, stderr) = piped(
        &["build/test-programs/disassembly-gcc-o0"],
        &[
            "break main",
            "run",
            "disassemble 0x8",
            "disassemble main 0",
            "disassemble main 4097",
            "disassemble missing_function",
        ],
    );
    assert_in_order(
        &stderr,
        &[
            "no function or code symbol contains 0x8; give an instruction count to disassemble from it",
            count,
            count,
            "no symbol named 'missing_function'",
        ],
    );
}

#[test]
fn disassemble_reads_code_from_core_dumps() {
    let stdout = batch(
        &["--core", "build/test-programs/crash-gcc-o2-nopie-segv.core"],
        &["disassemble", "disassemble main"],
    );
    assert!(
        stdout.contains("function crash_segv in crash-gcc-o2-nopie:"),
        "{stdout}"
    );
    assert!(
        stdout.lines().any(|line| line.starts_with("=> 0x")),
        "{stdout}"
    );

    assert!(
        stdout.contains("range 1 of 2: 0x4010a0..0x4010a5"),
        "{stdout}"
    );
    assert!(stdout.contains(" <main.cold>: "), "{stdout}");
}

#[test]
fn run_starts_the_program_with_the_command_line_arguments_directory_and_environment() {
    let directory = support::ScratchDir::new("cli-launch-directory");
    let directory_argument = directory.path().to_str().expect("UTF-8 scratch path");
    let output = batch_output(
        &[
            "--cwd",
            directory_argument,
            "--env",
            "MICROSCOPE_FIXTURE_VALUE=a=b",
            "build/test-programs/process-environment",
            "--",
            "--not-an-option",
            "two words",
        ],
        &["run"],
    );
    let stdout = assert_success(output);
    let directory = directory
        .path()
        .canonicalize()
        .expect("canonical scratch directory");
    assert!(
        stdout.contains(&format!(
            "argument 1: --not-an-option\nargument 2: two words\nvalue: a=b\nremoved: absent\ndirectory: {}\n",
            directory.display()
        )),
        "{stdout}"
    );
    assert!(stdout.contains("exited with status 3"), "{stdout}");
}

#[test]
fn registers_show_the_selected_frames_own_values() {
    let stdout = batch(
        &["--core", FRAMES_CORE],
        &["registers", "frame 5", "registers"],
    );
    let lines = stdout.lines().collect::<Vec<_>>();
    let innermost = line_index(&lines, 0, |line| line.starts_with("rdi "));
    assert!(!lines[innermost].contains("<not saved>"), "{stdout}");
    let selected = line_index(&lines, innermost, |line| line.starts_with("#5 "));

    let rdi = line_index(&lines, selected, |line| line.starts_with("rdi "));
    assert!(lines[rdi].ends_with("<not saved>"), "{stdout}");
    let rip = line_index(&lines, selected, |line| line.starts_with("rip "));
    let frame_address = lines[selected]
        .split_whitespace()
        .find(|word| word.starts_with("0x"))
        .expect("frame address");
    assert!(lines[rip].ends_with(frame_address), "{stdout}");
}

#[test]
fn handle_shows_and_changes_signal_policies_like_gdb() {
    let stdout = batch(
        &["build/test-programs/signal-policy"],
        &[
            "handle SIGUSR1",
            "handle usr1 nostop",
            "handle SIGALRM print nopass",
            "handle SIG35 noprint",
            "run",
        ],
    );
    let lines = stdout.lines().collect::<Vec<_>>();
    let shown = |name: &str, stop: &str, print: &str, pass: &str| {
        format!("{name:<8}  {stop:<4}  {print:<5}  {pass}")
    };

    for expected in [
        shown("SIGUSR1", "yes", "yes", "yes"),
        shown("SIGUSR1", "no", "yes", "yes"),
        shown("SIGALRM", "no", "yes", "no"),
        shown("SIG35", "no", "no", "yes"),
    ] {
        assert!(
            lines.contains(&expected.as_str()),
            "{expected:?}:\n{stdout}"
        );
    }

    let usr1 = line_index(&lines, 0, |line| {
        line.starts_with("thread ")
            && line.contains(" received SIGUSR1 (SI_TKILL) sent by process ")
    });
    let alarm = line_index(&lines, usr1, |line| line.contains(" received SIGALRM "));
    let exited = line_index(&lines, alarm, |line| line.contains("exited with status 61"));
    assert!(exited > alarm);
}

#[test]
fn the_terminal_launcher_explains_why_it_cannot_run_the_program() {
    let directory = support::ScratchDir::new("cli-launcher");
    let socket = directory.path().join("launcher");
    let output = microscope(&[
        "dap-launcher",
        "--connect",
        socket.to_str().expect("path"),
        "--",
        "/bin/true",
    ]);
    assert_eq!(output.status.code(), Some(127));
    assert_failure(
        &output,
        "microscope: cannot run /bin/true: No such file or directory",
    );

    let listener = std::os::unix::net::UnixListener::bind(&socket).expect("bind");
    let adapter = thread::spawn(move || drop(listener.accept().expect("accept")));
    let output = microscope(&[
        "dap-launcher",
        "--connect",
        socket.to_str().expect("path"),
        "--",
        "/bin/true",
    ]);
    adapter.join().expect("adapter");
    assert_eq!(output.status.code(), Some(127));
    assert_failure(
        &output,
        "microscope: cannot run /bin/true: the debugger stopped before it could debug it",
    );
}

#[cfg(debug_assertions)]
#[test]
fn a_killed_session_leaves_its_flight_recording() {
    let scratch = support::ScratchDir::new("flight-recording");
    let recording = scratch.path().join("recording.log");

    let microscope = Microscope::spawn(
        microscope_command()
            .env("MICROSCOPE_FLIGHT_RECORDING", &recording)
            .args(["debug", "--eval", "break main", "--eval", "run"])
            .arg(fixture("build/test-programs/basic")),
    );

    let mut contents = String::new();
    support::wait_until("the recording shows the stop", || {
        contents = fs::read_to_string(&recording).unwrap_or_default();
        contents.contains("event InferiorStopped")
    });

    drop(microscope);

    let position = |needle: &str| {
        contents
            .find(needle)
            .unwrap_or_else(|| panic!("the recording lacks {needle:?}:\n{contents}"))
    };

    let order = [
        "request add breakpoint",
        "request launch",
        "spawn ",
        "stopped by SIGTRAP",
        "install breakpoint",
        "PTRACE_CONT",
        "classified",
        "event InferiorStopped",
    ]
    .map(position);
    assert!(order.is_sorted(), "out of order {order:?}:\n{contents}");

    let inferior = contents
        .lines()
        .find_map(|line| line.split_once("spawned ")?.1.parse::<u32>().ok())
        .expect("the recording names the inferior");

    support::wait_until(&format!("inferior {inferior} dies with microscope"), || {
        matches!(process_state(inferior), None | Some('Z'))
    });
}

#[test]
fn expressions_print_compute_and_point_at_their_errors() {
    let (stdout, stderr) = piped(
        &["build/test-programs/expressions-c-gcc-o0-pie"],
        &[
            "break barrier",
            "run",
            "up",
            "print f.u8 + 10",
            "print (u8)(f.u8 + 10)",
            "print f.u32 * f.u32",
            "print/x f.i32",
            "print/x -1",
            "print f.arr[1..3]",
            "print f.head->next->value",
            "print gone + 1",
            "print f.arr[9]",
            "print 1 / 0",
            "print f.nope",
            "print (1 < 2 < 3)",
            "print \"é\" == f.zzz",
            "whatis f.u8 + 1",
            "whatis f.inner",
            "whatis (short)f.i32",
            "ptype struct inner",
            "ptype f.color",
            "print 017",
        ],
    );

    for expected in [
        "(integer) f.u8 + 10 = 260",
        "(u8) (u8)(f.u8 + 10) = 4",
        "(integer) f.u32 * f.u32 = 16000000000000000000",
        "(int32_t) f.i32 = 0xfffeee90",
        "(integer) -1 = -0x1",
        "20, 30",
        "(int) f.head->next->value = 2",
        "type = integer",
        "type = inner\n",
        "type = short int\n",
        "type = struct inner {\n    short int s;\n    long long int ll;\n}",
        "type = enum color {RED = 0, GREEN = 5, BLUE = 7}",
    ] {
        assert!(
            stdout.contains(expected),
            "missing `{expected}` in:\n{stdout}\nstderr:\n{stderr}"
        );
    }

    for expected in [
        "no variable is named `gone` here\n    gone + 1\n    ^^^^\n",
        "index 9 is outside the source bounds starting at 0 with 5 elements\n    f.arr[9]\n    ^^^^^^^^\n",
        "division by zero\n    1 / 0\n    ^^^^^\n",
        "has no member named 'nope'\n    f.nope\n      ^^^^\n",
        "comparisons do not chain\n    (1 < 2 < 3)\n           ^\nhint: join comparisons with `&&`",
        "no member named 'zzz'\n    \"é\" == f.zzz\n             ^^^\n",
        "an integer cannot begin with 0\n    017\n    ^^^\nhint: write 0o17 for octal or 17 for decimal",
    ] {
        assert!(
            stderr.contains(expected),
            "missing `{expected}` in:\n{stderr}"
        );
    }
}

#[test]
fn info_modules_names_separate_debug_files_and_why_one_is_unusable() {
    const PROGRAM: &str = "build/test-programs/split/basic-build-id";
    let output = batch(
        &[
            "--debug-dir",
            "build/test-programs/split/debug-root",
            PROGRAM,
        ],
        &[
            "info modules",
            "break breakpoint_target",
            "run",
            "info modules",
        ],
    );
    assert_in_order(
        &output,
        &[
            "not loaded",
            "debug",
            "basic-build-id",
            "\n  debug information from ",
            ".debug",
            "breakpoint 1 set at breakpoint_target at ",
            "stopped at breakpoint 1",
            "\n0x",
            "debug",
            "basic-build-id",
            "\n  debug information from ",
            "split/debug-root/.build-id/",
            "symbols  ",
            "libc.so.6",
        ],
    );

    let output = batch(
        &[
            "--debug-dir",
            "build/test-programs/split/altlink-root",
            PROGRAM,
        ],
        &["info modules"],
    );
    assert_in_order(
        &output,
        &[
            "not loaded",
            "symbols",
            "basic-build-id",
            "\n  cannot use the debug file ",
            ": its dwz supplementary file ../../.dwz/microscope-fixture (build-id 01020304) \
             was not found",
        ],
    );
}

#[test]
fn files_that_are_no_program_to_debug_say_what_they_are() {
    let scratch = support::ScratchDir::new("no-program");
    let text = scratch.path().join("notes.txt");
    fs::write(&text, "not a program\n").expect("write a text file");
    let basic = fs::read(fixture(BASIC)).expect("read basic");
    let truncated = scratch.path().join("truncated");
    fs::write(&truncated, &basic[..basic.len() / 2]).expect("write half a program");

    let mut foreign = basic.clone();
    foreign[18..20].copy_from_slice(&183_u16.to_le_bytes());
    let aarch64 = scratch.path().join("aarch64");
    fs::write(&aarch64, foreign).expect("write a foreign program");

    for (program, reason) in [
        (text.display().to_string(), "not an ELF file".to_owned()),
        (
            truncated.display().to_string(),
            format!(
                "the file is truncated: its ELF headers describe {} bytes, but it has {}",
                basic.len(),
                basic.len() / 2
            ),
        ),
        (
            "build/test-programs/basic.o".to_owned(),
            "it is a relocatable object file, whose DWARF has relocations only a linker applies; \
             debug the executable or shared library it is linked into"
                .to_owned(),
        ),
        (
            SEGV_CORE.to_owned(),
            "it is a core dump, not a program; open it as a core dump".to_owned(),
        ),
    ] {
        assert_failure(
            &batch_output(&[&program], &["info modules"]),
            &format!("error: failed to initialize debugger for {program}: {reason}\n"),
        );
    }

    // Foreign-architecture ELFs open for static inspection, and only fail when launched.
    assert_failure(
        &batch_output(&[&aarch64.display().to_string()], &["run"]),
        "it is a program for AArch64, and this debugger debugs x86-64 programs",
    );
}

#[test]
fn a_batch_run_fails_when_the_program_execs_one_it_does_not_follow() {
    let output = batch_output(&["build/test-programs/thread-exec"], &["run"]);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("inferior executed a program microscope cannot load"),
        "the stop is reported: {stdout}"
    );
    assert_failure(
        &output,
        "error: the inferior replaced its program with another, which microscope does not \
         follow; launch that program itself\n",
    );
}

#[test]
fn a_batch_run_fails_when_a_member_did_not_take_a_breakpoint() {
    let arguments = [
        "--follow",
        "all",
        "build/test-programs/process-tree",
        "--",
        "1",
        "spawn",
    ];

    let found = batch(&arguments, &["break main", "run", "break waitpid"]);
    let address = found
        .split_once("waitpid at ")
        .and_then(|(_, rest)| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("waitpid's address in:\n{found}"))
        .to_owned();

    let output = batch_output(
        &arguments,
        &[
            "break main",
            "run",
            "delete 1",
            &format!("break {address}"),
            "condition 2 0 == 1",
            "continue",
        ],
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("error: breakpoint 2 could not be updated in [2] "),
        "the member's failure is reported: {stdout}"
    );
    assert_failure(
        &output,
        "error: a process the program started did not take every change to its breakpoints, \
         so its stops may be missing\n",
    );
}

#[test]
fn unusable_debug_information_is_warned_of_and_listed() {
    let scratch = support::ScratchDir::new("unusable-debug-information");
    let program = scratch.path().join("module-frames");
    let library = scratch.path().join("libmodule-frames.so");
    support::corrupt_section(
        &fixture("build/test-programs/module-frames-gcc-o0"),
        &program,
        ".debug_line",
    );
    support::corrupt_section(
        &fixture("build/test-programs/libmodule-frames.so"),
        &library,
        ".debug_abbrev",
    );
    let output = batch_output(
        &[program.to_str().expect("a UTF-8 path")],
        &["break dso_apply", "run", "info modules"],
    );
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let stdout = assert_success(output);
    let unreadable = "its debug information cannot be read, so only its symbols describe its code: \
                      malformed DWARF in the";
    assert!(
        stderr.starts_with(&format!(
            "warning: {}: {unreadable} line program at .debug_line+0x0 of the unit at \
             .debug_info+0x0: ",
            program.display()
        )),
        "{stderr}"
    );
    assert_in_order(
        &stdout,
        &[
            &format!(
                "warning: {}: {unreadable} abbreviations at .debug_abbrev+0x0 of the unit at \
                 .debug_info+0x0: ",
                library.display()
            ),
            "stopped at breakpoint 1",
            &format!(
                "symbols  {}\n  {unreadable} line program at .debug_line+0x0",
                program.display()
            ),
            &format!(
                "symbols  {}\n  {unreadable} abbreviations at .debug_abbrev+0x0",
                library.display()
            ),
        ],
    );

    let stripped = "build/test-programs/split/basic-build-id";
    let output = batch_output(&[stripped], &["info modules"]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert_success(output);
    assert_eq!(
        stderr,
        format!(
            "warning: {}: it has no debug information, so only its symbols describe its code: \
             source lines, variables, and types are unavailable\n",
            fixture(stripped)
                .canonicalize()
                .expect("the program")
                .display()
        )
    );
}

#[test]
fn jump_moves_the_thread_to_resume_elsewhere_in_its_function() {
    let line = |marker: &str| support::source_line("tests/fixtures/c/jump.c", marker);
    let (output, errors) = piped(
        &["build/test-programs/jump"],
        &[
            &format!("break jump.c:{}", line("jump: start")),
            "run",
            &format!("jump {}", line("jump: target")),
            "print status",
            "jump elsewhere",
            "set var $rax = 5",
            "print $rax",
            "jump +1",
            "continue",
        ],
    );
    assert_in_order(
        &output,
        &[
            "stopped at breakpoint 1 (hit 1) in checked",
            "stopped where the thread was moved to resume in checked at tests/fixtures/c/jump.c:17",
            " => 17 |     status += 100; // jump: target",
            "(volatile int) status = 0",
            "(u64) $rax = 5",
            "stopped where the thread was moved to resume in checked at tests/fixtures/c/jump.c:18",
            "inferior exited with status 0",
        ],
    );

    assert_in_order(
        &errors,
        &["error: stdin:5: elsewhere has no code in the function the thread is stopped in"],
    );
}

#[test]
fn continuing_after_a_jump_waits_for_exit_not_the_previous_stop() {
    let start = support::source_line("tests/fixtures/c/jump.c", "jump: start");
    let target = support::source_line("tests/fixtures/c/jump.c", "jump: target");
    let mut commands = vec![format!("break jump.c:{start}")];
    for _ in 0..64 {
        commands.extend([
            "run".to_owned(),
            format!("jump {target}"),
            "print status".to_owned(),
            "set var $rax = 5".to_owned(),
            "print $rax".to_owned(),
            "jump +1".to_owned(),
            "continue".to_owned(),
        ]);
    }

    let output = batch_with_settings(
        "[stop]\nshow = []\nhighlight-changes = false\n",
        &["build/test-programs/jump"],
        &commands.iter().map(String::as_str).collect::<Vec<_>>(),
    );
    assert_eq!(
        output.matches("inferior exited with status 0").count(),
        64,
        "{output}"
    );
    assert_eq!(
        output
            .matches("stopped where the thread was moved to resume")
            .count(),
        128,
        "{output}"
    );
    assert!(!output.contains("source unavailable"), "{output}");
}

#[test]
fn step_goes_into_one_call_of_the_line() {
    let line = |marker: &str| support::source_line("tests/fixtures/c/step-targets.c", marker);
    let next = format!(
        "stopped after source step in main at tests/fixtures/c/step-targets.c:{}",
        line("targets: recursive")
    );
    let (output, errors) = piped(
        &["build/test-programs/step-targets-gcc-o0"],
        &[
            &format!("break step-targets.c:{}", line("targets: calls")),
            "run",
            "info calls",
            "step add",
            "print a",
            "finish",
            "next",
            "info calls",
            "step strlen",
            "step nothing",
        ],
    );
    assert_in_order(
        &output,
        &[
            "stopped at breakpoint 1 (hit 1) in main",
            "calls on this line:",
            "  inc",
            "  twice",
            "  add",
            "stopped after source step in add at tests/fixtures/c/step-targets.c:15",
            "(int) a = 2",
            "returned (int) add = 4",
            "calls on this line:",
            "  (indirect)",
            "  strlen",
            &next,
        ],
    );

    assert_in_order(
        &errors,
        &["error: stdin:10: no call on this line calls nothing; `info calls` lists them"],
    );
}

#[test]
fn backtraces_show_the_functions_that_left_by_tail_calls() {
    let line = |marker: &str| support::source_line("tests/fixtures/c/tail-frames.c", marker);
    let (output, errors) = piped(
        &["build/test-programs/tail-frames-gcc-o2"],
        &[
            &format!("break tail-frames.c:{}", line("frames: leaf")),
            "run",
            "bt",
        ],
    );
    assert_in_order(
        &output,
        &[
            "stopped at breakpoint 1 (hit 1) in leaf",
            &format!(
                " in middle [tail call] at tests/fixtures/c/tail-frames.c:{}",
                line("frames: middle")
            ),
            &format!(
                " in top [tail call] at tests/fixtures/c/tail-frames.c:{}",
                line("frames: top")
            ),
            &format!(
                " in main at tests/fixtures/c/tail-frames.c:{}",
                line("frames: call top")
            ),
        ],
    );

    assert!(errors.is_empty(), "{errors}");
}

#[test]
fn sessions_cache_images_unless_told_not_to() {
    use std::os::unix::fs::PermissionsExt as _;

    let directory = support::ScratchDir::new("cli-image-cache");
    let entries = |cache: &std::path::Path| {
        std::fs::read_dir(cache).map_or(0, |entries| {
            entries
                .filter(|entry| {
                    entry
                        .as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .ends_with(".image")
                })
                .count()
        })
    };

    let session = |cache: &std::path::Path, arguments: &[&str]| {
        let mut all = vec!["debug", "--batch", "--eval", "break main"];
        all.extend_from_slice(arguments);
        all.push(BASIC);
        microscope_command()
            .env("MICROSCOPE_CACHE_DIR", cache)
            .args(&all)
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stdin(Stdio::null())
            .output()
            .expect("run microscope")
    };

    let off = directory.path().join("off");
    let stdout = assert_success(session(&off, &["--no-cache"]));
    assert!(stdout.contains("breakpoint 1"), "{stdout}");
    assert!(!off.exists(), "an uncached session makes no cache");

    let on = directory.path().join("on");
    assert_success(session(&on, &[]));
    assert_eq!(entries(&on), 1, "the program's image");
    let stdout = assert_success(session(&on, &[]));
    assert!(stdout.contains("breakpoint 1"), "{stdout}");
    assert_eq!(entries(&on), 1, "read again, not written again");

    let file = directory.path().join("file");
    std::fs::write(&file, b"").unwrap();
    let output = session(&file.join("images"), &[]);
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains("warning: cannot use the image cache"),
        "{stderr}"
    );
    assert!(assert_success(output).contains("breakpoint 1"));

    let unwritable = directory.path().join("unwritable");
    std::fs::create_dir(&unwritable).unwrap();
    std::fs::set_permissions(&unwritable, std::fs::Permissions::from_mode(0o500)).unwrap();
    let output = session(&unwritable, &[]);
    std::fs::set_permissions(&unwritable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        stderr.contains("basic's image was not kept in the image cache"),
        "{stderr}"
    );
    assert!(assert_success(output).contains("breakpoint 1"));
}

#[test]
fn a_recording_says_when_the_cache_cannot_keep_an_image() {
    use std::os::unix::fs::PermissionsExt as _;

    let scratch = support::ScratchDir::new("cli-cache-unwritable");
    let cache = scratch.path().join("images");
    std::fs::create_dir(&cache).unwrap();
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o500)).unwrap();
    let profile = scratch.path().join("basic.usprof");
    let recorded = microscope_command()
        .env("MICROSCOPE_CACHE_DIR", &cache)
        .args(["record", "-o"])
        .arg(&profile)
        .arg("--")
        .arg(fixture(BASIC))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record");
    std::fs::set_permissions(&cache, std::fs::Permissions::from_mode(0o700)).unwrap();
    let stderr = String::from_utf8_lossy(&recorded.stderr).into_owned();
    assert!(recorded.status.success(), "{stderr}");

    let note = format!(
        "4 images were not kept in the image cache in {}, so the next recording reads their \
         debug information again: Permission denied (os error 13). They are basic, ",
        cache.display()
    );
    assert!(stderr.contains(&note), "{note:?} in\n{stderr}");
    let report = assert_success(microscope(&["report", &profile.to_string_lossy()]));
    assert!(report.contains(&note), "{note:?} in\n{report}");
}

#[test]
fn timings_report_each_stop_and_request() {
    let directory = support::ScratchDir::new("cli-timings");
    let report = directory.path().join("timings.json");
    assert_success(
        microscope_command()
            .env("MICROSCOPE_TIMINGS", &report)
            .args(["debug", "--batch"])
            .args(["--eval", "break breakpoint_target"])
            .args(["--eval", "run", "--eval", "backtrace", BASIC])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .stdin(Stdio::null())
            .output()
            .expect("run microscope"),
    );
    let report: microscope::timings::Report =
        serde_json::from_slice(&std::fs::read(&report).unwrap()).unwrap();
    let phases = report
        .phases
        .iter()
        .map(|phase| phase.name.as_str())
        .collect::<std::collections::BTreeSet<_>>();
    for phase in ["load", "stop", "modules", "load_modules", "request"] {
        assert!(phases.contains(phase), "{phase} in {phases:?}");
    }
}

#[test]
fn a_session_profiles_its_program_while_it_runs() {
    let scratch = support::ScratchDir::new("cli-profile");
    let stopped = scratch.path().join("stopped.usprof");
    let ran = scratch.path().join("ran.usprof");
    let stdout = batch(
        &[
            "build/test-programs/profile-stacks-gcc-o0",
            "--",
            "20000000",
        ],
        &[
            "break leaf",
            "run",
            "profile start",
            &format!("profile save {}", stopped.display()),
            "delete 1",
            "continue",
            &format!("profile save {}", ran.display()),
            "profile stop",
        ],
    );
    assert!(stdout.contains("Profiling process "), "{stdout}");
    assert!(
        stdout.contains(&format!("Saved 0 samples to {}.", stopped.display())),
        "{stdout}"
    );
    let profiled = stdout
        .lines()
        .find_map(|line| line.strip_prefix("Profiled ")?.strip_suffix(" samples."))
        .and_then(|count| count.parse::<u64>().ok())
        .expect("a count of samples");
    assert!(profiled > 0, "{stdout}");
    let report = assert_success(microscope(&["report", &ran.to_string_lossy()]));
    assert!(report.contains("leaf"), "{report}");
}

#[test]
fn a_signal_saves_a_recordings_window_as_it_goes_on() {
    let scratch = support::ScratchDir::new("cli-window");
    let profile = scratch.path().join("phases.usprof");
    let mut recording = microscope_command()
        .args(["record", "--syscalls", "off", "--window", "0.1", "-o"])
        .arg(&profile)
        .arg("--")
        .arg(fixture("build/test-programs/profile-phases"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run microscope record");
    let mut lines = BufReader::new(recording.stderr.take().expect("stderr")).lines();
    let mut line = || lines.next().expect("a line").expect("read a line");
    assert!(line().contains("saves it"));

    let deadline = Instant::now() + Duration::from_secs(20);
    let mut signals = 0;
    loop {
        assert!(Instant::now() < deadline, "no window held the first phase");
        kill(Pid::from_raw(recording.id().cast_signed()), Signal::SIGUSR2).expect("signal");
        signals += 1;
        let window = scratch.path().join(format!("phases-{signals}.usprof"));
        assert!(line().ends_with(&window.display().to_string()));
        if every_function(&window).contains("first") {
            break;
        }
    }

    let mut stdin = recording.stdin.take().expect("stdin");
    stdin.write_all(b"x").expect("release the program");
    drop(stdin);
    assert!(recording.wait().expect("wait").success());
    let last = every_function(&profile);
    assert!(last.contains("second") && !last.contains("first"), "{last}");
}

fn every_function(profile: &Path) -> String {
    let profile = profile.to_string_lossy();
    assert_success(microscope(&[
        "report",
        "--tree",
        "--min-percent",
        "0",
        &profile,
    ]))
}

#[test]
fn a_continuous_recording_writes_segments_that_report_reads_as_one() {
    let scratch = support::ScratchDir::new("cli-continuous");
    let directory = scratch.path().join("segments");
    let mut recording = microscope_command()
        .args([
            "record",
            "--syscalls",
            "off",
            "--set",
            "record.segment=1h",
            "--set",
            "record.keep=1h",
            "--continuous",
        ])
        .arg(&directory)
        .arg("--")
        .arg(fixture("build/test-programs/profile-phases"))
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run microscope record");
    let mut lines = BufReader::new(recording.stderr.take().expect("stderr")).lines();
    let line = lines.next().expect("a line").expect("read a line");
    assert!(line.contains("writing a segment every 3600 s"), "{line}");
    let segments = || {
        std::fs::read_dir(&directory)
            .expect("the directory")
            .filter(|entry| {
                entry.as_ref().is_ok_and(|entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|extension| extension == "usprof")
                })
            })
            .count()
    };

    kill(Pid::from_raw(recording.id().cast_signed()), Signal::SIGUSR2).expect("signal");
    let deadline = Instant::now() + Duration::from_secs(20);
    while segments() == 0 {
        assert!(Instant::now() < deadline, "the signal wrote no segment");
        std::thread::yield_now();
    }

    let mut stdin = recording.stdin.take().expect("stdin");
    stdin.write_all(b"x").expect("release the program");
    drop(stdin);
    assert!(recording.wait().expect("wait").success());
    assert_eq!(segments(), 2);

    let report = assert_success(microscope(&[
        "report",
        "--tree",
        &directory.to_string_lossy(),
    ]));
    assert!(report.contains("second"), "{report}");
}

#[test]
fn instrumentation_switches_itself_off_once_its_recorder_dies() {
    let scratch = support::ScratchDir::new("cli-probes-quiet");
    let mut program = support::ExternalProcess::spawn_command(
        Command::new(fixture("build/test-programs/probes")).arg("quiet"),
    );
    let pid = program.process_id().get().to_string();
    let mut recorder = microscope_command()
        .args(["record", "--attach", &pid])
        .args(["--set", "record.probe-timeout=200ms", "-o"])
        .arg(scratch.path().join("quiet.usprof"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("run microscope record");
    let mut lines = BufReader::new(program.take_stdout()).lines();
    let mut line = || lines.next().and_then(Result::ok);
    assert_eq!(line().as_deref(), Some("listening"));
    recorder.kill().expect("kill microscope");
    recorder.wait().expect("reap microscope");
    assert_eq!(line().as_deref(), Some("quiet"));
    assert!(program.wait().success());
}

#[test]
fn function_recording_counts_calls_without_capturing_every_stack() {
    let scratch = support::ScratchDir::new("cli-function-count");
    let path = scratch.path().join("calls.usprof");
    let recorded = microscope_command()
        .args(["record", "--function", "hot", "-o"])
        .arg(&path)
        .arg("--")
        .arg(fixture("build/test-programs/profile-calls"))
        .arg("2000000")
        .output()
        .expect("record calls");
    assert!(recorded.status.success(), "{recorded:?}");
    let profile = microscope::profiler::Profile::read(&path).unwrap().profile;
    assert_eq!(profile.counted(), 2_000_000);
    let report = assert_success(microscope(&["report", &path.to_string_lossy()]));
    assert!(report.contains("2000000 executions,"), "{report}");
    assert!(report.contains("with stacks ("), "{report}");
    assert!(report.contains("Stacks are sampled"), "{report}");
    assert!(profile.samples() > 0 && profile.samples() < 4000);
    let stderr = String::from_utf8_lossy(&recorded.stderr);
    let lost = profile.lost_samples();
    let said = format!(
        "the kernel dropped {lost} of {} calls",
        profile.samples() as u64 + lost
    );
    assert_eq!(stderr.contains(&said), lost > 0, "{stderr}");
    assert_eq!(stderr.contains("kernel dropped"), lost > 0, "{stderr}");
}

#[test]
fn stack_copies_reach_past_large_frames_or_say_how_far_to_copy() {
    let scratch = support::ScratchDir::new("cli-stack-copy");
    let tree = |name: &str, options: &[&str]| {
        let profile = scratch.path().join(name);
        let recorded = microscope_command()
            .arg("record")
            .args(options)
            .arg("-o")
            .arg(&profile)
            .arg("--")
            .arg(fixture("build/test-programs/profile-bigframe"))
            .output()
            .expect("run microscope record");
        assert!(recorded.status.success(), "{recorded:?}");
        assert_success(microscope(&[
            "report",
            "--tree",
            &profile.to_string_lossy(),
        ]))
    };

    let has_start = |text: &str| {
        text.lines().any(|line| {
            line.ends_with("%  _start") || line.ends_with("%  _start [profile-bigframe]")
        })
    };
    let complete = tree("default.usprof", &[]);
    assert!(has_start(&complete), "{complete}");
    assert!(!complete.contains("stack copy exhausted"), "{complete}");

    let production = tree("prod.usprof", &["--preset", "prod", "--rate", "999"]);
    assert!(has_start(&production), "{production}");
    assert!(!production.contains("stack copy exhausted"), "{production}");

    let short = tree("short.usprof", &["--set", "record.stack-bytes=4096"]);
    assert!(short.contains("[stack copy exhausted]"), "{short}");
    assert!(
        short.lines().any(|line| line.ends_with(
            "ran out of copied stack (4096 bytes); record with --set record.stack-bytes=8192 (or \
             build with frame pointers, e.g. -C force-frame-pointers=yes / \
             -fno-omit-frame-pointer) to see their outermost frames."
        )),
        "{short}"
    );
}

fn snapshotted_python_report(
    scratch: &support::ScratchDir,
    name: &str,
    options: &microscope::profiler::RecordOptions,
    source: &str,
    mut ready: impl FnMut(&microscope::profiler::Profile) -> bool,
) -> String {
    let python = PathBuf::from(
        std::env::var_os("MICROSCOPE_CPYTHON").expect("MICROSCOPE_CPYTHON names the interpreters"),
    )
    .join("3.14/python");
    let mut command = Command::new(python);
    command
        .args(["-c", source])
        .env("PYTHONPATH", fixture("sdk/python"))
        .env(
            "MICROSCOPE_PROBES_LIBRARY",
            fixture("build/test-programs/libmicroscope_probes_c.so"),
        );
    let recording = support::released::record_released(
        command,
        options,
        support::released::when(|profile| profile.task_snapshots().0 >= 2 && ready(profile)),
    );
    assert!(recording.status.success(), "{}", recording.status);
    support::assert_probes_read(&recording.profile);

    let profile = scratch.path().join(name);
    recording
        .profile
        .write(&profile)
        .expect("write the profile");
    assert_success(microscope(&["report", &profile.to_string_lossy()]))
}

#[test]
fn snapshots_of_threads_alone_count_no_samples_that_ran_a_task() {
    let scratch = support::ScratchDir::new("cli-thread-snapshots");
    let every = Duration::from_millis(50);

    let threads = snapshotted_python_report(
        &scratch,
        "threads.usprof",
        &Snapshotting::Stopped(every).options(),
        "import sys, time\nsys.stdin.readline()\n\
         end = time.process_time() + 0.5\nwhile time.process_time() < end: pass\n",
        |_| true,
    );
    assert!(
        threads.contains(" held the program stopped for "),
        "{threads}"
    );
    assert!(!threads.contains("ran a task"), "{threads}");

    let tasks = snapshotted_python_report(
        &scratch,
        "tasks.usprof",
        &Snapshotting::Stopped(every).options(),
        "import asyncio, sys, time\n\
         async def spin():\n    end = time.process_time() + 0.5\n    \
         while time.process_time() < end: await asyncio.sleep(0)\n\
         async def main():\n    await asyncio.to_thread(sys.stdin.readline)\n    \
         await asyncio.gather(spin(), spin())\nasyncio.run(main())\n",
        |profile| {
            profile
                .tasks()
                .iter()
                .any(|task| task.noun != microscope::profiler::THREAD)
        },
    );
    assert!(
        tasks
            .lines()
            .any(|line| line.ends_with("ran a task the snapshots either side of them agree on.")),
        "{tasks}"
    );
}

#[test]
fn runtime_labels_stay_out_of_the_programs_zones() {
    let scratch = support::ScratchDir::new("cli-runtime-labels");
    let program = "import sys, time, microscope\nwork = microscope.zone('work')\n\
        sys.stdin.readline()\n\
        with work:\n    end = time.monotonic() + 0.5\n    \
        while time.monotonic() < end: pass\n";
    let report = snapshotted_python_report(
        &scratch,
        "labels.usprof",
        &Snapshotting::Stopped(Duration::from_millis(50)).options(),
        program,
        support::released::probes_read,
    );

    let lines: Vec<&str> = report.lines().collect();
    let header = lines
        .iter()
        .position(|line| line.starts_with("Instrumentation: "))
        .unwrap_or_else(|| panic!("no instrumentation in {report}"));
    assert!(
        lines[header].ends_with("in 1 zone from 1 site."),
        "{report}"
    );
    let table: Vec<&str> = lines[header + 1..]
        .iter()
        .take_while(|line| !line.is_empty())
        .copied()
        .collect();
    assert!(
        table.last().is_some_and(|row| row.ends_with("  work")),
        "{report}"
    );
    assert!(!table.iter().any(|row| row.contains("gil")), "{report}");

    let labels = lines
        .iter()
        .position(|line| line.starts_with("Runtime labels by thread: "))
        .unwrap_or_else(|| panic!("no runtime labels in {report}"));
    assert!(lines[labels + 2].contains(" gil=held "), "{report}");
}

#[test]
fn report_folds_inlined_functions_into_their_callers() {
    let scratch = support::ScratchDir::new("cli-fold-inlines");
    let profile = scratch.path().join("inline.usprof");
    let recorded = microscope_command()
        .args(["record", "-o"])
        .arg(&profile)
        .arg("--")
        .arg(fixture("build/test-programs/profile-inline"))
        .output()
        .expect("run microscope record");
    assert!(recorded.status.success(), "{recorded:?}");
    let profile = profile.to_string_lossy();
    let row = |report: &str, name: &str| {
        report
            .lines()
            .find(|line| line.split_whitespace().last() == Some(name))
            .map(str::to_owned)
    };

    let split = assert_success(microscope(&["report", &profile]));
    assert!(row(&split, "step").is_some(), "{split}");

    let folded = assert_success(microscope(&["report", "--fold-inlines", &profile]));
    assert!(row(&folded, "step").is_none(), "{folded}");
    let costs = row(&folded, "scan").map(|row| {
        let columns: Vec<_> = row.split_whitespace().collect();
        (columns[0].to_owned(), columns[1].to_owned())
    });
    assert!(costs.is_some_and(|(own, total)| own == total), "{folded}");
    for options in [&["--tree"][..], &["--focus", "scan"]] {
        let report = assert_success(microscope(
            &[&["report", "--fold-inlines"][..], options, &[&profile]].concat(),
        ));
        assert!(row(&report, "scan").is_some(), "{report}");
        assert!(row(&report, "step").is_none(), "{report}");
    }
    assert_failure(
        &microscope(&["report", "--fold-inlines", "--lines", &profile]),
        "cannot be used with",
    );
    assert_failure(
        &microscope(&["report", "--fold-inlines", "--focus", "step", &profile]),
        "step is only ever inlined, so --fold-inlines folds it into its callers",
    );
}

#[test]
fn report_inverts_the_call_tree_into_callers() {
    let scratch = support::ScratchDir::new("cli-report-invert");
    let profile = scratch.path().join("spin.usprof");
    let at = |function| (function, "spin.c", 1);
    microscope::profiler::Profile::of_stacks(
        "nanoseconds",
        &[
            (&[at("_start"), at("main"), at("a"), at("leaf")], 30),
            (&[at("_start"), at("main"), at("b"), at("leaf")], 10),
            (&[at("_start"), at("main"), at("setup")], 10),
        ],
    )
    .write(&profile)
    .expect("write the profile");
    let profile = profile.to_string_lossy();

    let callers = assert_success(microscope(&["report", "--invert", "--tree", &profile]));
    assert_in_order(
        &callers,
        &[
            " 80.00%  leaf",
            " 60.00%    a",
            " 60.00%      main",
            " 60.00%        _start",
            " 20.00%    b",
            " 20.00%  setup",
        ],
    );

    let focused = assert_success(microscope(&[
        "report", "--focus", "leaf", "--invert", "--tree", &profile,
    ]));
    let rows: Vec<(usize, &str)> = focused
        .lines()
        .skip_while(|line| !line.ends_with("function"))
        .skip(1)
        .filter_map(|line| {
            let name = line.split_whitespace().last()?;
            Some((line.len() - name.len(), name))
        })
        .collect();
    let outermost = rows.iter().map(|(start, _)| *start).min().unwrap_or(0);
    let depths: Vec<_> = rows
        .iter()
        .map(|&(start, name)| ((start - outermost) / 2, name))
        .collect();
    assert_eq!(
        depths,
        [
            (0, "leaf"),
            (1, "a"),
            (2, "main"),
            (3, "_start"),
            (1, "b"),
            (2, "main"),
            (3, "_start"),
        ],
        "{focused}"
    );

    assert_failure(&microscope(&["report", "--invert", &profile]), "--tree");
}

#[test]
fn report_says_off_cpu_time_is_summed_over_threads() {
    let scratch = support::ScratchDir::new("cli-offcpu");
    let profile = scratch.path().join("offcpu.usprof");
    let recorded = microscope_command()
        .args(["record", "-o"])
        .arg(&profile)
        .arg("--")
        .arg(fixture("build/test-programs/profile-offcpu"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record");
    assert!(
        recorded.status.success(),
        "{}",
        String::from_utf8_lossy(&recorded.stderr)
    );

    let report = assert_success(microscope(&["report", &profile.to_string_lossy()]));
    let line = report
        .lines()
        .find(|line| line.contains("off their CPUs"))
        .unwrap_or_else(|| panic!("no off-CPU line in\n{report}"));
    let threads: u32 = line
        .split(' ')
        .next()
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| panic!("{line:?} begins with no thread count"));
    assert_eq!(threads, 4, "{line}");
    assert!(line.contains(" threads were off their CPUs for "), "{line}");
    assert!(line.contains(" between them: "), "{line}");
    assert!(line.contains(" preempted; longest: "), "{line}");
}

#[test]
fn report_lists_processes_and_selects_them() {
    let scratch = support::ScratchDir::new("cli-processes");
    let profile = scratch.path().join("two.usprof");

    let directory = scratch.path().join("d".repeat(100));
    fs::create_dir(&directory).expect("make the long directory");
    let program = directory.join("profile-vdso");
    fs::copy(fixture("build/test-programs/profile-vdso"), &program).expect("copy the program");
    let program = program.to_string_lossy();
    let script = format!("{program} 30000000 & {program} 30000001; wait");
    let recorded = microscope_command()
        .args(["record", "--off-cpu", "off", "-o"])
        .arg(&profile)
        .args(["--", "sh", "-c", &script])
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record");
    assert!(
        recorded.status.success(),
        "{}",
        String::from_utf8_lossy(&recorded.stderr)
    );
    let path = profile.to_string_lossy();

    let report = assert_success(microscope(&["report", &path]));
    let header = report
        .lines()
        .position(|line| line == "Processes:")
        .unwrap_or_else(|| panic!("no process table in\n{report}"));
    let rows: Vec<(u32, &str)> = report
        .lines()
        .skip(header + 2)
        .take_while(|line| !line.is_empty())
        .map(|row| {
            let pid = row
                .split_whitespace()
                .next()
                .and_then(|pid| pid.parse().ok())
                .unwrap_or_else(|| panic!("{row:?} begins with no pid"));
            (pid, row)
        })
        .collect();
    let pid_of = |argument: &str| {
        rows.iter()
            .find(|(_, row)| row.ends_with(&format!("  …/profile-vdso {argument}")))
            .map_or_else(
                || panic!("no process {argument} in\n{report}"),
                |(pid, _)| *pid,
            )
    };
    let (first, second) = (pid_of("30000000"), pid_of("30000001"));

    let selected = |flag: &str, value: &str| {
        let report = assert_success(microscope(&["report", &path, flag, value]));
        let line = report
            .lines()
            .find(|line| line.starts_with("Selected: "))
            .unwrap_or_else(|| panic!("{flag} {value} selected nothing:\n{report}"))
            .to_owned();
        assert!(report.contains("read_clock"), "{report}");
        line
    };
    let seconds = |line: &str| -> f64 {
        line["Selected: ".len()..]
            .split(" s")
            .next()
            .and_then(|seconds| seconds.parse().ok())
            .unwrap_or_else(|| panic!("{line:?}"))
    };

    let by_pid = selected("--pid", &first.to_string());
    let one = seconds(&by_pid);
    let both = seconds(&selected("--command", "/profile-vdso 3000000"));
    assert!(0.0 < one && one < both, "{one} of {both}");
    assert_eq!(selected("--tid", &first.to_string()), by_pid);
    let other = seconds(&selected("--command", "profile-vdso 30000001"));
    assert!(
        (one + other - both).abs() < 0.0015,
        "{one} + {other} of {both}"
    );
    assert_ne!(first, second);

    let none = microscope(&["report", &path, "--command", "no such program"]);
    assert!(!none.status.success());
    assert!(
        String::from_utf8_lossy(&none.stderr)
            .contains("no process's command line or recorded name contains"),
        "{}",
        String::from_utf8_lossy(&none.stderr)
    );
}

#[test]
fn record_writes_a_profile_that_report_summarizes() {
    let scratch = support::ScratchDir::new("cli-record");
    let profile = scratch.path().join("leaf.usprof");
    let program = fixture("build/test-programs/profile-stacks-gcc-o0");
    let recorded = microscope_command()
        .args([
            "record",
            "--function",
            "leaf",
            "--period",
            "1",
            "--set",
            "record.stack-bytes=512",
            "-o",
        ])
        .arg(&profile)
        .arg("--")
        .arg(&program)
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record");
    assert!(
        recorded.status.success(),
        "{}",
        String::from_utf8_lossy(&recorded.stderr)
    );
    let kept = support::profile::accounted(
        &microscope::profiler::Profile::read(&profile)
            .expect("read the profile")
            .profile,
        6,
    );
    let count = |count: usize| u32::try_from(count).expect("six at most");
    let on_main = count(
        kept.iter()
            .filter(|stack| stack.functions.iter().any(|name| name == "descend"))
            .count(),
    );
    let (on_worker, kept) = (count(kept.len()) - on_main, count(kept.len()));
    assert!(
        String::from_utf8_lossy(&recorded.stderr).contains(&format!("recorded {kept} samples"))
    );

    let top = assert_success(microscope(&["report", &profile.to_string_lossy()]));
    let share = |count: u32| f64::from(count) * 100.0 / f64::from(kept);
    let mut lines = vec![format!(
        "6 executions, {kept} with stacks ({:.1}%)",
        f64::from(kept) * 100.0 / 6.0
    )];
    if kept > 0 {
        lines.extend(
            [
                "    own   total  function",
                "100.00% 100.00%  leaf",
                "  0.00% 100.00%  middle",
                "  0.00% 100.00%  outer",
            ]
            .map(str::to_owned),
        );
    }
    assert_in_order(&top, &lines.iter().map(String::as_str).collect::<Vec<_>>());
    let tree = assert_success(microscope(&[
        "report",
        "--tree",
        &profile.to_string_lossy(),
    ]));
    let (main, worker) = (share(on_main), share(on_worker));
    let mut lines = Vec::new();
    if on_main > 0 {
        lines.extend([
            format!("{main:6.2}%   0.00%  _start"),
            format!("{main:6.2}%   0.00%                  descend"),
            format!("{main:6.2}% {main:6.2}%                        leaf"),
        ]);
    }
    if on_worker > 0 {
        lines.extend([
            format!("{worker:6.2}%   0.00%  __GI___clone3"),
            format!("{worker:6.2}% {worker:6.2}%            leaf"),
        ]);
    }
    for line in lines {
        assert!(
            tree.lines().any(|candidate| candidate == line),
            "{line:?} in\n{tree}"
        );
    }

    let profile = profile.to_string_lossy();
    let elsewhere = scratch.path().join("elsewhere.usprof");
    microscope::profiler::Profile::of_stacks("executions", &[(&[("leaf", "leaf.c", 1)], 1)])
        .write(&elsewhere)
        .expect("write the other build's profile");
    let renamed = "not recorded by the same build of microscope";
    let same = assert_success(microscope(&["report", &profile, "--base", &profile]));
    assert!(!same.contains(renamed), "{same}");
    let other = assert_success(microscope(&[
        "report",
        &profile,
        "--base",
        &elsewhere.to_string_lossy(),
    ]));
    assert!(other.contains(renamed), "{other}");
}

#[test]
fn catch_syscall_stops_where_strace_would_print_and_reads_the_call() {
    let stdout = batch(
        &["build/test-programs/catch-gcc-o0"],
        &[
            "catch syscall write if $arg0 == 1",
            "run",
            "print $arg0",
            "continue",
            "print $ret",
            "info catchpoints",
            "delete c1",
            "info catch",
            "continue",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "catchpoint c1: write at entry and exit, if $arg0 == 1",
            r#"stopped at catchpoint c1 as the call began: write(1, "to stdout\n", 10)"#,
            "(integer) $arg0 = 1",
            r#"stopped at catchpoint c1 as the call returned: write(1, "to stdout\n", 10) = 10"#,
            "(integer) $ret = 10",
            "c1: write at entry and exit, if $arg0 == 1, 4 hits",
            "deleted catchpoint c1",
            "no catchpoints",
            "inferior exited with status 0",
        ],
    );
}

#[test]
fn a_run_that_misses_events_still_stops() {
    let output = microscope_command()
        .args([
            "debug",
            "--batch",
            "--eval",
            "break main",
            "--eval",
            "run",
            BASIC,
        ])
        .env("MICROSCOPE_EVENT_CAPACITY", "2")
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stdout = assert_success(output);
    assert!(stdout.contains("stopped at breakpoint 1"), "{stdout}");
}

fn script(path: &std::path::Path, line: &str) {
    use std::os::unix::fs::PermissionsExt as _;

    fs::write(path, format!("{line}\n")).expect("write a script");
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).expect("make it executable");
}

#[test]
fn scripts_run_their_interpreters_and_stop_in_the_program_they_reach() {
    let scratch = support::ScratchDir::new("scripts");
    let target = fixture("build/test-programs/exec-target");
    let env = which("env");

    let direct = scratch.path().join("direct");
    script(&direct, &format!("#!{}", target.display()));
    let through_env = scratch.path().join("through-env");
    script(
        &through_env,
        &format!("#!{} {}", env.display(), target.display()),
    );
    let nested = scratch.path().join("nested");
    script(&nested, &format!("#! \t{}", direct.display()));

    for program in [&direct, &through_env, &nested] {
        let untraced = Command::new(program)
            .arg("last word")
            .output()
            .expect("run the script");
        let printed = String::from_utf8_lossy(&untraced.stdout).into_owned();
        assert!(printed.ends_with("last word\n"), "{printed}");
        let status = untraced.status.code().expect("an exit code");

        let shown = program.display().to_string();
        let output = batch(
            &[&shown, "--", "last word"],
            &["break target_work", "run", "print argc", "continue"],
        );
        assert_in_order(
            &output,
            &[
                "stopped at breakpoint 1 (hit 1) in target_work",
                &format!("= {}", status - 40),
                &printed,
                &format!("inferior exited with status {status}\n"),
            ],
        );
    }

    let missing = scratch.path().join("missing");
    script(&missing, "#!/nonexistent/node --flag");
    let shown = missing.display().to_string();
    assert_failure(
        &batch_output(&[&shown], &["run"]),
        &format!("{shown} names the interpreter /nonexistent/node, which does not exist"),
    );
}

fn which(name: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| panic!("no {name} on PATH"))
}

#[test]
fn fork_children_join_the_session_and_each_stops_where_it_hits() {
    let stdout = batch(
        &[
            "build/test-programs/process-tree",
            "--",
            "2",
            "direct",
            "serial",
        ],
        &[
            "break child_work",
            "run",
            "processes",
            "process 1",
            "backtrace",
            "continue",
            "continue",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "breakpoint 1 set at child_work",
            "[2] process ",
            " (process-tree 2 direct serial) joined, started by [1]",
            "in [2] process ",
            "stopped at breakpoint 1 (hit 1) in child_work",
            "  [1] process ",
            "* [2] process ",
            "stopped at breakpoint 1 (hit 1)",
            "selected [1]",
            " in wait4",
            "[2] exited with status 0",
            "[3] process ",
            "joined, started by [1]",
            "in [3] process ",
            "stopped at breakpoint 1 (hit 1) in child_work",
            "[3] exited with status 0",
            "inferior exited with status 0",
        ],
    );
    assert!(!stdout.contains("[1] exited"), "{stdout}");
}

#[test]
fn follow_none_leaves_fork_children_to_run_on_their_own() {
    let stdout = batch(
        &[
            "--follow",
            "none",
            "build/test-programs/process-tree",
            "--",
            "2",
            "direct",
        ],
        &["break child_work", "run"],
    );
    assert_eq!(
        stdout.matches(", which runs without microscope").count(),
        2,
        "{stdout}"
    );
    assert!(!stdout.contains("joined"), "{stdout}");
    assert!(!stdout.contains("stopped at breakpoint"), "{stdout}");
    assert!(stdout.contains("inferior exited with status 0"), "{stdout}");
}

#[test]
fn a_members_stop_says_a_temporary_was_deleted_only_when_it_was() {
    let arguments = ["build/test-programs/process-tree", "--", "1", "direct"];

    let kept = batch(
        &arguments,
        &[
            "break main",
            "break child_work",
            "delete 1",
            "run",
            "info breakpoints",
        ],
    );
    assert!(
        kept.contains("stopped at breakpoint 2 (hit 1) in child_work"),
        "{kept}"
    );
    assert!(!kept.contains("deleted temporary"), "{kept}");

    let deleted = batch(
        &arguments,
        &["break main", "tbreak child_work", "delete 1", "run"],
    );
    assert_in_order(
        &deleted,
        &[
            "stopped at breakpoint 2 (hit 1) in child_work",
            "deleted temporary breakpoint 2\n",
        ],
    );
}

#[test]
fn a_detached_member_runs_on_alone() {
    let stdout = batch(
        &["build/test-programs/process-tree", "--", "1", "direct"],
        &[
            "break child_work",
            "run",
            "detach process 2",
            "processes",
            "continue",
        ],
    );
    assert_in_order(
        &stdout,
        &[
            "in [2] process ",
            "stopped at breakpoint 1 (hit 1) in child_work",
            "detached [2]",
            "* [1] process ",
            "  [2] process ",
            "  detached",
            "inferior exited with status 0",
        ],
    );
}

#[test]
fn a_program_that_executes_another_is_followed_into_it() {
    let (stdout, stderr) = piped(
        &["build/test-programs/exec-other"],
        &[
            "break befor_exec",
            "break target_work",
            "run",
            "continue",
            "catch exec",
            "run",
            "continue",
        ],
    );
    assert!(
        stderr.contains("no function named 'befor_exec' was found; did you mean 'before_exec'?"),
        "{stderr}"
    );
    assert_in_order(
        &stdout,
        &[
            "breakpoint 1 ",
            "(pending: nothing loaded has it, and the program may execute one that does)",
            " executed ",
            "exec-target",
            "stopped at breakpoint 1 (hit 1) in target_work",
            "inferior exited with status 42",
            "the inferior stops each time it executes a program",
            "stopped as the inferior executed a program",
            "stopped at breakpoint 1 (hit 1) in target_work",
        ],
    );
}

#[test]
fn print_shows_a_javascript_value_as_node_writes_it() {
    let stdout = batch(
        &["--core", "build/test-programs/node-stacks-26.core"],
        &["frame 7", "print betaInner", "print/l betaInner"],
    );
    let properties: Vec<String> = (1..=31).map(|i| format!("property{i}: {i}")).collect();
    assert_in_order(
        &stdout,
        &[
            "in tally at tests/fixtures/node/stacks.js",
            &format!(
                "(Function) betaInner = [Function: betaInnermost] {{\n  {}\n}}\n",
                properties.join(",\n  ")
            ),
            &format!(
                "(Function) betaInner = {{ [Function: betaInnermost] {} }}\n",
                properties.join(", ")
            ),
        ],
    );
}

#[test]
fn a_node_cores_tasks_show_each_callback_and_pool_job() {
    let node = std::path::Path::new(&std::env::var("MICROSCOPE_NODE").expect("MICROSCOPE_NODE"))
        .join("26/node");
    let node = node.to_str().expect("a UTF-8 path");
    let stdout = batch(
        &["--core", "build/test-programs/node-tasks-26.core", node],
        &["tasks", "tasks -g", "handles", "handle SIGUSR2 nostop"],
    );
    assert_in_order(
        &stdout,
        &[
            "  [2] timeout 30000 ms — callback sessionTimeout at tests/fixtures/node/tasks.js:78 {type: Timeout}\n",
            "  [4] timeout 60000 ms, unref'd — callback idleTimer at tests/fixtures/node/tasks.js:80 {type: Timeout}\n",
            "  [5] fs open build/test-programs/node-tasks.fifo — pending — callback configOpened at tests/fixtures/node/tasks.js:83 {type: FSREQCALLBACK, class: \"node::fs::FSReqCallback\"}\n",
            "  [27] TCP server — listening — callback onconnection at node:net:",
            " — thread-pool job (thread ",
            "1 handle in callback sessionTimeout at tests/fixtures/node/tasks.js:78: 2\n",
            " handles in <no callback>: 7, 9,",
            "\n  [2] timeout 30000 ms — callback sessionTimeout at ",
            "\nSIGUSR2   no    yes    yes\n",
        ],
    );
}

#[test]
fn tasks_read_no_stack_of_a_stackless_task() {
    let scratch = support::ScratchDir::new("stackless-backtraces");
    let recording = scratch.path().join("recording.log");
    let node = std::path::Path::new(&std::env::var("MICROSCOPE_NODE").expect("MICROSCOPE_NODE"))
        .join("26/node");
    let output = microscope_command()
        .env("MICROSCOPE_FLIGHT_RECORDING", &recording)
        .args([
            "debug", "--batch", "--eval", "tasks", "--eval", "tasks -t", "--core",
        ])
        .arg(fixture("build/test-programs/node-tasks-26.core"))
        .arg(node)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope");
    let stdout = assert_success(output);
    let jobs = stdout
        .lines()
        .filter(|line| line.contains(" — thread-pool job (thread "))
        .count();
    assert_eq!(jobs, 4, "two jobs, listed twice:\n{stdout}");
    let contents = fs::read_to_string(&recording).expect("the recording");
    let backtraces = contents
        .lines()
        .filter(|line| line.contains("request backtrace"))
        .count();
    assert_eq!(backtraces, jobs, "{contents}");
    assert!(
        stdout.contains(
            "are unavailable: it has no frames because it does not run until its runtime calls its callback\n"
        ),
        "{stdout}"
    );
}

#[test]
fn static_inspection_and_inlined_disassembly_work_without_run() {
    let stacks = fixture("build/test-programs/profile-stacks-gcc-o0");
    let stacks = stacks.to_string_lossy();
    let static_disas = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &stacks,
        "-e",
        "address leaf",
        "-e",
        "disassemble leaf",
    ]));
    assert!(static_disas.contains("leaf: 0x"), "{static_disas}");
    assert!(
        static_disas.contains("function leaf in profile-stacks-gcc-o0:"),
        "{static_disas}"
    );
    assert!(static_disas.contains("profile-stacks.c:"), "{static_disas}");

    let types = fixture("build/test-programs/function-types-gcc-o0");
    let types = types.to_string_lossy();
    let static_types = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &types,
        "-e",
        "ptype struct callbacks",
        "-e",
        "whatis callbacks",
    ]));
    assert!(
        static_types.contains("struct callbacks {"),
        "{static_types}"
    );
    assert!(static_types.contains("on_event"), "{static_types}");
    assert!(static_types.contains("type = callbacks"), "{static_types}");

    let inline = fixture("build/test-programs/inline-gcc-o2");
    let inline = inline.to_string_lossy();
    let static_inlined = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &inline,
        "-e",
        "disassemble branchy",
    ]));
    assert!(
        static_inlined.contains("function branchy (inlined into caller) in inline-gcc-o2:"),
        "{static_inlined}"
    );

    let live_inlined = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &inline,
        "-e",
        "tbreak main",
        "-e",
        "run",
        "-e",
        "disassemble branchy",
    ]));
    assert!(
        live_inlined.contains("function branchy (inlined into caller) in inline-gcc-o2:"),
        "{live_inlined}"
    );
}

#[test]
fn double_dash_accepts_executable_and_arguments() {
    let program = fixture("build/test-programs/profile-stacks-gcc-o0");
    let program = program.to_string_lossy();
    let output = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-e",
        "tbreak main",
        "-e",
        "run",
        "-e",
        "print argc",
        "--",
        &program,
        "123",
    ]));
    assert!(output.contains("= 2"), "{output}");
}

#[test]
fn ptype_layout_star_address_breakpoints_and_filtered_registers() {
    // 7A: ptype/o and ptype /o show byte offsets, sizes, padding holes, and total size.
    let vars = fixture("build/test-programs/expressions-c-gcc-o0-pie");
    let vars = vars.to_string_lossy();
    let layout = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &vars,
        "-e",
        "ptype/o struct inner",
        "-e",
        "ptype /o struct inner",
    ]));
    assert!(layout.contains("/* 0x00 (2) */ short int s;"), "{layout}");
    assert!(layout.contains("/* 0x02 (6) */  /* padding */"), "{layout}");
    assert!(
        layout.contains("/* 0x08 (8) */ long long int ll;"),
        "{layout}"
    );
    assert!(layout.contains("/* total size: 16 */"), "{layout}");

    // 7B & 7C: tbreak *0xADDR and registers <name...> / groups.
    let stacks = fixture("build/test-programs/profile-stacks-gcc-o0");
    let stacks = stacks.to_string_lossy();
    let addr_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &stacks,
        "-e",
        "tbreak main",
        "-e",
        "run",
        "-e",
        "address leaf",
    ]));
    let leaf_addr = addr_out
        .lines()
        .find_map(|line| line.strip_prefix("leaf: "))
        .expect("leaf address")
        .trim();

    let star_and_regs = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &stacks,
        "-e",
        "tbreak main",
        "-e",
        "run",
        "-e",
        &format!("tbreak *{leaf_addr}"),
        "-e",
        "registers rax rdx",
        "-e",
        "registers gp",
        "-e",
        "registers all",
    ]));
    assert!(
        star_and_regs.contains("temporary breakpoint 2 set at leaf"),
        "{star_and_regs}"
    );
    let reg_count = star_and_regs
        .lines()
        .filter(|line| line.starts_with("rax ") || line.starts_with("rdx "))
        .count();
    assert!(reg_count >= 2, "{star_and_regs}");
    assert!(star_and_regs.contains("rip "), "{star_and_regs}");
}

fn compile_rust_fixture(
    scratch: &support::ScratchDir,
    name: &str,
    source: &str,
    extra_args: &[&str],
) -> PathBuf {
    let src = scratch.path().join(format!("{name}.rs"));
    let bin = scratch.path().join(name);
    fs::write(&src, source).expect("write rust fixture source");
    let output = Command::new("rustc")
        .args(["-C", "opt-level=0", "-C", "debuginfo=2"])
        .args(extra_args)
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .expect("run rustc");
    assert!(
        output.status.success(),
        "rustc failed for {name}:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    bin
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "builds a Rust and a C fixture and checks each breakpoint form on both"
)]
fn function_breakpoints_skip_prologue_for_qualified_rust_and_c_functions() {
    let scratch = support::ScratchDir::new("cli-prologue-skip");
    let bin = compile_rust_fixture(
        &scratch,
        "repro_prologue",
        r"
#[inline(never)]
fn check(cond: bool, code: i32) -> Result<(), i32> {
    if cond { Ok(()) } else { Err(code) }
}

#[inline(never)]
fn non_leaf(cond: bool, code: i32) -> Result<(), i32> {
    let res = check(cond, code);
    std::hint::black_box(res)
}

fn main() {
    let _ = non_leaf(std::hint::black_box(true), 1);
    let _ = non_leaf(std::hint::black_box(false), 42);
}
",
        &[],
    );
    let bin = bin.to_string_lossy();

    // Unconditional qualified breakpoint on leaf (red-zone) function sees initialized args.
    let leaf = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &bin,
        "-e",
        "b repro_prologue::check",
        "-e",
        "run",
        "-e",
        "p cond",
        "-e",
        "p code",
    ]));
    assert!(leaf.contains("(bool) cond = true"), "{leaf}");
    assert!(leaf.contains("(i32) code = 1"), "{leaf}");

    // Conditional breakpoint on leaf function skips check(true, 1) and stops on check(false, 42).
    let cond_leaf = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &bin,
        "-e",
        "b repro_prologue::check if !cond",
        "-e",
        "run",
        "-e",
        "p cond",
        "-e",
        "p code",
    ]));
    assert!(!cond_leaf.contains("could not be evaluated"), "{cond_leaf}");
    assert!(cond_leaf.contains("(bool) cond = false"), "{cond_leaf}");
    assert!(cond_leaf.contains("(i32) code = 42"), "{cond_leaf}");

    // Non-leaf function with stack allocation also skips prologue.
    let non_leaf = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &bin,
        "-e",
        "b repro_prologue::non_leaf if !cond",
        "-e",
        "run",
        "-e",
        "p cond",
        "-e",
        "p code",
    ]));
    assert!(non_leaf.contains("(bool) cond = false"), "{non_leaf}");
    assert!(non_leaf.contains("(i32) code = 42"), "{non_leaf}");

    // rbreak on qualified name also skips prologue.
    let rbreak_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &bin,
        "-e",
        "rbreak ^repro_prologue::check$",
        "-e",
        "run",
        "-e",
        "p cond",
        "-e",
        "p code",
    ]));
    assert!(rbreak_out.contains("(bool) cond = true"), "{rbreak_out}");
    assert!(rbreak_out.contains("(i32) code = 1"), "{rbreak_out}");

    // C -O0 function breakpoint skips prologue and reads arguments accurately.
    let c_prog = fixture("build/test-programs/profile-stacks-gcc-o0");
    let c_prog = c_prog.to_string_lossy();
    let c_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        "-e",
        "b main",
        "-e",
        "run",
        "-e",
        "p argc",
        "--",
        &c_prog,
        "123",
    ]));
    assert!(c_out.contains("= 2"), "{c_out}");
}

#[test]
fn ptype_layout_handles_repr_rust_reordering_zsts_unions_and_rust_enums() {
    let scratch = support::ScratchDir::new("cli-ptype-rust");
    let bin = compile_rust_fixture(
        &scratch,
        "repro_ptype",
        r"
use std::hint::black_box;
use std::marker::PhantomData;

pub struct Reordered {
    pub a: [u64; 4],
    pub b: usize,
    pub c: u8,
    pub d: u8,
    pub e: u16,
    pub f: [u64; 5],
}

pub struct WithZst {
    pub tag: u8,
    pub marker: PhantomData<u64>,
    pub val: u32,
}

#[repr(C)]
pub union RawBits {
    pub as_u64: u64,
    pub as_bytes: [u8; 8],
}

pub enum Endpoint {
    V4([u8; 4], u16),
    V6([u8; 16], u16, u32),
}

fn main() {
    let r = black_box(Reordered { a: [1; 4], b: 2, c: 3, d: 4, e: 5, f: [6; 5] });
    let z = black_box(WithZst { tag: 1, marker: PhantomData, val: 2 });
    let u = black_box(RawBits { as_u64: 0xdead_beef });
    let ep = black_box(Endpoint::V4([127, 0, 0, 1], 80));
    black_box((r.c, z.val, unsafe { u.as_u64 }, ep));
}
",
        &[],
    );
    let bin = bin.to_string_lossy();

    let out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &bin,
        "-e",
        "ptype/o repro_ptype::Reordered",
        "-e",
        "ptype/o repro_ptype::WithZst",
        "-e",
        "ptype/o repro_ptype::RawBits",
        "-e",
        "ptype/o repro_ptype::Endpoint",
    ]));

    // Reordered: monotonic offsets, no bogus interior padding, accurate tail padding & total size.
    assert!(
        !out.contains("/* 0x28 (42) */  /* padding */"),
        "bogus padding overlapping reordered fields:\n{out}"
    );
    assert_in_order(
        &out,
        &[
            "/* 0x00 (32) */ u64[4] a;",
            "/* 0x20 (8) */ usize b;",
            "/* 0x28 (40) */ u64[5] f;",
            "/* 0x50 (2) */ u16 e;",
            "/* 0x52 (1) */ u8 c;",
            "/* 0x53 (1) */ u8 d;",
            "/* 0x54 (4) */  /* tail padding */",
            "/* total size: 88 */",
        ],
    );

    // Union: no fake padding between overlapping fields at 0x00.
    assert!(out.contains("type = union repro_ptype::RawBits"), "{out}");
    assert!(out.contains("/* 0x00 (8) */ u64 as_u64;"), "{out}");
    assert!(out.contains("/* 0x00 (8) */ u8[8] as_bytes;"), "{out}");

    // Rust enum (DW_TAG_variant_part): discriminant, variants, fields, offsets, total size.
    assert!(out.contains("type = enum repro_ptype::Endpoint"), "{out}");
    assert!(out.contains("discriminant:"), "{out}");
    assert!(out.contains("variant V4 (discriminant = 0)"), "{out}");
    assert!(out.contains("variant V6 (discriminant = 1)"), "{out}");
    assert!(out.contains("u8[16]"), "{out}");
    assert!(out.contains("/* total size: 24 */"), "{out}");

    // Missing type reports "no type or symbol named ..." rather than "no symbol named ...".
    assert_failure(
        &microscope(&[
            "debug",
            "--batch",
            "--no-config",
            &bin,
            "-e",
            "ptype NonExistentType",
        ]),
        "no type or symbol named 'NonExistentType' was found",
    );
}

#[test]
fn pp_avoids_value_node_truncation_spam_preserves_siblings_and_views_maybe_uninit() {
    let scratch = support::ScratchDir::new("cli-views-maybe-uninit");
    let bin = compile_rust_fixture(
        &scratch,
        "repro_views",
        r"
use std::hint::black_box;
use std::mem::{ManuallyDrop, MaybeUninit};

pub struct Stats {
    pub ok_count: u64,
    pub drop_count: u64,
}

pub struct RingHolder {
    pub buf: [MaybeUninit<u8>; 512],
    pub md: ManuallyDrop<u64>,
    pub stats: Stats,
}

fn main() {
    let holder = black_box(RingHolder {
        buf: [MaybeUninit::new(0x5a); 512],
        md: ManuallyDrop::new(99),
        stats: Stats { ok_count: 10, drop_count: 2 },
    });
    black_box(holder.stats.ok_count);
}
",
        &[],
    );
    let bin_str = bin.to_string_lossy();
    let src_str = scratch.path().join("repro_views.rs");
    let src_str = src_str.to_string_lossy();

    // Normal pp: MaybeUninit<u8> and ManuallyDrop<u64> views apply cleanly, stats is visible.
    let pp_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &bin_str,
        "-e",
        &format!("b {src_str}:22"),
        "-e",
        "run",
        "-e",
        "pp holder",
    ]));
    assert!(
        !pp_out.contains("<truncated: ValueNodes>"),
        "unexpected ValueNodes spam in pp:\n{pp_out}"
    );
    assert!(pp_out.contains("md = 99"), "{pp_out}");
    assert!(pp_out.contains("ok_count = 10"), "{pp_out}");
    assert!(pp_out.contains("drop_count = 2"), "{pp_out}");
    assert!(
        !pp_out.contains("<active member unknown>"),
        "MaybeUninit view did not apply:\n{pp_out}"
    );

    // Raw pp/r: bypasses views, hits ValueNodes limit inside buf, collapses to a single
    // omitted summary line, and still reserves budget so stats renders completely.
    let raw_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &bin_str,
        "-e",
        &format!("b {src_str}:22"),
        "-e",
        "run",
        "-e",
        "pp/r holder",
    ]));
    assert!(
        raw_out.matches("<truncated: ValueNodes>").count() <= 1,
        "raw pp/r emitted repeated <truncated: ValueNodes>:\n{raw_out}"
    );
    assert!(
        raw_out.contains("omitted (ValueNodes limit)>"),
        "raw pp/r missing single omitted summary:\n{raw_out}"
    );
    assert_eq!(
        raw_out.matches("omitted (ValueNodes limit)>").count(),
        1,
        "raw pp/r should emit exactly one omitted summary:\n{raw_out}"
    );
    assert!(raw_out.contains("ok_count = 10"), "{raw_out}");
    assert!(raw_out.contains("drop_count = 2"), "{raw_out}");

    // views check binds MaybeUninit and ManuallyDrop cleanly.
    let check_out = assert_success(microscope(&["views", "check", &bin_str]));
    assert!(
        check_out.contains("MaybeUninit") || check_out.contains("bound"),
        "{check_out}"
    );
}

#[test]
fn line_breakpoints_inside_multiline_try_operator_stop_on_ok_path() {
    let scratch = support::ScratchDir::new("cli-qmark-breakpoint");
    let bin = compile_rust_fixture(
        &scratch,
        "repro_qmark",
        r"// line 1
#[inline(never)]
const fn validate(flags: u32, mode: u32, resolve: u32) -> Result<u32, i32> {
    if flags == 0 && mode != 0 { Err(22) } else { Ok(flags ^ resolve) }
}

#[inline(never)]
fn check(cond: bool, code: i32) -> Result<(), i32> {
    if cond { Ok(()) } else { Err(code) }
}

#[inline(never)]
fn run_checks() -> Result<(), i32> {
    check(
        validate(
            0,
            0o600,
            0x08,
        ) == Err(22),
        200,
    )?;
    Ok(())
}

fn main() {
    let _ = run_checks();
}
",
        &[],
    );
    let bin_str = bin.to_string_lossy();
    let src_str = scratch.path().join("repro_qmark.rs");
    let src_str = src_str.to_string_lossy();

    // Breaking on line 18 (inside the argument list) must stop on an Ok(()) run.
    let mid = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &bin_str,
        "-e",
        &format!("b {src_str}:18"),
        "-e",
        "run",
        "-e",
        "continue",
    ]));
    assert!(mid.contains("stopped at breakpoint 1 (hit 1)"), "{mid}");
    assert!(mid.contains("inferior exited with status 0"), "{mid}");

    // Breaking directly on line 21 (`)?;`) must also stop once on an Ok(()) run.
    let end = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &bin_str,
        "-e",
        &format!("b {src_str}:21"),
        "-e",
        "run",
        "-e",
        "continue",
    ]));
    assert!(end.contains("stopped at breakpoint 1 (hit 1)"), "{end}");
    assert!(end.contains("inferior exited with status 0"), "{end}");
}

#[test]
fn registers_xmm_and_vector_expression_evaluation_work_on_live_linux_process() {
    let scratch = support::ScratchDir::new("cli-xmm-regs");
    let bin = compile_rust_fixture(
        &scratch,
        "repro_xmm",
        r#"
#[inline(never)]
fn inspect_xmm() {
    let val: [u64; 2] = [0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00];
    unsafe {
        core::arch::asm!(
            "movdqu xmm0, [{ptr}]",
            "nop",
            ptr = in(reg) val.as_ptr(),
            out("xmm0") _,
            options(readonly, nostack),
        );
    }
}

fn main() {
    inspect_xmm();
}
"#,
        &[],
    );
    let bin_str = bin.to_string_lossy();
    let src_str = scratch.path().join("repro_xmm.rs");
    let src_str = src_str.to_string_lossy();

    // Stop right after `movdqu xmm0, [ptr]` by breaking at inspect_xmm, stepping to the asm,
    // or breaking on the closing line right after the asm block.
    let out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &bin_str,
        "-e",
        &format!("b {src_str}:14"),
        "-e",
        "run",
        "-e",
        "registers",
        "-e",
        "registers xmm",
        "-e",
        "registers xmm0",
        "-e",
        "registers fp",
        "-e",
        "registers all",
        "-e",
        "print/x $xmm0",
    ]));

    // Exact 128-bit pattern loaded into xmm0: 0x99aabbccddeeff001122334455667788.
    assert!(
        out.contains("xmm0  0x99aabbccddeeff001122334455667788")
            || out.contains("xmm0 0x99aabbccddeeff001122334455667788"),
        "xmm0 value mismatch:\n{out}"
    );
    assert!(out.contains("xmm15 "), "{out}");
    assert!(out.contains("mxcsr "), "{out}");
    assert!(
        out.contains("0x99aabbccddeeff001122334455667788"),
        "print/x $xmm0 did not match:\n{out}"
    );

    // Bare `registers` alone must stay concise (no xmm0..xmm15).
    let bare = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &bin_str,
        "-e",
        &format!("b {src_str}:14"),
        "-e",
        "run",
        "-e",
        "registers",
    ]));
    assert!(bare.contains("rax "), "{bare}");
    assert!(bare.contains("rip "), "{bare}");
    assert!(
        !bare.contains("xmm0"),
        "bare registers should omit xmm:\n{bare}"
    );
}

#[test]
fn static_inspection_and_disassembly_work_on_aarch64_elf() {
    let scratch = support::ScratchDir::new("cli-aarch64-static");
    let mut elf = fs::read(fixture(BASIC)).expect("read basic fixture");
    // Patch e_machine from EM_X86_64 (62) to EM_AARCH64 (183).
    elf[18..20].copy_from_slice(&183_u16.to_le_bytes());

    // Patch `add_one` (or `main`) machine code bytes with real AArch64 instructions:
    //   add x0, x0, #0x2a   (0x9100a800)
    //   ret                 (0xd65f03c0)
    let parsed = object::File::parse(elf.as_slice()).expect("parse patched ELF");
    let main_sym = object::Object::symbols(&parsed)
        .find(|sym| object::ObjectSymbol::name(sym).ok() == Some("main"))
        .expect("find main symbol");
    let main_addr = object::ObjectSymbol::address(&main_sym);
    let text = object::Object::section_by_name(&parsed, ".text").expect("find .text");
    let (file_off, _) = object::ObjectSection::file_range(&text).expect(".text file range");
    let patch_at = usize::try_from(file_off + (main_addr - object::ObjectSection::address(&text)))
        .expect("file offset fits usize");
    drop(parsed);

    let a64_code: [u8; 8] = [
        0x00, 0xa8, 0x00, 0x91, // add x0, x0, #0x2a
        0xc0, 0x03, 0x5f, 0xd6, // ret
    ];
    elf[patch_at..patch_at + a64_code.len()].copy_from_slice(&a64_code);

    let bin = scratch.path().join("repro_arm64");
    fs::write(&bin, &elf).expect("write aarch64 ELF");
    let bin_str = bin.to_string_lossy();

    let out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &bin_str,
        "-e",
        "address main",
        "-e",
        "disassemble main",
    ]));
    assert!(out.contains("main: 0x"), "{out}");
    assert!(out.contains("add x0, x0, #0x2a"), "{out}");
    assert!(out.contains("ret"), "{out}");

    // Launching still reports the host architecture mismatch cleanly.
    assert_failure(
        &microscope(&["debug", "--batch", "--no-config", &bin_str, "-e", "run"]),
        "it is a program for AArch64, and this debugger debugs x86-64 programs",
    );
}

#[test]
fn record_event_page_faults_pinpoints_faulting_function() {
    let scratch = support::ScratchDir::new("cli-event-page-faults");
    let bin = compile_rust_fixture(
        &scratch,
        "repro_faults",
        r"
#[cold]
#[inline(never)]
fn cold_wraparound_path(buf: &mut [u8]) {
    for i in (0..buf.len()).step_by(4096) {
        buf[i] = 1;
    }
}

fn main() {
    let mut buf = vec![0u8; 256 * 1024];
    cold_wraparound_path(&mut buf);
    std::hint::black_box(&buf);
}
",
        &[],
    );
    let profile = scratch.path().join("faults.usprof");
    let recorded = microscope_command()
        .args([
            "record",
            "--event",
            "page-faults",
            "--cpu",
            "0",
            "--set",
            "record.stack-bytes=2048",
            "--syscalls",
            "off",
            "-o",
        ])
        .arg(&profile)
        .arg("--")
        .arg(&bin)
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record --event page-faults");
    assert!(
        recorded.status.success(),
        "{}",
        String::from_utf8_lossy(&recorded.stderr)
    );

    let report = assert_success(microscope(&["report", &profile.to_string_lossy()]));
    assert!(report.contains("page faults"), "{report}");
    assert!(report.contains("cold_wraparound_path"), "{report}");
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "builds a no_std fixture and checks the panic catchpoint, the exit code, and the command-line forms on it"
)]
fn nostd_panic_catchpoint_full_exit_code_and_cli_ergonomics() {
    let scratch = support::ScratchDir::new("cli-issue10");

    // 10A: catch rust-panic stops on #![no_std] panic=abort binary (via core::panicking::panic_fmt).
    let nostd_panic = compile_rust_fixture(
        &scratch,
        "repro_nostd_panic",
        r#"
#![no_std]
#![no_main]

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    unsafe { core::arch::asm!("ud2", options(noreturn)); }
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_eh_personality() {}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let xs = [1u32, 2];
    let _ = xs[core::hint::black_box(5)];
    loop {}
}
"#,
        &[
            "--edition=2024",
            "-C",
            "panic=abort",
            "-C",
            "relocation-model=static",
            "-C",
            "link-arg=-nostartfiles",
            "-C",
            "link-arg=-static",
        ],
    );
    let panic_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &nostd_panic.to_string_lossy(),
        "-e",
        "catch rust-panic",
        "-e",
        "run",
    ]));
    assert!(
        !panic_out.contains("0 armed locations"),
        "expected panic_fmt to be found:\n{panic_out}"
    );
    assert!(
        panic_out.contains("stopped") && !panic_out.contains("SIGILL"),
        "expected rust-panic catchpoint stop before ud2:\n{panic_out}"
    );

    // 10A warning when zero panic symbols exist (C binary).
    let c_warn = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &fixture(BASIC).to_string_lossy(),
        "-e",
        "catch rust-panic",
    ]));
    assert!(c_warn.contains("0 armed locations"), "{c_warn}");

    // 10B: full 32-bit exit_group(370) reported alongside 8-bit wait4 status (114).
    let exit370 = compile_rust_fixture(
        &scratch,
        "repro_exit370",
        r#"
#![no_std]
#![no_main]

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    unsafe {
        core::arch::asm!(
            "syscall",
            in("rax") 231usize,
            in("rdi") 370usize,
            options(noreturn)
        );
    }
}
"#,
        &[
            "--edition=2024",
            "-C",
            "panic=abort",
            "-C",
            "relocation-model=static",
            "-C",
            "link-arg=-nostartfiles",
            "-C",
            "link-arg=-static",
        ],
    );
    let exit_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &exit370.to_string_lossy(),
        "-e",
        "run",
    ]));
    assert!(
        exit_out.contains("inferior exited with status 114 (exit_group code 370)"),
        "{exit_out}"
    );
}

#[test]
fn cli_post_exit_message_locals_alias_rate_and_stripped_rust_hint() {
    let scratch = support::ScratchDir::new("cli-issue10c");

    // 10C.1: post-exit error says "the inferior has exited (status 0)", not "has not been launched".
    let post_exit = microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &fixture(BASIC).to_string_lossy(),
        "-e",
        "run",
        "-e",
        "bt",
    ]);
    assert_failure(&post_exit, "the inferior has exited (status 0)");

    // 10C.2: `locals` and `info locals` aliases work.
    let locals_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &fixture(BASIC).to_string_lossy(),
        "-e",
        "b main",
        "-e",
        "run",
        "-e",
        "locals",
        "-e",
        "info locals",
    ]));
    assert!(!locals_out.contains("unknown command"), "{locals_out}");

    // 10C.2: `--rate` in `microscope record`.
    let rate_prof = scratch.path().join("rate.usprof");
    let rate_out = microscope_command()
        .args(["record", "--rate", "999", "--syscalls", "off", "-o"])
        .arg(&rate_prof)
        .arg("--")
        .arg(fixture(BASIC))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record --rate");
    assert!(
        rate_out.status.success(),
        "{}",
        String::from_utf8_lossy(&rate_out.stderr)
    );

    // 10C.3: stripped Rust binary emits Cargo release debuginfo hint.
    let stripped_src = scratch.path().join("stripped_rust.rs");
    let stripped_bin = scratch.path().join("stripped_rust");
    fs::write(&stripped_src, "fn main() { std::hint::black_box(42); }\n")
        .expect("write stripped rust source");
    let rustc_out = Command::new("rustc")
        .args(["-C", "opt-level=2", "-C", "strip=debuginfo"])
        .arg(&stripped_src)
        .arg("-o")
        .arg(&stripped_bin)
        .output()
        .expect("compile stripped rust binary");
    assert!(rustc_out.status.success());
    let hint_out = microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &stripped_bin.to_string_lossy(),
        "-e",
        "info modules",
    ]);
    let hint_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&hint_out.stdout),
        String::from_utf8_lossy(&hint_out.stderr)
    );
    assert!(
        hint_combined.contains("profile.release.strip=\"none\""),
        "missing stripped Rust hint:\n{hint_combined}"
    );

    // 10C.3b: `-C strip=symbols` (Cargo `strip = true`) also emits the Cargo hint via `.comment`.
    let full_strip_bin = scratch.path().join("stripped_symbols_rust");
    let full_strip_rustc = Command::new("rustc")
        .args(["-C", "opt-level=2", "-C", "strip=symbols"])
        .arg(&stripped_src)
        .arg("-o")
        .arg(&full_strip_bin)
        .output()
        .expect("compile symbol-stripped rust binary");
    assert!(full_strip_rustc.status.success());
    let full_hint_out = microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &full_strip_bin.to_string_lossy(),
        "-e",
        "info modules",
    ]);
    let full_hint_combined = format!(
        "{}{}",
        String::from_utf8_lossy(&full_hint_out.stdout),
        String::from_utf8_lossy(&full_hint_out.stderr)
    );
    assert!(
        full_hint_combined.contains("profile.release.strip=\"none\""),
        "missing full strip=symbols Rust hint:\n{full_hint_combined}"
    );
}

#[test]
fn struct_views_and_pie_diagnostics_render_cleanly() {
    let scratch = support::ScratchDir::new("cli-struct-views-pie");

    // 1. ManuallyDrop<Struct> and MaybeUninit<Struct> expand inner fields instead of `{…}`.
    let views_bin = compile_rust_fixture(
        &scratch,
        "repro_struct_views",
        r"
use std::hint::black_box;
use std::mem::{ManuallyDrop, MaybeUninit};

pub struct Stats {
    pub count: u64,
    pub ok: bool,
}

pub struct SingleField {
    pub total: u64,
}

fn main() {
    let md = black_box(ManuallyDrop::new(Stats { count: 42, ok: true }));
    let mu = black_box(MaybeUninit::new(Stats { count: 7, ok: false }));
    let single = black_box(ManuallyDrop::new(SingleField { total: 123 }));
    black_box((&md, &mu, &single));
}
",
        &[],
    );
    let views_src = scratch.path().join("repro_struct_views.rs");
    let views_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &views_bin.to_string_lossy(),
        "-e",
        &format!("b {}:18", views_src.display()),
        "-e",
        "run",
        "-e",
        "p md",
        "-e",
        "pp mu",
        "-e",
        "p single",
    ]));
    assert!(views_out.contains("count = 42"), "{views_out}");
    assert!(views_out.contains("ok = true"), "{views_out}");
    assert!(views_out.contains("count = 7"), "{views_out}");
    assert!(views_out.contains("total = 123"), "{views_out}");

    // Pre-run PIE `address` note and unrelocated `*0xADDR` breakpoint hint.
    let pre_addr = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &views_bin.to_string_lossy(),
        "-e",
        "address main",
    ]));
    assert!(
        pre_addr.contains("unrelocated PIE offset; rebases on run"),
        "missing PIE note on pre-run address:\n{pre_addr}"
    );
    let offset_hex = pre_addr
        .split_whitespace()
        .nth(1)
        .expect("hex offset after `main:`");
    let pie_bp = microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &views_bin.to_string_lossy(),
        "-e",
        &format!("b *{offset_hex}"),
        "-e",
        "run",
    ]);
    assert_failure(
        &pie_bp,
        "looks like an unrelocated PIE offset; runtime address is 0x",
    );
}

#[test]
fn live_avx_ymm_registers_read_full_256_bits_and_refuse_scalar_truncation() {
    if !std::arch::is_x86_feature_detected!("avx") {
        return;
    }
    let scratch = support::ScratchDir::new("cli-avx-ymm");
    let avx_bin = compile_rust_fixture(
        &scratch,
        "repro_ymm",
        r#"
use std::hint::black_box;

#[repr(align(32))]
struct Aligned32([u8; 32]);

fn main() {
    let pat = black_box(Aligned32([
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
        0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
        0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17,
        0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f,
    ]));
    unsafe {
        core::arch::asm!(
            "vmovdqu ymm1, [{ptr}]",
            "nop",
            ptr = in(reg) pat.0.as_ptr(),
            out("ymm1") _,
            options(nostack, preserves_flags),
        );
    }
    black_box(&pat);
}
"#,
        &["-C", "target-feature=+avx"],
    );
    let avx_src = scratch.path().join("repro_ymm.rs");
    let ymm_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &avx_bin.to_string_lossy(),
        "-e",
        &format!("b {}:24", avx_src.display()),
        "-e",
        "run",
        "-e",
        "registers ymm1",
        "-e",
        "registers ymm",
    ]));
    assert!(
        ymm_out.contains("1f1e1d1c1b1a191817161514131211100f0e0d0c0b0a09080706050403020100"),
        "missing full 256-bit ymm1 pattern:\n{ymm_out}"
    );

    let ymm_expr = microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &avx_bin.to_string_lossy(),
        "-e",
        &format!("b {}:24", avx_src.display()),
        "-e",
        "run",
        "-e",
        "p $ymm1",
    ]);
    assert_failure(&ymm_expr, "beyond the 128 bits expressions compute with");
}

#[test]
fn nostd_panic_stops_cleanly_under_catch_rust_panic() {
    let scratch = support::ScratchDir::new("cli-nostd-panic");
    let nostd_bin = compile_rust_fixture(
        &scratch,
        "repro_nostd_panic",
        r#"#![no_std]
#![no_main]

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! {
    unsafe {
        core::arch::asm!(
            "syscall",
            in("rax") 231usize,
            in("rdi") 1usize,
            options(noreturn),
        );
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn rust_eh_personality() {}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    panic!("nostd clean panic");
}
"#,
        &[
            "--edition=2024",
            "-C",
            "panic=abort",
            "-C",
            "relocation-model=static",
            "-C",
            "link-arg=-nostartfiles",
            "-C",
            "link-arg=-static",
        ],
    );
    let nostd_out = assert_success(microscope(&[
        "debug",
        "--batch",
        "--no-config",
        &nostd_bin.to_string_lossy(),
        "-e",
        "catch rust-panic",
        "-e",
        "run",
    ]));
    assert!(
        !nostd_out.contains("its message is unreadable"),
        "unexpected unreadable panic error:\n{nostd_out}"
    );
    assert!(
        nostd_out.contains("panicked: nostd clean panic"),
        "expected clean static panic message:\n{nostd_out}"
    );
}

const UX_ENV_BENCH_SRC: &str = r#"
#[inline(never)]
fn hot_spin(iters: u64) -> u64 {
    let mut acc = 0_u64;
    for i in 0..iters {
        acc = acc.wrapping_add(std::hint::black_box(i).wrapping_mul(2654435761));
    }
    acc
}

fn main() {
    assert_eq!(std::env::var("MICROSCOPE_UX_MODE").as_deref(), Ok("full"));
    let mut buf = vec![0_u8; 64 * 1024];
    for i in (0..buf.len()).step_by(4096) {
        buf[i] = 1;
    }
    std::hint::black_box(hot_spin(400_000));
    std::hint::black_box(&buf);
}
"#;

#[test]
fn record_env_one_shot_report_and_wrapper_exec_hint() {
    let scratch = support::ScratchDir::new("cli-record-env-wrapper");
    let env_bin = compile_rust_fixture(&scratch, "ux_env_bench", UX_ENV_BENCH_SRC, &[]);

    let one_shot_path = scratch.path().join("one_shot.usprof");
    let one_shot = microscope_command()
        .args([
            "record",
            "--env",
            "MICROSCOPE_UX_MODE=full",
            "--cpu",
            "0",
            "--set",
            "record.stack-bytes=2048",
            "--event",
            "page-faults",
            "--report",
            "-o",
        ])
        .arg(&one_shot_path)
        .arg("--")
        .arg(&env_bin)
        .stdin(Stdio::null())
        .output()
        .expect("run record --env --event --report");
    assert!(
        one_shot.status.success(),
        "{}",
        String::from_utf8_lossy(&one_shot.stderr)
    );
    let stderr = String::from_utf8_lossy(&one_shot.stderr);
    let stdout = String::from_utf8_lossy(&one_shot.stdout);
    assert!(!stderr.contains("system calls not recorded"), "{stderr}");
    assert!(stdout.starts_with("ux_env_bench: "), "{stdout}");
    assert!(!stdout.contains("high variance"), "{stdout}");
    let profile = microscope::profiler::Profile::read(&one_shot_path)
        .expect("read one-shot profile")
        .profile;
    assert_eq!(profile.setting("syscalls"), Some("off"));
    assert!(profile.setting("syscalls not recorded").is_none());

    let tiny_static = compile_rust_fixture(
        &scratch,
        "ux_tiny_static",
        r#"
#![no_std]
#![no_main]

#[panic_handler]
fn panic(_: &core::panic::PanicInfo<'_>) -> ! { loop {} }

#[unsafe(no_mangle)]
pub extern "C" fn rust_eh_personality() {}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    unsafe {
        core::arch::asm!("syscall", in("rax") 231usize, in("rdi") 0usize, options(noreturn));
    }
}
"#,
        &[
            "--edition=2024",
            "-C",
            "panic=abort",
            "-C",
            "relocation-model=static",
            "-C",
            "link-arg=-nostartfiles",
            "-C",
            "link-arg=-static",
        ],
    );
    let wrapped_path = scratch.path().join("wrapped.usprof");
    let wrapped = microscope_command()
        .args([
            "record",
            "--cpu",
            "0",
            "--set",
            "record.stack-bytes=2048",
            "--event",
            "page-faults",
            "-o",
        ])
        .arg(&wrapped_path)
        .args(["--", "/usr/bin/env", "MICROSCOPE_UX_MODE=full"])
        .arg(&tiny_static)
        .stdin(Stdio::null())
        .output()
        .expect("run wrapped record");
    assert!(wrapped.status.success());
    let wrapped_report = assert_success(microscope(&["report", &wrapped_path.to_string_lossy()]));
    assert!(
        wrapped_report.contains("came from the 'env' wrapper")
            && wrapped_report.contains("--env KEY=VALUE"),
        "{wrapped_report}"
    );
}

#[test]
fn record_repeat_count_and_duration_aggregate_runs() {
    let scratch = support::ScratchDir::new("cli-record-repeat");
    let env_bin = compile_rust_fixture(&scratch, "ux_repeat_bench", UX_ENV_BENCH_SRC, &[]);

    let single_path = scratch.path().join("single.usprof");
    let single = microscope_command()
        .args([
            "record",
            "--env",
            "MICROSCOPE_UX_MODE=full",
            "--cpu",
            "0",
            "--set",
            "record.stack-bytes=2048",
            "--event",
            "page-faults",
            "-o",
        ])
        .arg(&single_path)
        .arg("--")
        .arg(&env_bin)
        .stdin(Stdio::null())
        .output()
        .expect("single run");
    assert!(single.status.success());
    let single_profile = microscope::profiler::Profile::read(&single_path)
        .expect("read single")
        .profile;
    let single_total = single_profile.samples() as u64 + single_profile.lost_samples();

    let repeat_path = scratch.path().join("repeat.usprof");
    let repeat_run = microscope_command()
        .args([
            "record",
            "--env",
            "MICROSCOPE_UX_MODE=full",
            "--cpu",
            "0",
            "--set",
            "record.stack-bytes=2048",
            "--event",
            "page-faults",
            "--repeat",
            "3",
            "-o",
        ])
        .arg(&repeat_path)
        .arg("--")
        .arg(&env_bin)
        .stdin(Stdio::null())
        .output()
        .expect("run --repeat 3");
    assert!(repeat_run.status.success());
    let repeat_stderr = String::from_utf8_lossy(&repeat_run.stderr);
    assert!(repeat_stderr.contains("across 3 runs"), "{repeat_stderr}");
    let repeat_profile = microscope::profiler::Profile::read(&repeat_path)
        .expect("read repeat")
        .profile;
    assert_eq!(repeat_profile.setting("runs"), Some("3"));
    let repeat_total = repeat_profile.samples() as u64 + repeat_profile.lost_samples();
    assert!(
        repeat_total >= single_total * 2,
        "repeat should aggregate samples: {repeat_total} vs {single_total}"
    );
    let repeat_report = assert_success(microscope(&["report", &repeat_path.to_string_lossy()]));
    assert!(repeat_report.contains("(3 runs)"), "{repeat_report}");
    assert!(!repeat_report.contains("\nProcesses:\n"), "{repeat_report}");

    let min_dur_path = scratch.path().join("min_dur.usprof");
    let min_dur = microscope_command()
        .args([
            "record",
            "--cpu",
            "0",
            "--set",
            "record.stack-bytes=2048",
            "--symbolize",
            "later",
            "--event",
            "page-faults",
            "--repeat",
            "1s",
            "-o",
        ])
        .arg(&min_dur_path)
        .args(["--", "/bin/true"])
        .stdin(Stdio::null())
        .output()
        .expect("run --repeat 1s");
    assert!(min_dur.status.success());
    let runs: u32 = microscope::profiler::Profile::read(&min_dur_path)
        .expect("read the repeated profile")
        .profile
        .setting("runs")
        .and_then(|r| r.parse().ok())
        .unwrap_or(1);
    assert!(runs >= 2, "expected multiple runs, got {runs}");
}

#[test]
fn record_quiet_rings_low_sample_guidance_and_multi_event_diff_hint() {
    let scratch = support::ScratchDir::new("cli-report-polish");
    let env_bin = compile_rust_fixture(&scratch, "ux_diff_bench", UX_ENV_BENCH_SRC, &[]);

    let low_path = scratch.path().join("low.usprof");
    let low_run = microscope_command()
        .args(["record", "--cpu", "0", "--syscalls", "off", "-o"])
        .arg(&low_path)
        .args(["--", "/bin/true"])
        .stdin(Stdio::null())
        .output()
        .expect("run low-sample record");
    assert!(low_run.status.success());
    let low_report = assert_success(microscope(&["report", &low_path.to_string_lossy()]));
    assert!(
        low_report.contains("high variance") && low_report.contains("--repeat 1s"),
        "{low_report}"
    );

    let ample_ring_path = scratch.path().join("ample_ring.usprof");
    microscope::profiler::Profile::of_stacks("nanoseconds", &[])
        .with_settings(&[
            ("ring pages", "128"),
            ("ring warning", "perf rings shrank from 1024 to 128 pages"),
        ])
        .write(&ample_ring_path)
        .expect("write ample ring profile");
    let ample_report = assert_success(microscope(&["report", &ample_ring_path.to_string_lossy()]));
    assert!(
        !ample_report.contains("perf rings shrank"),
        "{ample_report}"
    );

    let tight_ring_path = scratch.path().join("tight_ring.usprof");
    microscope::profiler::Profile::of_stacks("nanoseconds", &[])
        .with_settings(&[
            ("ring pages", "32"),
            ("ring warning", "perf rings shrank from 128 to 32 pages"),
        ])
        .write(&tight_ring_path)
        .expect("write tight ring profile");
    let tight_report = assert_success(microscope(&["report", &tight_ring_path.to_string_lossy()]));
    assert!(tight_report.contains("perf rings shrank"), "{tight_report}");

    let multi_a = scratch.path().join("multi_a.usprof");
    let multi_b = scratch.path().join("multi_b.usprof");
    for path in [&multi_a, &multi_b] {
        let out = microscope_command()
            .args([
                "record",
                "--env",
                "MICROSCOPE_UX_MODE=full",
                "--cpu",
                "0",
                "--set",
                "record.stack-bytes=2048",
                "--event",
                "cpu-clock,page-faults",
                "-o",
            ])
            .arg(path)
            .arg("--")
            .arg(&env_bin)
            .stdin(Stdio::null())
            .output()
            .expect("record multi-event");
        assert!(out.status.success());
    }
    let diff_report = assert_success(microscope(&[
        "report",
        "--limit",
        "5",
        "--base",
        &multi_a.to_string_lossy(),
        &multi_b.to_string_lossy(),
    ]));
    assert!(
        diff_report.contains("Other recorded events in both profiles: page-faults")
            && diff_report.contains("--event <NAME>"),
        "{diff_report}"
    );
}
