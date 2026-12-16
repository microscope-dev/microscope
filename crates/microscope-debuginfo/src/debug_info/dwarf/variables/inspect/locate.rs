use super::{
    Accessibility, Arc, BaseType, BaseTypeEncoding, ByteOrder, Capture, CodeInstanceId,
    ConstantValue, DecodedSlice, DwarfError, DwarfVariableInfo, DynamicAggregateChild,
    DynamicAggregateLayoutKey, Error, EvaluateError, FrameBase, FrameBaseCache, FrameBaseContext,
    ImageAddress, InspectionBudget, IntegerValue, LocationSelectionError, MAX_SLICE_WORDS,
    Metadata, MetadataAbsence, Object, PathStep, PlannedMemberStep, RecordMember,
    RecordMemberLayout, Resolved, Result, SliceWords, TypeId, TypeKind, TypeReference,
    TypeResolution, ValueChildren, ValueChildrenReference, ValueDescription, ValueShape,
    ValueStorage, VariableContext, VariableFunction, VariableRuntime, VariableUnavailableReason,
    VariableValue, VariableValueSource, Variant, VariantDiscriminant, VirtualAddress,
    array_byte_offset, complex_part, decode_address, decode_integer_value, element_offset,
    evaluate, evaluate_dynamic_aggregate_address, implicit_pointer_range, materialize_constant,
    select, selected_variant_index, significant_bytes, storage, storage_from_pieces,
    tagless_variant, unsigned_value,
};

impl DwarfVariableInfo {
    pub(in crate::debug_info::dwarf::variables) fn find_visible_object(
        &self,
        address: ImageAddress,
        selected: Option<CodeInstanceId>,
        name: &str,
        outermost: bool,
    ) -> Result<Object<'_>> {
        self.locals_read()?;
        let function = self
            .function_at(address)
            .ok_or_else(|| Error::VariableNotFound(name.to_owned()))?;
        let mut named = function
            .objects()
            .filter(|object| {
                object.instance() == selected
                    && object.name() == name
                    && self.visible_at(*object, address)
            })
            .collect::<Vec<_>>();
        let depths = named.iter().map(|object| object.lexical_depth());
        let depth = if outermost {
            depths.min()
        } else {
            depths.max()
        }
        .ok_or_else(|| Error::VariableNotFound(name.to_owned()))?;
        named.retain(|object| object.lexical_depth() == depth);
        let [object] = named.as_slice() else {
            return Err(Error::AmbiguousVariable(name.to_owned()));
        };

        Ok(*object)
    }

    pub(in crate::debug_info::dwarf::variables) fn located_data_object(
        &self,
        variable: Object<'_>,
        address: Option<ImageAddress>,
        runtime: &mut dyn VariableRuntime,
        frame_base_cache: &mut FrameBaseCache,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<ValueStorage, EvaluateError> {
        let storage = self.located_slot(variable, address, runtime, frame_base_cache, budget)?;
        let Some(pointer) = variable.escaped() else {
            return Ok(storage);
        };

        let byte_size = self
            .value_shape(pointer)
            .map_err(EvaluateError::from)?
            .byte_size();
        let size =
            usize::try_from(byte_size).map_err(|_| VariableUnavailableReason::EvaluationLimit)?;
        let (_, raw) = storage::read(&storage, size, runtime, budget)?;
        let address = decode_address(&raw, byte_size, self.target)?;
        if address.get() == 0 {
            return Err(VariableUnavailableReason::ValueAccess(
                microscope_core::ValueAccessUnavailableReason::NullPointer,
            )
            .into());
        }

        Ok(ValueStorage::Memory(address))
    }

    pub(super) fn located_slot(
        &self,
        variable: Object<'_>,
        address: Option<ImageAddress>,
        runtime: &mut dyn VariableRuntime,
        frame_base_cache: &mut FrameBaseCache,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<ValueStorage, EvaluateError> {
        if let Some(description) = variable.malformed() {
            return Err(EvaluateError::Malformed(description));
        }

        let type_id = match variable.type_info() {
            TypeResolution::Resolved(id) => id,
            TypeResolution::Malformed(description) => {
                return Err(EvaluateError::Malformed(description));
            }
        };

        let shape = self
            .value_shape(variable.escaped().unwrap_or(type_id))
            .map_err(EvaluateError::from)?;
        let description = match variable.value() {
            Metadata::Value(description) => description,
            Metadata::Absent(MetadataAbsence::NoLocation) => {
                return Err(EvaluateError::Unavailable(
                    VariableUnavailableReason::OptimizedOut(
                        microscope_core::OptimizedOutReason::NoLocation,
                    ),
                ));
            }
            Metadata::Absent(MetadataAbsence::NoFrameBase | MetadataAbsence::NotApplicable) => {
                return Err(EvaluateError::Malformed(
                    "data-object value cannot contain a frame-base absence".into(),
                ));
            }
            Metadata::Malformed(description) => {
                return Err(EvaluateError::Malformed(description));
            }
        };

        if let ValueDescription::Constant(constant) = &description {
            let constant = &**constant;

            if matches!(&shape, ValueShape::Scalar(base)
                if base.encoding == BaseTypeEncoding::ComplexFloating && base.byte_size > 8)
                && !matches!(constant, ConstantValue::Bytes(_))
            {
                return Err(EvaluateError::Malformed(
                    "a complex constant wider than 64 bits is not a block".into(),
                ));
            }

            let raw = materialize_constant(
                constant,
                usize::try_from(shape.byte_size())
                    .map_err(|_| VariableUnavailableReason::EvaluationLimit)?,
                self.target,
            )?;
            let end = raw.len();

            return Ok(ValueStorage::Bytes {
                source: VariableValueSource::Constant,
                raw,
                start: 0,
                end,
                address: None,
            });
        }

        let ValueDescription::Location(location) = description else {
            return Err(EvaluateError::Malformed(
                "constant value reached location lookup".into(),
            ));
        };

        let expression = select(self.locations().list(location), address)
            .map_err(|error| match error {
                LocationSelectionError::Unavailable(reason) => EvaluateError::Unavailable(reason),
                LocationSelectionError::Malformed(description) => {
                    EvaluateError::Malformed(description)
                }
            })?
            .ok_or({
                EvaluateError::Unavailable(VariableUnavailableReason::UnavailableAtInstruction)
            })?;
        let frame_base_location = variable.frame_base();
        let mut frame_base = FrameBase::Lazy(FrameBaseContext {
            location: &frame_base_location,
            tables: self.locations(),
            address,
            cache: frame_base_cache,
        });
        let pieces = evaluate(
            expression,
            self.endian,
            address,
            &mut frame_base,
            runtime,
            budget,
        )?;

        storage_from_pieces(
            &pieces,
            shape.byte_size(),
            shape.scalar(),
            self.endian,
            self.target,
            runtime,
        )
    }

    pub(super) fn read_scalar(
        &self,
        storage: &ValueStorage,
        base: &BaseType,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<(VariableValueSource, Arc<[u8]>, bool), EvaluateError> {
        let size = usize::try_from(base.byte_size)
            .map_err(|_| VariableUnavailableReason::EvaluationLimit)?;
        let significant = significant_bytes(base, self.target);
        let whole = storage::read(storage, size, runtime, budget);
        let Err(error) = whole else {
            return whole.map(|(source, raw)| (source, raw, false));
        };

        if significant == base.byte_size {
            return Err(error);
        }

        let narrowed = storage::narrow(storage.clone(), significant);
        let significant =
            usize::try_from(significant).map_err(|_| VariableUnavailableReason::EvaluationLimit)?;
        let Ok((source, raw)) = storage::read(&narrowed, significant, runtime, budget) else {
            return Err(error);
        };

        let mut padded = raw.to_vec();
        padded.resize(size, 0);

        Ok((source, padded.into(), true))
    }

    pub(super) fn decode_slice(
        &self,
        storage: &ValueStorage,
        byte_size: u64,
        words: SliceWords,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<DecodedSlice, EvaluateError> {
        let pointer_bytes = super::super::text::pointer_bytes(self);

        let word_count = byte_size / pointer_bytes as u64;
        if !byte_size.is_multiple_of(pointer_bytes as u64)
            || !(words.span()..=MAX_SLICE_WORDS).contains(&word_count)
        {
            return Err(EvaluateError::Malformed(
                "slice descriptor size does not match its target layout".into(),
            ));
        }

        let size =
            usize::try_from(byte_size).map_err(|_| VariableUnavailableReason::EvaluationLimit)?;
        let (source, raw) = storage::read(storage, size, runtime, budget)?;
        let word = |index: u8| {
            let start = usize::from(index) * pointer_bytes;
            raw.get(start..start + pointer_bytes)
                .ok_or_else(|| Arc::<str>::from("slice word is past its descriptor"))
                .and_then(|word| {
                    unsigned_value(word, self.target.byte_order)
                        .map_err(|reason| Arc::<str>::from(reason.to_string()))
                })
                .and_then(|value| {
                    u64::try_from(value)
                        .map_err(|_| Arc::<str>::from("slice word exceeds target address width"))
                })
        };

        let address = word(words.data)
            .map(VirtualAddress::new)
            .map_err(EvaluateError::Malformed)?;
        let length = word(words.length).map_err(EvaluateError::Malformed)?;
        let capacity = if let Some(capacity) = words.capacity {
            let capacity = word(capacity).map_err(EvaluateError::Malformed)?;
            if capacity < length {
                return Err(EvaluateError::Malformed(
                    "slice length exceeds its capacity".into(),
                ));
            }

            Some(capacity)
        } else {
            None
        };

        if address.get() == 0 && length != 0 {
            return Err(EvaluateError::Malformed(
                "non-empty slice has a null data pointer".into(),
            ));
        }

        Ok(DecodedSlice {
            source,
            raw,
            address,
            length,
            capacity,
        })
    }

    pub(super) fn function_value(
        &self,
        raw: &[u8],
        byte_size: u64,
        type_id: TypeId,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<(VariableValue, ValueChildren), EvaluateError> {
        let closure = decode_address(raw, byte_size, self.target)?;
        if closure.get() == 0 {
            let value = VariableValue::Function {
                code: None,
                function: None,
            };

            return Ok((value, ValueChildren::NotApplicable));
        }

        let size =
            usize::try_from(byte_size).map_err(|_| VariableUnavailableReason::EvaluationLimit)?;
        let (_, word) = storage::read(&ValueStorage::Memory(closure), size, runtime, budget)?;
        let code = decode_address(&word, byte_size, self.target)?;
        let function = runtime
            .image_address(code)
            .and_then(|address| self.catalog().go_function(address));
        let children = match function.map(VariableFunction::captures) {
            Some(Ok(captures)) if captures.is_empty() => ValueChildren::NotApplicable,
            Some(Ok(captures)) => ValueChildren::Available(Self::child_reference(
                &ValueStorage::Memory(closure),
                context,
                type_id,
                captures.len() as u64,
                None,
            )),
            Some(Err(_)) | None => {
                ValueChildren::Unavailable(VariableUnavailableReason::ValueAccess(
                    microscope_core::ValueAccessUnavailableReason::UndescribedClosure,
                ))
            }
        };

        let value = VariableValue::Function {
            code: Some(code),
            function: function.and_then(VariableFunction::name).map(Arc::from),
        };

        Ok((value, children))
    }

    pub(super) fn closure_captures(
        &self,
        closure: &ValueStorage,
        byte_size: u64,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<Vec<Capture>> {
        let malformed = |description: &str| {
            Error::debug_info(DwarfError::MalformedVariable(description.into()))
        };

        let size =
            usize::try_from(byte_size).map_err(|_| malformed("function value is too wide"))?;
        let captures = storage::read(closure, size, runtime, budget)
            .and_then(|(_, word)| decode_address(&word, byte_size, self.target))
            .ok()
            .and_then(|code| runtime.image_address(code))
            .and_then(|address| self.catalog().go_function(address))
            .map(VariableFunction::captures);

        match captures {
            Some(Ok(captures)) => Ok(captures),
            _ => Err(malformed(
                "the closure's captures changed while it was inspected",
            )),
        }
    }

    pub(super) fn capture_member(
        &self,
        capture: &Capture,
        image: microscope_core::ModuleImageId,
    ) -> Result<(RecordMember, bool)> {
        let malformed = |description: &str| {
            Error::debug_info(DwarfError::MalformedVariable(description.into()))
        };

        let TypeResolution::Resolved(type_id) = &capture.type_info else {
            return Err(malformed(
                "a closure's captured variable has a malformed type",
            ));
        };

        let (name, type_id, by_reference) = match capture.name.strip_prefix('&') {
            None => (Arc::clone(&capture.name), *type_id, false),
            Some(name) => {
                let pointer = self.type_info(*type_id).map_err(|description| {
                    Error::debug_info(DwarfError::MalformedVariable(description))
                })?;
                let TypeKind::Pointer {
                    target: Some(target),
                    ..
                } = pointer.kind
                else {
                    return Err(malformed(
                        "a variable a closure captured by reference is not a pointer",
                    ));
                };

                (Arc::from(name), target.id, true)
            }
        };

        let member = RecordMember {
            name: Some(name),
            type_ref: TypeReference { image, id: type_id },
            layout: RecordMemberLayout::ByteOffset(capture.offset),
            accessibility: Accessibility::Public,
            artificial: false,
            embedded: false,
            declaration: None,
        };

        Ok((member, by_reference))
    }

    pub(super) fn complex_part_type(&self, base: &BaseType) -> Option<TypeId> {
        if base.encoding != BaseTypeEncoding::ComplexFloating {
            return None;
        }

        let part = complex_part(base);
        self.type_facts()
            .complex_part(&part.base_name, part.byte_size)
    }

    pub(super) fn child_reference(
        storage: &ValueStorage,
        context: VariableContext,
        target_type: TypeId,
        total: u64,
        active_variant: Option<usize>,
    ) -> Arc<ValueChildrenReference> {
        Arc::new(ValueChildrenReference {
            stop_id: context.stop_id,
            context: context.context,
            frame: context.frame,
            module: context.module,
            image: context.image,
            context_address: context.address,
            target_type,
            storage: storage.clone(),
            total,
            active_variant,
            view: None,
            placement: None,
        })
    }

    pub(super) fn bit_field_storage(
        &self,
        storage: &ValueStorage,
        type_id: TypeId,
        bit_offset: u64,
        bit_size: u64,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<ValueStorage, EvaluateError> {
        let shape = self.value_shape(type_id).map_err(EvaluateError::from)?;
        let base = match &shape {
            ValueShape::Scalar(base) => base,
            ValueShape::Enumeration { representation, .. } => representation,
            _ => {
                return Err(EvaluateError::Unavailable(
                    VariableUnavailableReason::ValueAccess(
                        microscope_core::ValueAccessUnavailableReason::NonIntegralBitField,
                    ),
                ));
            }
        };

        let storage_bits = base
            .byte_size
            .checked_mul(8)
            .ok_or(VariableUnavailableReason::EvaluationLimit)?;
        if bit_size == 0 || bit_size > storage_bits || bit_size > 128 {
            return Err(EvaluateError::Malformed(
                "bit-field width exceeds its declared scalar storage".into(),
            ));
        }

        let mut value = storage::read_bits(
            storage,
            bit_offset,
            bit_size,
            self.target.byte_order,
            runtime,
            budget,
        )?;

        if matches!(
            base.encoding,
            BaseTypeEncoding::Signed | BaseTypeEncoding::SignedCharacter
        ) && bit_size < 128
            && value & (1_u128 << (bit_size - 1)) != 0
        {
            value |= u128::MAX << bit_size;
        }

        let byte_size = usize::try_from(base.byte_size)
            .map_err(|_| VariableUnavailableReason::EvaluationLimit)?;
        let full = value.to_le_bytes();
        let mut raw = full
            .get(..byte_size)
            .ok_or_else(|| EvaluateError::Malformed("bit-field storage exceeds 16 bytes".into()))?
            .to_vec();

        if self.target.byte_order == ByteOrder::Big {
            raw.reverse();
        }

        let raw: Arc<[u8]> = raw.into();
        let end = raw.len();

        Ok(ValueStorage::Bytes {
            source: VariableValueSource::Computed,
            raw,
            start: 0,
            end,
            address: None,
        })
    }

    pub(super) fn runtime_member_storage(
        &self,
        storage: &ValueStorage,
        aggregate: TypeId,
        child: DynamicAggregateChild,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<ValueStorage, EvaluateError> {
        let object_address = storage::concrete_address(storage).ok_or({
            EvaluateError::Unavailable(VariableUnavailableReason::ValueAccess(
                microscope_core::ValueAccessUnavailableReason::NoConcreteObjectAddress,
            ))
        })?;
        let key = DynamicAggregateLayoutKey { aggregate, child };
        let address = evaluate_dynamic_aggregate_address(
            self.type_facts(),
            self.locations(),
            key,
            self.endian,
            runtime,
            budget,
            object_address,
        )?;

        Ok(ValueStorage::Memory(address))
    }

    pub(super) fn active_variant_from_storage(
        &self,
        storage: &ValueStorage,
        aggregate: TypeId,
        discriminant: &VariantDiscriminant,
        variants: &[Variant],
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<Option<usize>, EvaluateError> {
        self.variant_selection_from_storage(
            storage,
            aggregate,
            discriminant,
            variants,
            runtime,
            budget,
        )
        .map(|(_, active)| active)
    }

    pub(super) fn variant_selection_from_storage(
        &self,
        storage: &ValueStorage,
        aggregate: TypeId,
        discriminant: &VariantDiscriminant,
        variants: &[Variant],
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<(Option<IntegerValue>, Option<usize>), EvaluateError> {
        let VariantDiscriminant::Stored(member) = discriminant else {
            return tagless_variant(&*self.types, aggregate)
                .map(|index| (None, Some(index)))
                .ok_or_else(|| {
                    EvaluateError::Unavailable(
                        microscope_core::UnsupportedVariableFeature::TypeRepresentation.into(),
                    )
                });
        };

        let shape = self.value_shape(member.type_ref.id)?;
        let representation = match &shape {
            ValueShape::Scalar(base)
                if !matches!(
                    base.encoding,
                    BaseTypeEncoding::Floating | BaseTypeEncoding::ComplexFloating
                ) =>
            {
                base
            }
            ValueShape::Enumeration { representation, .. } => representation,
            _ => {
                return Err(EvaluateError::Malformed(
                    "variant discriminator type is not integral".into(),
                ));
            }
        };

        let selected = self.aggregate_child_storage(
            storage,
            aggregate,
            DynamicAggregateChild::Discriminant,
            member.type_ref.id,
            member.layout,
            runtime,
            budget,
        )?;
        let size = usize::try_from(representation.byte_size)
            .map_err(|_| VariableUnavailableReason::EvaluationLimit)?;
        let (_, raw) = storage::read(&selected, size, runtime, budget)?;
        let value = decode_integer_value(representation, &raw, self.target.byte_order)
            .map_err(EvaluateError::Malformed)?;
        let active = selected_variant_index(variants, value).map_err(EvaluateError::Malformed)?;

        Ok((Some(value), active))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "implicit-pointer resolution requires target bounds and the shared evaluation context"
    )]
    pub(super) fn resolve_implicit_pointer(
        &self,
        debug_info_offset: u64,
        byte_offset: i64,
        target: TypeId,
        address: Option<ImageAddress>,
        runtime: &mut dyn VariableRuntime,
        frame_base_cache: &mut FrameBaseCache,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<ValueStorage, EvaluateError> {
        let Some(object) = self.catalog().object_at_offset(debug_info_offset) else {
            return self.procedure_referent(
                debug_info_offset,
                byte_offset,
                target,
                address,
                runtime,
                budget,
            );
        };

        let referenced_type = match object.type_info() {
            TypeResolution::Resolved(id) => id,
            TypeResolution::Malformed(description) => {
                return Err(EvaluateError::Malformed(description));
            }
        };

        let referenced_size = self.value_shape(referenced_type)?.byte_size();
        let target_size = self.value_shape(target)?.byte_size();
        implicit_pointer_range(byte_offset, target_size, referenced_size)
            .map_err(EvaluateError::Unavailable)?;
        let referenced =
            self.located_data_object(object, address, runtime, frame_base_cache, budget)?;
        if matches!(referenced, ValueStorage::ImplicitPointer { .. }) {
            return Err(EvaluateError::Unavailable(
                microscope_core::UnsupportedVariableFeature::CrossDieEvaluation.into(),
            ));
        }

        storage::offset(referenced, byte_offset)
    }

    pub(super) fn procedure_referent(
        &self,
        debug_info_offset: u64,
        byte_offset: i64,
        target: TypeId,
        address: Option<ImageAddress>,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<ValueStorage, EvaluateError> {
        let procedure = self.catalog().procedure(debug_info_offset).ok_or_else(|| {
            EvaluateError::Unavailable(
                microscope_core::UnsupportedVariableFeature::CrossDieEvaluation.into(),
            )
        })?;
        let location = match procedure {
            Metadata::Value(location) => location,
            Metadata::Absent(_) => {
                return Err(VariableUnavailableReason::OptimizedOut(
                    microscope_core::OptimizedOutReason::NoLocation,
                )
                .into());
            }
            Metadata::Malformed(description) => {
                return Err(EvaluateError::Malformed(description));
            }
        };

        let expression = select(self.locations().list(location), address)
            .map_err(|error| match error {
                LocationSelectionError::Unavailable(reason) => EvaluateError::Unavailable(reason),
                LocationSelectionError::Malformed(description) => {
                    EvaluateError::Malformed(description)
                }
            })?
            .ok_or(EvaluateError::Unavailable(
                VariableUnavailableReason::UnavailableAtInstruction,
            ))?;

        let pieces = evaluate(
            expression,
            self.endian,
            address,
            &mut FrameBase::Unsupported,
            runtime,
            budget,
        )?;
        let [
            gimli::Piece {
                size_in_bits: None,
                bit_offset: None,
                location: gimli::Location::Bytes { value },
            },
        ] = pieces.as_slice()
        else {
            return Err(microscope_core::UnsupportedVariableFeature::ImplicitPointer.into());
        };

        let raw: Arc<[u8]> = Arc::from(value.slice());
        let target_size = self.value_shape(target)?.byte_size();
        let (start, _) = implicit_pointer_range(byte_offset, target_size, raw.len() as u64)
            .map_err(EvaluateError::Unavailable)?;

        let end = raw.len();
        Ok(ValueStorage::Bytes {
            source: VariableValueSource::Constant,
            raw,
            start: usize::try_from(start)
                .map_err(|_| VariableUnavailableReason::EvaluationLimit)?,
            end,
            address: None,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "steps run against one frame's runtime, frame base, and budget"
    )]
    #[expect(
        clippy::too_many_lines,
        reason = "each storage transition keeps its own typed failure"
    )]
    pub(in crate::debug_info::dwarf::variables) fn apply_steps(
        &self,
        mut storage: ValueStorage,
        steps: &[PathStep],
        indices: &[i128],
        address: Option<ImageAddress>,
        runtime: &mut dyn VariableRuntime,
        frame_base: &mut FrameBaseCache,
        budget: &mut InspectionBudget,
    ) -> Result<std::result::Result<ValueStorage, EvaluateError>> {
        macro_rules! attempt {
            ($result:expr) => {
                match $result {
                    Ok(value) => value,
                    Err(error) => return Ok(Err(error)),
                }
            };
        }

        for step in steps {
            storage = match step {
                PathStep::Dereference {
                    target,
                    byte_size,
                    address_class,
                } => {
                    storage = storage::narrow(storage, *byte_size);

                    if let ValueStorage::ImplicitPointer {
                        debug_info_offset,
                        byte_offset,
                    } = storage
                    {
                        attempt!(self.resolve_implicit_pointer(
                            debug_info_offset,
                            byte_offset,
                            *target,
                            address,
                            runtime,
                            frame_base,
                            budget,
                        ))
                    } else {
                        if *address_class != 0 {
                            return Ok(Err(EvaluateError::Unavailable(
                                VariableUnavailableReason::ValueAccess(
                                    microscope_core::ValueAccessUnavailableReason::AddressClass(
                                        *address_class,
                                    ),
                                ),
                            )));
                        }

                        let size =
                            attempt!(usize::try_from(*byte_size).map_err(|_| {
                                VariableUnavailableReason::EvaluationLimit.into()
                            }));
                        let (_, raw) = attempt!(storage::read(&storage, size, runtime, budget));
                        let pointer = attempt!(decode_address(&raw, *byte_size, self.target));
                        if pointer.get() == 0 {
                            return Ok(Err(EvaluateError::Unavailable(
                                VariableUnavailableReason::ValueAccess(
                                    microscope_core::ValueAccessUnavailableReason::NullPointer,
                                ),
                            )));
                        }

                        ValueStorage::Memory(pointer)
                    }
                }
                PathStep::ArrayIndex { .. } => {
                    let byte_offset = array_byte_offset(step, indices)?.unwrap_or_default();
                    attempt!(storage::offset(storage, byte_offset))
                }
                PathStep::RuntimeArrayIndex { array } => {
                    let shape = attempt!(self.value_shape(*array).map_err(EvaluateError::from));

                    match attempt!(super::super::runtime_array::resolve_runtime_array(
                        self, &shape, &storage, address, runtime, budget
                    )) {
                        Resolved::Elements {
                            data,
                            dimensions,
                            strides,
                        } => {
                            if indices.len() != dimensions.len() {
                                return Err(Error::InvalidValueExpression(format!(
                                    "an array of {} dimensions takes as many indices, not {}",
                                    dimensions.len(),
                                    indices.len()
                                )));
                            }

                            let at = attempt!(element_offset(&dimensions, &strides, indices));
                            attempt!(storage::offset(data, at))
                        }
                        Resolved::NotAllocated | Resolved::NotAssociated => {
                            return Ok(Err(EvaluateError::Unavailable(
                                VariableUnavailableReason::ValueAccess(
                                    microscope_core::ValueAccessUnavailableReason::NullPointer,
                                ),
                            )));
                        }
                    }
                }

                PathStep::SliceIndex {
                    element_size,
                    descriptor_size,
                    words,
                } => {
                    let [index] = indices else {
                        return Err(Error::InvalidValueExpression(format!(
                            "a slice takes one index, not {}",
                            indices.len()
                        )));
                    };

                    let index =
                        u64::try_from(*index).map_err(|_| Error::ValueIndexOutOfBounds {
                            index: *index,
                            lower_bound: 0,
                            count: 0,
                        })?;
                    let decoded = attempt!(self.decode_slice(
                        &storage,
                        *descriptor_size,
                        *words,
                        runtime,
                        budget,
                    ));
                    if index >= decoded.length {
                        return Ok(Err(EvaluateError::Unavailable(
                            VariableUnavailableReason::IndexOutOfBounds {
                                index: i128::from(index),
                                lower_bound: 0,
                                count: decoded.length,
                            },
                        )));
                    }

                    let byte_offset = attempt!(
                        index
                            .checked_mul(*element_size)
                            .and_then(|offset| i64::try_from(offset).ok())
                            .ok_or_else(|| VariableUnavailableReason::EvaluationLimit.into())
                    );
                    attempt!(storage::offset(
                        ValueStorage::Memory(decoded.address),
                        byte_offset,
                    ))
                }
                PathStep::Member(step) => {
                    let PlannedMemberStep {
                        aggregate,
                        child,
                        member,
                        required_variant,
                    } = step.as_ref();

                    if let Some((required, discriminant, variants)) = required_variant {
                        let active = attempt!(self.active_variant_from_storage(
                            &storage,
                            *aggregate,
                            discriminant,
                            variants,
                            runtime,
                            budget,
                        ));
                        if active != Some(*required) {
                            let name = variants
                                .get(*required)
                                .and_then(|variant| variant.name.as_deref())
                                .unwrap_or("<anonymous>");
                            return Ok(Err(EvaluateError::Unavailable(
                                VariableUnavailableReason::ValueAccess(
                                    microscope_core::ValueAccessUnavailableReason::InactiveVariant(
                                        Some(name.into()),
                                    ),
                                ),
                            )));
                        }
                    }

                    attempt!(self.aggregate_child_storage(
                        &storage,
                        *aggregate,
                        *child,
                        member.type_ref.id,
                        member.layout,
                        runtime,
                        budget,
                    ))
                }
                PathStep::Unavailable(reason) => {
                    return Ok(Err(EvaluateError::Unavailable(reason.clone())));
                }
            };
        }

        Ok(Ok(storage))
    }
}
