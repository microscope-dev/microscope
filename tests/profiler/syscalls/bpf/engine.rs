use super::*;

#[test]
fn threads_compare_alike_whatever_the_width_of_their_ids() {
    let trace = |tid: &str, other: &str| {
        let pad = " ".repeat(8 - tid.len());
        format!(
            "{tid} getppid() = 1\n{other} exit(0){pad}                = ?\n\
             {tid} exit_group(0){pad}          = ?\n"
        )
    };
    assert_eq!(
        threads(&trace("4192564", "4192565")),
        threads(&trace("50001", "50002")),
    );
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_launched_programs_calls_begin_at_its_exec() {
    let scratch = ScratchDir::new("syscalls-gate");
    let record = |name: &str, arguments: &[&str]| {
        let directory = below(&scratch, name);
        let output = Command::new(launcher())
            .env_clear()
            .arg("MICROSCOPE_TEST_GATE_PAUSE_MS=2000")
            .arg(support::microscope_bin())
            .args(["record", "-o", "trace.usprof"])
            .args(arguments)
            .arg("--")
            .arg(fixture())
            .arg("files")
            .current_dir(&directory)
            .stdin(Stdio::null())
            .output()
            .expect("run microscope record");
        assert!(
            directory.join("trace.usprof").exists(),
            "{}",
            text(&output.stderr)
        );
        directory
    };

    let streamed = log(
        &record("streamed", &["--syscalls", "calls"]),
        &["trace=all"],
    );
    assert!(
        streamed
            .lines()
            .next()
            .and_then(|line| line.split_once(' '))
            .is_some_and(|(_, call)| call.starts_with("execve(")),
        "{streamed}"
    );

    let counted = read(&record("counted", &["--syscalls", "counts"]))
        .syscalls()
        .stats()
        .per_call()
        .iter()
        .map(|(call, stats)| (call.display_name().into_owned(), stats.calls))
        .collect::<Vec<_>>();
    let ptrace = below(&scratch, "ptrace");
    recorded(&ptrace, &["--allow-stopping"], &fixture(), &["files"]);
    let traced = read(&ptrace)
        .syscalls()
        .stats()
        .per_call()
        .iter()
        .map(|(call, stats)| (call.display_name().into_owned(), stats.calls))
        .collect::<Vec<_>>();
    assert_eq!(counted, traced);
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn the_engines_trace_a_program_alike() {
    for (filter, mode) in [
        ("trace=all", "files"),
        ("trace=getpid@32,getpid@x32,getpid", "compat"),
        ("trace=kill,rt_sigaction", "signal"),
    ] {
        let (ptrace, bpf) = engines(filter, mode);
        assert_same(
            &comparable(&bpf),
            &comparable(&ptrace),
            &format!("for {mode} with {filter}"),
        );
    }
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn handled_signals_keep_their_number_and_sender() {
    let directory = ScratchDir::new("syscalls-signal");
    let code = recorded(
        directory.path(),
        &["--syscalls", "calls"],
        &fixture(),
        &["signal"],
    );
    assert_eq!(code, Some(0));
    let trace = log(directory.path(), &["trace=kill"]);
    let kill = Regex::new(r"kill\((\d+), SIGUSR1\) = 0").expect("kill regex");
    let pid = &kill.captures(&trace).expect("successful kill")[1];
    let delivered: Vec<&str> = trace
        .lines()
        .map(unthreaded)
        .filter(|line| line.starts_with("--- "))
        .collect();
    assert_eq!(delivered.len(), 1, "{trace}");
    assert!(
        delivered[0].starts_with(&format!(
            "--- SIGUSR1 {{si_signo=SIGUSR1, si_code=SI_USER, si_pid={pid}, si_uid="
        )),
        "wrong signal or sender: {trace}"
    );
    assert!(trace.ends_with("+++ exited with 0 +++"), "{trace}");
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn an_ignored_signal_is_not_a_delivery() {
    let directory = ScratchDir::new("syscalls-ignored-signal");
    let code = recorded(
        directory.path(),
        &["--syscalls", "calls"],
        &fixture(),
        &["signal-ignore"],
    );
    assert_eq!(code, Some(0));
    let trace = log(directory.path(), &["trace=kill"]);
    assert!(trace.contains(", SIGUSR1) = 0"), "{trace}");
    assert!(trace.ends_with("+++ exited with 0 +++"), "{trace}");
    assert!(
        !trace.contains(" --- "),
        "ignored signal delivered: {trace}"
    );
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_workers_exec_is_paired_once_with_its_captured_arguments() {
    let exec = Regex::new(
        r#"^\d+ execveat\(\d+, "", \["true"\], 0x[0-9a-f]+ /\* 0 vars \*/, AT_EMPTY_PATH\) = (.+)$"#,
    )
    .expect("exec pattern");
    for late_failure in [false, true] {
        let directory = ScratchDir::new("syscalls-worker-exec");
        let program: &[&str] = if late_failure { &["late-failure"] } else { &[] };
        recorded(
            directory.path(),
            &["--syscalls", "calls"],
            &Scenario::fixture("thread-exec"),
            program,
        );
        let trace = unpathed(&log(
            directory.path(),
            &["trace=execve,execveat,exit_group"],
        ));
        let execs: Vec<&str> = trace
            .lines()
            .filter(|line| line.contains("execveat("))
            .collect();
        assert_eq!(execs.len(), 1, "{trace}");
        let result = &exec.captures(execs[0]).unwrap_or_else(|| panic!("{trace}"))[1];
        let wanted = if late_failure {
            "-1 EINVAL (Invalid argument)"
        } else {
            "0"
        };
        assert_eq!(result, wanted, "{trace}");
        assert!(!trace.contains("<unfinished"), "{trace}");

        let profile = read(directory.path());
        let events = profile.syscalls().events;
        let call = events
            .iter()
            .find_map(|event| match &event.event {
                TraceEvent::Call(call) if call.call.name() == Some("execveat") => Some(call),
                _ => None,
            })
            .expect("the exec");
        assert_eq!(call.thread.get(), call.process.get(), "{trace}");
        assert!(
            call.entered
                .zip(call.exited)
                .is_some_and(|(entered, exited)| exited > entered),
            "{call:?}"
        );

        let ends: Vec<&ProcessEnd> = events
            .iter()
            .filter_map(|event| match &event.event {
                TraceEvent::Exit { end, .. } => Some(end),
                _ => None,
            })
            .collect();
        assert_eq!(ends.len(), 1, "{trace}");
        match (late_failure, ends[0]) {
            (true, ProcessEnd::Killed { signal, .. }) => assert_eq!(*signal, 11),
            (false, ProcessEnd::Exited(code)) => assert_eq!(*code, 0),
            (_, end) => panic!("{end:?}: {trace}"),
        }
    }
}
fn group_exits(mode: &str, fentry: bool, workers: u32, rounds: u32) {
    let filter = "trace=exit,exit_group,kill";
    let directory = ScratchDir::new("syscalls-group-exits");
    let arguments: &[&str] = if fentry {
        &["--syscalls", "calls", "--syscall-filter", filter]
    } else {
        &["--syscalls", "calls"]
    };
    let output = privileged()
        .args(["record", "-o", "trace.usprof"])
        .args(arguments)
        .arg("--")
        .arg(fixture())
        .args([
            "group-exits",
            mode,
            &workers.to_string(),
            &rounds.to_string(),
        ])
        .current_dir(directory.path())
        .output()
        .expect("record terminating groups");
    let truth = text(&output.stdout);
    assert!(output.status.success(), "{}", text(&output.stderr));

    let profile = read(directory.path());
    let hook = if fentry { "fentry" } else { "tp_btf" };
    assert_eq!(profile.setting("syscall hook"), Some(hook));
    let trace = log(directory.path(), &[filter]);
    let context = format!("{mode}, {hook}:\n{truth}\n{trace}");
    let lost = profile.syscalls().lost;
    let lost = lost.dropped + lost.skipped;
    check_group_exits(mode, &truth, &trace, &context, workers, rounds, lost);
}
fn check_group_exits(
    mode: &str,
    truth: &str,
    trace: &str,
    context: &str,
    workers: u32,
    rounds: u32,
    lost: u64,
) {
    let number = |value: &str| value.parse::<u32>().expect("fixture number");
    let mut expected = BTreeMap::new();
    let mut owners = BTreeMap::new();
    let mut members = 0;
    let mut reaped = 0;
    for line in truth.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        match fields.as_slice() {
            ["root", tid] => {
                expected.insert(number(tid), vec!["exited with 0".to_owned()]);
            }
            ["member", pid, tid] => {
                let end = match mode {
                    "term" => "killed by SIGTERM",
                    "kill" => "killed by SIGKILL",
                    "return" => "exited with 0",
                    _ => "exited with 37",
                };
                assert!(expected.insert(number(tid), vec![end.to_owned()]).is_none());
                owners.insert(number(tid), number(pid));
                members += 1;
            }
            ["wait", pid, status] => {
                let status = number(status);
                let end = match status & 0x7f {
                    0 => format!("exited with {}", status >> 8),
                    15 => "killed by SIGTERM".to_owned(),
                    9 => "killed by SIGKILL".to_owned(),
                    signal => panic!("unexpected signal {signal}: {context}"),
                };
                assert!(expected.insert(number(pid), vec![end]).is_some());
                reaped += 1;
            }
            _ => panic!("unexpected fixture output: {context}"),
        }
    }
    assert_eq!(
        (members, reaped),
        ((workers + 1) * rounds, rounds),
        "{context}"
    );
    let ending = Regex::new(r"^(\d+) +\+\+\+ (.+) \+\+\+$").expect("exit regex");
    let mut actual: BTreeMap<u32, Vec<String>> = BTreeMap::new();
    for line in trace.lines() {
        if let Some(found) = ending.captures(line) {
            let tid = number(&found[1]);
            if let Some(&owner) = owners.get(&tid)
                && owner != tid
            {
                assert!(
                    !actual.contains_key(&owner),
                    "worker after process exit: {context}"
                );
            }
            actual.entry(tid).or_default().push(found[2].to_owned());
        }
    }
    all_shown_right(&actual, &expected, lost, context);
    if mode == "parallel" {
        let terminal =
            Regex::new(r"^(\d+) +(exit|exit_group)\((\d+)\) += \?$").expect("terminal call regex");
        let mut calls: BTreeMap<u32, Vec<(String, u32)>> = BTreeMap::new();
        for line in trace.lines() {
            if let Some(found) = terminal.captures(line) {
                calls
                    .entry(number(&found[1]))
                    .or_default()
                    .push((found[2].to_owned(), number(&found[3])));
            }
        }
        let expected_calls: BTreeMap<_, _> = expected
            .keys()
            .map(|&tid| {
                let call = match owners.get(&tid) {
                    Some(&owner) => ("exit".to_owned(), if owner == tid { 23 } else { 37 }),
                    None => ("exit_group".to_owned(), 0),
                };
                (tid, vec![call])
            })
            .collect();

        all_shown_right(&calls, &expected_calls, lost, context);
    }
}

// A record the kernel had no room for is counted as lost: everything shown
// must be right, and no more may be missing than were lost.
fn all_shown_right<V: PartialEq>(
    shown: &BTreeMap<u32, V>,
    expected: &BTreeMap<u32, V>,
    lost: u64,
    context: &str,
) {
    assert!(
        shown
            .iter()
            .all(|(tid, value)| expected.get(tid) == Some(value)),
        "{context}"
    );
    let missing = expected
        .keys()
        .filter(|tid| !shown.contains_key(tid))
        .count() as u64;
    assert!(missing <= lost, "{missing} missing, {lost} lost: {context}");
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn group_termination_reports_each_thread_and_one_process_exit() {
    for mode in ["term", "kill", "group", "worker-group", "return"] {
        group_exits(mode, false, 7, 8);
    }
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn group_exit_status_matches_the_status_reaped_by_the_parent() {
    for mode in ["leader-first", "parallel"] {
        group_exits(mode, true, 7, 8);
    }
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn structured_group_exits_distinguish_threads_from_processes() {
    let directory = ScratchDir::new("syscalls-group-exit-kinds");
    let output = privileged()
        .args(["record", "--syscalls", "calls", "-o", "trace.usprof", "--"])
        .arg(fixture())
        .args(["group-exits", "parallel", "7", "1"])
        .current_dir(directory.path())
        .output()
        .expect("record group exit kinds");
    let truth = text(&output.stdout);
    let context = format!("{}\n{truth}", text(&output.stderr));
    assert!(output.status.success(), "{context}");
    let number = |value: &str| value.parse::<u32>().expect("fixture number");
    let mut owners = BTreeMap::new();
    for line in truth.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        match fields.as_slice() {
            ["root", pid] => {
                owners.insert(number(pid), number(pid));
            }
            ["member", pid, tid] => {
                owners.insert(number(tid), number(pid));
            }
            ["wait", _, _] => {}
            _ => panic!("unexpected fixture output: {context}"),
        }
    }
    assert_eq!(owners.len(), 9, "{context}");
    let expected: BTreeMap<_, _> = owners
        .iter()
        .map(|(&tid, &pid)| (tid, vec![if tid == pid { "exit" } else { "thread_exit" }]))
        .collect();
    let mut actual: BTreeMap<u32, Vec<&str>> = BTreeMap::new();
    for event in read(directory.path()).syscalls().events {
        let (tid, pid, kind) = match event.event {
            TraceEvent::Exit { process, .. } => (process.get(), process.get(), "exit"),
            TraceEvent::ThreadExit {
                thread, process, ..
            } => (thread.get(), process.get(), "thread_exit"),
            _ => continue,
        };
        assert_eq!(Some(pid), owners.get(&tid).copied(), "{context}");
        actual.entry(tid).or_default().push(kind);
    }
    assert_eq!(actual, expected, "{context}");
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_zombie_leader_does_not_end_its_running_workers_trace() {
    let directory = ScratchDir::new("syscalls-zombie-leader");
    let mut recording = privileged()
        .args(["record", "--syscalls", "calls", "-o", "trace.usprof", "--"])
        .arg(fixture())
        .arg("leader-waits")
        .current_dir(directory.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run microscope record");
    let mut stdout = BufReader::new(recording.stdout.take().expect("stdout"));
    let mut line = String::new();
    while !line.contains("leader gone") {
        line.clear();
        let read = stdout.read_line(&mut line).expect("read the fixture");
        assert!(read > 0, "the fixture ended before its leader");
    }

    recording
        .stdin
        .take()
        .expect("stdin")
        .write_all(b"x")
        .expect("release the worker");
    let output = recording.wait_with_output().expect("wait for record");
    let code = output.status.code();
    assert!(matches!(code, Some(23 | 37)), "{}", text(&output.stderr));

    let lines = log(directory.path(), &["trace=read,getppid,exit"]);
    assert!(lines.contains("getppid()"), "{lines}");
    assert_eq!(
        lines.matches("+++ exited with 37 +++").count(),
        if code == Some(37) { 2 } else { 1 },
        "{lines}"
    );
    if code == Some(23) {
        assert_eq!(
            lines.matches("+++ exited with 23 +++").count(),
            1,
            "{lines}"
        );
    }
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn functions_see_what_tracepoints_see() {
    let scratch = ScratchDir::new("syscalls-hooks");
    let filter = "trace=rt_sigprocmask,clone,clone3,wait4,exit,exit_group";
    let by = |hook: &str, arguments: &[&str]| {
        let directory = below(&scratch, hook);
        assert_eq!(
            recorded(&directory, arguments, &fixture(), &["family"]),
            Some(0)
        );
        assert_eq!(read(&directory).setting("syscall hook"), Some(hook));
        unpathed(&log(&directory, &[filter]))
    };

    // Two runs interleave their threads as each was scheduled, so compare
    // each thread's own calls.
    let fentry = threads(&by("fentry", &["--syscall-filter", filter]));
    let tracepoint = threads(&by("tp_btf", &["--syscalls", "calls"]));
    assert_eq!(
        fentry,
        tracepoint,
        "only fentry:\n{:#?}\nonly tp_btf:\n{:#?}",
        fentry.difference(&tracepoint).collect::<Vec<_>>(),
        tracepoint.difference(&fentry).collect::<Vec<_>>()
    );
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn noreturn_calls_need_only_entry_and_sigreturn_still_returns() {
    for (filter, mode, wanted) in [
        ("exit_group", "signal", "exit_group(0)"),
        ("exit", "family", "exit(0)"),
        ("read,exit_group", "dumps", "read("),
        ("rt_sigreturn", "signal", "rt_sigreturn("),
    ] {
        let filter = format!("trace={filter}");
        let scratch = ScratchDir::new("syscalls-noreturn");
        for (hook, arguments) in [
            ("filtered", &["--syscall-filter", filter.as_str()][..]),
            ("all", &["--syscalls", "calls"]),
        ] {
            let directory = below(&scratch, hook);
            recorded(&directory, arguments, &fixture(), &[mode]);
            let trace = log(&directory, &[&filter]);
            assert!(trace.contains(wanted), "{filter}, {hook}: {trace}");
            if filter.contains("rt_sigreturn") {
                assert!(!trace.contains("= ?"), "{trace}");
            } else if filter.contains("exit_group") {
                assert!(trace.contains("exit_group(0) = ?"), "{trace}");
            }
        }

        if filter == "trace=rt_sigreturn" {
            let hooked = read(&scratch.path().join("filtered"));
            assert_eq!(hooked.setting("syscall hook"), Some("tp_btf"));
        }
    }

    for name in ["exit", "exit_group"] {
        let scratch = ScratchDir::new("syscalls-noreturn-counts");
        let filter = format!("trace={name}");
        let counts: Vec<u64> = [&["--syscall-filter", filter.as_str()][..], &[]]
            .into_iter()
            .enumerate()
            .map(|(index, arguments)| {
                let directory = below(&scratch, &index.to_string());
                let code = recorded(&directory, arguments, &fixture(), &["family"]);
                assert_eq!(code, Some(0));
                counted(&read(&directory), name)
            })
            .collect();
        assert!(counts[0] > 0, "{name}: {counts:?}");
        assert_eq!(counts[0], counts[1], "{name}");
    }
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn the_engines_follow_children_and_threads_alike() {
    let (ptrace, bpf) = engines("signal=!SIGCHLD", "family");
    let joined = Regex::new(r"^futex\(.*FUTEX_WAIT_BITSET").expect("regex");
    let threads = |trace: &str| {
        threads(trace)
            .into_iter()
            .map(|lines| {
                lines
                    .into_iter()
                    .filter(|line| !joined.is_match(line))
                    .collect::<Vec<_>>()
            })
            .collect::<BTreeSet<_>>()
    };

    let (ours, theirs) = (threads(&bpf), threads(&ptrace));
    assert_eq!(
        ours,
        theirs,
        "only BPF:\n{:#?}\nonly ptrace:\n{:#?}",
        ours.difference(&theirs).collect::<Vec<_>>(),
        theirs.difference(&ours).collect::<Vec<_>>()
    );
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_recording_holds_its_calls_beside_its_samples() {
    let scratch = ScratchDir::new("syscalls-record");

    let calls = |directory: &Path| {
        let mut calls = BTreeMap::new();
        for event in read(directory).syscalls().events {
            if let TraceEvent::Call(call) = &event.event {
                assert!(event.stack.is_some(), "{call:?} has no stack");
                let failed = call.outcome.raw().is_some_and(|ret| ret < 0);
                *calls.entry((call.call.number, failed)).or_insert(0) += 1;
            }
        }

        calls
    };

    let filter = ["--syscall-filter", "trace=write,getppid"];
    let ptrace = below(&scratch, "ptrace");
    let ptrace_code = recorded(
        &ptrace,
        &[&["--allow-stopping"][..], &filter].concat(),
        &fixture(),
        &["family"],
    );
    let bpf = below(&scratch, "bpf");
    let bpf_code = recorded(&bpf, &filter, &fixture(), &["family"]);
    assert_eq!(bpf_code, ptrace_code);
    assert_eq!(calls(&bpf), calls(&ptrace));

    let (lines, _) = succeeds(&bpf, &["profile", "trace.usprof"]);
    assert!(lines.contains(" samples ("), "{lines}");
    assert!(lines.contains(" system calls, "), "{lines}");
}
#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_recording_keeps_only_the_calls_its_filter_selects() {
    let directory = ScratchDir::new("syscalls-record-filter");
    let profile = record_load(
        directory.path(),
        "failed.usprof",
        &["--syscall-filter", "trace=openat status=failed"],
        1,
        50,
    );
    assert_eq!(
        profile.setting("syscall filter"),
        Some("trace=openat status=failed")
    );

    let calls: Vec<_> = profile
        .syscalls()
        .events
        .into_iter()
        .filter_map(|event| match event.event {
            microscope::syscalls::TraceEvent::Call(call) => Some(call),
            _ => None,
        })
        .collect();
    assert!(!calls.is_empty());
    assert!(
        calls.iter().all(|call| call.call.name() == Some("openat")
            && call.outcome.raw().is_some_and(|ret| ret < 0)),
        "{calls:#?}"
    );
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_production_recording_counts_every_call_and_keeps_none() {
    let directory = ScratchDir::new("syscalls-record-counts");
    let counted = record_load(
        directory.path(),
        "prod.usprof",
        &["--preset", "prod"],
        2,
        100,
    );
    let streamed = record_load(
        directory.path(),
        "dev.usprof",
        &["--syscalls", "calls"],
        2,
        100,
    );
    assert_eq!(counted.setting("syscalls"), Some("counts"));

    let quick: Vec<_> = counted
        .syscalls()
        .events
        .into_iter()
        .filter(|event| matches!(&event.event, TraceEvent::Call(call) if !call.flags.kept()))
        .collect();
    assert!(quick.is_empty(), "{quick:#?}");

    let per_call = |profile: &microscope::profiler::Profile| -> BTreeMap<String, u64> {
        profile
            .syscalls()
            .stats()
            .per_call()
            .into_iter()
            .filter(|(call, _)| matches!(call.name(), Some("openat" | "read" | "close")))
            .map(|(call, stats)| (call.name().unwrap_or("?").to_owned(), stats.calls))
            .collect()
    };
    let counts = per_call(&counted);
    assert!(counts["read"] >= 200, "{counts:?}");
    assert_eq!(counts, per_call(&streamed));
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_counting_recording_counts_each_threads_calls() {
    let directory = ScratchDir::new("syscalls-record-threads");

    let prod = record_load(
        directory.path(),
        "prod.usprof",
        &["--preset", "prod"],
        3,
        100,
    );
    let prod_syscalls = prod.syscalls();
    let prod_reads: BTreeMap<_, u64> = prod_syscalls
        .counted
        .by_call
        .iter()
        .filter(|((_, _, call), _)| call.name() == Some("read"))
        .map(|(&(process, thread, _), stats)| ((process, thread), stats.calls))
        .collect();
    assert_eq!(prod_reads.len(), 1, "{prod_reads:?}");
    let (&(prod_proc, prod_tid), &prod_count) = prod_reads.iter().next().expect("one row");
    assert_eq!(prod_tid.get(), 0, "prod stats collapse to process level");
    assert!(prod_count >= 300, "{prod_reads:?}");
    let prod_total = prod_syscalls
        .stats()
        .per_call()
        .into_iter()
        .find(|(call, _)| call.name() == Some("read"))
        .map(|(_, stats)| stats.calls);
    assert_eq!(prod_total, Some(prod_count));
    let _ = prod_proc;

    let dev = record_load(
        directory.path(),
        "dev.usprof",
        &[
            "--preset",
            "dev",
            "--syscalls",
            "calls",
            "--set",
            "record.syscall-cap=1",
        ],
        3,
        100,
    );
    let dev_syscalls = dev.syscalls();
    let dev_stats = dev_syscalls.stats();
    let dev_reads: BTreeMap<_, u64> = dev_stats
        .by_call
        .iter()
        .filter(|((_, _, call), _)| call.name() == Some("read"))
        .map(|(&(process, thread, _), stats)| ((process, thread), stats.calls))
        .collect();
    let processes: BTreeSet<_> = dev_reads.keys().map(|&(process, _)| process).collect();
    assert_eq!(processes.len(), 1, "{dev_reads:?}");
    let process = processes.into_iter().next().expect("one process");
    let workers: Vec<u64> = dev_reads
        .iter()
        .filter(|&(&(_, thread), _)| thread.get() != process.get())
        .map(|(_, &count)| count)
        .collect();
    assert_eq!(workers, [100, 100], "{dev_reads:?}");
    assert!(
        dev_reads
            .get(&(process, microscope::syscalls::Tid::new(process.get())))
            .is_some_and(|&count| count >= 100),
        "{dev_reads:?}"
    );
    let dev_total = dev_stats
        .per_call()
        .into_iter()
        .find(|(call, _)| call.name() == Some("read"))
        .map(|(_, stats)| stats.calls);
    assert_eq!(dev_total, Some(dev_reads.values().sum()));
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn over_budget_a_recording_sheds_calls_before_samples() {
    let directory = ScratchDir::new("syscalls-record-ladder");
    let program = ["4", "70000", "25000"].map(str::to_owned);
    let profile = record_fixture(
        directory.path(),
        "prod.usprof",
        &["--preset", "prod", "--syscalls", "calls"],
        "syscall-load",
        &program,
    );

    let changes = profile.budget_changes();
    let gave_up: Vec<&str> = changes
        .iter()
        .filter_map(|(_, text)| text.strip_prefix("gave up "))
        .collect();
    let rungs = [
        "system call stacks",
        "15 of every 16 system calls",
        "every system call that neither failed nor was slow",
    ];
    assert!(gave_up.len() >= rungs.len(), "{changes:#?}");
    for (text, rung) in gave_up.iter().zip(rungs) {
        assert!(text.starts_with(rung), "{changes:#?}");
    }

    let (shed_at, _) = changes
        .iter()
        .find(|(_, text)| text.starts_with("gave up every system call"))
        .expect("the last rung");
    let late: Vec<_> = profile
        .syscalls()
        .events
        .into_iter()
        .filter_map(|event| match event.event {
            microscope::syscalls::TraceEvent::Call(call)
                if call.time() > shed_at.cast_unsigned() + 500_000_000 =>
            {
                Some(call)
            }
            _ => None,
        })
        .filter(|call| matches!(call.call.name(), Some("openat" | "read" | "close")))
        .collect();
    assert!(
        late.iter().all(|call| call.flags.kept()),
        "{:?}",
        late.first()
    );

    let counts = profile.syscalls().stats().per_call();
    let closes = counts
        .iter()
        .find(|(call, _)| call.name() == Some("close"))
        .map_or(0, |(_, stats)| stats.calls);
    // On a miss, say whether the closes went missing from the kernel's
    // counts or from the streamed calls.
    let syscalls = profile.syscalls();
    let in_counts = syscalls
        .counted
        .per_call()
        .iter()
        .find(|(call, _)| call.name() == Some("close"))
        .map_or(0, |(_, stats)| stats.calls);
    let fewest = if syscalls.lost.skipped == 0 {
        280_000
    } else {
        0
    };
    assert!(
        (fewest..280_020).contains(&closes),
        "{closes} closes: {in_counts} counted in the kernel, {} streamed; lost {:?}",
        closes - in_counts,
        syscalls.lost
    );
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; run with just test-bpf"]
fn a_production_recording_holds_its_budget_under_a_busy_load() {
    let directory = ScratchDir::new("syscalls-record-budget");
    let mut recording = Command::new(launcher())
        .env_clear()
        .arg(support::microscope_bin())
        .args([
            "record",
            "-o",
            "prod.usprof",
            "--preset",
            "prod",
            "--syscalls",
            "calls",
            "--",
        ])
        .arg(Scenario::fixture("syscall-load"))
        .args(["4", "133000", "25000"])
        .current_dir(directory.path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .expect("run microscope record");

    let pid = recording.id();
    let mut used = Vec::new();
    while recording.try_wait().expect("microscope runs").is_none() {
        let now = nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC)
            .expect("a monotonic clock");
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        let ticks: Option<u64> = stat.rsplit_once(") ").map(|(_, fields)| {
            fields
                .split(' ')
                .skip(11)
                .take(2)
                .map(|field| field.parse::<u64>().unwrap_or(0))
                .sum()
        });
        if let Some(ticks) = ticks {
            used.push((now.tv_sec() * 1_000_000_000 + now.tv_nsec(), ticks));
        }
        std::thread::sleep(Duration::from_millis(250)); // sleep-ok: workload
    }

    let output = recording.wait_with_output().expect("microscope ends");
    assert!(output.status.success(), "{}", text(&output.stderr));
    let profile = microscope::profiler::Profile::read(&directory.path().join("prod.usprof"))
        .expect("the capture reads")
        .profile;
    let changes = profile.budget_changes();

    let settled = changes
        .iter()
        .filter(|(_, text)| text.starts_with("gave up"))
        .map(|(time, _)| time + 2_000_000_000)
        .max()
        .expect("the ladder gave something up");
    // Exclude the final 2 s of post-exit drain/symbolization/write-out so
    // the window measures steady-state recording CPU under load.
    let ended = used
        .last()
        .map_or(0, |(time, _)| time.saturating_sub(2_000_000_000));
    let window: Vec<_> = used
        .iter()
        .filter(|(time, _)| (settled..=ended).contains(time))
        .collect();
    let (Some((began, before)), Some((until, after))) = (window.first(), window.last()) else {
        panic!("no time left after the ladder settled: {changes:#?}");
    };
    assert!(until - began >= 3_000_000_000, "{changes:#?}");

    #[expect(clippy::cast_precision_loss, reason = "a few hundred ticks")]
    let share = (after - before) as f64 / 100.0 / ((until - began) as f64 / 1e9);
    assert!(
        share < 0.02,
        "microscope used {:.2}% of a CPU: {changes:#?}",
        share * 100.0
    );
}
