use std::sync::Arc;

use crate::debug_info::Located;
use crate::eval::error::ErrorKind;
use crate::eval::target::{
    Key, Loaded, Machine, Refusal, Register, Rules, StepKind, Stop, TextSpan,
};

use crate::eval::types::TypeSource;
use crate::inspection::InspectionBudget;
use crate::model::{DereferenceTarget, ValueStorage};
use crate::{
    AddressValue, ByteOrder, DereferenceReference, DereferenceState, DereferenceUnavailableReason,
    Error, ImageAddress, InspectedValue, ModuleId, TextCompletion, TextSummary, TypeInfo,
    TypeReference, ValueChildren, VariableState, VariableUnavailableReason, VariableValue,
    VariableValueSource, VirtualAddress,
};

use crate::inspect::frames::FrameRegisters;
use crate::inspect::inspection::{global_context_address, variable_context};
use crate::inspect::interpreted_values::interpreted_key;

use crate::control::RuntimeModule;
use crate::target::traits::TargetRead;

use super::{
    Frame, ObjectRef, Place, StopObject, StopPlace, StopStep, plan_in, refusal, tuple_members,
    type_module,
};

/// Periodically checks `run_control_waiting` when `interruptible` so long
/// evaluations yield to incoming resume/stop requests.
pub struct StopMachine<'a, 'b, P: TargetRead> {
    pub frame: &'b Frame<'a, P>,
    pub budget: &'b mut InspectionBudget,

    pub depth: u8,

    pub interruptible: bool,

    pub dynamic: bool,
}

pub const INTERRUPT_INTERVAL: u32 = 64;

impl<'a, 'b, P: TargetRead> StopMachine<'a, 'b, P> {
    pub const fn new(
        frame: &'b Frame<'a, P>,
        budget: &'b mut InspectionBudget,
        interruptible: bool,
    ) -> Self {
        Self {
            frame,
            budget,
            depth: 0,
            interruptible,
            dynamic: true,
        }
    }

    pub const fn nested(&mut self, depth: u8) -> StopMachine<'a, '_, P> {
        let mut machine = StopMachine::new(self.frame, self.budget, self.interruptible);
        machine.depth = depth;
        machine
    }

    pub fn module(&self, id: ModuleId) -> std::result::Result<&'a RuntimeModule, Stop> {
        self.frame
            .module(id)
            .ok_or_else(|| Stop::Failed(Error::ModuleNotLoaded(id)))
    }

    fn address(&self, module: &RuntimeModule) -> Option<ImageAddress> {
        global_context_address(self.frame.resolved, module)
    }

    pub fn context(&self, module: &RuntimeModule) -> crate::debug_info::VariableContext {
        variable_context(
            self.frame.stop_id,
            self.frame.root.context,
            self.frame.resolved.id,
            module,
            self.address(module),
        )
    }

    pub fn materialize(
        &mut self,
        module: &'a RuntimeModule,
        located: &Located,
    ) -> std::result::Result<InspectedValue, Stop> {
        let context = self.context(module);
        let mut runtime = self.frame.runtime(module);

        module
            .variables
            .materialize(located, context, &mut runtime, self.budget)
            .map_err(Stop::Failed)
    }

    /// Where a value is. An optimized build can split it over registers and
    /// memory, and then this has its bytes in one piece.
    pub fn whole(&mut self, place: &StopPlace) -> Option<ValueStorage> {
        let module = self.module(place.module).ok()?;
        let mut runtime = self.frame.runtime(module);
        module
            .variables
            .whole(&place.located, &mut runtime, self.budget)
    }

    fn accessed(
        accessed: crate::debug_info::Accessed,
        module: ModuleId,
    ) -> std::result::Result<StopPlace, Stop> {
        accessed
            .map(|located| StopPlace { module, located })
            .map_err(Stop::missing)
    }

    fn memory_module(&self) -> std::result::Result<&'a RuntimeModule, Stop> {
        self.frame.modules().next().ok_or_else(|| {
            Stop::Refused(Refusal::new(ErrorKind::Unsupported, "no module is loaded"))
        })
    }
}

impl<P: TargetRead> TypeSource for StopMachine<'_, '_, P> {
    fn type_info(&self, ty: TypeReference) -> Option<&TypeInfo> {
        self.frame.type_info(ty)
    }

    fn pointer_size(&self) -> u8 {
        self.frame.pointer_size()
    }

    fn byte_order(&self) -> ByteOrder {
        self.frame.byte_order()
    }

    fn target(&self) -> crate::TargetDescription {
        self.frame.target()
    }

    fn c_base_type(&self, ty: crate::CBaseType) -> Option<crate::BaseType> {
        self.frame.c_base_type(ty)
    }

    fn same_type(&self, left: TypeReference, right: TypeReference) -> bool {
        self.frame.same_type(left, right)
    }
}

impl<P: TargetRead> Machine for StopMachine<'_, '_, P> {
    type Object = StopObject;
    type Step = StopStep;
    type Place = Place;

    fn charge(&mut self) -> std::result::Result<(), Stop> {
        self.budget
            .consume_expression_work(1)
            .map_err(|exhaustion| Stop::missing(VariableState::Unavailable(exhaustion.into())))?;

        let charges = self.frame.charges.get().wrapping_add(1);
        self.frame.charges.set(charges);
        if self.interruptible
            && charges.is_multiple_of(INTERRUPT_INTERVAL)
            && self.frame.view.is_interrupted()
        {
            return Err(Stop::Failed(Error::Interrupted));
        }

        Ok(())
    }

    fn locate(&mut self, object: &StopObject) -> std::result::Result<Place, Stop> {
        let module = self.module(object.module)?;
        let address = self.address(module);
        let key = match object.key {
            ObjectRef::Data(key) => key,
            ObjectRef::Saved { ty, address } => {
                return Ok(Place::Native(StopPlace {
                    module: object.module,
                    located: Located {
                        ty,
                        storage: ValueStorage::Memory(address),
                    },
                }));
            }
            ObjectRef::Interpreted {
                runtime,
                frame,
                name,
            } => return self.interpreted_name(runtime, frame, name),
        };

        let mut runtime = self.frame.runtime(module);
        let accessed = module
            .variables
            .locate(key, address, &mut runtime, self.budget)
            .map_err(Stop::Failed)?;
        Self::accessed(accessed, object.module).map(Place::Native)
    }

    fn check_indices(&self, step: &StopStep, indices: &[i128]) -> std::result::Result<(), Stop> {
        match step {
            StopStep::Provider { step, .. } => step
                .check_indices(indices)
                .map_err(|error| Stop::Refused(refusal(&error))),
            StopStep::Element(_)
            | StopStep::Entry(_)
            | StopStep::Presented(_)
            | StopStep::Global(_)
            | StopStep::Attribute(_)
            | StopStep::Item => Ok(()),
        }
    }

    fn step(
        &mut self,
        from: &Place,
        step: &StopStep,
        indices: &[i128],
    ) -> std::result::Result<Place, Stop> {
        if let StopStep::Attribute(name) = step {
            return self
                .interpreted_step(from, crate::runtime_model::InterpretedStep::Attribute(name));
        }

        let from = from.native()?;

        let (module_id, step) = match step {
            StopStep::Provider { module, step } => (*module, step),
            StopStep::Element(bound) => {
                let [index] = indices else {
                    return Err(Stop::Refused(Refusal::new(
                        ErrorKind::Type,
                        "a view's elements take one index",
                    )));
                };

                return self.view_element(bound, from, *index);
            }
            StopStep::Global(object) => return self.locate(object),
            StopStep::Presented(bound) => return self.view_presented(bound, from),
            StopStep::Entry(_) | StopStep::Item => {
                return Err(Stop::Refused(Refusal::new(
                    ErrorKind::Type,
                    "a map's entries are found by key",
                )));
            }
            StopStep::Attribute(_) => {
                return Err(Stop::Failed(Error::internal(
                    "attributes are stepped above",
                )));
            }
        };

        let module = self.module(module_id)?;
        let address = self.address(module);
        let mut runtime = self.frame.runtime(module);
        let accessed = module
            .variables
            .apply(
                &from.located,
                step,
                indices,
                address,
                &mut runtime,
                self.budget,
            )
            .map_err(|error| match error {
                Error::ValueIndexOutOfBounds { .. } => Stop::Refused(refusal(&error)),
                error => Stop::Failed(error),
            })?;

        Self::accessed(accessed, module_id).map(Place::Native)
    }

    fn place_at(&mut self, address: u64, ty: TypeReference) -> std::result::Result<Place, Stop> {
        let module = type_module(&self.frame.view, ty).map_err(Stop::Refused)?;
        Ok(Place::Native(StopPlace {
            module: module.loaded.id,
            located: Located {
                ty: ty.id,
                storage: ValueStorage::Memory(VirtualAddress::new(address)),
            },
        }))
    }

    fn address(&self, at: &Place) -> std::result::Result<u64, Stop> {
        let at = match at {
            Place::Native(at) => at,
            Place::Interpreted { runtime, object } => {
                return self.interpreted_address(*runtime, *object);
            }
            Place::Computed {
                value: crate::runtime_model::InterpretedComputed::Number(number),
                ..
            } => return Ok(number.address.get()),
            Place::Computed { .. } => {
                return Err(Stop::Refused(Refusal::new(
                    ErrorKind::NotAnLvalue,
                    "the computed value has no address",
                )));
            }
        };

        let not_in_memory = |where_: &str| {
            Stop::Refused(Refusal::new(
                ErrorKind::NotAnLvalue,
                format!("the value is {where_}, which has no address"),
            ))
        };

        match &at.located.storage {
            ValueStorage::Memory(address)
            | ValueStorage::Bytes {
                address: Some(address),
                ..
            } => Ok(address.get()),
            ValueStorage::Bytes {
                source: VariableValueSource::Register(register),
                ..
            } => Err(not_in_memory(&format!("in register {}", register.name))),
            ValueStorage::Bytes {
                source: VariableValueSource::Constant,
                ..
            } => Err(not_in_memory("a constant")),

            ValueStorage::Bytes {
                source: VariableValueSource::Composite,
                ..
            }
            | ValueStorage::Composite(_) => Err(not_in_memory("split across several places")),
            ValueStorage::Bytes { .. } => Err(not_in_memory("computed")),
            ValueStorage::ImplicitPointer { .. } => {
                Err(not_in_memory("optimized into its referent"))
            }
        }
    }

    fn load(&mut self, at: &Place) -> std::result::Result<VariableValue, Stop> {
        let at = at.native()?;
        let module = self.module(at.module)?;
        let context = self.context(module);
        let mut runtime = self.frame.runtime(module);

        module
            .variables
            .load(&at.located, context, &mut runtime, self.budget)
            .map_err(Stop::Failed)?
            .map_err(Stop::missing)
    }

    fn read(&mut self, address: u64, size: usize) -> std::result::Result<Vec<u8>, Stop> {
        use crate::debug_info::VariableRuntime as _;
        self.budget
            .consume_memory(size)
            .map_err(|exhaustion| Stop::missing(VariableState::Unavailable(exhaustion.into())))?;
        let module = self.memory_module()?;
        let mut runtime = self.frame.runtime(module);

        runtime
            .read_memory(VirtualAddress::new(address), size)
            .map(|bytes| bytes.to_vec())
            .map_err(|error| match error {
                crate::debug_info::VariableRuntimeError::Unavailable(reason) => {
                    Stop::missing(VariableState::Unavailable(reason))
                }

                crate::debug_info::VariableRuntimeError::Malformed(description)
                | crate::debug_info::VariableRuntimeError::Fatal(description) => {
                    Stop::Failed(Error::VariableRuntime(description))
                }
            })
    }

    fn text(&mut self, at: &Place) -> std::result::Result<Option<TextSummary>, Stop> {
        let value = self.present(at)?;
        match value.state {
            VariableState::Available { text, .. } => Ok(text.map(|text| (*text).clone())),
            state => Err(Stop::missing(state)),
        }
    }

    fn length(&mut self, at: &Place) -> std::result::Result<u64, Stop> {
        match self.load(at)? {
            VariableValue::Slice { length, .. } => Ok(length),
            VariableValue::Array { dimensions } => {
                Ok(dimensions.first().map_or(0, |dimension| dimension.count))
            }
            _ => Err(Stop::Refused(Refusal::new(
                ErrorKind::Type,
                "the value is not a slice",
            ))),
        }
    }

    fn interfaces_equal(&mut self, left: &Place, right: &Place) -> std::result::Result<bool, Stop> {
        let refused = |reason: &str| Stop::Refused(Refusal::new(ErrorKind::Unsupported, reason));
        let (Place::Native(left), Place::Native(right)) = (left, right) else {
            return Err(refused("only a Go program's interfaces can be compared"));
        };

        let mut interface = |place: &StopPlace| {
            let ty = TypeReference {
                image: self.module(place.module).ok()?.loaded.image,
                id: place.located.ty,
            };
            let name = crate::eval::types::representation(self, ty)
                .map(|(_, record)| Arc::clone(&record.name));
            Some((name.ok()?, self.whole(place)?))
        };
        let (Some((left_name, left_whole)), Some((right_name, right_whole))) =
            (interface(left), interface(right))
        else {
            return Err(refused("one of the interfaces was optimized out"));
        };
        let (Some(left_stored), Some(right_stored)) = (stored(&left_whole), stored(&right_whole))
        else {
            return Err(refused("one of the interfaces has no place"));
        };

        self.frame
            .runtime_values_equal(
                left.module,
                (&left_name, left_stored),
                (&right_name, right_stored),
            )
            .unwrap_or_else(|| Err("no Go runtime is loaded".into()))
            .map_err(|reason| refused(&reason))
    }

    fn presented_length(&mut self, at: &Place) -> std::result::Result<Option<u64>, Stop> {
        match at {
            Place::Native(at) => self.view_length(at),
            Place::Interpreted { runtime, object } => {
                self.interpreted_length(*runtime, *object).map(Some)
            }
            Place::Computed { runtime, value } => {
                self.interpreted_computed_length(*runtime, value).map(Some)
            }
        }
    }

    fn capacity(&mut self, at: &Place) -> std::result::Result<u64, Stop> {
        match self.load(at)? {
            VariableValue::Slice {
                capacity: Some(capacity),
                ..
            } => Ok(capacity),
            _ => Err(Stop::Refused(Refusal::new(
                ErrorKind::Type,
                "the value is not a slice with a capacity",
            ))),
        }
    }

    fn presented_capacity(&mut self, at: &Place) -> std::result::Result<Option<u64>, Stop> {
        self.view_capacity(at.native()?)
    }

    fn presented_element(
        &mut self,
        at: &Place,
        index: i128,
    ) -> std::result::Result<Option<Place>, Stop> {
        let at = at.native()?;
        let Some(bound) = self.view_of(at)? else {
            return Ok(None);
        };

        self.view_element(&bound, at, index).map(Some)
    }

    fn presented_entry(
        &mut self,
        at: &Place,
        key: &Key,
    ) -> std::result::Result<Option<Place>, Stop> {
        let at = at.native()?;
        let Some(bound) = self.view_of(at)? else {
            return Err(Stop::Refused(Refusal::new(
                ErrorKind::Type,
                "no view presents the value the view presents",
            )));
        };

        self.view_entry_place(&bound, at, key)
    }

    fn tuple_elements(&mut self, at: &Place) -> std::result::Result<Option<Vec<Place>>, Stop> {
        let Place::Native(at) = at else {
            return Ok(None);
        };

        if let Some(bound) = self.view_of(at)?
            && let Some(places) = self.view_tuple(&bound, at)?
        {
            return Ok(Some(places));
        }

        let ty = TypeReference {
            image: self.module(at.module)?.loaded.image,
            id: at.located.ty,
        };

        let Some(members) = crate::eval::types::representation(self, ty)
            .ok()
            .and_then(|(_, info)| tuple_members(info))
        else {
            return Ok(None);
        };

        let from = Place::Native(at.clone());
        let mut places = Vec::with_capacity(members.len());
        for member in &members {
            let planned =
                plan_in(&self.frame.view, ty, StepKind::Member(member)).map_err(Stop::Refused)?;
            places.push(self.step(&from, &planned.step, &[])?);
        }

        Ok(Some(places))
    }

    fn text_span(&mut self, at: &Place) -> std::result::Result<Option<TextSpan>, Stop> {
        let place = at;
        let at = at.native()?;

        let found = if let Some(found) = self.view_text_span(at)? {
            Some(found)
        } else {
            let module = self.module(at.module)?;
            let context = self.context(module);
            let mut runtime = self.frame.runtime(module);

            module
                .variables
                .text_span(&at.located, context, &mut runtime, self.budget)
                .map_err(Stop::Failed)?
                .map_err(Stop::missing)?
                .map(|location| (location.address.get(), location.length))
        };

        let Some((address, length)) = found else {
            return Ok(None);
        };

        let length = match length {
            Some(length) => length,
            None => match self.text(place)? {
                Some(TextSummary {
                    bytes,
                    completion: TextCompletion::Complete,
                    ..
                }) => bytes.len() as u64,
                Some(TextSummary { completion, .. }) => {
                    return Err(Stop::missing(VariableState::Unavailable(
                        match completion {
                            TextCompletion::Unreadable { address } => {
                                VariableUnavailableReason::MemoryInaccessible {
                                    address,
                                    requested: 1,
                                    completed: 0,
                                    next_address: address,
                                }
                            }
                            TextCompletion::Limited { exhaustion, .. } => {
                                VariableUnavailableReason::InspectionLimit(exhaustion)
                            }
                            _ => VariableUnavailableReason::EvaluationLimit,
                        },
                    )));
                }
                None => return Ok(None),
            },
        };

        Ok(Some(TextSpan { address, length }))
    }

    fn entry(
        &mut self,
        from: &Place,
        step: &StopStep,
        key: &Key,
    ) -> std::result::Result<Option<Place>, Stop> {
        if matches!(step, StopStep::Item) {
            let key = interpreted_key(key)?;
            return self
                .interpreted_step(from, crate::runtime_model::InterpretedStep::Item(&key))
                .map(Some);
        }

        let StopStep::Entry(bound) = step else {
            return Err(Stop::Refused(Refusal::new(
                ErrorKind::Type,
                "only a value a view presents as a map is indexed by key",
            )));
        };

        self.view_entry_place(bound, from.native()?, key)
    }

    fn dynamic_at(&mut self, ty: &str, address: u64) -> std::result::Result<Place, Stop> {
        let runtime = self.frame.interpreter_cast(ty).ok_or_else(|| {
            Stop::Failed(Error::internal(
                "the binder casts only to an interpreter's dynamic type",
            ))
        })?;
        self.interpreted_cast(runtime, VirtualAddress::new(address))
    }

    fn dynamic_key(&mut self, at: &Place) -> std::result::Result<u64, Stop> {
        match at {
            Place::Interpreted { object, .. } => Ok(object.get()),
            Place::Computed { .. } => Err(Stop::Refused(Refusal::new(
                ErrorKind::Unsupported,
                "a computed value is not an object key",
            ))),
            Place::Native(_) => Err(Stop::Failed(Error::internal(
                "only an interpreter's object has a dynamic type",
            ))),
        }
    }

    fn load_dynamic(&mut self, at: &Place) -> std::result::Result<Loaded, Stop> {
        match at {
            Place::Interpreted { runtime, object } => self.interpreted_operand(*runtime, *object),
            Place::Computed { runtime, value } => {
                self.interpreted_computed_operand(*runtime, value)
            }
            Place::Native(_) => Err(Stop::Failed(Error::internal(
                "only an interpreter's object has a dynamic type",
            ))),
        }
    }

    fn function_generics(
        &mut self,
        address: u64,
    ) -> std::result::Result<Vec<(Arc<str>, TypeReference)>, Stop> {
        let described = self.frame.modules().find_map(|module| {
            let image_address = module
                .loaded
                .image_address(crate::VirtualAddress::new(address))
                .ok()
                .filter(|image_address| module.image.contains_address(*image_address))?;
            let instance = module.image.locate(image_address).physical_instance?;
            let function = module
                .image
                .function(module.image.code_instance(instance)?.function())?;
            let generics = function
                .generics()
                .map(|(name, argument)| (Arc::from(name), argument))
                .collect::<crate::FunctionGenerics>();

            Some((module.image.id(), generics))
        });

        let Some((image, generics)) = described else {
            return Err(Stop::Refused(Refusal::new(
                ErrorKind::Unsupported,
                format!("no function the debug information describes has its code at {address:#x}"),
            )));
        };

        Ok(generics
            .iter()
            .map(|(name, id)| (Arc::clone(name), TypeReference { image, id: *id }))
            .collect())
    }

    fn task(&mut self) -> std::result::Result<u64, Stop> {
        let frame = self.frame;
        let refused = |reason: &str| Stop::Refused(Refusal::new(ErrorKind::Unsupported, reason));
        if let crate::ExecutionContext::Task(task) = frame.root.context {
            return Ok(task.number);
        }

        if frame.process().stop.is_none() {
            return match crate::inspect::runtimes::current_task(
                &frame.view,
                frame.process(),
                frame.root.reader(),
            ) {
                Some(Ok(Some(task))) => Ok(task.number),
                Some(Ok(None)) => Err(Stop::missing(VariableState::Unavailable(
                    VariableUnavailableReason::NoTask,
                ))),
                Some(Err(reason)) => Err(refused(&reason)),
                None => Err(refused("the program has no tasks")),
            };
        }

        match crate::inspect::runtimes::thread_activity(
            &frame.view,
            frame.process(),
            frame.root.reader(),
        ) {
            Some(crate::ThreadActivity::Task { task, .. }) => Ok(task.number),
            Some(crate::ThreadActivity::Idle | crate::ThreadActivity::Outside) => {
                Err(Stop::missing(VariableState::Unavailable(
                    VariableUnavailableReason::NoTask,
                )))
            }
            Some(crate::ThreadActivity::Unknown(reason)) => Err(refused(&reason)),
            None => Err(refused("the program has no tasks")),
        }
    }

    fn register(&mut self, register: &Register) -> std::result::Result<u128, Stop> {
        let snapshot = self.frame.registers().ok_or_else(|| {
            Stop::missing(VariableState::Unavailable(
                VariableUnavailableReason::RegisterUnavailable("registers".into()),
            ))
        })?;
        let value = snapshot
            .registers
            .get(usize::from(register.number))
            .ok_or_else(|| {
                Stop::missing(VariableState::Unavailable(
                    VariableUnavailableReason::RegisterUnavailable("registers".into()),
                ))
            })?;
        let Some(bytes) = &value.bytes else {
            let reason = if matches!(self.frame.resolved.registers, FrameRegisters::Discarded) {
                VariableUnavailableReason::CallFrameUnavailable(
                    crate::CallFrameUnavailableReason::TailCall,
                )
            } else {
                VariableUnavailableReason::RegisterNotSaved(Arc::clone(&value.register.name))
            };

            return Err(Stop::missing(VariableState::Unavailable(reason)));
        };

        if value.register.bits > 128 {
            return Err(Stop::Refused(Refusal::new(
                ErrorKind::Unsupported,
                format!(
                    "register `{}` is {} bits wide, beyond the 128 bits expressions compute with; use `registers {}`",
                    value.register.name, value.register.bits, value.register.name
                ),
            )));
        }

        let mut wide = [0_u8; 16];
        let length = bytes.len().min(16);
        for (to, from) in wide.iter_mut().zip(bytes.iter()) {
            *to = *from;
        }

        Ok(match self.frame.byte_order() {
            ByteOrder::Little => u128::from_le_bytes(wide),
            ByteOrder::Big => u128::from_be_bytes(wide) >> (8 * (16 - length)),
        })
    }

    fn present(&mut self, at: &Place) -> std::result::Result<InspectedValue, Stop> {
        let at = match at {
            Place::Native(at) => at,
            Place::Interpreted { runtime, object } => {
                return self.interpreted_present(*runtime, *object);
            }
            Place::Computed { runtime, value } => {
                return self.interpreted_computed_present(*runtime, value);
            }
        };

        let module = self.module(at.module)?;
        let value = self.materialize(module, &at.located)?;
        self.presented(value)
    }

    fn present_stored(&mut self, at: &Place) -> std::result::Result<InspectedValue, Stop> {
        match at {
            Place::Native(_) => self.present(at),
            Place::Interpreted { runtime, object } => {
                self.interpreted_present_stored(*runtime, *object)
            }
            Place::Computed { runtime, value } => {
                self.interpreted_computed_present_stored(*runtime, value)
            }
        }
    }

    fn present_bytes(
        &mut self,
        ty: TypeReference,
        bytes: &[u8],
    ) -> std::result::Result<InspectedValue, Stop> {
        let module = type_module(&self.frame.view, ty).map_err(Stop::Refused)?;
        let located = Located {
            ty: ty.id,
            storage: ValueStorage::Bytes {
                source: VariableValueSource::Computed,
                raw: Arc::from(bytes),
                start: 0,
                end: bytes.len(),
                address: None,
            },
        };

        let value = self.materialize(module, &located)?;
        self.presented(value)
    }

    fn present_pointer(
        &mut self,
        address: u64,
        pointee: Option<TypeReference>,
        type_info: TypeInfo,
    ) -> std::result::Result<InspectedValue, Stop> {
        let size = usize::from(self.pointer_size());
        let mut raw = address
            .to_le_bytes()
            .into_iter()
            .take(size)
            .collect::<Vec<_>>();
        if self.byte_order() == ByteOrder::Big {
            raw.reverse();
        }

        let dereference = match (pointee, address) {
            (None, _) => DereferenceState::Unavailable {
                pointee: None,
                reason: DereferenceUnavailableReason::UnspecifiedPointee,
            },
            (Some(pointee), 0) => DereferenceState::Unavailable {
                pointee: self.type_info(pointee).cloned().map(Box::new),
                reason: DereferenceUnavailableReason::Null,
            },
            (Some(pointee), address) => match self.frame.view.module_of(pointee) {
                Some(module) => DereferenceState::Available(Box::new(DereferenceReference {
                    stop_id: self.frame.stop_id,
                    context: self.frame.root.context,
                    frame: self.frame.resolved.id,
                    module: module.loaded.id,
                    image: module.loaded.image,
                    context_address: self.address(module),
                    target_type: pointee.id,
                    target: DereferenceTarget::Address(VirtualAddress::new(address)),
                })),
                None => DereferenceState::Unavailable {
                    pointee: None,
                    reason: DereferenceUnavailableReason::UnspecifiedPointee,
                },
            },
        };

        Ok(self.finish(
            Some(type_info),
            VariableState::Available {
                source: VariableValueSource::Computed,
                raw: Some(raw.into()),
                value: VariableValue::Address(AddressValue {
                    address: VirtualAddress::new(address),
                    function: None,
                }),
                dereference,
                children: ValueChildren::NotApplicable,
                text: None,
                presentation: None,
            },
        ))
    }

    fn finish(&self, type_info: Option<TypeInfo>, state: VariableState) -> InspectedValue {
        InspectedValue {
            type_info,
            state,
            completion: self.budget.completion(),
            usage: self.budget.usage(),
        }
    }

    fn language(&self) -> Option<Rules> {
        let crate::inspect::frames::FrameScope::Interpreted { runtime, .. } =
            self.frame.resolved().scope
        else {
            return None;
        };
        let bound = self.frame.bound(runtime).ok()?;
        match bound.model.interpreted_runtime()?.interpreted_language() {
            crate::SourceLanguage::Python => Some(Rules::Python),
            crate::SourceLanguage::JavaScript => Some(Rules::JavaScript),
            _ => None,
        }
    }
}

/// Where the runtime model finds a value that is in one piece.
pub fn stored(storage: &ValueStorage) -> Option<crate::runtime_model::StoredValue<'_>> {
    use crate::runtime_model::StoredValue;
    match storage {
        ValueStorage::Memory(address) => Some(StoredValue::Memory(*address)),
        ValueStorage::Bytes {
            raw, start, end, ..
        } => raw.get(*start..*end).map(StoredValue::Bytes),
        _ => None,
    }
}
