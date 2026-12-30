use super::*;

#[tokio::test]
async fn virtual_steps_reveal_inline_frames_without_running_the_inferior() {
    for fixture in ["inline-gcc-o2", "inline-clang-o2"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.run_to("caller").await;

        let initial = scenario.snapshot().await;
        let instruction = location(&scenario).await;
        assert_inline_location(fixture, &instruction, "caller", 28, instruction.address);

        let mut events = scenario.handle().subscribe();
        scenario.step(StepKind::IntoSource).await;
        let middle = location(&scenario).await;
        assert_inline_location(fixture, &middle, "middle", 14, instruction.address);
        assert_no_continued_event(fixture, &mut events);

        let mut events = scenario.handle().subscribe();
        scenario.step_to_stop(StepKind::IntoSource).await;
        let leaf = location(&scenario).await;
        assert_inline_location(fixture, &leaf, "leaf", 7, instruction.address);
        assert_no_continued_event(fixture, &mut events);
        assert_ne!(
            initial.stop_id,
            scenario.snapshot().await.stop_id,
            "{fixture}"
        );

        assert_inline_backtrace(fixture, &scenario.bt().await);

        scenario.step(StepKind::Out).await;
        let loc = location(&scenario).await;
        assert_eq!(location_function(&loc), Some("caller"), "{fixture}");
        assert_eq!(location_line(&loc), Some(29), "{fixture}");

        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn next_skips_inline_descendants_of_the_selected_caller() {
    for fixture in ["inline-gcc-o2", "inline-clang-o2"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.run_to("caller").await;
        scenario.step(StepKind::OverSource).await;

        let loc = location(&scenario).await;
        assert_eq!(location_function(&loc), Some("caller"), "{fixture}");
        assert_eq!(location_line(&loc), Some(29), "{fixture}");
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn inline_next_is_owned_by_the_selected_thread() {
    for fixture in ["inline-threads-gcc-o2", "inline-threads-clang-o2"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.run_to("thread_caller").await;
        scenario.remove_all_breakpoints().await;

        let selected = scenario
            .snapshot()
            .await
            .selected
            .and_then(microscope::ExecutionContext::as_thread)
            .expect("selected worker thread");

        scenario.step(StepKind::OverSource).await;
        let after = scenario.snapshot().await;
        let loc = location(&scenario).await;

        assert_eq!(
            after
                .selected
                .and_then(microscope::ExecutionContext::as_thread),
            Some(selected),
            "{fixture}"
        );
        assert_eq!(location_function(&loc), Some("thread_caller"), "{fixture}");
        assert_eq!(location_line(&loc), Some(19), "{fixture}");
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn instruction_step_moves_the_pc_before_rebuilding_inline_presentation() {
    for fixture in ["inline-gcc-o2", "inline-clang-o2"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.run_to("caller").await;
        let before = location(&scenario).await;

        scenario.step(StepKind::Instruction).await;
        let after = location(&scenario).await;
        let snapshot = scenario.snapshot().await;

        assert_ne!(after.address, before.address, "{fixture}");
        assert_eq!(
            snapshot
                .presentation
                .as_ref()
                .map(|presentation| presentation.instruction),
            Some(after.address),
            "{fixture}"
        );
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn instruction_step_explicitly_delivers_a_pending_signal() {
    let mut scenario = Scenario::launch_mode("c-signals", "signals");
    scenario.run_to("signal_point").await;
    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Exception(exception) if exception.code == 10
    ));
    scenario.step(StepKind::Instruction).await;
    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Exception(exception) if exception.code == 5
    ));
    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn instruction_step_executes_the_instruction_hidden_by_a_breakpoint() {
    let mut scenario = Scenario::launch("basic");
    let StopReason::Breakpoint {
        address: Some(address),
        ..
    } = scenario.run_to("breakpoint_target").await
    else {
        panic!("expected breakpoint")
    };

    let disassembly = scenario
        .operation(
            "disassemble breakpoint_target",
            scenario.handle().disassemble(microscope::DisassemblyQuery {
                range: microscope::DisassemblyRange::Function(address),
                syntax: microscope::AssemblySyntax::Intel,
            }),
        )
        .await;
    let microscope::DisassemblyView::Function { blocks, .. } = disassembly.view else {
        panic!("a function query returned a window");
    };
    let hidden = blocks
        .iter()
        .flat_map(|block| block.instructions.iter())
        .find(|instruction| instruction.address == address)
        .expect("the breakpoint is on an instruction");

    scenario.step(StepKind::Instruction).await;
    let registers = scenario
        .operation("registers after step", scenario.handle().registers())
        .await;
    assert_eq!(
        register_u64(&registers, RegisterRole::ProgramCounter),
        hidden.end().get(),
        "{hidden:?}"
    );
    assert!(hidden.end().get() > address.get() + 1, "{hidden:?}");
    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Breakpoint { .. }
    ));
    scenario.shutdown().await;
}

#[tokio::test]
async fn a_user_breakpoint_interrupts_finish_at_a_shared_site() {
    let mut scenario = Scenario::launch("unwind-o0");
    scenario.run_to("deepest").await;

    let return_address = scenario.bt().await.frames[1]
        .instruction
        .expect("a thread's frame has an instruction");
    let breakpoint = scenario
        .add_breakpoint_spec(BreakpointSpec::Address(return_address))
        .await;
    assert_eq!(breakpoint.locations.len(), 1);
    assert_eq!(
        breakpoint.locations[0].location,
        BreakpointLocation::Virtual(return_address)
    );
    assert_eq!(
        support::breakpoint_address(&scenario.step_to_stop(StepKind::Out).await),
        return_address
    );
    assert_eq!(
        scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(1))
    );
    scenario.shutdown().await;
}

#[tokio::test]
async fn next_stops_on_lines_made_only_of_inlined_calls() {
    for fixture in ["hit-counts-clang-o2", "hit-counts-gcc-o2-nopie"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.run_to("caller").await;

        let mut lines = Vec::new();
        for _ in 0..3 {
            let loc = location(&scenario).await;
            lines.push((
                location_function(&loc).map(str::to_owned),
                location_line(&loc),
            ));
            scenario.step_to_stop(StepKind::OverSource).await;
        }
        let caller = |line| (Some("caller".to_owned()), Some(line));
        assert_eq!(lines, [caller(17), caller(18), caller(19)], "{fixture}");
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn source_next_steps_over_calls_but_preserves_user_breakpoints() {
    let mut step_over = Scenario::launch("unwind-o0");
    step_over.run_to("middle").await;
    step_over.step(StepKind::OverSource).await;
    let loc = location(&step_over).await;
    assert_eq!(location_function(&loc), Some("middle"));
    assert_eq!(
        location_line(&loc),
        Some(12),
        "next ran the call on line 11 to its return"
    );
    step_over.shutdown().await;

    let mut interrupted = Scenario::launch("unwind-o0");
    interrupted.bp("middle").await;
    interrupted.bp("deepest").await;
    interrupted.run_to_stop().await;
    assert!(matches!(
        interrupted.step_to_stop(StepKind::OverSource).await,
        StopReason::Breakpoint { .. }
    ));
    assert_eq!(
        location_function(&location(&interrupted).await),
        Some("deepest")
    );
    interrupted.shutdown().await;
}

#[tokio::test]
async fn source_steps_skip_non_statement_line_rows() {
    let mut next = Scenario::launch("unwind-o2");
    next.run_to("middle").await;
    next.step(StepKind::OverSource).await;
    assert_eq!(location_line(&location(&next).await), Some(12));
    next.step(StepKind::OverSource).await;
    assert_eq!(
        location_function(&location(&next).await),
        Some("outer"),
        "next stopped on a non-statement row instead of finishing middle"
    );
    next.shutdown().await;

    let mut step = Scenario::launch("unwind-o2");
    step.run_to("deepest").await;
    step.step(StepKind::IntoSource).await;
    assert_eq!(location_line(&location(&step).await), Some(7));
    step.step(StepKind::IntoSource).await;
    let loc = location(&step).await;
    assert_eq!(
        location_function(&loc),
        Some("middle"),
        "step stopped on a non-statement row instead of returning to middle"
    );
    assert_eq!(
        location_line(&loc),
        Some(12),
        "step completed on a non-statement row after the activation changed"
    );
    step.shutdown().await;
}

#[tokio::test]
async fn step_into_crosses_library_calls_without_line_info() {
    let mut scenario = Scenario::launch("step-over-libc");
    scenario.run_to("call_libc").await;
    scenario.step(StepKind::IntoSource).await;
    let loc = location(&scenario).await;
    assert_eq!(location_function(&loc), Some("call_libc"));
    assert_eq!(location_line(&loc), Some(7));
    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;
}

async fn stop_at_getpid_system_call(scenario: &mut Scenario) -> VirtualAddress {
    scenario.run_to("call_libc").await;
    let modules = scenario
        .operation("modules", scenario.handle().loaded_modules())
        .await;
    let libc = modules
        .modules
        .iter()
        .find(|record| {
            record
                .path
                .file_name()
                .is_some_and(|name| name == "libc.so.6")
        })
        .expect("libc is loaded");
    let image = scenario
        .operation(
            "libc image",
            scenario.handle().loaded_module_image(libc.module.id),
        )
        .await;
    let getpid = image
        .symbols()
        .find(|symbol| symbol.name() == "getpid")
        .expect("libc defines getpid");
    let disassembly = scenario
        .operation(
            "disassemble getpid",
            scenario.handle().disassemble(microscope::DisassemblyQuery {
                range: microscope::DisassemblyRange::Function(VirtualAddress::new(
                    libc.module.load_bias.get() + getpid.address().get(),
                )),
                syntax: microscope::AssemblySyntax::Intel,
            }),
        )
        .await;
    let microscope::DisassemblyView::Function { blocks, .. } = disassembly.view else {
        panic!("a function query returned a window");
    };
    let syscall = blocks
        .iter()
        .flat_map(|block| block.instructions.iter())
        .find(|instruction| {
            matches!(
                &instruction.content,
                microscope::InstructionContent::Decoded(decoded)
                    if decoded.mnemonic() == Some("syscall")
            )
        })
        .expect("getpid issues a system call")
        .address;

    scenario
        .add_breakpoint_spec(BreakpointSpec::Address(syscall))
        .await;
    assert_eq!(
        support::breakpoint_address(&scenario.resume_to_stop().await),
        syscall
    );
    syscall
}

#[tokio::test]
async fn instruction_steps_and_breakpoint_repairs_cross_system_calls() {
    let mut scenario = Scenario::launch("step-over-libc");
    let syscall = stop_at_getpid_system_call(&mut scenario).await;
    scenario.step(StepKind::Instruction).await;

    let registers = scenario
        .operation("registers", scenario.handle().registers())
        .await;
    assert_eq!(
        register_u64(&registers, RegisterRole::ProgramCounter),
        syscall.get() + 2
    );
    let rax = registers
        .registers
        .iter()
        .find(|value| value.register.name.as_ref() == "rax")
        .expect("rax");
    assert_eq!(
        rax.bytes.as_deref(),
        Some(
            &registers
                .context
                .as_thread()
                .expect("a thread")
                .get()
                .to_le_bytes()[..]
        )
    );
    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;

    let mut scenario = Scenario::launch("step-over-libc");
    stop_at_getpid_system_call(&mut scenario).await;
    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;
}

async fn read_pc(scenario: &Scenario) -> u64 {
    let registers = scenario
        .operation("registers", scenario.handle().registers())
        .await;
    register_u64(&registers, RegisterRole::ProgramCounter)
}

#[tokio::test]
async fn next_instruction_runs_a_recursive_call_until_this_activation_returns() {
    let call_line = source_line(
        "tests/fixtures/c/frames.c",
        "int64_t below = frames_recurse(depth - 1, seed);",
    );
    let mut scenario = Scenario::launch("frames-gcc-o0");
    scenario.run_to_line("frames.c", call_line).await;
    scenario.remove_all_breakpoints().await;

    let before = read_pc(&scenario).await;
    scenario.step(StepKind::OverInstruction).await;
    let after = read_pc(&scenario).await;
    assert!(
        after > before && after - before < 16,
        "{before:#x} -> {after:#x}"
    );

    let mut call = None;
    for _ in 0..16 {
        let address = read_pc(&scenario).await;
        let opcode = scenario
            .operation(
                "opcode",
                scenario
                    .handle()
                    .read_memory(VirtualAddress::new(address), 1),
            )
            .await;
        if opcode.bytes.as_ref() == [0xe8] {
            call = Some(address);
            break;
        }
        scenario.step_to_stop(StepKind::Instruction).await;
    }

    let call = call.expect("a direct call follows the argument setup");
    let depth = scenario.bt().await.frames.len();
    scenario.step(StepKind::OverInstruction).await;
    assert_eq!(read_pc(&scenario).await, call + 5);
    assert_eq!(scenario.bt().await.frames.len(), depth);
    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;
}

fn orphan_line(marker: &str) -> u64 {
    source_line("tests/fixtures/c/orphan-frames.c", marker)
}

async fn step_to_orphan_line(scenario: &mut Scenario, kind: StepKind, marker: &str) {
    scenario.step(kind).await;
    assert_eq!(
        location_line(&location(scenario).await),
        Some(orphan_line(marker))
    );
}

async fn assert_finish_refused(scenario: &Scenario, marker: &str) {
    let refused = scenario
        .attempt("finish", scenario.handle().step(StepKind::Out))
        .await
        .expect_err("stepping out of a frame without a trustworthy caller is refused");
    assert!(
        refused.to_string().contains("caller"),
        "the refusal explains the caller is unknown: {refused}"
    );
    assert_eq!(
        location_line(&location(scenario).await),
        Some(orphan_line(marker))
    );
}

#[tokio::test]
async fn frames_without_a_trustworthy_caller_step_and_leave_their_program_intact() {
    let mut scenario = Scenario::launch("orphan-frames");
    scenario.run_to("fiber_main").await;
    assert_eq!(
        location_line(&location(&scenario).await),
        Some(orphan_line("FIBER_FIRST"))
    );
    step_to_orphan_line(&mut scenario, StepKind::IntoSource, "FIBER_SECOND").await;
    step_to_orphan_line(&mut scenario, StepKind::OverSource, "FIBER_THIRD").await;
    assert_finish_refused(&scenario, "FIBER_THIRD").await;
    step_to_orphan_line(&mut scenario, StepKind::OverSource, "FIBER_EXIT").await;
    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;

    let mut scenario = Scenario::launch("orphan-frames");
    scenario.bp("smash").await;
    assert!(matches!(
        scenario
            .run_with_to_stop(LaunchOptions {
                arguments: vec!["smash".into()],
                ..LaunchOptions::default()
            })
            .await,
        StopReason::Breakpoint { .. }
    ));
    assert_eq!(
        location_line(&location(&scenario).await),
        Some(orphan_line("FRAME_ADDRESS"))
    );
    step_to_orphan_line(&mut scenario, StepKind::OverSource, "OVERWRITE_RETURN").await;
    step_to_orphan_line(&mut scenario, StepKind::OverSource, "READ_CANARY").await;
    assert_finish_refused(&scenario, "READ_CANARY").await;
    step_to_orphan_line(&mut scenario, StepKind::OverSource, "CHECK_CANARY").await;
    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn stepping_over_from_undescribed_code_stops_at_the_first_source_statement() {
    for fixture in ["freestanding-entry", "freestanding-entry-bare"] {
        let mut scenario = Scenario::launch(fixture);
        let entry = scenario
            .run_with_to_stop(LaunchOptions {
                stop_at_entry: true,
                ..LaunchOptions::default()
            })
            .await;
        assert_eq!(entry, StopReason::Entry);
        scenario.step(StepKind::OverSource).await;

        let loc = location(&scenario).await;
        assert_eq!(location_function(&loc), Some("main"));
        assert_eq!(
            location_line(&loc),
            Some(source_line(
                "tests/fixtures/c/freestanding-entry.c",
                "FIRST_STATEMENT"
            ))
        );
        assert_eq!(
            scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(3))
        );
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn nested_inline_breakpoints_hit_together_present_the_innermost() {
    let mut scenario = Scenario::launch("inline-clang-o2");
    scenario.bp("middle").await;
    scenario.bp("leaf").await;
    let mut reason = scenario.run_to_stop().await;

    for _ in 0..16 {
        if matches!(&reason, StopReason::Breakpoint { hits, .. } if hits.len() == 2) {
            break;
        }
        reason = scenario.resume_to_stop().await;
    }
    assert!(
        matches!(&reason, StopReason::Breakpoint { hits, .. } if hits.len() == 2),
        "expected both nested inline breakpoints to hit together: {reason:?}"
    );

    let presentation = scenario
        .snapshot()
        .await
        .presentation
        .expect("a presentation");
    assert!(
        matches!(presentation.frame, microscope::PresentedFrame::Inline(_)),
        "{presentation:?}"
    );

    let backtrace = scenario.bt().await;
    let functions = backtrace
        .frames
        .iter()
        .take(2)
        .map(|frame| {
            frame
                .function
                .as_ref()
                .map(|function| function.name.as_ref())
        })
        .collect::<Vec<_>>();
    assert_eq!(functions, [Some("leaf"), Some("middle")]);
    scenario.step(StepKind::OverSource).await;
    scenario.shutdown().await;
}
