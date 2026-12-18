use crate::inspect::{ProcessView, TargetView};
use std::collections::BTreeSet;

use super::frames::{Expanded, FrameOrigin, FrameSource, PhysicalStack, StackRoot};
use super::runtimes::{BoundRuntime, ProcessCode};

use crate::error::{Error, Result};
use crate::runtime_model::{CodeFrame, DescribedFrame};
use crate::target::traits::TargetRead;
use crate::unwind::{UnwindModule, unwind_module_for};
use crate::{FrameKind, ImageAddress, ModuleId, RuntimeId, StackFrame};

pub fn describe_code_frames<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    stack: &PhysicalStack,
    modules: &[UnwindModule<'_>],
    expanded: &mut Expanded,
) -> Result<()> {
    let Some(thread) = root.thread().map(crate::control::debug_thread_id) else {
        return Ok(());
    };

    let runtimes = crate::inspect::runtimes::runtimes(view, process);
    if runtimes.is_empty() {
        return Ok(());
    }
    let _span = crate::span!("code_frames");
    let generated = view.generated_code_modules();
    let process_code =
        crate::inspect::runtimes::runtime_process_code(view, process, &runtimes, root.reader());
    let owners = Owned {
        runtimes: &runtimes,
        generated: &generated,
        process_code: &process_code,
    };
    let mut described = Vec::new();
    for (activation, physical) in stack.frames.iter().enumerate() {
        let Some((owner, generated, image_instruction)) =
            owner(&owners, modules, stack, activation)
        else {
            continue;
        };

        let after_call = activation != 0 || stack.after_call;
        // On x86_64, `rbp + 16 == cfa` indicates the frame prologue has finished
        // pushing the saved frame pointer, so frame-pointer-relative slots are valid.
        let entered = after_call
            || physical
                .registers
                .get(crate::unwind::frame_pointer(
                    view.ptrace.target().architecture,
                ))
                .and_then(|rbp| rbp.checked_add(16))
                .zip(
                    crate::inspect::frames::caller_provider(
                        view,
                        process,
                        &runtimes,
                        root.reader(),
                        physical.registers.clone(),
                        true,
                    )
                    .frame_cfa(&physical.context)
                    .ok(),
                )
                .is_some_and(|(frame, cfa)| frame == cfa.get());
        let frame = CodeFrame {
            thread,
            instruction: physical.context.instruction,
            after_call,
            generated,
            image_instruction,
            entered,
            registers: &physical.registers,
        };
        let description = crate::inspect::runtimes::with_runtime_stop(
            view,
            process,
            owner,
            root.reader(),
            |stop| owner.model.jit_code()?.code_frame(stop, &frame),
        );
        if let Some(description) = description {
            described.push((activation, owner.id, description));
        }
    }

    crate::count!("code_frames_described", described.len());
    if described.is_empty() {
        return Ok(());
    }
    rewrite(expanded, &described)
}

struct Owned<'a> {
    runtimes: &'a [BoundRuntime],

    generated: &'a BTreeSet<ModuleId>,

    process_code: &'a [Vec<ProcessCode>],
}

fn owner<'a>(
    owned: &Owned<'a>,
    modules: &[UnwindModule<'_>],
    stack: &PhysicalStack,
    activation: usize,
) -> Option<(&'a BoundRuntime, bool, Option<ImageAddress>)> {
    let lookup = stack.lookup_address(activation)?;
    let in_module = unwind_module_for(modules, lookup);
    if let Some((module, _)) = in_module
        && owned.generated.contains(&module.loaded.id)
    {
        return owned
            .runtimes
            .iter()
            .find(|runtime| {
                runtime
                    .model
                    .jit_code()
                    .is_some_and(crate::runtime_model::JitCodeRuntime::owns_generated_code)
            })
            .map(|runtime| (runtime, true, None));
    }

    let by_image = in_module.and_then(|(module, address)| {
        owned.runtimes.iter().find(|runtime| {
            runtime.module.image == module.loaded.image
                && runtime
                    .model
                    .jit_code()
                    .is_some_and(|jit| jit.owns_code(address))
        })
    });
    let code = in_module.map(|(module, address)| (module.loaded.image, address));
    by_image
        .or_else(|| {
            owned
                .runtimes
                .iter()
                .zip(owned.process_code)
                .find(|(_, ranges)| ranges.iter().any(|range| range.holds(lookup, code)))
                .map(|(runtime, _)| runtime)
        })
        .map(|runtime| {
            let instruction = stack
                .frames
                .get(activation)
                .map(|frame| frame.context.instruction)
                .and_then(|instruction| unwind_module_for(modules, instruction))
                .filter(|(module, _)| module.loaded.image == runtime.module.image)
                .map(|(_, address)| address);
            (runtime, false, instruction)
        })
}

fn rewrite(
    expanded: &mut Expanded,
    described: &[(usize, RuntimeId, DescribedFrame)],
) -> Result<()> {
    let mut frames = Vec::with_capacity(expanded.trace.frames.len());
    let mut origins = Vec::with_capacity(expanded.origins.len());
    let mut next = described.iter().peekable();
    let mut index = 0;
    let old = expanded.trace.frames.to_vec();

    while let Some(frame) = old.get(index) {
        let origin = *expanded
            .origins
            .get(index)
            .ok_or_else(|| Error::internal("every logical frame has an origin"))?;
        let description = next
            .peek()
            .filter(|(activation, ..)| {
                *activation == origin.activation && origin.source == FrameSource::Activation
            })
            .map(|(_, runtime, description)| (*runtime, description));
        let Some((runtime, description)) = description else {
            frames.push(frame.clone());
            origins.push(origin);
            index += 1;
            continue;
        };
        next.next();

        let missing = || Error::internal("an activation's frames end in its physical frame");
        let end = old
            .iter()
            .enumerate()
            .skip(index)
            .find(|(_, frame)| !matches!(frame.kind, FrameKind::Inline))
            .map(|(end, _)| end)
            .filter(|&end| expanded.origins.get(end) == Some(&origin))
            .ok_or_else(missing)?;
        let activation = old.get(index..=end).ok_or_else(missing)?;
        let first = frames.len();
        if let Some(awaiting) = &description.awaiting {
            expanded.awaiting.push((first, runtime, awaiting.clone()));
        }
        push_described(&mut frames, activation, description);
        let count = frames.len() - first;
        origins.extend((0..count).map(|at| FrameOrigin {
            activation: origin.activation,
            source: if description.functions.is_empty() {
                origin.source
            } else {
                FrameSource::Described {
                    runtime,
                    inlined: at + 1 < count,
                    live_registers: description.live_registers,
                }
            },
        }));
        index = end + 1;
    }

    for (level, frame) in frames.iter_mut().enumerate() {
        let level = u32::try_from(level).map_err(|_| Error::internal("frame count fits in u32"))?;
        frame.level = level;
        frame.id = crate::StackFrameId::new(level);
    }

    expanded.trace.frames = frames.into();
    expanded.origins = origins;
    Ok(())
}

fn push_described(
    frames: &mut Vec<StackFrame>,
    activation: &[StackFrame],
    description: &DescribedFrame,
) {
    let Some(physical) = activation.last() else {
        return;
    };
    let Some((own, inlined)) = description.functions.split_last() else {
        frames.extend(activation.iter().map(|frame| StackFrame {
            role: description.role,
            ..frame.clone()
        }));
        return;
    };

    for function in inlined {
        let mut frame = physical.clone();
        frame.kind = FrameKind::Inline;
        frame.symbol = None;
        frame.code_instance = None;
        frame.function = None;
        frame.source = None;
        frame.role = description.role;
        frame.recorded = Some(function.clone());
        frames.push(frame);
    }

    let mut frame = physical.clone();
    frame.code_instance = None;
    frame.function = None;
    frame.source = None;
    frame.role = description.role;
    frame.recorded = Some(own.clone());
    frames.push(frame);
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::frames::{Expanded, FrameOrigin, FrameSource};
    use super::rewrite;
    use crate::runtime_model::DescribedFrame;
    use crate::{
        Backtrace, CodeRole, FrameKind, RecordedFrame, RuntimeId, SourceLanguage, StackFrame,
        ThreadId, UnwindTermination, VirtualAddress,
    };

    fn frame(kind: FrameKind, instruction: u64) -> StackFrame {
        StackFrame::new(0, kind, None, VirtualAddress::new(instruction))
    }

    fn recorded(function: &str) -> RecordedFrame {
        RecordedFrame {
            function: function.into(),
            language: SourceLanguage::JavaScript,
            place: None,
            first_line: None,
            declared_in: None,
            generated: None,
            problem: None,
        }
    }

    fn expanded() -> Expanded {
        let frames = [
            frame(FrameKind::Physical, 0x10),
            frame(FrameKind::Inline, 0x20),
            frame(FrameKind::Physical, 0x20),
            frame(FrameKind::Physical, 0x30),
        ];
        let origins = [0, 1, 1, 2].map(|activation| FrameOrigin {
            activation,
            source: FrameSource::Activation,
        });
        Expanded {
            trace: Backtrace {
                context: ThreadId::new(1).into(),
                frames: frames.into(),
                termination: UnwindTermination::Complete,
                unfollowed: Arc::from([]),
            },
            origins: origins.into(),
            futures: Vec::new(),
            interpreted: Vec::new(),
            awaiting: Vec::new(),
        }
    }

    #[test]
    fn a_described_activation_becomes_the_functions_its_runtime_recorded() {
        let mut expanded = expanded();
        let description = DescribedFrame {
            functions: vec![recorded("inner"), recorded("middle"), recorded("outer")],
            role: CodeRole::Ordinary,
            live_registers: true,
            awaiting: None,
        };
        rewrite(&mut expanded, &[(1, RuntimeId::new(7), description)]).unwrap();

        let shape = expanded
            .trace
            .frames
            .iter()
            .map(|frame| {
                (
                    frame.level,
                    frame.id.get(),
                    frame.kind,
                    frame.instruction.map(VirtualAddress::get),
                    frame.recorded.as_ref().map(|recorded| &*recorded.function),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(
            shape,
            [
                (0, 0, FrameKind::Physical, Some(0x10), None),
                (1, 1, FrameKind::Inline, Some(0x20), Some("inner")),
                (2, 2, FrameKind::Inline, Some(0x20), Some("middle")),
                (3, 3, FrameKind::Physical, Some(0x20), Some("outer")),
                (4, 4, FrameKind::Physical, Some(0x30), None),
            ]
        );
        let activations = expanded
            .origins
            .iter()
            .map(|origin| origin.activation)
            .collect::<Vec<_>>();
        assert_eq!(activations, [0, 1, 1, 1, 2]);

        let runtime = RuntimeId::new(7);
        let sources = expanded
            .origins
            .iter()
            .map(|origin| origin.source)
            .collect::<Vec<_>>();
        assert_eq!(
            sources,
            [
                FrameSource::Activation,
                FrameSource::Described {
                    runtime,
                    inlined: true,
                    live_registers: true,
                },
                FrameSource::Described {
                    runtime,
                    inlined: true,
                    live_registers: true,
                },
                FrameSource::Described {
                    runtime,
                    inlined: false,
                    live_registers: true,
                },
                FrameSource::Activation,
            ]
        );
    }

    #[test]
    fn a_description_without_functions_only_sets_the_role() {
        let mut expanded = expanded();
        let description = DescribedFrame {
            functions: Vec::new(),
            role: CodeRole::Interpreter,
            live_registers: false,
            awaiting: None,
        };
        rewrite(&mut expanded, &[(1, RuntimeId::new(7), description)]).unwrap();

        let roles = expanded
            .trace
            .frames
            .iter()
            .map(|frame| (frame.kind, frame.role))
            .collect::<Vec<_>>();
        assert_eq!(
            roles,
            [
                (FrameKind::Physical, CodeRole::Ordinary),
                (FrameKind::Inline, CodeRole::Interpreter),
                (FrameKind::Physical, CodeRole::Interpreter),
                (FrameKind::Physical, CodeRole::Ordinary),
            ]
        );
    }
}
