use super::{
    Accessibility, Arc, BTreeMap, BaseType, BaseTypeEncoding, Built, BuiltTypes, DeclaredSource,
    DieKey, DieWalk, EnumerationOrigin, Enumerator, Files, HashSet, HashSetExt, IntegerValue,
    IntoParallelRefIterator, MAX_RECORD_CHILDREN, MAX_TYPE_RESOLUTION_DEPTH,
    MEMBER_DECLARATION_CHUNK, NamedConstantCollection, ParallelIterator, ParallelSliceMut, Reader,
    RecordKind, RecordMemberLayout, ReferenceKind, Seen, SourceLanguage, TargetRequirement,
    TypeArenaBuilder, TypeEntry, TypeId, TypeInfo, TypeKind, TypeReference, Units,
    UnsignedConstant, base_type_encoding, complex_part, constant_member_offset, copy_name,
    declare_members, declared_source, die_reference_with_signatures, enumeration_constant,
    inline_storage_cycle_nodes, integer_encoding, is_floating, is_type_die_tag, malformed,
    modifier_keyword, modifier_type_name, opaque, origin_chain, propagate_wrapper_sizes, resolved,
    strict_flag, unsigned_constant,
};

impl<'data> TypeArenaBuilder<'_, 'data> {
    pub(super) fn record_accessibility(
        entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
        record_kind: RecordKind,
    ) -> std::result::Result<Accessibility, Arc<str>> {
        match entry.attr_value(gimli::DW_AT_accessibility) {
            Some(gimli::AttributeValue::Accessibility(value))
                if value == gimli::DW_ACCESS_public =>
            {
                Ok(Accessibility::Public)
            }

            Some(gimli::AttributeValue::Accessibility(value))
                if value == gimli::DW_ACCESS_protected =>
            {
                Ok(Accessibility::Protected)
            }

            Some(gimli::AttributeValue::Accessibility(value))
                if value == gimli::DW_ACCESS_private =>
            {
                Ok(Accessibility::Private)
            }
            None if record_kind == RecordKind::Class => Ok(Accessibility::Private),
            None => Ok(Accessibility::Public),
            Some(_) => Err("record accessibility has an invalid encoding".into()),
        }
    }

    pub(super) fn record_byte_layout(
        entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
    ) -> RecordMemberLayout {
        entry
            .attr(gimli::DW_AT_data_member_location)
            .and_then(constant_member_offset)
            .map_or(RecordMemberLayout::Runtime, RecordMemberLayout::ByteOffset)
    }

    pub(super) fn mandatory_attribute_defect(
        &self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
    ) -> Option<Arc<str>> {
        match entry.tag() {
            gimli::DW_TAG_base_type => base_type_encoding(entry).err(),
            gimli::DW_TAG_reference_type | gimli::DW_TAG_rvalue_reference_type => self
                .target_defect(
                    entry,
                    unit_index,
                    "reference type",
                    TargetRequirement::Required,
                ),
            gimli::DW_TAG_typedef | gimli::DW_TAG_template_alias => {
                strict_flag(entry, gimli::DW_AT_declaration)
                    .err()
                    .or_else(|| {
                        self.target_defect(
                            entry,
                            unit_index,
                            "named type",
                            TargetRequirement::Optional,
                        )
                    })
            }

            gimli::DW_TAG_array_type
            | gimli::DW_TAG_coarray_type
            | gimli::DW_TAG_set_type
            | gimli::DW_TAG_file_type
            | gimli::DW_TAG_dynamic_type
            | gimli::DW_TAG_ptr_to_member_type
            | gimli::DW_TAG_packed_type
            | gimli::DW_TAG_shared_type => {
                self.target_defect(entry, unit_index, "type", TargetRequirement::Required)
            }

            _ => self.target_defect(entry, unit_index, "type", TargetRequirement::Optional),
        }
    }

    pub(super) fn target_defect(
        &self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        kind: &str,
        requirement: TargetRequirement,
    ) -> Option<Arc<str>> {
        match die_reference_with_signatures(
            entry.attr_value(gimli::DW_AT_type),
            unit_index,
            self.units,
            self.type_signatures,
        ) {
            Ok(Some(key)) => {
                let target = self
                    .context
                    .die_offsets
                    .get(key.unit)
                    .filter(|offsets| offsets.contains(key.offset))
                    .and_then(|_| self.units.get(key.unit))
                    .and_then(|unit| unit.entry(gimli::UnitOffset(key.offset)).ok());
                match target {
                    None => Some(format!("{kind} target does not identify a DIE").into()),
                    Some(target) if !is_type_die_tag(target.tag()) => {
                        Some(format!("{kind} target has non-type tag {:?}", target.tag()).into())
                    }
                    Some(_) => None,
                }
            }
            Ok(None) => match requirement {
                TargetRequirement::Required => Some(format!("{kind} has no target").into()),
                TargetRequirement::Optional => None,
            },
            Err(error) => Some(error.to_string().into()),
        }
    }

    pub(super) fn build_base_type(
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        explicit_size: Option<u64>,
    ) -> Built {
        let name = explicit_name.unwrap_or_else(|| Arc::from("<unnamed base type>"));
        let byte_size = explicit_size.ok_or("base type has no byte size")?;
        if byte_size == 0 {
            let kind = if name.as_ref() == "void" {
                TypeKind::Unspecified
            } else {
                TypeKind::Record {
                    kind: RecordKind::Struct,
                    members: Arc::from([]),
                    bases: Arc::from([]),
                    incomplete: false,
                }
            };

            return Ok(resolved(reference, name, Some(0), kind));
        }

        let raw_encoding = gimli::DwAte(base_type_encoding(entry)?);
        let encoding = match raw_encoding {
            gimli::DW_ATE_float => Some(BaseTypeEncoding::Floating),
            gimli::DW_ATE_complex_float if byte_size % 2 == 0 => {
                Some(BaseTypeEncoding::ComplexFloating)
            }

            gimli::DW_ATE_UTF if matches!(byte_size, 1 | 2 | 4) => {
                Some(BaseTypeEncoding::UnsignedCharacter)
            }

            gimli::DW_ATE_signed if name.as_ref() == "wchar_t" => {
                Some(BaseTypeEncoding::SignedCharacter)
            }
            gimli::DW_ATE_unsigned if name.as_ref() == "wchar_t" => {
                Some(BaseTypeEncoding::UnsignedCharacter)
            }
            _ => integer_encoding(raw_encoding),
        };

        let Some(encoding) = encoding else {
            return Ok(opaque(
                reference,
                name,
                Some(byte_size),
                format!("base type encoding {raw_encoding:?} is unsupported"),
            ));
        };

        let bit_size = match entry.attr(gimli::DW_AT_bit_size).map(unsigned_constant) {
            None => None,
            Some(UnsignedConstant::Value(0)) => {
                return Err("base type has a zero bit size".into());
            }
            Some(UnsignedConstant::Value(bit_size)) if bit_size <= byte_size.saturating_mul(8) => {
                Some(bit_size)
            }
            Some(UnsignedConstant::Value(_) | UnsignedConstant::Oversized) => {
                return Err("base type bit size exceeds its byte storage".into());
            }
            Some(UnsignedConstant::NonConstant) => {
                return Err("DW_AT_bit_size is not an unsigned integer constant".into());
            }
        };

        // Zig names odd-width integers, like u65, but gives only their storage size.
        let bit_size = bit_size.or_else(|| {
            name.strip_prefix(['i', 'u'])?
                .parse::<u64>()
                .ok()
                .filter(|bits| *bits > 0 && *bits < byte_size.saturating_mul(8))
        });

        let base = BaseType {
            name: Arc::clone(&name),
            base_name: Arc::clone(&name),
            encoding,
            byte_size,
            bit_size,
        };

        Ok(resolved(
            reference,
            name,
            Some(byte_size),
            TypeKind::Base(base),
        ))
    }

    pub(in crate::debug_info::dwarf::variables) fn resolved_integer_base(
        &self,
        id: TypeId,
    ) -> std::result::Result<BaseType, Arc<str>> {
        let mut current = id;
        let mut visited = HashSet::new();

        loop {
            if !visited.insert(current) {
                return Err("enumeration underlying type contains a wrapper cycle".into());
            }

            let entry = self
                .entries
                .get(current.index())
                .ok_or_else(|| Arc::from("enumeration underlying type is outside the arena"))?;
            let info = match entry {
                TypeEntry::Resolved(info) => info,
                TypeEntry::Malformed(reason) => return Err(Arc::clone(reason)),
                TypeEntry::Building => {
                    return Err("enumeration underlying type did not finish building".into());
                }
            };

            match &info.kind {
                TypeKind::Base(base) if !is_floating(base.encoding) => {
                    return Ok(base.clone());
                }
                TypeKind::Enumeration { representation, .. } => {
                    return Ok(representation.clone());
                }

                TypeKind::Modified { target, .. }
                | TypeKind::Named {
                    target: Some(target),
                    ..
                } => {
                    current = target.id;
                }
                TypeKind::Base(_) => {
                    return Err("enumeration underlying type is not integral".into());
                }
                _ => return Err("enumeration underlying type is not an integer type".into()),
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "enumeration normalization validates representation and ordered symbols together"
    )]
    pub(super) fn build_enumeration_type(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        explicit_size: Option<u64>,
    ) -> Built {
        let name = explicit_name.unwrap_or_else(|| {
            Arc::from(format!("<anonymous enumeration@0x{:x}>", entry.offset().0))
        });
        let underlying = self.target(entry, unit_index)?;
        let mut representation = if let Some(underlying) = underlying {
            self.resolved_integer_base(underlying.id)?
        } else {
            let byte_size = explicit_size
                .ok_or("enumeration has neither an underlying type nor a byte size")?;
            if byte_size == 0 {
                return Err("enumeration has a zero byte size".into());
            }

            let Ok(raw_encoding) = base_type_encoding(entry) else {
                return Err("enumeration without an underlying type has no encoding".into());
            };

            BaseType {
                name: Arc::clone(&name),
                base_name: Arc::clone(&name),
                encoding: integer_encoding(gimli::DwAte(raw_encoding))
                    .ok_or("enumeration encoding is not an integral encoding")?,
                byte_size,
                bit_size: None,
            }
        };

        let byte_size = explicit_size.unwrap_or(representation.byte_size);
        if byte_size == 0 {
            return Err("enumeration has a zero byte size".into());
        }

        if byte_size != representation.byte_size {
            return Err("enumeration byte size differs from its underlying type".into());
        }

        if let Some(attribute) = entry.attr(gimli::DW_AT_encoding) {
            let enum_encoding = match unsigned_constant(attribute) {
                UnsignedConstant::Value(value) => u8::try_from(value).ok(),
                UnsignedConstant::Oversized | UnsignedConstant::NonConstant => None,
            };

            let compatible = enum_encoding.is_some_and(|encoding| {
                matches!(
                    (gimli::DwAte(encoding), representation.encoding),
                    (gimli::DW_ATE_boolean, BaseTypeEncoding::Boolean)
                        | (
                            gimli::DW_ATE_signed | gimli::DW_ATE_signed_char,
                            BaseTypeEncoding::Signed | BaseTypeEncoding::SignedCharacter
                        )
                        | (
                            gimli::DW_ATE_unsigned | gimli::DW_ATE_unsigned_char,
                            BaseTypeEncoding::Unsigned | BaseTypeEncoding::UnsignedCharacter
                        )
                )
            });
            if !compatible {
                return Err("enumeration encoding differs from its underlying type".into());
            }
        }

        if let Some(attribute) = entry.attr(gimli::DW_AT_bit_size) {
            representation.bit_size = match unsigned_constant(attribute) {
                UnsignedConstant::Value(0) => {
                    return Err("enumeration has a zero bit size".into());
                }
                UnsignedConstant::Value(value) if value <= byte_size.saturating_mul(8) => {
                    Some(value)
                }

                UnsignedConstant::Value(_)
                | UnsignedConstant::Oversized
                | UnsignedConstant::NonConstant => {
                    return Err("enumeration bit size is not valid for its byte storage".into());
                }
            };
        }

        representation.name = Arc::clone(&name);

        let unit = crate::debug_info::dwarf::variables::unit_at(self.units, unit_index);
        let mut enumerators = Vec::new();
        let mut children = self.children(unit_index, entry.offset())?;

        while let Some(child) = children.next_child()? {
            if matches!(
                child.tag(),
                gimli::DW_TAG_subprogram
                    | gimli::DW_TAG_template_type_parameter
                    | gimli::DW_TAG_template_value_parameter
            ) {
                continue;
            }

            if child.tag() != gimli::DW_TAG_enumerator {
                return Err(format!(
                    "enumeration contains unsupported direct child {:?}",
                    child.tag()
                )
                .into());
            }

            if enumerators.len() >= MAX_RECORD_CHILDREN
                || self
                    .budget
                    .charge("symbolic names", size_of::<Enumerator>())
                    .is_err()
            {
                return Ok(opaque(
                    reference,
                    name,
                    Some(byte_size),
                    "enumerator metadata exceeds its resource limit",
                ));
            }

            let enumerator_name = copy_name(self.dwarf, unit, child)
                .map_err(malformed)?
                .ok_or("enumerator has no name")?;
            let value = child
                .attr_value(gimli::DW_AT_const_value)
                .ok_or("enumerator has no constant value")?;
            enumerators.push(Enumerator {
                name: enumerator_name,
                value: enumeration_constant(value, &representation, self.byte_order)?,
            });
        }

        let scoped = strict_flag(entry, gimli::DW_AT_enum_class)?;

        Ok(resolved(
            reference,
            name,
            Some(byte_size),
            TypeKind::Enumeration {
                representation,
                underlying,
                enumerators: enumerators.into(),
                origin: EnumerationOrigin::Language,
                scoped,
            },
        ))
    }

    pub(super) fn build_signature_type(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
    ) -> Built {
        let returns = self.target(entry, unit_index)?;
        let mut parameters = Vec::new();
        let mut variadic = false;
        let mut children = self.children(unit_index, entry.offset())?;

        while let Some(child) = children.next_child()? {
            match child.tag() {
                gimli::DW_TAG_formal_parameter => {
                    if parameters.len() >= MAX_RECORD_CHILDREN {
                        return Ok(opaque(
                            reference,
                            explicit_name.unwrap_or_else(|| Arc::from("<function>")),
                            None,
                            "parameter metadata exceeds its resource limit",
                        ));
                    }

                    parameters.push(
                        self.target(child, unit_index)?
                            .ok_or("a function type's parameter has no type")?,
                    );
                }
                gimli::DW_TAG_unspecified_parameters => variadic = true,
                _ => {}
            }
        }

        let prototyped = strict_flag(entry, gimli::DW_AT_prototyped)?;
        let kind = TypeKind::Signature {
            returns,
            parameters: parameters.into(),
            variadic,
            prototyped,
        };

        let name = explicit_name.unwrap_or_else(|| Arc::from("<function>"));

        Ok(resolved(reference, name, None, kind))
    }

    pub(in crate::debug_info::dwarf::variables) fn target(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
    ) -> std::result::Result<Option<TypeReference>, Arc<str>> {
        self.type_reference(unit_index, entry.attr_value(gimli::DW_AT_type))
    }

    pub(in crate::debug_info::dwarf::variables) fn named_constants(
        &mut self,
    ) -> BTreeMap<Arc<str>, IntegerValue> {
        let units: &Units<'data> = self.units;
        let found = units
            .par_iter()
            .map(|unit| {
                let mut found = Vec::new();
                let Ok(mut walk) = DieWalk::new(unit) else {
                    return found;
                };

                while let Ok(Some(die)) = walk.next() {
                    if die.depth != 1 || die.tag != gimli::DW_TAG_constant {
                        continue;
                    }

                    let Ok(entry) = walk.decode() else {
                        break;
                    };

                    found.push(entry.clone());
                }

                found
            })
            .collect::<Vec<_>>();
        let mut constants = BTreeMap::new();

        for (unit_index, found) in found.iter().enumerate() {
            let unit = crate::debug_info::dwarf::variables::unit_at(units, unit_index);
            for entry in found {
                let (Ok(Some(name)), Some(value)) = (
                    copy_name(self.dwarf, unit, entry),
                    entry.attr_value(gimli::DW_AT_const_value),
                ) else {
                    continue;
                };

                let Ok(Some(target)) = self.target(entry, unit_index) else {
                    continue;
                };

                let Some(TypeEntry::Resolved(TypeInfo {
                    kind: TypeKind::Base(base),
                    ..
                })) = self.entries.get(target.id.index())
                else {
                    continue;
                };

                if matches!(base.encoding, BaseTypeEncoding::Floating) {
                    continue;
                }

                if let Ok(value) = enumeration_constant(value, base, self.byte_order) {
                    constants.insert(name, value);
                }
            }
        }

        constants
    }

    pub(in crate::debug_info::dwarf::variables) fn populate_go_named_constants(&mut self) {
        let mut constants = BTreeMap::<TypeId, NamedConstantCollection>::new();
        for (unit_index, unit) in self.units.iter().enumerate() {
            if self.language(unit_index) != SourceLanguage::Go {
                continue;
            }

            let Ok(mut walk) = DieWalk::new(unit) else {
                continue;
            };

            while let Ok(Some(die)) = walk.next() {
                if die.tag != gimli::DW_TAG_constant {
                    continue;
                }

                let Ok(entry) = walk.decode() else {
                    break;
                };

                let Ok(Some(target)) = self.target(entry, unit_index) else {
                    continue;
                };

                let target = target.id;
                let Some(TypeEntry::Resolved(info)) = self.entries.get(target.index()) else {
                    continue;
                };

                let TypeKind::Base(base) = &info.kind else {
                    continue;
                };

                if !info.name.contains('.') || is_floating(base.encoding) {
                    continue;
                }

                let representation = base.clone();
                let enumerator = copy_name(self.dwarf, unit, entry)
                    .map_err(|error| Arc::from(error.to_string()))
                    .and_then(|name| name.ok_or_else(|| Arc::from("typed Go constant has no name")))
                    .and_then(|name| {
                        entry
                            .attr_value(gimli::DW_AT_const_value)
                            .ok_or_else(|| Arc::from("typed Go constant has no value"))
                            .and_then(|value| {
                                enumeration_constant(value, &representation, self.byte_order)
                            })
                            .map(|value| Enumerator { name, value })
                    });

                let symbolic_limit = enumerator.is_ok()
                    && self
                        .budget
                        .charge("symbolic names", size_of::<Enumerator>())
                        .is_err();
                let collection = constants
                    .entry(target)
                    .or_insert_with(|| NamedConstantCollection::Enumerators(Vec::new()));

                if symbolic_limit {
                    *collection = NamedConstantCollection::Limit;
                    continue;
                }

                match (collection, enumerator) {
                    (NamedConstantCollection::Enumerators(values), Ok(enumerator))
                        if values.len() < MAX_RECORD_CHILDREN =>
                    {
                        values.push(enumerator);
                    }
                    (collection @ NamedConstantCollection::Enumerators(_), Ok(_)) => {
                        *collection = NamedConstantCollection::Limit;
                    }
                    (collection @ NamedConstantCollection::Enumerators(_), Err(reason)) => {
                        *collection = NamedConstantCollection::Malformed(reason);
                    }
                    (NamedConstantCollection::Malformed(_) | NamedConstantCollection::Limit, _) => {
                    }
                }
            }
        }

        self.declare_go_named_constants(constants);
    }

    pub(super) fn declare_go_named_constants(
        &mut self,
        constants: BTreeMap<TypeId, NamedConstantCollection>,
    ) {
        for (target, collection) in constants {
            match collection {
                NamedConstantCollection::Malformed(reason) => {
                    *self.entry_mut(target) = TypeEntry::Malformed(reason);
                }
                NamedConstantCollection::Limit => {
                    let TypeEntry::Resolved(info) = self.entry_mut(target) else {
                        continue;
                    };

                    info.kind = TypeKind::Opaque {
                        description: "typed Go constant count exceeds its resource limit".into(),
                    };
                }
                NamedConstantCollection::Enumerators(enumerators) if !enumerators.is_empty() => {
                    let TypeEntry::Resolved(info) = self.entry_mut(target) else {
                        continue;
                    };

                    let TypeKind::Base(base) = &info.kind else {
                        continue;
                    };

                    let mut representation = base.clone();
                    representation.name = Arc::clone(&info.name);
                    info.kind = TypeKind::Enumeration {
                        representation,
                        underlying: None,
                        enumerators: enumerators.into(),
                        origin: EnumerationOrigin::NamedConstants,
                        scoped: false,
                    };
                }
                NamedConstantCollection::Enumerators(_) => {}
            }
        }
    }

    pub(in crate::debug_info::dwarf::variables) fn populate_record_member_declarations(
        &mut self,
        files: &mut Files,
    ) {
        let pending = std::mem::take(&mut self.record_member_declarations);

        let mut declarations = Vec::with_capacity(pending.len());

        for chunk in pending.chunks(MEMBER_DECLARATION_CHUNK) {
            let read = chunk
                .par_iter()
                .map(|metadata| self.member_declaration(metadata.die))
                .collect::<Vec<_>>();

            declarations.extend(read.into_iter().map(
                |declaration| -> std::result::Result<_, Arc<str>> {
                    Ok(declaration?.map(|declared| declared.intern(files)))
                },
            ));
        }

        let mut order = pending.iter().zip(&declarations).collect::<Vec<_>>();
        order.par_sort_by_key(|(metadata, _)| metadata.aggregate);

        for members in order.chunk_by(|(left, _), (right, _)| left.aggregate == right.aggregate) {
            let Some((first, _)) = members.first() else {
                continue;
            };

            let record = first.aggregate;
            if let Some((_, Err(reason))) =
                members.iter().find(|(_, declaration)| declaration.is_err())
            {
                *self.entry_mut(record) = TypeEntry::Malformed(Arc::clone(reason));
                continue;
            }

            if let Some(TypeEntry::Resolved(info)) = self.entries.get_mut(record.index()) {
                declare_members(
                    &mut info.kind,
                    members.iter().map(|(metadata, declaration)| {
                        let declaration = declaration.as_ref().ok().cloned().flatten();
                        (metadata.member, declaration)
                    }),
                );
            }
        }
    }

    pub(super) fn member_declaration(
        &self,
        key: DieKey,
    ) -> std::result::Result<Option<DeclaredSource>, Arc<str>> {
        let unit = self
            .units
            .get(key.unit)
            .ok_or_else(|| Arc::from("record member unit is unavailable"))?;
        let entry = unit
            .entry(gimli::UnitOffset(key.offset))
            .map_err(|error| Arc::from(error.to_string()))?;
        let chain = origin_chain(self.units, key.unit, &entry)
            .map_err(|error| Arc::from(error.to_string()))?;

        declared_source(self.dwarf, self.units, unit, &entry, &chain)
            .map_err(|error| Arc::from(error.to_string()))
    }

    pub(super) fn target_name(&self, target: TypeReference) -> Arc<str> {
        self.entries
            .get(target.id.index())
            .and_then(|entry| match entry {
                TypeEntry::Resolved(info) => Some(Arc::clone(&info.name)),
                TypeEntry::Building | TypeEntry::Malformed(_) => None,
            })
            .unwrap_or_else(|| Arc::from("<recursive type>"))
    }

    pub(in crate::debug_info::dwarf::variables) fn finalize_type_graph(&mut self) {
        for (index, entry) in self.entries.flat().iter_mut().enumerate() {
            if matches!(entry, TypeEntry::Building) {
                *entry = TypeEntry::Malformed(
                    format!("type graph node {index} did not finish building").into(),
                );
            }
        }

        self.add_complex_parts();

        propagate_wrapper_sizes(self.entries.flat());

        self.reject_inline_storage_cycles();

        let names_phase = microscope_infra::span!("types.names");

        let mut visiting = HashSet::new();
        let names = (0..self.entries.len())
            .map(|index| {
                let id = TypeId::new(crate::debug_info::dwarf::variables::row(index));
                if self.explicit_names.contains(id.index()) {
                    return None;
                }

                visiting.clear();
                Some(self.render_type_name(id, &mut visiting))
            })
            .collect::<Vec<_>>();

        for (index, name) in names.into_iter().enumerate() {
            if let Some(name) = name
                && let Some(TypeEntry::Resolved(info)) = self.entries.get_mut(index)
            {
                info.name = name;
            }
        }

        drop(names_phase);
        let _phase = microscope_infra::span!("types.identities");
        self.assign_identities();
    }

    pub(in crate::debug_info::dwarf::variables) fn finish(self) -> BuiltTypes {
        BuiltTypes {
            entries: self.entries.into_flat(),
            dynamic_record_layouts: self.dynamic_record_layouts,
            complex_parts: self.complex_parts,
            go_dict_indices: self.go_dict_indices.into_flat(),
            passed_by_value: self.passed_by_value.into_flat(),
            image: self.image,
            pending_arguments: self.pending_arguments,
        }
    }

    pub(in crate::debug_info::dwarf::variables) fn pointee(
        &self,
        pointer: TypeId,
    ) -> Option<TypeId> {
        match self.entries.get(pointer.index()) {
            Some(TypeEntry::Resolved(TypeInfo {
                kind:
                    TypeKind::Pointer {
                        target: Some(target),
                        address_class: 0,
                    },
                ..
            })) => Some(target.id),
            _ => None,
        }
    }

    pub(super) fn add_complex_parts(&mut self) {
        let mut parts = Vec::new();
        for (index, entry) in self.entries.iter().enumerate() {
            let TypeEntry::Resolved(TypeInfo {
                kind: TypeKind::Base(base),
                ..
            }) = entry
            else {
                continue;
            };

            match base.encoding {
                BaseTypeEncoding::Floating => {
                    let id = TypeId::new(crate::debug_info::dwarf::variables::row(index));
                    self.complex_parts
                        .entry((Arc::clone(&base.base_name), base.byte_size))
                        .or_insert(id);
                }
                BaseTypeEncoding::ComplexFloating => parts.push(complex_part(base)),
                _ => {}
            }
        }

        for part in parts {
            let key = (Arc::clone(&part.base_name), part.byte_size);
            let Some(id) = self.next_id() else {
                continue;
            };

            if self.complex_parts.contains_key(&key)
                || self.budget.charge("types", size_of::<TypeEntry>()).is_err()
            {
                continue;
            }

            let reference = TypeReference {
                image: self.image,
                id,
            };

            self.push_entry(
                resolved(
                    reference,
                    Arc::clone(&part.name),
                    Some(part.byte_size),
                    TypeKind::Base(part),
                ),
                None,
            );
            self.explicit_names.insert(reference.id.index());
            self.complex_parts.insert(key, reference.id);
        }
    }

    pub(super) fn reject_inline_storage_cycles(&mut self) {
        let description: Arc<str> = "type graph contains an inline-storage cycle".into();
        for node in inline_storage_cycle_nodes(self.entries.flat()) {
            *self.entry_mut(TypeId::new(crate::debug_info::dwarf::variables::row(node))) =
                TypeEntry::Malformed(Arc::clone(&description));
        }
    }

    pub(super) fn render_type_name(&self, id: TypeId, visiting: &mut HashSet<TypeId>) -> Arc<str> {
        if visiting.len() >= MAX_TYPE_RESOLUTION_DEPTH || !visiting.insert(id) {
            return Arc::from(format!("<type #{}>", id.get()));
        }

        let Some(TypeEntry::Resolved(info)) = self.entries.get(id.index()) else {
            visiting.remove(&id);
            return Arc::from(format!("<type #{}>", id.get()));
        };

        if self.explicit_names.contains(id.index()) {
            visiting.remove(&id);
            return Arc::clone(&info.name);
        }

        let rendered = match &info.kind {
            TypeKind::Pointer { .. }
            | TypeKind::Reference { .. }
            | TypeKind::Array { .. }
            | TypeKind::Signature { .. } => {
                visiting.remove(&id);
                let declared = self.declare(id, String::new(), visiting);
                visiting.insert(id);
                Arc::from(declared)
            }

            TypeKind::Modified { modifier, target }
                if modifier_keyword(*modifier).is_some()
                    && self.modified_target_is_indirection(target.id) =>
            {
                visiting.remove(&id);
                let declared = self.declare(id, String::new(), visiting);
                visiting.insert(id);
                Arc::from(declared)
            }
            TypeKind::Modified { modifier, target } => {
                let target_name = self.render_type_name(target.id, visiting);
                let target_is_indirection = self.modified_target_is_indirection(target.id);
                Arc::from(modifier_type_name(
                    *modifier,
                    &target_name,
                    target_is_indirection,
                ))
            }

            TypeKind::Named {
                target: Some(target),
                ..
            } => self.render_type_name(target.id, visiting),
            _ => Arc::clone(&info.name),
        };

        visiting.remove(&id);
        rendered
    }

    pub(super) fn modified_target_is_indirection(&self, start: TypeId) -> bool {
        let mut current = start;
        let mut visited = Seen::default();
        while visited.insert(current) {
            let Some(TypeEntry::Resolved(info)) = self.entries.get(current.index()) else {
                return false;
            };

            match info.kind {
                TypeKind::Pointer { .. } | TypeKind::Reference { .. } => return true,
                TypeKind::Modified { target, .. } => current = target.id,
                _ => return false,
            }
        }

        false
    }

    pub(super) fn declare(
        &self,
        id: TypeId,
        inner: String,
        visiting: &mut HashSet<TypeId>,
    ) -> String {
        let join = |base: &str, inner: String| {
            if inner.is_empty() {
                base.to_owned()
            } else if inner.starts_with('[') {
                format!("{base}{inner}")
            } else {
                format!("{base} {inner}")
            }
        };

        let info = match self.entries.get(id.index()) {
            Some(TypeEntry::Resolved(
                info @ TypeInfo {
                    kind:
                        TypeKind::Pointer { .. }
                        | TypeKind::Reference { .. }
                        | TypeKind::Array { .. }
                        | TypeKind::Signature { .. },
                    ..
                },
            )) if !self.explicit_names.contains(id.index()) => info,
            Some(TypeEntry::Resolved(
                info @ TypeInfo {
                    kind: TypeKind::Modified { modifier, target },
                    ..
                },
            )) if !self.explicit_names.contains(id.index())
                && modifier_keyword(*modifier).is_some()
                && self.modified_target_is_indirection(target.id) =>
            {
                info
            }
            _ => return join(&self.render_type_name(id, visiting), inner),
        };

        if visiting.len() >= MAX_TYPE_RESOLUTION_DEPTH || !visiting.insert(id) {
            return join(&format!("<type #{}>", id.get()), inner);
        }

        let declared = match &info.kind {
            TypeKind::Pointer { target: None, .. } => join("void", format!("*{inner}")),
            TypeKind::Pointer {
                target: Some(target),
                ..
            } => self.declare_indirection(target.id, "*", &inner, visiting),
            TypeKind::Reference { kind, target, .. } => {
                let symbol = if *kind == ReferenceKind::Lvalue {
                    "&"
                } else {
                    "&&"
                };

                self.declare_indirection(target.id, symbol, &inner, visiting)
            }

            TypeKind::Array {
                element,
                dimensions,
                ..
            } => {
                use std::fmt::Write;
                let mut inner = inner;
                for dimension in dimensions.iter() {
                    let _ = write!(inner, "[{}]", dimension.count);
                }

                self.declare(element.id, inner, visiting)
            }

            TypeKind::Signature {
                returns,
                parameters,
                variadic,
                prototyped,
            } => {
                let mut list = parameters
                    .iter()
                    .map(|parameter| self.render_type_name(parameter.id, visiting).to_string())
                    .collect::<Vec<_>>();

                let unprototyped = list.is_empty() && !*prototyped;
                if *variadic && !unprototyped {
                    list.push("...".to_owned());
                } else if list.is_empty() && *prototyped {
                    list.push("void".to_owned());
                }

                let inner = format!("{inner}({})", list.join(", "));

                match returns {
                    Some(returns) => self.declare(returns.id, inner, visiting),
                    None => join("void", inner),
                }
            }
            TypeKind::Modified { modifier, target } => match modifier_keyword(*modifier) {
                Some(keyword) => {
                    let inner = if inner.starts_with(['*', '&']) {
                        format!(" {keyword} {inner}")
                    } else {
                        format!(" {keyword}{inner}")
                    };

                    self.declare(target.id, inner, visiting)
                }
                None => join(&format!("<type #{}>", id.get()), inner),
            },
            _ => join(&format!("<type #{}>", id.get()), inner),
        };

        visiting.remove(&id);
        declared
    }

    pub(super) fn declare_indirection(
        &self,
        target: TypeId,
        symbol: &str,
        inner: &str,
        visiting: &mut HashSet<TypeId>,
    ) -> String {
        let binds_tighter = !self.explicit_names.contains(target.index())
            && matches!(
                self.entries.get(target.index()),
                Some(TypeEntry::Resolved(TypeInfo {
                    kind: TypeKind::Array { .. } | TypeKind::Signature { .. },
                    ..
                }))
            );
        let inner = if binds_tighter {
            format!("({symbol}{inner})")
        } else {
            format!("{symbol}{inner}")
        };

        self.declare(target, inner, visiting)
    }
}
