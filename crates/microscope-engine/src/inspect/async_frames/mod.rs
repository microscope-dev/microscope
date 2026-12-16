//! Walks suspended Rust async coroutine chains, splices driven futures and
//! interpreted frames into physical backtraces, and inspects saved coroutine locals.

use crate::inspect::{ProcessView, TargetView};
mod expand;
pub use expand::resume_address;
use expand::{
    Body, Polled, Spliced, async_frame, awaiting, awaiting_at, bodies, drivers, end_reason,
    frame_u32, polled_by, running_beside, saved, termination,
};

use std::cell::Cell;
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::debug_info::Located;
use crate::eval::target::Machine;
use crate::inspection::InspectionBudget;
use crate::model::ValueStorage;
use crate::protocol::{PresentedFrame, StopId};
use crate::runtime_model::futures::{self, AsyncFrameKind};
use crate::runtime_model::{Driven, DrivenFuture};

use crate::{
    Backtrace, CallFrameUnavailableReason, DrivenFrames, Error, FrameKind, InspectionLimits,
    InspectionUsage, LoadedModule, PresentedShape, RecordMemberLayout, Result, StackFrame,
    StackFrameId, StackSegment, TypeReference, Unfollowed, UnwindTermination, Variable,
    VariableKind, VariableQuery, VariableState, VariableUnavailableReason, VirtualAddress,
};

use crate::inspect::evaluation::{StopMachine, StopPlace};
use crate::inspect::frames::{
    Expanded, FrameOrigin, FrameRegisters, FrameScope, FrameSource, PhysicalStack, ResolvedFrame,
    RootOrigin, StackRoot, UnwindModule,
};

use crate::backend::linux::native::InspectionOps;
use crate::backend::linux::{RuntimeModule, debug_thread_id};
use crate::inspect::inspection::variable_context;

const DESCRIPTION_LIMITS: InspectionLimits = InspectionLimits {
    variables: 16,
    value_nodes: 64,
    aggregate_depth: 16,
    memory_reads: 64,
    memory_bytes: 16 * 1_024,
    expression_work: 256_000,
};

pub struct AsyncStack {
    pub frames: Vec<StackFrame>,
    pub futures: Vec<futures::AsyncFrame>,
    pub termination: UnwindTermination,
}

pub struct Unread {
    pub reason: Arc<str>,
    pub declared: Option<TypeReference>,
}

impl Unread {
    const fn new(reason: Arc<str>, declared: Option<TypeReference>) -> Self {
        Self { reason, declared }
    }
}

pub struct SavedVariable<'a> {
    pub name: &'a Arc<str>,
    pub ty: TypeReference,
    pub address: VirtualAddress,
    pub kind: VariableKind,
    pub member: &'a crate::RecordMember,
}

pub fn async_stack<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
) -> Result<Option<AsyncStack>> {
    async_stack_counted(view, process, root, None)
}

fn async_stack_counted<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    usage: Option<&Cell<InspectionUsage>>,
) -> Result<Option<AsyncStack>> {
    let RootOrigin::Suspended {
        future,
        ty,
        module,
        reader,
    } = &root.origin
    else {
        return Ok(None);
    };

    let runtime_module = suspended_module(view, module, *ty)?;
    let image = runtime_module.image.as_ref();
    let chain = crate::inspect::runtimes::with_process_stop(
        view,
        process,
        module,
        *reader,
        usage,
        |stop| futures::walk(image, stop, *future, *ty),
    );

    let frames = chain
        .frames
        .iter()
        .enumerate()
        .map(|(level, frame)| Ok(async_frame(image, module, frame_u32(level)?, frame)))
        .collect::<Result<_>>()?;

    let termination = termination(chain.end.clone());
    Ok(Some(AsyncStack {
        frames,
        futures: chain.frames,
        termination,
    }))
}

pub fn async_backtrace<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
) -> Result<Option<Backtrace>> {
    Ok(async_stack(view, process, root)?.map(|stack| Backtrace {
        context: root.context,
        frames: stack.frames.into(),
        termination: stack.termination,
        unfollowed: Arc::from([]),
    }))
}

pub fn resolve_async_frame<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    id: StackFrameId,
) -> Result<Option<ResolvedFrame>> {
    let Some(stack) = async_stack(view, process, root)? else {
        return Ok(None);
    };

    let level = id.get() as usize;
    let Some(frame) = stack.frames.get(level).cloned() else {
        return Err(Error::FrameNotFound {
            frame: id,
            frames: frame_u32(stack.frames.len())?,
        });
    };

    let future = stack
        .futures
        .get(level)
        .ok_or_else(|| Error::internal("an async stack has a future for each frame"))?;
    Ok(Some(suspended_frame(view, id, frame, future)))
}

pub fn describe_awaited<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    stop_id: StopId,
    root: &StackRoot,
    frames: &mut [StackFrame],
) {
    let mut budget = InspectionBudget::new(InspectionLimits::default());
    for frame in frames {
        frame.awaiting = awaited_summary(view, process, stop_id, root, frame, &mut budget);
    }
}

pub fn task_awaiting<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    stop_id: StopId,
    task: crate::TaskId,
    reader: nix::unistd::Pid,
    usage: &Cell<InspectionUsage>,
) -> Option<Arc<str>> {
    let root = crate::inspect::runtimes::task_root(view, process, task, reader).ok()??;
    let stack = async_stack_counted(view, process, &root, Some(usage)).ok()??;

    let mut budget = InspectionBudget::new(DESCRIPTION_LIMITS);
    let described = awaited_summary(
        view,
        process,
        stop_id,
        &root,
        stack.frames.first()?,
        &mut budget,
    );

    let (mut total, spent) = (usage.get(), budget.usage());
    total.value_nodes += spent.value_nodes;
    total.memory_reads += spent.memory_reads;
    total.memory_bytes += spent.memory_bytes;
    total.expression_work += spent.expression_work;
    usage.set(total);

    described
}

fn awaited_summary<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    stop_id: StopId,
    root: &StackRoot,
    frame: &StackFrame,
    budget: &mut InspectionBudget,
) -> Option<Arc<str>> {
    let FrameKind::Awaited { object, ty } = frame.kind else {
        return None;
    };

    let module = view.module_of(ty)?;
    let leaf = futures::AsyncFrame {
        object,
        ty,
        kind: AsyncFrameKind::Leaf,
    };

    let resolved = suspended_frame(view, frame.id, frame.clone(), &leaf);
    let scope = crate::inspect::evaluation::frame_for(view, process, stop_id, root, &resolved);

    let mut machine = StopMachine::new(&scope, budget, false);
    let place = StopPlace {
        module: module.loaded.id,
        located: Located {
            ty: ty.id,
            storage: ValueStorage::Memory(object),
        },
    };

    match machine.present(&place.into()).ok()?.state {
        VariableState::Available {
            presentation: Some(presentation),
            ..
        } if presentation.problem.is_none() && presentation.shape != PresentedShape::Raw => {
            Some(Arc::clone(&presentation.summary))
        }
        _ => None,
    }
}

pub fn suspended_frame<P: InspectionOps>(
    view: &TargetView<'_, P>,
    id: StackFrameId,
    frame: StackFrame,
    future: &futures::AsyncFrame,
) -> ResolvedFrame {
    let scope = match future {
        futures::AsyncFrame {
            object,
            ty,
            kind: AsyncFrameKind::Coroutine { state, .. },
        } => FrameScope::Suspended {
            object: *object,
            ty: *ty,
            state: *state,
        },
        futures::AsyncFrame { .. } => FrameScope::Unavailable,
    };

    let code = frame
        .module
        .zip(frame.instruction)
        .and_then(|(id, address)| {
            let module = view.modules.get(&id)?;
            Some((id, module.loaded.image_address(address).ok()?))
        });
    ResolvedFrame {
        id,
        presented: PresentedFrame::Physical,
        frame: Some(frame),
        code,
        scope,
        registers: FrameRegisters::Discarded,
        cfa: Err(VariableUnavailableReason::CallFrameUnavailable(
            CallFrameUnavailableReason::Suspended,
        )
        .into()),
        activation: 0,
        below_stack_pointer: None,
    }
}

fn driver_role(runtime: &crate::inspect::runtimes::BoundRuntime) -> Option<crate::CodeRole> {
    runtime
        .model
        .task_runtime()
        .and_then(crate::runtime_model::TaskRuntime::driver_role)
}

fn polling_variable(
    runtimes: &[crate::inspect::runtimes::BoundRuntime],
    frame: &StackFrame,
    inner: Option<&StackFrame>,
) -> Option<&'static str> {
    runtimes
        .iter()
        .filter(|rt| Some(rt.module.id) == frame.module && driver_role(rt) == Some(frame.role))
        .find_map(|rt| {
            rt.model
                .async_futures()
                .and_then(|futures| futures.polling(frame))
                .or_else(|| match rt.model.task_runtime()?.driven(frame, inner) {
                    Some(Driven::Future { variable }) => Some(variable),
                    _ => None,
                })
        })
}

pub fn splice_driven<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    stack: &PhysicalStack,
    modules: &[UnwindModule<'_>],
    expanded: Expanded,
) -> Result<Expanded> {
    let runtimes = crate::inspect::runtimes::runtimes(view, process);
    let drivers = drivers(&expanded.trace.frames, |frame, inner| {
        runtimes.iter().enumerate().find_map(|(index, rt)| {
            (Some(rt.module.id) == frame.module && driver_role(rt) == Some(frame.role))
                .then(|| Some((rt.model.task_runtime()?.driven(frame, inner)?, index)))?
        })
    });

    let mut placement =
        crate::inspect::interpreted::placement(view, process, root, &runtimes, &drivers);
    let drivers: Vec<(usize, Driven)> = drivers
        .into_iter()
        .map(|(frame, driven, _)| (frame, driven))
        .collect();
    if drivers.is_empty() && placement.is_empty() && expanded.awaiting.is_empty() {
        return Ok(expanded);
    }

    debug_assert!(
        expanded.trace.unfollowed.is_empty(),
        "splicing a trace that already notes {} futures not followed",
        expanded.trace.unfollowed.len()
    );

    let mut spliced = Spliced {
        frames: Vec::with_capacity(expanded.trace.frames.len()),
        origins: Vec::with_capacity(expanded.trace.frames.len()),
        futures: expanded.futures.clone(),
        interpreted: expanded.interpreted.clone(),
        unfollowed: expanded.trace.unfollowed.to_vec(),
    };
    let mut drivers = drivers.into_iter().peekable();

    let mut shown = BTreeSet::new();
    let mut unread = None;
    let origins = expanded.trace.frames.iter().zip(&expanded.origins);
    for (index, (frame, &origin)) in origins.enumerate() {
        let activation = origin.activation;
        for driven in placement.placed.remove(&index).unwrap_or_default() {
            spliced.push_interpreted(driven, frame.segment, activation);
        }

        if let Some(reason) = placement.notes.remove(&index) {
            spliced.note(DrivenFrames::Interpreted, reason)?;
        }
        spliced.push_awaiting(&expanded.awaiting, index, activation)?;

        if let Some((_, Driven::Future { variable })) =
            drivers.next_if(|(driver, _)| *driver == index)
        {
            let driver = StackFrameId::new(frame_u32(index)?);
            match driven_chain(
                view, process, root, stack, modules, &expanded, driver, variable,
            ) {
                Ok((module, chain)) => {
                    let outermost = chain.frames.last().map(|future| future.object);
                    if outermost.is_none_or(|object| shown.insert(object)) {
                        for future in chain.frames {
                            let mut built =
                                async_frame(module.image.as_ref(), &module.loaded, 0, &future);
                            built.segment = StackSegment::Future;
                            spliced.frames.push(built);
                            spliced.origins.push(FrameOrigin {
                                activation,
                                source: FrameSource::Future(spliced.futures.len()),
                            });
                            spliced.futures.push(future);
                        }

                        if let Some(reason) = end_reason(&chain.end) {
                            spliced.note(DrivenFrames::Future, reason)?;
                        }
                    }
                }
                Err(Unread { reason, .. }) => {
                    if unread.is_none() {
                        unread = Some(Unfollowed {
                            driver: spliced.here()?,
                            driven: DrivenFrames::Future,
                            reason,
                        });
                    }
                }
            }
        }

        spliced.frames.push(frame.clone());
        spliced.origins.push(origin);
    }

    if shown.is_empty() {
        spliced.unfollowed.extend(unread);
    }

    if let (Some(reason), Some(outermost)) = (
        placement.unplaced_reason.take(),
        stack.frames.len().checked_sub(1),
    ) {
        spliced.note(DrivenFrames::Interpreted, reason)?;
        for driven in placement.unplaced {
            spliced.push_interpreted(driven, StackSegment::Unplaced, outermost);
        }
    }

    let spliced = spliced.expanded(expanded.trace)?;
    spliced.check_invariants(stack.frames.len());
    Ok(spliced)
}

fn driving_root<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    stack: &PhysicalStack,
    modules: &[UnwindModule<'_>],
    expanded: &Expanded,
    (driver, variable): (usize, &str),
) -> Option<(&'a RuntimeModule, VirtualAddress, TypeReference)> {
    let driver = StackFrameId::new(frame_u32(driver).ok()?);
    if let Ok(found) = driven_root(
        view, process, root, stack, modules, expanded, driver, variable,
    ) {
        return Some(found);
    }

    let pid = root.reader();
    crate::inspect::runtimes::runtimes(view, process)
        .iter()
        .find_map(|runtime| {
            let (future, ty) =
                crate::inspect::runtimes::with_runtime_stop(view, process, runtime, pid, |stop| {
                    runtime.model.async_futures().map_or(Ok(None), |futures| {
                        futures.running_future(stop, debug_thread_id(pid))
                    })
                })
                .ok()??;
            Some((view.module_of(ty)?, future, ty))
        })
}

/// Finds the address of the coroutine object currently being polled by a running
/// `poll` body by matching outer coroutine frames down the await chain.
pub fn polled_future<P: InspectionOps>(
    view: &TargetView<'_, P>,
    pid: nix::unistd::Pid,
    coroutine: TypeReference,
    at: Option<StackFrameId>,
) -> Option<VirtualAddress> {
    use crate::inspect::frames::{expand_backtrace, physical_stack};
    let process = view.process.as_ref()?;
    let root = StackRoot::of_thread(pid);
    let max_frames = crate::unwind::DEFAULT_MAX_FRAMES;
    let stack = physical_stack(view, process, &root, max_frames).ok()?;
    let modules = view.unwind_modules(process);
    let expanded =
        expand_backtrace(view, process, &root, &stack, max_frames, &modules, None).ok()?;
    let frames = &expanded.trace.frames;
    let runs = |frame: &StackFrame| {
        frame
            .function
            .as_ref()
            .filter(|_| frame.module == Some(process.loaded_module.id))
            .and_then(|function| function.coroutine)
    };

    let body = match at {
        Some(at) => frames
            .iter()
            .position(|frame| frame.id == at)
            .filter(|&body| frames.get(body).and_then(runs) == Some(coroutine.id))?,
        None => frames
            .iter()
            .zip(&expanded.origins)
            .enumerate()
            .find(|(_, (frame, _))| runs(frame) == Some(coroutine.id))
            .filter(|(_, (_, origin))| origin.activation == 0)
            .map(|(body, _)| body)?,
    };

    let runtimes = crate::inspect::runtimes::runtimes(view, process);
    let mut bodies = Vec::new();
    let mut known = None;
    let mut driver = None;
    for (index, frame) in frames.iter().enumerate().skip(body) {
        let inner = index.checked_sub(1).and_then(|inner| frames.get(inner));
        if let Some(variable) = polling_variable(&runtimes, frame, inner) {
            driver = Some((index, variable));
            break;
        }

        if let Some((function, ty)) = frame.function.as_ref().zip(runs(frame)) {
            bodies.push((function.id, frame.source.clone()));
            known = crate::inspect::async_frames::captured_future(
                view, process, &root, &stack, &modules, &expanded, frame.id, ty,
            );
            if known.is_some() {
                break;
            }
        }
    }

    let (module, object, ty) = known
        .or_else(|| driving_root(view, process, &root, &stack, &modules, &expanded, driver?))?;

    bodies.reverse();
    let lines: Vec<_> = bodies
        .iter()
        .take(bodies.len().saturating_sub(1))
        .map(|(_, source)| source.clone())
        .collect();
    let chain = crate::inspect::runtimes::with_module_stop(
        view,
        process,
        &module.loaded,
        root.reader(),
        |stop| {
            futures::walk_choosing(
                module.image.as_ref(),
                stop,
                object,
                ty,
                &mut |at, _, coroutine| {
                    lines.get(at).map_or(futures::StateChoice::Stored, |line| {
                        awaiting_at(coroutine, line.as_ref())
                    })
                },
            )
        },
    );

    let outermost_first: Vec<_> = bodies.iter().map(|(function, _)| *function).collect();
    polled_by(&outermost_first, &chain, |future, function| {
        module
            .image
            .coroutine_functions(future.ty.id)
            .iter()
            .any(|candidate| candidate.id() == function)
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "a stack's parts and the body frame"
)]
fn captured_future<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    stack: &PhysicalStack,
    modules: &[UnwindModule<'_>],
    expanded: &Expanded,
    frame: StackFrameId,
    coroutine: crate::TypeId,
) -> Option<(&'a RuntimeModule, VirtualAddress, TypeReference)> {
    let resolved =
        crate::inspect::frames::resolved_in(view, process, root, stack, modules, expanded, frame)
            .ok()?;
    let (module, address, selected) = crate::inspect::inspection::frame_scope(view, &resolved)?;
    let mut runtime =
        crate::inspect::inspection::frame_runtime(view, process, root, &resolved, module);
    let mut budget = InspectionBudget::new(crate::InspectionLimits::default());
    let future = module
        .variables
        .captured_future(address, selected, &mut runtime, &mut budget)?;
    let ty = TypeReference {
        image: module.loaded.image,
        id: coroutine,
    };
    Some((module, future, ty))
}

pub fn driven_futures<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    stack: &PhysicalStack,
    modules: &[UnwindModule<'_>],
    expanded: &Expanded,
) -> (Vec<(&'a RuntimeModule, DrivenFuture)>, Vec<Unread>) {
    let frames = &expanded.trace.frames;
    let runtimes = crate::inspect::runtimes::runtimes(view, process);
    let in_role = |frame: &StackFrame| {
        runtimes
            .iter()
            .filter(move |runtime| {
                Some(runtime.module.id) == frame.module && driver_role(runtime) == Some(frame.role)
            })
            .collect::<Vec<_>>()
    };
    let runs = |frame: &StackFrame| {
        frame
            .function
            .as_ref()
            .filter(|_| {
                frame.module == Some(process.loaded_module.id)
                    && frame.segment != StackSegment::Future
            })
            .and_then(|function| Some((function.id, function.coroutine?)))
    };

    let mut driven: Vec<(&RuntimeModule, DrivenFuture)> = Vec::new();
    let mut unread = Vec::new();
    for (index, frame) in frames.iter().enumerate() {
        let inner = index.checked_sub(1).and_then(|inner| frames.get(inner));
        let Some(variable) = in_role(frame).iter().find_map(|runtime| {
            match runtime.model.task_runtime()?.driven(frame, inner) {
                Some(Driven::Future { variable }) => Some(variable),
                _ => None,
            }
        }) else {
            continue;
        };

        let polls = |frame: &StackFrame| {
            in_role(frame).iter().any(|runtime| {
                runtime
                    .model
                    .async_futures()
                    .and_then(|futures| futures.polling(frame))
                    .is_some()
            })
        };
        let bodies = bodies(frames, index, polls, runs);

        let Ok(at_driver) = frame_u32(index).map(StackFrameId::new) else {
            continue;
        };
        let (module, object, ty) = match driven_root(
            view, process, root, stack, modules, expanded, at_driver, variable,
        ) {
            Ok(found) => found,
            Err(why) => {
                unread.push(why);
                continue;
            }
        };

        let chain = bodies_chain(
            view,
            process,
            root,
            stack,
            modules,
            expanded,
            (module, object, ty),
            &bodies,
        );
        let outermost = chain.frames.last().map_or(object, |future| future.object);
        if driven
            .iter()
            .any(|(_, future)| future.chain.last().map_or(future.object, |f| f.object) == outermost)
        {
            continue;
        }

        let Some(running) = running_beside(module, &chain, &bodies) else {
            unread.push(Unread::new(
                "the frames that poll it run other coroutines than it awaits".into(),
                Some(ty),
            ));
            continue;
        };

        driven.push((
            module,
            DrivenFuture {
                object,
                ty,
                chain: chain.frames,
                running,
            },
        ));
    }

    (driven, unread)
}

#[expect(clippy::too_many_arguments, reason = "a stack's parts and the future")]
fn bodies_chain<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    stack: &PhysicalStack,
    modules: &[UnwindModule<'_>],
    expanded: &Expanded,
    (module, object, ty): (&RuntimeModule, VirtualAddress, TypeReference),
    bodies: &[Body],
) -> futures::AwaitChain {
    let polled: Vec<_> = bodies
        .iter()
        .map(|body| {
            let inner = StackFrameId::new(frame_u32(body.frame.checked_sub(1)?).ok()?);
            Some(polled_self(
                view, process, root, stack, modules, expanded, inner,
            ))
        })
        .collect();

    crate::inspect::runtimes::with_module_stop(
        view,
        process,
        &module.loaded,
        root.reader(),
        |stop| {
            futures::walk_choosing(
                module.image.as_ref(),
                stop,
                object,
                ty,
                &mut |at, object, coroutine| {
                    let Some(body) = bodies.get(at) else {
                        return futures::StateChoice::Stored;
                    };
                    match (awaiting_at(coroutine, body.line.as_ref()), polled.get(at)) {
                        (futures::StateChoice::Unknown, Some(Some(Polled::At(polled)))) => {
                            awaiting(coroutine, |awaitee| {
                                matches!(awaitee.layout, RecordMemberLayout::ByteOffset(offset)
                                if object.checked_add(offset) == Some(*polled))
                            })
                        }
                        (futures::StateChoice::Unknown, Some(Some(Polled::Typed(Some(ty))))) => {
                            let image = module.image.as_ref();
                            futures::pinned_target(image, *ty).map_or(
                                futures::StateChoice::Unknown,
                                |polled| {
                                    awaiting(coroutine, |awaitee| {
                                        image.same_type(awaitee.type_ref, polled)
                                    })
                                },
                            )
                        }
                        (choice, _) => choice,
                    }
                },
            )
        },
    )
}

#[expect(clippy::too_many_arguments, reason = "a stack's parts and the frame")]
fn driven_chain<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    stack: &PhysicalStack,
    modules: &[UnwindModule<'_>],
    expanded: &Expanded,
    driver: StackFrameId,
    variable: &str,
) -> std::result::Result<(&'a RuntimeModule, futures::AwaitChain), Unread> {
    let (module, object, ty) = driven_root(
        view, process, root, stack, modules, expanded, driver, variable,
    )?;
    let chain = crate::inspect::runtimes::with_module_stop(
        view,
        process,
        &module.loaded,
        root.reader(),
        |stop| futures::walk(module.image.as_ref(), stop, object, ty),
    );
    Ok((module, chain))
}

#[expect(clippy::too_many_arguments, reason = "a stack's parts and the frame")]
fn driven_root<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    stack: &PhysicalStack,
    modules: &[UnwindModule<'_>],
    expanded: &Expanded,
    driver: StackFrameId,
    variable: &str,
) -> std::result::Result<(&'a RuntimeModule, VirtualAddress, TypeReference), Unread> {
    let unread = |why: &dyn std::fmt::Display| -> Arc<str> {
        format!("`{variable}`, which holds the future, {why}").into()
    };
    let (module, storage, ty, declared) = frame_variable(
        view, process, root, stack, modules, expanded, driver, variable,
    )?;

    let ValueStorage::Memory(object) = storage else {
        return Err(Unread::new(unread(&"is not in memory"), declared));
    };

    if !futures::pinned(module.image.as_ref(), ty) {
        return Err(Unread::new(
            unread(&"is not the pinned future here"),
            declared,
        ));
    }

    Ok((module, object, ty))
}

fn polled_self<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    stack: &PhysicalStack,
    modules: &[UnwindModule<'_>],
    expanded: &Expanded,
    frame: StackFrameId,
) -> Polled {
    let (module, storage, ty, _) =
        match frame_variable(view, process, root, stack, modules, expanded, frame, "self") {
            Ok(found) => found,
            Err(unread) => return Polled::Typed(unread.declared),
        };
    if !futures::pinned(module.image.as_ref(), ty) {
        return Polled::Typed(None);
    }

    polled_word(view, process, root, module, storage).map_or(Polled::Typed(Some(ty)), Polled::At)
}

fn polled_word<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    module: &RuntimeModule,
    storage: ValueStorage,
) -> Option<VirtualAddress> {
    let word = match storage {
        ValueStorage::Memory(at) => crate::inspect::runtimes::with_module_stop(
            view,
            process,
            &module.loaded,
            root.reader(),
            |stop| {
                let mut word = [0; 8];
                stop.read(at, &mut word).then_some(word)
            },
        )?,
        ValueStorage::Bytes {
            raw, start, end, ..
        } => raw.get(start..end)?.try_into().ok()?,
        _ => return None,
    };
    Some(VirtualAddress::new(u64::from_le_bytes(word)))
}

#[expect(clippy::too_many_arguments, reason = "a stack's parts and the frame")]
fn frame_variable<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    stack: &PhysicalStack,
    modules: &[UnwindModule<'_>],
    expanded: &Expanded,
    driver: StackFrameId,
    variable: &str,
) -> std::result::Result<
    (
        &'a RuntimeModule,
        ValueStorage,
        TypeReference,
        Option<TypeReference>,
    ),
    Unread,
> {
    let unread = |why: &dyn std::fmt::Display| -> Arc<str> {
        format!("`{variable}`, which holds the future, {why}").into()
    };

    let resolved =
        crate::inspect::frames::resolved_in(view, process, root, stack, modules, expanded, driver)
            .map_err(|error| Unread::new(unread(&format_args!("cannot be read: {error}")), None))?;
    let (module, address, selected) = crate::inspect::inspection::frame_scope(view, &resolved)
        .ok_or_else(|| {
            Unread::new(
                unread(&"is in no scope the debug information describes"),
                None,
            )
        })?;
    let key = module
        .variables
        .visible_object(address, selected, variable)
        .map_err(|error| Unread::new(unread(&format_args!("cannot be found: {error}")), None))?;
    let declared = module
        .variables
        .object_type(key)
        .ok()
        .map(|id| TypeReference {
            image: module.loaded.image,
            id,
        });

    let mut runtime =
        crate::inspect::inspection::frame_runtime(view, process, root, &resolved, module);
    let mut budget = InspectionBudget::new(crate::InspectionLimits::default());
    let located = match module
        .variables
        .locate(key, Some(address), &mut runtime, &mut budget)
    {
        Ok(Ok(located)) => located,
        Ok(Err(VariableState::Unavailable(reason))) => {
            return Err(Unread::new(
                unread(&format_args!("is unavailable: {reason}")),
                declared,
            ));
        }
        Ok(Err(_)) => return Err(Unread::new(unread(&"is unreadable"), declared)),
        Err(error) => {
            return Err(Unread::new(
                unread(&format_args!("cannot be read: {error}")),
                declared,
            ));
        }
    };

    let ty = TypeReference {
        image: module.loaded.image,
        id: located.ty,
    };
    Ok((module, located.storage, ty, declared))
}

pub fn async_variables<P: InspectionOps>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    root: &StackRoot,
    resolved: &ResolvedFrame,
    query: &VariableQuery,
    budget: &mut InspectionBudget,
) -> Result<Vec<Variable>> {
    let FrameScope::Suspended { ty, .. } = resolved.scope else {
        return Err(Error::VariableContextUnsupported);
    };

    let module = view.module_of(ty).ok_or(Error::AddressOutsideModule)?;
    let saved = saved_variables(view, resolved)?;
    let wanted = |variable: &SavedVariable<'_>| match query {
        VariableQuery::All => true,
        VariableQuery::Name(name) => **variable.name == **name,
        VariableQuery::Global(_) => false,
    };

    let process = view.process.as_ref().ok_or(Error::NotRunning)?;
    let mut runtime =
        crate::inspect::inspection::frame_runtime(view, process, root, resolved, module);
    let context = variable_context(stop_id, root.context, resolved.id, module, None);
    let mut variables = Vec::new();

    for variable in saved.iter().filter(|variable| wanted(variable)) {
        if budget.consume_variable_value().is_err() {
            break;
        }

        let located = Located {
            ty: variable.ty.id,
            storage: ValueStorage::Memory(variable.address),
        };

        let inspected = module
            .variables
            .materialize(&located, context, &mut runtime, budget)?;
        variables.push(Variable {
            kind: variable.kind,
            global: None,
            name: Arc::clone(variable.name),
            declaration: variable.member.declaration.clone(),
            type_info: inspected.type_info,
            unresolved_shape: None,
            unnamed: None,
            state: inspected.state,
        });
    }

    if let VariableQuery::Name(name) = query
        && variables.is_empty()
    {
        return Err(Error::VariableNotFound(name.clone()));
    }

    Ok(variables)
}

pub fn saved_variables<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    resolved: &ResolvedFrame,
) -> Result<Vec<SavedVariable<'a>>> {
    let FrameScope::Suspended { object, ty, state } = resolved.scope else {
        return Ok(Vec::new());
    };

    let module = view.module_of(ty).ok_or(Error::AddressOutsideModule)?;
    let Some(Ok(coroutine)) = module.image.coroutine(ty.id) else {
        return Ok(Vec::new());
    };

    let Some(state) = coroutine.state(state) else {
        return Ok(Vec::new());
    };

    Ok(saved(coroutine, state, object, ty))
}

fn suspended_module<'a, P: InspectionOps>(
    view: &TargetView<'a, P>,
    module: &LoadedModule,
    ty: TypeReference,
) -> Result<&'a RuntimeModule> {
    view.modules
        .get(&module.id)
        .filter(|found| found.loaded.image == ty.image)
        .ok_or(Error::StaleModuleImage)
}
