//! Scripts that Node loads while the debugger waits for others.

use std::path::PathBuf;

use microscope::{BreakpointOptions, BreakpointSpec, LineNumber, StepKind, StopReason};

use crate::maps::where_stopped;
use crate::session::{LINES, NodeSession};
use crate::support::{ScratchDir, node};

const FIXTURE: &str = "loads.mjs";

fn line_of(marker: &str) -> u32 {
    let text = std::fs::read_to_string(node::fixture(FIXTURE)).expect("read the fixture");
    let index = text
        .lines()
        .position(|line| line.ends_with(&format!("// {marker}")))
        .unwrap_or_else(|| panic!("no line marked {marker}"));
    u32::try_from(index + 1).expect("a small line")
}

fn at(path: PathBuf, line: u32) -> (BreakpointSpec, BreakpointOptions) {
    let line = LineNumber::new(u64::from(line)).expect("a line");
    let options = BreakpointOptions {
        pending: true,
        ..BreakpointOptions::default()
    };
    (BreakpointSpec::Source { path, line }, options)
}

async fn place(session: &NodeSession) -> (String, u32) {
    let (path, line, ..) = where_stopped(session, "").await;
    (path, line)
}

/// Where the step ended, or why it did not.
async fn step(session: &mut NodeSession, kind: StepKind) -> (String, u32) {
    let reason = session.scenario.step_to_stop(kind).await;
    if matches!(
        reason,
        StopReason::StepIncomplete { .. } | StopReason::Exited(_)
    ) {
        return (format!("{reason:?}"), 0);
    }
    place(session).await
}

/// V8 forgets a step when it pauses in a script the step passes over, and loses one that leaves
/// Node's `require`.
#[tokio::test]
async fn steps_come_back_from_a_load_of_mapped_scripts() {
    let main = node::fixture(FIXTURE);
    let line = |marker: &str| (main.display().to_string(), line_of(marker));
    let mut lies = Vec::new();
    for entry in LINES {
        let scratch = ScratchDir::new("node-loads");
        let outermost = scratch.path().join("nested0.ts");
        let directory = scratch.path().display().to_string();
        let (mut session, reason, _events) =
            NodeSession::unlaunched_with(entry, FIXTURE, &[&directory, "nested"])
                .run_to_stop(vec![at(outermost.clone(), 1)])
                .await;
        assert!(
            matches!(reason, StopReason::ProgramBreakpoint { .. }),
            "node {entry}: {reason:?}"
        );

        session.scenario.resume_to_stop().await;
        let mut seen = vec![place(&session).await];
        for _ in 0..3 {
            seen.push(step(&mut session, StepKind::OverSource).await);
        }
        let outermost = |line| (outermost.display().to_string(), line);
        let expected = [outermost(1), outermost(2), line("IMPORT"), line("LOADED")];
        if seen != expected {
            lies.push(format!("node {entry}: {seen:#?}"));
        }
        session.shutdown().await;
    }
    assert!(lies.is_empty(), "{}", lies.join("\n"));
}
