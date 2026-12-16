//! Plants a native breakpoint on V8's addon entry trampoline during `StepKind::IntoSource`
//! so stepping into a native addon hands off to `ptrace` and stepping back out returns to V8.

use std::sync::Arc;

use nix::unistd::Pid;

use super::super::Controller;
use super::super::cdp::Session;
use super::super::native::LinuxTraceOps;
use super::steps::Stepping;
use crate::runtime_model::RuntimeStep;
use crate::{Result, RuntimeId, StepKind, VirtualAddress};
use microscope_lang_node::inspector_protocol;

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
        .filter(|through| super::super::debug_thread_id(through.thread) == step.thread)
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

fn native_entry<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    runtime: RuntimeId,
) -> Option<VirtualAddress> {
    let inferior = ctrl.session.inferior()?;
    let bound =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|bound| bound.id == runtime)?;
    bound
        .module
        .virtual_address(bound.model.native_inspector()?.native_entry()?)
        .ok()
}
pub(in crate::backend::linux) fn install_native_entry<P: LinuxTraceOps>(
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
pub(in crate::backend::linux) fn reach_native_entry<P: LinuxTraceOps>(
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
    let Some(inspector) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.runtimes.inspectors.records.get_mut(&runtime))
    else {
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
pub(in crate::backend::linux) fn native_step_returned_to_javascript<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<bool> {
    if !matches!(kind, StepKind::OverSource | StepKind::Out) {
        return Ok(false);
    }
    let Some(inferior) = ctrl.session.inferior() else {
        return Ok(false);
    };
    if !inferior
        .runtimes
        .inspectors
        .records
        .values()
        .any(|inspector| {
            inspector
                .through
                .as_ref()
                .is_some_and(|through| through.thread == pid)
        })
    {
        return Ok(false);
    }
    super::super::runtime_steps::returned_into_unlined_code(ctrl, pid)
}
pub(in crate::backend::linux) fn returns_through<P: LinuxTraceOps>(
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
