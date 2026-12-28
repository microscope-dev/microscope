mod engine;

use std::collections::BTreeSet;
use std::io::{Read as _, Write as _};

use microscope::profiler::{Profile, StackEnding};
use microscope::syscalls::{EventFlags, Outcome, ProcessEnd, SyscallEvent, TraceEvent};

use super::*;
use support::held::launcher;

fn privileged() -> Command {
    let mut command = support::held::bpf();
    command.env_clear().stdin(Stdio::null());
    command
}

fn recorded_with_env(
    directory: &Path,
    arguments: &[&str],
    program: &Path,
    program_arguments: &[&str],
    extra_env: &[(&str, &str)],
) -> Option<i32> {
    let mut command = if arguments.contains(&"ptrace") {
        let mut command = super::microscope();
        command.env_clear();
        command
    } else {
        privileged()
    };
    for &(key, value) in extra_env {
        command.env(key, value);
    }

    let output = command
        .args(["record", "-o", "trace.usprof"])
        .args(arguments)
        .arg("--")
        .arg(program)
        .args(program_arguments)
        .current_dir(directory)
        .output()
        .expect("run microscope record");
    assert!(
        directory.join("trace.usprof").exists(),
        "{}",
        text(&output.stderr)
    );
    output.status.code()
}

fn recorded(
    directory: &Path,
    arguments: &[&str],
    program: &Path,
    program_arguments: &[&str],
) -> Option<i32> {
    recorded_with_env(directory, arguments, program, program_arguments, &[])
}

fn below(scratch: &ScratchDir, name: &str) -> PathBuf {
    let directory = scratch.path().join(name);
    std::fs::create_dir(&directory).expect("make a directory");
    directory
}
fn comparable(trace: &str) -> String {
    let ids = Regex::new(r"\b(st_uid|st_gid|si_uid)=\d+").expect("regex");
    normalized(&ids.replace_all(trace, "$1=ID"))
}
fn engines(filter: &str, mode: &str) -> (String, String) {
    let scratch = ScratchDir::new("syscalls-engines");
    let directory = scratch.path();
    let program = [mode];
    let ptrace_code = recorded(
        directory,
        &["--allow-stopping", "--syscalls", "calls"],
        &fixture(),
        &program,
    );
    let ptrace = log(directory, &[filter]);
    let bpf_code = recorded(directory, &["--syscalls", "calls"], &fixture(), &program);
    assert_eq!(ptrace_code, bpf_code, "exit codes differ");
    (ptrace, log(directory, &[filter]))
}
fn threads(trace: &str) -> BTreeSet<Vec<String>> {
    // A result is aligned past the thread id, so its padding depends on how
    // wide the id is; it goes with the id.
    let padding = Regex::new(r"\) +=").expect("regex");
    let mut threads: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for line in trace.lines() {
        let (thread, rest) = line.split_once(' ').unwrap_or(("", line));
        let rest = padding.replace(rest, ") =");
        threads.entry(thread).or_default().push(comparable(&rest));
    }

    threads.into_values().collect()
}

fn stacks(
    profile: &Profile,
    names: &[&str],
) -> BTreeMap<Vec<String>, Vec<(Vec<String>, StackEnding)>> {
    let mut threads: BTreeMap<u32, Vec<(String, Vec<String>, StackEnding)>> = BTreeMap::new();
    for event in profile.syscalls().events {
        let (TraceEvent::Call(call), Some(stack)) = (&event.event, event.stack) else {
            continue;
        };
        let name = call.call.display_name().into_owned();
        if names.contains(&name.as_str()) {
            let (functions, ending) = profile.syscall_stack(stack);
            threads
                .entry(call.thread.get())
                .or_default()
                .push((name, functions, ending));
        }
    }

    let mut keyed = BTreeMap::new();
    for calls in threads.into_values() {
        let key: Vec<String> = calls.iter().map(|(name, ..)| name.clone()).collect();
        let stacks = calls
            .into_iter()
            .map(|(_, functions, ending)| (functions, ending))
            .collect();
        assert!(
            keyed.insert(key, stacks).is_none(),
            "two threads made one sequence of calls"
        );
    }

    keyed
}
fn record_load(
    directory: &Path,
    file: &str,
    arguments: &[&str],
    threads: u32,
    rounds: u32,
) -> microscope::profiler::Profile {
    let program = [threads.to_string(), rounds.to_string()];
    record_fixture(directory, file, arguments, "syscall-load", &program)
}

fn record_fixture(
    directory: &Path,
    file: &str,
    arguments: &[&str],
    fixture: &str,
    program: &[String],
) -> microscope::profiler::Profile {
    let recorded = Command::new(launcher())
        .env_clear()
        .arg(support::microscope_bin())
        .args(["record", "-o", file])
        .args(arguments)
        .arg("--")
        .arg(Scenario::fixture(fixture))
        .args(program)
        .current_dir(directory)
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record");
    assert!(recorded.status.success(), "{}", text(&recorded.stderr));
    microscope::profiler::Profile::read(&directory.join(file))
        .expect("the capture reads")
        .profile
}

fn sites(profile: &microscope::profiler::Profile) -> BTreeMap<String, u64> {
    let mut sites = BTreeMap::new();
    for event in profile.syscalls().events {
        if let (microscope::syscalls::TraceEvent::Call(_), Some(stack)) =
            (&event.event, event.stack)
        {
            *sites.entry(profile.syscall_site_name(stack)).or_insert(0) += 1;
        }
    }

    sites
}

fn counted(profile: &microscope::profiler::Profile, name: &str) -> u64 {
    profile
        .syscalls()
        .stats()
        .per_call()
        .iter()
        .find(|(call, _)| call.name() == Some(name))
        .map_or(0, |(_, stats)| stats.calls)
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_recording_attached_to_a_process_holds_its_calls() {
    let directory = ScratchDir::new("syscalls-record-pid");
    let mut program = Command::new(fixture())
        .arg("spin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start the fixture");
    let mut recording = Command::new(launcher())
        .env_clear()
        .arg(support::microscope_bin())
        .args([
            "record",
            "--syscalls",
            "calls",
            "-o",
            "attached.usprof",
            "--attach",
        ])
        .arg(program.id().to_string())
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run microscope record");

    let mut said = BufReader::new(recording.stderr.take().expect("stderr")).lines();
    let begun = said
        .by_ref()
        .map_while(Result::ok)
        .find(|line| line.starts_with("microscope: recording process "));
    assert!(begun.is_some(), "the recording never began");
    std::thread::sleep(Duration::from_millis(200)); // sleep-ok: workload
    program
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"x")
        .expect("end the spin");
    let output = program.wait_with_output().expect("the fixture ends");
    assert!(output.status.success());
    let asked: u64 = text(&output.stdout)
        .trim()
        .strip_prefix("asked ")
        .and_then(|count| count.parse().ok())
        .expect("a count");
    let rest: Vec<String> = said.map_while(Result::ok).collect();
    assert!(
        recording.wait().expect("microscope ends").success(),
        "{rest:?}"
    );

    let profile = microscope::profiler::Profile::read(&directory.path().join("attached.usprof"))
        .expect("the capture reads")
        .profile;
    let traced = counted(&profile, "getppid");
    assert!((1..=asked).contains(&traced), "{traced} of {asked}");
    assert!(profile.samples() > 0);
    let sites = sites(&profile);
    assert!(sites.keys().any(|site| site.contains("spin")), "{sites:#?}");
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_debugging_session_profiles_its_programs_calls() {
    let directory = ScratchDir::new("syscalls-session");
    let file = directory.path().join("session.usprof");
    let session = Command::new(launcher())
        .env_clear()
        .arg(support::microscope_bin())
        .args(["debug", "--batch"])
        .args([
            "--eval",
            "break work",
            "--eval",
            "run",
            "--eval",
            "profile start",
        ])
        .args([
            "--eval",
            "delete 1",
            "--eval",
            "continue",
            "--eval",
            "profile stop",
        ])
        .arg("--eval")
        .arg(format!("profile save {}", file.display()))
        .arg(Scenario::fixture("syscall-load"))
        .args(["--", "1", "2000", "0"])
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .output()
        .expect("run a microscope session");
    let stdout = text(&session.stdout);
    assert!(
        session.status.success(),
        "{stdout}{}",
        text(&session.stderr)
    );
    assert!(stdout.contains("Profiling process "), "{stdout}");

    let profile = microscope::profiler::Profile::read(&file)
        .expect("the capture reads")
        .profile;
    assert_eq!(profile.setting("syscalls"), Some("counts"));
    assert_eq!(counted(&profile, "openat"), 2000);
    assert_eq!(counted(&profile, "read"), 2000);
}

fn kept(profile: &microscope::profiler::Profile) -> BTreeMap<(String, &str, String), u64> {
    use microscope::syscalls::{EventFlags, Outcome, TraceEvent};

    let mut kept = BTreeMap::new();
    for event in profile.syscalls().events {
        let TraceEvent::Call(call) = &event.event else {
            continue;
        };

        let failed = call.flags.contains(EventFlags::KEPT_FAILED);
        let slow = call.flags.contains(EventFlags::KEPT_SLOW);
        assert!(failed != slow, "{call:?}");
        if failed {
            assert!(matches!(call.outcome, Outcome::Failed(_)), "{call:?}");
        } else {
            assert!(
                call.duration().is_some_and(|ns| ns >= 10_000_000),
                "{call:?}"
            );
        }

        let site = event.stack.map_or_else(
            || "no stack".to_owned(),
            |row| profile.syscall_site_name(row),
        );
        let why = if failed { "failed" } else { "slow" };
        let name = call.call.name().unwrap_or("?").to_owned();
        *kept.entry((name, why, site)).or_insert(0) += 1;
    }

    kept
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_counting_recording_keeps_the_calls_that_failed_or_were_slow() {
    let directory = ScratchDir::new("syscalls-record-exceptions");
    let program = ["1000", "5", "3"].map(str::to_owned);
    let profile = record_fixture(
        directory.path(),
        "prod.usprof",
        &["--preset", "prod"],
        "syscall-exceptions",
        &program,
    );
    assert_eq!(profile.setting("syscall slow"), Some("10ms"));

    let kept = kept(&profile);
    let site = |name: &str, why: &'static str, line: u32| {
        kept.get(&(
            name.to_owned(),
            why,
            format!("{why} at syscall-exceptions.c:{line}"),
        ))
    };
    assert_eq!(site("close", "failed", 9), Some(&5), "{kept:#?}");
    assert_eq!(site("clock_nanosleep", "slow", 13), Some(&3), "{kept:#?}");
    assert!(
        !kept.keys().any(|(name, ..)| name == "getppid"),
        "{kept:#?}"
    );

    let counts = profile.syscalls().stats().per_call();
    let count = |name: &str| {
        counts
            .iter()
            .find(|(call, _)| call.name() == Some(name))
            .map(|(_, stats)| (stats.calls, stats.errors))
    };
    assert_eq!(count("getppid"), Some((1000, 0)));
    assert_eq!(count("close").map(|(_, errors)| errors), Some(5));
    assert_eq!(count("clock_nanosleep"), Some((3, 0)));
    assert_eq!(profile.syscalls_lost().capped, 0);
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_counting_recording_keeps_ten_examples_a_minute_of_each_kind() {
    let directory = ScratchDir::new("syscalls-record-examples");
    let program = ["0", "20000", "12"].map(str::to_owned);
    let profile = record_fixture(
        directory.path(),
        "prod.usprof",
        &["--preset", "prod"],
        "syscall-exceptions",
        &program,
    );
    assert_eq!(profile.setting("syscall examples"), Some("10/min"));

    let kept = kept(&profile);
    let of = |name: &str, why: &str| -> u64 {
        kept.iter()
            .filter(|((call, reason, _), _)| call == name && *reason == why)
            .map(|(_, count)| count)
            .sum()
    };
    assert!((10..=20).contains(&of("close", "failed")), "{kept:#?}");
    assert!(
        (10..=12).contains(&of("clock_nanosleep", "slow")),
        "{kept:#?}"
    );

    let counts = profile.syscalls().stats().per_call();
    let count = |name: &str| {
        counts
            .iter()
            .find(|(call, _)| call.name() == Some(name))
            .map(|(_, stats)| (stats.calls, stats.errors))
    };
    assert_eq!(count("close").map(|(_, errors)| errors), Some(20_000));
    assert_eq!(count("clock_nanosleep"), Some((12, 0)));
    assert_eq!(profile.syscalls_lost().capped, 0);
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_capped_recording_keeps_its_cap_from_each_process_and_counts_the_rest() {
    let directory = ScratchDir::new("syscalls-record-stream-cap");
    let load = Scenario::fixture("syscall-load");
    let load = load.to_str().expect("a UTF-8 path");
    let script = format!("{load} 1 9000 9000 & {load} 1 9000 9000; wait");
    let record = |file: &str, arguments: &[&str]| {
        let recorded = privileged()
            .args(["record", "-o", file, "--syscalls", "calls"])
            .args(arguments)
            .args(["--", "/bin/sh", "-c", &script])
            .current_dir(directory.path())
            .output()
            .expect("run microscope record");
        assert!(recorded.status.success(), "{}", text(&recorded.stderr));
        microscope::profiler::Profile::read(&directory.path().join(file))
            .expect("the capture reads")
            .profile
    };
    let loads = |profile: &microscope::profiler::Profile| {
        let mut closes: BTreeMap<microscope::syscalls::Pid, u64> = BTreeMap::new();
        for ((process, _, call), stats) in &profile.syscalls().stats().by_call {
            if call.name() == Some("close") {
                *closes.entry(*process).or_default() += stats.calls;
            }
        }
        closes.retain(|_, closes| *closes >= 1000);
        closes
    };

    let capped = record("capped.usprof", &["--set", "record.syscall-cap=500"]);
    let whole = record("whole.usprof", &[]);
    let skipped = capped.syscalls_lost().skipped + whole.syscalls_lost().skipped;
    assert_eq!(capped.setting("syscall cap"), Some("500/s"));
    assert!(capped.syscalls_lost().capped > 0);

    let processes = loads(&capped);
    assert_eq!(processes.len(), 2, "{processes:?}");
    let mut by_process: BTreeMap<microscope::syscalls::Pid, (u64, u64, u64)> = BTreeMap::new();
    for event in capped.syscalls().events {
        if let TraceEvent::Call(call) = &event.event
            && processes.contains_key(&call.process)
        {
            let (streamed, first, last) =
                by_process.entry(call.process).or_insert((0, u64::MAX, 0));
            *streamed += 1;
            *first = (*first).min(call.entered.unwrap_or_else(|| call.time()));
            *last = (*last).max(call.time());
        }
    }

    for (process, (streamed, first, last)) in &by_process {
        let seconds = last / 1_000_000_000 - first / 1_000_000_000 + 1;
        assert!(
            (1_200..=500 * seconds).contains(streamed),
            "{process:?} streamed {streamed} in {seconds} s: {by_process:?}"
        );
    }

    let mut capped: Vec<u64> = processes.into_values().collect();
    let mut whole: Vec<u64> = loads(&whole).into_values().collect();
    capped.sort_unstable();
    whole.sort_unstable();
    if skipped == 0 {
        assert_eq!(capped, whole);
    } else {
        assert!(
            capped.iter().chain(&whole).all(|&closes| closes <= 9_050),
            "{capped:?} {whole:?}"
        );
    }
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn the_engines_unwind_stacks_alike() {
    let names = ["write", "read", "readv", "getppid"];
    let filter = "trace=write,read,readv,getppid";
    for mode in ["dumps", "family", "signal"] {
        let scratch = ScratchDir::new("syscalls-stacks");
        let by = |name: &str, arguments: &[&str]| {
            let directory = below(&scratch, name);
            let arguments = [arguments, &["--syscall-filter", filter]].concat();
            recorded(&directory, &arguments, &fixture(), &[mode]);
            stacks(&read(&directory), &names)
        };

        let whole = by("ptrace", &["--allow-stopping"]);
        assert!(
            whole
                .values()
                .flatten()
                .any(|(functions, _)| !functions.is_empty()),
            "{whole:?}"
        );

        let copied = by("copied", &[]);
        assert_eq!(copied, whole, "copied in {mode}");

        let walked = by("walked", &["--set", "record.stack-bytes=0"]);
        assert_eq!(
            walked.keys().collect::<Vec<_>>(),
            whole.keys().collect::<Vec<_>>(),
            "walked in {mode}"
        );
        for (thread, calls) in &walked {
            for ((frames, ending), (whole_frames, _)) in calls.iter().zip(&whole[thread]) {
                assert!(
                    whole_frames.starts_with(frames)
                        && (frames.len() == whole_frames.len()
                            || matches!(ending, StackEnding::Truncated(_))),
                    "walked in {mode}, {thread:?}:\n{frames:?} {ending:?}\n---\n{whole_frames:?}"
                );
            }
        }
    }
}
fn getppid_stacks(
    program: &Path,
    mode: &str,
    arguments: &[&str],
    name: &str,
) -> Vec<(Vec<String>, StackEnding)> {
    let directory = ScratchDir::new("syscalls-frame-pointers");
    let filter = format!("trace={name}");
    let arguments = [arguments, &["--syscall-filter", &filter]].concat();
    recorded(directory.path(), &arguments, program, &[mode]);
    let profile = read(directory.path());
    profile
        .syscalls()
        .events
        .iter()
        .filter_map(|event| match (&event.event, event.stack) {
            (TraceEvent::Call(call), Some(stack)) if call.call.display_name() == name => {
                Some(profile.syscall_stack(stack))
            }
            _ => None,
        })
        .collect()
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn frame_pointer_breaks_end_stacks_that_a_copy_unwinds() {
    let broken = |ending: &StackEnding| matches!(ending, StackEnding::Truncated(why) if why.contains("frame pointer"));
    let program = Scenario::fixture("syscalls-rust-release");
    for (mode, count, outer) in [
        ("stacks", 32, "syscalls::main"),
        ("thread-stacks", 64, "start_thread"),
    ] {
        let walked = getppid_stacks(
            &program,
            mode,
            &["--set", "record.stack-bytes=0"],
            "getppid",
        );
        assert_eq!(walked.len(), count, "{walked:?}");
        assert!(
            walked.iter().all(|(_, ending)| broken(ending)),
            "{walked:?}"
        );

        let copied = getppid_stacks(&program, mode, &[], "getppid");
        assert_eq!(copied.len(), count, "{copied:?}");
        assert!(
            copied.iter().all(|(_, ending)| !broken(ending)),
            "{copied:?}"
        );
        assert!(
            copied.iter().all(|(functions, _)| {
                functions
                    .first()
                    .is_some_and(|name| name == "syscalls::parent")
                    && functions.iter().any(|name| name == outer)
            }),
            "{copied:?}"
        );
    }

    let walked = getppid_stacks(
        &fixture(),
        "dumps",
        &["--set", "record.stack-bytes=0"],
        "read",
    );
    assert!(
        walked.iter().any(|(_, ending)| broken(ending)),
        "{walked:?}"
    );
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn stack_copy_exhaustion_is_not_a_frame_pointer_break() {
    let stacks = getppid_stacks(
        &Scenario::fixture("syscalls-rust-release"),
        "deep-stack",
        &["--set", "record.stack-bytes=8192"],
        "getppid",
    );
    let why = |ending: &StackEnding| match ending {
        StackEnding::Truncated(why) => why.clone(),
        StackEnding::Complete => String::new(),
    };
    assert!(
        stacks
            .iter()
            .any(|(_, ending)| why(ending).contains("stack copy exhausted")),
        "{stacks:?}"
    );
    assert!(
        stacks
            .iter()
            .all(|(_, ending)| !why(ending).contains("frame pointer")),
        "{stacks:?}"
    );
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn the_kernel_counts_calls_as_the_ptrace_engine_does() {
    let counts = |directory: &Path| -> Vec<(String, u64, u64)> {
        read(directory)
            .syscalls()
            .stats()
            .per_call()
            .iter()
            .map(|(call, stats)| (call.display_name().into_owned(), stats.calls, stats.errors))
            // pthread_join waits on a futex, finds the thread's id already
            // changed, or finds the thread gone and makes no call, as each
            // run happens to schedule it.
            .filter(|(name, ..)| name != "futex")
            .collect()
    };

    for mode in ["files", "family"] {
        let scratch = ScratchDir::new("syscalls-counts");
        let ptrace = below(&scratch, "ptrace");
        let bpf = below(&scratch, "bpf");
        let ptrace_code = recorded(&ptrace, &["--allow-stopping"], &fixture(), &[mode]);
        let bpf_code = recorded(&bpf, &["--syscalls", "counts"], &fixture(), &[mode]);
        assert_eq!(bpf_code, ptrace_code);
        assert_eq!(read(&bpf).setting("syscalls"), Some("counts"));
        let theirs = counts(&ptrace);
        assert!(!theirs.is_empty());
        assert_eq!(counts(&bpf), theirs, "in {mode}");
    }
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn continuous_counts_split_into_segments_that_sum_to_every_call() {
    let directory = ScratchDir::new("syscalls-continuous");
    let segments = directory.path().join("segments");

    std::fs::create_dir(&segments).expect("make the directory");
    let mut recording = Command::new(launcher())
        .env_clear()
        .arg(support::microscope_bin())
        .args([
            "record",
            "--syscalls",
            "counts",
            "--syscall-filter",
            "trace=getppid",
        ])
        .args([
            "--continuous",
            "segments",
            "--set",
            "record.segment=200ms",
            "--",
        ])
        .arg(fixture())
        .arg("spin")
        .current_dir(directory.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run microscope record");

    let written = || {
        std::fs::read_dir(&segments).map_or(0, |entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "usprof"))
                .count()
        })
    };

    let end = Instant::now() + DEADLINE;
    while written() < 3 {
        assert!(Instant::now() < end, "only {} segments", written());
        std::thread::sleep(Duration::from_millis(10)); // sleep-ok: poll
    }

    recording
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"x")
        .expect("end the spin");
    let output = recording.wait_with_output().expect("microscope ends");
    assert!(output.status.success(), "{}", text(&output.stderr));
    let asked = text(&output.stdout);
    let asked = asked
        .trim()
        .strip_prefix("asked ")
        .unwrap_or_else(|| panic!("a count: {asked}"));

    let report = Command::new(support::microscope_bin())
        .arg("profile")
        .arg(&segments)
        .output()
        .expect("run microscope report");
    let table = text(&report.stdout);
    assert!(
        table
            .lines()
            .any(|line| line.split_whitespace().last() == Some("getppid")
                && line.split_whitespace().any(|cell| cell == asked)),
        "{asked} calls: {table}"
    );
}

fn saved_by_a_call(
    directory: &Path,
    environment: &[&str],
    arguments: &[&str],
    program: &[&str],
) -> (String, microscope::profiler::Profile) {
    let recorded = Command::new(launcher())
        .env_clear()
        .args(environment)
        .arg(support::microscope_bin())
        .args(["record", "--window", "10s", "-o", "window.usprof"])
        .args(arguments)
        .arg("--")
        .arg(Scenario::fixture("syscall-exceptions"))
        .args(program)
        .current_dir(directory)
        .stdin(Stdio::null())
        .output()
        .expect("run microscope record");
    let said = text(&recorded.stderr);
    assert!(recorded.status.success(), "{said}");

    assert_eq!(said.matches("saved ").count(), 1, "{said}");
    let saved = microscope::profiler::Profile::read(&directory.join("window-1.usprof"))
        .unwrap_or_else(|error| panic!("{error}: {said}"))
        .profile;
    (said, saved)
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_failing_call_saves_the_window_that_holds_it() {
    let directory = ScratchDir::new("syscalls-save-on-errno");
    let (said, saved) = saved_by_a_call(
        directory.path(),
        &[],
        &["--syscalls", "calls", "--save-on-errno", "EBADF"],
        &["100", "3", "10"],
    );
    assert!(
        said.contains("microscope: close failed with errno 9: saved "),
        "{said}"
    );
    assert_eq!(saved.setting("trigger"), Some("close failed with errno 9"));
    assert!(counted(&saved, "close") >= 1);
    assert_eq!(counted(&saved, "getppid"), 100);
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_slow_call_saves_the_window_that_holds_it() {
    let directory = ScratchDir::new("syscalls-save-on-slow");
    // The trace hands each slow call over late, as a loaded machine can, so
    // the trigger arrives after the program has ended and must still save.
    let (said, saved) = saved_by_a_call(
        directory.path(),
        &["MICROSCOPE_TEST_TRIGGER_DELAY_MS=300"],
        &["--preset", "prod", "--save-on-slow", "25ms"],
        &["100", "0", "10"],
    );
    assert!(said.contains("microscope: clock_nanosleep took "), "{said}");
    let reason = saved.setting("trigger").unwrap_or_default();
    assert!(reason.starts_with("clock_nanosleep took "), "{reason}");

    let kept = kept(&saved);
    assert!(
        kept.keys()
            .any(|(name, why, _)| name == "clock_nanosleep" && *why == "slow"),
        "{kept:#?}"
    );
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_continuous_recording_cuts_its_calls_into_segments() {
    let directory = ScratchDir::new("syscalls-record-continuous");
    let segments = directory.path().join("segments");
    std::fs::create_dir(&segments).expect("make the directory");

    let mut recording = Command::new(launcher())
        .env_clear()
        .arg(support::microscope_bin())
        .args([
            "record",
            "--syscall-filter",
            "trace=read",
            "--continuous",
            "segments",
            "--set",
            "record.segment=0.2",
            "--",
        ])
        .arg(fixture())
        .arg("block")
        .current_dir(directory.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run microscope record");

    let mut stderr = recording.stderr.take().expect("stderr");
    let mut stdout = BufReader::new(recording.stdout.take().expect("stdout"));
    let mut ready = String::new();
    stdout.read_line(&mut ready).expect("ready");

    let written = || {
        std::fs::read_dir(&segments).map_or(0, |entries| {
            entries
                .flatten()
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "usprof"))
                .count()
        })
    };

    let mut input = recording.stdin.take().expect("stdin");

    for _ in 0..3 {
        if let Err(error) = input.write_all(b"x") {
            let mut said = String::new();
            let _ = stderr.read_to_string(&mut said);
            panic!("a byte: {error}: the recording ended: {said}");
        }

        input.flush().expect("sent");

        let (before, end) = (written(), Instant::now() + DEADLINE);
        while written() <= before {
            assert!(Instant::now() < end, "no segment after {before}");
            std::thread::sleep(Duration::from_millis(10)); // sleep-ok: poll
        }
    }

    drop(input);
    assert!(recording.wait().expect("wait").success());

    let mut found = Vec::new();

    for entry in std::fs::read_dir(&segments)
        .expect("the segments")
        .flatten()
    {
        let profile = microscope::profiler::Profile::read(&entry.path())
            .expect("a segment reads")
            .profile;
        let syscalls = profile.syscalls();
        let byte = syscalls
            .events
            .iter()
            .filter(|event| {
                matches!(&event.event, microscope::syscalls::TraceEvent::Call(call)
                    if call.call.name() == Some("read")
                        && call.outcome == microscope::syscalls::Outcome::Returned(1)
                        && call.args[0] == 0)
            })
            .count();
        found.push((
            byte,
            syscalls.lost.dropped + syscalls.lost.unseen + syscalls.lost.skipped,
        ));
    }

    let read: usize = found.iter().map(|&(byte, _)| byte).sum();
    let lost: u64 = found.iter().map(|&(_, lost)| lost).sum();
    let holding = found.iter().filter(|&&(byte, _)| byte > 0).count();
    assert!(read <= 3 && read as u64 + lost >= 3, "{found:?}");
    assert!(holding >= 2 || lost > 0, "{found:?}");
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_burst_of_copied_stacks_loses_no_calls() {
    let rounds = 230;
    let directory = ScratchDir::new("syscalls-burst");
    let profile = record_fixture(
        directory.path(),
        "trace.usprof",
        &["--syscalls", "calls", "--set", "record.stack-bytes=8192"],
        "syscall-load",
        &["1".to_owned(), rounds.to_string()],
    );
    assert_eq!(profile.setting("syscall hook"), Some("tp_btf"));

    let calls: Vec<Option<u32>> = profile
        .syscalls()
        .events
        .iter()
        .filter(|event| matches!(event.event, TraceEvent::Call(_)))
        .map(|event| event.stack)
        .collect();
    let bare: Vec<String> = profile
        .syscalls()
        .events
        .iter()
        .filter_map(|event| match &event.event {
            TraceEvent::Call(call)
                if event.stack.is_none() && call.outcome != Outcome::ProcessExited =>
            {
                Some(format!("{call:?}"))
            }
            _ => None,
        })
        .collect();
    assert!(bare.is_empty(), "calls without stacks: {bare:#?}");

    let shown = calls
        .iter()
        .flatten()
        .filter(|&&stack| {
            profile
                .syscall_stack(stack)
                .0
                .iter()
                .any(|function| function == "one_round")
        })
        .count();
    let opens = unpathed(&log(directory.path(), &["trace=openat"]))
        .matches(r#"openat(AT_FDCWD, "/dev/zero""#)
        .count();
    assert_eq!(
        (shown, opens),
        (rounds * 3, rounds),
        "{:?}",
        profile.syscalls().lost
    );
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn an_attached_process_runs_on_traced_to_its_end() {
    let directory = ScratchDir::new("syscalls-attached");
    let mut target = ExternalProcess::spawn(&Scenario::fixture("attach"));
    let pid = target.process_id().get().to_string();
    let mut running = Running::spawn(
        privileged()
            .args([
                "record",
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
    target.release();
    let (_, lines) = running.finish();
    target.reaped();

    let trace = unpathed(&log(directory.path(), &["trace=read,exit_group"]));
    let lost = read(directory.path()).syscalls().lost.dropped;
    assert!(
        trace.contains(r#"read(0, "x", 1) = 1 /* entry unseen */"#),
        "{trace}\n{lines:?}"
    );
    assert!(trace.contains("exit_group(23) = ?"), "{trace}");
    assert!(
        trace.ends_with("+++ exited with 23 +++"),
        "{lost} lost: {trace}"
    );
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_call_whose_entry_or_exit_the_kernel_skipped_is_shown() {
    const SKIP_ENTRY: u64 = 0x5ca1_ab1e;
    const SKIP_EXIT: u64 = 0x5ca1_ab1f;
    for (hook, arguments) in [
        ("fentry", &["--syscall-filter", "trace=getpgid"][..]),
        (
            "tp_btf",
            &["--syscall-filter", "trace=getpgid,rt_sigreturn"],
        ),
        ("tp_btf", &["--preset", "prod"]),
    ] {
        let directory = ScratchDir::new("syscalls-skipped");
        let code = recorded_with_env(
            directory.path(),
            arguments,
            &fixture(),
            &["skipped"],
            &[("MICROSCOPE_BPF_FAULTS", "1")],
        );
        assert_eq!(code, Some(0), "{arguments:?}");

        let profile = read(directory.path());
        assert_eq!(profile.setting("syscall hook"), Some(hook), "{arguments:?}");
        let counted = profile
            .syscalls()
            .stats()
            .per_call()
            .into_iter()
            .find(|(call, _)| call.name() == Some("getpgid"))
            .map(|(_, stats)| stats.calls);
        assert_eq!(counted, Some(5), "{arguments:?}");
        if arguments.contains(&"prod") {
            continue;
        }

        let events = profile.syscalls().events;
        let getpgids: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.event {
                TraceEvent::Call(call) if call.call.name() == Some("getpgid") => Some(call),
                _ => None,
            })
            .collect();
        let of = |mark: u64| -> Vec<&SyscallEvent> {
            getpgids
                .iter()
                .copied()
                .filter(|call| call.args[1] == mark)
                .collect()
        };
        let threads = |calls: &[&SyscallEvent]| -> BTreeSet<_> {
            calls.iter().map(|call| call.thread).collect()
        };

        let entries = of(SKIP_ENTRY);
        assert_eq!(
            (entries.len(), threads(&entries).len()),
            (2, 2),
            "{arguments:?}: {getpgids:#?}"
        );
        for call in &entries {
            assert!(
                call.flags.contains(EventFlags::ENTRY_UNSEEN)
                    && call.entered.is_none()
                    && matches!(call.outcome, Outcome::Returned(_)),
                "{arguments:?}: {call:#?}"
            );
        }

        let exits = of(SKIP_EXIT);
        assert_eq!(
            (exits.len(), threads(&exits)),
            (2, threads(&entries)),
            "{arguments:?}: {getpgids:#?}"
        );
        for call in &exits {
            assert!(
                !call.flags.contains(EventFlags::ENTRY_UNSEEN)
                    && call.entered.is_some()
                    && call.exited.is_none()
                    && call.outcome == Outcome::Unavailable,
                "{arguments:?}: {call:#?}"
            );
        }

        assert!(
            matches!(&of(0)[..], [call] if !call.flags.contains(EventFlags::ENTRY_UNSEEN)
                && call.exited.is_some()),
            "{arguments:?}: {getpgids:#?}"
        );
        assert_eq!(getpgids.len(), 5, "{arguments:?}: {getpgids:#?}");
    }
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_record_another_program_makes_meanwhile_leaves_a_call_whole() {
    const INTERLEAVE: u64 = 0x5ca1_ab20;
    for (hook, arguments) in [
        ("fentry", &["--syscall-filter", "trace=getpgid"][..]),
        ("tp_btf", &["--syscalls", "calls"]),
    ] {
        let directory = ScratchDir::new("syscalls-interleaved");
        let code = recorded_with_env(
            directory.path(),
            arguments,
            &fixture(),
            &["interleaved"],
            &[("MICROSCOPE_BPF_FAULTS", "1")],
        );
        assert_eq!(code, Some(0), "{arguments:?}");

        let profile = read(directory.path());
        assert_eq!(profile.setting("syscall hook"), Some(hook), "{arguments:?}");
        let events = profile.syscalls().events;
        let calls: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.event {
                TraceEvent::Call(call)
                    if matches!(call.call.name(), Some("getpgid" | "getpid")) =>
                {
                    Some(call)
                }
                _ => None,
            })
            .collect();
        assert!(
            matches!(&calls[..], [marked, plain]
                if marked.call.name() == Some("getpgid")
                    && marked.args[1] == INTERLEAVE
                    && matches!(marked.outcome, Outcome::Returned(_))
                    && marked.duration().is_some()
                    && plain.call.name() == Some("getpgid")
                    && plain.args[1] == 0),
            "{arguments:?}: {calls:#?}"
        );
    }
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn each_program_verifies_within_its_budget() {
    let budget = |program: &str| match program.trim_end_matches(|c: char| c.is_ascii_digit()) {
        "sys_enter" | "exit_finish" => Some(55_000),
        "enter_" | "exit_" => Some(160_000),
        "sys_exit" | "terminal_enter" => Some(8_000),
        "walk_stack" => Some(100_000),
        // Linux 6.1 and 6.6 walk about 15% more of it than later kernels do.
        "python_sample" => Some(110_000),
        "thin_sample" => Some(200),
        "signal_deliver" => Some(1_000),
        "process_end" | "process_exec" | "process_exit" | "process_fork" | "in_flight" => {
            Some(2_500)
        }
        _ => None,
    };

    for (filter, expected) in [
        ("trace=all", ["sys_enter", "sys_exit", "terminal_enter"]),
        (
            "trace=getpgid,exit_group",
            ["enter_0", "exit_0", "terminal_enter"],
        ),
    ] {
        let output = Command::new(launcher())
            .env_clear()
            .arg(support::microscope_tools_bin())
            .args(["bpf-verified", "--syscall-filter", filter])
            .output()
            .expect("run microscope-tools bpf-verified");
        assert!(output.status.success(), "{}", text(&output.stderr));
        let verified: BTreeMap<String, u64> =
            serde_json::from_slice(&output.stdout).expect("JSON of each program's count");

        for program in expected {
            assert!(
                verified.contains_key(program),
                "{filter}: no {program} in {verified:?}"
            );
        }

        let over: Vec<String> = verified
            .iter()
            .filter_map(|(program, &count)| match budget(program) {
                Some(most) if count <= most => None,
                Some(most) => Some(format!("{program}: {count} > {most}")),
                None => Some(format!("{program}: {count}, and no budget")),
            })
            .collect();
        assert!(over.is_empty(), "{filter}: {over:#?}");
    }
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_waiting_calls_stack_is_taken_as_it_begins() {
    const ROUNDS: usize = 20;
    for arguments in [
        &["--syscall-filter", "trace=read"][..],
        &["--syscalls", "calls"],
    ] {
        let directory = ScratchDir::new("syscalls-waiting");
        let mut target = ExternalProcess::spawn_command(
            Command::new(fixture()).args(["migrate", &ROUNDS.to_string()]),
        );
        let pid = target.process_id().get().to_string();
        let mut running = Running::spawn(
            privileged()
                .args(["record", "-o", "trace.usprof", "--attach", &pid])
                .args(arguments)
                .current_dir(directory.path()),
        );
        running.line(|line| line.contains(&format!("recording process {pid}")));

        let stdout = target.take_stdout();
        let (sender, said) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(stdout).read_line(&mut line);
            let _ = sender.send(line);
        });
        target.release();
        let blocked = said
            .recv_timeout(DEADLINE)
            .expect("the fixture's next line");
        assert_eq!(blocked, "blocked\n", "{arguments:?}");
        running.interrupt();
        let (code, lines) = running.finish();
        assert_eq!(code, Some(0), "{lines:?}");

        let profile = read(directory.path());
        let syscalls = profile.syscalls();
        let functions = |stack: Option<u32>| {
            stack.map_or_else(Vec::new, |stack| profile.syscall_stack(stack).0)
        };
        let calls = |name: &str| -> Vec<(Outcome, Vec<String>)> {
            syscalls
                .events
                .iter()
                .filter_map(|event| match &event.event {
                    TraceEvent::Call(call)
                        if call.call.name() == Some(name)
                            && (name != "read" || call.args[0] != 0) =>
                    {
                        Some((call.outcome, functions(event.stack)))
                    }
                    _ => None,
                })
                .collect()
        };

        let reads = calls("read");
        let returned = reads
            .iter()
            .filter(|(outcome, _)| *outcome == Outcome::Returned(1))
            .count();
        let unfinished = reads
            .iter()
            .filter(|(outcome, _)| *outcome == Outcome::Unfinished)
            .count();
        let lost = syscalls.lost.dropped + syscalls.lost.skipped;
        assert!(
            returned <= ROUNDS && returned as u64 + lost >= ROUNDS as u64,
            "{arguments:?}: {reads:#?}"
        );
        assert_eq!(unfinished, 1, "{arguments:?}: {reads:#?}");

        for (outcome, functions) in &reads {
            assert!(
                functions.iter().any(|function| function == "wait_here")
                    || (functions.is_empty() && lost > 0),
                "{arguments:?}: a read {outcome:?} in {functions:?}"
            );
        }

        if arguments.contains(&"calls") {
            let pauses = calls("pause");
            assert!(
                matches!(&pauses[..], [(Outcome::Unfinished, functions)]
                    if functions.iter().any(|function| function == "migrate")),
                "{pauses:?}"
            );
        }
    }
}
