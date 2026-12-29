//! Live macOS arm64 end-to-end tests for language runtimes:
//! - Rust panic hook (`X0`/`X1`) and Tokio async task inspection (`ThreadLocal::MachOTlv`
//!   + Darwin `Lock::PthreadOnceBox`) in live debugging.
//! - Go 1.27 goroutines (`runtime.tls_g` `ThreadLocal::Slot`, `GoArchRegs`,
//!   `SIGURG=16`/`SIGBUS=10`, `runtime.mstart_stub` Outermost, panic hook, and
//!   profiler goroutine snapshots).
//! - Python 3.14 (`__DATA,PyRuntime`, `macos-arm64-3.14`, ad-hoc signed arm64
//!   `hook.dylib` breakpoints, live frames, and profiler Python stack walking).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::profiler::{
    RecordOptions, SampleSource, SampledStack, StackEnding, StackView, Stopping, record,
};
use crate::{
    BreakpointSpec, DebugFileOptions, Debugger, DebuggerHandle, Evaluation, Expression,
    LaunchOptions, LineNumber, Program, StepKind, StopReason, TaskSnapshot, UnwindTermination,
    VariableState,
};

static SEQ: AtomicU64 = AtomicU64::new(1);

fn temp_dir(tag: &str) -> PathBuf {
    let id = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "microscope-runtime-test-{}-{tag}-{id}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).expect("create temp dir");
    fs::canonicalize(&dir).unwrap_or(dir)
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn tokio_fixture_dir() -> PathBuf {
    workspace_root().join("tests/fixtures/rust/tokio")
}

fn newest_mtime(path: &Path) -> Option<std::time::SystemTime> {
    if path.is_file() {
        return fs::metadata(path).ok()?.modified().ok();
    }
    let mut newest = None;
    for entry in fs::read_dir(path).ok()?.flatten() {
        if let Some(m) = newest_mtime(&entry.path()) {
            newest = Some(newest.map_or(m, |cur: std::time::SystemTime| cur.max(m)));
        }
    }
    newest
}

/// Returns the pre-built macOS Tokio fixture directory (`build/tokio-darwin-target/debug`),
/// building into that persistent workspace target dir only when missing or stale.
fn build_tokio_fixtures() -> PathBuf {
    let target_dir = workspace_root().join("build/tokio-darwin-target");
    let debug_dir = target_dir.join("debug");
    let bins = ["workers", "panics", "steps"];

    let src_dir = tokio_fixture_dir();
    let newest_src = [
        "Cargo.toml",
        "Cargo.lock",
        "truth",
        "workers",
        "panics",
        "steps",
    ]
    .into_iter()
    .filter_map(|rel| newest_mtime(&src_dir.join(rel)))
    .max();
    let up_to_date = bins.iter().all(|bin| {
        fs::metadata(debug_dir.join(bin))
            .and_then(|m| m.modified())
            .is_ok_and(|bin_mtime| newest_src.is_none_or(|src_mtime| bin_mtime >= src_mtime))
    });
    if up_to_date {
        return debug_dir;
    }

    let build = |network: &[&str]| {
        Command::new("cargo")
            .current_dir(&src_dir)
            .args(["build", "-p", "workers", "-p", "panics", "-p", "steps"])
            .args(["--features", "workers/wrapped"])
            .args(network)
            .arg("--target-dir")
            .arg(&target_dir)
            .status()
            .expect("build tokio fixtures")
            .success()
    };

    assert!(
        build(&["--offline"]) || build(&[]),
        "cargo build tokio fixtures failed"
    );
    debug_dir
}

/// 1a) Live Tokio async task inspection on macOS arm64 via `ThreadLocal::MachOTlv`
///     and Darwin `Lock::PthreadOnceBox`.
#[tokio::test]
async fn live_macos_tokio_workers_async_tasks() {
    let workers_bin = build_tokio_fixtures().join("workers");

    let debugger = Debugger::new(&workers_bin).expect("create debugger for tokio workers");
    let handle = debugger.handle();

    handle
        .add_breakpoint(BreakpointSpec::Function("truth_reached".into()))
        .await
        .expect("set truth_reached breakpoint");

    let reason = handle.run().await.expect("launch tokio workers");
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "expected breakpoint at truth_reached, got {reason:?}"
    );

    let page = handle
        .tasks(None, 64)
        .await
        .expect("read live Tokio tasks on macOS arm64");
    eprintln!(
        "macOS Tokio live tasks: count={} gaps={:?} first={:?}",
        page.tasks.len(),
        page.gaps,
        page.tasks.first()
    );
    assert!(
        page.tasks.len() >= 8,
        "expected >= 8 live Tokio tasks on macOS arm64, got {} (gaps={:?})",
        page.tasks.len(),
        page.gaps
    );

    the_awaits_of_waiting_tasks_are_whole(&handle, &page.tasks).await;

    let _ = handle.kill().await;
}

/// 1b) Live Rust panic exception hook on macOS arm64 (`X0`/`X1`).
#[tokio::test]
async fn live_macos_rust_panic_exception() {
    let panics_bin = build_tokio_fixtures().join("panics");

    let debugger = Debugger::new(&panics_bin).expect("create Rust panic debugger");
    let handle = debugger.handle();

    let reason = handle
        .run_with(LaunchOptions {
            arguments: vec!["main".into()],
            ..LaunchOptions::default()
        })
        .await
        .expect("launch Rust panic fixture");
    eprintln!("macOS Rust panic stop: {reason:?}");
    assert!(
        matches!(
            &reason,
            StopReason::LanguageException(exc)
                if exc.message.contains("in main")
                    || exc.value.as_deref().is_some_and(|v| v.contains("in main"))
        ),
        "expected Rust panic LanguageException, got {reason:?}"
    );

    let _ = handle.kill().await;
}

/// 1c) `next` over a pending `.await` stays with its task on macOS arm64.
#[tokio::test]
async fn live_macos_tokio_next_over_pending_await() {
    let steps = build_tokio_fixtures().join("steps");
    next_over_a_pending_await_stays_with_its_task(&steps).await;
}

/// Most waiting tasks sit behind a `Pin<Box<dyn Future>>`.
async fn the_awaits_of_waiting_tasks_are_whole(handle: &DebuggerHandle, tasks: &[TaskSnapshot]) {
    for task in tasks.iter().filter(|task| task.thread.is_none()) {
        let selected = handle.select_context(task.id).await;
        selected.expect("select a task that waits");
        let trace = handle.backtrace().await.expect("its awaits");
        assert_eq!(trace.termination, UnwindTermination::Complete, "{trace:#?}");
    }
}

async fn step_over_await_case(program: Program, from_line: u64, to_line: u64, label: &str) {
    let debugger = Debugger::for_program(program).expect("open the program");
    let handle = debugger.handle();
    let breakpoint = handle
        .add_breakpoint(BreakpointSpec::Source {
            path: "steps/src/main.rs".into(),
            line: LineNumber::new(from_line).expect("one-based"),
        })
        .await
        .expect("break at the await");
    let reason = handle.run().await.expect("run to the await");
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{label}: {reason:?}"
    );
    handle
        .remove_breakpoint(breakpoint.id)
        .await
        .expect("remove the breakpoint");

    let task = stopped_task(&handle).await;
    let kind = StepKind::OverSource;
    assert_eq!(
        handle.step(kind).await.expect("step over the await"),
        StopReason::Step { kind },
        "{label}"
    );

    let place = handle.current_location().await.expect("where it stopped");
    let stopped = place.image.source.map(|source| source.line.get());
    assert_eq!(stopped, Some(to_line), "{label}");
    assert_eq!(stopped_task(&handle).await, task, "{label}");
    handle.kill().await.expect("end the program");
}

async fn next_over_a_pending_await_stays_with_its_task(steps: &Path) {
    let source = fs::read_to_string(tokio_fixture_dir().join("steps/src/main.rs"))
        .expect("read the source of steps");
    let line = |marker: &str| {
        let at = source.lines().position(|line| line.contains(marker));
        1 + u64::try_from(at.expect(marker)).expect("small")
    };
    let program = Program::load(steps, &DebugFileOptions::default()).expect("load steps program");

    tokio::join!(
        step_over_await_case(
            program.clone(),
            line("// AWAIT: inner"),
            line("// STEP: inner-after"),
            "// AWAIT: inner",
        ),
        step_over_await_case(
            program.clone(),
            line("// AWAIT: outer"),
            line("// STEP: outer-after"),
            "// AWAIT: outer",
        ),
        step_over_await_case(
            program.clone(),
            line("// STEP: task"),
            line("// AWAIT: rounds"),
            "// STEP: task",
        ),
        step_over_await_case(
            program,
            line("// AWAIT: rounds"),
            line("truth::end(me);"),
            "// AWAIT: rounds",
        ),
    );
}

async fn stopped_task(handle: &crate::DebuggerHandle) -> u64 {
    let snapshot = handle.snapshot().await.expect("the state");
    let crate::InferiorState::Stopped { thread_id, .. } = snapshot.inferior else {
        panic!("not stopped: {:?}", snapshot.inferior);
    };
    let thread = snapshot
        .threads
        .iter()
        .find(|thread| thread.id == thread_id)
        .expect("the stopped thread");

    match &thread.activity {
        Some(crate::ThreadActivity::Task { task, .. }) => task.number,
        other => panic!("runs no task: {other:?}"),
    }
}

/// 2) Live Go 1.27 darwin/arm64 debugger + goroutine inspection + panic hook +
///    profiler goroutine snapshots.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end Go debugger, goroutine, panic, and profiler integration test"
)]
async fn live_macos_go_debugger_goroutines_panic_and_profiler() {
    let dir = temp_dir("go");
    let src = dir.join("main.go");
    let bin = dir.join("go_fixture");
    fs::write(dir.join("go.mod"), "module gofixture\n\ngo 1.24\n").expect("write go.mod");
    fs::write(
        &src,
        r#"package main

import (
	"os"
	"sync"
	"time"
)

//go:noinline
func burnWorker(n int) uint64 {
	var acc uint64 = 1
	for i := 0; i < n; i++ {
		acc = acc*6364136223846793005 + 1442695040888963407
	}
	return acc
}

//go:noinline
func stopMarker(v int) int {
	return v + 1
}

func blockedWorker(ready chan<- struct{}, done <-chan struct{}) {
	ready <- struct{}{}
	<-done
}

func main() {
	if len(os.Args) > 1 && os.Args[1] == "panic" {
		panic("boom from macos arm64 go")
	}
	if len(os.Args) > 1 && os.Args[1] == "profile" {
		var wg sync.WaitGroup
		for i := 0; i < 4; i++ {
			wg.Add(1)
			go func() {
				defer wg.Done()
				_ = burnWorker(80000000)
			}()
		}
		wg.Wait()
		return
	}
	ready := make(chan struct{}, 4)
	done := make(chan struct{})
	for i := 0; i < 4; i++ {
		go blockedWorker(ready, done)
	}
	for i := 0; i < 4; i++ {
		<-ready
	}
	time.Sleep(10 * time.Millisecond) // sleep-ok: workload
	_ = stopMarker(41)
	close(done)
}
"#,
    )
    .expect("write main.go");

    let build = Command::new("go")
        .current_dir(&dir)
        .args(["build", "-gcflags=all=-N -l", "-o"])
        .arg(&bin)
        .arg("main.go")
        .status()
        .expect("run go build");
    assert!(build.success(), "go build failed");

    // 2a) Live debugging + goroutine enumeration via `runtime.tls_g` + `runtime.allgs`.
    {
        let debugger = Debugger::new(&bin).expect("create Go debugger");
        let handle = debugger.handle();

        handle
            .add_breakpoint(BreakpointSpec::Function("main.stopMarker".into()))
            .await
            .expect("set Go breakpoint");

        let hit = handle.run().await.expect("run Go target");
        assert!(
            matches!(hit, StopReason::Breakpoint { .. }),
            "expected breakpoint at main.stopMarker, got {hit:?}"
        );

        let bt = handle.backtrace().await.expect("unwind Go frames");
        assert!(
            bt.frames.iter().any(|f| f
                .function
                .as_ref()
                .is_some_and(|fn_| fn_.name.as_ref() == "main.stopMarker")),
            "expected main.stopMarker in Go frames: {bt:?}"
        );

        let tasks = handle
            .program_tasks(None, 64)
            .await
            .expect("enumerate live Go goroutines");
        eprintln!(
            "macOS Go live goroutines: count={} gaps={:?} first={:?}",
            tasks.tasks.len(),
            tasks.gaps,
            tasks.tasks.first()
        );
        assert!(
            tasks.tasks.len() >= 5,
            "expected >= 5 program goroutines (main + 4 workers), got {} (gaps={:?})",
            tasks.tasks.len(),
            tasks.gaps
        );

        let _ = handle.kill().await;
    }

    // 2b) Go panic exception hook (`runtime.gopanic` on arm64 X0/X1).
    {
        let debugger = Debugger::new(&bin).expect("create Go panic debugger");
        let handle = debugger.handle();
        let stops = crate::ExceptionStops::default()
            .with("raised", true)
            .expect("enable Go raised panic filter");
        let _ = handle
            .set_exception_stops(stops)
            .await
            .expect("set exception stops");
        let stop = handle
            .run_with(LaunchOptions {
                arguments: vec!["panic".into()],
                ..LaunchOptions::default()
            })
            .await
            .expect("run Go panic target");
        eprintln!("macOS Go panic stop: {stop:?}");
        assert!(
            matches!(
                &stop,
                StopReason::LanguageException(exc)
                    if exc.message.contains("boom from macos arm64 go")
                        || exc.value.as_deref().is_some_and(|v| v.contains("boom from macos arm64 go"))
            ),
            "expected Go panic LanguageException with message, got {stop:?}"
        );

        let _ = handle.kill().await;
    }

    // 2c) Go profiler + goroutine snapshots.
    {
        let mut cmd = Command::new(&bin);
        cmd.arg("profile");
        let options = RecordOptions {
            source: SampleSource::Clock { rate: 499 },
            fallback_to_clock: false,
            off_cpu: true,
            snapshots: Some(Duration::from_millis(50)),
            stopping: Stopping::Allowed,
            ..RecordOptions::default()
        };
        let recording = record(cmd, &options).expect("record Go binary");
        assert!(recording.status.success());
        let top = recording.profile.top(StackView::Code);
        eprintln!(
            "macOS Go profile: samples={} tasks={} top={:?}",
            recording.profile.samples(),
            recording.profile.tasks().len(),
            &top[..top.len().min(6)]
        );
        assert!(
            top.iter().any(|f| f.name.contains("burnWorker")),
            "expected main.burnWorker in Go profile; top={top:?}"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

/// The runtime works on a thread's system stack, and calls the system's libraries there.
/// The profiler follows each such stack to the goroutine it works for.
#[test]
fn live_macos_go_profile_stacks_reach_their_goroutines() {
    let dir = temp_dir("go-stacks");
    let bin = dir.join("go_stacks");
    fs::write(dir.join("go.mod"), "module gostacks\n\ngo 1.24\n").expect("write go.mod");
    fs::write(
        dir.join("main.go"),
        r#"package main

import (
	"runtime"
	"sync"
	"time"
)

//go:noinline
func traces(pcs []uintptr) int {
	return runtime.Callers(0, pcs)
}

//go:noinline
func yields() {
	runtime.Gosched()
}

func main() {
	end := time.Now().Add(1200 * time.Millisecond)
	var group sync.WaitGroup
	for i := 0; i < 2; i++ {
		group.Add(2)
		go func() {
			defer group.Done()
			pcs := make([]uintptr, 32)
			for time.Now().Before(end) {
				for i := 0; i < 100; i++ {
					traces(pcs)
				}
			}
		}()
		go func() {
			defer group.Done()
			for time.Now().Before(end) {
				yields()
			}
		}()
	}
	group.Wait()
}
"#,
    )
    .expect("write main.go");
    let build = Command::new("go")
        .current_dir(&dir)
        .args(["build", "-o"])
        .arg(&bin)
        .arg("main.go")
        .status()
        .expect("run go build");
    assert!(build.success(), "go build failed");

    let options = RecordOptions {
        source: SampleSource::Clock { rate: 999 },
        fallback_to_clock: false,
        ..RecordOptions::default()
    };
    let recording = record(Command::new(&bin), &options).expect("record Go binary");
    assert!(recording.status.success());

    let stacks = recording.profile.stacks();
    let (mut traced, mut waited, mut cut) = (0, 0, 0);
    for stack in &stacks {
        let has = |name: &str| stack.functions.iter().any(|function| function == name);
        cut += usize::from(
            matches!(&stack.ending, StackEnding::Truncated(why) if why.contains("stack switch")),
        );
        for pair in stack.functions.windows(2) {
            let once = ["main.main", "runtime.mcall", "runtime.asmcgocall"];
            assert!(
                pair[0] != pair[1] || !once.contains(&pair[0].as_str()),
                "{stack:?}"
            );
        }

        if has("runtime.callers.func1") {
            // The runtime traces its own start too.
            assert_eq!(stack.ending, StackEnding::Complete, "{stack:?}");
            traced += usize::from(has("main.traces") && has("runtime.goexit"));
        }
        if has("__psynch_cvwait") {
            waited += 1;
            assert!(has("_pthread_cond_wait"), "{stack:?}");
        }
    }

    // The system's libraries say only roughly where a frame is as a function returns.
    assert!(cut * 100 <= stacks.len(), "{cut} of {} cut", stacks.len());
    assert!(traced > 200, "{traced} of {} samples", stacks.len());
    assert!(waited > 0, "no sample of a thread that waits");
    eprintln!(
        "{traced} traced, {waited} waited and {cut} cut of {}",
        stacks.len()
    );

    let _ = fs::remove_dir_all(&dir);
}

/// 3) Live Python 3.14 on macOS arm64: verifies `__DATA,PyRuntime` detection,
///    `macos-arm64-3.14` layout, profiler Python stack walking, and live
///    Python breakpoint + frame inspection via our ad-hoc signed `hook.dylib`.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end Python 3.14 profiler and live debugger breakpoint integration test"
)]
async fn live_macos_python_314_profiler_and_debugger() {
    let dir = temp_dir("python");
    let script = dir.join("workload.py");
    fs::write(
        &script,
        r#"import sys

def py_hot_leaf(n):
    total = 0
    for i in range(n):
        total = (total + i * 3) & 0xffffffff
    return total

def py_outer_driver():
    acc = 0
    for _ in range(40):
        acc += py_hot_leaf(100000)
    return acc

def py_bp_target(val):
    doubled = val * 2
    return doubled + 1

if len(sys.argv) > 1 and sys.argv[1] == "debug":
    ans = py_bp_target(21)
    print(ans)
else:
    print(py_outer_driver())
"#,
    )
    .expect("write workload.py");

    let py_exe = PathBuf::from(
        String::from_utf8(
            Command::new("python3")
                .args(["-c", "import sys; print(sys.executable)"])
                .output()
                .expect("locate python3")
                .stdout,
        )
        .expect("utf8 path")
        .trim(),
    );

    // 3a) Profiler userspace Python stack walking on macOS arm64.
    {
        let mut cmd = Command::new(&py_exe);
        cmd.arg(&script);
        let options = RecordOptions {
            source: SampleSource::Clock { rate: 999 },
            fallback_to_clock: false,
            off_cpu: false,
            ..RecordOptions::default()
        };
        let recording = record(cmd, &options).expect("record Python 3.14 script");
        assert!(recording.status.success());
        let top = recording.profile.top(StackView::Code);
        eprintln!(
            "macOS Python 3.14 profile: samples={} top={:?}",
            recording.profile.samples(),
            &top[..top.len().min(8)]
        );
        assert!(
            top.iter().any(|f| f.name.contains("py_hot_leaf")),
            "expected py_hot_leaf in Python profile; top={top:?}"
        );
        assert!(
            top.iter().any(|f| f.name.contains("py_outer_driver")),
            "expected py_outer_driver in Python profile; top={top:?}"
        );
    }

    // 3b) Live Python debugger breakpoint via ad-hoc signed arm64 `hook.dylib`.
    {
        let debugger = Debugger::new(&py_exe).expect("create Python debugger");
        let handle = debugger.handle();

        let bp = handle
            .add_breakpoint_with(
                BreakpointSpec::Source {
                    path: script.clone(),
                    line: LineNumber::new(16).expect("line 16"), // `doubled = val * 2`
                },
                crate::BreakpointOptions {
                    pending: true,
                    ..crate::BreakpointOptions::default()
                },
            )
            .await
            .expect("set Python source breakpoint");
        eprintln!("macOS Python breakpoint added: {bp:?}");

        let hit = handle
            .run_with(LaunchOptions {
                arguments: vec![script.as_os_str().to_os_string(), "debug".into()],
                ..LaunchOptions::default()
            })
            .await
            .expect("run python3");
        eprintln!("macOS Python breakpoint stop: {hit:?}");
        assert!(
            matches!(hit, StopReason::Breakpoint { .. }),
            "expected Python breakpoint stop, got {hit:?}"
        );

        let bt = handle.backtrace().await.expect("unwind Python frames");
        eprintln!("macOS Python frames: {bt:?}");
        assert!(
            bt.frames.iter().any(|f| {
                f.recorded
                    .as_ref()
                    .is_some_and(|r| r.function.as_ref() == "py_bp_target")
            }),
            "expected py_bp_target in live Python frames: {bt:?}"
        );

        let _ = handle.kill().await;
    }

    let _ = fs::remove_dir_all(&dir);
}

fn host_node_exe() -> PathBuf {
    PathBuf::from(
        String::from_utf8(
            Command::new("node")
                .args(["-p", "process.execPath"])
                .output()
                .expect("locate node")
                .stdout,
        )
        .expect("utf8 path")
        .trim(),
    )
}

/// 4a) Live Node.js 24 on macOS arm64: verifies Mach-O V8/Node extraction and
///     userspace V8 profiler stack walking.
#[test]
fn live_macos_node_24_profiler() {
    let dir = temp_dir("node-profile");
    let script = dir.join("workload.js");
    fs::write(
        &script,
        r"function jsHotLeaf(n) {
  let acc = 0;
  for (let i = 0; i < n; i++) {
    acc = (acc + (i * 3)) | 0;
  }
  return acc;
}

function jsOuterDriver() {
  const deadline = performance.now() + 150;
  let total = 0;
  do {
    total = (total + jsHotLeaf(500000)) | 0;
  } while (performance.now() < deadline);
  return total;
}

console.log(jsOuterDriver());
",
    )
    .expect("write workload.js");

    let node_exe = host_node_exe();
    let mut cmd = Command::new(&node_exe);
    cmd.arg(&script);
    let options = RecordOptions {
        source: SampleSource::Clock { rate: 999 },
        fallback_to_clock: false,
        off_cpu: false,
        ..RecordOptions::default()
    };
    let recording = record(cmd, &options).expect("record Node.js 24 script");
    assert!(recording.status.success());
    let top = recording.profile.top(StackView::Code);
    eprintln!(
        "macOS Node.js 24 profile: samples={} top={:?}",
        recording.profile.samples(),
        &top[..top.len().min(10)]
    );
    assert!(
        top.iter().any(|f| f.name.contains("jsHotLeaf")),
        "expected jsHotLeaf in Node.js profile; top={top:?}"
    );
    assert!(
        top.iter().any(|f| f.name.contains("jsOuterDriver")),
        "expected jsOuterDriver in Node.js profile; top={top:?}"
    );

    // The driver does almost nothing but call the other.
    let stacks = recording.profile.stacks();
    let has = |stack: &&SampledStack, name: &str| {
        stack
            .functions
            .iter()
            .any(|function| function.contains(name))
    };
    let driven = stacks.iter().filter(|stack| has(stack, "jsOuterDriver"));
    let hot = driven
        .clone()
        .filter(|stack| has(stack, "jsHotLeaf"))
        .count();
    let driven = driven.count();
    assert!(
        hot * 100 >= driven * 90,
        "{hot} of {driven} samples name jsHotLeaf"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// 4b) Live Node.js 24 on macOS arm64: verifies live JS source breakpoints via
///     the inspector protocol, JS frame/locals inspection, and async timer tasks.
#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end Node.js 24 live JS debugger breakpoint, locals, and async tasks gate"
)]
async fn live_macos_node_24_debugger() {
    let dir = temp_dir("node-debug");
    let script = dir.join("debug.js");
    let script_src = r"function jsBpTarget(val) {
  const doubled = val * 2;
  return doubled + 1;
}

function jsCaller() {
  const timer = setTimeout(() => {}, 60000); // sleep-ok: parked
  const ans = jsBpTarget(21);
  clearTimeout(timer);
  return ans;
}

console.log(jsCaller());
";
    fs::write(&script, script_src).expect("write debug.js");
    let bp_line = 1 + u64::try_from(
        script_src
            .lines()
            .position(|line| line.contains("return doubled + 1;"))
            .expect("bp line"),
    )
    .expect("small line");

    let node_exe = host_node_exe();
    let debugger = Debugger::new(&node_exe).expect("create Node.js debugger");
    let handle = debugger.handle();

    let bp = handle
        .add_breakpoint_with(
            BreakpointSpec::Source {
                path: script.clone(),
                line: LineNumber::new(bp_line).expect("one-based line"),
            },
            crate::BreakpointOptions {
                pending: true,
                ..crate::BreakpointOptions::default()
            },
        )
        .await
        .expect("set Node.js source breakpoint");
    eprintln!("macOS Node.js breakpoint added: {bp:?}");

    let hit = if let Ok(res) = tokio::time::timeout(
        std::time::Duration::from_secs(12),
        handle.run_with(LaunchOptions {
            arguments: vec![script.as_os_str().to_os_string()],
            ..LaunchOptions::default()
        }),
    )
    .await
    {
        res.expect("run node")
    } else {
        let dump = dir.join("flight.log");
        #[cfg(debug_assertions)]
        {
            let _ = crate::flight_recorder::dump(&dump);
            if let Ok(text) = fs::read_to_string(&dump) {
                let lines: Vec<&str> = text.lines().collect();
                let start = lines.len().saturating_sub(80);
                eprintln!(
                    "=== flight recorder tail ===\n{}",
                    lines[start..].join("\n")
                );
            }
        }
        let _ = handle.kill().await;
        panic!("timed out waiting for Node.js breakpoint stop");
    };
    eprintln!("macOS Node.js breakpoint stop: {hit:?}");
    assert!(
        matches!(hit, StopReason::Breakpoint { .. }),
        "expected Node.js breakpoint stop, got {hit:?}"
    );

    let bt = handle.backtrace().await.expect("unwind Node.js frames");
    let js_frame = bt
        .frames
        .iter()
        .find(|f| {
            f.recorded
                .as_ref()
                .is_some_and(|r| r.function.as_ref() == "jsBpTarget")
        })
        .unwrap_or_else(|| panic!("expected jsBpTarget in live Node.js frames: {bt:?}"));
    assert!(
        bt.frames.iter().any(|f| {
            f.recorded
                .as_ref()
                .is_some_and(|r| r.function.as_ref() == "jsCaller")
        }),
        "expected jsCaller in live Node.js frames: {bt:?}"
    );

    handle
        .select_frame(js_frame.id)
        .await
        .expect("select jsBpTarget frame");
    let vars = handle.variables().await.expect("inspect JS locals");
    eprintln!("macOS Node.js locals: {vars:?}");
    assert!(
        vars.variables
            .iter()
            .any(|v| v.name.as_ref() == "doubled" && format!("{v:?}").contains("42")),
        "expected doubled=42 in JS locals: {vars:?}"
    );

    let tasks = handle
        .tasks(None, 32)
        .await
        .expect("inspect Node.js async tasks");
    eprintln!("macOS Node.js tasks: {tasks:?}");
    assert!(
        tasks.tasks.iter().any(|t| {
            t.labels
                .iter()
                .any(|(k, v)| k.as_ref() == "type" && v.as_ref() == "Timeout")
        }),
        "expected pending Timeout handle in Node.js tasks: {tasks:?}"
    );

    let _ = handle.kill().await;
    let _ = fs::remove_dir_all(&dir);
}

/// The linked program does not say where the tables of trait objects are, so
/// their first method stands for them. `mark` has no methods, and optimized,
/// the other two share one. We say nothing then, rather than something wrong.
#[tokio::test]
async fn live_macos_trait_objects_show_their_value() {
    let source =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/rust/traits.rs");
    let dir = temp_dir("traits");

    for (level, expected) in [
        (
            0,
            [
                Some("User {id: 1, age: 2}"),
                Some("Order {id: 3, lines: 4}"),
                None,
            ],
        ),
        (2, [None, None, None]),
    ] {
        let bin = dir.join(format!("traits-{level}"));
        let status = Command::new("rustc")
            // As Cargo does. A dSYM leaves these tables out.
            .args(["--edition=2024", "-g", "-Csplit-debuginfo=unpacked"])
            .arg(format!("-Copt-level={level}"))
            .arg(&source)
            .arg("-o")
            .arg(&bin)
            .status();
        assert!(status.expect("run rustc").success());

        let debugger = Debugger::new(&bin).expect("open the program");
        let handle = debugger.handle();
        handle
            .add_breakpoint(BreakpointSpec::Function("stop".into()))
            .await
            .expect("break at stop");
        let reason = handle.run().await.expect("run to stop");
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{reason:?}"
        );

        for (name, expected) in ["user", "order", "mark"].into_iter().zip(expected) {
            let expression = Expression::parse(name).expect("a name");
            let shown = match handle.evaluate(&expression).await {
                Ok(Evaluation::Value { value, .. }) => match value.state {
                    VariableState::Available { presentation, .. } => {
                        presentation.map(|shown| shown.summary.to_string())
                    }
                    state => panic!("{name} at {level}: {state:?}"),
                },
                other => panic!("{name} at {level}: {other:?}"),
            };
            assert_eq!(shown.as_deref(), expected, "{name} at {level}");
        }
        debugger.shutdown().await.expect("shut the debugger down");
    }

    let _ = fs::remove_dir_all(&dir);
}
