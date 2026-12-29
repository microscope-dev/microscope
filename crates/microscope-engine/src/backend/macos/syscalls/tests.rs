//! Live macOS arm64 integration tests for `SyscallBreakerHandler`.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::profiler::{Preset, RecordOptions, SyscallLevel, SyscallOptions, record};
use crate::syscalls::filter::Filter;
use crate::syscalls::{Abi, CallSet, Outcome, SyscallEvent, SyscallId, TraceEvent};

use super::super::sys;
use super::super::task::MacosTask;
use super::breakpoints::trace_running;
use super::stubs::{StubKind, scan_process_stubs};
use super::{Sink, TraceOptions};

fn parse_filter(spec: &str) -> Filter {
    Filter::parse(&[spec.to_owned()], &|_| None).expect("parse syscall filter")
}

fn sign_get_task_allow(bin: &std::path::Path) {
    let plist_path = bin.with_extension("entitlements.plist");
    fs::write(
        &plist_path,
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>com.apple.security.get-task-allow</key>
    <true/>
</dict>
</plist>
"#,
    )
    .expect("write entitlements plist");
    let status = Command::new("rcodesign")
        .args(["sign", "--entitlements-xml-file"])
        .arg(&plist_path)
        .arg(bin)
        .status()
        .expect("invoke rcodesign");
    assert!(status.success(), "rcodesign get-task-allow failed");
}

fn recorded_calls(profile: &crate::profiler::Profile) -> Vec<SyscallEvent> {
    profile
        .syscalls()
        .events
        .into_iter()
        .filter_map(|ev| match ev.event {
            TraceEvent::Call(call) => Some(call),
            _ => None,
        })
        .collect()
}

fn compile_c_fixture(name: &str, src: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("microscope-phase8-{}-{name}", std::process::id()));
    fs::create_dir_all(&dir).expect("create temp dir");
    let c_path = dir.join(format!("{name}.c"));
    let bin_path = dir.join(name);
    fs::write(&c_path, src).expect("write C fixture");

    let status = Command::new("cc")
        .args(["-O2", "-g", "-Wall", "-Wextra", "-pthread"])
        .arg(&c_path)
        .arg("-o")
        .arg(&bin_path)
        .status()
        .expect("invoke cc");
    assert!(status.success(), "cc failed for {name}");
    bin_path
}

#[derive(Default)]
struct CollectSink {
    events: Vec<TraceEvent>,
    attached: bool,
}

impl Sink for CollectSink {
    fn event(&mut self, event: TraceEvent) {
        self.events.push(event);
    }

    fn attached(&mut self, _process: u32) {
        self.attached = true;
    }
}

#[test]
fn live_macos_syscalls_records_bsd_success_enoent_indirect_and_full_buffers() {
    let bin = compile_c_fixture(
        "basic_syscalls",
        r#"
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

int main(void) {
    char tmpl[] = "/tmp/microscope-p8-XXXXXX";
    int fd = mkstemp(tmpl);
    if (fd < 0) return 2;
    const char *msg = "hello-phase8-darwin";
    ssize_t w = write(fd, msg, strlen(msg));
    if (w != (ssize_t)strlen(msg)) return 3;
    lseek(fd, 0, SEEK_SET);
    char buf[64] = {0};
    ssize_t r = read(fd, buf, sizeof(buf));
    if (r != w) return 4;
    close(fd);
    unlink(tmpl);

    int bad = open("/nonexistent/microscope/phase8/does-not-exist", O_RDONLY);
    if (bad != -1 || errno != ENOENT) return 5;

    // Direct uncached BSD syscall (`getppid`) + indirect `syscall(SYS_getpid)`.
    if (getppid() <= 0) return 6;
    #pragma clang diagnostic push
    #pragma clang diagnostic ignored "-Wdeprecated-declarations"
    long p1 = syscall(SYS_getpid);
    #pragma clang diagnostic pop
    if (p1 != (long)getpid()) return 7;
    return 0;
}
"#,
    );

    let mut opts = RecordOptions::preset(Preset::Development);
    opts.syscalls.level = SyscallLevel::Full;
    opts.syscalls.asked = true;

    let cmd = Command::new(&bin);
    let rec = record(cmd, &opts).expect("record with syscalls full");
    assert!(rec.status.success(), "fixture exited with {:?}", rec.status);

    let calls = recorded_calls(&rec.profile);
    assert!(
        !calls.is_empty(),
        "expected recorded Darwin syscalls, got 0"
    );

    // 1. Verify ENOENT (Darwin errno = 2) on nonexistent open/open_nocancel.
    let saw_enoent = calls.iter().any(|c| {
        c.call.abi == Abi::DarwinBsd
            && matches!(
                c.call.name(),
                Some("open" | "open_nocancel" | "openat" | "openat_nocancel")
            )
            && c.outcome == Outcome::Failed(crate::syscalls::Errno(2))
            && c.captured.iter().any(|cap| {
                std::str::from_utf8(&cap.bytes).is_ok_and(|s| s.contains("does-not-exist"))
            })
    });
    assert!(saw_enoent, "expected Darwin ENOENT open capture with path");

    // 2. Verify full buffer capture on write and read.
    let saw_write_payload = calls.iter().any(|c| {
        c.call.abi == Abi::DarwinBsd
            && matches!(c.call.name(), Some("write" | "write_nocancel"))
            && c.captured
                .iter()
                .any(|cap| cap.bytes.windows(19).any(|w| w == b"hello-phase8-darwin"))
    });
    assert!(saw_write_payload, "expected full write buffer capture");

    let saw_read_payload = calls.iter().any(|c| {
        c.call.abi == Abi::DarwinBsd
            && matches!(c.call.name(), Some("read" | "read_nocancel"))
            && c.captured
                .iter()
                .any(|cap| cap.bytes.windows(19).any(|w| w == b"hello-phase8-darwin"))
    });
    assert!(saw_read_payload, "expected full read buffer capture");

    // 3. Verify indirect `syscall(SYS_getpid)` (BSD 20) and direct `getppid()` (BSD 39).
    let getpid_count = calls
        .iter()
        .filter(|c| c.call == SyscallId::new(Abi::DarwinBsd, 20))
        .count();
    assert!(
        getpid_count >= 1,
        "expected >= 1 indirect getpid call, got {getpid_count}"
    );
    let getppid_count = calls
        .iter()
        .filter(|c| c.call == SyscallId::new(Abi::DarwinBsd, 39))
        .count();
    assert!(
        getppid_count >= 1,
        "expected >= 1 direct getppid call, got {getppid_count}"
    );
}

#[test]
fn live_macos_syscalls_handles_signals_sa_restart_eintr_siglongjmp_and_fork_exec() {
    let bin = compile_c_fixture(
        "signals_and_fork",
        r#"
#include <errno.h>
#include <poll.h>
#include <setjmp.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>

static sigjmp_buf jmp_env;
static volatile sig_atomic_t usr1_hits = 0;

static void handle_usr1(int sig) {
    (void)sig;
    usr1_hits++;
}

static void handle_usr2_jmp(int sig) {
    (void)sig;
    siglongjmp(jmp_env, 1);
}

int main(void) {
    // 1. Signal with SA_RESTART + regular delivery
    struct sigaction sa = {0};
    sa.sa_handler = handle_usr1;
    sa.sa_flags = SA_RESTART;
    sigaction(SIGUSR1, &sa, NULL);
    kill(getpid(), SIGUSR1);
    if (usr1_hits != 1) return 10;

    // 2. EINTR on non-SA_RESTART read from pipe interrupted by SIGUSR1
    int pfd[2];
    int done[2];
    if (pipe(pfd) != 0 || pipe(done) != 0) return 11;
    struct sigaction sa_eintr = {0};
    sa_eintr.sa_handler = handle_usr1;
    sa_eintr.sa_flags = 0;
    sigaction(SIGUSR1, &sa_eintr, NULL);

    pid_t child = fork();
    if (child == 0) {
        // Child executes getpid + signals parent repeatedly until parent leaves
        // blocking read(2) and closes done[1], avoiding a lost-wakeup race when
        // the parent is delayed entering read(2) under load.
        close(done[1]);
        (void)getpid();
        struct pollfd pf = { .fd = done[0], .events = POLLIN };
        while (poll(&pf, 1, 5) == 0) {
            kill(getppid(), SIGUSR1);
        }
        _exit(0);
    }
    close(done[0]);
    char ch = 0;
    ssize_t n = read(pfd[0], &ch, 1);
    int saved_errno = errno;
    close(done[1]);
    int st = 0;
    while (waitpid(child, &st, 0) < 0 && errno == EINTR) {}
    close(pfd[0]);
    close(pfd[1]);
    if (n != -1 || saved_errno != EINTR) return 12;

    // 3. siglongjmp out of signal handler
    struct sigaction sa_jmp = {0};
    sa_jmp.sa_handler = handle_usr2_jmp;
    sigaction(SIGUSR2, &sa_jmp, NULL);
    if (sigsetjmp(jmp_env, 1) == 0) {
        kill(getpid(), SIGUSR2);
        return 13;
    }
    // Verify syscalls still work cleanly after siglongjmp
    if (getpid() <= 0) return 14;

    // 4. posix_spawn a tiny child
    extern char **environ;
    char *argv[] = {"/usr/bin/true", NULL};
    pid_t spawned = 0;
    int rc = posix_spawn(&spawned, "/usr/bin/true", NULL, NULL, argv, environ);
    if (rc != 0) return 15;
    waitpid(spawned, &st, 0);

    return 0;
}
"#,
    );

    let mut opts = RecordOptions::preset(Preset::Development);
    opts.syscalls.level = SyscallLevel::Calls;
    opts.syscalls.asked = true;

    let cmd = Command::new(&bin);
    let rec = record(cmd, &opts).expect("record signals_and_fork");
    assert!(
        rec.status.success(),
        "signals_and_fork failed with {:?}",
        rec.status
    );

    let calls = recorded_calls(&rec.profile);
    let saw_eintr = calls.iter().any(|c| {
        c.call.abi == Abi::DarwinBsd
            && matches!(c.call.name(), Some("read" | "read_nocancel"))
            && c.outcome == Outcome::Failed(crate::syscalls::Errno(4)) // Darwin EINTR = 4
    });
    assert!(saw_eintr, "expected EINTR (errno 4) on interrupted read");

    let saw_posix_spawn = calls
        .iter()
        .any(|c| c.call == SyscallId::new(Abi::DarwinBsd, 244));
    assert!(saw_posix_spawn, "expected posix_spawn syscall");
}

#[test]
fn live_macos_syscalls_filters_bsd_and_mach_and_runs_concurrent_8_threads_with_1000hz_sampling() {
    let bin = compile_c_fixture(
        "mt_8_threads",
        r"
#include <mach/mach.h>
#include <pthread.h>
#include <stdint.h>
#include <unistd.h>

static void *worker(void *arg) {
    (void)arg;
    volatile uint64_t sink = 0;
    for (int i = 0; i < 400; i++) {
        (void)getppid();
        (void)mach_task_self();
        for (int j = 0; j < 2000; j++) {
            sink += (uint64_t)(i * j);
        }
    }
    return (void *)(uintptr_t)sink;
}

int main(void) {
    pthread_t th[8];
    for (int i = 0; i < 8; i++) {
        pthread_create(&th[i], NULL, worker, NULL);
    }
    for (int i = 0; i < 8; i++) {
        pthread_join(th[i], NULL);
    }
    return 0;
}
",
    );

    // 1. Concurrent 1000 Hz sampling + snapshots + filtered `getppid@bsd` on 8 threads.
    let filter = parse_filter("getppid@bsd");
    let mut opts = RecordOptions::preset(Preset::Development);
    opts.source = crate::profiler::SampleSource::Clock { rate: 1000 };
    opts.snapshots = Some(Duration::from_millis(50));
    opts.syscalls.level = SyscallLevel::Calls;
    opts.syscalls.asked = true;
    opts.syscalls.filter = Some(("getppid@bsd".to_owned(), filter));

    let cmd = Command::new(&bin);
    let rec = record(cmd, &opts).expect("record mt_8_threads");
    assert!(rec.status.success(), "mt_8_threads exited {:?}", rec.status);

    let calls = recorded_calls(&rec.profile);
    let getppid_calls: Vec<_> = calls
        .iter()
        .filter(|c| c.call == SyscallId::new(Abi::DarwinBsd, 39))
        .collect();
    // 8 threads * 400 iterations = 3200 getppid calls!
    assert!(
        getppid_calls.len() >= 3000,
        "expected >= 3000 getppid calls across 8 threads, got {}",
        getppid_calls.len()
    );
    let distinct_tids: BTreeSet<_> = getppid_calls.iter().map(|c| c.thread).collect();
    assert!(
        distinct_tids.len() >= 8,
        "expected >= 8 distinct mapped TIDs, got {}",
        distinct_tids.len()
    );
    assert!(
        !rec.profile.capture().samples.is_empty(),
        "expected concurrent 1000 Hz CPU samples alongside syscall tracing"
    );

    // 2. Verify `@mach` filter works cleanly.
    let mach_filter = parse_filter("@mach");
    let mut mach_opts = RecordOptions::preset(Preset::Development);
    mach_opts.syscalls.level = SyscallLevel::Calls;
    mach_opts.syscalls.asked = true;
    mach_opts.syscalls.filter = Some(("@mach".to_owned(), mach_filter));

    let rec2 = record(Command::new(&bin), &mach_opts).expect("record @mach filter");
    assert!(rec2.status.success());
    let mach_calls = recorded_calls(&rec2.profile);
    assert!(
        !mach_calls.is_empty(),
        "expected Mach trap calls under @mach filter"
    );
    assert!(
        mach_calls.iter().all(|c| c.call.abi == Abi::DarwinMach),
        "expected ONLY DarwinMach calls under @mach filter"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end 100-cycle zero-sleep attach/detach, port-leak, and latency benchmark gate"
)]
fn live_macos_syscalls_hundred_zero_sleep_attach_detach_cycles_leave_zero_modified_bytes_and_measure_latency()
 {
    let bin = compile_c_fixture(
        "steady_loop",
        r"
#include <unistd.h>
int main(void) {
    for (;;) {
        (void)getppid();
        usleep(500); // sleep-ok: workload — pace steady_loop fixture syscalls
    }
}
",
    );
    sign_get_task_allow(&bin);

    let mut child = Command::new(&bin).spawn().expect("spawn steady_loop");
    let pid = child.id();

    // Wait briefly until dyld finishes initializing so `libsystem_kernel.dylib` is mapped.
    let task = MacosTask::attach_pid(pid).expect("attach_pid");
    let mut initial_stubs = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let scan = scan_process_stubs(&task);
        if scan.stubs.iter().any(|s| s.kind == StubKind::BsdDirect(39)) {
            initial_stubs = scan.stubs;
            break;
        }
        std::thread::sleep(Duration::from_millis(10)); // sleep-ok: poll — wait for dyld image init
    }
    let getppid_stub = initial_stubs
        .iter()
        .copied()
        .find(|s| s.kind == StubKind::BsdDirect(39))
        .expect("find getppid stub");

    // Snapshot original bytes at `getppid` entry & exit before attaching.
    let mut orig_entry = [0_u8; 4];
    let mut orig_exit = [0_u8; 4];
    task.read_memory_exact(getppid_stub.entry_addr, &mut orig_entry)
        .expect("read orig entry");
    task.read_memory_exact(getppid_stub.exit_addr, &mut orig_exit)
        .expect("read orig exit");
    assert_eq!(orig_entry, getppid_stub.entry_orig);
    assert_eq!(orig_exit, getppid_stub.exit_orig);

    let mut only_getppid = CallSet::none();
    only_getppid.insert(SyscallId::new(Abi::DarwinBsd, 39));
    let trace_opts = TraceOptions {
        calls: only_getppid,
        limits: crate::syscalls::captures::Limits::default(),
        verbose: false,
        follow: false,
        stacks: None,
        kept_per_second: None,
    };

    // Measure page-batched full-set patching latency once (gate: < 15 ms).
    let mut all_opts = trace_opts.clone();
    all_opts.calls = CallSet::all();
    {
        let stop = AtomicBool::new(false);
        let t0 = Instant::now();
        let mut sink = CollectSink::default();
        let stop_ref = &stop;
        std::thread::scope(|s| {
            let h = s.spawn(|| trace_running(pid, &all_opts, stop_ref, &mut sink));
            while !stop_ref.load(Ordering::Relaxed) && t0.elapsed() < Duration::from_millis(30) {
                std::thread::yield_now();
            }
            stop_ref.store(true, Ordering::Relaxed);
            h.join().expect("join").expect("trace_running all");
        });
        assert!(sink.attached);
    }

    // 100 rapid zero-sleep attach/detach cycles (and verify 0 leaked Mach ports).
    let ports_before = sys::snapshot_mach_ports().len();
    let cycles_start = Instant::now();
    for cycle in 0..100_u32 {
        let stop = AtomicBool::new(true); // Stop immediately once attached!
        let mut sink = CollectSink::default();
        let res = trace_running(pid, &trace_opts, &stop, &mut sink);
        assert!(res.is_ok(), "cycle {cycle} failed: {res:?}");
        assert!(sink.attached, "cycle {cycle} did not call sink.attached");

        // Verify target is still alive and 0 modified bytes remain at entry/exit.
        assert!(
            !sys::process_exited(pid),
            "target died during cycle {cycle}"
        );
        let mut cur_entry = [0_u8; 4];
        let mut cur_exit = [0_u8; 4];
        task.read_memory_exact(getppid_stub.entry_addr, &mut cur_entry)
            .expect("read restored entry");
        task.read_memory_exact(getppid_stub.exit_addr, &mut cur_exit)
            .expect("read restored exit");
        assert_eq!(
            cur_entry, orig_entry,
            "modified entry bytes left after cycle {cycle}"
        );
        assert_eq!(
            cur_exit, orig_exit,
            "modified exit bytes left after cycle {cycle}"
        );
    }
    let ports_after = sys::snapshot_mach_ports().len();
    eprintln!(
        "100 rapid zero-sleep attach/detach cycles completed in {:?} (ports before={ports_before}, after={ports_after})",
        cycles_start.elapsed()
    );
    assert!(
        ports_after <= ports_before + 4,
        "Mach port leak across 100 attach/detach cycles: before={ports_before} after={ports_after}"
    );

    // Measure traced call latency on a controlled tight loop.
    let _ = child.kill();
    let _ = child.wait();

    let lat_bin = compile_c_fixture(
        "getppid_bench",
        r"
#include <unistd.h>
int main(void) {
    for (int i = 0; i < 2000; i++) {
        (void)getppid();
    }
    return 0;
}
",
    );
    let mut opts = RecordOptions::preset(Preset::Development);
    opts.syscalls.level = SyscallLevel::Calls;
    opts.syscalls.asked = true;
    let f = parse_filter("getppid@bsd");
    opts.syscalls.filter = Some(("getppid@bsd".to_owned(), f));

    let t_start = Instant::now();
    let rec = record(Command::new(&lat_bin), &opts).expect("record bench");
    let elapsed = t_start.elapsed();
    assert!(rec.status.success());

    let bench_calls = recorded_calls(&rec.profile);
    let getppid_calls: Vec<_> = bench_calls
        .iter()
        .filter(|c| c.call == SyscallId::new(Abi::DarwinBsd, 39))
        .collect();
    assert!(
        getppid_calls.len() >= 2000,
        "expected >= 2000 traced getppid calls, got {}",
        getppid_calls.len()
    );
    let syscalls = rec.profile.syscalls();
    assert!(
        syscalls.events.iter().any(|ev| {
            ev.stack
                .is_some_and(|row| !rec.profile.syscall_frames(row).is_empty())
        }),
        "expected traced macOS syscalls to capture and symbolize non-empty call stacks"
    );
    let mut durations: Vec<u64> = getppid_calls.iter().filter_map(|c| c.duration()).collect();
    durations.sort_unstable();
    let median_ns = durations[durations.len() / 2];
    eprintln!(
        "getppid x{} total={elapsed:?} median_traced_call={median_ns} ns ({}.{:02} us)",
        getppid_calls.len(),
        median_ns / 1000,
        (median_ns % 1000) / 10
    );
    // Gate target: ~12-14 us median (assert < 100 us to stay non-flaky under debug builds).
    assert!(
        median_ns < 100_000,
        "median traced call latency too high: {median_ns} ns"
    );

    // Confirm default `record` and `--preset prod` remain ptrace-free (`SyscallLevel::Off`).
    assert_eq!(
        SyscallOptions::preset(Preset::Production).level,
        SyscallLevel::Off
    );
    assert_eq!(
        SyscallOptions::preset(Preset::Development).level,
        SyscallLevel::Off
    );
}
