use crate::inspect::TargetView;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::Arc;

use crate::debug_info::Located;
use crate::eval::error::ErrorKind;
use crate::eval::target::{
    Lookup, Planned, Refusal, Register, Scope, StepKind, TypeLookup, TypeQuery,
};

use crate::eval::types::{Ty, TypeSource};
use crate::model::ValueStorage;
use crate::protocol::StopId;
use crate::view::bind::BoundShape;
use crate::view::kernel::Recordings;
use crate::view::scan::Checkpoints;
use crate::view::{Choice, ViewSet};
use crate::{Error, TypeInfo, TypeReference, ValueChildrenReference};

use crate::inspect::evaluation::{
    StopObject, StopPlace, StopStep, ViewBound, lookup_type_in, plan_in,
};

use crate::backend::linux::RuntimeModule;
use crate::backend::linux::native::InspectionOps;

pub const MAX_DEPTH: u8 = 4;

const MAX_SCANS: usize = 64;

pub(super) type ChoiceCache = BTreeMap<(crate::ModuleId, TypeReference), Arc<Choice<StopStep>>>;

pub struct Views {
    pub set: Arc<ViewSet>,
    pub enabled: bool,

    embedded: RefCell<BTreeMap<crate::ModuleImageId, Arc<ViewSet>>>,

    pub(super) choices: RefCell<ChoiceCache>,

    classes: RefCell<ClassChoices>,
    scans: RefCell<Scans>,

    pub(super) recording: RefCell<Option<Recordings>>,
}

#[derive(Default)]
pub(super) struct ClassChoices {
    stop: Option<StopId>,
    choices: BTreeMap<
        (crate::RuntimeId, crate::runtime_model::InterpretedHandle),
        Arc<Choice<StopStep>>,
    >,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanKey {
    pub(super) ty: TypeReference,
    pub(super) view: (Arc<str>, u32),
    pub(super) scanned: Scanned,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Scanned {
    Stored(ValueStorage),

    Interpreted(crate::RuntimeId, crate::runtime_model::InterpretedHandle),
}

#[derive(Default)]
pub(super) struct Scans {
    stop: Option<StopId>,
    entries: Vec<(ScanKey, Checkpoints)>,
}

impl Default for Views {
    fn default() -> Self {
        Self {
            set: ViewSet::empty(),
            enabled: true,
            embedded: RefCell::default(),
            choices: RefCell::default(),
            classes: RefCell::default(),
            scans: RefCell::default(),
            recording: RefCell::default(),
        }
    }
}

impl Views {
    pub fn replace(&mut self, set: Arc<ViewSet>) {
        self.set = set;
        self.choices.get_mut().clear();
        self.forget_scans();
    }

    pub fn embedded(&self, image: &crate::ModuleImage) -> Arc<ViewSet> {
        let id = image.id();
        if let Some(set) = self.embedded.borrow().get(&id) {
            return Arc::clone(set);
        }
        let set = crate::embedded_view_set(image);
        self.embedded.borrow_mut().insert(id, Arc::clone(&set));
        set
    }

    pub fn evict_module(&mut self, id: crate::ModuleId) {
        self.choices
            .get_mut()
            .retain(|&(module, _), _| module != id);
    }

    pub fn evict_image(&mut self, image: crate::ModuleImageId) {
        self.embedded.get_mut().remove(&image);
    }

    #[cfg(test)]
    pub fn cached_choice_keys(&self) -> Vec<(crate::ModuleId, TypeReference)> {
        self.choices.borrow().keys().copied().collect()
    }

    pub fn forget_scans(&self) {
        self.scans.borrow_mut().entries.clear();
        *self.classes.borrow_mut() = ClassChoices::default();
    }

    pub fn class_choice(
        &self,
        stop: StopId,
        runtime: crate::RuntimeId,
        class: crate::runtime_model::InterpretedHandle,
    ) -> Option<Arc<Choice<StopStep>>> {
        let mut classes = self.classes.borrow_mut();
        if classes.stop != Some(stop) {
            *classes = ClassChoices {
                stop: Some(stop),
                choices: BTreeMap::new(),
            };
        }

        classes.choices.get(&(runtime, class)).cloned()
    }

    pub fn keep_class_choice(
        &self,
        stop: StopId,
        runtime: crate::RuntimeId,
        class: crate::runtime_model::InterpretedHandle,
        choice: Arc<Choice<StopStep>>,
    ) {
        let mut classes = self.classes.borrow_mut();
        if classes.stop == Some(stop) {
            classes.choices.insert((runtime, class), choice);
        }
    }

    pub fn scan<T>(
        &self,
        stop: StopId,
        key: ScanKey,
        run: impl FnOnce(&mut Checkpoints) -> T,
    ) -> T {
        let recording = self.recording.borrow().clone();
        if let Some(recordings) = recording {
            return run(&mut Checkpoints::recording(recordings));
        }

        let mut checkpoints = {
            let mut scans = self.scans.borrow_mut();
            if scans.stop != Some(stop) {
                scans.stop = Some(stop);
                scans.entries.clear();
            }

            scans
                .entries
                .iter()
                .find(|(existing, _)| *existing == key)
                .map(|(_, checkpoints)| checkpoints.clone())
                .unwrap_or_default()
        };

        let result = run(&mut checkpoints);

        let mut scans = self.scans.borrow_mut();
        if scans.stop == Some(stop) {
            scans.entries.retain(|(existing, _)| *existing != key);
            if checkpoints != Checkpoints::default() {
                if scans.entries.len() == MAX_SCANS {
                    scans.entries.remove(0);
                }

                scans.entries.push((key, checkpoints));
            }
        }

        result
    }
}

pub(super) fn scan_key(
    bound: &ViewBound,
    image: crate::ModuleImageId,
    place: &StopPlace,
) -> ScanKey {
    ScanKey {
        ty: TypeReference {
            image,
            id: place.located.ty,
        },
        view: (Arc::clone(&bound.view.source), bound.view.line),
        scanned: Scanned::Stored(place.located.storage.clone()),
    }
}

impl StopPlace {
    pub fn of(reference: &ValueChildrenReference) -> Self {
        Self {
            module: reference.module,
            located: Located {
                ty: reference.target_type,
                storage: reference.storage.clone(),
            },
        }
    }
}

pub struct ModuleScope<'a, P: InspectionOps> {
    pub view: TargetView<'a, P>,
    pub module: &'a RuntimeModule,
}

impl<P: InspectionOps> TypeSource for ModuleScope<'_, P> {
    fn type_info(&self, ty: TypeReference) -> Option<&TypeInfo> {
        self.view.module_of(ty)?.image.type_info(ty)
    }

    fn pointer_size(&self) -> u8 {
        self.view.pointer_size()
    }

    fn byte_order(&self) -> crate::ByteOrder {
        self.view.main.image.target().byte_order
    }

    fn target(&self) -> crate::TargetDescription {
        self.view.main.image.target()
    }

    fn c_base_type(&self, ty: crate::CBaseType) -> Option<crate::BaseType> {
        crate::model::c_base_type(self.view.main.image.target(), ty)
    }

    fn same_type(&self, left: TypeReference, right: TypeReference) -> bool {
        left.image == self.module.loaded.image && self.module.image.same_type(left, right)
    }
}

impl<P: InspectionOps> Scope for ModuleScope<'_, P> {
    type Object = StopObject;
    type Step = StopStep;

    fn lookup(
        &self,
        _name: &str,
        _outermost: bool,
    ) -> std::result::Result<Lookup<StopObject>, Refusal> {
        Ok(Lookup::NotFound)
    }

    fn lookup_type(&self, query: &TypeQuery) -> TypeLookup {
        lookup_type_in(self.module, query)
    }

    fn plan(
        &self,
        from: TypeReference,
        step: StepKind<'_>,
    ) -> std::result::Result<Planned<StopStep>, Refusal> {
        let planned = plan_in(&self.view, from, step);

        match (&planned, step) {
            (Err(_), StepKind::Index { .. }) => {
                crate::inspect::presentation::view_index(&self.view, from).map_or(planned, Ok)
            }
            (Err(_), StepKind::Entry) => {
                crate::inspect::presentation::view_entry(&self.view, from).map_or(planned, Ok)
            }
            _ => planned,
        }
    }

    fn register(&self, _name: &str) -> Option<Register> {
        None
    }

    fn plan_dynamic(&self, step: StepKind<'_>) -> std::result::Result<StopStep, Refusal> {
        crate::inspect::evaluation::plan_interpreted(step)
    }

    fn types_with_base(&self, base: &str) -> Vec<TypeReference> {
        self.module.image.types_with_base(base)
    }

    fn stands_for_container(&self, ty: TypeReference) -> bool {
        crate::view::stands_for_container(self, ty)
    }

    fn global_step(
        &self,
        name: &str,
    ) -> std::result::Result<Option<(StopStep, TypeReference)>, Refusal> {
        let global = match self.module.image.global_named(name) {
            Ok(global) => global,
            Err(Error::VariableNotFound(_)) => return Ok(None),
            Err(error) => return Err(Refusal::new(ErrorKind::AmbiguousName, error.to_string())),
        };

        let key = self
            .module
            .variables
            .global_object(global.id)
            .map_err(|error| Refusal::new(ErrorKind::Unsupported, error.to_string()))?;
        let ty = self.module.variables.object_type(key).map_err(|reason| {
            Refusal::new(
                ErrorKind::Unsupported,
                format!("`{name}` has a malformed type: {reason}"),
            )
        })?;

        Ok(Some((
            StopStep::Global(StopObject::global(self.module.loaded.id, key)),
            TypeReference {
                image: self.module.loaded.image,
                id: ty,
            },
        )))
    }
}

pub(super) fn element_type<P: InspectionOps>(
    view: &TargetView<'_, P>,
    shape: &BoundShape<StopStep>,
    depth: u8,
) -> Option<TypeReference> {
    match shape {
        BoundShape::Sequence { element, .. } => match element.result() {
            Ty::Program(reference) if element.is_place() => Some(*reference),
            _ => None,
        },
        BoundShape::Value(program) if depth < MAX_DEPTH => match program.result() {
            Ty::Program(inner) if program.is_place() => {
                let bound = crate::inspect::presentation::view_choice(view, *inner)
                    .bound
                    .clone()?;
                element_type(view, &bound.shape, depth + 1)
            }
            _ => None,
        },
        BoundShape::If {
            then, otherwise, ..
        } => match (
            element_type(view, then, depth),
            element_type(view, otherwise, depth),
        ) {
            (Some(left), Some(right)) if left == right => Some(left),
            (Some(found), None) if !otherwise.has_elements() => Some(found),
            (None, Some(found)) if !then.has_elements() => Some(found),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn presented_type(shape: &BoundShape<StopStep>) -> Option<TypeReference> {
    match shape {
        BoundShape::Value(program) => match program.result() {
            Ty::Program(reference) if program.is_place() => Some(*reference),
            _ => None,
        },
        BoundShape::If {
            then, otherwise, ..
        } => match (presented_type(then), presented_type(otherwise)) {
            (Some(left), Some(right)) if left == right => Some(left),
            (Some(found), None) if matches!(**otherwise, BoundShape::Empty(_)) => Some(found),
            (None, Some(found)) if matches!(**then, BoundShape::Empty(_)) => Some(found),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn entry_type<P: InspectionOps>(
    view: &TargetView<'_, P>,
    shape: &BoundShape<StopStep>,
    depth: u8,
) -> Option<TypeReference> {
    match shape {
        BoundShape::Map { value, .. } => match value.result() {
            Ty::Program(reference) if value.is_place() => Some(*reference),
            _ => None,
        },
        BoundShape::Value(program) if depth < MAX_DEPTH => match program.result() {
            Ty::Program(inner) if program.is_place() => {
                let bound = crate::inspect::presentation::view_choice(view, *inner)
                    .bound
                    .clone()?;
                entry_type(view, &bound.shape, depth + 1)
            }
            _ => None,
        },
        BoundShape::If {
            then, otherwise, ..
        } => match (
            entry_type(view, then, depth),
            entry_type(view, otherwise, depth),
        ) {
            (Some(left), Some(right)) if left == right => Some(left),
            (Some(found), None) if !otherwise.has_elements() => Some(found),
            (None, Some(found)) if !then.has_elements() => Some(found),
            _ => None,
        },
        _ => None,
    }
}

pub(super) fn candidates(choice: &Choice<StopStep>) -> Vec<crate::ViewCandidate> {
    choice
        .candidates
        .iter()
        .map(|candidate| crate::ViewCandidate {
            view: Arc::clone(&candidate.name),
            rejection: candidate
                .rejection
                .as_ref()
                .map(|rejection| rejection.to_string().into()),
        })
        .collect()
}

pub(super) fn drawing_bindings(choice: &Choice<StopStep>) -> Vec<crate::VisualizerBinding> {
    let Some(bound) = &choice.bound else {
        return Vec::new();
    };

    crate::view::run::visualizers(bound)
        .into_iter()
        .map(|(owner, visualizer)| {
            let drawing = visualizer.bound.as_ref().ok();
            crate::VisualizerBinding {
                view: crate::view::name_of(&owner.view),
                line: visualizer.line,
                name: Arc::clone(&visualizer.name),
                origin: drawing.map(|drawing| Arc::clone(&drawing.renderer.origin)),
                inputs: drawing.map_or_else(
                    || Arc::from([]),
                    |drawing| {
                        drawing
                            .inputs
                            .iter()
                            .map(|input| Arc::clone(&input.name))
                            .collect()
                    },
                ),
                rejection: visualizer
                    .bound
                    .as_ref()
                    .err()
                    .map(|rejection| Arc::from(rejection.reason.as_str())),
            }
        })
        .collect()
}
