use super::{
    AggregateMemberDeclaration, AggregateMemberPath, Arc, BaseClass, BaseClassVirtuality,
    BaseTypeEncoding, Built, DW_AT_GO_DICT_INDEX, DieKey, DynamicAggregateChild,
    DynamicAggregateLayoutKey, EnumerationOrigin, IntegerValue, MAX_RECORD_CHILDREN, PoisonError,
    Reader, RecordKind, RecordMember, RecordMemberLayout, ReferenceKind, SourceLanguage,
    TypeArenaBuilder, TypeEntry, TypeId, TypeInfo, TypeKind, TypeReference, Units, Variant,
    VariantDiscriminant, VariantMetadataBudget, VariantMetadataError, VariantSelection,
    VariantSelector, VariantStorageKind, copy_expression, copy_name, copy_variant_selection,
    die_reference_with_signatures, go_embedded, is_scope_only_child, malformed,
    named_type_relationship, opaque, origin_chain, resolved, strict_flag, string_with_origins,
    type_modifier, type_with_origins, validate_variant_selections, zig_error_union_type_names,
    zig_optional_payload_name,
};

impl<'a, 'data> TypeArenaBuilder<'a, 'data> {
    pub(super) fn build_pointer_type(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        byte_size: Option<u64>,
        address_class: u64,
    ) -> Built {
        let target = self.target(entry, unit_index)?;
        let name = explicit_name.unwrap_or_else(|| {
            target.map_or_else(
                || Arc::from("void *"),
                |target| Arc::from(format!("{} *", self.target_name(target))),
            )
        });

        Ok(resolved(
            reference,
            name,
            byte_size,
            TypeKind::Pointer {
                target,
                address_class,
            },
        ))
    }

    pub(super) fn build_reference_type(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        byte_size: Option<u64>,
        address_class: u64,
    ) -> Built {
        let target = self
            .target(entry, unit_index)?
            .ok_or("reference type has no target")?;
        let (kind, suffix) = if entry.tag() == gimli::DW_TAG_reference_type {
            (ReferenceKind::Lvalue, "&")
        } else {
            (ReferenceKind::Rvalue, "&&")
        };

        let name = explicit_name
            .unwrap_or_else(|| Arc::from(format!("{} {suffix}", self.target_name(target))));

        Ok(resolved(
            reference,
            name,
            byte_size,
            TypeKind::Reference {
                kind,
                target,
                address_class,
            },
        ))
    }

    pub(super) fn build_wrapper_type(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        explicit_size: Option<u64>,
    ) -> Built {
        let target = self.target(entry, unit_index)?;

        let declaration = strict_flag(entry, gimli::DW_AT_declaration).unwrap_or(false);
        let target = match target {
            None if !declaration => Some(self.void_type()),
            target => target,
        };

        let byte_size =
            explicit_size.or_else(|| target.and_then(|target| self.byte_size_of(target.id)));
        if matches!(
            entry.tag(),
            gimli::DW_TAG_typedef | gimli::DW_TAG_template_alias
        ) {
            let name = explicit_name.unwrap_or_else(|| {
                target.map_or_else(
                    || Arc::from("<incomplete named type>"),
                    |target| self.target_name(target),
                )
            });
            let relationship = named_type_relationship(entry.tag(), self.language(unit_index));
            if let Some(index) = entry
                .attr_value(DW_AT_GO_DICT_INDEX)
                .and_then(|value| value.udata_value())
            {
                self.go_dict_indices.insert(reference.id, index);
            }

            return Ok(resolved(
                reference,
                name,
                byte_size,
                TypeKind::Named {
                    target,
                    relationship,
                },
            ));
        }

        let target = target.ok_or("type modifier has no target")?;
        let Some(modifier) = type_modifier(entry.tag()) else {
            return Err("type modifier has no modifier kind".into());
        };

        let name = explicit_name
            .unwrap_or_else(|| Arc::from(format!("{modifier:?} {}", self.target_name(target))));

        Ok(resolved(
            reference,
            name,
            byte_size,
            TypeKind::Modified { modifier, target },
        ))
    }

    pub(super) fn has_direct_variant_part(
        &self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
    ) -> std::result::Result<bool, Arc<str>> {
        let mut found = false;
        let mut children = self.children(unit_index, entry.offset())?;

        while let Some(child) = children.next_child()? {
            if child.tag() == gimli::DW_TAG_variant_part {
                if found {
                    return Err("aggregate contains multiple direct variant parts".into());
                }

                found = true;
            }
        }

        Ok(found)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Zig tagged-union recognition and remapping form one fail-closed structural validation"
    )]
    pub(super) fn normalize_zig_tagged_union(
        &mut self,
        unit_index: usize,
        aggregate: TypeId,
        members: &[RecordMember],
        incomplete: bool,
    ) -> Option<std::result::Result<TypeKind, Arc<str>>> {
        if incomplete || !self.is_zig(unit_index) || members.len() != 2 {
            return None;
        }

        let named = |name: &str| {
            members
                .iter()
                .enumerate()
                .find(|(_, member)| member.name.as_deref() == Some(name))
        };
        let (payload_index, payload) = named("payload")?;
        let (tag_index, tag) = named("tag")?;
        let payload_info = self.entries.get(payload.type_ref.id.index())?;
        let tag_info = self.entries.get(tag.type_ref.id.index())?;
        let (
            TypeEntry::Resolved(TypeInfo {
                name: payload_name,
                kind:
                    TypeKind::Union {
                        members: payload_members,
                        incomplete: false,
                    },
                ..
            }),
            TypeEntry::Resolved(TypeInfo {
                name: tag_name,
                kind:
                    TypeKind::Enumeration {
                        enumerators,
                        origin: EnumerationOrigin::Language,
                        ..
                    },
                ..
            }),
        ) = (payload_info, tag_info)
        else {
            return None;
        };

        if !payload_name.ends_with(":Payload")
            || !tag_name.starts_with("@typeInfo(")
            || !tag_name.contains(".@\"union\".tag_type")
        {
            return None;
        }

        let payload_members = Arc::clone(payload_members);
        let enumerators = Arc::clone(enumerators);
        let payload_offset = match payload.layout {
            RecordMemberLayout::ByteOffset(offset) => offset,
            RecordMemberLayout::BitRange { .. } | RecordMemberLayout::Runtime => {
                return Some(Err(
                    "Zig tagged-union payload has a non-byte-static location".into(),
                ));
            }
        };

        let mut variants = Vec::with_capacity(enumerators.len());

        for enumerator in enumerators.iter() {
            let matching = payload_members
                .iter()
                .enumerate()
                .filter(|(_, member)| member.name.as_deref() == Some(enumerator.name.as_ref()))
                .collect::<Vec<_>>();
            let [(payload_member_index, payload_member)] = matching.as_slice() else {
                return Some(Err(format!(
                    "Zig tagged-union arm '{}' does not map uniquely to its payload union",
                    enumerator.name
                )
                .into()));
            };

            let payload_type = self
                .entries
                .get(payload_member.type_ref.id.index())
                .and_then(|entry| match entry {
                    TypeEntry::Resolved(info) => Some(&info.kind),
                    TypeEntry::Building | TypeEntry::Malformed(_) => None,
                });
            let variant_members = if matches!(payload_type, Some(TypeKind::Unspecified)) {
                Arc::from([])
            } else {
                let mut member = (*payload_member).clone();
                member.layout = match member.layout {
                    RecordMemberLayout::ByteOffset(offset) => {
                        let Some(offset) = payload_offset.checked_add(offset) else {
                            return Some(Err(
                                "Zig tagged-union payload member offset overflows".into()
                            ));
                        };

                        RecordMemberLayout::ByteOffset(offset)
                    }

                    RecordMemberLayout::BitRange {
                        bit_offset,
                        bit_size,
                    } => {
                        let Some(bit_offset) = payload_offset
                            .checked_mul(8)
                            .and_then(|offset| offset.checked_add(bit_offset))
                        else {
                            return Some(Err(
                                "Zig tagged-union payload bit offset overflows".into()
                            ));
                        };

                        RecordMemberLayout::BitRange {
                            bit_offset,
                            bit_size,
                        }
                    }
                    RecordMemberLayout::Runtime => {
                        return Some(Err(
                            "Zig tagged-union payload member has a runtime location".into(),
                        ));
                    }
                };

                if let Some(metadata) = self.record_member_declarations.iter().find(|metadata| {
                    metadata.aggregate == payload.type_ref.id
                        && matches!(
                            metadata.member,
                            AggregateMemberPath::Direct(index)
                                if index == *payload_member_index
                        )
                }) {
                    self.record_member_declarations
                        .push(AggregateMemberDeclaration {
                            aggregate,
                            member: AggregateMemberPath::Variant {
                                variant: variants.len(),
                                member: 0,
                            },
                            die: metadata.die,
                        });
                }

                Arc::from([member])
            };

            variants.push(Variant {
                name: Some(Arc::clone(&enumerator.name)),
                selection: VariantSelection::Selectors(Arc::from([VariantSelector::Value(
                    enumerator.value,
                )])),
                members: variant_members,
            });
        }

        for metadata in &mut self.record_member_declarations {
            if metadata.aggregate == aggregate
                && matches!(
                    metadata.member,
                    AggregateMemberPath::Direct(index) if index == tag_index
                )
            {
                metadata.member = AggregateMemberPath::Discriminant;
            }
        }

        self.record_member_declarations.retain(|metadata| {
            metadata.aggregate != aggregate
                || !matches!(
                    metadata.member,
                    AggregateMemberPath::Direct(index) if index == payload_index
                )
        });

        Some(Ok(TypeKind::Variant {
            storage: VariantStorageKind::Struct,
            common_members: Arc::from([]),
            bases: Arc::from([]),
            discriminant: Box::new(VariantDiscriminant::Stored(tag.clone())),
            variants: variants.into(),
            incomplete: false,
        }))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "Zig optional/error-union recognition remaps layout, declarations, and dynamic expressions atomically"
    )]
    pub(super) fn normalize_zig_optional_or_error_union(
        &mut self,
        unit_index: usize,
        aggregate: TypeId,
        name: &str,
        members: &[RecordMember],
        incomplete: bool,
    ) -> Option<std::result::Result<TypeKind, Arc<str>>> {
        if incomplete || !self.is_zig(unit_index) || members.len() != 2 {
            return None;
        }

        let named = |name: &str| {
            members
                .iter()
                .enumerate()
                .find(|(_, member)| member.name.as_deref() == Some(name))
        };
        let (payload_index, payload) = named("payload")?;
        let optional_payload = zig_optional_payload_name(name);
        let error_union_types = zig_error_union_type_names(name);
        let (discriminant_index, variants, duplicate_discriminant_member) =
            if let Some(expected_payload) = optional_payload {
                if self.target_name(payload.type_ref).as_ref() != expected_payload {
                    return None;
                }

                let (some_index, some) = named("some")?;
                let some_type = self.resolved_integer_base(some.type_ref.id).ok()?;
                if some_type.byte_size != 1
                    || !matches!(
                        some_type.encoding,
                        BaseTypeEncoding::Boolean
                            | BaseTypeEncoding::Unsigned
                            | BaseTypeEncoding::UnsignedCharacter
                    )
                {
                    return None;
                }

                (
                    some_index,
                    vec![
                        Variant {
                            name: Some("null".into()),
                            selection: VariantSelection::Selectors(Arc::from([
                                VariantSelector::Value(IntegerValue::Unsigned(0)),
                            ])),
                            members: Arc::from([]),
                        },
                        Variant {
                            name: Some("some".into()),
                            selection: VariantSelection::Selectors(Arc::from([
                                VariantSelector::Value(IntegerValue::Unsigned(1)),
                            ])),
                            members: Arc::from([payload.clone()]),
                        },
                    ],
                    false,
                )
            } else if let Some((expected_error, expected_payload)) = error_union_types {
                let (error_index, error) = named("error")?;
                if self.target_name(error.type_ref).as_ref() != expected_error
                    || self.target_name(payload.type_ref).as_ref() != expected_payload
                {
                    return None;
                }

                let error_type = self.resolved_integer_base(error.type_ref.id).ok()?;
                if matches!(
                    error_type.encoding,
                    BaseTypeEncoding::Signed
                        | BaseTypeEncoding::SignedCharacter
                        | BaseTypeEncoding::Floating
                        | BaseTypeEncoding::ComplexFloating
                ) {
                    return None;
                }

                (
                    error_index,
                    vec![
                        Variant {
                            name: Some("success".into()),
                            selection: VariantSelection::Selectors(Arc::from([
                                VariantSelector::Value(IntegerValue::Unsigned(0)),
                            ])),
                            members: Arc::from([payload.clone()]),
                        },
                        Variant {
                            name: Some("error".into()),
                            selection: VariantSelection::Default,
                            members: Arc::from([error.clone()]),
                        },
                    ],
                    true,
                )
            } else {
                return None;
            };
        let discriminant_member = members.get(discriminant_index)?.clone();
        if let Err(reason) = validate_variant_selections(&variants) {
            return Some(Err(reason));
        }

        let payload_variant = usize::from(optional_payload.is_some());
        let declaration_snapshot = self.record_member_declarations.clone();

        for metadata in &mut self.record_member_declarations {
            if metadata.aggregate != aggregate {
                continue;
            }

            match metadata.member {
                AggregateMemberPath::Direct(index) if index == discriminant_index => {
                    metadata.member = AggregateMemberPath::Discriminant;
                }
                AggregateMemberPath::Direct(index) if index == payload_index => {
                    metadata.member = AggregateMemberPath::Variant {
                        variant: payload_variant,
                        member: 0,
                    };
                }
                _ => {}
            }
        }

        if duplicate_discriminant_member
            && let Some(metadata) = declaration_snapshot.iter().find(|metadata| {
                metadata.aggregate == aggregate
                    && matches!(
                        metadata.member,
                        AggregateMemberPath::Direct(index) if index == discriminant_index
                    )
            })
        {
            self.record_member_declarations
                .push(AggregateMemberDeclaration {
                    aggregate,
                    member: AggregateMemberPath::Variant {
                        variant: 1,
                        member: 0,
                    },
                    die: metadata.die,
                });
        }

        for (index, child) in [
            (
                payload_index,
                DynamicAggregateChild::VariantMember {
                    variant: payload_variant,
                    member: 0,
                },
            ),
            (discriminant_index, DynamicAggregateChild::Discriminant),
        ] {
            if let Some(expression) =
                self.dynamic_record_layouts
                    .remove(&DynamicAggregateLayoutKey {
                        aggregate,
                        child: DynamicAggregateChild::Member(index),
                    })
            {
                self.dynamic_record_layouts
                    .insert(DynamicAggregateLayoutKey { aggregate, child }, expression);
            }
        }

        if duplicate_discriminant_member
            && let Some(expression) = self
                .dynamic_record_layouts
                .get(&DynamicAggregateLayoutKey {
                    aggregate,
                    child: DynamicAggregateChild::Discriminant,
                })
                .copied()
        {
            self.dynamic_record_layouts.insert(
                DynamicAggregateLayoutKey {
                    aggregate,
                    child: DynamicAggregateChild::VariantMember {
                        variant: 1,
                        member: 0,
                    },
                },
                expression,
            );
        }

        Some(Ok(TypeKind::Variant {
            storage: VariantStorageKind::Struct,
            common_members: Arc::from([]),
            bases: Arc::from([]),
            discriminant: Box::new(VariantDiscriminant::Stored(discriminant_member)),
            variants: variants.into(),
            incomplete: false,
        }))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "a member keeps its owner, location identity, access, and declaration provenance"
    )]
    pub(super) fn build_member(
        &mut self,
        child: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        aggregate: TypeId,
        dynamic_child: DynamicAggregateChild,
        declaration: AggregateMemberPath,
        absent_byte_offset: Option<u64>,
        record_kind: RecordKind,
        what: &str,
    ) -> std::result::Result<RecordMember, Arc<str>> {
        let units: &'a Units<'data> = self.units;
        let chain = origin_chain(units, unit_index, child).map_err(malformed)?;
        let (owner, value) = type_with_origins(unit_index, child, &chain);
        let target = self
            .type_reference(owner, value)?
            .ok_or_else(|| Arc::from(format!("{what} has no type")))?;
        let name = string_with_origins(
            self.dwarf,
            units,
            crate::debug_info::dwarf::variables::unit_at(units, unit_index),
            child,
            &chain,
            gimli::DW_AT_name,
        )
        .map_err(malformed)?;
        let layout = self.record_member_layout(child, target, absent_byte_offset)?;
        if layout == RecordMemberLayout::Runtime {
            self.record_dynamic_layout(child, unit_index, aggregate, dynamic_child)?;
        }

        let member = RecordMember {
            name,
            type_ref: target,
            layout,
            accessibility: Self::record_accessibility(child, record_kind)?,
            artificial: strict_flag(child, gimli::DW_AT_artificial)?,
            embedded: go_embedded(child),
            declaration: None,
        };

        self.record_member_declarations
            .push(AggregateMemberDeclaration {
                aggregate,
                member: declaration,
                die: DieKey {
                    unit: unit_index,
                    offset: child.offset().0,
                },
            });

        Ok(member)
    }

    pub(super) fn build_base(
        &mut self,
        child: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        aggregate: TypeId,
        index: usize,
        record_kind: RecordKind,
        what: &str,
    ) -> std::result::Result<BaseClass, Arc<str>> {
        let type_ref = self
            .target(child, unit_index)?
            .ok_or_else(|| Arc::from(format!("{what} has no type")))?;
        let layout = Self::record_byte_layout(child);
        if layout == RecordMemberLayout::Runtime {
            self.record_dynamic_layout(
                child,
                unit_index,
                aggregate,
                DynamicAggregateChild::Base(index),
            )?;
        }

        let virtuality = match child.attr_value(gimli::DW_AT_virtuality) {
            None | Some(gimli::AttributeValue::Virtuality(gimli::DW_VIRTUALITY_none)) => {
                BaseClassVirtuality::None
            }

            Some(gimli::AttributeValue::Virtuality(value))
                if value == gimli::DW_VIRTUALITY_virtual
                    || value == gimli::DW_VIRTUALITY_pure_virtual =>
            {
                BaseClassVirtuality::Virtual
            }
            _ => return Err("base-class virtuality has an invalid encoding".into()),
        };

        Ok(BaseClass {
            type_ref,
            layout,
            accessibility: Self::record_accessibility(child, record_kind)?,
            virtuality,
        })
    }

    pub(super) fn record_dynamic_layout(
        &mut self,
        child: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        aggregate: TypeId,
        dynamic_child: DynamicAggregateChild,
    ) -> std::result::Result<(), Arc<str>> {
        let Some(expression) = child
            .attr_value(gimli::DW_AT_data_member_location)
            .and_then(|value| value.exprloc_value())
        else {
            return Ok(());
        };

        let unit = crate::debug_info::dwarf::variables::unit_at(self.units, unit_index);
        let expression = copy_expression(
            self.dwarf,
            &mut self.pool.lock().unwrap_or_else(PoisonError::into_inner),
            unit_index,
            unit,
            expression,
        )
        .map_err(malformed)?;
        self.dynamic_record_layouts.insert(
            DynamicAggregateLayoutKey {
                aggregate,
                child: dynamic_child,
            },
            expression,
        );

        Ok(())
    }

    pub(super) fn build_variant_type(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        explicit_size: Option<u64>,
        storage: VariantStorageKind,
    ) -> Built {
        let incomplete = strict_flag(entry, gimli::DW_AT_declaration)?;
        if !incomplete && explicit_size.is_none() {
            return Err("complete variant aggregate has no byte size".into());
        }

        let name = explicit_name
            .unwrap_or_else(|| Arc::from(format!("<anonymous variant@0x{:x}>", entry.offset().0)));
        let limit = || {
            opaque(
                reference,
                Arc::clone(&name),
                explicit_size,
                "variant metadata exceeds its resource limit",
            )
        };

        let mut budget = VariantMetadataBudget::default();
        let record_kind = if storage == VariantStorageKind::Class {
            RecordKind::Class
        } else {
            RecordKind::Struct
        };

        let mut common_members = Vec::new();
        let mut bases = Vec::new();
        let mut part = None;
        let mut children = self.children(unit_index, entry.offset())?;

        while let Some(child) = children.next_child()? {
            match child.tag() {
                gimli::DW_TAG_member => {
                    if budget.consume().is_err() {
                        return Ok(limit());
                    }

                    let index = common_members.len();
                    common_members.push(self.build_member(
                        child,
                        unit_index,
                        reference.id,
                        DynamicAggregateChild::Member(index),
                        AggregateMemberPath::Direct(index),
                        (storage == VariantStorageKind::Union).then_some(0),
                        record_kind,
                        "variant component",
                    )?);
                }
                gimli::DW_TAG_inheritance if storage != VariantStorageKind::Union => {
                    if budget.consume().is_err() {
                        return Ok(limit());
                    }

                    bases.push(self.build_base(
                        child,
                        unit_index,
                        reference.id,
                        bases.len(),
                        record_kind,
                        "variant base class",
                    )?);
                }
                gimli::DW_TAG_variant_part => {
                    if part.is_some() {
                        return Err("variant aggregate contains multiple variant parts".into());
                    }

                    part = match self.variant_part(
                        child,
                        unit_index,
                        reference.id,
                        record_kind,
                        &mut budget,
                    ) {
                        Ok(part) => Some(part),
                        Err(VariantMetadataError::Malformed(reason)) => return Err(reason),
                        Err(VariantMetadataError::Limit) => return Ok(limit()),
                    };
                }
                tag if is_scope_only_child(tag) => {}
                tag => {
                    return Ok(opaque(
                        reference,
                        name,
                        explicit_size,
                        format!("variant aggregate contains unsupported direct child {tag:?}"),
                    ));
                }
            }
        }

        let (discriminant, variants) = part.ok_or("variant aggregate has no variant part")?;

        Ok(resolved(
            reference,
            name,
            explicit_size,
            TypeKind::Variant {
                storage,
                common_members: common_members.into(),
                bases: bases.into(),
                discriminant: Box::new(discriminant),
                variants: variants.into(),
                incomplete,
            },
        ))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "a variant part's discriminator and arms validate one nested DIE contract"
    )]
    pub(super) fn variant_part(
        &mut self,
        part: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        aggregate: TypeId,
        record_kind: RecordKind,
        budget: &mut VariantMetadataBudget,
    ) -> std::result::Result<(VariantDiscriminant, Vec<Variant>), VariantMetadataError> {
        let discriminator = die_reference_with_signatures(
            part.attr_value(gimli::DW_AT_discr),
            unit_index,
            self.units,
            self.type_signatures,
        )
        .map_err(malformed)?;
        let tag_type = self.target(part, unit_index)?;
        let discriminant = if let Some(discriminator) = discriminator {
            let mut stored = None;
            let mut children = self.children(unit_index, part.offset())?;
            while let Some(child) = children.next_child()? {
                if child.offset().0 != discriminator.offset || discriminator.unit != unit_index {
                    continue;
                }

                if child.tag() != gimli::DW_TAG_member {
                    return Err(VariantMetadataError::Malformed(
                        "DW_AT_discr does not reference a member child".into(),
                    ));
                }

                budget.consume()?;
                stored = Some(self.build_member(
                    child,
                    unit_index,
                    aggregate,
                    DynamicAggregateChild::Discriminant,
                    AggregateMemberPath::Discriminant,
                    None,
                    record_kind,
                    "variant component",
                )?);
            }

            let stored = stored
                .ok_or_else(|| Arc::from("DW_AT_discr references a non-child discriminator"))?;
            if let Some(tag_type) = tag_type
                && tag_type.id != stored.type_ref.id
            {
                return Err(VariantMetadataError::Malformed(
                    "variant tag type differs from its discriminator member".into(),
                ));
            }

            VariantDiscriminant::Stored(stored)
        } else {
            tag_type.map_or(VariantDiscriminant::Absent, VariantDiscriminant::TagType)
        };

        let representation = match &discriminant {
            VariantDiscriminant::Stored(member) => Some(member.type_ref.id),
            VariantDiscriminant::TagType(tag_type) => Some(tag_type.id),
            VariantDiscriminant::Absent => None,
        }
        .map(|id| self.resolved_integer_base(id))
        .transpose()?;

        let unit = crate::debug_info::dwarf::variables::unit_at(self.units, unit_index);
        let mut variants = Vec::new();
        let mut variant_entries = self.children(unit_index, part.offset())?;

        while let Some(variant) = variant_entries.next_child()? {
            if variant.tag() == gimli::DW_TAG_member {
                continue;
            }

            if variant.tag() != gimli::DW_TAG_variant {
                return Err(VariantMetadataError::Malformed(
                    format!(
                        "variant part contains unsupported direct child {:?}",
                        variant.tag()
                    )
                    .into(),
                ));
            }

            budget.consume()?;
            let selection = match &representation {
                Some(representation) => {
                    copy_variant_selection(variant, representation, self.byte_order, budget)?
                }

                None if variant.attr_value(gimli::DW_AT_discr_value).is_some()
                    || variant.attr_value(gimli::DW_AT_discr_list).is_some() =>
                {
                    return Err(VariantMetadataError::Malformed(
                        "a variant selects a discriminant its part does not have".into(),
                    ));
                }
                None => VariantSelection::Default,
            };

            let name = copy_name(self.dwarf, unit, variant).map_err(malformed)?;
            let variant_index = variants.len();
            let mut members = Vec::new();
            let mut member_entries = self.children(unit_index, variant.offset())?;

            while let Some(member) = member_entries.next_child()? {
                if member.tag() != gimli::DW_TAG_member {
                    return Err(VariantMetadataError::Malformed(
                        format!("variant contains unsupported component {:?}", member.tag()).into(),
                    ));
                }

                budget.consume()?;
                let member_index = members.len();
                members.push(self.build_member(
                    member,
                    unit_index,
                    aggregate,
                    DynamicAggregateChild::VariantMember {
                        variant: variant_index,
                        member: member_index,
                    },
                    AggregateMemberPath::Variant {
                        variant: variant_index,
                        member: member_index,
                    },
                    None,
                    record_kind,
                    "variant component",
                )?);
            }

            variants.push(Variant {
                name,
                selection,
                members: members.into(),
            });
        }

        if !matches!(discriminant, VariantDiscriminant::Absent) {
            if variants.is_empty() {
                return Err(VariantMetadataError::Malformed(
                    "variant part has no variants".into(),
                ));
            }

            validate_variant_selections(&variants)?;
        }

        Ok((discriminant, variants))
    }

    pub(super) fn note_calling_convention(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        id: TypeId,
    ) {
        match entry.attr_value(gimli::DW_AT_calling_convention) {
            Some(gimli::AttributeValue::CallingConvention(gimli::DW_CC_pass_by_value)) => {
                self.passed_by_value.insert(id, true);
            }
            Some(gimli::AttributeValue::CallingConvention(gimli::DW_CC_pass_by_reference)) => {
                self.passed_by_value.insert(id, false);
            }
            _ => {}
        }
    }

    pub(super) fn packed_size(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
    ) -> std::result::Result<Option<u64>, Arc<str>> {
        if self.language(unit_index) != SourceLanguage::Zig {
            return Ok(None);
        }

        Ok(self
            .target(entry, unit_index)?
            .and_then(|backing| self.byte_size_of(backing.id)))
    }

    pub(super) fn build_record_type(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        explicit_size: Option<u64>,
    ) -> Built {
        let kind = if entry.tag() == gimli::DW_TAG_class_type {
            RecordKind::Class
        } else {
            RecordKind::Struct
        };

        let incomplete = strict_flag(entry, gimli::DW_AT_declaration)?;
        let explicit_size = match explicit_size {
            None if !incomplete => self.packed_size(entry, unit_index)?,
            size => size,
        };

        if !incomplete && explicit_size.is_none() {
            return Err("complete record type has no byte size".into());
        }

        self.note_calling_convention(entry, reference.id);
        if self.has_direct_variant_part(entry, unit_index)? {
            let storage = if kind == RecordKind::Class {
                VariantStorageKind::Class
            } else {
                VariantStorageKind::Struct
            };

            return self.build_variant_type(
                entry,
                unit_index,
                reference,
                explicit_name,
                explicit_size,
                storage,
            );
        }

        let name = explicit_name.unwrap_or_else(|| {
            Arc::from(format!("<anonymous {:?}@0x{:x}>", kind, entry.offset().0))
        });
        let mut members = Vec::new();
        let mut bases = Vec::new();
        let mut children = self.children(unit_index, entry.offset())?;

        while let Some(child) = children.next_child()? {
            match child.tag() {
                gimli::DW_TAG_member
                    if strict_flag(child, gimli::DW_AT_declaration).unwrap_or(false) => {}
                gimli::DW_TAG_member | gimli::DW_TAG_inheritance
                    if members.len().saturating_add(bases.len()) >= MAX_RECORD_CHILDREN =>
                {
                    return Err("record child count exceeds its limit".into());
                }
                gimli::DW_TAG_member => {
                    let index = members.len();
                    members.push(self.build_member(
                        child,
                        unit_index,
                        reference.id,
                        DynamicAggregateChild::Member(index),
                        AggregateMemberPath::Direct(index),
                        None,
                        kind,
                        "record member",
                    )?);
                }
                gimli::DW_TAG_inheritance => {
                    bases.push(self.build_base(
                        child,
                        unit_index,
                        reference.id,
                        bases.len(),
                        kind,
                        "base class",
                    )?);
                }
                tag if is_scope_only_child(tag) => {}
                tag => {
                    return Ok(opaque(
                        reference,
                        name,
                        explicit_size,
                        format!("record contains unsupported direct child {tag:?}"),
                    ));
                }
            }
        }

        let normalized = self
            .normalize_zig_optional_or_error_union(
                unit_index,
                reference.id,
                &name,
                &members,
                incomplete,
            )
            .or_else(|| {
                self.normalize_zig_tagged_union(unit_index, reference.id, &members, incomplete)
            });
        let kind = match normalized {
            Some(kind) => kind?,
            None => TypeKind::Record {
                kind,
                members: members.into(),
                bases: bases.into(),
                incomplete,
            },
        };

        Ok(resolved(reference, name, explicit_size, kind))
    }
}
