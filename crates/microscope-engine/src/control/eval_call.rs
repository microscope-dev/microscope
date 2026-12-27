//! Explicit user-triggered Python expression / method evaluation (`call <expr>`)
//! executed in-process by the runtime agent in a stopped frame.

use std::sync::Arc;

use crate::ThreadId as Pid;
use crate::protocol::{ExceptionDisposition, Reply, ResumeScope, StopId, StopReason};
use crate::runtime_model::{RuntimeEval, RuntimeEvalResult};
use crate::{Error, ExecutionContext, FrameKind, Result, RuntimeId, StackFrameId, VirtualAddress};

use super::frames::StackRoot;
use super::{ActiveKind, Controller, debug_thread_id, process_id};
use crate::target::traits::LiveTraceOps;

pub(super) struct PendingEval {
    reply: Option<Reply<RuntimeEvalResult>>,
    thread: Pid,
    frame: VirtualAddress,
    result: Option<RuntimeEvalResult>,
}

pub(super) fn begin_eval_call<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    stop_id: StopId,
    context: ExecutionContext,
    frame: StackFrameId,
    expression: Arc<str>,
    reply: Reply<RuntimeEvalResult>,
) {
    let resolved = resolve_eval_target(ctrl, stop_id, context, frame);
    let (pid, runtime, frame_addr, scope) = match resolved {
        Ok(target) => target,
        Err(error) => {
            let _ = reply.send(Err(error));
            return;
        }
    };

    let Some(inferior) = ctrl.session.inferior_mut() else {
        let _ = reply.send(Err(Error::NotRunning));
        return;
    };
    let number = inferior.steps.next_runtime_eval.saturating_add(1);
    inferior.steps.next_runtime_eval = number;
    inferior.steps.runtime_eval = Some((
        runtime,
        RuntimeEval {
            number,
            thread: debug_thread_id(pid),
            frame: frame_addr,
            expression,
        },
    ));
    let process = process_id(inferior.tgid);

    let begun = super::managed::with_arming_notification(ctrl, runtime, |controller| {
        if let Err(reason) = super::managed::arm_runtime(controller, runtime)
            && !super::runtime_agents::agent_eval_sent(controller, runtime)
        {
            disarm_runtime_eval(controller, runtime);
            return Err(Error::FrameStepUnsupported(
                format!("the runtime agent cannot evaluate this call: {reason}").into(),
            ));
        }

        let begun = super::run_control::begin_execution(
            controller,
            process,
            stop_id,
            scope,
            ActiveKind::RuntimeEval {
                thread: pid,
                runtime,
                number,
            },
            ExceptionDisposition::Pass,
        );
        if begun.is_err() {
            disarm_runtime_eval(controller, runtime);
        }
        begun
    });

    match begun {
        Ok(execution_id) => {
            if let Some(inferior) = ctrl.session.inferior_mut() {
                inferior.steps.eval_call = Some(PendingEval {
                    reply: Some(reply),
                    thread: pid,
                    frame: frame_addr,
                    result: None,
                });
            }
            let _ = ctrl.events.send(crate::DebuggerEvent::InferiorContinued {
                revision: ctrl.revision,
                process_id: process,
                execution_id,
                resumed: scope,
            });
        }
        Err(error) => {
            let _ = reply.send(Err(error));
        }
    }
}

fn resolve_eval_target<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    stop_id: StopId,
    context: ExecutionContext,
    frame: StackFrameId,
) -> Result<(Pid, RuntimeId, VirtualAddress, ResumeScope)> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let root = crate::inspect::runtimes::stack_root(&ctrl.target_view(), stop_id, context)?;
    let pid = root.thread().ok_or_else(|| {
        Error::FrameStepUnsupported(
            "call evaluation requires a running thread frame, not a suspended task".into(),
        )
    })?;
    let resolved = crate::inspect::frames::resolve_frame(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &root,
        frame,
    )?;
    let super::frames::FrameScope::Interpreted { runtime, frame } = resolved.scope else {
        return Err(Error::FrameStepUnsupported(
            "call evaluation is only supported in an interpreted runtime frame".into(),
        ));
    };
    let bound =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|bound| bound.id == runtime)
            .ok_or_else(|| {
                Error::FrameStepUnsupported("the frame's runtime is no longer loaded".into())
            })?;
    let agent = bound.model.agent().ok_or_else(|| {
        Error::FrameStepUnsupported("the frame's runtime has no in-process agent".into())
    })?;
    if !super::language_exceptions::at_agent_hook(ctrl, pid, runtime) {
        return Err(Error::FrameStepUnsupported(
            "call evaluation requires stopping at a Python breakpoint or step".into(),
        ));
    }
    if !super::runtime_agents::agent_takes_commands(ctrl, runtime) {
        return Err(Error::FrameStepUnsupported(
            "the runtime agent is not ready to accept commands yet".into(),
        ));
    }
    let scope = if agent.process_scope_required() {
        ResumeScope::Process(process_id(inferior.tgid))
    } else {
        ResumeScope::Thread(debug_thread_id(pid))
    };
    Ok((pid, runtime, frame.address, scope))
}

pub(super) fn runtime_eval_end<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    runtime: RuntimeId,
    number: u64,
    result: RuntimeEvalResult,
) -> Option<StopReason> {
    let inferior = ctrl.session.inferior_mut()?;
    let active = inferior.run.execution()?;
    let ActiveKind::RuntimeEval {
        thread,
        runtime: evaluating,
        number: eval_num,
    } = active.kind
    else {
        return None;
    };
    if thread != pid || evaluating != runtime || eval_num != number {
        return None;
    }
    if let Some(pending) = inferior.steps.eval_call.as_mut() {
        pending.result = Some(result);
    }
    Some(StopReason::Assignment)
}

pub(super) fn end_runtime_eval<P: LiveTraceOps>(ctrl: &mut Controller<P>) {
    let runtime = ctrl
        .session
        .inferior()
        .filter(|inferior| inferior.steps.runtime_eval.is_some())
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match active.kind {
            ActiveKind::RuntimeEval { runtime, .. } => Some(runtime),
            _ => None,
        });
    if let Some(runtime) = runtime {
        super::managed::with_arming_notification(ctrl, runtime, |controller| {
            disarm_runtime_eval(controller, runtime);
        });
    }
}

pub(super) fn select_eval_frame<P: LiveTraceOps>(ctrl: &mut Controller<P>, reason: &StopReason) {
    if !matches!(reason, StopReason::Assignment) {
        return;
    }
    let Some((thread, frame)) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.steps.eval_call.as_ref())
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
    let Some(id) = trace
        .frames
        .iter()
        .find(|candidate| candidate.kind == FrameKind::Interpreted { frame })
        .map(|candidate| candidate.id)
    else {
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

pub(super) fn answer_eval_call<P: LiveTraceOps>(ctrl: &mut Controller<P>, reason: &StopReason) {
    let Some(pending) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.steps.eval_call.take())
    else {
        return;
    };
    let answer = pending.result.ok_or_else(|| {
        Error::FrameStepUnsupported(
            "the thread stopped before the runtime agent returned the call result".into(),
        )
    });
    let _ = reason;
    if let Some(reply) = pending.reply {
        let _ = reply.send(answer);
    }
}

pub(super) fn abandon_eval_call(inferior: &mut super::Inferior) {
    if let Some(reply) = inferior
        .steps
        .eval_call
        .take()
        .and_then(|pending| pending.reply)
    {
        let _ = reply.send(Err(Error::FrameStepUnsupported(
            "the process ended before the call evaluation finished".into(),
        )));
    }
}

#[cfg_attr(
    not(debug_assertions),
    expect(unused_variables, reason = "only recorded")
)]
fn disarm_runtime_eval<P: LiveTraceOps>(ctrl: &mut Controller<P>, runtime: RuntimeId) {
    if let Some(inferior) = ctrl.session.inferior_mut() {
        inferior.steps.runtime_eval = None;
    }
    if let Err(reason) = super::managed::arm_runtime(ctrl, runtime) {
        record!("runtime {runtime} keeps its eval request: {reason}");
    }
}
