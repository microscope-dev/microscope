use super::*;

const FIXTURES: [&str; 2] = [
    "cpp-stepping/gcc-o0/stepping",
    "cpp-stepping/clang-o0/stepping",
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
