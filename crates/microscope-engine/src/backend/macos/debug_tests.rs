//! Live macOS arm64 end-to-end debugger tests through the real [`Debugger`]
//! and [`ProcessGroup`] APIs: breakpoints, frames, locals, Mach-O TLV,
//! single-stepping + latency, step-out return values, `ldxr`/`stxr` atomic
//! step-over, hardware watchpoints, 64-thread reconciliation, `dlopen`/`dlclose`
//! via `dyld_image_notifier`, `execve` task-port swap, `posix_spawn`
//! multi-process following, and Mach port leak hygiene.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::{
    BreakpointOptions, BreakpointSpec, DebugFileOptions, Debugger, Evaluation, ExitStatus,
    Expression, FollowMode, FollowPolicy, GroupEvent, ProcessGroup, Program, StepKind, StopReason,
    VariableState, VariableValue, WatchAccess,
};

use super::sys::snapshot_mach_ports;

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "microscope-debug-test-{}-{tag}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn compile_c(dir: &Path, name: &str, src: &str, extra_flags: &[&str]) -> PathBuf {
    let c_path = dir.join(format!("{name}.c"));
    let bin = dir.join(name);
    fs::write(&c_path, src).expect("write C fixture");
    let status = Command::new("clang")
        .args(["-arch", "arm64", "-O0", "-g"])
        .args(extra_flags)
        .arg(&c_path)
        .arg("-o")
        .arg(&bin)
        .status()
        .expect("run clang");
    assert!(status.success(), "clang failed for {name}");
    bin
}

fn compile_dylib(dir: &Path, name: &str, src: &str) -> PathBuf {
    let c_path = dir.join(format!("{name}.c"));
    let dylib = dir.join(format!("lib{name}.dylib"));
    fs::write(&c_path, src).expect("write dylib C fixture");
    let status = Command::new("clang")
        .args(["-arch", "arm64", "-dynamiclib", "-O0", "-g"])
        .arg(&c_path)
        .arg("-o")
        .arg(&dylib)
        .status()
        .expect("run clang -dynamiclib");
    assert!(status.success(), "clang -dynamiclib failed for {name}");
    dylib
}

fn sign_get_task_allow(bin: &Path) {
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

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end live macOS debugger gate exercising breakpoints, unwind, locals, TLV, stepping, and port hygiene"
)]
async fn live_macos_debugger_breakpoints_unwind_locals_tls_stepping_and_port_hygiene() {
    let dir = temp_dir("core");
    let bin = compile_c(
        &dir,
        "calc",
        r"
#include <stdint.h>
volatile uint64_t g_watched = 100;
_Thread_local uint64_t g_tls_counter = 55;

__attribute__((noinline)) uint64_t leaf(uint64_t a, uint64_t b) {
    uint64_t sum = a + b;
    g_watched = sum;
    g_tls_counter += sum;
    return sum + g_tls_counter;
}

__attribute__((noinline)) uint64_t middle(uint64_t x) {
    return leaf(x, x + 5);
}

int main(void) {
    g_tls_counter = 55;
    uint64_t r = middle(20);
    return (r == 145) ? 0 : 1;
}
",
        &[],
    );

    // Warm up one session so one-time runtime thread pools (tokio blocking /
    // rayon) stabilize before checking strict zero Mach-port/uref leakage.
    let run_once = || async {
        let debugger = Debugger::new(&bin).expect("open macOS arm64 binary");
        let handle = debugger.handle();

        // 1. Set breakpoint on `leaf` before launch.
        let bp = handle
            .add_breakpoint(BreakpointSpec::Function("leaf".into()))
            .await
            .expect("add breakpoint on leaf");
        assert_eq!(bp.id.get(), 1);

        // 2. Launch and stop at `leaf`.
        let reason = handle.run().await.expect("launch under macOS preload");
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "expected breakpoint stop at leaf, got {reason:?}"
        );

        // 3. Unwind 3 arm64 frames: leaf -> middle -> main.
        let bt = handle.backtrace().await.expect("arm64 backtrace");
        let names: Vec<String> = bt
            .frames
            .iter()
            .filter_map(|f| f.function.as_ref().map(|func| func.name.to_string()))
            .collect();
        assert!(
            names.len() >= 3 && names[0] == "leaf" && names[1] == "middle" && names[2] == "main",
            "unexpected arm64 backtrace: {names:?}"
        );

        // 4. Inspect locals in `leaf`: a=20, b=25.
        let vars = handle.variables().await.expect("read locals in leaf");
        let find_u64 = |name: &str| {
            vars.variables
                .iter()
                .find(|v| v.name.as_ref() == name)
                .and_then(|v| match &v.state {
                    VariableState::Available {
                        value: VariableValue::Scalar(crate::ScalarValue::Unsigned(u)),
                        ..
                    } => u64::try_from(*u).ok(),
                    _ => None,
                })
        };
        assert_eq!(find_u64("a"), Some(20), "a parameter in leaf: {vars:?}");
        assert_eq!(find_u64("b"), Some(25), "b parameter in leaf: {vars:?}");

        // 5. Evaluate Mach-O TLV thread-local `g_tls_counter` (initial value 55).
        let tls_expr = Expression::parse("g_tls_counter").expect("parse g_tls_counter");
        let tls_eval = handle
            .evaluate(&tls_expr)
            .await
            .expect("evaluate Mach-O TLV g_tls_counter");
        assert!(
            matches!(
                tls_eval,
                Evaluation::Value {
                    value: crate::InspectedValue {
                        state: VariableState::Available {
                            value: VariableValue::Scalar(crate::ScalarValue::Unsigned(55)),
                            ..
                        },
                        ..
                    },
                    ..
                }
            ),
            "expected g_tls_counter == 55, got {tls_eval:?}"
        );

        // 6. Measure single-step latency over 25 instruction steps.
        let mut step_times = Vec::with_capacity(25);
        for _ in 0..25 {
            let t0 = Instant::now();
            let step_reason = handle
                .step(StepKind::Instruction)
                .await
                .expect("instruction step");
            step_times.push(t0.elapsed());
            assert!(
                matches!(step_reason, StopReason::Step { .. }),
                "expected Step stop, got {step_reason:?}"
            );
        }
        step_times.sort();
        let median = step_times[step_times.len() / 2];
        eprintln!("macOS arm64 live single-step median (full Debugger round-trip): {median:?}");
        assert!(
            median < Duration::from_millis(5),
            "expected fast arm64 instruction single-step, got median {median:?}"
        );

        // 7. Continue to clean exit 0.
        let exit_reason = handle.resume().await.expect("continue to exit");
        assert_eq!(
            exit_reason,
            StopReason::Exited(ExitStatus::Code(0)),
            "expected clean exit 0, got {exit_reason:?}"
        );

        debugger.shutdown().await.expect("shutdown debugger");
    };

    run_once().await;
    let ports_before = snapshot_mach_ports();
    let urefs_before: u32 = ports_before.values().sum();
    run_once().await;
    let ports_after = snapshot_mach_ports();
    let urefs_after: u32 = ports_after.values().sum();
    assert_eq!(
        ports_after.len(),
        ports_before.len(),
        "Mach port leak detected: before={} after={}",
        ports_before.len(),
        ports_after.len()
    );
    assert_eq!(
        urefs_after, urefs_before,
        "Mach port urefs leak detected: before={urefs_before} after={urefs_after}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_macos_debugger_watchpoint_catches_write_with_before_after_diff() {
    let dir = temp_dir("watch");
    let bin = compile_c(
        &dir,
        "watch_target",
        r"
#include <stdint.h>
volatile uint64_t g_cell = 111;

__attribute__((noinline)) void trigger_write(void) {
    g_cell = 222;
}

int main(void) {
    trigger_write();
    return (g_cell == 222) ? 0 : 1;
}
",
        &[],
    );

    let debugger = Debugger::new(&bin).expect("open watch_target");
    let handle = debugger.handle();

    let _ = handle
        .add_breakpoint(BreakpointSpec::Function("main".into()))
        .await
        .expect("bp main");
    let _ = handle.run().await.expect("launch watch_target");

    let expr = Expression::parse("g_cell").expect("parse g_cell");
    let wp = handle
        .watch(&expr, WatchAccess::Change)
        .await
        .expect("arm arm64 hardware watchpoint");

    let wp_reason = handle.resume().await.expect("continue to watchpoint");
    let StopReason::Watchpoint { hits } = wp_reason else {
        panic!("expected Watchpoint stop, got {wp_reason:?}");
    };
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].watchpoint, wp.id);
    assert_eq!(
        hits[0].previous.as_deref(),
        Some(&111_u64.to_le_bytes()[..])
    );
    assert_eq!(hits[0].current.as_deref(), Some(&222_u64.to_le_bytes()[..]));

    let exit_reason = handle.resume().await.expect("continue after watchpoint");
    assert_eq!(exit_reason, StopReason::Exited(ExitStatus::Code(0)));

    debugger.shutdown().await.expect("shutdown");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_macos_debugger_atomic_ldxr_stxr_step_over_no_livelock() {
    let dir = temp_dir("atomic");
    let bin = compile_c(
        &dir,
        "atomic_llsc",
        r#"
#include <stdint.h>

__attribute__((noinline)) uint64_t llsc_inc(uint64_t *ptr) {
    uint64_t oldv, tmp;
    uint32_t status;
    __asm__ volatile(
        "1:\n"
        "ldxr %0, [%3]\n"
        "add %1, %0, #1\n"
        "stxr %w2, %1, [%3]\n"
        "cbnz %w2, 1b\n"
        : "=&r"(oldv), "=&r"(tmp), "=&r"(status)
        : "r"(ptr)
        : "memory"
    );
    return oldv + 1;
}

int main(void) {
    uint64_t cell = 41;
    uint64_t res = llsc_inc(&cell);
    return (cell == 42 && res == 42) ? 0 : 1;
}
"#,
        &[],
    );

    let debugger = Debugger::new(&bin).expect("open atomic_llsc");
    let handle = debugger.handle();

    let _ = handle
        .add_breakpoint(BreakpointSpec::Function("llsc_inc".into()))
        .await
        .expect("bp llsc_inc");
    let reason = handle.run().await.expect("launch atomic_llsc");
    assert!(matches!(reason, StopReason::Breakpoint { .. }));

    // Step across the entire `llsc_inc` body (including `ldxr`..`stxr`..`cbnz`).
    // Without atomic sequence step-over, hardware single-stepping clears the
    // exclusive monitor and livelocks forever on `stxr`.
    let mut returned = false;
    for _ in 0..40 {
        let stop = handle
            .step(StepKind::Instruction)
            .await
            .expect("step inside llsc_inc");
        if matches!(stop, StopReason::Exited(_)) {
            returned = true;
            break;
        }
        let bt = handle.backtrace().await.expect("bt");
        if bt
            .frames
            .first()
            .and_then(|f| f.function.as_ref())
            .is_some_and(|func| func.name.as_ref() == "main")
        {
            returned = true;
            break;
        }
    }
    assert!(returned, "stepping over ldxr/stxr sequence livelocked");

    let exit_reason = handle.resume().await.expect("continue after llsc_inc");
    assert_eq!(exit_reason, StopReason::Exited(ExitStatus::Code(0)));

    debugger.shutdown().await.expect("shutdown");
    let _ = fs::remove_dir_all(&dir);
}

/// `-O1` leaves `add` without a prologue, so the step into it lands on the
/// breakpoint's own address.
#[tokio::test]
async fn live_macos_step_onto_a_breakpoint_stops_at_it() {
    let dir = temp_dir("step-onto");
    let bin = compile_c(
        &dir,
        "step_onto",
        r"
__attribute__((noinline)) int add(int a, int b) { return a * 3 + b; }

int main(int argc, char **argv) {
    int total = argc;
    total = add(total, 2);
    return total - 5;
}
",
        &["-O1"],
    );

    let debugger = Debugger::new(&bin).expect("open step_onto");
    let handle = debugger.handle();
    for function in ["main", "add"] {
        handle
            .add_breakpoint(BreakpointSpec::Function(function.into()))
            .await
            .expect("set breakpoint");
    }

    let reason = handle.run().await.expect("launch step_onto");
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{reason:?}"
    );

    let reason = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        handle.step(StepKind::IntoSource),
    )
    .await
    .expect("the step came back")
    .expect("step into add");
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{reason:?}"
    );

    let backtrace = handle.backtrace().await.expect("backtrace");
    let function = backtrace.frames[0].function.as_ref().expect("a function");
    assert_eq!(&*function.name, "add");

    let reason = handle.resume().await.expect("continue");
    assert_eq!(reason, StopReason::Exited(ExitStatus::Code(0)));

    debugger.shutdown().await.expect("shutdown");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_macos_debugger_64_threads_reconcile_and_breakpoint() {
    let dir = temp_dir("threads64");
    let bin = compile_c(
        &dir,
        "threads64",
        r"
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <unistd.h>

static atomic_int g_ready = 0;
static atomic_int g_go = 0;

__attribute__((noinline)) void worker_hit(int idx) {
    (void)idx;
}

static void *worker(void *arg) {
    int idx = (int)(intptr_t)arg;
    atomic_fetch_add(&g_ready, 1);
    while (!atomic_load(&g_go)) {
        usleep(1000); // sleep-ok: workload
    }
    if (idx == 31) {
        worker_hit(idx);
    }
    return NULL;
}

int main(void) {
    pthread_t th[64];
    for (int i = 0; i < 64; i++) {
        pthread_create(&th[i], NULL, worker, (void *)(intptr_t)i);
    }
    while (atomic_load(&g_ready) < 64) {
        usleep(1000); // sleep-ok: workload
    }
    atomic_store(&g_go, 1);
    for (int i = 0; i < 64; i++) {
        pthread_join(th[i], NULL);
    }
    return 0;
}
",
        &["-lpthread"],
    );

    let debugger = Debugger::new(&bin).expect("open threads64");
    let handle = debugger.handle();

    let _ = handle
        .add_breakpoint(BreakpointSpec::Function("worker_hit".into()))
        .await
        .expect("bp worker_hit");
    let reason = handle.run().await.expect("launch threads64");
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "expected breakpoint stop in worker thread 31, got {reason:?}"
    );

    let snap = handle.snapshot().await.expect("snapshot threads64");
    assert!(
        snap.threads.len() >= 2,
        "expected multiple reconciled Darwin threads, got {}",
        snap.threads.len()
    );

    let exit_reason = handle.resume().await.expect("continue threads64 to exit");
    assert_eq!(exit_reason, StopReason::Exited(ExitStatus::Code(0)));

    debugger.shutdown().await.expect("shutdown");
    let _ = fs::remove_dir_all(&dir);
}

/// Starts two threads, then ends them, each when the test creates a file.
const STARTS_THREADS: &str = r#"
#include <fcntl.h>
#include <pthread.h>
#include <stdatomic.h>
#include <unistd.h>
static atomic_int starting = 2;
static void wait_for(const char *name) {
    for (int i = 0; access(name, F_OK) != 0; i++) {
        if (i == 20000) _exit(9);
        usleep(1000); // sleep-ok: workload
    }
}
static void create(const char *name) { close(open(name, O_CREAT | O_WRONLY, 0600)); }
static void *worker(void *arg) {
    if (atomic_fetch_sub(&starting, 1) == 1) create("started");
    wait_for("end");
    return arg;
}
int main(int argc, char **argv) {
    pthread_t threads[2];
    if (chdir(argv[1]) != 0) return 1;
    wait_for("start");
    for (int i = 0; i < 2; i++) pthread_create(&threads[i], NULL, worker, NULL);
    for (int i = 0; i < 2; i++) pthread_join(threads[i], NULL);
    create("ended");
    wait_for("exit");
    return 7;
}
"#;

async fn pause_after_threads_start_and_end(bin: &Path, files: &Path, attached: bool) {
    let create = |name: &str| fs::write(files.join(name), "").expect("create a file");
    let (debugger, child) = if attached {
        let child = Command::new(bin).arg(files).spawn().expect("spawn");
        let pid = crate::ProcessId::new(u64::from(child.id()));
        (Debugger::attach(pid).await.expect("attach"), Some(child))
    } else {
        (Debugger::new(bin).expect("open"), None)
    };
    let handle = debugger.handle();
    let options = crate::LaunchOptions {
        arguments: vec![files.into()],
        ..crate::LaunchOptions::default()
    };
    let mut run = tokio::spawn({
        let handle = handle.clone();
        async move {
            if attached {
                handle.resume().await
            } else {
                handle.run_with(options).await
            }
        }
    });

    for (ask, answer, threads) in [("start", "started", 3), ("end", "ended", 1)] {
        create(ask);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !files.join(answer).exists() {
            assert!(Instant::now() < deadline, "the program never {answer} them");
            tokio::time::sleep(Duration::from_millis(1)).await; // sleep-ok: poll
        }
        handle.pause().await.expect("pause");
        assert_eq!(run.await.expect("join").expect("run"), StopReason::Pause);

        let snapshot = handle.snapshot().await.expect("snapshot");
        assert_eq!(
            snapshot.threads.len(),
            threads,
            "attached {attached}, {answer}: {snapshot:?}"
        );
        let handle = handle.clone();
        run = tokio::spawn(async move { handle.resume().await });
    }

    create("exit");
    let exit = run.await.expect("join").expect("run to the end");
    assert_eq!(exit, StopReason::Exited(ExitStatus::Code(7)));
    debugger.shutdown().await.expect("shutdown");
    if let Some(mut child) = child {
        let _ = child.wait();
    }
}

/// A pause raises no Mach exception, so only the pause itself can notice these threads.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_macos_pause_lists_threads_that_started_and_ended_since_the_last_stop() {
    let dir = temp_dir("pause-threads");
    let bin = compile_c(&dir, "starts_threads", STARTS_THREADS, &[]);
    sign_get_task_allow(&bin);
    for (name, attached) in [("launched", false), ("attached", true)] {
        let files = dir.join(name);
        fs::create_dir(&files).expect("create the directory for the program's files");
        let check = pause_after_threads_start_and_end(&bin, &files, attached);
        (tokio::time::timeout(Duration::from_secs(20), check).await)
            .unwrap_or_else(|_| panic!("the {name} program hung"));
    }
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_macos_debugger_dlopen_pending_breakpoint_via_dyld_notifier() {
    let dir = temp_dir("dlopen");
    let dylib = compile_dylib(
        &dir,
        "plugin",
        r"
#include <stdint.h>
__attribute__((noinline)) uint64_t plugin_add(uint64_t x, uint64_t y) {
    return x + y;
}
",
    );
    let host_src = format!(
        r#"
#include <dlfcn.h>
#include <stdint.h>
typedef uint64_t (*fn_t)(uint64_t, uint64_t);
int main(void) {{
    void *h = dlopen("{}", RTLD_NOW);
    if (!h) return 2;
    fn_t f = (fn_t)dlsym(h, "plugin_add");
    if (!f) return 3;
    uint64_t r = f(19, 23);
    dlclose(h);
    return (r == 42) ? 0 : 4;
}}
"#,
        dylib.display()
    );
    let bin = compile_c(&dir, "dlopen_host", &host_src, &[]);

    let debugger = Debugger::new(&bin).expect("open dlopen_host");
    let handle = debugger.handle();

    // Pending breakpoint on a symbol not loaded until `dlopen` runs.
    let _ = handle
        .add_breakpoint_with(
            BreakpointSpec::Function("plugin_add".into()),
            BreakpointOptions {
                pending: true,
                ..BreakpointOptions::default()
            },
        )
        .await
        .expect("add pending breakpoint on plugin_add");

    let reason = handle.run().await.expect("launch dlopen_host");
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "expected pending breakpoint hit inside dlopen'd plugin_add, got {reason:?}"
    );

    let bt = handle.backtrace().await.expect("backtrace in plugin_add");
    assert_eq!(
        bt.frames
            .first()
            .and_then(|f| f.function.as_ref())
            .map(|func| func.name.as_ref()),
        Some("plugin_add")
    );

    let exit_reason = handle.resume().await.expect("continue dlopen_host");
    assert_eq!(exit_reason, StopReason::Exited(ExitStatus::Code(0)));

    debugger.shutdown().await.expect("shutdown");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_macos_debugger_execve_task_port_swap() {
    let dir = temp_dir("exec");
    let child_bin = compile_c(
        &dir,
        "exec_child",
        r"
__attribute__((noinline)) int child_entry(int v) {
    return v - 7;
}
int main(void) {
    return child_entry(7);
}
",
        &[],
    );
    let parent_src = format!(
        r#"
#include <unistd.h>
int main(void) {{
    char *argv[] = {{ "{}", NULL }};
    execv("{}", argv);
    return 99;
}}
"#,
        child_bin.display(),
        child_bin.display()
    );
    let parent_bin = compile_c(&dir, "exec_parent", &parent_src, &[]);

    let debugger = Debugger::new(&parent_bin).expect("open exec_parent");
    let handle = debugger.handle();
    let _ = handle
        .set_exec_stops(true)
        .await
        .expect("enable exec stops");

    let reason = handle.run().await.expect("launch exec_parent");
    assert!(
        matches!(reason, StopReason::Exec { .. }),
        "expected StopReason::Exec after execv, got {reason:?}"
    );

    let _ = handle
        .add_breakpoint(BreakpointSpec::Function("child_entry".into()))
        .await
        .expect("bp child_entry after exec");
    let bp_reason = handle.resume().await.expect("continue to child_entry");
    assert!(
        matches!(bp_reason, StopReason::Breakpoint { .. }),
        "expected breakpoint in exec_child, got {bp_reason:?}"
    );

    let exit_reason = handle.resume().await.expect("continue exec_child to exit");
    assert_eq!(exit_reason, StopReason::Exited(ExitStatus::Code(0)));

    debugger.shutdown().await.expect("shutdown");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_macos_process_group_follows_posix_spawn_child() {
    let dir = temp_dir("group");
    let worker_bin = compile_c(
        &dir,
        "worker",
        r"
__attribute__((noinline)) int worker_fn(int x) {
    return x * 2;
}
int main(void) {
    return (worker_fn(21) == 42) ? 0 : 1;
}
",
        &[],
    );
    let spawner_src = format!(
        r#"
#include <spawn.h>
#include <stddef.h>
#include <sys/wait.h>
extern char **environ;
int main(void) {{
    pid_t pid = 0;
    char *argv[] = {{ "{}", NULL }};
    if (posix_spawn(&pid, "{}", NULL, NULL, argv, environ) != 0) {{
        return 2;
    }}
    int status = 0;
    waitpid(pid, &status, 0);
    return (WIFEXITED(status) && WEXITSTATUS(status) == 0) ? 0 : 3;
}}
"#,
        worker_bin.display(),
        worker_bin.display()
    );
    let spawner_bin = compile_c(&dir, "spawner", &spawner_src, &[]);

    let program = Program::load(&spawner_bin, &DebugFileOptions::default()).expect("load spawner");
    let group = ProcessGroup::new(
        program,
        FollowPolicy {
            mode: FollowMode::All,
            ..FollowPolicy::default()
        },
    )
    .expect("create macOS ProcessGroup");
    let mut events = group.subscribe();

    let _ = group
        .root()
        .add_breakpoint_with(
            BreakpointSpec::Function("worker_fn".into()),
            BreakpointOptions {
                pending: true,
                ..BreakpointOptions::default()
            },
        )
        .await
        .expect("add group breakpoint on worker_fn");

    let _ = group.root().launch().await.expect("launch spawner");

    // Wait for followed posix_spawn worker to hit `worker_fn`.
    let mut hit_worker = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !hit_worker {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for GroupEvent")
            .expect("group event channel closed");
        if let GroupEvent::GroupStopped {
            member,
            reason: StopReason::Breakpoint { .. },
            ..
        } = ev
        {
            assert!(
                member > 1,
                "expected breakpoint in child member (> 1), got member {member}"
            );
            hit_worker = true;
        }
    }

    let members = group.members();
    assert!(
        members.len() >= 2,
        "expected root + followed worker in ProcessGroup, got {members:?}"
    );

    let _ = group.continue_all().await.expect("continue group to exit");
    let mut exited = false;
    let exit_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !exited {
        let ev = tokio::time::timeout_at(exit_deadline, events.recv())
            .await
            .expect("timed out waiting for GroupExited")
            .expect("group event channel closed");
        if matches!(ev, GroupEvent::GroupExited) {
            exited = true;
        }
    }

    group.shutdown().await.expect("shutdown ProcessGroup");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises both FollowMode::All (fork and fork+exec) and FollowMode::None (COW trap cleanup)"
)]
async fn live_macos_process_group_follows_fork_and_unfollowed_fork_cleans_traps() {
    let dir = temp_dir("group_fork");
    let exec_worker = compile_c(
        &dir,
        "exec_worker",
        r"
__attribute__((noinline)) int exec_worker_fn(int x) { return x + 1; }
int main(void) { return (exec_worker_fn(41) == 42) ? 0 : 1; }
",
        &[],
    );
    let forker_src = format!(
        r#"
#include <sys/wait.h>
#include <unistd.h>
__attribute__((noinline)) int fork_child_fn(int x) {{ return x * 2; }}
int main(void) {{
    pid_t p1 = fork();
    if (p1 == 0) {{ _exit((fork_child_fn(21) == 42) ? 0 : 1); }}
    int s1 = 0;
    waitpid(p1, &s1, 0);
    if (!WIFEXITED(s1) || WEXITSTATUS(s1) != 0) {{ return 10; }}
    pid_t p2 = fork();
    if (p2 == 0) {{
        char *argv[] = {{ "{}", NULL }};
        execv("{}", argv);
        _exit(99);
    }}
    int s2 = 0;
    waitpid(p2, &s2, 0);
    return (WIFEXITED(s2) && WEXITSTATUS(s2) == 0) ? 0 : 11;
}}
"#,
        exec_worker.display(),
        exec_worker.display(),
    );
    let forker_bin = compile_c(&dir, "forker", &forker_src, &[]);

    // 1. FollowMode::All hits breakpoints in both the pure fork child and the fork+exec child.
    let program = Program::load(&forker_bin, &DebugFileOptions::default()).expect("load forker");
    let group = ProcessGroup::new(
        program,
        FollowPolicy {
            mode: FollowMode::All,
            ..FollowPolicy::default()
        },
    )
    .expect("create macOS ProcessGroup for fork");
    let mut events = group.subscribe();
    let pending = BreakpointOptions {
        pending: true,
        ..BreakpointOptions::default()
    };
    group
        .root()
        .add_breakpoint_with(
            BreakpointSpec::Function("fork_child_fn".into()),
            pending.clone(),
        )
        .await
        .expect("bp fork_child_fn");
    group
        .root()
        .add_breakpoint_with(
            BreakpointSpec::Function("exec_worker_fn".into()),
            pending.clone(),
        )
        .await
        .expect("bp exec_worker_fn");
    group.root().launch().await.expect("launch forker");

    let mut child_hits = std::collections::BTreeSet::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for GroupEvent")
            .expect("group event channel closed");
        match ev {
            GroupEvent::GroupStopped {
                member,
                reason: StopReason::Breakpoint { .. },
                ..
            } => {
                assert!(member > 1, "expected child breakpoint (>1), got {member}");
                child_hits.insert(member);
                group.continue_all().await.expect("continue after child bp");
            }
            GroupEvent::GroupExited => break,
            _ => {}
        }
    }
    assert!(
        child_hits.len() >= 2,
        "expected breakpoint hits in both fork and fork+exec children, got members {child_hits:?}"
    );
    group.shutdown().await.expect("shutdown follow-all group");

    // 2. FollowMode::None must restore COW-inherited traps in the unfollowed fork child
    //    so it runs `fork_child_fn` without dying from SIGTRAP and the parent exits 0.
    let program = Program::load(&forker_bin, &DebugFileOptions::default()).expect("load forker 2");
    let group = ProcessGroup::new(
        program,
        FollowPolicy {
            mode: FollowMode::None,
            ..FollowPolicy::default()
        },
    )
    .expect("create macOS FollowMode::None ProcessGroup");
    let mut events = group.subscribe();
    group
        .root()
        .add_breakpoint_with(BreakpointSpec::Function("fork_child_fn".into()), pending)
        .await
        .expect("bp fork_child_fn for follow-none");
    group
        .root()
        .launch()
        .await
        .expect("launch follow-none forker");

    let mut root_exit = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("timed out waiting for follow-none exit")
            .expect("follow-none event channel closed");
        match ev {
            GroupEvent::MemberExited { member: 1, status } => root_exit = Some(status),
            GroupEvent::GroupStopped { member, reason, .. } => {
                panic!("unexpected stop in follow-none member {member}: {reason:?}");
            }
            GroupEvent::GroupExited => break,
            _ => {}
        }
    }
    assert_eq!(
        root_exit,
        Some(ExitStatus::Code(0)),
        "follow-none parent should exit 0 without child SIGTRAP"
    );
    group.shutdown().await.expect("shutdown follow-none group");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises arm64 stxr exclusive watchpoints, wide stp watchpoints, PID attach, and zero-sleep detach end-to-end"
)]
async fn live_macos_debugger_watchpoint_handles_atomic_stxr_and_wide_stp_and_detach() {
    let dir = temp_dir("watch_atomic_stp");
    let bin = compile_c(
        &dir,
        "watch_atomic_stp",
        r#"
#include <stdint.h>

volatile uint64_t g_atomic = 10;
struct Pair {
    uint64_t first;
    uint64_t second;
} __attribute__((aligned(16)));
struct Pair g_pair = { 1, 2 };

__attribute__((noinline)) void atomic_bump(volatile uint64_t *ptr) {
    uint64_t oldv, tmp;
    uint32_t status;
    __asm__ volatile(
        "1:\n"
        "ldxr %0, [%3]\n"
        "add %1, %0, #5\n"
        "stxr %w2, %1, [%3]\n"
        "cbnz %w2, 1b\n"
        : "=&r"(oldv), "=&r"(tmp), "=&r"(status)
        : "r"(ptr)
        : "memory"
    );
}

__attribute__((noinline)) void wide_store_pair(struct Pair *p, uint64_t a, uint64_t b) {
    __asm__ volatile(
        "stp %1, %2, [%0]\n"
        :
        : "r"(p), "r"(a), "r"(b)
        : "memory"
    );
}

int main(void) {
    atomic_bump(&g_atomic);
    wide_store_pair(&g_pair, 100, 200);
    return (g_atomic == 15 && g_pair.second == 200) ? 0 : 1;
}
"#,
        &[],
    );

    let debugger = Debugger::new(&bin).expect("open watch_atomic_stp");
    let handle = debugger.handle();

    let _ = handle
        .add_breakpoint(BreakpointSpec::Function("main".into()))
        .await
        .expect("bp main");
    let _ = handle.run().await.expect("launch watch_atomic_stp");

    // 1. Watch `g_atomic` mutated via `ldxr`..`stxr` (would livelock under MDSCR_EL1.SS).
    let atomic_expr = Expression::parse("g_atomic").expect("parse g_atomic");
    let wp_atomic = handle
        .watch(&atomic_expr, WatchAccess::Change)
        .await
        .expect("watch g_atomic");

    // 2. Watch `g_pair.second` (+8) mutated via 16-byte `stp` at `&g_pair` (+0).
    let pair_expr = Expression::parse("g_pair.second").expect("parse g_pair.second");
    let wp_pair = handle
        .watch(&pair_expr, WatchAccess::Change)
        .await
        .expect("watch g_pair.second");

    let stop1 = tokio::time::timeout(Duration::from_secs(5), handle.resume())
        .await
        .expect("atomic stxr watchpoint must not livelock")
        .expect("resume to atomic watchpoint");
    let StopReason::Watchpoint { hits: hits1 } = stop1 else {
        panic!("expected atomic Watchpoint stop, got {stop1:?}");
    };
    assert_eq!(hits1[0].watchpoint, wp_atomic.id);
    assert_eq!(hits1[0].current.as_deref(), Some(&15_u64.to_le_bytes()[..]));

    let stop2 = tokio::time::timeout(Duration::from_secs(5), handle.resume())
        .await
        .expect("wide stp watchpoint timed out")
        .expect("resume to wide stp watchpoint");
    let StopReason::Watchpoint { hits: hits2 } = stop2 else {
        panic!("expected wide stp Watchpoint stop, got {stop2:?}");
    };
    assert_eq!(hits2[0].watchpoint, wp_pair.id);
    assert_eq!(
        hits2[0].current.as_deref(),
        Some(&200_u64.to_le_bytes()[..])
    );

    // 3. Resume to exit 0 (verifying `g_atomic == 15 && g_pair.second == 200` in target memory).
    let exit_reason = handle
        .resume()
        .await
        .expect("resume after wide stp watchpoint");
    assert_eq!(exit_reason, StopReason::Exited(ExitStatus::Code(0)));
    debugger.shutdown().await.expect("shutdown");

    // 4. Also exercise PID attach (passing BSD `ProcessId` rather than 64-bit Darwin
    // `thread_id` into `task_for_pid`) and zero-sleep `detach` on `shutdown`.
    let sleeper_bin = compile_c(
        &dir,
        "detach_sleeper",
        // sleep-ok: parked
        "#include <unistd.h>\nint main(void) { usleep(5000000); return 0; }\n",
        &[],
    );
    sign_get_task_allow(&sleeper_bin);
    let mut sleeper = Command::new(&sleeper_bin).spawn().expect("spawn sleeper");
    let pid = crate::ProcessId::new(u64::from(sleeper.id()));
    let attached = Debugger::attach(pid).await.expect("attach to sleeper");
    let snap = attached
        .handle()
        .snapshot()
        .await
        .expect("attached snapshot");
    assert!(!snap.threads.is_empty());
    attached
        .shutdown()
        .await
        .expect("zero-sleep detach on shutdown");
    let _ = sleeper.kill();
    let _ = sleeper.wait();
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_macos_launch_options_stdio_and_attached_execve_preserve_streams_and_swap_task_port() {
    use std::io::Read;
    use std::process::Stdio;

    let dir = temp_dir("stdio-and-attached-exec");

    // 1. Verify LaunchOptions::{stdin, stdout, stderr} are wired into MacosTask::spawn_with_preload
    // so null stdin returns EOF immediately (instead of hanging on inherited stdin) and stdout/stderr
    // stay separated on their dedicated pipes.
    let stdio_bin = compile_c(
        &dir,
        "stdio_target",
        r#"
#include <stdio.h>
int main(void) {
    int ch = getchar();
    fprintf(stdout, "OUT:%d\n", ch == EOF ? 1 : 0);
    fflush(stdout);
    fprintf(stderr, "ERR:separate\n");
    fflush(stderr);
    return ch == EOF ? 0 : 2;
}
"#,
        &[],
    );

    let (mut out_read, out_write) = std::io::pipe().expect("stdout pipe");
    let (mut err_read, err_write) = std::io::pipe().expect("stderr pipe");

    let debugger = Debugger::new(&stdio_bin).expect("launch stdio_target");
    let handle = debugger.handle();
    let reason = tokio::time::timeout(
        Duration::from_secs(5),
        handle.run_with(crate::LaunchOptions {
            stdin: Some(Stdio::null()),
            stdout: Some(Stdio::from(out_write)),
            stderr: Some(Stdio::from(err_write)),
            ..crate::LaunchOptions::default()
        }),
    )
    .await
    .expect("stdio_target must not hang on getchar() when stdin is Stdio::null()")
    .expect("run stdio_target");
    assert_eq!(reason, StopReason::Exited(ExitStatus::Code(0)));
    debugger.shutdown().await.expect("shutdown stdio_target");

    let mut out_str = String::new();
    let mut err_str = String::new();
    out_read.read_to_string(&mut out_str).expect("read stdout");
    err_read.read_to_string(&mut err_str).expect("read stderr");
    assert_eq!(out_str, "OUT:1\n");
    assert_eq!(err_str, "ERR:separate\n");

    // 2. Verify non-preload attached `execve` swaps the task port to the replacement
    // task and follows the new image cleanly to completion.
    let post_exec = compile_c(&dir, "post_exec", "int main(void) { return 42; }\n", &[]);
    sign_get_task_allow(&post_exec);

    let pre_exec = compile_c(
        &dir,
        "pre_exec",
        r"
#include <signal.h>
#include <unistd.h>
int main(int argc, char **argv) {
    if (argc < 2) return 1;
    // Wait briefly so Debugger::attach seizes us before execv.
    for (int i = 0; i < 40; i++) {
        usleep(10000); // sleep-ok: workload
    }
    char *args[] = { argv[1], NULL };
    execv(argv[1], args);
    return 99;
}
",
        &[],
    );
    sign_get_task_allow(&pre_exec);

    let mut child = Command::new(&pre_exec)
        .arg(&post_exec)
        .spawn()
        .expect("spawn pre_exec");
    let pid = crate::ProcessId::new(u64::from(child.id()));
    let attached = Debugger::attach(pid).await.expect("attach to pre_exec");
    let attached_handle = attached.handle();
    let exec_done = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match attached_handle
                .resume()
                .await
                .expect("resume across attached exec")
            {
                StopReason::Exited(status) => break status,
                StopReason::Exec { .. } | StopReason::Exception(_) => {}
                other => panic!("unexpected stop across attached exec: {other:?}"),
            }
        }
    })
    .await
    .expect("attached execve timed out");
    assert_eq!(exec_done, ExitStatus::Code(42));
    attached.shutdown().await.expect("shutdown attached");
    let _ = child.wait();
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[expect(
    clippy::too_many_lines,
    reason = "verifies fatal hardware fault forwarding, running external SIGKILL, and stopped SIGTERM trap-repair end-to-end"
)]
async fn live_macos_fatal_hw_fault_continue_and_external_sigkill_report_signaled_exit_without_hanging()
 {
    let dir = temp_dir("hw-fault-and-sigkill");

    // 1. Hardware `EXC_BAD_ACCESS` (`SIGSEGV`) stops once as an Exception and, when
    // continued with default `Pass` disposition, converts via `REPLY_NOT_HANDLED`
    // (`KERN_FAILURE`) into a fatal BSD `SIGSEGV` exit instead of re-faulting or
    // deadlocking on `EXC_CRASH`.
    let fault_bin = compile_c(
        &dir,
        "hw_fault",
        r"
int main(void) {
    volatile int *p = (volatile int *)1;
    *p = 7;
    return 0;
}
",
        &[],
    );
    let fault_dbg = Debugger::new(&fault_bin).expect("new hw_fault");
    let fault_handle = fault_dbg.handle();
    let first_stop = tokio::time::timeout(Duration::from_secs(5), fault_handle.run())
        .await
        .expect("hw_fault initial stop timed out")
        .expect("run hw_fault");
    assert!(
        matches!(first_stop, StopReason::Exception(ref info) if info.code == 11),
        "expected SIGSEGV Exception stop, got {first_stop:?}"
    );
    let exit_stop = tokio::time::timeout(Duration::from_secs(5), fault_handle.resume())
        .await
        .expect("continuing past fatal EXC_BAD_ACCESS must terminate without hanging")
        .expect("resume hw_fault to signaled exit");
    assert!(
        matches!(exit_stop, StopReason::Exited(ExitStatus::Terminated(ref info)) if info.code == 11),
        "expected Exited(Terminated SIGSEGV), got {exit_stop:?}"
    );
    fault_dbg.shutdown().await.expect("shutdown hw_fault");

    // 2. External `SIGKILL` (`kill -9`) on a running debuggee delivers `Exited(Terminated SIGKILL)`
    // promptly without blocking XNU `exit1()` on `EXC_CRASH`.
    let spin_bin = compile_c(
        &dir,
        "ext_kill_spin",
        r"
#include <unistd.h>
__attribute__((noinline)) void ready_marker(void) {}
int main(void) {
    ready_marker();
    for (;;) {
        usleep(10000); // sleep-ok: workload
    }
}
",
        &[],
    );
    let spin_dbg = Debugger::new(&spin_bin).expect("new ext_kill_spin");
    let spin_handle = spin_dbg.handle();
    let _ = spin_handle
        .add_breakpoint(BreakpointSpec::Function("ready_marker".to_owned()))
        .await
        .expect("bp ready_marker");
    let bp_stop = spin_handle.run().await.expect("run ext_kill_spin");
    assert!(matches!(bp_stop, StopReason::Breakpoint { .. }));
    let snap = spin_handle.snapshot().await.expect("snapshot");
    let target_pid = i32::try_from(
        snap.inferior
            .live_process()
            .expect("live inferior pid")
            .get(),
    )
    .expect("pid fits i32");

    let resume_fut = spin_handle.resume();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await; // sleep-ok: race
        let _ =
            super::sys::kill_process(target_pid, crate::target::signals::Signal::SIGKILL.number());
    });
    let killed_stop = tokio::time::timeout(Duration::from_secs(5), resume_fut)
        .await
        .expect("external SIGKILL must not hang waiting for EXC_CRASH reply")
        .expect("resume observed external SIGKILL");
    assert!(
        matches!(killed_stop, StopReason::Exited(ExitStatus::Terminated(ref info)) if info.code == 9),
        "expected Exited(Terminated SIGKILL), got {killed_stop:?}"
    );
    spin_dbg.shutdown().await.expect("shutdown ext_kill_spin");

    // 3. `terminate()` (`SIGTERM`) while STOPPED at a breakpoint repairs the trap
    // cleanly and terminates with `SIGTERM` (15).
    let term_dbg = Debugger::new(&spin_bin).expect("new term_dbg");
    let term_handle = term_dbg.handle();
    let _ = term_handle
        .add_breakpoint(BreakpointSpec::Function("ready_marker".to_owned()))
        .await
        .expect("bp ready_marker");
    let _ = term_handle.run().await.expect("run term_dbg to bp");
    let mut term_events = term_handle.subscribe();
    term_handle
        .terminate()
        .await
        .expect("terminate while stopped");
    let term_status = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(crate::DebuggerEvent::InferiorExited { status, .. }) =
                term_events.recv().await
            {
                break status;
            }
        }
    })
    .await
    .expect("terminate while stopped must not hang");
    assert!(
        matches!(term_status, ExitStatus::Terminated(ref info) if info.code == 15),
        "expected Terminated(SIGTERM=15), got {term_status:?}"
    );
    term_dbg.shutdown().await.expect("shutdown term_dbg");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_macos_sigkill_at_breakpoint_never_forwards_residual_brk_to_saved_exception_port() {
    let dir = temp_dir("sigkill-brk-canary");
    // Child installs its own non-replying `EXC_MASK_BREAKPOINT` port before attach,
    // simulating an overloaded `ReportCrash` port stored in `saved_exc_ports`.
    // Killing the child while stopped at `brk #0` must queue `SIGKILL` and clear
    // exception ports to `MACH_PORT_NULL` so it terminates immediately without
    // deadlocking on the saved exception port.
    let bin = compile_c(
        &dir,
        "canary_bp",
        r"
#include <mach/mach.h>
#include <stdio.h>
#include <unistd.h>

__attribute__((noinline)) void hit_me(int i) {
    (void)i;
}

int main(void) {
    mach_port_t canary = MACH_PORT_NULL;
    mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &canary);
    mach_port_insert_right(mach_task_self(), canary, canary, MACH_MSG_TYPE_MAKE_SEND);
    task_set_exception_ports(
        mach_task_self(),
        EXC_MASK_BREAKPOINT,
        canary,
        EXCEPTION_DEFAULT | MACH_EXCEPTION_CODES,
        THREAD_STATE_NONE
    );
    printf(&quot;READY\n&quot;);
    fflush(stdout);
    for (int i = 0;; i++) {
        hit_me(i);
        usleep(5000); // sleep-ok: workload
    }
}
"
        .replace("&quot;", "\"")
        .as_str(),
        &[],
    );
    sign_get_task_allow(&bin);

    let mut child = Command::new(&bin)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn canary_bp");
    let mut ready_buf = [0_u8; 6];
    std::io::Read::read_exact(child.stdout.as_mut().expect("child stdout"), &mut ready_buf)
        .expect("wait for READY after canary exception port install");
    assert_eq!(&ready_buf, b"READY\n");

    let pid = crate::ProcessId::new(u64::from(child.id()));
    let dbg = Debugger::attach(pid).await.expect("attach to canary_bp");
    let handle = dbg.handle();
    let _ = handle
        .add_breakpoint(BreakpointSpec::Function("hit_me".to_owned()))
        .await
        .expect("add hit_me breakpoint");
    let stop = tokio::time::timeout(Duration::from_secs(5), handle.resume())
        .await
        .expect("hit_me breakpoint timed out")
        .expect("resume to hit_me");
    assert!(matches!(stop, StopReason::Breakpoint { .. }));

    tokio::time::timeout(Duration::from_secs(5), handle.kill())
        .await
        .expect("kill() at brk #0 must not block on saved exception port")
        .expect("kill canary_bp");
    let status = child.wait().expect("reap canary_bp");
    assert!(!status.success());
    dbg.shutdown().await.expect("shutdown canary_bp");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn live_macos_attached_backend_drop_detaches_without_freezing_target() {
    let dir = temp_dir("drop_detach");
    let bin = compile_c(
        &dir,
        "drop_detach",
        r#"
#include <errno.h>
#include <stdio.h>
#include <unistd.h>
int main(void) {
    printf("READY\n");
    fflush(stdout);
    char c = 0;
    for (;;) {
        ssize_t n = read(STDIN_FILENO, &c, 1);
        if (n == 1) break;
        if (n < 0 && errno == EINTR) continue;
        return 2;
    }
    printf("DONE\n");
    fflush(stdout);
    return 0;
}
"#,
        &[],
    );
    sign_get_task_allow(&bin);

    let mut child = Command::new(&bin)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("spawn drop_detach");
    let mut ready_buf = [0_u8; 6];
    std::io::Read::read_exact(child.stdout.as_mut().expect("stdout"), &mut ready_buf)
        .expect("read READY");
    assert_eq!(&ready_buf, b"READY\n");

    // Attach directly via MacosDebugBackend and drop WITHOUT calling detach();
    // ProcessState::drop must restore exception ports and ptrace_detach cleanly.
    let backend = super::debug::MacosDebugBackend::open();
    backend
        .ensure_attached_state(child.id())
        .expect("attach to drop_detach");
    assert!(
        super::sys::is_process_ptraced(child.id()),
        "child must report PROC_FLAG_TRACED while attached"
    );
    drop(backend);
    assert!(
        !super::sys::is_process_ptraced(child.id()),
        "child must no longer be ptraced after attached backend drops"
    );

    std::io::Write::write_all(child.stdin.as_mut().expect("stdin"), b"x")
        .expect("unblock child stdin");
    drop(child.stdin.take());

    let mut done_buf = [0_u8; 5];
    std::io::Read::read_exact(child.stdout.as_mut().expect("stdout"), &mut done_buf)
        .expect("child must resume and write DONE after attached backend drops");
    assert_eq!(&done_buf, b"DONE\n");
    let status = child.wait().expect("reap drop_detach");
    assert!(status.success(), "child must exit 0, got {status}");
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn live_macos_preload_multithreaded_fork_does_not_deadlock() {
    let dir = temp_dir("mt_fork");
    let bin = compile_c(
        &dir,
        "mt_fork",
        r#"
#include <mach/mach.h>
#include <pthread.h>
#include <servers/bootstrap.h>
#include <stdatomic.h>
#include <stdlib.h>
#include <sys/wait.h>
#include <unistd.h>

static atomic_int g_stop = 0;

static void *xpc_hammer(void *arg) {
    (void)arg;
    mach_port_t bp = MACH_PORT_NULL;
    (void)task_get_special_port(mach_task_self(), TASK_BOOTSTRAP_PORT, &bp);
    while (!atomic_load(&g_stop)) {
        void *p = malloc(256);
        free(p);
        if (MACH_PORT_VALID(bp)) {
            mach_port_t out = MACH_PORT_NULL;
            #pragma clang diagnostic push
            #pragma clang diagnostic ignored "-Wdeprecated-declarations"
            (void)bootstrap_look_up(bp, "dev.microscope.nonexistent.lockhammer", &out);
            #pragma clang diagnostic pop
        }
    }
    if (MACH_PORT_VALID(bp)) {
        mach_port_deallocate(mach_task_self(), bp);
    }
    return NULL;
}

int main(void) {
    pthread_t t;
    if (pthread_create(&t, NULL, xpc_hammer, NULL) != 0) {
        return 1;
    }
    for (int i = 0; i < 8; ++i) {
        pid_t pid = fork();
        if (pid < 0) {
            atomic_store(&g_stop, 1);
            pthread_join(t, NULL);
            return 2;
        }
        if (pid == 0) {
            _exit(0);
        }
        int status = 0;
        if (waitpid(pid, &status, 0) != pid || !WIFEXITED(status) || WEXITSTATUS(status) != 0) {
            atomic_store(&g_stop, 1);
            pthread_join(t, NULL);
            return 3;
        }
    }
    atomic_store(&g_stop, 1);
    pthread_join(t, NULL);
    return 0;
}
"#,
        &["-lpthread"],
    );

    let program = Program::load(&bin, &DebugFileOptions::default()).expect("load mt_fork");
    let group = ProcessGroup::new(
        program,
        FollowPolicy {
            mode: FollowMode::None,
            ..FollowPolicy::default()
        },
    )
    .expect("create ProcessGroup for mt_fork");
    let mut events = group.subscribe();

    group.root().launch().await.expect("launch mt_fork");

    let mut root_exit = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        let ev = tokio::time::timeout_at(deadline, events.recv())
            .await
            .expect("multithreaded fork under preload timed out (possible atfork deadlock)")
            .expect("mt_fork event channel closed");
        match ev {
            GroupEvent::MemberExited { member: 1, status } => root_exit = Some(status),
            GroupEvent::GroupExited => break,
            _ => {}
        }
    }
    assert_eq!(root_exit, Some(ExitStatus::Code(0)));
    group.shutdown().await.expect("shutdown mt_fork group");
    let _ = fs::remove_dir_all(&dir);
}

/// Stops in `observe`, and lists the callers with their local variables.
async fn callers_locals(handle: &crate::DebuggerHandle) -> Vec<(String, Vec<(String, i64)>)> {
    let trace = handle.backtrace().await.expect("backtrace");
    let mut callers = Vec::new();

    for frame in trace.frames.iter().skip(1) {
        let name = frame
            .function
            .as_ref()
            .map_or_else(String::new, |function| function.name.to_string());
        if name == "main" {
            break;
        }

        handle.select_frame(frame.id).await.expect("select a frame");
        let locals = handle.variables().await.expect("read locals");
        let locals = locals
            .variables
            .iter()
            .filter(|local| matches!(&*local.name, "kept" | "inner"))
            .map(|local| match &local.state {
                VariableState::Available {
                    value: VariableValue::Scalar(crate::ScalarValue::Signed(value)),
                    ..
                } => (
                    local.name.to_string(),
                    i64::try_from(*value).expect("small"),
                ),
                state => panic!("{name}: {} is {state:?}", local.name),
            })
            .collect();
        callers.push((name, locals));
    }

    callers
}

const OPTIMIZED_MAIN: &str = r#"
int used(int), last(int);
__attribute__((noinline)) int observe(int value) {
    __asm__ volatile("" : "+r"(value));
    return value;
}
int main(int argc, char **argv) {
    (void)argv;
    return used(argc) + last(argc) == 131 ? 0 : 1;
}
"#;

/// The linker drops two of these, so what follows them moves.
const OPTIMIZED_CALLERS: &str = r"
int observe(int);
int dropped_first(int seed) {
    int kept = seed * 9;
    return observe(kept + 4) * kept;
}
int used(int seed) {
    int kept = seed * 3;
    int got = observe(kept + 1);
    return got + kept;
}
int dropped(int seed) {
    int kept = seed * 5;
    int got = observe(kept + 2);
    for (int i = 0; i < seed; i++) got += observe(got * kept);
    return got * kept;
}
static inline __attribute__((always_inline)) int within(int value) {
    int inner = value * 11;
    int got = observe(inner);
    return got - inner + 107;
}
int last(int seed) {
    int kept = seed * 7;
    int got = observe(kept + 3);
    return within(got) + kept + got;
}
";

#[tokio::test]
async fn live_macos_optimized_locals_are_read_from_object_files() {
    let dir = temp_dir("optimized");
    fs::write(dir.join("main.c"), OPTIMIZED_MAIN).expect("write main.c");
    fs::write(dir.join("second.c"), OPTIMIZED_CALLERS).expect("write second.c");

    let clang = |arguments: &[&str]| {
        let status = Command::new("clang")
            .current_dir(&dir)
            .args(arguments)
            .status();
        assert!(status.expect("run clang").success(), "clang {arguments:?}");
    };
    for source in ["main.c", "second.c"] {
        clang(&["-arch", "arm64", "-O2", "-g", "-c", source]);
    }

    for with_dsym in [false, true] {
        let name = format!("optimized-{with_dsym}");
        clang(&[
            "-arch",
            "arm64",
            "-Wl,-dead_strip",
            "main.o",
            "second.o",
            "-o",
            &name,
        ]);
        let bin = dir.join(&name);
        if with_dsym {
            let status = Command::new("dsymutil").arg(&bin).status();
            assert!(status.expect("run dsymutil").success());
        }

        let debugger = Debugger::new(&bin).expect("open the program");
        let handle = debugger.handle();
        handle
            .add_breakpoint(BreakpointSpec::Function("observe".into()))
            .await
            .expect("break at observe");

        let local = |name: &str, value| (name.to_owned(), value);
        let expected = [
            vec![("used".to_owned(), vec![local("kept", 3)])],
            vec![("last".to_owned(), vec![local("kept", 7)])],
            vec![
                ("within".to_owned(), vec![local("inner", 110)]),
                ("last".to_owned(), vec![local("kept", 7)]),
            ],
        ];
        for (stop, expected) in expected.into_iter().enumerate() {
            let reason = if stop == 0 {
                handle.run().await
            } else {
                handle.resume().await
            };
            assert!(
                matches!(reason, Ok(StopReason::Breakpoint { .. })),
                "{reason:?}"
            );
            assert_eq!(callers_locals(&handle).await, expected, "dSYM: {with_dsym}");
        }

        assert_eq!(
            handle.resume().await.expect("continue to the end"),
            StopReason::Exited(ExitStatus::Code(0))
        );
        debugger.shutdown().await.expect("shutdown debugger");
    }

    let _ = fs::remove_dir_all(&dir);
}

/// Threads that reach a breakpoint at the same moment each stop there once,
/// and the program lives.
#[tokio::test]
async fn live_macos_threads_that_meet_at_a_breakpoint_all_stop_and_live() {
    meet_at_breakpoint(4).await;
}

/// The first trap can arrive while `pthread_create` is still starting a sibling.
#[tokio::test]
async fn live_macos_threads_starting_during_breakpoint_repair_cannot_skip_the_trap() {
    meet_at_breakpoint(20).await;
}

async fn meet_at_breakpoint(workers: u32) {
    const HITS: u64 = 100;

    let dir = temp_dir("meet");
    let source = dir.join("meet.c");
    let bin = dir.join("meet");
    fs::write(
        &source,
        r"
#include <pthread.h>
static _Atomic int calls;
__attribute__((noinline)) void meet(void) { calls++; }
static void *run(void *arg) {
    for (int i = 0; i < HITS / WORKERS; i++) meet();
    return arg;
}
int main(void) {
    pthread_t threads[WORKERS];
    for (int i = 0; i < WORKERS; i++) pthread_create(&threads[i], 0, run, 0);
    for (int i = 0; i < WORKERS; i++) pthread_join(threads[i], 0);
    return calls == HITS ? 0 : 1;
}
",
    )
    .expect("write meet.c");
    let status = Command::new("clang")
        .args(["-arch", "arm64", "-O0", "-g"])
        .arg(format!("-DWORKERS={workers}"))
        .arg(format!("-DHITS={HITS}"))
        .arg(&source)
        .arg("-o")
        .arg(&bin)
        .status();
    assert!(status.expect("run clang").success());

    let debugger = Debugger::new(&bin).expect("open the program");
    let handle = debugger.handle();
    let breakpoint = handle
        .add_breakpoint(BreakpointSpec::Function("meet".into()))
        .await
        .expect("break at meet");

    let mut hits = 0;
    let mut reason = handle.run().await.expect("run to meet");
    while let StopReason::Breakpoint { .. } = reason {
        hits = handle
            .snapshot()
            .await
            .expect("the state")
            .breakpoints
            .iter()
            .find(|known| known.id == breakpoint.id)
            .expect("the breakpoint")
            .hit_count;
        reason = handle.resume().await.expect("continue");
    }

    assert_eq!(reason, StopReason::Exited(ExitStatus::Code(0)));
    assert_eq!(hits, HITS);
    debugger.shutdown().await.expect("shut the debugger down");
    let _ = fs::remove_dir_all(&dir);
}

/// A step that another thread's breakpoint cuts short can finish after that
/// stop. Nobody waits for it by then, so it is not a stop of its own.
#[tokio::test]
async fn live_macos_steps_cut_short_by_other_threads_leave_nothing_behind() {
    const STEPS: usize = 300;

    let dir = temp_dir("cut-short");
    let bin = compile_c(
        &dir,
        "cut_short",
        r"
#include <pthread.h>
static _Atomic int calls, started;
__attribute__((noinline)) void meet(void) { calls++; }
static void *run(void *arg) {
    for (started++; started < 4;) {}
    for (;;) meet();
    return arg;
}
int main(void) {
    pthread_t threads[4];
    for (int i = 0; i < 4; i++) pthread_create(&threads[i], 0, run, 0);
    for (int i = 0; i < 4; i++) pthread_join(threads[i], 0);
    return 0;
}
",
        &[],
    );

    let debugger = Debugger::new(&bin).expect("open the program");
    let handle = debugger.handle();
    handle
        .add_breakpoint(BreakpointSpec::Function("meet".into()))
        .await
        .expect("break at meet");
    handle.run().await.expect("run to meet");

    for step in 0..STEPS {
        let reason =
            tokio::time::timeout(Duration::from_secs(5), handle.step(StepKind::OverSource))
                .await
                .unwrap_or_else(|_| panic!("step {step} never came back"))
                .expect("step");
        assert!(
            matches!(
                reason,
                StopReason::Step { .. } | StopReason::Breakpoint { .. }
            ),
            "step {step}: {reason:?}"
        );
    }

    debugger.shutdown().await.expect("shut the debugger down");
    let _ = fs::remove_dir_all(&dir);
}
