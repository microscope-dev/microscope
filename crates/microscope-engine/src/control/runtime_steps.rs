use std::sync::Arc;

use crate::ThreadId as Pid;

use crate::protocol::{
    ExceptionDisposition, ExecutionId, ProcessId, ResumeScope, StopId, StopReason,
};
use crate::runtime_model::RuntimeStep;
use crate::{
    Error, ExecutionContext, ImageAddress, LoadedModule, ModuleImage, Result, RuntimeId,
    StackFrameId, StepKind, VirtualAddress,
};

use super::breakpoints::install_plan_breakpoint;
use super::frames::FrameScope;
use super::{ActiveKind, Controller, Inferior, StepOwner, debug_thread_id};
use crate::target::traits::{LiveTraceOps, TargetRead};

pub(super) fn interpreted_frame<P: TargetRead>(
    ctrl: &Controller<P>,
    stop_id: StopId,
    pid: Pid,
    frame: StackFrameId,
) -> Option<(RuntimeId, VirtualAddress)> {
    let inferior = ctrl.session.inferior()?;
    let root = crate::inspect::runtimes::stack_root(
        &ctrl.target_view(),
        stop_id,
        ExecutionContext::Thread(debug_thread_id(pid)),
    )
    .ok()?;
    if !crate::inspect::interpreted::interprets_on(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &root,
    ) && !crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
        .iter()
        .any(|runtime| {
            runtime
                .model
                .jit_code()
                .is_some_and(crate::runtime_model::JitCodeRuntime::owns_generated_code)
        })
    {
        return None;
    }

    match crate::inspect::frames::resolve_frame(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &root,
        frame,
    )
    .ok()?
    .scope
    {
        FrameScope::Interpreted { runtime, frame } => Some((runtime, frame.address)),
        _ => None,
    }
}
pub(super) fn runtime_step_origin<P: TargetRead>(
    ctrl: &Controller<P>,
    stop_id: StopId,
    pid: Pid,
    frame: StackFrameId,
    kind: StepKind,
) -> Option<(RuntimeId, Option<VirtualAddress>)> {
    if !matches!(
        kind,
        StepKind::IntoSource | StepKind::OverSource | StepKind::Out
    ) {
        return None;
    }
    interpreted_frame(ctrl, stop_id, pid, frame)
        .map(|(runtime, frame)| (runtime, Some(frame)))
        .or_else(|| {
            super::inspector::steps::javascript_step_from_native(ctrl, stop_id, pid, frame, kind)
                .map(|runtime| (runtime, None))
        })
}

#[expect(
    clippy::too_many_arguments,
    reason = "a step names its stop, thread, runtime, frame, kind, scope, and exception disposition"
)]
pub(super) fn begin_runtime_step<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    process_id: ProcessId,
    stop_id: StopId,
    pid: Pid,
    (runtime, frame): (RuntimeId, Option<VirtualAddress>),
    kind: StepKind,
    scope: ResumeScope,
    exception: ExceptionDisposition,
) -> Result<ExecutionId> {
    let (agent, steps_from_native) = ctrl.session.inferior().map_or((false, false), |inferior| {
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|bound| bound.id == runtime)
            .map_or((false, false), |bound| {
                bound
                    .model
                    .agent()
                    .map_or((false, false), |agent| (true, agent.steps_from_native()))
            })
    });
    let at_hook = super::language_exceptions::at_agent_hook(ctrl, pid, runtime);
    if agent && !at_hook && !steps_from_native {
        return Err(Error::FrameStepUnsupported(
            "the runtime steps from where its agent stopped the thread, as at a breakpoint it reported or a step's end".into(),
        ));
    }

    let library = ctrl.steps.runtime != crate::StepRuntime::Skip;
    super::managed::with_arming_notification(ctrl, runtime, |controller| {
        let inferior = controller.session.inferior_mut().ok_or(Error::NotRunning)?;
        let number = inferior.steps.next_runtime_step;
        inferior.steps.next_runtime_step = number.saturating_add(1);
        let step = RuntimeStep {
            number,
            kind,
            thread: debug_thread_id(pid),
            frame,
            returning: false,
            from_native: agent && !at_hook,
            library,
        };
        inferior.steps.runtime_step = Some((runtime, step));

        if let Err(reason) = super::managed::arm_runtime(controller, runtime)
            && !super::runtime_agents::agent_step_sent(controller, runtime)
        {
            disarm_runtime_step(controller, runtime);
            return Err(Error::FrameStepUnsupported(
                format!("the runtime cannot step: {reason}").into(),
            ));
        }

        let owner = StepOwner {
            thread: pid,
            task: super::stepping::step_task(controller, pid),
        };
        let begun = super::run_control::begin_execution(
            controller,
            process_id,
            stop_id,
            scope,
            ActiveKind::RuntimeStep {
                owner,
                kind,
                runtime,
                number,
            },
            exception,
        );

        if begun.is_err() {
            disarm_runtime_step(controller, runtime);
        }

        begun
    })
}
pub(super) fn runtime_step_end<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    runtime: RuntimeId,
    number: u64,
    incomplete: Option<Arc<str>>,
    returned: Option<crate::runtime_model::RuntimeReturned>,
) -> Option<StopReason> {
    let reason = {
        let active = ctrl.session.inferior()?.run.execution()?;
        match active.kind {
            ActiveKind::RuntimeStep {
                owner,
                kind,
                runtime: stepping,
                number: step,
            } if stepping == runtime && step == number && ctrl.runs_step(owner, pid) => incomplete
                .map_or(StopReason::Step { kind }, |description| {
                    StopReason::StepIncomplete { kind, description }
                }),
            _ => return None,
        }
    };
    if let Some(returned) = returned
        && let Some(inferior) = ctrl.session.inferior_mut()
    {
        inferior.steps.pending_returned = Some((runtime, pid, returned));
    }
    Some(reason)
}
#[cfg_attr(
    not(debug_assertions),
    expect(unused_variables, reason = "only recorded")
)]
pub(super) fn step_into_native<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    runtime: RuntimeId,
    number: u64,
    target: VirtualAddress,
) -> bool {
    let Some(inferior) = ctrl.session.inferior() else {
        return false;
    };
    let Some(active) = inferior.run.execution() else {
        return false;
    };
    let ActiveKind::RuntimeStep {
        owner,
        kind: StepKind::IntoSource,
        runtime: stepping,
        number: step,
    } = active.kind
    else {
        return false;
    };
    if stepping != runtime || step != number || !ctrl.runs_step(owner, pid) {
        return false;
    }

    let execution = active.id;
    let Some(destination) = native_step_destination(ctrl, inferior, runtime, target) else {
        record!("the step into {target} leaves it to the runtime");
        return false;
    };

    let Some(inferior) = ctrl.session.inferior_mut() else {
        return false;
    };

    match install_plan_breakpoint(&ctrl.ptrace, inferior, destination, execution) {
        Ok(()) => true,
        Err(error) => {
            record!("the step into {target} cannot trap at {destination}: {error}");
            false
        }
    }
}
fn native_step_destination<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    runtime: RuntimeId,
    target: VirtualAddress,
) -> Option<VirtualAddress> {
    let own = crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
        .into_iter()
        .find(|bound| bound.id == runtime)?
        .module
        .id;

    let (module, image, address) = holding(ctrl, inferior, target)?;
    if module.id == own {
        return None;
    }

    let instance = image.locate(address).physical_instance?;
    let entry = image.recommended_entries_for_instance(instance).next()?;
    module.virtual_address(entry.address).ok()
}
fn holding<'a, P: LiveTraceOps>(
    ctrl: &'a Controller<P>,
    inferior: &'a Inferior,
    address: VirtualAddress,
) -> Option<(LoadedModule, &'a Arc<ModuleImage>, ImageAddress)> {
    crate::inspect::runtimes::loaded_images(&ctrl.target_view(), &ctrl.process_view(inferior))
        .find_map(|(module, image)| {
            let held = module
                .image_address(address)
                .ok()
                .filter(|held| image.contains_address(*held))?;
            Some((module, image, held))
        })
}
pub(super) fn source_step_returned_to_runtime<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<bool> {
    if !matches!(kind, StepKind::OverSource | StepKind::Out) {
        return Ok(false);
    }
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let Some(activation) = inferior
        .run
        .execution()
        .and_then(|active| match &active.kind {
            ActiveKind::Step { start, .. } if !start.running_on => start.activation,
            _ => None,
        })
    else {
        return Ok(false);
    };

    let registers = ctrl.ptrace.registers(pid)?;
    if !activation.has_returned(crate::inspect::frames::stack_position(
        &ctrl.target_view(),
        pid,
        &registers,
    )) {
        return Ok(false);
    }

    let Some((module, _, _)) = holding(ctrl, inferior, registers.program_counter()) else {
        return Ok(false);
    };

    Ok(
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .iter()
            .any(|bound| bound.module.id == module.id && bound.model.agent().is_some()),
    )
}
pub(super) fn returned_into_unlined_code<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
) -> Result<bool> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let Some(activation) = inferior
        .run
        .execution()
        .and_then(|active| match &active.kind {
            ActiveKind::Step { start, .. } if !start.running_on => start.activation,
            _ => None,
        })
    else {
        return Ok(false);
    };
    let registers = ctrl.ptrace.registers(pid)?;
    if !activation.has_returned(crate::inspect::frames::stack_position(
        &ctrl.target_view(),
        pid,
        &registers,
    )) {
        return Ok(false);
    }
    let Some((module, _, _)) = holding(ctrl, inferior, registers.program_counter()) else {
        return Ok(false);
    };
    Ok(
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .iter()
            .any(|bound| bound.module.id == module.id),
    )
}
#[cfg_attr(
    not(debug_assertions),
    expect(unused_variables, reason = "only recorded")
)]
pub(super) fn return_to_runtime<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) {
    let Some(inferior) = ctrl.session.inferior() else {
        return;
    };
    let visible = inferior
        .run
        .barrier()
        .is_some_and(|barrier| barrier.reason().is_some())
        || inferior
            .threads
            .values()
            .any(|thread| thread.reason.is_some());
    let Some((owner, requested)) = inferior
        .run
        .execution()
        .and_then(|active| match &active.kind {
            ActiveKind::Step {
                owner, requested, ..
            } if !visible && ctrl.runs_step(*owner, pid) => Some((*owner, *requested)),
            _ => None,
        })
    else {
        return;
    };

    let thread = debug_thread_id(pid);
    let through =
        super::inspector::addons::returns_through(ctrl, pid).map(|runtime| (runtime, None));
    let Some((runtime, frame)) = through.or_else(|| {
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .filter(|bound| bound.model.agent().is_some())
            .find_map(|bound| {
                let stacks = crate::inspect::runtimes::with_runtime_stop(
                    &ctrl.target_view(),
                    &ctrl.process_view(inferior),
                    &bound,
                    pid,
                    |stop| bound.model.interpreted_runtime()?.interpreted(stop),
                )?;
                let on = stacks.value.threads.iter().find(|on| on.thread == thread)?;
                let frame = stacks
                    .value
                    .frames_of(on)
                    .iter()
                    .find(|frame| crate::inspect::frames::has_source(frame.role))?
                    .frame;
                Some((bound.id, Some(frame)))
            })
    }) else {
        record!("thread {thread} returned into a runtime that runs none of its code");
        return;
    };

    let library = ctrl.steps.runtime != crate::StepRuntime::Skip;
    super::managed::with_arming_notification(ctrl, runtime, |controller| {
        let Some(inferior) = controller.session.inferior_mut() else {
            return;
        };
        let number = inferior.steps.next_runtime_step;
        inferior.steps.next_runtime_step = number.saturating_add(1);
        inferior.steps.runtime_step = Some((
            runtime,
            RuntimeStep {
                number,
                kind: requested,
                thread,
                frame,
                returning: true,
                from_native: false,
                library,
            },
        ));

        if let Err(reason) = super::managed::arm_runtime(controller, runtime)
            && !super::runtime_agents::agent_step_sent(controller, runtime)
        {
            record!("the runtime cannot step back: {reason}");
            disarm_runtime_step(controller, runtime);
            return;
        }

        if let Some(active) = controller
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.run.execution_mut())
        {
            active.kind = ActiveKind::RuntimeStep {
                owner,
                kind: requested,
                runtime,
                number,
            };
        }
    });
}
pub(super) fn runtime_step_arrival<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Option<StepKind> {
    let inferior = ctrl.session.inferior()?;
    let active = inferior.run.execution()?;
    let ActiveKind::RuntimeStep { owner, kind, .. } = active.kind else {
        return None;
    };
    let planned = inferior
        .traps
        .breakpoints
        .get(&address)
        .is_some_and(|site| {
            site.owners
                .contains(&super::BreakpointOwner::Plan(active.id))
        });
    (planned && ctrl.runs_step(owner, pid)).then_some(kind)
}
pub(super) fn end_runtime_step<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let runtime = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match active.kind {
            ActiveKind::RuntimeStep { runtime, .. } => Some(runtime),
            _ => None,
        });
    if let Some(runtime) = runtime {
        super::managed::with_arming_notification(ctrl, runtime, |controller| {
            disarm_runtime_step(controller, runtime);
        });
    }
}
#[cfg_attr(
    not(debug_assertions),
    expect(unused_variables, reason = "only recorded")
)]
fn disarm_runtime_step<P: LiveTraceOps>(ctrl: &mut Controller<P>, runtime: RuntimeId) {
    if let Some(inferior) = ctrl.session.inferior_mut() {
        inferior.steps.runtime_step = None;
    }

    if let Err(reason) = super::managed::arm_runtime(ctrl, runtime) {
        record!("runtime {runtime} keeps its step: {reason}");
    }
}
