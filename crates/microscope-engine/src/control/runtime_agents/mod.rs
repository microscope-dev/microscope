use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

const ACK_TIMEOUT: Duration = Duration::from_secs(5);
const AGENT_PAUSE_WAIT: Duration = Duration::from_millis(100);

const NOT_BOOTSTRAPPED: &str = "Python breakpoints on CPython 3.12 and 3.13 need microscope to \
     launch the interpreter, whose launch bootstrap takes the agent; an interpreter it attached \
     to or did not launch has none";

const BOOTSTRAP_TIMED_OUT: &str = "the Python launch bootstrap did not take the agent's request; \
     it runs only where the interpreter imports sitecustomize from PYTHONPATH, which -I, -E, and \
     -S prevent";

const TIMED_OUT: &str =
    "runtime agent acknowledgement timed out; configuration remains unconfirmed";

const AWAITING: &str = "waiting for the runtime agent to acknowledge its configuration";

use super::runtimes::BoundRuntime;
use super::{Controller, Edit, debug_pid, debug_thread_id};
use crate::RuntimeId;
use crate::runtime_model::{
    AgentFailure, AgentRequestTicket, AgentRetirement, AgentRetirementProof, Arming, HookPlace,
};
use crate::target::traits::AgentFiles;
use crate::target::traits::LiveTraceOps;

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
    eval: Option<crate::runtime_model::RuntimeEval>,
    exceptions: microscope_runtimes::ExceptionStops,
}

impl From<&Arming<'_>> for Desired {
    fn from(arming: &Arming<'_>) -> Self {
        Self {
            breakpoints: arming.breakpoints.to_vec(),
            step: arming.step.cloned(),
            assignment: arming.assignment.cloned(),
            eval: arming.eval.cloned(),
            exceptions: arming.exceptions.clone(),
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

    const fn commands(&self) -> bool {
        (matches!(self.state, State::Ready) && self.library.is_some()) || self.replaceable()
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

    pub(super) const fn needs_loader_hook(&self) -> bool {
        matches!(
            &self.state,
            State::Awaiting(Request {
                source: Some(_),
                ..
            })
        )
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

/// If a bootstrapped Python 3.12/3.13 process exits while its bootstrap request
/// is still unread in the FIFO (so `sitecustomize` never ran), replace the
/// generic awaiting message with the specific bootstrap diagnostic before
/// pending breakpoint reasons are frozen for the exit warning.
pub(super) fn note_unread_bootstrap_on_exit<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };
    let Some(Ok(launch)) = inferior.runtimes.python_launch.as_ref() else {
        return;
    };
    for (&runtime, installation) in &mut inferior.runtimes.agents {
        if let State::Awaiting(Request {
            source:
                Some(Source {
                    bootstrap: Some(path),
                    ..
                }),
            timer,
        }) = &mut installation.state
            && launch.withdraw(path).unwrap_or(false)
        {
            *timer = Timer::Expired;
            inferior
                .traps
                .managed
                .unarmed
                .insert(runtime, BOOTSTRAP_TIMED_OUT.into());
        }
    }
}

pub(in crate::control) fn interrupt_agents<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> bool {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return false;
    };
    if inferior.runtimes.agent_pause.take().is_some() {
        for installation in inferior.runtimes.agents.values() {
            if let Some(files) = installation.files.as_ref() {
                files.cancel_pause();
            }
        }
        return false;
    }
    let mut asked = false;
    for installation in inferior.runtimes.agents.values() {
        if installation.ready()
            && let Some(files) = installation.files.as_ref()
            && files.wake_pause()
        {
            asked = true;
        }
    }
    if asked {
        inferior.runtimes.agent_pause = Some(Instant::now() + AGENT_PAUSE_WAIT);
    }
    asked
}

pub(in crate::control) fn clear_agent_pause<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };
    if inferior.runtimes.agent_pause.take().is_some() {
        for installation in inferior.runtimes.agents.values() {
            if let Some(files) = installation.files.as_ref() {
                files.cancel_pause();
            }
        }
    }
}

pub(in crate::control) fn agent_pause_expired<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    now: Instant,
) -> crate::Result<()> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };
    if inferior
        .runtimes
        .agent_pause
        .is_none_or(|deadline| deadline > now)
    {
        return Ok(());
    }
    inferior.runtimes.agent_pause = None;
    for installation in inferior.runtimes.agents.values() {
        if let Some(files) = installation.files.as_ref() {
            files.cancel_pause();
        }
    }
    if inferior.run.execution().is_none() {
        return Ok(());
    }
    super::run_control::pause_natively(ctrl)
}
pub fn agent_timeout<P: LiveTraceOps>(ctrl: &mut Controller<P>, now: Instant) -> crate::Result<()> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };
    let mut expired = None;

    for (&runtime, installation) in &mut inferior.runtimes.agents {
        if let Some(reason) = installation.expire(now) {
            let reason: Arc<str> = installation
                .files
                .as_ref()
                .and_then(|files| files.init_error())
                .map_or_else(
                    || Arc::from(reason),
                    |detail| format!("Python agent initialization failed: {detail}").into(),
                );
            inferior
                .traps
                .managed
                .unarmed
                .insert(runtime, Arc::clone(&reason));
            expired = Some(reason);
        }
    }

    let Some(reason) = expired else {
        return Ok(());
    };
    let Some(thread) = inferior.threads.keys().next().copied() else {
        return Ok(());
    };

    super::breakpoints::publish_breakpoints_changed(ctrl);

    super::run_control::raise_barrier(
        ctrl,
        thread,
        crate::StopReason::RuntimeEvent {
            description: reason,
        },
    )
}
pub(super) fn prepare_agents_for_detach<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
) -> Result<(), Arc<str>> {
    let runtimes = ctrl
        .session
        .inferior()
        .map(|inferior| {
            crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
        })
        .unwrap_or_default();
    let mut problems = Vec::new();

    for bound in runtimes {
        let Some(mut installation) = ctrl
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.runtimes.agents.remove(&bound.id))
        else {
            continue;
        };

        if let Err(reason) = disarm_agent(ctrl, &bound, &mut installation) {
            problems.push(reason.to_string());
        }
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(problems.join("; ").into())
    }
}
fn disarm_agent<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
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
        retire_agent_source(ctrl, bound, installation, AgentRetirementProof::Cancel)?;
    } else if let Some(library) = installation.library.as_deref() {
        let inferior = ctrl.session.inferior().ok_or("the process is gone")?;
        let agent = bound.model.agent().ok_or("the runtime has no agent")?;
        let control = owned_agent_symbol(ctrl, inferior, library, agent.control_symbol())
            .ok_or("the owned agent control symbol is unavailable at detach")?;

        let arming = Arming {
            breakpoints: &[],
            step: None,
            assignment: None,
            eval: None,
            exceptions: microscope_runtimes::ExceptionStops::NONE,
        };

        let writes = crate::inspect::runtimes::with_runtime_stop(
            &ctrl.target_view(),
            &ctrl.process_view(inferior),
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
        super::writes::write_for_runtime(ctrl, &writes)?;
        if let Some(files) = installation.files.as_ref() {
            files.wake();
        }
    }

    if let Some(files) = installation.files.as_mut() {
        files.close()?;
    }
    Ok(())
}
pub(super) fn validate_agent_resume<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    scope: crate::ResumeScope,
) -> crate::Result<()> {
    if matches!(scope, crate::ResumeScope::Process(_)) {
        return Ok(());
    }
    let Some(inferior) = ctrl.session.inferior() else {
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
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
    {
        if inferior
            .runtimes
            .agents
            .get(&bound.id)
            .is_some_and(|installation| match installation.state {
                State::Awaiting(_) => true,
                State::Ready => installation.active(),
                State::Waiting | State::Refused(_) => false,
            })
            && bound
                .model
                .agent()
                .is_some_and(crate::runtime_model::RuntimeAgent::process_scope_required)
        {
            return Err(crate::Error::RuntimeResumeUnsupported("free-threaded monitoring requires a process-wide resume for cooperation from every interpreter thread".into()));
        }
    }

    Ok(())
}
pub(super) fn arm_agent<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    bound: &BoundRuntime,
    arming: &Arming<'_>,
) -> Result<(), Arc<str>> {
    super::writes::write_for_runtime(ctrl, &[])?;
    let inferior = ctrl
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
        None => match configure_agent(ctrl, bound, arming, &mut installation) {
            Ok(()) => {
                installation.sent = Some(wanted);
                Err(AWAITING.into())
            }
            Err(AgentFailure::Initializing | AgentFailure::NoThread) => {
                installation.sent = Some(wanted);
                if let State::Refused(existing) = &installation.state {
                    Err(Arc::clone(existing))
                } else {
                    installation.state = State::Waiting;
                    Err("waiting for an initialized interpreter thread outside the agent".into())
                }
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
    if let Some(inferior) = ctrl.session.inferior_mut() {
        if inferior.run.is_running() {
            installation.start_deadline(Instant::now());
        }
        inferior.runtimes.agents.insert(bound.id, installation);
    }

    super::language_exceptions::sync_runtime_hooks(ctrl)
        .map_err(|error| Arc::<str>::from(error.to_string()))?;

    result
}
#[expect(
    clippy::too_many_lines,
    reason = "one publication boundary preserves request ownership across partial writes"
)]
fn configure_agent<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    bound: &BoundRuntime,
    arming: &Arming<'_>,
    installation: &mut Installation,
) -> Result<(), AgentFailure> {
    let agent = bound.model.agent().ok_or("the runtime has no agent")?;
    let inferior = ctrl.session.inferior().ok_or("the process is gone")?;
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
        let control = owned_agent_symbol(ctrl, inferior, library, agent.control_symbol())
            .ok_or("the owned agent control symbol is unavailable")?;
        let writes = crate::inspect::runtimes::with_runtime_stop(
            &ctrl.target_view(),
            &ctrl.process_view(inferior),
            bound,
            inferior.memory_thread(),
            |stop| agent.command(stop, control, installation.sequence, generation, arming),
        )?;
        return publish_agent_command(ctrl, bound, installation, generation, next, &writes);
    }

    let preferred = inferior
        .run
        .stop()
        .and_then(|stop| stop.selected_thread)
        .map(debug_thread_id);

    let thread = crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        bound,
        inferior.memory_thread(),
        |stop| agent.eligible_thread(stop, preferred, arming),
    )?;

    let process = ctrl
        .ptrace
        .target_process_id(inferior.tgid, inferior.main_thread)?;
    let reader = debug_pid(thread).map_err(|error| Arc::<str>::from(error.to_string()))?;

    if let Some(files) = installation.files.as_mut() {
        files.anchor(reader)?;
    } else {
        installation.files = Some(ctrl.ptrace.agent_files(inferior.tgid, &agent.library())?);
    }

    let files = installation
        .files
        .as_mut()
        .ok_or("the agent files are missing")?;
    let library = files.library()?.to_owned();

    let source = crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        bound,
        inferior.memory_thread(),
        |stop| agent.script(stop, &library, generation, process, arming),
    )?;
    let path = files.script(generation, &source)?;

    let prepared = crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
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
            Some(Ok(launch)) => super::python_launch::bootstrap_blocking_flag(inferior.tgid)
                .map_or_else(
                    || launch.request(&path),
                    |flag| {
                        Err(format!(
                            "the Python launch bootstrap did not run because CPython was started \
                             with -{flag}; CPython 3.12 and 3.13 breakpoints need sitecustomize \
                             from PYTHONPATH, which -I, -E, and -S prevent (run without -{flag} \
                             or use Python 3.14+)"
                        )
                        .into())
                    },
                ),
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

    if let Err(reason) = super::writes::write_for_runtime(ctrl, &prepared.writes) {
        if let Err(cleanup) =
            retire_agent_source(ctrl, bound, installation, AgentRetirementProof::Unresumed)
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
fn publish_agent_command<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    bound: &BoundRuntime,
    installation: &mut Installation,
    generation: u64,
    next: u64,
    writes: &[crate::runtime_model::RuntimeWrite],
) -> Result<(), AgentFailure> {
    let publication = writes
        .last()
        .ok_or("the agent command has no publication write")?;
    let result = super::writes::write_for_runtime(ctrl, writes);
    installation.next = next;

    if let Err(reason) = &result {
        let inferior = ctrl.session.inferior().ok_or("the process is gone")?;
        let mut held = vec![0; publication.expected.len()];
        let readable = crate::inspect::runtimes::with_runtime_stop(
            &ctrl.target_view(),
            &ctrl.process_view(inferior),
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
    if result.is_ok()
        && let Some(files) = installation.files.as_ref()
    {
        files.wake();
    }
    result.map_err(AgentFailure::from)
}
fn retire_agent_source<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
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
    withdraw_bootstrap(ctrl, source, proof)?;

    let inferior = ctrl.session.inferior().ok_or("the process is gone")?;
    let retirement = crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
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

    super::writes::write_for_runtime(ctrl, &writes)?;
    installation
        .files
        .as_mut()
        .ok_or("the agent files are missing")?
        .acknowledge(generation)
}
fn withdraw_bootstrap<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    source: &mut Source,
    proof: AgentRetirementProof,
) -> Result<(), Arc<str>> {
    let Some(path) = source.bootstrap.as_deref() else {
        return Ok(());
    };
    if proof != AgentRetirementProof::Acknowledged {
        let launch = match ctrl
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
pub(super) fn queue_agent_report<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    generation: u64,
    failure: Option<Arc<str>>,
) -> Result<bool, Arc<str>> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(false);
    };
    let Some(installation) = inferior.runtimes.agents.get(&runtime) else {
        return Ok(true);
    };
    if installation.generation != Some(generation) {
        return Ok(false);
    }

    super::internal_stops::begin_internal_stop(ctrl)
        .map_err(|error| Arc::<str>::from(error.to_string()))?;

    let barrier = ctrl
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
pub(super) fn apply_agent_report<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    generation: u64,
    failure: Option<&Arc<str>>,
) {
    if let Err(description) = agent_report(ctrl, runtime, generation, failure)
        && let Some(barrier) = ctrl
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.run.barrier_mut())
    {
        barrier.offer(None, crate::StopReason::RuntimeEvent { description });
    }

    if super::managed::sync_runtime_arming(ctrl) {
        super::breakpoints::publish_breakpoints_changed(ctrl);
    }
}
fn agent_report<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    generation: u64,
    failure: Option<&Arc<str>>,
) -> Result<bool, Arc<str>> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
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
            let inferior = ctrl.session.inferior().ok_or("the process is gone")?;
            let bound = crate::inspect::runtimes::runtimes(
                &ctrl.target_view(),
                &ctrl.process_view(inferior),
            )
            .into_iter()
            .find(|bound| bound.id == runtime)
            .ok_or("the runtime is no longer loaded")?;
            retire_agent_source(
                ctrl,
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

    if let Some(inferior) = ctrl.session.inferior_mut() {
        inferior.runtimes.agents.insert(runtime, installation);
        if matches!(result, Ok(true)) {
            inferior.traps.managed.mark_stale(runtime);
        }
    }
    result
}
pub(super) fn agent_takes_commands<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    runtime: RuntimeId,
) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.runtimes.agents.get(&runtime))
        .is_some_and(|installation| {
            installation.library.is_some()
                && (matches!(installation.state, State::Ready) || installation.replaceable())
        })
}
pub(super) fn agent_eval_sent<P: LiveTraceOps>(ctrl: &Controller<P>, runtime: RuntimeId) -> bool {
    let Some(inferior) = ctrl.session.inferior() else {
        return false;
    };
    let eval = inferior
        .steps
        .runtime_eval
        .as_ref()
        .filter(|(evaluating, _)| *evaluating == runtime)
        .map(|(_, eval)| eval);

    inferior
        .runtimes
        .agents
        .get(&runtime)
        .is_some_and(|installation| {
            matches!(
                installation.state,
                State::Awaiting(Request { source: None, .. })
            ) && !installation.expired()
                && eval.is_some()
                && installation
                    .sent
                    .as_ref()
                    .and_then(|sent| sent.eval.as_ref())
                    == eval
        })
}

pub(super) fn agent_assignment_sent<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    runtime: RuntimeId,
) -> bool {
    let Some(inferior) = ctrl.session.inferior() else {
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
pub(super) fn agent_step_sent<P: LiveTraceOps>(ctrl: &Controller<P>, runtime: RuntimeId) -> bool {
    let Some(inferior) = ctrl.session.inferior() else {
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
pub(super) fn agent_entry<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
) -> Result<(), Arc<str>> {
    if let Some(inferior) = ctrl.session.inferior_mut() {
        inferior.traps.managed.mark_stale(runtime);
    }
    super::internal_stops::queue_internal_edit(ctrl, Edit::ArmAgents)
        .map_err(|error| error.to_string().into())
}
pub(super) fn agent_entry_hooks<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    bound: &BoundRuntime,
) -> Vec<HookPlace> {
    let Some(inferior) = ctrl.session.inferior() else {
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
    let breakpoints = inferior
        .traps
        .managed
        .arms(bound.id, &ctrl.traps.breakpoints);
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
        eval: inferior
            .steps
            .runtime_eval
            .as_ref()
            .filter(|(runtime, _)| *runtime == bound.id)
            .map(|(_, eval)| eval),
        exceptions: ctrl.runtimes.exception_stops.clone().into_runtime(),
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
pub(super) fn arm_new_agents<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let Some(inferior) = ctrl.session.inferior() else {
        return;
    };
    let new = crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
        .into_iter()
        .filter(|runtime| {
            runtime.model.agent().is_some() && !inferior.runtimes.agents.contains_key(&runtime.id)
        })
        .map(|runtime| runtime.id)
        .collect::<Vec<_>>();

    if let Some(inferior) = ctrl.session.inferior_mut() {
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
fn owned_agent_symbol<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    inferior: &super::Inferior,
    library: &str,
    name: &str,
) -> Option<crate::VirtualAddress> {
    crate::inspect::runtimes::loaded_images(&ctrl.target_view(), &ctrl.process_view(inferior))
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

#[cfg(test)]
mod tests;
