use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde_json::{Value, json};

use crate::ThreadId as Pid;

use super::super::Controller;
use super::super::cdp::{Connection, RequestId, Session};
use super::super::debug_thread_id;
use super::arming::Target;
use super::pauses::{PauseKey, PausedFrame, ask_pause};
use super::{Isolate, Placement, bound_runtime, inspector_mut, send_empty, with_native_inspector};
use crate::runtime_model::RuntimeStep;
use crate::target::traits::{LiveTraceOps, TargetRead};
use crate::{Result, RuntimeId, StepKind, StopReason, VirtualAddress};
use microscope_lang_node::inspector_protocol;

/// V8 takes longer for each breakpoint a function already has, so only this many are set on each
/// side of the call.
const NEAREST_LANDINGS: usize = 64;

#[derive(Debug)]
pub(super) struct Stepping {
    pub(super) number: u64,
    pub(super) kind: crate::StepKind,

    pub(super) session: Session,

    pub(super) depth: Option<usize>,

    pub(super) command: &'static str,

    pub(super) sent: bool,

    pub(super) skipped: u32,
}

impl Stepping {
    /// Whether a call this deep is one the step passes over.
    fn passes_over(&self, depth: usize) -> bool {
        matches!(
            self.kind,
            crate::StepKind::OverSource | crate::StepKind::Out
        ) && self.depth.is_some_and(|began| depth > began)
    }
}

/// The code that steps do not stop in.
#[derive(Debug, Clone, Copy)]
pub(super) struct Skips<'a> {
    pub(super) places: &'a crate::StepSkips,
    pub(super) runtime: crate::StepRuntime,
}

impl Skips<'_> {
    pub(super) fn skip(&self, url: &str) -> bool {
        (url.starts_with("node:") && self.runtime == crate::StepRuntime::Skip)
            || self.places.matches(&inspector_protocol::script_path(url))
    }
}

/// Whether the program runs on from a pause that the user is not to see, this deep in calls. V8
/// has forgotten the step that was under way, so the step then ends at its landing.
pub(super) fn runs_on<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
    depth: usize,
) -> bool {
    let Some((target, isolate, step)) = (ctrl.session.inferior_mut())
        .and_then(|inferior| inferior.runtimes.inspectors.stepping(runtime, session))
    else {
        return false;
    };
    isolate.pause != super::PauseRequest::Sent
        && step.is_none_or(|step| step.passes_over(depth) && isolate.landing.set(&target))
}

/// Whether V8 paused where the step under way comes back to. Takes the breakpoints there out of
/// `hits`.
pub(super) fn landed<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
    hits: &mut Vec<Arc<str>>,
    depth: usize,
) -> Landed {
    let Some((_, isolate, step)) = (ctrl.session.inferior_mut())
        .and_then(|inferior| inferior.runtimes.inspectors.stepping(runtime, session))
    else {
        return Landed::Elsewhere;
    };
    let landed = isolate.landing.landed(hits, depth);
    match (landed, step) {
        // The pause also answers the interrupt.
        (Landed::Deeper, _) if isolate.pause == super::PauseRequest::Sent => Landed::Elsewhere,
        (Landed::Here, Some(step)) => {
            step.skipped = 0;
            step.command = match step.kind {
                crate::StepKind::IntoSource => inspector_protocol::STEP_INTO,
                _ => inspector_protocol::STEP_OVER,
            };
            landed
        }
        _ => landed,
    }
}

pub(super) fn step_goes_on<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
    params: &serde_json::Value,
    statement: bool,
) -> bool {
    let skips = Skips {
        places: &ctrl.steps.step_skips,
        runtime: ctrl.steps.runtime,
    };
    let Some((target, isolate, step)) = (ctrl.session.inferior_mut())
        .and_then(|inferior| inferior.runtimes.inspectors.stepping(runtime, session))
    else {
        return false;
    };
    let location = params
        .pointer("/callFrames/0/location")
        .unwrap_or(&serde_json::Value::Null);
    let top = location["scriptId"]
        .as_str()
        .and_then(|id| isolate.scripts.get(id));
    let original = top.and_then(|url| {
        let map = (target.maps).get(&*inspector_protocol::script_path(url))?;
        map.map().ok()?;
        let generated = crate::RecordedPlace {
            path: Arc::clone(url),
            line: u32::try_from(location["lineNumber"].as_u64()? + 1).ok()?,
            column: u32::try_from(location["columnNumber"].as_u64()? + 1).ok()?,
        };
        Some(map.original(&generated))
    });
    let unmapped = matches!(original, Some(Err(_)));
    let skip = match (top, original) {
        (None, _) => false,
        (Some(_), Some(Err(_))) => true,
        (Some(_), Some(Ok(original))) => skips.skip(&original.path),
        (Some(url), None) => skips.skip(url),
    };
    if !skip {
        return false;
    }
    let command = match (params["reason"].as_str(), step) {
        (Some("step" | "other" | "ambiguous"), Some(step)) => {
            let repeats = unmapped && step.depth.is_some();
            if repeats && params.pointer("/callFrames/0").is_some_and(returns) {
                let frames = PausedFrame::all(&isolate.scripts, params);
                isolate.seek_landing(&target, step, &frames, &skips);
            }
            // V8 can lose a step on its way through code that steps do not stop in.
            let lands = !repeats && isolate.landing.set(&target);
            if step.skipped < MAX_SKIPPED {
                step.skipped += 1;
                if repeats {
                    step.command
                } else {
                    inspector_protocol::STEP_INTO
                }
            } else if lands {
                inspector_protocol::RESUME
            } else {
                return false;
            }
        }
        (Some("exception" | "promiseRejection"), step)
            if params.pointer("/data/uncaught") != Some(&serde_json::Value::Bool(true)) =>
        {
            step.map_or(inspector_protocol::RESUME, |step| step.command)
        }
        (Some("other"), None) if statement => inspector_protocol::RESUME,
        _ => return false,
    };
    target.send_empty(command).is_ok()
}
pub(super) fn inspector_step_end<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    key: &PauseKey,
    pid: Pid,
    depth: usize,
) -> Option<StopReason> {
    let (runtime, session) = key;
    let (target, isolate, step) =
        (ctrl.session.inferior_mut()?.runtimes.inspectors).stepping(*runtime, session)?;
    let step = step?;
    if !ends_step(step, depth) {
        step.command = if isolate.landing.set(&target) {
            inspector_protocol::RESUME
        } else {
            inspector_protocol::STEP_OUT
        };
        step.sent = false;
        return None;
    }
    let number = step.number;
    let incomplete = (step.skipped >= MAX_SKIPPED).then(|| {
        Arc::from(format!(
            "the step went through {MAX_SKIPPED} statements of Node's own scripts and stopped there"
        ))
    });
    super::super::runtime_steps::runtime_step_end(ctrl, pid, *runtime, number, incomplete, None)
}

pub(in crate::control) fn javascript_step_from_native<P: TargetRead>(
    ctrl: &Controller<P>,
    stop_id: crate::protocol::StopId,
    pid: Pid,
    frame: crate::StackFrameId,
    kind: crate::StepKind,
) -> Option<RuntimeId> {
    let inferior = ctrl.session.inferior()?;
    if !matches!(
        kind,
        crate::StepKind::IntoSource | crate::StepKind::OverSource
    ) || pid != inferior.main_thread
        || super::pauses::inspector_holds(ctrl, debug_thread_id(pid))
    {
        return None;
    }
    let runtime = inferior
        .runtimes
        .inspectors
        .records
        .iter()
        .find(|(_, inspector)| inspector.status.isolates().contains_key(&Session::main()))
        .map(|(&runtime, _)| runtime)?;
    let trace = crate::inspect::frames::backtrace(
        &ctrl.target_view(),
        stop_id,
        &super::super::frames::StackRoot::of_thread(pid),
    )
    .ok()?;
    trace
        .frames
        .iter()
        .find(|candidate| candidate.id == frame)
        .filter(|frame| frame.source.is_none() && frame.recorded.is_none())
        .map(|_| runtime)
}

pub(super) fn pause_for_step(
    connection: &Connection,
    isolate: &mut Isolate,
    step: Option<&mut Stepping>,
    gate: Option<&mut Gate>,
) {
    let Some(step) = step.filter(|step| !step.sent && step.depth.is_none()) else {
        return;
    };
    step.sent = true;
    if isolate.resuming {
        ask_pause(connection, &Session::main(), isolate);
        return;
    }
    let sent = send_empty(connection, &Session::main(), inspector_protocol::PAUSE);
    if sent.is_ok() {
        isolate.pause = super::PauseRequest::Sent;
    }
    if let Some(gate) = gate {
        gate.sent(sent.ok());
    }
}

#[derive(Debug, Clone)]
pub(super) struct Gate {
    pub(super) number: u64,

    entry: crate::VirtualAddress,
    phase: GatePhase,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GatePhase {
    Unsent,
    Sent(Vec<u8>),

    Receiving {
        pid: Pid,
        stack: u64,
        returns_to: crate::VirtualAddress,
    },
    Passed,
}

impl Gate {
    pub(super) const fn new(number: u64, entry: crate::VirtualAddress) -> Self {
        Self {
            number,
            entry,
            phase: GatePhase::Unsent,
        }
    }

    pub(super) fn sent(&mut self, id: Option<super::super::cdp::RequestId>) {
        if self.phase != GatePhase::Unsent {
            return;
        }
        self.phase = id.map_or(GatePhase::Passed, |id| {
            let message = serde_json::json!({
                "id": id.number(),
                "method": inspector_protocol::PAUSE,
                "params": {},
            });
            GatePhase::Sent(message.to_string().into_bytes())
        });
    }

    pub(super) const fn holds(&self, resuming: bool) -> bool {
        match self.phase {
            GatePhase::Unsent => !resuming,
            GatePhase::Sent(_) | GatePhase::Receiving { .. } => true,
            GatePhase::Passed => false,
        }
    }

    pub(super) fn sites(&self) -> Vec<crate::VirtualAddress> {
        match self.phase {
            GatePhase::Unsent | GatePhase::Sent(_) => vec![self.entry],
            GatePhase::Receiving { returns_to, .. } => vec![self.entry, returns_to],
            GatePhase::Passed => Vec::new(),
        }
    }
}

pub(in crate::control) fn step_gate_holds<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> bool {
    ctrl.session.inferior().is_some_and(|inferior| {
        pid == inferior.main_thread
            && inferior
                .runtimes
                .inspectors
                .records
                .values()
                .any(|inspector| {
                    let resuming = inspector
                        .status
                        .isolates()
                        .get(&Session::main())
                        .is_some_and(|isolate| isolate.resuming);
                    inspector.status.link().is_some()
                        && inspector
                            .gate
                            .as_ref()
                            .is_some_and(|gate| gate.holds(resuming))
                })
    })
}
pub(super) fn note_step_gate<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: crate::VirtualAddress,
) -> crate::Result<bool> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(false);
    };
    let Some((runtime, gate)) =
        inferior
            .runtimes
            .inspectors
            .records
            .iter()
            .find_map(|(id, inspector)| {
                let gate = inspector.gate.as_ref()?;
                gate.sites().contains(&address).then(|| (*id, gate.clone()))
            })
    else {
        return Ok(false);
    };
    let registers = ctrl.ptrace.registers(pid)?;
    let phase = match &gate.phase {
        GatePhase::Sent(message) if address == gate.entry => {
            let bound = bound_runtime(ctrl, inferior, runtime).ok_or(crate::Error::NotRunning)?;
            let matches = with_native_inspector(
                ctrl,
                inferior,
                &bound,
                pid,
                "the runtime cannot read a message its inspector received",
                |stop, native| {
                    native.inspector_received_matches(
                        stop,
                        crate::VirtualAddress::new(registers.arguments()[2]),
                        message,
                    )
                },
            )
            .map_err(crate::Error::RuntimeAgent)?;
            if !matches {
                return Ok(true);
            }
            let pending =
                registers.pending_return(|address| ctrl.ptrace.read_word(pid, address))?;
            GatePhase::Receiving {
                pid,
                stack: pending.stack,
                returns_to: pending.returns_to,
            }
        }
        GatePhase::Receiving {
            pid: owner,
            stack,
            returns_to,
        } if pid == *owner && address == *returns_to && registers.stack_pointer() == *stack => {
            record!("the inspector's I/O thread handed the step's pause on");
            GatePhase::Passed
        }
        _ => return Ok(true),
    };
    if let Some(gate) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.records.get_mut(&runtime))
        .and_then(|inspector| inspector.gate.as_mut())
    {
        gate.phase = phase;
    }
    sync_step_gates(ctrl, false)?;
    if !step_gate_holds(
        ctrl,
        ctrl.session
            .inferior()
            .map_or(pid, |inferior| inferior.main_thread),
    ) {
        super::super::libraries::queue_module_refresh(ctrl)?;
    }
    Ok(true)
}
pub(super) fn sync_step_gates<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    remove: bool,
) -> crate::Result<()> {
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };
    let needed = inferior
        .runtimes
        .inspectors
        .records
        .values()
        .filter(|inspector| inspector.status.link().is_some())
        .filter_map(|inspector| inspector.gate.as_ref())
        .flat_map(Gate::sites)
        .collect::<std::collections::BTreeSet<_>>();
    let planted = inferior.runtimes.inspectors.gate_planted.clone();
    let unneeded = if remove && !inferior.repair_under_way() {
        planted.difference(&needed).copied().collect()
    } else {
        Vec::new()
    };
    for address in unneeded {
        inferior.runtimes.inspectors.gate_planted.remove(&address);
        if inferior.runtimes.inspectors.planted().contains(&address) {
            continue;
        }
        super::super::breakpoints::remove_breakpoint_owner_from(
            &ctrl.ptrace,
            inferior,
            address,
            super::super::BreakpointOwner::InspectorHook,
        )?;
    }
    let pid = inferior.memory_thread();
    for &address in needed.difference(&planted) {
        if !inferior.runtimes.inspectors.planted().contains(&address) {
            ctrl.ptrace.install_breakpoint(
                pid,
                &mut inferior.traps.breakpoints,
                address,
                super::super::BreakpointOwner::InspectorHook,
            )?;
        }
        inferior.runtimes.inspectors.gate_planted.insert(address);
    }
    Ok(())
}
pub(super) fn release_step_gate<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> crate::Result<()> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };
    let main = inferior.main_thread;
    let runs = inferior.run.barrier().is_none()
        && !inferior.repair_under_way()
        && inferior
            .run
            .execution()
            .is_some_and(|active| active.resume_threads.contains(&main));
    if runs && !step_gate_holds(ctrl, main) {
        super::super::run_control::continue_thread(ctrl, main)?;
    }
    Ok(())
}

pub(super) fn stepping(
    isolates: &BTreeMap<Session, Isolate>,
    step: &crate::runtime_model::RuntimeStep,
    main: crate::ThreadId,
) -> std::result::Result<Stepping, Arc<str>> {
    let command = match step.kind {
        crate::StepKind::IntoSource => inspector_protocol::STEP_INTO,
        crate::StepKind::OverSource => inspector_protocol::STEP_OVER,
        crate::StepKind::Out => inspector_protocol::STEP_OUT,
        kind => return Err(format!("V8 cannot step JavaScript by {kind:?}").into()),
    };
    let paused = isolates.iter().find_map(|(session, isolate)| {
        let depth = isolate.paused.as_ref()?.depth_holding(step.thread)?;
        Some((session.clone(), depth))
    });
    let (session, depth, command) = match paused {
        Some((session, depth)) => (session, Some(depth), command),
        None if step.thread == main => (Session::main(), None, inspector_protocol::PAUSE),
        None => {
            return Err(
                "JavaScript steps from a native stop run on the main thread; on a worker, they begin where V8 paused it".into(),
            );
        }
    };
    Ok(Stepping {
        number: step.number,
        kind: step.kind,
        session,
        depth,
        command,
        sent: false,
        skipped: 0,
    })
}

const MAX_SKIPPED: u32 = 1000;

pub(super) const fn ends_step(step: &Stepping, depth: usize) -> bool {
    match (step.kind, step.depth) {
        (crate::StepKind::OverSource, Some(began)) => depth <= began,
        (crate::StepKind::Out, Some(began)) => depth < began,
        _ => true,
    }
}

/// Breakpoints where a step comes back to. V8 forgets a step when it pauses at a breakpoint in a
/// call the step passes over, and it loses one that leaves a `finally` block by way of a `return`,
/// as Node's loader does. These breakpoints then end the step.
#[derive(Debug, Default)]
pub(super) struct Landing {
    /// The number of the step.
    pub(super) step: Option<u64>,

    /// The deepest the step may end. The function can also run in a deeper call.
    depth: usize,

    /// The line and column the function runs on from.
    from: (u64, u64),

    /// Whether the step passes over the other calls of its statement.
    over: bool,

    asked: BTreeSet<RequestId>,

    /// Where V8 can pause in the function.
    places: BTreeMap<(u64, u64), Value>,

    placements: Vec<Placement>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Landed {
    Elsewhere,

    /// The function runs in a call that the step passes over.
    Deeper,

    Here,
}

impl Isolate {
    /// Finds where the step comes back to from these frames.
    pub(super) fn seek_landing(
        &mut self,
        target: &Target<'_>,
        step: &Stepping,
        frames: &[PausedFrame],
        skips: &Skips<'_>,
    ) {
        self.withdraw_landing(target);
        self.landing = Landing::seek(target, step, frames, skips);
    }

    pub(super) fn withdraw_landing(&mut self, target: &Target<'_>) {
        for placement in std::mem::take(&mut self.landing).placements {
            target.withdraw(placement, &mut self.withdrawn);
        }
    }
}

impl Landing {
    /// Asks V8 where it can pause in the function that the step comes back to.
    fn seek(
        target: &Target<'_>,
        step: &Stepping,
        frames: &[PausedFrame],
        skips: &Skips<'_>,
    ) -> Self {
        let leaves = step.kind == StepKind::Out
            || (frames.first()).is_some_and(|frame| returns(&frame.reported));
        let mut landing = Self {
            step: Some(step.number),
            over: step.kind == StepKind::OverSource && !leaves,
            ..Self::default()
        };
        let back = (frames.iter().enumerate())
            .skip(usize::from(leaves))
            .find(|(_, frame)| frame.path.as_ref().is_some_and(|path| !skips.skip(path)));
        let Some((index, frame)) = back else {
            return landing;
        };

        landing.depth = match step.kind {
            StepKind::IntoSource => usize::MAX,
            _ => frames.len().saturating_sub(index),
        };
        landing.from = (frame.line, frame.column);
        let from = frame.reported.get("location").unwrap_or(&Value::Null);
        let above = |lines: u64| {
            let line = frame.line.checked_sub(lines)?;
            Some(json!({ "scriptId": from.get("scriptId"), "lineNumber": line }))
        };
        // A loop goes back to a line above. V8 lists only the places of the function that a range
        // starts in, and that can be another function, even at the start of a script.
        let ranges = (frame.reported.get("functionLocation").cloned().into_iter())
            .chain([64, 16, 4].into_iter().filter_map(above))
            .map(|start| json!({ "start": start, "end": from, "restrictToFunction": true }))
            .chain([json!({ "start": from, "restrictToFunction": true })]);
        for range in ranges {
            let asked = target.send(inspector_protocol::POSSIBLE_BREAKPOINTS, range);
            landing.asked.extend(asked);
        }
        landing
    }

    pub(super) fn awaits(&self, id: RequestId) -> bool {
        self.asked.contains(&id)
    }

    pub(super) fn answer(&mut self, id: RequestId, mut result: Value) {
        self.asked.remove(&id);
        let places = (result.get_mut("locations"))
            .and_then(Value::as_array_mut)
            .map(std::mem::take);
        self.places
            .extend(places.into_iter().flatten().filter_map(|place| {
                let at = (
                    place.get("lineNumber")?.as_u64()?,
                    place.get("columnNumber")?.as_u64()?,
                );
                Some((at, place))
            }));
    }

    /// Sets the breakpoints, and says whether there are any.
    pub(super) fn set(&mut self, target: &Target<'_>) -> bool {
        if self.placements.is_empty() {
            self.placements = (self.chosen().into_iter())
                .map(|place| target.breakpoint_at(place, ""))
                .collect();
        }
        !self.placements.is_empty()
    }

    /// The first place of each line, nearest the call. On the call's own line, V8 does not tell
    /// the next statement from the rest of this one if both are calls.
    fn chosen(&self) -> Vec<&Value> {
        let mut lines = BTreeSet::new();
        let (mut before, mut after) = (Vec::new(), Vec::new());
        for (&(line, column), place) in &self.places {
            let kind = place["type"].as_str();
            let chosen = if line == self.from.0 {
                !self.over || kind != Some("call")
            } else {
                lines.insert(line)
            };
            // V8 stops at a `debugger` statement by itself.
            if !chosen || kind == Some("debuggerStatement") {
                continue;
            }
            if (line, column) < self.from {
                before.push(place);
            } else {
                after.push(place);
            }
        }

        let end = after.iter().skip(NEAREST_LANDINGS).last().copied();
        before.reverse();
        before.truncate(NEAREST_LANDINGS);
        after.truncate(NEAREST_LANDINGS);
        before.into_iter().chain(after).chain(end).collect()
    }

    pub(super) fn placements(&mut self) -> &mut [Placement] {
        &mut self.placements
    }

    /// Takes the landing's breakpoints out of `hits`.
    pub(super) fn landed(&self, hits: &mut Vec<Arc<str>>, depth: usize) -> Landed {
        let before = hits.len();
        hits.retain(|hit| {
            let mut ids = self.placements.iter().map(|placement| &placement.id);
            !ids.any(|id| id.as_ref() == Some(hit))
        });
        match () {
            () if hits.len() == before => Landed::Elsewhere,
            () if depth > self.depth => Landed::Deeper,
            () => Landed::Here,
        }
    }
}

/// Whether V8 paused where the frame returns.
fn returns(frame: &Value) -> bool {
    frame.get("returnValue").is_some()
}

/// Tracks a `StepKind::IntoSource` handoff into a native Node-API addon so stepping back out
/// returns to V8.
#[derive(Debug, Clone)]
pub(super) struct Through {
    pub(super) session: Session,
    pub(super) thread: Pid,
    pub(super) depth: usize,
}

pub(super) fn returning(
    through: Option<Through>,
    step: &RuntimeStep,
) -> std::result::Result<Stepping, Arc<str>> {
    let through = through
        .filter(|through| debug_thread_id(through.thread) == step.thread)
        .ok_or("V8 runs no step back to JavaScript for this thread")?;
    Ok(Stepping {
        number: step.number,
        kind: step.kind,
        session: through.session,
        depth: None,
        command: inspector_protocol::STEP_INTO,
        sent: true,
        skipped: 0,
    })
}

fn native_entry<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    runtime: RuntimeId,
) -> Option<VirtualAddress> {
    let inferior = ctrl.session.inferior()?;
    let bound = bound_runtime(ctrl, inferior, runtime)?;
    bound
        .module
        .virtual_address(bound.model.native_inspector()?.native_entry()?)
        .ok()
}

pub(in crate::control) fn install_native_entry<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    kind: StepKind,
    execution: crate::protocol::ExecutionId,
) -> Result<()> {
    if kind != StepKind::IntoSource {
        return Ok(());
    }
    let Some(entry) = native_entry(ctrl, runtime) else {
        record!("V8 enters no Node-API function microscope can find; a step steps over them");
        return Ok(());
    };
    let Some(inferior) = ctrl.session.inferior_mut() else {
        return Ok(());
    };
    let paused = inferior
        .runtimes
        .inspectors
        .records
        .get(&runtime)
        .and_then(|inspector| inspector.step.as_ref())
        .is_some_and(|step| step.depth.is_some());
    if !paused {
        return Ok(());
    }
    super::super::breakpoints::install_plan_breakpoint(&ctrl.ptrace, inferior, entry, execution)
}

#[cfg_attr(
    not(debug_assertions),
    expect(unused_variables, reason = "only recorded")
)]
pub(in crate::control) fn reach_native_entry<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> bool {
    let Some(active) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
    else {
        return false;
    };
    let super::super::ActiveKind::RuntimeStep {
        owner,
        kind: StepKind::IntoSource,
        runtime,
        number,
    } = active.kind
    else {
        return false;
    };
    if native_entry(ctrl, runtime) != Some(address) {
        return false;
    }
    if !ctrl.runs_step(owner, pid) {
        return true;
    }
    let target = match super::super::language_exceptions::read_hook(
        ctrl,
        pid,
        runtime,
        |model, stop, registers| {
            model
                .native_inspector()
                .ok_or_else(|| {
                    Arc::<str>::from("the runtime enters no native functions of the program's")
                })?
                .native_callee(stop, registers)
        },
    ) {
        Ok(target) => target,
        Err(reason) => {
            record!("the step cannot tell what the Node-API call runs: {reason}");
            return true;
        }
    };
    if !super::super::runtime_steps::step_into_native(ctrl, pid, runtime, number, target) {
        return true;
    }
    let Some(inspector) = inspector_mut(ctrl, runtime) else {
        return true;
    };
    inspector.through = inspector.step.as_ref().and_then(|step| {
        Some(Through {
            session: step.session.clone(),
            thread: pid,
            depth: step.depth?,
        })
    });
    true
}

pub(in crate::control) fn native_step_returned_to_javascript<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<bool> {
    if !matches!(kind, StepKind::OverSource | StepKind::Out) {
        return Ok(false);
    }
    if returns_through(ctrl, pid).is_none() {
        return Ok(false);
    }
    super::super::runtime_steps::returned_into_unlined_code(ctrl, pid)
}

pub(in crate::control) fn returns_through<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
) -> Option<RuntimeId> {
    ctrl.session
        .inferior()?
        .runtimes
        .inspectors
        .records
        .iter()
        .find(|(_, inspector)| {
            inspector
                .through
                .as_ref()
                .is_some_and(|through| through.thread == pid)
        })
        .map(|(&runtime, _)| runtime)
}
