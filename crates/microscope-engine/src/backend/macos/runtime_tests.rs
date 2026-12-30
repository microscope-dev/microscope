//! Live macOS arm64 tests for Darwin-unique runtime mechanics not duplicated by
//! cross-platform `tests/{tokio,go,python,node,debugger}/` suites:
//! - Go system-stack unwinding across Darwin `__psynch_cvwait` / `_pthread_cond_wait`.
//! - Rust trait-object vtable symbol resolution under macOS `-Csplit-debuginfo=unpacked` OSO.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

use crate::profiler::{RecordOptions, SampleSource, StackEnding, record};
use crate::{BreakpointSpec, Debugger, Evaluation, Expression, StopReason, VariableState};

fn temp_dir(tag: &str) -> PathBuf {
    super::test_util::temp_dir("runtime-test", tag)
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
            assert_eq!(stack.ending, StackEnding::Complete, "{stack:?}");
            traced += usize::from(has("main.traces") && has("runtime.goexit"));
        }
        if has("__psynch_cvwait") {
            waited += 1;
            assert!(has("_pthread_cond_wait"), "{stack:?}");
        }
    }

    assert!(cut * 100 <= stacks.len(), "{cut} of {} cut", stacks.len());
    assert!(traced > 200, "{traced} of {} samples", stacks.len());
    assert!(waited > 0, "no sample of a thread that waits");
    eprintln!(
        "{traced} traced, {waited} waited and {cut} cut of {}",
        stacks.len()
    );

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
