mod bpf;

use crate::support;

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use regex::Regex;
use support::{ExternalProcess, Scenario, ScratchDir};

const DEADLINE: Duration = Duration::from_secs(30);

fn fixture() -> PathBuf {
    Scenario::fixture("syscalls")
}

fn microscope() -> Command {
    let mut command = Command::new(support::microscope_bin());
    command.stdin(Stdio::null());
    command
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn succeeds(directory: &Path, arguments: &[&str]) -> (String, String) {
    let output = microscope()
        .args(arguments)
        .current_dir(directory)
        .output()
        .expect("run microscope");
    let (stdout, stderr) = (text(&output.stdout), text(&output.stderr));
    assert!(output.status.success(), "{arguments:?}: {stderr}");
    (stdout, stderr)
}

fn record(
    directory: &Path,
    arguments: &[&str],
    program: &Path,
    program_arguments: &[&str],
) -> (Option<i32>, String) {
    let output = microscope()
        .args(["record", "--allow-stopping", "-o", "trace.usprof"])
        .args(arguments)
        .arg("--")
        .arg(program)
        .args(program_arguments)
        .current_dir(directory)
        .output()
        .expect("run microscope record");
    let said = text(&output.stderr);
    assert!(directory.join("trace.usprof").exists(), "{said}");
    (output.status.code(), said)
}

fn read(directory: &Path) -> microscope::profiler::Profile {
    microscope::profiler::Profile::read(&directory.join("trace.usprof"))
        .expect("the capture reads")
        .profile
}

fn untimed(line: &str) -> Option<&str> {
    let (time, rest) = line.trim_start().split_once(' ')?;
    time.parse::<f64>().ok()?;
    Some(rest.trim_start())
}

fn log(directory: &Path, filters: &[&str]) -> String {
    let duration = Regex::new(r" <[\d.]+ (ns|µs|ms|s)>$").expect("regex");
    let mut arguments = vec!["profile", "trace.usprof", "--syscalls"];
    for filter in filters {
        arguments.extend(["--syscall-filter", filter]);
    }
    let (log, _) = succeeds(directory, &arguments);
    // What was lost is read from the profile; the report's notes about it are
    // not calls, and a count in front of a note reads like a time.
    let note = Regex::new(
        r"^(--- lost \d+ events ---|records the kernel had no room|calls never returned where|calls were over the cap|calls came while the kernel's ring)",
    )
    .expect("regex");
    log.lines()
        .filter_map(untimed)
        .filter(|line| !note.is_match(line))
        .map(|line| duration.replace(line, "").into_owned())
        .collect::<Vec<_>>()
        .join("\n")
}

fn unpathed(text: &str) -> String {
    Regex::new(r"\b(\d+|AT_FDCWD)<(?:[^<>]|<[^<>]*>)*>")
        .expect("regex")
        .replace_all(text, "$1")
        .into_owned()
}

fn unthreaded(line: &str) -> &str {
    line.split_once(' ').map_or(line, |(_, rest)| rest)
}

fn normalized(trace: &str) -> String {
    let addresses = Regex::new(r"0x[0-9a-f]+").expect("regex");
    let ids = Regex::new(r"\b\d{4,}\b").expect("regex");
    let vars = Regex::new(r"/\* \d+ vars \*/").expect("regex");
    let random = Regex::new(r#"getrandom\("[^"]*""#).expect("regex");
    let pid = Regex::new(r"^\d+ +").expect("regex");
    let pid_result = Regex::new(
        r"^((?:N )?(?:get(?:pid|ppid|tid)(?:@(?:32|x32))?\(\)|(?:set_tid_address|clone3?|v?fork|wait4|waitpid)\([^\n]*\)) += )[1-9]\d*\b",
    )
    .expect("regex");
    let pid_arg = Regex::new(r"\b(kill|tkill|tgkill|wait4|waitpid)\([1-9]\d*,").expect("regex");
    let sig_sender = Regex::new(r"\bsi_pid=[1-9]\d*\b").expect("regex");
    let padding = Regex::new(r"\) +=").expect("regex");

    trace
        .lines()
        .map(|line| {
            let line = random.replace_all(line, "getrandom(\"\"");
            let line = vars.replace_all(&line, "/* vars */");
            let line = pid.replace(&line, "N ");
            let varied = addresses.is_match(&line)
                || ids.is_match(&line)
                || line.starts_with("N ")
                || pid_result.is_match(&line)
                || pid_arg.is_match(&line)
                || sig_sender.is_match(&line);
            let line = pid_result.replace(&line, "${1}N");
            let line = pid_arg.replace_all(&line, "${1}(N,");
            let line = sig_sender.replace_all(&line, "si_pid=N");
            let line = addresses.replace_all(&line, "0x?");
            let line = ids.replace_all(&line, "N");
            if varied {
                padding.replace(&line, ") =").into_owned()
            } else {
                line.into_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn assert_same(ours: &str, theirs: &str, context: &str) {
    let (ours, theirs) = (normalized(ours), normalized(theirs));
    let (ours, theirs): (Vec<&str>, Vec<&str>) = (ours.lines().collect(), theirs.lines().collect());

    for (index, (our, their)) in ours.iter().zip(&theirs).enumerate() {
        assert_eq!(our, their, "line {} differs {context}", index + 1);
    }

    assert_eq!(
        ours.len(),
        theirs.len(),
        "lengths differ {context}:\n{}\n---\n{}",
        ours.join("\n"),
        theirs.join("\n")
    );
}

fn decoded(filter: &str, mode: &str) -> (String, String) {
    let directory = ScratchDir::new("syscalls-strace");
    let theirs = directory.path().join("strace.out");
    let strace = Command::new("strace")
        .args(["-f", "-e", filter, "-o"])
        .arg(&theirs)
        .arg(fixture())
        .arg(mode)
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .output()
        .expect("run strace");
    assert!(strace.status.code().is_some(), "{}", text(&strace.stderr));

    record(directory.path(), &[], &fixture(), &[mode]);
    let ours = unpathed(&log(directory.path(), &[filter]));
    (std::fs::read_to_string(&theirs).expect("read strace"), ours)
}

#[test]
fn files_and_buffers_decode_as_strace_decodes_them() {
    for (filter, mode) in [
        ("trace=all", "files"),
        ("trace=pipe2,write,read,writev,readv", "dumps"),
    ] {
        let (theirs, ours) = decoded(filter, mode);
        assert_same(&ours, &theirs, &format!("for {mode} with {filter}"));
    }
}

#[test]
fn signals_and_compat_calls_decode_as_strace_decodes_them() {
    for (filter, mode) in [
        ("trace=kill,rt_sigaction", "signal"),
        ("trace=getpid@32,getpid@x32,getpid", "compat"),
    ] {
        let (theirs, ours) = decoded(filter, mode);
        assert_same(&ours, &theirs, &format!("for {mode} with {filter}"));
    }
}

#[test]
fn syscall_classes_resolve_to_expected_members() {
    use microscope::syscalls::filter::Filter;
    use microscope::syscalls::{Abi, SyscallId, table};

    let by_name = |name: &str| {
        table::calls(Abi::X86_64)
            .iter()
            .find(|&&(_, n)| n == name)
            .map_or_else(
                || panic!("missing x86_64 syscall {name}"),
                |&(num, _)| SyscallId::new(Abi::X86_64, num),
            )
    };

    for (class, expected) in [
        ("file", &["openat", "unlinkat"][..]),
        ("desc", &["read", "write", "close"][..]),
        ("net", &["socket", "connect"][..]),
        ("process", &["execve", "wait4"][..]),
        ("signal", &["kill", "rt_sigaction"][..]),
        ("ipc", &["shmget", "semget"][..]),
        ("memory", &["mmap", "munmap"][..]),
        ("creds", &["getuid", "getgid"][..]),
        ("clock", &["clock_gettime", "clock_settime"][..]),
        ("stat", &["stat"][..]),
        ("lstat", &["lstat"][..]),
        ("fstat", &["fstat", "newfstatat"][..]),
        ("%stat", &["stat", "lstat", "fstat", "newfstatat"][..]),
        ("statfs", &["statfs"][..]),
        ("fstatfs", &["fstatfs"][..]),
        ("%statfs", &["statfs", "fstatfs"][..]),
        ("pure", &["getpid", "getppid"][..]),
    ] {
        let filter = Filter::parse(&[format!("trace=%{class}")], &|_| None)
            .unwrap_or_else(|e| panic!("parse %{class}: {e}"));
        for &name in expected {
            assert!(
                filter.calls.contains(by_name(name)),
                "%{class} should contain {name}"
            );
        }
    }
}

#[test]
fn sampled_syscalls_works_without_bpf_or_stopping() {
    let dir = ScratchDir::new("syscalls-sampled");
    let out = dir.path().join("sampled.usprof");

    let record = Command::new(crate::support::microscope_bin())
        .args([
            "record",
            "--syscalls",
            "sampled",
            "--snapshots",
            "20ms",
            "-o",
        ])
        .arg(&out)
        .args(["--", "sleep", "1"])
        .output()
        .expect("run microscope record");
    assert!(
        record.status.success(),
        "record failed: {}",
        String::from_utf8_lossy(&record.stderr)
    );

    let report = Command::new(crate::support::microscope_bin())
        .args(["profile", "--syscalls", "--summary"])
        .arg(&out)
        .output()
        .expect("run microscope report");
    assert!(
        report.status.success(),
        "report failed: {}",
        String::from_utf8_lossy(&report.stderr)
    );
    let stdout = String::from_utf8_lossy(&report.stdout);
    assert!(
        stdout.contains("clock_nanosleep") || stdout.contains("nanosleep"),
        "expected sampled nanosleep syscall in report:\n{stdout}"
    );
    assert!(
        !stdout.contains("in_child"),
        "pre-exec launcher child must not be sampled:\n{stdout}"
    );
}

#[test]
fn ptrace_syscall_cap_accepts_and_enforces_per_second_cap() {
    let dir = ScratchDir::new("syscalls-capped");
    let out = dir.path().join("capped.usprof");

    let record = Command::new(crate::support::microscope_bin())
        .args([
            "record",
            "--allow-stopping",
            "--syscalls",
            "calls",
            "--set",
            "record.syscall-cap=5",
            "-o",
        ])
        .arg(&out)
        .args(["--", "/bin/sh", "-c", "ls /dev/null >/dev/null"])
        .output()
        .expect("run microscope record with a syscall cap");
    assert!(
        record.status.success(),
        "ptrace record.syscall-cap failed: {}",
        String::from_utf8_lossy(&record.stderr)
    );

    let read = microscope::profiler::Profile::read(&out).expect("read capped capture");
    let syscalls = read.profile.syscalls();
    assert!(
        syscalls.lost.capped > 0,
        "expected capped syscalls to be accounted as lost.capped, got {:?}",
        syscalls.lost
    );
    assert_eq!(read.profile.setting("syscall cap"), Some("5/s"));
}

#[test]
fn children_and_threads_are_followed() {
    let directory = ScratchDir::new("syscalls-family");
    record(directory.path(), &[], &fixture(), &["family"]);
    let lines = unpathed(&log(
        directory.path(),
        &["trace=write,wait4,getppid,exit_group"],
    ));
    let parent = Regex::new(
        r"(?m)^\d+ wait4\((\d+), \[\{WIFEXITED\(s\) && WEXITSTATUS\(s\) == 4\}\], 0, NULL\) = (\d+)$",
    )
    .expect("regex");
    let captures = parent
        .captures(&lines)
        .unwrap_or_else(|| panic!("no wait4 in\n{lines}"));
    let child = &captures[2];
    assert_eq!(&captures[1], child);

    for expected in [
        format!(r#"{child} write(1, "child\n", 6) = 6"#),
        format!("{child} +++ exited with 4 +++"),
    ] {
        assert!(lines.contains(&expected), "no {expected:?} in\n{lines}");
    }

    assert!(
        Regex::new(r"(?m)^\d+ getppid\(\) = \d+$")
            .expect("regex")
            .is_match(&lines),
        "{lines}"
    );
    assert!(lines.ends_with("+++ exited with 0 +++"), "{lines}");
}

#[test]
fn the_summary_counts_calls_and_errors() {
    let directory = ScratchDir::new("syscalls-summary");
    record(directory.path(), &[], &fixture(), &["files"]);
    let (table, _) = succeeds(
        directory.path(),
        &["profile", "trace.usprof", "--syscalls", "--summary"],
    );
    let rows: Vec<Vec<&str>> = table
        .lines()
        .skip_while(|line| !line.starts_with("% time"))
        .take_while(|line| !line.is_empty())
        .map(|line| line.split_whitespace().collect())
        .collect();
    let row = |name: &str| {
        rows.iter()
            .find(|row| row.last() == Some(&name))
            .unwrap_or_else(|| panic!("no {name} row\n{table}"))
    };

    let openat = row("openat");
    assert_eq!(openat.len(), 6, "{table}");
    let errors: u64 = openat[4].parse().expect("an error count");
    assert!(errors > 0, "{table}");
    assert_eq!(row("unlink")[3], "1", "{table}");
    assert_eq!(row("write")[3], "1", "{table}");

    let calls: u64 = rows
        .iter()
        .filter(|row| row[0].parse::<f64>().is_ok() && row.last() != Some(&"total"))
        .map(|row| row[3].parse::<u64>().expect("a call count"))
        .sum();
    assert_eq!(row("total")[3], calls.to_string(), "{table}");
    assert_eq!(calls, read(directory.path()).syscall_count(), "{table}");
}

#[test]
fn a_rust_programs_call_is_placed_past_the_standard_library() {
    for (fixture, site) in [
        (
            "syscalls-rust-o0",
            "syscalls::open_settings at syscalls.rs:5",
        ),
        ("syscalls-rust-release", "syscalls::open_settings"),
    ] {
        let directory = ScratchDir::new(fixture);
        record(
            directory.path(),
            &["--syscall-filter", "trace=openat status=failed"],
            &Scenario::fixture(fixture),
            &[],
        );

        let profile = read(directory.path());
        let stacks: Vec<u32> = profile
            .syscalls()
            .events
            .iter()
            .filter(|event| matches!(event.event, microscope::syscalls::TraceEvent::Call(_)))
            .filter_map(|event| event.stack)
            .filter(|&stack| {
                let (functions, _) = profile.syscall_stack(stack);
                functions
                    .iter()
                    .any(|function| function.ends_with("open_settings"))
            })
            .collect();
        assert_eq!(stacks.len(), 1, "{fixture}");
        let (functions, _) = profile.syscall_stack(stacks[0]);
        assert_eq!(
            profile.syscall_site(stacks[0]).as_deref(),
            Some(site),
            "{fixture}: {functions:?}"
        );
    }
}

#[test]
fn a_recording_keeps_the_failed_calls_its_filter_selects() {
    let directory = ScratchDir::new("syscalls-capture");
    record(
        directory.path(),
        &[
            "--syscall-filter",
            "trace=openat,unlink,write status=failed",
        ],
        &fixture(),
        &["files"],
    );

    let profile = read(directory.path());
    let syscalls = profile.syscalls();
    let calls: Vec<_> = syscalls
        .events
        .iter()
        .filter_map(|event| match &event.event {
            microscope::syscalls::TraceEvent::Call(call) => Some((call, event.stack)),
            _ => None,
        })
        .collect();

    assert!(calls.len() > 1, "{calls:?}");
    let mut in_main = 0;
    for (call, stack) in &calls {
        assert!(call.outcome.raw().is_some_and(|ret| ret < 0), "{call:?}");
        let (functions, _) = profile.syscall_stack(stack.expect("a stack"));
        in_main += usize::from(functions.iter().any(|function| function == "main"));
    }
    assert_eq!(in_main, 1, "only the open of missing is the program's own");
    assert!(
        syscalls
            .events
            .iter()
            .any(|event| matches!(&event.event, microscope::syscalls::TraceEvent::Exit { .. })),
        "the process's end is noted"
    );

    let lines = unpathed(&log(directory.path(), &[]));
    let failed = lines.lines().filter(|line| line.contains(" = -1 ")).count();
    assert_eq!(failed, calls.len(), "{lines}");
    assert!(
        lines.contains(r#"openat(AT_FDCWD, "missing", O_RDONLY) = -1 ENOENT"#),
        "{lines}"
    );
}

type SiteRow = (String, f64, u64, u64);

fn site_rows(report: &str) -> (Vec<SiteRow>, u64) {
    let number = |cell: &str| {
        let cell = cell.trim();
        if cell.is_empty() {
            0
        } else {
            cell.parse()
                .unwrap_or_else(|_| panic!("{cell:?} is no count\n{report}"))
        }
    };

    let mut lines = report
        .lines()
        .skip_while(|line| *line != "By call site:")
        .skip(3);
    let rows = lines
        .by_ref()
        .take_while(|line| !line.starts_with("------"))
        .map(|line| {
            let seconds = line[7..18].trim().parse().expect("seconds");
            (
                line[51..].to_owned(),
                seconds,
                number(&line[19..28]),
                number(&line[29..38]),
            )
        })
        .collect();
    let total = lines.next().unwrap_or_else(|| panic!("no total\n{report}"));
    (rows, number(&total[19..28]))
}

#[test]
fn the_summary_ranks_call_sites_by_time() {
    let directory = ScratchDir::new("syscalls-sites");
    record(
        directory.path(),
        &["--syscall-filter", "trace=openat,close"],
        &fixture(),
        &["files"],
    );

    let made = read(directory.path()).syscall_count();
    let summary = |limit: &str| {
        succeeds(
            directory.path(),
            &[
                "profile",
                "trace.usprof",
                "--syscalls",
                "--summary",
                "--limit",
                limit,
            ],
        )
        .0
    };
    let all = summary("1000");
    let (rows, total) = site_rows(&all);
    assert_eq!(total, made, "{all}");
    assert_eq!(rows.iter().map(|row| row.2).sum::<u64>(), made, "{all}");
    assert!(
        rows.windows(2).all(|pair| pair[0].1 >= pair[1].1),
        "the sites that took longest come first\n{all}"
    );

    let site = |line: u32| {
        let name = format!("files at syscalls.c:{line}");
        rows.iter()
            .find(|row| row.0 == name)
            .map_or_else(|| panic!("no row {name}\n{all}"), |row| (row.2, row.3))
    };

    assert_eq!(site(17), (1, 0), "{all}");
    assert_eq!(site(22), (1, 1), "{all}");
    for line in [21, 35, 36, 37, 38] {
        assert_eq!(site(line), (1, 0), "{all}");
    }

    let cut = summary("2");
    let (shown, total) = site_rows(&cut);
    assert_eq!(shown, rows[..2], "{cut}");
    assert_eq!(total, made, "{cut}");
    assert!(
        cut.contains(&format!("and {} more sites,", rows.len() - 2)),
        "{cut}"
    );
}

#[test]
fn the_summary_groups_calls_without_lines_by_their_function() {
    let directory = ScratchDir::new("syscalls-sites-nolines");
    record(
        directory.path(),
        &["--syscall-filter", "trace=openat"],
        &Scenario::fixture("syscalls-nolines"),
        &["files"],
    );

    let (all, _) = succeeds(
        directory.path(),
        &["profile", "trace.usprof", "--syscalls", "--summary"],
    );
    let (rows, _) = site_rows(&all);
    let files: Vec<(u64, u64)> = rows
        .iter()
        .filter(|row| row.0 == "files")
        .map(|row| (row.2, row.3))
        .collect();

    assert_eq!(files, [(3, 1)], "{all}");
}

#[test]
fn a_leaders_blocked_call_ends_when_another_thread_executes() {
    let directory = ScratchDir::new("syscalls-thread-exec");
    record(
        directory.path(),
        &["--syscall-filter", "trace=pause"],
        &Scenario::fixture("thread-exec"),
        &[],
    );

    let profile = read(directory.path());
    let pauses: Vec<_> = profile
        .syscalls()
        .events
        .iter()
        .filter_map(|event| match &event.event {
            microscope::syscalls::TraceEvent::Call(call) if call.call.name() == Some("pause") => {
                Some(call.clone())
            }
            _ => None,
        })
        .collect();
    assert_eq!(pauses.len(), 1, "{pauses:?}");
    assert_eq!(
        pauses[0].thread.get(),
        pauses[0].process.get(),
        "{pauses:?}"
    );
    assert_eq!(
        pauses[0].outcome,
        microscope::syscalls::Outcome::Unfinished,
        "{pauses:?}"
    );
}

struct Running {
    child: Child,
    lines: mpsc::Receiver<String>,
    seen: Vec<String>,
}

impl Running {
    fn spawn(command: &mut Command) -> Self {
        let mut child = command
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn microscope");

        let stderr = child.stderr.take().expect("stderr");
        let (sender, lines) = mpsc::channel();

        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else { return };
                if sender.send(line).is_err() {
                    return;
                }
            }
        });

        Self {
            child,
            lines,
            seen: Vec::new(),
        }
    }

    fn line(&mut self, wanted: impl Fn(&str) -> bool) -> String {
        let end = Instant::now() + DEADLINE;
        loop {
            let left = end.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) => {
                    self.seen.push(line.clone());
                    if wanted(&line) {
                        return line;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout | mpsc::RecvTimeoutError::Disconnected) => {
                    panic!("no such line; saw:\n{}", self.seen.join("\n"))
                }
            }
        }
    }

    fn finish(mut self) -> (Option<i32>, Vec<String>) {
        let end = Instant::now() + DEADLINE;
        loop {
            if let Some(status) = self.child.try_wait().expect("wait") {
                let rest: Vec<String> = self.lines.iter().collect();
                self.seen.extend(rest);
                return (status.code(), std::mem::take(&mut self.seen));
            }

            assert!(
                Instant::now() < end,
                "microscope did not exit; saw:\n{}",
                self.seen.join("\n")
            );

            std::thread::sleep(Duration::from_millis(10)); // sleep-ok: poll
        }
    }

    fn interrupt(&self) {
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(i32::try_from(self.child.id()).expect("pid")),
            nix::sys::signal::Signal::SIGINT,
        )
        .expect("interrupt microscope");
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_ptrace_recording_detaches_and_leaves_the_process_running() {
    let directory = ScratchDir::new("syscalls-ptrace-attach");
    let mut target = ExternalProcess::spawn(&Scenario::fixture("attach"));
    let pid = target.process_id().get().to_string();
    let mut running = Running::spawn(
        microscope()
            .args([
                "record",
                "--allow-stopping",
                "--syscalls",
                "calls",
                "-o",
                "trace.usprof",
                "--attach",
                &pid,
            ])
            .current_dir(directory.path()),
    );

    running.line(|line| line.contains(&format!("recording process {pid}")));
    running.interrupt();
    let (code, lines) = running.finish();
    assert_eq!(code, Some(0), "{lines:?}");
    assert_eq!(
        read(directory.path()).setting("syscall engine"),
        Some("ptrace"),
        "{lines:?}"
    );

    target.release();
    let status = target.wait();
    assert_eq!(status.code(), Some(23));
}

#[test]
fn a_ptrace_recording_holds_samples_and_calls_on_one_clock() {
    let directory = ScratchDir::new("syscalls-record-ptrace");
    let file = directory.path().join("ptrace.usprof");
    let recorded = Command::new(support::microscope_bin())
        .args(["record", "--allow-stopping", "--syscalls", "calls", "-o"])
        .arg(&file)
        .arg("--")
        .arg(Scenario::fixture("syscall-load"))
        .args(["1", "200", "1000"])
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record");
    assert!(recorded.status.success(), "{}", text(&recorded.stderr));

    let profile = microscope::profiler::Profile::read(&file)
        .expect("the capture reads")
        .profile;
    assert_eq!(profile.setting("syscall engine"), Some("ptrace"));
    assert!(profile.samples() > 0, "{} samples", profile.samples());
    let counts = profile.syscalls().stats().per_call();
    for name in ["read", "close"] {
        let calls = counts
            .iter()
            .find(|(call, _)| call.name() == Some(name))
            .map_or(0, |(_, stats)| stats.calls);
        assert!((200..210).contains(&calls), "{calls} {name}");
    }

    let (start, end) = profile.span();
    let (start, end) = (start.cast_unsigned(), end.cast_unsigned());
    let calls: Vec<u64> = profile
        .syscalls()
        .events
        .iter()
        .filter_map(|event| match &event.event {
            microscope::syscalls::TraceEvent::Call(call) => Some(call.time()),
            _ => None,
        })
        .collect();
    assert!(calls.len() >= 600);
    assert!(
        calls.iter().all(|time| (start..=end).contains(time)),
        "calls outside {start}..{end}"
    );

    let report = Command::new(support::microscope_bin())
        .arg("profile")
        .arg(&file)
        .output()
        .expect("run microscope report");
    let report = text(&report.stdout);
    assert!(
        report.contains("Traced with ptrace, which stops the program"),
        "{report}"
    );
}

fn kept(
    profile: &microscope::profiler::Profile,
    wanted: impl Fn(&microscope::syscalls::SyscallEvent) -> bool,
) -> Vec<&'static str> {
    profile
        .syscalls()
        .events
        .iter()
        .filter_map(|event| match &event.event {
            microscope::syscalls::TraceEvent::Call(call) if wanted(call) => call.call.name(),
            _ => None,
        })
        .collect()
}

#[test]
fn a_saved_window_leaves_its_calls_to_the_next() {
    let ready = |call: &microscope::syscalls::SyscallEvent| {
        call.call.name() == Some("write") && call.args[0] == 1 && call.args[2] == 6
    };
    let exec = |call: &microscope::syscalls::SyscallEvent| {
        call.call.name() == Some("execve")
            && matches!(call.outcome, microscope::syscalls::Outcome::Returned(0))
    };

    let mut windows = Vec::new();
    let mut program = Command::new(fixture());
    program.arg("block");
    let (profile, stderr) = support::held::recorded_until(
        support::held::unprivileged(),
        &program,
        &["--allow-stopping"],
        1,
        |window| {
            let shown = usize::from(!kept(window, ready).is_empty());
            if shown == 1 {
                windows.push(kept(window, exec).len());
            }
            shown
        },
    );

    assert_eq!(windows, [1], "{stderr}");
    assert_eq!(kept(&profile, ready).len(), 1, "{stderr}");
    assert_eq!(kept(&profile, exec).len(), 1, "{stderr}");
}

#[test]
fn a_recordings_calls_print_live_and_in_its_report_alike() {
    let directory = ScratchDir::new("syscalls-report-log");
    let fixture = Scenario::fixture("syscall-exceptions");
    let filter = [
        "--syscalls",
        "calls",
        "--syscall-filter",
        "trace=close,clock_nanosleep,nanosleep",
    ];
    let (code, brief) = record(directory.path(), &filter, &fixture, &["0", "2", "1"]);
    assert_eq!(code, Some(0), "{brief}");
    assert!(brief.contains("system calls, "), "{brief}");
    assert!(brief.contains("close EBADF × 2"), "{brief}");
    let busiest =
        Regex::new(r"most time:  [^\n]*(clock_)?nanosleep ([3-9]\d|\d{3,})\.\d{3} ms in 1 call")
            .expect("regex");
    assert!(busiest.is_match(&brief), "{brief}");
    assert!(brief.contains("slow at syscall-exceptions.c:13"), "{brief}");

    let live = ["--syscalls", "calls", "--print-syscalls"];
    let (code, said) = record(directory.path(), &live, &fixture, &["3", "2", "1"]);
    assert_eq!(code, Some(0), "{said}");
    assert!(said.contains("system calls, "), "{said}");

    let (log, _) = succeeds(directory.path(), &["profile", "trace.usprof", "--syscalls"]);
    let printed: Vec<&str> = said.lines().filter_map(untimed).collect();
    let logged: Vec<&str> = log.lines().filter_map(untimed).collect();
    assert!(logged.len() > 20, "{log}");
    assert_eq!(printed, logged);
    let times: Vec<f64> = log
        .lines()
        .filter_map(|line| line.split_whitespace().next()?.parse().ok())
        .collect();
    assert!(times.is_sorted(), "{log}");

    let calls = |found: &str, call: &str| found.lines().filter(|line| line.contains(call)).count();
    assert_eq!(calls(&log, "getppid() = "), 3, "{log}");
    assert_eq!(calls(&log, "close(-1) = -1 EBADF"), 2, "{log}");

    let (failed, _) = succeeds(
        directory.path(),
        &[
            "profile",
            "trace.usprof",
            "--syscall-filter",
            "trace=close status=failed",
        ],
    );
    let failed: Vec<&str> = failed.lines().filter_map(untimed).collect();
    assert_eq!(failed.len(), 3, "{failed:?}");
    assert_eq!(
        calls(&failed.join("\n"), "close(-1) = -1 EBADF"),
        2,
        "{failed:?}"
    );
    let (focused, _) = succeeds(
        directory.path(),
        &["profile", "trace.usprof", "--syscalls", "--focus", "slow"],
    );
    let focused: Vec<&str> = focused.lines().filter_map(untimed).collect();
    assert_eq!(focused.len(), 1, "{focused:?}");
    assert!(focused[0].contains(" clock_nanosleep"), "{focused:?}");

    let (table, _) = succeeds(
        directory.path(),
        &["profile", "trace.usprof", "--syscalls", "--summary"],
    );
    assert!(
        table
            .lines()
            .any(|line| line.ends_with(" close") && line.split_whitespace().any(|cell| cell == "2")),
        "{table}"
    );
}

#[test]
fn printing_calls_needs_calls_to_print() {
    let directory = ScratchDir::new("syscalls-report-refusals");
    let (_, _) = succeeds(
        directory.path(),
        &[
            "record",
            "--syscalls",
            "off",
            "-o",
            "off.usprof",
            "--",
            "true",
        ],
    );
    for (arguments, wanted) in [
        (
            &[
                "record",
                "--syscalls",
                "counts",
                "--print-syscalls",
                "--",
                "true",
            ][..],
            "--print-syscalls shows each call, which --syscalls counts does not keep",
        ),
        (
            &["profile", "off.usprof", "--syscalls"],
            "the recording kept no system calls",
        ),
        (
            &[
                "profile",
                "off.usprof",
                "--syscall-filter",
                "trace=read",
                "--summary",
            ],
            "--summary counts every call",
        ),
    ] {
        let output = Command::new(support::microscope_bin())
            .args(arguments)
            .current_dir(directory.path())
            .stdin(Stdio::null())
            .output()
            .expect("run microscope");
        let message = text(&output.stderr);
        assert!(!output.status.success(), "{arguments:?}: {message}");
        assert!(message.contains(wanted), "{arguments:?}: {message}");
    }
}

#[test]
fn threads_and_children_are_announced_before_what_they_do() {
    use microscope::syscalls::TraceEvent;

    let scratch = ScratchDir::new("syscalls-churn");
    let count = 300;
    let (code, said) = record(
        scratch.path(),
        &[],
        &fixture(),
        &["churn", &count.to_string()],
    );
    assert_eq!(code, Some(0), "{said}");
    let events = read(scratch.path()).syscalls().events;
    let mut announced = BTreeMap::new();
    let mut problems = Vec::new();

    for recorded in &events {
        match &recorded.event {
            TraceEvent::Spawn { child, thread, .. } => {
                if announced.insert(*child, *thread).is_some() {
                    problems.push(format!("{child} announced twice"));
                }
            }

            TraceEvent::Exit { process, .. }
                if *process != events_first(&events)
                    && !announced.contains_key(&process.leader()) =>
            {
                problems.push(format!("{process} exited before it was announced"));
            }

            TraceEvent::Call(call)
                if call.thread != call.process.leader()
                    && announced.get(&call.thread) != Some(&true) =>
            {
                problems.push(format!(
                    "thread {} called before it was announced",
                    call.thread
                ));
            }
            _ => {}
        }
    }

    let threads = announced.values().filter(|thread| **thread).count();
    assert_eq!(
        (threads, announced.len() - threads),
        (count, count),
        "{problems:?}"
    );

    assert!(problems.is_empty(), "{problems:?}");
}
fn events_first(events: &[microscope::profiler::RecordedEvent]) -> microscope::syscalls::Pid {
    events
        .iter()
        .find_map(|recorded| match &recorded.event {
            microscope::syscalls::TraceEvent::Call(call) => Some(call.process),
            _ => None,
        })
        .expect("a call")
}
