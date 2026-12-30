use std::process::{Command, Stdio};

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
    let profile_str = profile.to_string_lossy();
    let top = assert_success(microscope(&["profile", &profile_str]));
    assert_in_order(
        &top,
        &["    own   total  function", "leaf", "middle", "outer"],
    );
    let tree = assert_success(microscope(&["profile", "--tree", &profile_str]));
    assert!(tree.contains("leaf"), "{tree}");

    let elsewhere = scratch.path().join("elsewhere.usprof");
    microscope::profiler::Profile::of_stacks("executions", &[(&[("leaf", "leaf.c", 1)], 1)])
        .write(&elsewhere)
        .expect("write base profile");
    let renamed = "not recorded by the same build of microscope";
    let same = assert_success(microscope(&[
        "profile",
        &profile_str,
        "--base",
        &profile_str,
    ]));
    assert!(!same.contains(renamed), "{same}");
    let other = assert_success(microscope(&[
        "profile",
        &profile_str,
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
    let spinner = fixture("build/test-programs/c-profile-o2");
    let script = format!(
        "'{}' vdso 15000000; echo ready; exec cat",
        spinner.display()
    );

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
