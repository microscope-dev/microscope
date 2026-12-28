use super::*;

#[tokio::test]
async fn virtual_steps_reveal_inline_frames_without_running_the_inferior() {
    for fixture in ["inline-gcc-o2", "inline-clang-o2"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.add_breakpoint("caller").await;

        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));

        let initial = scenario.snapshot().await;
        let instruction = scenario
            .operation("caller location", scenario.handle().current_location())
            .await;

        assert_inline_location(fixture, &instruction, "caller", 28, instruction.address);

        let mut events = scenario.handle().subscribe();
        assert_eq!(
            scenario.step_to_stop(StepKind::IntoSource).await,
            StopReason::Step {
                kind: StepKind::IntoSource
            }
        );

        let middle = scenario
            .operation("middle location", scenario.handle().current_location())
            .await;

        assert_inline_location(fixture, &middle, "middle", 14, instruction.address);
        assert_no_continued_event(fixture, &mut events);

        let mut events = scenario.handle().subscribe();
        scenario.step_to_stop(StepKind::IntoSource).await;
        let leaf = scenario
            .operation("leaf location", scenario.handle().current_location())
            .await;

        assert_inline_location(fixture, &leaf, "leaf", 7, instruction.address);
        assert_no_continued_event(fixture, &mut events);
        assert_ne!(
            initial.stop_id,
            scenario.snapshot().await.stop_id,
            "{fixture}"
        );

        let trace = scenario
            .operation("inline backtrace", scenario.handle().backtrace())
            .await;

        assert_inline_backtrace(fixture, &trace);

        assert_eq!(
            scenario.step_to_stop(StepKind::Out).await,
            StopReason::Step {
                kind: StepKind::Out
            },
            "{fixture}"
        );

        let location = scenario
            .operation(
                "location after finish",
                scenario.handle().current_location(),
            )
            .await;

        assert_eq!(location_function(&location), Some("caller"), "{fixture}");
        assert_eq!(location_line(&location), Some(29), "{fixture}");

        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn next_skips_inline_descendants_of_the_selected_caller() {
    for fixture in ["inline-gcc-o2", "inline-clang-o2"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.add_breakpoint("caller").await;
        scenario.run_to_stop().await;

        assert_eq!(
            scenario.step_to_stop(StepKind::OverSource).await,
            StopReason::Step {
                kind: StepKind::OverSource
            },
            "{fixture}"
        );
        let location = scenario
            .operation(
                "location after inline next",
                scenario.handle().current_location(),
            )
            .await;

        assert_eq!(location_function(&location), Some("caller"), "{fixture}");
        assert_eq!(location_line(&location), Some(29), "{fixture}");

        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn inline_next_is_owned_by_the_selected_thread() {
    for fixture in ["inline-threads-gcc-o2", "inline-threads-clang-o2"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.add_breakpoint("thread_caller").await;
        scenario.run_to_stop().await;

        scenario.remove_all_breakpoints().await;
        let before = scenario.snapshot().await;
        let selected = before
            .selected
            .and_then(microscope::ExecutionContext::as_thread)
            .expect("selected worker thread");

        assert_eq!(
            scenario.step_to_stop(StepKind::OverSource).await,
            StopReason::Step {
                kind: StepKind::OverSource
            },
            "{fixture}"
        );

        let after = scenario.snapshot().await;
        let location = scenario
            .operation(
                "thread inline next location",
                scenario.handle().current_location(),
            )
            .await;

        assert_eq!(
            after
                .selected
                .and_then(microscope::ExecutionContext::as_thread),
            Some(selected),
            "{fixture}"
        );

        assert_eq!(
            location_function(&location),
            Some("thread_caller"),
            "{fixture}"
        );

        assert_eq!(location_line(&location), Some(19), "{fixture}");
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn instruction_step_moves_the_pc_before_rebuilding_inline_presentation() {
    for fixture in ["inline-gcc-o2", "inline-clang-o2"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.add_breakpoint("caller").await;
        scenario.run_to_stop().await;
        let before = scenario
            .operation(
                "location before stepi",
                scenario.handle().current_location(),
            )
            .await;

        assert_eq!(
            scenario.step_to_stop(StepKind::Instruction).await,
            StopReason::Step {
                kind: StepKind::Instruction
            },
            "{fixture}"
        );
        let after = scenario
            .operation("location after stepi", scenario.handle().current_location())
            .await;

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
    let mut scenario = Scenario::new("step pending signal", Scenario::fixture("signals"));
    scenario.add_breakpoint("signal_point").await;
    scenario.run_to_stop().await;
    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Exception(exception) if exception.code == 10
    ));

    assert_eq!(
        scenario.step_to_stop(StepKind::Instruction).await,
        StopReason::Step {
            kind: StepKind::Instruction
        }
    );

    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Exception(exception) if exception.code == 5
    ));

    assert_eq!(
        scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );

    scenario.shutdown().await;
}

#[tokio::test]
async fn instruction_step_executes_the_instruction_hidden_by_a_breakpoint() {
    let mut scenario = Scenario::new("instruction step", Scenario::fixture("basic"));
    scenario.add_breakpoint("breakpoint_target").await;
    let StopReason::Breakpoint {
        address: Some(address),
        ..
    } = scenario.run_to_stop().await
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

    assert_eq!(
        scenario.step_to_stop(StepKind::Instruction).await,
        StopReason::Step {
            kind: StepKind::Instruction
        }
    );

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
    let mut scenario = Scenario::new("shared plan breakpoint", Scenario::fixture("unwind-o0"));
    scenario.add_breakpoint("deepest").await;
    scenario.run_to_stop().await;

    let trace = scenario
        .operation("backtrace", scenario.handle().backtrace())
        .await;
    let return_address = trace.frames[1]
        .instruction
        .expect("a thread's frame has an instruction");

    let breakpoint = scenario
        .operation(
            "add breakpoint at return address",
            scenario
                .handle()
                .add_breakpoint(microscope::BreakpointSpec::Address(return_address)),
        )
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
        scenario.add_breakpoint("caller").await;
        scenario.run_to_stop().await;

        let mut lines = Vec::new();
        for _ in 0..3 {
            let location = scenario
                .operation("location", scenario.handle().current_location())
                .await;
            lines.push((
                location_function(&location).map(str::to_owned),
                location_line(&location),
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
    let mut step_over = Scenario::new("next over call", Scenario::fixture("unwind-o0"));
    step_over.add_breakpoint("middle").await;
    step_over.run_to_stop().await;

    assert_eq!(
        step_over.step_to_stop(StepKind::OverSource).await,
        StopReason::Step {
            kind: StepKind::OverSource
        }
    );

    let location = step_over
        .operation("location after next", step_over.handle().current_location())
        .await;

    assert_eq!(location_function(&location), Some("middle"));
    assert_eq!(
        location_line(&location),
        Some(12),
        "next ran the call on line 11 to its return"
    );

    step_over.shutdown().await;

    let mut interrupted = Scenario::new("next interruption", Scenario::fixture("unwind-o0"));
    interrupted.add_breakpoint("middle").await;
    interrupted.add_breakpoint("deepest").await;
    interrupted.run_to_stop().await;

    assert!(matches!(
        interrupted.step_to_stop(StepKind::OverSource).await,
        StopReason::Breakpoint { .. }
    ));

    let location = interrupted
        .operation(
            "location after interrupted next",
            interrupted.handle().current_location(),
        )
        .await;

    assert_eq!(location_function(&location), Some("deepest"));

    interrupted.shutdown().await;
}

#[tokio::test]
async fn source_steps_skip_non_statement_line_rows() {
    let mut next = Scenario::new("next unwind-o2", Scenario::fixture("unwind-o2"));
    next.add_breakpoint("middle").await;
    next.run_to_stop().await;

    assert_eq!(
        next.step_to_stop(StepKind::OverSource).await,
        StopReason::Step {
            kind: StepKind::OverSource
        }
    );

    let location = next
        .operation(
            "location after first next",
            next.handle().current_location(),
        )
        .await;

    assert_eq!(location_line(&location), Some(12));

    assert_eq!(
        next.step_to_stop(StepKind::OverSource).await,
        StopReason::Step {
            kind: StepKind::OverSource
        }
    );

    let location = next
        .operation(
            "location after second next",
            next.handle().current_location(),
        )
        .await;

    assert_eq!(
        location_function(&location),
        Some("outer"),
        "next stopped on a non-statement row instead of finishing middle"
    );

    next.shutdown().await;

    let mut step = Scenario::new("step unwind-o2", Scenario::fixture("unwind-o2"));
    step.add_breakpoint("deepest").await;
    step.run_to_stop().await;

    assert_eq!(
        step.step_to_stop(StepKind::IntoSource).await,
        StopReason::Step {
            kind: StepKind::IntoSource
        }
    );

    let location = step
        .operation(
            "location after first step",
            step.handle().current_location(),
        )
        .await;

    assert_eq!(location_line(&location), Some(7));

    assert_eq!(
        step.step_to_stop(StepKind::IntoSource).await,
        StopReason::Step {
            kind: StepKind::IntoSource
        }
    );

    let location = step
        .operation(
            "location after second step",
            step.handle().current_location(),
        )
        .await;

    assert_eq!(
        location_function(&location),
        Some("middle"),
        "step stopped on a non-statement row instead of returning to middle"
    );

    assert_eq!(
        location_line(&location),
        Some(12),
        "step completed on a non-statement row after the activation changed"
    );

    step.shutdown().await;
}

#[tokio::test]
async fn step_into_crosses_library_calls_without_line_info() {
    let mut scenario = Scenario::new("step over libc", Scenario::fixture("step-over-libc"));
    scenario.add_breakpoint("call_libc").await;
    scenario.run_to_stop().await;

    assert_eq!(
        scenario.step_to_stop(StepKind::IntoSource).await,
        StopReason::Step {
            kind: StepKind::IntoSource
        }
    );

    let location = scenario
        .operation(
            "location after library step",
            scenario.handle().current_location(),
        )
        .await;

    assert_eq!(location_function(&location), Some("call_libc"));
    assert_eq!(location_line(&location), Some(7));

    assert_eq!(
        scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );

    scenario.shutdown().await;
}

async fn stop_at_getpid_system_call(scenario: &mut Scenario) -> VirtualAddress {
    scenario.add_breakpoint("call_libc").await;
    scenario.run_to_stop().await;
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
    let mut scenario = Scenario::new("step syscall", Scenario::fixture("step-over-libc"));
    let syscall = stop_at_getpid_system_call(&mut scenario).await;
    assert_eq!(
        scenario.step_to_stop(StepKind::Instruction).await,
        StopReason::Step {
            kind: StepKind::Instruction
        }
    );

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

    assert_eq!(
        scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );

    scenario.shutdown().await;

    let mut scenario = Scenario::new("repair syscall", Scenario::fixture("step-over-libc"));
    stop_at_getpid_system_call(&mut scenario).await;
    assert_eq!(
        scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );

    scenario.shutdown().await;
}

#[tokio::test]
async fn next_instruction_runs_a_recursive_call_until_this_activation_returns() {
    let call_line = source_line(
        "tests/fixtures/c/frames.c",
        "int64_t below = frames_recurse(depth - 1, seed);",
    );

    let mut scenario = Scenario::launch("frames-gcc-o0");
    scenario.add_source_breakpoint("frames.c", call_line).await;
    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));

    scenario.remove_all_breakpoints().await;
    let pc = |registers: &microscope::RegisterSnapshot| {
        register_u64(registers, RegisterRole::ProgramCounter)
    };

    let before = pc(&scenario
        .operation("registers", scenario.handle().registers())
        .await);

    assert_eq!(
        scenario.step_to_stop(StepKind::OverInstruction).await,
        StopReason::Step {
            kind: StepKind::OverInstruction
        }
    );

    let after = pc(&scenario
        .operation("registers", scenario.handle().registers())
        .await);

    assert!(
        after > before && after - before < 16,
        "{before:#x} -> {after:#x}"
    );

    let mut call = None;

    for _ in 0..16 {
        let address = pc(&scenario
            .operation("registers", scenario.handle().registers())
            .await);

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
    let depth = scenario
        .operation("backtrace", scenario.handle().backtrace())
        .await
        .frames
        .len();

    assert_eq!(
        scenario.step_to_stop(StepKind::OverInstruction).await,
        StopReason::Step {
            kind: StepKind::OverInstruction
        }
    );

    assert_eq!(
        pc(&scenario
            .operation("registers", scenario.handle().registers())
            .await),
        call + 5
    );

    assert_eq!(
        scenario
            .operation("backtrace", scenario.handle().backtrace())
            .await
            .frames
            .len(),
        depth
    );

    assert_eq!(
        scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );

    scenario.shutdown().await;
}

fn orphan_line(marker: &str) -> u64 {
    source_line("tests/fixtures/c/orphan-frames.c", marker)
}

async fn current_line(scenario: &Scenario) -> Option<u64> {
    scenario
        .operation("location", scenario.handle().current_location())
        .await
        .image
        .source
        .map(|source| source.line.get())
}

async fn step_to_orphan_line(scenario: &mut Scenario, kind: StepKind, marker: &str) {
    assert_eq!(scenario.step_to_stop(kind).await, StopReason::Step { kind });
    assert_eq!(current_line(scenario).await, Some(orphan_line(marker)));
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

    assert_eq!(current_line(scenario).await, Some(orphan_line(marker)));
}

#[tokio::test]
async fn frames_without_a_trustworthy_caller_step_and_leave_their_program_intact() {
    let mut scenario = Scenario::launch("orphan-frames");
    scenario.add_breakpoint("fiber_main").await;
    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));

    assert_eq!(
        current_line(&scenario).await,
        Some(orphan_line("FIBER_FIRST"))
    );

    step_to_orphan_line(&mut scenario, StepKind::IntoSource, "FIBER_SECOND").await;
    step_to_orphan_line(&mut scenario, StepKind::OverSource, "FIBER_THIRD").await;
    assert_finish_refused(&scenario, "FIBER_THIRD").await;
    step_to_orphan_line(&mut scenario, StepKind::OverSource, "FIBER_EXIT").await;
    assert_eq!(
        scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );

    scenario.shutdown().await;

    let mut scenario = Scenario::new("orphan-frames smash", Scenario::fixture("orphan-frames"));
    scenario.add_breakpoint("smash").await;
    let options = LaunchOptions {
        arguments: vec!["smash".into()],
        ..LaunchOptions::default()
    };

    assert!(matches!(
        scenario.run_with_to_stop(options).await,
        StopReason::Breakpoint { .. }
    ));

    assert_eq!(
        current_line(&scenario).await,
        Some(orphan_line("FRAME_ADDRESS"))
    );

    step_to_orphan_line(&mut scenario, StepKind::OverSource, "OVERWRITE_RETURN").await;
    step_to_orphan_line(&mut scenario, StepKind::OverSource, "READ_CANARY").await;
    assert_finish_refused(&scenario, "READ_CANARY").await;
    step_to_orphan_line(&mut scenario, StepKind::OverSource, "CHECK_CANARY").await;

    assert_eq!(
        scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );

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
        assert_eq!(
            scenario.step_to_stop(StepKind::OverSource).await,
            StopReason::Step {
                kind: StepKind::OverSource
            }
        );

        let location = scenario
            .operation("location", scenario.handle().current_location())
            .await;

        assert_eq!(location_function(&location), Some("main"));
        assert_eq!(
            location_line(&location),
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
    scenario.add_breakpoint("middle").await;
    scenario.add_breakpoint("leaf").await;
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

    let backtrace = scenario
        .operation("backtrace", scenario.handle().backtrace())
        .await;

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
    assert_eq!(
        scenario.step_to_stop(StepKind::OverSource).await,
        StopReason::Step {
            kind: StepKind::OverSource
        }
    );

    scenario.shutdown().await;
}
