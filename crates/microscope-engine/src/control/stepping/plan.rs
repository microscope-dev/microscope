use crate::arch::Registers;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::ThreadId as Pid;

use crate::protocol::{FramePresentation, PresentedFrame, StepKind, StopReason};

use crate::unwind::{CallerProvider, CallerResult, DEFAULT_MAX_FRAMES, FrameContext};
use crate::{
    CodeInstanceId, CodeInstanceKind, CodeRole, Error, GotTarget, ImageLocation, InlineFrameLookup,
    LoadedModule, ModuleImage, Result, SourceLocation, StackFrameId, SymbolKind, VirtualAddress,
};

use super::super::activation::{Activation, StackPosition, StackView};
use super::super::frames::{
    DwarfCallerProvider, RoleCallerProvider, StackRoot, code_instance_is_active,
    frame_lookup_address, selected_code_instance, source_for_code_instance, source_line_changed,
    source_step_destination,
};
use super::super::trap::Trap;

use super::super::loops::{StepLoops, inline_loop_step_is_complete};
use super::super::returns::Returning;
use crate::StepRuntime;
use crate::disassembly::{AssemblySyntax, ControlFlow, RawDecode, decoder_for};
use crate::target::traits::LiveTraceOps;

use super::super::memory::read_logical_memory;
use super::super::{
    ActiveKind, Controller, Inferior, NativeThreadState, StepStart, TargetError, backend_error,
    steps_instructions,
};

use super::panic_entries;

pub(in crate::control) fn before_breakpoint<P: LiveTraceOps>(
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
pub(in crate::control) fn step_completion<P: LiveTraceOps>(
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
        || super::super::awaits::waits(start)
    {
        return Ok(Completion::Incomplete);
    }

    if super::super::exceptions::landed_from_exception(ctrl, pid, &registers, start, kind)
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
fn reaches_step_destination<P: LiveTraceOps>(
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
                    && super::super::awaits::left_inlined_body_pending(
                        ctrl,
                        pid,
                        start,
                        instruction,
                    )
                {
                    return Ok(false);
                }

                return Ok(source_step_destination(image, location, kind));
            }

            let source = source_for_code_instance(image, location, code_instance);

            Ok(kind == StepKind::OverSource
                && source_step_destination(image, location, kind)
                && !super::super::awaits::is_on_the_way_in(start, source.as_ref())
                && !source
                    .as_ref()
                    .is_some_and(|source| from_a_library(image, code_instance, source))
                && source_line_changed(start.source.as_ref(), source.as_ref()))
        }
    }
}
fn traversal_step_is_complete<P: LiveTraceOps>(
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
fn returned_step_is_complete<P: LiveTraceOps>(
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
fn undescribed_step_out_is_complete<P: LiveTraceOps>(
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
fn step_into_source_is_complete<P: LiveTraceOps>(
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

    if start.runtime < StepRuntime::Library
        && current_instance
            .zip(source.as_ref())
            .is_some_and(|(instance, source)| from_a_library(image, instance, source))
    {
        return Ok(false);
    }

    let activation = top_activation(ctrl, pid, registers).ok();
    // GCC marks no statement in some of what a library calls back.
    let called_back = inlined_in_passed
        && current_instance
            .and_then(|instance| first_line(image, image.code_instance(instance)?))
            .is_some_and(|(address, _)| address == described.address);
    let statement = called_back
        || image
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
pub(in crate::control) fn step_start<P: LiveTraceOps>(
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
pub(in crate::control) fn innermost_step_start<P: LiveTraceOps>(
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

    let inlined_role = located
        .as_ref()
        .zip(code_instance)
        .filter(|(located, instance)| located.location.physical_instance != Some(*instance))
        .and_then(|(located, instance)| {
            let instance = located.image.code_instance(instance)?;
            Some(located.image.function(instance.function())?.role())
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

    // The panic stop needs no guard: it ends the step, and has the message.
    let guards_panics = matches!(kind, StepKind::OverSource | StepKind::Out)
        && !super::super::language_exceptions::stops_at_rust_panics(inferior);
    let panic_guards = if guards_panics {
        panic_entries(ctrl, inferior)
    } else {
        BTreeSet::new()
    };

    let in_main = |located: &Located<'_>| located.module.id == inferior.loaded_module.id;
    let loops = if matches!(kind, StepKind::OverSource | StepKind::Out) {
        super::super::loops::step_loops(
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
        landing_pads: super::super::exceptions::step_landing_pads(ctrl, inferior, pid, kind),
        // A step that begins in a library or a runtime may stop there, but not
        // one in a callback that is inlined in the library.
        runtime: code_role(ctrl, registers.program_counter())
            .map(|role| match (role, inlined_role) {
                (CodeRole::Library, Some(inlined)) => inlined,
                _ => role,
            })
            .map_or(StepRuntime::Skip, StepRuntime::needed)
            .max(ctrl.steps.runtime),
        loops,
        returning,
        ..StepStart::default()
    })
}
fn step_activation<P: LiveTraceOps>(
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
fn plan_source_lines<P: LiveTraceOps>(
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
pub(in crate::control) fn other_lines<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    instance_id: crate::CodeInstanceId,
    source: &SourceLocation,
) -> Result<BTreeSet<VirtualAddress>> {
    statements_of(ctrl, instance_id, Some(source))
}
pub(in crate::control) fn statements_of<P: LiveTraceOps>(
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
pub(in crate::control) fn call_return<P: LiveTraceOps>(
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
fn outer_step_out_start<P: LiveTraceOps>(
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

        let caller_unavailable = |reason| backend_error(TargetError::CallerUnavailable(reason));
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
        landing_pads: super::super::exceptions::landing_pads(
            ctrl,
            inferior,
            pid,
            resolved.activation,
        ),
        returning: return_address.map(|return_address| Returning {
            activation,
            return_address,
            module: inferior.loaded_module.id,
            function: address,
        }),
        ..StepStart::default()
    })
}
pub(in crate::control) fn top_activation<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    native: &Registers,
) -> Result<Activation> {
    Ok(crate::inspect::frames::stack_view(&ctrl.target_view(), pid)
        .activation(top_cfa(ctrl, pid, native)?))
}
pub(in crate::control) fn top_cfa<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    native: &Registers,
) -> Result<VirtualAddress> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    stack_unwinder(ctrl, inferior, pid, native)
        .frame_cfa(&innermost_frame(native))
        .map_err(|reason| backend_error(TargetError::CallerUnavailable(reason)))
}
pub(in crate::control) fn location_for_activation<P: LiveTraceOps>(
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
pub(in crate::control) fn located_activation<'a, P: LiveTraceOps>(
    ctrl: &'a Controller<P>,
    pid: Pid,
    native: &Registers,
    activation: Activation,
) -> Result<Option<Located<'a>>> {
    Ok(activation_address(ctrl, pid, native, activation)?
        .and_then(|address| located(ctrl, address)))
}
fn activation_address<P: LiveTraceOps>(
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
pub(in crate::control) fn caller_address<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    native: &Registers,
) -> Result<VirtualAddress> {
    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    match stack_unwinder(ctrl, inferior, pid, native).caller(&innermost_frame(native)) {
        CallerResult::Caller(caller) => executable_return_address(ctrl, pid, caller.instruction),
        CallerResult::Finished(reason) => {
            Err(backend_error(TargetError::CallerUnavailable(reason)))
        }
    }
}
pub(in crate::control) fn executable_return_address<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    address: VirtualAddress,
) -> Result<VirtualAddress> {
    if ctrl.ptrace.executable(pid, address)? {
        return Ok(address);
    }

    Err(backend_error(TargetError::CallerUnavailable(
        crate::UnwindTermination::InvalidCaller {
            description: format!("return address {address} is not in executable memory").into(),
        },
    )))
}
pub(in crate::control) fn stack_unwinder<'a, P: LiveTraceOps>(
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
pub(in crate::control) fn retries_prologue<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    rip: VirtualAddress,
) -> bool {
    let Some(inferior) = ctrl.session.inferior() else {
        return false;
    };

    crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inferior))
        .into_iter()
        .any(|runtime| {
            runtime.module.image_address(rip).is_ok_and(|entry| {
                runtime
                    .model
                    .stack_switching()
                    .is_some_and(|switching| switching.retries_prologue(entry))
            })
        })
}
pub(in crate::control) fn call_out<P: LiveTraceOps>(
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
                runtime.model.stack_switching()?.call_out(entry, &file)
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
fn plt_target<P: LiveTraceOps>(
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
pub(in crate::control) fn code_role<P: LiveTraceOps>(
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
/// `code_role`, but code of the program that is inlined in a library is the
/// program's.
pub(in crate::control) fn innermost_role<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    address: VirtualAddress,
) -> Option<CodeRole> {
    let role = code_role(ctrl, address)?;
    if role != CodeRole::Library {
        return Some(role);
    }

    let shown =
        located(ctrl, address).and_then(|located| shown_role(located.image, &located.location));
    Some(match shown {
        Some(CodeRole::Ordinary) => CodeRole::Ordinary,
        _ => role,
    })
}

/// The role of the inlined function that a stop here shows.
pub(super) fn shown_role(image: &ModuleImage, location: &ImageLocation) -> Option<CodeRole> {
    let InlineFrameLookup::Unique(chain) = &location.inline_frames else {
        return None;
    };
    let visible = crate::inspect::frames::default_inline_visible_count(
        image,
        &chain.instances,
        location.address,
        false,
    );
    let instance = image.code_instance(*chain.instances.get(visible.checked_sub(1)?)?)?;
    Some(image.function(instance.function())?.role())
}

/// Where the function that a library is inlined in goes on after this line.
pub(super) fn statements_after_the_library(here: &Located<'_>) -> Result<BTreeSet<VirtualAddress>> {
    let line = here
        .location
        .physical_instance
        .and_then(|instance| source_for_code_instance(here.image, &here.location, instance));
    let mut statements = caller_statements(here, line.as_ref())?;
    statements.retain(|address| {
        here.module.image_address(*address).is_ok_and(|address| {
            shown_role(here.image, &here.image.locate(address)) != Some(CodeRole::Library)
        })
    });
    Ok(statements)
}
pub(in crate::control) fn image_location<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    address: VirtualAddress,
) -> Option<ImageLocation> {
    let inferior = ctrl.session.inferior()?;
    let image = inferior.loaded_module.image_address(address).ok()?;
    Some(ctrl.modules.main.image.locate(image))
}
pub(in crate::control) fn located<P: LiveTraceOps>(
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
pub(in crate::control) fn step_code<'a, P: LiveTraceOps>(
    ctrl: &'a Controller<P>,
    start: &StepStart,
) -> Option<(LoadedModule, &'a Arc<ModuleImage>)> {
    let inferior = ctrl.session.inferior()?;
    let module = start.module.unwrap_or(inferior.loaded_module);
    crate::inspect::runtimes::loaded_images(&ctrl.target_view(), &ctrl.process_view(inferior))
        .find(|(loaded, _)| loaded.id == module.id)
}
pub(in crate::control) fn in_step_module<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    start: &StepStart,
    located: &Located<'_>,
) -> bool {
    ctrl.session.inferior().is_some_and(|inferior| {
        start.module.unwrap_or(inferior.loaded_module).id == located.module.id
    })
}
pub(in crate::control) fn steps_in_main_module<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    start: &StepStart,
) -> bool {
    ctrl.session.inferior().is_some_and(|inferior| {
        start
            .module
            .is_none_or(|module| module.id == inferior.loaded_module.id)
    })
}
fn line_changed<P: LiveTraceOps>(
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
fn selected_instance<P: LiveTraceOps>(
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

pub(in crate::control) struct Located<'a> {
    pub(in crate::control) module: LoadedModule,
    pub(in crate::control) image: &'a Arc<ModuleImage>,
    pub(in crate::control) location: ImageLocation,
}

pub(in crate::control) fn caller_statements(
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

/// Whether a line in the program's own function is of a library: Nim keeps the
/// lines of a template that it writes out there.
fn from_a_library(
    image: &ModuleImage,
    instance: CodeInstanceId,
    line: &crate::SourceLocation,
) -> bool {
    let Some(function) = image
        .code_instance(instance)
        .and_then(|instance| image.function(instance.function()))
    else {
        return false;
    };

    let declared_there = |function: crate::image::functions::Function<'_>| {
        function
            .declaration()
            .is_some_and(|at| at.file == line.file)
    };
    function.language() == crate::SourceLanguage::Nim
        && function.role() == CodeRole::Ordinary
        && !declared_there(function)
        && image
            .functions()
            .any(|other| other.role() == CodeRole::Library && declared_there(other))
}

/// Where a function's code first has a line, and the file of it. Clang can
/// begin an inlined function at an address that has none.
pub(super) fn first_line(
    image: &ModuleImage,
    instance: crate::image::functions::CodeInstance<'_>,
) -> Option<(crate::ImageAddress, crate::SourceFileId)> {
    let entry = instance.breakpoint_entry().and_then(|entry| {
        let line = image.line_entry_containing(entry.address)?;
        Some((entry.address, line.location.file))
    });
    entry.or_else(|| {
        let line = image.line_entries_in(instance).next()?;
        Some((line.range.start, line.location.file))
    })
}

pub(super) fn file_of(
    image: &ModuleImage,
    function: crate::image::functions::Function<'_>,
) -> Option<crate::SourceFileId> {
    // GCC gives a lambda no file, and Zig's own backend no function, but their
    // lines have one.
    let first = || {
        matches!(
            function.language(),
            crate::SourceLanguage::Cpp | crate::SourceLanguage::Zig
        )
        .then(|| function.instances().find_map(|it| first_line(image, it)))
        .flatten()
    };
    function
        .declaration()
        .map(|at| at.file)
        .or_else(|| first().map(|(_, file)| file))
}

/// Whether two functions are in the same file, or in the same package of Go,
/// which does not say in what file a function is that it inlines.
pub(super) fn written_beside(
    image: &ModuleImage,
    function: crate::image::functions::Function<'_>,
    other: crate::image::functions::Function<'_>,
) -> bool {
    match (file_of(image, function), file_of(image, other)) {
        (Some(file), Some(other)) => file == other,
        _ => {
            function.language() == crate::SourceLanguage::Go
                && image
                    .function_package(function.id())
                    .is_some_and(|package| image.function_package(other.id()) == Some(package))
        }
    }
}

fn runs_for_runtime(
    image: &ModuleImage,
    location: &ImageLocation,
    current: Option<CodeInstanceId>,
    start: &StepStart,
) -> bool {
    let function =
        |instance: CodeInstanceId| image.function(image.code_instance(instance)?.function());

    // A library that is inlined here calls the program back.
    let called_back = current.and_then(function).is_some_and(|current| {
        !start.following
            && current.role() == CodeRole::Ordinary
            && [start.code_instance, start.physical_instance]
                .into_iter()
                .flatten()
                .filter_map(function)
                .any(|start| written_beside(image, current, start))
    });
    let passed = |instance: &CodeInstanceId| {
        function(*instance).is_some_and(|function| {
            StepRuntime::needed(function.role()) > start.runtime
                && !(called_back && function.role() == CodeRole::Library)
        })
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
                .map_err(|reason| backend_error(TargetError::CallerUnavailable(reason)))?,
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
                return Err(backend_error(TargetError::CallerUnavailable(reason)));
            }
        };
    }

    Ok(None)
}

pub(in crate::control) fn statements_in(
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

pub(in crate::control) const fn innermost_frame(native: &Registers) -> FrameContext {
    FrameContext {
        instruction: native.program_counter(),
        cfa: None,
        signal_frame: false,
    }
}

const STEPS_OVER: &str = "a step into a new task runs as a step over";

pub(in crate::control) fn is_runtime_role(role: CodeRole) -> bool {
    StepRuntime::needed(role) > StepRuntime::Skip
}

pub(in crate::control) fn passes_over(role: CodeRole, start: &StepStart) -> bool {
    match role {
        CodeRole::Wrapper | CodeRole::StackSwitch | CodeRole::Panic => true,
        role => StepRuntime::needed(role) > start.runtime,
    }
}

pub(in crate::control) const fn undescribed(location: &ImageLocation) -> bool {
    location.physical_instance.is_none() && location.source.is_none()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::control) enum Completion {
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

pub(in crate::control) fn is_caller_unavailable(error: &Error) -> bool {
    matches!(
        error,
        Error::Backend(error)
            if matches!(error.downcast_ref::<TargetError>(), Some(TargetError::CallerUnavailable(_)))
    )
}

pub(in crate::control) fn is_lost_step_evidence(error: &Error) -> bool {
    matches!(error, Error::LocationUnavailable) || is_caller_unavailable(error)
}

pub(in crate::control) fn step_incomplete(kind: StepKind, error: &Error) -> StopReason {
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
