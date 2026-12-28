mod locals_and_changes;

use crate::support;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use microscope::{
    BreakpointSpec, DebuggerEvent, Error, ExitStatus, InferiorState, RegisterRole, StepKind,
    StopReason, ThreadId, ThreadState, VirtualAddress, WatchAccess, WatchScope, Watchpoint,
    WatchpointHit, WatchpointId, WatchpointInvalidation, WatchpointOptions, WatchpointSpec,
};
use support::Scenario;

const MATRIX: [&str; 3] = ["watch-gcc-o0", "watch-clang-o2", "watch-gcc-o2-nopie"];

const FIXTURE: &str = MATRIX[0];

fn expression(text: &str) -> microscope::Expression {
    microscope::Expression::parse(text).expect("valid test expression")
}

async fn watch(scenario: &Scenario, text: &str, access: WatchAccess) -> Watchpoint {
    scenario
        .operation(
            &format!("watch {text}"),
            scenario.handle().watch(&expression(text), access),
        )
        .await
}

async fn symbol(scenario: &Scenario, name: &str) -> VirtualAddress {
    scenario
        .operation(
            &format!("resolve {name}"),
            scenario.handle().runtime_address(name),
        )
        .await
}

async fn run_to(scenario: &mut Scenario, function: &str) {
    scenario.add_breakpoint(function).await;
    let mut reason = scenario.run_to_stop().await;

    for _ in 0..4 {
        match reason {
            StopReason::Breakpoint { .. } => return,
            StopReason::Exception(ref exception) if matches!(exception.code, 10 | 17) => {
                reason = scenario.resume_to_stop().await;
            }
            other => panic!("expected to reach {function}, got {other:?}"),
        }
    }

    panic!("{function} was not reached");
}

fn hits(reason: &StopReason) -> &[WatchpointHit] {
    match reason {
        StopReason::Watchpoint { hits } => hits,
        other => panic!("expected a watchpoint stop, got {other:?}"),
    }
}

fn value(bytes: Option<&Arc<[u8]>>) -> u64 {
    let bytes = bytes.expect("watched bytes are readable");
    assert!(bytes.len() <= 8, "test values fit in a word");
    let mut word = [0_u8; 8];
    word[..bytes.len()].copy_from_slice(bytes);
    u64::from_le_bytes(word)
}

fn assert_single_hit(reason: &StopReason, watchpoint: WatchpointId, previous: u64, current: u64) {
    let [hit] = hits(reason) else {
        panic!("expected exactly one hit, got {reason:?}");
    };

    assert_eq!(hit.watchpoint, watchpoint, "{reason:?}");
    assert_eq!(value(hit.previous.as_ref()), previous, "{reason:?}");
    assert_eq!(value(hit.current.as_ref()), current, "{reason:?}");
    assert_eq!(hit.changed(), previous != current, "{reason:?}");
}

async fn program_counter(scenario: &Scenario) -> u64 {
    let registers = scenario
        .operation("read registers", scenario.handle().registers())
        .await;
    support::register_u64(&registers, RegisterRole::ProgramCounter)
}

async fn stopped_function(scenario: &Scenario) -> Option<String> {
    scenario
        .operation("locate stop", scenario.handle().current_location())
        .await
        .image
        .function
        .map(|function| function.name.to_string())
}

async fn selected_thread(scenario: &mut Scenario) -> ThreadId {
    scenario
        .snapshot()
        .await
        .selected
        .and_then(microscope::ExecutionContext::as_thread)
        .expect("a stopped inferior has a selected thread")
}

async fn resume_to_exit(scenario: &mut Scenario) {
    for _ in 0..4 {
        match scenario.resume_to_stop().await {
            StopReason::Exited(ExitStatus::Code(0)) => return,
            StopReason::Exception(exception) if matches!(exception.code, 10 | 17) => {}
            other => panic!("expected a clean exit, got {other:?}"),
        }
    }

    panic!("the inferior did not exit");
}

fn watch_events(
    events: &mut tokio::sync::broadcast::Receiver<DebuggerEvent>,
) -> Vec<DebuggerEvent> {
    std::iter::from_fn(|| events.try_recv().ok())
        .filter(|event| {
            matches!(
                event,
                DebuggerEvent::WatchpointsChanged { .. }
                    | DebuggerEvent::WatchpointsInvalidated { .. }
            )
        })
        .collect()
}

#[tokio::test]
async fn write_watchpoints_report_every_store_after_its_instruction() {
    for fixture in MATRIX {
        let mut scenario = Scenario::launch(fixture);
        run_to(&mut scenario, "scalar_stores").await;
        let mut events = scenario.handle().subscribe();

        let watchpoint = watch(&scenario, "watch_i32", WatchAccess::Write).await;
        assert_eq!(watchpoint.address, symbol(&scenario, "watch_i32").await);
        assert_eq!(watchpoint.byte_size, 4, "{fixture}");
        assert_eq!(watchpoint.coverage.len(), 1, "{fixture}");
        assert_eq!(watchpoint.access, WatchAccess::Write);
        let main_module = scenario
            .operation("list modules", scenario.handle().loaded_modules())
            .await
            .modules
            .iter()
            .find(|module| module.path.as_path() == scenario.handle().executable())
            .expect("main module is loaded")
            .module
            .id;
        assert_eq!(
            watchpoint.scope,
            WatchScope::Static {
                module: main_module
            },
            "{fixture}"
        );
        assert!(matches!(
            watch_events(&mut events).as_slice(),
            [DebuggerEvent::WatchpointsChanged { .. }]
        ));
        assert_eq!(
            scenario.snapshot().await.watchpoints.as_ref(),
            std::slice::from_ref(&watchpoint)
        );

        for (hit_count, (previous, current)) in (1..).zip([(0, 1), (1, 2), (2, 2), (2, 42)]) {
            let reason = scenario.resume_to_stop().await;
            assert_single_hit(&reason, watchpoint.id, previous, current);
            assert_eq!(hits(&reason)[0].hit_count, hit_count);
            assert_eq!(
                hits(&reason)[0].thread,
                selected_thread(&mut scenario).await
            );
            assert_eq!(
                stopped_function(&scenario).await.as_deref(),
                Some("scalar_stores"),
                "{fixture}: the stop follows the store inside its function"
            );

            let snapshot = scenario.snapshot().await;
            assert!(matches!(
                snapshot.inferior,
                InferiorState::Stopped {
                    reason: StopReason::Watchpoint { .. },
                    ..
                }
            ));
            assert_eq!(
                scenario
                    .operation(
                        "read watched word",
                        scenario.handle().read_memory(watchpoint.address, 4)
                    )
                    .await
                    .bytes
                    .as_ref(),
                u32::try_from(current)
                    .expect("test value fits")
                    .to_le_bytes()
            );
        }

        let removed = scenario
            .operation(
                "remove watchpoint",
                scenario.handle().remove_watchpoint(watchpoint.id),
            )
            .await;

        let counted = Watchpoint {
            hit_count: 4,
            ..watchpoint
        };

        assert_eq!(removed, counted);
        assert!(scenario.snapshot().await.watchpoints.is_empty());

        let armed = watch(&scenario, "watch_wide.words[3]", WatchAccess::Write).await;
        let mut events = scenario.handle().subscribe();
        resume_to_exit(&mut scenario).await;
        assert!(scenario.snapshot().await.watchpoints.is_empty());
        assert!(
            matches!(
                watch_events(&mut events).as_slice(),
                [DebuggerEvent::WatchpointsChanged { .. }]
            ),
            "{fixture}: exiting discards {armed:?}"
        );

        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));
        assert!(scenario.snapshot().await.watchpoints.is_empty());
        resume_to_exit(&mut scenario).await;
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn watch_ranges_split_into_aligned_slots_until_capacity_runs_out() {
    let mut scenario = Scenario::launch(FIXTURE);
    run_to(&mut scenario, "size_stores").await;
    let capabilities = scenario.handle().watchpoint_capabilities();
    assert_eq!(capabilities.slots, 4);
    assert_eq!(capabilities.max_slot_bytes, 8);
    let kinds = [
        WatchAccess::Change,
        WatchAccess::Write,
        WatchAccess::ReadWrite,
    ];
    assert_eq!(capabilities.access.as_ref(), kinds);

    for text in ["watch_oversized", "watch_oversized.bytes"] {
        let oversized = scenario
            .handle()
            .watch(&expression(text), WatchAccess::Write)
            .await;
        assert!(
            matches!(oversized, Err(Error::WatchpointCapacity { required, available: 4 }) if required > 4),
            "{text}: {oversized:?}"
        );
    }

    let words = watch(&scenario, "watch_wide.words", WatchAccess::Write).await;
    assert_eq!((words.byte_size, words.coverage.len()), (32, 4));
    scenario
        .operation("free slots", scenario.handle().remove_watchpoint(words.id))
        .await;
    let byte = watch(&scenario, "watch_u8", WatchAccess::Write).await;
    let half = watch(&scenario, "watch_u16", WatchAccess::Write).await;
    let word = watch(&scenario, "watch_u64", WatchAccess::Write).await;
    assert_eq!([byte.byte_size, half.byte_size, word.byte_size], [1, 2, 8]);
    let packed = scenario
        .handle()
        .watch(&expression("watch_packed.field"), WatchAccess::Write)
        .await;
    assert!(
        matches!(
            packed,
            Err(Error::WatchpointCapacity {
                required: 3,
                available: 1
            })
        ),
        "{packed:?}"
    );
    assert_eq!(scenario.snapshot().await.watchpoints.len(), 3);

    for id in [byte.id, half.id] {
        scenario
            .operation("free slots", scenario.handle().remove_watchpoint(id))
            .await;
    }

    let packed = watch(&scenario, "watch_packed.field", WatchAccess::Write).await;
    assert_eq!(packed.byte_size, 4);
    assert_eq!(packed.address.get() % 8, 1, "the field is misaligned");
    assert_eq!(
        packed
            .coverage
            .iter()
            .map(|range| range.end.get() - range.start.get())
            .collect::<Vec<_>>(),
        [1, 2, 1],
        "an exact cover of naturally aligned spans"
    );
    assert!(matches!(
        scenario
            .handle()
            .watch(&expression("watch_array[3]"), WatchAccess::Write)
            .await,
        Err(Error::WatchpointCapacity {
            required: 1,
            available: 0
        })
    ));

    assert_single_hit(
        &scenario.resume_to_stop().await,
        word.id,
        0x1111_1111_1111_1111,
        0x4444_4444_4444_4444,
    );
    scenario
        .operation("free a slot", scenario.handle().remove_watchpoint(word.id))
        .await;

    let element = watch(&scenario, "watch_array[3]", WatchAccess::Write).await;
    assert_eq!(
        element.address.get(),
        symbol(&scenario, "watch_array").await.get() + 12
    );
    assert_single_hit(&scenario.resume_to_stop().await, packed.id, 0, 0x5555_5555);
    assert_single_hit(&scenario.resume_to_stop().await, element.id, 0, 33);

    let removed = scenario
        .operation(
            "remove all watchpoints",
            scenario.handle().remove_all_watchpoints(),
        )
        .await;
    assert_eq!(removed.len(), 2);
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn one_store_reports_every_watchpoint_it_touches() {
    let mut scenario = Scenario::launch(FIXTURE);
    run_to(&mut scenario, "paired_store").await;

    let first = watch(&scenario, "watch_pair.first", WatchAccess::Write).await;
    let second = watch(&scenario, "watch_pair.second", WatchAccess::Write).await;

    let pair = watch(&scenario, "watch_pair", WatchAccess::Write).await;
    assert_eq!(pair.byte_size, 16);

    let wide = watch(&scenario, "watch_wide.words[2]", WatchAccess::Write).await;
    let spare = watch(&scenario, "watch_wide.words[3]", WatchAccess::Write).await;
    assert!(matches!(
        scenario
            .handle()
            .watch(&expression("watch_u8"), WatchAccess::Write)
            .await,
        Err(Error::WatchpointCapacity {
            required: 1,
            available: 0
        })
    ));

    for id in [wide.id, spare.id] {
        scenario
            .operation("remove spare", scenario.handle().remove_watchpoint(id))
            .await;
    }

    let reason = scenario.resume_to_stop().await;
    let reported = hits(&reason)
        .iter()
        .map(|hit| (hit.watchpoint, hit.changed()))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(
        reported,
        BTreeMap::from([(first.id, true), (second.id, true), (pair.id, true)]),
        "one 16-byte store must report all three watchpoints"
    );
    let pair_hit = hits(&reason)
        .iter()
        .find(|hit| hit.watchpoint == pair.id)
        .expect("pair hit");
    assert_eq!(pair_hit.current.as_deref(), Some(&[0xff_u8; 16][..]));
    assert_eq!(pair_hit.previous.as_deref(), Some(&[0_u8; 16][..]));

    scenario
        .operation("remove all", scenario.handle().remove_all_watchpoints())
        .await;
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn repeated_string_stores_report_each_iteration_at_the_string_instruction() {
    let mut scenario = Scenario::launch(FIXTURE);
    run_to(&mut scenario, "repeated_store").await;
    let watchpoint = watch(&scenario, "watch_wide.words[1]", WatchAccess::Write).await;

    let mut previous = 0_u64;
    let mut program_counters = BTreeSet::new();

    for written in 1..=8_u32 {
        let reason = scenario.resume_to_stop().await;
        let current = u64::from_le_bytes(std::array::from_fn(|index| {
            if index < written as usize { 0x41 } else { 0 }
        }));
        assert_single_hit(&reason, watchpoint.id, previous, current);
        previous = current;
        program_counters.insert(program_counter(&scenario).await);
    }

    assert_eq!(
        program_counters.len(),
        1,
        "every iteration stops at the unfinished string instruction"
    );

    scenario
        .operation(
            "remove watchpoint",
            scenario.handle().remove_watchpoint(watchpoint.id),
        )
        .await;
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn access_watchpoints_report_loads_and_read_only_watches_are_refused() {
    let mut scenario = Scenario::launch(FIXTURE);
    run_to(&mut scenario, "read_access").await;

    let address = symbol(&scenario, "watch_i32").await;

    for result in [
        scenario
            .handle()
            .watch(&expression("watch_i32"), WatchAccess::Read)
            .await,
        scenario
            .handle()
            .add_watchpoint(
                WatchpointSpec::Location {
                    address,
                    byte_size: 4,
                },
                WatchAccess::Read,
            )
            .await,
    ] {
        assert!(
            matches!(
                result,
                Err(Error::UnsupportedWatchAccess(WatchAccess::Read))
            ),
            "{result:?}"
        );
    }

    assert!(scenario.snapshot().await.watchpoints.is_empty());

    let watchpoint = watch(&scenario, "watch_i32", WatchAccess::ReadWrite).await;
    assert_eq!(watchpoint.access, WatchAccess::ReadWrite);
    let reason = scenario.resume_to_stop().await;
    assert_single_hit(&reason, watchpoint.id, 42, 42);

    assert_eq!(
        stopped_function(&scenario).await.as_deref(),
        Some("read_access")
    );
    scenario
        .operation(
            "remove watchpoint",
            scenario.handle().remove_watchpoint(watchpoint.id),
        )
        .await;
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn expression_watchpoints_keep_watching_the_location_they_resolved() {
    let mut scenario = Scenario::launch(FIXTURE);
    run_to(&mut scenario, "retarget_pointer").await;

    let target = scenario
        .operation(
            "resolve pointee",
            scenario
                .handle()
                .resolve_watch_target(&expression("*watch_pointer")),
        )
        .await;
    assert_eq!(target.address(), symbol(&scenario, "pointee_first").await);
    assert_eq!(target.byte_size(), 4);
    assert_eq!(
        target.scope(),
        &WatchScope::Location,
        "storage reached through a pointer has no known lifetime"
    );
    let watchpoint = scenario
        .operation(
            "watch pointee",
            scenario
                .handle()
                .add_watchpoint(WatchpointSpec::Target(Box::new(target)), WatchAccess::Write),
        )
        .await;

    assert_single_hit(&scenario.resume_to_stop().await, watchpoint.id, 0, 1);
    assert_single_hit(&scenario.resume_to_stop().await, watchpoint.id, 1, 3);

    scenario
        .operation(
            "remove watchpoint",
            scenario.handle().remove_watchpoint(watchpoint.id),
        )
        .await;
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn kernel_writes_are_invisible_so_previous_is_the_last_observed_value() {
    let mut scenario = Scenario::launch(FIXTURE);
    run_to(&mut scenario, "kernel_write").await;
    let watchpoint = watch(&scenario, "watch_u64", WatchAccess::Write).await;

    let reason = scenario.resume_to_stop().await;
    assert_single_hit(&reason, watchpoint.id, 0x4444_4444_4444_4444, 0x1235);
    assert_eq!(
        stopped_function(&scenario).await.as_deref(),
        Some("kernel_write")
    );
    scenario
        .operation(
            "remove watchpoint",
            scenario.handle().remove_watchpoint(watchpoint.id),
        )
        .await;
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn a_handler_run_before_a_breakpoint_repair_reports_its_write() {
    let mut scenario = Scenario::launch(FIXTURE);
    run_to(&mut scenario, "await_signal").await;
    let watchpoint = watch(&scenario, "watch_i32", WatchAccess::Write).await;
    let InferiorState::Stopped { process_id, .. } = scenario.snapshot().await.inferior else {
        panic!("inferior is stopped");
    };

    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(process_id.get()).expect("pid fits i32")),
        nix::sys::signal::Signal::SIGUSR1,
    )
    .expect("signal the inferior");
    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Exception(exception) if exception.code == 10
    ));
    assert_single_hit(&scenario.resume_to_stop().await, watchpoint.id, 99, 99);
    assert_eq!(
        stopped_function(&scenario).await.as_deref(),
        Some("write_in_handler")
    );

    scenario
        .operation(
            "remove watchpoint",
            scenario.handle().remove_watchpoint(watchpoint.id),
        )
        .await;

    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn a_handler_storing_the_same_value_before_a_breakpoint_repair_is_transparent() {
    let mut scenario = Scenario::launch(FIXTURE);
    run_to(&mut scenario, "await_signal").await;
    let watchpoint = watch(&scenario, "watch_i32", WatchAccess::Change).await;
    let InferiorState::Stopped { process_id, .. } = scenario.snapshot().await.inferior else {
        panic!("inferior is stopped");
    };

    nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(i32::try_from(process_id.get()).expect("pid fits i32")),
        nix::sys::signal::Signal::SIGUSR1,
    )
    .expect("signal the inferior");
    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Exception(exception) if exception.code == 10
    ));

    let mut reason = scenario.resume_to_stop().await;
    while matches!(&reason, StopReason::Exception(exception) if exception.code == 17) {
        reason = scenario.resume_to_stop().await;
    }

    assert_single_hit(&reason, watchpoint.id, 99, 4321);
    assert_eq!(
        stopped_function(&scenario).await.as_deref(),
        Some("fork_write")
    );

    scenario
        .operation(
            "remove watchpoint",
            scenario.handle().remove_watchpoint(watchpoint.id),
        )
        .await;
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn vdso_writes_are_reported_in_user_mode() {
    let mut scenario = Scenario::launch(FIXTURE);
    run_to(&mut scenario, "vdso_write").await;
    let watchpoint = watch(&scenario, "watch_time", WatchAccess::Write).await;
    assert_eq!(watchpoint.byte_size, 16);

    let reason = scenario.resume_to_stop().await;
    assert!(
        hits(&reason)
            .iter()
            .all(|hit| hit.watchpoint == watchpoint.id)
    );
    let InferiorState::Stopped { process_id, .. } = scenario.snapshot().await.inferior else {
        panic!("inferior is stopped");
    };

    let pc = program_counter(&scenario).await;
    let vdso = support::vdso_mapping(process_id);
    assert!(
        vdso.contains(&pc),
        "the store happened in the vDSO, pc {pc:#x} outside {vdso:x?}"
    );

    let modules = scenario
        .operation("modules", scenario.handle().loaded_modules())
        .await;
    let trace = scenario
        .operation("backtrace", scenario.handle().backtrace())
        .await;
    let frames = support::frame_modules(&trace, &modules);
    assert_eq!(frames[0].0, support::VDSO, "{frames:#?}");
    let writer = support::position_of(&frames, FIXTURE, "vdso_write");
    assert_eq!(
        frames[writer + 1],
        (FIXTURE.to_owned(), Some("main".to_owned())),
        "{frames:#?}"
    );

    scenario
        .operation(
            "remove watchpoint",
            scenario.handle().remove_watchpoint(watchpoint.id),
        )
        .await;
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn a_breakpoint_right_after_a_watched_store_is_still_reported() {
    for step_instead in [false, true] {
        let mut scenario = Scenario::launch(FIXTURE);
        run_to(&mut scenario, "store_then_breakpoint").await;
        let after = symbol(&scenario, "after_watched_store").await;
        scenario
            .add_breakpoint_spec(BreakpointSpec::Address(after))
            .await;
        let watchpoint = watch(&scenario, "watch_u16", WatchAccess::Write).await;

        assert_single_hit(&scenario.resume_to_stop().await, watchpoint.id, 0x2222, 7);
        assert_eq!(program_counter(&scenario).await, after.get());
        let next = if step_instead {
            scenario.step_to_stop(StepKind::Instruction).await
        } else {
            scenario.resume_to_stop().await
        };

        assert_eq!(
            support::breakpoint_address(&next),
            after,
            "the breakpoint at the next instruction is not skipped"
        );
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn stepping_over_a_breakpoint_on_a_watched_store_reports_the_store() {
    for kind in [None, Some(StepKind::Instruction)] {
        let mut scenario = Scenario::launch(FIXTURE);

        run_to(&mut scenario, "store_then_breakpoint").await;
        let site = symbol(&scenario, "watched_store_site").await;
        scenario
            .add_breakpoint_spec(BreakpointSpec::Address(site))
            .await;
        assert_eq!(
            support::breakpoint_address(&scenario.resume_to_stop().await),
            site
        );
        let watchpoint = watch(&scenario, "watch_i32", WatchAccess::Write).await;

        let reason = match kind {
            Some(kind) => scenario.step_to_stop(kind).await,
            None => scenario.resume_to_stop().await,
        };

        assert_single_hit(&reason, watchpoint.id, 4321, 5);
        assert!(program_counter(&scenario).await > site.get());
        let site_bytes = scenario
            .operation("read store site", scenario.handle().read_memory(site, 1))
            .await;
        assert_ne!(site_bytes.bytes.as_ref(), [0xcc], "breakpoints stay hidden");

        scenario
            .operation(
                "remove watchpoint",
                scenario.handle().remove_watchpoint(watchpoint.id),
            )
            .await;
        resume_to_exit(&mut scenario).await;
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn source_steps_end_at_a_watched_store_and_leave_no_plan_behind() {
    for fixture in MATRIX {
        let mut scenario = Scenario::launch(fixture);
        run_to(&mut scenario, "step_over_writer").await;
        let watchpoint = watch(&scenario, "watch_i32", WatchAccess::Write).await;

        let reason = scenario.step_to_stop(StepKind::OverSource).await;
        assert_single_hit(&reason, watchpoint.id, 5, 77);
        assert_eq!(
            stopped_function(&scenario).await.as_deref(),
            Some("nested_writer"),
            "{fixture}: next stops inside the callee that wrote"
        );
        scenario
            .operation(
                "remove watchpoint",
                scenario.handle().remove_watchpoint(watchpoint.id),
            )
            .await;

        resume_to_exit(&mut scenario).await;
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn finish_ends_at_a_watched_store_before_the_frame_returns() {
    let mut scenario = Scenario::launch(FIXTURE);
    run_to(&mut scenario, "scalar_stores").await;
    let watchpoint = watch(&scenario, "watch_i32", WatchAccess::Write).await;
    assert_single_hit(
        &scenario.step_to_stop(StepKind::Out).await,
        watchpoint.id,
        0,
        1,
    );
    assert_eq!(
        stopped_function(&scenario).await.as_deref(),
        Some("scalar_stores")
    );
    scenario
        .operation(
            "remove watchpoint",
            scenario.handle().remove_watchpoint(watchpoint.id),
        )
        .await;
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn static_locals_are_watched_as_static_storage() {
    for fixture in MATRIX {
        let mut scenario = Scenario::launch(fixture);
        run_to(&mut scenario, "static_local_counter").await;
        let watchpoint = watch(&scenario, "calls", WatchAccess::Write).await;
        assert!(
            matches!(watchpoint.scope, WatchScope::Static { .. }),
            "{fixture}: {:?}",
            watchpoint.scope
        );
        assert_single_hit(&scenario.resume_to_stop().await, watchpoint.id, 0, 1);
        assert!(matches!(
            scenario.resume_to_stop().await,
            StopReason::Breakpoint { .. }
        ));
        assert_single_hit(&scenario.resume_to_stop().await, watchpoint.id, 1, 2);
        resume_to_exit(&mut scenario).await;
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn exec_discards_watchpoints_because_the_kernel_cleared_them() {
    let mut scenario = Scenario::new("watch exec", Scenario::fixture("thread-exec"));
    run_to(&mut scenario, "replace_image").await;
    let main = symbol(&scenario, "main").await;
    let watchpoint = scenario
        .operation(
            "watch location",
            scenario.handle().add_watchpoint(
                WatchpointSpec::Location {
                    address: main,
                    byte_size: 1,
                },
                WatchAccess::Write,
            ),
        )
        .await;
    assert_eq!(watchpoint.scope, WatchScope::Location);
    let mut events = scenario.handle().subscribe();

    assert_eq!(
        scenario.resume_to_stop().await,
        StopReason::Exec { followed: false }
    );
    assert!(scenario.snapshot().await.watchpoints.is_empty());
    assert!(matches!(
        watch_events(&mut events).as_slice(),
        [DebuggerEvent::WatchpointsChanged { .. }]
    ));
    assert!(matches!(
        scenario
            .handle()
            .add_watchpoint(
                WatchpointSpec::Location {
                    address: main,
                    byte_size: 1
                },
                WatchAccess::Write
            )
            .await,
        Err(Error::Backend(_))
    ));
    scenario.shutdown().await;
}

async fn thread_hits(scenario: &mut Scenario) -> Vec<WatchpointHit> {
    scenario
        .snapshot()
        .await
        .threads
        .iter()
        .filter_map(|thread| match &thread.state {
            ThreadState::Stopped {
                reason: Some(StopReason::Watchpoint { hits }),
            } => Some(hits.to_vec()),
            _ => None,
        })
        .flatten()
        .collect()
}

#[tokio::test]
async fn every_write_from_every_thread_is_reported_exactly_once() {
    const WORKERS: usize = 2;
    const ITERATIONS: usize = 40;
    const CHURN: usize = 16;

    let mut scenario = Scenario::new("watch threads", Scenario::fixture("watch-threads"));
    run_to(&mut scenario, "before_threads").await;
    let main = selected_thread(&mut scenario).await;

    let locked = watch(&scenario, "locked_counter", WatchAccess::Write).await;
    let racing = watch(&scenario, "racing_counter", WatchAccess::Write).await;
    scenario.add_breakpoint("tls_ready").await;

    let mut locked_values = Vec::new();
    let mut locked_writers = BTreeSet::new();
    let mut racing_hits = 0;
    let mut racing_writers = BTreeSet::new();
    let mut started = BTreeSet::new();
    let mut events = scenario.handle().subscribe();

    loop {
        let reason = scenario.resume_to_stop().await;
        while let Ok(event) = events.try_recv() {
            if let DebuggerEvent::ThreadStarted { thread_id, .. } = event {
                started.insert(thread_id);
            }
        }

        match reason {
            StopReason::Watchpoint { .. } => {}
            StopReason::Breakpoint { .. } => break,
            other => panic!("unexpected stop while counting: {other:?}"),
        }

        let snapshot = scenario.snapshot().await;
        assert!(matches!(snapshot.inferior, InferiorState::Stopped { .. }));
        for hit in thread_hits(&mut scenario).await {
            assert!(hit.changed() || hit.watchpoint == racing.id);
            if hit.watchpoint == locked.id {
                assert_eq!(
                    value(hit.current.as_ref()),
                    value(hit.previous.as_ref()) + 1,
                    "{hit:?}"
                );
                locked_values.push(value(hit.current.as_ref()));
                locked_writers.insert(hit.thread);
            } else {
                assert_eq!(hit.watchpoint, racing.id);
                racing_hits += 1;
                racing_writers.insert(hit.thread);
            }
        }
    }

    let expected = (1..=(WORKERS * ITERATIONS + CHURN) as u64).collect::<Vec<_>>();
    assert_eq!(
        locked_values, expected,
        "every locked store is reported in order"
    );

    assert_eq!(
        racing_hits,
        WORKERS * ITERATIONS + 1,
        "racing stores are each reported once, including coincident hits"
    );
    assert_eq!(locked_writers.len(), WORKERS + CHURN);
    assert!(!locked_writers.contains(&main));
    assert_eq!(racing_writers.len(), WORKERS + 1);
    assert!(racing_writers.contains(&main));
    assert!(
        locked_writers.is_subset(&started),
        "every writer was armed when it started"
    );

    scenario
        .operation("remove all", scenario.handle().remove_all_watchpoints())
        .await;
    scenario
        .operation(
            "remove breakpoints",
            scenario.handle().remove_all_breakpoints(),
        )
        .await;
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn thread_local_watchpoints_watch_one_threads_instance_until_it_exits() {
    let mut scenario = Scenario::new("watch tls", Scenario::fixture("watch-threads"));
    run_to(&mut scenario, "tls_ready").await;
    let owner = selected_thread(&mut scenario).await;
    let target = scenario
        .operation(
            "resolve tls",
            scenario
                .handle()
                .resolve_watch_target(&expression("tls_value")),
        )
        .await;
    assert_eq!(target.scope(), &WatchScope::ThreadLocal { thread: owner });
    let watchpoint = scenario
        .operation(
            "watch tls",
            scenario
                .handle()
                .add_watchpoint(WatchpointSpec::Target(Box::new(target)), WatchAccess::Write),
        )
        .await;
    scenario.add_breakpoint("after_join").await;
    let mut events = scenario.handle().subscribe();

    let mut writes = BTreeMap::new();

    loop {
        match scenario.resume_to_stop().await {
            StopReason::Watchpoint { .. } => {}
            StopReason::Breakpoint { .. } => break,
            other => panic!("unexpected stop: {other:?}"),
        }

        for hit in thread_hits(&mut scenario).await {
            assert_eq!(hit.watchpoint, watchpoint.id);
            writes
                .entry(hit.thread)
                .or_insert_with(Vec::new)
                .push(value(hit.current.as_ref()));
        }
    }

    assert_eq!(writes.len(), 2, "{writes:?}");
    assert_eq!(writes.get(&owner).map(|values| values[0]), Some(2));
    assert!(writes.get(&owner).is_some_and(|values| values.len() == 2));
    assert!(
        writes
            .iter()
            .any(|(thread, values)| *thread != owner && values.len() == 1)
    );
    assert!(
        writes
            .values()
            .flatten()
            .all(|value| [2, 3, 5].contains(value))
    );

    let invalidated = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            DebuggerEvent::WatchpointsInvalidated { invalidated, .. } => Some(invalidated),
            _ => None,
        })
        .expect("the watchpoint was invalidated");
    assert!(matches!(
        invalidated.as_ref(),
        [entry] if entry.watchpoint.id == watchpoint.id
            && entry.reason == WatchpointInvalidation::OwnerThreadExited
    ));
    assert!(scenario.snapshot().await.watchpoints.is_empty());
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}
