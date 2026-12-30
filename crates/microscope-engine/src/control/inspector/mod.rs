pub(super) mod addons;
pub(super) mod arming;
pub(super) mod assignments;
#[cfg(test)]
mod connections_tests;
mod functions;
pub(super) mod interrupts;
mod landing;
mod loader;
#[cfg(test)]
mod loader_tests;
mod maps;
pub(super) mod pauses;
pub mod protocol;
mod quiescence;
#[cfg(test)]
mod scripted_tests;
pub(super) mod steps;
pub(super) mod teardown;

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::ThreadId as Pid;

use super::breakpoints::remove_breakpoint_owner_from;
use super::cdp::{Connection, Incoming, RequestId, Session};
use super::node_launch::Ownership;
use super::trap::TrapEvent;
use super::{BreakpointOwner, Controller};
use crate::runtime_model::ManagedArm;
use crate::target::traits::LiveTraceOps;
use crate::{Error, Result, RuntimeId, VirtualAddress};
use microscope_lang_node::inspector_protocol;

pub(super) use protocol::is_script_frame;

static GENERATIONS: AtomicU64 = AtomicU64::new(1);

const DEFAULT_INSPECTOR_PORT: u16 = 9229;

const INSPECTOR_OPEN_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

const MACOS_ATTACH_NEEDS_INSPECT: &str = "attaching to Node without --inspect is not supported \
    on macOS; start Node with --inspect (for example --inspect=127.0.0.1:0)";

#[derive(Debug)]
pub struct InspectorMessage {
    generation: u64,
    runtime: RuntimeId,
    incoming: Incoming,
}

#[derive(Debug, Default)]
pub struct Inspectors {
    pub(super) cleanup: Option<teardown::Cleanup>,
    startup: BTreeMap<RuntimeId, quiescence::Startup>,
    startup_planted: BTreeSet<VirtualAddress>,

    gate_planted: BTreeSet<VirtualAddress>,
    entries: BTreeMap<VirtualAddress, RuntimeId>,

    records: BTreeMap<RuntimeId, Inspector>,

    pub(super) interrupt: Option<std::time::Instant>,

    pub locals: BTreeMap<VirtualAddress, crate::runtime_model::ReportedLocals>,

    /// The program's memory as read so far, while V8's pauses are judged. Unset once it can run.
    pub memory: Option<crate::runtime_model::StopMemory>,

    maps: BTreeMap<Arc<str>, maps::ScriptMap>,

    /// Deduplicated local paths of loaded JS/TS scripts and decoded source-map originals.
    loaded_scripts: BTreeSet<Arc<str>>,
}

type Stepped<'a> = (
    arming::Target<'a>,
    &'a mut Isolate,
    Option<&'a mut steps::Stepping>,
);

impl Inspectors {
    pub fn loaded_scripts(&self) -> Arc<[Arc<str>]> {
        self.loaded_scripts.iter().cloned().collect()
    }

    pub(super) fn has(&self, runtime: RuntimeId) -> bool {
        self.records.contains_key(&runtime)
    }

    pub(in crate::control) fn end_interrupt(&mut self) -> bool {
        for isolate in self.isolates_mut() {
            if isolate.pause == PauseRequest::Deferred {
                isolate.pause = PauseRequest::None;
            }
            if let Some(paused) = &mut isolate.paused {
                paused.interrupt_answered();
            }
        }
        self.interrupt.take().is_some()
    }

    fn isolate<'a>(
        &'a mut self,
        runtime: RuntimeId,
        session: &'a Session,
    ) -> Option<(arming::Target<'a>, &'a mut Isolate)> {
        let (target, isolate, _) = self.stepping(runtime, session)?;
        Some((target, isolate))
    }

    /// An isolate and the step V8 has under way in it.
    fn stepping<'a>(&'a mut self, runtime: RuntimeId, session: &'a Session) -> Option<Stepped<'a>> {
        let inspector = self.records.get_mut(&runtime)?;
        let (link, isolate) = inspector.status.connected_isolate(session)?;
        let target = arming::Target {
            connection: &link.connection,
            session,
            maps: &self.maps,
        };
        let step = (inspector.step.as_mut()).filter(|step| step.sent && step.session == *session);
        Some((target, isolate, step))
    }

    fn isolates_mut(&mut self) -> impl Iterator<Item = &mut Isolate> {
        self.records
            .values_mut()
            .filter_map(|inspector| inspector.status.connected_mut())
            .flat_map(|(_, isolates)| isolates.values_mut())
    }

    pub(super) fn forget(&mut self, address: VirtualAddress) {
        self.entries.remove(&address);
        self.startup_planted.remove(&address);
        self.gate_planted.remove(&address);
    }

    pub fn map_frames(&self, frames: &mut Arc<[crate::StackFrame]>) {
        let mapped = |frame: &crate::StackFrame| {
            frame.recorded.as_ref().is_some_and(|recorded| {
                recorded.generated.is_none()
                    && recorded
                        .place
                        .as_ref()
                        .is_some_and(|place| self.maps.contains_key(&place.path))
            })
        };
        if !frames.iter().any(mapped) {
            return;
        }
        let mut shown = frames.to_vec();
        for frame in shown.iter_mut().filter(|frame| mapped(frame)) {
            let Some(recorded) = frame.recorded.as_mut() else {
                continue;
            };
            let Some(generated) = recorded.place.as_ref() else {
                continue;
            };
            let Some(map) = self.maps.get(&generated.path) else {
                continue;
            };
            if let Err(reason) = map.map() {
                recorded.problem.get_or_insert(reason);
                continue;
            }
            let generated = recorded.place.take();
            let Some(generated) = generated else { continue };
            match map.original(&generated) {
                Ok(original) => {
                    if [".ts", ".mts", ".cts", ".tsx"]
                        .iter()
                        .any(|end| original.path.ends_with(end))
                    {
                        recorded.language = crate::SourceLanguage::TypeScript;
                    }
                    recorded.place = Some(original);
                }
                Err(reason) => {
                    recorded.place = Some(generated.clone());
                    recorded.problem.get_or_insert(reason);
                }
            }
            recorded.first_line = None;
            recorded.generated = Some(generated);
        }
        *frames = shown.into();
    }

    pub(super) fn planted(&self) -> BTreeSet<VirtualAddress> {
        self.entries
            .keys()
            .copied()
            .chain(self.cleanup.iter().flat_map(teardown::Cleanup::sites))
            .chain(self.startup_planted.iter().copied())
            .chain(self.gate_planted.iter().copied())
            .collect()
    }

    pub(in crate::control) fn open_deadline(&self) -> Option<std::time::Instant> {
        self.records
            .values()
            .filter_map(|inspector| match inspector.status {
                Status::Awaited { deadline, .. } => deadline,
                _ => None,
            })
            .min()
    }
}

#[derive(Debug, Default)]
struct Inspector {
    ownership: Ownership,
    owned_agent: Option<VirtualAddress>,

    listening: BTreeSet<SocketAddr>,

    status: Status,

    /// Disarms the native `GetTargetIds` trap once connected so `SIGKILL` on the debugger
    /// cannot leave a live breakpoint instruction in Node's teardown path.
    hook_disarmed: bool,

    /// Per-arm readiness captured right before `NodeRuntime.waitingForDisconnect` drops
    /// isolates, so breakpoints that never bound remain distinguishable at process exit.
    final_readiness: Option<BTreeMap<u64, std::result::Result<(), Arc<str>>>>,

    /// Breakpoint arm numbers that resolved in any isolate (including short-lived worker
    /// threads whose isolates later detach), so they are never reported as "never bound".
    ever_resolved: BTreeSet<u64>,

    desired: Vec<ManagedArm>,

    step: Option<steps::Stepping>,

    assigning: Option<assignments::Assigning>,

    through: Option<addons::Through>,

    gate: Option<steps::Gate>,

    pausing: &'static str,
}

type Isolates = BTreeMap<Session, Isolate>;

#[derive(Debug, Default)]
struct Isolate {
    sites: BTreeMap<u64, Site>,

    withdrawn: BTreeSet<RequestId>,

    scripts: BTreeMap<Arc<str>, Arc<str>>,

    loader: loader::Loader,

    landing: landing::Landing,

    sentinel: Option<Sentinel>,

    /// Scripts the sentinel has paused in. Only the first pause in each is of use.
    entered: BTreeSet<Arc<str>>,

    /// The URL of the script of each recent pause that was not its first.
    repeats: Vec<Arc<str>>,

    /// URLs of scripts the sentinel leaves out, because it pauses there again and again.
    unwatched: BTreeSet<Arc<str>>,

    deferred: Option<serde_json::Value>,

    search: functions::Search,

    paused: Option<pauses::Paused>,

    told: Option<&'static str>,

    resuming: bool,
    pause: PauseRequest,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum PauseRequest {
    #[default]
    None,

    Deferred,

    Sent,
}

#[derive(Debug, Default)]
struct Site {
    placements: Vec<Placement>,
}

#[derive(Debug)]
struct Placement {
    id: Option<Arc<str>>,
    state: SiteState,

    mapped: Option<(Arc<str>, crate::debug_info::js_source_map::Position)>,

    actual: Option<(u64, u64)>,
}

#[derive(Debug)]
struct Sentinel {
    pattern: String,
    placement: Placement,
}

#[derive(Debug)]
enum SiteState {
    Requested(RequestId),

    Unresolved,
    Resolved,
    Refused(Arc<str>),

    Withdrawn(RequestId),
}

#[derive(Debug, Default)]
enum Status {
    #[default]
    Unknown,

    Awaited {
        unstarted: Option<&'static str>,
        deadline: Option<std::time::Instant>,
        port: Option<u16>,
    },

    Listed(Server),

    Connecting(Server, Link),
    Connected(Server, Link, Isolates),

    Failed {
        reason: Arc<str>,
        target: Option<Arc<str>>,
    },
}

#[derive(Debug, Clone)]
struct Server {
    target: Arc<str>,
    address: SocketAddr,
}

struct Link {
    generation: u64,
    connection: Connection,
}

impl std::fmt::Debug for Link {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Link")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl Status {
    const fn link(&self) -> Option<&Link> {
        match self {
            Self::Connecting(_, link) | Self::Connected(_, link, _) => Some(link),
            Self::Unknown | Self::Awaited { .. } | Self::Listed(_) | Self::Failed { .. } => None,
        }
    }

    const fn connected(&self) -> Option<&Link> {
        match self {
            Self::Connected(_, link, _) => Some(link),
            Self::Unknown
            | Self::Awaited { .. }
            | Self::Listed(_)
            | Self::Connecting(..)
            | Self::Failed { .. } => None,
        }
    }

    const fn target(&self) -> Option<&Arc<str>> {
        match self {
            Self::Listed(server) | Self::Connecting(server, _) | Self::Connected(server, ..) => {
                Some(&server.target)
            }
            Self::Failed { target, .. } => target.as_ref(),
            Self::Unknown | Self::Awaited { .. } => None,
        }
    }

    fn isolates(&self) -> &Isolates {
        static NONE: Isolates = BTreeMap::new();
        match self {
            Self::Connected(_, _, isolates) => isolates,
            Self::Unknown
            | Self::Awaited { .. }
            | Self::Listed(_)
            | Self::Connecting(..)
            | Self::Failed { .. } => &NONE,
        }
    }

    const fn connected_mut(&mut self) -> Option<(&Link, &mut Isolates)> {
        match self {
            Self::Connected(_, link, isolates) => Some((link, isolates)),
            Self::Unknown
            | Self::Awaited { .. }
            | Self::Listed(_)
            | Self::Connecting(..)
            | Self::Failed { .. } => None,
        }
    }

    fn connected_isolate(&mut self, session: &Session) -> Option<(&Link, &mut Isolate)> {
        let (link, isolates) = self.connected_mut()?;
        Some((link, isolates.get_mut(session)?))
    }

    fn disconnect(&mut self) -> Option<Link> {
        match std::mem::take(self) {
            Self::Connecting(server, link) | Self::Connected(server, link, _) => {
                *self = Self::Listed(server);
                Some(link)
            }
            other => {
                *self = other;
                None
            }
        }
    }

    fn fail(&mut self, reason: Arc<str>) {
        let target = self.target().cloned();
        *self = Self::Failed { reason, target };
    }
}

fn send(
    connection: &Connection,
    session: &Session,
    method: &str,
    params: serde_json::Value,
) -> std::result::Result<RequestId, super::cdp::CdpError> {
    let sent = connection.send(session, method, params);
    record!("{method} to {session:?}: {sent:?}");
    sent
}

pub(super) fn sync_inspector_hooks<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    steps::sync_step_gates(ctrl, true)?;
    let Some(inferior) = ctrl
        .session
        .inferior()
        .filter(|inferior| !inferior.observer)
    else {
        return Ok(());
    };
    let entries =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .filter_map(|bound| {
                if inferior
                    .runtimes
                    .inspectors
                    .records
                    .get(&bound.id)
                    .is_some_and(|inspector| inspector.hook_disarmed)
                {
                    return None;
                }
                let entry = bound
                    .module
                    .virtual_address(bound.model.native_inspector()?.inspector_hook()?);
                Some((entry.ok()?, bound.id))
            })
            .collect::<BTreeMap<_, _>>();

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let planted = inferior.runtimes.inspectors.planted();
    let needed = entries
        .keys()
        .copied()
        .chain(
            inferior
                .runtimes
                .inspectors
                .cleanup
                .iter()
                .flat_map(teardown::Cleanup::sites),
        )
        .chain(
            inferior
                .runtimes
                .inspectors
                .startup
                .values()
                .flat_map(quiescence::Startup::sites),
        )
        .chain(inferior.runtimes.inspectors.gate_planted.iter().copied())
        .collect::<BTreeSet<_>>();

    for &address in planted.difference(&needed) {
        remove_breakpoint_owner_from(
            &ctrl.ptrace,
            inferior,
            address,
            BreakpointOwner::InspectorHook,
        )?;
        inferior.runtimes.inspectors.forget(address);
    }

    let pid = inferior.memory_thread();
    for &address in needed.difference(&planted) {
        ctrl.ptrace.install_breakpoint(
            pid,
            &mut inferior.traps.breakpoints,
            address,
            BreakpointOwner::InspectorHook,
        )?;
        if inferior
            .runtimes
            .inspectors
            .startup
            .values()
            .any(|startup| startup.sites().contains(&address))
        {
            inferior.runtimes.inspectors.startup_planted.insert(address);
        }
    }

    inferior.runtimes.inspectors.entries = entries;
    open_inspectors(ctrl);
    teardown::capture_inspector_ownership(ctrl);
    Ok(())
}
pub(super) fn open_inspectors<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };
    let tgid = inferior.tgid;
    let main_thread = inferior.main_thread;
    if inferior.origin != super::InferiorOrigin::Attached {
        let inspectors = &mut inferior.runtimes.inspectors;
        for &runtime in inspectors.entries.values() {
            let inspector = inspectors.records.entry(runtime).or_default();
            if matches!(inspector.status, Status::Unknown) {
                inspector.status = Status::Awaited {
                    unstarted: super::node_launch::unstarted(tgid),
                    deadline: None,
                    port: None,
                };
            }
        }
        return;
    }
    let Some(inferior) = ctrl.session.inferior() else {
        return;
    };
    if inferior
        .threads
        .values()
        .any(|thread| thread.state != super::NativeThreadState::Stopped)
    {
        return;
    }
    let runtimes =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior));
    for bound in runtimes {
        let runtime = bound.id;
        if bound
            .model
            .native_inspector()
            .and_then(crate::runtime_model::NativeInspectorRuntime::inspector_hook)
            .is_none()
            || ctrl.session.inferior().is_some_and(|inferior| {
                inferior
                    .runtimes
                    .inspectors
                    .records
                    .get(&runtime)
                    .is_some_and(|inspector| !matches!(inspector.status, Status::Unknown))
            })
        {
            continue;
        }
        let Some(inferior) = ctrl.session.inferior() else {
            return;
        };
        let existing = crate::inspect::runtimes::with_runtime_stop(
            &ctrl.target_view(),
            &ctrl.process_view(inferior),
            &bound,
            main_thread,
            |stop| {
                bound
                    .model
                    .native_inspector()
                    .map_or(Ok(None), |inspector| inspector.inspector_endpoint(stop))
            },
        );
        let existing = match existing {
            Ok(existing) => existing,
            Err(reason) => {
                record!("the inspector of runtime {runtime} cannot be used: {reason}");
                fail_inspector(ctrl, runtime, reason);
                continue;
            }
        };
        if let Some((address, target)) = existing {
            open_connection(ctrl, runtime, Server { target, address });
            continue;
        }
        if ctrl.ptrace.target().os == crate::TargetOs::Macos {
            fail_inspector(ctrl, runtime, MACOS_ATTACH_NEEDS_INSPECT.into());
            continue;
        }
        if ctrl
            .session
            .inferior()
            .is_some_and(|inferior| inferior.run.execution().is_some())
        {
            activate_inspector(ctrl, &bound, tgid, main_thread);
        }
    }
}
fn fail_inspector<P: LiveTraceOps>(ctrl: &mut Controller<P>, runtime: RuntimeId, reason: Arc<str>) {
    if let Some(inferior) = ctrl.session.inferior_mut() {
        inferior
            .runtimes
            .inspectors
            .records
            .entry(runtime)
            .or_default()
            .status
            .fail(reason);
    }
}
fn activate_inspector<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    bound: &super::runtimes::BoundRuntime,
    tgid: crate::ProcessId,
    pid: Pid,
) {
    if ctrl.ptrace.target().os == crate::TargetOs::Macos {
        fail_inspector(ctrl, bound.id, MACOS_ATTACH_NEEDS_INSPECT.into());
        return;
    }
    let listening = ctrl.ptrace.loopback_listeners(tgid);
    let mut interrupted = None;
    let opened = bound
        .model
        .native_inspector()
        .and_then(crate::runtime_model::NativeInspectorRuntime::inspector_signal_handler)
        .and_then(|address| bound.module.virtual_address(address).ok())
        .ok_or_else(|| {
            Arc::<str>::from("Node's native SIGUSR1 handler cannot be proven from this image")
        })
        .and_then(|native| {
            if ctrl
                .session
                .inferior()
                .and_then(|inferior| inferior.threads.get(&pid))
                .is_none_or(|thread| {
                    thread.pending_signal.is_some() || thread.held_signal.is_some()
                })
            {
                return Err(
                    "cannot query Node's signal disposition over a pending delivery".into(),
                );
            }
            quiescence::prepare_inspector_startup(ctrl, bound)
                .map_err(|error| Arc::from(error.to_string()))?;
            ctrl.ptrace
                .open_inspector_signal(pid, native.get(), &mut interrupted)
        });
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };
    if let Some(pending) = interrupted
        && let Some(thread) = inferior.threads.get_mut(&pid)
    {
        thread.pending_signal = Some(pending);
    }
    let inspector = inferior
        .runtimes
        .inspectors
        .records
        .entry(bound.id)
        .or_default();
    inspector.status = Status::Awaited {
        unstarted: None,
        deadline: None,
        port: None,
    };
    match opened {
        Ok(true) => {
            inspector.ownership = Ownership::Created;
            inspector.listening = listening.unwrap_or_default().into_iter().collect();
            inspector.status = Status::Awaited {
                unstarted: None,
                deadline: Some(std::time::Instant::now() + INSPECTOR_OPEN_WAIT),
                port: Some(configured_inspector_port(tgid)),
            };
            record!("SIGUSR1 opens the attached node's inspector");
        }
        Ok(false) => inspector.status.fail(
            "the node's SIGUSR1 disposition is not Node's native inspector handler; \
             microscope will not deliver SIGUSR1 to application code; start it with \
             --inspect=127.0.0.1:0"
                .into(),
        ),
        Err(reason) => inspector.status.fail(reason),
    }
}

pub(in crate::control) fn inspector_open_timeout<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    now: std::time::Instant,
) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };
    let tgid = inferior.tgid;
    let mut expired: Option<Arc<str>> = None;
    let mut waiting_updated = false;
    for inspector in inferior.runtimes.inspectors.records.values_mut() {
        let Status::Awaited {
            unstarted,
            deadline: Some(deadline),
            port,
        } = &mut inspector.status
        else {
            continue;
        };
        if *deadline > now {
            continue;
        }
        let target_port = port.unwrap_or(DEFAULT_INSPECTOR_PORT);
        if target_port != 0
            && ctrl
                .ptrace
                .loopback_port_occupied_by_other(tgid, target_port)
        {
            let reason = inspector_open_timeout_message(target_port);
            record!("attached inspector activation timed out: {reason}");
            inspector.status.fail(Arc::clone(&reason));
            inspector.ownership = Ownership::Pending;
            expired = Some(reason);
        } else {
            // Port is free: Node is busy in synchronous JS before returning to the event loop.
            // Keep waiting and retain ownership so a late-opening inspector is adopted or closed on detach.
            *deadline = now + INSPECTOR_OPEN_WAIT;
            if unstarted.is_none() {
                *unstarted = Some("waiting for Node's JS event loop to open the inspector");
                waiting_updated = true;
            }
        }
    }
    if let Some(reason) = expired {
        super::breakpoints::publish_breakpoints_changed(ctrl);
        let running_thread = ctrl.session.inferior().and_then(|inferior| {
            inferior
                .run
                .execution()
                .and_then(|_| inferior.threads.keys().next().copied())
        });
        if let Some(thread) = running_thread {
            return super::run_control::raise_barrier(
                ctrl,
                thread,
                crate::StopReason::RuntimeEvent {
                    description: reason,
                },
            );
        }
    } else if waiting_updated {
        super::breakpoints::publish_breakpoints_changed(ctrl);
    }
    Ok(())
}

fn inspector_open_timeout_message(port: u16) -> Arc<str> {
    let secs = INSPECTOR_OPEN_WAIT.as_secs();
    format!(
        "Node's inspector did not open on port {port} within {secs} seconds \
         (port {port} is already in use by another process); start Node with \
         --inspect-port=0 or --inspect=127.0.0.1:0"
    )
    .into()
}

fn configured_inspector_port(tgid: crate::ProcessId) -> u16 {
    let command = crate::backend::process_cmdline(tgid).unwrap_or_default();
    let environment = crate::backend::process_environ(tgid).unwrap_or_default();
    inspector_port_from(&command, &environment)
}

fn inspector_port_from(command: &[u8], environment: &[u8]) -> u16 {
    let mut port = DEFAULT_INSPECTOR_PORT;
    let mut scan = |tokens: &mut dyn Iterator<Item = &[u8]>, stop_at_positional: bool| {
        while let Some(option) = tokens.next() {
            if option == b"--" {
                break;
            }
            if let Some(rest) = option.strip_prefix(b"--inspect-port=") {
                if let Ok(text) = std::str::from_utf8(rest)
                    && let Some(parsed) = parse_host_port(text)
                {
                    port = parsed;
                }
            } else if option == b"--inspect-port" {
                if let Some(raw) = tokens.next()
                    && let Ok(text) = std::str::from_utf8(raw)
                    && let Some(parsed) = parse_host_port(text)
                {
                    port = parsed;
                }
            } else if stop_at_positional && !option.starts_with(b"-") {
                break;
            }
        }
    };
    if let Some(env_opts) = environment
        .split(|&byte| byte == 0)
        .find_map(|variable| variable.strip_prefix(b"NODE_OPTIONS="))
    {
        let mut iter = env_opts
            .split(u8::is_ascii_whitespace)
            .filter(|part| !part.is_empty());
        scan(&mut iter, false);
    }
    let mut cli_iter = command.split(|&byte| byte == 0).skip(1);
    scan(&mut cli_iter, true);
    port
}

fn parse_host_port(text: &str) -> Option<u16> {
    let port_str = text.rsplit_once(':').map_or(text, |(_, port)| port);
    port_str.parse::<u16>().ok()
}
pub(super) fn note_inspector_hook<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    if steps::note_step_gate(ctrl, pid, address)? {
        return Ok(());
    }
    if quiescence::note_inspector_startup_hook(ctrl, pid, address)? {
        return Ok(());
    }
    if teardown::note_inspector_cleanup_hook(ctrl, pid, address)? {
        return Ok(());
    }
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let Some(&runtime) = inferior.runtimes.inspectors.entries.get(&address) else {
        return Ok(());
    };
    let bound =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|bound| bound.id == runtime)
            .ok_or(Error::NotRunning)?;
    let cc = ctrl.ptrace.target().calling_convention();
    let mut registers = ctrl.ptrace.registers(pid)?;
    let pending = registers.pending_return(|address| ctrl.ptrace.read_word(pid, address))?;
    let caller = pending.returns_to;
    let delegate = VirtualAddress::new(registers.indirect_result_first_arg(cc));
    let target = crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &bound,
        pid,
        |stop| {
            bound
                .model
                .native_inspector()
                .ok_or_else(|| {
                    Arc::<str>::from("the runtime cannot prove its inspector target caller")
                })?
                .inspector_target(stop, caller, delegate)
        },
    )
    .map_err(Error::RuntimeAgent)?;
    let Some(target) = target else {
        return Ok(());
    };
    let result_ptr = registers.indirect_result_pointer(cc);
    for offset in [0, 8, 16] {
        let address = result_ptr
            .checked_add(offset)
            .ok_or_else(|| Error::RuntimeAgent("the inspector result address overflows".into()))?;
        ctrl.ptrace.write_word(pid, address, 0)?;
    }
    registers.return_now(pending, result_ptr);
    ctrl.ptrace.set_registers(pid, registers)?;
    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    inferior.trap_event(pid, TrapEvent::Moved(caller))?;
    let inspector = inferior
        .runtimes
        .inspectors
        .records
        .entry(runtime)
        .or_default();
    if inspector.status.target().is_none() {
        match inspector_address(ctrl, runtime) {
            Ok(address) => open_connection(ctrl, runtime, Server { target, address }),
            Err(reason) => {
                record!("the inspector of runtime {runtime} cannot be used: {reason}");
                let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
                inferior
                    .runtimes
                    .inspectors
                    .records
                    .entry(runtime)
                    .or_default()
                    .status = Status::Failed {
                    reason,
                    target: Some(target),
                };
            }
        }
        let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
        inferior.traps.managed.mark_stale(runtime);
        if super::managed::sync_runtime_arming(ctrl) {
            super::breakpoints::publish_breakpoints_changed(ctrl);
        }
    }
    super::libraries::queue_module_refresh(ctrl)
}
fn inspector_address<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    runtime: RuntimeId,
) -> std::result::Result<SocketAddr, Arc<str>> {
    let inferior = ctrl.session.inferior().ok_or("the process is gone")?;
    let listening = inferior
        .runtimes
        .inspectors
        .records
        .get(&runtime)
        .map(|inspector| &inspector.listening);
    let listeners = ctrl
        .ptrace
        .loopback_listeners(inferior.tgid)?
        .into_iter()
        .filter(|listener| listening.is_none_or(|listening| !listening.contains(listener)))
        .collect::<Vec<_>>();
    match listeners[..] {
        [listener] => Ok(listener),
        [] => Err("the inspector's server has no listening socket".into()),
        _ => Err(
            "the process listens on more than one loopback socket, so microscope \
                  cannot tell which is the inspector's"
                .into(),
        ),
    }
}
fn open_connection<P: LiveTraceOps>(ctrl: &mut Controller<P>, runtime: RuntimeId, server: Server) {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };
    let inspector = inferior
        .runtimes
        .inspectors
        .records
        .entry(runtime)
        .or_default();
    let generation = GENERATIONS.fetch_add(1, Ordering::Relaxed);
    let sender = ctrl.message_sender.clone();
    let Server { target, address } = &server;
    let opened = Connection::open(*address, &format!("/{target}"), move |incoming| {
        let sender = sender.clone();
        async move {
            sender
                .send(crate::backend::ControllerMessage::Inspector(
                    InspectorMessage {
                        generation,
                        runtime,
                        incoming,
                    },
                ))
                .await
                .is_ok()
        }
    });
    record!(
        "connecting to the inspector at {address}/{target}: {:?}",
        opened.as_ref().map(|_| ())
    );
    inspector.status = match opened {
        Ok(connection) => Status::Connecting(
            server,
            Link {
                generation,
                connection,
            },
        ),
        Err(error) => Status::Failed {
            reason: format!("cannot connect to the inspector: {error}").into(),
            target: Some(server.target),
        },
    };
}
#[cfg_attr(
    not(debug_assertions),
    expect(unused_variables, reason = "only recorded")
)]
pub(super) fn inspector_message<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    message: InspectorMessage,
) -> Result<()> {
    let starting = teardown::inspector_cleanup_starting(ctrl);
    if teardown::inspector_cleanup_running(ctrl) && !starting {
        return teardown::inspector_cleanup_message(ctrl, message);
    }
    let InspectorMessage {
        generation,
        runtime,
        incoming,
    } = message;
    let Some(inspector) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.records.get_mut(&runtime))
    else {
        return Ok(());
    };
    if inspector
        .status
        .link()
        .is_none_or(|link| link.generation != generation)
    {
        record!("a message from an ended inspector connection: {incoming:?}");
        return Ok(());
    }

    match incoming {
        Incoming::Connected => inspector_connected(ctrl, runtime),
        Incoming::Reply { id, result, .. } => {
            if starting {
                super::internal_stops::queue_internal_edit(ctrl, super::Edit::InspectorCleanup)?;
                return super::run_control::finish_barrier_if_ready(ctrl);
            }
            if inspector
                .assigning
                .as_ref()
                .is_some_and(|assignment| assignment.awaits(id))
            {
                return assignments::assignment_replied(ctrl, runtime, id, result);
            }
            if inspector.status.isolates().values().any(|isolate| {
                isolate
                    .paused
                    .as_ref()
                    .is_some_and(|paused| paused.listing.contains_key(&id))
            }) {
                return pauses::scope_listed(ctrl, runtime, id, result);
            }
            if (inspector.status.isolates().values()).any(|isolate| isolate.loader.awaits(id)) {
                loader::answered(ctrl, runtime, id, result);
                return Ok(());
            }
            if let Some(isolate) = (inspector.status.connected_mut()).and_then(|(_, isolates)| {
                isolates
                    .values_mut()
                    .find(|isolate| isolate.landing.awaits(id))
            }) {
                isolate.landing.answer(id, result.unwrap_or_default());
                return Ok(());
            }
            if (inspector.status.isolates().values()).any(|isolate| isolate.search.awaits(id)) {
                return functions::answered(ctrl, runtime, id, result);
            }
            return arming::breakpoint_set(ctrl, runtime, id, result);
        }
        Incoming::Event {
            session,
            method,
            params,
        } => {
            if starting && method.as_ref() == inspector_protocol::PAUSED {
                if let Some(link) = inspector.status.link() {
                    let _ = send(
                        &link.connection,
                        &session,
                        inspector_protocol::RESUME,
                        serde_json::json!({}),
                    );
                }
                return Ok(());
            }
            return inspector_event(ctrl, runtime, &session, &method, &params);
        }
        Incoming::Closed { reason, .. } => {
            record!("the inspector connection closed: {reason}");
            inspector
                .status
                .fail(format!("the inspector connection closed: {reason}").into());
            super::breakpoints::publish_breakpoints_changed(ctrl);
            steps::release_step_gate(ctrl)?;
        }
        Incoming::Malformed { session, reason } => {
            record!("inspector {session:?} sent a malformed message: {reason}");
        }
    }
    Ok(())
}
fn inspector_connected<P: LiveTraceOps>(ctrl: &mut Controller<P>, runtime: RuntimeId) {
    let Some(inspector) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.records.get_mut(&runtime))
    else {
        return;
    };
    inspector.status = match std::mem::take(&mut inspector.status) {
        Status::Connecting(server, link) => Status::Connected(
            server,
            link,
            Isolates::from([(Session::main(), Isolate::default())]),
        ),
        other => other,
    };
    let Some(link) = inspector.status.connected() else {
        return;
    };
    inspector.hook_disarmed = true;
    inspector.final_readiness = None;
    inspector.ever_resolved.clear();
    let main = Session::main();
    let _ = send(
        &link.connection,
        &main,
        inspector_protocol::NOTIFY_END,
        serde_json::json!({ "enabled": true }),
    );
    ready_isolate(ctrl, runtime, &main);
    arming::sync_inspector(ctrl, runtime);
    if let Some((link, needs_runtime_handshake)) = ctrl.session.inferior().and_then(|inferior| {
        let inspector = inferior.runtimes.inspectors.records.get(&runtime)?;
        let link = inspector.status.link()?;
        let needs_runtime_handshake = inferior.origin != super::InferiorOrigin::Attached
            && inspector.ownership == Ownership::Pending;
        Some((link, needs_runtime_handshake))
    }) {
        if needs_runtime_handshake {
            let _ = send(
                &link.connection,
                &main,
                "Runtime.enable",
                serde_json::json!({}),
            );
        }
        let _ = send(
            &link.connection,
            &main,
            inspector_protocol::ENABLE_RUNTIME,
            serde_json::json!({}),
        );
    }
    super::breakpoints::publish_breakpoints_changed(ctrl);
    let has_entry = ctrl.session.inferior().is_some_and(|inferior| {
        inferior
            .runtimes
            .inspectors
            .entries
            .values()
            .any(|&id| id == runtime)
    });
    if has_entry {
        let running = ctrl
            .session
            .inferior()
            .is_some_and(|inferior| inferior.run.stop().is_none())
            && !ctrl.session.starting();
        if !running {
            let _ = sync_inspector_hooks(ctrl);
        } else if ctrl.shutdown.is_none()
            && super::internal_stops::queue_internal_edit(ctrl, super::Edit::RefreshModules).is_ok()
            && let Err(error) = super::run_control::finish_barrier_if_ready(ctrl)
        {
            super::lifecycle::fail_inferior(ctrl, error);
        }
    }
}
fn release_isolate<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
) {
    if let Some((target, isolate)) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.isolate(runtime, session))
        && !isolate.loader.holds_release()
    {
        let _ = target.send(inspector_protocol::RELEASE, serde_json::json!({}));
    }
}
fn inspector_preload_acknowledged<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    params: &serde_json::Value,
) -> Result<()> {
    let Some(tgid) = ctrl
        .session
        .inferior()
        .filter(|inferior| inferior.origin != super::InferiorOrigin::Attached)
        .map(|inferior| inferior.tgid)
    else {
        return Ok(());
    };
    let Ok(environment) = crate::backend::process_environ(tgid) else {
        return Ok(());
    };
    inspector_preload_acknowledged_in(ctrl, runtime, &environment, params)
}

fn inspector_preload_acknowledged_in<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    environment: &[u8],
    params: &serde_json::Value,
) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };
    if inferior.origin == super::InferiorOrigin::Attached {
        return Ok(());
    }
    let Some(inspector) = inferior.runtimes.inspectors.records.get_mut(&runtime) else {
        return Ok(());
    };
    if inspector.ownership != Ownership::Pending {
        return Ok(());
    }
    let Some(target) = inspector.status.target() else {
        return Ok(());
    };
    let ownership = super::node_launch::acknowledgement(environment, target, params);
    if ownership == Ownership::Pending {
        return Ok(());
    }
    record!("the launch preload confirms inspector ownership {ownership:?}");
    inspector.ownership = ownership;
    if let Some(link) = inspector.status.link() {
        let _ = send(
            &link.connection,
            &Session::main(),
            "Runtime.disable",
            serde_json::json!({}),
        );
    }
    super::libraries::queue_module_refresh(ctrl)
}
fn inspector_event<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
    method: &str,
    params: &serde_json::Value,
) -> Result<()> {
    if method == "Runtime.consoleAPICalled" && *session == Session::main() {
        return inspector_preload_acknowledged(ctrl, runtime, params);
    }
    let Some(inspector) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.records.get_mut(&runtime))
    else {
        return Ok(());
    };
    if method == inspector_protocol::WORKER_ATTACHED {
        if let Some(id) = params["sessionId"].as_str() {
            attach_worker(ctrl, runtime, &session.worker(id));
        }
        return Ok(());
    }
    if method == inspector_protocol::WORKER_DETACHED {
        if let Some(id) = params["sessionId"].as_str() {
            let worker = session.worker(id);
            record!("worker {worker:?} is gone");
            detach_worker(inspector, &worker);
            super::breakpoints::publish_breakpoints_changed(ctrl);
        }
        return Ok(());
    }
    let Some((link, isolate)) = inspector.status.connected_isolate(session) else {
        record!("inspector event {method} of an unknown isolate {session:?}");
        return Ok(());
    };

    match method {
        inspector_protocol::SCRIPT_PARSED => {
            script_parsed(ctrl, runtime, session, params);
        }
        inspector_protocol::RESOLVED => {
            let id = params["breakpointId"].as_str().unwrap_or_default();
            let resolved_number = isolate.sites.iter_mut().find_map(|(&number, site)| {
                let placement = site
                    .placements
                    .iter_mut()
                    .find(|placement| placement.id.as_deref() == Some(id))?;
                placement.state = SiteState::Resolved;
                Some(number)
            });
            if let Some(number) = resolved_number {
                inspector.ever_resolved.insert(number);
                super::breakpoints::publish_breakpoints_changed(ctrl);
            }
        }
        inspector_protocol::RESUMED => {
            isolate.resuming = false;
            if isolate.pause == PauseRequest::Deferred {
                let sent = send(
                    &link.connection,
                    session,
                    inspector_protocol::PAUSE,
                    serde_json::json!({}),
                );
                isolate.pause = match sent {
                    Ok(_) => PauseRequest::Sent,
                    Err(_) => PauseRequest::None,
                };
                if *session == Session::main()
                    && let Some(gate) = inspector.gate.as_mut()
                {
                    gate.sent(sent.ok());
                    return steps::release_step_gate(ctrl);
                }
            }
        }
        inspector_protocol::PAUSED => {
            return pauses::inspector_paused(ctrl, runtime, session, params);
        }
        inspector_protocol::WAITING => release_isolate(ctrl, runtime, session),
        inspector_protocol::END if session.path().is_empty() => {
            record!("the program ends; the debugger leaves its inspector");
            let final_readiness = inspector
                .desired
                .iter()
                .map(|arm| (arm.number, inspector.readiness(arm.number)))
                .collect();
            inspector.final_readiness = Some(final_readiness);
            if let Some(link) = inspector.status.disconnect() {
                link.connection.close();
            }
        }
        _ => record!("inspector event {method} of {session:?}"),
    }
    Ok(())
}
fn detach_worker(inspector: &mut Inspector, worker: &Session) {
    let mut resolved = Vec::new();
    if let Some((_, isolates)) = inspector.status.connected_mut() {
        for (iso_session, isolate) in isolates.iter() {
            if iso_session.path().starts_with(worker.path()) {
                for (&number, site) in &isolate.sites {
                    if site
                        .placements
                        .iter()
                        .any(|p| matches!(p.state, SiteState::Resolved))
                    {
                        resolved.push(number);
                    }
                }
            }
        }
        isolates.retain(|session, _| !session.path().starts_with(worker.path()));
    }
    inspector.ever_resolved.extend(resolved);
}

fn attach_worker<P: LiveTraceOps>(ctrl: &mut Controller<P>, runtime: RuntimeId, session: &Session) {
    record!("worker {session:?} attached");
    let Some(inspector) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.records.get_mut(&runtime))
    else {
        return;
    };
    let Some((_, isolates)) = inspector.status.connected_mut() else {
        return;
    };
    isolates.insert(session.clone(), Isolate::default());
    ready_isolate(ctrl, runtime, session);
    arming::sync_inspector(ctrl, runtime);
    release_isolate(ctrl, runtime, session);
}

fn ready_isolate<P: LiveTraceOps>(ctrl: &mut Controller<P>, runtime: RuntimeId, session: &Session) {
    let Some((target, isolate)) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.isolate(runtime, session))
    else {
        return;
    };
    let _ = target.send(inspector_protocol::ENABLE_DEBUGGER, serde_json::json!({}));
    let _ = target.send(
        inspector_protocol::ENABLE_WORKERS,
        serde_json::json!({ "waitForDebuggerOnStart": true }),
    );
    isolate.loader = loader::Loader::seek(&target);
}

fn script_parsed<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
    params: &serde_json::Value,
) {
    let (Some(id), Some(url)) = (params["scriptId"].as_str(), params["url"].as_str()) else {
        return;
    };
    let map_url = params["sourceMapURL"]
        .as_str()
        .filter(|map| !map.is_empty())
        .map(str::to_owned);
    if let Some((_, isolate)) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.isolate(runtime, session))
    {
        isolate.scripts.insert(id.into(), url.into());
        isolate.search.script_reported(id, url);
        if map_url.is_some() {
            isolate.loader.script_reported(url);
        }
    }
    publish_scripts_loaded(
        ctrl,
        std::iter::once(Arc::from(inspector_protocol::script_path(url))),
    );
    if let Some(map) = map_url {
        arming::script_mapped(ctrl, runtime, session, id, url, &map);
    }
}

pub(super) fn publish_scripts_loaded<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    paths: impl IntoIterator<Item = Arc<str>>,
) {
    let mut added = Vec::new();
    if let Some(inferior) = ctrl.session.inferior_mut() {
        for path in paths {
            if is_exposed_script(&path)
                && inferior
                    .runtimes
                    .inspectors
                    .loaded_scripts
                    .insert(Arc::clone(&path))
            {
                added.push(path);
            }
        }
    }
    if !added.is_empty() {
        ctrl.bump_revision();
        let _ = ctrl.events.send(crate::DebuggerEvent::ScriptsLoaded {
            revision: ctrl.revision,
            paths: added.into(),
        });
    }
}

fn is_exposed_script(path: &str) -> bool {
    path.starts_with('/') && !is_microscope_preload(path)
}

fn is_microscope_preload(path: &str) -> bool {
    path.ends_with("/preload.js")
        && (path.contains("/.microscope-node-") || path.contains("/microscope/node/"))
}
