use microscope::{BreakpointSpec, CodeRole, LineNumber, StopReason};

use crate::session::PythonSession;
use crate::support::python;

const FIXTURE: &str = "bootstrap.py";

#[test]
fn launch_sitecustomize_does_not_fail_when_interpreter_has_no_own_sitecustomize() {
    let dir = std::env::temp_dir().join(format!(
        "microscope-sitecustomize-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    std::fs::write(
        dir.join("sitecustomize.py"),
        include_str!("../../crates/microscope-runtimes/src/runtime_model/python/launch.py"),
    )
    .expect("write sitecustomize");

    // standalone-3.14 has no distro sitecustomize.py, matching uv's builds.
    let python = python::interpreter("standalone-3.14");
    let output = std::process::Command::new(&python)
        .env("PYTHONPATH", &dir)
        .args(["-c", "import sys; print(sys.version_info[:2])"])
        .output()
        .expect("run standalone python");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        output.status.success(),
        "status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stderr.contains("KeyError") && !stderr.contains("Error in sitecustomize"),
        "unexpected sitecustomize error on stderr: {stderr}"
    );
}

#[tokio::test]
async fn a_launch_bootstrap_is_invisible_and_takes_breakpoints_as_the_program_runs() {
    for interpreter in ["3.12", "3.13"] {
        launch_bootstrap_is_invisible_and_takes_breakpoints(interpreter).await;
    }
}

async fn launch_bootstrap_is_invisible_and_takes_breakpoints(interpreter: &str) {
    let site = python::fixture("site");
    let site = site.to_str().expect("a UTF-8 fixture path");
    let mut session =
        PythonSession::launch_with(interpreter, FIXTURE, &[], &[("PYTHONPATH", site)]).await;
    session.wait_for_output("READY").await;
    let context = session.context();
    let output = session.output();

    for expected in [
        "SITE 1".to_owned(),
        format!("SEES {site} [] False"),
        "THREADS 1".to_owned(),
        format!("CHILD {site} [] False"),
    ] {
        assert!(
            output.lines().any(|line| line == expected),
            "{context}: no {expected:?} in:\n{output}"
        );
    }

    let text = std::fs::read_to_string(python::fixture(FIXTURE)).expect("read the fixture");
    let line = text
        .lines()
        .position(|line| line.ends_with("# LOOP_LINE"))
        .expect("a marked line");

    session
        .scenario
        .operation(
            "break in the loop",
            session
                .scenario
                .handle()
                .add_breakpoint(BreakpointSpec::Source {
                    path: python::fixture(FIXTURE),
                    line: LineNumber::new(line as u64 + 1).expect("a one-based line"),
                }),
        )
        .await;
    let reason = session.finish_run().await;
    assert!(
        matches!(reason, StopReason::Breakpoint { address: None, .. }),
        "{context}: {reason:?}: {}",
        session.output()
    );
    assert!(session.integer("count").await >= 1, "{context}");

    let snapshot = session.scenario.snapshot().await;
    let ours = snapshot
        .threads
        .iter()
        .filter(|thread| thread.name.as_deref() == Some("microscope"))
        .collect::<Vec<_>>();
    assert_eq!(ours.len(), 1, "{context}: {:?}", snapshot.threads);
    let trace = session.backtrace(ours[0].id).await;
    let python = trace
        .frames
        .iter()
        .filter(|frame| frame.recorded.is_some())
        .collect::<Vec<_>>();
    assert!(!python.is_empty(), "{context}: {trace:?}");

    for frame in python {
        assert_eq!(frame.role, CodeRole::Interpreter, "{context}: {frame:?}");
    }

    session.shutdown().await;
}
