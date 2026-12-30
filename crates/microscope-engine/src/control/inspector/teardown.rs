//! Borrowed inspectors simply disconnect over CDP; debugger-created inspectors wait for
//! startup quiescence and invoke Node's native stop hook so the port is released cleanly.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::ThreadId as Pid;
use serde_json::Value;

use super::{
    InspectorMessage, PauseRequest, bound_runtime, send, send_empty, with_native_inspector,
};
use crate::control::cdp::{Connection, Incoming, RequestId, Session};
use crate::control::node_launch::Ownership;
use crate::control::trap::TrapEvent;
use crate::control::{ActiveExecution, ActiveKind, BreakpointOwner, Controller, Edit};
use crate::target::traits::LiveTraceOps;
use crate::{Error, ExecutionId, Result, ResumeScope, RuntimeId, VirtualAddress};
use microscope_lang_node::inspector_protocol;

#[derive(Debug)]
pub(in crate::control) struct Cleanup {
    runtime: RuntimeId,
    generation: u64,
    identity: Option<(VirtualAddress, Arc<str>)>,
    dispatch: Option<VirtualAddress>,
    return_hook: Option<VirtualAddress>,
    stop: Option<VirtualAddress>,
    message: Vec<u8>,
    deadline: Instant,
    phase: Phase,
}

#[derive(Debug, Clone)]
enum Phase {
    Starting,
    Quiescing,
    Waiting,
    Borrowed(RequestId),
    Closing,
    Captured {
        pid: Pid,
        stack: u64,
        return_stack: u64,
        returns_to: VirtualAddress,
    },
    Returning {
        pid: Pid,
        return_stack: u64,
        returns_to: VirtualAddress,
    },
    Done,
    Failed(Arc<str>),
}

impl Cleanup {
    const fn starting(runtime: RuntimeId, deadline: Instant) -> Self {
        Self {
            runtime,
            generation: 0,
            identity: None,
            dispatch: None,
            return_hook: None,
            stop: None,
            message: Vec::new(),
            deadline,
            phase: Phase::Starting,
        }
    }

    pub(super) fn sites(&self) -> Vec<VirtualAddress> {
        self.dispatch.into_iter().chain(self.return_hook).collect()
    }

    pub(in crate::control) fn deadline(&self) -> Option<Instant> {
        (!matches!(self.phase, Phase::Done | Phase::Failed(_))).then_some(self.deadline)
    }
}

pub(in crate::control) fn inspector_cleanup_running<P: LiveTraceOps>(ctrl: &Controller<P>) -> bool {
    ctrl.session
        .inferior()
        .is_some_and(|inferior| inferior.runtimes.inspectors.cleanup.is_some())
}
pub(super) fn inspector_cleanup_starting<P: LiveTraceOps>(ctrl: &Controller<P>) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.runtimes.inspectors.cleanup.as_ref())
        .is_some_and(|cleanup| matches!(cleanup.phase, Phase::Starting))
}
pub(super) fn capture_inspector_ownership<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let Some(inferior) = ctrl.session.inferior() else {
        return;
    };
    let runtimes =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior));
    for bound in runtimes {
        let Some(inferior) = ctrl.session.inferior() else {
            return;
        };
        let Some(inspector) = inferior.runtimes.inspectors.records.get(&bound.id) else {
            continue;
        };
        if inspector.ownership == Ownership::Borrowed || inspector.owned_agent.is_some() {
            continue;
        }
        let Some(target) = inspector.status.target().cloned() else {
            continue;
        };
        let created = inspector.ownership == Ownership::Created;
        let launched = inferior.origin != crate::control::InferiorOrigin::Attached;
        if !created && launched {
            continue;
        }
        let identity = with_native_inspector(
            ctrl,
            inferior,
            &bound,
            inferior.memory_thread(),
            "the runtime cannot identify its native inspector agent",
            |stop, native| native.inspector_agent(stop),
        );
        let Ok(Some((agent, id))) = identity else {
            continue;
        };
        if id != target {
            continue;
        }
        let ownership = if created {
            Ownership::Created
        } else {
            Ownership::Borrowed
        };
        if let Some(inspector) = ctrl
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.runtimes.inspectors.records.get_mut(&bound.id))
        {
            inspector.ownership = ownership;
            if ownership == Ownership::Created {
                inspector.owned_agent = Some(agent);
            }
        }
    }
}
pub(in crate::control) fn begin_inspector_cleanup<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
) -> Result<bool> {
    if inspector_cleanup_running(ctrl) && !inspector_cleanup_starting(ctrl) {
        return Ok(true);
    }
    capture_inspector_ownership(ctrl);
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let deadline = inferior.runtimes.inspectors.cleanup.as_ref().map_or_else(
        || Instant::now() + crate::SHUTDOWN_TIMEOUT.saturating_sub(Duration::from_secs(1)),
        |cleanup| cleanup.deadline,
    );
    let owned = inferior
        .runtimes
        .inspectors
        .records
        .iter()
        .filter(|(_, inspector)| {
            inspector.ownership == Ownership::Created || inspector.status.link().is_some()
        })
        .map(|(id, _)| *id)
        .collect::<Vec<_>>();
    let runtime = match owned.as_slice() {
        [] => return Ok(false),
        [runtime] => *runtime,
        _ => {
            return Err(Error::RuntimeAgent(
                "cannot close multiple created Node inspectors safely".into(),
            ));
        }
    };
    let bound = bound_runtime(ctrl, inferior, runtime)
        .ok_or_else(|| Error::RuntimeAgent("the created inspector's image is gone".into()))?;
    let inspector = inferior
        .runtimes
        .inspectors
        .records
        .get(&runtime)
        .ok_or(Error::NotRunning)?;
    let created = inspector.ownership == Ownership::Created;
    let ready = inspector
        .status
        .target()
        .cloned()
        .zip(inspector.status.connected())
        .filter(|_| {
            inspector.ownership != Ownership::Pending
                && (!created || inspector.owned_agent.is_some())
        });
    let Some((target, link)) = ready else {
        return start_inspector_cleanup(ctrl, Cleanup::starting(runtime, deadline));
    };
    let generation = link.generation;
    let native = bound.model.native_inspector().ok_or_else(|| {
        Error::RuntimeAgent("the runtime cannot identify its native inspector agent".into())
    })?;
    let (dispatch, stop) = if created {
        let (dispatch, stop) = native.inspector_close_functions().ok_or_else(|| {
            Error::RuntimeAgent("Node's native inspector close functions are unavailable".into())
        })?;
        (
            Some(bound.module.virtual_address(dispatch)?),
            Some(bound.module.virtual_address(stop)?),
        )
    } else {
        (None, None)
    };
    let identity = crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &bound,
        inferior.memory_thread(),
        |stop| native.inspector_agent(stop),
    )
    .map_err(Error::RuntimeAgent)?;
    let (agent, id) = identity
        .ok_or_else(|| Error::RuntimeAgent("the inspector server is gone before detach".into()))?;
    if id != target || (created && inspector.owned_agent != Some(agent)) {
        return Err(Error::RuntimeAgent(
            "the created inspector's agent or target changed before detach".into(),
        ));
    }
    start_inspector_cleanup(
        ctrl,
        Cleanup {
            generation,
            identity: Some((agent, target)),
            dispatch,
            stop,
            phase: Phase::Waiting,
            ..Cleanup::starting(runtime, deadline)
        },
    )
}
fn start_inspector_cleanup<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    mut cleanup: Cleanup,
) -> Result<bool> {
    super::super::runtime_steps::end_runtime_step(ctrl);
    super::super::breakpoints::remove_all_breakpoints(ctrl)?;
    super::super::watchpoints::remove_all_watchpoints(ctrl)?;
    super::super::language_exceptions::set_exception_stops(ctrl, crate::ExceptionStops::default())?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    if cleanup.stop.is_some()
        && let Some(startup) = inferior
            .runtimes
            .inspectors
            .startup
            .get_mut(&cleanup.runtime)
    {
        startup.begin_drain();
        cleanup.phase = Phase::Quiescing;
    }
    let inspector = inferior
        .runtimes
        .inspectors
        .records
        .get_mut(&cleanup.runtime)
        .ok_or(Error::NotRunning)?;
    inspector.desired.clear();
    inspector.step = None;
    inspector.pausing = "none";
    if !matches!(cleanup.phase, Phase::Starting) {
        release_for_cleanup(inspector)?;
        let link = inspector.status.link().ok_or(Error::NotRunning)?;
        let (id, message) = send_cleanup_probe(&link.connection)?;
        cleanup.message = message;
        if let Some(dispatch) = cleanup.dispatch {
            ctrl.ptrace.install_breakpoint(
                inferior.memory_thread(),
                &mut inferior.traps.breakpoints,
                dispatch,
                BreakpointOwner::InspectorHook,
            )?;
        }
        if cleanup.stop.is_none() {
            cleanup.phase = Phase::Borrowed(id);
        }
    }
    inferior.runtimes.inspectors.cleanup = Some(cleanup);
    inferior.runtimes.inspectors.end_interrupt();
    inferior.next_execution += 1;
    let resume_threads = inferior.threads.keys().copied().collect::<BTreeSet<_>>();
    inferior.run.begin(ActiveExecution {
        id: ExecutionId::new(inferior.next_execution),
        kind: ActiveKind::Continue,
        scope: ResumeScope::Process(crate::control::process_id(inferior.tgid)),
        resume_threads,
    });
    for thread in inferior.threads.values_mut() {
        thread.reason = None;
    }
    install_inspector_startup_hooks(ctrl)?;
    super::super::run_control::advance_execution(ctrl)?;
    Ok(true)
}

fn send_cleanup_probe(connection: &Connection) -> Result<(RequestId, Vec<u8>)> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|error| {
        Error::RuntimeAgent(format!("cannot identify inspector cleanup: {error}").into())
    })?;
    let params = serde_json::json!({"microscopeCleanup": nonce});
    let id = send(
        connection,
        &Session::main(),
        "Runtime.getIsolateId",
        params.clone(),
    )
    .map_err(|error| Error::RuntimeAgent(error.to_string().into()))?;
    let message = serde_json::json!({
        "id": id.number(),
        "method": "Runtime.getIsolateId",
        "params": params,
    })
    .to_string()
    .into_bytes();
    Ok((id, message))
}
fn release_for_cleanup(inspector: &mut super::Inspector) -> Result<()> {
    if inspector.status.link().is_none() {
        return Err(Error::NotRunning);
    }
    let Some((link, isolates)) = inspector.status.connected_mut() else {
        return Ok(());
    };
    for (session, isolate) in isolates {
        for (method, params) in [
            (
                "Debugger.setBreakpointsActive",
                serde_json::json!({"active": false}),
            ),
            (
                "Debugger.setPauseOnExceptions",
                serde_json::json!({"state": "none"}),
            ),
            (
                "Debugger.setSkipAllPauses",
                serde_json::json!({"skip": true}),
            ),
            ("Debugger.resume", serde_json::json!({})),
            ("Runtime.runIfWaitingForDebugger", serde_json::json!({})),
        ] {
            send(&link.connection, session, method, params)
                .map_err(|error| Error::RuntimeAgent(error.to_string().into()))?;
        }
        isolate.paused = None;
        isolate.deferred = None;
        isolate.search = super::arming::Search::default();
        isolate.pause = PauseRequest::None;
        isolate.resuming = false;
    }
    Ok(())
}
pub(super) fn note_inspector_cleanup_hook<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<bool> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(false);
    };
    let Some(cleanup) = inferior.runtimes.inspectors.cleanup.as_ref() else {
        return Ok(false);
    };
    let registers = ctrl.ptrace.registers(pid)?;
    let phase = match &cleanup.phase {
        Phase::Waiting if Some(address) == cleanup.dispatch => {
            let bound = bound_runtime(ctrl, inferior, cleanup.runtime).ok_or(Error::NotRunning)?;
            let matches = with_native_inspector(
                ctrl,
                inferior,
                &bound,
                pid,
                "the runtime cannot read a native inspector message",
                |stop, native| {
                    native.inspector_message_matches(
                        stop,
                        VirtualAddress::new(registers.arguments()[1]),
                        &cleanup.message,
                    )
                },
            )
            .map_err(Error::RuntimeAgent)?;
            if !matches {
                return Ok(false);
            }
            let pending =
                registers.pending_return(|address| ctrl.ptrace.read_word(pid, address))?;
            Phase::Captured {
                pid,
                stack: registers.stack_pointer(),
                return_stack: pending.stack,
                returns_to: pending.returns_to,
            }
        }
        Phase::Returning {
            pid: owner,
            return_stack,
            returns_to,
        } if pid == *owner
            && address == *returns_to
            && registers.stack_pointer() == *return_stack =>
        {
            Phase::Done
        }
        _ => return Ok(false),
    };
    if let Some(cleanup) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.cleanup.as_mut())
    {
        cleanup.phase = phase;
    }
    super::super::internal_stops::queue_internal_edit(ctrl, Edit::InspectorCleanup)?;
    Ok(true)
}
pub(in crate::control) fn apply_inspector_cleanup<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    if let Err(error) =
        progress_inspector_quiescence(ctrl).and_then(|()| redirect_inspector_cleanup(ctrl))
    {
        fail_inspector_cleanup(ctrl, error.to_string().into());
    }
}
fn progress_inspector_quiescence<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    install_inspector_startup_hooks(ctrl)?;
    let Some(cleanup) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.runtimes.inspectors.cleanup.as_ref())
    else {
        return Ok(());
    };
    if !matches!(cleanup.phase, Phase::Quiescing) {
        return Ok(());
    }
    let runtime = cleanup.runtime;
    let agent = cleanup.identity.as_ref().ok_or(Error::NotRunning)?.0;
    if !verify_inspector_startup(ctrl, runtime, agent)? {
        return Ok(());
    }
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let inspector = inferior
        .runtimes
        .inspectors
        .records
        .get(&runtime)
        .ok_or(Error::NotRunning)?;
    let link = inspector.status.link().ok_or(Error::NotRunning)?;
    let (_, message) = send_cleanup_probe(&link.connection)?;
    let cleanup = inferior
        .runtimes
        .inspectors
        .cleanup
        .as_mut()
        .ok_or(Error::NotRunning)?;
    cleanup.message = message;
    cleanup.phase = Phase::Waiting;
    Ok(())
}
fn redirect_inspector_cleanup<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let Some(cleanup) = inferior.runtimes.inspectors.cleanup.as_ref() else {
        return Ok(());
    };
    let Phase::Captured {
        pid,
        stack,
        return_stack,
        returns_to,
    } = cleanup.phase
    else {
        return Ok(());
    };
    if !inspector_startup_verified(ctrl, cleanup.runtime) {
        return Err(Error::RuntimeAgent(
            "Node's inspector startup postings changed before native close".into(),
        ));
    }
    let bound = bound_runtime(ctrl, inferior, cleanup.runtime).ok_or(Error::NotRunning)?;
    let identity = with_native_inspector(
        ctrl,
        inferior,
        &bound,
        pid,
        "the runtime cannot identify its native inspector agent",
        |stop, native| native.inspector_agent(stop),
    )
    .map_err(Error::RuntimeAgent)?;
    if identity != cleanup.identity {
        return Err(Error::RuntimeAgent(
            "the created inspector's identity changed at native close dispatch".into(),
        ));
    }
    let mut registers = ctrl.ptrace.registers(pid)?;
    if Some(registers.program_counter()) != cleanup.dispatch || registers.stack_pointer() != stack {
        return Err(Error::RuntimeAgent(
            "the inspector cleanup dispatch moved before all-stop".into(),
        ));
    }
    let agent = cleanup
        .identity
        .as_ref()
        .ok_or_else(|| Error::internal("a captured cleanup has an inspector identity"))?
        .0;
    let stop = cleanup
        .stop
        .ok_or_else(|| Error::internal("a captured cleanup has a native Stop"))?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    ctrl.ptrace.install_breakpoint(
        pid,
        &mut inferior.traps.breakpoints,
        returns_to,
        BreakpointOwner::InspectorHook,
    )?;
    if let Some(cleanup) = inferior.runtimes.inspectors.cleanup.as_mut() {
        cleanup.return_hook = Some(returns_to);
    }
    registers.set_program_counter(stop);
    registers.set_first_argument(agent.get());
    ctrl.ptrace.set_registers(pid, registers)?;
    inferior.trap_event(pid, TrapEvent::Moved(stop))?;
    if let Some(cleanup) = inferior.runtimes.inspectors.cleanup.as_mut() {
        cleanup.phase = Phase::Returning {
            pid,
            return_stack,
            returns_to,
        };
    }
    Ok(())
}
pub(in crate::control) fn inspector_cleanup_barrier<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
) -> Result<bool> {
    if inspector_cleanup_starting(ctrl) {
        match begin_inspector_cleanup(ctrl) {
            Ok(true) => {}
            Ok(false) if super::super::lifecycle::drain_requested_stops(ctrl)? => {}
            Ok(false) => super::super::lifecycle::detach_inferior(ctrl),
            Err(error) => super::super::lifecycle::detach_inferior_reporting(ctrl, Some(error)),
        }
        return Ok(true);
    }
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(false);
    };
    let Some(cleanup) = inferior.runtimes.inspectors.cleanup.as_ref() else {
        return Ok(false);
    };
    let problem = match &cleanup.phase {
        Phase::Done => {
            let bound = bound_runtime(ctrl, inferior, cleanup.runtime).ok_or(Error::NotRunning)?;
            match with_native_inspector(
                ctrl,
                inferior,
                &bound,
                inferior.memory_thread(),
                "the runtime cannot identify its native inspector agent",
                |stop, native| native.inspector_agent(stop),
            ) {
                Ok(Some(identity))
                    if cleanup.stop.is_none() && Some(&identity) == cleanup.identity.as_ref() =>
                {
                    None
                }
                Ok(None) if cleanup.stop.is_some() => None,
                Ok(None) => Some(Arc::from("the borrowed inspector vanished during detach")),
                Ok(Some(_)) => Some(Arc::from(
                    "Node's native Stop returned with an inspector still open",
                )),
                Err(reason) => Some(reason),
            }
        }
        Phase::Failed(reason) => Some(Arc::clone(reason)),
        _ => {
            if let Some(barrier) = ctrl
                .session
                .inferior_mut()
                .and_then(|inferior| inferior.run.barrier_mut())
            {
                barrier.make_internal();
            }
            return Ok(false);
        }
    };
    if !super::super::lifecycle::drain_requested_stops(ctrl)? {
        super::super::lifecycle::detach_inferior_reporting(ctrl, problem.map(Error::RuntimeAgent));
    }
    Ok(true)
}
fn fail_inspector_cleanup<P: LiveTraceOps>(ctrl: &mut Controller<P>, reason: Arc<str>) {
    record!("native inspector cleanup failed: {reason}");
    if let Some(cleanup) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.cleanup.as_mut())
    {
        cleanup.phase = Phase::Failed(reason);
    }
}
pub(in crate::control) fn inspector_cleanup_timeout<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    now: Instant,
) -> Result<()> {
    let expired = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.runtimes.inspectors.cleanup.as_ref())
        .and_then(Cleanup::deadline)
        .is_some_and(|deadline| deadline <= now);
    if expired {
        fail_inspector_cleanup(
            ctrl,
            "Node's native inspector cleanup exceeded its deadline".into(),
        );
        super::super::internal_stops::queue_internal_edit(ctrl, Edit::InspectorCleanup)?;
        super::super::run_control::finish_barrier_if_ready(ctrl)?;
    }
    Ok(())
}
fn handle_cleanup_event(link: &super::Link, session: &Session, method: &str, params: &Value) {
    if method == inspector_protocol::PAUSED {
        let _ = send_empty(&link.connection, session, inspector_protocol::RESUME);
    } else if method == inspector_protocol::WORKER_ATTACHED
        && let Some(id) = params.get("sessionId").and_then(Value::as_str)
    {
        let worker = session.worker(id);
        let _ = send(
            &link.connection,
            &worker,
            "Debugger.setSkipAllPauses",
            serde_json::json!({"skip": true}),
        );
        let _ = send_empty(&link.connection, &worker, inspector_protocol::RELEASE);
    }
}

pub(super) fn inspector_cleanup_message<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    message: InspectorMessage,
) -> Result<()> {
    use super::super::{internal_stops, run_control};

    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };
    let Some(cleanup) = inferior.runtimes.inspectors.cleanup.as_ref() else {
        return Ok(());
    };
    if message.runtime != cleanup.runtime || message.generation != cleanup.generation {
        return Ok(());
    }
    let returning = matches!(cleanup.phase, Phase::Returning { .. } | Phase::Done);
    let closing = matches!(cleanup.phase, Phase::Closing);
    let borrowed_reply = matches!(&message.incoming, Incoming::Reply { id, .. } if matches!(cleanup.phase, Phase::Borrowed(request) if request == *id));
    let Some(inspector) = inferior
        .runtimes
        .inspectors
        .records
        .get_mut(&message.runtime)
    else {
        return Ok(());
    };
    match message.incoming {
        Incoming::Reply { result, .. } if borrowed_reply => {
            let phase = match (result, inspector.status.link()) {
                (Ok(_), Some(link)) => {
                    link.connection.close();
                    Phase::Closing
                }
                (Ok(_), None) => Phase::Failed(
                    "the borrowed inspector disconnected as it acknowledged detach".into(),
                ),
                (Err(reason), _) => Phase::Failed(
                    format!("the borrowed inspector did not acknowledge detach: {reason}").into(),
                ),
            };
            let closing = matches!(phase, Phase::Closing);
            if let Some(cleanup) = inferior.runtimes.inspectors.cleanup.as_mut() {
                cleanup.phase = phase;
            }
            if !closing {
                internal_stops::queue_internal_edit(ctrl, Edit::InspectorCleanup)?;
                run_control::finish_barrier_if_ready(ctrl)?;
            }
        }
        Incoming::Event {
            session,
            method,
            params,
        } => {
            if let Some(link) = inspector.status.link() {
                handle_cleanup_event(link, &session, method.as_ref(), &params);
            }
        }
        Incoming::Closed { reason, answered } => {
            inspector.status.disconnect();
            if returning {
                return Ok(());
            }
            if closing && answered {
                record!("the borrowed inspector ended microscope's session");
                if let Some(cleanup) = inferior.runtimes.inspectors.cleanup.as_mut() {
                    cleanup.phase = Phase::Done;
                }
            } else if closing {
                let msg = format!(
                    "the borrowed inspector did not answer the close of microscope's session: {reason}"
                );
                fail_inspector_cleanup(ctrl, msg.into());
            } else {
                let msg = format!("the inspector disconnected before native cleanup: {reason}");
                fail_inspector_cleanup(ctrl, msg.into());
            }
            internal_stops::queue_internal_edit(ctrl, Edit::InspectorCleanup)?;
            run_control::finish_barrier_if_ready(ctrl)?;
        }
        _ => {}
    }
    Ok(())
}

/// Proves `Node.js` inspector startup has quiesced via three native breakpoint checkpoints
/// (`after_wait` when the watchdog wakes to post, `before_wait` when it parks again, and the
/// outer `check` return) so teardown cannot race startup postings.
#[derive(Debug)]
pub(super) struct Startup {
    sites: [VirtualAddress; 3],
    posting: Option<Pid>,
    posted: bool,
    drain: Option<Drain>,
}

#[derive(Debug, Default)]
struct Drain {
    check: Option<Call>,
    returned: bool,
    verified: bool,
}

#[derive(Debug, Clone, Copy)]
struct Call {
    pid: Pid,
    return_stack: u64,
    returns_to: VirtualAddress,
}

impl Call {
    fn returned(self, pid: Pid, address: VirtualAddress, current_stack: u64) -> bool {
        pid == self.pid && address == self.returns_to && current_stack == self.return_stack
    }
}

impl Startup {
    pub(super) fn sites(&self) -> Vec<VirtualAddress> {
        let mut sites = self.sites[..2].to_vec();
        if let Some(drain) = &self.drain {
            sites.extend_from_slice(&self.sites[2..]);
            sites.extend(drain.check.map(|call| call.returns_to));
        }
        sites
    }

    fn begin_drain(&mut self) {
        self.drain = Some(Drain::default());
    }

    fn verified(&self) -> bool {
        self.posted && self.drain.as_ref().is_some_and(|drain| drain.verified)
    }

    fn observe(&mut self, address: VirtualAddress, current_stack: u64, call: Call) -> bool {
        let [before, after, check] = self.sites;
        let pid = call.pid;
        if address == after {
            self.posting = Some(pid);
            self.posted = false;
            if let Some(drain) = self.drain.as_mut() {
                *drain = Drain::default();
            }
            record!("{pid} begins inspector startup postings");
            return false;
        }
        if address == before {
            if self.posting == Some(pid) {
                self.posted = true;
                record!("{pid} completed inspector startup postings");
            }
            return false;
        }
        let Some(drain) = self.drain.as_mut() else {
            return false;
        };
        if drain
            .check
            .is_some_and(|frame| frame.returned(pid, address, current_stack))
        {
            drain.check = None;
            drain.returned = true;
            record!("{pid} completed the outer check-phase native drain");
            true
        } else if address == check && self.posted && drain.check.is_none() && !drain.returned {
            drain.check = Some(call);
            true
        } else {
            false
        }
    }
}

pub(super) fn prepare_inspector_startup<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    bound: &crate::control::runtimes::BoundRuntime,
) -> Result<()> {
    let addresses = bound
        .model
        .native_inspector()
        .and_then(crate::runtime_model::NativeInspectorRuntime::inspector_startup_hooks)
        .ok_or_else(|| {
            Error::RuntimeAgent("Node's inspector startup quiescence cannot be proven".into())
        })?;
    let sites = addresses
        .map(|address| bound.module.virtual_address(address))
        .into_iter()
        .collect::<Result<Vec<_>>>()?;
    let sites: [VirtualAddress; 3] = sites
        .try_into()
        .map_err(|_| Error::internal("three inspector startup checkpoints"))?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    for &site in &sites[..2] {
        ctrl.ptrace.install_breakpoint(
            inferior.memory_thread(),
            &mut inferior.traps.breakpoints,
            site,
            BreakpointOwner::InspectorHook,
        )?;
        inferior.runtimes.inspectors.startup_planted.insert(site);
    }
    inferior.runtimes.inspectors.startup.insert(
        bound.id,
        Startup {
            sites,
            posting: None,
            posted: false,
            drain: None,
        },
    );
    Ok(())
}

fn install_inspector_startup_hooks<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    for address in inferior
        .runtimes
        .inspectors
        .startup
        .values()
        .flat_map(Startup::sites)
    {
        ctrl.ptrace.install_breakpoint(
            inferior.memory_thread(),
            &mut inferior.traps.breakpoints,
            address,
            BreakpointOwner::InspectorHook,
        )?;
        inferior.runtimes.inspectors.startup_planted.insert(address);
    }
    Ok(())
}

pub(super) fn note_inspector_startup_hook<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<bool> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(false);
    };
    let Some(runtime) = inferior
        .runtimes
        .inspectors
        .startup
        .iter()
        .find_map(|(runtime, startup)| startup.sites().contains(&address).then_some(*runtime))
    else {
        return Ok(false);
    };
    if pid != inferior.main_thread
        && inferior
            .runtimes
            .inspectors
            .startup
            .get(&runtime)
            .is_some_and(|startup| address == startup.sites[2])
    {
        return Ok(true);
    }
    let registers = ctrl.ptrace.registers(pid)?;
    let current_stack = registers.stack_pointer();
    let pending = registers.pending_return(|address| ctrl.ptrace.read_word(pid, address))?;
    let call = Call {
        pid,
        return_stack: pending.stack,
        returns_to: pending.returns_to,
    };
    let startup = ctrl
        .session
        .inferior_mut()
        .ok_or(Error::NotRunning)?
        .runtimes
        .inspectors
        .startup
        .get_mut(&runtime)
        .ok_or(Error::NotRunning)?;
    if startup.observe(address, current_stack, call) {
        super::super::internal_stops::queue_internal_edit(ctrl, Edit::InspectorCleanup)?;
    }
    Ok(true)
}

fn inspector_startup_verified<P: LiveTraceOps>(ctrl: &Controller<P>, runtime: RuntimeId) -> bool {
    ctrl.session.inferior().is_some_and(|inferior| {
        inferior
            .runtimes
            .inspectors
            .startup
            .get(&runtime)
            .is_none_or(Startup::verified)
    })
}

fn verify_inspector_startup<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    agent: VirtualAddress,
) -> Result<bool> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let Some(startup) = inferior.runtimes.inspectors.startup.get(&runtime) else {
        return Ok(true);
    };
    if !startup.posted || !startup.drain.as_ref().is_some_and(|drain| drain.returned) {
        return Ok(false);
    }
    let bound = bound_runtime(ctrl, inferior, runtime).ok_or(Error::NotRunning)?;
    let pending = with_native_inspector(
        ctrl,
        inferior,
        &bound,
        inferior.memory_thread(),
        "the runtime cannot prove inspector startup quiescence",
        |stop, native| native.inspector_startup_pending(stop, agent),
    )
    .map_err(Error::RuntimeAgent)?;
    let drain = ctrl
        .session
        .inferior_mut()
        .ok_or(Error::NotRunning)?
        .runtimes
        .inspectors
        .startup
        .get_mut(&runtime)
        .and_then(|startup| startup.drain.as_mut())
        .ok_or(Error::NotRunning)?;
    drain.verified = !pending;
    drain.returned = !pending;
    if !pending {
        record!("inspector startup async is clear after the outer interrupt drain");
    }
    Ok(!pending)
}

#[cfg(test)]
mod quiescence_tests {
    use super::*;

    fn startup() -> Startup {
        Startup {
            sites: [1, 2, 3].map(VirtualAddress::new),
            posting: None,
            posted: false,
            drain: Some(Drain::default()),
        }
    }

    fn call(pid: i32, stack: u64) -> Call {
        Call {
            pid: Pid::new(u64::from(pid.unsigned_abs())),
            return_stack: stack + 8,
            returns_to: VirtualAddress::new(4),
        }
    }

    #[test]
    fn startup_needs_a_completed_posting_cycle_before_a_whole_outer_check() {
        let mut startup = startup();
        assert!(!startup.observe(VirtualAddress::new(1), 200, call(10, 200)));
        assert!(
            !startup.posted,
            "the watchdog's initial wait is not completion"
        );
        assert!(!startup.observe(VirtualAddress::new(3), 100, call(11, 100)));
        startup.observe(VirtualAddress::new(2), 200, call(10, 200));
        startup.observe(VirtualAddress::new(1), 200, call(12, 200));
        assert!(
            !startup.posted,
            "a different thread cannot complete the posting"
        );
        startup.observe(VirtualAddress::new(1), 200, call(10, 200));
        assert!(startup.posted);
        assert!(startup.observe(VirtualAddress::new(3), 100, call(11, 100)));
        assert!(!startup.observe(VirtualAddress::new(3), 80, call(11, 80)));
        assert!(!startup.observe(VirtualAddress::new(4), 88, call(11, 88)));
        assert!(!startup.observe(VirtualAddress::new(4), 108, call(12, 108)));
        assert!(!startup.drain.as_ref().unwrap().returned);
        assert!(startup.observe(VirtualAddress::new(4), 108, call(11, 108)));
        assert!(startup.drain.as_ref().unwrap().returned);
        assert!(
            !startup.verified(),
            "the pending flag still needs an all-stop read"
        );
        startup.drain.as_mut().unwrap().verified = true;
        assert!(startup.verified());
        startup.observe(VirtualAddress::new(2), 200, call(10, 200));
        assert!(
            !startup.verified(),
            "a new posting invalidates the drain proof"
        );
        startup.observe(VirtualAddress::new(1), 200, call(10, 200));
        assert!(startup.posted);
        assert!(!startup.verified());
    }
}
