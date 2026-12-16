use crate::inspect::TargetView;
use std::sync::Arc;

use crate::debug_info::Located;
use crate::eval::error::ErrorKind;
use crate::eval::target::{Machine as _, Planned, Refusal, Stop};

use crate::eval::types::TypeSource;
use crate::inspection::InspectionBudget;
use crate::model::{ValueStorage, ViewChildren};
use crate::protocol::StopId;
use crate::view::kernel::Recordings;
use crate::view::run::{Child, Failure};
use crate::view::{Choice, ViewSet};
use crate::{
    Error, InspectedValue, Presentation, PresentedCount, PresentedShape, Result, TypeInfo,
    TypeKind, TypeReference, ValueChild, ValueChildPage, ValueChildRelationship, ValueChildren,
    ValueChildrenReference, VariableState, ViewProblem, VirtualAddress,
};

use crate::inspect::evaluation::{Place, StopMachine, StopPlace, StopStep, ViewBound};

use crate::backend::linux::RuntimeModule;
use crate::backend::linux::native::InspectionOps;
use crate::inspect::frames::StackRoot;

pub const MAX_DEPTH: u8 = 4;

const RECORDED_CHILDREN: u32 = 256;

mod render;
mod views;
pub use views::*;

pub fn view_choice<P: InspectionOps>(
    view: &TargetView<'_, P>,
    ty: TypeReference,
) -> Arc<Choice<StopStep>> {
    let Some(module) = view.module_of(ty) else {
        return Arc::new(Choice::default());
    };
    let key = (module.loaded.id, ty);
    if let Some(choice) = view.views.choices.borrow().get(&key) {
        return Arc::clone(choice);
    }

    // Insert an empty sentinel first to break cycles when a view's binding
    // recursively queries the view choice of a mutually-referencing type.
    view.views
        .choices
        .borrow_mut()
        .insert(key, Arc::new(Choice::default()));

    let embedded = view.views.embedded(&module.image);
    let choice = Arc::new(crate::view::choose_among(
        &[&view.views.set, &embedded, &ViewSet::built_in()],
        ty,
        &ModuleScope {
            view: *view,
            module,
        },
    ));

    view.views
        .choices
        .borrow_mut()
        .insert(key, Arc::clone(&choice));

    choice
}

pub fn explain_type<P: InspectionOps>(
    view: &TargetView<'_, P>,
    name: &str,
) -> Vec<crate::TypeViews> {
    let mut found = Vec::new();
    for module in view.modules.values() {
        let mut seen = Vec::<TypeReference>::new();
        for reference in module.image.types_named(name) {
            if seen
                .iter()
                .any(|other| module.image.same_type(*other, reference))
            {
                continue;
            }

            seen.push(reference);
            found.extend(type_views(view, module, reference));
        }
    }

    found
}

pub fn check_views<P: InspectionOps>(view: &TargetView<'_, P>) -> crate::ViewCheck {
    let built_in = ViewSet::built_in();
    let mut types = Vec::new();
    let mut used = std::collections::BTreeSet::new();
    for module in view.modules.values() {
        let embedded = view.views.embedded(&module.image);
        let sets = [&*view.views.set, &*embedded, &*built_in];
        let mut seen = std::collections::BTreeSet::new();
        for node in module.image.types() {
            let crate::model::TypeNode::Resolved(info) = node else {
                continue;
            };

            let Some(identity) = info.identity.as_deref() else {
                continue;
            };

            if !sets.iter().any(|set| set.names(identity))
                || module
                    .image
                    .type_class(info.reference)
                    .is_some_and(|class| !seen.insert(class))
            {
                continue;
            }

            let Some(views) = type_views(view, module, info.reference) else {
                continue;
            };

            if views.candidates.is_empty() {
                continue;
            }

            used.extend(
                views
                    .candidates
                    .iter()
                    .filter(|candidate| candidate.rejection.is_none())
                    .map(|candidate| (Arc::clone(&candidate.view.source), candidate.view.line)),
            );
            types.push(views);
        }
    }

    types.sort_by(|left, right| {
        (&left.type_info.name, &left.module).cmp(&(&right.type_info.name, &right.module))
    });
    let embedded_sets: Vec<Arc<ViewSet>> = view
        .modules
        .values()
        .map(|module| view.views.embedded(&module.image))
        .collect();
    let unused = view
        .views
        .set
        .views()
        .iter()
        .chain(embedded_sets.iter().flat_map(|set| set.views().iter()))
        .filter(|view| !used.contains(&(Arc::clone(&view.source), view.line)))
        .map(|view| crate::view::name_of(view))
        .collect();

    let kernels = view
        .views
        .set
        .kernels()
        .chain(embedded_sets.iter().flat_map(|set| set.kernels()))
        .collect();

    let renderers = view
        .views
        .set
        .renderers()
        .chain(embedded_sets.iter().flat_map(|set| set.renderers()))
        .cloned()
        .collect();

    crate::ViewCheck {
        types: types.into(),
        unused,
        kernels,
        renderers,
    }
}

fn type_views<P: InspectionOps>(
    view: &TargetView<'_, P>,
    module: &RuntimeModule,
    reference: TypeReference,
) -> Option<crate::TypeViews> {
    let choice = view_choice(view, reference);
    Some(crate::TypeViews {
        type_info: module.image.type_info(reference)?.clone(),
        module: Arc::from(module.image.path()),
        candidates: candidates(&choice).into(),
        visualizers: drawing_bindings(&choice).into(),
    })
}

pub fn explain_view<P: InspectionOps>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    root: &StackRoot,
    frame: crate::StackFrameId,
    expression: &crate::Expression,
) -> Result<crate::ViewExplanation> {
    let value = view_subject(view, stop_id, root, frame, expression, "explain")?;
    let choice = value
        .type_info
        .as_ref()
        .map(|info| view_choice(view, info.reference));
    let (candidates, visualizers) = choice.map_or_else(Default::default, |choice| {
        (candidates(&choice), drawing_bindings(&choice))
    });
    let presentation = match &value.state {
        VariableState::Available { presentation, .. } => presentation.clone(),
        _ => None,
    };

    Ok(crate::ViewExplanation {
        type_info: value.type_info,
        enabled: view.views.enabled,
        candidates: candidates.into(),
        visualizers: visualizers.into(),
        presentation,
    })
}

pub fn record_kernels<P: InspectionOps>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    root: &StackRoot,
    frame: crate::StackFrameId,
    expression: &crate::Expression,
) -> Result<Vec<String>> {
    let recordings = Recordings::default();
    *view.views.recording.borrow_mut() = Some(recordings.clone());

    let presented = (|| -> Result<()> {
        let value = view_subject(view, stop_id, root, frame, expression, "record")?;
        if let VariableState::Available {
            presentation: Some(presentation),
            ..
        } = &value.state
            && let ValueChildren::Available(reference) = &presentation.children
        {
            crate::inspect::inspection::value_children(
                view,
                reference,
                &crate::ValueChildQuery {
                    offset: 0,
                    limit: RECORDED_CHILDREN,
                },
                crate::InspectionLimits::default(),
            )?;
        }

        Ok(())
    })();

    *view.views.recording.borrow_mut() = None;
    presented?;

    Ok(recordings.take().iter().map(ToString::to_string).collect())
}

fn view_subject<P: InspectionOps>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    root: &StackRoot,
    frame: crate::StackFrameId,
    expression: &crate::Expression,
    verb: &str,
) -> Result<InspectedValue> {
    match crate::inspect::evaluation::evaluate(
        view,
        stop_id,
        root,
        frame,
        expression,
        crate::EvaluationMode::Read,
        crate::InspectionLimits::default(),
    )? {
        crate::Evaluation::Value { value, .. } => Ok(value),
        _ => Err(Error::InvalidValueExpression(format!(
            "a range of elements has no view; {verb} one element"
        ))),
    }
}

pub fn view_index<P: InspectionOps>(
    view: &TargetView<'_, P>,
    from: TypeReference,
) -> Option<Planned<StopStep>> {
    if !view.views.enabled {
        return None;
    }

    let bound = view_choice(view, from).bound.clone()?;
    let element = element_type(view, &bound.shape, 0)?;

    Some(Planned {
        step: StopStep::Element(bound),
        result: Some(element),
        consumed: 1,
    })
}

pub fn view_deref<P: InspectionOps>(
    view: &TargetView<'_, P>,
    from: TypeReference,
) -> Option<Planned<StopStep>> {
    if !view.views.enabled {
        return None;
    }

    let bound = view_choice(view, from).bound.clone()?;
    let presented = presented_type(&bound.shape)?;

    Some(Planned {
        step: StopStep::Presented(bound),
        result: Some(presented),
        consumed: 0,
    })
}

pub fn view_entry<P: InspectionOps>(
    view: &TargetView<'_, P>,
    from: TypeReference,
) -> Option<Planned<StopStep>> {
    if !view.views.enabled {
        return None;
    }

    let bound = view_choice(view, from).bound.clone()?;
    let value = entry_type(view, &bound.shape, 0)?;

    Some(Planned {
        step: StopStep::Entry(bound),
        result: Some(value),
        consumed: 1,
    })
}

pub fn view_children<P: InspectionOps>(
    view: &TargetView<'_, P>,
    reference: &ValueChildrenReference,
    view_children_spec: &ViewChildren,
    offset: u64,
    limit: u32,
    budget: &mut InspectionBudget,
) -> Result<ValueChildPage> {
    let process = view.process.as_ref().ok_or(Error::NotRunning)?;
    let root = crate::inspect::runtimes::stack_root(view, reference.stop_id, reference.context)?;
    let frame = crate::inspect::frames::resolve_frame(view, process, &root, reference.frame)?;
    let scope =
        crate::inspect::evaluation::frame_for(view, process, reference.stop_id, &root, &frame);
    let (bound, this) = viewed(reference, view_children_spec)?;
    let end = offset.saturating_add(u64::from(limit)).min(reference.total);
    let mut children = Vec::new();
    let mut exhausted = None;

    let mut next = offset;
    if let (Some(inner), Some(picked)) = (&view_children_spec.inner, &view_children_spec.picked) {
        while exhausted.is_none() && next < end.min(view_children_spec.elements) {
            let position = usize::try_from(next)
                .map_err(|_| Error::internal("a picked element index fits usize"))?;
            let page = crate::inspect::inspection::value_children_with_budget(
                view,
                inner,
                &crate::ValueChildQuery {
                    offset: *picked
                        .get(position)
                        .ok_or_else(|| Error::internal("a view picks each of its elements"))?,
                    limit: 1,
                },
                budget,
            )?;
            children.extend(page.children.iter().cloned());
            exhausted = page.completion.exhaustion();
            next += 1;
        }
    } else if let Some(inner) = &view_children_spec.inner
        && next < view_children_spec.elements
    {
        let count = end.min(view_children_spec.elements) - next;
        let page = crate::inspect::inspection::value_children_with_budget(
            view,
            inner,
            &crate::ValueChildQuery {
                offset: next,
                limit: u32::try_from(count).unwrap_or(u32::MAX),
            },
            budget,
        )?;
        children.extend(page.children.iter().cloned());
        next = view_children_spec.elements;
        exhausted = page.completion.exhaustion();
    }

    if exhausted.is_none() && next < end {
        let mut machine = StopMachine::new(&scope, budget, true);
        match &bound {
            None => children.push(value_child(Child::Raw, &this, &mut machine)?),
            Some(bound) => {
                let (start, elements) = if view_children_spec.inner.is_some() {
                    (next - view_children_spec.elements, 0)
                } else {
                    (next, view_children_spec.elements)
                };

                let key = this.scan_key(bound, reference.image);
                let presented = view.views.scan(reference.stop_id, key, |checkpoints| {
                    crate::view::run::children(
                        bound,
                        &mut machine,
                        this.place(),
                        elements,
                        start,
                        end - next,
                        checkpoints,
                    )
                });
                match presented {
                    Ok(presented) => {
                        for child in presented {
                            children.push(value_child(child, &this, &mut machine)?);
                        }
                    }
                    Err(Failure::Debugger(error)) => return Err(error),
                    Err(Failure::Problem(ViewProblem::Unavailable(
                        crate::VariableUnavailableReason::InspectionLimit(exhaustion),
                    ))) => exhausted = Some(exhaustion),
                    Err(Failure::Problem(problem)) => {
                        return Err(Error::ViewFailed(problem.to_string().into()));
                    }
                }
            }
        }
    }

    Ok(ValueChildPage {
        stop_id: reference.stop_id,
        offset,
        total: reference.total,
        children: children.into(),
        completion: exhausted.map_or_else(
            || budget.completion(),
            crate::InspectionCompletion::Truncated,
        ),
        usage: budget.usage(),
    })
}

#[derive(Debug, Clone)]
enum Viewed {
    Native(StopPlace),

    Interpreted {
        runtime: crate::RuntimeId,
        object: crate::runtime_model::InterpretedHandle,
    },
}

impl Viewed {
    fn place(&self) -> Place {
        match self {
            Self::Native(place) => place.clone().into(),
            Self::Interpreted { runtime, object } => Place::Interpreted {
                runtime: *runtime,
                object: *object,
            },
        }
    }

    fn scan_key(&self, bound: &ViewBound, image: crate::ModuleImageId) -> ScanKey {
        match self {
            Self::Native(place) => scan_key(bound, image, place),
            Self::Interpreted { runtime, object } => interpreted_scan_key(bound, *runtime, *object),
        }
    }

    fn placeholder(&self) -> TypeInfo {
        match self {
            Self::Native(place) => placeholder(place),
            Self::Interpreted { .. } => TypeInfo {
                reference: crate::eval::types::UNIDENTIFIED,
                name: "<unknown type>".into(),
                byte_size: None,
                kind: TypeKind::Unspecified,
                identity: None,
            },
        }
    }
}

pub fn interpreted_scan_key(
    bound: &ViewBound,
    runtime: crate::RuntimeId,
    object: crate::runtime_model::InterpretedHandle,
) -> ScanKey {
    ScanKey {
        ty: crate::eval::types::UNIDENTIFIED,
        view: (Arc::clone(&bound.view.source), bound.view.line),
        scanned: Scanned::Interpreted(runtime, object),
    }
}

fn viewed(
    reference: &ValueChildrenReference,
    view: &ViewChildren,
) -> Result<(Option<Arc<ViewBound>>, Viewed)> {
    let native = || Viewed::Native(StopPlace::of(reference));
    let Some(bound) = &view.bound else {
        return Ok((None, native()));
    };

    if let Some(interpreted) =
        bound.downcast_ref::<crate::inspect::interpreted_views::InterpretedView>()
    {
        return Ok((
            Some(Arc::clone(&interpreted.bound)),
            Viewed::Interpreted {
                runtime: interpreted.runtime,
                object: interpreted.object,
            },
        ));
    }

    let bound = Arc::clone(bound).downcast::<ViewBound>().map_err(|_| {
        Error::InvalidValueExpression("the view belongs to another debugger".into())
    })?;

    Ok((Some(bound), native()))
}

pub fn view_place(reference: &ValueChildrenReference) -> Result<(Arc<ViewBound>, Place)> {
    let no_view = || Error::InvalidValueExpression("the value has no view".into());
    let view = reference.view.as_ref().ok_or_else(no_view)?;
    let (bound, viewed) = viewed(reference, view)?;
    Ok((bound.ok_or_else(no_view)?, viewed.place()))
}

fn value_child<P: InspectionOps>(
    child: Child,
    this: &Viewed,
    machine: &mut StopMachine<'_, '_, P>,
) -> Result<ValueChild> {
    let (relationship, value) = match child {
        Child::Element(index, value) => (ValueChildRelationship::Element { index }, value),
        Child::Entry(index, key, value) => (
            ValueChildRelationship::Entry {
                index,
                key: Arc::new(crate::MapKey {
                    type_info: key.type_info.clone().unwrap_or_else(|| this.placeholder()),
                    state: key.state,
                }),
            },
            value,
        ),
        Child::Field(name, value) => (ValueChildRelationship::Field { name }, value),
        Child::Raw => {
            let value = match this {
                Viewed::Native(this) => {
                    let module = machine.module(this.module).map_err(stopped)?;
                    machine
                        .materialize(module, &this.located)
                        .map_err(stopped)?
                }
                Viewed::Interpreted { .. } => {
                    machine.present_stored(&this.place()).map_err(stopped)?
                }
            };
            (ValueChildRelationship::Raw, value)
        }
    };

    Ok(ValueChild {
        relationship,
        type_info: value.type_info.unwrap_or_else(|| this.placeholder()),
        state: value.state,
    })
}

enum Dynamic {
    Nil,

    Value { ty: TypeReference, place: StopPlace },
}

impl Dynamic {
    const fn at(module: &RuntimeModule, ty: TypeReference, address: u64) -> Self {
        Self::Value {
            ty,
            place: StopPlace {
                module: module.loaded.id,
                located: Located {
                    ty: ty.id,
                    storage: ValueStorage::Memory(VirtualAddress::new(address)),
                },
            },
        }
    }
}

fn typedef_chain(types: &dyn TypeSource, ty: TypeReference) -> Vec<&TypeInfo> {
    let mut chain = Vec::new();
    let mut current = Some(ty);
    while let Some(ty) = current.filter(|_| chain.len() < 64) {
        let Some(info) = types.type_info(ty) else {
            break;
        };

        current = match &info.kind {
            TypeKind::Modified { target, .. }
            | TypeKind::Named {
                target: Some(target),
                ..
            } => Some(*target),
            _ => None,
        };

        chain.push(info);
    }

    chain
}

fn polymorphic(types: &dyn TypeSource, ty: TypeReference, depth: usize) -> bool {
    let Ok((_, info)) = crate::eval::types::representation(types, ty) else {
        return false;
    };

    let TypeKind::Record { members, bases, .. } = &info.kind else {
        return false;
    };

    depth < 16
        && (members.iter().any(|member| {
            member.artificial
                && member
                    .name
                    .as_deref()
                    .is_some_and(|name| name.starts_with("_vptr"))
        }) || bases.iter().any(|base| {
            matches!(base.layout, crate::RecordMemberLayout::ByteOffset(0))
                && polymorphic(types, base.type_ref, depth + 1)
        }))
}

fn one_type(image: &crate::ModuleImage, name: &str) -> Option<TypeReference> {
    let found = image
        .types_named(name)
        .into_iter()
        .filter(|reference| {
            image
                .type_info(*reference)
                .is_some_and(|info| info.identity.is_some())
        })
        .collect::<Vec<_>>();
    let first = *found.first()?;

    found
        .iter()
        .all(|other| image.same_type(first, *other))
        .then_some(first)
}

struct Sum {
    payload: Option<ValueChild>,
    summary: String,
}

impl Sum {
    fn of<P: InspectionOps>(
        language: Option<crate::SourceLanguage>,
        name: &str,
        members: &[ValueChild],
        machine: &mut StopMachine<'_, '_, P>,
    ) -> std::result::Result<Self, Stop> {
        let zig = language == Some(crate::SourceLanguage::Zig);

        match (zig, name, members) {
            (true, "null", [] | [_]) if members.iter().all(holds_nothing) => {
                return Ok(Self {
                    payload: None,
                    summary: "null".to_owned(),
                });
            }
            (true, "some" | "success" | "?" | "value", [member]) => {
                return Ok(Self {
                    summary: crate::view::summary::value(Some(&member.type_info), &member.state),
                    payload: Some(member.clone()),
                });
            }
            (true, "error", [member]) => {
                let summary = crate::view::summary::value(Some(&member.type_info), &member.state);
                let named = matches!(
                    &member.state,
                    VariableState::Available {
                        value: crate::VariableValue::Enumeration { matches, .. },
                        ..
                    } if !matches.is_empty()
                );
                return Ok(Self {
                    summary: if named && !summary.starts_with("error.") {
                        format!("error.{summary}")
                    } else {
                        summary
                    },
                    payload: Some(member.clone()),
                });
            }
            _ => {}
        }

        if let (Some(crate::SourceLanguage::Odin), [member]) = (language, members) {
            return Ok(Self {
                summary: crate::view::summary::value(Some(&member.type_info), &member.state),
                payload: Some(member.clone()),
            });
        }

        let fields = match members {
            [member] if member_name(member) == Some(name) && holds_nothing(member) => Vec::new(),
            [member] if member_name(member) == Some(name) => match &member.state {
                VariableState::Available {
                    value: crate::VariableValue::Record,
                    children: ValueChildren::Available(reference),
                    presentation,
                    ..
                } if presentation
                    .as_deref()
                    .is_none_or(Presentation::is_rust_tuple) =>
                {
                    let reference = Arc::clone(reference);
                    machine.children_of(&reference)?
                }
                _ => {
                    return Ok(Self {
                        summary: format!(
                            "{name}({})",
                            crate::view::summary::value(Some(&member.type_info), &member.state)
                        ),
                        payload: Some(member.clone()),
                    });
                }
            },
            _ => members.to_vec(),
        };

        let tuple = fields
            .iter()
            .all(|field| member_name(field).is_some_and(|field| field.starts_with("__")));
        let rendered = fields
            .iter()
            .map(|field| crate::view::summary::value(Some(&field.type_info), &field.state))
            .collect::<Vec<_>>();
        let summary = match (fields.as_slice(), tuple) {
            ([], _) => name.to_owned(),
            (_, true) => format!("{name}({})", rendered.join(", ")),
            _ => format!(
                "{name} {{{}}}",
                fields
                    .iter()
                    .zip(&rendered)
                    .map(|(field, value)| format!(
                        "{}: {value}",
                        member_name(field).unwrap_or("<anonymous>")
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        };

        let payload = match (fields.as_slice(), members) {
            ([field], _) => Some(field.clone()),
            ([], _) => None,
            (_, [member]) => Some(member.clone()),
            _ => None,
        };

        Ok(Self { payload, summary })
    }
}

fn holds_nothing(member: &ValueChild) -> bool {
    member.type_info.byte_size == Some(0) || matches!(member.type_info.kind, TypeKind::Unspecified)
}

fn member_name(child: &ValueChild) -> Option<&str> {
    match &child.relationship {
        ValueChildRelationship::Member(member) => member.name.as_deref(),
        _ => None,
    }
}

fn coroutine_summary(
    image: &crate::ModuleImage,
    state: &crate::CoroutineState,
    shown: &[String],
) -> String {
    let mut summary = match state.kind {
        crate::CoroutineStateKind::Unresumed => "unresumed".to_owned(),
        crate::CoroutineStateKind::Returned => "returned".to_owned(),
        crate::CoroutineStateKind::Panicked => "panicked".to_owned(),
        crate::CoroutineStateKind::Suspended { .. } => {
            let at = state.location.as_ref().map(|location| {
                let file = image
                    .source_file(location.file)
                    .and_then(|file| file.path.file_name())
                    .map_or_else(|| "?".into(), |name| name.to_string_lossy());
                format!("{file}:{}", location.line)
            });
            format!("suspended at {}", at.as_deref().unwrap_or("an await"))
        }
    };

    if !shown.is_empty() {
        summary.push_str(" {");
        for (index, part) in shown.iter().enumerate() {
            if summary.chars().count() > crate::view::summary::MAX_CHARACTERS {
                summary.push_str(", …");
                break;
            }

            if index > 0 {
                summary.push_str(", ");
            }

            summary.push_str(part);
        }

        summary.push('}');
    }

    summary
}

type Lent = (Arc<ValueChildrenReference>, u64);

#[expect(
    clippy::indexing_slicing,
    reason = "saturating_sub keeps the start within the slice"
)]
fn trailing<T>(items: &[T], count: usize) -> &[T] {
    &items[items.len().saturating_sub(count)..]
}

fn lent(state: &VariableState) -> Option<Lent> {
    match state {
        VariableState::Available {
            presentation: Some(presentation),
            ..
        } if presentation.shape != PresentedShape::Raw => match &presentation.children {
            ValueChildren::Available(reference) => {
                Some((Arc::clone(reference), reference.total().saturating_sub(1)))
            }
            _ => None,
        },
        VariableState::Available {
            children: ValueChildren::Available(reference),
            ..
        } => Some((Arc::clone(reference), reference.total())),
        _ => None,
    }
}

fn placeholder(this: &StopPlace) -> TypeInfo {
    TypeInfo {
        reference: TypeReference {
            image: crate::eval::types::LANGUAGE_IMAGE,
            id: this.located.ty,
        },
        name: "<unknown type>".into(),
        byte_size: None,
        kind: TypeKind::Unspecified,
        identity: None,
    }
}

pub fn stopped(stop: Stop) -> Error {
    match stop {
        Stop::Failed(error) => error,
        Stop::Missing(state) => Error::ViewFailed(format!("{state:?}").into()),
        Stop::Refused(refusal) => Error::ViewFailed(refusal.message.into()),
    }
}

fn collection(
    presented: &crate::view::run::Presented,
) -> (
    PresentedShape,
    Option<PresentedCount>,
    Option<Arc<ValueChildrenReference>>,
    u64,
) {
    let inner = presented
        .inner
        .as_ref()
        .and_then(|inner| lent(&inner.state));
    let collection = presented
        .inner
        .as_ref()
        .and_then(|inner| match &inner.state {
            VariableState::Available {
                presentation: Some(presentation),
                ..
            } if matches!(
                presentation.shape,
                PresentedShape::Sequence | PresentedShape::Map
            ) =>
            {
                Some((presentation.shape, presentation.count))
            }
            _ => None,
        });
    let (shape, count) = collection.unwrap_or((presented.shape, presented.count));
    let elements = match (&inner, collection) {
        (Some(_), Some((_, count))) => count.map_or(0, PresentedCount::known),
        (Some((_, lent)), None) => *lent,
        (None, _) => presented.count.map_or(0, PresentedCount::known),
    };

    (
        shape,
        count,
        inner.map(|(reference, _)| reference),
        elements,
    )
}

fn presented_children(
    raw: &ValueChildrenReference,
    bound: Option<Arc<ViewBound>>,
    inner: Option<Arc<ValueChildrenReference>>,
    elements: u64,
    fields: u64,
) -> ValueChildren {
    let mut reference = raw.clone();
    reference.total = elements.saturating_add(fields).saturating_add(1);
    reference.active_variant = None;
    reference.view = Some(ViewChildren {
        bound: bound.map(|bound| bound as Arc<dyn std::any::Any + Send + Sync>),
        elements,
        fields,
        inner,
        picked: None,
    });
    ValueChildren::Available(Arc::new(reference))
}

pub fn view_presentation(
    name: Arc<crate::ViewName>,
    bound: &Arc<ViewBound>,
    raw: &ValueChildrenReference,
    presented: crate::view::run::Presented,
) -> Presentation {
    let (shape, count, inner, elements) = collection(&presented);
    let children = presented_children(
        raw,
        Some(Arc::clone(bound)),
        inner,
        elements,
        presented.named,
    );
    Presentation {
        view: name,
        shape,
        count,
        summary: presented.summary.into(),
        detail: None,
        visualizers: drawings(bound, &children),
        children,
        problem: presented.partial,
        number: presented.inner.as_ref().and_then(number),
        presented: presented.inner.map(Arc::new),
    }
}

pub fn drawings(bound: &ViewBound, children: &ValueChildren) -> Arc<[crate::Visualizer]> {
    let ValueChildren::Available(children) = children else {
        return Arc::from([]);
    };

    crate::view::run::visualizers(bound)
        .iter()
        .enumerate()
        .filter_map(|(index, (_, visualizer))| {
            let drawing = visualizer.bound.as_ref().ok()?;
            Some(crate::Visualizer {
                renderer: Arc::clone(&drawing.renderer),
                inputs: Arc::new(crate::VisualizerReference {
                    children: Arc::clone(children),
                    index,
                }),
            })
        })
        .collect()
}

fn built_in_presentation(
    header: &str,
    shape: PresentedShape,
    summary: String,
    raw: &ValueChildrenReference,
    lent: Option<(Arc<ValueChildrenReference>, u64)>,
) -> Presentation {
    let (inner, elements) = lent.map_or((None, 0), |(inner, elements)| (Some(inner), elements));
    Presentation {
        view: Arc::new(crate::ViewName {
            source: "microscope".into(),
            line: 0,
            header: header.into(),
            extend: false,
        }),
        shape,
        count: None,
        summary: summary.into(),
        detail: None,
        children: presented_children(raw, None, inner, elements, 0),
        problem: None,
        number: None,
        presented: None,
        visualizers: Arc::from([]),
    }
}

fn number(value: &InspectedValue) -> Option<Arc<InspectedValue>> {
    match &value.state {
        VariableState::Available {
            presentation: Some(presentation),
            ..
        } => presentation.number.clone(),
        VariableState::Available {
            value:
                crate::VariableValue::Scalar(
                    crate::ScalarValue::Signed(_) | crate::ScalarValue::Unsigned(_),
                )
                | crate::VariableValue::Enumeration { .. },
            ..
        } => Some(Arc::new(value.clone())),
        _ => None,
    }
}

fn present_as_shared(mut value: InspectedValue, presentation: Arc<Presentation>) -> InspectedValue {
    if let VariableState::Available {
        presentation: slot, ..
    } = &mut value.state
    {
        *slot = Some(presentation);
    }

    value
}

fn present_as(mut value: InspectedValue, presentation: Presentation) -> InspectedValue {
    if let VariableState::Available {
        presentation: slot, ..
    } = &mut value.state
    {
        *slot = Some(Arc::new(presentation));
    }

    value
}

fn failed(view: Arc<crate::ViewName>, problem: ViewProblem) -> Presentation {
    Presentation {
        view,
        shape: PresentedShape::Raw,
        count: None,
        summary: problem.to_string().into(),
        detail: None,
        children: ValueChildren::NotApplicable,
        problem: Some(problem),
        number: None,
        presented: None,
        visualizers: Arc::from([]),
    }
}

fn view_stop(failure: Failure, bound: &ViewBound, kind: ErrorKind) -> Stop {
    match failure {
        Failure::Debugger(error) => Stop::Failed(error),
        Failure::Problem(ViewProblem::Unavailable(reason)) => {
            Stop::missing(VariableState::Unavailable(reason))
        }
        Failure::Problem(problem) => Stop::Refused(Refusal::new(
            kind,
            format!("the view {}: {problem}", bound.view.header),
        )),
    }
}
