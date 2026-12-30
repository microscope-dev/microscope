use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use crate::ThreadId as Pid;

use super::super::Controller;
use super::super::cdp::{Connection, RequestId, Session};
use super::super::debug_thread_id;
use super::arming::Target;
use super::steps::{Landed, Skips, Stepping, Through, pause_for_step};
use super::{
    Inspector, Isolate, PauseRequest, bound_runtime, isolate_mut, protocol, send_empty,
    with_native_inspector,
};
use crate::runtime_model::{ReportedLocal, ReportedValue};
use crate::target::traits::{LiveTraceOps, TargetRead};
use crate::{Error, Result, RuntimeId, StopReason, VirtualAddress};
use microscope_lang_node::inspector_protocol;

const INTERRUPT_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

pub(in crate::control) fn interrupt_javascript<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> bool {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return false;
    };
    if inferior.runtimes.inspectors.end_interrupt() {
        return false;
    }
    let mut asked = false;
    for inspector in inferior.runtimes.inspectors.records.values_mut() {
        let Some((link, isolates)) = inspector.status.connected_mut() else {
            continue;
        };
        for (session, isolate) in isolates {
            asked |= ask_pause(&link.connection, session, isolate);
        }
    }
    if asked {
        inferior.runtimes.inspectors.interrupt = Some(std::time::Instant::now() + INTERRUPT_WAIT);
    }
    asked
}

pub(in crate::control) fn interrupt_expired<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    now: std::time::Instant,
) -> Result<()> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };
    if inferior
        .runtimes
        .inspectors
        .interrupt
        .is_none_or(|deadline| deadline > now)
    {
        return Ok(());
    }
    inferior.runtimes.inspectors.end_interrupt();
    record!("V8 did not pause in time; every thread stops natively");
    if inferior.run.execution().is_none() {
        return Ok(());
    }
    super::super::run_control::pause_natively(ctrl)
}

pub(super) fn ask_pause(connection: &Connection, session: &Session, isolate: &mut Isolate) -> bool {
    if isolate.resuming {
        isolate.pause = PauseRequest::Deferred;
        return true;
    }
    let sent = send_empty(connection, session, inspector_protocol::PAUSE).is_ok();
    if sent {
        isolate.pause = PauseRequest::Sent;
    }
    sent
}

#[derive(Debug)]
pub(super) struct Paused {
    hits: Vec<Arc<str>>,

    placed_here: Vec<u64>,

    pub(super) thread: Option<Pid>,

    judged: bool,

    reason: Option<StopReason>,

    published: bool,

    pub(super) frames: Vec<PausedFrame>,

    pub(super) bound: BTreeMap<VirtualAddress, usize>,

    pub(super) listing: BTreeMap<RequestId, (usize, usize)>,

    /// How many frames, from the innermost, V8 was asked to list the variables of.
    listed: usize,

    exception: Option<Thrown>,

    answers: Answers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Answers {
    Interrupt,

    Statement,

    Nothing,
}

impl Paused {
    pub(super) fn interrupt_answered(&mut self) {
        if !self.listing.is_empty() && self.answers == Answers::Interrupt {
            self.answers = Answers::Nothing;
        }
    }

    fn ready(&self) -> bool {
        !self.judged && self.listing.is_empty()
    }

    pub(super) fn depth_holding(&self, thread: crate::ThreadId) -> Option<usize> {
        (self.judged && self.thread.map(debug_thread_id) == Some(thread))
            .then_some(self.frames.len())
    }

    fn list(&mut self, connection: &Connection, session: &Session, frames: usize) {
        let asked = self.listed;
        self.listed = frames.min(self.frames.len());
        for (index, frame) in self.frames.iter_mut().enumerate().take(frames).skip(asked) {
            frame.list(connection, session, index, &mut self.listing);
        }
    }
}

#[derive(Debug)]
struct Thrown {
    uncaught: bool,

    description: Arc<str>,
}

impl Thrown {
    fn of(params: &serde_json::Value) -> Option<Self> {
        if !matches!(
            params["reason"].as_str(),
            Some("exception" | "promiseRejection")
        ) {
            return None;
        }
        let data = &params["data"];
        let description = data["description"]
            .as_str()
            .map(Arc::from)
            .or_else(|| data.get("value").map(|value| value.to_string().into()))
            .unwrap_or_else(|| "an exception V8 did not describe".into());
        Some(Self {
            uncaught: data["uncaught"].as_bool().unwrap_or(false),
            description,
        })
    }
}

#[derive(Debug)]
pub(super) struct PausedFrame {
    pub(super) reported: serde_json::Value,

    pub(super) path: Option<Arc<str>>,

    pub(super) line: u64,
    pub(super) column: u64,

    scopes: Vec<Option<std::result::Result<Vec<ReportedLocal>, Arc<str>>>>,

    pub(super) given: Vec<(usize, Arc<str>, serde_json::Value, ReportedValue)>,
}

impl PausedFrame {
    pub(super) fn all(
        scripts: &BTreeMap<Arc<str>, Arc<str>>,
        pause: &serde_json::Value,
    ) -> Vec<Self> {
        let frames = pause["callFrames"].as_array().into_iter().flatten();
        frames.map(|frame| Self::new(scripts, frame)).collect()
    }

    fn new(scripts: &BTreeMap<Arc<str>, Arc<str>>, frame: &serde_json::Value) -> Self {
        Self {
            reported: frame.clone(),
            path: frame
                .pointer("/location/scriptId")
                .and_then(serde_json::Value::as_str)
                .and_then(|id| scripts.get(id))
                .map(|url| Arc::from(inspector_protocol::script_path(url).as_ref())),
            line: frame
                .pointer("/location/lineNumber")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(u64::MAX),
            column: frame
                .pointer("/location/columnNumber")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(u64::MAX),
            scopes: vec![None; listed_scopes(scope_chain(frame)).len()],
            given: Vec::new(),
        }
    }

    fn list(
        &mut self,
        connection: &Connection,
        session: &Session,
        index: usize,
        listing: &mut BTreeMap<RequestId, (usize, usize)>,
    ) {
        let chain = scope_chain(&self.reported);
        let listed = listed_scopes(chain);
        debug_assert_eq!(listed.len(), self.scopes.len(), "frame {index}'s scopes");
        for ((position, slot), scope) in self
            .scopes
            .iter_mut()
            .enumerate()
            .zip(listed.into_iter().filter_map(|index| chain.get(index)))
        {
            let sent = scope
                .pointer("/object/objectId")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| Arc::<str>::from("V8 gave the scope no object"))
                .and_then(|object| {
                    connection
                        .send(
                            session,
                            inspector_protocol::GET_PROPERTIES,
                            serde_json::json!({
                                "objectId": object,
                                "ownProperties": true,
                                "accessorPropertiesOnly": false,
                                "generatePreview": false,
                            }),
                        )
                        .map_err(|error| Arc::from(error.to_string()))
                });
            match sent {
                Ok(request) => {
                    listing.insert(request, (index, position));
                }
                Err(reason) => *slot = Some(Err(reason)),
            }
        }
    }

    pub(super) fn assigned(
        &mut self,
        scope: usize,
        name: &str,
        argument: &serde_json::Value,
        value: &ReportedValue,
    ) {
        self.given
            .retain(|(at, given, ..)| (*at, &**given) != (scope, name));
        self.given
            .push((scope, name.into(), argument.clone(), value.clone()));
        let chain = scope_chain(&self.reported);
        let Some(position) = listed_scopes(chain)
            .iter()
            .position(|&index| index == scope)
        else {
            return;
        };
        if let Some(Some(Ok(listed))) = self.scopes.get_mut(position) {
            for local in listed.iter_mut().filter(|local| &*local.name == name) {
                local.value = value.clone();
            }
        }
    }

    fn locals(&self) -> crate::runtime_model::ReportedLocals {
        let chain = scope_chain(&self.reported);
        let mut locals = Vec::new();
        for (scope, index) in self.scopes.iter().zip(listed_scopes(chain)) {
            let block = chain
                .get(index)
                .is_some_and(|listed| listed["type"] == "block");
            match scope {
                Some(Ok(scope)) => locals.extend(
                    scope
                        .iter()
                        .cloned()
                        .map(|local| ReportedLocal { block, ..local }),
                ),
                Some(Err(reason)) => return Err(Arc::clone(reason)),
                None => return Err("V8 did not list the frame's variables before the stop".into()),
            }
        }
        Ok(locals.into())
    }
}

struct ScriptFrame {
    path: Arc<str>,
    line: u64,
    column: u64,
    frame: Option<VirtualAddress>,
}

pub(super) type PauseKey = (RuntimeId, Session);

pub(super) fn inspector_paused<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
    params: &serde_json::Value,
) -> Result<()> {
    let mut hits: Vec<Arc<str>> = params["hitBreakpoints"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|hit| hit.as_str().map(Arc::from))
        .collect();
    record!("V8 paused in {session:?}: {} {hits:?}", params["reason"]);
    if super::arming::search_scripts(ctrl, runtime, session) {
        record!("the pause waits for V8 to set the breakpoints in functions");
        if let Some(isolate) = isolate_mut(ctrl, runtime, session) {
            isolate.deferred = Some(params.clone());
        }
        return Ok(());
    }
    if params["reason"] == inspector_protocol::INSTRUMENTATION {
        // V8 keeps a step or a pause that is under way through this one.
        let_v8_go(ctrl, runtime, session);
        return Ok(());
    }
    let depth = params["callFrames"].as_array().map_or(0, Vec::len);
    let at_loader = super::loader::paused(ctrl, runtime, session, &mut hits);
    let landed = super::steps::landed(ctrl, runtime, session, &mut hits, depth);
    if hits.is_empty()
        && (at_loader && super::steps::runs_on(ctrl, runtime, session, usize::MAX)
            || landed == Landed::Deeper)
    {
        let_v8_go(ctrl, runtime, session);
        return Ok(());
    }
    let Some((at_sentinel, placed_here)) =
        sentinel_pause(ctrl, runtime, session, &mut hits, params)
    else {
        return Ok(());
    };
    if params["reason"] == inspector_protocol::BREAK_ON_START && hits.is_empty() {
        let_v8_go(ctrl, runtime, session);
        return Ok(());
    }
    let asked = isolate_mut(ctrl, runtime, session)
        .is_some_and(|isolate| std::mem::take(&mut isolate.pause) == PauseRequest::Sent);
    let statement = !asked
        && !at_sentinel
        && !at_loader
        && landed == Landed::Elsewhere
        && hits.is_empty()
        && placed_here.is_empty()
        && params["reason"] == "other";
    if hits.is_empty()
        && placed_here.is_empty()
        && super::steps::step_goes_on(ctrl, runtime, session, params, statement)
    {
        return Ok(());
    }
    let interrupted = ctrl
        .session
        .inferior()
        .is_some_and(|inferior| inferior.runtimes.inspectors.interrupt.is_some());
    let Some(inspector) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.records.get_mut(&runtime))
    else {
        return Ok(());
    };
    let Some((link, isolate)) = inspector.status.connected_isolate(session) else {
        return Ok(());
    };
    let frames = PausedFrame::all(&isolate.scripts, params);
    // A breakpoint's condition needs only the innermost frame, and often does not stop.
    let needed = if interrupted || (hits.is_empty() && placed_here.is_empty()) {
        frames.len()
    } else {
        1
    };
    let mut paused = Paused {
        hits,
        placed_here,
        thread: None,
        judged: false,
        reason: None,
        published: false,
        frames,
        bound: BTreeMap::new(),
        listing: BTreeMap::new(),
        listed: 0,
        exception: Thrown::of(params),
        answers: if interrupted {
            Answers::Interrupt
        } else if statement {
            Answers::Statement
        } else {
            Answers::Nothing
        },
    };
    paused.list(&link.connection, session, needed);
    let listed = paused.listing.is_empty();
    isolate.paused = Some(paused);
    if listed {
        judge_inspector_pause(ctrl)?;
    }
    Ok(())
}

/// Moving the sentinel makes V8 set it again in every script, so it moves once for this many
/// repeated pauses, or for as many as the scripts it leaves out already.
pub(super) const REPEATED_PAUSES: usize = 100;

fn sentinel_pause<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
    hits: &mut Vec<Arc<str>>,
    params: &serde_json::Value,
) -> Option<(bool, Vec<u64>)> {
    let isolate = isolate_mut(ctrl, runtime, session)?;
    let location = params
        .pointer("/callFrames/0/location")
        .unwrap_or(&serde_json::Value::Null);
    let sentinel = isolate
        .sentinel
        .as_ref()
        .and_then(|sentinel| sentinel.placement.id.clone());
    let at_sentinel = sentinel.as_ref().is_some_and(|id| hits.contains(id));
    if !at_sentinel {
        return Some((false, Vec::new()));
    }
    hits.retain(|hit| Some(hit) != sentinel.as_ref());
    let placements = isolate.sites.values().flat_map(|site| &site.placements);
    if super::arming::awaits_mapped(placements, params) {
        record!("the sentinel's pause waits for V8 to set its script's breakpoints");
        isolate.deferred = Some(params.clone());
        return None;
    }
    let placed_here = placed_at(isolate, location);
    let in_function = params
        .pointer("/callFrames/0/functionName")
        .and_then(serde_json::Value::as_str)
        .is_some_and(|name| !name.is_empty());
    // In a script that begins with a function or a loop, the sentinel pauses every call or turn.
    if let Some(script) = location["scriptId"].as_str()
        && (!isolate.entered.insert(script.into()) || in_function)
        && let Some(url) = isolate.scripts.get(script)
    {
        isolate.repeats.push(Arc::clone(url));
        if isolate.repeats.len() >= REPEATED_PAUSES.max(isolate.unwatched.len()) {
            isolate.unwatched.extend(isolate.repeats.drain(..));
            super::arming::sync_inspector(ctrl, runtime);
        }
    }
    let depth = params["callFrames"].as_array().map_or(0, Vec::len);
    if hits.is_empty()
        && placed_here.is_empty()
        && super::steps::runs_on(ctrl, runtime, session, depth)
    {
        let_v8_go(ctrl, runtime, session);
        return None;
    }
    Some((true, placed_here))
}
fn let_v8_go<P: LiveTraceOps>(ctrl: &Controller<P>, runtime: RuntimeId, session: &Session) {
    if let Some(link) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.runtimes.inspectors.records.get(&runtime))
        .and_then(|inspector| inspector.status.link())
    {
        let _ = send_empty(&link.connection, session, inspector_protocol::RESUME);
    }
}
pub(super) fn scope_listed<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
    id: RequestId,
    result: std::result::Result<serde_json::Value, super::super::cdp::CdpError>,
) -> Result<()> {
    let Some(paused) = paused_mut(ctrl, &(runtime, session.clone())) else {
        return Ok(());
    };
    let Some((frame, scope)) = paused.listing.remove(&id) else {
        return Ok(());
    };
    let listed = result
        .map_err(|error| Arc::from(error.to_string()))
        .and_then(|properties| protocol::scope_locals(&properties));
    if let Some(slot) = paused
        .frames
        .get_mut(frame)
        .and_then(|frame| frame.scopes.get_mut(scope))
    {
        *slot = Some(listed);
    }
    if paused.listing.is_empty() {
        judge_inspector_pause(ctrl)?;
    }
    Ok(())
}
fn judge_inspector_pause<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    if inferior.run.stop().is_none() && inferior.run.execution().is_some() {
        super::super::internal_stops::queue_internal_edit(
            ctrl,
            super::super::Edit::InspectorPaused,
        )?;
        super::super::run_control::finish_barrier_if_ready(ctrl)?;
    }
    Ok(())
}
#[cfg_attr(
    not(debug_assertions),
    expect(unused_variables, reason = "only recorded")
)]
pub(in crate::control) fn apply_inspector_pauses<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let Some(inferior) = ctrl.session.inferior() else {
        return;
    };
    let mut ready = Vec::new();
    for (&runtime, inspector) in &inferior.runtimes.inspectors.records {
        for (session, isolate) in inspector.status.isolates() {
            if isolate.paused.as_ref().is_some_and(Paused::ready) {
                ready.push((runtime, session.clone()));
            }
        }
    }
    ready.sort_by_key(|(_, session)| session.path().len());
    if !ready.is_empty()
        && let Err(error) = super::super::libraries::refresh_libraries(ctrl)
    {
        record!("modules are not refreshed for V8's pauses: {error}");
    }
    keep_memory(ctrl, true);
    for key in ready {
        judge_pause(ctrl, &key);
    }
    keep_memory(ctrl, false);
}

fn keep_memory<P: LiveTraceOps>(ctrl: &mut Controller<P>, keep: bool) {
    if let Some(inferior) = ctrl.session.inferior_mut() {
        inferior.runtimes.inspectors.memory = keep.then(Default::default);
    }
}
#[cfg_attr(
    not(debug_assertions),
    expect(unused_variables, reason = "only recorded")
)]
fn judge_pause<P: LiveTraceOps>(ctrl: &mut Controller<P>, key: &PauseKey) {
    let thread = paused_thread(ctrl, key);
    let fallback = ctrl.session.inferior().map(|inferior| inferior.main_thread);
    let Some(paused) = paused_mut(ctrl, key) else {
        return;
    };
    paused.judged = true;
    paused.thread = thread.as_ref().ok().copied();
    let decided = paused.reason.clone();
    let (pid, reason) = match thread {
        Ok(pid) => {
            if let Err(error) = bind_paused_frames(ctrl, key, pid) {
                record!("the pause's frames are not bound: {error}");
            }
            (pid, decided.or_else(|| pause_reason(ctrl, key, pid)))
        }
        Err(description) => {
            let Some(pid) = fallback else { return };
            (pid, Some(StopReason::RuntimeEvent { description }))
        }
    };
    let Some(paused) = paused_mut(ctrl, key) else {
        return;
    };
    paused.reason.clone_from(&reason);
    let interrupted = paused.answers == Answers::Interrupt;
    let Some(reason) = reason else {
        record!("V8's pause stops for none of microscope's breakpoints or steps");
        return;
    };
    if list_callers(ctrl, key) {
        return;
    }
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return;
    };
    if let Some(thread) = inferior.threads.get_mut(&pid)
        && thread.reason.as_ref().is_none_or(|current| {
            super::super::classify::visible_stop_priority(&reason)
                > super::super::classify::visible_stop_priority(current)
        })
    {
        thread.reason = Some(reason.clone());
    }
    if let Some(barrier) = inferior.run.barrier_mut() {
        barrier.offer(Some(pid), reason);
        if interrupted {
            barrier.pause();
        }
    }
}
/// Asks V8 for the variables of the frames it has not listed. The pause is then judged again.
fn list_callers<P: LiveTraceOps>(ctrl: &mut Controller<P>, (runtime, session): &PauseKey) -> bool {
    let Some((link, isolate)) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.records.get_mut(runtime))
        .and_then(|inspector| inspector.status.connected_isolate(session))
    else {
        return false;
    };
    let Some(paused) = isolate.paused.as_mut() else {
        return false;
    };
    paused.list(&link.connection, session, paused.frames.len());
    if paused.listing.is_empty() {
        return false;
    }
    paused.judged = false;
    paused.thread = None;
    true
}
fn pause_reason<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    key: &PauseKey,
    pid: Pid,
) -> Option<StopReason> {
    let (runtime, session) = key;
    let inferior = ctrl.session.inferior()?;
    let isolate = inferior
        .runtimes
        .inspectors
        .records
        .get(runtime)?
        .status
        .isolates()
        .get(session)?;
    let paused = isolate.paused.as_ref()?;
    let numbers = paused
        .hits
        .iter()
        .filter_map(|hit| {
            isolate
                .sites
                .iter()
                .find(|(_, site)| {
                    site.placements
                        .iter()
                        .any(|placement| placement.id.as_ref() == Some(hit))
                })
                .map(|(&number, _)| number)
        })
        .chain(paused.placed_here.iter().copied())
        .collect::<BTreeSet<_>>();
    let owners = numbers
        .iter()
        .filter_map(|&number| inferior.traps.managed.site(*runtime, number))
        .map(|(_, owner)| owner)
        .collect::<BTreeSet<_>>();
    let depth = paused.frames.len();
    let answers = paused.answers;
    let exception = paused.exception.as_ref().and_then(|thrown| {
        let filter = inspector_protocol::exception_filter(
            ctrl.runtimes.exception_stops.as_runtime(),
            thrown.uncaught,
        )?;
        Some(StopReason::LanguageException(crate::LanguageException {
            kind: filter.kind,
            message: Arc::clone(&thrown.description),
            value: None,
        }))
    });
    let hits = if owners.is_empty() {
        Arc::from([])
    } else {
        super::super::breakpoints::judge_hits(ctrl, pid, &owners, None)
    };
    if !hits.is_empty() {
        return Some(StopReason::Breakpoint {
            address: None,
            hits,
        });
    }
    if exception.is_some() {
        return exception;
    }
    let answered = match answers {
        Answers::Statement => Some(StopReason::ProgramBreakpoint { address: None }),
        Answers::Interrupt => Some(StopReason::Pause),
        Answers::Nothing => None,
    };
    super::steps::inspector_step_end(ctrl, key, pid, depth).or(answered)
}
fn paused_thread<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    key: &PauseKey,
) -> std::result::Result<Pid, Arc<str>> {
    let inferior = ctrl.session.inferior().ok_or("the process is gone")?;
    if key.1.path().is_empty() {
        return Ok(inferior.main_thread);
    }
    let paused = paused(ctrl, key).ok_or("V8 no longer holds this pause")?;
    let id = (paused.frames.first())
        .and_then(|frame| frame.reported.get("callFrameId")?.as_str())
        .and_then(inspector_protocol::isolate_id);
    let mut threads = id.map_or(Ok(Vec::new()), |id| {
        let bound = bound_runtime(ctrl, inferior, key.0).ok_or("the runtime is gone")?;
        if bound.model.native_inspector().is_none() {
            return Ok(Vec::new());
        }
        with_native_inspector(
            ctrl,
            inferior,
            &bound,
            inferior.memory_thread(),
            "the runtime has no native inspector",
            |stop, node| node.inspector_threads(stop, id),
        )
    })?;
    if threads.len() > 1 {
        // V8's helper threads can hold the isolate too, but do not run its scripts.
        threads.retain(|&pid| script_frames(ctrl, pid).is_ok_and(|frames| !frames.is_empty()));
    }
    match threads.as_slice() {
        [pid] => Ok(*pid),
        _ => Err("no native thread can be proved to hold V8's worker pause; its locals and breakpoint hits are not attributed".into()),
    }
}
fn script_frames<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Result<Vec<ScriptFrame>> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let presentation =
        crate::inspect::frames::presentation_for_thread(&ctrl.target_view(), pid, None)?;
    let root = super::super::frames::StackRoot::of_thread(pid);
    let stack = crate::inspect::frames::physical_stack(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &root,
        crate::unwind::DEFAULT_MAX_FRAMES,
    )?;
    let modules = ctrl
        .target_view()
        .unwind_modules(&ctrl.process_view(inferior));
    let expanded = crate::inspect::frames::expand_backtrace(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &root,
        &stack,
        crate::unwind::DEFAULT_MAX_FRAMES,
        &modules,
        Some(&presentation),
    )?;
    let mut frames = Vec::new();
    for frame in expanded
        .trace
        .frames
        .iter()
        .filter(|frame| protocol::is_script_frame(frame))
    {
        let Some(place) = frame
            .recorded
            .as_ref()
            .and_then(|recorded| recorded.generated.as_ref().or(recorded.place.as_ref()))
        else {
            continue;
        };
        let resolved = crate::inspect::frames::resolved_in(
            &ctrl.target_view(),
            &ctrl.process_view(inferior),
            &root,
            &stack,
            &modules,
            &expanded,
            frame.id,
        )?;
        frames.push(ScriptFrame {
            path: Arc::clone(&place.path),
            line: u64::from(place.line),
            column: u64::from(place.column),
            frame: match resolved.scope {
                super::super::frames::FrameScope::Interpreted { frame, .. } => Some(frame.address),
                _ => None,
            },
        });
    }
    Ok(frames)
}
pub(super) fn bind_paused_frames<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    key: &PauseKey,
    pid: Pid,
) -> Result<()> {
    let frames = script_frames(ctrl, pid)?;
    let Some(paused) = paused(ctrl, key) else {
        return Ok(());
    };
    let mut bound = BTreeMap::new();
    let mut indices = BTreeMap::new();
    for (index, (frame, listed)) in frames.iter().zip(&paused.frames).enumerate() {
        if Some(frame.line) != listed.line.checked_add(1)
            || Some(frame.column) != listed.column.checked_add(1)
            || listed.path.as_ref().is_some_and(|path| path != &frame.path)
        {
            record!(
                "V8's frames part from the stack's at {}:{}",
                frame.line,
                frame.column
            );
            break;
        }
        if let Some(address) = frame.frame {
            bound.insert(address, listed.locals());
            indices.insert(address, index);
        }
    }
    if let Some(paused) = paused_mut(ctrl, key) {
        paused.bound = indices;
    }
    record!("V8 named the locals of {} frames", bound.len());
    if let Some(inferior) = ctrl.session.inferior_mut() {
        inferior.runtimes.inspectors.locals.extend(bound);
    }
    Ok(())
}
pub(in crate::control) fn mark_published_pause<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    reason: &StopReason,
) {
    if let Some(inferior) = ctrl.session.inferior_mut() {
        for isolate in inferior.runtimes.inspectors.isolates_mut() {
            if let Some(paused) = isolate.paused.as_mut().filter(|paused| {
                paused.thread == Some(pid)
                    || (paused.thread.is_none()
                        && matches!(reason, StopReason::RuntimeEvent { .. })
                        && paused.reason.as_ref() == Some(reason))
            }) {
                paused.published = true;
            }
        }
    }
}
pub(in crate::control) fn resume_inspectors<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    resumed: &BTreeSet<Pid>,
) -> Result<()> {
    let skips = Skips {
        places: &ctrl.steps.step_skips,
        runtime: ctrl.steps.runtime,
    };
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };
    let main = inferior.main_thread;
    let mut held = false;
    let mut ended = false;
    let inspectors = &mut inferior.runtimes.inspectors;
    for inspector in inspectors.records.values_mut() {
        let Inspector {
            status,
            step,
            gate,
            assigning,
            through,
            ..
        } = inspector;
        let Some((link, isolates)) = status.connected_mut() else {
            continue;
        };
        for (session, isolate) in isolates.iter_mut() {
            if let Some(assignment) = inspector_assigning(assigning, session, isolate, resumed) {
                super::assignments::begin(&link.connection, session, isolate, assignment);
                ended |= assignment.ended();
                continue;
            }
            let target = Target {
                connection: &link.connection,
                session,
                maps: &inspectors.maps,
            };
            held |= resume_isolate(&target, isolate, (step, through), &skips, resumed);
        }
        if resumed.contains(&main)
            && let Some(isolate) = isolates.get_mut(&Session::main())
        {
            pause_for_step(&link.connection, isolate, step.as_mut(), gate.as_mut());
        }
    }
    let judged = inferior
        .runtimes
        .inspectors
        .records
        .values()
        .any(|inspector| {
            inspector
                .status
                .isolates()
                .values()
                .any(|isolate| isolate.paused.as_ref().is_some_and(|paused| paused.judged))
        });
    if !judged {
        inferior.runtimes.inspectors.locals.clear();
    }
    if held {
        super::super::internal_stops::queue_internal_edit(
            ctrl,
            super::super::Edit::InspectorPaused,
        )?;
    }
    if ended {
        super::super::internal_stops::queue_internal_edit(
            ctrl,
            super::super::Edit::InspectorAssigned,
        )?;
    }
    Ok(())
}

fn paused<'a, P: TargetRead>(
    ctrl: &'a Controller<P>,
    (runtime, session): &PauseKey,
) -> Option<&'a Paused> {
    ctrl.session
        .inferior()?
        .runtimes
        .inspectors
        .records
        .get(runtime)?
        .status
        .isolates()
        .get(session)?
        .paused
        .as_ref()
}
fn paused_mut<'a, P: TargetRead>(
    ctrl: &'a mut Controller<P>,
    (runtime, session): &PauseKey,
) -> Option<&'a mut Paused> {
    isolate_mut(ctrl, *runtime, session)?.paused.as_mut()
}
pub(in crate::control) fn inspector_holds<P: TargetRead>(
    ctrl: &Controller<P>,
    thread: crate::ThreadId,
) -> bool {
    ctrl.session.inferior().is_some_and(|inferior| {
        inferior
            .runtimes
            .inspectors
            .records
            .values()
            .flat_map(|inspector| inspector.status.isolates().values())
            .filter_map(|isolate| isolate.paused.as_ref()?.thread)
            .any(|pid| debug_thread_id(pid) == thread)
    })
}

fn placed_at(isolate: &Isolate, location: &serde_json::Value) -> Vec<u64> {
    let (Some(script), Some(line), Some(column)) = (
        location["scriptId"].as_str(),
        location["lineNumber"].as_u64(),
        location["columnNumber"].as_u64(),
    ) else {
        return Vec::new();
    };
    isolate
        .sites
        .iter()
        .filter(|(_, site)| {
            site.placements.iter().any(|placement| {
                placement.mapped.as_ref().is_some_and(|(id, at)| {
                    let at = placement.actual.unwrap_or_else(|| {
                        (
                            u64::from(at.line.zero_based()),
                            u64::from(at.column.zero_based()),
                        )
                    });
                    **id == *script && at == (line, column)
                })
            })
        })
        .map(|(&number, _)| number)
        .collect()
}

fn inspector_assigning<'a>(
    assigning: &'a mut Option<super::assignments::Assigning>,
    session: &Session,
    isolate: &Isolate,
    resumed: &BTreeSet<Pid>,
) -> Option<&'a mut super::assignments::Assigning> {
    assigning.as_mut().filter(|assignment| {
        assignment.unbegun()
            && assignment.session == *session
            && isolate
                .paused
                .as_ref()
                .and_then(|paused| paused.thread)
                .is_some_and(|thread| resumed.contains(&thread))
    })
}

fn resume_isolate(
    target: &Target<'_>,
    isolate: &mut Isolate,
    (step, through): (&mut Option<Stepping>, &mut Option<Through>),
    skips: &Skips<'_>,
    resumed: &BTreeSet<Pid>,
) -> bool {
    let session = target.session;
    let Some(paused) = isolate.paused.as_mut() else {
        return false;
    };
    if !paused.judged {
        return paused.listing.is_empty();
    }
    if paused
        .thread
        .is_some_and(|thread| !resumed.contains(&thread))
    {
        return false;
    }
    if paused.reason.is_some() && !paused.published {
        record!("the pause in {session:?} stays held for its own stop");
        paused.judged = false;
        paused.thread = None;
        return true;
    }
    let command = match step.as_mut().filter(|step| step.session == *session) {
        Some(step) => {
            step.sent = true;
            if isolate.landing.step != Some(step.number) {
                let frames = std::mem::take(&mut paused.frames);
                isolate.seek_landing(target, step, &frames, skips);
            }
            step.command
        }
        None => continue_through(through.as_ref(), session, paused),
    };
    if command != inspector_protocol::STEP_OUT
        && through
            .as_ref()
            .is_some_and(|through| through.session == *session)
    {
        *through = None;
    }
    isolate.resuming |= isolate.search.resume(target, command);
    isolate.paused = None;
    false
}

fn continue_through(through: Option<&Through>, session: &Session, paused: &Paused) -> &'static str {
    match through {
        Some(through)
            if through.session == *session
                && paused.thread == Some(through.thread)
                && paused.reason.is_none()
                && paused.frames.len() > through.depth =>
        {
            inspector_protocol::STEP_OUT
        }
        _ => inspector_protocol::RESUME,
    }
}

fn scope_chain(frame: &serde_json::Value) -> &[serde_json::Value] {
    frame["scopeChain"]
        .as_array()
        .map_or(&[][..], Vec::as_slice)
}

fn listed_scopes(chain: &[serde_json::Value]) -> Vec<usize> {
    let local = chain
        .iter()
        .position(|scope| scope["type"] == "local")
        .unwrap_or(chain.len());
    let blocks = chain
        .iter()
        .enumerate()
        .take(local)
        .rev()
        .filter(|(_, scope)| scope["type"] == "block")
        .map(|(index, _)| index);
    (local..chain.len().min(local + 1)).chain(blocks).collect()
}
