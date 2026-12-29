//! Steps pass over Go's standard library and stop in what it calls back.

use std::collections::BTreeSet;
use std::process::Stdio;

use microscope::{BreakpointSpec, ExitStatus, LaunchOptions, LineNumber, StepKind, StopReason};

use crate::support::{self, Scenario};

const SOURCE: &str = "tests/fixtures/go/library/main.go";

async fn at_the_beginning(fixture: &str) -> Scenario {
    let mut scenario = crate::invariants::checked(fixture);
    let line = support::source_line(SOURCE, "// STEP: begin");
    let breakpoint = scenario
        .add_breakpoint_spec(BreakpointSpec::Source {
            path: "library/main.go".into(),
            line: LineNumber::new(line).expect("one-based"),
        })
        .await;
    let reason = scenario
        .run_with_to_stop(LaunchOptions {
            stdout: Some(Stdio::null()),
            ..LaunchOptions::default()
        })
        .await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{fixture}: {reason:?}"
    );
    scenario.remove_breakpoint(breakpoint.id).await;
    scenario
}

/// The file and line where the program stopped.
async fn stopped_at(scenario: &Scenario) -> Option<(String, u64)> {
    let location = scenario
        .operation("location", scenario.handle().current_location())
        .await;
    let source = location.image.source?;
    let image = scenario.handle().module_image();
    let path = image.source_file(source.file)?.path.display().to_string();
    Some((path, source.line.get()))
}

#[tokio::test]
async fn steps_stop_only_in_the_program_from_its_first_line_to_its_end() {
    let text = std::fs::read_to_string(SOURCE).expect("read the program");
    let wanted = (1..)
        .zip(text.lines())
        .filter(|(_, line)| line.contains("// INTO: "))
        .map(|(number, _)| number)
        .collect::<BTreeSet<u64>>();

    for fixture in ["library-go-o0", "library-go-o2", "library-go-trimpath"] {
        let mut scenario = at_the_beginning(fixture).await;
        let mut lines = Vec::new();
        let kind = StepKind::IntoSource;

        loop {
            let reason = scenario.step_to_stop(kind).await;
            if reason == StopReason::Exited(ExitStatus::Code(0)) {
                break;
            }

            assert_eq!(
                reason,
                StopReason::Step { kind },
                "{fixture}: after {lines:?}"
            );
            let (path, line) = stopped_at(&scenario).await.expect("a line");
            assert!(
                path.ends_with("main.go"),
                "{fixture}: {path}:{line} after {lines:?}"
            );
            lines.push(line);
            assert!(lines.len() < 150, "{fixture}: {lines:?}");
        }

        let missed = wanted
            .iter()
            .filter(|line| !lines.contains(line))
            .collect::<Vec<_>>();
        assert!(
            missed.is_empty(),
            "{fixture}: no stop at {missed:?} in {lines:?}"
        );
    }
}
