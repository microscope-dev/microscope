use crate::ThreadId as Pid;

use crate::eval::Evaluation;
use crate::eval::bind::{Mode, bind};
use crate::eval::error::ErrorKind;
use crate::eval::interp::{Outcome, run};
use crate::eval::syntax::{Expression, Span};
use crate::eval::target::Register;
use crate::inspection::InspectionBudget;
use crate::model::ValueStorage;
use crate::protocol::{DebuggerEvent, StopId};
use crate::{Error, Result, StackFrameId, VariableValueSource};

use super::frames::{FrameRegisters, StackRoot};

use super::{Controller, Inferior, debug_thread_id, validate_image_current};
use crate::target::traits::{LiveTraceOps, TargetRead};

pub(super) use crate::inspect::evaluation::{
    Assigning, Evaluated, ObjectRef, Place, StopMachine, StopObject, StopStep, call_values, failure,
};
pub(super) fn evaluate_assigning<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    stop_id: StopId,
    root: &StackRoot,
    frame: StackFrameId,
    expression: &Expression,
    limits: crate::InspectionLimits,
) -> Result<Assigning> {
    let made = |(evaluation, moved)| Assigning::Made(Box::new(evaluation), moved);
    let (target, bytes, whole, span) = match crate::inspect::evaluation::run_expression(
        &ctrl.target_view(),
        stop_id,
        root,
        frame,
        expression,
        Mode::Assign,
        limits,
    )? {
        Evaluated::Done(evaluation) => return Ok(Assigning::Made(evaluation, None)),
        Evaluated::Write {
            target,
            bytes,
            whole,
            span,
        } => (target, bytes, whole, span),
        Evaluated::WriteRegister {
            register,
            bytes,
            span,
        } => {
            return assign_register(
                ctrl, stop_id, root, frame, expression, limits, &register, &bytes, span,
            )
            .map(made);
        }
        Evaluated::WriteDynamic {
            target,
            value,
            span,
        } => {
            return super::assignments::assign_interpreted(
                ctrl,
                stop_id,
                root,
                (expression, limits),
                target,
                value,
                span,
            )
            .map(|()| Assigning::Running);
        }
    };

    let refused = |reason: String| {
        Error::Expression(crate::ExpressionError::new(
            ErrorKind::Assignment,
            span,
            reason,
        ))
    };

    let thread_registers = shares_thread_registers(ctrl, root, frame)?;

    match &target.located.storage {
        ValueStorage::Memory(address)
        | ValueStorage::Bytes {
            address: Some(address),
            ..
        } => {
            let written = super::writes::write_memory_as(ctrl, root.reader(), *address, &bytes)?;
            if written != bytes.len() as u64 {
                return Err(Error::MemoryNotWritable(*address));
            }
        }

        ValueStorage::Bytes {
            source: VariableValueSource::Register(register),
            ..
        } => {
            let Some(pid) = root.thread() else {
                return Err(refused(
                    "it is held in a register the task's runtime saved".into(),
                ));
            };

            if !thread_registers {
                return Err(refused(
                    "it is held in a register of a caller's frame".into(),
                ));
            }

            if !whole {
                return Err(refused("it is part of a value held in a register".into()));
            }

            super::writes::write_register(ctrl, pid, register.id, &bytes)
                .map_err(|_| refused(format!("register {} cannot be changed", register.name)))?;
        }
        ValueStorage::Composite(_) => {
            return Err(refused("it is split across several places".into()));
        }
        _ => {
            return Err(refused(
                "the debug information computes it; it has no storage".into(),
            ));
        }
    }

    read_assigned(ctrl, stop_id, root, frame, expression, limits)
        .map(|evaluation| made((evaluation, None)))
}
#[expect(clippy::too_many_arguments, reason = "one assignment's parts")]
fn assign_register<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    stop_id: StopId,
    root: &StackRoot,
    frame: StackFrameId,
    expression: &Expression,
    limits: crate::InspectionLimits,
    register: &Register,
    bytes: &[u8],
    span: Span,
) -> Result<(Evaluation, Option<DebuggerEvent>)> {
    let refused = |reason: String| {
        Error::Expression(crate::ExpressionError::new(
            ErrorKind::Assignment,
            span,
            reason,
        ))
    };

    let Some(pid) = root.thread() else {
        return Err(refused(
            "a parked task's registers are what its runtime saved; only a thread's can be \
             changed"
                .into(),
        ));
    };

    if !shares_thread_registers(ctrl, root, frame)? {
        return Err(refused(
            "a caller's registers are what unwinding recovered; only the innermost frame's \
             belong to the thread"
                .into(),
        ));
    }

    let snapshot =
        crate::inspect::inspection::registers(&ctrl.target_view(), stop_id, root, frame)?;
    let descriptor = snapshot
        .registers
        .get(usize::from(register.number))
        .map(|value| value.register.clone())
        .ok_or_else(|| refused("the register is unknown".into()))?;
    super::writes::write_register(ctrl, pid, descriptor.id, bytes)
        .map_err(|_| refused(format!("register {} cannot be changed", descriptor.name)))?;

    let evaluation = read_assigned(ctrl, stop_id, root, frame, expression, limits)?;
    if descriptor.role != Some(crate::RegisterRole::ProgramCounter) {
        return Ok((evaluation, None));
    }

    let (_, moved) = super::writes::publish_moved_thread(ctrl, pid)?;

    Ok((evaluation, Some(moved)))
}
fn shares_thread_registers<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    root: &StackRoot,
    frame: StackFrameId,
) -> Result<bool> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let resolved = crate::inspect::frames::resolve_frame(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        root,
        frame,
    )?;
    Ok(matches!(resolved.registers, FrameRegisters::Thread(_)))
}
pub(super) fn read_assigned<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    stop_id: StopId,
    root: &StackRoot,
    frame: StackFrameId,
    expression: &Expression,
    limits: crate::InspectionLimits,
) -> Result<Evaluation> {
    let target = Expression::parse(
        expression
            .assignment_target()
            .unwrap_or_else(|| expression.text()),
    )
    .map_err(Error::Expression)?;
    crate::inspect::evaluation::evaluate(
        &ctrl.target_view(),
        stop_id,
        root,
        frame,
        &target,
        Mode::Assign,
        limits,
    )
}

pub(super) fn evaluate_at_hit<P: TargetRead>(
    ctrl: &Controller<P>,
    pid: Pid,
    expression: &Expression,
    condition: bool,
    reason: &crate::StopReason,
) -> Result<Evaluation> {
    let _span = crate::span!("eval hit");
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;

    validate_image_current(inferior)?;
    let mut budget = InspectionBudget::new(crate::InspectionLimits::default());
    let presentation =
        crate::inspect::frames::presentation_for_thread(&ctrl.target_view(), pid, Some(reason))?;
    let root = StackRoot::of_thread(pid);
    let resolved = hit_frame(ctrl, inferior, &root, reason, &presentation)?;
    let mut scope = crate::inspect::evaluation::frame_for(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        StopId::new(0),
        &root,
        &resolved,
    );

    scope.call = call_values(reason);
    let program = if condition {
        crate::eval::bind::bind_condition(expression, &scope)
    } else {
        bind(expression, &scope, Mode::Read)
    }
    .map_err(Error::Expression)?;

    let mut machine = StopMachine::new(&scope, &mut budget, false);
    let outcome = run(&program, &mut machine);
    record!("evaluate `{}` at a hit: {outcome:?}", expression.text());

    match outcome.map_err(failure)? {
        Outcome::Value { value, cause } => Ok(Evaluation::Value { value, cause }),
        _ => Err(Error::Expression(crate::ExpressionError::new(
            ErrorKind::Type,
            Span::new(0, expression.text().len()),
            "a breakpoint's expression must have a value",
        ))),
    }
}
fn hit_frame<P: TargetRead>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    root: &StackRoot,
    reason: &crate::StopReason,
    presentation: &crate::protocol::FramePresentation,
) -> Result<crate::inspect::frames::ResolvedFrame> {
    let view = ctrl.target_view();
    let process = ctrl.process_view(inferior);
    if !matches!(reason, crate::StopReason::Breakpoint { address: None, .. }) {
        return crate::inspect::frames::resolve_presented_frame(
            &view,
            &process,
            root,
            StackFrameId::INNERMOST,
            Some(presentation),
        );
    }

    let max_frames = crate::unwind::DEFAULT_MAX_FRAMES;
    let stack = crate::inspect::frames::physical_stack(&view, &process, root, max_frames)?;
    let modules = view.unwind_modules(&process);
    let expanded = crate::inspect::frames::expand_backtrace(
        &view,
        &process,
        root,
        &stack,
        max_frames,
        &modules,
        Some(presentation),
    )?;
    let frame = super::language_exceptions::blamed_frame(ctrl, inferior, &expanded.trace)
        .ok_or_else(|| Error::RuntimeAgent("the hit's frame is not in its stack".into()))?;

    crate::inspect::frames::resolved_in(&view, &process, root, &stack, &modules, &expanded, frame)
}
pub(super) fn resolve_watch_target<P: TargetRead>(
    ctrl: &Controller<P>,
    stop_id: StopId,
    pid: Pid,
    frame: StackFrameId,
    expression: &Expression,
) -> Result<crate::WatchTarget> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    super::validate_public_stop(inferior, Some(stop_id))?;
    super::validate_stopped_thread(inferior, pid)?;
    validate_image_current(inferior)?;
    let root = StackRoot::of_thread(pid);
    let view = ctrl.target_view();
    let process = ctrl.process_view(inferior);
    let resolved = crate::inspect::frames::resolve_frame(&view, &process, &root, frame)?;
    let scope = crate::inspect::evaluation::frame_for(&view, &process, stop_id, &root, &resolved);
    let program = bind(expression, &scope, Mode::Read).map_err(Error::Expression)?;
    let mut budget = InspectionBudget::new(crate::InspectionLimits::default());
    let mut machine = StopMachine::new(&scope, &mut budget, false);

    if matches!(program.result(), crate::eval::types::Ty::Dynamic) {
        return resolve_interpreted_watch(ctrl, inferior, stop_id, pid, &program, expression);
    }

    let Outcome::Value { value, .. } = run(&program, &mut machine).map_err(failure)? else {
        return Err(Error::WatchTargetUnsupported(
            "a range cannot be watched; watch one element".into(),
        ));
    };

    let (address, byte_size) = super::watchpoints::watchable_storage(&value)?;

    let (watch_scope, evidence) = match program.root_object() {
        Some(object) => {
            let module = ctrl
                .modules
                .loaded
                .get(&object.module)
                .ok_or(Error::ModuleNotLoaded(object.module))?;
            let ObjectRef::Data(key) = object.key else {
                return Err(Error::WatchTargetUnsupported(
                    "a suspended task's variables cannot be watched".into(),
                ));
            };

            let storage = module.variables.object_storage(key);
            let local = object
                .local
                .then(|| scope.code.map(|(_, address, _)| address))
                .flatten();
            super::watchpoints::root_watch_scope(
                ctrl,
                inferior,
                pid,
                frame,
                object.module,
                storage,
                local,
            )?
        }
        None => (crate::WatchScope::Location, None),
    };

    Ok(crate::WatchTarget {
        stop_id,
        expression: expression.clone(),
        address,
        byte_size,
        type_info: value.type_info,
        scope: watch_scope,
        frame: evidence,
        code: None,
    })
}
fn resolve_interpreted_watch<P: TargetRead>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    stop_id: StopId,
    pid: Pid,
    program: &crate::eval::ir::Program<StopObject, StopStep>,
    expression: &Expression,
) -> Result<crate::WatchTarget> {
    let Some(StopObject {
        key:
            ObjectRef::Interpreted {
                runtime,
                frame,
                name: crate::runtime_model::InterpretedName::Variable(slot),
            },
        ..
    }) = program.named_object()
    else {
        return Err(Error::WatchTargetUnsupported(
            "an interpreter's objects move and change as its interpreter likes; watch a \
             variable of the frame, or native memory"
                .into(),
        ));
    };
    let bound =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|bound| bound.id == *runtime)
            .ok_or_else(|| Error::internal("an interpreted frame's runtime is bound"))?;
    let mut budget = InspectionBudget::new(crate::InspectionLimits::default());
    let watch = crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &bound,
        pid,
        |stop| {
            bound
                .model
                .interpreted_runtime()
                .ok_or_else(|| {
                    crate::runtime_model::InterpretedFailure::Refused(
                        crate::ExpressionErrorKind::Unsupported,
                        "the runtime interprets no code".into(),
                    )
                })?
                .interpreted_watch(stop, *frame, *slot, &mut budget)
        },
    )
    .map_err(|failure| {
        Error::WatchTargetUnsupported(match failure {
            crate::runtime_model::InterpretedFailure::Refused(_, reason) => reason,
            crate::runtime_model::InterpretedFailure::Unavailable(reason) => {
                reason.to_string().into()
            }
        })
    })?;

    Ok(crate::WatchTarget {
        stop_id,
        expression: expression.clone(),
        address: watch.address,
        byte_size: watch.byte_size,
        type_info: None,
        scope: crate::WatchScope::Interpreted {
            thread: debug_thread_id(pid),
            runtime: *runtime,
            frame: frame.address,
        },
        frame: None,
        code: Some(watch.code),
    })
}
