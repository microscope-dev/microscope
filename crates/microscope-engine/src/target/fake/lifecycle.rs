use super::*;

#[test]
fn arming_programs_each_thread_disabled_first_and_verifies_it() {
    let mut harness = watch_harness(3);
    let watchpoint = harness.add(0x6006, 4).expect("arm watchpoint");
    assert_eq!(
        watchpoint.coverage.as_ref(),
        [
            AddressRange {
                start: VirtualAddress::new(0x6006),
                end: VirtualAddress::new(0x6008),
            },
            AddressRange {
                start: VirtualAddress::new(0x6008),
                end: VirtualAddress::new(0x600a),
            },
        ]
    );
    let control = 0x0055_0005;
    let expected = harness
        .threads
        .iter()
        .flat_map(|pid| {
            [
                format!("write {pid} dr7=0x0"),
                format!("write {pid} dr0=0x6006"),
                format!("write {pid} dr1=0x6008"),
                format!("write {pid} dr7={control:#x}"),
                format!("read {pid} dr7"),
                format!("read {pid} dr0"),
                format!("read {pid} dr1"),
            ]
        })
        .collect::<Vec<_>>();
    assert_eq!(harness.trace().take_actions(), expected);
    assert_eq!(harness.watch_events(), 1);

    for pid in harness.threads.clone() {
        assert_eq!(harness.thread(pid).armed, Some(1));
        assert_eq!(harness.trace().registers_of(pid)[7], control);
    }
}

#[test]
fn a_failure_on_any_thread_restores_every_thread_and_publishes_nothing() {
    for failing_thread in 0..3 {
        let mut harness = watch_harness(3);
        let first = harness.add(0x7000, 8).expect("arm first watchpoint");
        let armed = harness
            .threads
            .iter()
            .map(|&pid| harness.trace().registers_of(pid))
            .collect::<Vec<_>>();
        harness.watch_events();
        let failing = harness.threads[failing_thread];
        harness.trace().fail_after(failing, 1, 0, Errno::ENOSPC);

        let result = harness.add(0x8000, 8);
        assert!(
            matches!(
                result,
                Err(Error::WatchpointHardwareBusy { thread }) if thread == debug_thread_id(failing)
            ),
            "{result:?}"
        );

        for (index, &pid) in harness.threads.clone().iter().enumerate() {
            assert_eq!(
                harness.trace().registers_of(pid)[7],
                armed[index][7],
                "thread {index} keeps only the first watchpoint"
            );
            assert_eq!(harness.thread(pid).armed, Some(1));
        }

        assert_eq!(harness.watch_events(), 0);
        let inferior = harness.controller.session.inferior().expect("inferior");
        assert_eq!(
            inferior
                .traps
                .watch
                .watchpoints
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [first.id]
        );
        assert_eq!(inferior.traps.watch.generation, 1);
    }
}

#[test]
fn readback_mismatches_report_unavailable_hardware_and_arm_nothing() {
    let mut harness = watch_harness(2);
    harness.controller.ptrace.discard_writes = true;
    let result = harness.add(0xa000, 8);
    assert!(
        matches!(result, Err(Error::HardwareWatchpointsUnavailable(_))),
        "{result:?}"
    );
    assert_eq!(harness.watch_events(), 0);
    assert!(
        harness
            .controller
            .session
            .inferior()
            .expect("inferior")
            .traps
            .watch
            .watchpoints
            .is_empty()
    );
}

#[test]
fn a_new_thread_that_cannot_be_armed_never_runs() {
    let mut harness = watch_harness(1);
    harness.add(0xc000, 8).expect("arm");
    harness.start_continue();
    let child = Pid::new(6000);
    harness
        .inferior()
        .threads
        .insert(child, TraceThread::starting(ExpectedStop::None));
    harness.trace().fail_after(child, 0, 0, Errno::ENOSPC);
    harness.trace().take_actions();
    harness
        .controller
        .process_wait(WaitEvent::Stopped(child, Signal::LINUX_SIGSTOP))
        .expect("thread start");
    harness.settle_requested_stops();

    let reason = harness.public_reason().expect("a public stop");
    assert!(
        matches!(
            &reason,
            StopReason::WatchpointArmFailed { thread_id, .. } if *thread_id == debug_thread_id(child)
        ),
        "{reason:?}"
    );
    let actions = harness.trace().take_actions();
    assert!(
        !actions
            .iter()
            .any(|action| action.starts_with(&format!("continue {child}"))),
        "{actions:?}"
    );

    harness.trace().fail_after(child, 0, 0, Errno::ENOSPC);
    let stop = harness.stop_id();
    let tgid = harness.threads[0];
    let result = crate::control::run_control::begin_execution(
        &mut harness.controller,
        ProcessId::new(tgid.get()),
        stop,
        ResumeScope::Process(ProcessId::new(tgid.get())),
        ActiveKind::Continue,
        ExceptionDisposition::Pass,
    );
    assert!(
        matches!(result, Err(Error::WatchpointHardwareBusy { thread }) if thread == debug_thread_id(child)),
        "{result:?}"
    );
    assert!(!harness.trace().took("continue"),);
}

#[test]
fn hits_are_attributed_from_dr6_without_rewinding_the_pc() {
    let mut harness = watch_harness(1);
    let pid = harness.threads[0];
    let first = harness.add(0xd000, 8).expect("first");
    let second = harness.add(0xd008, 8).expect("second");

    harness.trace().set_pc(pid, 0x41);
    harness.inferior().traps.breakpoints.insert(
        VirtualAddress::new(0x40),
        BreakpointSite {
            saved: crate::arch::SavedTrap::from_byte(0x90),
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::User(BreakpointId::new(1))]),
        },
    );
    harness.start_continue();
    harness.trace().take_actions();
    harness.watch_trap(pid, 0b11).expect("watch trap");

    let StopReason::Watchpoint { hits } = harness.public_reason().expect("stop") else {
        panic!("expected a watchpoint stop");
    };

    assert_eq!(
        hits.iter().map(|hit| hit.watchpoint).collect::<Vec<_>>(),
        [first.id, second.id]
    );
    let actions = harness.trace().take_actions();
    assert!(
        !actions
            .iter()
            .any(|action| action.starts_with("set_registers"))
    );
    let read = actions
        .iter()
        .position(|action| action == &format!("read {pid} dr6"))
        .expect("DR6 was read");
    assert_eq!(
        actions[read + 1],
        format!("write {pid} dr6={:#x}", debug_registers::STATUS_IDLE),
        "DR6 is cleared once consumed"
    );
}

#[test]
fn stale_status_is_never_consulted_outside_debug_exceptions() {
    let mut harness = watch_harness(1);
    let pid = harness.threads[0];
    harness.add(0xd000, 8).expect("arm");
    harness.trace().set_pc(pid, 0x41);
    harness.inferior().traps.breakpoints.insert(
        VirtualAddress::new(0x40),
        BreakpointSite {
            saved: crate::arch::SavedTrap::from_byte(0x90),
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::User(BreakpointId::new(1))]),
        },
    );
    harness.controller.traps.breakpoints.push(Breakpoint {
        pending_locations: Arc::from([]),
        pending_reason: None,
        id: BreakpointId::new(1),
        spec: BreakpointSpec::Address(VirtualAddress::new(0x40)),
        locations: Arc::from([]),
        hit_condition: None,
        condition: None,
        log_message: None,
        hit_count: 0,
        enabled: true,
        temporary: false,
    });
    harness.start_continue();
    harness.trace().take_actions();

    harness
        .trap(
            pid,
            crate::target::events::SI_KERNEL,
            debug_registers::STATUS_IDLE | 0b1,
        )
        .expect("int3");
    assert_eq!(
        harness.public_reason(),
        Some(StopReason::Breakpoint {
            address: Some(VirtualAddress::new(0x40)),
            hits: Arc::from([BreakpointHit {
                breakpoint: BreakpointId::new(1),
                hit_count: 1,
            }]),
        })
    );
    assert!(
        !harness
            .trace()
            .take_actions()
            .iter()
            .any(|action| action.contains("dr6")),
        "DR6 is not read at an int3 stop"
    );
}

#[test]
fn a_hit_while_stepping_over_a_breakpoint_completes_the_repair_and_stops() {
    let mut harness = watch_harness(1);
    let pid = harness.threads[0];
    let watchpoint = harness.add(0xe000, 8).expect("arm");
    let site = VirtualAddress::new(0x40);
    {
        let inferior = harness.inferior();
        inferior.traps.breakpoints.insert(
            site,
            BreakpointSite {
                saved: crate::arch::SavedTrap::from_byte(0x90),
                trap: Trap::Lifted(Lift::Repair),
                owners: BTreeSet::from([BreakpointOwner::User(BreakpointId::new(1))]),
            },
        );
    }

    harness.start_continue();
    harness.thread(pid).trap = AtTrap::Repairing { at: site };
    harness.trace().take_actions();
    harness
        .trap(
            pid,
            crate::target::events::TRAP_TRACE,
            debug_registers::STATUS_IDLE | 1 << 14 | 0b1,
        )
        .expect("watched repair step");

    let StopReason::Watchpoint { hits } = harness.public_reason().expect("stop") else {
        panic!("expected the repair step's hit");
    };

    assert_eq!(hits[0].watchpoint, watchpoint.id);
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(!inferior.repair_under_way());
    assert_eq!(
        inferior.traps.breakpoints[&site].trap,
        Trap::Installed,
        "the site is restored"
    );
    assert_eq!(inferior.threads[&pid].trap, AtTrap::Clear);
}

#[test]
fn detaching_disarms_every_thread_first_and_never_redelivers_a_watch_trap() {
    let mut harness = watch_harness(2);
    harness.add(0xf000, 8).expect("arm");
    {
        let inferior = harness.inferior();
        inferior.origin = InferiorOrigin::Attached;
    }

    harness.start_continue();

    let (reply, result) = tokio::sync::oneshot::channel();
    crate::control::lifecycle::begin_shutdown(&mut harness.controller, Some(reply));
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    let mut registers = harness.trace().registers_of(first);
    registers[debug_registers::STATUS_REGISTER] = debug_registers::STATUS_IDLE | 0b1;
    harness
        .trace()
        .registers
        .borrow_mut()
        .insert(first, registers);
    harness
        .trace()
        .set_siginfo(first, TRAP_HARDWARE_BREAKPOINT, None);
    assert!(crate::control::lifecycle::handle_detach_wait(
        &mut harness.controller,
        WaitEvent::Stopped(first, Signal::SIGTRAP)
    ));
    harness.trace().take_actions();
    assert!(!crate::control::lifecycle::handle_detach_wait(
        &mut harness.controller,
        WaitEvent::PtraceEvent(second, Signal::SIGTRAP, crate::target::events::EVENT_STOP)
    ));
    result
        .blocking_recv()
        .expect("shutdown reply")
        .expect("detached");

    let actions = harness.trace().take_actions();
    let first_detach = actions
        .iter()
        .position(|action| action.starts_with("detach"))
        .expect("threads were detached");

    for pid in [first, second] {
        let disarm = actions
            .iter()
            .position(|action| action == &format!("write {pid} dr7=0x0"))
            .expect("every thread is disarmed");
        assert!(disarm < first_detach, "{actions:?}");
        assert!(
            actions.contains(&format!("detach {pid} None")),
            "no signal is delivered on detach: {actions:?}"
        );
    }
}

#[test]
fn ending_a_session_lets_through_a_waiter_blocked_on_a_full_queue() {
    struct FakeWaiter {
        stop: Arc<AtomicBool>,
        handle: thread::JoinHandle<()>,
    }
    impl WaiterDriver for FakeWaiter {
        fn failed(&self) -> bool {
            false
        }
        fn stop_and_join(self: Box<Self>, serve: &mut dyn FnMut()) -> Result<()> {
            self.stop.store(true, Ordering::Release);
            self.handle.thread().unpark();
            while !self.handle.is_finished() {
                serve();
                thread::sleep(std::time::Duration::from_millis(1));
            }
            self.handle.join().map_err(|_| Error::BackendThreadPanicked)
        }
    }

    let mut harness = watch_harness(2);
    harness.attached();
    let sender = harness.controller.message_sender.clone();
    let filler = WaitEvent::Exited(Pid::new(9000), 0);
    while sender.try_send(ControllerMessage::Wait(filler)).is_ok() {}
    let held = WaitEvent::Exited(Pid::new(9001), 0);
    let stop = Arc::new(AtomicBool::new(false));
    let handle = thread::spawn({
        let stop = Arc::clone(&stop);
        move || {
            let _ = sender.blocking_send(ControllerMessage::Wait(held));
            while !stop.load(Ordering::Acquire) {
                thread::park();
            }
        }
    });
    harness.inferior().waiter = Some(Waiter::new(Box::new(FakeWaiter { stop, handle })));

    let (ended, end) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let (reply, result) = tokio::sync::oneshot::channel();
        crate::control::lifecycle::begin_shutdown(&mut harness.controller, Some(reply));
        let result = result.blocking_recv().expect("shutdown reply");
        let _ = ended.send((result, harness));
    });
    let (result, harness) = end
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("the session ends while its waiter waits on a full queue");
    assert!(result.is_ok(), "{result:?}");
    harness.controller.drain_messages();
    let pending = harness.controller.inbox.pending.borrow();
    assert!(
        pending
            .iter()
            .any(|message| matches!(message, ControllerMessage::Wait(status) if *status == held)),
        "the waiter's status is kept for the controller"
    );
}

#[test]
fn detaching_a_process_killed_from_outside_succeeds() {
    let mut harness = watch_harness(2);
    harness.add_breakpoint(0x40);
    harness.attached();

    for &pid in &harness.threads {
        harness.trace().sigkill(pid);
    }

    harness.trace().take_actions();
    while harness.events.try_recv().is_ok() {}

    let (reply, result) = tokio::sync::oneshot::channel();
    crate::control::lifecycle::begin_shutdown(&mut harness.controller, Some(reply));
    let result = result.blocking_recv().expect("shutdown reply");
    assert!(result.is_ok(), "{result:?}");
    assert!(harness.controller.session.inferior().is_none());
    let detached = std::iter::from_fn(|| harness.events.try_recv().ok())
        .filter(|event| matches!(event, DebuggerEvent::InferiorDetached { .. }))
        .count();
    assert_eq!(detached, 1, "clients learn the process is gone");
}

fn two_location_breakpoint() -> Breakpoint {
    Breakpoint {
        pending_locations: Arc::from([]),
        pending_reason: None,
        id: BreakpointId::new(1),
        spec: BreakpointSpec::Address(VirtualAddress::new(HIT_SITE)),
        locations: Arc::from([HIT_SITE, HIT_SITE + 0x10].map(|address| {
            ResolvedBreakpointLocation {
                location: crate::BreakpointLocation::Virtual(VirtualAddress::new(address)),
                code_instances: Arc::from([]),
                library: None,
            }
        })),
        hit_condition: None,
        condition: None,
        log_message: None,
        hit_count: 0,
        enabled: true,
        temporary: false,
    }
}

#[test]
fn a_breakpoint_a_dying_process_cannot_take_is_not_taken_back() {
    let mut harness = watch_harness(1);
    let pid = harness.threads[0];
    let breakpoint = two_location_breakpoint();
    *harness.trace().kill_point.borrow_mut() = Some((pid, "install_breakpoint", 1));
    let controller = &mut harness.controller;
    let inferior = controller.session.inferior_mut().expect("inferior");
    let error = breakpoints::install_logical_breakpoint(&controller.ptrace, inferior, &breakpoint)
        .expect_err("the second trap fails");
    assert!(is_vanished_tracee(&error), "{error:?}");
    assert!(
        !harness
            .trace()
            .take_actions()
            .iter()
            .any(|action| action.starts_with("remove_site")),
        "nothing is taken back"
    );
    let inferior = harness.inferior();
    let sites = inferior
        .traps
        .breakpoints
        .keys()
        .copied()
        .collect::<Vec<_>>();
    assert_eq!(sites, [VirtualAddress::new(HIT_SITE)]);
    assert_eq!(
        inferior.traps.breakpoints[&VirtualAddress::new(HIT_SITE)].trap,
        Trap::Installed
    );
    let memory = harness.trace().memory.borrow();
    assert_eq!(
        memory.get(&HIT_SITE).map(|word| word & 0xff),
        Some(u64::from(BREAKPOINT_OPCODE)),
        "the first trap is in memory, as its record says"
    );
    assert_ne!(
        memory.get(&(HIT_SITE + 0x10)).map(|word| word & 0xff),
        Some(u64::from(BREAKPOINT_OPCODE)),
        "the second trap was never written"
    );
}

#[test]
fn a_rollback_a_dying_process_cannot_take_reports_its_death() {
    for (failing, killing) in [
        ("install_breakpoint", "remove_breakpoint"),
        ("remove_breakpoint", "install_breakpoint"),
    ] {
        let mut harness = watch_harness(1);
        let pid = harness.threads[0];
        let breakpoint = two_location_breakpoint();
        let controller = &mut harness.controller;
        let inferior = controller.session.inferior_mut().expect("inferior");
        if failing == "remove_breakpoint" {
            breakpoints::install_logical_breakpoint(&controller.ptrace, inferior, &breakpoint)
                .expect("installed");
        }

        *harness.trace().fail_point.borrow_mut() = Some((failing, 1, Errno::EIO));
        *harness.trace().kill_point.borrow_mut() = Some((pid, killing, 0));
        let controller = &mut harness.controller;
        let inferior = controller.session.inferior_mut().expect("inferior");
        let error = if failing == "install_breakpoint" {
            breakpoints::install_logical_breakpoint(&controller.ptrace, inferior, &breakpoint)
        } else {
            breakpoints::remove_logical_breakpoint(&controller.ptrace, inferior, &breakpoint)
        }
        .expect_err("the second trap fails");
        assert!(
            harness.trace().kill_point.borrow().is_none(),
            "the thread was killed in the rollback of {failing}"
        );
        assert!(is_vanished_tracee(&error), "{failing}: {error:?}");
    }
}

#[test]
fn an_attached_stop_collects_traps_queued_behind_its_interrupt() {
    let mut harness = watch_harness(2);
    let watchpoint = harness.add(0x1_0000, 8).expect("arm");
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    harness.attached();
    harness.start_continue();
    harness.trace().queued_traps.borrow_mut().insert(second);
    harness.trace().take_actions();

    harness.watch_trap(first, 1).expect("first hit");
    assert!(
        harness
            .trace()
            .take_actions()
            .contains(&format!("interrupt {second}"))
    );
    harness
        .event(second, crate::target::events::EVENT_STOP)
        .expect("interrupt stop");
    assert_eq!(
        harness.public_reason(),
        None,
        "the queued trap is collected first"
    );
    assert_eq!(
        harness.trace().take_actions(),
        [format!("continue {second} None")]
    );

    harness.trace().queued_traps.borrow_mut().clear();
    harness.watch_trap(second, 1).expect("queued hit");
    assert!(matches!(
        harness.public_reason(),
        Some(StopReason::Watchpoint { ref hits }) if hits[0].watchpoint == watchpoint.id
    ));
    let inferior = harness.controller.session.inferior().expect("inferior");

    for pid in [first, second] {
        assert!(matches!(
            inferior.threads[&pid].reason,
            Some(StopReason::Watchpoint { ref hits }) if hits[0].thread == debug_thread_id(pid)
        ));
    }
}

#[test]
fn shutting_down_publishes_the_exit_of_a_thread_too_far_gone_to_interrupt() {
    let mut harness = watch_harness(2);
    let [_, sibling] = harness.threads[..] else {
        unreachable!("two threads");
    };

    harness.attached();
    harness.start_continue();
    harness
        .inferior()
        .thread_mut(sibling)
        .expect("thread")
        .state = NativeThreadState::Exiting;
    harness.trace().dead.borrow_mut().insert(sibling);
    harness.trace().take_actions();
    while harness.events.try_recv().is_ok() {}

    let (reply, _result) = tokio::sync::oneshot::channel();
    crate::control::lifecycle::begin_shutdown(&mut harness.controller, Some(reply));
    crate::control::lifecycle::handle_detach_wait(
        &mut harness.controller,
        WaitEvent::Exited(sibling, 3),
    );
    let published = std::iter::from_fn(|| harness.events.try_recv().ok()).collect::<Vec<_>>();
    assert!(
        published.iter().any(|event| matches!(
            event,
            DebuggerEvent::ThreadExited { thread_id, .. } if *thread_id == debug_thread_id(sibling)
        )),
        "{published:?}"
    );
}

impl WatchHarness {
    fn begin_attach(&mut self) -> tokio::sync::oneshot::Receiver<Result<StopId>> {
        let (reply, attached) = tokio::sync::oneshot::channel();
        let traced = self.controller.session.traced_mut().expect("traced");
        traced.startup = Some(Startup::Attach { reply, rescans: 0 });
        let inferior = &mut traced.inferior;
        inferior.origin = InferiorOrigin::Attached;
        inferior.run = RunPhase::gathering(
            None,
            StopBarrier::visible(inferior.main_thread, StopReason::Attach),
        );

        for thread in inferior.threads.values_mut() {
            *thread = TraceThread::starting(ExpectedStop::InitialAttach);
        }

        self.trace().listed_threads.replace(self.threads.clone());
        self.trace().take_actions();
        attached
    }

    fn interrupted(&mut self, pid: Pid) -> Result<()> {
        self.event(pid, crate::target::events::EVENT_STOP)
    }

    fn cloned(&mut self, parent: Pid, child: Pid) -> Result<()> {
        let tgid = self.controller.session.inferior().expect("inferior").tgid;
        self.trace()
            .clone
            .replace(Some((child, Pid::new(tgid.get()))));
        self.event(parent, crate::target::events::EVENT_CLONE)
    }
}

#[test]
fn an_attach_traces_threads_created_while_their_creators_were_seized() {
    let mut harness = watch_harness(1);
    let leader = harness.threads[0];
    let mut attached = harness.begin_attach();

    let untraced = Pid::new(5100);
    harness.trace().listed_threads.borrow_mut().push(untraced);

    harness.interrupted(leader).expect("leader stops");
    assert_eq!(
        harness.trace().take_actions(),
        [format!("seize {untraced}"), format!("interrupt {untraced}")]
    );
    assert!(
        attached.try_recv().is_err(),
        "{:?}",
        harness.public_reason()
    );

    harness.interrupted(untraced).expect("new thread stops");
    attached
        .try_recv()
        .expect("attach replied")
        .expect("attached");
    assert_eq!(harness.public_reason(), Some(StopReason::Attach));
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert_eq!(
        inferior.threads.keys().copied().collect::<Vec<_>>(),
        [leader, untraced]
    );
}

#[test]
fn an_attach_whose_seized_threads_die_traces_the_threads_left_before_ending() {
    let mut harness = watch_harness(2);
    let (leader, seized) = (harness.threads[0], harness.threads[1]);
    let mut attached = harness.begin_attach();

    let inferior = harness.inferior();
    inferior.threads.remove(&leader);
    inferior.tracked.insert(leader, Tracked::Unseized);
    inferior.run = RunPhase::gathering(None, StopBarrier::visible(seized, StopReason::Attach));
    let untraced = Pid::new(5100);
    harness
        .trace()
        .listed_threads
        .replace(vec![leader, untraced]);

    harness
        .controller
        .process_wait(WaitEvent::Signaled(seized, Signal::SIGKILL, false))
        .expect("seized thread dies");
    assert_eq!(
        harness.trace().take_actions(),
        [format!("seize {untraced}"), format!("interrupt {untraced}")]
    );
    assert!(attached.try_recv().is_err(), "the attach still waits");
    let mut ended = false;
    while let Ok(event) = harness.events.try_recv() {
        ended |= matches!(event, DebuggerEvent::InferiorExited { .. });
    }

    assert!(!ended, "the process lives on in {untraced}");

    harness.trace().listed_threads.replace(vec![leader]);
    harness
        .controller
        .process_wait(WaitEvent::Signaled(untraced, Signal::SIGKILL, false))
        .expect("last thread dies");
    let mut ended = None;
    while let Ok(event) = harness.events.try_recv() {
        if let DebuggerEvent::InferiorExited { status, .. } = event {
            ended = Some(status);
        }
    }

    assert!(
        matches!(ended, Some(ExitStatus::Terminated(_))),
        "{ended:?}"
    );
    assert!(
        attached.try_recv().expect("attach replied").is_err(),
        "the attach fails"
    );
}

#[test]
fn an_interrupt_kept_past_a_clone_event_resumes_the_thread_unseen() {
    let mut harness = watch_harness(1);
    let leader = harness.threads[0];
    let child = Pid::new(5001);
    let mut attached = harness.begin_attach();

    harness.trace().listed_threads.borrow_mut().push(child);
    harness.cloned(leader, child).expect("clone event");
    harness.interrupted(child).expect("new thread starts");
    attached
        .try_recv()
        .expect("attach replied")
        .expect("attached");
    harness.resume().expect("continue");
    harness.trace().take_actions();
    while harness.events.try_recv().is_ok() {}

    harness.interrupted(leader).expect("kept interrupt");
    assert_eq!(
        harness.trace().take_actions(),
        [format!("continue {leader} None")]
    );
    assert_eq!(harness.public_reason(), None);
    assert_eq!(harness.published_stops(), 0);
}

#[test]
fn a_fork_child_loses_each_trap_it_inherited_even_one_lifted_since() {
    let mut harness = hit_harness(1, ">=1");
    let parent = harness.threads[0];
    let child = Pid::new(6000);
    harness.trace().clone.replace(Some((child, child)));
    harness
        .event(parent, crate::target::events::EVENT_FORK)
        .expect("fork event");
    harness.hit(parent).expect("breakpoint stop");
    assert_eq!(harness.public_reason(), Some(site_hit(1)));

    harness.resume().expect("continue");
    assert!(harness.trace().take_actions().ends_with(&[
        format!("remove_site {HIT_SITE:#x}"),
        format!("step {parent}")
    ]));

    harness.store(HIT_SITE, u64::from(BREAKPOINT_OPCODE));
    harness
        .controller
        .process_wait(WaitEvent::Stopped(child, Signal::LINUX_SIGSTOP))
        .expect("child's first stop");
    assert_eq!(
        harness.trace().take_actions(),
        [
            format!("write_word {child} {HIT_SITE:#x} 0x90"),
            format!("detach {child} None"),
        ]
    );
}

#[test]
fn a_fork_child_loses_a_trap_whose_word_reaches_an_unmapped_page() {
    let mut harness = hit_harness(1, ">=1");
    let parent = harness.threads[0];
    let child = Pid::new(6000);
    let site = VirtualAddress::new(0x1ffd);
    harness.inferior().traps.breakpoints.insert(
        site,
        BreakpointSite {
            saved: crate::arch::SavedTrap::from_byte(0x55),
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::Runtime]),
        },
    );
    harness.store(0x1ff8, 0xcc00_0000_0000);
    harness.trace().unreadable.borrow_mut().insert(site.get());

    harness.trace().clone.replace(Some((child, child)));
    harness
        .event(parent, crate::target::events::EVENT_FORK)
        .expect("fork event");
    harness.trace().take_actions();
    harness
        .controller
        .process_wait(WaitEvent::Stopped(child, Signal::LINUX_SIGSTOP))
        .expect("child's first stop");

    let actions = harness.trace().take_actions();
    assert!(
        actions.contains(&format!("write_word {child} 0x1ff8 0x550000000000")),
        "the child loses the trap at {site}: {actions:?}"
    );
    assert!(
        actions.contains(&format!("detach {child} None")),
        "{actions:?}"
    );
}

#[test]
fn a_fork_whose_parent_is_killed_before_its_event_still_cleans_the_child() {
    let mut harness = hit_harness(1, ">=1");
    let parent = harness.threads[0];
    let child = Pid::new(6000);

    crate::control::breakpoints::remove_breakpoint_owner(
        &mut harness.controller,
        VirtualAddress::new(HIT_SITE),
        BreakpointOwner::User(BreakpointId::new(1)),
    )
    .expect("removed");
    harness.start_continue();
    harness.trace().take_actions();
    harness.trace().sigkill(parent);

    harness.store(HIT_SITE, u64::from(BREAKPOINT_OPCODE));

    for status in [
        WaitEvent::Stopped(child, Signal::LINUX_SIGSTOP),
        WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, crate::target::events::EVENT_FORK),
        WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, crate::target::events::EVENT_EXIT),
        WaitEvent::Signaled(parent, Signal::SIGKILL, false),
    ] {
        assert!(harness.controller.handle_wait(status));
    }

    assert!(harness.controller.session.inferior().is_none());
    let actions = harness.trace().take_actions();
    assert!(
        actions.contains(&format!("write_word {child} {HIT_SITE:#x} 0x90")),
        "the child loses the trap it inherited: {actions:?}"
    );
    assert!(
        actions.contains(&format!("detach {child} None")),
        "{actions:?}"
    );
    assert!(
        !actions.iter().any(|action| action.starts_with("kill")),
        "no process is killed: {actions:?}"
    );
}

#[test]
fn a_panic_releases_an_attached_process_as_a_detach_would() {
    let mut harness = watch_harness(2);
    harness.attached();
    let (trapped, signaled) = (harness.threads[0], harness.threads[1]);
    let site = VirtualAddress::new(0x40);
    harness.inferior().traps.breakpoints.insert(
        site,
        BreakpointSite {
            saved: crate::arch::SavedTrap::from_byte(0x55),
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::Runtime]),
        },
    );
    harness.trace().put_byte(site, BREAKPOINT_OPCODE);
    harness.trace().set_pc(trapped, 0x41);
    harness
        .trace()
        .set_siginfo(trapped, crate::target::events::SI_KERNEL, None);
    harness
        .trace()
        .unreaped
        .borrow_mut()
        .insert(trapped, WaitEvent::Stopped(trapped, Signal::SIGTRAP));
    harness
        .controller
        .inbox
        .pending
        .borrow_mut()
        .push_back(ControllerMessage::Wait(WaitEvent::Stopped(
            signaled,
            Signal::LINUX_SIGUSR1,
        )));
    harness.trace().take_actions();

    crate::control::panic_release::release_after_panic(&mut harness.controller);

    let actions = harness.trace().take_actions();

    for expected in [
        format!("write_word {trapped} 0x40 0x55"),
        format!("set_registers {trapped} rip=0x40"),
        format!("write {trapped} dr7=0x0"),
        format!("write {signaled} dr7=0x0"),
        format!("detach {trapped} None"),
        format!("detach {signaled} Some(SIGUSR1)"),
    ] {
        assert!(actions.contains(&expected), "{expected} in {actions:#?}");
    }

    assert!(harness.controller.session.inferior().is_none());
}

#[test]
fn a_vanished_attached_process_leaves_its_killed_child_to_be_reaped() {
    let mut harness = watch_harness(1);
    harness.attached();
    let child = Pid::new(6000);
    let inferior = harness.inferior();
    inferior.tracked.insert(child, Tracked::Killed);
    inferior.threads.clear();
    harness.controller.shutdown = Some(Shutdown::default());
    crate::control::lifecycle::detach_when_stopped(&mut harness.controller).expect("detach");
    assert!(harness.controller.session.inferior().is_none());
    assert_eq!(
        harness
            .controller
            .session
            .orphans_mut()
            .map(|orphans| orphans.killed.clone()),
        Some(BTreeSet::from([child]))
    );
}

#[test]
fn a_fork_event_whose_thread_is_killed_as_its_message_is_read_is_superseded() {
    let mut harness = hit_harness(1, ">=1");
    let parent = harness.threads[0];
    harness.start_continue();
    harness.trace().set_siginfo(
        parent,
        crate::target::signals::Signal::SIGTRAP.number() | (crate::target::events::EVENT_FORK << 8),
        None,
    );

    *harness.trace().kill_point.borrow_mut() = Some((parent, "event_message", 0));
    assert!(harness.controller.handle_wait(WaitEvent::PtraceEvent(
        parent,
        Signal::SIGTRAP,
        crate::target::events::EVENT_FORK,
    )));
    assert!(harness.trace().kill_point.borrow().is_none());
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(
        !(inferior.tracked.values()).any(|record| matches!(record, Tracked::ForkChild { .. })),
        "no child is expected: {:?}",
        inferior.tracked
    );
    assert_eq!(harness.thread(parent).state, NativeThreadState::Running);
}

#[test]
fn unreadable_signal_queue_stops_attach_draining_before_resuming_any_thread() {
    let mut harness = watch_harness(2);
    harness.attached();
    harness
        .trace()
        .queued_traps
        .borrow_mut()
        .insert(harness.threads[0]);
    harness.controller.ptrace.queue_error = Some(harness.threads[1]);
    harness.trace().take_actions();
    let error = crate::control::lifecycle::drain_queued_traps(&mut harness.controller)
        .expect_err("queue evidence is required");
    assert!(error.to_string().contains("malformed signal masks"));
    assert!(
        harness.trace().take_actions().is_empty(),
        "no thread may run on unknown queue evidence"
    );
}

#[test]
fn continuing_tolerates_threads_killed_by_a_siblings_exit() {
    let mut harness = watch_harness(3);
    let [first, second, third] = harness.threads[..] else {
        unreachable!("three threads");
    };

    harness
        .trace()
        .vanished
        .borrow_mut()
        .extend([second, third]);
    let stop = harness.stop_id();
    crate::control::run_control::begin_execution(
        &mut harness.controller,
        ProcessId::new(first.get()),
        stop,
        ResumeScope::Process(ProcessId::new(first.get())),
        ActiveKind::Continue,
        ExceptionDisposition::Pass,
    )
    .expect("the continue succeeds");
    assert_eq!(harness.thread(first).state, NativeThreadState::Running);

    for pid in [second, third] {
        assert_eq!(harness.thread(pid).state, NativeThreadState::Exiting);
    }

    for pid in [second, third, first] {
        harness
            .controller
            .process_wait(WaitEvent::Exited(pid, 0))
            .expect("exit");
    }

    assert!(harness.controller.session.inferior().is_none());
}

#[test]
fn a_seized_thread_whose_start_precedes_its_clone_event_is_armed_before_running() {
    let mut harness = watch_harness(1);
    harness.add(0x1_2000, 8).expect("arm");
    let parent = harness.threads[0];
    harness.attached();
    harness.start_continue();
    let child = Pid::new(6100);
    *harness.trace().clone.borrow_mut() = Some((child, parent));
    harness.trace().take_actions();

    harness
        .event(child, crate::target::events::EVENT_STOP)
        .expect("early child stop is retained");
    assert!(harness.trace().take_actions().is_empty());
    harness
        .event(parent, crate::target::events::EVENT_CLONE)
        .expect("clone event");

    let actions = harness.trace().take_actions();
    let armed = actions
        .iter()
        .position(|action| action == &format!("write {child} dr7=0x90001"))
        .expect("the child was armed");
    let resumed = actions
        .iter()
        .position(|action| action == &format!("continue {child} None"))
        .expect("the child was resumed");
    assert!(armed < resumed, "{actions:?}");
    assert_eq!(harness.public_reason(), None, "no unclassifiable stop");
}

#[test]
fn a_new_thread_killed_out_of_its_first_stop_is_retired_by_its_exit() {
    let mut harness = watch_harness(1);
    let parent = harness.threads[0];
    harness.start_continue();
    let child = Pid::new(6100);
    *harness.trace().clone.borrow_mut() = Some((child, parent));
    harness
        .event(parent, crate::target::events::EVENT_CLONE)
        .expect("clone event");

    harness.trace().vanished.borrow_mut().insert(child);
    harness
        .event(child, crate::target::events::EVENT_STOP)
        .expect("the killed child's start is no failure");
    assert_eq!(harness.thread(child).state, NativeThreadState::Exiting);

    for pid in [child, parent] {
        harness
            .controller
            .process_wait(WaitEvent::Exited(pid, 0))
            .expect("exit");
    }

    assert!(harness.controller.session.inferior().is_none());
}

#[test]
fn a_requested_stop_that_sigkill_ended_since_is_superseded() {
    let mut harness = watch_harness(2);
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    harness.attached();
    harness.start_continue();
    crate::control::run_control::begin_pause(&mut harness.controller, ProcessId::new(first.get()))
        .expect("pause");

    harness.trace().set_siginfo(second, EXIT_EVENT, None);
    harness
        .event(second, crate::target::events::EVENT_STOP)
        .expect("a superseded stop is no failure");
    assert_eq!(harness.thread(second).state, NativeThreadState::Running);

    harness
        .event(first, crate::target::events::EVENT_STOP)
        .expect("first stop");
    assert_eq!(harness.public_reason(), None, "the second thread runs");
    harness
        .event(second, crate::target::events::EVENT_EXIT)
        .expect("exit event");
    harness
        .controller
        .process_wait(WaitEvent::Exited(second, 0))
        .expect("exit");
    assert_eq!(harness.public_reason(), Some(StopReason::Pause));
}

#[test]
fn a_pause_ends_once_a_thread_reaped_before_its_request_is_retired() {
    let mut harness = watch_harness(2);
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    harness.start_continue();

    harness.trace().vanished.borrow_mut().insert(second);
    crate::control::run_control::begin_pause(&mut harness.controller, ProcessId::new(first.get()))
        .expect("a reaped thread does not fail the pause");
    harness.trace().vanished.borrow_mut().clear();
    harness
        .controller
        .process_wait(WaitEvent::Exited(second, 0))
        .expect("exit");
    harness.settle_requested_stops();
    assert_eq!(harness.public_reason(), Some(StopReason::Pause));
}

#[test]
fn a_stop_whose_thread_sigkill_ends_while_it_is_handled_waits_for_the_exit() {
    let mut harness = watch_harness(2);
    let [stepping, sibling] = harness.threads[..] else {
        unreachable!("two threads");
    };

    harness.start_continue();
    let inferior = harness.inferior();
    inferior.run.execution_mut().expect("execution").kind =
        step_execution(stepping, StepKind::OverInstruction, StepStart::default());
    inferior.thread_mut(stepping).expect("thread").expected = ExpectedStop::UserStep {
        kind: StepKind::OverInstruction,
    };

    *harness.trace().kill_point.borrow_mut() = Some((stepping, "registers", 0));
    harness
        .trace()
        .set_siginfo(stepping, crate::target::events::TRAP_TRACE, None);
    assert!(
        harness
            .controller
            .handle_wait(WaitEvent::Stopped(stepping, Signal::SIGTRAP))
    );
    assert!(
        harness.trace().kill_point.borrow().is_none(),
        "the handler read the killed thread's registers"
    );
    assert_eq!(harness.thread(stepping).state, NativeThreadState::Running);

    for status in [
        WaitEvent::PtraceEvent(stepping, Signal::SIGTRAP, crate::target::events::EVENT_EXIT),
        WaitEvent::PtraceEvent(sibling, Signal::SIGTRAP, crate::target::events::EVENT_EXIT),
        WaitEvent::Exited(stepping, 0),
        WaitEvent::Exited(sibling, 0),
    ] {
        assert!(harness.controller.handle_wait(status));
    }

    assert!(harness.controller.session.inferior().is_none());
}

#[test]
fn a_trap_whose_thread_sigkill_ends_while_it_is_classified_is_superseded() {
    let mut harness = watch_harness(1);
    harness.add(0x1_1000, 8).expect("arm");
    let pid = harness.threads[0];
    harness.start_continue();
    *harness.trace().kill_point.borrow_mut() = Some((pid, "read_debug_register", 0));
    harness
        .watch_trap(pid, 0b1)
        .expect("a superseded trap is no failure");
    assert!(harness.trace().kill_point.borrow().is_none());
    assert_eq!(harness.thread(pid).state, NativeThreadState::Running);
    assert_eq!(harness.public_reason(), None);
}

#[test]
fn repairs_after_the_debuggers_own_kill_are_left_undone() {
    let mut harness = watch_harness(3);
    harness.add_breakpoint(0x40);
    harness.start_continue();
    let [leader, repairing, running] = harness.threads[..] else {
        unreachable!("three threads");
    };

    let site = VirtualAddress::new(0x40);
    let inferior = harness.inferior();
    inferior
        .traps
        .breakpoints
        .get_mut(&site)
        .expect("the site")
        .trap = Trap::Lifted(Lift::Repair);
    inferior.thread_mut(repairing).expect("thread").trap = AtTrap::Repairing { at: site };
    inferior.thread_mut(running).expect("thread").trap = AtTrap::MustStepOver { at: site };

    let (reply, mut killed) = tokio::sync::oneshot::channel();
    crate::control::lifecycle::kill(&mut harness.controller, reply);

    for pid in [leader, repairing, running] {
        harness.trace().sigkill(pid);
    }

    for status in [
        WaitEvent::PtraceEvent(leader, Signal::SIGTRAP, crate::target::events::EVENT_EXIT),
        WaitEvent::Signaled(repairing, Signal::SIGKILL, false),
        WaitEvent::PtraceEvent(running, Signal::SIGTRAP, crate::target::events::EVENT_EXIT),
        WaitEvent::Signaled(running, Signal::SIGKILL, false),
        WaitEvent::Signaled(leader, Signal::SIGKILL, false),
    ] {
        assert!(harness.controller.handle_wait(status));
    }

    assert!(harness.controller.session.inferior().is_none());
    assert!(matches!(killed.try_recv(), Ok(Ok(()))), "the kill succeeds");
    let kills = harness
        .trace()
        .take_actions()
        .into_iter()
        .filter(|action| action.starts_with("kill"))
        .count();
    assert_eq!(kills, 1, "the debugger does not give up on its own kill");
}
