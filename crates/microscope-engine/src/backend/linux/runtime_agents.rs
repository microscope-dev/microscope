use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

const ACK_TIMEOUT: Duration = Duration::from_secs(5);

const NOT_BOOTSTRAPPED: &str = "Python breakpoints on CPython 3.12 and 3.13 need microscope to \
     launch the interpreter, whose launch bootstrap takes the agent; an interpreter it attached \
     to or did not launch has none";

const BOOTSTRAP_TIMED_OUT: &str = "the Python launch bootstrap did not take the agent's request; \
     it runs only where the interpreter imports sitecustomize from PYTHONPATH, which -I, -E, and \
     -S prevent";

const TIMED_OUT: &str =
    "runtime agent acknowledgement timed out; configuration remains unconfirmed";

const AWAITING: &str = "waiting for the runtime agent to acknowledge its configuration";

use super::agent_files::AgentFiles;
use super::native::LinuxTraceOps;
use super::runtimes::BoundRuntime;
use super::{Controller, Edit, debug_pid, debug_thread_id};
use crate::RuntimeId;
use crate::runtime_model::{
    AgentFailure, AgentRequestTicket, AgentRetirement, AgentRetirementProof, Arming, HookPlace,
    TargetProcessId,
};

#[derive(Debug)]
pub(super) struct Installation {
    files: Option<Box<dyn AgentFiles>>,
    library: Option<Arc<str>>,

    next: u64,

    generation: Option<u64>,

    sequence: u64,

    sent: Option<Desired>,

    confirmed: BTreeSet<u64>,

    state: State,
}

#[derive(Debug)]
enum State {
    Waiting,

    Awaiting(Request),

    Ready,

    Refused(Arc<str>),
}

#[derive(Debug)]
struct Request {
    source: Option<Source>,
    timer: Timer,
}

#[derive(Debug)]
struct Source {
    ticket: Arc<dyn AgentRequestTicket>,
    thread: crate::ThreadId,

    bootstrap: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Timer {
    Unread,
    Paused(Duration),
    Running(Instant),
    Expired,
}

impl Request {
    const fn waiting(&self) -> &'static str {
        match (self.timer, &self.source) {
            (
                Timer::Expired,
                Some(Source {
                    bootstrap: Some(_), ..
                }),
            ) => BOOTSTRAP_TIMED_OUT,
            (Timer::Expired, _) => TIMED_OUT,
            _ => AWAITING,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Desired {
    breakpoints: Vec<crate::runtime_model::ManagedArm>,
    step: Option<crate::runtime_model::RuntimeStep>,
    assignment: Option<crate::runtime_model::RuntimeAssignment>,
    exceptions: crate::ExceptionStops,
}

impl From<&Arming<'_>> for Desired {
    fn from(arming: &Arming<'_>) -> Self {
        Self {
            breakpoints: arming.breakpoints.to_vec(),
            step: arming.step.cloned(),
            assignment: arming.assignment.cloned(),
            exceptions: arming.exceptions,
        }
    }
}

impl Installation {
    fn new() -> Self {
        Self {
            files: None,
            library: None,
            next: 1,
            generation: None,
            sequence: 0,
            sent: None,
            confirmed: BTreeSet::new(),
            state: State::Waiting,
        }
    }

    fn publish(&mut self, generation: u64, source: Option<Source>) {
        self.generation = Some(generation);
        self.state = State::Awaiting(Request {
            source,
            timer: Timer::Unread,
        });
    }

    pub(super) const fn deadline(&self) -> Option<Instant> {
        match self.state {
            State::Awaiting(Request {
                timer: Timer::Running(deadline),
                ..
            }) => Some(deadline),
            _ => None,
        }
    }

    pub(super) fn start_deadline(&mut self, now: Instant) {
        if let State::Awaiting(request) = &mut self.state {
            request.timer = match request.timer {
                Timer::Unread => Timer::Running(now + ACK_TIMEOUT),
                Timer::Paused(left) => Timer::Running(now + left),
                running_or_expired => running_or_expired,
            };
        }
    }

    pub(super) fn pause_deadline(&mut self, now: Instant) {
        if let State::Awaiting(request) = &mut self.state
            && let Timer::Running(deadline) = request.timer
        {
            request.timer = Timer::Paused(deadline.saturating_duration_since(now));
        }
    }

    fn expire(&mut self, now: Instant) -> Option<&'static str> {
        let State::Awaiting(request) = &mut self.state else {
            return None;
        };
        if !matches!(request.timer, Timer::Running(deadline) if deadline <= now) {
            return None;
        }

        request.timer = Timer::Expired;
        Some(request.waiting())
    }

    const fn expired(&self) -> bool {
        matches!(
            self.state,
            State::Awaiting(Request {
                timer: Timer::Expired,
                ..
            })
        )
    }

    const fn replaceable(&self) -> bool {
        matches!(
            self.state,
            State::Awaiting(Request {
                source: None,
                timer: Timer::Unread,
            })
        )
    }

    fn settled(&self, wanted: &Desired) -> Option<Result<(), Arc<str>>> {
        let sent = self.sent.as_ref() == Some(wanted);

        match &self.state {
            State::Awaiting(request) => {
                let back = request.source.is_none()
                    && request.timer != Timer::Expired
                    && wanted.step.as_ref().is_some_and(|step| step.returning)
                    && self.sent.as_ref().and_then(|sent| sent.step.as_ref())
                        != wanted.step.as_ref();

                ((!self.replaceable() && !back) || sent).then(|| Err(request.waiting().into()))
            }
            State::Ready if sent => Some(Ok(())),
            State::Refused(reason) if sent => Some(Err(Arc::clone(reason))),
            State::Waiting | State::Ready | State::Refused(_) => None,
        }
    }

    fn commands(&self) -> bool {
        (matches!(self.state, State::Ready) && self.active()) || self.replaceable()
    }

    fn active(&self) -> bool {
        self.sent
            .as_ref()
            .is_some_and(|sent| !sent.breakpoints.is_empty() || sent.step.is_some())
    }

    const fn ready(&self) -> bool {
        matches!(self.state, State::Ready) && self.library.is_some()
    }

    pub(super) const fn needs_entry(&self) -> bool {
        matches!(self.state, State::Waiting)
    }

    pub(super) fn confirms(&self, number: u64) -> bool {
        let holds = match &self.state {
            State::Ready => true,
            State::Awaiting(request) => request.timer != Timer::Expired,
            State::Waiting | State::Refused(_) => false,
        };
        holds && self.confirmed.contains(&number)
    }

    pub(super) fn check_invariants(&self, runtime: RuntimeId) {
        debug_assert!(
            matches!(self.state, State::Waiting | State::Refused(_)) || self.generation.is_some(),
            "runtime {runtime}'s agent awaits or acknowledged a request never published"
        );
        debug_assert!(
            self.generation
                .is_none_or(|generation| generation < self.next)
                && self.sequence < self.next,
            "runtime {runtime}'s agent holds a generation it has yet to be given"
        );
        debug_assert!(
            !matches!(
                self.state,
                State::Awaiting(Request {
                    source: Some(_),
                    ..
                })
            ) || (self.files.is_some() && self.library.is_some()),
            "runtime {runtime}'s agent awaits a source request without its files"
        );
    }
}

impl super::Inferior {
    pub(super) fn retire_agents_after_exit(&mut self) -> Result<(), Arc<str>> {
        let mut problems = Vec::new();
        for (_, mut installation) in std::mem::take(&mut self.runtimes.agents) {
            if let Some(files) = installation.files.as_mut()
                && let Err(reason) = files.close_after_target_exit()
            {
                problems.push(reason.to_string());
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; ").into())
        }
    }
}

impl<P: LinuxTraceOps> Controller<P> {
    pub(super) fn agent_timeout(&mut self, now: Instant) -> crate::Result<()> {
        let Some(inferior) = self.session.inferior_mut() else {
            return Ok(());
        };
        let mut expired = None;

        for (&runtime, installation) in &mut inferior.runtimes.agents {
            if let Some(reason) = installation.expire(now) {
                inferior
                    .traps
                    .managed
                    .unarmed
                    .insert(runtime, reason.into());
                expired = Some(reason);
            }
        }

        let Some(reason) = expired else {
            return Ok(());
        };
        let Some(thread) = inferior.threads.keys().next().copied() else {
            return Ok(());
        };

        self.publish_breakpoints_changed();

        self.raise_barrier(
            thread,
            crate::StopReason::RuntimeEvent {
                description: reason.into(),
            },
        )
    }

    pub(super) fn prepare_agents_for_detach(&mut self) -> Result<(), Arc<str>> {
        let runtimes = self
            .session
            .inferior()
            .map(|inferior| {
                crate::inspect::runtimes::runtimes(
                    &self.target_view(),
                    &self.process_view(inferior),
                )
            })
            .unwrap_or_default();
        let mut problems = Vec::new();

        for bound in runtimes {
            let Some(mut installation) = self
                .session
                .inferior_mut()
                .and_then(|inferior| inferior.runtimes.agents.remove(&bound.id))
            else {
                continue;
            };

            if let Err(reason) = self.disarm_agent(&bound, &mut installation) {
                problems.push(reason.to_string());
            }
        }
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; ").into())
        }
    }

    fn disarm_agent(
        &mut self,
        bound: &BoundRuntime,
        installation: &mut Installation,
    ) -> Result<(), Arc<str>> {
        if matches!(
            installation.state,
            State::Awaiting(Request {
                source: Some(_),
                ..
            })
        ) {
            self.retire_agent_source(bound, installation, AgentRetirementProof::Cancel)?;
        } else if let Some(library) = installation.library.as_deref() {
            let inferior = self.session.inferior().ok_or("the process is gone")?;
            let agent = bound.model.agent().ok_or("the runtime has no agent")?;
            let control = self
                .owned_agent_symbol(inferior, library, agent.control_symbol())
                .ok_or("the owned agent control symbol is unavailable at detach")?;

            let arming = Arming {
                breakpoints: &[],
                step: None,
                assignment: None,
                exceptions: crate::ExceptionStops::default(),
            };

            let writes = crate::inspect::runtimes::with_runtime_stop(
                &self.target_view(),
                &self.process_view(inferior),
                bound,
                inferior.memory_thread(),
                |stop| {
                    agent.command(
                        stop,
                        control,
                        installation.sequence,
                        installation.next,
                        &arming,
                    )
                },
            )?;
            self.write_for_runtime(&writes)?;
        }

        if let Some(files) = installation.files.as_mut() {
            files.close()?;
        }
        Ok(())
    }

    pub(super) fn validate_agent_resume(&self, scope: crate::ResumeScope) -> crate::Result<()> {
        if matches!(scope, crate::ResumeScope::Process(_)) {
            return Ok(());
        }
        let Some(inferior) = self.session.inferior() else {
            return Ok(());
        };

        if let crate::ResumeScope::Thread(thread) = scope
            && inferior.runtimes.agents.values().any(|installation| {
                matches!(
                    &installation.state,
                    State::Awaiting(Request { source: Some(source), .. })
                        if source.bootstrap.is_some() || source.thread != thread
                )
            })
        {
            return Err(crate::Error::RuntimeResumeUnsupported(
                "the outstanding source request belongs to a different interpreter thread".into(),
            ));
        }

        for bound in
            crate::inspect::runtimes::runtimes(&self.target_view(), &self.process_view(inferior))
        {
            if inferior.runtimes.agents.get(&bound.id).is_some_and(
                |installation| match installation.state {
                    State::Awaiting(_) => true,
                    State::Ready => installation.active(),
                    State::Waiting | State::Refused(_) => false,
                },
            ) && bound
                .model
                .agent()
                .is_some_and(crate::runtime_model::RuntimeAgent::process_scope_required)
            {
                return Err(crate::Error::RuntimeResumeUnsupported("free-threaded monitoring requires a process-wide resume for cooperation from every interpreter thread".into()));
            }
        }

        Ok(())
    }

    pub(super) fn arm_agent(
        &mut self,
        bound: &BoundRuntime,
        arming: &Arming<'_>,
    ) -> Result<(), Arc<str>> {
        self.write_for_runtime(&[])?;
        let inferior = self
            .session
            .inferior_mut()
            .ok_or_else(|| Arc::<str>::from("the process is gone"))?;
        let previous = inferior.runtimes.agents.remove(&bound.id);
        let asked = bound
            .model
            .agent()
            .is_some_and(|agent| agent.wanted(arming));
        if previous.is_none() && !asked {
            return Ok(());
        }

        let mut installation = previous.unwrap_or_else(Installation::new);
        let wanted = Desired::from(arming);
        let replaceable = installation.replaceable();

        let result = match installation.settled(&wanted) {
            Some(settled) => settled,
            None => match self.configure_agent(bound, arming, &mut installation) {
                Ok(()) => {
                    installation.sent = Some(wanted);
                    Err(AWAITING.into())
                }
                Err(AgentFailure::Initializing | AgentFailure::NoThread) => {
                    installation.sent = Some(wanted);
                    installation.state = State::Waiting;
                    Err("waiting for an initialized interpreter thread outside the agent".into())
                }
                Err(reason) => {
                    let reason: Arc<str> = reason.to_string().into();
                    if !matches!(installation.state, State::Ready) && !replaceable {
                        installation.sent = Some(wanted);
                        if !matches!(installation.state, State::Awaiting(_)) {
                            installation.state = State::Refused(Arc::clone(&reason));
                        }
                    }
                    Err(reason)
                }
            },
        };
        if let Some(inferior) = self.session.inferior_mut() {
            if inferior.run.is_running() {
                installation.start_deadline(Instant::now());
            }
            inferior.runtimes.agents.insert(bound.id, installation);
        }

        self.sync_runtime_hooks()
            .map_err(|error| Arc::<str>::from(error.to_string()))?;

        result
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one publication boundary preserves request ownership across partial writes"
    )]
    fn configure_agent(
        &mut self,
        bound: &BoundRuntime,
        arming: &Arming<'_>,
        installation: &mut Installation,
    ) -> Result<(), AgentFailure> {
        let agent = bound.model.agent().ok_or("the runtime has no agent")?;
        let inferior = self.session.inferior().ok_or("the process is gone")?;
        let generation = installation.next;
        let next = generation
            .checked_add(1)
            .ok_or("runtime agent generations are exhausted")?;

        let returning = arming.step.is_some_and(|step| step.returning)
            && installation
                .sent
                .as_ref()
                .and_then(|sent| sent.step.as_ref())
                != arming.step;

        if arming.assignment.is_some() && !installation.commands() && !installation.ready() {
            return Err("the runtime's agent takes an assignment only as a command".into());
        }

        if (installation.commands() || arming.assignment.is_some()) && !returning {
            let library = installation
                .library
                .as_deref()
                .ok_or("the agent library path is missing")?;
            let control = self
                .owned_agent_symbol(inferior, library, agent.control_symbol())
                .ok_or("the owned agent control symbol is unavailable")?;
            let writes = crate::inspect::runtimes::with_runtime_stop(
                &self.target_view(),
                &self.process_view(inferior),
                bound,
                inferior.memory_thread(),
                |stop| agent.command(stop, control, installation.sequence, generation, arming),
            )?;
            return self.publish_agent_command(bound, installation, generation, next, &writes);
        }

        let preferred = inferior
            .run
            .stop()
            .and_then(|stop| stop.selected_thread)
            .map(debug_thread_id);

        let thread = crate::inspect::runtimes::with_runtime_stop(
            &self.target_view(),
            &self.process_view(inferior),
            bound,
            inferior.memory_thread(),
            |stop| agent.eligible_thread(stop, preferred, arming),
        )?;

        let mut identities = self
            .ptrace
            .target_thread_ids(inferior.tgid, &[inferior.tgid])
            .into_iter()
            .filter(|(host, _)| *host == inferior.tgid);
        let (_, target) = identities
            .next()
            .ok_or("the target process's PID namespace identity is unproven")?;
        if identities.next().is_some() {
            return Err("the target process's PID namespace identity is ambiguous".into());
        }
        let process =
            TargetProcessId::new(target.get()).ok_or("the target process id is invalid")?;
        let reader = debug_pid(thread).map_err(|error| Arc::<str>::from(error.to_string()))?;

        if let Some(files) = installation.files.as_mut() {
            files.anchor(reader)?;
        } else {
            installation.files = Some(self.ptrace.agent_files(reader, &agent.library())?);
        }

        let files = installation
            .files
            .as_mut()
            .ok_or("the agent files are missing")?;
        let library = files.library()?.to_owned();

        let source = crate::inspect::runtimes::with_runtime_stop(
            &self.target_view(),
            &self.process_view(inferior),
            bound,
            inferior.memory_thread(),
            |stop| agent.script(stop, &library, generation, process, arming),
        )?;
        let path = files.script(generation, &source)?;

        let prepared = crate::inspect::runtimes::with_runtime_stop(
            &self.target_view(),
            &self.process_view(inferior),
            bound,
            inferior.memory_thread(),
            |stop| agent.inject(stop, &path, thread, arming),
        );
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(reason) => {
                files.acknowledge(generation)?;
                return Err(reason);
            }
        };

        let bootstrap = if prepared.bootstrapped {
            let requested = match inferior.runtimes.python_launch.as_ref() {
                Some(Ok(launch)) => launch.request(&path),
                Some(Err(reason)) => Err(Arc::clone(reason)),
                None => Err(NOT_BOOTSTRAPPED.into()),
            };
            if let Err(reason) = requested {
                files.acknowledge(generation)?;
                return Err(AgentFailure::Refused(reason));
            }
            Some(path)
        } else {
            None
        };

        installation.library = Some(library.into());
        installation.next = next;
        installation.publish(
            generation,
            Some(Source {
                ticket: prepared.ticket,
                thread,
                bootstrap,
            }),
        );

        if let Err(reason) = self.write_for_runtime(&prepared.writes) {
            if let Err(cleanup) =
                self.retire_agent_source(bound, installation, AgentRetirementProof::Unresumed)
            {
                return Err(Arc::<str>::from(format!(
                    "{reason}; preserving the unconfirmed request: {cleanup}"
                ))
                .into());
            }
            installation.state = State::Refused(Arc::clone(&reason));
            if let Some(files) = installation.files.as_mut() {
                files.close()?;
            }
            installation.files = None;
            installation.library = None;
            installation.sequence = 0;
            return Err(reason.into());
        }

        Ok(())
    }

    fn publish_agent_command(
        &mut self,
        bound: &BoundRuntime,
        installation: &mut Installation,
        generation: u64,
        next: u64,
        writes: &[crate::runtime_model::RuntimeWrite],
    ) -> Result<(), AgentFailure> {
        let publication = writes
            .last()
            .ok_or("the agent command has no publication write")?;
        let result = self.write_for_runtime(writes);
        installation.next = next;

        if let Err(reason) = &result {
            let inferior = self.session.inferior().ok_or("the process is gone")?;
            let mut held = vec![0; publication.expected.len()];
            let readable = crate::inspect::runtimes::with_runtime_stop(
                &self.target_view(),
                &self.process_view(inferior),
                bound,
                inferior.memory_thread(),
                |stop| stop.read(publication.address, &mut held),
            );

            if readable && held == publication.expected {
                return Err(Arc::clone(reason).into());
            }

            if readable && held == publication.bytes {
                installation.sequence = generation;
            }
        } else {
            installation.sequence = generation;
        }

        installation.publish(generation, None);
        result.map_err(AgentFailure::from)
    }

    fn retire_agent_source(
        &mut self,
        bound: &BoundRuntime,
        installation: &mut Installation,
        proof: AgentRetirementProof,
    ) -> Result<(), Arc<str>> {
        let generation = installation
            .generation
            .ok_or("the agent generation is missing")?;
        let State::Awaiting(Request {
            source: Some(source),
            ..
        }) = &mut installation.state
        else {
            return Err("no source request is outstanding".into());
        };
        self.withdraw_bootstrap(source, proof)?;

        let inferior = self.session.inferior().ok_or("the process is gone")?;
        let retirement = crate::inspect::runtimes::with_runtime_stop(
            &self.target_view(),
            &self.process_view(inferior),
            bound,
            inferior.memory_thread(),
            |stop| source.ticket.retire(stop, proof),
        )?;
        let AgentRetirement::Retired(writes) = retirement else {
            return Err(if proof == AgentRetirementProof::Cancel {
                "preserving Python agent files: source consumption is unconfirmed at detach"
            } else {
                "the acknowledged source could not be retired"
            }
            .into());
        };

        self.write_for_runtime(&writes)?;
        installation
            .files
            .as_mut()
            .ok_or("the agent files are missing")?
            .acknowledge(generation)
    }

    fn withdraw_bootstrap(
        &self,
        source: &mut Source,
        proof: AgentRetirementProof,
    ) -> Result<(), Arc<str>> {
        let Some(path) = source.bootstrap.as_deref() else {
            return Ok(());
        };
        if proof != AgentRetirementProof::Acknowledged {
            let launch = match self
                .session
                .inferior()
                .and_then(|inferior| inferior.runtimes.python_launch.as_ref())
            {
                Some(Ok(launch)) => launch,
                Some(Err(reason)) => return Err(Arc::clone(reason)),
                None => return Err(NOT_BOOTSTRAPPED.into()),
            };
            if !launch.withdraw(path)? {
                return Err(
                    "the Python launch bootstrap took the request, which may yet run; \
                     its configuration remains unconfirmed"
                        .into(),
                );
            }
        }

        source.bootstrap = None;
        Ok(())
    }

    pub(super) fn queue_agent_report(
        &mut self,
        runtime: RuntimeId,
        generation: u64,
        failure: Option<Arc<str>>,
    ) -> Result<bool, Arc<str>> {
        let Some(inferior) = self.session.inferior() else {
            return Ok(false);
        };
        let Some(installation) = inferior.runtimes.agents.get(&runtime) else {
            return Ok(true);
        };
        if installation.generation != Some(generation) {
            return Ok(false);
        }

        self.begin_internal_stop()
            .map_err(|error| Arc::<str>::from(error.to_string()))?;

        let barrier = self
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.run.barrier_mut())
            .ok_or("the report has no all-stop barrier")?;
        barrier.queue(Edit::AgentReport {
            runtime,
            generation,
            failure,
        });

        Ok(true)
    }

    pub(super) fn apply_agent_report(
        &mut self,
        runtime: RuntimeId,
        generation: u64,
        failure: Option<&Arc<str>>,
    ) {
        if let Err(description) = self.agent_report(runtime, generation, failure)
            && let Some(barrier) = self
                .session
                .inferior_mut()
                .and_then(|inferior| inferior.run.barrier_mut())
        {
            barrier.offer(None, crate::StopReason::RuntimeEvent { description });
        }

        if self.sync_runtime_arming() {
            self.publish_breakpoints_changed();
        }
    }

    fn agent_report(
        &mut self,
        runtime: RuntimeId,
        generation: u64,
        failure: Option<&Arc<str>>,
    ) -> Result<bool, Arc<str>> {
        let Some(inferior) = self.session.inferior_mut() else {
            return Ok(false);
        };
        let Some(mut installation) = inferior.runtimes.agents.remove(&runtime) else {
            return Ok(false);
        };
        let result = (|| {
            if installation.generation != Some(generation) {
                return Ok(false);
            }
            let (awaiting, source) = match &installation.state {
                State::Awaiting(request) => (true, request.source.is_some()),
                _ => (false, false),
            };
            if failure.is_none() && !awaiting {
                return Ok(false);
            }

            if source {
                let inferior = self.session.inferior().ok_or("the process is gone")?;
                let bound = crate::inspect::runtimes::runtimes(
                    &self.target_view(),
                    &self.process_view(inferior),
                )
                .into_iter()
                .find(|bound| bound.id == runtime)
                .ok_or("the runtime is no longer loaded")?;
                self.retire_agent_source(
                    &bound,
                    &mut installation,
                    AgentRetirementProof::Acknowledged,
                )
                .map_err(|error| match failure {
                    Some(reason) => Arc::from(format!("{reason}; {error}")),
                    None => error,
                })?;
            } else if awaiting {
                installation.sequence = generation;
            }

            installation.confirmed = match failure {
                None => installation
                    .sent
                    .iter()
                    .flat_map(|sent| sent.breakpoints.iter().map(|arm| arm.number))
                    .collect(),
                Some(_) => BTreeSet::new(),
            };
            installation.state =
                failure.map_or(State::Ready, |reason| State::Refused(Arc::clone(reason)));

            Ok(true)
        })();

        if let Some(inferior) = self.session.inferior_mut() {
            inferior.runtimes.agents.insert(runtime, installation);
            if matches!(result, Ok(true)) {
                inferior.traps.managed.mark_stale(runtime);
            }
        }
        result
    }

    pub(super) fn agent_takes_commands(&self, runtime: RuntimeId) -> bool {
        self.session
            .inferior()
            .and_then(|inferior| inferior.runtimes.agents.get(&runtime))
            .is_some_and(|installation| {
                installation.library.is_some()
                    && (matches!(installation.state, State::Ready) || installation.replaceable())
            })
    }

    pub(super) fn agent_assignment_sent(&self, runtime: RuntimeId) -> bool {
        let Some(inferior) = self.session.inferior() else {
            return false;
        };
        let assignment = inferior
            .steps
            .runtime_assignment
            .as_ref()
            .filter(|(assigning, _)| *assigning == runtime)
            .map(|(_, assignment)| assignment);

        inferior
            .runtimes
            .agents
            .get(&runtime)
            .is_some_and(|installation| {
                matches!(
                    installation.state,
                    State::Awaiting(Request { source: None, .. })
                ) && !installation.expired()
                    && assignment.is_some()
                    && installation
                        .sent
                        .as_ref()
                        .and_then(|sent| sent.assignment.as_ref())
                        == assignment
            })
    }

    pub(super) fn agent_step_sent(&self, runtime: RuntimeId) -> bool {
        let Some(inferior) = self.session.inferior() else {
            return false;
        };
        let step = inferior
            .steps
            .runtime_step
            .as_ref()
            .filter(|(stepping, _)| *stepping == runtime)
            .map(|(_, step)| step);

        inferior
            .runtimes
            .agents
            .get(&runtime)
            .is_some_and(|installation| {
                matches!(&installation.state, State::Awaiting(request)
                if request.source.is_some() || !step.is_some_and(|step| step.returning))
                    && step.is_some()
                    && installation
                        .sent
                        .as_ref()
                        .and_then(|sent| sent.step.as_ref())
                        == step
            })
    }

    pub(super) fn agent_entry(&mut self, runtime: RuntimeId) -> Result<(), Arc<str>> {
        if let Some(inferior) = self.session.inferior_mut() {
            inferior.traps.managed.mark_stale(runtime);
        }
        self.queue_internal_edit(Edit::ArmAgents)
            .map_err(|error| error.to_string().into())
    }

    pub(super) fn agent_entry_hooks(&self, bound: &BoundRuntime) -> Vec<HookPlace> {
        let Some(inferior) = self.session.inferior() else {
            return Vec::new();
        };
        if inferior
            .runtimes
            .agents
            .get(&bound.id)
            .is_some_and(|agent| !agent.needs_entry())
        {
            return Vec::new();
        }

        let Some(agent) = bound.model.agent() else {
            return Vec::new();
        };
        let breakpoints = inferior.traps.managed.arms(bound.id);
        let arming = Arming {
            breakpoints: &breakpoints,
            step: inferior
                .steps
                .runtime_step
                .as_ref()
                .filter(|(runtime, _)| *runtime == bound.id)
                .map(|(_, step)| step),
            assignment: inferior
                .steps
                .runtime_assignment
                .as_ref()
                .filter(|(runtime, _)| *runtime == bound.id)
                .map(|(_, assignment)| assignment),
            exceptions: self.runtimes.exception_stops,
        };

        if !agent.wanted(&arming) {
            return Vec::new();
        }

        agent
            .entries()
            .iter()
            .copied()
            .map(HookPlace::Own)
            .collect()
    }

    pub(super) fn arm_new_agents(&mut self) {
        let Some(inferior) = self.session.inferior() else {
            return;
        };
        let new =
            crate::inspect::runtimes::runtimes(&self.target_view(), &self.process_view(inferior))
                .into_iter()
                .filter(|runtime| {
                    runtime.model.agent().is_some()
                        && !inferior.runtimes.agents.contains_key(&runtime.id)
                })
                .map(|runtime| runtime.id)
                .collect::<Vec<_>>();

        if let Some(inferior) = self.session.inferior_mut() {
            for runtime in new {
                inferior.traps.managed.mark_stale(runtime);
            }
        }
    }

    pub(super) fn agent_companion_matches(
        inferior: &super::Inferior,
        runtime: RuntimeId,
        image: &crate::ModuleImage,
    ) -> bool {
        inferior
            .runtimes
            .agents
            .get(&runtime)
            .and_then(|agent| agent.library.as_deref())
            .is_none_or(|path| {
                image.path() == std::path::Path::new(path)
                    || std::path::Path::new(path)
                        .strip_prefix("/")
                        .is_ok_and(|suffix| image.path().ends_with(suffix))
            })
    }

    fn owned_agent_symbol(
        &self,
        inferior: &super::Inferior,
        library: &str,
        name: &str,
    ) -> Option<crate::VirtualAddress> {
        crate::inspect::runtimes::loaded_images(&self.target_view(), &self.process_view(inferior))
            .filter(|(_, image)| {
                image.path() == std::path::Path::new(library)
                    || std::path::Path::new(library)
                        .strip_prefix("/")
                        .is_ok_and(|suffix| image.path().ends_with(suffix))
            })
            .find_map(|(module, image)| {
                module
                    .virtual_address(
                        image
                            .symbols_named(name)
                            .find(|symbol| symbol.exported())?
                            .address(),
                    )
                    .ok()
            })
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{ScriptedRuntime, watch_harness};
    use super::*;
    use crate::ExitStatus;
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
        let pid = inferior.tgid;
        inferior
            .runtimes
            .agents
            .insert(RuntimeId::new(0), installation);
        harness.controller.inbox.pending.borrow_mut().push_back(
            super::super::ControllerMessage::Wait(super::super::WaitEvent::Continued(pid)),
        );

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
        let pid = inferior.tgid;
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
        harness.controller.agent_timeout(now).expect("no timeout");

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
        fn anchor(&mut self, _: nix::unistd::Pid) -> Result<(), Arc<str>> {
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
            let pid = inferior.tgid;
            inferior
                .runtimes
                .agents
                .insert(RuntimeId::new(0), installation);
            harness
                .controller
                .handle_terminal(pid, ExitStatus::Code(0))
                .expect("terminal exit");
            assert_eq!(*calls.lock().unwrap(), ["exit"]);
            assert!(harness.controller.session.inferior().is_none());
            let (reply, mut result) = tokio::sync::oneshot::channel();
            harness.controller.begin_shutdown(Some(reply));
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
        let child = nix::unistd::Pid::from_raw(6000);
        let mut installation = awaiting();
        installation.files = Some(Box::new(Files {
            calls: Arc::new(Mutex::new(Vec::new())),
            fail_exit: true,
        }));
        let inferior = harness.controller.session.inferior_mut().expect("inferior");
        let pid = inferior.tgid;
        inferior
            .runtimes
            .agents
            .insert(RuntimeId::new(0), installation);
        inferior.tracked.insert(
            child,
            crate::backend::linux::Tracked::ForkChild {
                sites: Vec::new(),
                vfork: false,
            },
        );
        harness
            .controller
            .handle_terminal(pid, ExitStatus::Code(0))
            .expect("terminal exit");

        let (reply, mut result) = tokio::sync::oneshot::channel();
        harness.controller.begin_shutdown(Some(reply));
        assert!(result.try_recv().is_err(), "the child is not released yet");

        assert!(
            !harness
                .controller
                .handle_wait(super::super::WaitEvent::Stopped(
                    child,
                    super::super::Signal::SIGSTOP,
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

    fn scripted_agent(harness: &super::super::tests::WatchHarness, agent: Agent) -> BoundRuntime {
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
        }
    }

    #[test]
    fn free_threaded_resume_is_restricted_only_while_an_agent_may_be_active() {
        let mut harness = watch_harness(2);
        let calls = Arc::new(Mutex::new(Vec::new()));
        let inferior = harness.controller.session.inferior().unwrap();
        let first = super::super::debug_thread_id(inferior.tgid);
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
            exceptions: crate::ExceptionStops::default(),
        });
        let idle = Some(Desired {
            breakpoints: Vec::new(),
            step: None,
            assignment: None,
            exceptions: crate::ExceptionStops::default(),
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
                harness
                    .controller
                    .validate_agent_resume(crate::ResumeScope::Thread(first))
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
            let thread =
                super::super::debug_thread_id(harness.controller.session.inferior().unwrap().tgid);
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
                exceptions: crate::ExceptionStops::default(),
            };
            let error = harness
                .controller
                .configure_agent(&bound, &arming, &mut installation)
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
                assert!(harness.controller.arm_agent(&bound, &arming).is_err());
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
        let installation = |harness: &super::super::tests::WatchHarness| {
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
        harness.controller.begin_internal_stop().expect("stopping");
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
        let first = super::super::debug_thread_id(inferior.tgid);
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

        let result = harness.controller.begin_execution(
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

        harness
            .controller
            .validate_agent_resume(crate::ResumeScope::Thread(second))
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

            let result =
                harness
                    .controller
                    .publish_agent_command(&bound, &mut installation, 2, 3, &writes);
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
        }
    }

    #[test]
    fn an_agent_steps_only_from_where_it_stopped_the_thread() {
        let mut harness = watch_harness(1);
        let pid = harness.controller.session.inferior().unwrap().tgid;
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

        let refused = harness.controller.begin_runtime_step(
            crate::ProcessId::new(pid.as_raw().cast_unsigned().into()),
            stop,
            pid,
            (bound.id, Some(crate::VirtualAddress::new(0x9000))),
            crate::StepKind::OverSource,
            crate::ResumeScope::Process(crate::ProcessId::new(pid.as_raw().cast_unsigned().into())),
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
            exceptions: crate::ExceptionStops::default(),
        });
        let inferior = harness.controller.session.inferior_mut().unwrap();
        inferior.runtimes.agents.insert(runtime, installation);

        assert!(
            !harness.controller.agent_step_sent(runtime),
            "no step is active"
        );
        let inferior = harness.controller.session.inferior_mut().unwrap();
        inferior.steps.runtime_step = Some((runtime, stepping(1)));
        assert!(harness.controller.agent_step_sent(runtime));
        assert!(!harness.controller.agent_step_sent(RuntimeId::new(4)));
        let inferior = harness.controller.session.inferior_mut().unwrap();
        inferior.steps.runtime_step = Some((runtime, stepping(2)));
        assert!(!harness.controller.agent_step_sent(runtime), "another step");
        let inferior = harness.controller.session.inferior_mut().unwrap();
        inferior.steps.runtime_step = Some((runtime, stepping(1)));
        inferior.runtimes.agents.get_mut(&runtime).unwrap().state = State::Ready;
        assert!(!harness.controller.agent_step_sent(runtime), "acknowledged");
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
        assert!(!harness.controller.agent_report(runtime, 4, None).unwrap());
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
        assert!(harness.controller.agent_report(runtime, 5, None).unwrap());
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
}
