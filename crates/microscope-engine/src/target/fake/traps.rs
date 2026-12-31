use proptest::prelude::*;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};

use super::*;

pub(super) fn hit_harness(thread_count: i32, hit_condition: &str) -> WatchHarness {
    let mut harness = watch_harness(thread_count);
    harness.controller.traps.breakpoints.push(Breakpoint {
        pending_locations: Arc::from([]),
        pending_reason: None,
        id: BreakpointId::new(1),
        spec: BreakpointSpec::Address(VirtualAddress::new(HIT_SITE)),
        locations: Arc::from([ResolvedBreakpointLocation {
            location: crate::BreakpointLocation::Virtual(VirtualAddress::new(HIT_SITE)),
            code_instances: Arc::from([]),
            library: None,
        }]),
        hit_condition: Some(hit_condition.parse().expect("test hit condition")),
        condition: None,
        log_message: None,
        hit_count: 0,
        enabled: true,
        temporary: false,
    });
    harness.controller.traps.next_breakpoint_id = 2;
    harness.inferior().traps.breakpoints.insert(
        VirtualAddress::new(HIT_SITE),
        BreakpointSite {
            saved: crate::arch::SavedTrap::from_byte(0x90),
            trap: Trap::Installed,
            owners: BTreeSet::from([BreakpointOwner::User(BreakpointId::new(1))]),
        },
    );
    harness.store(HIT_SITE, u64::from(BREAKPOINT_OPCODE));
    harness.start_continue();
    harness.trace().take_actions();
    harness
}

pub(super) fn site_hit(hit_count: u64) -> StopReason {
    StopReason::Breakpoint {
        address: Some(VirtualAddress::new(HIT_SITE)),
        hits: Arc::from([BreakpointHit {
            breakpoint: BreakpointId::new(1),
            hit_count,
        }]),
    }
}

fn word(value: u64) -> Arc<[u8]> {
    Arc::from(value.to_le_bytes())
}

fn deliver(harness: &mut WatchHarness, pid: Pid, signal: Signal) {
    harness
        .trace()
        .set_siginfo(pid, crate::target::events::SI_USER, Some(1));
    harness
        .controller
        .process_wait(WaitEvent::Stopped(pid, signal))
        .expect("signal stop");
}

mod trap_watch_step_model {
    use super::*;
    use crate::WatchpointId;

    const SITES: [u64; 2] = [0x40, 0x60];
    const WATCHES: [u64; 2] = [0x1_3000, 0x1_3008];

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Transition {
        AddBp {
            site: usize,
            decline_first: bool,
        },
        RemoveBp(usize),
        AddWp {
            slot: usize,
            change_only: bool,
        },
        RemoveWp(usize),
        Resume,
        StepInsn(usize),
        Pause,
        HitSite {
            thread: usize,
            site: usize,
        },
        HitWatch {
            thread: usize,
            slot: usize,
            mutate: bool,
        },
        FinishStep {
            thread: usize,
            watch: Option<usize>,
            mutate: bool,
        },
        Signal {
            thread: usize,
            quiet: bool,
        },
        SettleStop(usize),
        Retrap(usize),
        ExitWorker(usize),
    }

    #[derive(Debug, Clone, Default)]
    struct Model;

    impl ReferenceStateMachine for Model {
        type State = Self;
        type Transition = Transition;

        fn init_state() -> BoxedStrategy<Self> {
            Just(Self).boxed()
        }

        fn transitions(_state: &Self) -> BoxedStrategy<Transition> {
            prop_oneof![
                3 => (0..2_usize, any::<bool>()).prop_map(|(site, decline_first)| Transition::AddBp { site, decline_first }),
                2 => (0..2_usize).prop_map(Transition::RemoveBp),
                2 => (0..2_usize, any::<bool>()).prop_map(|(slot, change_only)| Transition::AddWp { slot, change_only }),
                2 => (0..2_usize).prop_map(Transition::RemoveWp),
                4 => Just(Transition::Resume),
                2 => (0..3_usize).prop_map(Transition::StepInsn),
                2 => Just(Transition::Pause),
                5 => (0..3_usize, 0..2_usize).prop_map(|(thread, site)| Transition::HitSite { thread, site }),
                4 => (0..3_usize, 0..2_usize, any::<bool>()).prop_map(|(thread, slot, mutate)| Transition::HitWatch { thread, slot, mutate }),
                4 => (0..3_usize, prop::option::of(0..2_usize), any::<bool>()).prop_map(|(thread, watch, mutate)| Transition::FinishStep { thread, watch, mutate }),
                3 => (0..3_usize, any::<bool>()).prop_map(|(thread, quiet)| Transition::Signal { thread, quiet }),
                5 => (0..3_usize).prop_map(Transition::SettleStop),
                3 => (0..3_usize).prop_map(Transition::Retrap),
                1 => (1..3_usize).prop_map(Transition::ExitWorker),
            ]
            .boxed()
        }

        fn apply(state: Self, _t: &Transition) -> Self {
            state
        }
    }

    struct Sut {
        harness: WatchHarness,
        bp_ids: [Option<BreakpointId>; 2],
        wp_ids: [Option<WatchpointId>; 2],
        mem_seq: u64,
        hit_counts: BTreeMap<BreakpointId, u64>,
    }

    impl Sut {
        fn new() -> Self {
            let harness = watch_harness(3);
            for addr in WATCHES {
                harness.store(addr, 1);
            }
            Self {
                harness,
                bp_ids: [None, None],
                wp_ids: [None, None],
                mem_seq: 2,
                hit_counts: BTreeMap::new(),
            }
        }

        fn is_stopped(&self) -> bool {
            self.harness
                .controller
                .session
                .inferior()
                .is_some_and(|inf| inf.run.stop().is_some())
        }

        fn state_of(&self, idx: usize) -> Option<NativeThreadState> {
            let pid = self.harness.threads[idx];
            self.harness
                .controller
                .session
                .inferior()?
                .threads
                .get(&pid)
                .map(|t| t.state)
        }

        fn is_active(&self, idx: usize) -> bool {
            matches!(
                self.state_of(idx),
                Some(NativeThreadState::Running | NativeThreadState::StopRequested)
            )
        }

        fn sync_ids(&mut self) {
            for (slot, id) in self.bp_ids.iter_mut().enumerate() {
                let addr = VirtualAddress::new(SITES[slot]);
                *id = self
                    .harness
                    .controller
                    .traps
                    .breakpoints
                    .iter()
                    .find(|bp| bp.spec == BreakpointSpec::Address(addr))
                    .map(|bp| bp.id);
            }
            let wps: Vec<_> = self
                .harness
                .controller
                .session
                .inferior()
                .map(|inf| {
                    inf.traps
                        .watch
                        .watchpoints
                        .iter()
                        .map(|(&wid, rec)| (wid, rec.watchpoint.address))
                        .collect()
                })
                .unwrap_or_default();
            for (slot, id) in self.wp_ids.iter_mut().enumerate() {
                let addr = VirtualAddress::new(WATCHES[slot]);
                *id = wps.iter().find(|&&(_, a)| a == addr).map(|&(wid, _)| wid);
            }
        }

        fn watch_slot_bit(&self, addr: u64, dr7: u64) -> Option<u64> {
            let inf = self.harness.controller.session.inferior()?;
            let regs = self.harness.trace().registers_of(self.harness.threads[0]);
            (0..4).find_map(|slot| {
                ((dr7 & (1 << (slot * 2))) != 0
                    && regs[slot] == addr
                    && inf
                        .traps
                        .watch
                        .watchpoints
                        .values()
                        .any(|w| w.watchpoint.address.get() == addr))
                .then_some(1 << slot)
            })
        }

        fn apply_control(&mut self, t: Transition) {
            let stopped = self.is_stopped();
            match t {
                Transition::AddBp {
                    site,
                    decline_first,
                } if self.bp_ids[site].is_none() => {
                    let mut options = crate::BreakpointOptions::default();
                    if decline_first {
                        options.hit_condition = Some("==2".parse().expect("valid"));
                    }
                    drop(self.harness.edit(|reply| Edit::AddBreakpoint {
                        spec: BreakpointSpec::Address(VirtualAddress::new(SITES[site])),
                        options: Box::new(options),
                        reply,
                    }));
                }
                Transition::RemoveBp(site) => {
                    if let Some(id) = self.bp_ids[site] {
                        drop(
                            self.harness
                                .edit(|reply| Edit::RemoveBreakpoint { id, reply }),
                        );
                    }
                }
                Transition::AddWp { slot, change_only }
                    if stopped && self.wp_ids[slot].is_none() =>
                {
                    let access = if change_only {
                        WatchAccess::Change
                    } else {
                        WatchAccess::Write
                    };
                    let _ = self.harness.add_watching(WATCHES[slot], 8, access);
                }
                Transition::RemoveWp(slot) => {
                    if let Some(id) = self.wp_ids[slot] {
                        drop(
                            self.harness
                                .edit(|reply| Edit::RemoveWatchpoint { id, reply }),
                        );
                    }
                }
                Transition::Resume if stopped => {
                    let _ = self.harness.resume();
                }
                Transition::StepInsn(idx)
                    if stopped && self.state_of(idx) == Some(NativeThreadState::Stopped) =>
                {
                    let pid = self.harness.threads[idx];
                    let stop = self.harness.stop_id();
                    let process = ProcessId::new(self.harness.threads[0].get());
                    let _ = crate::control::run_control::begin_execution(
                        &mut self.harness.controller,
                        process,
                        stop,
                        ResumeScope::Process(process),
                        step_execution(pid, StepKind::Instruction, StepStart::default()),
                        ExceptionDisposition::Pass,
                    );
                }
                Transition::Pause if !stopped => {
                    let process = ProcessId::new(self.harness.threads[0].get());
                    let _ = crate::control::run_control::begin_pause(
                        &mut self.harness.controller,
                        process,
                    );
                }
                _ => {}
            }
        }

        fn finish_step(&mut self, thread: usize, watch: Option<usize>, mutate: bool) {
            let pid = self.harness.threads[thread];
            let stepping = self.harness.inferior().threads.get(&pid).is_some_and(|th| {
                matches!(th.trap, AtTrap::Repairing { .. })
                    || matches!(th.expected, ExpectedStop::UserStep { .. })
            });
            if !stepping {
                return;
            }
            let mut status = debug_registers::STATUS_IDLE | (1 << 14);
            if let Some(slot) = watch {
                let dr7 = self.harness.trace().registers_of(pid)[7];
                if let Some(bit) = self.watch_slot_bit(WATCHES[slot], dr7) {
                    if mutate {
                        self.mem_seq += 1;
                        self.harness.store(WATCHES[slot], self.mem_seq);
                    }
                    status |= bit;
                }
            }
            self.harness
                .trap(pid, crate::target::events::TRAP_TRACE, status)
                .expect("step trap");
        }

        fn apply_target_event(&mut self, t: Transition) {
            match t {
                Transition::HitSite { thread, site } if self.is_active(thread) => {
                    let pid = self.harness.threads[thread];
                    let addr = VirtualAddress::new(SITES[site]);
                    let inf = self.harness.inferior();
                    let can_hit = inf
                        .threads
                        .get(&pid)
                        .is_some_and(|th| th.trap.owed().is_none());
                    let active = inf
                        .traps
                        .breakpoints
                        .get(&addr)
                        .is_some_and(|s| s.trap == Trap::Installed)
                        || inf.traps.former_sites.contains_key(&addr);
                    if can_hit && active {
                        self.harness.hit_at(pid, SITES[site]).expect("bp trap");
                    }
                }
                Transition::HitWatch {
                    thread,
                    slot,
                    mutate,
                } if self.is_active(thread) => {
                    let pid = self.harness.threads[thread];
                    let dr7 = self.harness.trace().registers_of(pid)[7];
                    if let Some(bit) = self.watch_slot_bit(WATCHES[slot], dr7) {
                        if mutate {
                            self.mem_seq += 1;
                            self.harness.store(WATCHES[slot], self.mem_seq);
                        }
                        self.harness.watch_trap(pid, bit).expect("watch trap");
                    }
                }
                Transition::FinishStep {
                    thread,
                    watch,
                    mutate,
                } if self.is_active(thread) => self.finish_step(thread, watch, mutate),
                Transition::Signal { thread, quiet } if self.is_active(thread) => {
                    let pid = self.harness.threads[thread];
                    let sig = if quiet {
                        Signal::SIGALRM
                    } else {
                        Signal::LINUX_SIGUSR1
                    };
                    deliver(&mut self.harness, pid, sig);
                }
                Transition::SettleStop(thread) => {
                    let pid = self.harness.threads[thread];
                    let pending = self.harness.inferior().threads.get(&pid).is_some_and(|th| {
                        th.debugger_stop_pending && th.state == NativeThreadState::StopRequested
                    });
                    if pending {
                        self.harness.trace().set_siginfo(
                            pid,
                            crate::target::events::SI_TKILL,
                            Some(i32::try_from(std::process::id()).expect("pid fits")),
                        );
                        self.harness
                            .controller
                            .process_wait(WaitEvent::Stopped(pid, Signal::LINUX_SIGSTOP))
                            .expect("debugger stop");
                    }
                }
                Transition::Retrap(thread) if self.is_active(thread) => {
                    let pid = self.harness.threads[thread];
                    if let Some(addr) = self
                        .harness
                        .inferior()
                        .threads
                        .get(&pid)
                        .filter(|th| th.trap.owed().is_none())
                        .and_then(|th| th.retrap)
                    {
                        self.harness.hit_at(pid, addr.get()).expect("retrap");
                    }
                }
                Transition::ExitWorker(thread)
                    if !self.is_stopped()
                        && self.state_of(thread).is_some()
                        && self.harness.inferior().threads.len() > 1 =>
                {
                    let pid = self.harness.threads[thread];
                    self.harness
                        .controller
                        .process_wait(WaitEvent::Exited(pid, 0))
                        .expect("worker exit");
                }
                _ => {}
            }
        }

        fn check_invariants(&mut self, t: Transition) {
            let actions = self.harness.trace().take_actions();
            assert!(
                !actions
                    .iter()
                    .any(|a| matches!(a, Action::Kill { .. } | Action::Detach { .. })),
                "unexpected kill/detach after {t:?}: {actions:?}"
            );
            let inf = self
                .harness
                .controller
                .session
                .inferior()
                .expect("inferior alive");
            let repairing: Vec<_> = inf
                .threads
                .iter()
                .filter_map(|(&pid, th)| match th.trap {
                    AtTrap::Repairing { at } => Some((pid, at)),
                    _ => None,
                })
                .collect();
            assert!(repairing.len() <= 1, "multiple repairs after {t:?}");

            for (&addr, site) in &inf.traps.breakpoints {
                let base = addr.get() & !7;
                let shift = (addr.get() & 7) * 8;
                let byte = (self
                    .harness
                    .trace()
                    .read_word(inf.main_thread, base)
                    .expect("read")
                    >> shift)
                    & 0xff;
                let saved = u64::from(site.saved.bytes[0]);
                match site.trap {
                    Trap::Installed => assert_eq!(byte, u64::from(BREAKPOINT_OPCODE)),
                    Trap::Lifted(Lift::Repair) => {
                        assert_eq!(byte, saved);
                        let (rep_pid, rep_addr) = repairing[0];
                        assert_eq!(rep_addr, addr);
                        assert!(inf.threads.iter().all(|(&p, th)| p == rep_pid
                            || matches!(
                                th.state,
                                NativeThreadState::Stopped | NativeThreadState::Exiting
                            )));
                    }
                    Trap::Lifted(_) => assert_eq!(byte, saved),
                }
            }
            for &(_, rep_addr) in &repairing {
                assert!(
                    inf.traps
                        .breakpoints
                        .get(&rep_addr)
                        .is_some_and(|s| s.trap == Trap::Lifted(Lift::Repair))
                );
            }
            if inf.run.stop().is_some() {
                assert!(inf.threads.values().all(|th| matches!(
                    th.state,
                    NativeThreadState::Stopped | NativeThreadState::Exiting
                )));
            }
            let watch_gen = inf.traps.watch.generation;
            for th in inf.threads.values() {
                if th.state == NativeThreadState::Running {
                    assert_eq!(th.armed, Some(watch_gen));
                }
            }
            for bp in &self.harness.controller.traps.breakpoints {
                let prev = self.hit_counts.entry(bp.id).or_insert(0);
                assert!(bp.hit_count >= *prev);
                *prev = bp.hit_count;
            }
        }
    }

    impl StateMachineTest for Sut {
        type SystemUnderTest = Self;
        type Reference = Model;

        fn init_test(_: &Model) -> Self {
            Self::new()
        }

        fn apply(mut state: Self, _: &Model, transition: Transition) -> Self {
            state.sync_ids();
            state.apply_control(transition);
            state.apply_target_event(transition);
            state.check_invariants(transition);
            state
        }
    }

    prop_state_machine! {
        #![proptest_config(ProptestConfig {
            cases: 128,
            ..ProptestConfig::default()
        })]

        #[test]
        fn trap_watch_step_state_machine_preserves_invariants(sequential 1..32 => Sut);
    }
}

#[test]
fn repairing_worker_exit_reinstalls_lifted_breakpoint_and_resumes_siblings() {
    let site = VirtualAddress::new(HIT_SITE);
    let mut h = hit_harness(3, "==1");
    let [t0, t1, t2] = h.threads[..] else {
        unreachable!();
    };
    h.hit(t2).expect("hit");
    h.trace().set_siginfo(
        t0,
        crate::target::events::SI_TKILL,
        Some(i32::try_from(std::process::id()).expect("pid fits")),
    );
    h.trace().set_siginfo(
        t1,
        crate::target::events::SI_TKILL,
        Some(i32::try_from(std::process::id()).expect("pid fits")),
    );
    h.controller
        .process_wait(WaitEvent::Stopped(t0, Signal::LINUX_SIGSTOP))
        .expect("t0 stop");
    h.controller
        .process_wait(WaitEvent::Stopped(t1, Signal::LINUX_SIGSTOP))
        .expect("t1 stop");
    assert!(h.inferior().run.stop().is_some());

    // Resume lifts the breakpoint to single-step t2 while t0 and t1 stay stopped.
    h.resume().expect("resume");
    assert_eq!(
        h.inferior().traps.breakpoints[&site].trap,
        Trap::Lifted(Lift::Repair)
    );

    // If t2 exits mid-repair, the lifted breakpoint must be reinstalled and siblings resumed.
    h.controller
        .process_wait(WaitEvent::Exited(t2, 0))
        .expect("t2 exit");
    assert_eq!(h.inferior().traps.breakpoints[&site].trap, Trap::Installed);
    assert_eq!(h.inferior().threads[&t0].state, NativeThreadState::Running);
    assert_eq!(h.inferior().threads[&t1].state, NativeThreadState::Running);
}

#[test]
fn declined_hit_barrier_and_signal_interrupted_step_sequence() {
    let site = VirtualAddress::new(HIT_SITE);

    // Declined hit waits for every sibling to stop before lifting and stepping, then stops on hit 2.
    let mut h = hit_harness(3, "==2");
    let [t0, t1, t2] = h.threads[..] else {
        unreachable!();
    };
    h.hit(t0).expect("declined hit");
    let actions = h.trace().take_actions();
    assert!(
        actions.contains(&Action::RequestStop(t1)) && actions.contains(&Action::RequestStop(t2))
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::RemoveSite(_) | Action::Step(_)))
    );
    h.settle_requested_stops();
    assert!(
        h.trace()
            .take_actions()
            .ends_with(&[Action::RemoveSite(site), Action::Step(t0)])
    );
    h.finish_step(t0).expect("repair step");
    assert!(h.trace().take_actions().ends_with(&[
        Action::ReinstallSite(site),
        Action::cont(t0),
        Action::cont(t1),
        Action::cont(t2),
    ]));
    assert_eq!((h.published_stops(), h.hit_count()), (0, 1));
    h.hit(t1).expect("stopping hit");
    h.settle_requested_stops();
    assert_eq!(h.public_reason(), Some(site_hit(2)));

    // Quiet SIGCHLD interrupting a user step at a breakpoint site repairs and finishes the step.
    let mut h = hit_harness(1, "==2");
    let pid = h.threads[0];
    h.inferior().run.execution_mut().expect("exec").kind =
        step_execution(pid, StepKind::Instruction, StepStart::default());
    h.thread(pid).expected = ExpectedStop::UserStep {
        kind: StepKind::Instruction,
    };
    h.trace().set_pc(pid, HIT_SITE);
    deliver(&mut h, pid, Signal::LINUX_SIGCHLD);
    assert_eq!(
        h.trace().take_actions().last(),
        Some(&Action::cont_sig(pid, Signal::LINUX_SIGCHLD))
    );
    h.hit(pid).expect("guard trap");
    assert_eq!(
        h.trace().take_actions(),
        [
            Action::set_pc(pid, HIT_SITE),
            Action::RemoveSite(site),
            Action::Step(pid)
        ]
    );
    h.finish_step(pid).expect("repair step");
    assert_eq!(
        h.public_reason(),
        Some(StopReason::Step {
            kind: StepKind::Instruction
        })
    );
    assert_eq!(h.hit_count(), 1);
}

struct FixedCfaUnwindInfo;

impl UnwindInfo for FixedCfaUnwindInfo {
    fn cfa(
        &self,
        _: ImageAddress,
        _: &RegisterFile,
        _: &mut dyn MemoryReader,
    ) -> std::result::Result<VirtualAddress, UnwindTermination> {
        Ok(VirtualAddress::new(0x7000))
    }

    fn unwind(
        &self,
        _: ImageAddress,
        _: &RegisterFile,
        _: &mut dyn MemoryReader,
    ) -> std::result::Result<crate::unwind::UnwindStep, UnwindTermination> {
        Err(UnwindTermination::Complete)
    }
}

fn install_plan_step(
    h: &mut WatchHarness,
    owner: Pid,
    kind: StepKind,
    site: VirtualAddress,
    start: StepStart,
) {
    let unwind: Arc<dyn UnwindInfo> = Arc::new(FixedCfaUnwindInfo);
    h.controller.modules.main.unwind = Arc::clone(&unwind);
    if let Some(m) = h
        .controller
        .modules
        .loaded
        .get_mut(&h.controller.modules.main.id)
    {
        m.unwind = unwind;
    }
    h.start_continue();
    let ctrl = &mut h.controller;
    let inf = ctrl.session.inferior_mut().expect("inferior");
    let exec_id = inf.run.execution().expect("exec").id;
    ctrl.ptrace
        .install_breakpoint(
            owner,
            &mut inf.traps.breakpoints,
            site,
            BreakpointOwner::Plan(exec_id),
        )
        .expect("plan site");
    inf.traps.plan_sites.insert(exec_id, BTreeSet::from([site]));
    inf.run.execution_mut().expect("exec").kind = step_execution(owner, kind, start);
    h.published();
    h.trace().take_actions();
}

#[test]
fn stepping_plan_shared_other_thread_and_escape_sites() {
    let site = VirtualAddress::new(HIT_SITE);

    // 1. Sibling hitting a step plan's site is stepped over while the stepping thread stops.
    let mut h = watch_harness(2);
    let [stepping, other] = h.threads[..] else {
        unreachable!()
    };
    install_plan_step(
        &mut h,
        stepping,
        StepKind::OverSource,
        site,
        StepStart {
            plan_addresses: BTreeSet::from([site]),
            ..StepStart::default()
        },
    );
    h.hit_at(other, HIT_SITE).expect("plan trap");
    assert_eq!(
        h.trace().take_actions(),
        [
            Action::set_pc(other, HIT_SITE),
            Action::RequestStop(stepping)
        ]
    );
    h.settle_requested_stops();
    assert_eq!(
        h.trace().take_actions(),
        [Action::RemoveSite(site), Action::Step(other)]
    );
    h.finish_step(other).expect("repair");
    assert_eq!(
        h.trace().take_actions(),
        [
            Action::ReinstallSite(site),
            Action::cont(stepping),
            Action::cont(other)
        ]
    );
    assert_eq!(h.published_stops(), 0);

    // 2. Shared user+plan site where user BP is removed while running still finishes step at site.
    let mut h = watch_harness(2);
    let stepping = h.threads[0];
    let bp = h.add_breakpoint(HIT_SITE);
    install_plan_step(
        &mut h,
        stepping,
        StepKind::Advance,
        site,
        StepStart {
            plan_addresses: BTreeSet::from([site]),
            targets: BTreeSet::from([site]),
            ..StepStart::default()
        },
    );
    let mut edited = h.edit(|reply| Edit::RemoveBreakpoint { id: bp.id, reply });
    h.hit_at(stepping, HIT_SITE).expect("shared trap");
    h.settle_requested_stops();
    edited.try_recv().expect("reply").expect("edited");
    assert_eq!(
        h.stopped(),
        Some((
            debug_thread_id(stepping),
            StopReason::Step {
                kind: StepKind::Advance
            }
        ))
    );
    assert!(!h.trace().take_actions().contains(&Action::Step(stepping)));
    assert!(h.inferior().traps.breakpoints.is_empty());

    // 3. Stepping thread hitting an escape site during a sibling barrier clears traps and steps.
    let esc = VirtualAddress::new(0x30);
    let mut h = watch_harness(2);
    let [leader, sibling] = h.threads[..] else {
        unreachable!()
    };
    install_plan_step(
        &mut h,
        leader,
        StepKind::IntoSource,
        esc,
        StepStart {
            escape: BTreeSet::from([esc]),
            ..StepStart::default()
        },
    );
    h.hit_at(sibling, esc.get()).expect("sibling hit");
    assert!(h.inferior().run.barrier().is_some());
    h.trace().take_actions();
    h.hit_at(leader, esc.get()).expect("leader escape");
    assert!(!h.inferior().traps.breakpoints.contains_key(&esc));
    assert_eq!(
        h.trace().take_actions(),
        [
            Action::set_pc(leader, esc.get()),
            Action::RemoveSite(esc),
            Action::Step(leader),
            Action::cont(sibling)
        ]
    );
}

#[test]
fn watchpoint_arm_failure_and_read_error_regressions() {
    // 1. Thread that fails arming during an internal stop stops visibly without kill/detach.
    let mut h = watch_harness(2);
    let second = h.threads[1];
    let _kept = h.add(0x9000, 8).expect("arm");
    let removed = h.add(0xa000, 8).expect("arm");
    h.start_continue();
    h.published();
    h.thread(second).armed = None;
    h.trace().refuse(second, 0, Errno::ENOSPC);
    h.trace().take_actions();
    let mut reply = h.edit(|reply| Edit::RemoveWatchpoint {
        id: removed.id,
        reply,
    });
    h.settle_requested_stops();
    reply.try_recv().expect("reply").expect("removed");
    assert!(
        !h.trace()
            .take_actions()
            .iter()
            .any(|a| matches!(a, Action::Kill { .. } | Action::Detach { .. }))
    );
    assert!(h.published().iter().any(|e| matches!(
        e,
        DebuggerEvent::InferiorStopped {
            thread_id,
            reason: StopReason::WatchpointArmFailed { .. },
            ..
        } if *thread_id == debug_thread_id(second)
    )));

    // 2. Failed memory read of watched bytes errors rather than reporting a false change.
    let mut h = watch_harness(2);
    let [first, second] = h.threads[..] else {
        unreachable!()
    };
    let is_eperm = |e: &Error| matches!(e, Error::Backend(e) if matches!(e.downcast_ref::<TargetError>(), Some(TargetError::System(Errno::EPERM))));
    h.store(0x1_9000, 7);
    h.trace().vanished.borrow_mut().insert(first);
    let wp = h
        .add_watching(0x1_9000, 8, WatchAccess::Change)
        .expect("fallback sibling");
    h.trace().vanished.borrow_mut().clear();
    assert_eq!(
        h.inferior().traps.watch.watchpoints[&wp.id].observed,
        Some(word(7))
    );
    h.trace().read_failure.replace(Some(Errno::EPERM));
    let before = h.trace().registers_of(first);
    assert!(is_eperm(
        &h.add_watching(0x1_a000, 8, WatchAccess::Change)
            .expect_err("unread baseline")
    ));
    assert_eq!(h.trace().registers_of(first), before);
    assert!(is_eperm(&h.resume().expect_err("unread baseline")));
    h.start_continue();
    h.published();
    assert!(is_eperm(
        &h.watch_trap(second, 0b1).expect_err("unread store")
    ));
    assert_eq!(h.published(), []);
}

#[test]
fn runtime_writes_cas_and_hidden_breakpoint_byte() {
    let mut h = watch_harness(2);
    let pid = h.inferior().memory_thread();
    let w = |address: u64, expected: &[u8], bytes: &[u8]| crate::runtime_model::RuntimeWrite {
        address: VirtualAddress::new(address),
        expected: expected.to_vec(),
        bytes: bytes.to_vec(),
    };
    h.store(0x6000, 0x0807_0605_0403_0201);
    h.store(0x6008, 0x1817_1615_1413_1211);
    h.add_breakpoint(HIT_SITE);
    h.trace().take_actions();

    assert!(
        crate::control::writes::write_for_runtime(
            &mut h.controller,
            &[
                w(0x6000, &[1, 2], &[0xaa, 0xbb]),
                w(0x6008, &[0x99], &[0xcc])
            ]
        )
        .is_err_and(|r| r.contains("0x6008") && r.contains("no longer holds"))
    );
    assert!(
        !h.trace()
            .take_actions()
            .iter()
            .any(|a| matches!(a, Action::WriteWord { .. }))
    );

    crate::control::writes::write_for_runtime(
        &mut h.controller,
        &[
            w(0x6000, &[1, 2], &[0xaa, 0xbb]),
            w(0x6009, &[0x12], &[0xcc]),
        ],
    )
    .expect("writes applied");
    let actions = h.trace().take_actions();
    assert!(actions.contains(&Action::write_word(pid, 0x6000, 0x0807_0605_0403_bbaa)));
    assert!(actions.contains(&Action::write_word(pid, 0x6008, 0x1817_1615_1413_cc11)));

    let orig = h.inferior().traps.breakpoints[&VirtualAddress::new(HIT_SITE)]
        .saved
        .first_byte();
    crate::control::writes::write_for_runtime(&mut h.controller, &[w(HIT_SITE, &[orig], &[0x55])])
        .expect("hidden byte updated");
    assert_eq!(
        h.inferior().traps.breakpoints[&VirtualAddress::new(HIT_SITE)]
            .saved
            .first_byte(),
        0x55
    );

    h.start_continue();
    assert!(
        crate::control::writes::write_for_runtime(&mut h.controller, &[w(0x6000, &[0xaa], &[1])])
            .is_err()
    );
}

#[test]
fn thread_exit_pause_and_followed_fork_edge_cases() {
    use NativeThreadState::{Exiting, Starting, Stopped};

    // 1. Thread exiting before its EVENT_CLONE announcement never becomes live.
    let mut h = watch_harness(2);
    let [leader, sibling] = h.threads[..] else {
        unreachable!()
    };
    let tgid = h.inferior().tgid;
    h.start_continue();
    h.trace().take_actions();
    let ghost = Pid::new(5009);
    h.event(ghost, crate::target::events::EVENT_EXIT)
        .expect("exit event");
    h.controller
        .process_wait(WaitEvent::Exited(ghost, 0))
        .expect("exit");
    *h.trace().clone.borrow_mut() = Some((ghost, Pid::new(tgid.get())));
    h.event(leader, crate::target::events::EVENT_CLONE)
        .expect("late clone");
    assert!(!h.inferior().threads.contains_key(&ghost));
    assert_eq!(
        h.trace().take_actions(),
        [Action::cont(ghost), Action::cont(leader)]
    );
    h.trace().vanished.borrow_mut().insert(sibling);
    h.event(sibling, crate::target::events::EVENT_EXIT)
        .expect("sibling exit");
    h.published();
    h.controller
        .process_wait(WaitEvent::Exited(leader, 0))
        .expect("leader exit");
    assert!(h.controller.session.inferior().is_none());

    // 2. Stepping thread exiting while an edit drops the other stop reason reports ThreadExited.
    let mut h = watch_harness(2);
    let [other, stepping] = h.threads[..] else {
        unreachable!()
    };
    let bp = h.add_breakpoint(HIT_SITE);
    h.start_continue();
    h.inferior().run.execution_mut().expect("exec").kind = step_execution(
        stepping,
        StepKind::OverSource,
        StepStart {
            activation: Some(StackView::thread(stepping).activation(VirtualAddress::new(0x7000))),
            ..StepStart::default()
        },
    );
    let mut removed = h.edit(|reply| Edit::RemoveBreakpoint { id: bp.id, reply });
    h.hit_at(other, HIT_SITE).expect("bp");
    h.controller
        .process_wait(WaitEvent::Exited(stepping, 0))
        .expect("step exit");
    removed.try_recv().expect("reply").expect("removed");
    assert_eq!(
        h.public_reason(),
        Some(StopReason::ThreadExited {
            thread_id: debug_thread_id(stepping),
            status: ExitStatus::Code(0),
        })
    );
    assert!(!h.trace().took("kill"));

    // 3. Pause waits only for threads that will report.
    for (leader_st, worker_st) in [(Exiting, Stopped), (Exiting, Starting), (Stopped, Exiting)] {
        let mut h = watch_harness(2);
        let [leader, worker] = h.threads[..] else {
            unreachable!()
        };
        h.start_continue();
        h.thread(leader).state = leader_st;
        h.thread(worker).state = worker_st;
        if leader_st == Exiting {
            h.trace().killed.borrow_mut().insert(leader);
        }
        crate::control::run_control::begin_pause(&mut h.controller, ProcessId::new(leader.get()))
            .expect("pause");
        let presenter = match worker_st {
            Stopped => worker,
            Starting => {
                assert_eq!(h.public_reason(), None);
                h.trace()
                    .set_siginfo(worker, crate::target::events::SI_USER, Some(0));
                h.controller
                    .process_wait(WaitEvent::Stopped(worker, Signal::LINUX_SIGSTOP))
                    .expect("start");
                worker
            }
            _ => {
                assert_eq!(h.public_reason(), None);
                h.controller
                    .process_wait(WaitEvent::Exited(worker, 0))
                    .expect("exit");
                leader
            }
        };
        assert_eq!(
            h.stopped(),
            Some((debug_thread_id(presenter), StopReason::Pause))
        );
    }
}

#[test]
fn followed_fork_child_handover_and_parent_exit() {
    for child_first in [false, true] {
        let mut h = hit_harness(1, ">=1");
        let (parent, child) = (h.threads[0], Pid::new(6000));
        let following = Arc::new(crate::control::follow::Following::new(
            crate::control::follow::Policy {
                policy: crate::FollowPolicy::default(),
                launched: None,
            },
            None,
        ));
        crate::control::follow::join_group(
            &mut h.controller,
            crate::control::follow::Membership {
                following: Arc::clone(&following),
                root: true,
                parent: None,
                settings_taken: 0,
            },
        );
        h.trace().clone.replace(Some((child, child)));
        let fork =
            WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, crate::target::events::EVENT_FORK);
        let stop = WaitEvent::Stopped(child, Signal::LINUX_SIGSTOP);
        for ev in if child_first {
            [stop, fork]
        } else {
            [fork, stop]
        } {
            assert!(h.controller.handle_wait(ev));
        }
        let child_actions: Vec<_> = h
            .trace()
            .take_actions()
            .into_iter()
            .filter(|a| a.pid() == Some(child))
            .collect();
        assert_eq!(child_actions, [Action::write_word(child, HIT_SITE, 0x90)]);
        assert_eq!(
            following.take_forks(),
            [(
                ProcessId::new(child.get()),
                ProcessId::new(parent.get()),
                false
            )]
        );
        if !child_first {
            h.trace().traced_children.borrow_mut().push(child);
            for ev in [
                WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, crate::target::events::EVENT_EXIT),
                WaitEvent::Exited(parent, 0),
            ] {
                h.controller.handle_wait(ev);
            }
            assert!(
                !h.trace()
                    .take_actions()
                    .iter()
                    .any(|a| a.pid() == Some(child))
            );
            assert!(h.controller.session.inferior().is_none());
        }
    }
}

#[derive(Debug)]
struct RetryingStackRuntime(ImageAddress);

impl crate::runtime_model::RuntimeModel for RetryingStackRuntime {
    fn stack_switching(&self) -> Option<&dyn crate::runtime_model::StackSwitchingRuntime> {
        Some(self)
    }
}

impl crate::runtime_model::StackSwitchingRuntime for RetryingStackRuntime {
    fn thread_stacks(
        &self,
        _: &dyn crate::runtime_model::RuntimeStop,
        _: DebugThreadId,
    ) -> std::result::Result<Vec<(std::ops::Range<u64>, crate::StackSegment)>, Arc<str>> {
        Ok(Vec::new())
    }
    fn cross(
        &self,
        _: &dyn crate::runtime_model::RuntimeStop,
        _: DebugThreadId,
        _: &RegisterFile,
        _: bool,
    ) -> std::result::Result<crate::runtime_model::Crossing, Arc<str>> {
        Ok(crate::runtime_model::Crossing::Stay)
    }
    fn stack_mover(&self) -> Option<ImageAddress> {
        None
    }
    fn moving_task(
        &self,
        _: &dyn crate::runtime_model::RuntimeStop,
        _: &RegisterFile,
    ) -> std::result::Result<u64, Arc<str>> {
        Err("unused".into())
    }
    fn task_stack(
        &self,
        _: &dyn crate::runtime_model::RuntimeStop,
        _: crate::runtime_model::TaskRef,
    ) -> std::result::Result<Option<std::ops::Range<u64>>, Arc<str>> {
        Ok(None)
    }
    fn call_out(
        &self,
        _: ImageAddress,
        _: &RegisterFile,
    ) -> Option<std::result::Result<VirtualAddress, Arc<str>>> {
        None
    }
    fn retries_prologue(&self, entry: ImageAddress) -> bool {
        entry == self.0
    }
}

fn morestack_image(
    target: crate::TargetDescription,
    callee_entry: u64,
    morestack: u64,
) -> Arc<ModuleImage> {
    let func = |id, name: &str, role| crate::FunctionInfo {
        id: crate::FunctionId::new(id),
        name: name.into(),
        linkage_name: None,
        declaration: None,
        language: crate::SourceLanguage::Go,
        role,
        enclosing: None,
        coroutine: None,
        generics: Arc::from([]),
        main_subprogram: false,
    };
    Arc::new(ModuleImage::new(
        PathBuf::from("/test/go-morestack"),
        target,
        AddressRange {
            start: ImageAddress::new(0x1000),
            end: ImageAddress::new(0x4000),
        },
        crate::model::ModuleMetadata {
            functions: vec![
                func(0, "main.fresh", crate::CodeRole::Ordinary),
                func(1, "runtime.morestack_noctxt", crate::CodeRole::StackSwitch),
            ],
            code_instances: vec![
                crate::CodeInstanceInfo {
                    id: CodeInstanceId::new(0),
                    function: crate::FunctionId::new(0),
                    parent: None,
                    kind: CodeInstanceKind::OutOfLine,
                    ranges: Arc::from([AddressRange {
                        start: ImageAddress::new(0x2000),
                        end: ImageAddress::new(0x2040),
                    }]),
                    breakpoint_entry: Some(crate::BreakpointEntry {
                        address: ImageAddress::new(callee_entry),
                        provenance: crate::EntryProvenance::Explicit,
                    }),
                },
                crate::CodeInstanceInfo {
                    id: CodeInstanceId::new(1),
                    function: crate::FunctionId::new(1),
                    parent: None,
                    kind: CodeInstanceKind::OutOfLine,
                    ranges: Arc::from([AddressRange {
                        start: ImageAddress::new(morestack),
                        end: ImageAddress::new(0x3020),
                    }]),
                    breakpoint_entry: None,
                },
            ],
            ..crate::model::ModuleMetadata::default()
        },
    ))
}

#[test]
fn escaping_a_prologue_stack_check_lands_at_the_callees_entry() {
    let mut h = watch_harness(1);
    let leader = h.threads[0];
    let (callee_entry, morestack_ret, morestack, stack) = (0x2010_u64, 0x2038, 0x3000, 0x7000);
    let image = morestack_image(h.controller.ptrace.target(), callee_entry, morestack);
    let main_id = h.controller.modules.main.id;
    let image_id = image.id();
    let unwind: Arc<dyn UnwindInfo> = Arc::new(FixedCfaUnwindInfo);
    h.controller.modules.main.image = Arc::clone(&image);
    h.controller.modules.main.unwind = Arc::clone(&unwind);
    if let Some(loaded) = h.controller.modules.loaded.get_mut(&main_id) {
        loaded.image = Arc::clone(&image);
        loaded.unwind = unwind;
    }
    h.inferior().loaded_module.image = image_id;
    h.controller.runtimes.models.borrow_mut().insert(
        image_id,
        vec![Ok(Arc::new(RetryingStackRuntime(ImageAddress::new(
            morestack,
        ))))],
    );
    h.store(stack, morestack_ret);
    h.store(callee_entry, 0x90);
    h.store(morestack_ret, 0x90);
    h.trace().set_pc(leader, morestack);
    h.trace().stack_pointers.borrow_mut().insert(leader, stack);
    let inf = h.inferior();
    inf.run = RunPhase::running(ActiveExecution {
        id: ExecutionId::new(2),
        kind: step_execution(leader, StepKind::IntoSource, StepStart::default()),
        scope: ResumeScope::Process(process_id(inf.tgid)),
        resume_threads: BTreeSet::from([leader]),
    });
    let th = h.thread(leader);
    th.state = NativeThreadState::Running;
    th.expected = ExpectedStop::UserStep {
        kind: StepKind::IntoSource,
    };
    h.trace().take_actions();

    h.finish_step(leader).expect("morestack escape");
    assert_eq!(
        h.trace().take_actions(),
        [
            Action::InstallSite(VirtualAddress::new(callee_entry)),
            Action::cont(leader)
        ]
    );
    assert!(
        !h.inferior()
            .traps
            .breakpoints
            .contains_key(&VirtualAddress::new(morestack_ret))
    );
}

#[test]
fn glibc_signal_trampoline_expressions_find_the_kernels_saved_registers() {
    use crate::unwind::x86_64::{SIGCONTEXT_REGISTERS, UCONTEXT_MCONTEXT};

    struct Saved(BTreeMap<u64, u64>);
    impl MemoryReader for Saved {
        fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
            self.0.get(&address.get()).copied()
        }
    }

    let Some(libraries) = std::env::var_os("GLIBC_LIBRARIES") else {
        assert_ne!(
            crate::backend::HOST_OS,
            crate::TargetOs::Linux,
            "the flake names glibc"
        );
        return;
    };
    let debug = crate::debug_info::load_module(
        &std::path::Path::new(&libraries).join("libc.so.6"),
        crate::ModuleImageId::new(1),
        &crate::debug_info::DebugFileSearch::default(),
    )
    .expect("load libc");
    let trampoline = debug
        .image
        .symbols_named("__restore_rt")
        .next()
        .expect("trampoline")
        .address();
    let stack = 0x7fff_0000_u64;
    let expected: Vec<_> = SIGCONTEXT_REGISTERS
        .iter()
        .enumerate()
        .map(|(slot, &register)| (register, 0x1000 + slot as u64 * 0x11))
        .collect();
    let mut memory = Saved(
        expected
            .iter()
            .enumerate()
            .map(|(slot, &(_, value))| (stack + UCONTEXT_MCONTEXT + 8 * slot as u64, value))
            .collect(),
    );
    let registers = RegisterFile::new([
        (crate::unwind::STACK_POINTER, stack),
        (crate::unwind::PROGRAM_COUNTER, trampoline.get()),
    ]);
    let step = debug
        .unwind
        .unwind(trampoline, &registers, &mut memory)
        .expect("unwind trampoline");
    assert!(step.signal_frame);
    for (register, value) in expected {
        assert_eq!(step.registers.get(register), Some(value), "reg {register}");
    }
}
