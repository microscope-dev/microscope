use std::time::{Duration, Instant};

use microscope::{BreakpointOptions, BreakpointSpec, ExitStatus, StopReason};

use crate::oracle;
use crate::session::NodeSession;
use crate::support::node;

const FIXTURE: &str = "functions.js";
const LIBRARY: &str = "functions_lib.mjs";

/// The functions of a file whose lines end in their names, in order.
fn functions(file: &str) -> Vec<(String, u32)> {
    let text = std::fs::read_to_string(node::fixture(file)).expect("read the fixture");
    (1..)
        .zip(text.lines())
        .filter(|(_, line)| line.contains(" 1; }"))
        .filter_map(|(number, line)| Some((number, line.rsplit_once(" // ")?.1)))
        .filter(|(_, name)| !name.contains(' '))
        .map(|(number, name)| (name.to_owned(), number))
        .collect()
}

fn breakpoint(name: &str) -> (BreakpointSpec, BreakpointOptions) {
    let options = BreakpointOptions {
        pending: true,
        ..BreakpointOptions::default()
    };
    (BreakpointSpec::Function(format!("js:{name}")), options)
}

/// Why a breakpoint is pending, or the empty string.
async fn pending(session: &NodeSession, name: &str) -> String {
    let handle = session.scenario.handle();
    let snapshot = session
        .scenario
        .operation("snapshot", handle.snapshot())
        .await;
    let breakpoint = (snapshot.breakpoints.iter())
        .find(|breakpoint| breakpoint.spec == self::breakpoint(name).0)
        .unwrap_or_else(|| panic!("no breakpoint on {name}"));
    let reasons = breakpoint.pending_locations.iter();
    reasons.map(|place| place.reason.to_string()).collect()
}

/// Runs the fixture with a breakpoint on each of its functions.
async fn stops_at_first_calls(entry: &str) {
    let mut expected = functions(LIBRARY);
    expected.extend(functions(FIXTURE));
    // V8 puts two lines above the text that `new Function` is given.
    let nameless = [("evaluated", 1), ("constructed", 3)];
    expected.extend(nameless.map(|(name, line)| (name.to_owned(), line)));
    assert!(expected.len() > 25, "{expected:?}");

    let names = expected.iter().map(|(name, _)| name.as_str());
    let breakpoints = names.chain(["never"]).map(breakpoint).collect();
    let (mut session, mut reason, _events) = NodeSession::unlaunched(entry, FIXTURE)
        .run_to_stop(breakpoints)
        .await;

    let mut seen = Vec::new();
    while matches!(reason, StopReason::Breakpoint { .. }) {
        let pause = oracle::selected(&session.scenario).await;
        // V8 calls a getter `get width`, and a function that is a property `Shape.shared`.
        let name = pause.function.rsplit(['.', ' ']).next().unwrap_or_default();
        seen.push((name.to_owned(), pause.line));
        if seen.len() == expected.len() {
            break;
        }
        reason = session.scenario.resume_to_stop().await;
    }
    let never = pending(&session, "never").await;

    session.resume().await;
    session.wrote("READY").await;
    let handle = session.scenario.handle();
    let qualified = handle
        .add_breakpoint_with(breakpoint("Shape.area").0, BreakpointOptions::default())
        .await
        .map_err(|error| error.to_string());
    let (spec, options) = breakpoint("added");
    session
        .scenario
        .operation("add breakpoint", handle.add_breakpoint_with(spec, options))
        .await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !pending(&session, "added").await.is_empty() {
        assert!(Instant::now() < deadline, "node {entry}: stayed pending");
        tokio::time::sleep(Duration::from_millis(5)).await; // sleep-ok: poll
    }
    session.feed();
    let stopped = session.next_stop().await;
    let last = match stopped {
        StopReason::Breakpoint { .. } => oracle::selected(&session.scenario).await.function,
        other => format!("{other:?}"),
    };
    let reason = session.scenario.resume_to_stop().await;

    let qualified = qualified.expect_err("a function has no qualified name");
    let output = session.output();
    session.shutdown().await;

    assert_eq!(seen, expected, "node {entry}:\n{output}");
    assert_eq!(last, "added", "node {entry}:\n{output}");
    assert_eq!(reason, StopReason::Exited(ExitStatus::Code(0)), "{entry}");
    assert!(
        never.contains("no script that has loaded has a function named never"),
        "node {entry}: {never}"
    );
    assert!(qualified.contains("use js:area"), "{qualified}");
}

// A process has one debugger session, and these run at the same time.

#[tokio::test]
async fn a_function_breakpoint_stops_at_the_first_call_in_node_26() {
    stops_at_first_calls("26").await;
}

#[tokio::test]
async fn a_function_breakpoint_stops_at_the_first_call_in_node_24() {
    stops_at_first_calls("24").await;
}

#[tokio::test]
async fn a_function_breakpoint_stops_at_the_first_call_in_node_22() {
    stops_at_first_calls("22").await;
}
