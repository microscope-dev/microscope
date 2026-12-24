//! Node's loader, where V8 waits for the breakpoints in a script that is about to run.

use std::path::{Path, PathBuf};

use microscope::timings::{Options, Recording};
use microscope::{BreakpointOptions, BreakpointSpec, ExitStatus, LineNumber, StepKind, StopReason};

use crate::maps::where_stopped;
use crate::session::{LINES, NodeSession, Pending};
use crate::support::{ScratchDir, node};

const FIXTURE: &str = "loads.mjs";

/// The ways that need V8's own pause come last: once it is on, it covers the others too.
const WAYS: [&str; 11] = [
    "required",
    "imported",
    "required_module",
    "compiled",
    "source_module",
    "worker",
    "hooked",
    "named",
    "generated",
    "script",
    "context",
];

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

fn in_function(name: &str) -> (BreakpointSpec, BreakpointOptions) {
    let options = BreakpointOptions {
        pending: true,
        ..BreakpointOptions::default()
    };
    (BreakpointSpec::Function(format!("js:{name}")), options)
}

fn loads(entry: &str, directory: &Path, ways: &[&str]) -> Pending {
    let directory = directory.display().to_string();
    let arguments = std::iter::once(directory.as_str())
        .chain(ways.iter().copied())
        .collect::<Vec<_>>();
    NodeSession::unlaunched_with_arguments(
        entry,
        FIXTURE,
        &["--experimental-vm-modules"],
        &arguments,
    )
}

async fn place(session: &NodeSession) -> (String, u32) {
    let (path, line, ..) = where_stopped(session, "").await;
    (path, line)
}

/// Continues or steps. Returns where the program stopped, or why it did not stop there.
async fn go(session: &mut NodeSession, step: Option<StepKind>) -> (String, u32) {
    let reason = match step {
        Some(kind) => session.scenario.step_to_stop(kind).await,
        None => session.scenario.resume_to_stop().await,
    };
    if matches!(
        reason,
        StopReason::StepIncomplete { .. } | StopReason::Exited(_)
    ) {
        return (format!("{reason:?}"), 0);
    }
    place(session).await
}

/// Each script begins with a function that its second line calls, so both lines run at once.
#[tokio::test]
async fn a_mapped_script_stops_at_its_first_lines_however_it_is_loaded() {
    let mut lies = Vec::new();
    for entry in LINES {
        let scratch = ScratchDir::new("node-loads");
        let source = |way: &str| scratch.path().join(format!("{way}.ts"));
        let (mut session, reason, _events) = loads(entry, scratch.path(), &WAYS)
            .run_to_stop(Vec::new())
            .await;
        assert!(
            matches!(reason, StopReason::ProgramBreakpoint { .. }),
            "node {entry}: {reason:?}"
        );
        for (spec, options) in
            (WAYS.iter()).flat_map(|way| [at(source(way), 1), at(source(way), 2)])
        {
            let handle = session.scenario.handle();
            session
                .scenario
                .operation("add breakpoint", handle.add_breakpoint_with(spec, options))
                .await;
        }

        let mut seen = Vec::new();
        let mut reason = session.scenario.resume_to_stop().await;
        while matches!(reason, StopReason::Breakpoint { .. }) && seen.len() < 2 * WAYS.len() {
            seen.push(place(&session).await);
            reason = session.scenario.resume_to_stop().await;
        }
        let expected = (WAYS.iter())
            .flat_map(|way| [2, 1].map(|line| (source(way).display().to_string(), line)))
            .collect::<Vec<_>>();
        if seen != expected || reason != StopReason::Exited(ExitStatus::Code(0)) {
            lies.push(format!(
                "node {entry}: saw {seen:#?}, then {reason:?}; output:\n{}",
                session.output()
            ));
        }
        session.shutdown().await;
    }
    assert!(lies.is_empty(), "{}", lies.join("\n"));
}

/// The first script that has the function is the one that runs first, whichever way it is loaded.
#[tokio::test]
async fn a_function_breakpoint_stops_in_a_script_however_it_is_loaded() {
    let mut lies = Vec::new();
    for entry in LINES {
        let scratch = ScratchDir::new("node-loads");
        let (mut session, mut reason, _events) = loads(entry, scratch.path(), &WAYS)
            .run_to_stop(vec![in_function("helper")])
            .await;
        let mut seen = Vec::new();
        while !matches!(reason, StopReason::Exited(_)) && seen.len() < 2 * WAYS.len() {
            if matches!(reason, StopReason::Breakpoint { .. }) {
                seen.push(place(&session).await);
            }
            reason = session.scenario.resume_to_stop().await;
        }
        let expected = (WAYS.iter())
            .map(|way| scratch.path().join(format!("{way}.ts")))
            .map(|source| (source.display().to_string(), 1))
            .collect::<Vec<_>>();
        if seen != expected || reason != StopReason::Exited(ExitStatus::Code(0)) {
            lies.push(format!(
                "node {entry}: saw {seen:#?}, then {reason:?}; output:\n{}",
                session.output()
            ));
        }
        session.shutdown().await;
    }
    assert!(lies.is_empty(), "{}", lies.join("\n"));
}

/// V8 pauses in the loader for each of the scripts, and loses a step that leaves Node's `require`.
#[tokio::test]
async fn steps_come_back_from_a_load_of_mapped_scripts() {
    const OVER: Option<StepKind> = Some(StepKind::OverSource);
    const OUT: Option<StepKind> = Some(StepKind::Out);
    let main = node::fixture(FIXTURE);
    let line = |marker: &str| (main.display().to_string(), line_of(marker));
    let mut lies = Vec::new();
    for entry in LINES {
        let scratch = ScratchDir::new("node-loads");
        let source = |index: u32| scratch.path().join(format!("nested{index}.ts"));
        let nested = |index, line| (source(index).display().to_string(), line);
        let (mut session, reason, _events) = loads(entry, scratch.path(), &["nested"; 3])
            .run_to_stop(vec![
                at(main.clone(), line_of("REQUIRE")),
                at(source(0), 1),
                // The innermost script has the name, so V8 pauses in the loader for it once more.
                in_function("innermost"),
            ])
            .await;
        assert!(
            matches!(reason, StopReason::ProgramBreakpoint { .. }),
            "node {entry}: {reason:?}"
        );

        let first = [
            (None, line("REQUIRE")),
            (OVER, nested(0, 1)),
            (OVER, nested(0, 2)),
            (OVER, line("IMPORT")),
            (OVER, line("LOADED")),
        ];
        // The scripts load again, now with a breakpoint in the innermost.
        let again = [
            (None, line("REQUIRE")),
            (OVER, nested(0, 1)),
            (OVER, nested(3, 2)),
            (OVER, nested(2, 2)),
            (None, line("REQUIRE")),
            (None, nested(0, 1)),
            (OUT, nested(3, 2)),
            (OUT, nested(2, 2)),
        ];
        let mut seen = Vec::new();
        for (kind, _) in &first {
            seen.push(go(&mut session, *kind).await);
        }
        let handle = session.scenario.handle();
        let (spec, options) = at(source(3), 2);
        session
            .scenario
            .operation("add breakpoint", handle.add_breakpoint_with(spec, options))
            .await;
        for (kind, _) in &again {
            seen.push(go(&mut session, *kind).await);
        }

        let expected = first.into_iter().chain(again).map(|(_, place)| place);
        if seen != expected.collect::<Vec<_>>() {
            lies.push(format!("node {entry}: {seen:#?}"));
        }
        session.shutdown().await;
    }
    assert!(lies.is_empty(), "{}", lies.join("\n"));
}

/// Counts what microscope asks V8 for, which is the same on a slow computer. A pause needs a request
/// to end it, so this also counts the pauses.
async fn a_load_asks_nothing_of_v8_for_each_file(entry: &str) {
    const FILES: u64 = 300;
    // The requests for each file with a breakpoint on a line, and with one in a function.
    const COSTS: [(&str, u64, u64); 3] = [
        ("functions", 0, 0),
        // V8 has to stop for microscope to read each source map.
        ("mapped", 1, 0),
        // The text of a module is searched once V8 has compiled it.
        ("modules", 0, 1),
    ];

    let mut lies = Vec::new();
    for (kind, line, function) in COSTS {
        for (waits, most) in [
            (at("never-loaded.ts".into(), 1), line),
            (in_function("neverLoaded"), function),
        ] {
            let scratch = ScratchDir::new("node-loads");
            let directory = scratch.path().display().to_string();
            let arguments = [&*directory, &FILES.to_string(), kind];
            let pending = NodeSession::unlaunched_with(entry, "many.cjs", &arguments);

            let recording = Recording::start(Options::default()).expect("count requests");
            let (session, reason, _events) = pending.run_to_stop(vec![waits.clone()]).await;
            let output = session.output();
            session.shutdown().await;
            let counted = recording.finish().expect("the counts").counters;

            // Setting the breakpoint up takes far fewer requests than there are files.
            let requests = counted.get("v8_requests").copied().unwrap_or_default();
            if requests == 0
                || requests / FILES > most
                || reason != StopReason::Exited(ExitStatus::Code(0))
                || !output.contains("loaded in ")
            {
                lies.push(format!(
                    "{kind}, {:?}: {requests} requests for {FILES} files, not {most} for each; {reason:?}; output:\n{output}",
                    waits.0
                ));
            }
        }
    }
    assert!(lies.is_empty(), "node {entry}: {}", lies.join("\n"));
}

// These run at the same time, each in its own process.

#[tokio::test]
async fn a_load_asks_nothing_of_v8_for_each_file_in_node_26() {
    a_load_asks_nothing_of_v8_for_each_file("26").await;
}

#[tokio::test]
async fn a_load_asks_nothing_of_v8_for_each_file_in_node_24() {
    a_load_asks_nothing_of_v8_for_each_file("24").await;
}

#[tokio::test]
async fn a_load_asks_nothing_of_v8_for_each_file_in_node_22() {
    a_load_asks_nothing_of_v8_for_each_file("22").await;
}
