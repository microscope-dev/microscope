use std::fs;
use std::process::{Command, Output, Stdio};

use crate::cli::{assert_in_order, assert_success, fixture, microscope, microscope_command};
use crate::support;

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

    let unnamed = assert_success(microscope(&["profile", &profile]));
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
        "profile",
        "symbolize",
        &profile,
        "--debug-dir",
        &root.to_string_lossy(),
    ]);
    assert!(symbolized.status.success(), "{symbolized:?}");
    let said = String::from_utf8_lossy(&symbolized.stderr);
    assert!(said.contains("basic: 4 frames from "), "{said}");
    let named = assert_success(microscope(&["profile", &profile]));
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
fn help_documents_symbolize_later_base_workflow() {
    let record_help = assert_success(microscope(&["record", "--help"]));
    assert!(
        record_help.contains("--symbolize later") && record_help.contains("profile --base"),
        "{record_help}"
    );
    let profile_help = assert_success(microscope(&["profile", "--help"]));
    assert!(
        profile_help.contains("--symbolize later") && profile_help.contains("profile --base"),
        "{profile_help}"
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
    let pinned_report = assert_success(microscope(&["profile", &pinned_profile.to_string_lossy()]));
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
        let report = assert_success(microscope(&["profile", &wrapped_profile.to_string_lossy()]));
        let first_line = report.lines().next().unwrap_or_default();
        assert!(
            first_line.starts_with("long-target-binary-name-12345:"),
            "expected untruncated post-exec title, got: {first_line}"
        );
    }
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
        let mut arguments = vec!["profile", &*profile, "--tree", "--min-percent", "5"];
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

    let report = assert_success(microscope(&["profile", &path]));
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
        let report = assert_success(microscope(&["profile", &path, flag, value]));
        let line = report
            .lines()
            .find(|line| line.starts_with("Selected: "))
            .unwrap_or_else(|| panic!("{flag} {value} selected nothing:\n{report}"))
            .to_owned();
        assert!(report.contains("read_clock"), "{report}");
        line
    };
    let selected_weight = |line: &str| -> f64 {
        let rest = &line["Selected: ".len()..];
        let raw = rest
            .split(" cycles")
            .next()
            .filter(|part| part.len() < rest.len())
            .or_else(|| rest.split(" s").next())
            .unwrap_or(rest);
        raw.replace(',', "")
            .parse::<f64>()
            .unwrap_or_else(|_| panic!("{line:?}"))
    };

    let by_pid = selected("--pid", &first.to_string());
    let one = selected_weight(&by_pid);
    let both = selected_weight(&selected("--command", "/profile-vdso 3000000"));
    assert!(0.0 < one && one < both, "{one} of {both}");
    assert_eq!(selected("--tid", &first.to_string()), by_pid);
    let other = selected_weight(&selected("--command", "profile-vdso 30000001"));
    assert!(
        (one + other - both).abs() <= (both * 0.01).max(0.0015),
        "{one} + {other} of {both}"
    );
    assert_ne!(first, second);

    let none = microscope(&["profile", &path, "--command", "no such program"]);
    assert!(!none.status.success());
    assert!(
        String::from_utf8_lossy(&none.stderr)
            .contains("no process's command line or recorded name contains"),
        "{}",
        String::from_utf8_lossy(&none.stderr)
    );
}

/// Records the calls of a fixture's `main`, all of which must be counted if that succeeds.
fn record_main(mut command: Command, name: &str) -> Output {
    let scratch = support::ScratchDir::new("cli-pie");
    let profile = scratch.path().join(name);
    let recorded = command
        .args(["record", "--function", "main", "--period", "1", "-o"])
        .arg(&profile)
        .arg("--")
        .arg(fixture(&format!("build/test-programs/{name}")))
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record");
    if recorded.status.success() {
        let profile = microscope::profiler::Profile::read(&profile)
            .expect("read the profile")
            .profile;
        for stack in support::profile::accounted(&profile, 1) {
            assert_eq!(
                stack.functions.first().map(String::as_str),
                Some("main"),
                "{name}: {stack:?}"
            );
        }
    }
    recorded
}

/// The kernel aligns a PIE's address as its segments ask, loads a static one near its other
/// mappings, and maps a static one aligned to more than a page twice.
#[test]
fn record_counts_calls_wherever_a_pie_is_loaded() {
    for name in [
        "basic-64k",
        "tls-modules-musl-clang-static-pie",
        "tls-modules-musl-clang-static-pie-64k",
    ] {
        let recorded = record_main(microscope_command(), name);
        assert!(recorded.status.success(), "{name}: {recorded:?}");
    }
}

#[test]
fn record_counts_calls_without_ptrace_except_in_a_static_pie() {
    let without_ptrace = || {
        let mut command = Command::new(fixture("build/test-programs/refuse-ptrace"));
        command
            .arg(support::microscope_bin())
            .env("MICROSCOPE_CONFIG", "");
        command
    };
    for name in ["basic", "basic-64k"] {
        let recorded = record_main(without_ptrace(), name);
        assert!(recorded.status.success(), "{name}: {recorded:?}");
    }

    let refused = record_main(without_ptrace(), "tls-modules-musl-clang-static-pie");
    let message = String::from_utf8_lossy(&refused.stderr);
    assert!(!refused.status.success(), "{message}");
    assert!(
        message.contains("ptrace") && message.contains("--attach"),
        "{message}"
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

    let top = assert_success(microscope(&["profile", &profile.to_string_lossy()]));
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
        "profile",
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
    let same = assert_success(microscope(&["profile", &profile, "--base", &profile]));
    assert!(!same.contains(renamed), "{same}");
    let other = assert_success(microscope(&[
        "profile",
        &profile,
        "--base",
        &elsewhere.to_string_lossy(),
    ]));
    assert!(other.contains(renamed), "{other}");
}

#[test]
fn record_saves_profile_on_sigterm() {
    use std::io::BufRead as _;

    let scratch = support::ScratchDir::new("cli-record-sigterm");
    let profile_path = scratch.path().join("term.usprof");
    let spinner = fixture("build/test-programs/profile-vdso");
    let script = format!("'{}' 15000000; echo ready; exec cat", spinner.display());

    let mut child = microscope_command()
        .args(["record", "--syscalls", "off", "--event", "cpu-clock", "-o"])
        .arg(&profile_path)
        .args(["--", "sh", "-c", &script])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn microscope record");

    let mut stdout = std::io::BufReader::new(child.stdout.take().expect("piped stdout"));
    let mut ready = String::new();
    stdout
        .read_line(&mut ready)
        .expect("read readiness line from target");
    assert_eq!(ready.trim(), "ready", "unexpected stdout: {ready:?}");

    let pid = i32::try_from(child.id()).expect("valid pid");
    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(pid),
        nix::sys::signal::Signal::SIGTERM,
    )
    .expect("send SIGTERM to microscope");

    let output = child.wait_with_output().expect("wait for microscope");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("recorded "),
        "expected recording summary on stderr: {stderr}"
    );

    let read = microscope::profiler::Profile::read(&profile_path)
        .expect("SIGTERM should leave a readable .usprof profile");
    assert!(!read.truncated, "profile should not be truncated");
    assert!(
        read.profile.samples() > 0,
        "expected non-empty profile after SIGTERM: {stderr}"
    );
}

#[test]
fn record_attach_by_name_ignores_its_own_timeout_launcher() {
    let scratch = support::ScratchDir::new("cli-record-attach-wrapper");
    let profile_path = scratch.path().join("missing.usprof");
    let output = Command::new("timeout")
        .args(["9"])
        .arg(support::microscope_bin())
        .env("MICROSCOPE_CONFIG", "")
        .args([
            "record",
            "-p",
            "nosuchprog_bug33_absent",
            "--duration",
            "1s",
            "-o",
        ])
        .arg(&profile_path)
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record under timeout");
    assert!(
        !output.status.success(),
        "expected non-zero exit when no target matches: {output:?}"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("nosuchprog_bug33_absent"),
        "expected missing-process error naming the target: {stderr}"
    );
    assert!(
        !profile_path.exists(),
        "should not have recorded launcher into {}",
        profile_path.display()
    );
}

#[test]
fn record_repeat_reports_early_stop_on_nonzero_exit() {
    let scratch = support::ScratchDir::new("cli-record-repeat-stop");
    let profile_path = scratch.path().join("repeat-stop.usprof");
    let output = microscope_command()
        .args(["record", "--syscalls", "off", "--repeat", "5", "-o"])
        .arg(&profile_path)
        .args(["--", "sh", "-c", "exit 3"])
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record --repeat");

    assert_eq!(output.status.code(), Some(3), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("stopped after 1 of 5 runs: program exited with code 3"),
        "expected early-stop message on stderr: {stderr}"
    );
    microscope::profiler::Profile::read(&profile_path)
        .expect("profile should still be written after early stop");
}

#[test]
fn record_repeat_honors_debug_dir_when_symbolizing_merged_runs() {
    let scratch = support::ScratchDir::new("cli-record-repeat-debug-dir");
    let scratch_dir = scratch
        .path()
        .canonicalize()
        .expect("canonicalize scratch dir");
    let program = scratch_dir.join("module-frames");
    let library = scratch_dir.join("libmodule-frames.so");
    let debug_dir = scratch_dir.join("extra-debug");
    let mirrored = debug_dir.join(scratch_dir.strip_prefix("/").unwrap_or(&scratch_dir));
    fs::create_dir_all(&mirrored).expect("create mirrored debug dir");
    fs::copy(fixture("build/test-programs/split/module-frames"), &program)
        .expect("copy module-frames");
    fs::copy(
        fixture("build/test-programs/split/libmodule-frames.so"),
        &library,
    )
    .expect("copy stripped libmodule-frames.so");
    fs::copy(
        fixture("build/test-programs/split/.debug/libmodule-frames.so.debug"),
        mirrored.join("libmodule-frames.so.debug"),
    )
    .expect("copy separate debug file");

    let profile_without = scratch.path().join("without-debug-dir.usprof");
    let without = microscope_command()
        .args([
            "record",
            "--syscalls",
            "off",
            "--repeat",
            "2",
            "--function",
            "module_callback",
            "--period",
            "1",
            "--env",
            &format!("LD_LIBRARY_PATH={}", scratch_dir.display()),
            "-o",
        ])
        .arg(&profile_without)
        .arg("--")
        .arg(&program)
        .stdin(Stdio::null())
        .output()
        .expect("run record --repeat without --debug-dir");
    assert!(
        !without.status.success(),
        "module-frames aborts at end: {without:?}"
    );
    let report_without = assert_success(microscope(&[
        "profile",
        "--lines",
        &profile_without.to_string_lossy(),
    ]));
    assert!(
        !report_without.contains("library.c"),
        "without --debug-dir, stripped library should lack source lines:\n{report_without}"
    );

    let profile_with = scratch.path().join("with-debug-dir.usprof");
    let with = microscope_command()
        .args([
            "record",
            "--syscalls",
            "off",
            "--repeat",
            "2",
            "--function",
            "module_callback",
            "--period",
            "1",
            "--debug-dir",
        ])
        .arg(&debug_dir)
        .args([
            "--env",
            &format!("LD_LIBRARY_PATH={}", scratch_dir.display()),
            "-o",
        ])
        .arg(&profile_with)
        .arg("--")
        .arg(&program)
        .stdin(Stdio::null())
        .output()
        .expect("run record --repeat with --debug-dir");
    assert!(
        !with.status.success(),
        "module-frames aborts at end: {with:?}"
    );
    let report_with = assert_success(microscope(&[
        "profile",
        "--lines",
        &profile_with.to_string_lossy(),
    ]));
    assert!(
        report_with.contains("library.c"),
        "with --debug-dir, merged repeat profile should resolve library.c lines:\n{report_with}"
    );
}
