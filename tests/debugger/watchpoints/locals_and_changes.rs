use super::*;

fn values_of(reason: &StopReason, watchpoint: WatchpointId) -> Vec<u64> {
    hits(reason)
        .iter()
        .map(|hit| {
            assert_eq!(hit.watchpoint, watchpoint, "{reason:?}");
            value(hit.current.as_ref())
        })
        .collect()
}

const LOCALS: [&str; 2] = ["watch-locals-gcc-o0", "watch-locals-clang-o0"];

fn locals_line(needle: &str) -> u64 {
    let source = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c/watch-locals.c"),
    )
    .expect("read locals fixture");
    let index = source
        .lines()
        .position(|line| line.trim() == needle)
        .unwrap_or_else(|| panic!("watch-locals.c has no line {needle:?}"));
    u64::try_from(index + 1).expect("line fits u64")
}

async fn watch_local(scenario: &mut Scenario, name: &str, access: WatchAccess) -> Watchpoint {
    let thread = selected_thread(scenario).await;
    let watchpoint = watch(scenario, name, access).await;
    assert!(
        matches!(watchpoint.scope, WatchScope::Frame { thread: owner, .. } if owner == thread),
        "{name}: {:?}",
        watchpoint.scope
    );
    watchpoint
}

async fn hits_until_invalidated(
    scenario: &mut Scenario,
    watchpoint: WatchpointId,
) -> (Vec<u64>, WatchpointInvalidation, bool) {
    let mut events = scenario.handle().subscribe();
    let mut values = Vec::new();

    loop {
        match scenario.resume_to_stop().await {
            StopReason::Watchpoint { hits } => {
                let [hit] = hits.as_ref() else {
                    panic!("one hit per stop: {hits:?}");
                };

                assert_eq!(hit.watchpoint, watchpoint);
                values.push(value(hit.current.as_ref()));
            }
            StopReason::WatchpointInvalidated { invalidated } => {
                let [entry] = invalidated.as_ref() else {
                    panic!("one invalidation: {invalidated:?}");
                };

                assert_eq!(entry.watchpoint.id, watchpoint);
                assert!(scenario.snapshot().await.watchpoints.is_empty());
                return (values, entry.reason, true);
            }
            StopReason::Breakpoint { .. } => {
                let reason = std::iter::from_fn(|| events.try_recv().ok())
                    .find_map(|event| match event {
                        DebuggerEvent::WatchpointsInvalidated { invalidated, .. } => {
                            invalidated.iter().find_map(|entry| {
                                (entry.watchpoint.id == watchpoint).then_some(entry.reason)
                            })
                        }
                        _ => None,
                    })
                    .expect("the stop after the scope ended invalidated the watchpoint");
                assert!(scenario.snapshot().await.watchpoints.is_empty());
                return (values, reason, false);
            }
            other => panic!("unexpected stop: {other:?}"),
        }
    }
}

#[tokio::test]
async fn frame_watchpoints_end_when_their_activation_returns() {
    for (fixture, access) in [
        (LOCALS[0], WatchAccess::Write),
        (LOCALS[1], WatchAccess::Write),
        (LOCALS[0], WatchAccess::Change),
    ] {
        let mut scenario = Scenario::launch(fixture);
        run_to(&mut scenario, "leaf_local").await;
        let watchpoint = watch_local(&mut scenario, "local", access).await;
        scenario
            .add_source_breakpoint("watch-locals.c", locals_line("local += 2;"))
            .await;
        scenario.add_breakpoint("after_return").await;
        let mut events = scenario.handle().subscribe();

        assert_eq!(
            values_of(&scenario.resume_to_stop().await, watchpoint.id),
            [10]
        );
        assert_eq!(
            values_of(&scenario.resume_to_stop().await, watchpoint.id),
            [11]
        );

        assert!(matches!(
            scenario.resume_to_stop().await,
            StopReason::Breakpoint { .. }
        ));
        assert_eq!(
            scenario.snapshot().await.watchpoints.len(),
            1,
            "{fixture} {access}"
        );
        assert!(watch_events(&mut events).is_empty(), "{fixture} {access}");

        let (values, reason, _) = hits_until_invalidated(&mut scenario, watchpoint.id).await;
        assert_eq!(values, [13], "{fixture} {access}");
        assert_eq!(
            reason,
            WatchpointInvalidation::ScopeExited,
            "{fixture} {access}"
        );
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn recursive_activations_keep_their_own_frame_watchpoint() {
    for fixture in LOCALS {
        let mut scenario = Scenario::launch(fixture);
        run_to(&mut scenario, "recurse").await;
        scenario
            .operation(
                "stop breaking on deeper calls",
                scenario.handle().remove_all_breakpoints(),
            )
            .await;

        let watchpoint = watch_local(&mut scenario, "frame_value", WatchAccess::Write).await;
        scenario.add_breakpoint("after_return").await;

        let (values, reason, _) = hits_until_invalidated(&mut scenario, watchpoint.id).await;
        assert_eq!(values, [2, 203, 303], "{fixture}");
        assert_eq!(reason, WatchpointInvalidation::ScopeExited, "{fixture}");
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn block_watchpoints_end_when_execution_leaves_the_block() {
    for fixture in LOCALS {
        let mut scenario = Scenario::launch(fixture);
        scenario
            .add_source_breakpoint("watch-locals.c", locals_line("inner += 1;"))
            .await;
        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));
        let watchpoint = watch_local(&mut scenario, "inner", WatchAccess::Write).await;

        scenario
            .add_source_breakpoint("watch-locals.c", locals_line("reused += 1;"))
            .await;

        let (values, reason, _) = hits_until_invalidated(&mut scenario, watchpoint.id).await;
        assert_eq!(values, [6], "{fixture}");
        assert_eq!(reason, WatchpointInvalidation::ScopeExited, "{fixture}");
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn a_tail_call_replacing_the_activation_ends_its_watchpoints() {
    for fixture in LOCALS {
        let mut scenario = Scenario::launch(fixture);
        run_to(&mut scenario, "tail_caller").await;
        let watchpoint = watch_local(&mut scenario, "mine", WatchAccess::Write).await;

        scenario.add_breakpoint("tail_callee").await;

        let (values, reason, _) = hits_until_invalidated(&mut scenario, watchpoint.id).await;
        assert_eq!(values, [1, 2], "{fixture}");
        assert_eq!(reason, WatchpointInvalidation::ScopeExited, "{fixture}");
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn longjmp_past_an_activation_ends_its_watchpoints() {
    for fixture in LOCALS {
        let mut scenario = Scenario::launch(fixture);
        scenario
            .add_source_breakpoint("watch-locals.c", locals_line("doomed += 1;"))
            .await;
        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));
        let watchpoint = watch_local(&mut scenario, "doomed", WatchAccess::Write).await;
        scenario.add_breakpoint("after_longjmp").await;

        let (values, reason, _) = hits_until_invalidated(&mut scenario, watchpoint.id).await;
        assert_eq!(values, [2], "{fixture}");
        assert_eq!(reason, WatchpointInvalidation::ScopeExited, "{fixture}");
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn a_frame_watchpoint_ends_with_its_owner_thread() {
    for fixture in LOCALS {
        let mut scenario = Scenario::launch(fixture);
        scenario
            .add_source_breakpoint("watch-locals.c", locals_line("owned += 1;"))
            .await;
        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));
        let watchpoint = watch_local(&mut scenario, "owned", WatchAccess::Write).await;
        scenario.add_breakpoint("after_owner_exit").await;

        let (values, reason, at_hit) = hits_until_invalidated(&mut scenario, watchpoint.id).await;
        assert_eq!(values, [4], "{fixture}");

        assert_eq!(
            reason,
            if at_hit {
                WatchpointInvalidation::ScopeExited
            } else {
                WatchpointInvalidation::OwnerThreadExited
            },
            "{fixture}"
        );
        scenario.shutdown().await;
    }
}

async fn run_to_stolen_slots(scenario: &mut Scenario) {
    scenario.add_breakpoint("slots_taken").await;
    match scenario.run_to_stop().await {
        StopReason::Breakpoint { .. } => {}
        StopReason::Exited(ExitStatus::Code(77)) => panic!(
            "perf_event_open(PERF_TYPE_BREAKPOINT) is unavailable; these scenarios need \
             kernel.perf_event_paranoid <= 2 and no seccomp filter on perf_event_open"
        ),
        other => panic!("unexpected stop before the slots were taken: {other:?}"),
    }
}

#[tokio::test]
async fn kernel_capacity_exhaustion_is_reported_without_arming_anything() {
    let mut scenario = Scenario::new("slot thief", Scenario::fixture("watch-slot-thief-main"));
    run_to_stolen_slots(&mut scenario).await;
    let main = selected_thread(&mut scenario).await;
    let mut events = scenario.handle().subscribe();

    let first = watch(&scenario, "thief_target[0]", WatchAccess::Write).await;
    let refused = scenario
        .handle()
        .watch(&expression("thief_target[1]"), WatchAccess::Write)
        .await;
    assert!(
        matches!(refused, Err(Error::WatchpointHardwareBusy { thread }) if thread == main),
        "{refused:?}"
    );
    assert_eq!(
        scenario.snapshot().await.watchpoints.as_ref(),
        std::slice::from_ref(&first)
    );
    assert_eq!(
        watch_events(&mut events).len(),
        1,
        "only the success is published"
    );

    assert_single_hit(&scenario.resume_to_stop().await, first.id, 0, 1);
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn arming_rolls_back_every_thread_when_a_later_thread_has_no_capacity() {
    let mut scenario = Scenario::new(
        "slot thief worker",
        Scenario::fixture("watch-slot-thief-worker"),
    );
    run_to_stolen_slots(&mut scenario).await;
    let main = selected_thread(&mut scenario).await;
    let threads = scenario.snapshot().await.threads;
    assert_eq!(threads.len(), 2);

    let refused = scenario
        .handle()
        .watch(&expression("thief_target[0]"), WatchAccess::Write)
        .await;
    assert!(
        matches!(refused, Err(Error::WatchpointHardwareBusy { thread }) if thread != main),
        "the worker holding every slot refuses arming: {refused:?}"
    );
    assert!(scenario.snapshot().await.watchpoints.is_empty());

    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

struct AttachTarget {
    process: support::ExternalProcess,
    watched: u64,
}

impl AttachTarget {
    fn spawn() -> Self {
        let process = support::ExternalProcess::spawn(&Scenario::fixture("watch-attach"));
        let watched = process
            .ready_line()
            .strip_prefix("READY 0x")
            .and_then(|address| u64::from_str_radix(address, 16).ok())
            .unwrap_or_else(|| panic!("unexpected readiness {:?}", process.ready_line()));
        Self { process, watched }
    }

    fn orphan_watchpoint(&self) {
        let status = std::process::Command::new(Scenario::fixture("watch-orphaner"))
            .arg(self.process.process_id().get().to_string())
            .arg(format!("{:x}", self.watched))
            .status()
            .expect("run orphaning tracer");
        assert!(status.success(), "orphaning tracer failed: {status}");
    }
}

#[tokio::test]
async fn attaching_clears_watchpoints_a_dead_tracer_left_armed() {
    use std::os::unix::process::ExitStatusExt as _;

    let mut unattended = AttachTarget::spawn();
    unattended.orphan_watchpoint();
    unattended.process.release();
    assert_eq!(
        unattended.process.wait().signal(),
        Some(5),
        "SIGTRAP kills the target"
    );

    let mut target = AttachTarget::spawn();
    target.orphan_watchpoint();
    let debugger = target.process.attach().await;
    debugger.shutdown().await.expect("detach");
    target.process.release();
    assert_eq!(target.process.wait().code(), Some(0));

    let mut target = AttachTarget::spawn();
    target.orphan_watchpoint();
    let debugger = target.process.attach().await;
    target.process.release();
    assert_eq!(
        tokio::time::timeout(support::DEADLINE, debugger.handle().resume())
            .await
            .expect("resume timed out")
            .expect("resume attached target"),
        StopReason::Exited(ExitStatus::Code(0))
    );
    debugger.shutdown().await.expect("shut down");
    drop(target);
}

#[tokio::test]
async fn detaching_disarms_watchpoints_even_while_they_are_being_hit() {
    for _ in 0..8 {
        let mut target = AttachTarget::spawn();
        let debugger = target.process.attach().await;
        let handle = debugger.handle();
        let watchpoint = handle
            .watch(&expression("attach_watched"), WatchAccess::Write)
            .await
            .expect("watch attached global");
        assert_eq!(watchpoint.address.get(), target.watched);

        target.process.release();
        for expected in 1..=3_u64 {
            let reason = tokio::time::timeout(support::DEADLINE, handle.resume())
                .await
                .expect("resume timed out")
                .expect("resume attached target");
            assert_single_hit(&reason, watchpoint.id, expected - 1, expected);
        }

        let mut events = handle.subscribe();
        let microscope::InferiorState::Stopped {
            process_id,
            stop_id,
            ..
        } = handle.snapshot().await.expect("snapshot").inferior
        else {
            panic!("attached target is stopped");
        };

        handle
            .continue_execution(
                stop_id,
                microscope::ResumeScope::Process(process_id),
                microscope::ExceptionDisposition::Pass,
            )
            .await
            .expect("continue attached target");
        debugger.shutdown().await.expect("detach while running");
        assert!(
            std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, DebuggerEvent::InferiorDetached { .. }))
        );

        let status = target.process.wait();
        assert_eq!(
            status.code(),
            Some(0),
            "every write completed after detach: {status}"
        );
    }
}

#[tokio::test]
async fn watchpoints_work_across_the_rust_and_zig_matrix() {
    for (fixture, function, global) in [
        ("watch-rust-o0", "watch_ready", "watch::WATCHED"),
        ("watch-rust-o2", "watch_ready", "watch::WATCHED"),
        ("watch-zig-o0", "watchReady", "watch.watched"),
        ("watch-zig-o2", "watchReady", "watch.watched"),
    ] {
        let mut scenario = Scenario::launch(fixture);
        run_to(&mut scenario, function).await;
        let watchpoint = watch(&scenario, global, WatchAccess::Write).await;
        assert!(
            matches!(watchpoint.scope, WatchScope::Static { .. }),
            "{fixture}: {:?}",
            watchpoint.scope
        );
        assert_eq!(watchpoint.byte_size, 8, "{fixture}");

        let changes = watch(&scenario, global, WatchAccess::Change).await;
        let mut values = BTreeMap::<_, Vec<_>>::new();

        loop {
            match scenario.resume_to_stop().await {
                StopReason::Watchpoint { hits } => {
                    for hit in hits.iter() {
                        values
                            .entry(hit.watchpoint)
                            .or_default()
                            .push(value(hit.current.as_ref()));
                    }
                }
                StopReason::Exited(ExitStatus::Code(0)) => break,
                other => panic!("{fixture}: unexpected stop {other:?}"),
            }
        }

        assert_eq!(values[&watchpoint.id], [1, 2, 3, 3], "{fixture}");
        assert_eq!(values[&changes.id], [1, 2, 3], "{fixture}");
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn go_watchpoints_follow_goroutines_onto_new_threads() {
    let mut scenario = Scenario::launch("watch-go-o0");
    scenario.add_breakpoint("main.watchReady").await;
    let mut reason = scenario.run_to_stop().await;
    while matches!(&reason, StopReason::Exception(exception) if exception.code == 23) {
        reason = scenario.resume_to_stop().await;
    }

    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{reason:?}"
    );
    let watchpoint = watch(&scenario, "main.watchedCounter", WatchAccess::Write).await;

    let source = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/go/watch/main.go"),
    )
    .expect("read the fixture's source");
    let declared = source
        .lines()
        .position(|line| line.contains("local := int64(5)"))
        .expect("the fixture declares local");
    scenario
        .add_source_breakpoint(
            "main.go",
            u64::try_from(declared + 2).expect("lines fit u64"),
        )
        .await;

    let mut hit_count = 0;
    let mut writers = BTreeSet::new();

    loop {
        match scenario.resume_to_stop().await {
            StopReason::Watchpoint { .. } => {
                for hit in thread_hits(&mut scenario).await {
                    assert_eq!(hit.watchpoint, watchpoint.id);
                    hit_count += 1;
                    writers.insert(hit.thread);
                }
            }
            StopReason::Exception(exception) if exception.code == 23 => {}
            StopReason::Breakpoint { .. } => break,
            other => panic!("unexpected stop {other:?}"),
        }
    }

    assert_eq!(hit_count, 21);
    assert!(writers.len() >= 2, "goroutines ran on several threads");

    scenario
        .operation("remove all", scenario.handle().remove_all_watchpoints())
        .await;
    scenario
        .operation(
            "remove breakpoints",
            scenario.handle().remove_all_breakpoints(),
        )
        .await;

    loop {
        match scenario.resume_to_stop().await {
            StopReason::Exited(ExitStatus::Code(0)) => break,
            StopReason::Exception(exception) if exception.code == 23 => {}
            other => panic!("unexpected stop {other:?}"),
        }
    }

    scenario.shutdown().await;
}

#[tokio::test]
async fn invalid_requests_fail_with_typed_errors_and_leave_state_unchanged() {
    let mut scenario = Scenario::launch(FIXTURE);
    let location = |address, byte_size| WatchpointSpec::Location { address, byte_size };

    assert!(matches!(
        scenario
            .handle()
            .add_watchpoint(location(VirtualAddress::new(0x1000), 8), WatchAccess::Write)
            .await,
        Err(Error::NotRunning)
    ));
    assert!(matches!(
        scenario
            .handle()
            .resolve_watch_target(&expression("watch_i32"))
            .await,
        Err(Error::NotRunning)
    ));
    assert!(matches!(
        scenario
            .handle()
            .remove_watchpoint(WatchpointId::new(1))
            .await,
        Err(Error::WatchpointNotFound(1))
    ));

    run_to(&mut scenario, "scalar_stores").await;
    let mut events = scenario.handle().subscribe();
    let user_limit = 0x7fff_ffff_f000_u64;
    for (address, byte_size) in [
        (0x1000, 0),
        (u64::MAX - 3, 8),
        (user_limit - 4, 8),
        (user_limit, 1),
        (0xffff_ffff_8100_0000, 8),
    ] {
        let result = scenario
            .handle()
            .add_watchpoint(
                location(VirtualAddress::new(address), byte_size),
                WatchAccess::Write,
            )
            .await;
        assert!(
            matches!(result, Err(Error::InvalidWatchRange { .. })),
            "{address:#x}+{byte_size}: {result:?}"
        );
    }

    assert!(matches!(
        scenario
            .handle()
            .add_watchpoint(
                location(VirtualAddress::new(0x1000), 40),
                WatchAccess::Write
            )
            .await,
        Err(Error::WatchpointCapacity {
            required: 5,
            available: 4
        })
    ));
    assert!(matches!(
        scenario
            .handle()
            .remove_watchpoint(WatchpointId::new(99))
            .await,
        Err(Error::WatchpointNotFound(99))
    ));
    let removed = scenario.handle().remove_all_watchpoints().await;
    assert!(removed.is_ok_and(|removed| removed.is_empty()));
    assert!(matches!(
        scenario
            .handle()
            .watch(&expression("no_such_global"), WatchAccess::Write)
            .await,
        Err(Error::Expression(error)) if error.kind == microscope::ExpressionErrorKind::UnknownName
    ));
    assert!(scenario.snapshot().await.watchpoints.is_empty());
    assert!(
        watch_events(&mut events).is_empty(),
        "failed requests publish nothing"
    );

    let stale = scenario
        .operation(
            "resolve",
            scenario
                .handle()
                .resolve_watch_target(&expression("watch_i32")),
        )
        .await;
    let kind = StepKind::Instruction;
    assert_eq!(scenario.step_to_stop(kind).await, StopReason::Step { kind });
    assert!(matches!(
        scenario
            .handle()
            .add_watchpoint(WatchpointSpec::Target(Box::new(stale)), WatchAccess::Write)
            .await,
        Err(Error::StaleStop)
    ));
    scenario.shutdown().await;
}

#[tokio::test]
async fn values_without_watchable_memory_are_refused_with_typed_errors() {
    for (fixture, refusals) in [
        (
            "variables-parameters-gcc-o2",
            &[("boolean", "register")][..],
        ),
        (
            "variables-parameters-clang-o2",
            &[("boolean", "computed"), ("signed_character", "unavailable")][..],
        ),
    ] {
        let mut scenario = Scenario::launch(fixture);
        scenario
            .add_source_breakpoint("variables-parameters.c", 22)
            .await;
        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));

        for &(name, expected) in refusals {
            let result = scenario
                .handle()
                .resolve_watch_target(&expression(name))
                .await;
            match (expected, &result) {
                ("register" | "computed", Err(Error::WatchTargetNotInMemory(reason))) => {
                    assert!(reason.contains(expected), "{fixture}: {reason}");
                }
                ("unavailable", Err(Error::WatchTargetUnavailable(_))) => {}
                _ => panic!("{fixture} {name}: expected {expected}, got {result:?}"),
            }
        }

        assert!(scenario.snapshot().await.watchpoints.is_empty());
        scenario.shutdown().await;
    }

    let mut scenario = Scenario::launch("records-c-gcc-o0");
    run_to(&mut scenario, "inspect_records").await;
    let result = scenario
        .handle()
        .resolve_watch_target(&expression("bits.second"))
        .await;
    assert!(
        matches!(&result, Err(Error::WatchTargetNotInMemory(reason)) if reason.contains("bit-field")),
        "{result:?}"
    );

    let pointer = scenario
        .operation(
            "resolve record pointer",
            scenario
                .handle()
                .resolve_watch_target(&expression("record")),
        )
        .await;
    assert_eq!(pointer.byte_size(), 8);
    assert!(
        matches!(pointer.scope(), WatchScope::Frame { .. }),
        "{pointer:?}"
    );
    let member = scenario
        .operation(
            "resolve record member",
            scenario
                .handle()
                .resolve_watch_target(&expression("record.inner")),
        )
        .await;
    assert_eq!(member.byte_size(), 8);
    assert_eq!(member.scope(), &WatchScope::Location);
    scenario.shutdown().await;

    let mut scenario = Scenario::launch("globals-cpp-gcc-o0");
    run_to(&mut scenario, "inspect_globals").await;
    let result = scenario
        .handle()
        .resolve_watch_target(&expression("fixture::Holder::constexpr_member"))
        .await;
    assert!(
        matches!(&result, Err(Error::WatchTargetNotInMemory(reason)) if reason.contains("constant")),
        "{result:?}"
    );
    scenario.shutdown().await;
}

#[tokio::test]
async fn unloading_a_module_ends_watchpoints_on_its_static_storage() {
    let fixture = "globals-shared";
    let mut scenario = Scenario::launch(fixture);
    run_to(&mut scenario, "after_load").await;
    let library = scenario
        .operation("list modules", scenario.handle().loaded_modules())
        .await
        .modules
        .iter()
        .find(|module| module.path.ends_with("libglobals.so"))
        .expect("the library is loaded")
        .module
        .id;
    let owned = watch(&scenario, "dso_external", WatchAccess::Write).await;
    assert_eq!(owned.scope, WatchScope::Static { module: library });

    let pointed = watch(&scenario, "*cross_module_pointer", WatchAccess::Write).await;
    assert_eq!(pointed.address, owned.address);
    assert_eq!(pointed.scope, WatchScope::Location);
    scenario.add_breakpoint("after_unload").await;
    let mut events = scenario.handle().subscribe();

    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Breakpoint { .. }
    ));
    let invalidated = std::iter::from_fn(|| events.try_recv().ok())
        .find_map(|event| match event {
            DebuggerEvent::WatchpointsInvalidated { invalidated, .. } => Some(invalidated),
            _ => None,
        })
        .expect("unloading invalidated the library's watchpoint");
    assert!(matches!(
        invalidated.as_ref(),
        [entry] if entry.watchpoint == owned
            && entry.reason == WatchpointInvalidation::ModuleUnloaded
    ));
    assert_eq!(
        scenario.snapshot().await.watchpoints.as_ref(),
        std::slice::from_ref(&pointed)
    );

    scenario
        .operation(
            "remove pointer watchpoint",
            scenario.handle().remove_watchpoint(pointed.id),
        )
        .await;
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn attached_processes_arm_threads_they_create_later() {
    let mut target = AttachTarget::spawn();
    let debugger = target.process.attach().await;
    let handle = debugger.handle();
    let main = handle
        .snapshot()
        .await
        .expect("snapshot")
        .selected
        .and_then(microscope::ExecutionContext::as_thread)
        .expect("selected thread");
    let watchpoint = handle
        .watch(&expression("attach_watched"), WatchAccess::Write)
        .await
        .expect("watch attached global");
    target.process.release();

    let mut values = Vec::new();
    let mut writers = BTreeSet::new();

    loop {
        let reason = tokio::time::timeout(support::DEADLINE, handle.resume())
            .await
            .expect("resume timed out")
            .expect("resume attached target");

        match reason {
            StopReason::Watchpoint { hits } => {
                let [hit] = hits.as_ref() else {
                    panic!("one writer at a time: {hits:?}");
                };

                assert_eq!(hit.watchpoint, watchpoint.id);
                values.push(value(hit.current.as_ref()));
                writers.insert(hit.thread);
            }
            StopReason::Exited(ExitStatus::Code(0)) => break,
            other => panic!("unexpected stop: {other:?}"),
        }
    }

    assert_eq!(values, (1..=200).collect::<Vec<_>>());
    assert_eq!(
        writers.len(),
        2,
        "the main thread and a thread created later"
    );
    assert!(writers.contains(&main));
    debugger.shutdown().await.expect("shut down");
    drop(target);
}

type Change = (String, u64, u64);

type Watched<'a> = (&'a str, Option<&'a str>);

fn gdb_changes(fixture: &str, expressions: &[Watched<'_>]) -> Vec<Change> {
    let mut command = std::process::Command::new("gdb");
    command.args(["--quiet", "--nx", "--batch"]);
    for setup in [
        "set debuginfod enabled off",
        "set pagination off",
        "handle SIGUSR1 nostop noprint pass",
        "break main",
        "run",
    ] {
        command.args(["-ex", setup]);
    }

    for (expression, condition) in expressions {
        let condition = condition.map_or_else(String::new, |condition| format!(" if {condition}"));
        command.args(["-ex", &format!("watch {expression}{condition}")]);
    }

    for _ in 0..48 {
        command.args(["-ex", "continue"]);
    }

    let output = command
        .arg(Scenario::fixture(fixture))
        .output()
        .expect("run gdb");
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        text.contains("exited normally"),
        "{fixture}: gdb did not run the program to its end:\n{text}"
    );
    let number = |line: &str, prefix: &str| {
        line.strip_prefix(prefix)
            .and_then(|rest| rest.split_whitespace().next())
            .and_then(|value| value.parse::<u64>().ok())
    };

    let lines = text
        .lines()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>();

    lines
        .windows(3)
        .filter_map(|window| {
            let expression = window[0]
                .strip_prefix("Hardware watchpoint ")?
                .split_once(": ")?
                .1;
            Some((
                expression.to_owned(),
                number(window[1], "Old value = ")?,
                number(window[2], "New value = ")?,
            ))
        })
        .collect()
}

async fn microscope_changes(fixture: &str, expressions: &[Watched<'_>]) -> Vec<Change> {
    let mut scenario = Scenario::launch(fixture);
    run_to(&mut scenario, "main").await;
    let mut watched = BTreeMap::new();
    for (expression, condition) in expressions {
        let options = WatchpointOptions {
            condition: condition.map(|text| microscope::Condition::parse(text).expect("condition")),
            ..WatchpointOptions::default()
        };

        let watchpoint = scenario
            .operation(
                &format!("watch {expression}"),
                scenario.handle().watch_with(
                    &microscope::Expression::parse(expression).expect("expression"),
                    WatchAccess::Change,
                    options,
                ),
            )
            .await;
        assert_eq!(watchpoint.access, WatchAccess::Change);
        watched.insert(watchpoint.id, *expression);
    }

    let mut changes = Vec::new();

    loop {
        match scenario.resume_to_stop().await {
            StopReason::Watchpoint { hits } => {
                for hit in hits.iter() {
                    assert!(hit.changed(), "{fixture}: {hit:?}");
                    changes.push((
                        watched[&hit.watchpoint].to_owned(),
                        value(hit.previous.as_ref()),
                        value(hit.current.as_ref()),
                    ));
                }
            }
            StopReason::Exception(exception) if matches!(exception.code, 10 | 17) => {}
            StopReason::Exited(ExitStatus::Code(0)) => break,
            other => panic!("{fixture}: unexpected stop {other:?}"),
        }
    }

    scenario.shutdown().await;
    changes
}

#[tokio::test]
async fn change_watchpoints_report_the_changes_gdb_watch_reports() {
    for fixture in MATRIX {
        for expressions in [
            &[
                "watch_i32",
                "watch_u64",
                "watch_wide.words[0]",
                "watch_steady",
            ][..],
            &["watch_kernel", "watch_pair.first", "watch_u8", "watch_u16"][..],
        ] {
            let expressions = expressions
                .iter()
                .map(|expression| (*expression, None))
                .collect::<Vec<_>>();
            let expected = gdb_changes(fixture, &expressions);
            assert!(expected.len() >= 5, "{fixture}: {expected:?}");
            assert_eq!(
                microscope_changes(fixture, &expressions).await,
                expected,
                "{fixture}: changes differ from gdb's"
            );
        }
    }
}

#[tokio::test]
async fn conditional_change_watchpoints_report_the_changes_gdb_reports() {
    for fixture in ["hit-counts-gcc-o0", "hit-counts-clang-o2"] {
        let expressions = [
            ("last_call", Some("last_call % 7 == 3")),
            ("shared_total", Some("shared_total % 3 == 0")),
        ];
        let expected = gdb_changes(fixture, &expressions);
        assert!(expected.len() >= 10, "{fixture}: {expected:?}");

        assert!(
            expected
                .iter()
                .filter(|(name, ..)| name == "last_call")
                .all(|(_, old, new)| old + 1 == *new),
            "{fixture}: {expected:?}"
        );
        assert_eq!(
            microscope_changes(fixture, &expressions).await,
            expected,
            "{fixture}: changes differ from gdb's"
        );
    }
}

async fn steady_step_script(fixture: &str, access: Option<WatchAccess>) -> Vec<(StopReason, u64)> {
    steady_step_script_with(fixture, access, WatchpointOptions::default()).await
}

async fn steady_step_script_with(
    fixture: &str,
    access: Option<WatchAccess>,
    options: WatchpointOptions,
) -> Vec<(StopReason, u64)> {
    use StepKind::{Instruction, IntoSource, Out, OverInstruction, OverSource};
    let mut scenario = Scenario::launch(fixture);
    run_to(&mut scenario, "steady_stores").await;
    scenario
        .operation(
            "remove breakpoints",
            scenario.handle().remove_all_breakpoints(),
        )
        .await;
    if let Some(access) = access {
        scenario
            .operation(
                "watch watch_steady",
                scenario
                    .handle()
                    .watch_with(&expression("watch_steady"), access, options),
            )
            .await;
    }

    let mut stops = Vec::new();
    for kind in [
        OverSource,
        IntoSource,
        Instruction,
        Out,
        OverSource,
        OverInstruction,
        IntoSource,
        Instruction,
        Out,
        OverSource,
        IntoSource,
        Out,
        Instruction,
        OverSource,
        OverSource,
        OverSource,
        OverSource,
        OverSource,
    ] {
        let function = stopped_function(&scenario).await;
        let kind = match function.as_deref() {
            Some("steady_stores") if kind == Out => OverSource,
            Some("steady_store" | "steady_stores") => kind,
            _ => break,
        };

        let reason = scenario.step_to_stop(kind).await;
        stops.push((reason, program_counter(&scenario).await));
    }

    if access == Some(WatchAccess::Change) {
        let reason = scenario.resume_to_stop().await;
        assert_single_hit(&reason, hits(&reason)[0].watchpoint, 7, 8);
        assert_eq!(
            stopped_function(&scenario).await.as_deref(),
            Some("steady_change"),
            "{fixture}"
        );
        resume_to_exit(&mut scenario).await;
    }

    scenario.shutdown().await;
    stops
}

#[tokio::test]
async fn steps_cross_stores_that_change_nothing_or_are_declined_as_if_unwatched() {
    for fixture in MATRIX {
        let plain = steady_step_script(fixture, None).await;
        assert!(plain.len() >= 10, "{fixture}: {plain:?}");
        assert_eq!(
            steady_step_script(fixture, Some(WatchAccess::Change)).await,
            plain,
            "{fixture}"
        );

        let written = steady_step_script(fixture, Some(WatchAccess::Write)).await;
        assert!(
            written
                .iter()
                .any(|(reason, _)| matches!(reason, StopReason::Watchpoint { .. })),
            "{fixture}: {written:?}"
        );

        for options in [
            WatchpointOptions {
                condition: Some(
                    microscope::Condition::parse("watch_steady != 7").expect("condition"),
                ),
                ..WatchpointOptions::default()
            },
            WatchpointOptions {
                hit_condition: Some("==1000".parse().expect("hit condition")),
                ..WatchpointOptions::default()
            },
        ] {
            assert_eq!(
                steady_step_script_with(fixture, Some(WatchAccess::Write), options.clone()).await,
                plain,
                "{fixture}: {options:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_debugger_write_is_what_the_next_store_is_judged_against() {
    let mut scenario = Scenario::launch(FIXTURE);
    run_to(&mut scenario, "scalar_stores").await;
    let watchpoint = watch(&scenario, "watch_i32", WatchAccess::Change).await;

    let word = scenario
        .operation("read word", scenario.handle().read_word(watchpoint.address))
        .await;
    scenario
        .operation(
            "write watched word",
            scenario
                .handle()
                .write_word(watchpoint.address, (word & !0xffff_ffff) | 1),
        )
        .await;
    assert_single_hit(&scenario.resume_to_stop().await, watchpoint.id, 1, 2);
    assert_single_hit(&scenario.resume_to_stop().await, watchpoint.id, 2, 42);

    scenario
        .operation(
            "remove watchpoint",
            scenario.handle().remove_watchpoint(watchpoint.id),
        )
        .await;
    resume_to_exit(&mut scenario).await;
    scenario.shutdown().await;
}

async fn global(scenario: &Scenario, name: &str) -> u64 {
    let address = symbol(scenario, name).await;
    scenario
        .operation(
            &format!("read {name}"),
            scenario.handle().read_word(address),
        )
        .await
}

#[tokio::test]
async fn racing_threads_report_changes_from_the_value_each_stop_observed() {
    const WORKERS: u64 = 2;
    const ITERATIONS: u64 = 40;
    const CHURN: u64 = 16;

    let mut scenario = Scenario::new("watch changes", Scenario::fixture("watch-threads"));
    run_to(&mut scenario, "before_threads").await;
    let locked = watch(&scenario, "locked_counter", WatchAccess::Change).await;
    let racing = watch(&scenario, "racing_counter", WatchAccess::Change).await;
    scenario
        .operation(
            "remove breakpoints",
            scenario.handle().remove_all_breakpoints(),
        )
        .await;

    let mut locked_values = Vec::new();
    let mut racing_stops = 0;
    let mut observed = BTreeMap::from([
        (locked.id, global(&scenario, "locked_counter").await),
        (racing.id, global(&scenario, "racing_counter").await),
    ]);

    loop {
        match scenario.resume_to_stop().await {
            StopReason::Watchpoint { .. } => {}
            StopReason::Exited(ExitStatus::Code(0)) => break,
            other => panic!("unexpected stop: {other:?}"),
        }

        let stop_hits = thread_hits(&mut scenario).await;
        assert!(!stop_hits.is_empty());
        for hit in &stop_hits {
            assert!(hit.changed(), "{hit:?}");
            assert_eq!(value(hit.previous.as_ref()), observed[&hit.watchpoint]);
        }

        if let Some(hit) = stop_hits.iter().find(|hit| hit.watchpoint == locked.id) {
            locked_values.push(value(hit.current.as_ref()));
        }

        racing_stops += u64::from(stop_hits.iter().any(|hit| hit.watchpoint == racing.id));
        observed = BTreeMap::from([
            (locked.id, global(&scenario, "locked_counter").await),
            (racing.id, global(&scenario, "racing_counter").await),
        ]);
    }

    assert_eq!(
        locked_values,
        (1..=WORKERS * ITERATIONS + CHURN).collect::<Vec<_>>()
    );

    assert!(
        (1..=WORKERS * ITERATIONS).contains(&racing_stops),
        "{racing_stops} racing stops"
    );
    scenario.shutdown().await;
}

#[tokio::test]
async fn stores_that_change_nothing_never_stop_threads_receiving_signals() {
    let mut scenario = Scenario::launch("watch-steady");
    run_to(&mut scenario, "main").await;
    let watchpoint = watch(&scenario, "steady", WatchAccess::Change).await;
    scenario
        .operation(
            "remove breakpoints",
            scenario.handle().remove_all_breakpoints(),
        )
        .await;
    scenario.add_breakpoint("finished").await;

    let mut signals = 0;
    let mut reason = scenario.resume_to_stop().await;
    while let StopReason::Exception(exception) = &reason {
        assert_eq!(exception.code, nix::sys::signal::Signal::SIGUSR1 as u64);
        signals += 1;
        reason = scenario
            .resume_with_exception(microscope::ExceptionDisposition::Pass)
            .await;
    }

    assert!(
        matches!(reason, StopReason::Breakpoint { .. }),
        "{reason:?}"
    );
    assert_eq!(signals, 12);
    let stores = global(&scenario, "stores").await;
    assert!(stores >= 12 * 40, "workers stored while signals arrived");

    let reason = scenario.resume_to_stop().await;
    assert_single_hit(&reason, watchpoint.id, 7, 8);
    assert_eq!(global(&scenario, "finished_stores").await, stores);
    assert_eq!(
        scenario.resume_to_stop().await,
        StopReason::Exited(ExitStatus::Code(0))
    );
    scenario.shutdown().await;
}
