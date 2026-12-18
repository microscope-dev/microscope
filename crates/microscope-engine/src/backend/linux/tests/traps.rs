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

#[test]
fn declined_hits_lift_the_trap_only_once_every_sibling_stopped() {
    let mut harness = hit_harness(3, "==2");
    let [first, second, third] = harness.threads[..] else {
        panic!("three threads");
    };

    harness.hit(first).expect("declined hit");
    let actions = harness.trace().take_actions();
    assert!(
        actions.contains(&format!("request_stop {second}")),
        "{actions:?}"
    );
    assert!(
        actions.contains(&format!("request_stop {third}")),
        "{actions:?}"
    );
    assert!(
        !actions
            .iter()
            .any(|action| action.starts_with("remove_site") || action.starts_with("step")),
        "the trap was lifted while siblings ran: {actions:?}"
    );

    harness.settle_requested_stops();
    let actions = harness.trace().take_actions();
    let repair = [
        format!("remove_site {HIT_SITE:#x}"),
        format!("step {first}"),
    ];
    assert!(actions.ends_with(&repair), "{actions:?}");

    harness.finish_step(first).expect("repair step");
    let actions = harness.trace().take_actions();
    let resumed = [
        format!("reinstall_site {HIT_SITE:#x}"),
        format!("continue {first} None"),
        format!("continue {second} None"),
        format!("continue {third} None"),
    ];
    assert!(actions.ends_with(&resumed), "{actions:?}");
    assert_eq!(harness.published_stops(), 0);
    assert_eq!(harness.public_reason(), None);
    assert_eq!(harness.hit_count(), 1);

    harness.hit(second).expect("stopping hit");
    harness.settle_requested_stops();
    assert_eq!(harness.public_reason(), Some(site_hit(2)));
    assert_eq!(harness.published_stops(), 1);
}

#[test]
fn a_visible_stop_during_an_internal_stop_wins_and_the_declined_hit_counts_once() {
    let mut harness = hit_harness(2, "==5");
    let [first, second] = harness.threads[..] else {
        panic!("two threads");
    };

    harness.hit(first).expect("declined hit");

    harness.trace().set_siginfo(second, 0, Some(1));
    harness
        .controller
        .process_wait(WaitEvent::Stopped(second, Signal::SIGUSR1))
        .expect("signal stop");
    assert!(matches!(
        harness.public_reason(),
        Some(StopReason::Exception(exception)) if exception.code == Signal::SIGUSR1.code()
    ));
    let declined = harness.thread(first);
    assert_eq!(declined.reason, None);
    assert_eq!(
        declined.trap,
        AtTrap::MustStepOver {
            at: VirtualAddress::new(HIT_SITE)
        }
    );
    harness.trace().take_actions();

    harness.resume().expect("resume");
    let actions = harness.trace().take_actions();
    assert!(
        actions.ends_with(&[
            format!("remove_site {HIT_SITE:#x}"),
            format!("step {first}")
        ]),
        "{actions:?}"
    );
    harness.finish_step(first).expect("repair step");
    let actions = harness.trace().take_actions();
    assert!(
        actions.ends_with(&[
            format!("reinstall_site {HIT_SITE:#x}"),
            format!("continue {first} None"),
            format!("continue {second} Some(SIGUSR1)"),
        ]),
        "{actions:?}"
    );
    assert_eq!(harness.hit_count(), 1);
}

#[test]
fn a_breakpoint_replaced_where_a_paused_repair_stands_is_stepped_over() {
    let mut harness = hit_harness(1, "==2");
    let pid = harness.threads[0];
    harness.hit(pid).expect("declined hit");
    super::super::run_control::begin_pause(&mut harness.controller, process_id(pid))
        .expect("pause");

    harness.settle_requested_stops();
    assert_eq!(harness.public_reason(), Some(StopReason::Pause));

    harness
        .edit(|reply| Edit::RemoveBreakpoint {
            id: BreakpointId::new(1),
            reply,
        })
        .try_recv()
        .expect("reply")
        .expect("removed");
    harness.add_breakpoint(HIT_SITE);
    harness.trace().take_actions();

    harness.resume().expect("resume");
    assert_eq!(
        harness.trace().take_actions(),
        [format!("remove_site {HIT_SITE:#x}"), format!("step {pid}")]
    );
}

#[test]
fn a_breakpoint_hit_where_a_signal_interrupted_a_step_is_stepped_over() {
    let mut harness = hit_harness(1, "==2");
    let pid = harness.threads[0];
    let inferior = harness.inferior();
    inferior.run.execution_mut().expect("execution").kind =
        step_execution(pid, StepKind::Instruction, StepStart::default());
    inferior.thread_mut(pid).expect("thread").expected = ExpectedStop::UserStep {
        kind: StepKind::Instruction,
    };

    harness.trace().set_pc(pid, HIT_SITE);
    let child_exited = Signal::new(libc::SIGCHLD).expect("SIGCHLD");
    deliver(&mut harness, pid, child_exited);
    assert_eq!(
        harness.trace().take_actions().last(),
        Some(&format!("continue {pid} Some({child_exited:?})"))
    );

    harness.hit(pid).expect("the trap at the guard");
    assert_eq!(harness.hit_count(), 1);
    assert_eq!(
        harness.trace().take_actions(),
        [
            format!("set_registers {pid} rip={HIT_SITE:#x}"),
            format!("remove_site {HIT_SITE:#x}"),
            format!("step {pid}"),
        ]
    );
    harness.finish_step(pid).expect("repair step");
    assert_eq!(
        harness.public_reason(),
        Some(StopReason::Step {
            kind: StepKind::Instruction
        })
    );
    assert_eq!(harness.hit_count(), 1);
}

#[test]
fn a_hit_on_a_breakpoint_removed_while_running_is_dropped() {
    let mut harness = watch_harness(2);
    let breakpoint = harness.add_breakpoint(0x40);
    harness.start_continue();
    harness.trace().take_actions();
    harness.published();

    let mut removed = harness.edit(|reply| Edit::RemoveBreakpoint {
        id: breakpoint.id,
        reply,
    });

    harness
        .hit_at(Pid::from_raw(5000), 0x40)
        .expect("breakpoint trap");
    harness.settle_requested_stops();

    let removed = removed.try_recv().expect("reply").expect("removed");
    assert_eq!((removed.id, removed.hit_count), (breakpoint.id, 1));
    let actions = harness.trace().take_actions();
    assert_eq!(
        &actions[actions.len() - 3..],
        [
            "remove_site 0x40",
            "continue 5000 None",
            "continue 5001 None"
        ],
        "the thread resumes the restored instruction without a repair: {actions:?}"
    );
    assert!(
        !harness
            .published()
            .iter()
            .any(|event| matches!(event, DebuggerEvent::InferiorStopped { .. })),
        "a removed breakpoint's hit is never published"
    );
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(inferior.traps.breakpoints.is_empty());
    assert!(
        inferior
            .threads
            .values()
            .all(|thread| thread.trap.owed().is_none() && thread.reason.is_none())
    );
}

#[test]
fn another_thread_at_a_stepping_plans_site_is_stepped_over_while_the_others_are_stopped() {
    let mut harness = watch_harness(2);
    let (stepping, other) = (harness.threads[0], harness.threads[1]);
    harness.start_continue();
    {
        let inferior = harness.inferior();
        let active = inferior.run.execution_mut().expect("execution");
        active.kind = step_execution(
            stepping,
            StepKind::OverSource,
            StepStart {
                plan_addresses: BTreeSet::from([VirtualAddress::new(0x40)]),
                ..StepStart::default()
            },
        );
        let execution = active.id;
        let owner = BreakpointOwner::Plan(execution);
        inferior
            .traps
            .plan_sites
            .insert(execution, BTreeSet::from([VirtualAddress::new(0x40)]));
        inferior.traps.breakpoints.insert(
            VirtualAddress::new(0x40),
            BreakpointSite {
                saved: crate::arch::SavedTrap::from_byte(0x90),
                trap: Trap::Installed,
                owners: BTreeSet::from([owner]),
            },
        );
    }

    harness.published();
    harness.trace().take_actions();

    harness.hit_at(other, 0x40).expect("plan site trap");
    assert_eq!(
        harness.trace().take_actions(),
        ["set_registers 5001 rip=0x40", "request_stop 5000"],
        "the stepping thread stops before the site is lifted"
    );
    harness.settle_requested_stops();
    assert_eq!(
        harness.trace().take_actions(),
        ["remove_site 0x40", "step 5001"]
    );
    harness
        .trap(other, libc::TRAP_TRACE, debug_registers::STATUS_IDLE)
        .expect("repair step");

    assert_eq!(
        harness.trace().take_actions(),
        [
            "reinstall_site 0x40",
            "continue 5000 None",
            "continue 5001 None"
        ]
    );
    assert!(
        !harness
            .published()
            .iter()
            .any(|event| matches!(event, DebuggerEvent::InferiorStopped { .. })),
        "the stepping plan's site is never reported for another thread"
    );
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(inferior.run.barrier().is_none() && !inferior.repair_under_way());
    assert_eq!(
        inferior.run.execution().map(|active| active.id),
        Some(ExecutionId::new(2))
    );
}

#[test]
fn a_step_ends_at_its_site_where_a_breakpoint_removed_while_running_was_hit() {
    const SITE: u64 = 0x40;
    let mut harness = watch_harness(2);
    let stepping = harness.threads[0];
    let breakpoint = harness.add_breakpoint(SITE);
    harness.start_continue();
    {
        let inferior = harness.inferior();
        let active = inferior.run.execution_mut().expect("execution");
        let execution = active.id;
        active.kind = step_execution(
            stepping,
            StepKind::Advance,
            StepStart {
                plan_addresses: BTreeSet::from([VirtualAddress::new(SITE)]),
                targets: BTreeSet::from([VirtualAddress::new(SITE)]),
                ..StepStart::default()
            },
        );
        inferior
            .traps
            .plan_sites
            .insert(execution, BTreeSet::from([VirtualAddress::new(SITE)]));
        inferior
            .traps
            .breakpoints
            .get_mut(&VirtualAddress::new(SITE))
            .expect("the breakpoint's site")
            .owners
            .insert(BreakpointOwner::Plan(execution));
    }

    harness.published();
    harness.trace().take_actions();
    let mut edited = harness.edit(|reply| Edit::RemoveBreakpoint {
        id: breakpoint.id,
        reply,
    });

    harness.hit_at(stepping, SITE).expect("shared site trap");
    harness.settle_requested_stops();

    edited.try_recv().expect("reply").expect("edited");
    assert_eq!(
        harness.stopped(),
        Some((
            debug_thread_id(stepping),
            StopReason::Step {
                kind: StepKind::Advance
            }
        )),
        "the step ends at its own site"
    );
    let actions = harness.trace().take_actions();
    assert!(
        !actions.contains(&format!("step {stepping}")),
        "the step stops before the instruction its site covers: {actions:?}"
    );
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(inferior.traps.breakpoints.is_empty(), "every trap is gone");
}

#[derive(Debug, Default)]
pub(in crate::backend::linux) struct ScriptedRuntime {
    pub(in crate::backend::linux) agent: Option<Arc<dyn crate::runtime_model::RuntimeAgent>>,
    pub(super) internal: Vec<crate::runtime_model::HookPlace>,
    pub(super) events: std::sync::Mutex<
        std::collections::VecDeque<std::result::Result<crate::runtime_model::HookEvent, Arc<str>>>,
    >,
    pub(super) inspector_hook: Option<ImageAddress>,
    pub(in crate::backend::linux) inspector_endpoint: std::sync::Mutex<Option<ScriptedEndpoint>>,
}

type ScriptedEndpoint = std::result::Result<(std::net::SocketAddr, Arc<str>), Arc<str>>;

impl ScriptedRuntime {
    pub(in crate::backend::linux) fn inspected(hook: ImageAddress) -> Self {
        Self {
            inspector_hook: Some(hook),
            ..Self::default()
        }
    }

    pub(super) fn reports(
        &self,
        event: std::result::Result<crate::runtime_model::HookEvent, Arc<str>>,
    ) {
        self.events.lock().expect("the script").push_back(event);
    }
}

impl crate::runtime_model::RuntimeModel for ScriptedRuntime {
    fn agent(&self) -> Option<&dyn crate::runtime_model::RuntimeAgent> {
        self.agent.is_some().then_some(self)
    }

    fn interpreted_runtime(&self) -> Option<&dyn crate::runtime_model::InterpretedRuntime> {
        Some(self)
    }

    fn native_inspector(&self) -> Option<&dyn crate::runtime_model::NativeInspectorRuntime> {
        self.inspector_hook.is_some().then_some(self)
    }
}

impl crate::runtime_model::RuntimeAgent for ScriptedRuntime {
    fn library(&self) -> Vec<u8> {
        self.agent.as_deref().expect("scripted agent").library()
    }

    fn control_symbol(&self) -> &'static str {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .control_symbol()
    }

    fn entries(&self) -> &[ImageAddress] {
        self.agent.as_deref().expect("scripted agent").entries()
    }

    fn eligible_thread(
        &self,
        stop: &dyn crate::runtime_model::RuntimeStop,
        preferred: Option<crate::ThreadId>,
        arming: &crate::runtime_model::Arming<'_>,
    ) -> std::result::Result<crate::ThreadId, crate::runtime_model::AgentFailure> {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .eligible_thread(stop, preferred, arming)
    }

    fn script(
        &self,
        stop: &dyn crate::runtime_model::RuntimeStop,
        library: &str,
        generation: u64,
        process: crate::runtime_model::TargetProcessId,
        arming: &crate::runtime_model::Arming<'_>,
    ) -> std::result::Result<String, Arc<str>> {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .script(stop, library, generation, process, arming)
    }

    fn inject(
        &self,
        stop: &dyn crate::runtime_model::RuntimeStop,
        script: &str,
        thread: crate::ThreadId,
        arming: &crate::runtime_model::Arming<'_>,
    ) -> std::result::Result<
        crate::runtime_model::PreparedAgentRequest,
        crate::runtime_model::AgentFailure,
    > {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .inject(stop, script, thread, arming)
    }

    fn command(
        &self,
        stop: &dyn crate::runtime_model::RuntimeStop,
        control: VirtualAddress,
        previous: u64,
        generation: u64,
        arming: &crate::runtime_model::Arming<'_>,
    ) -> std::result::Result<Vec<crate::runtime_model::RuntimeWrite>, Arc<str>> {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .command(stop, control, previous, generation, arming)
    }

    fn process_scope_required(&self) -> bool {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .process_scope_required()
    }

    fn assignments_refused(&self) -> Option<&'static str> {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .assignments_refused()
    }

    fn wanted(&self, arming: &crate::runtime_model::Arming<'_>) -> bool {
        self.agent
            .as_deref()
            .expect("scripted agent")
            .wanted(arming)
    }

    fn internal_hooks(&self) -> &[crate::runtime_model::HookPlace] {
        &self.internal
    }

    fn hook_event(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _hook: crate::runtime_model::HookPlace,
        _registers: &RegisterFile,
    ) -> std::result::Result<crate::runtime_model::HookEvent, Arc<str>> {
        self.events
            .lock()
            .expect("the script")
            .pop_front()
            .unwrap_or_else(|| Err("the script reports no more hits".into()))
    }
}

impl crate::runtime_model::NativeInspectorRuntime for ScriptedRuntime {
    fn inspector_hook(&self) -> Option<ImageAddress> {
        self.inspector_hook
    }

    fn inspector_target(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _caller: VirtualAddress,
        _delegate: VirtualAddress,
    ) -> std::result::Result<Option<Arc<str>>, Arc<str>> {
        Ok(self.inspector_hook.map(|_| Arc::from("0f2b5c1e-uuid")))
    }

    fn inspector_endpoint(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
    ) -> std::result::Result<Option<(std::net::SocketAddr, Arc<str>)>, Arc<str>> {
        self.inspector_endpoint
            .lock()
            .expect("the script")
            .clone()
            .transpose()
    }

    fn inspector_agent(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
    ) -> std::result::Result<Option<(VirtualAddress, Arc<str>)>, Arc<str>> {
        Ok(self
            .inspector_hook
            .map(|_| (VirtualAddress::new(0x7000), Arc::from("0f2b5c1e-uuid"))))
    }

    fn inspector_message_received(&self) -> Option<ImageAddress> {
        self.inspector_hook.map(|_| ImageAddress::new(0x60))
    }

    fn inspector_received_matches(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _message: VirtualAddress,
        _expected: &[u8],
    ) -> std::result::Result<bool, Arc<str>> {
        Ok(true)
    }
}

impl crate::runtime_model::InterpretedRuntime for ScriptedRuntime {
    fn interpreted_language(&self) -> crate::SourceLanguage {
        crate::SourceLanguage::Python
    }

    fn resolve_breakpoint(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        spec: &BreakpointSpec,
    ) -> Option<std::result::Result<Vec<crate::ManagedPlace>, Arc<str>>> {
        let BreakpointSpec::Source { path, line } = spec else {
            return None;
        };

        let name = path.to_str()?;

        if name == "refused.scripted" {
            return Some(Err("the script refuses the file".into()));
        }

        name.ends_with(".scripted").then(|| {
            Ok(vec![crate::ManagedPlace::Line {
                path: name.into(),
                line: u32::try_from(line.get()).expect("a small line"),
            }])
        })
    }

    fn interpreted_locals(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _frame: crate::runtime_model::InterpretedFrameRef,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<Vec<crate::runtime_model::InterpretedLocal>, Arc<str>> {
        Err("the script interprets no frames".into())
    }

    fn interpreted_children(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _target: (crate::runtime_model::InterpretedHandle, &[u64]),
        _range: std::ops::Range<u64>,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<Vec<crate::runtime_model::InterpretedChild>, Arc<str>> {
        Err("the script interprets no objects".into())
    }

    fn interpreted_name(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _frame: crate::runtime_model::InterpretedFrameRef,
        _name: &str,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        Option<crate::runtime_model::InterpretedName>,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_variable(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _frame: crate::runtime_model::InterpretedFrameRef,
        _slot: u32,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        crate::runtime_model::InterpretedHandle,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_watch(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _frame: crate::runtime_model::InterpretedFrameRef,
        _slot: u32,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        crate::runtime_model::InterpretedWatch,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_frame_runs(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _thread: crate::ThreadId,
        _frame: VirtualAddress,
        _code: VirtualAddress,
        _watched: VirtualAddress,
    ) -> std::result::Result<bool, Arc<str>> {
        Err("the script interprets no frames".into())
    }

    fn interpreted_watched(
        &self,
        _bits: u64,
    ) -> std::result::Result<Option<crate::runtime_model::InterpretedHandle>, Arc<str>> {
        Err("the script interprets no frames".into())
    }

    fn interpreted_step(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _object: crate::runtime_model::InterpretedHandle,
        _taken: crate::runtime_model::InterpretedStep<'_>,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        crate::runtime_model::InterpretedHandle,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_operand(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _object: crate::runtime_model::InterpretedHandle,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        crate::runtime_model::InterpretedOperand,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_length(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _object: crate::runtime_model::InterpretedHandle,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<u64, crate::runtime_model::InterpretedFailure> {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn object_types(&self) -> Option<crate::runtime_model::ObjectTypes> {
        None
    }

    fn interpreted_address(
        &self,
        _handle: crate::runtime_model::InterpretedHandle,
    ) -> Option<VirtualAddress> {
        None
    }

    fn interpreted_handle(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _address: VirtualAddress,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        crate::runtime_model::InterpretedHandle,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_lineage(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _class: crate::runtime_model::InterpretedHandle,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> std::result::Result<
        Vec<microscope_core::TypeIdentity>,
        crate::runtime_model::InterpretedFailure,
    > {
        Err(crate::runtime_model::InterpretedFailure::Refused(
            crate::ExpressionErrorKind::Unsupported,
            "the script interprets no code".into(),
        ))
    }

    fn interpreted_value(
        &self,
        _stop: &dyn crate::runtime_model::RuntimeStop,
        _object: crate::runtime_model::InterpretedHandle,
        _budget: &mut crate::inspection::InspectionBudget,
    ) -> crate::runtime_model::InterpretedSlot {
        crate::runtime_model::InterpretedSlot::Unreadable("the script interprets no objects".into())
    }
}

pub(in crate::backend::linux) struct FlatUnwindInfo;

impl UnwindInfo for FlatUnwindInfo {
    fn cfa(
        &self,
        _address: ImageAddress,
        _registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> std::result::Result<VirtualAddress, UnwindTermination> {
        Ok(VirtualAddress::new(0x1000))
    }

    fn unwind(
        &self,
        _address: ImageAddress,
        _registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> std::result::Result<crate::unwind::UnwindStep, UnwindTermination> {
        Err(UnwindTermination::Complete)
    }
}

pub(in crate::backend::linux) fn scripted_runtime(
    harness: &WatchHarness,
    runtime: ScriptedRuntime,
) -> Arc<ScriptedRuntime> {
    let runtime = Arc::new(runtime);
    let image = Arc::clone(&harness.controller.modules.main.image);
    harness
        .controller
        .runtimes
        .models
        .borrow_mut()
        .insert(image.id(), vec![Ok(Arc::clone(&runtime) as _)]);
    runtime
}

#[test]
fn a_runtimes_writes_are_made_only_to_the_memory_it_read() {
    let mut harness = watch_harness(2);
    let pid = harness.inferior().memory_thread();
    let write = |address: u64, expected: &[u8], bytes: &[u8]| crate::runtime_model::RuntimeWrite {
        address: VirtualAddress::new(address),
        expected: expected.to_vec(),
        bytes: bytes.to_vec(),
    };
    harness.store(0x6000, 0x0807_0605_0403_0201);
    harness.store(0x6008, 0x1817_1615_1413_1211);
    harness.add_breakpoint(0x40);
    harness.trace().take_actions();

    let refused = super::super::writes::write_for_runtime(
        &mut harness.controller,
        &[
            write(0x6000, &[1, 2], &[0xaa, 0xbb]),
            write(0x6008, &[0x99], &[0xcc]),
        ],
    );
    assert!(
        refused
            .as_ref()
            .is_err_and(|reason| reason.contains("0x6008") && reason.contains("no longer holds")),
        "{refused:?}"
    );
    assert!(
        !harness
            .trace()
            .take_actions()
            .iter()
            .any(|action| action.starts_with("write_word")),
        "nothing is written"
    );

    super::super::writes::write_for_runtime(
        &mut harness.controller,
        &[
            write(0x6000, &[1, 2], &[0xaa, 0xbb]),
            write(0x6009, &[0x12], &[0xcc]),
        ],
    )
    .expect("the writes are made");
    let actions = harness.trace().take_actions();

    for expected in [
        format!("write_word {pid} 0x6000 0x80706050403bbaa"),
        format!("write_word {pid} 0x6008 0x181716151413cc11"),
    ] {
        assert!(actions.contains(&expected), "{expected} in {actions:?}");
    }

    let original = harness.inferior().traps.breakpoints[&VirtualAddress::new(0x40)]
        .saved
        .first_byte();
    super::super::writes::write_for_runtime(
        &mut harness.controller,
        &[write(0x40, &[original], &[0x55])],
    )
    .expect("the hidden byte is written");
    assert_eq!(
        harness.inferior().traps.breakpoints[&VirtualAddress::new(0x40)]
            .saved
            .first_byte(),
        0x55
    );

    harness.start_continue();
    assert!(
        super::super::writes::write_for_runtime(
            &mut harness.controller,
            &[write(0x6000, &[0xaa], &[1])]
        )
        .is_err()
    );
}

#[test]
fn a_dropped_watch_hit_during_a_repair_publishes_no_earlier_stop_again() {
    let mut harness = watch_harness(2);
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    let watchpoint = harness.add(0xd000, 8).expect("armed");
    harness.add_breakpoint(HIT_SITE);
    harness.start_continue();
    harness.hit_at(first, HIT_SITE).expect("first hit");
    harness.hit_at(second, HIT_SITE).expect("second hit");
    assert!(matches!(
        harness.stopped(),
        Some((_, StopReason::Breakpoint { .. }))
    ));
    harness.trace().take_actions();

    harness.resume().expect("resume");
    assert_eq!(
        harness.trace().take_actions(),
        [
            format!("remove_site {HIT_SITE:#x}"),
            format!("step {first}")
        ]
    );

    let mut removed = harness.edit(|reply| Edit::RemoveWatchpoint {
        id: watchpoint.id,
        reply,
    });
    harness
        .trap(first, libc::TRAP_TRACE, STEPPED_SLOT_ZERO)
        .expect("repair step");
    harness.settle_requested_stops();
    removed.try_recv().expect("reply").expect("removed");

    let published = harness.published();
    assert!(
        !published
            .iter()
            .any(|event| matches!(event, DebuggerEvent::InferiorStopped { .. })),
        "only the dropped hit could stop: {published:?}"
    );
    let actions = harness.trace().take_actions();
    assert!(
        actions.ends_with(&[
            format!("remove_site {HIT_SITE:#x}"),
            format!("step {second}")
        ]),
        "the second thread steps over the trap next: {actions:?}"
    );
}

#[test]
fn a_thread_an_internal_stop_cannot_arm_stops_visibly() {
    let mut harness = watch_harness(2);
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    let kept = harness.add(0x9000, 8).expect("arm");
    let removed = harness.add(0xa000, 8).expect("arm");
    harness.start_continue();
    harness.published();
    harness.inferior().thread_mut(second).expect("thread").armed = None;
    harness.trace().refuse(second, 0, Errno::ENOSPC);
    harness.trace().take_actions();

    let mut reply = harness.edit(|reply| Edit::RemoveWatchpoint {
        id: removed.id,
        reply,
    });
    harness.settle_requested_stops();
    reply.try_recv().expect("reply").expect("removed");

    let actions = harness.trace().take_actions();
    assert!(
        !actions
            .iter()
            .any(|action| action.starts_with("kill") || action.starts_with("detach")),
        "{actions:?}"
    );
    assert!(
        harness.published().iter().any(|event| matches!(
            event,
            DebuggerEvent::InferiorStopped {
                thread_id,
                reason: StopReason::WatchpointArmFailed { .. },
                ..
            } if *thread_id == debug_thread_id(second)
        )),
        "the thread that can't be armed is stopped visibly"
    );
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(
        inferior
            .threads
            .values()
            .all(|thread| thread.state == NativeThreadState::Stopped)
    );
    let _ = (first, kept);
}

fn word(value: u64) -> Arc<[u8]> {
    Arc::from(value.to_le_bytes())
}

const STEPPED_SLOT_ZERO: u64 = debug_registers::STATUS_IDLE | 1 << 14 | 0b1;

#[test]
fn a_store_that_changes_nothing_resumes_only_its_own_thread() {
    let mut harness = watch_harness(2);
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    harness.store(0x1_3000, 7);
    let watchpoint = harness
        .add_watching(0x1_3000, 8, WatchAccess::Change)
        .expect("arm");

    assert_eq!(harness.trace().registers_of(first)[7], 0x90001);
    harness.start_continue();
    harness.published();
    harness.trace().take_actions();

    harness.watch_trap(first, 0b1).expect("unchanged store");
    let actions = harness.trace().take_actions();
    assert_eq!(
        actions.last(),
        Some(&format!("continue {first} None")),
        "{actions:?}"
    );
    assert!(
        !actions
            .iter()
            .any(|action| action.starts_with("request_stop")),
        "no sibling stops for a store that changed nothing: {actions:?}"
    );
    assert_eq!(harness.published(), []);
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(inferior.run.barrier().is_none());
    assert!(inferior.threads.values().all(|thread| {
        thread.state == NativeThreadState::Running && thread.watch_hits.is_empty()
    }));

    harness.store(0x1_3000, 9);
    harness.watch_trap(second, 0b1).expect("changing store");
    harness.settle_requested_stops();
    assert_eq!(
        harness.public_reason(),
        Some(StopReason::Watchpoint {
            hits: Arc::from([WatchpointHit {
                watchpoint: watchpoint.id,
                thread: debug_thread_id(second),
                hit_count: 1,
                previous: Some(word(7)),
                current: Some(word(9)),
                previous_value: None,
                current_value: None,
            }]),
        })
    );
}

#[test]
fn an_unchanged_store_while_stepping_over_a_breakpoint_finishes_the_repair_and_runs_on() {
    for (code, status) in [
        (libc::TRAP_TRACE, STEPPED_SLOT_ZERO),
        (TRAP_HARDWARE_BREAKPOINT, debug_registers::STATUS_IDLE | 0b1),
    ] {
        let mut harness = repairing_harness();
        let [repairing, waiting] = harness.threads[..] else {
            unreachable!("two threads");
        };

        harness.store(0x1_6000, 7);
        harness.thread(repairing).state = NativeThreadState::Stopped;
        harness
            .add_watching(0x1_6000, 8, WatchAccess::Change)
            .expect("arm");
        harness.thread(repairing).state = NativeThreadState::Running;
        harness.trace().take_actions();
        harness.published();

        harness.trap(repairing, code, status).expect("repair step");
        let actions = harness.trace().take_actions();
        assert!(
            actions.ends_with(&[
                "reinstall_site 0x40".to_owned(),
                format!("continue {repairing} None"),
                format!("continue {waiting} None"),
            ]),
            "{code}: {actions:?}"
        );
        assert_eq!(harness.published(), []);
        let inferior = harness.controller.session.inferior().expect("inferior");
        assert!(!inferior.repair_under_way());
        assert_eq!(inferior.threads[&repairing].trap, AtTrap::Clear);
    }
}

#[test]
fn a_failed_read_of_watched_bytes_is_an_error_rather_than_a_change() {
    let mut harness = watch_harness(2);
    let [first, second] = harness.threads[..] else {
        unreachable!("two threads");
    };

    let is_eperm = |error: &Error| {
        matches!(
            error,
            Error::Backend(error)
                if matches!(error.downcast_ref::<LinuxError>(), Some(LinuxError::System(Errno::EPERM)))
        )
    };

    harness.store(0x1_9000, 7);

    harness.trace().vanished.borrow_mut().insert(first);
    let watchpoint = harness
        .add_watching(0x1_9000, 8, WatchAccess::Change)
        .expect("arm");
    harness.trace().vanished.borrow_mut().clear();
    assert_eq!(
        harness
            .controller
            .session
            .inferior()
            .expect("inferior")
            .traps
            .watch
            .watchpoints[&watchpoint.id]
            .observed,
        Some(word(7))
    );

    harness.trace().read_failure.replace(Some(Errno::EPERM));
    let registers = harness.trace().registers_of(first);
    let error = harness
        .add_watching(0x1_a000, 8, WatchAccess::Change)
        .expect_err("unread baseline");
    assert!(is_eperm(&error), "{error:?}");
    assert_eq!(harness.trace().registers_of(first), registers);

    let error = harness.resume().expect_err("unread baseline");
    assert!(is_eperm(&error), "{error:?}");

    harness.start_continue();
    harness.published();
    let error = harness.watch_trap(second, 0b1).expect_err("unread store");
    assert!(is_eperm(&error), "{error:?}");
    assert_eq!(harness.published(), []);
}

fn repairing_harness() -> WatchHarness {
    repairing_harness_of(0)
}

fn repairing_harness_of(repairing: usize) -> WatchHarness {
    let mut harness = watch_harness(2);
    harness.add_breakpoint(0x40);
    harness.start_continue();
    let (repairing, waiting) = (harness.threads[repairing], harness.threads[1 - repairing]);
    let site = VirtualAddress::new(0x40);
    let inferior = harness.inferior();
    inferior
        .traps
        .breakpoints
        .get_mut(&site)
        .expect("site")
        .trap = Trap::Lifted(Lift::Repair);
    inferior.thread_mut(repairing).expect("thread").trap = AtTrap::Repairing { at: site };

    inferior.thread_mut(waiting).expect("thread").state = NativeThreadState::Stopped;
    harness.trace().take_actions();
    harness.published();
    harness
}

#[test]
fn an_exiting_thread_is_not_stepped_over_its_breakpoint() {
    let mut harness = repairing_harness_of(0);
    let (finished, exiting) = (harness.threads[0], harness.threads[1]);
    let inferior = harness.inferior();
    let thread = inferior.thread_mut(exiting).expect("thread");
    thread.trap = AtTrap::MustStepOver {
        at: VirtualAddress::new(0x40),
    };
    thread.state = NativeThreadState::Exiting;
    harness.trace().killed.borrow_mut().insert(exiting);
    harness.trace().take_actions();

    harness
        .trap(finished, libc::TRAP_TRACE, debug_registers::STATUS_IDLE)
        .expect("the first repair finishes");
    let actions = harness.trace().take_actions();
    assert!(
        !actions
            .iter()
            .any(|action| action == &format!("step {exiting}")),
        "{actions:?}"
    );
    assert!(
        actions.contains(&"reinstall_site 0x40".to_owned()),
        "{actions:?}"
    );
}

fn deliver(harness: &mut WatchHarness, pid: Pid, signal: Signal) {
    harness.trace().set_siginfo(pid, libc::SI_USER, Some(1));
    harness
        .controller
        .process_wait(WaitEvent::Stopped(pid, signal))
        .expect("signal stop");
}

#[test]
fn a_quiet_signal_during_a_repair_runs_its_handler_before_the_repair() {
    let mut harness = repairing_harness();
    let (repairing, waiting) = (harness.threads[0], harness.threads[1]);
    let alarm = Signal::new(libc::SIGALRM).expect("SIGALRM");

    deliver(&mut harness, repairing, alarm);

    assert_eq!(
        harness.trace().take_actions(),
        [
            "reinstall_site 0x40".to_owned(),
            format!("continue {repairing} Some({alarm:?})"),
        ]
    );
    assert_eq!(
        harness.thread(repairing).retrap,
        Some(VirtualAddress::new(0x40))
    );
    assert_eq!(harness.thread(waiting).state, NativeThreadState::Stopped);

    harness.hit_at(repairing, 0x40).expect("re-trap");
    assert_eq!(
        harness.trace().take_actions(),
        [
            format!("set_registers {repairing} rip=0x40"),
            "remove_site 0x40".to_owned(),
            format!("step {repairing}"),
        ]
    );
    harness
        .trap(repairing, libc::TRAP_TRACE, debug_registers::STATUS_IDLE)
        .expect("repair step");
    assert_eq!(
        harness.trace().take_actions(),
        [
            "reinstall_site 0x40".to_owned(),
            format!("continue {repairing} None"),
            format!("continue {waiting} None"),
        ]
    );
    assert!(
        !harness
            .published()
            .iter()
            .any(|event| matches!(event, DebuggerEvent::InferiorStopped { .. }))
    );
}

#[test]
fn threads_ending_before_their_announcement_never_become_live() {
    let mut harness = watch_harness(2);
    let (leader, sibling) = (harness.threads[0], harness.threads[1]);
    let tgid = harness
        .controller
        .session
        .inferior()
        .expect("inferior")
        .tgid;
    harness.start_continue();
    harness.trace().take_actions();
    let unannounced = Pid::from_raw(5009);

    harness
        .event(unannounced, libc::PTRACE_EVENT_EXIT)
        .expect("an unannounced thread's exit event");
    harness
        .controller
        .process_wait(WaitEvent::Exited(unannounced, 0))
        .expect("an unannounced thread's exit");
    *harness.trace().clone.borrow_mut() = Some((unannounced, tgid));
    harness
        .event(leader, libc::PTRACE_EVENT_CLONE)
        .expect("the late announcement");
    assert!(
        !harness
            .controller
            .session
            .inferior()
            .expect("inferior")
            .threads
            .contains_key(&unannounced),
        "an ended thread became live"
    );
    assert_eq!(
        harness.trace().take_actions(),
        [
            format!("continue {unannounced} None"),
            format!("continue {leader} None"),
        ]
    );

    harness.trace().vanished.borrow_mut().insert(sibling);
    harness
        .event(sibling, libc::PTRACE_EVENT_EXIT)
        .expect("a released exit event");

    harness.published();
    harness
        .controller
        .process_wait(WaitEvent::Exited(leader, 0))
        .expect("the leader's exit");
    assert!(harness.controller.session.inferior().is_none());
    assert!(harness.published().iter().any(|event| matches!(
        event,
        DebuggerEvent::InferiorExited {
            status: ExitStatus::Code(0),
            ..
        }
    )));
}

#[test]
fn a_step_whose_thread_exits_while_an_edit_drops_the_other_reason_ends_in_its_exit() {
    let mut harness = watch_harness(2);
    let (other, stepping) = (harness.threads[0], harness.threads[1]);
    let breakpoint = harness.add_breakpoint(0x40);
    harness.start_continue();
    let inferior = harness.inferior();
    inferior.run.execution_mut().expect("an execution").kind = step_execution(
        stepping,
        StepKind::OverSource,
        StepStart {
            activation: Some(StackView::thread(stepping).activation(VirtualAddress::new(0x7000))),
            ..StepStart::default()
        },
    );
    harness.published();

    let mut removed = harness.edit(|reply| Edit::RemoveBreakpoint {
        id: breakpoint.id,
        reply,
    });
    harness.hit_at(other, 0x40).expect("breakpoint trap");
    harness
        .controller
        .process_wait(WaitEvent::Exited(stepping, 0))
        .expect("the stepping thread's exit is handled");
    removed.try_recv().expect("reply").expect("removed");

    assert_eq!(
        harness.public_reason(),
        Some(StopReason::ThreadExited {
            thread_id: debug_thread_id(stepping),
            status: ExitStatus::Code(0),
        })
    );
    assert!(
        !harness.trace().took("kill"),
        "the program must not be killed"
    );
}

#[test]
fn an_interrupt_refused_with_eio_means_gone_only_for_a_thread_that_exited() {
    let mut exited = std::process::Command::new("true")
        .spawn()
        .expect("spawn a process");
    let pid = Pid::from_raw(i32::try_from(exited.id()).expect("pid fits i32"));
    let stat = format!("/proc/{pid}/stat");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);

    while !std::fs::read_to_string(&stat).is_ok_and(|stat| {
        stat.rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().next())
            == Some("Z")
    }) {
        assert!(std::time::Instant::now() < deadline, "{pid} did not exit");
        thread::yield_now();
    }

    let gone = interrupt_outcome(pid, Err(Errno::EIO));
    exited.wait().expect("reap the process");
    assert!(!gone.expect("an exited thread is gone"));

    assert!(interrupt_outcome(nix::unistd::gettid(), Err(Errno::EIO)).is_err());
}

#[test]
fn a_trap_reported_after_its_site_was_removed_runs_on() {
    let mut harness = watch_harness(2);
    let [first, _] = harness.threads[..] else {
        panic!("two threads");
    };

    harness.start_continue();
    harness.inferior().traps.former_sites.insert(
        VirtualAddress::new(HIT_SITE),
        crate::arch::SavedTrap::from_byte(0x90),
    );
    harness.trace().take_actions();

    harness.hit(first).expect("late trap");
    let actions = harness.trace().take_actions();
    assert_eq!(
        actions,
        [
            format!("set_registers {first} rip={HIT_SITE:#x}"),
            format!("continue {first} None"),
        ],
        "{actions:?}"
    );
    assert_eq!(harness.published_stops(), 0);
}

#[test]
fn a_pause_waits_only_for_threads_that_will_report() {
    use NativeThreadState::{Exiting, Starting, Stopped};
    for (leader_state, worker_state) in
        [(Exiting, Stopped), (Exiting, Starting), (Stopped, Exiting)]
    {
        let mut harness = watch_harness(2);
        let [leader, worker] = harness.threads[..] else {
            panic!("two threads");
        };

        harness.start_continue();
        harness.thread(leader).state = leader_state;
        harness.thread(worker).state = worker_state;

        if leader_state == Exiting {
            harness.trace().killed.borrow_mut().insert(leader);
        }

        super::super::run_control::begin_pause(&mut harness.controller, process_id(leader))
            .expect("the pause is accepted");
        let presenting = match worker_state {
            Stopped => worker,
            Starting => {
                assert_eq!(harness.public_reason(), None);
                harness.trace().set_siginfo(worker, libc::SI_USER, Some(0));
                harness
                    .controller
                    .process_wait(WaitEvent::Stopped(worker, Signal::SIGSTOP))
                    .expect("the worker's first stop");
                worker
            }
            _ => {
                assert_eq!(harness.public_reason(), None);
                harness
                    .controller
                    .process_wait(WaitEvent::Exited(worker, 0))
                    .expect("the worker exits");
                leader
            }
        };

        assert_eq!(
            harness.stopped(),
            Some((debug_thread_id(presenting), StopReason::Pause)),
            "{leader_state:?} {worker_state:?}"
        );
    }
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

    let libraries = std::env::var_os("GLIBC_LIBRARIES").expect("the flake names glibc");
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
        .expect("glibc's signal trampoline")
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
        .expect("glibc's CFI unwinds its trampoline");
    assert!(
        step.signal_frame,
        "the trampoline's CIE marks a signal frame"
    );

    for (register, value) in expected {
        assert_eq!(
            step.registers.get(register),
            Some(value),
            "DWARF register {register}"
        );
    }
}

impl WatchHarness {
    fn follow_forks(&mut self, child: Pid) -> Arc<super::super::follow::Following> {
        let following = Arc::new(super::super::follow::Following::new(
            super::super::follow::Policy {
                policy: crate::FollowPolicy::default(),
                launched: None,
            },
        ));
        super::super::follow::join_group(
            &mut self.controller,
            super::super::follow::Membership {
                following: Arc::clone(&following),
                root: true,
                parent: None,
                settings_taken: 0,
            },
        );
        self.trace().clone.replace(Some((child, child)));
        following
    }
}

#[test]
fn a_followed_fork_child_is_scrubbed_and_handed_over_still_traced_whichever_stop_comes_first() {
    for child_first in [false, true] {
        let mut harness = hit_harness(1, ">=1");
        let parent = harness.threads[0];
        let child = Pid::from_raw(6000);
        let following = harness.follow_forks(child);
        let fork = WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, libc::PTRACE_EVENT_FORK);
        let first_stop = WaitEvent::Stopped(child, Signal::SIGSTOP);
        let order = if child_first {
            [first_stop, fork]
        } else {
            [fork, first_stop]
        };

        for status in order {
            assert!(harness.controller.handle_wait(status));
        }

        let actions = harness.trace().take_actions();
        let touched = actions
            .iter()
            .filter(|action| action.contains(&child.to_string()))
            .collect::<Vec<_>>();
        assert_eq!(
            touched,
            [&format!("write_word {child} {HIT_SITE:#x} 0x90")],
            "child first: {child_first}: {actions:?}"
        );
        assert_eq!(following.take_forks(), [(child, parent, false)]);
        assert_eq!(harness.thread(parent).state, NativeThreadState::Running);
    }
}

#[test]
fn a_handed_over_child_is_not_taken_for_a_lost_one_as_its_parent_exits() {
    let mut harness = hit_harness(1, ">=1");
    let parent = harness.threads[0];
    let child = Pid::from_raw(6000);
    let following = harness.follow_forks(child);
    for status in [
        WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, libc::PTRACE_EVENT_FORK),
        WaitEvent::Stopped(child, Signal::SIGSTOP),
    ] {
        assert!(harness.controller.handle_wait(status));
    }
    assert_eq!(following.take_forks().len(), 1);
    harness.trace().take_actions();

    harness.trace().traced_children.borrow_mut().push(child);
    for status in [
        WaitEvent::PtraceEvent(parent, Signal::SIGTRAP, libc::PTRACE_EVENT_EXIT),
        WaitEvent::Exited(parent, 0),
    ] {
        harness.controller.handle_wait(status);
    }

    let actions = harness.trace().take_actions();
    assert!(
        !actions
            .iter()
            .any(|action| action.contains(&child.to_string())),
        "{actions:?}"
    );
    assert!(harness.controller.session.inferior().is_none());
    assert!(!matches!(
        harness.controller.session,
        Session::Draining { .. }
    ));
}

struct FixedCfaUnwindInfo;

impl UnwindInfo for FixedCfaUnwindInfo {
    fn cfa(
        &self,
        _address: ImageAddress,
        _registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> std::result::Result<VirtualAddress, UnwindTermination> {
        Ok(VirtualAddress::new(0x7000))
    }

    fn unwind(
        &self,
        _address: ImageAddress,
        _registers: &RegisterFile,
        _memory: &mut dyn MemoryReader,
    ) -> std::result::Result<crate::unwind::UnwindStep, UnwindTermination> {
        Err(UnwindTermination::Complete)
    }
}

fn escape_step_harness(sites: &[u64]) -> WatchHarness {
    let mut harness = watch_harness(2);
    let leader = harness.threads[0];
    let sibling = harness.threads[1];
    let execution = ExecutionId::new(2);
    let escape = sites
        .iter()
        .copied()
        .map(VirtualAddress::new)
        .collect::<BTreeSet<_>>();

    let controller = &mut harness.controller;
    let unwind: Arc<dyn UnwindInfo> = Arc::new(FixedCfaUnwindInfo);
    controller.modules.main.unwind = Arc::clone(&unwind);
    if let Some(main) = controller
        .modules
        .loaded
        .get_mut(&controller.modules.main.id)
    {
        main.unwind = unwind;
    }
    let inferior = controller.session.inferior_mut().expect("inferior");
    for &site in &escape {
        controller
            .ptrace
            .install_breakpoint(
                leader,
                &mut inferior.traps.breakpoints,
                site,
                BreakpointOwner::Plan(execution),
            )
            .expect("escape site");
    }
    inferior.traps.plan_sites.insert(execution, escape.clone());
    inferior.run = RunPhase::running(ActiveExecution {
        id: execution,
        kind: step_execution(
            leader,
            StepKind::IntoSource,
            StepStart {
                escape,
                ..StepStart::default()
            },
        ),
        scope: ResumeScope::Process(process_id(inferior.tgid)),
        resume_threads: BTreeSet::from([leader, sibling]),
    });

    for pid in [leader, sibling] {
        let thread = harness.thread(pid);
        thread.state = NativeThreadState::Running;
        thread.reason = None;
    }

    harness.trace().take_actions();
    harness
}

#[test]
fn reaching_an_escape_site_during_a_sibling_barrier_clears_traps_and_resumes_stepping() {
    let site = 0x30;
    let mut harness = escape_step_harness(&[site]);
    let leader = harness.threads[0];
    let sibling = harness.threads[1];

    harness.hit_at(sibling, site).expect("sibling hit");
    assert!(
        harness
            .controller
            .session
            .inferior()
            .expect("inferior")
            .run
            .barrier()
            .is_some(),
        "sibling hit starts a repair barrier"
    );
    harness.trace().take_actions();

    harness
        .hit_at(leader, site)
        .expect("stepping thread hits escape site during barrier");

    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(
        !inferior
            .traps
            .breakpoints
            .contains_key(&VirtualAddress::new(site)),
        "the escape site stayed installed after the stepping thread reached it"
    );
    assert!(inferior.run.barrier().is_none());
    assert_eq!(harness.thread(leader).trap, AtTrap::Clear);
    assert_eq!(harness.thread(sibling).trap, AtTrap::Clear);
    assert_eq!(harness.thread(leader).state, NativeThreadState::Running);
    assert_eq!(harness.thread(sibling).state, NativeThreadState::Running);

    assert_eq!(
        harness.trace().take_actions(),
        [
            format!("set_registers {leader} rip={site:#x}"),
            format!("remove_site {site:#x}"),
            format!("step {leader}"),
            format!("continue {sibling} None"),
        ]
    );
}
