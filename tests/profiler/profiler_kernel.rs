use crate::support;

use std::process::{Command, Stdio};

use microscope::profiler::{CallTree, Granularity, Keys, Profile, Query, StackView};
use microscope::syscalls::TraceEvent;
use support::{Scenario, ScratchDir};

#[test]
fn kernel_sampling_without_privileges_explains_how_to_enable_it() {
    let status = std::fs::read_to_string("/proc/self/status").expect("own capabilities");
    let caps = status
        .lines()
        .find_map(|line| line.strip_prefix("CapEff:\t"))
        .and_then(|value| u64::from_str_radix(value, 16).ok())
        .expect("capability bits");
    if caps & (1 << 21) != 0 || caps & ((1 << 38) | (1 << 39)) == ((1 << 38) | (1 << 39)) {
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum SyscallPhase {
    Outside,
    Inside { denied_errno: Option<i32> },
}

#[derive(Debug, Default)]
struct Paranoid2Run {
    exit_code: i32,
    stderr: String,
    perf_opens: usize,
    perf_denied: usize,
}

const ATTR_FLAG_EXCLUDE_KERNEL: u64 = 1 << 5;

/// Whether `kernel.perf_event_paranoid = 2` refuses this event without `CAP_PERFMON`.
const fn paranoid_2_forbids(kind: u32, flags: u64, pid: i32) -> bool {
    const PERF_TYPE_TRACEPOINT: u32 = 2;
    const ATTR_FLAG_NAMESPACES: u64 = 1 << 28;

    kind == PERF_TYPE_TRACEPOINT
        || (flags & ATTR_FLAG_EXCLUDE_KERNEL) == 0
        || (flags & ATTR_FLAG_NAMESPACES) != 0
        || pid == -1
}

fn check_perf_event_open_paranoid_2(
    tid: nix::unistd::Pid,
    regs: &mut nix::libc::user_regs_struct,
    run: &mut Paranoid2Run,
) -> Option<i32> {
    use nix::libc;
    use nix::sys::ptrace;
    use nix::sys::uio::{RemoteIoVec, process_vm_readv};
    use std::io::IoSliceMut;

    if regs.orig_rax != libc::SYS_perf_event_open.cast_unsigned() {
        return None;
    }

    run.perf_opens += 1;
    let mut attr = [0_u8; 48];
    let remote = [RemoteIoVec {
        base: usize::try_from(regs.rdi).expect("attr pointer"),
        len: attr.len(),
    }];
    let mut local = [IoSliceMut::new(&mut attr)];
    let read = process_vm_readv(tid, &mut local, &remote).expect("read perf_event_attr");
    assert_eq!(read, attr.len());

    let kind = u32::from_ne_bytes([attr[0], attr[1], attr[2], attr[3]]);
    let flags = u64::from_ne_bytes([
        attr[40], attr[41], attr[42], attr[43], attr[44], attr[45], attr[46], attr[47],
    ]);
    #[expect(clippy::cast_possible_truncation)]
    let target_pid = regs.rsi.cast_signed() as i32;
    if !paranoid_2_forbids(kind, flags, target_pid) {
        return None;
    }

    run.perf_denied += 1;
    regs.orig_rax = u64::MAX;
    ptrace::setregs(tid, *regs).expect("skip forbidden perf_event_open");
    Some(libc::EACCES)
}

/// Runs `microscope <args>` under a `ptrace` syscall supervisor that enforces
/// the Linux kernel's unprivileged `kernel.perf_event_paranoid = 2` policy on
/// every `perf_event_open` call across all threads, without mutating host sysctls.
fn run_microscope_under_paranoid_2(
    cwd: &std::path::Path,
    args: &[&std::ffi::OsStr],
) -> Paranoid2Run {
    use nix::sys::ptrace;
    use nix::sys::wait::{WaitPidFlag, WaitStatus, waitpid};
    use nix::unistd::Pid;
    use std::collections::HashMap;
    use std::io::Write as _;

    let stdout_path = cwd.join("paranoid2.stdout");
    let stderr_path = cwd.join("paranoid2.stderr");
    let stdout_file = std::fs::File::create(&stdout_path).expect("create stdout capture");
    let stderr_file = std::fs::File::create(&stderr_path).expect("create stderr capture");

    let bin = crate::support::microscope_bin();
    let mut child = Command::new("sh")
        .args(["-c", "read -r _ && exec \"$@\"", "_"])
        .arg(&bin)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(stdout_file))
        .stderr(Stdio::from(stderr_file))
        .spawn()
        .expect("spawn held microscope wrapper");

    let main_pid = Pid::from_raw(i32::try_from(child.id()).expect("child pid"));
    ptrace::seize(
        main_pid,
        ptrace::Options::PTRACE_O_TRACESYSGOOD
            | ptrace::Options::PTRACE_O_TRACECLONE
            | ptrace::Options::PTRACE_O_TRACEEXEC,
    )
    .expect("seize microscope wrapper");
    ptrace::interrupt(main_pid).expect("interrupt microscope wrapper");
    match waitpid(main_pid, None).expect("wait for initial stop") {
        WaitStatus::PtraceEvent(pid, _, _) => assert_eq!(pid, main_pid),
        other => panic!("unexpected initial wait status: {other:?}"),
    }

    let mut threads = HashMap::from([(main_pid, SyscallPhase::Outside)]);
    ptrace::syscall(main_pid, None).expect("start syscall tracing");

    let mut stdin = child.stdin.take().expect("wrapper stdin");
    stdin.write_all(b"\n").expect("release wrapper into exec");
    drop(stdin);

    let mut run = Paranoid2Run {
        exit_code: -1,
        ..Paranoid2Run::default()
    };

    while !threads.is_empty() {
        let waited = match waitpid(None, Some(WaitPidFlag::__WALL)) {
            Ok(waited) => waited,
            Err(nix::errno::Errno::EINTR) => continue,
            Err(nix::errno::Errno::ECHILD) => break,
            Err(err) => panic!("waitpid failed: {err}"),
        };
        match waited {
            WaitStatus::PtraceSyscall(tid) => {
                let phase = threads.entry(tid).or_insert(SyscallPhase::Outside);
                match *phase {
                    SyscallPhase::Outside => {
                        let mut regs = ptrace::getregs(tid).expect("getregs on syscall enter");
                        let denied_errno =
                            check_perf_event_open_paranoid_2(tid, &mut regs, &mut run);
                        *phase = SyscallPhase::Inside { denied_errno };
                        let _ = ptrace::syscall(tid, None);
                    }
                    SyscallPhase::Inside { denied_errno } => {
                        if let Some(errno) = denied_errno {
                            let mut regs = ptrace::getregs(tid).expect("getregs on syscall exit");
                            regs.rax = (-i64::from(errno)).cast_unsigned();
                            ptrace::setregs(tid, regs).expect("inject EACCES on syscall exit");
                        }
                        *phase = SyscallPhase::Outside;
                        let _ = ptrace::syscall(tid, None);
                    }
                }
            }
            WaitStatus::PtraceEvent(tid, _, _) => {
                threads.entry(tid).or_insert(SyscallPhase::Outside);
                let _ = ptrace::syscall(tid, None);
            }
            WaitStatus::Stopped(tid, sig) => {
                if threads.contains_key(&tid) {
                    let _ = ptrace::syscall(tid, Some(sig));
                }
            }
            WaitStatus::Exited(tid, code) => {
                if threads.remove(&tid).is_some() && tid == main_pid {
                    run.exit_code = code;
                }
            }
            WaitStatus::Signaled(tid, sig, _) => {
                if threads.remove(&tid).is_some() && tid == main_pid {
                    run.exit_code = 128 + (sig as i32);
                }
            }
            WaitStatus::StillAlive | WaitStatus::Continued(_) => {}
        }
    }

    let _ = child.wait();
    run.stderr = std::fs::read_to_string(&stderr_path).unwrap_or_default();
    run
}

#[test]
fn unprivileged_recording_succeeds_under_perf_event_paranoid_2() {
    use std::ffi::OsStr;

    // No recording below is denied anything, so check that something would be.
    assert!(paranoid_2_forbids(0, 0, 7));
    assert!(!paranoid_2_forbids(0, ATTR_FLAG_EXCLUDE_KERNEL, 7));

    let scratch = ScratchDir::new("profiler-paranoid-2");
    let fixture = Scenario::fixture("profile-stacks-gcc-o0");

    // 1. Default `microscope record` launch (dev preset + sideband + PMU probe).
    let launched_out = scratch.path().join("launched.usprof");
    let launched = run_microscope_under_paranoid_2(
        scratch.path(),
        &[
            OsStr::new("record"),
            OsStr::new("-o"),
            launched_out.as_os_str(),
            OsStr::new("--"),
            fixture.as_os_str(),
            OsStr::new("300000"),
        ],
    );
    assert_eq!(
        launched.exit_code, 0,
        "record launch failed under paranoid=2 (opens={}, denied={}):\n{}",
        launched.perf_opens, launched.perf_denied, launched.stderr
    );
    assert!(
        launched.perf_opens >= 2,
        "expected primary + sideband perf_event_open calls, saw {}",
        launched.perf_opens
    );
    assert_eq!(
        launched.perf_denied, 0,
        "unexpected kernel-scoped perf_event_open during user recording:\n{}",
        launched.stderr
    );
    let profile = Profile::read(&launched_out)
        .expect("read launched recording")
        .profile;
    assert!(
        profile
            .stacks()
            .iter()
            .any(|s| s.functions.iter().any(|f| f == "middle" || f == "outer")),
        "missing symbolized user stacks under paranoid=2: {:?}",
        profile.stacks()
    );

    // 2. Live PID attach (`Events::attach_starting` sideband path).
    let mut target = Command::new(&fixture)
        .arg("500000000")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn attach target");
    let pid_arg = target.id().to_string();
    let attached_out = scratch.path().join("attached.usprof");
    let attached = run_microscope_under_paranoid_2(
        scratch.path(),
        &[
            OsStr::new("record"),
            OsStr::new("--preset"),
            OsStr::new("prod"),
            OsStr::new("--duration"),
            OsStr::new("80ms"),
            OsStr::new("-p"),
            OsStr::new(&pid_arg),
            OsStr::new("-o"),
            attached_out.as_os_str(),
        ],
    );
    let _ = target.kill();
    let _ = target.wait();
    assert_eq!(
        attached.exit_code, 0,
        "record attach failed under paranoid=2 (opens={}, denied={}):\n{}",
        attached.perf_opens, attached.perf_denied, attached.stderr
    );
    assert!(attached.perf_opens >= 2);
    assert_eq!(attached.perf_denied, 0);
    assert!(attached_out.exists());

    // 3. `--kernel-stacks` is refused before it opens anything or runs the program.
    let denied_out = scratch.path().join("kernel-denied.usprof");
    let denied = run_microscope_under_paranoid_2(
        scratch.path(),
        &[
            OsStr::new("record"),
            OsStr::new("--kernel-stacks"),
            OsStr::new("-o"),
            denied_out.as_os_str(),
            OsStr::new("--"),
            OsStr::new("/bin/true"),
        ],
    );
    assert_ne!(denied.exit_code, 0);
    assert_eq!(denied.perf_opens, 0);
    assert!(
        denied.stderr.contains("CAP_PERFMON") || denied.stderr.contains("perf_event_paranoid"),
        "expected remediation message, got:\n{}",
        denied.stderr
    );
}

#[test]
#[ignore = "needs CAP_BPF and CAP_PERFMON; use MICROSCOPE_BPF_LAUNCHER"]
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
        if kernel {
            command.arg("--kernel-stacks");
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

    let default = &profiles[0];
    assert!(default.stacks().iter().all(|stack| {
        stack
            .functions
            .iter()
            .all(|name| !name.starts_with("[kernel"))
    }));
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
        .args(["report", "--focus", "[kernel: read]", "--invert", "--tree"])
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
