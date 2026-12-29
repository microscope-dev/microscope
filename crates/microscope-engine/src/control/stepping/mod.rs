use std::collections::BTreeSet;

use crate::ThreadId as Pid;
use crate::target::errno::TargetErrno as Errno;

use crate::protocol::{
    DebuggerEvent, ExecutionId, PresentedFrame, ProcessId, StepKind, StopId, StopReason,
};

use crate::unwind::DEFAULT_MAX_FRAMES;
use crate::{
    CodeInstanceKind, CodeRole, Error, InlineFrameLookup, Result, StackSegment, TaskId,
    ThreadActivity, VirtualAddress,
};

use super::awaits::Followed;
use super::frames::{
    StackRoot, code_instance_is_active, make_presentation, presentation_visible_count,
};

use crate::target::traits::LiveTraceOps;

use super::{
    ActiveKind, BreakpointOwner, Controller, Edit, EpilogueTraversal, ExpectedStop, Inferior,
    NativeThreadState, Resume, ReturnTraversal, StepStart, TargetError, backend_error,
    debug_thread_id, is_superseded, process_id, steps_instructions, validate_process,
    validate_public_stop, validate_resumable, validate_stopped_thread,
};

mod plan;
use plan::{
    Completion, before_breakpoint, call_out, caller_statements, in_step_module,
    is_caller_unavailable, is_lost_step_evidence, located_activation, passes_over,
    retries_prologue, step_code, step_completion, step_incomplete, top_cfa, undescribed,
};
pub(super) use plan::{
    Located, call_return, caller_address, code_role, executable_return_address, image_location,
    innermost_frame, innermost_step_start, is_runtime_role, located, location_for_activation,
    other_lines, stack_unwinder, statements_in, statements_of, step_start, steps_in_main_module,
    top_activation,
};

pub(super) fn active_execution<P: LiveTraceOps>(ctrl: &Controller<P>) -> Result<ExecutionId> {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .map(|active| active.id)
        .ok_or(Error::NotRunning)
}
pub(super) fn is_advance_target<P: LiveTraceOps>(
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
pub(super) fn take_standing_arrival<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    address: VirtualAddress,
) -> bool {
    active_step_mut(ctrl).is_some_and(|start| start.standing.take_if(|at| *at == address).is_some())
}
fn retire_step_plan<P: LiveTraceOps>(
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
pub(super) fn active_step_mut<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Option<&mut StepStart> {
    match &mut ctrl.session.inferior_mut()?.run.execution_mut()?.kind {
        ActiveKind::Step { start, .. } => Some(start),
        _ => None,
    }
}
/// Whether the inlined call to show after `visible` of them leads from the
/// program into code that steps pass over.
fn enters_runtime_inline(
    image: &crate::ModuleImage,
    location: &crate::ImageLocation,
    visible: usize,
) -> bool {
    let InlineFrameLookup::Unique(chain) = &location.inline_frames else {
        return false;
    };

    let passed = |instance: Option<crate::CodeInstanceId>| {
        instance
            .and_then(|instance| image.code_instance(instance))
            .and_then(|instance| image.function(instance.function()))
            .is_some_and(|function| is_runtime_role(function.role()))
    };
    let caller = visible
        .checked_sub(1)
        .map_or(location.physical_instance, |outer| {
            chain.instances.get(outer).copied()
        });
    passed(chain.instances.get(visible).copied()) && !passed(caller)
}

pub(super) fn try_virtual_step<P: LiveTraceOps>(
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
        if !ctrl.steps.step_into_runtime
            && enters_runtime_inline(&ctrl.modules.main.image, &location, visible)
        {
            return Ok(None);
        }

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

pub(super) fn start_user_step<P: LiveTraceOps>(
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

    if let Some(start) = active_step_mut(ctrl) {
        start.instructions += 1;
    }

    super::run_control::resume_native(
        ctrl,
        pid,
        Resume::Step,
        true,
        ExpectedStop::UserStep { kind },
    )
}
fn stopped_outside_described_code<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Result<bool> {
    let registers = ctrl.ptrace.registers(pid)?;
    Ok(located(ctrl, registers.program_counter())
        .is_none_or(|located| undescribed(&located.location)))
}

/// A step follows a wrapper one instruction at a time, to see whom it calls.
/// One that takes this long works on its own, such as a search in a slice.
const MOST_FOLLOWED: u32 = 10_000;

fn stopped_where_step_leaves<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Result<bool> {
    let registers = ctrl.ptrace.registers(pid)?;
    let enters_runtime = step_enters_runtime(ctrl);
    let followed = super::loops::active_step(ctrl).map_or(0, |start| start.instructions);
    Ok(match code_role(ctrl, registers.program_counter()) {
        Some(CodeRole::StackSwitch) => true,
        Some(CodeRole::Wrapper) => followed > MOST_FOLLOWED,
        Some(role) => is_runtime_role(role) && !enters_runtime,
        None => false,
    })
}
fn step_enters_runtime<P: LiveTraceOps>(ctrl: &Controller<P>) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .is_some_and(
            |active| matches!(&active.kind, ActiveKind::Step { start, .. } if start.enters_runtime),
        )
}
fn escape_undescribed_code<P: LiveTraceOps>(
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
    let Some(caller) = located(ctrl, call) else {
        return Ok(false);
    };
    let Some(instance) = caller.location.physical_instance else {
        return Ok(false);
    };

    // A prologue stack check (`runtime.morestack*`) returns to a retry jump back
    // to function entry. Landing at that return address would single-step the
    // stack check again and can livelock against periodic preemption under load,
    // so land directly at the callee's post-prologue entries instead.
    let mut escape = if retries_prologue(ctrl, registers.program_counter()) {
        let entries: BTreeSet<VirtualAddress> = caller
            .image
            .recommended_entries_for_instance(instance)
            .filter_map(|entry| caller.module.virtual_address(entry.address).ok())
            .collect();
        if entries.is_empty() {
            BTreeSet::from([candidate])
        } else {
            entries
        }
    } else {
        BTreeSet::from([candidate])
    };
    if let Some(target) = call_out {
        escape.insert(target);
    }
    if into
        && (in_rust_std(ctrl, registers.program_counter())
            || code_role(ctrl, registers.program_counter()) == Some(CodeRole::Library))
    {
        escape.extend(functions_beside(&caller));
    }

    // A recovered panic does not come back here. It goes on in a frame above.
    if code_role(ctrl, call) == Some(CodeRole::Panic) {
        escape.extend(frame_return_guards(ctrl, pid));
    }

    let execution = active_execution(ctrl)?;
    super::breakpoints::install_additional_plan_breakpoints(ctrl, execution, &escape)?;

    if let Some(start) = active_step_mut(ctrl) {
        start.escape = escape;
    }

    super::run_control::continue_thread(ctrl, pid)?;
    Ok(true)
}

fn in_rust_std<P: LiveTraceOps>(ctrl: &Controller<P>, pc: VirtualAddress) -> bool {
    located(ctrl, pc)
        .and_then(|located| located.location.function?.linkage_name)
        .and_then(|name| microscope_core::demangle::demangle(&name))
        .is_some_and(|name| crate::runtime_model::rust::standard_library_function(&name))
}

/// The functions written beside those that call a library, which may call them
/// back: a closure it is given, or a type's `Display`, `Ord` or `Iterator`.
fn functions_beside(caller: &Located<'_>) -> Vec<VirtualAddress> {
    let image = caller.image;
    let location = &caller.location;
    let inlined = match &location.inline_frames {
        InlineFrameLookup::Unique(chain) => &*chain.instances,
        _ => &[],
    };

    // The call can be in a function of the library that is inlined here.
    let program = location
        .physical_instance
        .iter()
        .chain(inlined)
        .filter_map(|instance| image.function(image.code_instance(*instance)?.function()))
        .filter(|function| function.role() == CodeRole::Ordinary)
        .collect::<Vec<_>>();
    let file = location.source.as_ref().map(|source| source.file);

    // Go's wrapper of a method, or the library, can hold the only copy.
    let holds_it = |instance: &crate::image::functions::CodeInstance<'_>,
                    entry: crate::ImageAddress| {
        instance.is_out_of_line() || image.code_role(entry) != CodeRole::Ordinary
    };
    image
        .functions()
        .filter(|function| function.role() == CodeRole::Ordinary)
        .filter(|function| {
            function
                .declaration()
                .is_some_and(|at| Some(at.file) == file)
                || program
                    .iter()
                    .any(|calls| plan::written_beside(image, *function, *calls))
        })
        .flat_map(crate::image::functions::Function::instances)
        .filter_map(|instance| {
            let entry = instance.breakpoint_entry()?.address;
            holds_it(&instance, entry).then_some(entry)
        })
        .filter_map(|entry| caller.module.virtual_address(entry).ok())
        .collect()
}

pub(super) fn complete_user_step<P: LiveTraceOps>(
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
fn check_still_stopped<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Result<()> {
    if is_superseded(&ctrl.ptrace.signal_metadata(pid)) {
        return Err(backend_error(TargetError::System(Errno::ESRCH)));
    }

    Ok(())
}
pub(super) fn user_step_stop<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
) -> Result<Option<StopReason>> {
    judge_user_step(ctrl, pid, kind).map(|(reason, _)| reason)
}
fn judge_user_step<P: LiveTraceOps>(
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
pub(super) fn step_mode<P: LiveTraceOps>(ctrl: &Controller<P>, kind: StepKind) -> StepKind {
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
pub(super) fn panic_entries<P: LiveTraceOps>(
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
pub(super) fn begin_following<P: LiveTraceOps>(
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
        // Out of a callback, or out of `main`, unless the step began in there.
        CodeRole::Library | CodeRole::RuntimeInternal => {
            let go =
                |function: &crate::FunctionInfo| function.language == crate::SourceLanguage::Go;
            returned
                && !step_enters_runtime(ctrl)
                && (role == CodeRole::Library || location.function.as_ref().is_some_and(go))
        }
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
fn frame_return_guards<P: LiveTraceOps>(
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
pub(super) fn step_task<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> Option<TaskId> {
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
fn task_left_step<P: LiveTraceOps>(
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
            .and_then(|runtime| {
                runtime
                    .model
                    .task_runtime()
                    .map(crate::runtime_model::TaskRuntime::task_noun)
            })
            .unwrap_or("task");
    Some(format!(
        "{noun} {} stopped running on thread {pid} during the step",
        task.number
    ))
}
pub(super) fn follow_step<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) {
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
fn thread_is_stopped<P: LiveTraceOps>(ctrl: &Controller<P>, pid: Pid) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.threads.get(&pid))
        .is_some_and(|thread| matches!(thread.state, NativeThreadState::Stopped))
}
fn advance_user_step<P: LiveTraceOps>(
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
pub(super) fn arrival_left_to_a_lost_trap<P: LiveTraceOps>(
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
pub(super) fn forget_trap_judgement<P: LiveTraceOps>(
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
fn guard_returned_callee<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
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
fn step_frame_returned<P: LiveTraceOps>(ctrl: &Controller<P>) -> bool {
    ctrl.session
        .inferior()
        .and_then(|inferior| inferior.run.execution())
        .is_some_and(|active| {
            matches!(&active.kind, ActiveKind::Step { start, .. } if start.returned_to.is_some())
        })
}
pub(super) fn note_returned_activation<P: LiveTraceOps>(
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
fn retire_returned_plan<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<()> {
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
pub(super) fn let_step_run_on<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
    let execution = active_execution(ctrl)?;
    retire_step_plan(ctrl, execution)?;

    if let Some(start) = active_step_mut(ctrl) {
        start.running_on = true;
        start.plan_addresses.clear();
        start.escape.clear();
    }

    Ok(())
}
pub(super) fn source_step_returned_to_undescribed_code<P: LiveTraceOps>(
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
pub(super) fn begin_epilogue_traversal<P: LiveTraceOps>(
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
fn begin_return_traversal<P: LiveTraceOps>(ctrl: &mut Controller<P>, pid: Pid) -> Result<bool> {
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
fn retire_epilogue_return_guard<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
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
fn retire_return_guard<P: LiveTraceOps>(ctrl: &mut Controller<P>) -> Result<()> {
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
pub(super) fn mark_epilogue_return_for_retirement<P: LiveTraceOps>(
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
pub(super) fn mark_return_guard_for_retirement<P: LiveTraceOps>(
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
