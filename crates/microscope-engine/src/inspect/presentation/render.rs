use crate::inspect::TargetView;
use std::sync::Arc;

use crate::debug_info::Located;
use crate::eval::error::ErrorKind;
use crate::eval::target::{Machine as _, Refusal, Stop};

use crate::eval::types::TypeSource;
use crate::model::ValueStorage;
use crate::runtime_model::{DynamicValue, HeldPlace, StoredValue};
use crate::view::run::Failure;
use crate::view::scan::Checkpoints;
use crate::{
    InspectedValue, Presentation, PresentedShape, Result, TypeInfo, TypeKind, TypeReference,
    ValueChild, ValueChildRelationship, ValueChildren, ValueChildrenReference, VariableState,
};

use crate::inspect::evaluation::{Place, StopMachine, StopPlace, ViewBound};

use crate::control::RuntimeModule;
use crate::target::traits::TargetRead;

const MAX_SUM_CHILDREN: u32 = 64;

use super::{
    Dynamic, Lent, MAX_DEPTH, Sum, built_in_presentation, coroutine_summary, failed, lent,
    member_name, one_type, polymorphic, present_as, present_as_shared, scan_key, stopped, trailing,
    typedef_chain, view_presentation, view_stop,
};

impl<'a, P: TargetRead> StopMachine<'a, '_, P> {
    pub fn presented(
        &mut self,
        mut value: InspectedValue,
    ) -> std::result::Result<InspectedValue, Stop> {
        let controller = self.frame.view;
        if !controller.views.enabled || self.depth >= MAX_DEPTH {
            return Ok(value);
        }

        let bound = value.type_info.as_ref().and_then(|info| {
            crate::inspect::presentation::view_choice(&controller, info.reference)
                .bound
                .clone()
        });
        if bound.is_none()
            && let VariableState::Available {
                value: crate::VariableValue::Address(_),
                dereference: crate::DereferenceState::Available(reference),
                text: None,
                ..
            } = &value.state
            && let crate::DereferenceReference {
                module,
                image,
                target_type,
                target: crate::model::DereferenceTarget::Address(address),
                ..
            } = &**reference
        {
            if address.get() == 0 {
                return Ok(value);
            }

            let target = TypeReference {
                image: *image,
                id: *target_type,
            };

            let place = StopPlace {
                module: *module,
                located: Located {
                    ty: *target_type,
                    storage: ValueStorage::Memory(*address),
                },
            };

            let (text, presentation) = self.pointee_text(target, place)?;

            if text.is_some() || presentation.is_some() {
                if let VariableState::Available {
                    text: state_text,
                    presentation: state_presentation,
                    ..
                } = &mut value.state
                {
                    *state_text = text.map(Arc::new);
                    *state_presentation = presentation.map(Arc::new);
                }

                return Ok(value);
            }
        }

        let (
            Some(type_info),
            VariableState::Available {
                presentation: None, ..
            },
        ) = (&value.type_info, &value.state)
        else {
            return Ok(value);
        };

        let Some(bound) = bound else {
            return self.built_in(value);
        };

        let Some(raw) = self.presented_place(type_info, &value.state) else {
            return Ok(value);
        };

        let this = StopPlace::of(&raw);
        let key = scan_key(&bound, type_info.reference.image, &this);
        let result = controller
            .views
            .scan(self.frame.stop_id, key, |checkpoints| {
                self.in_share(|machine| {
                    crate::view::run::present(&bound, machine, this.into(), checkpoints)
                })
            });
        let name = crate::view::name_of(&bound.view);
        let presented = match result {
            Ok(presented) => presented,
            Err(Failure::Problem(problem)) => return Ok(present_as(value, failed(name, problem))),
            Err(Failure::Debugger(error)) => return Err(Stop::Failed(error)),
        };

        let text = presented.text.clone();
        let mut value = present_as(value, view_presentation(name, &bound, &raw, presented));
        if let Some(text) = text
            && let VariableState::Available { text: slot, .. } = &mut value.state
        {
            *slot = Some(Arc::new(text));
        }

        Ok(value)
    }

    fn built_in(&mut self, value: InspectedValue) -> std::result::Result<InspectedValue, Stop> {
        if self.dynamic
            && let Some(dynamic) = self.dynamic(&value)?
        {
            return self.with_dynamic(value, dynamic);
        }

        if self.dynamic
            && let Some(presentation) = self.interpreter_pointer(&value)?
        {
            return Ok(present_as_shared(value, presentation));
        }

        let nil = matches!(
            &value.state,
            VariableState::Available {
                value: crate::VariableValue::Address(address),
                ..
            } if address.address.get() == 0
        );
        if let Some(type_info) = &value.type_info
            && self.is_go_pointer(type_info)
            && let Some(raw) = self.place_of(type_info, &value.state)
        {
            let pointee = if nil {
                Some(("nil".to_owned(), None))
            } else {
                self.pointee_summary(&value.state, "*")?
            };

            if let Some((summary, lent)) = pointee {
                let shape = if nil {
                    PresentedShape::Empty
                } else {
                    PresentedShape::Value
                };

                return Ok(present_as(
                    value,
                    built_in_presentation("Go pointers", shape, summary, &raw, lent),
                ));
            }
        }

        // Rust prints what a reference points to, without a sign of the
        // reference.
        if !nil
            && let Some(type_info) = &value.type_info
            && type_info.name.starts_with('&')
            && let Some(raw) = self.place_of(type_info, &value.state)
            && let Some((summary, lent)) = self.pointee_summary(&value.state, "")?
        {
            let shape = PresentedShape::Value;
            let shown = built_in_presentation("Rust references", shape, summary, &raw, lent);
            return Ok(present_as(value, shown));
        }

        if let Some(tuple) = self.rust_tuple(&value)? {
            return Ok(tuple);
        }

        if let Some(future) = self.coroutine(&value)? {
            return Ok(future);
        }

        let (
            Some(type_info),
            VariableState::Available {
                value:
                    crate::VariableValue::Variant {
                        active: Some(variant),
                        ..
                    },
                children: ValueChildren::Available(raw),
                presentation: None,
                ..
            },
        ) = (&value.type_info, &value.state)
        else {
            return Ok(value);
        };

        let (variant, raw) = (Arc::clone(variant), Arc::clone(raw));
        let language = type_info
            .identity
            .as_ref()
            .map(|identity| identity.language);
        let children = self.children_of(&raw)?;
        let members = trailing(&children, variant.members.len());
        let name = variant
            .name
            .clone()
            .or_else(|| match variant.members.as_ref() {
                [member] => member.name.clone(),
                _ => None,
            })
            .unwrap_or_else(|| Arc::from("<unnamed variant>"));
        let sum = Sum::of(language, &name, members, self)?;
        let shape = if sum.payload.is_some() {
            PresentedShape::Value
        } else {
            PresentedShape::Empty
        };

        let lent = sum
            .payload
            .as_ref()
            .and_then(|payload| lent(&payload.state));

        Ok(present_as(
            value,
            built_in_presentation("sum types", shape, sum.summary, &raw, lent),
        ))
    }

    fn interpreter_pointer(
        &mut self,
        value: &InspectedValue,
    ) -> std::result::Result<Option<Arc<Presentation>>, Stop> {
        let (
            Some(type_info),
            VariableState::Available {
                value: crate::VariableValue::Address(address),
                ..
            },
        ) = (&value.type_info, &value.state)
        else {
            return Ok(None);
        };

        let target = match typedef_chain(self, type_info.reference)
            .last()
            .map(|info| &info.kind)
        {
            Some(TypeKind::Pointer {
                target: Some(target),
                ..
            }) => *target,
            _ => return Ok(None),
        };

        if address.address.get() == 0 {
            return Ok(None);
        }

        let names: Vec<Arc<str>> = typedef_chain(self, target)
            .iter()
            .map(|info| Arc::clone(&info.name))
            .collect();

        self.interpreted_object(&names, address.address)
    }

    fn dynamic(&mut self, value: &InspectedValue) -> std::result::Result<Option<Dynamic>, Stop> {
        let Some(type_info) = &value.type_info else {
            return Ok(None);
        };

        let Some(this) = self.place_of(type_info, &value.state) else {
            return Ok(None);
        };

        let place = StopPlace::of(&this);
        let language = typedef_chain(self, type_info.reference)
            .iter()
            .find_map(|info| info.identity.as_ref().map(|identity| identity.language));

        match language {
            Some(crate::SourceLanguage::Cpp) => self.cpp_dynamic(type_info, &place),
            Some(crate::SourceLanguage::Rust) => self.rust_dynamic(type_info, &this),
            Some(crate::SourceLanguage::Go) => Ok(self.go_dynamic(type_info, &place)),
            _ => Ok(None),
        }
    }

    fn word(&mut self, address: u64) -> std::result::Result<u64, Stop> {
        let bytes = self.read(address, 8)?;
        Ok(u64::from_le_bytes(bytes.try_into().map_err(|_| {
            Stop::Refused(Refusal::new(
                crate::ExpressionErrorKind::Unsupported,
                "a short read",
            ))
        })?))
    }

    fn module_at(&self, address: u64) -> Option<(&'a RuntimeModule, crate::ImageAddress)> {
        let view: TargetView<'a, P> = self.frame.view;
        view.modules.values().find_map(|module| {
            let image = module
                .loaded
                .image_address(crate::VirtualAddress::new(address))
                .ok()?;
            // A library in macOS's shared cache keeps its data away from its code.
            let holds = module.image.contains_address(image)
                || module
                    .image
                    .sections()
                    .iter()
                    .any(|section| section.range.contains(image));
            holds.then_some((module, image))
        })
    }

    fn cpp_dynamic(
        &mut self,
        type_info: &TypeInfo,
        place: &StopPlace,
    ) -> std::result::Result<Option<Dynamic>, Stop> {
        if !polymorphic(self, type_info.reference, 0) {
            return Ok(None);
        }

        let ValueStorage::Memory(address) = place.located.storage else {
            return Ok(None);
        };

        let address = address.get();
        let vptr = self.word(address)?;
        let Some((module, image)) = self.module_at(vptr) else {
            return Ok(None);
        };

        let Some((class, group)) = module.image.vtable_class(image) else {
            return Ok(None);
        };

        let offset_to_top = self.word(vptr.wrapping_sub(16))?.cast_signed();
        let Some(whole) = address.checked_add_signed(offset_to_top) else {
            return Ok(None);
        };

        let primary = module
            .loaded
            .load_bias
            .wrapping_load(group)
            .get()
            .wrapping_add(16);
        if self.word(whole)? != primary {
            return Ok(None);
        }

        let Some(ty) = one_type(&module.image, &class) else {
            return Ok(None);
        };

        if whole == address && module.image.same_type(ty, type_info.reference) {
            return Ok(None);
        }

        Ok(Some(Dynamic::at(module, ty, whole)))
    }

    fn rust_dynamic(
        &mut self,
        type_info: &TypeInfo,
        this: &ValueChildrenReference,
    ) -> std::result::Result<Option<Dynamic>, Stop> {
        let TypeKind::Record { members, .. } = &type_info.kind else {
            return Ok(None);
        };

        let points_to_dyn = members
            .iter()
            .find(|member| member.name.as_deref() == Some("pointer"))
            .and_then(|pointer| self.type_info(pointer.type_ref))
            .and_then(|info| match info.kind {
                TypeKind::Pointer {
                    target: Some(target),
                    ..
                } => self.type_info(target),
                _ => None,
            })
            .is_some_and(|target| target.name.trim_start_matches('(').starts_with("dyn "));
        if !points_to_dyn {
            return Ok(None);
        }

        let children = self.stored_children(this)?;
        let address = |name: &str| {
            children
                .iter()
                .filter(|child| member_name(child) == Some(name))
                .find_map(|child| match &child.state {
                    VariableState::Available {
                        value: crate::VariableValue::Address(value),
                        ..
                    } => Some(value.address.get()),
                    _ => None,
                })
        };
        let (Some(data), Some(table)) = (address("pointer"), address("vtable")) else {
            return Ok(None);
        };

        let Some((module, image)) = self.module_at(table) else {
            return Ok(None);
        };
        if let Some(ty) = module.image.trait_object_type(image) {
            return Ok(Some(Dynamic::at(module, ty, data)));
        }

        let method = self.word(table.wrapping_add(crate::ModuleImage::FIRST_METHOD))?;
        Ok(self.module_at(method).and_then(|(module, image)| {
            let ty = module.image.trait_object_type(image)?;
            Some(Dynamic::at(module, ty, data))
        }))
    }

    fn go_dynamic(&mut self, type_info: &TypeInfo, place: &StopPlace) -> Option<Dynamic> {
        let (_, record) = crate::eval::types::representation(self, type_info.reference).ok()?;
        let TypeKind::Record { .. } = &record.kind else {
            return None;
        };

        let name = Arc::clone(&record.name);
        crate::eval::types::interface_type_field(&name)?;

        let whole = self.whole(place)?;
        let stored = match &whole {
            ValueStorage::Memory(address) => StoredValue::Memory(*address),
            ValueStorage::Bytes {
                raw, start, end, ..
            } => StoredValue::Bytes(raw.get(*start..*end)?),
            _ => return None,
        };

        let Some(Ok(held)) = self.frame.runtime_dynamic(place.module, &name, stored) else {
            return None;
        };

        let DynamicValue::Held {
            descriptor,
            offset,
            place: held,
        } = held
        else {
            return Some(Dynamic::Nil);
        };

        let (module, _) = self.module_at(descriptor.get())?;
        let ty = module.image.go_runtime_type(offset)?;

        match (held, &whole) {
            (HeldPlace::Memory(address), _) => Some(Dynamic::at(module, ty, address.get())),
            (
                HeldPlace::Within(within),
                ValueStorage::Bytes {
                    source, raw, start, ..
                },
            ) => {
                let size = self.type_info(ty)?.byte_size?;
                let begin = start.checked_add(usize::try_from(within).ok()?)?;
                let finish = begin.checked_add(usize::try_from(size).ok()?)?;
                (finish <= raw.len()).then(|| Dynamic::Value {
                    ty,
                    place: StopPlace {
                        module: module.loaded.id,
                        located: Located {
                            ty: ty.id,
                            storage: ValueStorage::Bytes {
                                source: source.clone(),
                                raw: Arc::clone(raw),
                                start: begin,
                                end: finish,
                                address: None,
                            },
                        },
                    },
                })
            }
            (HeldPlace::Within(_), _) => None,
        }
    }

    fn with_dynamic(
        &mut self,
        value: InspectedValue,
        dynamic: Dynamic,
    ) -> std::result::Result<InspectedValue, Stop> {
        let Some(raw) = value
            .type_info
            .as_ref()
            .and_then(|info| self.place_of(info, &value.state))
        else {
            return Ok(value);
        };

        let (shape, summary, lent) = match dynamic {
            Dynamic::Nil => (PresentedShape::Empty, "nil".to_owned(), None),
            Dynamic::Value { ty, place } => {
                let module = self.module(place.module)?;
                let stored = self.materialize(module, &place.located)?;
                let presented = self.nested(self.depth + 1).presented(stored)?;
                let name = self
                    .type_info(ty)
                    .map_or_else(|| "<unknown type>".to_owned(), |info| info.name.to_string());
                let go = self
                    .type_info(ty)
                    .and_then(|info| info.identity.as_deref())
                    .is_some_and(|identity| identity.language == crate::SourceLanguage::Go);
                let pointee = if go {
                    self.pointee_summary(&presented.state, "*")?
                } else {
                    None
                };

                let (shown, lent) = match pointee {
                    Some((pointee, lent_by_pointee)) => {
                        (pointee, lent_by_pointee.or_else(|| lent(&presented.state)))
                    }
                    None => (
                        match self.record_summary(&presented.state, 0)? {
                            Some(fields) => fields,
                            None => crate::view::summary::value(
                                presented.type_info.as_ref(),
                                &presented.state,
                            ),
                        },
                        lent(&presented.state),
                    ),
                };

                (PresentedShape::Dynamic, format!("{name} {shown}"), lent)
            }
        };

        Ok(present_as(
            value,
            built_in_presentation("dynamic types", shape, summary, &raw, lent),
        ))
    }

    fn record_summary(
        &mut self,
        state: &VariableState,
        depth: usize,
    ) -> std::result::Result<Option<String>, Stop> {
        let VariableState::Available {
            value: crate::VariableValue::Record,
            children: ValueChildren::Available(reference),
            presentation: None,
            text: None,
            ..
        } = state
        else {
            return Ok(None);
        };

        let reference = Arc::clone(reference);
        let mut parts = Vec::new();
        self.record_members(&reference, depth, &mut parts)?;

        let mut line = String::from("{");
        for (index, part) in parts.iter().enumerate() {
            if line.chars().count() > crate::view::summary::MAX_CHARACTERS {
                line.push_str(", …");
                break;
            }

            if index > 0 {
                line.push_str(", ");
            }

            line.push_str(part);
        }

        line.push('}');

        Ok(Some(line))
    }

    fn pointee_summary(
        &mut self,
        state: &VariableState,
        sign: &str,
    ) -> std::result::Result<Option<(String, Option<Lent>)>, Stop> {
        let VariableState::Available {
            value: crate::VariableValue::Address(address),
            dereference: crate::DereferenceState::Available(reference),
            ..
        } = state
        else {
            return Ok(None);
        };

        let crate::DereferenceReference {
            module,
            target_type,
            target: crate::model::DereferenceTarget::Address(target),
            ..
        } = &**reference
        else {
            return Ok(None);
        };

        if address.address.get() == 0 {
            return Ok(Some(("nil".to_owned(), None)));
        }

        let place = Located {
            ty: *target_type,
            storage: crate::model::ValueStorage::Memory(*target),
        };

        let module = self.module(*module)?;
        let pointee = self.materialize(module, &place)?;
        let presented = self.nested(self.depth + 1).presented(pointee.clone())?;
        if let VariableState::Available {
            presentation: Some(presentation),
            ..
        } = &presented.state
            && presentation.shape != PresentedShape::Raw
        {
            return Ok(Some((
                format!("{sign}{}", presentation.summary),
                lent(&presented.state),
            )));
        }

        match &presented.state {
            VariableState::Available {
                text: Some(text), ..
            } if sign.is_empty() => Ok(Some((crate::view::summary::quoted(text), None))),
            VariableState::Available {
                value: crate::VariableValue::Scalar(_),
                ..
            } if sign.is_empty() => {
                let info = presented.type_info.as_ref();
                let number = crate::view::summary::value(info, &presented.state);
                Ok(Some((number, None)))
            }
            _ => Ok(self
                .record_summary(&pointee.state, 0)?
                .map(|fields| (format!("{sign}{fields}"), lent(&pointee.state)))),
        }
    }

    fn coroutine(
        &mut self,
        value: &InspectedValue,
    ) -> std::result::Result<Option<InspectedValue>, Stop> {
        let (
            Some(type_info),
            VariableState::Available {
                value:
                    crate::VariableValue::Variant {
                        discriminant: Some(discriminant),
                        active: Some(variant),
                    },
                children: ValueChildren::Available(raw),
                presentation: None,
                ..
            },
        ) = (&value.type_info, &value.state)
        else {
            return Ok(None);
        };

        let image = Arc::clone(&self.module(raw.module)?.image);
        let Some(Ok(coroutine)) = image.coroutine(type_info.reference.id) else {
            return Ok(None);
        };

        let number = match discriminant {
            crate::IntegerValue::Unsigned(number) => u64::try_from(*number).ok(),
            crate::IntegerValue::Signed(number) => u64::try_from(*number).ok(),
        };

        let Some(state) = number.and_then(|number| coroutine.state(number)) else {
            return Ok(None);
        };

        let (variant, raw) = (Arc::clone(variant), Arc::clone(raw));
        let children = self.children_of(&raw)?;
        let [record] = trailing(&children, variant.members.len()) else {
            return Ok(None);
        };

        let fields = match &record.state {
            VariableState::Available {
                children: ValueChildren::Available(reference),
                ..
            } => {
                let reference = Arc::clone(reference);
                self.children_of(&reference)?
            }
            _ => Vec::new(),
        };

        let held = if state.kind == crate::CoroutineStateKind::Unresumed
            || coroutine.kind != crate::CoroutineKind::AsyncFunction
        {
            fields.len()
        } else {
            fields.len().saturating_sub(coroutine.captures.len())
        };

        let kept = fields
            .iter()
            .take(held)
            .enumerate()
            .filter(|(_, field)| member_name(field).is_some_and(|name| !name.starts_with("__")))
            .collect::<Vec<_>>();
        let shown = kept
            .iter()
            .map(|(_, field)| {
                format!(
                    "{}: {}",
                    member_name(field).unwrap_or("<anonymous>"),
                    crate::view::summary::value(Some(&field.type_info), &field.state)
                )
            })
            .collect::<Vec<_>>();
        let summary = coroutine_summary(&image, state, &shown);

        let picked = kept
            .iter()
            .map(|(index, _)| *index as u64)
            .collect::<Arc<[u64]>>();
        let mut presentation = built_in_presentation(
            "Rust coroutines",
            PresentedShape::Value,
            summary,
            &raw,
            lent(&record.state).map(|(inner, _)| (inner, picked.len() as u64)),
        );

        if let ValueChildren::Available(reference) = &mut presentation.children {
            let reference = Arc::make_mut(reference);
            if let Some(view) = &mut reference.view {
                view.picked = Some(picked);
            }
        }

        Ok(Some(present_as(value.clone(), presentation)))
    }

    fn rust_tuple(
        &mut self,
        value: &InspectedValue,
    ) -> std::result::Result<Option<InspectedValue>, Stop> {
        let (
            Some(type_info),
            VariableState::Available {
                value: crate::VariableValue::Record,
                children: ValueChildren::Available(reference),
                presentation: None,
                ..
            },
        ) = (&value.type_info, &value.state)
        else {
            return Ok(None);
        };

        let Some(identity) = type_info.identity.as_ref() else {
            return Ok(None);
        };

        if identity.language != crate::SourceLanguage::Rust || reference.total() == 0 {
            return Ok(None);
        }

        let reference = Arc::clone(reference);
        let children = self.children_of(&reference)?;
        let positional = !children.is_empty()
            && children.iter().enumerate().all(|(index, child)| {
                matches!(&child.relationship, ValueChildRelationship::Member(member)
                    if !member.artificial
                        && member.name.as_deref() == Some(format!("__{index}").as_str()))
            });

        if !positional {
            return Ok(None);
        }

        let fields = children
            .iter()
            .map(|child| crate::view::summary::value(Some(&child.type_info), &child.state))
            .collect::<Vec<_>>()
            .join(", ");

        let name = if type_info.name.starts_with('(') {
            ""
        } else {
            identity.base.as_ref()
        };

        let summary = format!("{name}({fields})");

        Ok(Some(present_as(
            value.clone(),
            built_in_presentation(
                crate::model::RUST_TUPLES,
                PresentedShape::Value,
                summary,
                &reference,
                lent(&value.state),
            ),
        )))
    }

    fn is_go_pointer(&self, type_info: &TypeInfo) -> bool {
        let chain = typedef_chain(self, type_info.reference);
        chain.iter().any(|info| {
            info.identity
                .as_ref()
                .is_some_and(|identity| identity.language == crate::SourceLanguage::Go)
        }) && chain.last().is_some_and(|info| {
            matches!(
                info.kind,
                TypeKind::Pointer {
                    target: Some(_),
                    ..
                }
            )
        })
    }

    fn record_members(
        &mut self,
        reference: &ValueChildrenReference,
        depth: usize,
        parts: &mut Vec<String>,
    ) -> std::result::Result<(), Stop> {
        if depth > 4 || parts.len() >= crate::view::summary::MAX_ELEMENTS {
            return Ok(());
        }

        for child in self.children_of(reference)? {
            match &child.relationship {
                ValueChildRelationship::Base(_) => {
                    if let VariableState::Available {
                        children: ValueChildren::Available(base),
                        ..
                    } = &child.state
                    {
                        let base = Arc::clone(base);
                        self.record_members(&base, depth + 1, parts)?;
                    }
                }
                ValueChildRelationship::Member(member) if !member.artificial => {
                    parts.push(format!(
                        "{}: {}",
                        member.name.as_deref().unwrap_or("<anonymous>"),
                        crate::view::summary::value(Some(&child.type_info), &child.state)
                    ));
                }
                _ => {}
            }
        }

        Ok(())
    }

    fn stored_children(
        &mut self,
        reference: &ValueChildrenReference,
    ) -> std::result::Result<Vec<ValueChild>, Stop> {
        if reference.total == 0 {
            return Ok(Vec::new());
        }

        let module = self.module(reference.module)?;
        let mut runtime = self.frame.runtime(module);
        let limit = u32::try_from(reference.total.min(u64::from(MAX_SUM_CHILDREN)))
            .unwrap_or(MAX_SUM_CHILDREN);
        let page = module
            .variables
            .value_children(reference, 0, limit, &mut runtime, self.budget)
            .map_err(Stop::Failed)?;

        Ok(page.children.to_vec())
    }

    pub(super) fn children_of(
        &mut self,
        reference: &ValueChildrenReference,
    ) -> std::result::Result<Vec<ValueChild>, Stop> {
        let mut children = self.stored_children(reference)?;
        let mut machine = self.nested(self.depth + 1);

        for child in &mut children {
            let state = std::mem::replace(
                &mut child.state,
                VariableState::Unavailable(crate::VariableUnavailableReason::EvaluationLimit),
            );
            machine.dynamic = !matches!(child.relationship, ValueChildRelationship::Base(_));
            let presented =
                machine.presented(machine.finish(Some(child.type_info.clone()), state))?;
            child.state = presented.state;
        }

        Ok(children)
    }

    pub fn in_share<T>(&mut self, run: impl FnOnce(&mut StopMachine<'_, '_, P>) -> T) -> T {
        if self.depth > 0 {
            return run(&mut self.nested(self.depth + 1));
        }

        let mut share = self.budget.share();
        let result = {
            let mut machine = StopMachine::new(self.frame, &mut share, self.interruptible);
            machine.depth = self.depth + 1;
            run(&mut machine)
        };

        self.budget.absorb(share.usage());
        result
    }

    fn presented_place(
        &self,
        type_info: &TypeInfo,
        state: &VariableState,
    ) -> Option<Arc<ValueChildrenReference>> {
        match state {
            VariableState::Available {
                value: crate::VariableValue::Slice { .. },
                ..
            } => self.storage_of(type_info, state),
            state => self.place_of(type_info, state),
        }
    }

    fn place_of(
        &self,
        type_info: &TypeInfo,
        state: &VariableState,
    ) -> Option<Arc<ValueChildrenReference>> {
        let VariableState::Available { children, .. } = state else {
            return None;
        };

        if let ValueChildren::Available(reference) = children {
            return Some(Arc::clone(reference));
        }

        self.storage_of(type_info, state)
    }

    fn storage_of(
        &self,
        type_info: &TypeInfo,
        state: &VariableState,
    ) -> Option<Arc<ValueChildrenReference>> {
        let VariableState::Available { source, raw, .. } = state else {
            return None;
        };

        let storage = match (source, raw) {
            (crate::VariableValueSource::Memory(address), _) => ValueStorage::Memory(*address),
            (source, Some(raw)) => ValueStorage::Bytes {
                source: source.clone(),
                raw: Arc::clone(raw),
                start: 0,
                end: raw.len(),
                address: None,
            },
            _ => return None,
        };

        let module = self.frame.view.module_of(type_info.reference)?;
        let context = self.context(module);

        Some(Arc::new(ValueChildrenReference {
            stop_id: context.stop_id,
            context: context.context,
            frame: context.frame,
            module: context.module,
            image: context.image,
            context_address: context.address,
            target_type: type_info.reference.id,
            storage,
            total: 0,
            active_variant: None,
            view: None,
            placement: None,
        }))
    }

    fn pointee_text(
        &mut self,
        ty: TypeReference,
        place: StopPlace,
    ) -> std::result::Result<(Option<crate::TextSummary>, Option<Presentation>), Stop> {
        let Some(bound) = crate::inspect::presentation::view_choice(&self.frame.view, ty)
            .bound
            .clone()
        else {
            return Ok((None, None));
        };

        if !bound.shape.has_text() {
            return Ok((None, None));
        }

        let result = self.in_share(|machine| {
            crate::view::run::present(&bound, machine, place.into(), &mut Checkpoints::default())
        });

        match result {
            Ok(presented) => Ok((presented.text, None)),
            Err(Failure::Problem(problem)) => Ok((
                None,
                Some(failed(crate::view::name_of(&bound.view), problem)),
            )),
            Err(Failure::Debugger(error)) => Err(Stop::Failed(error)),
        }
    }

    pub fn view_element(
        &mut self,
        bound: &Arc<ViewBound>,
        from: &StopPlace,
        index: i128,
    ) -> std::result::Result<Place, Stop> {
        let controller = self.frame.view;
        let stop = self.frame.stop_id;
        let key = scan_key(bound, self.module(from.module)?.loaded.image, from);
        let mut machine = self.nested(self.depth);

        controller
            .views
            .scan(stop, key, |checkpoints| {
                crate::view::run::element_place(
                    bound,
                    &mut machine,
                    from.clone().into(),
                    index,
                    checkpoints,
                )
            })
            .map_err(|failure| view_stop(failure, bound, ErrorKind::Unsupported))
    }

    pub fn view_presented(
        &mut self,
        bound: &Arc<ViewBound>,
        from: &StopPlace,
    ) -> std::result::Result<Place, Stop> {
        let mut machine = self.nested(self.depth);

        crate::view::run::presented_place(bound, &mut machine, from.clone().into())
            .map_err(|failure| view_stop(failure, bound, ErrorKind::Type))
    }

    pub fn view_tuple(
        &mut self,
        bound: &Arc<ViewBound>,
        from: &StopPlace,
    ) -> std::result::Result<Option<Vec<Place>>, Stop> {
        let mut machine = self.nested(self.depth);

        crate::view::run::tuple_places(bound, &mut machine, from.clone().into())
            .map_err(|failure| view_stop(failure, bound, ErrorKind::Type))
    }

    pub fn view_entry_place(
        &mut self,
        bound: &Arc<ViewBound>,
        from: &StopPlace,
        key: &crate::eval::target::Key,
    ) -> std::result::Result<Option<Place>, Stop> {
        let controller = self.frame.view;
        let stop = self.frame.stop_id;
        let scan = scan_key(bound, self.module(from.module)?.loaded.image, from);
        let mut machine = self.nested(self.depth);

        controller
            .views
            .scan(stop, scan, |checkpoints| {
                crate::view::run::entry_place(
                    bound,
                    &mut machine,
                    from.clone().into(),
                    key,
                    checkpoints,
                )
            })
            .map_err(|failure| view_stop(failure, bound, ErrorKind::Type))
    }

    pub fn view_of(&self, at: &StopPlace) -> std::result::Result<Option<Arc<ViewBound>>, Stop> {
        let controller = self.frame.view;
        if !controller.views.enabled {
            return Ok(None);
        }

        let ty = TypeReference {
            image: self.module(at.module)?.loaded.image,
            id: at.located.ty,
        };

        Ok(crate::inspect::presentation::view_choice(&controller, ty)
            .bound
            .clone())
    }

    pub fn view_capacity(&mut self, at: &StopPlace) -> std::result::Result<Option<u64>, Stop> {
        let Some(bound) = self.view_of(at)? else {
            return Ok(None);
        };

        let mut machine = self.nested(self.depth);

        crate::view::run::capacity(&bound, &mut machine, at.clone().into())
            .map_err(|failure| view_stop(failure, &bound, ErrorKind::Type))
    }

    pub fn view_text_span(
        &mut self,
        at: &StopPlace,
    ) -> std::result::Result<Option<(u64, Option<u64>)>, Stop> {
        let Some(bound) = self.view_of(at)? else {
            return Ok(None);
        };

        if !bound.shape.has_text() {
            return Ok(None);
        }

        let mut machine = self.nested(self.depth);

        crate::view::run::text_span(&bound, &mut machine, at.clone().into())
            .map_err(|failure| view_stop(failure, &bound, ErrorKind::Type))
    }

    pub fn view_length(&mut self, at: &StopPlace) -> std::result::Result<Option<u64>, Stop> {
        let controller = self.frame.view;
        if !controller.views.enabled {
            return Ok(None);
        }

        let ty = TypeReference {
            image: self.module(at.module)?.loaded.image,
            id: at.located.ty,
        };

        let Some(bound) = crate::inspect::presentation::view_choice(&controller, ty)
            .bound
            .clone()
        else {
            return Ok(None);
        };

        let stop = self.frame.stop_id;
        let key = scan_key(&bound, ty.image, at);
        let mut machine = self.nested(self.depth);

        controller
            .views
            .scan(stop, key, |checkpoints| {
                crate::view::run::length(&bound, &mut machine, at.clone().into(), checkpoints)
            })
            .map(Some)
            .map_err(|failure| view_stop(failure, &bound, ErrorKind::Type))
    }

    pub fn present_state(
        &mut self,
        type_info: Option<TypeInfo>,
        state: &mut VariableState,
    ) -> Result<()> {
        let read = std::mem::replace(
            state,
            VariableState::Unavailable(crate::VariableUnavailableReason::EvaluationLimit),
        );

        *state = match self.presented(self.finish(type_info, read)) {
            Ok(value) => value.state,
            Err(Stop::Missing(missing)) => *missing,
            Err(stop) => return Err(stopped(stop)),
        };

        Ok(())
    }
}
