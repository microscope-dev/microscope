use proptest::prelude::*;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};
use tokio::sync::oneshot;

use super::*;

const ATTACHED: Pid = Pid::new(4000);
const LAUNCHED: Pid = Pid::new(7000);
const CHILD: Pid = Pid::new(6000);

fn launch(harness: &mut WatchHarness) -> (bool, Reader) {
    let (reply, receiver) = oneshot::channel();
    let running = send(
        harness,
        Request::Control(crate::protocol::ControlRequest::Launch {
            options: Box::default(),
            reply,
        }),
    );
    (running, reader(receiver))
}

fn attach(harness: &mut WatchHarness) -> (bool, Reader) {
    let (reply, receiver) = oneshot::channel();
    harness.trace().listed_threads.replace(vec![ATTACHED]);
    let running = send(
        harness,
        Request::Control(crate::protocol::ControlRequest::Attach {
            process_id: ProcessId::new(ATTACHED.get()),
            observe: false,
            reply,
        }),
    );
    (running, reader(receiver))
}

fn kill(harness: &mut WatchHarness) -> (bool, Reader) {
    let (reply, receiver) = oneshot::channel();
    let running = send(
        harness,
        Request::Control(crate::protocol::ControlRequest::Kill { reply }),
    );
    (running, reader(receiver))
}

fn shutdown(harness: &mut WatchHarness) -> (bool, Reader) {
    let (reply, receiver) = oneshot::channel();
    let running = send(harness, Request::Shutdown { reply });
    (running, reader(receiver))
}

fn idle_with(personality: TargetPersonality) -> WatchHarness {
    let mut harness = watch_harness_with(1, personality);
    let pid = harness.threads[0];
    let (_, mut killed) = kill(&mut harness);
    harness
        .controller
        .handle_wait(WaitEvent::Signaled(pid, Signal::SIGKILL, false));
    assert_eq!(killed(), "ok", "the setup's kill");
    harness.trace().take_actions();
    harness.published();
    harness
}

fn idle() -> WatchHarness {
    idle_with(TargetPersonality::LinuxPtrace)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Launched,
    Attached,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    Launch,
    Attach,
    Kill,
    Shutdown,

    Continue,

    AttachRefused,

    KillRefused,

    ShutdownKillRefused,

    FirstStop,

    InterruptStop,

    Exit,

    Death,

    Fork,

    ChildStop,

    Nothing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    Starting,
    Running,
    Stopped,
}

#[derive(Debug, Clone)]
struct Process {
    kind: Kind,
    run: Run,

    killed: bool,

    interrupted: bool,

    startup: Option<usize>,
    kill: Option<usize>,
}

#[derive(Debug, Clone)]
struct Model {
    process: Option<Process>,

    child: bool,

    held: Option<(Kind, usize)>,
    shutdown: bool,
    shutdown_reply: Option<usize>,
    ended: bool,

    last: &'static str,

    replies: Vec<String>,
}

const PENDING: &str = "pending";

const REFUSED: Errno = Errno::EPERM;

fn refused() -> String {
    format!("{:?}", backend_error(TargetError::System(REFUSED)))
}

fn exited_before_stop(status: ExitStatus) -> String {
    format!("{:?}", backend_error(TargetError::ExitedBeforeStop(status)))
}

impl Model {
    fn steps(&self) -> Vec<Step> {
        if self.ended {
            return vec![Step::Nothing];
        }

        let mut steps = vec![Step::Launch, Step::Attach, Step::Kill, Step::Shutdown];
        if self.process.is_none() && !self.child {
            steps.push(Step::AttachRefused);
        }
        if let Some(process) = &self.process {
            if process.kill.is_none() {
                steps.push(Step::KillRefused);
            }
            if process.kind == Kind::Launched && !self.shutdown {
                steps.push(Step::ShutdownKillRefused);
            }
            if process.killed {
                steps.push(Step::Death);
            } else if process.run == Run::Starting {
                steps.extend([Step::FirstStop, Step::Exit]);
            } else if process.run == Run::Stopped {
                if !self.shutdown {
                    steps.push(Step::Continue);
                }
            } else {
                steps.push(Step::Exit);
                if process.interrupted {
                    steps.push(Step::InterruptStop);
                }
                if !self.child && !self.shutdown {
                    steps.push(Step::Fork);
                }
            }
        }
        if self.child {
            steps.push(Step::ChildStop);
        }
        steps
    }

    fn ask(&mut self, answer: &str) -> usize {
        self.replies.push(answer.to_owned());
        self.replies.len() - 1
    }

    fn answer(&mut self, reply: Option<usize>, answer: &str) {
        if let Some(reply) = reply {
            assert_eq!(self.replies[reply], PENDING, "reply {reply} answered twice");
            self.replies[reply] = answer.to_owned();
        }
    }

    fn inferior(&self) -> &'static str {
        if self.process.is_some() {
            "traced"
        } else {
            self.last
        }
    }

    fn start(&mut self, kind: Kind, reply: usize) {
        self.process = Some(Process {
            kind,
            run: Run::Starting,
            killed: false,
            interrupted: false,
            startup: Some(reply),
            kill: None,
        });
    }

    fn detach_if_ready(&mut self) {
        let Some(process) = &self.process else {
            return;
        };
        if !(self.shutdown
            && process.kind == Kind::Attached
            && process.run == Run::Stopped
            && !self.child)
        {
            return;
        }

        let kill = process.kill;
        self.answer(kill, "ok");
        let reply = self.shutdown_reply.take();
        self.answer(reply, "ok");
        self.process = None;
        self.last = "detached";
        self.ended = true;
    }

    fn ended_with(&mut self, status: ExitStatus) {
        let Some(process) = self.process.take() else {
            return;
        };
        self.last = match status {
            ExitStatus::Code(_) | ExitStatus::CodeWithRaw { .. } => "exited",
            ExitStatus::Terminated(_) => "killed",
        };
        self.answer(process.startup, &exited_before_stop(status));
        if self.shutdown {
            let reply = self.shutdown_reply.take();
            self.answer(reply, "ok");
        }
        self.answer(process.kill, "ok");
        if self.shutdown && !self.child {
            self.ended = true;
        }
    }

    fn ask_start(&mut self, kind: Kind) {
        if self.process.is_some() {
            self.ask("AlreadyRunning");
        } else if self.child {
            if self.shutdown || self.held.is_some() {
                self.ask("AlreadyRunning");
            } else {
                let reply = self.ask(PENDING);
                self.held = Some((kind, reply));
            }
        } else {
            let reply = self.ask(PENDING);
            self.start(kind, reply);
        }
    }

    fn ask_kill(&mut self) {
        match &self.process {
            None => {
                self.ask("NotRunning");
            }
            Some(Process { kill: Some(_), .. }) => {
                self.ask("RequestCancelled");
            }
            Some(_) => {
                let reply = self.ask(PENDING);
                if let Some(process) = &mut self.process {
                    process.kill = Some(reply);
                    process.killed = true;
                }
            }
        }
    }

    fn begin_shutdown(&mut self, reply: usize, kill_refused: bool) {
        self.shutdown = true;
        self.shutdown_reply = Some(reply);
        if let Some((_, held)) = self.held.take() {
            self.answer(Some(held), "RequestCancelled");
        }

        let Some(process) = &mut self.process else {
            if !self.child {
                self.answer(Some(reply), "ok");
                self.shutdown_reply = None;
                self.ended = true;
            }
            return;
        };

        let startup = process.startup.take();
        match process.kind {
            Kind::Launched if kill_refused => {
                self.answer(startup, "RequestCancelled");
                self.shutdown_reply = None;
                self.answer(Some(reply), &refused());
                return;
            }
            Kind::Launched => process.killed = true,
            Kind::Attached => {
                if process.run != Run::Stopped {
                    process.interrupted = true;
                }
            }
        }
        self.answer(startup, "RequestCancelled");
        self.detach_if_ready();
    }

    fn apply(&mut self, step: Step) {
        match step {
            Step::Nothing => {}
            Step::Launch => self.ask_start(Kind::Launched),
            Step::Attach => self.ask_start(Kind::Attached),
            Step::Kill => self.ask_kill(),
            Step::Shutdown => {
                if !self.shutdown {
                    let reply = self.ask(PENDING);
                    self.begin_shutdown(reply, false);
                } else if self.shutdown_reply.is_none() {
                    let reply = self.ask(PENDING);
                    self.shutdown_reply = Some(reply);
                } else {
                    self.ask("RequestCancelled");
                }
            }
            Step::AttachRefused => {
                self.ask("NotRunning");
            }
            Step::KillRefused => {
                self.ask(&refused());
            }
            Step::ShutdownKillRefused => {
                let reply = self.ask(PENDING);
                self.begin_shutdown(reply, true);
            }
            Step::Continue => {
                self.ask("ok");
                if let Some(process) = &mut self.process {
                    process.run = Run::Running;
                }
            }
            Step::FirstStop => {
                let Some(process) = &mut self.process else {
                    return;
                };

                if self.shutdown && process.kind == Kind::Launched {
                    process.killed = true;
                    return;
                }
                process.run = match process.kind {
                    Kind::Launched => Run::Running,
                    Kind::Attached => Run::Stopped,
                };
                process.interrupted = false;
                let startup = process.startup.take();
                self.answer(startup, "ok");
                self.detach_if_ready();
            }
            Step::InterruptStop => {
                if let Some(process) = &mut self.process {
                    process.run = Run::Stopped;
                    process.interrupted = false;
                }
                self.detach_if_ready();
            }
            Step::Exit => self.ended_with(ExitStatus::Code(0)),
            Step::Death => {
                self.ended_with(ExitStatus::Terminated(exception_info(
                    crate::TargetOs::Linux,
                    Signal::SIGKILL,
                )));
            }
            Step::Fork => self.child = true,
            Step::ChildStop => {
                self.child = false;
                if self.process.is_some() {
                    self.detach_if_ready();
                } else if self.shutdown {
                    let reply = self.shutdown_reply.take();
                    self.answer(reply, "ok");
                    self.ended = true;
                } else if let Some((kind, reply)) = self.held.take() {
                    self.start(kind, reply);
                }
            }
        }
    }
}

impl ReferenceStateMachine for Model {
    type State = Self;
    type Transition = Step;

    fn init_state() -> BoxedStrategy<Self> {
        Just(Self {
            process: None,
            child: false,
            held: None,
            shutdown: false,
            shutdown_reply: None,
            ended: false,

            last: "killed",
            replies: Vec::new(),
        })
        .boxed()
    }

    fn transitions(state: &Self) -> BoxedStrategy<Step> {
        let weight = |step: Step| match step {
            Step::Kill
            | Step::Shutdown
            | Step::Exit
            | Step::AttachRefused
            | Step::KillRefused
            | Step::ShutdownKillRefused => 1,
            Step::ChildStop => 2,
            Step::Launch | Step::Attach | Step::Continue | Step::InterruptStop | Step::Death => 3,
            Step::FirstStop | Step::Fork | Step::Nothing => 4,
        };
        prop::strategy::Union::new_weighted(
            state
                .steps()
                .into_iter()
                .map(|step| (weight(step), Just(step).boxed()))
                .collect(),
        )
        .boxed()
    }

    fn preconditions(state: &Self, step: &Step) -> bool {
        state.steps().contains(step)
    }

    fn apply(mut state: Self, step: &Step) -> Self {
        state.apply(*step);
        state
    }
}

struct Session {
    harness: WatchHarness,
    replies: Vec<Reader>,
    before: Model,
    running: bool,
}

impl Session {
    fn pid(&self) -> Pid {
        match self.before.process.as_ref().map(|process| process.kind) {
            Some(Kind::Attached) => ATTACHED,
            _ => LAUNCHED,
        }
    }

    fn wait(&mut self, status: WaitEvent) -> bool {
        self.harness.controller.handle_wait(status)
    }

    fn ask(&mut self, (running, reply): (bool, Reader)) -> bool {
        self.replies.push(reply);
        running
    }

    fn step(&mut self, step: Step) {
        if step == Step::Nothing {
            return;
        }

        let pid = self.pid();
        self.running = match step {
            Step::Nothing => self.running,
            Step::Launch => {
                let asked = launch(&mut self.harness);
                self.ask(asked)
            }
            Step::Attach => {
                let asked = attach(&mut self.harness);
                self.ask(asked)
            }
            Step::Kill => {
                let asked = kill(&mut self.harness);
                self.ask(asked)
            }
            Step::Shutdown => {
                let asked = shutdown(&mut self.harness);
                self.ask(asked)
            }
            Step::AttachRefused => {
                self.harness
                    .trace()
                    .unseizable
                    .borrow_mut()
                    .insert(ATTACHED);
                let asked = attach(&mut self.harness);
                self.harness.trace().unseizable.borrow_mut().clear();
                self.ask(asked)
            }
            Step::KillRefused | Step::ShutdownKillRefused => {
                self.harness
                    .trace()
                    .fail_point
                    .replace(Some(("kill", 0, REFUSED)));
                let asked = if step == Step::KillRefused {
                    kill(&mut self.harness)
                } else {
                    shutdown(&mut self.harness)
                };
                assert!(
                    self.harness.trace().fail_point.borrow().is_none(),
                    "{step:?} sent no signal"
                );
                self.ask(asked)
            }
            Step::Continue => {
                let (reply, receiver) = tokio::sync::oneshot::channel();
                let stop_id = self.harness.stop_id();
                let running = send(
                    &mut self.harness,
                    Request::Control(crate::protocol::ControlRequest::Continue {
                        process_id: ProcessId::new(pid.get()),
                        stop_id,
                        scope: ResumeScope::Process(ProcessId::new(pid.get())),
                        exception: ExceptionDisposition::Pass,
                        reply,
                    }),
                );
                self.ask((running, reader(receiver)))
            }
            Step::FirstStop if pid == LAUNCHED => {
                self.wait(WaitEvent::Stopped(pid, Signal::SIGTRAP))
            }
            Step::FirstStop | Step::InterruptStop => self.wait(WaitEvent::PtraceEvent(
                pid,
                Signal::SIGTRAP,
                crate::target::events::EVENT_STOP,
            )),
            Step::Exit => self.wait(WaitEvent::Exited(pid, 0)),
            Step::Death => self.wait(WaitEvent::Signaled(pid, Signal::SIGKILL, false)),
            Step::Fork => {
                self.harness.trace().clone.replace(Some((CHILD, CHILD)));
                let running = self.wait(WaitEvent::PtraceEvent(
                    pid,
                    Signal::SIGTRAP,
                    crate::target::events::EVENT_FORK,
                ));
                self.harness.trace().clone.replace(None);
                running
            }
            Step::ChildStop => {
                let sigstop = Signal::sigstop(self.harness.trace().target().os);
                self.wait(WaitEvent::Stopped(CHILD, sigstop))
            }
        };
    }

    fn check(&mut self, model: &Model, step: Step) {
        let said: Vec<String> = self.replies.iter_mut().map(|read| read()).collect();
        assert_eq!(said, model.replies, "the replies after {step:?}");
        let inferior = match self.harness.controller.snapshot().inferior {
            InferiorState::Running { .. } | InferiorState::Stopped { .. } => "traced",
            InferiorState::NotStarted => "not started",
            InferiorState::Exited {
                status: ExitStatus::Code(0),
                ..
            } => "exited",
            InferiorState::Exited {
                status: ExitStatus::Terminated(info),
                ..
            } if info.code == 9 => "killed",
            InferiorState::Exited { .. } => "exited otherwise",
            InferiorState::Detached { .. } => "detached",
        };
        assert_eq!(inferior, model.inferior(), "the inferior after {step:?}");
        assert_eq!(
            self.running, !model.ended,
            "whether the controller runs after {step:?}"
        );
    }
}

impl StateMachineTest for Session {
    type SystemUnderTest = Self;
    type Reference = Model;

    fn init_test(model: &Model) -> Self {
        Self {
            harness: idle(),
            replies: Vec::new(),
            before: model.clone(),
            running: true,
        }
    }

    fn apply(mut session: Self, model: &Model, step: Step) -> Self {
        session.step(step);
        session.check(model, step);
        session.before = model.clone();
        session
    }

    fn teardown(mut session: Self, model: Model) {
        let mut model = model;
        for _ in 0..16 {
            if model.ended {
                break;
            }

            let steps = model.steps();
            let step = [
                Step::Shutdown,
                Step::ChildStop,
                Step::FirstStop,
                Step::InterruptStop,
                Step::Death,
                Step::Exit,
            ]
            .into_iter()
            .find(|step| steps.contains(step) && (*step != Step::Shutdown || !model.shutdown))
            .unwrap_or(Step::Nothing);
            model.apply(step);
            session.step(step);
            session.check(&model, step);
            session.before = model.clone();
        }

        assert!(model.ended, "the session never ended: {model:?}");
        assert!(
            !model.replies.iter().any(|said| said == PENDING),
            "replies left unanswered: {:?}",
            model.replies
        );
    }
}

fn replay(steps: &[Step]) {
    let mut model = <Model as ReferenceStateMachine>::init_state()
        .new_tree(&mut proptest::test_runner::TestRunner::deterministic())
        .expect("the initial state")
        .current();
    let mut session = <Session as StateMachineTest>::init_test(&model);
    for &step in steps {
        assert!(
            model.steps().contains(&step),
            "{step:?} cannot happen in {model:?}"
        );
        model.apply(step);
        session = <Session as StateMachineTest>::apply(session, &model, step);
    }
    <Session as StateMachineTest>::teardown(session, model);
}

#[test]
fn a_drained_session_says_how_its_program_ended() {
    replay(&[
        Step::Launch,
        Step::Kill,
        Step::Death,
        Step::Launch,
        Step::Exit,
        Step::Launch,
        Step::FirstStop,
        Step::Fork,
        Step::Exit,
    ]);
}

struct DarwinSession(Session);

impl StateMachineTest for DarwinSession {
    type SystemUnderTest = Self;
    type Reference = Model;

    fn init_test(model: &Model) -> Self {
        Self(Session {
            harness: idle_with(TargetPersonality::DarwinMach),
            replies: Vec::new(),
            running: true,
            before: model.clone(),
        })
    }

    fn apply(mut state: Self, model: &Model, step: Step) -> Self {
        state.0.step(step);
        state.0.check(model, step);
        state.0.before = model.clone();
        state
    }

    fn teardown(state: Self, model: Model) {
        <Session as StateMachineTest>::teardown(state.0, model);
    }
}

prop_state_machine! {
    #![proptest_config(ProptestConfig {
        cases: 1024,
        ..ProptestConfig::default()
    })]

    #[test]
    fn every_lifecycle_request_is_answered_as_the_session_rules_say(sequential 1..32 => Session);

    #[test]
    fn every_lifecycle_request_is_answered_on_darwin_mach(sequential 1..32 => DarwinSession);
}

/// Randomized state machine over multi-thread `waitpid` / signal / `PTRACE_EVENT_CLONE` /
/// `Interrupt` / exit interleavings against the real `Controller<FakeTrace>`.
mod multi_thread {
    use proptest::prelude::*;
    use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};

    use super::super::*;
    use super::kill;
    use crate::ThreadState;

    const WORKER: Pid = Pid::new(5001);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ThreadSlot {
        Leader,
        Worker,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ThreadLifecycle {
        /// Not yet created or already exited.
        Absent,
        /// `SIGSTOP` arrived before `PTRACE_EVENT_CLONE`.
        EarlyStopped,
        /// `PTRACE_EVENT_CLONE` arrived, waiting for initial `SIGSTOP`.
        AwaitingInitialStop,
        /// Live and running.
        Running,
        /// Stopped by a user signal or interrupt.
        Stopped,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum MtStep {
        CloneAnnounce,
        WorkerEarlyStop,
        WorkerInitialStop,
        SignalStop(ThreadSlot),
        Interrupt,
        InterruptStop(ThreadSlot),
        ContinueProcess,
        ContinueAlone(ThreadSlot),
        WorkerExitEvent,
        ThreadExit(ThreadSlot),
        Kill,
        Sigkill(ThreadSlot),
        Nothing,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ProcessPhase {
        Live,
        Killing,
        Ended,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum RunMode {
        Normal,
        Alone,
        Stopping,
    }

    #[derive(Debug, Clone)]
    struct MtModel {
        leader: ThreadLifecycle,
        worker: ThreadLifecycle,
        phase: ProcessPhase,
        mode: RunMode,
        worker_ever_cloned: bool,
        worker_exit_event: bool,
    }

    impl MtModel {
        const fn initial() -> Self {
            Self {
                leader: ThreadLifecycle::Running,
                worker: ThreadLifecycle::Absent,
                phase: ProcessPhase::Live,
                mode: RunMode::Normal,
                worker_ever_cloned: false,
                worker_exit_event: false,
            }
        }

        fn live_threads(&self) -> Vec<ThreadSlot> {
            let mut out = Vec::new();
            if matches!(
                self.leader,
                ThreadLifecycle::Running | ThreadLifecycle::Stopped
            ) {
                out.push(ThreadSlot::Leader);
            }
            if matches!(
                self.worker,
                ThreadLifecycle::AwaitingInitialStop
                    | ThreadLifecycle::Running
                    | ThreadLifecycle::Stopped
            ) {
                out.push(ThreadSlot::Worker);
            }
            out
        }

        fn any_running(&self) -> bool {
            matches!(self.leader, ThreadLifecycle::Running)
                || matches!(
                    self.worker,
                    ThreadLifecycle::Running | ThreadLifecycle::AwaitingInitialStop
                )
        }

        fn all_stopped(&self) -> bool {
            self.phase == ProcessPhase::Live
                && !self.live_threads().is_empty()
                && !self.any_running()
        }

        fn steps(&self) -> Vec<MtStep> {
            if self.phase == ProcessPhase::Ended {
                return vec![MtStep::Nothing];
            }

            let mut steps = Vec::new();

            if self.phase == ProcessPhase::Killing {
                if self.leader != ThreadLifecycle::Absent {
                    steps.push(MtStep::Sigkill(ThreadSlot::Leader));
                }
                if !matches!(self.worker, ThreadLifecycle::Absent) {
                    steps.push(MtStep::Sigkill(ThreadSlot::Worker));
                }
                if steps.is_empty() {
                    steps.push(MtStep::Nothing);
                }
                return steps;
            }

            // Clone + out-of-order early-stop races.
            if !self.worker_ever_cloned && self.leader == ThreadLifecycle::Running {
                if self.worker == ThreadLifecycle::Absent {
                    steps.push(MtStep::WorkerEarlyStop);
                    steps.push(MtStep::CloneAnnounce);
                } else if self.worker == ThreadLifecycle::EarlyStopped {
                    steps.push(MtStep::CloneAnnounce);
                }
            }

            if self.worker == ThreadLifecycle::AwaitingInitialStop {
                steps.push(MtStep::WorkerInitialStop);
            }

            // Signal stops on any running thread.
            if self.leader == ThreadLifecycle::Running {
                steps.push(MtStep::SignalStop(ThreadSlot::Leader));
                if self.worker == ThreadLifecycle::Absent {
                    steps.push(MtStep::ThreadExit(ThreadSlot::Leader));
                }
            }
            if self.worker == ThreadLifecycle::Running {
                steps.push(MtStep::SignalStop(ThreadSlot::Worker));
                if !self.worker_exit_event {
                    steps.push(MtStep::WorkerExitEvent);
                }
                steps.push(MtStep::ThreadExit(ThreadSlot::Worker));
            }

            // Interrupts while running.
            if self.mode != RunMode::Stopping && self.any_running() {
                steps.push(MtStep::Interrupt);
            }
            if self.mode == RunMode::Stopping {
                if self.leader == ThreadLifecycle::Running {
                    steps.push(MtStep::InterruptStop(ThreadSlot::Leader));
                }
                if self.worker == ThreadLifecycle::Running {
                    steps.push(MtStep::InterruptStop(ThreadSlot::Worker));
                }
            }

            // Resumes when all-stopped.
            if self.all_stopped() {
                steps.push(MtStep::ContinueProcess);
                if self.leader == ThreadLifecycle::Stopped {
                    steps.push(MtStep::ContinueAlone(ThreadSlot::Leader));
                }
                if self.worker == ThreadLifecycle::Stopped {
                    steps.push(MtStep::ContinueAlone(ThreadSlot::Worker));
                }
            }

            steps.push(MtStep::Kill);
            steps
        }

        const fn set_slot(&mut self, slot: ThreadSlot, state: ThreadLifecycle) {
            match slot {
                ThreadSlot::Leader => self.leader = state,
                ThreadSlot::Worker => self.worker = state,
            }
        }

        fn finish_stop_if_idle(&mut self) {
            if !self.any_running() {
                self.mode = RunMode::Normal;
            }
        }

        fn apply(&mut self, step: MtStep) {
            match step {
                MtStep::Nothing => {}
                MtStep::WorkerEarlyStop => self.worker = ThreadLifecycle::EarlyStopped,
                MtStep::CloneAnnounce => {
                    self.worker_ever_cloned = true;
                    if self.worker == ThreadLifecycle::EarlyStopped {
                        match self.mode {
                            RunMode::Stopping => {
                                self.leader = ThreadLifecycle::Stopped;
                                self.worker = ThreadLifecycle::Stopped;
                                self.finish_stop_if_idle();
                            }
                            RunMode::Alone => self.worker = ThreadLifecycle::Stopped,
                            RunMode::Normal => self.worker = ThreadLifecycle::Running,
                        }
                    } else {
                        if self.mode == RunMode::Stopping {
                            self.leader = ThreadLifecycle::Stopped;
                        }
                        self.worker = ThreadLifecycle::AwaitingInitialStop;
                    }
                }
                MtStep::WorkerInitialStop => {
                    self.worker = if self.mode == RunMode::Normal {
                        ThreadLifecycle::Running
                    } else {
                        ThreadLifecycle::Stopped
                    };
                    self.finish_stop_if_idle();
                }
                MtStep::SignalStop(slot) => {
                    self.set_slot(slot, ThreadLifecycle::Stopped);
                    if self.any_running() {
                        self.mode = RunMode::Stopping;
                    } else {
                        self.finish_stop_if_idle();
                    }
                }
                MtStep::Interrupt => self.mode = RunMode::Stopping,
                MtStep::InterruptStop(slot) => {
                    self.set_slot(slot, ThreadLifecycle::Stopped);
                    self.finish_stop_if_idle();
                }
                MtStep::ContinueProcess => {
                    self.mode = RunMode::Normal;
                    if self.leader == ThreadLifecycle::Stopped {
                        self.leader = ThreadLifecycle::Running;
                    }
                    if self.worker == ThreadLifecycle::Stopped {
                        self.worker = ThreadLifecycle::Running;
                    }
                }
                MtStep::ContinueAlone(slot) => {
                    self.mode = RunMode::Alone;
                    self.set_slot(slot, ThreadLifecycle::Running);
                }
                MtStep::WorkerExitEvent => self.worker_exit_event = true,
                MtStep::ThreadExit(slot) => {
                    self.set_slot(slot, ThreadLifecycle::Absent);
                    if self.live_threads().is_empty() {
                        self.mode = RunMode::Normal;
                        self.phase = ProcessPhase::Ended;
                    } else {
                        self.finish_stop_if_idle();
                    }
                }
                MtStep::Kill => {
                    self.phase = ProcessPhase::Killing;
                    self.mode = RunMode::Normal;
                }
                MtStep::Sigkill(slot) => {
                    self.set_slot(slot, ThreadLifecycle::Absent);
                    if self.leader == ThreadLifecycle::Absent
                        && self.worker == ThreadLifecycle::Absent
                    {
                        self.phase = ProcessPhase::Ended;
                    }
                }
            }
        }
    }

    impl ReferenceStateMachine for MtModel {
        type State = Self;
        type Transition = MtStep;

        fn init_state() -> BoxedStrategy<Self::State> {
            Just(Self::initial()).boxed()
        }

        fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
            prop::sample::select(state.steps()).boxed()
        }

        fn preconditions(state: &Self::State, transition: &Self::Transition) -> bool {
            state.steps().contains(transition)
        }

        fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
            state.apply(*transition);
            state
        }
    }

    struct MtSession {
        harness: WatchHarness,
        leader: Pid,
        kill_reply: Option<super::Reader>,
    }

    impl MtSession {
        fn tid(&self, slot: ThreadSlot) -> Pid {
            match slot {
                ThreadSlot::Leader => self.leader,
                ThreadSlot::Worker => WORKER,
            }
        }

        fn continue_scope(&mut self, scope: ResumeScope, label: &str) {
            let (reply, receiver) = tokio::sync::oneshot::channel();
            let stop_id = self.harness.stop_id();
            let _ = send(
                &mut self.harness,
                Request::Control(crate::protocol::ControlRequest::Continue {
                    process_id: ProcessId::new(self.leader.get()),
                    stop_id,
                    scope,
                    exception: ExceptionDisposition::Pass,
                    reply,
                }),
            );
            let mut read = reader(receiver);
            assert_eq!(read(), "ok", "{label} should succeed");
        }

        fn step(&mut self, step: MtStep) {
            match step {
                MtStep::Nothing => {}
                MtStep::WorkerEarlyStop | MtStep::WorkerInitialStop => {
                    self.harness.controller.handle_wait(WaitEvent::PtraceEvent(
                        WORKER,
                        Signal::SIGTRAP,
                        crate::target::events::EVENT_STOP,
                    ));
                }
                MtStep::CloneAnnounce => {
                    self.harness
                        .trace()
                        .clone
                        .replace(Some((WORKER, self.leader)));
                    self.harness.controller.handle_wait(WaitEvent::PtraceEvent(
                        self.leader,
                        Signal::SIGTRAP,
                        crate::target::events::EVENT_CLONE,
                    ));
                    self.harness.trace().clone.replace(None);
                }
                MtStep::SignalStop(slot) => {
                    let pid = self.tid(slot);
                    self.harness.trace().siginfo.borrow_mut().insert(
                        pid,
                        SignalMetadata {
                            code: crate::target::events::SI_USER,
                            sender: None,
                            fault_address: None,
                        },
                    );
                    let sigusr1 = Signal::sigusr1(self.harness.trace().target().os);
                    self.harness
                        .controller
                        .handle_wait(WaitEvent::Stopped(pid, sigusr1));
                }
                MtStep::Interrupt => {
                    let (reply, receiver) = tokio::sync::oneshot::channel();
                    let _ = send(
                        &mut self.harness,
                        Request::Control(crate::protocol::ControlRequest::Pause {
                            process_id: ProcessId::new(self.leader.get()),
                            reply,
                        }),
                    );
                    let _ = reader(receiver);
                }
                MtStep::InterruptStop(slot) => {
                    let pid = self.tid(slot);
                    self.harness.controller.handle_wait(WaitEvent::PtraceEvent(
                        pid,
                        Signal::SIGTRAP,
                        crate::target::events::EVENT_STOP,
                    ));
                }
                MtStep::ContinueProcess => {
                    self.continue_scope(
                        ResumeScope::Process(ProcessId::new(self.leader.get())),
                        "ContinueProcess",
                    );
                }
                MtStep::ContinueAlone(slot) => {
                    let tid = self.tid(slot);
                    self.continue_scope(ResumeScope::Thread(tid), "ContinueAlone");
                }
                MtStep::WorkerExitEvent => {
                    self.harness.controller.handle_wait(WaitEvent::PtraceEvent(
                        WORKER,
                        Signal::SIGTRAP,
                        crate::target::events::EVENT_EXIT,
                    ));
                }
                MtStep::ThreadExit(slot) => {
                    let pid = self.tid(slot);
                    self.harness
                        .controller
                        .handle_wait(WaitEvent::Exited(pid, 0));
                }
                MtStep::Kill => {
                    let (_, reply) = kill(&mut self.harness);
                    self.kill_reply = Some(reply);
                }
                MtStep::Sigkill(slot) => {
                    let pid = self.tid(slot);
                    self.harness.controller.handle_wait(WaitEvent::Signaled(
                        pid,
                        Signal::SIGKILL,
                        false,
                    ));
                }
            }
        }

        fn check(&mut self, model: &MtModel, step: MtStep) {
            let snap = self.harness.controller.snapshot();
            if model.phase == ProcessPhase::Ended {
                assert!(
                    matches!(snap.inferior, InferiorState::Exited { .. }),
                    "expected Exited after {step:?}, got {:?}",
                    snap.inferior
                );
                if let Some(reply) = &mut self.kill_reply {
                    assert_eq!(reply(), "ok", "kill reply after process end");
                }
            } else if model.all_stopped() {
                assert!(
                    matches!(snap.inferior, InferiorState::Stopped { .. }),
                    "expected Stopped after {step:?}, got {:?} (model={model:?})",
                    snap.inferior
                );
                assert!(
                    snap.threads
                        .iter()
                        .all(|t| matches!(t.state, ThreadState::Stopped { .. })),
                    "all live threads should be stopped after {step:?}: {:?}",
                    snap.threads
                );
            } else if model.phase == ProcessPhase::Live {
                assert!(
                    matches!(snap.inferior, InferiorState::Running { .. }),
                    "expected Running after {step:?}, got {:?} (model={model:?})",
                    snap.inferior
                );
            }
        }
    }

    impl StateMachineTest for MtSession {
        type SystemUnderTest = Self;
        type Reference = MtModel;

        fn init_test(_model: &MtModel) -> Self {
            let mut harness = watch_harness(1);
            let leader = harness.threads[0];
            harness.start_continue();
            Self {
                harness,
                leader,
                kill_reply: None,
            }
        }

        fn apply(mut state: Self, model: &MtModel, step: MtStep) -> Self {
            state.step(step);
            state.check(model, step);
            state
        }
    }

    struct DarwinMtSession(MtSession);

    impl StateMachineTest for DarwinMtSession {
        type SystemUnderTest = Self;
        type Reference = MtModel;

        fn init_test(_model: &MtModel) -> Self {
            let mut harness = watch_harness_with(1, TargetPersonality::DarwinMach);
            let leader = harness.threads[0];
            harness.start_continue();
            Self(MtSession {
                harness,
                leader,
                kill_reply: None,
            })
        }

        fn apply(mut state: Self, model: &MtModel, step: MtStep) -> Self {
            state.0.step(step);
            state.0.check(model, step);
            state
        }
    }

    prop_state_machine! {
        #![proptest_config(ProptestConfig {
            cases: 512,
            ..ProptestConfig::default()
        })]

        #[test]
        fn multi_thread_waitpid_and_signal_races_preserve_controller_invariants(sequential 1..24 => MtSession);

        #[test]
        fn multi_thread_waitpid_and_signal_races_preserve_invariants_on_darwin_mach(sequential 1..24 => DarwinMtSession);
    }
}
