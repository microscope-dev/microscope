use crate::backend::linux::Registers;
use std::collections::BTreeSet;
use std::sync::Arc;

use nix::errno::Errno;
use nix::unistd::Pid;

use crate::protocol::{
    DebuggerEvent, ExecutionId, FramePresentation, PresentedFrame, ProcessId, StepKind, StopId,
    StopReason,
};

use crate::unwind::{CallerProvider, CallerResult, DEFAULT_MAX_FRAMES, FrameContext};
use crate::{
    CodeInstanceId, CodeInstanceKind, CodeRole, Error, GotTarget, ImageLocation, InlineFrameLookup,
    LoadedModule, ModuleImage, Result, SourceLocation, StackFrameId, StackSegment, SymbolKind,
    TaskId, ThreadActivity, VirtualAddress,
};

use super::activation::{Activation, StackPosition, StackView};
use super::awaits::Followed;
use super::frames::{
    DwarfCallerProvider, RoleCallerProvider, StackRoot, code_instance_is_active,
    frame_lookup_address, make_presentation, presentation_visible_count, selected_code_instance,
    source_for_code_instance, source_line_changed, source_step_destination,
};
use super::trap::Trap;

use super::loops::{StepLoops, inline_loop_step_is_complete};
use super::native::LinuxTraceOps;
use super::returns::Returning;
use crate::disassembly::{AssemblySyntax, ControlFlow, RawDecode, decoder_for};

use super::memory::read_logical_memory;
use super::{
    ActiveKind, BreakpointOwner, Controller, Edit, EpilogueTraversal, ExpectedStop, Inferior,
    LinuxError, NativeThreadState, Resume, ReturnTraversal, StepStart, backend_error,
    debug_thread_id, is_superseded, process_id, steps_instructions, validate_process,
    validate_public_stop, validate_resumable, validate_stopped_thread,
};

pub(super) fn active_execution<P: LinuxTraceOps>(ctrl: &Controller<P>) -> Result<ExecutionId> {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .map(|active| active.id)
        .ok_or(Error::NotRunning)
}
pub(super) fn is_advance_target<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    address: VirtualAddress,
) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .is_some_and(|active| {
            matches!(&active.kind, ActiveKind::Step { start, .. } if start.targets.contains(&address))
        })
}
pub(super) fn take_standing_arrival<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    address: VirtualAddress,
) -> bool {
    active_step_mut(ctrl).is_some_and(|start| start.standing.take_if(|at| *at == address).is_some())
}
fn retire_step_plan<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    execution: ExecutionId,
) -> Result<()> {
    // Calls the user chose and landing pads stay planted whatever else
    // the step stops watching.
    let targets = active_step_mut(ctrl).map_or_else(BTreeSet::new, |start| {
        start.targets.union(&start.landing_pads).copied().collect()
    });
    if targets.is_empty() {
        return super::breakpoints::cleanup_plan_breakpoints(ctrl, execution);
    }

    let owner = BreakpointOwner::Plan(execution);
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let retired = inferior
        .traps
        .plan_sites
        .get(&execution)
        .into_iter()
        .flatten()
        .copied()
        .filter(|address| {
            !targets.contains(address)
                && inferior
                    .traps
                    .breakpoints
                    .get(address)
                    .is_some_and(|site| site.owners.contains(&owner))
        })
        .collect::<Vec<_>>();
    for address in retired {
        super::breakpoints::remove_breakpoint_owner(ctrl, address, owner)?;
    }

    if let Some(sites) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.traps.plan_sites.get_mut(&execution))
    {
        sites.retain(|address| targets.contains(address));
    }

    Ok(())
}
pub(super) fn active_step_mut<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
) -> Option<&mut StepStart> {
    match &mut ctrl.session.inferior_mut()?.run.execution_mut()?.kind {
        ActiveKind::Step { start, .. } => Some(start),
        _ => None,
    }
}
pub(super) fn try_virtual_step<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    requested_process: ProcessId,
    stop_id: StopId,
    pid: Pid,
    kind: StepKind,
) -> Result<Option<(ExecutionId, DebuggerEvent)>> {
    if kind != StepKind::IntoSource {
        return Ok(None);
    }

    let (process_id, execution_id, next_stop_id, presentation) = {
        let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
        validate_process(inferior, requested_process)?;
        validate_public_stop(inferior, Some(stop_id))?;
        validate_resumable(inferior)?;
        validate_stopped_thread(inferior, pid)?;
        let stop = inferior.run.stop().ok_or(Error::NotStopped)?;
        let Some(current) = stop.presentations.get(&pid) else {
            return Ok(None);
        };

        if current.hidden_inline_frames == 0
            || matches!(current.frame, PresentedFrame::Ambiguous(_))
        {
            return Ok(None);
        }

        let image_address = inferior.loaded_module.image_address(current.instruction)?;
        let location = ctrl.modules.main.image.locate(image_address);
        let InlineFrameLookup::Unique(chain) = &location.inline_frames else {
            return Err(Error::AmbiguousInlineFrame);
        };

        // An innermost frame that starts with no line, as Clang's inlined
        // lambdas can, has nothing to show yet; a real step runs to its first line.
        if current.hidden_inline_frames == 1 && location.source.is_none() {
            return Ok(None);
        }

        let visible = presentation_visible_count(&location, current)?;
        let presentation =
            make_presentation(current.instruction, chain.instances.as_ref(), visible + 1)?;

        (
            process_id(inferior.tgid),
            ExecutionId::new(inferior.next_execution + 1),
            ctrl.ptrace.allocate_stop_id()?,
            presentation,
        )
    };

    let inferior = ctrl.session.inferior_mut().ok_or(Error::NotRunning)?;
    let stop = inferior.run.stop_mut().ok_or(Error::NotStopped)?;
    inferior.next_execution = execution_id.get();
    stop.id = next_stop_id;
    stop.triggering_thread = pid;
    stop.selected = crate::ExecutionContext::Thread(debug_thread_id(pid));
    stop.selected_thread = Some(pid);
    stop.selected_frames.clear();
    stop.returned = None;
    stop.reason = StopReason::Step { kind };
    stop.presentations.insert(pid, presentation);
    inferior.thread_mut(pid)?.reason = Some(StopReason::Step { kind });

    ctrl.bump_revision();
    let stopped = DebuggerEvent::InferiorStopped {
        revision: ctrl.revision,
        process_id,
        execution_id: Some(execution_id),
        stop_id: next_stop_id,
        thread_id: debug_thread_id(pid),
        reason: StopReason::Step { kind },
    };

    Ok(Some((execution_id, stopped)))
}

pub(super) fn start_user_step<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<()> {
    let uses_plan_breakpoints = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .is_some_and(|active| {
            matches!(
                &active.kind,
                ActiveKind::Step { start, .. }
                    if !start.plan_addresses.is_empty()
                        || start.resume_guard.is_some()
                        || !start.escape.is_empty()
            )
        });
    if uses_plan_breakpoints {
        return super::run_control::continue_thread(ctrl, pid);
    }

    let rip = ctrl.ptrace.registers(pid)?.program_counter();
    if !before_breakpoint(ctrl, pid, rip)? && super::step_targets::pass_unchosen_call(ctrl, pid)? {
        return Ok(());
    }

    let mode = step_mode(ctrl, kind);
    if matches!(mode, StepKind::IntoSource | StepKind::OverSource)
        && (stopped_outside_described_code(ctrl, pid)? || stopped_where_step_leaves(ctrl, pid)?)
        && escape_undescribed_code(ctrl, pid, mode == StepKind::IntoSource)?
    {
        return Ok(());
    }

    super::run_control::resume_native(
        ctrl,
        pid,
        Resume::Step,
        true,
        ExpectedStop::UserStep { kind },
    )
}
fn stopped_outside_described_code<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
) -> Result<bool> {
    let registers = ctrl.ptrace.registers(pid)?;
    Ok(located(ctrl, registers.program_counter())
        .is_none_or(|located| undescribed(&located.location)))
}
fn stopped_where_step_leaves<P: LinuxTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Result<bool> {
    let registers = ctrl.ptrace.registers(pid)?;
    let enters_runtime = step_enters_runtime(ctrl);
    Ok(match code_role(ctrl, registers.program_counter()) {
        Some(CodeRole::StackSwitch) => true,
        Some(role) => is_runtime_role(role) && !enters_runtime,
        None => false,
    })
}
fn step_enters_runtime<P: LinuxTraceOps>(ctrl: &Controller<P>) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .is_some_and(
            |active| matches!(&active.kind, ActiveKind::Step { start, .. } if start.enters_runtime),
        )
}
fn escape_undescribed_code<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    into: bool,
) -> Result<bool> {
    let registers = ctrl.ptrace.registers(pid)?;
    let call_out = into.then(|| call_out(ctrl, pid, &registers)).flatten();
    let candidate = match caller_address(ctrl, pid, &registers) {
        Ok(address) => address,
        Err(_) => match registers.pending_return(|address| ctrl.ptrace.read_word(pid, address)) {
            Ok(pending) => pending.returns_to,
            Err(_) => return Ok(false),
        },
    };

    // Judge the call, not its return address: a call that never returns,
    // such as one to `_Unwind_Resume`, can be the last instruction of its function.
    let call = VirtualAddress::new(candidate.get().saturating_sub(1));
    let described =
        located(ctrl, call).is_some_and(|located| located.location.physical_instance.is_some());
    if !described {
        return Ok(false);
    }

    let mut escape = BTreeSet::from([candidate]);
    if let Some(target) = call_out {
        escape.insert(target);
    }

    let execution = active_execution(ctrl)?;
    super::breakpoints::install_additional_plan_breakpoints(ctrl, execution, &escape)?;

    if let Some(start) = active_step_mut(ctrl) {
        start.escape = escape;
    }

    super::run_control::continue_thread(ctrl, pid)?;
    Ok(true)
}

pub(super) fn complete_user_step<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<()> {
    if let Some(description) = task_left_step(ctrl, pid, kind) {
        record!("step {kind:?} lost its task: {description}");
        return super::run_control::begin_visible_stop(
            ctrl,
            pid,
            StopReason::StepIncomplete {
                kind,
                description: description.into(),
            },
        );
    }

    match advance_user_step(ctrl, pid, kind) {
        Err(error) if is_lost_step_evidence(&error) && thread_is_stopped(ctrl, pid) => {
            check_still_stopped(ctrl, pid)?;
            super::run_control::begin_visible_stop(ctrl, pid, step_incomplete(kind, &error))
        }
        result => result,
    }
}
fn check_still_stopped<P: LinuxTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Result<()> {
    if is_superseded(&ctrl.ptrace.signal_metadata(pid)) {
        return Err(backend_error(LinuxError::System(Errno::ESRCH)));
    }

    Ok(())
}
pub(super) fn user_step_stop<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<Option<StopReason>> {
    judge_user_step(ctrl, pid, kind).map(|(reason, _)| reason)
}
fn judge_user_step<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<(Option<StopReason>, Option<VirtualAddress>)> {
    match step_completion(ctrl, pid, kind) {
        Ok(Completion::Complete) => Ok((Some(StopReason::Step { kind }), None)),
        Ok(Completion::Incomplete) => Ok((None, None)),
        Ok(Completion::AtTrap(address)) => Ok((None, Some(address))),
        Err(error) if is_lost_step_evidence(&error) => {
            check_still_stopped(ctrl, pid)?;
            Ok((Some(step_incomplete(kind, &error)), None))
        }
        Err(error) => Err(error),
    }
}
pub(super) fn step_mode<P: LinuxTraceOps>(ctrl: &Controller<P>, kind: StepKind) -> StepKind {
    let following = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .is_some_and(
            |active| matches!(&active.kind, ActiveKind::Step { start, .. } if start.following),
        );
    let landed =
        super::loops::active_step(ctrl).is_some_and(|start| start.went_on_from_pad.is_some());
    if following {
        StepKind::IntoSource
    } else if landed {
        StepKind::OverSource
    } else {
        kind
    }
}
pub(super) fn panic_entries<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
) -> BTreeSet<VirtualAddress> {
    ctrl.target_view()
        .unwind_modules(&ctrl.process_view(inferior))
        .into_iter()
        .flat_map(|module| {
            module
                .image
                .panic_entries()
                .iter()
                .filter_map(|&entry| module.loaded.virtual_address(entry).ok())
                .collect::<Vec<_>>()
        })
        .collect()
}
pub(super) fn begin_following<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<bool> {
    if !matches!(kind, StepKind::OverSource | StepKind::Out) {
        return Ok(false);
    }

    let Some((following, frame, inlined, start_module)) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { owner, start, .. } if ctrl.runs_step(*owner, pid) => Some((
                start.following,
                start.returned_to.or(start.activation),
                start
                    .code_instance
                    .filter(|instance| start.physical_instance != Some(*instance))
                    .zip(start.physical_instance),
                start.module,
            )),
            _ => None,
        })
    else {
        return Ok(false);
    };

    if following {
        return Ok(false);
    }

    let registers = ctrl.ptrace.registers(pid)?;
    let position = crate::inspect::frames::stack_position(&ctrl.target_view(), pid, &registers);
    let Some(Located {
        module, location, ..
    }) = located(ctrl, registers.program_counter())
    else {
        return Ok(false);
    };

    let inlined = inlined.filter(|_| {
        ctrl.session
            .inferior()
            .is_some_and(|inferior| start_module.unwrap_or(inferior.loaded_module).id == module.id)
    });

    let role = code_role(ctrl, registers.program_counter()).unwrap_or_default();
    let returned = frame.is_some_and(|frame| frame.has_returned(position));

    let left_inlined = inlined.is_some_and(|(instance, physical)| {
        location.physical_instance == Some(physical)
            && !code_instance_is_active(&location, instance)
    });

    let pending = left_inlined
        && super::loops::active_step(ctrl).is_some_and(|start| {
            super::awaits::left_inlined_body_pending(ctrl, pid, start, registers.program_counter())
        });
    let enters = match role {
        CodeRole::Panic => true,
        CodeRole::Wrapper => returned || left_inlined && !pending,
        _ => false,
    };

    if !enters {
        return Ok(false);
    }

    record!(
        "step {kind:?} follows the runtime's calls from {}",
        location
            .function
            .as_ref()
            .map_or("unnamed code", |function| function.name.as_ref())
    );

    let execution = active_execution(ctrl)?;
    super::breakpoints::cleanup_plan_breakpoints(ctrl, execution)?;
    let landing_pads = super::loops::active_step(ctrl)
        .map(|start| start.landing_pads.clone())
        .unwrap_or_default();
    let guards = frame_return_guards(ctrl, pid);
    super::breakpoints::install_additional_plan_breakpoints(
        ctrl,
        execution,
        &guards.union(&landing_pads).copied().collect(),
    )?;
    let activation = top_activation(ctrl, pid, &registers).ok();
    let start = active_step_mut(ctrl)
        .ok_or_else(|| Error::internal("the step remained active while it began following"))?;
    *start = StepStart {
        landing_pads,
        module: Some(module),
        source: location.source.clone(),
        code_instance: location.physical_instance,
        physical_instance: location.physical_instance,
        activation,
        stack_pointer: Some(position),
        following: true,
        ..StepStart::default()
    };

    Ok(true)
}
fn frame_return_guards<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
) -> BTreeSet<VirtualAddress> {
    let Some(inferior) = ctrl.session.inferior() else {
        return BTreeSet::new();
    };

    let Ok(stack) = crate::inspect::frames::physical_stack(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &StackRoot::of_thread(pid),
        DEFAULT_MAX_FRAMES,
    ) else {
        return BTreeSet::new();
    };

    stack
        .frames
        .iter()
        .skip(1)
        .map(|frame| frame.context.instruction)
        .filter(|address| {
            located(ctrl, *address)
                .is_some_and(|located| located.location.physical_instance.is_some())
                && code_role(ctrl, *address) == Some(CodeRole::Ordinary)
        })
        .collect()
}
pub(super) fn step_task<P: LinuxTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Option<TaskId> {
    match crate::inspect::runtimes::thread_activity(
        &ctrl.target_view(),
        &ctrl.process_view(ctrl.session.inferior()?),
        pid,
    )? {
        ThreadActivity::Task {
            task,
            stack: StackSegment::Task,
        } => Some(task),
        _ => None,
    }
}
fn task_left_step<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Option<String> {
    if steps_instructions(kind) {
        return None;
    }

    let inferior = ctrl.session.inferior()?;
    let ActiveKind::Step { owner, .. } = &inferior.run.execution()?.kind else {
        return None;
    };

    let task = owner.task?;
    if ctrl.runs_step(*owner, pid) {
        return None;
    }

    let noun =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find(|runtime| runtime.id == task.runtime)
            .map_or("task", |runtime| runtime.model.task_noun());
    Some(format!(
        "{noun} {} stopped running on thread {pid} during the step",
        task.number
    ))
}
pub(super) fn follow_step<P: LinuxTraceOps>(ctrl: &mut Controller<P>, pid: Pid) {
    if let Some(ActiveKind::Step { owner, .. }) = ctrl
        .session
        .inferior_mut()
        .and_then(|inferior| inferior.run.execution_mut())
        .map(|active| &mut active.kind)
        && owner.thread != pid
    {
        record!(
            "step follows its task from thread {} to thread {pid}",
            owner.thread
        );
        owner.thread = pid;
    }
}
fn thread_is_stopped<P: LinuxTraceOps>(ctrl: &Controller<P>, pid: Pid) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.threads.get(&pid))
        .is_some_and(|thread| matches!(thread.state, NativeThreadState::Stopped))
}
fn advance_user_step<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<()> {
    if let Some(start) = active_step_mut(ctrl) {
        start.judged_by_trap = None;
    }

    match super::awaits::follow_poll_return(ctrl, pid, kind)? {
        Some(Followed::Waits) => return super::run_control::continue_thread(ctrl, pid),
        Some(Followed::Ended(reason)) => {
            return super::run_control::begin_visible_stop(ctrl, pid, reason);
        }
        None => {}
    }

    super::returns::note_returned_values(ctrl, pid);
    retire_return_guard(ctrl)?;
    retire_epilogue_return_guard(ctrl)?;
    let mode = step_mode(ctrl, kind);
    note_returned_activation(ctrl, pid, mode)?;
    if begin_following(ctrl, pid, kind)? || super::loops::wait_for_loop(ctrl, pid, kind)? {
        return start_user_step(ctrl, pid, kind);
    }

    super::loops::note_loop_progress(ctrl, pid)?;
    retire_returned_plan(ctrl, pid)?;
    if !steps_instructions(kind) && begin_epilogue_traversal(ctrl, pid)? {
        return start_user_step(ctrl, pid, kind);
    }

    if super::runtime_steps::source_step_returned_to_runtime(ctrl, pid, mode)? {
        let_step_run_on(ctrl)?;
        super::internal_stops::queue_internal_edit(ctrl, Edit::ReturnToRuntime { pid })?;
        return super::run_control::finish_barrier_if_ready(ctrl);
    }

    if source_step_returned_to_undescribed_code(ctrl, pid, mode)? {
        let_step_run_on(ctrl)?;
        return super::run_control::continue_thread(ctrl, pid);
    }

    if matches!(mode, StepKind::OverSource | StepKind::Out) && !step_frame_returned(ctrl) {
        match begin_return_traversal(ctrl, pid) {
            Ok(true) => return start_user_step(ctrl, pid, kind),
            Ok(false) => {}

            Err(error) if is_caller_unavailable(&error) => {
                return start_user_step(ctrl, pid, kind);
            }
            Err(error) => return Err(error),
        }
    }

    let (reason, at_trap) = judge_user_step(ctrl, pid, kind)?;
    if let Some(reason) = reason {
        return super::run_control::begin_visible_stop(ctrl, pid, reason);
    }

    if let Some(start) = active_step_mut(ctrl) {
        start.judged_by_trap = at_trap;
    }

    guard_returned_callee(ctrl, pid)?;
    start_user_step(ctrl, pid, kind)
}
pub(super) fn arrival_left_to_a_lost_trap<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
) -> Result<bool> {
    let Some(address) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { start, .. } => start.judged_by_trap,
            _ => None,
        })
    else {
        return Ok(false);
    };

    Ok(
        ctrl.ptrace.registers(pid)?.program_counter().get() == address.get()
            && !before_breakpoint(ctrl, pid, address)?,
    )
}
pub(super) fn forget_trap_judgement<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) {
    let owner = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { owner, start, .. } if start.judged_by_trap == Some(address) => {
                Some(*owner)
            }
            _ => None,
        });
    if owner.is_some_and(|owner| ctrl.runs_step(owner, pid))
        && let Some(start) = active_step_mut(ctrl)
    {
        start.judged_by_trap = None;
    }
}
fn guard_returned_callee<P: LinuxTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    let plan = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step {
                owner,
                kind: StepKind::OverSource | StepKind::Out,
                start,
                ..
            } if ctrl.runs_step(*owner, pid) && start.plan_addresses.is_empty() => {
                start.returned_to.map(|caller| (active.id, caller))
            }
            _ => None,
        });
    let Some((execution, caller)) = plan else {
        return Ok(());
    };

    let registers = ctrl.ptrace.registers(pid)?;
    let Ok(cfa) = top_cfa(ctrl, pid, &registers) else {
        return Ok(());
    };

    if !crate::inspect::frames::stack_view(&ctrl.target_view(), pid)
        .activation(cfa)
        .is_callee_of(caller)
    {
        return Ok(());
    }

    let Some(slot) = cfa.get().checked_sub(8) else {
        return Ok(());
    };

    let (Ok(return_address), Ok(stacked)) = (
        caller_address(ctrl, pid, &registers),
        ctrl.ptrace.read_word(pid, slot),
    ) else {
        return Ok(());
    };

    if return_address.get() != stacked {
        return Ok(());
    }

    let guard = BTreeSet::from([return_address]);
    super::breakpoints::install_additional_plan_breakpoints(ctrl, execution, &guard)?;
    if let Some(start) = active_step_mut(ctrl) {
        start.plan_addresses.extend(guard);
    }

    Ok(())
}
fn step_frame_returned<P: LinuxTraceOps>(ctrl: &Controller<P>) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .is_some_and(|active| {
            matches!(&active.kind, ActiveKind::Step { start, .. } if start.returned_to.is_some())
        })
}
pub(super) fn note_returned_activation<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<()> {
    if !matches!(kind, StepKind::OverSource | StepKind::Out) {
        return Ok(());
    }

    let activation = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { owner, start, .. }
                if ctrl.runs_step(*owner, pid)
                    && (kind == StepKind::Out || start.code_instance.is_some())
                    && !start.running_on
                    && start.epilogue_traversal.is_none()
                    && start.return_traversal.is_none() =>
            {
                start.returned_to.or(start.activation)
            }
            _ => None,
        });
    let Some(activation) = activation else {
        return Ok(());
    };

    let registers = ctrl.ptrace.registers(pid)?;
    if !activation.has_returned(crate::inspect::frames::stack_position(
        &ctrl.target_view(),
        pid,
        &registers,
    )) {
        return Ok(());
    }

    let Ok(caller) = top_activation(ctrl, pid, &registers) else {
        return Ok(());
    };

    if let Some(start) = active_step_mut(ctrl) {
        start.returned_to = Some(caller);
    }

    Ok(())
}
fn retire_returned_plan<P: LinuxTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
    let plan = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { start, .. } if !start.plan_addresses.is_empty() => {
                start.returned_to.map(|caller| (active.id, caller))
            }
            _ => None,
        });
    let Some((execution, caller)) = plan else {
        return Ok(());
    };

    let registers = ctrl.ptrace.registers(pid)?;
    if top_activation(ctrl, pid, &registers).is_ok_and(|current| current.is_callee_of(caller)) {
        return Ok(());
    }

    retire_step_plan(ctrl, execution)?;

    if let Some(start) = active_step_mut(ctrl) {
        start.plan_addresses.clear();
    }

    Ok(())
}
pub(super) fn let_step_run_on<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let execution = active_execution(ctrl)?;
    retire_step_plan(ctrl, execution)?;

    if let Some(start) = active_step_mut(ctrl) {
        start.running_on = true;
        start.plan_addresses.clear();
        start.escape.clear();
    }

    Ok(())
}
pub(super) fn source_step_returned_to_undescribed_code<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<bool> {
    if !matches!(kind, StepKind::OverSource | StepKind::Out) {
        return Ok(false);
    }

    let start = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { start, .. } => Some(start),
            _ => None,
        })
        .ok_or(Error::LocationUnavailable)?;

    let Some(activation) = start.activation.filter(|_| !start.running_on) else {
        return Ok(false);
    };

    let registers = ctrl.ptrace.registers(pid)?;

    Ok(
        activation.has_returned(crate::inspect::frames::stack_position(
            &ctrl.target_view(),
            pid,
            &registers,
        )) && located(ctrl, registers.program_counter())
            .is_none_or(|located| undescribed(&located.location)),
    )
}
pub(super) fn begin_epilogue_traversal<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
) -> Result<bool> {
    let (execution, already_traversing, start_source, start_module, kind, activation) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step {
                owner, start, kind, ..
            } if ctrl.runs_step(*owner, pid) => Some((
                active.id,
                start.epilogue_traversal.is_some() || start.return_traversal.is_some(),
                start.source.clone(),
                start.module,
                if start.following {
                    StepKind::IntoSource
                } else {
                    *kind
                },
                start.activation,
            )),
            _ => None,
        })
        .ok_or(Error::NotRunning)?;
    if already_traversing || !matches!(kind, StepKind::IntoSource | StepKind::OverSource) {
        return Ok(false);
    }

    let registers = ctrl.ptrace.registers(pid)?;
    if let Some(activation) = activation
        && kind == StepKind::OverSource
        && top_activation(ctrl, pid, &registers)
            .is_ok_and(|current| current.is_callee_of(activation))
    {
        return Ok(false);
    }

    let instruction = registers.program_counter();
    let Some(Located {
        image, location, ..
    }) = located(ctrl, instruction)
    else {
        return Ok(false);
    };

    if location.physical_instance.is_none()
        || !image
            .control_boundaries_at(location.address)
            .any(|row| row.flags.epilogue_begin())
    {
        return Ok(false);
    }

    let Ok(return_address) = caller_address(ctrl, pid, &registers) else {
        return Ok(false);
    };

    let passed_over = code_role(ctrl, return_address).is_some_and(|role| {
        super::loops::active_step(ctrl).is_some_and(|start| passes_over(role, start))
    });
    if passed_over {
        return Ok(false);
    }

    let Some(caller) = located(ctrl, return_address) else {
        return Ok(false);
    };

    let main = ctrl
        .session
        .inferior()
        .ok_or(Error::NotRunning)?
        .loaded_module;
    let start_source = start_source.filter(|_| start_module.unwrap_or(main).id == caller.module.id);
    let completion_addresses = caller_statements(&caller, start_source.as_ref())?;

    let mut plan_addresses = completion_addresses.clone();
    plan_addresses.insert(return_address);
    super::breakpoints::install_additional_plan_breakpoints(ctrl, execution, &plan_addresses)?;

    let start = active_step_mut(ctrl).ok_or_else(|| {
        Error::internal("source step remained active while installing its epilogue plan")
    })?;
    start.plan_addresses.extend(plan_addresses);
    start.epilogue_traversal = Some(EpilogueTraversal {
        return_address,
        completion_addresses,
        retire_return_after_repair: false,
    });

    Ok(true)
}
fn begin_return_traversal<P: LinuxTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<bool> {
    let (execution, already_traversing, activation, start_instance, start_physical, start) = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { owner, start, .. } if ctrl.runs_step(*owner, pid) => Some((
                active.id,
                start.return_traversal.is_some() || start.epilogue_traversal.is_some(),
                start.activation,
                start.code_instance,
                start.physical_instance,
                start,
            )),
            _ => None,
        })
        .ok_or(Error::NotRunning)?;
    if already_traversing {
        return Ok(false);
    }

    let (Some(activation), Some(start_instance), Some(start_physical)) =
        (activation, start_instance, start_physical)
    else {
        return Ok(false);
    };

    let registers = ctrl.ptrace.registers(pid)?;
    if activation.has_returned(crate::inspect::frames::stack_position(
        &ctrl.target_view(),
        pid,
        &registers,
    )) {
        return Ok(false);
    }

    let Some(starting_activation_location) = located_activation(ctrl, pid, &registers, activation)?
    else {
        return Ok(false);
    };

    let Ok(current_activation) = top_activation(ctrl, pid, &registers) else {
        return Ok(false);
    };

    let same_module = in_step_module(ctrl, start, &starting_activation_location);
    let tail_replacement = starting_activation_location
        .location
        .physical_instance
        .is_some_and(|current_physical| !same_module || current_physical != start_physical);
    let selected_is_inline = step_code(ctrl, start)
        .and_then(|(_, image)| image.code_instance(start_instance))
        .is_some_and(|instance| matches!(instance.kind(), CodeInstanceKind::Inline { .. }));
    let entered_nested_callee = selected_is_inline && current_activation.is_callee_of(activation);
    let guarded_activation = if tail_replacement {
        activation
    } else if entered_nested_callee {
        current_activation
    } else {
        return Ok(false);
    };

    let Some(return_slot) = crate::inspect::frames::stack_view(&ctrl.target_view(), pid)
        .cfa_of(guarded_activation)
        .and_then(|cfa| cfa.get().checked_sub(8))
    else {
        return Ok(false);
    };

    let (Ok(cfi_return), Ok(stack_return)) = (
        caller_address(ctrl, pid, &registers),
        ctrl.ptrace.read_word(pid, return_slot),
    ) else {
        return Ok(false);
    };

    let stack_return = VirtualAddress::new(stack_return);
    if cfi_return != stack_return {
        return Ok(false);
    }

    let plan_addresses = BTreeSet::from([cfi_return]);
    super::breakpoints::install_additional_plan_breakpoints(ctrl, execution, &plan_addresses)?;

    let start = active_step_mut(ctrl).ok_or_else(|| {
        Error::internal("source step remained active while installing its return plan")
    })?;
    start.plan_addresses.extend(plan_addresses);
    start.return_traversal = Some(ReturnTraversal {
        return_address: cfi_return,
        guarded_activation,
        retire_return_after_repair: false,
    });

    Ok(true)
}
fn retire_epilogue_return_guard<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let retirement = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { start, kind, .. } => start
                .epilogue_traversal
                .as_ref()
                .filter(|traversal| traversal.retire_return_after_repair)
                .map(|traversal| (active.id, traversal.return_address, *kind)),
            _ => None,
        });
    let Some((execution, address, kind)) = retirement else {
        return Ok(());
    };

    if kind == StepKind::IntoSource {
        retire_step_plan(ctrl, execution)?;
        let start = active_step_mut(ctrl).ok_or_else(|| {
            Error::internal("source step remained active while retiring its return guard")
        })?;
        start.plan_addresses.clear();
        start.epilogue_traversal = None;
        return Ok(());
    }

    super::breakpoints::remove_breakpoint_owner(ctrl, address, BreakpointOwner::Plan(execution))?;

    let start = active_step_mut(ctrl).ok_or_else(|| {
        Error::internal("source step remained active while retiring its return guard")
    })?;
    start.plan_addresses.remove(&address);
    start.epilogue_traversal = None;

    Ok(())
}
fn retire_return_guard<P: LinuxTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let retirement = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { start, .. } => start
                .return_traversal
                .as_ref()
                .filter(|traversal| traversal.retire_return_after_repair)
                .map(|traversal| (active.id, traversal.return_address)),
            _ => None,
        });
    let Some((execution, address)) = retirement else {
        return Ok(());
    };

    super::breakpoints::remove_breakpoint_owner(ctrl, address, BreakpointOwner::Plan(execution))?;

    let start = active_step_mut(ctrl).ok_or_else(|| {
        Error::internal("source step remained active while retiring its return guard")
    })?;
    start.plan_addresses.remove(&address);
    start.return_traversal = None;

    Ok(())
}
pub(super) fn mark_epilogue_return_for_retirement<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    address: VirtualAddress,
) {
    let Some(start) = active_step_mut(ctrl) else {
        return;
    };

    if let Some(traversal) = start.epilogue_traversal.as_mut()
        && traversal.return_address == address
        && !traversal.completion_addresses.contains(&address)
    {
        traversal.retire_return_after_repair = true;
    }
}
pub(super) fn mark_return_guard_for_retirement<P: LinuxTraceOps>(
    ctrl: &mut Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<()> {
    let registers = ctrl.ptrace.registers(pid)?;
    let position = crate::inspect::frames::stack_position(&ctrl.target_view(), pid, &registers);
    let Some(start) = active_step_mut(ctrl) else {
        return Ok(());
    };

    if let Some(traversal) = start.return_traversal.as_mut()
        && traversal.return_address == address
        && traversal.guarded_activation.has_returned(position)
    {
        traversal.retire_return_after_repair = true;
    }

    Ok(())
}
fn before_breakpoint<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    instruction: VirtualAddress,
) -> Result<bool> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let hit = inferior
        .threads
        .get(&pid)
        .is_some_and(|thread| thread.trap.owed() == Some(instruction));
    Ok(!hit
        && inferior
            .traps
            .breakpoints
            .get(&instruction)
            .is_some_and(|site| site.trap == Trap::Installed))
}
fn step_completion<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<Completion> {
    if kind == StepKind::Instruction {
        return Ok(Completion::Complete);
    }

    let registers = ctrl.ptrace.registers(pid)?;
    let start = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .and_then(|active| match &active.kind {
            ActiveKind::Step { start, .. } => Some(start),
            _ => None,
        })
        .ok_or_else(|| Error::internal("source step has a starting state"))?;

    if start.running_on
        || start.loops.as_ref().is_some_and(StepLoops::waits)
        || super::awaits::waits(start)
    {
        return Ok(Completion::Incomplete);
    }

    if super::exceptions::landed_from_exception(ctrl, pid, &registers, start, kind)
        && located(ctrl, registers.program_counter())
            .is_some_and(|located| located.location.source.is_some())
    {
        return Ok(Completion::Complete);
    }

    let kind = if start.went_on_from_pad.is_some() {
        StepKind::OverSource
    } else {
        kind
    };

    if kind == StepKind::OverInstruction {
        let position = crate::inspect::frames::stack_position(&ctrl.target_view(), pid, &registers);
        return Ok(Completion::from(start.call_return.is_none_or(
            |(address, stack)| {
                registers.program_counter().get() == address.get() && position == stack
            },
        )));
    }

    if let Some(complete) = traversal_step_is_complete(ctrl, pid, &registers, start, kind) {
        return Ok(Completion::from(complete));
    }

    let instruction = registers.program_counter();
    if before_breakpoint(ctrl, pid, instruction)? {
        return Ok(Completion::AtTrap(instruction));
    }

    reaches_step_destination(ctrl, pid, &registers, start, kind, instruction).map(Completion::from)
}
fn reaches_step_destination<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    registers: &Registers,
    start: &StepStart,
    kind: StepKind,
    instruction: VirtualAddress,
) -> Result<bool> {
    match kind {
        StepKind::Advance => Err(Error::internal("an advance runs as a step out")),
        StepKind::IntoNewTask => Err(Error::internal(STEPS_OVER)),
        StepKind::Instruction | StepKind::OverInstruction => Ok(true),
        StepKind::IntoSource => step_into_source_is_complete(ctrl, pid, registers, start),
        _ if start.following => step_into_source_is_complete(ctrl, pid, registers, start),
        StepKind::OverSource if start.code_instance.is_none() => {
            step_into_source_is_complete(ctrl, pid, registers, start)
        }
        StepKind::OverSource | StepKind::Out if let Some(caller) = start.returned_to => Ok(
            returned_step_is_complete(ctrl, pid, registers, caller, kind),
        ),
        StepKind::OverSource | StepKind::Out => {
            let Some(activation) = start.activation else {
                return Err(Error::LocationUnavailable);
            };

            let Some(code_instance) = start.code_instance else {
                return undescribed_step_out_is_complete(ctrl, pid, registers, activation);
            };

            let Some(located) = located_activation(ctrl, pid, registers, activation)? else {
                return Ok(located(ctrl, instruction).is_some_and(|located| {
                    source_step_destination(located.image, &located.location, kind)
                }));
            };

            let Located {
                image, location, ..
            } = &located;
            if let Some(complete) = inline_loop_step_is_complete(image, location, start, kind) {
                return Ok(complete);
            }

            let same_module = in_step_module(ctrl, start, &located);
            if !same_module || !code_instance_is_active(location, code_instance) {
                let returned = activation.has_returned(crate::inspect::frames::stack_position(
                    &ctrl.target_view(),
                    pid,
                    registers,
                ));
                if (!same_module || location.physical_instance != start.physical_instance)
                    && !returned
                {
                    return Ok(false);
                }

                if !returned
                    && super::awaits::left_inlined_body_pending(ctrl, pid, start, instruction)
                {
                    return Ok(false);
                }

                return Ok(source_step_destination(image, location, kind));
            }

            let source = source_for_code_instance(image, location, code_instance);

            Ok(kind == StepKind::OverSource
                && source_step_destination(image, location, kind)
                && source_line_changed(start.source.as_ref(), source.as_ref()))
        }
    }
}
fn traversal_step_is_complete<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    registers: &Registers,
    start: &StepStart,
    kind: StepKind,
) -> Option<bool> {
    let instruction = registers.program_counter();
    let trapped = ctrl
        .session
        .inferior()
        .and_then(|inferior| inferior.threads.get(&pid))
        .and_then(|thread| thread.trap.owed());
    if let Some(traversal) = &start.return_traversal {
        if trapped != Some(instruction) || instruction != traversal.return_address {
            return Some(false);
        }

        if !traversal
            .guarded_activation
            .has_returned(crate::inspect::frames::stack_position(
                &ctrl.target_view(),
                pid,
                registers,
            ))
        {
            return Some(false);
        }

        if start.activation == Some(traversal.guarded_activation) {
            if kind == StepKind::Out {
                return Some(true);
            }

            return Some(located(ctrl, instruction).is_some_and(|located| {
                source_step_destination(located.image, &located.location, kind)
                    && line_changed(ctrl, start, &located, located.location.source.as_ref())
            }));
        }
    }

    start.epilogue_traversal.as_ref().map(|traversal| {
        trapped == Some(instruction) && traversal.completion_addresses.contains(&instruction)
    })
}
fn returned_step_is_complete<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    registers: &Registers,
    caller: Activation,
    kind: StepKind,
) -> bool {
    let current = top_activation(ctrl, pid, registers).ok();
    current.is_some_and(|current| current == caller || caller.is_callee_of(current))
        && located(ctrl, registers.program_counter())
            .is_some_and(|located| source_step_destination(located.image, &located.location, kind))
}
fn undescribed_step_out_is_complete<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    registers: &Registers,
    activation: Activation,
) -> Result<bool> {
    Ok(
        located_activation(ctrl, pid, registers, activation)?.is_none()
            && located(ctrl, registers.program_counter()).is_some_and(|located| {
                source_step_destination(located.image, &located.location, StepKind::Out)
            }),
    )
}
fn step_into_source_is_complete<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    registers: &Registers,
    start: &StepStart,
) -> Result<bool> {
    let Some(located) = located(ctrl, registers.program_counter())
        .filter(|located| !undescribed(&located.location))
    else {
        return Ok(false);
    };

    let image = located.image;
    let described = &located.location;
    let presentation = crate::inspect::frames::presentation_for_thread(
        &ctrl.target_view(),
        pid,
        Some(&StopReason::Step {
            kind: StepKind::IntoSource,
        }),
    )?;
    let current_instance = selected_instance(ctrl, &located, &presentation)?;
    if runs_for_runtime(image, described, current_instance, start) {
        return Ok(false);
    }

    let physical_role = code_role(ctrl, registers.program_counter());

    let role = current_instance
        .filter(|instance| described.physical_instance != Some(*instance))
        .and_then(|instance| image.code_instance(instance))
        .and_then(|instance| image.function(instance.function()))
        .map(crate::image::functions::Function::role)
        .or(physical_role);
    if role.is_some_and(|role| passes_over(role, start)) {
        return Ok(false);
    }

    let inlined_in_passed = physical_role.is_some_and(|role| passes_over(role, start));
    let source =
        current_instance.and_then(|instance| source_for_code_instance(image, described, instance));

    let leads_into_body = current_instance
        .and_then(|instance| image.code_instance(instance))
        .and_then(|instance| image.function(instance.function()))
        .filter(|function| function.coroutine().is_some())
        .and_then(crate::image::functions::Function::declaration)
        .zip(source.as_ref())
        .is_some_and(|(header, at)| header.file == at.file && header.line == at.line);
    if leads_into_body {
        return Ok(false);
    }

    let activation = top_activation(ctrl, pid, registers).ok();
    let statement = image
        .line_entry_containing(described.address)
        .is_some_and(|entry| entry.statement);

    let same_module = in_step_module(ctrl, start, &located);
    let current_physical = described.physical_instance;
    let other_physical = current_physical
        .is_some_and(|current| !same_module || Some(current) != start.physical_instance);
    let activation_changed = activation
        .zip(start.activation)
        .is_some_and(|(current, start)| current != start);
    let entered_physical_activation = match start.activation {
        Some(start_activation) if activation_changed => {
            located_activation(ctrl, pid, registers, start_activation)?.is_some()
        }
        Some(_) => other_physical,
        None => {
            other_physical
                && start.stack_pointer.is_some_and(|start| {
                    crate::inspect::frames::stack_position(&ctrl.target_view(), pid, registers)
                        .is_deeper_than(start)
                })
        }
    };

    let at_recommended_entry = described.source.is_some()
        && described.physical_instance.is_some_and(|instance| {
            image
                .recommended_entries_for_instance(instance)
                .any(|entry| entry.address == described.address)
        });
    if entered_physical_activation && !at_recommended_entry && !inlined_in_passed {
        return Ok(false);
    }

    Ok(
        (statement || entered_physical_activation && at_recommended_entry)
            && (activation_changed
                || !same_module
                || current_instance != start.code_instance
                || source_line_changed(start.source.as_ref(), source.as_ref())),
    )
}
pub(super) fn step_start<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
    frame: StackFrameId,
) -> Result<StepStart> {
    let _span = crate::span!("step plan");
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let thread = inferior.thread(pid)?;
    if !matches!(thread.state, NativeThreadState::Stopped) {
        return Err(Error::NotStopped);
    }

    if frame.get() != 0 {
        let registers = ctrl.ptrace.registers(pid)?;
        return outer_step_out_start(ctrl, pid, &registers, frame);
    }

    innermost_step_start(ctrl, pid, kind, || {
        crate::inspect::frames::presentation_for_stopped_thread(&ctrl.target_view(), pid)
    })
}
#[expect(
    clippy::too_many_lines,
    reason = "collects all initial step-start context in one pass"
)]
pub(super) fn innermost_step_start<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
    presentation: impl FnOnce() -> Result<FramePresentation>,
) -> Result<StepStart> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let registers = ctrl.ptrace.registers(pid)?;
    let located = located(ctrl, registers.program_counter());

    let code_instance = if steps_instructions(kind) {
        None
    } else {
        let presentation = presentation()?;
        located
            .as_ref()
            .map(|located| selected_instance(ctrl, located, &presentation))
            .transpose()?
            .flatten()
    };

    let source = located
        .as_ref()
        .zip(code_instance)
        .and_then(|(located, instance)| {
            source_for_code_instance(located.image, &located.location, instance)
        });

    let activation = step_activation(ctrl, pid, &registers, kind, code_instance)?;
    let mut plan_addresses = BTreeSet::new();
    let call_return = if kind == StepKind::OverInstruction {
        call_return(ctrl, inferior, pid, &registers)?
    } else {
        None
    };

    plan_addresses.extend(call_return.map(|(address, _)| address));

    let selected_is_inline = located
        .as_ref()
        .zip(code_instance)
        .and_then(|(located, instance)| located.image.code_instance(instance))
        .is_some_and(|instance| matches!(instance.kind(), CodeInstanceKind::Inline { .. }));

    let mut returning = None;
    if kind == StepKind::Out && !selected_is_inline {
        let return_address = caller_address(ctrl, pid, &registers)?;
        plan_addresses.insert(return_address);
        returning = activation
            .zip(located.as_ref())
            .map(|(activation, located)| Returning {
                activation,
                return_address,
                module: located.module.id,
                function: located.location.address,
            });
    } else if kind == StepKind::OverSource
        && !selected_is_inline
        && let (Some(source), Some(instance_id), Some(located)) = (&source, code_instance, &located)
    {
        plan_source_lines(
            ctrl,
            pid,
            &registers,
            located,
            source,
            instance_id,
            &mut plan_addresses,
        )?;
    }

    let panic_guards = matches!(kind, StepKind::OverSource | StepKind::Out)
        .then(|| panic_entries(ctrl, inferior))
        .unwrap_or_default();

    let in_main = |located: &Located<'_>| located.module.id == inferior.loaded_module.id;
    let loops = if matches!(kind, StepKind::OverSource | StepKind::Out) {
        super::loops::step_loops(
            ctrl,
            pid,
            &registers,
            kind,
            code_instance.filter(|_| located.as_ref().is_some_and(in_main)),
            activation,
            &mut plan_addresses,
        )?
    } else {
        None
    };

    #[cfg(debug_assertions)]
    if let Some(loops) = &loops {
        record!("step {kind:?} treats loops as its own code: {loops:?}");
    }

    Ok(StepStart {
        module: located.as_ref().map(|located| located.module),
        source,
        code_instance,
        physical_instance: located
            .as_ref()
            .and_then(|located| located.location.physical_instance),
        activation,
        stack_pointer: Some(crate::inspect::frames::stack_position(
            &ctrl.target_view(),
            pid,
            &registers,
        )),
        plan_addresses,
        call_return,
        panic_guards,
        landing_pads: super::exceptions::step_landing_pads(ctrl, inferior, pid, kind),
        enters_runtime: ctrl.steps.step_into_runtime
            || code_role(ctrl, registers.program_counter()).is_some_and(is_runtime_role),
        loops,
        returning,
        ..StepStart::default()
    })
}
fn step_activation<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    registers: &Registers,
    kind: StepKind,
    code_instance: Option<CodeInstanceId>,
) -> Result<Option<Activation>> {
    Ok(match kind {
        StepKind::Advance => return Err(Error::internal("an advance runs as a step out")),
        StepKind::IntoNewTask => return Err(Error::internal(STEPS_OVER)),
        StepKind::Instruction | StepKind::OverInstruction => None,
        StepKind::IntoSource => top_activation(ctrl, pid, registers).ok(),
        StepKind::OverSource if code_instance.is_none() => {
            top_activation(ctrl, pid, registers).ok()
        }
        StepKind::OverSource | StepKind::Out => Some(top_activation(ctrl, pid, registers)?),
    })
}
fn plan_source_lines<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    registers: &Registers,
    located: &Located<'_>,
    source: &SourceLocation,
    instance_id: crate::CodeInstanceId,
    plan_addresses: &mut BTreeSet<VirtualAddress>,
) -> Result<()> {
    if located.image.code_instance(instance_id).is_none() {
        return Ok(());
    }

    let return_address = match caller_address(ctrl, pid, registers) {
        Ok(address) => Some(address),
        Err(error) if is_caller_unavailable(&error) => None,
        Err(error) => return Err(error),
    };

    plan_addresses.extend(statements_in(
        located.module,
        located.image,
        instance_id,
        Some(source),
    )?);
    plan_addresses.extend(return_address);

    Ok(())
}
pub(super) fn other_lines<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    instance_id: crate::CodeInstanceId,
    source: &SourceLocation,
) -> Result<BTreeSet<VirtualAddress>> {
    statements_of(ctrl, instance_id, Some(source))
}
pub(super) fn statements_of<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    instance_id: crate::CodeInstanceId,
    except: Option<&SourceLocation>,
) -> Result<BTreeSet<VirtualAddress>> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    statements_in(
        inferior.loaded_module,
        &ctrl.modules.main.image,
        instance_id,
        except,
    )
}
pub(super) fn call_return<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    pid: Pid,
    registers: &Registers,
) -> Result<Option<(VirtualAddress, StackPosition)>> {
    let mut decoder = decoder_for(ctrl.modules.main.image.target(), AssemblySyntax::Intel)?;
    let read = read_logical_memory(
        &ctrl.ptrace,
        pid,
        &inferior.traps.breakpoints,
        registers.program_counter(),
        decoder.max_instruction_length(),
    )?;

    Ok(
        match decoder.decode(registers.program_counter().get(), &read.bytes, None) {
            RawDecode::Instruction {
                length,
                flow: ControlFlow::Call | ControlFlow::IndirectCall,
                ..
            } => Some((
                VirtualAddress::new(
                    registers
                        .program_counter()
                        .get()
                        .checked_add(length as u64)
                        .ok_or(Error::AddressOverflow)?,
                ),
                crate::inspect::frames::stack_position(&ctrl.target_view(), pid, registers),
            )),
            _ => None,
        },
    )
}
fn outer_step_out_start<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    registers: &Registers,
    frame: StackFrameId,
) -> Result<StepStart> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let resolved = crate::inspect::frames::resolve_frame(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &StackRoot::of_thread(pid),
        frame,
    )?;
    let selected = resolved.frame.as_ref().ok_or(Error::AmbiguousInlineFrame)?;

    let Some((_, address)) = resolved
        .code
        .filter(|(module, _)| *module == inferior.loaded_module.id)
    else {
        return Err(Error::FrameStepUnsupported(
            "stepping out applies only to frames of the main executable".into(),
        ));
    };

    let location = ctrl.modules.main.image.locate(address);
    let code_instance = match &resolved.presented {
        PresentedFrame::Inline(instance) => Some(*instance),
        PresentedFrame::Physical => location.physical_instance,
        PresentedFrame::Ambiguous(_) => return Err(Error::AmbiguousInlineFrame),
    }
    .ok_or(Error::LocationUnavailable)?;
    let selected_is_inline = matches!(resolved.presented, PresentedFrame::Inline(_));
    let mut plan_addresses = BTreeSet::new();

    let mut return_address = None;
    let activation = if resolved.activation == 0 {
        if !selected_is_inline {
            return_address = Some(caller_address(ctrl, pid, registers)?);
        }

        top_activation(ctrl, pid, registers)?
    } else {
        if selected_is_inline {
            return Err(Error::FrameStepUnsupported(
                "stepping out of an inline frame is supported only in the innermost activation"
                    .into(),
            ));
        }

        let caller_unavailable = |reason| backend_error(LinuxError::CallerUnavailable(reason));
        let activation = crate::inspect::frames::stack_view(&ctrl.target_view(), pid).activation(
            resolved.cfa.clone().map_err(|_| {
                caller_unavailable(crate::UnwindTermination::InvalidCaller {
                    description: "the frame's call-frame address is unavailable".into(),
                })
            })?,
        );
        let stack = crate::inspect::frames::physical_stack(
            &ctrl.target_view(),
            &ctrl.process_view(inferior),
            &StackRoot::of_thread(pid),
            resolved.activation + 2,
        )?;
        let caller = stack
            .frames
            .get(resolved.activation + 1)
            .map(|caller| caller.context.instruction)
            .ok_or_else(|| caller_unavailable(stack.termination.clone()))?;

        return_address = Some(executable_return_address(ctrl, pid, caller)?);
        activation
    };

    plan_addresses.extend(return_address);

    Ok(StepStart {
        source: selected.source.clone(),
        code_instance: Some(code_instance),
        physical_instance: location.physical_instance,
        activation: Some(activation),
        stack_pointer: Some(crate::inspect::frames::stack_position(
            &ctrl.target_view(),
            pid,
            registers,
        )),
        plan_addresses,
        panic_guards: panic_entries(ctrl, inferior),
        landing_pads: super::exceptions::landing_pads(ctrl, inferior, pid, resolved.activation),
        returning: return_address.map(|return_address| Returning {
            activation,
            return_address,
            module: inferior.loaded_module.id,
            function: address,
        }),
        ..StepStart::default()
    })
}
pub(super) fn top_activation<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    native: &Registers,
) -> Result<Activation> {
    Ok(crate::inspect::frames::stack_view(&ctrl.target_view(), pid)
        .activation(top_cfa(ctrl, pid, native)?))
}
fn top_cfa<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    native: &Registers,
) -> Result<VirtualAddress> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    stack_unwinder(ctrl, inferior, pid, native)
        .frame_cfa(&innermost_frame(native))
        .map_err(|reason| backend_error(LinuxError::CallerUnavailable(reason)))
}
pub(super) fn location_for_activation<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    native: &Registers,
    activation: Activation,
) -> Result<Option<ImageLocation>> {
    let Some(address) = activation_address(ctrl, pid, native, activation)? else {
        return Ok(None);
    };

    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    Ok(inferior
        .loaded_module
        .image_address(address)
        .ok()
        .filter(|address| ctrl.modules.main.image.contains_address(*address))
        .map(|address| ctrl.modules.main.image.locate(address)))
}
fn located_activation<'a, P: LinuxTraceOps>(
    ctrl: &'a Controller<P>,
    pid: Pid,
    native: &Registers,
    activation: Activation,
) -> Result<Option<Located<'a>>> {
    Ok(activation_address(ctrl, pid, native, activation)?
        .and_then(|address| located(ctrl, address)))
}
fn activation_address<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    native: &Registers,
    activation: Activation,
) -> Result<Option<VirtualAddress>> {
    if activation.has_returned(crate::inspect::frames::stack_position(
        &ctrl.target_view(),
        pid,
        native,
    )) {
        return Ok(None);
    }

    let view = crate::inspect::frames::stack_view(&ctrl.target_view(), pid);
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;

    let (_, _, found) = crate::inspect::frames::walk_stack(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &StackRoot::of_thread(pid),
        Some(native),
        |provider, innermost| find_activation(view, provider, innermost, activation),
    )?;

    found
}
pub(super) fn caller_address<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    native: &Registers,
) -> Result<VirtualAddress> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    match stack_unwinder(ctrl, inferior, pid, native).caller(&innermost_frame(native)) {
        CallerResult::Caller(caller) => executable_return_address(ctrl, pid, caller.instruction),
        CallerResult::Finished(reason) => Err(backend_error(LinuxError::CallerUnavailable(reason))),
    }
}
pub(super) fn executable_return_address<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<VirtualAddress> {
    if ctrl.ptrace.executable(pid, address)? {
        return Ok(address);
    }

    Err(backend_error(LinuxError::CallerUnavailable(
        crate::UnwindTermination::InvalidCaller {
            description: format!("return address {address} is not in executable memory").into(),
        },
    )))
}
pub(super) fn stack_unwinder<'a, P: LinuxTraceOps>(
    ctrl: &'a Controller<P>,
    inferior: &'a Inferior,
    pid: Pid,
    native: &Registers,
) -> DwarfCallerProvider<'a> {
    let view = ctrl.target_view();
    let process = ctrl.process_view(inferior);
    let runtimes = crate::inspect::runtimes::runtimes(&view, &process);
    crate::inspect::frames::caller_provider(
        &view,
        &process,
        &runtimes,
        pid,
        native.register_file(),
        true,
    )
}
fn call_out<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    registers: &Registers,
) -> Option<VirtualAddress> {
    let inferior = ctrl.session.inferior()?;
    let rip = registers.program_counter();
    if let Some(target) = plt_target(ctrl, inferior, pid, rip) {
        return ctrl
            .ptrace
            .executable(pid, target)
            .unwrap_or(false)
            .then_some(target);
    }

    let file = registers.register_file();
    let target =
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
            .into_iter()
            .find_map(|runtime| {
                let entry = runtime.module.image_address(rip).ok()?;
                runtime.model.call_out(entry, &file)
            })?;
    match target {
        Ok(target) if ctrl.ptrace.executable(pid, target).unwrap_or(false) => Some(target),

        #[cfg_attr(
            not(debug_assertions),
            expect(unused_variables, reason = "only recorded")
        )]
        Ok(target) => {
            record!("the runtime calls {target}, which is not executable");
            None
        }

        #[cfg_attr(
            not(debug_assertions),
            expect(unused_variables, reason = "only recorded")
        )]
        Err(reason) => {
            record!("the runtime's call out is unknown: {reason}");
            None
        }
    }
}
/// Where the PLT stub at `rip` jumps. A lazily bound GOT slot still points back
/// into a PLT until the loader's resolver runs, so an unbound import is found
/// the way the loader would bind it: in the first loaded module exporting it.
fn plt_target<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    inferior: &Inferior,
    pid: Pid,
    rip: VirtualAddress,
) -> Option<VirtualAddress> {
    let (stub_module, stub_image) =
        crate::inspect::runtimes::loaded_images(&ctrl.target_view(), &ctrl.process_view(inferior))
            .find(|(module, image)| {
                module
                    .image_address(rip)
                    .is_ok_and(|address| image.contains_address(address))
            })?;
    let stub = stub_image.symbolize(stub_module.image_address(rip).ok()?)?;
    let import = stub.name.strip_suffix("@plt")?;

    let in_plt = |address: VirtualAddress| {
        crate::inspect::runtimes::loaded_images(&ctrl.target_view(), &ctrl.process_view(inferior))
            .any(|(module, image)| {
                module.image_address(address).is_ok_and(|address| {
                    image.sections().iter().any(|section| {
                        section.range.contains(address)
                            && (section.name.starts_with(".plt") || &*section.name == ".iplt")
                    })
                })
            })
    };

    let bound = stub_image
        .got_slots()
        .iter()
        .filter(|slot| matches!(&slot.target, GotTarget::Import(name) if &**name == import))
        .filter_map(|slot| stub_module.virtual_address(slot.address).ok())
        .filter_map(|slot| ctrl.ptrace.read_word(pid, slot.get()).ok())
        .map(VirtualAddress::new)
        .find(|target| !in_plt(*target));
    if bound.is_some() {
        return bound;
    }

    crate::inspect::runtimes::loaded_images(&ctrl.target_view(), &ctrl.process_view(inferior))
        .find_map(|(module, image)| {
            image
                .symbols_named(import)
                .find(|symbol| symbol.exported() && symbol.kind() == SymbolKind::Function)
                .and_then(|symbol| module.virtual_address(symbol.address()).ok())
        })
}
pub(super) fn code_role<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    address: VirtualAddress,
) -> Option<CodeRole> {
    let inferior = ctrl.session.inferior()?;
    let (image, address) = crate::inspect::runtimes::module_holding(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        address,
    )?;
    Some(image.code_role(address))
}
pub(super) fn image_location<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    address: VirtualAddress,
) -> Option<ImageLocation> {
    let inferior = ctrl.session.inferior()?;
    let image = inferior.loaded_module.image_address(address).ok()?;
    Some(ctrl.modules.main.image.locate(image))
}
pub(super) fn located<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    address: VirtualAddress,
) -> Option<Located<'_>> {
    let inferior = ctrl.session.inferior()?;
    crate::inspect::runtimes::loaded_images(&ctrl.target_view(), &ctrl.process_view(inferior))
        .find_map(|(module, image)| {
            let at = module
                .image_address(address)
                .ok()
                .filter(|at| image.contains_address(*at))?;
            Some(Located {
                module,
                image,
                location: image.locate(at),
            })
        })
}
fn step_code<'a, P: LinuxTraceOps>(
    ctrl: &'a Controller<P>,
    start: &StepStart,
) -> Option<(LoadedModule, &'a Arc<ModuleImage>)> {
    let inferior = ctrl.session.inferior()?;
    let module = start.module.unwrap_or(inferior.loaded_module);
    crate::inspect::runtimes::loaded_images(&ctrl.target_view(), &ctrl.process_view(inferior))
        .find(|(loaded, _)| loaded.id == module.id)
}
fn in_step_module<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    start: &StepStart,
    located: &Located<'_>,
) -> bool {
    ctrl.session.inferior().is_some_and(|inferior| {
        start.module.unwrap_or(inferior.loaded_module).id == located.module.id
    })
}
pub(super) fn steps_in_main_module<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    start: &StepStart,
) -> bool {
    ctrl.session.inferior().is_some_and(|inferior| {
        start
            .module
            .is_none_or(|module| module.id == inferior.loaded_module.id)
    })
}
fn line_changed<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    start: &StepStart,
    located: &Located<'_>,
    source: Option<&SourceLocation>,
) -> bool {
    if in_step_module(ctrl, start, located) {
        source_line_changed(start.source.as_ref(), source)
    } else {
        source.is_some()
    }
}
fn selected_instance<P: LinuxTraceOps>(
    ctrl: &Controller<P>,
    located: &Located<'_>,
    presentation: &FramePresentation,
) -> Result<Option<CodeInstanceId>> {
    let main = ctrl
        .session
        .inferior()
        .is_some_and(|inferior| located.module.id == inferior.loaded_module.id);
    if main {
        selected_code_instance(&located.location, presentation)
    } else {
        Ok(located.location.physical_instance)
    }
}

pub(super) struct Located<'a> {
    pub(super) module: LoadedModule,
    pub(super) image: &'a Arc<ModuleImage>,
    pub(super) location: ImageLocation,
}

fn caller_statements(
    caller: &Located<'_>,
    start_source: Option<&SourceLocation>,
) -> Result<BTreeSet<VirtualAddress>> {
    let Located {
        module,
        image,
        location,
    } = caller;
    let mut statements = BTreeSet::new();
    let Some(caller_instance_id) = location.physical_instance else {
        return Ok(statements);
    };

    let Some(caller_instance) = image.code_instance(caller_instance_id) else {
        return Ok(statements);
    };

    for line in image.line_entries_in(caller_instance) {
        if !line.statement {
            continue;
        }

        if image
            .control_boundaries_at(line.range.start)
            .any(|row| row.flags.epilogue_begin())
        {
            continue;
        }

        let candidate_location = image.locate(line.range.start);
        if source_for_code_instance(image, &candidate_location, caller_instance_id)
            .is_some_and(|candidate| source_line_changed(start_source, Some(&candidate)))
        {
            statements.insert(module.virtual_address(line.range.start)?);
        }
    }

    Ok(statements)
}

fn runs_for_runtime(
    image: &ModuleImage,
    location: &ImageLocation,
    current: Option<CodeInstanceId>,
    start: &StepStart,
) -> bool {
    let passed = |instance: &CodeInstanceId| {
        image
            .code_instance(*instance)
            .and_then(|instance| image.function(instance.function()))
            .is_some_and(|function| is_runtime_role(function.role()) && !start.enters_runtime)
    };

    let enclosing = match &location.inline_frames {
        InlineFrameLookup::Unique(chain) => {
            let inner = current
                .and_then(|current| chain.instances.iter().position(|id| *id == current))
                .unwrap_or(0);
            chain.instances.get(..inner).unwrap_or_default()
        }
        _ => &[],
    };

    location.physical_instance != current
        && (location.physical_instance.iter().any(passed) || enclosing.iter().any(passed))
}

fn find_activation(
    view: StackView,
    provider: &mut RoleCallerProvider<'_, '_>,
    mut context: FrameContext,
    activation: Activation,
) -> Result<Option<VirtualAddress>> {
    for level in 0..DEFAULT_MAX_FRAMES {
        let frame = view.activation(
            provider
                .dwarf
                .frame_cfa(&context)
                .map_err(|reason| backend_error(LinuxError::CallerUnavailable(reason)))?,
        );
        if frame == activation {
            let level =
                u32::try_from(level).map_err(|_| Error::internal("frame limit fits u32"))?;
            return Ok(frame_lookup_address(level, &context));
        }

        if activation.is_callee_of(frame) {
            return Ok(None);
        }

        context = match provider.caller(&context) {
            CallerResult::Caller(caller) => caller,
            CallerResult::Finished(crate::UnwindTermination::Complete) => return Ok(None),
            CallerResult::Finished(reason) => {
                return Err(backend_error(LinuxError::CallerUnavailable(reason)));
            }
        };
    }

    Ok(None)
}

pub(super) fn statements_in(
    module: LoadedModule,
    image: &ModuleImage,
    instance_id: CodeInstanceId,
    except: Option<&SourceLocation>,
) -> Result<BTreeSet<VirtualAddress>> {
    let Some(instance) = image.code_instance(instance_id) else {
        return Ok(BTreeSet::new());
    };

    let changes = |location: &crate::ImageLocation| {
        source_for_code_instance(image, location, instance_id).is_some_and(|candidate| {
            except.is_none_or(|source| source_line_changed(Some(source), Some(&candidate)))
        })
    };

    let mut statements = BTreeSet::new();
    for line in image.line_entries_in(instance) {
        let location = image.locate(line.range.start);
        if line.statement && changes(&location) {
            statements.insert(module.virtual_address(line.range.start)?);
        }

        if let Some(entry) = called_from(&location, instance_id)
            .and_then(|called| image.code_instance(called)?.breakpoint_entry())
            .map(|entry| entry.address)
            .filter(|entry| instance.contains(*entry) && changes(&image.locate(*entry)))
        {
            statements.insert(module.virtual_address(entry)?);
        }
    }

    Ok(statements)
}

fn called_from(location: &crate::ImageLocation, caller: CodeInstanceId) -> Option<CodeInstanceId> {
    let InlineFrameLookup::Unique(chain) = &location.inline_frames else {
        return None;
    };

    if location.physical_instance == Some(caller) {
        return chain.instances.first().copied();
    }

    let at = chain
        .instances
        .iter()
        .position(|instance| *instance == caller)?;
    chain.instances.get(at + 1).copied()
}

pub(super) const fn innermost_frame(native: &Registers) -> FrameContext {
    FrameContext {
        instruction: native.program_counter(),
        cfa: None,
        signal_frame: false,
    }
}

const STEPS_OVER: &str = "a step into a new task runs as a step over";

pub(super) const fn is_runtime_role(role: CodeRole) -> bool {
    matches!(
        role,
        CodeRole::RuntimeInternal
            | CodeRole::Outermost
            | CodeRole::TrapEntry
            | CodeRole::Dispatch
            | CodeRole::Interpreter
    )
}

const fn passes_over(role: CodeRole, start: &StepStart) -> bool {
    match role {
        CodeRole::Wrapper | CodeRole::StackSwitch | CodeRole::Panic => true,
        role => is_runtime_role(role) && !start.enters_runtime,
    }
}

const fn undescribed(location: &ImageLocation) -> bool {
    location.physical_instance.is_none() && location.source.is_none()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Completion {
    Complete,
    Incomplete,

    AtTrap(VirtualAddress),
}

impl From<bool> for Completion {
    fn from(complete: bool) -> Self {
        if complete {
            Self::Complete
        } else {
            Self::Incomplete
        }
    }
}

fn is_caller_unavailable(error: &Error) -> bool {
    matches!(
        error,
        Error::Backend(error)
            if matches!(error.downcast_ref::<LinuxError>(), Some(LinuxError::CallerUnavailable(_)))
    )
}

fn is_lost_step_evidence(error: &Error) -> bool {
    matches!(error, Error::LocationUnavailable) || is_caller_unavailable(error)
}

fn step_incomplete(kind: StepKind, error: &Error) -> StopReason {
    let description = match error {
        Error::Backend(inner) => inner.to_string(),
        other => other.to_string(),
    };

    record!("step {kind:?} lost track of its frame: {description}");

    StopReason::StepIncomplete {
        kind,
        description: description.into(),
    }
}
