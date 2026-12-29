use std::path::{Path, PathBuf};

use microscope::{
    BreakpointOptions, BreakpointSpec, LineNumber, StepRuntime, StepSkips, StopReason,
};

use crate::oracle::{self, BatchCase, Command, Pause, Skipping};
use crate::session::NodeSession;
use crate::support::{ScratchDir, node};

const FIXTURE: &str = "steps.js";

fn line_of(marker: &str) -> u64 {
    let text = std::fs::read_to_string(node::fixture(FIXTURE)).expect("read the fixture");
    let index = text
        .lines()
        .position(|line| line.contains(&format!("// {marker}")))
        .unwrap_or_else(|| panic!("no line marked {marker}"));
    index as u64 + 1
}

struct Case {
    marker: &'static str,
    commands: &'static [Command],
    skipping: Skipping<'static>,
}

const fn case(marker: &'static str, commands: &'static [Command]) -> Case {
    Case {
        marker,
        commands,
        skipping: Skipping {
            directories: &[],
            enter: false,
        },
    }
}

// Ordered across 3 top-level passes of steps.js so all 10 cases execute in one Node session
// with the exact same top-level call stack as standalone steps.js:
//   Pass 0: CALLS -> COUNTDOWN -> EMITS -> MAPS -> RELAYS
//   Pass 1: LEAF -> LISTENER -> RELAYS (skip /vendor/)
//   Pass 2: EMITS (enter runtime) -> AWAITS
const CASES: [Case; 10] = [
    case(
        "CALLS",
        &[
            Command::Into,
            Command::Over,
            Command::Out,
            Command::Over,
            Command::Over,
        ],
    ),
    case("COUNTDOWN", &[Command::Over, Command::Over, Command::Into]),
    case(
        "EMITS",
        &[Command::Into, Command::Out, Command::Over, Command::Into],
    ),
    case("MAPS", &[Command::Into, Command::Over, Command::Out]),
    case("RELAYS", &[Command::Into, Command::Over, Command::Out]),
    case("LEAF", &[Command::Out, Command::Over]),
    case("LISTENER", &[Command::Over, Command::Over]),
    Case {
        marker: "RELAYS",
        commands: &[Command::Into, Command::Out, Command::Over],
        skipping: Skipping {
            directories: &["/vendor/"],
            enter: false,
        },
    },
    Case {
        marker: "EMITS",
        commands: &[Command::Into, Command::Over],
        skipping: Skipping {
            directories: &[],
            enter: true,
        },
    },
    case("AWAITS", &[Command::Over, Command::Over]),
];

fn batched_script(scratch: &ScratchDir) -> PathBuf {
    let source = std::fs::read_to_string(node::fixture(FIXTURE)).expect("read the fixture");
    let head = source
        .split_once("\ncalls(5);")
        .expect("steps.js driver calls")
        .0;
    let script = scratch.path().join(FIXTURE);
    std::fs::write(
        &script,
        format!(
            "{head}\n\
calls(5);\n\
countdown(3);\n\
emits();\n\
maps();\n\
relays();\n\
calls(5);\n\
emits();\n\
relays();\n\
emits();\n\
awaits().then((value) => console.log(`awaited ${{value}}`));\n"
        ),
    )
    .expect("write batched steps.js");
    std::os::unix::fs::symlink(node::fixture("vendor"), scratch.path().join("vendor"))
        .expect("symlink vendor directory");
    script
}

async fn configure_skipping(session: &NodeSession, skipping: Skipping<'_>) {
    let handle = session.scenario.handle();
    let globs: Vec<_> = skipping
        .directories
        .iter()
        .map(|directory| format!("**{directory}**"))
        .collect();
    let skips = StepSkips::parse(&globs).expect("skip patterns");
    session
        .scenario
        .operation("skip", handle.set_step_skips(skips))
        .await;
    session
        .scenario
        .operation(
            "enter the runtime",
            handle.set_step_runtime(if skipping.enter {
                StepRuntime::Library
            } else {
                StepRuntime::Skip
            }),
        )
        .await;
}

fn breakpoint_at(script: &Path, line: u64) -> (BreakpointSpec, BreakpointOptions) {
    (
        BreakpointSpec::Source {
            path: script.to_path_buf(),
            line: LineNumber::new(line).expect("a line"),
        },
        BreakpointOptions {
            pending: true,
            ..BreakpointOptions::default()
        },
    )
}

async fn run_all(entry: &str, script: &Path, lines: &[u64]) -> Vec<Vec<Pause>> {
    let pending = NodeSession::unlaunched(entry, script.to_str().expect("UTF-8 script path"));
    configure_skipping(&pending, CASES[0].skipping).await;
    let (spec, options) = breakpoint_at(script, lines[0]);
    let mut bp_id = pending
        .scenario
        .operation(
            "add breakpoint",
            pending.scenario.handle().add_breakpoint_with(spec, options),
        )
        .await
        .id;
    let (mut session, reason, _events) = pending.run_to_stop(Vec::new()).await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "node {entry} case 0: {reason:?}"
    );

    let mut all_seen = Vec::with_capacity(CASES.len());
    for (index, case) in CASES.iter().enumerate() {
        if index > 0 {
            session.scenario.remove_breakpoint(bp_id).await;
            configure_skipping(&session, case.skipping).await;
            let (spec, options) = breakpoint_at(script, lines[index]);
            bp_id = session
                .scenario
                .operation(
                    "add breakpoint",
                    session.scenario.handle().add_breakpoint_with(spec, options),
                )
                .await
                .id;
            let reason = session.scenario.resume_to_stop().await;
            assert!(
                matches!(reason, StopReason::Breakpoint { .. }),
                "node {entry} case {index} ({}): {reason:?}",
                case.marker
            );
        }
        let mut seen = vec![oracle::selected(&session.scenario).await];
        for command in case.commands {
            session.scenario.step_to_stop(command.kind()).await;
            seen.push(oracle::selected(&session.scenario).await);
        }
        all_seen.push(seen);
    }
    session.shutdown().await;
    all_seen
}

async fn steps_end_where_v8_ends_them(entry: &str) {
    let scratch = ScratchDir::new("node-steps");
    let script = batched_script(&scratch);
    let lines: Vec<u64> = CASES.iter().map(|case| line_of(case.marker)).collect();
    let batch_cases: Vec<BatchCase<'_>> = CASES
        .iter()
        .zip(&lines)
        .map(|(case, &line)| BatchCase {
            line,
            commands: case.commands,
            skipping: case.skipping,
        })
        .collect();

    let expected = oracle::pauses_batched(entry, &script, &batch_cases);
    let seen = run_all(entry, &script, &lines).await;

    let mut mismatches = Vec::new();
    for ((case, seen), expected) in CASES.iter().zip(&seen).zip(&expected) {
        let differences = oracle::differences(seen, expected);
        if !differences.is_empty() {
            let (marker, commands, skipping) = (case.marker, case.commands, case.skipping);
            mismatches.push(format!(
                "node {entry} {marker} {commands:?} {skipping:?}:\n  {}",
                differences.join("\n  ")
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[tokio::test]
async fn javascript_steps_end_where_v8_ends_them_on_26() {
    steps_end_where_v8_ends_them("26").await;
}

#[tokio::test]
async fn javascript_steps_end_where_v8_ends_them_on_24() {
    steps_end_where_v8_ends_them("24").await;
}

#[tokio::test]
async fn javascript_steps_end_where_v8_ends_them_on_22() {
    steps_end_where_v8_ends_them("22").await;
}
