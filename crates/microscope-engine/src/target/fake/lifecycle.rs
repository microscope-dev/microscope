use super::*;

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
        let tgid = self.inferior().tgid;
        self.trace()
            .clone
            .replace(Some((child, Pid::new(tgid.get()))));
        self.event(parent, crate::target::events::EVENT_CLONE)
    }
}

#[test]
fn watchpoint_hardware_programming_and_rollback() {
    // 1. Unaligned 4-byte watchpoint splits across 2 slots, disables DR7 first, verifies readback.
    let mut h = watch_harness(3);
    let wp = h.add(0x6006, 4).expect("arm");
    assert_eq!(wp.coverage.len(), 2);
    let control = 0x0055_0005;
    let expected: Vec<_> = h
        .threads
        .iter()
        .flat_map(|&pid| {
            [
                Action::write_dr(pid, 7, 0),
                Action::write_dr(pid, 0, 0x6006),
                Action::write_dr(pid, 1, 0x6008),
                Action::write_dr(pid, 7, control),
                Action::read_dr(pid, 7),
                Action::read_dr(pid, 0),
                Action::read_dr(pid, 1),
            ]
        })
        .collect();
    assert_eq!(h.trace().take_actions(), expected);
    assert_eq!(h.watch_events(), 1);

    // 2. Failure on any thread rolls back every thread and publishes nothing.
    for failing_idx in 0..3 {
        let mut h = watch_harness(3);
        let first = h.add(0x7000, 8).expect("arm first");
        let armed: Vec<_> = h
            .threads
            .iter()
            .map(|&p| h.trace().registers_of(p)[7])
            .collect();
        h.watch_events();
        let failing = h.threads[failing_idx];
        h.trace().fail_after(failing, 1, 0, Errno::ENOSPC);
        assert!(matches!(
            h.add(0x8000, 8),
            Err(Error::WatchpointHardwareBusy { thread }) if thread == debug_thread_id(failing)
        ));
        for (i, &pid) in h.threads.clone().iter().enumerate() {
            assert_eq!(h.trace().registers_of(pid)[7], armed[i]);
            assert_eq!(h.thread(pid).armed, Some(1));
        }
        assert_eq!(h.watch_events(), 0);
        assert_eq!(
            h.inferior()
                .traps
                .watch
                .watchpoints
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [first.id]
        );
    }

    // 3. Readback mismatch reports HardwareWatchpointsUnavailable and arms nothing.
    let mut h = watch_harness(2);
    h.controller.ptrace.discard_writes = true;
    assert!(matches!(
        h.add(0xa000, 8),
        Err(Error::HardwareWatchpointsUnavailable(_))
    ));
    assert!(h.inferior().traps.watch.watchpoints.is_empty());

    // 4. New thread failing arm never runs and blocks resume.
    let mut h = watch_harness(1);
    h.add(0xc000, 8).expect("arm");
    h.start_continue();
    let child = Pid::new(6000);
    h.inferior()
        .threads
        .insert(child, TraceThread::starting(ExpectedStop::None));
    h.trace().fail_after(child, 0, 0, Errno::ENOSPC);
    h.trace().take_actions();
    h.controller
        .process_wait(WaitEvent::Stopped(child, Signal::LINUX_SIGSTOP))
        .expect("start");
    h.settle_requested_stops();
    assert!(matches!(
        h.public_reason(),
        Some(StopReason::WatchpointArmFailed { thread_id, .. }) if thread_id == debug_thread_id(child)
    ));
    assert!(
        !h.trace()
            .take_actions()
            .iter()
            .any(|a| matches!(a, Action::Continue { pid, .. } if *pid == child))
    );
    h.trace().fail_after(child, 0, 0, Errno::ENOSPC);
    assert!(matches!(
        h.resume(),
        Err(Error::WatchpointHardwareBusy { thread }) if thread == debug_thread_id(child)
    ));
    assert!(!h.trace().took("continue"));
}

#[test]
fn dr6_multi_slot_attribution_and_stale_status_isolation() {
    let mut h = watch_harness(1);
    let pid = h.threads[0];
    let first = h.add(0xd000, 8).expect("first");
    let second = h.add(0xd008, 8).expect("second");
    h.add_breakpoint(HIT_SITE);
    h.trace().set_pc(pid, HIT_SITE + 1);
    h.start_continue();
    h.trace().take_actions();

    h.watch_trap(pid, 0b11).expect("watch trap");
    let Some(StopReason::Watchpoint { hits }) = h.public_reason() else {
        panic!("expected watchpoint stop");
    };
    assert_eq!(
        hits.iter().map(|hit| hit.watchpoint).collect::<Vec<_>>(),
        [first.id, second.id]
    );
    let actions = h.trace().take_actions();
    assert!(!actions.iter().any(|a| matches!(a, Action::SetPc { .. })));
    let dr6 = actions
        .iter()
        .position(|a| *a == Action::read_dr(pid, 6))
        .expect("dr6 read");
    assert_eq!(
        actions[dr6 + 1],
        Action::write_dr(pid, 6, debug_registers::STATUS_IDLE)
    );

    // Stale DR6 is ignored on int3 stops.
    h.start_continue();
    h.trace().set_pc(pid, HIT_SITE + 1);
    h.trace().take_actions();
    h.trap(
        pid,
        crate::target::events::SI_KERNEL,
        debug_registers::STATUS_IDLE | 0b1,
    )
    .expect("int3");
    assert!(matches!(
        h.public_reason(),
        Some(StopReason::Breakpoint { .. })
    ));
    assert!(!h.trace().take_actions().iter().any(|a| matches!(
        a,
        Action::ReadDebugReg { index: 6, .. } | Action::WriteDebugReg { index: 6, .. }
    )));
}

#[test]
fn breakpoint_install_and_remove_rollback_respect_process_death() {
    // 1. Dying on 2nd install skips rollback and keeps site table matching memory.
    let mut h = watch_harness(1);
    let pid = h.threads[0];
    let bp = two_location_breakpoint();
    *h.trace().kill_point.borrow_mut() = Some((pid, "install_breakpoint", 1));
    let ctrl = &mut h.controller;
    let err = breakpoints::install_logical_breakpoint(
        &ctrl.ptrace,
        ctrl.session.inferior_mut().expect("inf"),
        &bp,
    )
    .expect_err("2nd trap fails");
    assert!(is_vanished_tracee(&err));
    assert!(
        !h.trace()
            .take_actions()
            .iter()
            .any(|a| matches!(a, Action::RemoveSite(_)))
    );
    assert_eq!(
        h.inferior()
            .traps
            .breakpoints
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        [VirtualAddress::new(HIT_SITE)]
    );
    assert_eq!(
        h.trace().memory.borrow().get(&HIT_SITE).map(|w| w & 0xff),
        Some(u64::from(BREAKPOINT_OPCODE))
    );

    // 2. Process killed during rollback of install or remove reports vanished tracee.
    for (failing, killing) in [
        ("install_breakpoint", "remove_breakpoint"),
        ("remove_breakpoint", "install_breakpoint"),
    ] {
        let mut h = watch_harness(1);
        let pid = h.threads[0];
        let bp = two_location_breakpoint();
        if failing == "remove_breakpoint" {
            let ctrl = &mut h.controller;
            breakpoints::install_logical_breakpoint(
                &ctrl.ptrace,
                ctrl.session.inferior_mut().expect("inf"),
                &bp,
            )
            .expect("installed");
        }
        *h.trace().fail_point.borrow_mut() = Some((failing, 1, Errno::EIO));
        *h.trace().kill_point.borrow_mut() = Some((pid, killing, 0));
        let ctrl = &mut h.controller;
        let inf = ctrl.session.inferior_mut().expect("inf");
        let err = if failing == "install_breakpoint" {
            breakpoints::install_logical_breakpoint(&ctrl.ptrace, inf, &bp)
        } else {
            breakpoints::remove_logical_breakpoint(&ctrl.ptrace, inf, &bp)
        }
        .expect_err("fails");
        assert!(
            h.trace().kill_point.borrow().is_none() && is_vanished_tracee(&err),
            "{failing}: {err:?}"
        );
    }
}

#[test]
fn detach_shutdown_and_kill_cleanup() {
    // 1. Detach disarms DR7 before detaching and drops watch SIGTRAP.
    let mut h = watch_harness(2);
    h.add(0xf000, 8).expect("arm");
    h.attached();
    h.start_continue();
    let (reply, result) = tokio::sync::oneshot::channel();
    crate::control::lifecycle::begin_shutdown(&mut h.controller, Some(reply));
    let [first, second] = h.threads[..] else {
        unreachable!()
    };
    let mut regs = h.trace().registers_of(first);
    regs[debug_registers::STATUS_REGISTER] = debug_registers::STATUS_IDLE | 0b1;
    h.trace().registers.borrow_mut().insert(first, regs);
    h.trace().set_siginfo(first, TRAP_HARDWARE_BREAKPOINT, None);
    assert!(crate::control::lifecycle::handle_detach_wait(
        &mut h.controller,
        WaitEvent::Stopped(first, Signal::SIGTRAP)
    ));
    h.trace().take_actions();
    assert!(!crate::control::lifecycle::handle_detach_wait(
        &mut h.controller,
        WaitEvent::PtraceEvent(second, Signal::SIGTRAP, crate::target::events::EVENT_STOP)
    ));
    result.blocking_recv().expect("reply").expect("detached");
    let actions = h.trace().take_actions();
    let first_detach = actions
        .iter()
        .position(|a| matches!(a, Action::Detach { .. }))
        .expect("detached");
    for pid in [first, second] {
        assert!(
            actions
                .iter()
                .position(|a| *a == Action::write_dr(pid, 7, 0))
                .expect("disarm")
                < first_detach
        );
        assert!(actions.contains(&Action::detach(pid, None)));
    }

    // 2. Externally SIGKILLed process detaches cleanly; dead sibling emits ThreadExited; vanished keeps orphans.
    let mut h = watch_harness(2);
    h.add_breakpoint(HIT_SITE);
    h.attached();
    for &pid in &h.threads {
        h.trace().sigkill(pid);
    }
    h.published();
    let (reply, result) = tokio::sync::oneshot::channel();
    crate::control::lifecycle::begin_shutdown(&mut h.controller, Some(reply));
    result.blocking_recv().expect("reply").expect("detached");
    assert!(
        h.published()
            .iter()
            .any(|e| matches!(e, DebuggerEvent::InferiorDetached { .. }))
    );

    let mut h = watch_harness(2);
    let sibling = h.threads[1];
    h.attached();
    h.start_continue();
    h.thread(sibling).state = NativeThreadState::Exiting;
    h.trace().dead.borrow_mut().insert(sibling);
    h.published();
    let (reply, _rx) = tokio::sync::oneshot::channel();
    crate::control::lifecycle::begin_shutdown(&mut h.controller, Some(reply));
    crate::control::lifecycle::handle_detach_wait(&mut h.controller, WaitEvent::Exited(sibling, 3));
    assert!(h.published().iter().any(|e| matches!(e, DebuggerEvent::ThreadExited { thread_id, .. } if *thread_id == debug_thread_id(sibling))));

    let mut h = watch_harness(1);
    h.attached();
    let child = Pid::new(6000);
    h.inferior().tracked.insert(child, Tracked::Killed);
    h.inferior().threads.clear();
    h.controller.shutdown = Some(Shutdown::default());
    crate::control::lifecycle::detach_when_stopped(&mut h.controller).expect("detach");
    assert_eq!(
        h.controller.session.orphans_mut().map(|o| o.killed.clone()),
        Some(BTreeSet::from([child]))
    );
}

#[test]
fn panic_release_and_kill_during_repairs() {
    let site = VirtualAddress::new(HIT_SITE);

    // 1. Panic release restores trap, rewinds PC, clears DR7, and preserves pending signals.
    let mut h = watch_harness(2);
    h.attached();
    let [trapped, signaled] = h.threads[..] else {
        unreachable!()
    };
    h.inferior().traps.breakpoints.insert(
        site,
        BreakpointSite {
            saved: crate::arch::SavedTrap::from_byte(0x55),
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::Runtime]),
        },
    );
    h.trace().put_byte(site, BREAKPOINT_OPCODE);
    h.trace().set_pc(trapped, HIT_SITE + 1);
    h.trace()
        .set_siginfo(trapped, crate::target::events::SI_KERNEL, None);
    h.trace()
        .unreaped
        .borrow_mut()
        .insert(trapped, WaitEvent::Stopped(trapped, Signal::SIGTRAP));
    h.controller
        .inbox
        .pending
        .borrow_mut()
        .push_back(ControllerMessage::Wait(WaitEvent::Stopped(
            signaled,
            Signal::LINUX_SIGUSR1,
        )));
    h.trace().take_actions();
    crate::control::panic_release::release_after_panic(&mut h.controller);
    let actions = h.trace().take_actions();
    for expected in [
        Action::write_word(trapped, HIT_SITE, 0x55),
        Action::set_pc(trapped, HIT_SITE),
        Action::write_dr(trapped, 7, 0),
        Action::write_dr(signaled, 7, 0),
        Action::detach(trapped, None),
        Action::detach(signaled, Some(Signal::LINUX_SIGUSR1)),
    ] {
        assert!(actions.contains(&expected), "{expected:?} in {actions:?}");
    }
    assert!(h.controller.session.inferior().is_none());

    // 2. Debugger kill leaves active/pending repairs undone and issues only one kill.
    let mut h = watch_harness(3);
    h.add_breakpoint(HIT_SITE);
    h.start_continue();
    let [leader, repairing, running] = h.threads[..] else {
        unreachable!()
    };
    h.inferior()
        .traps
        .breakpoints
        .get_mut(&site)
        .expect("site")
        .trap = Trap::Lifted(Lift::Repair);
    h.thread(repairing).trap = AtTrap::Repairing { at: site };
    h.thread(running).trap = AtTrap::MustStepOver { at: site };
    let (reply, mut killed) = tokio::sync::oneshot::channel();
    crate::control::lifecycle::kill(&mut h.controller, reply);
    for pid in [leader, repairing, running] {
        h.trace().sigkill(pid);
    }
    for ev in [
        WaitEvent::PtraceEvent(leader, Signal::SIGTRAP, crate::target::events::EVENT_EXIT),
        WaitEvent::Signaled(repairing, Signal::SIGKILL, false),
        WaitEvent::PtraceEvent(running, Signal::SIGTRAP, crate::target::events::EVENT_EXIT),
        WaitEvent::Signaled(running, Signal::SIGKILL, false),
        WaitEvent::Signaled(leader, Signal::SIGKILL, false),
    ] {
        assert!(h.controller.handle_wait(ev));
    }
    assert!(h.controller.session.inferior().is_none() && matches!(killed.try_recv(), Ok(Ok(()))));
    assert_eq!(
        h.trace()
            .take_actions()
            .iter()
            .filter(|a| matches!(a, Action::Kill { .. }))
            .count(),
        1
    );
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
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !self.handle.is_finished() && std::time::Instant::now() < deadline {
                serve();
                // sleep-ok: poll bounded waiter join during shutdown test
                thread::sleep(std::time::Duration::from_millis(1));
            }
            self.handle.join().map_err(|_| Error::BackendThreadPanicked)
        }
    }

    let mut h = watch_harness(2);
    h.attached();
    let sender = h.controller.message_sender.clone();
    while sender
        .try_send(ControllerMessage::Wait(WaitEvent::Exited(
            Pid::new(9000),
            0,
        )))
        .is_ok()
    {}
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
    h.inferior().waiter = Some(Waiter::new(Box::new(FakeWaiter { stop, handle })));

    let (ended, end) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let (reply, result) = tokio::sync::oneshot::channel();
        crate::control::lifecycle::begin_shutdown(&mut h.controller, Some(reply));
        let _ = ended.send((result.blocking_recv().expect("reply"), h));
    });
    let (result, h) = end
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("session ended");
    assert!(result.is_ok(), "{result:?}");
    h.controller.drain_messages();
    assert!(
        h.controller
            .inbox
            .pending
            .borrow()
            .iter()
            .any(|m| matches!(m, ControllerMessage::Wait(s) if *s == held))
    );
}

#[test]
fn attach_rescan_queued_traps_and_stale_interrupts() {
    let untraced = Pid::new(5100);

    // 1. Attach discovers threads created during seize.
    let mut h = watch_harness(1);
    let leader = h.threads[0];
    let mut attached = h.begin_attach();
    h.trace().listed_threads.borrow_mut().push(untraced);
    h.interrupted(leader).expect("leader stops");
    assert_eq!(
        h.trace().take_actions(),
        [Action::Seize(untraced), Action::Interrupt(untraced)]
    );
    assert!(attached.try_recv().is_err());
    h.interrupted(untraced).expect("new stops");
    attached.try_recv().expect("replied").expect("attached");

    // 2. Attach whose seized thread dies traces remaining threads before failing on final exit.
    let mut h = watch_harness(2);
    let [leader, seized] = h.threads[..] else {
        unreachable!()
    };
    let mut attached = h.begin_attach();
    let inf = h.inferior();
    inf.threads.remove(&leader);
    inf.tracked.insert(leader, Tracked::Unseized);
    inf.run = RunPhase::gathering(None, StopBarrier::visible(seized, StopReason::Attach));
    h.trace().listed_threads.replace(vec![leader, untraced]);
    h.controller
        .process_wait(WaitEvent::Signaled(seized, Signal::SIGKILL, false))
        .expect("seized dies");
    assert_eq!(
        h.trace().take_actions(),
        [Action::Seize(untraced), Action::Interrupt(untraced)]
    );
    assert!(attached.try_recv().is_err());
    h.trace().listed_threads.replace(vec![leader]);
    h.controller
        .process_wait(WaitEvent::Signaled(untraced, Signal::SIGKILL, false))
        .expect("last dies");
    assert!(attached.try_recv().expect("replied").is_err());

    // 3. Stale EVENT_STOP kept past clone resumes silently; attached stop drains queued_traps; queue_error aborts drain.
    let mut h = watch_harness(1);
    let (leader, child) = (h.threads[0], Pid::new(5001));
    let mut attached = h.begin_attach();
    h.trace().listed_threads.borrow_mut().push(child);
    h.cloned(leader, child).expect("clone");
    h.interrupted(child).expect("child starts");
    attached.try_recv().expect("replied").expect("attached");
    h.resume().expect("continue");
    h.trace().take_actions();
    h.published();
    h.interrupted(leader).expect("kept interrupt");
    assert_eq!(h.trace().take_actions(), [Action::cont(leader)]);
    assert_eq!(h.published_stops(), 0);

    let mut h = watch_harness(2);
    let wp = h.add(0x1_0000, 8).expect("arm");
    let [first, second] = h.threads[..] else {
        unreachable!()
    };
    h.attached();
    h.start_continue();
    h.trace().queued_traps.borrow_mut().insert(second);
    h.trace().take_actions();
    h.watch_trap(first, 1).expect("first hit");
    assert!(
        h.trace()
            .take_actions()
            .contains(&Action::Interrupt(second))
    );
    h.interrupted(second).expect("interrupt stop");
    assert_eq!(h.trace().take_actions(), [Action::cont(second)]);
    h.trace().queued_traps.borrow_mut().clear();
    h.watch_trap(second, 1).expect("queued hit");
    assert!(
        matches!(h.public_reason(), Some(StopReason::Watchpoint { ref hits }) if hits[0].watchpoint == wp.id)
    );

    let mut h = watch_harness(2);
    h.attached();
    h.trace().queued_traps.borrow_mut().insert(h.threads[0]);
    h.controller.ptrace.queue_error = Some(h.threads[1]);
    h.trace().take_actions();
    assert!(crate::control::lifecycle::drain_queued_traps(&mut h.controller).is_err());
    assert!(h.trace().take_actions().is_empty());
}

#[test]
fn fork_child_trap_scrubbing_edge_cases() {
    let child = Pid::new(6000);

    // 1. Lifted-for-repair trap is still scrubbed in fork child.
    let mut h = hit_harness(1, ">=1");
    let parent = h.threads[0];
    h.trace().clone.replace(Some((child, child)));
    h.event(parent, crate::target::events::EVENT_FORK)
        .expect("fork");
    h.hit(parent).expect("bp");
    h.resume().expect("continue");
    h.trace().take_actions();
    h.store(HIT_SITE, u64::from(BREAKPOINT_OPCODE));
    h.controller
        .process_wait(WaitEvent::Stopped(child, Signal::LINUX_SIGSTOP))
        .expect("child");
    assert_eq!(
        h.trace().take_actions(),
        [
            Action::write_word(child, HIT_SITE, 0x90),
            Action::detach(child, None)
        ]
    );

    // 2. Unaligned trap near an unmapped page boundary scrubs via aligned base word.
    let mut h = hit_harness(1, ">=1");
    let parent = h.threads[0];
    let site = VirtualAddress::new(0x1ffd);
    h.inferior().traps.breakpoints.insert(
        site,
        BreakpointSite {
            saved: crate::arch::SavedTrap::from_byte(0x55),
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::Runtime]),
        },
    );
    h.store(0x1ff8, 0xcc00_0000_0000);
    h.trace().unreadable.borrow_mut().insert(site.get());
    h.trace().clone.replace(Some((child, child)));
    h.event(parent, crate::target::events::EVENT_FORK)
        .expect("fork");
    h.trace().take_actions();
    h.controller
        .process_wait(WaitEvent::Stopped(child, Signal::LINUX_SIGSTOP))
        .expect("child");
    let actions = h.trace().take_actions();
    assert!(actions.contains(&Action::write_word(child, 0x1ff8, 0x5500_0000_0000)));
    assert!(actions.contains(&Action::detach(child, None)));

    // 3. Parent killed before fork/exit events still cleans child; killed at event_message supersedes fork.
    let mut h = hit_harness(1, ">=1");
    let parent = h.threads[0];
    breakpoints::remove_breakpoint_owner(
        &mut h.controller,
        VirtualAddress::new(HIT_SITE),
        BreakpointOwner::User(BreakpointId::new(1)),
    )
    .expect("removed");
    h.start_continue();
    h.trace().take_actions();
    h.trace().sigkill(parent);
    h.store(HIT_SITE, u64::from(BREAKPOINT_OPCODE));
    for ev in [
        WaitEvent::Stopped(child, Signal::LINUX_SIGSTOP),
        WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, crate::target::events::EVENT_FORK),
        WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, crate::target::events::EVENT_EXIT),
        WaitEvent::Signaled(parent, Signal::SIGKILL, false),
    ] {
        assert!(h.controller.handle_wait(ev));
    }
    let actions = h.trace().take_actions();
    assert!(
        actions.contains(&Action::write_word(child, HIT_SITE, 0x90))
            && actions.contains(&Action::detach(child, None))
    );
    assert!(!actions.iter().any(|a| matches!(a, Action::Kill { .. })));

    let mut h = hit_harness(1, ">=1");
    let parent = h.threads[0];
    h.start_continue();
    h.trace().set_siginfo(
        parent,
        Signal::SIGTRAP.number() | (crate::target::events::EVENT_FORK << 8),
        None,
    );
    *h.trace().kill_point.borrow_mut() = Some((parent, "event_message", 0));
    assert!(h.controller.handle_wait(WaitEvent::PtraceEvent(
        parent,
        Signal::SIGTRAP,
        crate::target::events::EVENT_FORK
    )));
    assert!(
        !h.inferior()
            .tracked
            .values()
            .any(|r| matches!(r, Tracked::ForkChild { .. }))
    );
}

#[test]
fn vanished_thread_and_sigkill_superseded_races() {
    // 1. Continuing tolerates vanished siblings and retires cleanly on exit.
    let mut h = watch_harness(3);
    let [t0, t1, t2] = h.threads[..] else {
        unreachable!()
    };
    h.trace().vanished.borrow_mut().extend([t1, t2]);
    h.resume().expect("continue");
    assert_eq!(
        (h.thread(t0).state, h.thread(t1).state, h.thread(t2).state),
        (
            NativeThreadState::Running,
            NativeThreadState::Exiting,
            NativeThreadState::Exiting
        )
    );
    for pid in [t1, t2, t0] {
        h.controller
            .process_wait(WaitEvent::Exited(pid, 0))
            .expect("exit");
    }
    assert!(h.controller.session.inferior().is_none());

    // 2. Early child stop before EVENT_CLONE arms before continuing; vanished new child retires on exit.
    let child = Pid::new(6100);
    let mut h = watch_harness(1);
    h.add(0x1_2000, 8).expect("arm");
    let parent = h.threads[0];
    h.attached();
    h.start_continue();
    *h.trace().clone.borrow_mut() = Some((child, parent));
    h.trace().take_actions();
    h.interrupted(child).expect("retained");
    assert!(h.trace().take_actions().is_empty());
    h.event(parent, crate::target::events::EVENT_CLONE)
        .expect("clone");
    let actions = h.trace().take_actions();
    let armed = actions
        .iter()
        .position(|a| *a == Action::write_dr(child, 7, 0x90001))
        .expect("armed");
    let resumed = actions
        .iter()
        .position(|a| *a == Action::cont(child))
        .expect("resumed");
    assert!(armed < resumed);

    let mut h = watch_harness(1);
    let parent = h.threads[0];
    h.start_continue();
    *h.trace().clone.borrow_mut() = Some((child, parent));
    h.event(parent, crate::target::events::EVENT_CLONE)
        .expect("clone");
    h.trace().vanished.borrow_mut().insert(child);
    h.interrupted(child).expect("killed start");
    assert_eq!(h.thread(child).state, NativeThreadState::Exiting);
    for pid in [child, parent] {
        h.controller
            .process_wait(WaitEvent::Exited(pid, 0))
            .expect("exit");
    }
    assert!(h.controller.session.inferior().is_none());
}

#[test]
fn pause_and_sigkill_superseded_races() {
    // Pause supersedes EXIT_EVENT stop and tolerates reaped threads; SIGKILL during registers/DR6 is superseded.
    for vanished in [false, true] {
        let mut h = watch_harness(2);
        let [t0, t1] = h.threads[..] else {
            unreachable!()
        };
        if !vanished {
            h.attached();
        }
        h.start_continue();
        if vanished {
            h.trace().vanished.borrow_mut().insert(t1);
        }
        crate::control::run_control::begin_pause(&mut h.controller, ProcessId::new(t0.get()))
            .expect("pause");
        if vanished {
            h.trace().vanished.borrow_mut().clear();
            h.controller
                .process_wait(WaitEvent::Exited(t1, 0))
                .expect("exit");
            h.settle_requested_stops();
        } else {
            h.trace().set_siginfo(t1, EXIT_EVENT, None);
            h.interrupted(t1).expect("superseded");
            h.interrupted(t0).expect("t0 stop");
            h.event(t1, crate::target::events::EVENT_EXIT)
                .expect("exit event");
            h.controller
                .process_wait(WaitEvent::Exited(t1, 0))
                .expect("exit");
        }
        assert_eq!(h.public_reason(), Some(StopReason::Pause));
    }

    let mut h = watch_harness(2);
    let [stepping, sibling] = h.threads[..] else {
        unreachable!()
    };
    h.start_continue();
    h.inferior().run.execution_mut().expect("exec").kind =
        step_execution(stepping, StepKind::OverInstruction, StepStart::default());
    h.thread(stepping).expected = ExpectedStop::UserStep {
        kind: StepKind::OverInstruction,
    };
    *h.trace().kill_point.borrow_mut() = Some((stepping, "registers", 0));
    h.trace()
        .set_siginfo(stepping, crate::target::events::TRAP_TRACE, None);
    assert!(
        h.controller
            .handle_wait(WaitEvent::Stopped(stepping, Signal::SIGTRAP))
    );
    for ev in [
        WaitEvent::PtraceEvent(stepping, Signal::SIGTRAP, crate::target::events::EVENT_EXIT),
        WaitEvent::PtraceEvent(sibling, Signal::SIGTRAP, crate::target::events::EVENT_EXIT),
        WaitEvent::Exited(stepping, 0),
        WaitEvent::Exited(sibling, 0),
    ] {
        assert!(h.controller.handle_wait(ev));
    }
    assert!(h.controller.session.inferior().is_none());

    let mut h = watch_harness(1);
    h.add(0x1_1000, 8).expect("arm");
    let pid = h.threads[0];
    h.start_continue();
    *h.trace().kill_point.borrow_mut() = Some((pid, "read_debug_register", 0));
    h.watch_trap(pid, 0b1).expect("superseded");
    assert!(h.trace().kill_point.borrow().is_none() && h.public_reason().is_none());
}
