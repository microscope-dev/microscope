use crate::inspect::{ProcessView, TargetView};
mod unwind;
pub use unwind::*;

use crate::arch::Registers;
use std::collections::BTreeSet;

use crate::ThreadId as Pid;

use crate::debug_info::VariableRuntimeError;
use crate::protocol::{FramePresentation, PresentedFrame, StepKind, StopId, StopReason};
use crate::runtime_model::Crossing;
use crate::unwind::{
    DEFAULT_MAX_FRAMES, FrameContext, RegisterFile, collect_frames, frame_pointer, program_counter,
    stack_pointer,
};

pub use crate::unwind::{UnwindModule, unwind_module_for};
use crate::{
    Backtrace, CallFrameUnavailableReason, Error, ExecutionContext, ExecutionLocation, FrameKind,
    ImageAddress, InlineFrameLookup, ModuleId, Result, StackFrame, StackFrameId, StackSegment,
    VariableUnavailableReason, VirtualAddress,
};

use crate::control::debug_thread_id;
use crate::inspect::activation::{StackPosition, StackView};
use crate::inspect::callers::Callers;
use crate::inspect::memory::PtraceMemory;
use crate::target::traits::TargetRead;

pub fn presentation_for_stopped_thread<P: TargetRead>(
    view: &TargetView<'_, P>,
    pid: Pid,
) -> Result<FramePresentation> {
    let process = view.process.as_ref().ok_or(Error::NotRunning)?;
    process.validate_public_stop(process.stop.map(|stop| stop.id))?;
    process.validate_stopped_thread(pid)?;
    let stop = process.stop.ok_or(Error::NotStopped)?;

    stop.presentations.get(&pid).cloned().map_or_else(
        || presentation_for_thread(view, pid, process.threads.reason(pid)),
        Ok,
    )
}

pub fn presentation_for_thread<P: TargetRead>(
    view: &TargetView<'_, P>,
    pid: Pid,
    reason: Option<&StopReason>,
) -> Result<FramePresentation> {
    let process = view.process.as_ref().ok_or(Error::NotRunning)?;
    let registers = view.ptrace.registers(pid)?;
    let instruction = registers.program_counter();
    let physical = || FramePresentation {
        instruction,
        frame: PresentedFrame::Physical,
        hidden_inline_frames: 0,
    };

    let Some(image_address) = process
        .loaded_module
        .image_address(instruction)
        .ok()
        .filter(|address| {
            process.unfollowed_exec.is_none() && view.main.image.contains_address(*address)
        })
    else {
        return Ok(physical());
    };

    let location = view.main.image.locate(image_address);
    let chain = match &location.inline_frames {
        InlineFrameLookup::Unique(chain) => chain,
        InlineFrameLookup::Ambiguous(chains) => {
            return Ok(FramePresentation {
                instruction,
                frame: PresentedFrame::Ambiguous(
                    chains
                        .iter()
                        .flat_map(|chain| chain.instances.iter().copied())
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .collect(),
                ),
                hidden_inline_frames: 0,
            });
        }
        InlineFrameLookup::None => return Ok(physical()),
    };

    if let Some(StopReason::Breakpoint {
        address: Some(address),
        ..
    }) = reason
    {
        let hit = process.breakpoint_code_instances(*address)?;
        if let Some(target) = location
            .physical_instance
            .into_iter()
            .chain(chain.instances.iter().copied())
            .rfind(|instance| hit.contains(instance))
        {
            let visible = chain
                .instances
                .iter()
                .position(|instance| *instance == target)
                .map_or(0, |index| index + 1);
            return make_presentation(instruction, chain.instances.as_ref(), visible);
        }
    }

    let reveal_new_inline = match reason {
        Some(StopReason::Step {
            kind: StepKind::IntoSource,
        }) => true,
        Some(StopReason::Step {
            kind: StepKind::IntoNewTask,
        }) => process.entered_new_task,
        _ => false,
    };

    let visible = default_inline_visible_count(
        &view.main.image,
        chain.instances.as_ref(),
        image_address,
        reveal_new_inline,
    );

    make_presentation(instruction, chain.instances.as_ref(), visible)
}

pub fn stopped_location<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    root: &StackRoot,
    frame: StackFrameId,
) -> Result<ExecutionLocation> {
    let process = view.stopped_root(stop_id, root)?;

    let Some(pid) = root.thread() else {
        return outer_frame_location(view, process, root, frame);
    };

    if frame.get() != 0 || crate::inspect::interpreted::interprets_on(view, process, root) {
        return outer_frame_location(view, process, root, frame);
    }

    let registers = view.ptrace.registers(pid)?;
    let address = registers.program_counter();
    let modules = view.unwind_modules(process);
    let (module, image_address) =
        unwind_module_for(&modules, address).ok_or(Error::AddressOutsideModule)?;
    let mut image = module.image.locate(image_address);

    if module.loaded.id == process.loaded_module.id {
        let presentation = presentation_for_stopped_thread(view, pid)?;
        apply_presentation(&view.main.image, &mut image, &presentation)?;
    }

    Ok(ExecutionLocation {
        module: module.loaded.id,
        address,
        image,
    })
}

pub fn backtrace<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    root: &StackRoot,
) -> Result<Backtrace> {
    let _span = crate::span!("stack backtrace");
    let process = view.stopped_root(stop_id, root)?;
    let mut trace =
        if let Some(trace) = crate::inspect::async_frames::async_backtrace(view, process, root)? {
            trace
        } else if let Some(trace) = crate::inspect::interpreted::task_backtrace(root)? {
            trace
        } else {
            let presentation = root_presentation(view, root)?;
            let stack = physical_stack(view, process, root, DEFAULT_MAX_FRAMES)?;
            let modules = view.unwind_modules(process);
            expand_backtrace(
                view,
                process,
                root,
                &stack,
                DEFAULT_MAX_FRAMES,
                &modules,
                presentation.as_ref(),
            )?
            .trace
        };

    if trace
        .frames
        .iter()
        .any(|frame| matches!(frame.kind, FrameKind::Awaited { .. }))
    {
        let mut frames = trace.frames.to_vec();
        crate::inspect::async_frames::describe_awaited(view, process, stop_id, root, &mut frames);
        trace.frames = frames.into();
    }

    Ok(trace)
}

pub fn expand_backtrace<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    stack: &PhysicalStack,
    unwound: usize,
    modules: &[UnwindModule<'_>],
    presentation: Option<&FramePresentation>,
) -> Result<Expanded> {
    let callers = Callers::with_stack(*view, *process, root.clone(), stack.clone(), unwound);
    let mut expanded = expand_inline_backtrace(
        stack,
        root.context,
        modules,
        presentation,
        &mut |activation, code| callers.tail_jumps(activation, code),
    )?;
    crate::inspect::code_frames::describe_code_frames(
        view,
        process,
        root,
        stack,
        modules,
        &mut expanded,
    )?;
    let mut expanded =
        crate::inspect::async_frames::splice_driven(view, process, root, stack, modules, expanded)?;
    if let Some(inspectors) = process.inspectors {
        inspectors.map_frames(&mut expanded.trace.frames);
    }
    Ok(expanded)
}

pub fn root_presentation<P: TargetRead>(
    view: &TargetView<'_, P>,
    root: &StackRoot,
) -> Result<Option<FramePresentation>> {
    root.thread()
        .map(|pid| presentation_for_stopped_thread(view, pid))
        .transpose()
}

pub fn physical_stack<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    max_frames: usize,
) -> Result<PhysicalStack> {
    let (native, after_call, (frames, termination)) =
        walk_stack(view, process, root, None, |provider, initial| {
            collect_frames(
                initial,
                provider,
                |_, context, provider| PhysicalFrame {
                    context: context.clone(),
                    registers: provider.dwarf.registers.clone(),
                    segment: provider.segment(),
                },
                max_frames,
            )
        })?;
    Ok(PhysicalStack {
        native,
        after_call,
        frames,
        termination,
    })
}

pub fn walk_stack<'a, T, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    native: Option<&Registers>,
    walk: impl FnOnce(&mut RoleCallerProvider<'_, '_>, FrameContext) -> T,
) -> Result<(Option<Registers>, bool, T)> {
    let runtimes = crate::inspect::runtimes::runtimes(view, process);
    let (native, registers, after_call, stacks) = match &root.origin {
        RootOrigin::Thread(pid) => {
            let native = match native {
                Some(native) => *native,
                None => view.ptrace.registers(*pid)?,
            };

            let stacks = thread_stacks(view, process, &runtimes, *pid);
            (Some(native), native.register_file(), false, stacks)
        }

        RootOrigin::Saved {
            registers,
            after_call,
            ..
        } => (
            None,
            RegisterFile::clone(registers),
            *after_call,
            Vec::new(),
        ),
        RootOrigin::Suspended { .. } => return Err(Error::FrameSuspended),
        RootOrigin::Interpreted { .. } => return Err(Error::FrameInterpreted),
    };

    let arch = view.ptrace.target().architecture;
    let instruction = registers
        .get(program_counter(arch))
        .ok_or(Error::LocationUnavailable)?;
    let initial = FrameContext {
        instruction: VirtualAddress::new(instruction),
        cfa: None,
        signal_frame: false,
    };

    let mut cross = |module: ModuleId, registers: &RegisterFile, after_call: bool| {
        let runtime = runtimes
            .iter()
            .find(|runtime| runtime.module.id == module)?;

        let Some(pid) = root.thread() else {
            return Some(Ok(Crossing::Stay));
        };

        Some(crate::inspect::runtimes::with_runtime_stop(
            view,
            process,
            runtime,
            pid,
            |stop| {
                runtime
                    .model
                    .stack_switching()
                    .map_or(Ok(crate::runtime_model::Crossing::Stay), |switching| {
                        switching.cross(stop, debug_thread_id(pid), registers, after_call)
                    })
            },
        ))
    };

    let mut dwarf = crate::inspect::frames::caller_provider(
        view,
        process,
        &runtimes,
        root.reader(),
        registers,
        !after_call,
    );
    if root.thread().is_none() {
        dwarf.stack_start = None;
    }

    let mut provider = RoleCallerProvider {
        dwarf,
        stacks,
        other: if root.thread().is_some() {
            StackSegment::Thread
        } else {
            StackSegment::Task
        },
        cross: &mut cross,
        carried: None,
        dispatched: false,
    };

    Ok((native, after_call, walk(&mut provider, initial)))
}

fn thread_stacks<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    runtimes: &[crate::inspect::runtimes::BoundRuntime],
    pid: Pid,
) -> Vec<(std::ops::Range<u64>, StackSegment)> {
    runtimes
        .iter()
        .filter_map(|runtime| {
            crate::inspect::runtimes::with_runtime_stop(view, process, runtime, pid, |stop| {
                runtime.model.stack_switching().map_or_else(
                    || Ok(Vec::new()),
                    |switching| switching.thread_stacks(stop, debug_thread_id(pid)),
                )
            })
            .ok()
        })
        .flatten()
        .collect()
}

pub fn resolve_frame<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    frame: StackFrameId,
) -> Result<ResolvedFrame> {
    let presentation = root_presentation(view, root)?;
    resolve_presented_frame(view, process, root, frame, presentation.as_ref())
}

pub fn resolve_presented_frame<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    frame: StackFrameId,
    presentation: Option<&FramePresentation>,
) -> Result<ResolvedFrame> {
    let _span = crate::span!("stack frame");
    if let Some(resolved) =
        crate::inspect::async_frames::resolve_async_frame(view, process, root, frame)?
    {
        return Ok(resolved);
    }

    if let Some(resolved) = crate::inspect::interpreted::resolve_task_frame(root, frame)? {
        return Ok(resolved);
    }

    let level = frame.get() as usize;

    let max_frames = if crate::inspect::interpreted::interprets_on(view, process, root) {
        DEFAULT_MAX_FRAMES
    } else {
        level.saturating_add(1).min(DEFAULT_MAX_FRAMES)
    };
    let stack = physical_stack(view, process, root, max_frames)?;
    let modules = view.unwind_modules(process);

    if level == 0
        && let Some(presentation) = presentation
        && let PresentedFrame::Ambiguous(_) = presentation.frame
    {
        let innermost = stack
            .frames
            .first()
            .ok_or_else(|| Error::internal("an unwound stack has its innermost frame"))?;
        let code = unwind_module_for(&modules, innermost.context.instruction)
            .map(|(module, address)| (module.loaded.id, address));
        return Ok(ResolvedFrame {
            id: frame,
            presented: presentation.frame.clone(),
            frame: None,
            code,
            scope: FrameScope::Unavailable,
            registers: stack
                .registers(0)
                .ok_or_else(|| Error::internal("an unwound stack has its innermost frame"))?,
            cfa: frame_cfa(view, root.reader(), &modules, code, &innermost.registers),
            activation: 0,
            below_stack_pointer: below_stack_pointer(view, process, root, innermost),
        });
    }

    let expanded = expand_backtrace(
        view,
        process,
        root,
        &stack,
        max_frames,
        &modules,
        presentation,
    )?;

    resolved_in(view, process, root, &stack, &modules, &expanded, frame)
}

pub fn resolved_in<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    stack: &PhysicalStack,
    modules: &[UnwindModule<'_>],
    expanded: &Expanded,
    frame: StackFrameId,
) -> Result<ResolvedFrame> {
    let level = frame.get() as usize;
    let Some(selected) = expanded.trace.frames.get(level).cloned() else {
        return Err(Error::FrameNotFound {
            frame,
            frames: frame_level(expanded.trace.frames.len())?,
        });
    };

    let FrameOrigin { activation, source } = *expanded
        .origins
        .get(level)
        .ok_or_else(|| Error::internal("every logical frame has an origin"))?;
    let jump = match source {
        FrameSource::Activation | FrameSource::Described { .. } => None,
        FrameSource::TailCall(module, address) => Some((module, address)),
        FrameSource::Future(future) => {
            let future = expanded
                .futures
                .get(future)
                .ok_or_else(|| Error::internal("a future frame names a walked future"))?;
            return Ok(crate::inspect::async_frames::suspended_frame(
                view, frame, selected, future,
            ));
        }
        FrameSource::Interpreted(index) => {
            let interpreted = expanded.interpreted.get(index).ok_or_else(|| {
                Error::internal("an interpreted frame names a read interpreted frame")
            })?;
            return Ok(crate::inspect::interpreted::resolved(
                frame,
                selected,
                activation,
                interpreted,
            ));
        }
    };

    let physical = stack
        .frames
        .get(activation)
        .ok_or_else(|| Error::internal("a frame origin names an unwound activation"))?;
    let code = jump.or_else(|| {
        stack
            .lookup_address(activation)
            .and_then(|lookup| unwind_module_for(modules, lookup))
            .map(|(module, address)| (module.loaded.id, address))
    });
    let presented = match selected.kind {
        FrameKind::Inline => PresentedFrame::Inline(
            selected
                .code_instance
                .ok_or_else(|| Error::internal("inline frames name their code instance"))?,
        ),
        FrameKind::Physical
        | FrameKind::Signal
        | FrameKind::TailCall
        | FrameKind::Async { .. }
        | FrameKind::Awaited { .. }
        | FrameKind::Interpreted { .. } => PresentedFrame::Physical,
    };

    let scope = source_scope(
        &selected,
        source,
        physical
            .registers
            .get(frame_pointer(view.ptrace.target().architecture)),
    );

    if jump.is_some() {
        return Ok(ResolvedFrame {
            id: frame,
            presented,
            frame: Some(selected),
            code,
            scope,
            registers: FrameRegisters::Discarded,
            cfa: Err(VariableUnavailableReason::CallFrameUnavailable(
                CallFrameUnavailableReason::TailCall,
            )
            .into()),
            activation,
            below_stack_pointer: None,
        });
    }

    Ok(ResolvedFrame {
        id: frame,
        presented,
        frame: Some(selected),
        code,
        scope,
        registers: stack
            .registers(activation)
            .ok_or_else(|| Error::internal("a frame origin names an unwound activation"))?,
        cfa: frame_cfa(view, root.reader(), modules, code, &physical.registers),
        activation,
        below_stack_pointer: below_stack_pointer(view, process, root, physical),
    })
}

pub fn below_stack_pointer<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    frame: &PhysicalFrame,
) -> Option<std::ops::Range<u64>> {
    if frame.segment != StackSegment::Task {
        return None;
    }

    let sp = frame
        .registers
        .get(stack_pointer(view.ptrace.target().architecture))?;
    let low = match (root.thread(), root.context) {
        (Some(pid), _) => crate::inspect::runtimes::task_stack(view, process, pid)?.low,
        (None, ExecutionContext::Task(task)) => {
            crate::inspect::runtimes::task_stack_bounds(view, process, task)
                .ok()??
                .start
        }
        (None, ExecutionContext::Thread(_)) => return None,
    };

    Some(low..sp)
}

pub fn frame_cfa<P: TargetRead>(
    view: &TargetView<'_, P>,
    pid: Pid,
    modules: &[UnwindModule<'_>],
    code: Option<(ModuleId, ImageAddress)>,
    registers: &RegisterFile,
) -> std::result::Result<VirtualAddress, VariableRuntimeError> {
    let Some((module, address)) = code.and_then(|(id, address)| {
        modules
            .iter()
            .find(|module| module.loaded.id == id)
            .map(|module| (module, address))
    }) else {
        return Err(VariableRuntimeError::Unavailable(
            VariableUnavailableReason::CallFrameUnavailable(
                CallFrameUnavailableReason::NoInstructionContext,
            ),
        ));
    };

    module
        .unwind
        .cfa(
            address,
            registers,
            &mut PtraceMemory {
                ptrace: view.ptrace,
                pid,
            },
        )
        .map_err(|termination| variable_cfa_error(&termination))
}

fn outer_frame_location<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    frame: StackFrameId,
) -> Result<ExecutionLocation> {
    let resolved = resolve_frame(view, process, root, frame)?;
    let selected = resolved.frame.ok_or(Error::AmbiguousInlineFrame)?;
    if matches!(selected.kind, FrameKind::Interpreted { .. }) {
        return Err(Error::FrameInterpreted);
    }

    let instruction = selected.instruction.ok_or(Error::FrameSuspended)?;
    let (module, address) = resolved.code.ok_or(Error::AddressOutsideModule)?;
    let module = view
        .modules
        .get(&module)
        .ok_or(Error::ModuleNotLoaded(module))?;
    let mut location = module.image.locate(address);
    location.function = selected.function;
    location.source = selected.source;

    let lookup = module.loaded.virtual_address(address)?;
    if let Some(symbol) = &mut location.symbol {
        symbol.offset += instruction.get() - lookup.get();
    }

    Ok(ExecutionLocation {
        module: module.loaded.id,
        address: instruction,
        image: location,
    })
}

pub fn stack_view<P: TargetRead>(view: &TargetView<'_, P>, pid: Pid) -> StackView {
    view.process
        .as_ref()
        .and_then(|process| crate::inspect::runtimes::task_stack(view, process, pid))
        .map_or_else(
            || StackView::thread(pid),
            |stack| StackView::task(pid, stack),
        )
}

pub fn stack_position<P: TargetRead>(
    view: &TargetView<'_, P>,
    pid: Pid,
    native: &Registers,
) -> StackPosition {
    stack_view(view, pid).position(native.stack_pointer())
}

/// The program's code or its library's, and not the interpreter's or the agent's.
pub const fn has_source(role: crate::CodeRole) -> bool {
    matches!(role, crate::CodeRole::Ordinary | crate::CodeRole::Library)
}

pub fn resolve_select_frame<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    context: ExecutionContext,
    frame: StackFrameId,
) -> Result<StackFrame> {
    let root = crate::inspect::runtimes::stack_root(view, stop_id, context)?;
    let process = view.stopped_root(stop_id, &root)?;
    resolve_frame(view, process, &root, frame)?
        .frame
        .ok_or(Error::AmbiguousInlineFrame)
}

pub fn resolve_select_context<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    context: ExecutionContext,
) -> Result<(Option<Pid>, Option<FramePresentation>)> {
    let process = view.process()?;
    process.validate_public_stop(Some(stop_id))?;
    let root = crate::inspect::runtimes::stack_root(view, stop_id, context)?;
    let thread = root.thread();
    let presentation = root_presentation(view, &root)?;
    Ok((thread, presentation))
}
