use super::{
    Accessibility, AddressValue, Arc, ArrayOrdering, BaseTypeEncoding, DereferenceReference,
    DereferenceState, DereferenceUnavailableReason, DereferencedValue, DwarfError,
    DwarfVariableInfo, DynamicAggregateChild, Error, EvaluateError, FrameBaseCache, Generic,
    ImageAddress, InspectedValue, InspectionBudget, MAX_EVALUATION_MEMORY_BYTES, Object,
    RecordMember, RecordMemberLayout, Resolved, Result, ScalarDecodeError, ScalarValue, TypeId,
    TypeInfo, TypeKind, TypeReference, TypeResolution, ValueChild, ValueChildPage,
    ValueChildRelationship, ValueChildren, ValueChildrenReference, ValueShape, ValueShapeError,
    ValueStorage, Variable, VariableContext, VariableMalformedKind, VariableRuntime, VariableState,
    VariableUnavailableReason, VariableValue, VariableValueSource, array_source_indices,
    decode_address, decode_integer_value, decode_scalar, dereference_reference,
    element_byte_offset, element_offset, evaluate_error_state, malformed_reason, shape_error,
    shape_error_state, significant_bytes, storage, symbolic,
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

    #[expect(
        clippy::too_many_lines,
        reason = "each value shape has a distinct lazy summary and child capability"
    )]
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
        let leaf = |source, raw, value, dereference| VariableState::Available {
            source,
            raw: Some(raw),
            value,
            dereference,
            children: ValueChildren::NotApplicable,
            text: None,
            presentation: None,
        };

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

        let read =
            |size: u64,
             runtime: &mut dyn VariableRuntime,
             budget: &mut InspectionBudget|
             -> std::result::Result<(VariableValueSource, Arc<[u8]>), EvaluateError> {
                let size = usize::try_from(size)
                    .map_err(|_| VariableUnavailableReason::EvaluationLimit)?;
                storage::read(storage, size, runtime, budget)
            };

        Ok(match shape {
            ValueShape::Scalar(base) => match self.read_scalar(storage, base, runtime, budget) {
                Ok((source, raw, padding)) => match decode_scalar(base, &raw, self.target) {
                    Ok(value) if padding => {
                        let Some(significant) =
                            usize::try_from(significant_bytes(base, self.target))
                                .ok()
                                .and_then(|count| raw.get(..count))
                        else {
                            return Err(Error::internal(
                                "a scalar's significant bytes exceed its storage",
                            ));
                        };

                        leaf(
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
                    Ok(value) => leaf(
                        source,
                        raw,
                        VariableValue::Scalar(value),
                        DereferenceState::NotApplicable,
                    ),
                    Err(ScalarDecodeError::Unavailable(reason)) => {
                        VariableState::Unavailable(reason)
                    }
                    Err(ScalarDecodeError::Invalid(reason)) => VariableState::Invalid {
                        source,
                        raw,
                        reason,
                    },
                    Err(ScalarDecodeError::Malformed(description)) => VariableState::Malformed(
                        malformed_reason(VariableMalformedKind::InconsistentLayout, description),
                    ),
                },
                Err(error) => {
                    evaluate_error_state(error, VariableMalformedKind::InvalidExpression)?
                }
            },
            ValueShape::Enumeration {
                representation,
                enumerators,
                byte_size,
                origin,
            } => match read(*byte_size, runtime, budget) {
                Ok((source, raw)) => {
                    match decode_integer_value(representation, &raw, self.target.byte_order) {
                        Ok(value) => {
                            let value = symbolic(value, enumerators, *origin, *byte_size);
                            leaf(source, raw, value, DereferenceState::NotApplicable)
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
            ValueShape::Indirection {
                target,
                byte_size,
                address_class,
            } => match storage {
                ValueStorage::ImplicitPointer {
                    debug_info_offset,
                    byte_offset,
                } => {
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
                    VariableState::Available {
                        source: VariableValueSource::ImplicitPointer,
                        raw: None,
                        value: VariableValue::ImplicitPointer,
                        dereference,
                        children: ValueChildren::NotApplicable,
                        text: None,
                        presentation: None,
                    }
                }
                _ => match read(*byte_size, runtime, budget) {
                    Ok((source, raw)) => match decode_address(&raw, *byte_size, self.target) {
                        Ok(address) => {
                            let dereference = if *address_class != 0 {
                                DereferenceState::Unavailable {
                                    pointee: None,
                                    reason: DereferenceUnavailableReason::AddressClass(
                                        *address_class,
                                    ),
                                }
                            } else if address.get() == 0 {
                                DereferenceState::Unavailable {
                                    pointee: None,
                                    reason: DereferenceUnavailableReason::Null,
                                }
                            } else if let Some(target_type) = target {
                                DereferenceState::Available(Box::new(dereference_reference(
                                    context,
                                    *target_type,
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

                            leaf(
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
            },
            ValueShape::Function { byte_size } => match read(*byte_size, runtime, budget) {
                Ok((source, raw)) => {
                    match self.function_value(&raw, *byte_size, type_id, context, runtime, budget) {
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
            ValueShape::RuntimeArray { .. } => {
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
                        return evaluate_error_state(
                            error,
                            VariableMalformedKind::InconsistentLayout,
                        );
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

                VariableState::Available {
                    source: storage::source(&data),
                    raw: None,
                    value,
                    dereference: DereferenceState::NotApplicable,
                    children: ValueChildren::Available(reference),
                    text,
                    presentation: None,
                }
            }

            ValueShape::Slice {
                element: _,
                byte_size,
                words,
                ..
            } => {
                let decoded = match self.decode_slice(storage, *byte_size, *words, runtime, budget)
                {
                    Ok(value) => value,
                    Err(error) => {
                        return evaluate_error_state(
                            error,
                            VariableMalformedKind::InconsistentLayout,
                        );
                    }
                };

                let backing = ValueStorage::Memory(decoded.address);
                VariableState::Available {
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
                }
            }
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
            } => {
                let (discriminant_value, active) = match self.variant_selection_from_storage(
                    storage,
                    *aggregate,
                    discriminant,
                    variants,
                    runtime,
                    budget,
                ) {
                    Ok(active) => active,
                    Err(error) => {
                        return evaluate_error_state(
                            error,
                            VariableMalformedKind::InconsistentLayout,
                        );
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
                with_children(
                    VariableValue::Variant {
                        discriminant: discriminant_value,
                        active: active
                            .and_then(|index| variants.get(index))
                            .cloned()
                            .map(Arc::new),
                    },
                    u64::try_from(total).unwrap_or(u64::MAX),
                    active,
                )
            }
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

    #[expect(
        clippy::too_many_lines,
        reason = "stable child ordering and each aggregate layout are intentionally handled together"
    )]
    pub(in crate::debug_info::dwarf::variables) fn value_child_page(
        &self,
        reference: &ValueChildrenReference,
        offset: u64,
        limit: u32,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<ValueChildPage> {
        let context = VariableContext {
            stop_id: reference.stop_id,
            context: reference.context,
            frame: reference.frame,
            module: reference.module,
            image: reference.image,
            address: reference.context_address,
        };

        let mut storage = reference.storage.clone();
        let mut storage_failure = None;

        if let ValueStorage::ImplicitPointer {
            debug_info_offset,
            byte_offset,
        } = storage.clone()
        {
            let mut frame_base = FrameBaseCache::Empty;
            match self.resolve_implicit_pointer(
                debug_info_offset,
                byte_offset,
                reference.target_type,
                reference.context_address,
                runtime,
                &mut frame_base,
                budget,
            ) {
                Ok(resolved) => storage = resolved,
                Err(error) => storage_failure = Some(error),
            }
        }

        let shape = self
            .value_shape(reference.target_type)
            .map_err(shape_error)?;

        let shape = match (shape, &reference.placement) {
            (
                ValueShape::RuntimeArray {
                    element, ordering, ..
                },
                Some(placement),
            ) => ValueShape::Array {
                element,
                dimensions: Arc::clone(&placement.dimensions),
                ordering,
                byte_size: 0,
            },
            (ValueShape::RuntimeArray { .. }, None) => {
                return Err(Error::debug_info(DwarfError::MalformedVariable(
                    "an array bounded at run time has no bounds for its children".into(),
                )));
            }
            (shape, _) => shape,
        };

        let captures = match &shape {
            ValueShape::Function { byte_size } => Some(
                self.closure_captures(&storage, *byte_size, runtime, budget)?
                    .iter()
                    .map(|capture| self.capture_member(capture, reference.image))
                    .collect::<Result<Vec<_>>>()?,
            ),
            _ => None,
        };

        let expected_total = match &shape {
            ValueShape::Function { .. } => captures
                .as_ref()
                .and_then(|captures| u64::try_from(captures.len()).ok()),
            ValueShape::Array { dimensions, .. } => dimensions
                .iter()
                .try_fold(1_u64, |total, dimension| total.checked_mul(dimension.count)),
            ValueShape::Slice { .. } => Some(reference.total),
            ValueShape::Record { members, bases, .. } => {
                u64::try_from(members.len().saturating_add(bases.len())).ok()
            }
            ValueShape::Union { members, .. } => u64::try_from(members.len()).ok(),
            ValueShape::Scalar(base) if base.encoding == BaseTypeEncoding::ComplexFloating => {
                Some(2)
            }

            ValueShape::Variant {
                common_members,
                bases,
                variants,
                ..
            } => {
                let active_members = reference.active_variant.map_or(Some(0), |active| {
                    variants.get(active).map(|variant| variant.members.len())
                });
                active_members.and_then(|active_members| {
                    u64::try_from(
                        bases
                            .len()
                            .saturating_add(common_members.len())
                            .saturating_add(active_members),
                    )
                    .ok()
                })
            }
            _ => None,
        };

        if expected_total != Some(reference.total) {
            return Err(Error::debug_info(DwarfError::MalformedVariable(
                "value child capability does not match its aggregate metadata".into(),
            )));
        }

        let full_requested_end = reference.total.min(offset.saturating_add(u64::from(limit)));
        if offset >= full_requested_end {
            return Ok(ValueChildPage {
                stop_id: reference.stop_id,
                offset,
                total: reference.total,
                children: Arc::from([]),
                completion: budget.completion(),
                usage: budget.usage(),
            });
        }

        let requested_end =
            full_requested_end.min(offset.saturating_add(budget.remaining_value_nodes()));
        if requested_end == offset {
            let _ = budget.consume_value_nodes(1);
            return Ok(ValueChildPage {
                stop_id: reference.stop_id,
                offset,
                total: reference.total,
                children: Arc::from([]),
                completion: budget.completion(),
                usage: budget.usage(),
            });
        }

        let page_len = usize::try_from(requested_end - offset)
            .map_err(|_| Error::internal("child page length exceeds usize"))?;
        let mut children = Vec::with_capacity(page_len);

        let linear_storage = if storage_failure.is_some() {
            None
        } else {
            match &shape {
                ValueShape::Array { .. } if reference.placement.is_some() => None,
                ValueShape::Array {
                    dimensions,
                    ordering: ArrayOrdering::ColumnMajor,
                    ..
                } if dimensions.len() > 1 => None,
                ValueShape::Array { element, .. } | ValueShape::Slice { element, .. } => {
                    let element_shape = self.value_shape(*element).ok();
                    let requires_bytes = element_shape.as_ref().is_some_and(|shape| {
                        matches!(
                            shape,
                            ValueShape::Scalar(_)
                                | ValueShape::Enumeration { .. }
                                | ValueShape::Indirection { .. }
                                | ValueShape::Slice { .. }
                        )
                    });
                    let stride = element_shape.as_ref().map(ValueShape::byte_size);

                    match (&storage, stride, requires_bytes) {
                        (ValueStorage::Memory(_), Some(stride), true) => {
                            let count = requested_end - offset;
                            let span = count
                                .checked_sub(1)
                                .and_then(|count| count.checked_mul(stride))
                                .and_then(|prefix| prefix.checked_add(stride))
                                .and_then(|span| usize::try_from(span).ok());
                            let first = offset
                                .checked_mul(stride)
                                .and_then(|offset| i64::try_from(offset).ok())
                                .and_then(|offset| storage::offset(storage.clone(), offset).ok());

                            match (first, span) {
                                (Some(first), Some(span))
                                    if span <= MAX_EVALUATION_MEMORY_BYTES
                                        && budget.remaining_memory_reads() != 0
                                        && u64::try_from(span).is_ok_and(|span| {
                                            span <= budget.remaining_memory_bytes()
                                        }) =>
                                {
                                    storage::read(&first, span, runtime, budget).ok().map(
                                        |(source, raw)| {
                                            let end = raw.len();
                                            ValueStorage::Bytes {
                                                source,
                                                raw,
                                                start: 0,
                                                end,
                                                address: storage::concrete_address(&first),
                                            }
                                        },
                                    )
                                }
                                _ => None,
                            }
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        };

        let complex_parts = match &shape {
            ValueShape::Scalar(base) => self.complex_part_type(base).map(|part| {
                let half = base.byte_size / 2;
                let member = |name: &str, offset| RecordMember {
                    name: Some(name.into()),
                    type_ref: TypeReference {
                        image: reference.image,
                        id: part,
                    },
                    layout: RecordMemberLayout::ByteOffset(offset),
                    accessibility: Accessibility::Public,
                    artificial: false,
                    embedded: false,
                    declaration: None,
                };
                [member("real", 0), member("imag", half)]
            }),
            _ => None,
        };

        let aggregate = match &shape {
            ValueShape::Record {
                record,
                members,
                bases,
                ..
            } => Some((*record, &bases[..], &members[..], None)),
            ValueShape::Union { union, members, .. } => Some((*union, &[][..], &members[..], None)),
            ValueShape::Variant {
                aggregate,
                common_members,
                bases,
                variants,
                ..
            } => {
                let variant = reference
                    .active_variant
                    .map(|active| {
                        variants
                            .get(active)
                            .map(|variant| (active, &variant.members[..]))
                            .ok_or_else(|| Error::internal("the active variant is past the arms"))
                    })
                    .transpose()?;
                Some((*aggregate, &bases[..], &common_members[..], variant))
            }
            _ => complex_parts
                .as_ref()
                .map(|parts| (reference.target_type, &[][..], &parts[..], None)),
        };

        for index in offset..requested_end {
            if budget.consume_value_nodes(1).is_err() {
                break;
            }

            let (relationship, type_id, child_storage) = if let Some(captures) = &captures {
                let Some((member, by_reference)) = usize::try_from(index)
                    .ok()
                    .and_then(|index| captures.get(index))
                else {
                    return Err(Error::internal("child index is past its captures"));
                };

                let RecordMemberLayout::ByteOffset(capture_offset) = member.layout else {
                    return Err(Error::internal("captures are not located by their offset"));
                };

                let mut child_storage = i64::try_from(capture_offset)
                    .map_err(|_| VariableUnavailableReason::EvaluationLimit.into())
                    .and_then(|capture_offset| storage::offset(storage.clone(), capture_offset));

                if *by_reference {
                    let pointer_size = shape.byte_size();
                    child_storage = child_storage.and_then(|slot| {
                        let size = usize::try_from(pointer_size)
                            .map_err(|_| VariableUnavailableReason::EvaluationLimit)?;
                        let (_, raw) = storage::read(&slot, size, runtime, budget)?;
                        let address = decode_address(&raw, pointer_size, self.target)?;
                        if address.get() == 0 {
                            return Err(VariableUnavailableReason::ValueAccess(
                                microscope_core::ValueAccessUnavailableReason::NullPointer,
                            )
                            .into());
                        }

                        Ok(ValueStorage::Memory(address))
                    });
                }

                (
                    ValueChildRelationship::Member(member.clone()),
                    member.type_ref.id,
                    child_storage,
                )
            } else if let Some((aggregate, bases, members, variant)) = aggregate {
                let index = usize::try_from(index)
                    .map_err(|_| Error::internal("aggregate child index exceeds usize"))?;
                let (child, relationship, type_id, layout) = if let Some(base) = bases.get(index) {
                    (
                        DynamicAggregateChild::Base(index),
                        ValueChildRelationship::Base(base.clone()),
                        base.type_ref.id,
                        base.layout,
                    )
                } else {
                    let index = index - bases.len();
                    let (child, member) = if let Some(member) = members.get(index) {
                        (DynamicAggregateChild::Member(index), member)
                    } else {
                        let Some((variant, variant_members)) = variant else {
                            return Err(Error::debug_info(DwarfError::MalformedVariable(
                                "variant child capability has no active arm".into(),
                            )));
                        };

                        let member = index - members.len();
                        let Some(variant_member) = variant_members.get(member) else {
                            return Err(Error::internal(
                                "child index is past its variant's members",
                            ));
                        };

                        (
                            DynamicAggregateChild::VariantMember { variant, member },
                            variant_member,
                        )
                    };

                    (
                        child,
                        ValueChildRelationship::Member(member.clone()),
                        member.type_ref.id,
                        member.layout,
                    )
                };

                let child_storage = self.aggregate_child_storage(
                    &storage, aggregate, child, type_id, layout, runtime, budget,
                );
                (relationship, type_id, child_storage)
            } else {
                let (ValueShape::Array { element, .. } | ValueShape::Slice { element, .. }) =
                    &shape
                else {
                    return Err(Error::debug_info(DwarfError::MalformedVariable(
                        "a non-aggregate value produced a child capability".into(),
                    )));
                };

                let stride = self.value_shape(*element).map_err(shape_error)?.byte_size();
                let storage_index = if linear_storage.is_some() {
                    index - offset
                } else {
                    index
                };

                let mut child_storage = storage_index
                    .checked_mul(stride)
                    .and_then(|offset| i64::try_from(offset).ok())
                    .ok_or_else(|| VariableUnavailableReason::EvaluationLimit.into())
                    .and_then(|offset| {
                        storage::offset(
                            linear_storage.clone().unwrap_or_else(|| storage.clone()),
                            offset,
                        )
                    });
                let relationship = match &shape {
                    ValueShape::Array {
                        dimensions,
                        ordering,
                        ..
                    } => {
                        let indices = array_source_indices(dimensions, index)?;

                        if let Some(placement) = &reference.placement {
                            let bounds = placement
                                .dimensions
                                .iter()
                                .map(|dimension| (dimension.lower_bound, Some(dimension.count)))
                                .collect::<Vec<_>>();
                            child_storage = element_offset(&bounds, &placement.strides, &indices)
                                .and_then(|at| storage::offset(storage.clone(), at));
                        } else if *ordering == ArrayOrdering::ColumnMajor {
                            let at = element_byte_offset(dimensions, *ordering, &indices, stride)?;
                            child_storage = storage::offset(storage.clone(), at);
                        }

                        ValueChildRelationship::ArrayElement {
                            index,
                            indices: indices.into(),
                        }
                    }
                    _ => ValueChildRelationship::SliceElement { index },
                };

                (relationship, *element, child_storage)
            };

            let child_storage = storage_failure
                .clone()
                .map_or(child_storage, std::result::Result::Err);
            children.push(self.materialize_child(
                relationship,
                type_id,
                child_storage,
                context,
                runtime,
                budget,
            )?);

            if budget.exhaustion().is_some() {
                children.pop();
                break;
            }
        }

        if requested_end < full_requested_end && budget.exhaustion().is_none() {
            let _ = budget.consume_value_nodes(1);
        }

        Ok(ValueChildPage {
            stop_id: reference.stop_id,
            offset,
            total: reference.total,
            children: children.into(),
            completion: budget.completion(),
            usage: budget.usage(),
        })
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
