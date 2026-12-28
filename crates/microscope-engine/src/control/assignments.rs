//! Variable assignment in interpreted frames (Python via the in-process runtime
//! agent and JavaScript via the CDP inspector), which requires briefly resuming
//! the target so the runtime performs the mutation safely.

use std::sync::Arc;

use crate::ThreadId as Pid;

use crate::eval::Evaluation;
use crate::eval::error::ErrorKind;
use crate::eval::interp::Assigned;
use crate::eval::syntax::{Expression, Span};
use crate::protocol::{ExceptionDisposition, Reply, ResumeScope, StopId, StopReason};
use crate::runtime_model::{AssignedValue, RuntimeAssignment};
use crate::{
    Error, ExecutionContext, FrameKind, InspectionLimits, Result, RuntimeId, VirtualAddress,
};

use super::evaluation::{Place, StopObject};
use super::frames::StackRoot;
use super::{ActiveKind, Controller, debug_thread_id, process_id};
use crate::target::traits::LiveTraceOps;

pub(super) struct PendingAssignment {
    reply: Option<Reply<Evaluation>>,
    thread: Pid,
    frame: VirtualAddress,
    expression: Expression,
    limits: InspectionLimits,
    span: Span,

    failure: Option<Arc<str>>,

    made: bool,
}

fn refused(span: Span, reason: impl Into<String>) -> Error {
    Error::Expression(crate::ExpressionError::new(
        ErrorKind::Assignment,
        span,
        reason.into(),
    ))
}

pub(super) fn assign_interpreted<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    stop_id: StopId,
    root: &StackRoot,
    (expression, limits): (&Expression, InspectionLimits),
    target: Option<StopObject>,
    value: Assigned<Place>,
    span: Span,
) -> Result<()> {
    let (runtime, frame, slot) = target
        .as_ref()
        .and_then(StopObject::interpreted_variable)
        .ok_or_else(|| {
            refused(
                span,
                "only a variable of the frame can be given a value, not a global or a \
                 built-in",
            )
        })?;
    let pid = root.thread().ok_or_else(|| {
        refused(
            span,
            "only a frame a thread runs can be changed, not a suspended one",
        )
    })?;
    if inspects(ctrl, runtime) {
        return assign_javascript(
            ctrl,
            stop_id,
            pid,
            (runtime, frame, slot),
            (expression, limits),
            value,
            span,
        );
    }
    let value = assigned_value(runtime, value, span)?;
    let helper_threads = assignable(ctrl, pid, runtime, span)?;

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let number = inferior.steps.next_runtime_assignment.saturating_add(1);
    inferior.steps.next_runtime_assignment = number;
    inferior.steps.runtime_assignment = Some((
        runtime,
        RuntimeAssignment {
            number,
            thread: debug_thread_id(pid),
            frame: frame.address,
            slot,
            value,
        },
    ));
    let process = process_id(inferior.tgid);
    // When every sibling OS thread is a verified runtime-agent helper thread, resume the
    // whole process so a frozen helper cannot deadlock `pid` on CPython's GIL/allocator locks.
    let only_agent_helpers = inferior
        .threads
        .keys()
        .all(|&tid| tid == pid || helper_threads.contains(&debug_thread_id(tid)));
    let scope = if only_agent_helpers {
        ResumeScope::Process(process)
    } else {
        ResumeScope::Thread(debug_thread_id(pid))
    };
    let execution_id = super::managed::with_arming_notification(ctrl, runtime, |controller| {
        if let Err(reason) = super::managed::arm_runtime(controller, runtime)
            && !super::runtime_agents::agent_assignment_sent(controller, runtime)
        {
            disarm_runtime_assignment(controller, runtime);
            return Err(refused(
                span,
                format!("the runtime's agent cannot make it: {reason}"),
            ));
        }

        let begun = super::run_control::begin_execution(
            controller,
            process,
            stop_id,
            scope,
            ActiveKind::RuntimeAssignment {
                thread: pid,
                runtime,
                number,
            },
            ExceptionDisposition::Pass,
        );
        if begun.is_err() {
            disarm_runtime_assignment(controller, runtime);
        }

        begun
    })?;

    if let Some(inferior) = ctrl.session.inferior_mut() {
        inferior.steps.assignment = Some(PendingAssignment {
            reply: None,
            thread: pid,
            frame: frame.address,
            expression: expression.clone(),
            limits,
            span,
            failure: None,
            made: false,
        });
    }
    let _ = ctrl.events.send(crate::DebuggerEvent::InferiorContinued {
        revision: ctrl.revision,
        process_id: process,
        execution_id,
        resumed: scope,
    });
    Ok(())
}
fn inspects<P: LiveTraceOps>(ctrl: &Controller<P>, runtime: RuntimeId) -> bool {
    ctrl.session.inferior().is_some_and(|inferior| {
        inferior.runtimes.inspectors.has(runtime)
            && crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
                .into_iter()
                .any(|bound| bound.id == runtime && bound.model.agent().is_none())
    })
}
fn assign_javascript<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    stop_id: StopId,
    pid: Pid,
    (runtime, frame, slot): (RuntimeId, crate::runtime_model::InterpretedFrameRef, u32),
    (expression, limits): (&Expression, InspectionLimits),
    value: Assigned<Place>,
    span: Span,
) -> Result<()> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let number = inferior.steps.next_runtime_assignment.saturating_add(1);
    let assignment = super::inspector::assignments::javascript_assignment(
        ctrl,
        pid,
        runtime,
        frame,
        slot,
        value,
        expression.assigned_name(),
        number,
    )
    .map_err(|reason| refused(span, &*reason))?;
    let process = process_id(inferior.tgid);
    let scope = ResumeScope::Process(process);
    super::inspector::assignments::await_javascript_assignment(ctrl, runtime, Some(assignment));
    let begun = super::run_control::begin_execution(
        ctrl,
        process,
        stop_id,
        scope,
        ActiveKind::RuntimeAssignment {
            thread: pid,
            runtime,
            number,
        },
        ExceptionDisposition::Pass,
    );
    let execution_id = match begun {
        Ok(execution_id) => execution_id,
        Err(error) => {
            super::inspector::assignments::await_javascript_assignment(ctrl, runtime, None);
            return Err(error);
        }
    };
    if let Some(inferior) = ctrl.session.inferior_mut() {
        inferior.steps.next_runtime_assignment = number;
        inferior.steps.assignment = Some(PendingAssignment {
            reply: None,
            thread: pid,
            frame: frame.address,
            expression: expression.clone(),
            limits,
            span,
            failure: None,
            made: false,
        });
    }
    let _ = ctrl.events.send(crate::DebuggerEvent::InferiorContinued {
        revision: ctrl.revision,
        process_id: process,
        execution_id,
        resumed: scope,
    });
    Ok(())
}
pub(super) fn javascript_assignment_ended<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    made: bool,
    failure: Option<Arc<str>>,
) {
    if let Some(pending) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.steps.assignment.as_mut())
    {
        pending.made |= made;
        if failure.is_some() {
            pending.failure = failure;
        }
    }
}
/// Verifies that it is safe to run an in-process agent assignment on `pid`.
///
/// Requires the thread to be stopped at an agent hook, free of pending signals,
/// and the sole thread in the interpreter so no other thread observes partial
/// state or deadlocks on the GIL.
fn assignable<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    runtime: RuntimeId,
    span: Span,
) -> Result<Vec<crate::ThreadId>> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let bound =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|bound| bound.id == runtime)
            .ok_or_else(|| refused(span, "the frame's runtime is no longer loaded"))?;
    let agent = bound
        .model
        .agent()
        .ok_or_else(|| refused(span, "the frame's runtime has no agent to make it"))?;
    if agent.process_scope_required() {
        return Err(refused(
            span,
            "a free-threaded interpreter's other threads may hold the objects it changes",
        ));
    }
    if let Some(reason) = agent.assignments_refused() {
        return Err(refused(span, reason));
    }
    if !super::language_exceptions::at_agent_hook(ctrl, pid, runtime) {
        return Err(refused(
            span,
            "its runtime's agent makes it where the agent stopped the thread, as at a \
             breakpoint it reported or a step's end",
        ));
    }
    if inferior
        .threads
        .get(&pid)
        .is_some_and(|thread| thread.pending_signal.is_some())
    {
        return Err(refused(
            span,
            "the thread has a signal to take first; continue it",
        ));
    }

    let sole = crate::inspect::runtimes::with_runtime_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &bound,
        pid,
        |stop| {
            bound
                .model
                .interpreted_runtime()
                .ok_or_else(|| Arc::<str>::from("the runtime cannot say which threads run it"))?
                .sole_thread(stop, debug_thread_id(pid))
        },
    )
    .map_err(|reason| {
        refused(
            span,
            format!("the interpreter's threads cannot be read: {reason}"),
        )
    })?;
    let Some(helper_threads) = sole else {
        return Err(refused(
            span,
            "another thread the interpreter runs may be holding what it changes; it is \
             made only where the frame's thread is the interpreter's only one",
        ));
    };

    if !super::runtime_agents::agent_takes_commands(ctrl, runtime) {
        return Err(refused(
            span,
            "the runtime's agent is not ready to take it; continue to its next stop",
        ));
    }

    Ok(helper_threads)
}
pub(super) fn await_assignment<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    reply: Reply<Evaluation>,
) {
    let pending = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.steps.assignment.as_mut());
    match pending {
        Some(pending) => pending.reply = Some(reply),
        None => {
            let _ = reply.send(Err(Error::internal("a begun assignment is not pending")));
        }
    }
}
pub(super) fn runtime_assignment_end<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    runtime: RuntimeId,
    number: u64,
    failure: Option<Arc<str>>,
) -> Option<StopReason> {
    let inferior = ctrl.session.inferior_mut()?;
    let active = inferior.run.execution()?;
    let ActiveKind::RuntimeAssignment {
        thread,
        runtime: assigning,
        number: assignment,
    } = active.kind
    else {
        return None;
    };
    if thread != pid || assigning != runtime || assignment != number {
        return None;
    }

    if let Some(pending) = inferior.steps.assignment.as_mut() {
        pending.failure = failure;
    }
    Some(StopReason::Assignment)
}
pub(super) fn end_runtime_assignment<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    super::inspector::assignments::end_javascript_assignments(ctrl);
    let runtime = ctrl
        .session
        .inferior()
        .filter(|inferior| inferior.steps.runtime_assignment.is_some())
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match active.kind {
            ActiveKind::RuntimeAssignment { runtime, .. } => Some(runtime),
            _ => None,
        });
    if let Some(runtime) = runtime {
        super::managed::with_arming_notification(ctrl, runtime, |controller| {
            disarm_runtime_assignment(controller, runtime);
        });
    }
}
pub(super) fn select_assigned_frame<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    reason: &StopReason,
) {
    if !matches!(reason, StopReason::Assignment) {
        return;
    }
    let Some((thread, frame)) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.steps.assignment.as_ref())
        .map(|pending| (pending.thread, pending.frame))
    else {
        return;
    };
    let Some((stop_id, context)) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.stop())
        .map(|stop| (stop.id, stop.selected))
    else {
        return;
    };
    let Ok(trace) = crate::inspect::frames::backtrace(
        &ctrl.target_view(),
        stop_id,
        &StackRoot::of_thread(thread),
    ) else {
        return;
    };
    let Some(id) = assigned_frame(ctrl, stop_id, thread, &trace.frames, frame) else {
        return;
    };
    if let Some(stop) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.run.stop_mut())
    {
        stop.selected_frames.insert(context, id);
    }
}
pub(super) fn answer_assignment<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    stop_id: StopId,
    reason: &StopReason,
) {
    let Some(pending) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.steps.assignment.take())
    else {
        return;
    };
    let answer = match (reason, &pending.failure) {
        (StopReason::Assignment, None) => read_assignment(ctrl, stop_id, &pending),
        (_, None) if pending.made => read_assignment(ctrl, stop_id, &pending),
        (_, Some(failure)) => Err(refused(pending.span, &**failure)),
        _ => Err(refused(
            pending.span,
            format!(
                "the thread stopped for another reason ({reason:?}) before its agent reported the assignment, which it may yet make as the thread runs on"
            ),
        )),
    };

    if let Some(reply) = pending.reply {
        let _ = reply.send(answer);
    }
}
pub(super) fn abandon_assignment(inferior: &mut super::Inferior) {
    if let Some(reply) = inferior
        .steps
        .assignment
        .take()
        .and_then(|pending| pending.reply.map(|reply| (reply, pending.span)))
    {
        let (reply, span) = reply;
        let _ = reply.send(Err(refused(
            span,
            "the process ended before the assignment was made",
        )));
    }
}
fn read_assignment<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    stop_id: StopId,
    pending: &PendingAssignment,
) -> Result<Evaluation> {
    let root = crate::inspect::runtimes::stack_root(
        &ctrl.target_view(),
        stop_id,
        ExecutionContext::Thread(debug_thread_id(pending.thread)),
    )?;
    let trace = crate::inspect::frames::backtrace(&ctrl.target_view(), stop_id, &root)?;
    let frame = assigned_frame(ctrl, stop_id, pending.thread, &trace.frames, pending.frame)
        .ok_or_else(|| refused(pending.span, "the variable's frame is gone"))?;

    super::evaluation::read_assigned(
        ctrl,
        stop_id,
        &root,
        frame,
        &pending.expression,
        pending.limits,
    )
}
fn assigned_frame<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    stop_id: StopId,
    pid: Pid,
    frames: &[crate::StackFrame],
    address: VirtualAddress,
) -> Option<crate::StackFrameId> {
    frames
        .iter()
        .find(|candidate| candidate.kind == FrameKind::Interpreted { frame: address })
        .or_else(|| {
            frames.iter().find(|candidate| {
                super::runtime_steps::interpreted_frame(ctrl, stop_id, pid, candidate.id)
                    .is_some_and(|(_, found)| found == address)
            })
        })
        .map(|candidate| candidate.id)
}
#[cfg_attr(
    not(debug_assertions),
    expect(unused_variables, reason = "only recorded")
)]
fn disarm_runtime_assignment<P: LiveTraceOps>(ctrl: &mut Controller<P>, runtime: RuntimeId) {
    if let Some(inferior) = ctrl.session.inferior_mut() {
        inferior.steps.runtime_assignment = None;
    }

    if let Err(reason) = super::managed::arm_runtime(ctrl, runtime) {
        record!("runtime {runtime} keeps its assignment: {reason}");
    }
}

fn assigned_value(runtime: RuntimeId, value: Assigned<Place>, span: Span) -> Result<AssignedValue> {
    Ok(match value {
        Assigned::Integer(integer) => AssignedValue::Integer(integer.to_string().into()),
        Assigned::Float(float) => AssignedValue::Float(float.to_bits()),
        Assigned::Bool(value) => AssignedValue::Bool(value),
        Assigned::Text(text) => AssignedValue::Text(text.into()),
        Assigned::Nothing => AssignedValue::Nothing,
        Assigned::Undefined | Assigned::BigInt(_) => {
            return Err(refused(span, "Python has no such value"));
        }
        Assigned::Object(Place::Interpreted {
            runtime: keeper,
            object,
        }) if keeper == runtime => AssignedValue::Object(object),
        Assigned::Object(Place::Interpreted { .. }) => {
            return Err(refused(span, "the object belongs to another interpreter"));
        }
        Assigned::Object(Place::Computed { .. }) => {
            return Err(refused(
                span,
                "only an object in memory can be assigned directly",
            ));
        }
        Assigned::Object(Place::Native(_)) => {
            return Err(refused(
                span,
                "a value of a program's native type cannot be given to a variable of a \
                 dynamic type",
            ));
        }
    })
}
