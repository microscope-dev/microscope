use std::fs::File;
use std::path::PathBuf;
use std::process::Stdio;

use microscope::{
    ExceptionStops, ExitStatus, InferiorState, LanguageExceptionKind, LaunchOptions, StepKind,
    StopReason, ThreadActivity,
};

use crate::invariants::checked;
use crate::stops::{evaluated, line};
use crate::support::truth::Report;
use crate::support::{Scenario, ScratchDir};

const SOURCE: &str = "panics/src/main.rs";
const SIGABRT: u64 = 6;

struct Launched {
    scenario: Scenario,
    reason: StopReason,
    output: PathBuf,
    _scratch: ScratchDir,
}

async fn launched(fixture: &str, case: &str, stops: Option<ExceptionStops>) -> Launched {
    launched_args(fixture, &[case], stops).await
}

async fn launched_args(fixture: &str, cases: &[&str], stops: Option<ExceptionStops>) -> Launched {
    let scratch = ScratchDir::new("panics");
    let output = scratch.path().join("stdout");
    let mut scenario = checked(fixture);

    if let Some(stops) = stops {
        scenario
            .operation(
                "exception stops",
                scenario.handle().set_exception_stops(stops),
            )
            .await;
    }

    let reason = scenario
        .run_with_to_stop(LaunchOptions {
            arguments: cases.iter().map(|&case| case.into()).collect(),
            stdout: Some(Stdio::from(File::create(&output).expect("an output file"))),
            stderr: Some(Stdio::null()),
            ..LaunchOptions::default()
        })
        .await;

    Launched {
        scenario,
        reason,
        output,
        _scratch: scratch,
    }
}

impl Launched {
    fn truth(&self) -> Vec<Vec<String>> {
        Report::read(&self.output)
            .lines()
            .map(<[String]>::to_vec)
            .collect()
    }

    fn hooked(&self) -> (String, u64, Option<u64>) {
        let truth = self.truth();

        let panic = truth
            .iter()
            .rev()
            .find(|fields| fields[0] == "panic")
            .unwrap_or_else(|| panic!("no panic reported: {truth:?}"));

        assert!(panic[2].ends_with(SOURCE), "{panic:?}");

        (
            panic[1].clone(),
            panic[3].parse().expect("a line"),
            panic[4].parse().ok(),
        )
    }
}

fn exception(reason: &StopReason, context: &str) -> String {
    let StopReason::LanguageException(exception) = reason else {
        panic!("{context}: {reason:?}");
    };

    assert_eq!(exception.kind, LanguageExceptionKind::Raised, "{context}");
    exception.message.to_string()
}

async fn selected(scenario: &Scenario) -> (String, u64) {
    let location = scenario
        .operation("location", scenario.handle().current_location())
        .await;

    let source = location.image.source.expect("the frame has a line");
    let image = scenario.handle().module_image();

    let path = image
        .source_file(source.file)
        .map(|file| file.path.display().to_string())
        .unwrap_or_default();

    (path, source.line.get())
}

async fn check_panic(launched: &mut Launched, context: &str, message: &str, marker: &str) {
    let (hooked, at, task) = launched.hooked();
    assert_eq!(hooked, message, "{context}");

    let expected = line(SOURCE, marker);
    assert_eq!(at, expected, "{context}: the hook's line");

    assert_eq!(
        exception(&launched.reason, context),
        format!("panicked: {message}")
    );

    let (path, line) = selected(&launched.scenario).await;
    assert!(path.ends_with(SOURCE), "{context}: {path}");
    assert_eq!(line, expected, "{context}");

    let snapshot = launched.scenario.snapshot().await;
    let InferiorState::Stopped { thread_id, .. } = snapshot.inferior else {
        panic!("{context}: not stopped");
    };

    let activity = snapshot
        .threads
        .iter()
        .find(|thread| thread.id == thread_id)
        .and_then(|thread| thread.activity.clone());

    let runs = match activity {
        Some(ThreadActivity::Task { task, .. }) => Some(task.number),
        _ => None,
    };

    assert_eq!(runs, task, "{context}: {activity:?}");
}

async fn check_panic_machinery(scenario: &Scenario) {
    let trace = crate::stops::backtrace(scenario).await;

    let roles = trace
        .frames
        .iter()
        .map(|frame| {
            (
                frame
                    .function
                    .as_ref()
                    .map(|function| function.name.to_string()),
                frame.role,
            )
        })
        .collect::<Vec<_>>();

    for names in [
        &["rust_panic"][..],
        &["panic_with_hook", "rust_panic_with_hook"],
        &["panic_handler", "begin_panic_handler"],
        &["panic_fmt"],
    ] {
        assert!(
            roles.iter().any(|(function, role)| {
                function
                    .as_deref()
                    .is_some_and(|function| names.contains(&function))
                    && *role == microscope::CodeRole::Panic
            }),
            "{names:?}: {roles:?}"
        );
    }
}

struct CaughtCase {
    case: &'static str,
    message: &'static str,
    ending: &'static str,
    check_machinery: bool,
}

async fn run_caught_batch(fixture: &str, cases: &[CaughtCase]) {
    let args: Vec<&str> = cases.iter().map(|c| c.case).collect();
    let mut launched = launched_args(fixture, &args, None).await;

    for (index, item) in cases.iter().enumerate() {
        let context = format!("{fixture} {}", item.case);
        let marker = format!("// PANIC: {}", item.case);
        check_panic(&mut launched, &context, item.message, &marker).await;
        if item.check_machinery {
            check_panic_machinery(&launched.scenario).await;
        }

        let next = launched.scenario.resume_to_stop().await;
        if index + 1 < cases.len() {
            launched.reason = next;
        } else {
            assert_eq!(next, StopReason::Exited(ExitStatus::Code(0)), "{context}");
        }
    }

    let truth = launched.truth();
    for ending in ["joined", "recovered"] {
        let expected = cases.iter().filter(|c| c.ending == ending).count();
        let actual = truth
            .iter()
            .filter(|fields| fields[0] == ending && fields[1] == "true")
            .count();
        assert_eq!(actual, expected, "{fixture} {ending}: {truth:?}");
    }

    launched.scenario.shutdown().await;
}

#[tokio::test]
async fn caught_and_task_panics_stop_where_they_panicked_on_o0() {
    run_caught_batch(
        "tokio-panics-o0",
        &[
            CaughtCase {
                case: "str",
                message: "a static message",
                ending: "joined",
                check_machinery: false,
            },
            CaughtCase {
                case: "format",
                message: "formatted 7 times",
                ending: "joined",
                check_machinery: true,
            },
            CaughtCase {
                case: "unwrap",
                message: "called `Option::unwrap()` on a `None` value",
                ending: "joined",
                check_machinery: false,
            },
            CaughtCase {
                case: "parse",
                message: "a small number: ParseIntError { kind: InvalidDigit }",
                ending: "joined",
                check_machinery: false,
            },
            CaughtCase {
                case: "blocking",
                message: "blocking",
                ending: "joined",
                check_machinery: false,
            },
            CaughtCase {
                case: "local",
                message: "local",
                ending: "joined",
                check_machinery: false,
            },
            CaughtCase {
                case: "current",
                message: "current",
                ending: "joined",
                check_machinery: false,
            },
            CaughtCase {
                case: "caught",
                message: "caught here",
                ending: "recovered",
                check_machinery: false,
            },
        ],
    )
    .await;
}

#[tokio::test]
async fn caught_and_task_panics_stop_where_they_panicked_on_o3() {
    run_caught_batch(
        "tokio-panics-o3",
        &[
            CaughtCase {
                case: "format",
                message: "formatted 7 times",
                ending: "joined",
                check_machinery: false,
            },
            CaughtCase {
                case: "unwrap",
                message: "called `Option::unwrap()` on a `None` value",
                ending: "joined",
                check_machinery: false,
            },
        ],
    )
    .await;
}

#[tokio::test]
async fn a_panic_stops_where_it_panicked_under_legacy_mangling() {
    let message = "formatted 7 times";
    let mut launched = launched("tokio-panics-legacy", "format", None).await;
    check_panic(&mut launched, "legacy", message, "// PANIC: format").await;
    launched.scenario.shutdown().await;
}

#[tokio::test]
async fn a_panic_in_main_stops_and_then_exits_as_rust_does() {
    let fixture = "tokio-panics-o0";
    let mut launched = launched(fixture, "main", None).await;
    check_panic(&mut launched, fixture, "in main", "// PANIC: main").await;

    let reason = launched.scenario.resume_to_stop().await;
    assert_eq!(
        reason,
        StopReason::Exited(ExitStatus::Code(101)),
        "{fixture}"
    );

    launched.scenario.shutdown().await;
}

#[tokio::test]
async fn a_panic_with_a_value_names_its_type() {
    for fixture in ["tokio-panics-o0", "tokio-panics-o3"] {
        let launched = launched(fixture, "any", None).await;
        let StopReason::LanguageException(raised) = &launched.reason else {
            panic!("{fixture}: {:?}", launched.reason);
        };

        assert_eq!(raised.message.as_ref(), "panicked with a value of type i32");

        let value = raised
            .value
            .as_deref()
            .expect("an expression for the value");

        let held = evaluated(&launched.scenario, value).await;

        assert_eq!(
            microscope::value_summary(held.type_info.as_ref(), &held.state),
            "Some(42)",
            "{value}"
        );

        let (path, line) = selected(&launched.scenario).await;
        assert!(path.ends_with(SOURCE), "{fixture}: {path}");
        assert_eq!(line, crate::stops::line(SOURCE, "// PANIC: any"));

        launched.scenario.shutdown().await;
    }
}

#[tokio::test]
async fn a_resumed_panic_stops_again_as_a_resumption() {
    for fixture in ["tokio-panics-o0", "tokio-panics-o3"] {
        let mut launched = launched(fixture, "resume", None).await;
        check_panic(&mut launched, fixture, "first", "// PANIC: first").await;

        let reason = launched.scenario.resume_to_stop().await;
        assert_eq!(exception(&reason, fixture), "panic resumed: first");

        let (_, line) = selected(&launched.scenario).await;
        assert_eq!(line, crate::stops::line(SOURCE, "// PANIC: resume"));

        let reason = launched.scenario.resume_to_stop().await;
        assert_eq!(reason, StopReason::Exited(ExitStatus::Code(0)), "{fixture}");

        launched.scenario.shutdown().await;
    }
}

#[tokio::test]
async fn a_panic_while_unwinding_stops_then_aborts() {
    for fixture in ["tokio-panics-o0", "tokio-panics-o3"] {
        let mut launched = launched(fixture, "drop", None).await;
        check_panic(&mut launched, fixture, "unwinding", "// PANIC: unwinding").await;

        launched.reason = launched.scenario.resume_to_stop().await;
        check_panic(
            &mut launched,
            fixture,
            "dropped while unwinding",
            "// PANIC: drop",
        )
        .await;

        let reason = launched.scenario.resume_to_stop().await;
        assert!(
            matches!(&reason, StopReason::Exception(info) if info.code == SIGABRT),
            "{fixture}: {reason:?}"
        );

        launched.scenario.shutdown().await;
    }
}

#[tokio::test]
async fn an_aborting_panic_stops_before_it_aborts() {
    let mut launched = launched("tokio-panics-abort", "format", None).await;
    check_panic(
        &mut launched,
        "abort",
        "formatted 7 times",
        "// PANIC: format",
    )
    .await;

    let reason = launched.scenario.resume_to_stop().await;
    assert!(
        matches!(&reason, StopReason::Exception(info) if info.code == SIGABRT),
        "{reason:?}"
    );

    launched.scenario.shutdown().await;
}

#[tokio::test]
async fn panics_chosen_not_to_stop_run_as_natively() {
    let fixture = "tokio-panics-o0";
    let native = std::process::Command::new(Scenario::fixture(fixture))
        .arg("format")
        .stderr(Stdio::null())
        .output()
        .expect("the fixture runs");

    let stops = ExceptionStops::default()
        .with("rust-panic", false)
        .expect("Rust declares its panics");

    let launched = launched(fixture, "format", Some(stops)).await;
    assert_eq!(launched.reason, StopReason::Exited(ExitStatus::Code(0)));
    assert_eq!(
        std::fs::read(&launched.output).expect("the output"),
        native.stdout
    );

    launched.scenario.shutdown().await;
}

/// Stops at the line of `case`, which panics once it goes on.
async fn before_the_panic(fixture: &str, case: &str, stops: ExceptionStops) -> Scenario {
    let mut scenario = checked(fixture);
    scenario
        .operation(
            "exception stops",
            scenario.handle().set_exception_stops(stops),
        )
        .await;

    let at = line(SOURCE, &format!("// PANIC: {case}"));
    let breakpoint = scenario.add_source_breakpoint(SOURCE, at).await;
    let reason = scenario
        .run_with_to_stop(LaunchOptions {
            arguments: vec![case.into()],
            stdout: Some(Stdio::null()),
            stderr: Some(Stdio::null()),
            ..LaunchOptions::default()
        })
        .await;
    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{fixture} {case}: {reason:?}"
    );

    scenario.remove_breakpoint(breakpoint.id).await;
    scenario
}

#[tokio::test]
async fn next_and_finish_into_a_panic_stop_at_it_with_its_message() {
    for (case, message) in [
        ("str", "a static message"),
        ("format", "formatted 7 times"),
        ("unwrap", "called `Option::unwrap()` on a `None` value"),
        (
            "index",
            "index out of bounds: the len is 2 but the index is 3",
        ),
    ] {
        for kind in [StepKind::OverSource, StepKind::Out] {
            let context = format!("{kind:?} {case}");
            let mut scenario =
                before_the_panic("tokio-panics-o0", case, ExceptionStops::default()).await;

            let reason = scenario.step_to_stop(kind).await;
            assert_eq!(exception(&reason, &context), format!("panicked: {message}"));
            let (path, at) = selected(&scenario).await;
            assert!(path.ends_with(SOURCE), "{context}: {path}");
            assert_eq!(at, line(SOURCE, &format!("// PANIC: {case}")), "{context}");
            scenario.shutdown().await;
        }
    }
}

#[tokio::test]
async fn next_over_a_catch_unwind_ends_on_the_next_line() {
    for stops in [ExceptionStops::default(), ExceptionStops::NONE] {
        let context = format!("{stops:?}");
        let mut scenario = before_the_panic("tokio-panics-o0", "calm", stops).await;
        let kind = StepKind::OverSource;
        assert_eq!(
            scenario.step_to_stop(kind).await,
            StopReason::Step { kind },
            "{context}"
        );
        assert_eq!(
            crate::stops::place(&scenario).await,
            ("main".to_owned(), line(SOURCE, "// PANIC: calm") + 1),
            "{context}"
        );
        scenario.shutdown().await;
    }
}
