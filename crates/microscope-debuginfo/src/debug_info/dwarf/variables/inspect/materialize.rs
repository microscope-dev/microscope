use super::{
    AddressValue, Arc, DereferenceReference, DereferenceState, DereferenceUnavailableReason,
    DereferencedValue, DwarfError, DwarfVariableInfo, DynamicAggregateChild, Error, EvaluateError,
    FrameBaseCache, Generic, ImageAddress, InspectedValue, InspectionBudget, Object, RecordMember,
    RecordMemberLayout, Resolved, Result, ScalarDecodeError, ScalarValue, TypeId, TypeInfo,
    TypeKind, TypeResolution, ValueChild, ValueChildPage, ValueChildRelationship, ValueChildren,
    ValueChildrenReference, ValueShape, ValueShapeError, ValueStorage, Variable, VariableContext,
    VariableMalformedKind, VariableRuntime, VariableState, VariableUnavailableReason,
    VariableValue, VariableValueSource, decode_address, decode_integer_value, decode_scalar,
    dereference_reference, evaluate_error_state, malformed_reason, shape_error_state,
    significant_bytes, storage, symbolic,
};

impl DwarfVariableInfo {
    pub(in crate::debug_info::dwarf::variables) fn materialize_inspected_value(
        &self,
        type_id: TypeId,
        type_info: TypeInfo,
        storage: &ValueStorage,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<InspectedValue> {
        let shape = match self.value_shape(type_id) {
            Ok(shape) => shape,
            Err(error) => {
                return Ok(inspected_value(
                    Some(type_info),
                    shape_error_state(error),
                    budget,
                ));
            }
        };

        let state =
            self.materialize_value_state(type_id, &shape, storage, context, runtime, budget)?;
        Ok(inspected_value(Some(type_info), state, budget))
    }

    pub(in crate::debug_info::dwarf::variables) fn decode_state(
        &self,
        type_id: TypeId,
        storage: &ValueStorage,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<VariableState> {
        match self.value_shape(type_id) {
            Ok(shape) => {
                self.materialize_shape_state(type_id, &shape, storage, context, runtime, budget)
            }
            Err(error) => Ok(shape_error_state(error)),
        }
    }

    pub(super) fn materialize_value_state(
        &self,
        type_id: TypeId,
        shape: &ValueShape,
        storage: &ValueStorage,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<VariableState> {
        let mut state =
            self.materialize_shape_state(type_id, shape, storage, context, runtime, budget)?;

        if let VariableState::Available { value, text, .. } = &mut state
            && !matches!(shape, ValueShape::RuntimeArray { .. })
        {
            *text = super::super::text::text_summary(
                self,
                type_id,
                shape,
                value,
                storage,
                context.address,
                runtime,
                budget,
            )
            .map(Arc::new);
        }

        self.constrain_dereference(&mut state, shape);
        Ok(state)
    }

    pub(super) fn materialize_shape_state(
        &self,
        type_id: TypeId,
        shape: &ValueShape,
        storage: &ValueStorage,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<VariableState> {
        let storage = &storage::narrow(storage.clone(), shape.byte_size());
        let with_children = |value, total, active| VariableState::Available {
            source: storage::source(storage),
            raw: None,
            value,
            dereference: DereferenceState::NotApplicable,
            children: ValueChildren::Available(Self::child_reference(
                storage, context, type_id, total, active,
            )),
            text: None,
            presentation: None,
        };

        Ok(match shape {
            ValueShape::Scalar(base) => {
                self.materialize_scalar_shape(type_id, base, storage, context, runtime, budget)?
            }
            ValueShape::Enumeration {
                representation,
                enumerators,
                byte_size,
                origin,
            } => self.materialize_enumeration_shape(
                storage,
                representation,
                enumerators,
                *byte_size,
                *origin,
                runtime,
                budget,
            )?,
            ValueShape::Indirection {
                target,
                byte_size,
                address_class,
            } => self.materialize_indirection_shape(
                storage,
                *target,
                *byte_size,
                *address_class,
                context,
                runtime,
                budget,
            )?,
            ValueShape::Function { byte_size } => self.materialize_function_shape(
                type_id, storage, *byte_size, context, runtime, budget,
            )?,
            ValueShape::Array { dimensions, .. } => {
                let Some(total) = dimensions
                    .iter()
                    .try_fold(1_u64, |total, dimension| total.checked_mul(dimension.count))
                else {
                    return Ok(VariableState::Unavailable(
                        VariableUnavailableReason::EvaluationLimit,
                    ));
                };

                with_children(
                    VariableValue::Array {
                        dimensions: Arc::clone(dimensions),
                    },
                    total,
                    None,
                )
            }
            ValueShape::RuntimeArray { .. } => self.materialize_runtime_array_shape(
                type_id, shape, storage, context, runtime, budget,
            )?,
            ValueShape::Slice {
                byte_size, words, ..
            } => self.materialize_slice_shape(
                type_id, storage, *byte_size, *words, context, runtime, budget,
            )?,
            ValueShape::Record { members, bases, .. } => {
                let total =
                    u64::try_from(bases.len().saturating_add(members.len())).unwrap_or(u64::MAX);
                with_children(VariableValue::Record, total, None)
            }
            ValueShape::Union { members, .. } => {
                let total = u64::try_from(members.len()).unwrap_or(u64::MAX);
                with_children(VariableValue::Union, total, None)
            }
            ValueShape::Variant {
                aggregate,
                common_members,
                bases,
                discriminant,
                variants,
                ..
            } => self.materialize_variant_shape(
                type_id,
                storage,
                *aggregate,
                common_members,
                bases,
                discriminant,
                variants,
                context,
                runtime,
                budget,
            )?,
        })
    }

    fn materialize_scalar_shape(
        &self,
        type_id: TypeId,
        base: &microscope_core::BaseType,
        storage: &ValueStorage,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<VariableState> {
        Ok(match self.read_scalar(storage, base, runtime, budget) {
            Ok((source, raw, padding)) => match decode_scalar(base, &raw, self.target) {
                Ok(value) if padding => {
                    let Some(significant) = usize::try_from(significant_bytes(base, self.target))
                        .ok()
                        .and_then(|count| raw.get(..count))
                    else {
                        return Err(Error::internal(
                            "a scalar's significant bytes exceed its storage",
                        ));
                    };

                    leaf_state(
                        source,
                        Arc::from(significant),
                        VariableValue::Scalar(value),
                        DereferenceState::NotApplicable,
                    )
                }
                Ok(value @ ScalarValue::Complex { .. })
                    if self.complex_part_type(base).is_some() =>
                {
                    VariableState::Available {
                        source,
                        raw: Some(raw),
                        value: VariableValue::Scalar(value),
                        dereference: DereferenceState::NotApplicable,
                        children: ValueChildren::Available(Self::child_reference(
                            storage, context, type_id, 2, None,
                        )),
                        text: None,
                        presentation: None,
                    }
                }
                Ok(value) => leaf_state(
                    source,
                    raw,
                    VariableValue::Scalar(value),
                    DereferenceState::NotApplicable,
                ),
                Err(ScalarDecodeError::Unavailable(reason)) => VariableState::Unavailable(reason),
                Err(ScalarDecodeError::Invalid(reason)) => VariableState::Invalid {
                    source,
                    raw,
                    reason,
                },
                Err(ScalarDecodeError::Malformed(description)) => VariableState::Malformed(
                    malformed_reason(VariableMalformedKind::InconsistentLayout, description),
                ),
            },
            Err(error) => evaluate_error_state(error, VariableMalformedKind::InvalidExpression)?,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "enumeration decoding takes storage, representation, enumerators, byte size, origin, runtime, and budget"
    )]
    fn materialize_enumeration_shape(
        &self,
        storage: &ValueStorage,
        representation: &microscope_core::BaseType,
        enumerators: &[microscope_core::Enumerator],
        byte_size: u64,
        origin: microscope_core::EnumerationOrigin,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<VariableState> {
        Ok(
            match read_storage_sized(storage, byte_size, runtime, budget) {
                Ok((source, raw)) => {
                    match decode_integer_value(representation, &raw, self.target.byte_order) {
                        Ok(value) => {
                            let value = symbolic(value, enumerators, origin, byte_size);
                            leaf_state(source, raw, value, DereferenceState::NotApplicable)
                        }
                        Err(description) => VariableState::Malformed(malformed_reason(
                            VariableMalformedKind::InvalidTypeGraph,
                            description,
                        )),
                    }
                }
                Err(error) => {
                    evaluate_error_state(error, VariableMalformedKind::InvalidExpression)?
                }
            },
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "indirection decoding takes storage, target type, size, address class, context, runtime, and budget"
    )]
    fn materialize_indirection_shape(
        &self,
        storage: &ValueStorage,
        target: Option<TypeId>,
        byte_size: u64,
        address_class: u64,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<VariableState> {
        if let ValueStorage::ImplicitPointer {
            debug_info_offset,
            byte_offset,
        } = storage
        {
            let dereference = target.map_or_else(
                || DereferenceState::Unavailable {
                    pointee: None,
                    reason: DereferenceUnavailableReason::UnspecifiedPointee,
                },
                |target_type| {
                    DereferenceState::Available(Box::new(dereference_reference(
                        context,
                        target_type,
                        crate::model::DereferenceTarget::ImplicitPointer {
                            debug_info_offset: *debug_info_offset,
                            byte_offset: *byte_offset,
                        },
                    )))
                },
            );
            return Ok(VariableState::Available {
                source: VariableValueSource::ImplicitPointer,
                raw: None,
                value: VariableValue::ImplicitPointer,
                dereference,
                children: ValueChildren::NotApplicable,
                text: None,
                presentation: None,
            });
        }

        Ok(
            match read_storage_sized(storage, byte_size, runtime, budget) {
                Ok((source, raw)) => match decode_address(&raw, byte_size, self.target) {
                    Ok(address) => {
                        let dereference = if address_class != 0 {
                            DereferenceState::Unavailable {
                                pointee: None,
                                reason: DereferenceUnavailableReason::AddressClass(address_class),
                            }
                        } else if address.get() == 0 {
                            DereferenceState::Unavailable {
                                pointee: None,
                                reason: DereferenceUnavailableReason::Null,
                            }
                        } else if let Some(target_type) = target {
                            DereferenceState::Available(Box::new(dereference_reference(
                                context,
                                target_type,
                                crate::model::DereferenceTarget::Address(address),
                            )))
                        } else {
                            DereferenceState::Unavailable {
                                pointee: None,
                                reason: DereferenceUnavailableReason::UnspecifiedPointee,
                            }
                        };

                        let function = target
                            .filter(|target| self.is_code(*target) && address.get() != 0)
                            .and_then(|_| runtime.function_at(address));

                        leaf_state(
                            source,
                            raw,
                            VariableValue::Address(AddressValue { address, function }),
                            dereference,
                        )
                    }
                    Err(error) => {
                        evaluate_error_state(error, VariableMalformedKind::InconsistentLayout)?
                    }
                },
                Err(error) => {
                    evaluate_error_state(error, VariableMalformedKind::InvalidExpression)?
                }
            },
        )
    }

    fn materialize_function_shape(
        &self,
        type_id: TypeId,
        storage: &ValueStorage,
        byte_size: u64,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<VariableState> {
        Ok(
            match read_storage_sized(storage, byte_size, runtime, budget) {
                Ok((source, raw)) => {
                    match self.function_value(&raw, byte_size, type_id, context, runtime, budget) {
                        Ok((value, children)) => VariableState::Available {
                            source,
                            raw: Some(raw),
                            value,
                            dereference: DereferenceState::NotApplicable,
                            children,
                            text: None,
                            presentation: None,
                        },
                        Err(error) => {
                            evaluate_error_state(error, VariableMalformedKind::InconsistentLayout)?
                        }
                    }
                }
                Err(error) => {
                    evaluate_error_state(error, VariableMalformedKind::InvalidExpression)?
                }
            },
        )
    }

    fn materialize_runtime_array_shape(
        &self,
        type_id: TypeId,
        shape: &ValueShape,
        storage: &ValueStorage,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<VariableState> {
        let resolved = match super::super::runtime_array::resolve_runtime_array(
            self,
            shape,
            storage,
            context.address,
            runtime,
            budget,
        ) {
            Ok(resolved) => resolved,
            Err(error) => {
                return evaluate_error_state(error, VariableMalformedKind::InconsistentLayout);
            }
        };

        let (data, bounds, strides) = match resolved {
            Resolved::Elements {
                data,
                dimensions,
                strides,
            } => (data, dimensions, strides),
            absent @ (Resolved::NotAllocated | Resolved::NotAssociated) => {
                return Ok(VariableState::Available {
                    source: storage::source(storage),
                    raw: None,
                    value: if matches!(absent, Resolved::NotAllocated) {
                        VariableValue::NotAllocated
                    } else {
                        VariableValue::NotAssociated
                    },
                    dereference: DereferenceState::NotApplicable,
                    children: ValueChildren::NotApplicable,
                    text: None,
                    presentation: None,
                });
            }
        };

        let Some(placement) = Resolved::placement(&bounds, &strides) else {
            return Ok(VariableState::Unavailable(
                VariableUnavailableReason::ValueAccess(
                    microscope_core::ValueAccessUnavailableReason::UnknownLength,
                ),
            ));
        };

        let Some(total) = placement
            .dimensions
            .iter()
            .try_fold(1_u64, |total, dimension| total.checked_mul(dimension.count))
        else {
            return Ok(VariableState::Unavailable(
                VariableUnavailableReason::EvaluationLimit,
            ));
        };

        let value = VariableValue::Array {
            dimensions: Arc::clone(&placement.dimensions),
        };

        let text = super::super::runtime_array::resolved_text(
            self, type_id, shape, &data, &placement, runtime, budget,
        )
        .map(Arc::new);
        let mut reference = Self::child_reference(&data, context, type_id, total, None);
        Arc::make_mut(&mut reference).placement = Some(Arc::new(placement));

        Ok(VariableState::Available {
            source: storage::source(&data),
            raw: None,
            value,
            dereference: DereferenceState::NotApplicable,
            children: ValueChildren::Available(reference),
            text,
            presentation: None,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "slice decoding takes type id, storage, byte size, word layout, context, runtime, and budget"
    )]
    fn materialize_slice_shape(
        &self,
        type_id: TypeId,
        storage: &ValueStorage,
        byte_size: u64,
        words: microscope_core::SliceWords,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<VariableState> {
        let decoded = match self.decode_slice(storage, byte_size, words, runtime, budget) {
            Ok(value) => value,
            Err(error) => {
                return evaluate_error_state(error, VariableMalformedKind::InconsistentLayout);
            }
        };

        let backing = ValueStorage::Memory(decoded.address);
        Ok(VariableState::Available {
            source: decoded.source,
            raw: Some(decoded.raw),
            value: VariableValue::Slice {
                length: decoded.length,
                capacity: decoded.capacity,
            },
            dereference: DereferenceState::NotApplicable,
            children: ValueChildren::Available(Self::child_reference(
                &backing,
                context,
                type_id,
                decoded.length,
                None,
            )),
            text: None,
            presentation: None,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "variant selection takes aggregate layout, discriminant, arms, context, runtime, and budget"
    )]
    fn materialize_variant_shape(
        &self,
        type_id: TypeId,
        storage: &ValueStorage,
        aggregate: TypeId,
        common_members: &[RecordMember],
        bases: &[microscope_core::BaseClass],
        discriminant: &microscope_core::VariantDiscriminant,
        variants: &[microscope_core::Variant],
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<VariableState> {
        let (discriminant_value, active) = match self.variant_selection_from_storage(
            storage,
            aggregate,
            discriminant,
            variants,
            runtime,
            budget,
        ) {
            Ok(active) => active,
            Err(error) => {
                return evaluate_error_state(error, VariableMalformedKind::InconsistentLayout);
            }
        };

        let total = bases
            .len()
            .saturating_add(common_members.len())
            .saturating_add(
                active
                    .and_then(|index| variants.get(index))
                    .map_or(0, |variant| variant.members.len()),
            );
        Ok(VariableState::Available {
            source: storage::source(storage),
            raw: None,
            value: VariableValue::Variant {
                discriminant: discriminant_value,
                active: active
                    .and_then(|index| variants.get(index))
                    .cloned()
                    .map(Arc::new),
            },
            dereference: DereferenceState::NotApplicable,
            children: ValueChildren::Available(Self::child_reference(
                storage,
                context,
                type_id,
                u64::try_from(total).unwrap_or(u64::MAX),
                active,
            )),
            text: None,
            presentation: None,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "child layout evaluation keeps aggregate identity, storage, type, runtime, and budget explicit"
    )]
    pub(super) fn aggregate_child_storage(
        &self,
        storage: &ValueStorage,
        aggregate: TypeId,
        child: DynamicAggregateChild,
        type_id: TypeId,
        layout: RecordMemberLayout,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<ValueStorage, EvaluateError> {
        match layout {
            RecordMemberLayout::ByteOffset(offset) => storage::offset(
                storage.clone(),
                i64::try_from(offset).map_err(|_| VariableUnavailableReason::EvaluationLimit)?,
            ),
            RecordMemberLayout::BitRange {
                bit_offset,
                bit_size,
            } => self.bit_field_storage(storage, type_id, bit_offset, bit_size, runtime, budget),
            RecordMemberLayout::Runtime => {
                self.runtime_member_storage(storage, aggregate, child, runtime, budget)
            }
        }
    }

    pub(super) fn materialize_child(
        &self,
        relationship: ValueChildRelationship,
        type_id: TypeId,
        storage: std::result::Result<ValueStorage, EvaluateError>,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<ValueChild> {
        let type_info = self
            .type_info(type_id)
            .map_err(|description| Error::debug_info(DwarfError::MalformedVariable(description)))?
            .clone();
        let state = match storage {
            Err(error) => evaluate_error_state(error, VariableMalformedKind::InvalidExpression)?,
            Ok(storage) => match self.value_shape(type_id) {
                Err(error) => shape_error_state(error),
                Ok(shape) => self
                    .materialize_value_state(type_id, &shape, &storage, context, runtime, budget)?,
            },
        };

        Ok(ValueChild {
            relationship,
            type_info,
            state,
        })
    }

    pub(in crate::debug_info::dwarf::variables) fn value_child_page(
        &self,
        reference: &ValueChildrenReference,
        offset: u64,
        limit: u32,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<ValueChildPage> {
        super::children::value_child_page(self, reference, offset, limit, runtime, budget)
    }

    pub(in crate::debug_info::dwarf::variables) fn inspect_data_object(
        &self,
        variable: Object<'_>,
        address: Option<ImageAddress>,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        frame_base_cache: &mut FrameBaseCache,
        budget: &mut InspectionBudget,
    ) -> Result<Variable> {
        let invalid = |description| {
            VariableState::Malformed(malformed_reason(
                VariableMalformedKind::InvalidAttribute,
                description,
            ))
        };

        let type_id = match (variable.malformed(), variable.type_info()) {
            (Some(description), _) | (None, TypeResolution::Malformed(description)) => {
                return Ok(data_object(variable, None, invalid(description)));
            }
            (None, TypeResolution::Resolved(id)) => id,
        };

        let (type_id, unresolved_shape) = match super::super::generic::generic_type(
            self,
            type_id,
            variable.instance(),
            address,
            runtime,
            budget,
        )? {
            Generic::Plain => (type_id, None),
            Generic::Resolved(argument) => (argument, None),
            Generic::Unresolved(shape, reason) => (shape, Some(reason)),
        };
        let type_info = match self.type_info(type_id) {
            Ok(info) => info.clone(),
            Err(description) => return Ok(data_object(variable, None, invalid(description))),
        };

        let state = match self.value_shape(type_id) {
            Ok(shape) => {
                match self.located_data_object(variable, address, runtime, frame_base_cache, budget)
                {
                    Ok(storage) => self.materialize_value_state(
                        type_id, &shape, &storage, context, runtime, budget,
                    )?,
                    Err(error) => {
                        evaluate_error_state(error, VariableMalformedKind::InvalidAttribute)?
                    }
                }
            }
            Err(error) => shape_error_state(error),
        };

        let mut state = state;

        if unresolved_shape.is_some()
            && let VariableState::Available { dereference, .. } = &mut state
            && matches!(dereference, DereferenceState::Available(_))
        {
            *dereference = DereferenceState::Unavailable {
                pointee: None,
                reason: DereferenceUnavailableReason::UnspecifiedPointee,
            };
        }

        let mut variable = data_object(variable, Some(type_info), state);
        variable.unresolved_shape = unresolved_shape;

        Ok(variable)
    }

    pub(super) fn constrain_dereference(&self, state: &mut VariableState, shape: &ValueShape) {
        let ValueShape::Indirection {
            target: Some(target),
            ..
        } = shape
        else {
            return;
        };

        let VariableState::Available { dereference, .. } = state else {
            return;
        };

        let pointee = self.type_info(*target).ok().cloned().map(Box::new);

        match dereference {
            DereferenceState::Available(_) => {
                let reason = match self.type_info(*target) {
                    Err(description) => Some(DereferenceUnavailableReason::Malformed(
                        malformed_reason(VariableMalformedKind::InvalidTypeGraph, description),
                    )),
                    Ok(TypeInfo {
                        kind: TypeKind::Unspecified,
                        ..
                    }) => Some(DereferenceUnavailableReason::UnspecifiedPointee),
                    Ok(_) => match self.value_shape(*target) {
                        Ok(_) => None,
                        Err(ValueShapeError::Malformed(description)) => {
                            Some(DereferenceUnavailableReason::Malformed(malformed_reason(
                                VariableMalformedKind::InvalidTypeGraph,
                                description,
                            )))
                        }
                        Err(ValueShapeError::Unsupported(description)) => Some(
                            DereferenceUnavailableReason::UnsupportedPointee(description),
                        ),
                    },
                };

                if let Some(reason) = reason {
                    *dereference = DereferenceState::Unavailable { pointee, reason };
                }
            }
            DereferenceState::Unavailable { pointee: slot, .. } => {
                if slot.is_none() {
                    *slot = pointee;
                }
            }
            DereferenceState::NotApplicable => {}
        }
    }

    pub(in crate::debug_info::dwarf::variables) fn dereference_value(
        &self,
        reference: &DereferenceReference,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<DereferencedValue> {
        let type_info = self
            .type_info(reference.target_type)
            .map_err(|reason| Error::debug_info(DwarfError::MalformedVariable(reason)))?
            .clone();
        let state = match budget.consume_value_nodes(1) {
            Ok(()) => self.dereferenced_state(reference, runtime, budget)?,
            Err(exhaustion) => VariableState::Unavailable(exhaustion.into()),
        };

        Ok(DereferencedValue {
            type_info,
            state,
            completion: budget.completion(),
            usage: budget.usage(),
        })
    }

    pub(super) fn dereferenced_state(
        &self,
        reference: &DereferenceReference,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<VariableState> {
        let shape = match self.value_shape(reference.target_type) {
            Ok(shape) => shape,
            Err(error) => return Ok(shape_error_state(error)),
        };

        let storage = match reference.target {
            crate::model::DereferenceTarget::Address(address) => ValueStorage::Memory(address),
            crate::model::DereferenceTarget::ImplicitPointer {
                debug_info_offset,
                byte_offset,
            } => match self.resolve_implicit_pointer(
                debug_info_offset,
                byte_offset,
                reference.target_type,
                reference.context_address,
                runtime,
                &mut FrameBaseCache::Empty,
                budget,
            ) {
                Ok(storage) => storage,
                Err(error) => {
                    return evaluate_error_state(error, VariableMalformedKind::InvalidExpression);
                }
            },
        };

        let context = VariableContext {
            stop_id: reference.stop_id,
            context: reference.context,
            frame: reference.frame,
            module: reference.module,
            image: reference.image,
            address: reference.context_address,
        };

        self.materialize_value_state(
            reference.target_type,
            &shape,
            &storage,
            context,
            runtime,
            budget,
        )
    }
}

const fn leaf_state(
    source: VariableValueSource,
    raw: Arc<[u8]>,
    value: VariableValue,
    dereference: DereferenceState,
) -> VariableState {
    VariableState::Available {
        source,
        raw: Some(raw),
        value,
        dereference,
        children: ValueChildren::NotApplicable,
        text: None,
        presentation: None,
    }
}

fn read_storage_sized(
    storage: &ValueStorage,
    size: u64,
    runtime: &mut dyn VariableRuntime,
    budget: &mut InspectionBudget,
) -> std::result::Result<(VariableValueSource, Arc<[u8]>), EvaluateError> {
    let size = usize::try_from(size).map_err(|_| VariableUnavailableReason::EvaluationLimit)?;
    storage::read(storage, size, runtime, budget)
}

pub(in crate::debug_info::dwarf::variables) fn implicit_pointer_range(
    byte_offset: i64,
    size: u64,
    containing_size: u64,
) -> std::result::Result<(u64, u64), VariableUnavailableReason> {
    let unavailable = || {
        VariableUnavailableReason::ValueAccess(
            microscope_core::ValueAccessUnavailableReason::ImplicitPointerOutOfBounds {
                offset: byte_offset,
                size,
                containing_size,
            },
        )
    };

    let start = u64::try_from(byte_offset).map_err(|_| unavailable())?;
    let end = start
        .checked_add(size)
        .ok_or(VariableUnavailableReason::EvaluationLimit)?;
    if end > containing_size {
        return Err(unavailable());
    }

    Ok((start, end))
}

pub(in crate::debug_info::dwarf::variables) const fn inspected_value(
    type_info: Option<TypeInfo>,
    state: VariableState,
    budget: &InspectionBudget,
) -> InspectedValue {
    InspectedValue {
        type_info,
        state,
        completion: budget.completion(),
        usage: budget.usage(),
    }
}

pub(in crate::debug_info::dwarf::variables) fn data_object(
    variable: Object<'_>,
    type_info: Option<TypeInfo>,
    state: VariableState,
) -> Variable {
    Variable {
        kind: variable.kind(),
        global: None,
        name: variable.name().into(),
        declaration: variable.declaration(),
        type_info,
        unresolved_shape: None,
        unnamed: None,
        state,
    }
}
