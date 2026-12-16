use crate::backend::linux::arch::stack_after_return;
use std::collections::BTreeMap;
use std::sync::Arc;

use nix::unistd::Pid;

use super::super::Controller;
use super::super::cdp::{Connection, Session};
use super::super::debug_thread_id;
use super::super::native::{InspectionOps, LinuxTraceOps};
use super::interrupts::ask_pause;
use super::pauses::PauseKey;
use super::{Isolate, send};
use crate::runtime_model::inspector_protocol;
use crate::{RuntimeId, StopReason};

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

pub(super) fn step_goes_on<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    runtime: RuntimeId,
    session: &Session,
    params: &serde_json::Value,
    statement: bool,
) -> bool {
    let (skips, enter) = (ctrl.steps.step_skips.clone(), ctrl.steps.step_into_runtime);
    let Some(inspectors) = ctrl
        .session
        .inferior_mut()
        .map(|inferior| &mut inferior.runtimes.inspectors)
    else {
        return false;
    };
    let (Some(inspector), maps) = (inspectors.records.get_mut(&runtime), &inspectors.maps) else {
        return false;
    };
    let location = params
        .pointer("/callFrames/0/location")
        .unwrap_or(&serde_json::Value::Null);
    let top = location["scriptId"].as_str().and_then(|id| {
        inspector
            .status
            .isolates()
            .get(session)?
            .scripts
            .get(id)
            .cloned()
    });
    let Some(link) = inspector.status.link() else {
        return false;
    };
    let original = top.as_ref().and_then(|url| {
        let map = maps.get(&*inspector_protocol::script_path(url))?;
        map.map().ok()?;
        let generated = crate::RecordedPlace {
            path: Arc::clone(url),
            line: u32::try_from(location["lineNumber"].as_u64()? + 1).ok()?,
            column: u32::try_from(location["columnNumber"].as_u64()? + 1).ok()?,
        };
        Some(map.original(&generated))
    });
    let unmapped = matches!(original, Some(Err(_)));
    let skip = match (&top, original) {
        (None, _) => false,
        (Some(_), Some(Err(_))) => true,
        (Some(_), Some(Ok(original))) => skipped(&original.path, &skips, enter),
        (Some(url), None) => skipped(url, &skips, enter),
    };
    if !skip {
        return false;
    }
    let step = inspector
        .step
        .as_mut()
        .filter(|step| step.sent && step.session == *session);
    let command = match (params["reason"].as_str(), step) {
        (Some("step" | "other" | "ambiguous"), Some(step)) if step.skipped < MAX_SKIPPED => {
            step.skipped += 1;
            if unmapped && step.depth.is_some() {
                step.command
            } else {
                inspector_protocol::STEP_INTO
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
    send(&link.connection, session, command, serde_json::json!({})).is_ok()
}
pub(super) fn steps_in<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    runtime: RuntimeId,
    session: &Session,
) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| {
            inferior
                .runtimes
                .inspectors
                .records
                .get(&runtime)?
                .step
                .as_ref()
        })
        .is_some_and(|step| step.sent && step.session == *session)
}
pub(super) fn inspector_step_end<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    key: &PauseKey,
    pid: Pid,
    depth: usize,
) -> Option<StopReason> {
    let (runtime, session) = key;
    let step = ctrl
        .session
        .inferior_mut()?
        .runtimes
        .inspectors
        .records
        .get_mut(runtime)?
        .step
        .as_mut()
        .filter(|step| step.sent && step.session == *session)?;
    if !ends_step(step, depth) {
        step.command = inspector_protocol::STEP_OUT;
        step.sent = false;
        return None;
    }
    let number = step.number;
    let incomplete = (step.skipped >= MAX_SKIPPED).then(|| {
        Arc::from(format!(
            "the step went through {MAX_SKIPPED} statements of Node's own scripts and stopped there"
        ))
    });
    super::super::runtime_steps::runtime_step_end(ctrl, pid, *runtime, number, incomplete)
}

pub(in crate::backend::linux) fn javascript_step_from_native<P: InspectionOps>(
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
    ) || pid != inferior.tgid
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
    let sent = send(
        connection,
        &Session::main(),
        inspector_protocol::PAUSE,
        serde_json::json!({}),
    );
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

pub(in crate::backend::linux) fn step_gate_holds<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
) -> bool {
    ctrl.session.inferior().is_some_and(|inferior| {
        pid == inferior.tgid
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
pub(super) fn note_step_gate<P: LinuxTraceOps>(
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
            let bound = crate::inspect::runtimes::runtimes(
                &ctrl.target_view(),
                &ctrl.process_view(inferior),
            )
            .into_iter()
            .find(|bound| bound.id == runtime)
            .ok_or(crate::Error::NotRunning)?;
            let matches = crate::inspect::runtimes::with_runtime_stop(
                &ctrl.target_view(),
                &ctrl.process_view(inferior),
                &bound,
                pid,
                |stop| {
                    bound
                        .model
                        .native_inspector()
                        .ok_or_else(|| {
                            Arc::<str>::from(
                                "the runtime cannot read a message its inspector received",
                            )
                        })?
                        .inspector_received_matches(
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
            GatePhase::Receiving {
                pid,
                stack: registers.stack_pointer(),
                returns_to: registers
                    .pending_return(|address| ctrl.ptrace.read_word(pid, address))?
                    .returns_to,
            }
        }
        GatePhase::Receiving {
            pid: owner,
            stack,
            returns_to,
        } if pid == *owner
            && address == *returns_to
            && registers.stack_pointer() == stack_after_return(*stack) =>
        {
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
            .map_or(pid, |inferior| inferior.tgid),
    ) {
        super::super::libraries::queue_module_refresh(ctrl)?;
    }
    Ok(true)
}
pub(super) fn sync_step_gates<P: LinuxTraceOps>(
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
pub(super) fn release_step_gate<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> crate::Result<()> {
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(());
    };
    let main = inferior.tgid;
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

fn skipped(url: &str, skips: &crate::StepSkips, enter_runtime: bool) -> bool {
    (url.starts_with("node:") && !enter_runtime)
        || skips.matches(&inspector_protocol::script_path(url))
}

pub(super) const fn ends_step(step: &Stepping, depth: usize) -> bool {
    match (step.kind, step.depth) {
        (crate::StepKind::OverSource, Some(began)) => depth <= began,
        (crate::StepKind::Out, Some(began)) => depth < began,
        _ => true,
    }
}
