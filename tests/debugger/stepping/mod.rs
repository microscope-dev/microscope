mod advanced;

use super::*;

#[tokio::test]
async fn source_step_into_stops_after_the_physical_prologue_with_readable_parameters() {
    for case in entry_boundary_cases() {
        let mut scenario = Scenario::launch(case.fixture);
        let expected = expected_physical_entry(&scenario, &case);
        scenario.run_to_line(case.source, case.call_line).await;

        let mut entered = false;
        for _ in 0..32 {
            scenario.step(StepKind::IntoSource).await;
            if location_function(&location(&scenario).await) == Some(case.function) {
                entered = true;
                assert_entry_stop(&scenario, &case, expected).await;
                break;
            }
        }
        assert!(
            entered,
            "{} did not enter {} within the source-step budget",
            case.fixture, case.function
        );
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn clang_o0_inline_steps_cover_entry_body_return_caller_and_exit() {
    let (mut scenario, _) = launch_boundary_scenario("stepping-boundaries-clang-o0").await;

    let inlined = boundary_source_step(
        &mut scenario,
        StepKind::IntoSource,
        "first inline statement",
    )
    .await;
    assert_eq!(location_function(&inlined), Some("inline_adjust"));
    assert_eq!(location_line(&inlined), Some(24));
    let physical = inlined.image.physical_instance;
    let sink = fixture_symbol_address(&scenario, &inlined, "boundary_sink");
    assert_eq!(boundary_sink_value(&scenario, sink).await, 0);

    for (expected_line, expected_sink) in [(25, 0), (26, 6)] {
        let loc =
            boundary_source_step(&mut scenario, StepKind::OverSource, "next inline statement")
                .await;
        assert_eq!(location_line(&loc), Some(expected_line));
        assert_eq!(location_function(&loc), Some("inline_adjust"));
        assert_eq!(loc.image.physical_instance, physical);
        assert_eq!(
            boundary_sink_value(&scenario, sink).await,
            expected_sink,
            "inline statement {expected_line} has the wrong stop-before side effects"
        );
    }

    let caller = boundary_source_step(
        &mut scenario,
        StepKind::OverSource,
        "logical caller after inline return",
    )
    .await;
    assert_eq!(caller.image.physical_instance, physical);
    assert_eq!(location_function(&caller), Some("main"));
    assert_eq!(location_line(&caller), Some(30));

    let following_call = boundary_source_step(
        &mut scenario,
        StepKind::OverSource,
        "statement following inline call",
    )
    .await;
    assert_eq!(location_function(&following_call), Some("main"));
    assert_eq!(location_line(&following_call), Some(31));

    assert_exits_zero(&mut scenario).await;
    assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
}

#[tokio::test]
async fn next_walks_the_entire_boundary_fixture_to_a_normal_exit() {
    for fixture in [
        "stepping-boundaries-gcc-o0",
        "stepping-boundaries-clang-o0",
        "stepping-boundaries-gcc-o2",
        "stepping-boundaries-clang-o2",
    ] {
        let (mut scenario, _) = launch_boundary_scenario(fixture).await;
        let call = advance_to_boundary_inline_call(&mut scenario, fixture).await;
        let sink = fixture_symbol_address(&scenario, &call, "boundary_sink");

        for (expected_line, expected_sink) in [(31, 6), (33, 11), (34, 22), (35, 4)] {
            let mut reached = false;
            for _ in 0..3 {
                let loc = boundary_source_step(
                    &mut scenario,
                    StepKind::OverSource,
                    "full next walk location",
                )
                .await;
                assert_eq!(location_function(&loc), Some("main"), "{fixture}: {loc:?}");
                let line = location_line(&loc).expect("main next stop has source");
                assert!(
                    line <= expected_line,
                    "{fixture} skipped past expected line {expected_line} to {line}"
                );
                if line == expected_line {
                    reached = true;
                    break;
                }
            }
            assert!(
                reached,
                "{fixture} did not reach main line {expected_line} within the step budget"
            );
            assert_eq!(
                boundary_sink_value(&scenario, sink).await,
                expected_sink,
                "{fixture} did not execute the expected callee before main line {expected_line}"
            );
        }

        let mut exit = scenario.step_to_stop(StepKind::OverSource).await;
        if matches!(exit, StopReason::Step { .. }) {
            assert_eq!(
                location_line(&location(&scenario).await),
                Some(36),
                "{fixture} added an unexpected stop after main's return"
            );
            exit = scenario.step_to_stop(StepKind::OverSource).await;
        }
        assert_eq!(
            exit,
            StopReason::Exited(ExitStatus::Code(0)),
            "{fixture} did not preserve the inferior's normal exit while next completed"
        );
        assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
    }
}

#[tokio::test]
async fn finish_distinguishes_inline_and_physical_frames_across_the_boundary_fixture() {
    for fixture in [
        "stepping-boundaries-gcc-o0",
        "stepping-boundaries-clang-o0",
        "stepping-boundaries-gcc-o2",
        "stepping-boundaries-clang-o2",
    ] {
        let (mut scenario, main) = launch_boundary_scenario(fixture).await;
        let main_physical = main.image.physical_instance;

        let inlined =
            boundary_source_step(&mut scenario, StepKind::IntoSource, "inline activation").await;
        assert_eq!(
            location_function(&inlined),
            Some("inline_adjust"),
            "{fixture}: {inlined:?}"
        );
        assert_eq!(inlined.image.physical_instance, main_physical);
        assert_eq!(location_line(&inlined), Some(24), "{fixture}: {inlined:?}");
        let sink = fixture_symbol_address(&scenario, &inlined, "boundary_sink");
        assert_eq!(
            boundary_sink_value(&scenario, sink).await,
            0,
            "{fixture} executed inline user work before its entry stop"
        );

        let after_inline =
            boundary_source_step(&mut scenario, StepKind::Out, "caller after inline finish").await;
        assert_eq!(after_inline.image.physical_instance, main_physical);
        assert_eq!(location_function(&after_inline), Some("main"));
        let after_inline_line = location_line(&after_inline).expect("inline finish has source");
        assert!(
            (30..=31).contains(&after_inline_line),
            "{fixture} finished inline_adjust at unexpected line {after_inline_line}"
        );

        advance_boundary_to_line(&mut scenario, fixture, 31).await;
        for case in [
            (31, "marked_returns", 11, 33),
            (33, "marked_returns", 22, 34),
            (34, "no_prologue", 4, 35),
        ] {
            finish_boundary_physical_call(&mut scenario, fixture, main_physical, sink, case).await;
        }

        advance_boundary_to_line(&mut scenario, fixture, 35).await;
        assert_eq!(
            scenario.step_to_stop(StepKind::Out).await,
            StopReason::Exited(ExitStatus::Code(0)),
            "{fixture} top-level finish did not preserve normal process exit"
        );
        assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
    }
}

#[tokio::test]
async fn rust_o0_inline_steps_cross_source_holes_and_return_to_the_caller() {
    let fixture = "stepping-boundaries-rust-o0";
    let (mut scenario, _) = launch_boundary_scenario(fixture).await;
    advance_boundary_to_line(&mut scenario, fixture, 39).await;

    let inlined = boundary_source_step(
        &mut scenario,
        StepKind::IntoSource,
        "first Rust inline statement",
    )
    .await;
    assert_eq!(location_function(&inlined), Some("inline_adjust"));
    assert_eq!(location_line(&inlined), Some(31));
    let physical = inlined.image.physical_instance;
    let sink = fixture_symbol_address(&scenario, &inlined, "RUST_BOUNDARY_SINK");
    assert_eq!(boundary_sink_value(&scenario, sink).await, 0);

    for (expected_line, expected_sink) in [(32, 0), (33, 6)] {
        let loc = boundary_source_step(
            &mut scenario,
            StepKind::OverSource,
            "next Rust inline statement",
        )
        .await;
        assert_eq!(location_function(&loc), Some("inline_adjust"));
        assert_eq!(location_line(&loc), Some(expected_line));
        assert_eq!(loc.image.physical_instance, physical);
        assert_eq!(boundary_sink_value(&scenario, sink).await, expected_sink);
    }

    let caller = boundary_source_step(
        &mut scenario,
        StepKind::OverSource,
        "Rust caller after inline return",
    )
    .await;
    assert_eq!(location_function(&caller), Some("main"));
    assert_eq!(location_line(&caller), Some(39));
    assert_eq!(caller.image.physical_instance, physical);

    let following_call = boundary_source_step(
        &mut scenario,
        StepKind::OverSource,
        "Rust statement following inline call",
    )
    .await;
    assert_eq!(location_function(&following_call), Some("main"));
    assert_eq!(location_line(&following_call), Some(40));

    assert_exits_zero(&mut scenario).await;
    assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
}

#[tokio::test]
async fn rust_o2_inline_steps_follow_optimized_statements_and_return_to_the_caller() {
    let fixture = "stepping-boundaries-rust-o2";
    let (mut scenario, _) = launch_boundary_scenario(fixture).await;
    advance_boundary_to_line(&mut scenario, fixture, 39).await;

    let first = boundary_source_step(
        &mut scenario,
        StepKind::IntoSource,
        "first optimized Rust inline statement",
    )
    .await;
    assert_eq!(location_function(&first), Some("inline_adjust"));
    assert_eq!(location_line(&first), Some(31));
    let physical = first.image.physical_instance;
    let sink = fixture_symbol_address(&scenario, &first, "RUST_BOUNDARY_SINK");
    assert_eq!(boundary_sink_value(&scenario, sink).await, 0);

    let second = boundary_source_step(
        &mut scenario,
        StepKind::OverSource,
        "second optimized Rust inline statement",
    )
    .await;
    assert_eq!(location_function(&second), Some("inline_adjust"));
    assert_eq!(location_line(&second), Some(32));
    assert_eq!(second.image.physical_instance, physical);
    assert_eq!(boundary_sink_value(&scenario, sink).await, 0);

    let caller = boundary_source_step(
        &mut scenario,
        StepKind::OverSource,
        "optimized Rust caller after inline return",
    )
    .await;
    assert_eq!(location_function(&caller), Some("main"));
    assert_eq!(location_line(&caller), Some(40));
    assert_eq!(caller.image.physical_instance, physical);
    assert_eq!(boundary_sink_value(&scenario, sink).await, 6);

    assert_exits_zero(&mut scenario).await;
    assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
}

#[tokio::test]
async fn next_walks_the_entire_rust_boundary_fixture_to_a_normal_exit() {
    for fixture in ["stepping-boundaries-rust-o0", "stepping-boundaries-rust-o2"] {
        let (mut scenario, main) = launch_boundary_scenario(fixture).await;
        let sink = fixture_symbol_address(&scenario, &main, "RUST_BOUNDARY_SINK");
        let expected: &[(u64, u64)] = if fixture.ends_with("o0") {
            &[
                (39, 0),
                (40, 6),
                (41, 11),
                (42, 11),
                (43, 11),
                (44, 22),
                (45, 4),
            ]
        } else {
            &[(39, 0), (40, 6), (41, 11), (43, 11), (44, 22), (45, 4)]
        };

        for &(expected_line, expected_sink) in expected {
            let loc = advance_boundary_to_line(&mut scenario, fixture, expected_line).await;
            assert_eq!(location_function(&loc), Some("main"));
            assert_eq!(boundary_sink_value(&scenario, sink).await, expected_sink);
        }

        let mut exit = scenario.step_to_stop(StepKind::OverSource).await;
        if matches!(exit, StopReason::Step { .. }) {
            assert_eq!(
                location_line(&location(&scenario).await),
                Some(46),
                "{fixture}"
            );
            exit = scenario.step_to_stop(StepKind::OverSource).await;
        }
        assert_eq!(exit, StopReason::Exited(ExitStatus::Code(0)), "{fixture}");
        assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
    }
}

#[tokio::test]
async fn finish_distinguishes_rust_inline_and_physical_frames() {
    for fixture in ["stepping-boundaries-rust-o0", "stepping-boundaries-rust-o2"] {
        let (mut scenario, main) = launch_boundary_scenario(fixture).await;
        let main_physical = main.image.physical_instance;
        advance_boundary_to_line(&mut scenario, fixture, 39).await;

        let inlined = boundary_source_step(
            &mut scenario,
            StepKind::IntoSource,
            "Rust inline activation",
        )
        .await;
        assert_eq!(location_function(&inlined), Some("inline_adjust"));
        assert_eq!(inlined.image.physical_instance, main_physical);

        let returned = boundary_source_step(
            &mut scenario,
            StepKind::Out,
            "caller after Rust inline finish",
        )
        .await;
        assert_eq!(location_function(&returned), Some("main"));
        assert_eq!(returned.image.physical_instance, main_physical);
        assert!((39..=40).contains(&location_line(&returned).expect("Rust caller source")));

        let sink = fixture_symbol_address(&scenario, &returned, "RUST_BOUNDARY_SINK");
        for case in [
            (40, "marked_returns", 11, 42),
            (43, "marked_returns", 22, 44),
            (44, "no_prologue", 4, 45),
        ] {
            finish_boundary_physical_call(&mut scenario, fixture, main_physical, sink, case).await;
        }

        advance_boundary_to_line(&mut scenario, fixture, 45).await;
        assert_eq!(
            scenario.step_to_stop(StepKind::Out).await,
            StopReason::Exited(ExitStatus::Code(0)),
            "{fixture}"
        );
        assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
    }
}

#[tokio::test]
async fn steps_from_marked_epilogues_complete_in_the_caller() {
    for kind in [StepKind::OverSource, StepKind::IntoSource, StepKind::Out] {
        let mut scenario = Scenario::launch("stepping-boundaries-clang-o2");
        let markers = epilogue_markers(&scenario, "marked_returns");
        assert_eq!(markers.len(), 2, "the fixture has two marked return paths");
        for line in [11, 15] {
            scenario
                .add_source_breakpoint("stepping-boundaries.c", line)
                .await;
        }

        for return_line in [11, 15] {
            let context = format!("{kind:?} from line {return_line}");
            let reason = scenario.resume_or_run().await;
            assert!(
                matches!(reason, StopReason::Breakpoint { .. }),
                "{context}: {reason:?}"
            );
            assert_eq!(
                location_line(&location(&scenario).await),
                Some(return_line),
                "{context}"
            );
            let return_address = scenario
                .bt()
                .await
                .frames
                .iter()
                .filter(|frame| frame.kind != microscope::FrameKind::Inline)
                .nth(1)
                .expect("the return line's caller")
                .instruction
                .expect("a thread's frame has an instruction");

            scenario.step(kind).await;
            let after = location(&scenario).await;
            assert_eq!(
                location_function(&after),
                Some("main"),
                "{context}: {after:?}"
            );
            assert!(
                !markers.contains(&after.image.address),
                "{context}: {after:?}"
            );
            if kind == StepKind::Out {
                assert_eq!(after.address, return_address, "{context}");
            }
        }

        assert_exits_zero(&mut scenario).await;
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn stepping_over_a_return_stops_in_the_caller_before_a_second_call() {
    let line_of = |marker| source_line("tests/fixtures/c/repeated-calls.c", marker);

    for fixture in ["repeated-calls-gcc-o0", "repeated-calls-clang-o0"] {
        let mut scenario = Scenario::launch(fixture);
        scenario
            .run_to_line("repeated-calls.c", line_of("LOAD_RETURN"))
            .await;
        scenario.remove_all_breakpoints().await;

        let mut loc = None;
        for _ in 0..2 {
            scenario.step(StepKind::OverSource).await;
            let here = location(&scenario).await;
            let closing = location_line(&here) == Some(line_of("LOAD_RETURN") + 1);
            loc = Some(here);
            if !closing {
                break;
            }
        }

        let loc = loc.expect("a step was taken");
        assert_eq!(
            location_function(&loc),
            Some("main"),
            "{fixture} stepped over load's return to {loc:?}"
        );
        assert_exits_zero(&mut scenario).await;
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn source_steps_return_through_a_caller_with_nothing_left_to_run() {
    let line_of = |marker| source_line("tests/fixtures/c/repeated-calls.c", marker);
    for fixture in ["repeated-calls-gcc-o0", "repeated-calls-clang-o0"] {
        for kind in [StepKind::IntoSource, StepKind::OverSource] {
            let mut scenario = Scenario::launch(fixture);
            scenario
                .run_to_line("repeated-calls.c", line_of("RELAY_CALL"))
                .await;
            scenario
                .add_source_breakpoint("repeated-calls.c", line_of("LOAD_RETURN"))
                .await;
            assert!(matches!(
                scenario.resume_to_stop().await,
                StopReason::Breakpoint { .. }
            ));
            scenario.remove_all_breakpoints().await;

            let mut loc = None;
            for _ in 0..8 {
                scenario.step(kind).await;
                let here = location(&scenario).await;
                let function = location_function(&here).map(str::to_owned);
                if kind == StepKind::OverSource && function.as_deref() == Some("relay") {
                    assert_signed(
                        &var(&scenario, "index").await.state,
                        3,
                        &format!("{fixture}: stepping over stopped in relay's second call"),
                    );
                }
                loc = Some(here);
                if function.as_deref() == Some("main") {
                    break;
                }
            }

            let loc = loc.expect("a step was taken");
            let line = location_line(&loc);
            assert!(
                [line_of("RELAY_CALL"), line_of("AFTER_RELAY")]
                    .into_iter()
                    .any(|expected| line == Some(expected)),
                "{fixture} {kind:?} returned to {loc:?}"
            );
            assert_exits_zero(&mut scenario).await;
            scenario.shutdown().await;
        }
    }
}

#[tokio::test]
async fn a_step_over_does_not_stop_in_a_new_frame_where_a_returned_one_was() {
    let line = source_line("tests/fixtures/c/repeated-calls.c", "TWO_CALLS");
    let mut scenario = Scenario::launch("repeated-calls-clang-o0");
    scenario.run_to_line("repeated-calls.c", line).await;
    scenario.remove_all_breakpoints().await;

    scenario.step(StepKind::IntoSource).await;
    assert_eq!(location_function(&location(&scenario).await), Some("load"));

    let reason = scenario.step(StepKind::OverSource).await;
    let loc = location(&scenario).await;
    assert_eq!(
        location_function(&loc),
        Some("main"),
        "stepping over stopped in a new frame: {reason:?} at {loc:?}"
    );
    scenario.shutdown().await;
}

#[tokio::test]
async fn a_step_out_to_undescribed_code_does_not_end_at_a_declined_hit() {
    let mut scenario = Scenario::launch("undescribed-caller");
    let breakpoint = scenario.bp("callback").await;
    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));

    scenario
        .operation(
            "decline later hits",
            scenario.handle().set_breakpoint_hit_condition(
                breakpoint.id,
                Some(
                    microscope::HitCondition::new(microscope::HitComparison::GreaterOrEqual, 3)
                        .expect("a valid hit condition"),
                ),
            ),
        )
        .await;

    assert_eq!(
        scenario.step_to_stop(StepKind::Out).await,
        StopReason::Exited(ExitStatus::Code(0))
    );
    scenario.shutdown().await;
}

#[tokio::test]
async fn a_step_out_to_undescribed_code_in_the_caller_stops_in_the_caller() {
    let mut scenario = Scenario::launch("vdso-clang-o2-nopie");
    scenario.bp("vdso_time").await;
    assert!(matches!(
        scenario
            .run_with_to_stop(LaunchOptions {
                arguments: vec!["calls".into()],
                ..LaunchOptions::default()
            })
            .await,
        StopReason::Breakpoint { .. }
    ));
    scenario.remove_all_breakpoints().await;

    scenario.step(StepKind::Out).await;
    let loc = location(&scenario).await;
    assert_eq!(location_function(&loc), Some("main"), "{loc:?}");
    assert!(loc.image.source.is_some(), "{loc:?}");
    scenario.shutdown().await;
}

#[tokio::test]
async fn an_explicit_user_breakpoint_at_an_epilogue_marker_remains_visible() {
    let mut scenario = Scenario::launch("stepping-boundaries-clang-o2");
    let marker = *epilogue_markers(&scenario, "marked_returns")
        .iter()
        .max()
        .expect("negative return path marker");
    scenario.run_to("marked_returns").await;

    let entry = location(&scenario).await;
    let marker = relocate_image_address(marker, &entry);
    scenario
        .add_breakpoint_spec(BreakpointSpec::Address(marker))
        .await;

    assert_eq!(
        support::breakpoint_address(&scenario.resume_to_stop().await),
        marker,
        "the internal exit policy hid an explicit user breakpoint"
    );
    scenario.shutdown().await;
}

struct TailInlineStepCase {
    entry: &'static str,
    clear_bps: bool,
    inline_fn: &'static str,
    inline_line: u64,
    step: StepKind,
    expected_fn: &'static str,
    expected_lines: std::ops::RangeInclusive<u64>,
    sink_symbol: &'static str,
    expected_sink: u64,
}

async fn assert_tail_inline_step(case: &TailInlineStepCase) {
    for fixture in ["tail-calls-gcc-o2", "tail-calls-clang-o2"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.run_to(case.entry).await;
        if case.clear_bps {
            scenario.remove_all_breakpoints().await;
        }
        enter_inline_frame(&mut scenario, fixture, case.inline_fn, case.inline_line).await;

        let stop = boundary_source_step(&mut scenario, case.step, case.entry).await;
        assert_eq!(
            location_function(&stop),
            Some(case.expected_fn),
            "{fixture} {}: {stop:?}",
            case.entry
        );
        let line = location_line(&stop).expect("tail step stop has source");
        assert!(
            case.expected_lines.contains(&line),
            "{fixture} {} completed at unexpected line {line}",
            case.entry
        );

        let sink = fixture_symbol_address(&scenario, &stop, case.sink_symbol);
        assert_eq!(
            boundary_sink_value(&scenario, sink).await,
            case.expected_sink,
            "{fixture} {} stopped with wrong sink value",
            case.entry
        );

        assert_exits_zero(&mut scenario).await;
        assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
    }
}

#[tokio::test]
async fn next_from_an_inline_frame_crosses_a_tail_call_to_the_true_caller() {
    for (entry, inline_fn, inline_line, caller_line, expected_sink) in [
        ("outer_tail", "inline_tail", 22, 81, 20),
        ("outer_chain", "inline_chain", 32, 82, 21),
    ] {
        assert_tail_inline_step(&TailInlineStepCase {
            entry,
            clear_bps: false,
            inline_fn,
            inline_line,
            step: StepKind::OverSource,
            expected_fn: "main",
            expected_lines: caller_line..=caller_line + 1,
            sink_symbol: "tail_sink",
            expected_sink,
        })
        .await;
    }
}

#[tokio::test]
async fn finish_from_an_inline_frame_crosses_its_parents_tail_call() {
    assert_tail_inline_step(&TailInlineStepCase {
        entry: "outer_tail",
        clear_bps: false,
        inline_fn: "inline_tail",
        inline_line: 21,
        step: StepKind::Out,
        expected_fn: "main",
        expected_lines: 81..=82,
        sink_symbol: "tail_sink",
        expected_sink: 20,
    })
    .await;
}

#[tokio::test]
async fn recursive_tail_call_completion_ignores_inner_frames_at_the_shared_return_site() {
    assert_tail_inline_step(&TailInlineStepCase {
        entry: "descend_tail",
        clear_bps: true,
        inline_fn: "inline_descend",
        inline_line: 44,
        step: StepKind::OverSource,
        expected_fn: "mutual_tail",
        expected_lines: 55..=57,
        sink_symbol: "tail_probe",
        expected_sink: 1,
    })
    .await;
}

#[tokio::test]
async fn next_from_an_inline_frame_runs_regular_callees_at_full_speed() {
    assert_tail_inline_step(&TailInlineStepCase {
        entry: "outer_over_call",
        clear_bps: false,
        inline_fn: "inline_over_call",
        inline_line: 70,
        step: StepKind::OverSource,
        expected_fn: "inline_over_call",
        expected_lines: 71..=71,
        sink_symbol: "tail_counter",
        expected_sink: 200_000,
    })
    .await;
}

#[tokio::test]
async fn finish_from_an_inline_frame_runs_regular_callees_at_full_speed() {
    assert_tail_inline_step(&TailInlineStepCase {
        entry: "outer_over_call",
        clear_bps: false,
        inline_fn: "inline_over_call",
        inline_line: 70,
        step: StepKind::Out,
        expected_fn: "outer_over_call",
        expected_lines: 77..=78,
        sink_symbol: "tail_counter",
        expected_sink: 200_000,
    })
    .await;
}

async fn assert_zig_step_into_and_out(
    fixture: &str,
    expected_fn: &str,
    expected_line: Option<u64>,
) {
    let mut scenario = Scenario::launch(fixture);
    scenario.run_to_line("stepping-boundaries.zig", 29).await;
    scenario.step(StepKind::OverSource).await;
    scenario.step(StepKind::IntoSource).await;

    let entered = location(&scenario).await;
    assert_eq!(location_function(&entered), Some(expected_fn));
    if let Some(line) = expected_line {
        assert_eq!(location_line(&entered), Some(line));
    }

    let trace = scenario.bt().await;
    let names = trace
        .frames
        .iter()
        .filter_map(|frame| frame.function.as_ref())
        .map(|function| function.name.as_ref())
        .collect::<Vec<_>>();
    assert!(names.starts_with(&[expected_fn, "main"]), "{trace:?}");

    scenario.step(StepKind::Out).await;
    assert_eq!(location_function(&location(&scenario).await), Some("main"));
    assert_exits_zero(&mut scenario).await;
    assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
}

#[tokio::test]
async fn zig_o0_steps_through_inline_code_and_unwinds_logical_and_physical_frames() {
    assert_zig_step_into_and_out("stepping-boundaries-zig-o0", "inlineAdjust", Some(30)).await;
}

#[tokio::test]
async fn optimized_zig_steps_into_and_finishes_a_physical_call() {
    assert_zig_step_into_and_out("stepping-boundaries-zig-o2", "markedReturns", None).await;
}

async fn launch_boundary_scenario(fixture: &str) -> (Scenario, microscope::ExecutionLocation) {
    let mut scenario = Scenario::launch(fixture);
    scenario.run_to("main").await;
    let main = location(&scenario).await;
    (scenario, main)
}

async fn boundary_source_step(
    scenario: &mut Scenario,
    kind: StepKind,
    operation: &str,
) -> microscope::ExecutionLocation {
    assert_eq!(
        scenario.step_to_stop(kind).await,
        StopReason::Step { kind },
        "{operation}"
    );
    location(scenario).await
}

fn fixture_symbol_address(
    scenario: &Scenario,
    location: &microscope::ExecutionLocation,
    symbol: &str,
) -> VirtualAddress {
    let address = scenario
        .handle()
        .module_image()
        .symbol_named(symbol)
        .unwrap_or_else(|error| panic!("missing fixture symbol {symbol}: {error}"))
        .address();
    relocate_image_address(address, location)
}

async fn boundary_sink_value(scenario: &Scenario, sink: VirtualAddress) -> u64 {
    scenario
        .operation("boundary sink", scenario.handle().read_word(sink))
        .await
        & u64::from(u32::MAX)
}

async fn advance_boundary_to_line(
    scenario: &mut Scenario,
    fixture: &str,
    target: u64,
) -> microscope::ExecutionLocation {
    for _ in 0..4 {
        let loc = location(scenario).await;
        assert_eq!(location_function(&loc), Some("main"));
        let line = location_line(&loc).expect("main call site has source");
        if line == target {
            return loc;
        }
        assert!(
            line < target,
            "{fixture} skipped target line {target} and stopped at {line}"
        );
        boundary_source_step(scenario, StepKind::OverSource, "advance boundary call site").await;
    }
    panic!("{fixture} did not reach main line {target} within the step budget");
}

async fn finish_boundary_physical_call(
    scenario: &mut Scenario,
    fixture: &str,
    main_physical: Option<microscope::CodeInstanceId>,
    sink: VirtualAddress,
    case: (u64, &str, u64, u64),
) {
    let (call_line, callee, expected_sink, last_caller_line) = case;
    advance_boundary_to_line(scenario, fixture, call_line).await;
    let entered =
        boundary_source_step(scenario, StepKind::IntoSource, "entered physical callee").await;
    assert_eq!(location_function(&entered), Some(callee));
    assert_ne!(entered.image.physical_instance, main_physical);

    let returned =
        boundary_source_step(scenario, StepKind::Out, "caller after physical finish").await;
    assert_eq!(location_function(&returned), Some("main"));
    assert_eq!(returned.image.physical_instance, main_physical);
    let line = location_line(&returned).expect("physical finish has caller source");
    assert!(
        (call_line..=last_caller_line).contains(&line),
        "{fixture} finished {callee} at unexpected line {line}"
    );
    assert_eq!(
        boundary_sink_value(scenario, sink).await,
        expected_sink,
        "{fixture} finished the wrong path through {callee}"
    );
}

async fn enter_inline_frame(scenario: &mut Scenario, fixture: &str, function: &str, line: u64) {
    for _ in 0..8 {
        let loc = location(scenario).await;
        if location_function(&loc) == Some(function) && location_line(&loc) == Some(line) {
            return;
        }
        boundary_source_step(scenario, StepKind::IntoSource, "enter inline frame").await;
    }
    panic!("{fixture} did not reach {function}:{line} within the step budget");
}

async fn advance_to_boundary_inline_call(
    scenario: &mut Scenario,
    fixture: &str,
) -> microscope::ExecutionLocation {
    for _ in 0..2 {
        let loc = location(scenario).await;
        if location_function(&loc) == Some("main") && location_line(&loc) == Some(30) {
            return loc;
        }
        scenario.step(StepKind::OverSource).await;
    }
    panic!("{fixture} did not reach the inline_adjust call in main");
}

fn epilogue_markers(scenario: &Scenario, function: &str) -> BTreeSet<microscope::ImageAddress> {
    let image = scenario.handle().module_image();
    let function = image.function_named(function).expect("marked function");
    let instance = image
        .instances_for_function(function.id())
        .find(|instance| matches!(instance.kind(), CodeInstanceKind::OutOfLine))
        .expect("physical marked function");

    image
        .statement_rows()
        .filter(|row| row.flags.epilogue_begin() && instance.contains(row.address))
        .map(|row| row.address)
        .collect()
}

fn assert_inline_location(
    fixture: &str,
    location: &microscope::ExecutionLocation,
    function: &str,
    line: u64,
    address: VirtualAddress,
) {
    assert_eq!(location.address, address, "{fixture}");
    assert_eq!(location_function(location), Some(function), "{fixture}");
    assert_eq!(location_line(location), Some(line), "{fixture}");
}

fn assert_no_continued_event(
    fixture: &str,
    events: &mut tokio::sync::broadcast::Receiver<microscope::DebuggerEvent>,
) {
    assert!(
        std::iter::from_fn(|| events.try_recv().ok())
            .all(|event| !matches!(event, microscope::DebuggerEvent::InferiorContinued { .. })),
        "{fixture} virtual step emitted InferiorContinued"
    );
}

fn assert_inline_backtrace(fixture: &str, trace: &microscope::Backtrace) {
    let frames: Vec<_> = trace
        .frames
        .iter()
        .filter_map(|frame| {
            frame
                .function
                .as_ref()
                .map(|function| (frame, function.name.as_ref()))
        })
        .collect();

    assert_eq!(
        frames
            .iter()
            .take(4)
            .map(|(_, name)| *name)
            .collect::<Vec<_>>(),
        ["leaf", "middle", "caller", "main"],
        "unexpected {fixture} frames: {trace:?}"
    );
    assert!(frames[..2].iter().all(|(frame, _)| {
        frame.kind == microscope::FrameKind::Inline && frame.code_instance.is_some()
    }));
    assert_eq!(frames[2].0.kind, microscope::FrameKind::Physical);
    assert_eq!(
        frames[..3]
            .iter()
            .map(|(frame, _)| frame.instruction)
            .collect::<Vec<_>>(),
        vec![frames[0].0.instruction; 3]
    );
    assert_eq!(
        frames[..3]
            .iter()
            .map(|(frame, _)| frame.source.as_ref().map(|source| source.line.get()))
            .collect::<Vec<_>>(),
        [Some(7), Some(14), Some(28)]
    );
}

const STD_STEPS: &str = "tests/fixtures/rust/std-steps.rs";

async fn step_std_case(scenario: &mut Scenario, from: &str, into: &str, first: bool) {
    let from_line = source_line(STD_STEPS, from);
    if first || location_line(&location(scenario).await) != Some(from_line) {
        let bp = scenario.add_source_breakpoint(STD_STEPS, from_line).await;
        let reason = if first {
            scenario.run_to_stop().await
        } else {
            scenario.resume_to_stop().await
        };
        assert!(
            matches!(reason, StopReason::Breakpoint { .. }),
            "{from}: {reason:?}"
        );
        scenario.remove_breakpoint(bp.id).await;
    }

    let into_line = source_line(STD_STEPS, into);
    let mut lines = Vec::new();
    while lines.last() != Some(&into_line) {
        assert!(lines.len() < 6, "{from}: {lines:?} but not {into_line}");
        let started = std::time::Instant::now();
        scenario.step(StepKind::IntoSource).await;
        assert!(started.elapsed() < Duration::from_secs(5), "{from} is slow");

        let loc = location(scenario).await;
        let source = loc.image.source.expect("a line");
        let image = scenario.handle().module_image();
        let file = image.source_file(source.file).expect("its file");
        assert!(
            file.path.ends_with(STD_STEPS),
            "{from}: {lines:?}, then {}:{}",
            file.path.display(),
            source.line
        );
        lines.push(source.line.get());
    }
}

#[tokio::test]
async fn step_runs_through_rusts_std_into_the_programs_own_code() {
    // Run the linear sequence in one inferior process, and the nested `parsed("7")`
    // case (called inside the `STEP: print` line) in a second run.
    let mut scenario = Scenario::launch("std-steps-rust");
    for (index, (from, into)) in [
        ("// STEP: operator", "// INTO: operator"),
        ("// STEP: dynamic", "// INTO: dynamic"),
        ("Some(area).map", "// INTO: closure"),
        // std calls these back, from deep inside.
        ("// STEP: collect", "// INTO: collect"),
        ("for number in &doubled", "// INTO: loop"),
        ("for number in Countdown", "// INTO: iterator"),
        ("// STEP: drop", "// INTO: drop"),
        ("// STEP: print", "// INTO: print"),
        ("STEP: display", "// INTO: display"),
        ("few.sort_by_key", "// INTO: compare"),
        // This one runs in another thread, so the step ends on the next line.
        ("// STEP: thread", "// INTO: thread"),
        ("// STEP: sort", "// INTO: sort"),
        // Its loop is in functions that a step follows, to see whom they call.
        ("STEP: long loop", "// INTO: long loop"),
        ("// STEP: late callback", "// INTO: late callback"),
    ]
    .into_iter()
    .enumerate()
    {
        step_std_case(&mut scenario, from, into, index == 0).await;
    }
    scenario.shutdown().await;

    let mut question = Scenario::launch("std-steps-rust");
    step_std_case(
        &mut question,
        "// STEP: question",
        "// INTO: question",
        true,
    )
    .await;
    question.shutdown().await;
}

#[tokio::test]
async fn a_breakpoint_in_rusts_std_stops_there_and_steps_on_from_it() {
    let mut scenario = Scenario::launch("std-steps-rust");
    let breakpoint = scenario.bp("sort").await;
    assert_eq!(breakpoint.locations.len(), 1, "{breakpoint:?}");
    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));

    scenario.step(StepKind::IntoSource).await;
    let loc = location(&scenario).await;
    let function = location_function(&loc).expect("a function");
    assert!(function.starts_with("stable_sort"), "{function}");
    scenario.shutdown().await;
}
