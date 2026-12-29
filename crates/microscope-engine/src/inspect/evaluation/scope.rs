use std::cell::{Cell, OnceCell};
use std::collections::BTreeSet;
use std::sync::Arc;

use crate::debug_info::{ObjectKey, Step};
use crate::eval::error::ErrorKind;
use crate::eval::number::Exact;
use crate::eval::syntax::ast::Tag;
use crate::eval::target::{
    Lookup, Planned, Refusal, Register, Scope, StepKind, TypeLookup, TypeQuery,
};

use crate::eval::types::TypeSource;
use crate::protocol::StopId;
use crate::{
    ByteOrder, CodeInstanceId, Error, ImageAddress, ModuleId, RecordKind, RegisterSnapshot,
    TypeInfo, TypeKind, TypeReference,
};

use crate::inspect::frames::{FrameRegisters, FrameScope, ResolvedFrame, StackRoot};
use crate::inspect::inspection::TargetVariableRuntime;

use crate::arch::Registers;
use crate::control::RuntimeModule;
use crate::target::traits::TargetRead;

use super::{ObjectRef, ProcessView, StopObject, StopStep, TargetView, plan_interpreted};

pub struct Frame<'a, P: TargetRead> {
    pub view: TargetView<'a, P>,
    pub(super) process: ProcessView<'a>,
    pub(super) root: &'a StackRoot,
    pub stop_id: StopId,
    pub(super) resolved: &'a ResolvedFrame,

    pub code: Option<(&'a RuntimeModule, ImageAddress, Option<CodeInstanceId>)>,
    pub(super) registers: OnceCell<Option<RegisterSnapshot>>,

    pub(super) charges: Cell<u32>,

    pub call: Option<crate::eval::target::CallValues>,
}

pub fn call_values(reason: &crate::StopReason) -> Option<crate::eval::target::CallValues> {
    let crate::StopReason::Syscall(stop) = reason else {
        return None;
    };

    Some(crate::eval::target::CallValues {
        args: stop.args,
        returned: stop.returned,
        path: stop.path.as_ref().map(|path| path.as_bytes().to_vec()),
    })
}

impl<'a, P: TargetRead> Frame<'a, P> {
    pub const fn process(&self) -> &ProcessView<'a> {
        &self.process
    }

    pub const fn root(&self) -> &'a StackRoot {
        self.root
    }

    pub const fn resolved(&self) -> &'a ResolvedFrame {
        self.resolved
    }

    pub fn module(&self, id: ModuleId) -> Option<&'a RuntimeModule> {
        self.view.modules.get(&id)
    }

    pub fn runtime(&self, module: &'a RuntimeModule) -> TargetVariableRuntime<'a, P> {
        crate::inspect::inspection::frame_runtime(
            &self.view,
            &self.process,
            self.root,
            self.resolved,
            module,
        )
    }

    pub fn runtime_dynamic(
        &self,
        module: ModuleId,
        representation: &str,
        value: crate::runtime_model::StoredValue<'_>,
    ) -> Option<std::result::Result<crate::runtime_model::DynamicValue, Arc<str>>> {
        let runtime = crate::inspect::runtimes::runtimes(&self.view, &self.process)
            .into_iter()
            .find(|runtime| runtime.module.id == module)?;
        crate::inspect::runtimes::with_runtime_stop(
            &self.view,
            &self.process,
            &runtime,
            self.root.reader(),
            |stop| runtime.model.dynamic_value(stop, representation, value),
        )
    }

    pub fn runtime_values_equal(
        &self,
        module: ModuleId,
        left: (&str, crate::runtime_model::StoredValue<'_>),
        right: (&str, crate::runtime_model::StoredValue<'_>),
    ) -> Option<std::result::Result<bool, Arc<str>>> {
        let runtime = crate::inspect::runtimes::runtimes(&self.view, &self.process)
            .into_iter()
            .find(|runtime| runtime.module.id == module)?;
        crate::inspect::runtimes::with_runtime_stop(
            &self.view,
            &self.process,
            &runtime,
            self.root.reader(),
            |stop| runtime.model.dynamic_values_equal(stop, left, right),
        )
    }

    pub(super) fn modules(&self) -> impl Iterator<Item = &'a RuntimeModule> + 'a {
        let first = self.code.map(|(module, ..)| module);
        let id = first.map(|module| module.loaded.id);
        first.into_iter().chain(
            self.view
                .modules
                .values()
                .filter(move |module| Some(module.loaded.id) != id),
        )
    }

    pub(super) fn registers(&self) -> Option<&RegisterSnapshot> {
        self.registers
            .get_or_init(|| {
                let discarded = crate::unwind::RegisterFile::new([]);
                let (native, caller) = match &self.resolved.registers {
                    FrameRegisters::Caller(registers) => {
                        let native = self
                            .root
                            .thread()
                            .map(|pid| self.view.ptrace.registers(pid));
                        (native.transpose().ok()?, Some(registers))
                    }

                    FrameRegisters::Discarded => {
                        let native = self
                            .root
                            .thread()
                            .map(|pid| self.view.ptrace.registers(pid));
                        (native.transpose().ok()?, Some(&discarded))
                    }
                    FrameRegisters::Thread(native) => (Some(*native), None),
                };

                let floating = if caller.is_none() {
                    self.root
                        .thread()
                        .and_then(|pid| self.view.ptrace.optional_floating_registers(pid))
                } else {
                    None
                };

                Some(Registers::snapshot(
                    native.as_ref(),
                    floating.as_ref(),
                    self.view.revision,
                    self.root.context,
                    self.view.main.image.target(),
                    caller,
                ))
            })
            .as_ref()
    }
}

impl<P: TargetRead> Frame<'_, P> {
    fn lookup_saved(&self, name: &str) -> std::result::Result<Option<Lookup<StopObject>>, Refusal> {
        let (object, ty) = match (self.resolved.scope, self.resolved.frame.as_ref()) {
            (FrameScope::Suspended { object, ty, .. }, _) => (object, ty),
            (_, Some(frame)) => match frame.kind {
                crate::FrameKind::Awaited { object, ty } => (object, ty),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };

        let Some(module) = self.view.module_of(ty) else {
            return Ok(None);
        };

        let saved = |ty: TypeReference, address| Lookup::Object {
            object: StopObject {
                module: module.loaded.id,
                key: ObjectRef::Saved { ty: ty.id, address },
                local: true,
            },
            ty: Ok(ty),
        };

        if name == "$future" {
            return Ok(Some(saved(ty, object)));
        }

        let variables = crate::inspect::async_frames::saved_variables(&self.view, self.resolved)
            .map_err(|error| refusal(&error))?;
        let mut named = variables.iter().filter(|variable| **variable.name == *name);

        match (named.next(), named.next()) {
            (Some(variable), None) => Ok(Some(saved(variable.ty, variable.address))),
            (Some(_), Some(_)) => Ok(Some(Lookup::Ambiguous(vec![name.to_owned()]))),
            (None, _) => Ok(None),
        }
    }

    fn polled_future(
        &self,
        module: &RuntimeModule,
        address: ImageAddress,
        selected: Option<CodeInstanceId>,
    ) -> Option<Lookup<StopObject>> {
        let pid = self.root.thread()?;
        let image = &module.image;
        let instance = match selected {
            Some(instance) => instance,
            None => image.locate(address).physical_instance?,
        };
        let coroutine = image
            .code_instance(instance)
            .and_then(|instance| image.function(instance.function()))?
            .coroutine()?;
        let ty = TypeReference {
            image: module.loaded.image,
            id: coroutine,
        };
        let address = crate::inspect::async_frames::polled_future(
            &self.view,
            pid,
            ty,
            Some(self.resolved.id),
        )?;
        Some(Lookup::Object {
            object: StopObject {
                module: module.loaded.id,
                key: ObjectRef::Saved { ty: ty.id, address },
                local: true,
            },
            ty: Ok(ty),
        })
    }

    fn lookup_global(
        &self,
        name: &str,
    ) -> std::result::Result<Option<Lookup<StopObject>>, Refusal> {
        let mut globals = Vec::new();
        let mut candidates = BTreeSet::new();

        for module in self.modules() {
            match module.image.global_named(name) {
                Ok(global) => globals.push((module, global.id)),
                Err(Error::VariableNotFound(_)) => {}
                Err(Error::AmbiguousGlobalVariable {
                    candidates: found, ..
                }) => {
                    for candidate in found {
                        let file = candidate
                            .declaration_path
                            .as_ref()
                            .and_then(|path| path.file_name())
                            .map(|file| file.to_string_lossy().into_owned());
                        candidates.insert(file.map_or_else(
                            || candidate.qualified_name.to_string(),
                            |file| format!("{file}::{}", candidate.qualified_name),
                        ));
                    }
                }
                Err(error) => return Err(refusal(&error)),
            }
        }

        match (globals.as_slice(), candidates.is_empty()) {
            ([(module, id)], true) => {
                let key = module
                    .variables
                    .global_object(*id)
                    .map_err(|error| refusal(&error))?;

                Ok(Some(object(module, key, false)))
            }
            ([], true) => Ok(None),
            _ => {
                for (module, id) in &globals {
                    if let Some(global) = module.image.global(*id) {
                        let file = module
                            .image
                            .path()
                            .file_name()
                            .map(|file| file.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        candidates.insert(format!("{file}::{}", global.qualified_name));
                    }
                }

                Ok(Some(Lookup::Ambiguous(candidates.into_iter().collect())))
            }
        }
    }

    /// The package of the frame's function, for one of Go.
    fn go_package(&self) -> Option<&str> {
        let (module, address, selected) = self.code?;
        let instance = selected.or_else(|| module.image.locate(address).physical_instance)?;
        let function = module.image.code_instance(instance)?.function();
        let info = module.image.function(function)?.info();
        (info.language == crate::SourceLanguage::Go)
            .then(|| module.image.function_package(function))
            .flatten()
    }

    fn lookup_enumerator(&self, name: &str) -> Option<Lookup<StopObject>> {
        for module in self.modules() {
            let mut found = module
                .image
                .enumerators_named(name)
                .into_iter()
                .map(|(qualified, value, ty)| (qualified, Exact::from(value), ty))
                .collect::<Vec<_>>();
            found.sort_by(|left, right| left.0.cmp(&right.0));
            found.dedup_by(|left, right| left.0 == right.0 && left.1 == right.1);

            match found.as_slice() {
                [] => {}
                [(_, value, ty)] => {
                    return Some(Lookup::Enumerator {
                        value: *value,
                        ty: *ty,
                    });
                }
                _ => {
                    return Some(Lookup::Ambiguous(
                        found.into_iter().map(|(qualified, ..)| qualified).collect(),
                    ));
                }
            }
        }

        None
    }

    fn lookup_constant(&self, name: &str) -> Option<Lookup<StopObject>> {
        for module in self.modules() {
            if let Some(value) = module.image.constant(name) {
                return Some(Lookup::Constant(Exact::from(value)));
            }
        }

        None
    }
}

pub(super) fn object(module: &RuntimeModule, key: ObjectKey, local: bool) -> Lookup<StopObject> {
    Lookup::Object {
        object: StopObject {
            module: module.loaded.id,
            key: ObjectRef::Data(key),
            local,
        },
        ty: module.variables.object_type(key).map(|id| TypeReference {
            image: module.loaded.image,
            id,
        }),
    }
}

impl<P: TargetRead> TypeSource for Frame<'_, P> {
    fn type_info(&self, ty: TypeReference) -> Option<&TypeInfo> {
        self.view.module_of(ty)?.image.type_info(ty)
    }

    fn pointer_size(&self) -> u8 {
        self.view.pointer_size()
    }

    fn byte_order(&self) -> ByteOrder {
        self.view.main.image.target().byte_order
    }

    fn target(&self) -> crate::TargetDescription {
        self.view.main.image.target()
    }

    fn c_base_type(&self, ty: crate::CBaseType) -> Option<crate::BaseType> {
        crate::model::c_base_type(self.view.main.image.target(), ty)
    }

    fn same_type(&self, left: TypeReference, right: TypeReference) -> bool {
        left == right
            || self
                .view
                .module_of(left)
                .is_some_and(|module| module.image.same_type(left, right))
    }
}

pub(super) fn definition(image: &crate::ModuleImage, info: &TypeInfo) -> String {
    let name = |reference: TypeReference| {
        image
            .type_info(reference)
            .map_or_else(|| "?".to_owned(), |info| info.name.to_string())
    };

    let members = |members: &[crate::RecordMember]| {
        members
            .iter()
            .map(|member| {
                format!(
                    "{}:{:?}:{}",
                    member.name.as_deref().unwrap_or_default(),
                    member.layout,
                    name(member.type_ref)
                )
            })
            .collect::<Vec<_>>()
            .join(",")
    };

    let shape = match &info.kind {
        TypeKind::Record {
            members: fields, ..
        }
        | TypeKind::Union {
            members: fields, ..
        } => members(fields),
        TypeKind::Variant {
            common_members,
            discriminant,
            variants,
            ..
        } => {
            let tag = match discriminant.as_ref() {
                crate::VariantDiscriminant::Stored(member) => members(std::slice::from_ref(member)),
                crate::VariantDiscriminant::TagType(tag) => name(*tag),
                crate::VariantDiscriminant::Absent => String::new(),
            };

            let variants = variants
                .iter()
                .map(|variant| format!("{:?}={}", variant.selection, members(&variant.members)))
                .collect::<Vec<_>>()
                .join(";");

            format!("{}|{tag}|{variants}", members(common_members))
        }

        TypeKind::Named {
            target: Some(target),
            ..
        }
        | TypeKind::Modified { target, .. } => name(*target),
        TypeKind::Enumeration { enumerators, .. } => enumerators
            .iter()
            .map(|enumerator| format!("{}={:?}", enumerator.name, enumerator.value))
            .collect::<Vec<_>>()
            .join(","),
        TypeKind::Base(base) => format!("{:?}{:?}", base.encoding, base.bit_size),
        other => format!("{other:?}"),
    };

    format!("{}/{:?}/{shape}", info.name, info.byte_size)
}

pub(super) const fn tag_matches(tag: Option<Tag>, kind: &TypeKind) -> bool {
    match tag {
        None => !matches!(
            kind,
            TypeKind::Pointer { .. } | TypeKind::Reference { .. } | TypeKind::Array { .. }
        ),
        Some(Tag::Struct | Tag::Class) => {
            matches!(
                kind,
                TypeKind::Record {
                    kind: RecordKind::Struct | RecordKind::Class,
                    ..
                }
            )
        }
        Some(Tag::Union) => matches!(kind, TypeKind::Union { .. }),
        Some(Tag::Enum) => matches!(kind, TypeKind::Enumeration { .. }),
    }
}

pub(super) fn refusal(error: &Error) -> Refusal {
    let kind = match error {
        Error::AmbiguousBase { .. } | Error::AmbiguousMember { .. } => ErrorKind::AmbiguousName,
        Error::MemberNotFound { .. }
        | Error::BaseNotFound { .. }
        | Error::MemberAccessOnNonRecord { .. }
        | Error::IndexAccessOnNonIndexable { .. }
        | Error::IncompleteArrayIndex { .. }
        | Error::InvalidValueExpression(_) => ErrorKind::Type,
        Error::ValueIndexOutOfBounds { .. } => ErrorKind::Bounds,
        _ => ErrorKind::Unsupported,
    };

    Refusal::new(kind, error.to_string())
}

pub(super) fn type_module<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    ty: TypeReference,
) -> std::result::Result<&'a RuntimeModule, Refusal> {
    view.module_of(ty)
        .ok_or_else(|| Refusal::new(ErrorKind::Unsupported, "the type's module is not loaded"))
}

pub fn plan_in<P: TargetRead>(
    view: &TargetView<'_, P>,
    from: TypeReference,
    step: StepKind<'_>,
) -> std::result::Result<Planned<StopStep>, Refusal> {
    let module = type_module(view, from)?;
    let image = &module.image;
    let base_name;
    let is_target;

    let step = match step {
        StepKind::Deref => Step::Deref,
        StepKind::Member(name) => Step::Member(name),
        StepKind::Index { available } => Step::Index { available },
        StepKind::Entry => {
            return Err(Refusal::new(
                ErrorKind::Type,
                "only a value a view presents as a map is indexed by key",
            ));
        }
        StepKind::Base(target) => {
            if target.image != from.image {
                return Err(Refusal::new(
                    ErrorKind::Type,
                    "a base class is in the same module as the class",
                ));
            }

            base_name = image
                .type_info(target)
                .map_or_else(|| Arc::from("?"), |info| Arc::clone(&info.name));
            is_target = move |id| {
                image.same_type(
                    TypeReference {
                        image: target.image,
                        id,
                    },
                    target,
                )
            };

            Step::Base(crate::debug_info::BaseTarget {
                name: &base_name,
                is_target: &is_target,
            })
        }
    };

    let planned = module
        .variables
        .plan_step(from.id, step)
        .map_err(|error| refusal(&error))?;

    Ok(Planned {
        result: planned.result().map(|id| TypeReference {
            image: module.loaded.image,
            id,
        }),
        consumed: planned.consumed(),
        step: StopStep::Provider {
            module: module.loaded.id,
            step: planned,
        },
    })
}

pub fn lookup_type_in(module: &RuntimeModule, query: &TypeQuery) -> TypeLookup {
    let candidates = module
        .image
        .types_named(&query.name)
        .into_iter()
        .filter_map(|reference| module.image.type_info(reference))
        .filter(|info| tag_matches(query.tag, &info.kind))
        .collect::<Vec<_>>();
    let mut found: Vec<(String, TypeReference)> = candidates
        .iter()
        .filter(|info| {
            !matches!(
                info.kind,
                TypeKind::Named { target: Some(target), .. }
                    if candidates.iter().any(|other| {
                        other.reference == target && other.name == info.name
                    })
            )
        })
        .map(|info| (definition(&module.image, info), info.reference))
        .collect();
    found.sort_by(|left, right| left.0.cmp(&right.0));
    found.dedup_by(|left, right| left.0 == right.0);

    match found.as_slice() {
        [] => TypeLookup::NotFound,
        [(_, ty)] => TypeLookup::Found(*ty),
        _ => TypeLookup::Ambiguous(
            found
                .into_iter()
                .map(|(definition, _)| definition)
                .collect(),
        ),
    }
}

impl<P: TargetRead> Scope for Frame<'_, P> {
    type Object = StopObject;
    type Step = StopStep;

    fn lookup(
        &self,
        name: &str,
        outermost: bool,
    ) -> std::result::Result<Lookup<StopObject>, Refusal> {
        if !outermost && let Some(found) = self.lookup_saved(name)? {
            return Ok(found);
        }

        if !outermost && let Some((module, address, selected)) = self.code {
            match module.variables.visible_object(address, selected, name) {
                Ok(key) => return Ok(object(module, key, true)),
                Err(Error::VariableNotFound(_)) if name == "$future" => {
                    if let Some(found) = self.polled_future(module, address, selected) {
                        return Ok(found);
                    }
                }
                Err(Error::VariableNotFound(_)) => {}
                Err(Error::AmbiguousVariable(_)) => {
                    return Ok(Lookup::Ambiguous(vec![name.to_owned()]));
                }
                Err(error) => return Err(refusal(&error)),
            }
        }

        if !outermost && let Some(found) = self.lookup_interpreted(name)? {
            return Ok(found);
        }

        // In an interpreted frame, never fall back to native C globals or
        // enumerators unless explicitly requested via `::name` or `module::name`.
        if !outermost
            && !name.contains("::")
            && matches!(self.resolved().scope, FrameScope::Interpreted { .. })
        {
            return Ok(Lookup::NotFound);
        }

        // Go code names what its own package has without the package.
        let packaged = (!outermost && !name.contains(['.', ':']))
            .then(|| self.go_package())
            .flatten()
            .map(|package| format!("{package}.{name}"));

        for name in packaged.as_deref().into_iter().chain([name]) {
            if let Some(global) = self.lookup_global(name)? {
                return Ok(global);
            }

            if let Some(found) = self.lookup_enumerator(name) {
                return Ok(found);
            }

            if let Some(found) = self.lookup_constant(name) {
                return Ok(found);
            }
        }

        Ok(Lookup::NotFound)
    }

    fn lookup_type(&self, query: &TypeQuery) -> TypeLookup {
        for module in self.modules() {
            match lookup_type_in(module, query) {
                TypeLookup::NotFound => {}
                found => return found,
            }
        }

        TypeLookup::NotFound
    }

    fn has_view(&self, ty: TypeReference) -> bool {
        self.view.views.enabled
            && crate::inspect::presentation::view_choice(&self.view, ty)
                .bound
                .as_ref()
                .is_some_and(|bound| bound.shape.has_elements() || bound.shape.has_text())
    }

    fn stands_for_container(&self, ty: TypeReference) -> bool {
        crate::view::stands_for_container(self, ty)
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

            (Err(_) | Ok(Planned { result: None, .. }), StepKind::Deref) => {
                crate::inspect::presentation::view_deref(&self.view, from).map_or(planned, Ok)
            }
            _ => planned,
        }
    }

    fn call_values(&self) -> Option<&crate::eval::target::CallValues> {
        self.call.as_ref()
    }

    fn dynamic_type(&self, name: &str) -> bool {
        self.interpreter_cast(name).is_some()
    }

    fn plan_dynamic(&self, step: StepKind<'_>) -> std::result::Result<StopStep, Refusal> {
        plan_interpreted(step)
    }

    fn register(&self, name: &str) -> Option<Register> {
        let name = match name {
            "pc" => "rip",
            "sp" => "rsp",
            "fp" => "rbp",
            other => other,
        };

        let registers = self.registers()?;
        let (number, value) = registers
            .registers
            .iter()
            .enumerate()
            .find(|(_, value)| value.register.name.as_ref() == name)?;
        let width = u8::try_from(value.register.bits.min(128)).ok()?;

        Some(Register {
            number: u16::try_from(number).ok()?,
            width,
        })
    }
}

pub(super) fn tuple_members(info: &TypeInfo) -> Option<Vec<Arc<str>>> {
    let TypeKind::Record { members, bases, .. } = &info.kind else {
        return None;
    };

    let prefix = match info.identity.as_ref()?.language {
        crate::SourceLanguage::Rust if info.name.starts_with('(') => "__",
        crate::SourceLanguage::Zig => "",
        _ => return None,
    };

    let positional = bases.is_empty()
        && members.iter().enumerate().all(|(position, member)| {
            !member.artificial
                && member.name.as_deref() == Some(format!("{prefix}{position}").as_str())
        });

    (positional && !members.is_empty()).then(|| {
        members
            .iter()
            .filter_map(|member| member.name.clone())
            .collect()
    })
}
