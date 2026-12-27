use crate::inspect::{ProcessView, TargetView};
use std::collections::BTreeMap;
use std::sync::Arc;

use super::evaluation::StopMachine;
use super::frames::{FrameRegisters, FrameScope, ResolvedFrame, RootOrigin, StackRoot};
use super::runtimes::BoundRuntime;
use crate::control::debug_thread_id;
use crate::target::traits::TargetRead;

use crate::eval::types::UNIDENTIFIED;
use crate::inspection::InspectionBudget;
use crate::model::FrameMetadata;
use crate::model::{ValueStorage, ViewChildren};
use crate::protocol::PresentedFrame;
use crate::runtime_model::{
    ArrayElement, Driven, InterpretedArray, InterpretedChild, InterpretedFrame, InterpretedHandle,
    InterpretedKind, InterpretedNumber, InterpretedSlot, InterpretedStacks, InterpretedValue,
    Partial, interpreted_identity,
};
use crate::{
    AddressValue, Backtrace, BaseType, BaseTypeEncoding, CallFrameUnavailableReason,
    DereferenceState, Error, ExecutionContext, FloatValue, FrameKind, LoadedModule, MapKey,
    NumberKind, Presentation, PresentedCount, PresentedShape, RecordedFrame, Result, RuntimeId,
    ScalarValue, SourceLanguage, StackFrame, StackFrameId, StackSegment, StopId, TypeInfo,
    TypeKind, UnwindTermination, ValueChild, ValueChildPage, ValueChildQuery,
    ValueChildRelationship, ValueChildren, ValueChildrenReference, Variable, VariableQuery,
    VariableState, VariableUnavailableReason, VariableValue, VariableValueSource, ViewName,
    ViewProblem, VirtualAddress,
};

#[derive(Debug, Clone)]
pub struct Placed {
    pub runtime: RuntimeId,
    pub frame: InterpretedFrame,
}

/// Matches interpreted call-stack segments to the native interpreter-loop
/// activations that drive them, falling back to `unplaced` when counts disagree.
#[derive(Debug, Default)]
pub struct Placement {
    pub placed: BTreeMap<usize, Vec<Placed>>,

    pub notes: BTreeMap<usize, Arc<str>>,

    pub unplaced: Vec<Placed>,
    pub unplaced_reason: Option<Arc<str>>,
}

impl Placement {
    pub fn is_empty(&self) -> bool {
        self.placed.is_empty() && self.notes.is_empty() && self.unplaced.is_empty()
    }

    pub fn merge(&mut self, other: Self) {
        self.placed.extend(other.placed);
        self.notes.extend(other.notes);
        self.unplaced.extend(other.unplaced);
        self.unplaced_reason = match (self.unplaced_reason.take(), other.unplaced_reason) {
            (Some(first), Some(second)) => Some(format!("{first}; {second}").into()),
            (first, second) => first.or(second),
        };
    }
}

pub type InterpretedCache =
    std::cell::RefCell<BTreeMap<RuntimeId, Option<Arc<Partial<InterpretedStacks>>>>>;

fn interpreted<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    runtime: &BoundRuntime,
    root: &StackRoot,
) -> Option<Arc<Partial<InterpretedStacks>>> {
    let stop = process.stop;
    if let Some(found) =
        stop.and_then(|stop| stop.caches.interpreted.borrow().get(&runtime.id).cloned())
    {
        return found;
    }

    let found = crate::inspect::runtimes::with_runtime_stop(
        view,
        process,
        runtime,
        root.reader(),
        |stop| runtime.model.interpreted_runtime()?.interpreted(stop),
    )
    .map(Arc::new);
    if let Some(stop) = stop {
        stop.caches
            .interpreted
            .borrow_mut()
            .insert(runtime.id, found.clone());
    }

    found
}

pub fn interprets_on<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
) -> bool {
    let Some(thread) = root.thread().map(debug_thread_id) else {
        return false;
    };

    crate::inspect::runtimes::runtimes(view, process)
        .iter()
        .any(|runtime| {
            interpreted(view, process, runtime, root)
                .is_some_and(|stacks| stacks.value.threads.iter().any(|on| on.thread == thread))
        })
}

pub fn placement<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    runtimes: &[BoundRuntime],
    drivers: &[(usize, Driven, usize)],
) -> Placement {
    let mut placement = Placement::default();
    for (index, runtime) in runtimes.iter().enumerate() {
        let activations: Vec<usize> = drivers
            .iter()
            .filter(|(_, driven, by)| *driven == Driven::Interpreted && *by == index)
            .map(|(frame, _, _)| *frame)
            .collect();
        placement.merge(place_interpreted(
            view,
            process,
            root,
            runtime,
            &activations,
        ));
    }

    placement
}

fn place_interpreted<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    runtime: &BoundRuntime,
    activations: &[usize],
) -> Placement {
    let mut placement = Placement::default();
    let Some(thread) = root.thread().map(debug_thread_id) else {
        return placement;
    };

    let Some(stacks) = interpreted(view, process, runtime, root) else {
        return placement;
    };

    let placed = |frames: &[InterpretedFrame]| -> Vec<Placed> {
        frames
            .iter()
            .map(|frame| Placed {
                runtime: runtime.id,
                frame: frame.clone(),
            })
            .collect()
    };

    let threads: Vec<_> = stacks
        .value
        .threads
        .iter()
        .filter(|interpreted| interpreted.thread == thread)
        .collect();
    let gaps = || {
        stacks
            .gaps
            .iter()
            .map(AsRef::as_ref)
            .collect::<Vec<&str>>()
            .join("; ")
    };

    let [interpreted] = threads.as_slice() else {
        if threads.is_empty() {
            if let (Some(&innermost), false) = (activations.first(), stacks.gaps.is_empty()) {
                placement.notes.insert(innermost, gaps().into());
            }
        } else {
            placement.unplaced = threads
                .iter()
                .flat_map(|interpreted| placed(stacks.value.frames_of(interpreted)))
                .collect();
            placement.unplaced_reason = Some(
                format!(
                    "the thread runs frames in {} interpreters' states, whose order is unknown",
                    threads.len()
                )
                .into(),
            );
        }

        return placement;
    };

    let frames = stacks.value.frames_of(interpreted);
    let segments: Vec<&[InterpretedFrame]> =
        frames.split_inclusive(|frame| frame.outermost).collect();

    if segments.len() != activations.len() {
        placement.unplaced = placed(frames);
        placement.unplaced_reason = Some(
            format!(
                "the thread runs {} of them, and {} activations of the interpreter's loop",
                plural(segments.len(), "segment"),
                activations.len()
            )
            .into(),
        );
        return placement;
    }

    for (&activation, segment) in activations.iter().zip(&segments) {
        if let Some(problem) = segment.iter().find_map(|frame| frame.problem.clone()) {
            placement.notes.insert(activation, problem);
        }

        placement.placed.insert(activation, placed(segment));
    }

    if let (Some(&outermost), Some(end)) = (activations.last(), &interpreted.end) {
        placement
            .notes
            .entry(outermost)
            .or_insert_with(|| Arc::clone(end));
    }

    placement
}

pub fn interpreted_frame(frame: &InterpretedFrame, segment: StackSegment) -> StackFrame {
    let mut built = StackFrame::from_parts(
        0,
        FrameKind::Interpreted { frame: frame.frame },
        None,
        None,
        FrameMetadata {
            code_instance: None,
            function: None,
            source: None,
            symbol: None,
            role: frame.role,
        },
    );
    built.segment = segment;
    built.recorded = frame.function.clone().map(|function| RecordedFrame {
        function,
        language: frame.language,
        place: frame.place.clone(),
        first_line: frame.first_line,
        declared_in: None,
        generated: None,
        problem: None,
    });

    built
}

pub fn task_backtrace(root: &StackRoot) -> Result<Option<Backtrace>> {
    let RootOrigin::Interpreted { frames, end, .. } = &root.origin else {
        return Ok(None);
    };

    let frames = (0..frames.len())
        .zip(frames.iter())
        .map(|(level, frame)| task_frame(level, frame))
        .collect::<Result<Vec<_>>>()?;
    let termination = end.clone().map_or(UnwindTermination::Complete, |reason| {
        UnwindTermination::BrokenAwaitChain { reason }
    });

    Ok(Some(Backtrace {
        context: root.context,
        frames: frames.into(),
        termination,
        unfollowed: Arc::from([]),
    }))
}

pub fn resolve_task_frame(root: &StackRoot, id: StackFrameId) -> Result<Option<ResolvedFrame>> {
    let RootOrigin::Interpreted {
        runtime, frames, ..
    } = &root.origin
    else {
        return Ok(None);
    };

    let level = id.get() as usize;
    let Some(frame) = frames.get(level) else {
        return Err(Error::FrameNotFound {
            frame: id,
            frames: frame_level(frames.len())?,
        });
    };

    let placed = Placed {
        runtime: *runtime,
        frame: frame.clone(),
    };

    Ok(Some(resolved(
        id,
        task_frame(level, frame)?,
        level,
        &placed,
    )))
}

fn task_frame(level: usize, frame: &InterpretedFrame) -> Result<StackFrame> {
    let level = frame_level(level)?;
    let mut built = interpreted_frame(frame, StackSegment::Task);
    built.level = level;
    built.id = StackFrameId::new(level);
    Ok(built)
}

fn frame_level(level: usize) -> Result<u32> {
    u32::try_from(level).map_err(|_| Error::internal("a stack has more frames than u32 levels"))
}

pub fn resolved(
    id: StackFrameId,
    frame: StackFrame,
    activation: usize,
    placed: &Placed,
) -> ResolvedFrame {
    ResolvedFrame {
        id,
        presented: PresentedFrame::Physical,
        frame: Some(frame),
        code: None,
        scope: FrameScope::Interpreted {
            runtime: placed.runtime,
            frame: crate::runtime_model::InterpretedFrameRef {
                address: placed.frame.frame,
                live_registers: true,
            },
        },
        registers: FrameRegisters::Discarded,
        cfa: Err(VariableUnavailableReason::CallFrameUnavailable(
            CallFrameUnavailableReason::Interpreted,
        )
        .into()),
        activation,
        below_stack_pointer: None,
    }
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("{count} {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

#[derive(Debug)]
pub struct InterpretedChildren {
    runtime: RuntimeId,
    object: InterpretedHandle,

    part: Arc<[u64]>,
    pub array: Option<Arc<InterpretedArray>>,
}

struct Origin {
    stop: StopId,
    context: ExecutionContext,
    frame: StackFrameId,
    runtime: RuntimeId,
    module: LoadedModule,

    language: SourceLanguage,
}

pub fn bound_runtime<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    id: RuntimeId,
) -> Result<BoundRuntime> {
    crate::inspect::runtimes::runtimes(view, process)
        .into_iter()
        .find(|runtime| runtime.id == id)
        .ok_or_else(|| {
            Error::VariableRuntime(format!("runtime {id} is not bound to the process").into())
        })
}

#[allow(
    clippy::too_many_arguments,
    reason = "the stop, the frame, and what the runtime names it"
)]
pub fn interpreted_variables<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    stop: StopId,
    root: &StackRoot,
    resolved: StackFrameId,
    (runtime, frame): (RuntimeId, crate::runtime_model::InterpretedFrameRef),
    query: &VariableQuery,
    budget: &mut InspectionBudget,
) -> Result<Vec<Variable>> {
    let bound = bound_runtime(view, process, runtime)?;
    let locals = crate::inspect::runtimes::with_runtime_stop(
        view,
        process,
        &bound,
        root.reader(),
        |runtime_stop| {
            let interp = bound
                .model
                .interpreted_runtime()
                .ok_or_else(|| Arc::<str>::from("the runtime interprets no frames"))?;
            if matches!(query, VariableQuery::InterpretedGlobals) {
                interp.interpreted_globals(runtime_stop, frame, budget)
            } else {
                interp.interpreted_locals(runtime_stop, frame, budget)
            }
        },
    )
    .map_err(Error::VariableRuntime)?;
    let frame = crate::inspect::frames::resolve_frame(view, process, root, resolved)?;
    let scope = crate::inspect::evaluation::frame_for(view, process, stop, root, &frame);
    let mut machine = StopMachine::new(&scope, budget, true);
    let mut variables = Vec::new();

    for local in locals {
        if let VariableQuery::Name(name) = query
            && *local.name != **name
        {
            continue;
        }

        if machine.budget.exhaustion().is_none() && machine.budget.consume_variable_value().is_err()
        {
            break;
        }

        let (type_info, state) = machine.interpreted_state(&bound, local.slot)?;
        variables.push(Variable {
            kind: local.kind,
            unnamed: local.unnamed,
            global: None,
            name: local.name,
            declaration: None,
            type_info,
            unresolved_shape: None,
            state,
        });
    }

    if let VariableQuery::Name(name) = query
        && variables.is_empty()
    {
        return Err(Error::VariableNotFound(name.clone()));
    }

    Ok(variables)
}

#[expect(
    clippy::too_many_arguments,
    reason = "materializing an interpreted return value needs the stop, root, frame, runtime, handle, and budget"
)]
pub fn interpreted_returned_variable<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    stop: StopId,
    root: &StackRoot,
    resolved: StackFrameId,
    runtime: RuntimeId,
    function: Arc<str>,
    object: InterpretedHandle,
    budget: &mut InspectionBudget,
) -> Result<Option<Variable>> {
    let bound = bound_runtime(view, process, runtime)?;
    let slot = crate::inspect::runtimes::with_runtime_stop(
        view,
        process,
        &bound,
        root.reader(),
        |runtime_stop| {
            bound
                .model
                .interpreted_runtime()
                .map(|interpreted| interpreted.interpreted_value(runtime_stop, object, budget))
        },
    );
    let Some(slot) = slot else {
        return Ok(None);
    };
    let frame = crate::inspect::frames::resolve_frame(view, process, root, resolved)?;
    let scope = crate::inspect::evaluation::frame_for(view, process, stop, root, &frame);
    let mut machine = StopMachine::new(&scope, budget, true);
    let (type_info, state) = machine.interpreted_state(&bound, slot)?;
    Ok(Some(Variable {
        kind: crate::VariableKind::Returned,
        unnamed: None,
        global: None,
        name: function,
        declaration: None,
        type_info,
        unresolved_shape: None,
        state,
    }))
}

pub fn interpreted_children<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    root: &StackRoot,
    reference: &ValueChildrenReference,
    children: &InterpretedChildren,
    query: &ValueChildQuery,
    budget: &mut InspectionBudget,
) -> Result<ValueChildPage> {
    let bound = bound_runtime(view, process, children.runtime)?;
    let end = query
        .offset
        .saturating_add(u64::from(query.limit))
        .min(reference.total);
    let start = query.offset.min(end);
    let read = crate::inspect::runtimes::with_runtime_stop(
        view,
        process,
        &bound,
        root.reader(),
        |runtime_stop| {
            bound
                .model
                .interpreted_runtime()
                .ok_or_else(|| Arc::<str>::from("the runtime interprets no objects"))?
                .interpreted_children(
                    runtime_stop,
                    (children.object, &children.part),
                    start..end,
                    budget,
                )
        },
    )
    .map_err(Error::VariableRuntime)?;

    let frame = crate::inspect::frames::resolve_frame(view, process, root, reference.frame)?;
    let scope =
        crate::inspect::evaluation::frame_for(view, process, reference.stop_id, root, &frame);
    let mut machine = StopMachine::new(&scope, budget, true);
    let mut page = Vec::new();

    for (index, child) in (start..).zip(read) {
        if machine.budget.exhaustion().is_none() && machine.budget.consume_value_nodes(1).is_err() {
            break;
        }

        page.push(match child {
            InterpretedChild::Element(slot) => {
                let (type_info, state) = machine.interpreted_state(&bound, slot)?;
                ValueChild {
                    relationship: ValueChildRelationship::Element { index },
                    type_info: type_info.unwrap_or_else(untyped),
                    state,
                }
            }
            InterpretedChild::Attribute { name, value } => {
                let (type_info, state) = machine.interpreted_state(&bound, value)?;
                ValueChild {
                    relationship: ValueChildRelationship::Field { name },
                    type_info: type_info.unwrap_or_else(untyped),
                    state,
                }
            }
            InterpretedChild::Entry { key, value } => {
                let (key_type, key_state) = machine.interpreted_state(&bound, key)?;
                let (type_info, state) = machine.interpreted_state(&bound, value)?;
                ValueChild {
                    relationship: ValueChildRelationship::Entry {
                        index,
                        key: Arc::new(MapKey {
                            type_info: key_type.unwrap_or_else(untyped),
                            state: key_state,
                        }),
                    },
                    type_info: type_info.unwrap_or_else(untyped),
                    state,
                }
            }
        });
    }

    Ok(ValueChildPage {
        stop_id: reference.stop_id,
        offset: start,
        total: reference.total,
        children: page.into(),
        completion: machine.budget.completion(),
        usage: machine.budget.usage(),
    })
}

#[must_use]
pub fn interpreted_array_info(
    reference: &ValueChildrenReference,
) -> Option<(Arc<[u64]>, Arc<str>)> {
    let bound = reference
        .view
        .as_ref()?
        .bound
        .as_deref()?
        .downcast_ref::<InterpretedChildren>()?;
    let array = bound.array.as_ref()?;
    Some((Arc::clone(&array.shape), Arc::clone(&array.element_name)))
}

pub fn present_slot(
    (stop, context, frame): (StopId, ExecutionContext, StackFrameId),
    runtime: &BoundRuntime,
    slot: InterpretedSlot,
) -> (Option<TypeInfo>, VariableState) {
    Origin {
        stop,
        context,
        frame,
        runtime: runtime.id,
        module: runtime.module,
        language: runtime.model.interpreted_runtime().map_or(
            SourceLanguage::Python,
            crate::runtime_model::InterpretedRuntime::interpreted_language,
        ),
    }
    .slot(slot)
}

pub fn children_reference(
    (stop, context, frame): (StopId, ExecutionContext, StackFrameId),
    runtime: &BoundRuntime,
    object: (InterpretedHandle, Option<VirtualAddress>),
    (elements, fields): (u64, u64),
) -> ValueChildrenReference {
    Origin {
        stop,
        context,
        frame,
        runtime: runtime.id,
        module: runtime.module,
        language: runtime.model.interpreted_runtime().map_or(
            SourceLanguage::Python,
            crate::runtime_model::InterpretedRuntime::interpreted_language,
        ),
    }
    .children(object, (Arc::from([]), None), (elements, fields))
}

fn interpreted_storage(address: Option<VirtualAddress>) -> ValueStorage {
    address.map_or_else(
        || ValueStorage::Bytes {
            source: VariableValueSource::Computed,
            raw: Arc::from([]),
            start: 0,
            end: 0,
            address: None,
        },
        ValueStorage::Memory,
    )
}

impl Origin {
    fn slot(&self, slot: InterpretedSlot) -> (Option<TypeInfo>, VariableState) {
        let value = match slot {
            InterpretedSlot::Value(value) => value,
            InterpretedSlot::Number(number) => return self.number(&number),
            InterpretedSlot::Unbound => {
                return (
                    None,
                    VariableState::Unavailable(VariableUnavailableReason::Unbound),
                );
            }
            InterpretedSlot::Limit(exhaustion) => {
                return (
                    None,
                    VariableState::Unavailable(VariableUnavailableReason::InspectionLimit(
                        exhaustion,
                    )),
                );
            }
            InterpretedSlot::Unreadable(reason) => {
                return (
                    None,
                    VariableState::Unavailable(VariableUnavailableReason::Interpreted(reason)),
                );
            }
        };

        let (scalar, shape) = match value.kind {
            InterpretedKind::Nothing | InterpretedKind::Undefined => (None, PresentedShape::Empty),
            InterpretedKind::Bool(value) => {
                (Some(ScalarValue::Boolean(value)), PresentedShape::Value)
            }
            InterpretedKind::Int(value) => (value.map(ScalarValue::Signed), PresentedShape::Value),
            InterpretedKind::Float(value) => (
                Some(ScalarValue::Floating(FloatValue::Binary64(value.to_bits()))),
                PresentedShape::Value,
            ),
            InterpretedKind::Text => (None, PresentedShape::Text),
            InterpretedKind::Bytes | InterpretedKind::Other => (None, PresentedShape::Value),
            InterpretedKind::Sequence { .. } => (None, PresentedShape::Sequence),
            InterpretedKind::Map { .. } => (None, PresentedShape::Map),
            InterpretedKind::Instance => (None, PresentedShape::Record),
        };

        let count = value.children();
        let children = if count == 0 {
            ValueChildren::NotApplicable
        } else {
            ValueChildren::Available(Arc::new(self.children(
                (value.object, value.address),
                (Arc::clone(&value.part), value.array.clone()),
                (value.elements(), value.attributes),
            )))
        };

        let presentation = Presentation {
            view: Arc::new(ViewName {
                source: "microscope".into(),
                line: 0,
                header: header(self.language).into(),
                extend: false,
            }),
            shape,
            count: matches!(
                value.kind,
                InterpretedKind::Sequence { .. } | InterpretedKind::Map { .. }
            )
            .then_some(PresentedCount::Exact(value.elements())),
            summary: Arc::clone(&value.summary),
            detail: value.detail.clone(),
            children,
            problem: value.problem.clone().map(|problem| {
                ViewProblem::Unavailable(VariableUnavailableReason::Interpreted(problem))
            }),
            number: None,
            presented: None,
            visualizers: Arc::from([]),
        };

        let unaddressed = || {
            value
                .address
                .map_or(VariableValue::ImplicitPointer, |address| {
                    VariableValue::Address(AddressValue {
                        address,
                        function: None,
                    })
                })
        };
        let state = VariableState::Available {
            source: value
                .address
                .map_or(VariableValueSource::Computed, VariableValueSource::Memory),
            raw: None,
            value: scalar.map_or_else(unaddressed, VariableValue::Scalar),
            dereference: DereferenceState::NotApplicable,
            children: ValueChildren::NotApplicable,
            text: None,
            presentation: Some(Arc::new(presentation)),
        };

        (Some(interpreted_type(self.language, &value)), state)
    }

    fn number(&self, number: &InterpretedNumber) -> (Option<TypeInfo>, VariableState) {
        let (encoding, byte_size) = match number.element {
            ArrayElement::Bool => (BaseTypeEncoding::Boolean, 1),
            ArrayElement::Number(
                kind @ (NumberKind::I8 | NumberKind::I16 | NumberKind::I32 | NumberKind::I64),
            ) => (BaseTypeEncoding::Signed, kind.size()),
            ArrayElement::Number(
                kind @ (NumberKind::U8 | NumberKind::U16 | NumberKind::U32 | NumberKind::U64),
            ) => (BaseTypeEncoding::Unsigned, kind.size()),
            ArrayElement::Number(kind @ (NumberKind::F32 | NumberKind::F64)) => {
                (BaseTypeEncoding::Floating, kind.size())
            }
        };
        let name: Arc<str> = number.module.as_deref().map_or_else(
            || Arc::clone(&number.type_name),
            |module| format!("{module}.{}", number.type_name).into(),
        );
        let type_info = TypeInfo {
            reference: UNIDENTIFIED,
            name: Arc::clone(&name),
            byte_size: Some(byte_size),
            kind: TypeKind::Base(BaseType {
                name,
                base_name: Arc::clone(&number.type_name),
                encoding,
                byte_size,
                bit_size: None,
            }),
            identity: Some(Arc::new(interpreted_identity(
                self.language,
                number.module.as_deref(),
                &number.type_name,
            ))),
        };

        let presentation = Presentation {
            view: Arc::new(ViewName {
                source: "microscope".into(),
                line: 0,
                header: header(self.language).into(),
                extend: false,
            }),
            shape: PresentedShape::Formatted,
            count: None,
            summary: Arc::clone(&number.summary),
            detail: None,
            children: ValueChildren::NotApplicable,
            problem: None,
            number: None,
            presented: None,
            visualizers: Arc::from([]),
        };

        let state = VariableState::Available {
            source: VariableValueSource::Memory(number.address),
            raw: None,
            value: VariableValue::Scalar(number.value.clone()),
            dereference: DereferenceState::NotApplicable,
            children: ValueChildren::NotApplicable,
            text: None,
            presentation: Some(Arc::new(presentation)),
        };

        (Some(type_info), state)
    }

    fn children(
        &self,
        (object, address): (InterpretedHandle, Option<VirtualAddress>),
        (part, array): (Arc<[u64]>, Option<Arc<InterpretedArray>>),
        (elements, fields): (u64, u64),
    ) -> ValueChildrenReference {
        ValueChildrenReference {
            stop_id: self.stop,
            context: self.context,
            frame: self.frame,
            module: self.module.id,
            image: self.module.image,
            context_address: None,
            target_type: UNIDENTIFIED.id,
            storage: interpreted_storage(address),
            total: elements.saturating_add(fields),
            active_variant: None,
            view: Some(ViewChildren {
                bound: Some(Arc::new(InterpretedChildren {
                    runtime: self.runtime,
                    object,
                    part,
                    array,
                })),
                elements,
                fields,
                inner: None,
                picked: None,
            }),
            placement: None,
        }
    }
}

fn interpreted_type(language: SourceLanguage, value: &InterpretedValue) -> TypeInfo {
    let name = match value.module.as_deref() {
        Some(module) if module != "builtins" => format!("{module}.{}", value.type_name),
        _ => value.type_name.to_string(),
    };

    TypeInfo {
        reference: UNIDENTIFIED,
        name: name.into(),
        byte_size: None,
        kind: TypeKind::Opaque {
            description: match language {
                SourceLanguage::Python => "a Python object".into(),
                language => format!("a {} value", language_name(language)).into(),
            },
        },
        identity: Some(Arc::new(interpreted_identity(
            language,
            value.module.as_deref(),
            &value.type_name,
        ))),
    }
}

fn untyped() -> TypeInfo {
    TypeInfo {
        reference: UNIDENTIFIED,
        name: "<unknown type>".into(),
        byte_size: None,
        kind: TypeKind::Unspecified,
        identity: None,
    }
}

const fn language_name(language: SourceLanguage) -> &'static str {
    match language {
        SourceLanguage::JavaScript => "JavaScript",
        SourceLanguage::TypeScript => "TypeScript",
        _ => "Python",
    }
}

fn header(language: SourceLanguage) -> String {
    match language {
        SourceLanguage::Python => "Python objects".to_owned(),
        language => format!("{} values", language_name(language)),
    }
}

pub fn interpreted_frame_at<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: crate::protocol::StopId,
    pid: crate::ThreadId,
    frame: StackFrameId,
) -> Option<(RuntimeId, VirtualAddress)> {
    let process = view.process.as_ref()?;
    let root = crate::inspect::runtimes::stack_root(
        view,
        stop_id,
        crate::ExecutionContext::Thread(crate::control::debug_thread_id(pid)),
    )
    .ok()?;
    if !interprets_on(view, process, &root)
        && !crate::inspect::runtimes::runtimes(view, process)
            .iter()
            .any(|runtime| {
                runtime
                    .model
                    .jit_code()
                    .is_some_and(crate::runtime_model::JitCodeRuntime::owns_generated_code)
            })
    {
        return None;
    }

    match crate::inspect::frames::resolve_frame(view, process, &root, frame)
        .ok()?
        .scope
    {
        FrameScope::Interpreted { runtime, frame } => Some((runtime, frame.address)),
        _ => None,
    }
}

pub fn selects_interpreted<P: TargetRead>(
    view: &TargetView<'_, P>,
    selection: &crate::StoppedSelection,
) -> bool {
    selection.frame != StackFrameId::INNERMOST
        && crate::inspect::runtimes::context_thread(view, selection.stop, selection.execution)
            .is_ok_and(|pid| {
                interpreted_frame_at(view, selection.stop, pid, selection.frame).is_some()
            })
}
