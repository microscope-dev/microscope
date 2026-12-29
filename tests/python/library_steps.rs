//! Steps pass over Python's standard library and stop in what it calls back.

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use microscope::{
    BreakpointOptions, BreakpointSpec, CodeRole, ExitStatus, LineNumber, StackFrame, StepKind,
    StepRuntime, StopReason,
};

use crate::session::PythonSession;
use crate::support::python;

const FIXTURE: &str = "library.py";

fn marked(marker: &str) -> u32 {
    let text = std::fs::read_to_string(python::fixture(FIXTURE)).expect("read the fixture");
    let index = text
        .lines()
        .position(|line| line.ends_with(&format!("# {marker}")))
        .unwrap_or_else(|| panic!("no line is marked {marker}"));
    u32::try_from(index + 1).expect("a small line")
}

async fn launch(build: &str, marker: &str) -> PythonSession {
    let at = BreakpointSpec::Source {
        path: python::fixture(FIXTURE),
        line: LineNumber::new(marked(marker).into()).expect("a one-based line"),
    };
    let options = BreakpointOptions {
        pending: true,
        ..BreakpointOptions::default()
    };
    let (session, reason, _) =
        PythonSession::launch_to_stop(build, FIXTURE, &[], vec![(at, options)]).await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{}: {reason:?}: {}",
        session.context(),
        session.output()
    );
    session
}

async fn frames(session: &mut PythonSession) -> (StackFrame, Vec<StackFrame>) {
    let snapshot = session.scenario.snapshot().await;
    let selected = snapshot.selected_frame.expect("a selected frame");
    let trace = session
        .scenario
        .operation("backtrace", session.scenario.handle().backtrace())
        .await;
    let frames = trace.frames.to_vec();
    let frame = frames.iter().find(|frame| frame.id == selected);
    (frame.expect("the selected frame").clone(), frames)
}

/// The function, file and line of the selected frame.
async fn place(session: &mut PythonSession) -> (String, String, u32) {
    let (frame, _) = frames(session).await;
    let recorded = frame
        .recorded
        .unwrap_or_else(|| panic!("{}: not a Python frame", session.context()));
    let place = recorded.place.expect("a place");
    let file = place.path.rsplit('/').next().unwrap_or_default().to_owned();
    (recorded.function.to_string(), file, place.line)
}

async fn steps_pass_over_the_library(build: &str) {
    let text = std::fs::read_to_string(python::fixture(FIXTURE)).expect("read the fixture");
    let wanted = (1..)
        .zip(text.lines())
        .filter(|(_, line)| line.contains(" INTO: "))
        .map(|(number, _)| number)
        .collect::<BTreeSet<u32>>();

    let mut session = launch(build, "BEGIN").await;
    let mut lines = Vec::new();
    loop {
        let started = Instant::now();
        let kind = StepKind::IntoSource;
        let reason = session.scenario.step_to_stop(kind).await;
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{build}: a slow step after {lines:?}"
        );
        if reason == StopReason::Exited(ExitStatus::Code(0)) {
            break;
        }

        assert_eq!(
            reason,
            StopReason::Step { kind },
            "{build}: after {lines:?}"
        );
        let (function, file, line) = place(&mut session).await;
        assert_eq!(
            file, FIXTURE,
            "{build}: after {lines:?}: {function} at line {line}"
        );
        lines.push(line);
        assert!(lines.len() < 200, "{build}: {lines:?}");
    }

    let missed = wanted
        .iter()
        .filter(|line| !lines.contains(line))
        .collect::<Vec<_>>();
    assert!(
        missed.is_empty(),
        "{build}: no stop at {missed:?} in {lines:?}"
    );
}

#[tokio::test]
async fn steps_pass_over_the_library_on_3_12() {
    steps_pass_over_the_library("3.12").await;
}

#[tokio::test]
async fn steps_pass_over_the_library_on_3_14() {
    steps_pass_over_the_library("3.14").await;
}

#[tokio::test]
async fn steps_pass_over_the_library_on_3_15t() {
    steps_pass_over_the_library("3.15t").await;
}

#[tokio::test]
async fn steps_pass_over_the_library_on_debian() {
    steps_pass_over_the_library("debian-3.13").await;
}

#[tokio::test]
async fn next_and_finish_leave_the_library_with_the_callback() {
    for kind in [StepKind::OverSource, StepKind::Out] {
        let mut session = launch("3.14", "INTO: default").await;
        let reason = session.scenario.step_to_stop(kind).await;
        assert_eq!(reason, StopReason::Step { kind });
        let (function, file, _) = place(&mut session).await;
        assert_eq!((&*function, &*file), ("main", FIXTURE), "{kind:?}");
        session.shutdown().await;
    }
}

#[tokio::test]
async fn a_setting_lets_steps_enter_the_library() {
    let mut session = launch("3.14", "BEGIN").await;
    session
        .scenario
        .operation(
            "set the step setting",
            session
                .scenario
                .handle()
                .set_step_runtime(StepRuntime::Library),
        )
        .await;

    let kind = StepKind::IntoSource;
    let mut function = String::new();
    for _ in 0..12 {
        let reason = session.scenario.step_to_stop(kind).await;
        assert_eq!(reason, StopReason::Step { kind });
        let at = place(&mut session).await;
        function = at.0;
        if at.1 != FIXTURE {
            break;
        }
    }
    assert_eq!(function, "dumps");

    // A step that begins in the library may stop there, whatever the setting.
    session
        .scenario
        .operation(
            "set the step setting",
            session
                .scenario
                .handle()
                .set_step_runtime(StepRuntime::Skip),
        )
        .await;
    let kind = StepKind::OverSource;
    let reason = session.scenario.step_to_stop(kind).await;
    assert_eq!(reason, StopReason::Step { kind });
    assert_eq!(place(&mut session).await.0, "dumps");
    session.shutdown().await;
}

#[tokio::test]
async fn the_librarys_frames_have_its_role() {
    let mut session = launch("3.14", "INTO: default").await;
    let (_, frames) = frames(&mut session).await;
    let roles = frames
        .iter()
        .filter_map(|frame| Some((&*frame.recorded.as_ref()?.function, frame.role)))
        .collect::<Vec<_>>();
    let role = |name: &str| roles.iter().find(|(function, _)| *function == name);
    assert_eq!(role("default"), Some(&("default", CodeRole::Ordinary)));
    assert_eq!(role("dumps"), Some(&("dumps", CodeRole::Library)));
    assert_eq!(role("main"), Some(&("main", CodeRole::Ordinary)));
    session.shutdown().await;
}
