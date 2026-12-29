use super::*;
use crate::ExitStatus;
use crate::runtime_model::TargetProcessId;
use crate::target::fake::{ScriptedRuntime, WatchHarness, watch_harness};
use std::sync::Mutex;

fn awaiting_with(timer: Timer) -> Installation {
    let mut installation = Installation::new();
    installation.next = 6;
    installation.publish(5, None);
    let State::Awaiting(request) = &mut installation.state else {
        unreachable!("just published")
    };
    request.timer = timer;
    installation
}

fn awaiting() -> Installation {
    awaiting_with(Timer::Unread)
}

fn source(ticket: Arc<dyn AgentRequestTicket>, thread: crate::ThreadId) -> State {
    State::Awaiting(Request {
        source: Some(Source {
            ticket,
            thread,
            bootstrap: None,
        }),
        timer: Timer::Unread,
    })
}

const fn command() -> State {
    State::Awaiting(Request {
        source: None,
        timer: Timer::Unread,
    })
}

#[test]
fn acknowledgement_deadlines_do_not_count_time_at_a_public_stop() {
    let now = Instant::now();
    let mut installation = awaiting();
    installation.start_deadline(now);
    assert_eq!(installation.deadline(), Some(now + ACK_TIMEOUT));
    installation.start_deadline(now + Duration::from_secs(1));
    assert_eq!(installation.deadline(), Some(now + ACK_TIMEOUT));
    installation.pause_deadline(now + Duration::from_secs(1));
    assert_eq!(installation.deadline(), None);
    let later = now + Duration::from_secs(3600);
    installation.start_deadline(later);
    assert_eq!(
        installation.deadline(),
        Some(later + ACK_TIMEOUT.saturating_sub(Duration::from_secs(1)))
    );
    let mut installation = awaiting_with(Timer::Expired);
    installation.pause_deadline(later);
    installation.start_deadline(later);
    assert_eq!(
        installation.deadline(),
        None,
        "expired requests cannot restart their timers"
    );
}

#[test]
fn an_expired_agent_deadline_cannot_be_starved_by_queued_requests() {
    let mut harness = watch_harness(1);
    let installation = awaiting_with(Timer::Running(
        Instant::now().checked_sub(Duration::from_secs(1)).unwrap(),
    ));
    let inferior = harness.controller.session.inferior_mut().expect("inferior");
    let pid = inferior.main_thread;
    inferior
        .runtimes
        .agents
        .insert(RuntimeId::new(0), installation);
    harness
        .controller
        .inbox
        .pending
        .borrow_mut()
        .push_back(super::super::ControllerMessage::Wait(
            super::super::WaitEvent::Continued(pid),
        ));

    assert!(matches!(
        harness.controller.next_message(false),
        Some(super::super::ControllerMessage::AgentTimeout)
    ));
}

#[test]
fn the_alarm_wakes_a_waiting_controller_at_the_deadline() {
    let mut harness = watch_harness(1);
    let started = Instant::now();
    let deadline = started + Duration::from_millis(20);
    let inferior = harness.controller.session.inferior_mut().expect("inferior");
    let pid = inferior.main_thread;
    inferior
        .runtimes
        .agents
        .insert(RuntimeId::new(0), awaiting_with(Timer::Running(deadline)));

    let sender = harness.controller.message_sender.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2)); // sleep-ok: deadline
        let _ = sender.try_send(super::super::ControllerMessage::Wait(
            super::super::WaitEvent::Continued(pid),
        ));
    });

    let woke = harness.controller.next_message(true);
    assert!(
        matches!(woke, Some(super::super::ControllerMessage::AgentTimeout)),
        "the alarm did not wake the controller"
    );
    assert!(Instant::now() >= deadline, "woke before the deadline");

    harness.controller.handle_message(woke.expect("the ring"));
    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(inferior.runtimes.agents[&RuntimeId::new(0)].expired());
    assert_eq!(
        inferior
            .traps
            .managed
            .unarmed
            .get(&RuntimeId::new(0))
            .map(|reason| &**reason),
        Some(TIMED_OUT)
    );
}

#[test]
fn a_stale_alarm_times_nothing_out() {
    let mut harness = watch_harness(1);
    let now = Instant::now();
    let later = awaiting_with(Timer::Running(now + Duration::from_secs(1)));
    let inferior = harness.controller.session.inferior_mut().expect("inferior");
    inferior.runtimes.agents.insert(RuntimeId::new(0), later);
    inferior
        .runtimes
        .agents
        .insert(RuntimeId::new(1), awaiting());
    agent_timeout(&mut harness.controller, now).expect("no timeout");

    let inferior = harness.controller.session.inferior().expect("inferior");
    assert!(
        inferior
            .runtimes
            .agents
            .values()
            .all(|agent| !agent.expired())
    );
    assert!(inferior.traps.managed.unarmed.is_empty());
}

#[derive(Debug)]
struct Files {
    calls: Arc<Mutex<Vec<String>>>,
    fail_exit: bool,
}
impl AgentFiles for Files {
    fn library(&self) -> Result<&str, Arc<str>> {
        Ok("/tmp/test-agent/hook.so")
    }
    fn script(&mut self, generation: u64, _: &str) -> Result<String, Arc<str>> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("script {generation}"));
        Ok("/tmp/test-agent/agent.py".into())
    }
    fn anchor(&mut self, _: crate::ThreadId) -> Result<(), Arc<str>> {
        Ok(())
    }
    fn acknowledge(&mut self, generation: u64) -> Result<(), Arc<str>> {
        self.calls.lock().unwrap().push(format!("ack {generation}"));
        Ok(())
    }
    fn close(&mut self) -> Result<(), Arc<str>> {
        self.calls.lock().unwrap().push("close".into());
        Ok(())
    }
    fn close_after_target_exit(&mut self) -> Result<(), Arc<str>> {
        self.calls.lock().unwrap().push("exit".into());
        if self.fail_exit {
            Err("scripted cleanup failure".into())
        } else {
            Ok(())
        }
    }
}

#[derive(Debug)]
struct Ticket {
    consumed: bool,
}
impl AgentRequestTicket for Ticket {
    fn retire(
        &self,
        _: &dyn crate::runtime_model::RuntimeStop,
        proof: AgentRetirementProof,
    ) -> Result<AgentRetirement, Arc<str>> {
        assert_eq!(proof, AgentRetirementProof::Cancel);
        Ok(if self.consumed {
            AgentRetirement::Unconfirmed
        } else {
            AgentRetirement::Retired(Vec::new())
        })
    }
}

#[test]
fn terminal_exit_retires_unacknowledged_files_and_reports_cleanup_failures_at_shutdown() {
    for fail_exit in [false, true] {
        let mut harness = watch_harness(1);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut installation = awaiting();
        installation.files = Some(Box::new(Files {
            calls: Arc::clone(&calls),
            fail_exit,
        }));
        let inferior = harness.controller.session.inferior_mut().expect("inferior");
        let pid = inferior.main_thread;
        inferior
            .runtimes
            .agents
            .insert(RuntimeId::new(0), installation);
        super::super::lifecycle::handle_terminal(&mut harness.controller, pid, ExitStatus::Code(0))
            .expect("terminal exit");
        assert_eq!(*calls.lock().unwrap(), ["exit"]);
        assert!(harness.controller.session.inferior().is_none());
        let (reply, mut result) = tokio::sync::oneshot::channel();
        super::super::lifecycle::begin_shutdown(&mut harness.controller, Some(reply));
        let outcome = result.try_recv().expect("shutdown completed");
        if fail_exit {
            assert!(
                matches!(outcome, Err(crate::Error::RuntimeAgent(reason)) if reason.contains("cleanup failure"))
            );
        } else {
            assert!(outcome.is_ok());
        }
    }
}

#[test]
fn a_cleanup_failure_reaches_a_shutdown_that_waits_for_fork_children() {
    let mut harness = watch_harness(1);
    let child = crate::ThreadId::new(6000);
    let mut installation = awaiting();
    installation.files = Some(Box::new(Files {
        calls: Arc::new(Mutex::new(Vec::new())),
        fail_exit: true,
    }));
    let inferior = harness.controller.session.inferior_mut().expect("inferior");
    let pid = inferior.main_thread;
    inferior
        .runtimes
        .agents
        .insert(RuntimeId::new(0), installation);
    inferior.tracked.insert(
        child,
        crate::control::Tracked::ForkChild {
            sites: Vec::new(),
            vfork: false,
        },
    );
    super::super::lifecycle::handle_terminal(&mut harness.controller, pid, ExitStatus::Code(0))
        .expect("terminal exit");

    let (reply, mut result) = tokio::sync::oneshot::channel();
    super::super::lifecycle::begin_shutdown(&mut harness.controller, Some(reply));
    assert!(result.try_recv().is_err(), "the child is not released yet");

    assert!(
        !harness
            .controller
            .handle_wait(super::super::WaitEvent::Stopped(
                child,
                super::super::Signal::LINUX_SIGSTOP,
            )),
        "the controller ends with the last child released"
    );
    let outcome = result.try_recv().expect("shutdown completed");
    assert!(
        matches!(&outcome, Err(crate::Error::RuntimeAgent(reason)) if reason.contains("cleanup failure")),
        "{outcome:?}"
    );
}

#[derive(Debug)]
struct UnresumedTicket {
    refuse: bool,
    calls: Arc<Mutex<Vec<String>>>,
}
impl AgentRequestTicket for UnresumedTicket {
    fn retire(
        &self,
        _: &dyn crate::runtime_model::RuntimeStop,
        proof: AgentRetirementProof,
    ) -> Result<AgentRetirement, Arc<str>> {
        assert_eq!(proof, AgentRetirementProof::Unresumed);
        self.calls.lock().unwrap().push("validate unresumed".into());
        if self.refuse {
            Err("foreign slot change".into())
        } else {
            Ok(AgentRetirement::Retired(Vec::new()))
        }
    }
}

#[derive(Debug)]
struct Agent {
    thread: crate::ThreadId,
    refuse: bool,
    process_scope: bool,
    calls: Arc<Mutex<Vec<String>>>,
}
impl crate::runtime_model::RuntimeAgent for Agent {
    fn library(&self) -> Vec<u8> {
        Vec::new()
    }
    fn control_symbol(&self) -> &'static str {
        "control"
    }
    fn entries(&self) -> &[crate::ImageAddress] {
        &[]
    }
    fn eligible_thread(
        &self,
        _: &dyn crate::runtime_model::RuntimeStop,
        _: Option<crate::ThreadId>,
        _: &Arming<'_>,
    ) -> Result<crate::ThreadId, AgentFailure> {
        Ok(self.thread)
    }
    fn script(
        &self,
        _: &dyn crate::runtime_model::RuntimeStop,
        _: &str,
        _: u64,
        _: TargetProcessId,
        _: &Arming<'_>,
    ) -> Result<String, Arc<str>> {
        Ok("source".into())
    }
    fn inject(
        &self,
        _: &dyn crate::runtime_model::RuntimeStop,
        _: &str,
        _: crate::ThreadId,
        _: &Arming<'_>,
    ) -> Result<crate::runtime_model::PreparedAgentRequest, AgentFailure> {
        Ok(crate::runtime_model::PreparedAgentRequest {
            writes: [0x100, 0x108]
                .map(|address| crate::runtime_model::RuntimeWrite {
                    address: crate::VirtualAddress::new(address),
                    expected: vec![0; 8],
                    bytes: vec![1; 8],
                })
                .into(),
            ticket: Arc::new(UnresumedTicket {
                refuse: self.refuse,
                calls: Arc::clone(&self.calls),
            }),
            bootstrapped: false,
        })
    }
    fn command(
        &self,
        _: &dyn crate::runtime_model::RuntimeStop,
        _: crate::VirtualAddress,
        _: u64,
        _: u64,
        _: &Arming<'_>,
    ) -> Result<Vec<crate::runtime_model::RuntimeWrite>, Arc<str>> {
        Err("not scripted".into())
    }
    fn process_scope_required(&self) -> bool {
        self.process_scope
    }
}

fn scripted_agent(harness: &WatchHarness, agent: Agent) -> BoundRuntime {
    let mut model = ScriptedRuntime::default();
    model.agent = Some(Arc::new(agent));
    let image = Arc::clone(&harness.controller.modules.main.image);
    harness
        .controller
        .runtimes
        .models
        .borrow_mut()
        .insert(image.id(), vec![Ok(Arc::new(model))]);
    let inferior = harness.controller.session.inferior().unwrap();
    crate::inspect::runtimes::runtimes(
        &harness.controller.target_view(),
        &harness.controller.process_view(inferior),
    )
    .remove(0)
}

fn function_arm(number: u64, name: &str) -> crate::runtime_model::ManagedArm {
    crate::runtime_model::ManagedArm {
        number,
        place: crate::ManagedPlace::Function { name: name.into() },
        condition: None,
        hit_condition: None,
        log_message: None,
        hit_count: 0,
    }
}

#[test]
fn free_threaded_resume_is_restricted_only_while_an_agent_may_be_active() {
    let mut harness = watch_harness(2);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let inferior = harness.controller.session.inferior().unwrap();
    let first = inferior.main_thread;
    let bound = scripted_agent(
        &harness,
        Agent {
            thread: first,
            refuse: false,
            process_scope: true,
            calls,
        },
    );
    let active = Some(Desired {
        breakpoints: vec![function_arm(0, "first")],
        step: None,
        assignment: None,
        eval: None,
        exceptions: crate::ExceptionStops::default().into_runtime(),
    });
    let idle = Some(Desired {
        breakpoints: Vec::new(),
        step: None,
        assignment: None,
        eval: None,
        exceptions: crate::ExceptionStops::default().into_runtime(),
    });
    for (state, sent, restricted) in [
        (State::Ready, active.clone(), true),
        (State::Ready, idle.clone(), false),
        (command(), idle, true),
        (State::Waiting, active.clone(), false),
        (State::Refused("refused".into()), active, false),
    ] {
        let mut installation = Installation::new();
        let shown = format!("{state:?} {sent:?}");
        installation.next = 6;
        installation.generation = Some(5);
        installation.state = state;
        installation.sent = sent;
        harness
            .controller
            .session
            .inferior_mut()
            .unwrap()
            .runtimes
            .agents
            .insert(bound.id, installation);
        assert_eq!(
            super::validate_agent_resume(&harness.controller, crate::ResumeScope::Thread(first))
                .is_err(),
            restricted,
            "{shown}"
        );
    }
}

#[test]
fn partial_source_publication_revalidates_before_cleanup_and_retains_unproven_requests() {
    for refuse in [false, true] {
        let mut harness = watch_harness(1);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let thread = harness.controller.session.inferior().unwrap().main_thread;
        let mut model = ScriptedRuntime::default();
        model.agent = Some(Arc::new(Agent {
            thread,
            refuse,
            process_scope: false,
            calls: Arc::clone(&calls),
        }));
        let image = Arc::clone(&harness.controller.modules.main.image);
        harness
            .controller
            .runtimes
            .models
            .borrow_mut()
            .insert(image.id(), vec![Ok(Arc::new(model))]);
        let inferior = harness.controller.session.inferior().unwrap();
        let bound = crate::inspect::runtimes::runtimes(
            &harness.controller.target_view(),
            &harness.controller.process_view(inferior),
        )
        .remove(0);
        let mut installation = Installation::new();
        installation.sequence = 7;
        installation.files = Some(Box::new(Files {
            calls: Arc::clone(&calls),
            fail_exit: false,
        }));
        *harness.controller.ptrace.memory_write_failure.borrow_mut() = Some(1);
        let arming = Arming {
            breakpoints: &[],
            step: None,
            assignment: None,
            eval: None,
            exceptions: crate::ExceptionStops::default().into_runtime(),
        };
        let error =
            super::configure_agent(&mut harness.controller, &bound, &arming, &mut installation)
                .expect_err("second publication write failed");

        assert!(
            error
                .to_string()
                .contains("after 1 of the runtime's 2 writes"),
            "{error}"
        );
        if refuse {
            assert!(error.to_string().contains("foreign slot change"));
            assert_eq!(*calls.lock().unwrap(), ["script 1", "validate unresumed"]);
            assert!(installation.files.is_some());
            assert!(matches!(
                installation.state,
                State::Awaiting(Request {
                    source: Some(_),
                    ..
                })
            ));
            harness
                .controller
                .session
                .inferior_mut()
                .unwrap()
                .runtimes
                .agents
                .insert(bound.id, installation);
            assert!(arm_agent(&mut harness.controller, &bound, &arming).is_err());
            assert_eq!(
                *calls.lock().unwrap(),
                ["script 1", "validate unresumed"],
                "an outstanding failed request cannot publish or allocate another source"
            );
        } else {
            assert_eq!(
                *calls.lock().unwrap(),
                ["script 1", "validate unresumed", "ack 1", "close"]
            );
            assert!(installation.files.is_none());
            assert_eq!(
                installation.sequence, 0,
                "a replacement library's command slot starts unpublished"
            );
            assert!(matches!(installation.state, State::Refused(_)));
        }
    }
}

#[test]
fn internal_stops_do_not_spend_the_acknowledgement_budget() {
    let mut harness = watch_harness(1);
    harness
        .controller
        .session
        .inferior_mut()
        .unwrap()
        .runtimes
        .agents
        .insert(RuntimeId::new(0), awaiting());
    harness.start_continue();
    let installation = |harness: &WatchHarness| {
        harness
            .controller
            .session
            .inferior()
            .unwrap()
            .runtimes
            .agents[&RuntimeId::new(0)]
            .deadline()
    };
    let started = Instant::now();
    harness
        .controller
        .session
        .inferior_mut()
        .unwrap()
        .runtimes
        .agents
        .get_mut(&RuntimeId::new(0))
        .unwrap()
        .start_deadline(started);
    super::super::internal_stops::begin_internal_stop(&mut harness.controller).expect("stopping");
    assert_eq!(installation(&harness), None, "paused while stopped");
    harness.settle_requested_stops();
    assert!(
        harness
            .controller
            .session
            .inferior()
            .unwrap()
            .run
            .barrier()
            .is_none()
    );
    assert!(
        installation(&harness).is_some(),
        "running again after the internal stop"
    );
}

#[test]
fn a_source_request_cannot_resume_only_a_different_gil_thread() {
    let mut harness = watch_harness(2);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let inferior = harness.controller.session.inferior().unwrap();
    let process = super::super::process_id(inferior.tgid);
    let stop = inferior.run.stop().unwrap().id;
    let first = inferior.main_thread;
    let second = super::super::debug_thread_id(*inferior.threads.keys().last().unwrap());
    let mut model = ScriptedRuntime::default();
    model.agent = Some(Arc::new(Agent {
        thread: second,
        refuse: false,
        process_scope: false,
        calls,
    }));
    let image = Arc::clone(&harness.controller.modules.main.image);
    harness
        .controller
        .runtimes
        .models
        .borrow_mut()
        .insert(image.id(), vec![Ok(Arc::new(model))]);
    let inferior = harness.controller.session.inferior().unwrap();
    let runtime = crate::inspect::runtimes::runtimes(
        &harness.controller.target_view(),
        &harness.controller.process_view(inferior),
    )[0]
    .id;
    let mut installation = awaiting();
    installation.library = Some("/tmp/test-agent/hook.so".into());
    installation.files = Some(Box::new(Files {
        calls: Arc::new(Mutex::new(Vec::new())),
        fail_exit: false,
    }));
    installation.state = source(Arc::new(Ticket { consumed: false }), second);
    harness
        .controller
        .session
        .inferior_mut()
        .unwrap()
        .runtimes
        .agents
        .insert(runtime, installation);

    let result = super::super::run_control::begin_execution(
        &mut harness.controller,
        process,
        stop,
        crate::ResumeScope::Thread(first),
        super::super::ActiveKind::Continue,
        crate::ExceptionDisposition::Pass,
    );

    assert!(
        matches!(result, Err(crate::Error::RuntimeResumeUnsupported(_))),
        "{result:?}"
    );

    assert_eq!(
        harness
            .controller
            .session
            .inferior()
            .unwrap()
            .run
            .stop()
            .unwrap()
            .id,
        stop
    );

    super::validate_agent_resume(&harness.controller, crate::ResumeScope::Thread(second))
        .expect("the injection thread may consume its own GIL request");
}

#[test]
fn failed_native_publication_does_not_invent_an_outstanding_sequence() {
    for successful_words in 0..=3 {
        let mut harness = watch_harness(1);
        let image = Arc::clone(&harness.controller.modules.main.image);
        harness
            .controller
            .runtimes
            .models
            .borrow_mut()
            .insert(image.id(), vec![Ok(Arc::new(ScriptedRuntime::default()))]);
        let inferior = harness.controller.session.inferior().unwrap();
        let bound = crate::inspect::runtimes::runtimes(
            &harness.controller.target_view(),
            &harness.controller.process_view(inferior),
        )
        .remove(0);
        let mut installation = Installation::new();
        installation.state = State::Ready;
        installation.generation = Some(1);
        installation.next = 2;
        *harness.controller.ptrace.memory_write_failure.borrow_mut() = Some(successful_words);
        let writes = [0x100, 0x108, 0x110].map(|address| crate::runtime_model::RuntimeWrite {
            address: crate::VirtualAddress::new(address),
            expected: vec![0; 8],
            bytes: vec![2; 8],
        });

        let result = super::publish_agent_command(
            &mut harness.controller,
            &bound,
            &mut installation,
            2,
            3,
            &writes,
        );
        if successful_words == 3 {
            result.expect("complete publication");
            assert!(installation.replaceable(), "no thread has run since");
            assert_eq!(installation.sequence, 2);
            assert_eq!(installation.generation, Some(2));
            assert!(matches!(
                installation.state,
                State::Awaiting(Request { source: None, .. })
            ));
            continue;
        }

        assert!(result.is_err());
        assert_eq!(
            installation.sequence, 0,
            "failed after {successful_words} writes"
        );
        assert_eq!(installation.generation, Some(1));
        assert!(
            matches!(installation.state, State::Ready),
            "the agent keeps its acknowledged configuration"
        );
    }
}

fn stepping(number: u64) -> crate::runtime_model::RuntimeStep {
    crate::runtime_model::RuntimeStep {
        number,
        kind: crate::StepKind::OverSource,
        thread: crate::ThreadId::new(7),
        frame: Some(crate::VirtualAddress::new(0x9000)),
        returning: false,
        from_native: false,
        library: false,
    }
}

#[test]
fn an_agent_steps_only_from_where_it_stopped_the_thread() {
    let mut harness = watch_harness(1);
    let (tgid, pid) = {
        let inf = harness.controller.session.inferior().unwrap();
        (inf.tgid, inf.main_thread)
    };
    let bound = scripted_agent(
        &harness,
        Agent {
            thread: super::super::debug_thread_id(pid),
            refuse: false,
            process_scope: false,
            calls: Arc::new(Mutex::new(Vec::new())),
        },
    );

    harness.trace().take_actions();
    let stop = harness.stop_id();

    let refused = super::super::runtime_steps::begin_runtime_step(
        &mut harness.controller,
        tgid,
        stop,
        pid,
        (bound.id, Some(crate::VirtualAddress::new(0x9000))),
        crate::StepKind::OverSource,
        crate::ResumeScope::Process(tgid),
        crate::protocol::ExceptionDisposition::Pass,
    );

    assert!(
        matches!(&refused, Err(crate::Error::FrameStepUnsupported(reason)) if reason.contains("where its agent stopped the thread")),
        "{refused:?}"
    );
    assert!(!harness.trace().took("continue"), "nothing runs");
    assert!(
        harness
            .controller
            .session
            .inferior()
            .unwrap()
            .steps
            .runtime_step
            .is_none()
    );
}

#[test]
fn a_step_has_begun_once_its_agent_is_sent_it() {
    let mut harness = watch_harness(1);
    let runtime = RuntimeId::new(0);
    let mut installation = Installation::new();
    installation.next = 4;
    installation.publish(3, None);
    installation.sent = Some(Desired {
        breakpoints: Vec::new(),
        step: Some(stepping(1)),
        assignment: None,
        eval: None,
        exceptions: crate::ExceptionStops::default().into_runtime(),
    });
    let inferior = harness.controller.session.inferior_mut().unwrap();
    inferior.runtimes.agents.insert(runtime, installation);

    assert!(
        !agent_step_sent(&harness.controller, runtime),
        "no step is active"
    );
    let inferior = harness.controller.session.inferior_mut().unwrap();
    inferior.steps.runtime_step = Some((runtime, stepping(1)));
    assert!(agent_step_sent(&harness.controller, runtime));
    assert!(!agent_step_sent(&harness.controller, RuntimeId::new(4)));
    let inferior = harness.controller.session.inferior_mut().unwrap();
    inferior.steps.runtime_step = Some((runtime, stepping(2)));
    assert!(
        !agent_step_sent(&harness.controller, runtime),
        "another step"
    );
    let inferior = harness.controller.session.inferior_mut().unwrap();
    inferior.steps.runtime_step = Some((runtime, stepping(1)));
    inferior.runtimes.agents.get_mut(&runtime).unwrap().state = State::Ready;
    assert!(
        !agent_step_sent(&harness.controller, runtime),
        "acknowledged"
    );
}

#[test]
fn uncertain_native_publication_adopts_its_sequence_only_after_an_owned_acknowledgement() {
    let mut harness = watch_harness(1);
    let runtime = RuntimeId::new(0);
    let installation = awaiting();
    assert_eq!(installation.sequence, 0);
    harness
        .controller
        .session
        .inferior_mut()
        .unwrap()
        .runtimes
        .agents
        .insert(runtime, installation);
    assert!(!agent_report(&mut harness.controller, runtime, 4, None).unwrap());
    assert_eq!(
        harness
            .controller
            .session
            .inferior()
            .unwrap()
            .runtimes
            .agents[&runtime]
            .sequence,
        0
    );
    assert!(agent_report(&mut harness.controller, runtime, 5, None).unwrap());
    assert_eq!(
        harness
            .controller
            .session
            .inferior()
            .unwrap()
            .runtimes
            .agents[&runtime]
            .sequence,
        5
    );
}
