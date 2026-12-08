use super::*;

const FIXTURES: [&str; 4] = [
    "cpp-stepping/gcc-o0/stepping",
    "cpp-stepping/clang-o0/stepping",
    "cpp-stepping/libcxx-o0/stepping",
    // Its landing pads can follow a call that never returns.
    "cpp-stepping/clang-cet/stepping",
];

fn main_line(marker: &str) -> u64 {
    source_line(
        "tests/fixtures/cpp/stepping/main.cpp",
        &format!("stepping: {marker}"),
    )
}

fn library_line(marker: &str) -> u64 {
    source_line(
        "tests/fixtures/cpp/stepping/library.cpp",
        &format!("stepping: {marker}"),
    )
}

async fn step_into_from(scenario: &mut Scenario, line: u64) -> (Option<String>, Option<u64>) {
    let breakpoint = scenario.add_source_breakpoint("main.cpp", line).await;
    assert!(matches!(
        scenario.resume_or_run().await,
        StopReason::Breakpoint { .. }
    ));

    scenario
        .operation(
            "remove the call's breakpoint",
            scenario.handle().remove_breakpoint(breakpoint.id),
        )
        .await;

    assert_eq!(
        scenario.step_to_stop(StepKind::IntoSource).await,
        StopReason::Step {
            kind: StepKind::IntoSource
        }
    );

    let location = scenario
        .operation("location", scenario.handle().current_location())
        .await;
    (
        location_function(&location).map(str::to_owned),
        location_line(&location),
    )
}

#[tokio::test]
async fn step_into_follows_calls_through_the_plt_into_a_library() {
    for fixture in FIXTURES {
        let mut scenario = Scenario::launch(fixture);

        // The first call binds the slot lazily; the second finds it bound.
        for call in ["first scaled", "second scaled"] {
            assert_eq!(
                step_into_from(&mut scenario, main_line(call)).await,
                (Some("scaled".to_owned()), Some(library_line("scaled"))),
                "{fixture}: {call}"
            );
        }

        // Clang's this-adjusting thunk tail-calls the method through the library's own PLT.
        assert_eq!(
            step_into_from(&mut scenario, main_line("measure")).await,
            (Some("size".to_owned()), Some(library_line("size"))),
            "{fixture}: virtual call through a thunk"
        );

        assert_eq!(
            scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0)),
            "{fixture}"
        );
        scenario.shutdown().await;
    }
}

async fn stop_at(scenario: &mut Scenario, file: &str, line: u64) {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/cpp/stepping")
        .join(file);
    let breakpoint = scenario
        .operation(
            "add a pending source breakpoint",
            scenario.handle().add_breakpoint_with(
                microscope::BreakpointSpec::Source {
                    path,
                    line: microscope::LineNumber::new(line).expect("line"),
                },
                microscope::BreakpointOptions {
                    pending: true,
                    ..microscope::BreakpointOptions::default()
                },
            ),
        )
        .await;

    assert!(matches!(
        scenario.resume_or_run().await,
        StopReason::Breakpoint { .. }
    ));

    scenario
        .operation(
            "remove the breakpoint",
            scenario.handle().remove_breakpoint(breakpoint.id),
        )
        .await;
}

async fn step_and_locate(scenario: &mut Scenario, kind: StepKind) -> (String, u64) {
    let reason = scenario.step_to_stop(kind).await;
    assert_eq!(reason, StopReason::Step { kind }, "{kind:?} lost control");

    let location = scenario
        .operation("location", scenario.handle().current_location())
        .await;
    (
        location_function(&location).unwrap_or_default().to_owned(),
        location_line(&location).unwrap_or_default(),
    )
}

async fn signed(scenario: &Scenario, name: &str) -> i128 {
    let variable = scenario
        .operation("read a variable", scenario.handle().variable(name))
        .await;
    match available_value(&variable.state) {
        microscope::VariableValue::Scalar(ScalarValue::Signed(value)) => *value,
        other => panic!("{name} is {other:?}"),
    }
}

async fn exits_cleanly(mut scenario: Scenario, fixture: &str) {
    assert_eq!(
        scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0)),
        "{fixture}"
    );
    scenario.shutdown().await;
}

/// Steps over lines in `function` until `line`. Clang gives the code that
/// picks a handler the function's closing line, so an exception can land a
/// line or two before its handler.
async fn next_to(scenario: &mut Scenario, fixture: &str, function: &str, line: u64) {
    let mut visited = Vec::new();
    loop {
        let location = scenario
            .operation("location", scenario.handle().current_location())
            .await;
        let here = location_line(&location).unwrap_or_default();
        visited.push(here);
        assert_eq!(
            location_function(&location),
            Some(function),
            "{fixture}: {visited:?}"
        );
        if here == line {
            return;
        }

        assert!(
            visited.len() < 8,
            "{fixture}: never reached {line}: {visited:?}"
        );
        scenario.step_to_stop(StepKind::OverSource).await;
    }
}

#[tokio::test]
async fn finish_from_a_throwing_frame_stops_where_the_exception_lands() {
    for fixture in FIXTURES {
        let mut scenario = Scenario::launch(fixture);
        stop_at(&mut scenario, "library.cpp", library_line("library throw")).await;

        // relay has no handler, but its cleanup is where control comes back to it.
        let (function, _) = step_and_locate(&mut scenario, StepKind::Out).await;
        assert_eq!(function, "relay", "{fixture}");

        let (function, _) = step_and_locate(&mut scenario, StepKind::Out).await;
        assert_eq!(function, "caught", "{fixture}");
        next_to(&mut scenario, fixture, "caught", main_line("handler")).await;

        exits_cleanly(scenario, fixture).await;
    }
}

#[tokio::test]
async fn source_steps_from_a_throw_follow_the_exception_to_its_handler() {
    for fixture in FIXTURES {
        for kind in [StepKind::OverSource, StepKind::IntoSource] {
            let mut scenario = Scenario::launch(fixture);
            stop_at(&mut scenario, "library.cpp", library_line("library throw")).await;

            let mut visited = Vec::new();
            for _ in 0..16 {
                let (function, line) = step_and_locate(&mut scenario, kind).await;
                visited.push(format!("{function}:{line}"));
                if function == "caught" {
                    break;
                }
            }

            assert!(
                visited
                    .last()
                    .is_some_and(|last| last.starts_with("caught:")),
                "{fixture} {kind:?}: {visited:?}"
            );
            next_to(&mut scenario, fixture, "caught", main_line("handler")).await;

            exits_cleanly(scenario, fixture).await;
        }
    }
}

#[tokio::test]
async fn next_over_a_call_that_handles_its_own_exception_stays_in_the_caller() {
    for fixture in FIXTURES {
        let mut scenario = Scenario::launch(fixture);
        stop_at(&mut scenario, "main.cpp", main_line("caught throw")).await;

        assert_eq!(
            step_and_locate(&mut scenario, StepKind::OverSource).await,
            ("main".to_owned(), main_line("after caught")),
            "{fixture}"
        );

        exits_cleanly(scenario, fixture).await;
    }
}

#[tokio::test]
async fn exceptions_stop_in_the_activation_that_catches_them() {
    for fixture in FIXTURES {
        let mut scenario = Scenario::launch(fixture);
        stop_at(&mut scenario, "main.cpp", main_line("countdown throw")).await;
        assert_eq!(signed(&scenario, "depth").await, 0, "{fixture}");

        let (function, _) = step_and_locate(&mut scenario, StepKind::Out).await;
        assert_eq!(function, "countdown", "{fixture}");
        assert_eq!(signed(&scenario, "depth").await, 1, "{fixture}");
        next_to(&mut scenario, fixture, "countdown", main_line("rethrow")).await;
        assert_eq!(signed(&scenario, "depth").await, 1, "{fixture}");

        // Depth 1 ends its handler, then depth 2 catches the exception for good.
        let mut depths = Vec::new();
        while depths.last() != Some(&2) {
            assert!(depths.len() < 8, "{fixture}: {depths:?}");
            let (function, _) = step_and_locate(&mut scenario, StepKind::OverSource).await;
            assert_eq!(function, "countdown", "{fixture}");
            depths.push(signed(&scenario, "depth").await);
        }
        assert!(
            depths.iter().all(|depth| [1, 2].contains(depth)),
            "{fixture}: {depths:?}"
        );

        exits_cleanly(scenario, fixture).await;
    }
}

const INLINE_FIXTURES: [&str; 2] = [
    // GCC leaves zero-length inlined calls behind, with lines of their own.
    "cpp-stepping/gcc-og/inline",
    // Clang 20 and later starts the inlined lambda at an address with no line.
    "cpp-stepping/clang-og/inline",
];

fn inline_line(marker: &str) -> u64 {
    source_line(
        "tests/fixtures/cpp/stepping/inline.cpp",
        &format!("stepping: {marker}"),
    )
}

#[tokio::test]
async fn a_line_whose_inlined_calls_left_no_code_stops_on_that_line() {
    for fixture in INLINE_FIXTURES {
        let mut scenario = Scenario::launch(fixture);
        stop_at(&mut scenario, "inline.cpp", inline_line("for_each")).await;

        let location = scenario
            .operation("location", scenario.handle().current_location())
            .await;
        assert_eq!(
            (location_function(&location), location_line(&location)),
            (Some("main"), Some(inline_line("for_each"))),
            "{fixture}"
        );

        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn step_into_an_inlined_lambda_stops_only_at_lines() {
    let line = inline_line;
    for fixture in INLINE_FIXTURES {
        let mut scenario = Scenario::launch(fixture);
        stop_at(&mut scenario, "inline.cpp", line("for_each")).await;

        let mut visited = Vec::new();
        while visited.last() != Some(&("operator()".to_owned(), line("lambda"))) {
            assert!(visited.len() < 8, "{fixture}: {visited:?}");
            let stop = step_and_locate(&mut scenario, StepKind::IntoSource).await;
            assert_ne!(
                stop.1, 0,
                "{fixture}: a step stopped with no line: {visited:?}"
            );
            visited.push(stop);
        }

        scenario.shutdown().await;
    }
}
