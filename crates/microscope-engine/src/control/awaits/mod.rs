//! Async-aware stepping that follows a Rust future across `.await` suspension
//! points, task rescheduling, inlined coroutine bodies, and future drops.

use std::collections::BTreeSet;

use crate::ThreadId as Pid;

use crate::protocol::{
    ExceptionDisposition, ExecutionId, ProcessId, ResumeScope, StepKind, StopId, StopReason,
};

use crate::runtime_model::TaskEntries;
use crate::runtime_model::futures::{self, AsyncFrameKind};
use crate::{
    CodeInstanceId, CodeInstanceKind, CoroutineStateKind, Error, ExecutionContext, FunctionId,
    InlineFrameLookup, Result, SourceLocation, StackFrameId, TypeReference, VirtualAddress,
};

use super::frames::{FrameScope, ResolvedFrame, StackRoot};
use super::{ActiveKind, Controller, StepOwner, StepStart};
use crate::PresentedFrame;
use crate::target::traits::LiveTraceOps;

mod follow;
pub(super) use follow::{
    Followed, dropped_step_reason, follow_poll_return, reach_resumed_future, waits,
};
use follow::{TWICE, UNKNOWN_RESUMPTION, drop_glue, task_entries};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AwaitStep {
    future: RunningFuture,

    inlined: Option<Inlined>,

    source: Option<SourceLocation>,

    /// The first line of the body, once the step has entered it from the top
    /// because where the future resumes is unknown. The code from there to the
    /// await has this line.
    entered: Option<SourceLocation>,

    waiting: BTreeSet<VirtualAddress>,

    drop_glue: BTreeSet<VirtualAddress>,

    inlined_drops: BTreeSet<VirtualAddress>,

    task_entries: Option<(crate::TaskId, TaskEntries)>,

    task_return: Option<TaskReturn>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TaskReturn {
    address: VirtualAddress,
    stack_pointer: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Inlined {
    poll: RunningFuture,

    own: bool,

    function: FunctionId,

    instances: BTreeSet<CodeInstanceId>,

    statements: BTreeSet<VirtualAddress>,
}

impl AwaitStep {
    pub(super) fn waits(&self) -> bool {
        !self.waiting.is_empty()
    }

    fn watched(&self) -> impl Iterator<Item = VirtualAddress> + '_ {
        let entries = self
            .task_entries
            .iter()
            .flat_map(|(_, entries)| entries.runs.iter().chain(&entries.frees).copied());
        self.waiting
            .iter()
            .copied()
            .chain(self.drop_glue.iter().copied())
            .chain(self.inlined_drops.iter().copied())
            .chain(entries)
            .chain(self.task_return.map(|task_return| task_return.address))
    }

    fn takes_up_task(&self, address: VirtualAddress) -> bool {
        self.task_return
            .is_some_and(|task_return| task_return.address == address)
            || self.task_entries.as_ref().is_some_and(|(_, entries)| {
                entries.runs.contains(&address) || entries.frees.contains(&address)
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RunningFuture {
    object: VirtualAddress,
    ty: TypeReference,
}

pub(super) fn await_step<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
    start: &StepStart,
) -> Option<AwaitStep> {
    if !matches!(kind, StepKind::OverSource | StepKind::Out)
        || !super::stepping::steps_in_main_module(ctrl, start)
    {
        return None;
    }

    let inline = start
        .code_instance
        .and_then(|instance| ctrl.modules.main.image.code_instance(instance))
        .is_some_and(|instance| matches!(instance.kind(), CodeInstanceKind::Inline { .. }));
    let (future, inlined) = if inline {
        inlined_body(ctrl, pid, start)?
    } else {
        (running_future(ctrl, pid, start.code_instance)?, None)
    };

    record!(
        "the step follows the future at {}{}",
        future.object,
        if inlined.is_some() {
            ", in an inlined body"
        } else {
            ""
        }
    );
    Some(AwaitStep {
        future,
        inlined,
        source: start.source.clone(),
        entered: None,
        waiting: BTreeSet::new(),
        drop_glue: BTreeSet::new(),
        inlined_drops: BTreeSet::new(),
        task_entries: None,
        task_return: None,
    })
}
fn inlined_body<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    start: &StepStart,
) -> Option<(RunningFuture, Option<Inlined>)> {
    let instance = start.code_instance?;
    let info = ctrl.modules.main.image.code_instance(instance)?;
    let function = info.function();
    if !matches!(info.kind(), CodeInstanceKind::Inline { .. })
        || ctrl
            .modules
            .main
            .image
            .function(function)?
            .coroutine()
            .is_none()
    {
        return None;
    }

    let own = running_future(ctrl, pid, Some(instance));
    let poll = running_future(ctrl, pid, None).or(own)?;
    let future = own.unwrap_or(poll);
    let registers = ctrl.ptrace.registers(pid).ok()?;
    let location = super::stepping::image_location(ctrl, registers.program_counter())?;
    let InlineFrameLookup::Unique(chain) = &location.inline_frames else {
        return None;
    };

    let depth = chain.instances.iter().position(|id| *id == instance)?;

    let mut statements = body_statements(ctrl, instance).ok()?;
    let awaiters = chain
        .instances
        .iter()
        .take(depth)
        .copied()
        .chain(location.physical_instance)
        .filter(|outer| {
            ctrl.modules
                .main
                .image
                .code_instance(*outer)
                .and_then(|outer| ctrl.modules.main.image.function(outer.function()))
                .is_some_and(|function| function.coroutine().is_some())
        })
        .collect::<Vec<_>>();

    for outer in awaiters {
        let line =
            super::frames::source_for_code_instance(&ctrl.modules.main.image, &location, outer)?;
        statements.extend(super::stepping::other_lines(ctrl, outer, &line).ok()?);
    }

    Some((
        future,
        Some(Inlined {
            poll,
            own: own.is_some(),
            function,
            instances: BTreeSet::from([instance]),
            statements: without_resume_code(ctrl, statements),
        }),
    ))
}
pub(super) fn left_inlined_body_pending<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    start: &StepStart,
    address: VirtualAddress,
) -> bool {
    let Some((awaiting, inlined)) = start
        .awaiting
        .as_ref()
        .and_then(|awaiting| Some((awaiting, awaiting.inlined.as_ref()?)))
    else {
        return false;
    };
    !inlined.statements.contains(&address)
        && (!inlined.own
            || !matches!(
                future_state(ctrl, pid, awaiting.future),
                Some((_, CoroutineStateKind::Returned))
            ))
}
pub(super) fn body_statements<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    instance: CodeInstanceId,
) -> Result<BTreeSet<VirtualAddress>> {
    let header = ctrl
        .modules
        .main
        .image
        .code_instance(instance)
        .and_then(|instance| ctrl.modules.main.image.function(instance.function()))
        .and_then(crate::image::functions::Function::declaration);
    super::stepping::statements_of(ctrl, instance, header.as_ref())
}
pub(super) fn without_resume_code<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    statements: BTreeSet<VirtualAddress>,
) -> BTreeSet<VirtualAddress> {
    let Some(inferior) = ctrl.session.inferior() else {
        return statements;
    };

    statements
        .into_iter()
        .filter(|address| {
            inferior
                .loaded_module
                .image_address(*address)
                .is_ok_and(|address| !ctrl.modules.main.image.is_resume_code(address))
        })
        .collect()
}
fn awaits_twice<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    future: RunningFuture,
    function: FunctionId,
) -> bool {
    let Some(inferior) = ctrl.session.inferior() else {
        return false;
    };

    let Some(module) = ctrl.target_view().module_of(future.ty) else {
        return false;
    };

    let chain = crate::inspect::runtimes::with_module_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &module.loaded,
        pid,
        |stop| futures::walk(module.image.as_ref(), stop, future.object, future.ty),
    );
    chain
        .frames
        .iter()
        .filter(|frame| matches!(frame.kind, AsyncFrameKind::Coroutine { .. }))
        .filter(|frame| {
            module
                .image
                .coroutine_functions(frame.ty.id)
                .iter()
                .any(|candidate| candidate.id() == function)
        })
        .count()
        > 1
}
pub(super) fn step_suspended<P: LiveTraceOps>(
    ctrl: &mut Controller<P>,
    (process_id, stop_id): (ProcessId, StopId),
    task: crate::TaskId,
    frame: StackFrameId,
    kind: StepKind,
    scope: ResumeScope,
    exception: ExceptionDisposition,
) -> Result<ExecutionId> {
    let parked = || Error::TaskParked(task);
    if !matches!(
        kind,
        StepKind::IntoSource | StepKind::OverSource | StepKind::Out
    ) || matches!(scope, ResumeScope::Thread(_))
    {
        return Err(parked());
    }

    let inferior = ctrl.session.inferior().ok_or(Error::NotRunning)?;
    let root = crate::inspect::runtimes::stack_root(
        &ctrl.target_view(),
        stop_id,
        ExecutionContext::Task(task),
    )?;
    let super::frames::RootOrigin::Suspended { reader, .. } = root.origin else {
        return Err(parked());
    };

    let stack = crate::inspect::async_frames::async_stack(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &root,
    )?
    .ok_or_else(parked)?;
    let level = frame.get() as usize;
    let (selected, selected_future) = stack
        .futures
        .iter()
        .enumerate()
        .skip(level)
        .find(|(_, future)| matches!(future.kind, AsyncFrameKind::Coroutine { .. }))
        .ok_or_else(|| {
            Error::FrameStepUnsupported("the task's frames hold no async function".into())
        })?;
    if selected_future.ty.image != inferior.loaded_module.image {
        return Err(Error::FrameStepUnsupported(
            "the async function is in a library, whose awaits steps do not follow".into(),
        ));
    }

    let own = named_by_body(ctrl, selected_future);
    let source = stack
        .frames
        .get(selected)
        .ok_or_else(|| Error::internal("an async stack has a frame for each future"))?
        .source
        .clone();

    let inline = suspended_inline_body(ctrl, &stack, selected);
    let (future, inlined, waiting) = match (resume_point(ctrl, reader, own), inline) {
        (Some(resumes), Ok((future, inlined, mut statements))) => {
            statements.insert(resumes);
            (future, inlined, statements)
        }
        (Some(resumes), Err(_)) => (own, None, BTreeSet::from([resumes])),
        (None, inline) => inline?,
    };

    let (drop_glue, inlined_drops) = drop_glue(ctrl, future.ty);
    let task_entries = task_entries(ctrl, reader, task);
    record!(
        "a step of task {task} waits for the future at {} at {waiting:?}",
        future.object
    );
    let requested = kind;
    let kind = match kind {
        StepKind::IntoSource => StepKind::OverSource,
        kind => kind,
    };

    let awaiting = AwaitStep {
        future,
        inlined,
        source,
        entered: None,
        waiting,
        drop_glue,
        inlined_drops,
        task_entries,
        task_return: None,
    };

    let start = StepStart {
        plan_addresses: awaiting.watched().collect(),
        awaiting: Some(awaiting),
        ..StepStart::default()
    };

    super::run_control::begin_execution(
        ctrl,
        process_id,
        stop_id,
        scope,
        ActiveKind::Step {
            owner: StepOwner {
                thread: reader,
                task: Some(task),
            },
            kind,
            requested,
            start: Box::new(start),
            progress_owed: false,
        },
        exception,
    )
}
fn named_by_body<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    future: &futures::AsyncFrame,
) -> RunningFuture {
    let ty = ctrl
        .modules
        .main
        .image
        .coroutine_functions(future.ty.id)
        .first()
        .and_then(|function| function.coroutine())
        .map_or(future.ty, |id| TypeReference {
            image: future.ty.image,
            id,
        });
    RunningFuture {
        object: future.object,
        ty,
    }
}
fn suspended_inline_body<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    stack: &super::async_frames::AsyncStack,
    selected: usize,
) -> Result<(RunningFuture, Option<Inlined>, BTreeSet<VirtualAddress>)> {
    let unknown = || {
        Error::FrameStepUnsupported(
            "the async function waits at no await whose resumption is known".into(),
        )
    };

    let functions_of = |future: &futures::AsyncFrame| {
        ctrl.modules
            .main
            .image
            .coroutine_functions(future.ty.id)
            .iter()
            .map(|function| function.id())
            .collect::<Vec<_>>()
    };

    let out_of_line = |functions: &[FunctionId]| {
        functions
            .iter()
            .flat_map(|function| ctrl.modules.main.image.instances_for_function(*function))
            .filter(|instance| matches!(instance.kind(), CodeInstanceKind::OutOfLine))
            .collect::<Vec<_>>()
    };

    let selected_future = stack
        .futures
        .get(selected)
        .ok_or_else(|| Error::internal("a selected async frame has a future"))?;
    let (running, running_future, physical) = stack
        .futures
        .iter()
        .enumerate()
        .skip(selected + 1)
        .filter(|(_, future)| matches!(future.kind, AsyncFrameKind::Coroutine { .. }))
        .map(|(index, future)| (index, future, out_of_line(&functions_of(future))))
        .find(|(_, _, physical)| !physical.is_empty())
        .ok_or_else(unknown)?;
    let inlined_in = |functions: &[FunctionId]| {
        functions
            .iter()
            .flat_map(|function| ctrl.modules.main.image.instances_for_function(*function))
            .filter(|instance| {
                matches!(instance.kind(), CodeInstanceKind::Inline { .. })
                    && instance.ranges().next().is_some_and(|range| {
                        physical
                            .iter()
                            .any(|physical| physical.contains(range.start))
                    })
            })
            .map(crate::image::functions::CodeInstance::id)
            .collect::<BTreeSet<_>>()
    };

    let selected_functions = functions_of(selected_future);
    let function = *selected_functions.first().ok_or_else(unknown)?;
    let instances = inlined_in(&selected_functions);
    let mut statements = BTreeSet::new();

    for instance in &instances {
        statements.extend(body_statements(ctrl, *instance)?);
    }

    if stack.frames.len() <= running {
        return Err(Error::internal(
            "an async stack has a frame for each future",
        ));
    }

    let outward = stack
        .frames
        .iter()
        .zip(&stack.futures)
        .enumerate()
        .take(running + 1)
        .skip(selected + 1);
    for (index, (frame, future)) in outward {
        let Some(line) = &frame.source else {
            continue;
        };

        let outers = if index == running {
            physical.iter().map(|instance| instance.id()).collect()
        } else {
            inlined_in(&functions_of(future))
        };

        for instance in outers {
            statements.extend(super::stepping::other_lines(ctrl, instance, line)?);
        }
    }

    let statements = without_resume_code(ctrl, statements);
    if instances.is_empty() || statements.is_empty() {
        return Err(unknown());
    }

    Ok((
        named_by_body(ctrl, selected_future),
        Some(Inlined {
            poll: named_by_body(ctrl, running_future),
            own: true,
            function,
            instances,
            statements: statements.clone(),
        }),
        statements,
    ))
}
fn running_future<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    selected: Option<CodeInstanceId>,
) -> Option<RunningFuture> {
    let inferior = ctrl.session.inferior()?;
    let module = ctrl.modules.loaded.get(&inferior.loaded_module.id)?;
    let root = StackRoot::of_thread(pid);
    let stack = crate::inspect::frames::physical_stack(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &root,
        1,
    )
    .ok()?;
    let innermost = stack.frames.first()?;
    let address = inferior
        .loaded_module
        .image_address(innermost.context.instruction)
        .ok()?;
    let physical = ctrl.modules.main.image.locate(address).physical_instance?;
    let instance = selected.unwrap_or(physical);
    let coroutine = ctrl
        .modules
        .main
        .image
        .code_instance(instance)
        .and_then(|instance| ctrl.modules.main.image.function(instance.function()))?
        .coroutine()?;
    let code = Some((inferior.loaded_module.id, address));
    let modules = ctrl
        .target_view()
        .unwind_modules(&ctrl.process_view(inferior));
    let resolved = ResolvedFrame {
        id: crate::StackFrameId::new(0),
        presented: PresentedFrame::Physical,
        frame: None,
        code,
        scope: FrameScope::Function,
        registers: stack.registers(0)?,
        cfa: crate::inspect::frames::frame_cfa(
            &ctrl.target_view(),
            pid,
            &modules,
            code,
            &innermost.registers,
        ),
        activation: 0,
        below_stack_pointer: crate::inspect::frames::below_stack_pointer(
            &ctrl.target_view(),
            &ctrl.process_view(inferior),
            &root,
            innermost,
        ),
    };

    let coroutine_type = TypeReference {
        image: module.loaded.image,
        id: coroutine,
    };
    let selected = (instance != physical).then_some(instance);
    let mut runtime = crate::inspect::inspection::frame_runtime(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &root,
        &resolved,
        module,
    );
    let mut budget = crate::inspection::InspectionBudget::new(crate::InspectionLimits::default());
    let Ok(key) = module
        .variables
        .visible_object(address, selected, "$future")
    else {
        return module
            .variables
            .captured_future(address, selected, &mut runtime, &mut budget)
            .or_else(|| {
                crate::inspect::async_frames::polled_future(
                    &ctrl.target_view(),
                    pid,
                    coroutine_type,
                    None,
                )
            })
            .map(|object| RunningFuture {
                object,
                ty: coroutine_type,
            });
    };
    let located = module
        .variables
        .locate(key, Some(address), &mut runtime, &mut budget)
        .ok()?
        .ok()?;
    let crate::model::ValueStorage::Memory(object) = located.storage else {
        return None;
    };

    (located.ty == coroutine).then_some(RunningFuture {
        object,
        ty: TypeReference {
            image: module.loaded.image,
            id: coroutine,
        },
    })
}
fn future_state<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    future: RunningFuture,
) -> Option<(u64, CoroutineStateKind)> {
    let inferior = ctrl.session.inferior()?;
    let module = ctrl.target_view().module_of(future.ty)?;

    let chain = crate::inspect::runtimes::with_module_stop(
        &ctrl.target_view(),
        &ctrl.process_view(inferior),
        &module.loaded,
        pid,
        |stop| futures::walk(module.image.as_ref(), stop, future.object, future.ty),
    );
    match chain.frames.last()?.kind {
        AsyncFrameKind::Coroutine { state, kind, .. } => Some((state, kind)),
        AsyncFrameKind::Leaf => None,
    }
}
fn resume_point<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    future: RunningFuture,
) -> Option<VirtualAddress> {
    let (state, CoroutineStateKind::Suspended { .. }) = future_state(ctrl, pid, future)? else {
        return None;
    };

    let module = ctrl.target_view().module_of(future.ty)?;
    let functions = module.image.coroutine_functions(future.ty.id);
    let address = super::async_frames::resume_address(&module.image, &functions, state)?;
    module.loaded.virtual_address(address).ok()
}
/// The entry of the future's body after its prologue, and the line there.
fn body_entry<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    future: RunningFuture,
) -> Option<(VirtualAddress, SourceLocation)> {
    let module = ctrl.target_view().module_of(future.ty)?;
    let functions = module.image.coroutine_functions(future.ty.id);
    let mut entries = functions
        .iter()
        .flat_map(|function| function.instances())
        .filter(|instance| instance.is_out_of_line())
        .flat_map(crate::image::functions::CodeInstance::recommended_entries);
    let entry = entries.next()?.address;
    if entries.next().is_some() {
        return None;
    }

    let source = module.image.locate(entry).source?;
    Some((module.loaded.virtual_address(entry).ok()?, source))
}
fn line_at_entry<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    future: RunningFuture,
    address: VirtualAddress,
) -> Option<SourceLocation> {
    let (entry, source) = body_entry(ctrl, future)?;
    (entry == address).then_some(source)
}
pub(super) fn is_on_the_way_in(start: &StepStart, source: Option<&SourceLocation>) -> bool {
    start
        .awaiting
        .as_ref()
        .and_then(|awaiting| awaiting.entered.as_ref())
        .is_some_and(|entered| !super::frames::source_line_changed(Some(entered), source))
}
fn waits_at<P: LiveTraceOps>(
    ctrl: &Controller<P>,
    pid: Pid,
    kind: StepKind,
    awaiting: &AwaitStep,
) -> std::result::Result<BTreeSet<VirtualAddress>, StopReason> {
    let future = awaiting.future;
    let incomplete = |description: &str| StopReason::StepIncomplete {
        kind,
        description: description.into(),
    };

    let state = future_state(ctrl, pid, future).map(|(_, state)| state);
    match (state, &awaiting.inlined) {
        (Some(CoroutineStateKind::Returned), _) => Ok(BTreeSet::new()),
        (Some(CoroutineStateKind::Suspended { .. }), None) => resume_point(ctrl, pid, future)
            .or_else(|| Some(body_entry(ctrl, future)?.0))
            .map(|resumes| BTreeSet::from([resumes]))
            .ok_or_else(|| incomplete(UNKNOWN_RESUMPTION)),
        (Some(CoroutineStateKind::Suspended { .. }), Some(inlined)) => {
            if !inlined.own && awaits_twice(ctrl, pid, future, inlined.function) {
                return Err(incomplete(TWICE));
            }

            Ok(inlined.statements.clone())
        }
        (Some(CoroutineStateKind::Unresumed), _) => Err(incomplete(
            "the future the step follows is unresumed after its poll returned",
        )),
        (Some(CoroutineStateKind::Panicked), _) => {
            Err(incomplete("the future the step follows panicked"))
        }
        (None, _) => Err(incomplete(
            "the state of the future the step follows is unreadable",
        )),
    }
}
