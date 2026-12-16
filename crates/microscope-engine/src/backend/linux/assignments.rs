//! Variable assignment in interpreted frames (Python via the in-process runtime
//! agent and JavaScript via the CDP inspector), which requires briefly resuming
//! the target so the runtime performs the mutation safely.

use std::sync::Arc;

use nix::unistd::Pid;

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
use super::native::LinuxTraceOps;
use super::{ActiveKind, Controller, debug_thread_id, process_id};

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

impl<P: LinuxTraceOps> Controller<P> {
    pub(super) fn assign_interpreted(
        &mut self,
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
        if self.inspects(runtime) {
            return self.assign_javascript(
                stop_id,
                pid,
                (runtime, frame, slot),
                (expression, limits),
                value,
                span,
            );
        }
        let value = assigned_value(runtime, value, span)?;
        self.assignable(pid, runtime, span)?;

        let inferior = self.session.inferior_mut().ok_or(Error::NotRunning)?;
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
        let scope = ResumeScope::Thread(debug_thread_id(pid));
        let execution_id = self.with_arming_notification(runtime, |controller| {
            if let Err(reason) = controller.arm_runtime(runtime)
                && !controller.agent_assignment_sent(runtime)
            {
                controller.disarm_runtime_assignment(runtime);
                return Err(refused(
                    span,
                    format!("the runtime's agent cannot make it: {reason}"),
                ));
            }

            let begun = controller.begin_execution(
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
                controller.disarm_runtime_assignment(runtime);
            }

            begun
        })?;

        if let Some(inferior) = self.session.inferior_mut() {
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
        let _ = self.events.send(crate::DebuggerEvent::InferiorContinued {
            revision: self.revision,
            process_id: process,
            execution_id,
            resumed: scope,
        });
        Ok(())
    }

    fn inspects(&self, runtime: RuntimeId) -> bool {
        self.session.inferior().is_some_and(|inferior| {
            inferior.runtimes.inspectors.has(runtime)
                && crate::inspect::runtimes::runtimes(
                    &self.target_view(),
                    &self.process_view(inferior),
                )
                .into_iter()
                .any(|bound| bound.id == runtime && bound.model.agent().is_none())
        })
    }

    fn assign_javascript(
        &mut self,
        stop_id: StopId,
        pid: Pid,
        (runtime, frame, slot): (RuntimeId, crate::runtime_model::InterpretedFrameRef, u32),
        (expression, limits): (&Expression, InspectionLimits),
        value: Assigned<Place>,
        span: Span,
    ) -> Result<()> {
        let inferior = self.session.inferior().ok_or(Error::NotRunning)?;
        let number = inferior.steps.next_runtime_assignment.saturating_add(1);
        let assignment = self
            .javascript_assignment(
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
        self.await_javascript_assignment(runtime, Some(assignment));
        let begun = self.begin_execution(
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
                self.await_javascript_assignment(runtime, None);
                return Err(error);
            }
        };
        if let Some(inferior) = self.session.inferior_mut() {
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
        let _ = self.events.send(crate::DebuggerEvent::InferiorContinued {
            revision: self.revision,
            process_id: process,
            execution_id,
            resumed: scope,
        });
        Ok(())
    }

    pub(super) fn javascript_assignment_ended(&mut self, made: bool, failure: Option<Arc<str>>) {
        if let Some(pending) = self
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
    fn assignable(&self, pid: Pid, runtime: RuntimeId, span: Span) -> Result<()> {
        let inferior = self.session.inferior().ok_or(Error::NotRunning)?;
        let bound =
            crate::inspect::runtimes::runtimes(&self.target_view(), &self.process_view(inferior))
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
        if !self.at_agent_hook(pid, runtime) {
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
            &self.target_view(),
            &self.process_view(inferior),
            &bound,
            pid,
            |stop| bound.model.sole_thread(stop, debug_thread_id(pid)),
        )
        .map_err(|reason| {
            refused(
                span,
                format!("the interpreter's threads cannot be read: {reason}"),
            )
        })?;
        if !sole {
            return Err(refused(
                span,
                "another thread the interpreter runs may be holding what it changes; it is \
                 made only where the frame's thread is the interpreter's only one",
            ));
        }

        if !self.agent_takes_commands(runtime) {
            return Err(refused(
                span,
                "the runtime's agent is not ready to take it; continue to its next stop",
            ));
        }

        Ok(())
    }

    pub(super) fn await_assignment(&mut self, reply: Reply<Evaluation>) {
        let pending = self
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

    pub(super) fn runtime_assignment_end(
        &mut self,
        pid: Pid,
        runtime: RuntimeId,
        number: u64,
        failure: Option<Arc<str>>,
    ) -> Option<StopReason> {
        let inferior = self.session.inferior_mut()?;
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

    pub(super) fn end_runtime_assignment(&mut self) {
        self.end_javascript_assignments();
        let runtime = self
            .session
            .inferior()
            .filter(|inferior| inferior.steps.runtime_assignment.is_some())
            .and_then(|inferior| inferior.run.execution())
            .and_then(|active| match active.kind {
                ActiveKind::RuntimeAssignment { runtime, .. } => Some(runtime),
                _ => None,
            });
        if let Some(runtime) = runtime {
            self.with_arming_notification(runtime, |controller| {
                controller.disarm_runtime_assignment(runtime);
            });
        }
    }

    pub(super) fn select_assigned_frame(&mut self, reason: &StopReason) {
        if !matches!(reason, StopReason::Assignment) {
            return;
        }
        let Some((thread, frame)) = self
            .session
            .inferior()
            .and_then(|inferior| inferior.steps.assignment.as_ref())
            .map(|pending| (pending.thread, pending.frame))
        else {
            return;
        };
        let Some((stop_id, context)) = self
            .session
            .inferior()
            .and_then(|inferior| inferior.run.stop())
            .map(|stop| (stop.id, stop.selected))
        else {
            return;
        };
        let Ok(trace) = crate::inspect::frames::backtrace(
            &self.target_view(),
            stop_id,
            &StackRoot::of_thread(thread),
        ) else {
            return;
        };
        let Some(id) = self.assigned_frame(stop_id, thread, &trace.frames, frame) else {
            return;
        };
        if let Some(stop) = self
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.run.stop_mut())
        {
            stop.selected_frames.insert(context, id);
        }
    }

    pub(super) fn answer_assignment(&mut self, stop_id: StopId, reason: &StopReason) {
        let Some(pending) = self
            .session
            .inferior_mut()
            .and_then(|inferior| inferior.steps.assignment.take())
        else {
            return;
        };
        let answer = match (reason, &pending.failure) {
            (StopReason::Assignment, None) => self.read_assignment(stop_id, &pending),
            (_, None) if pending.made => self.read_assignment(stop_id, &pending),
            (_, Some(failure)) => Err(refused(pending.span, &**failure)),
            _ => Err(refused(
                pending.span,
                "the thread stopped for another reason before its agent reported the \
                 assignment, which it may yet make as the thread runs on",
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

    fn read_assignment(&self, stop_id: StopId, pending: &PendingAssignment) -> Result<Evaluation> {
        let root = crate::inspect::runtimes::stack_root(
            &self.target_view(),
            stop_id,
            ExecutionContext::Thread(debug_thread_id(pending.thread)),
        )?;
        let trace = crate::inspect::frames::backtrace(&self.target_view(), stop_id, &root)?;
        let frame = self
            .assigned_frame(stop_id, pending.thread, &trace.frames, pending.frame)
            .ok_or_else(|| refused(pending.span, "the variable's frame is gone"))?;

        self.read_assigned(stop_id, &root, frame, &pending.expression, pending.limits)
    }

    fn assigned_frame(
        &self,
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
                    self.interpreted_frame(stop_id, pid, candidate.id)
                        .is_some_and(|(_, found)| found == address)
                })
            })
            .map(|candidate| candidate.id)
    }

    #[cfg_attr(
        not(debug_assertions),
        expect(unused_variables, reason = "only recorded")
    )]
    fn disarm_runtime_assignment(&mut self, runtime: RuntimeId) {
        if let Some(inferior) = self.session.inferior_mut() {
            inferior.steps.runtime_assignment = None;
        }

        if let Err(reason) = self.arm_runtime(runtime) {
            record!("runtime {runtime} keeps its assignment: {reason}");
        }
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
        Assigned::Object(Place::Native(_)) => {
            return Err(refused(
                span,
                "a value of a program's native type cannot be given to a variable of a \
                 dynamic type",
            ));
        }
    })
}
