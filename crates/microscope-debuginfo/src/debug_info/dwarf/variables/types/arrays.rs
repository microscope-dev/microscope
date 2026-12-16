use super::{
    AggregateMemberPath, Arc, ArrayBound, ArrayDimension, ArrayExtent, ArrayOrdering, BaseType,
    BaseTypeEncoding, BoundPart, Built, ByteOrder, DieKey, DynamicAggregateChild,
    DynamicAggregateLayoutKey, Extent, IntegerValue, MAX_RECORD_CHILDREN, NamedTypeRelationship,
    PoisonError, Reader, RecordKind, RecordMember, RecordMemberLayout, RuntimeDimension,
    SliceLayout, SourceLanguage, Subrange, SubrangeBound, TypeArenaBuilder, TypeEntry, TypeId,
    TypeInfo, TypeKind, TypeReference, Variant, VariantDiscriminant, VariantSelection,
    VariantSelector, VariantStorageKind, array_bound, constant_member_offset, copy_expression,
    copy_name, default_lower_bound, index_type_is_signed, is_scope_only_child, malformed, opaque,
    resolved, strict_flag, unit_dwarf,
};

impl<'data> TypeArenaBuilder<'_, 'data> {
    pub(super) fn zig_nullable_pointer(&self, info: TypeInfo) -> TypeInfo {
        let info_of = |reference: TypeReference| match self.entries.get(reference.id.index()) {
            Some(TypeEntry::Resolved(info)) => Some(info),
            _ => None,
        };

        let TypeKind::Variant {
            common_members,
            bases,
            discriminant,
            variants,
            ..
        } = &info.kind
        else {
            return info;
        };

        let VariantDiscriminant::Stored(discriminant) = discriminant.as_ref() else {
            return info;
        };

        let whole = |member: &RecordMember| {
            member.layout == RecordMemberLayout::ByteOffset(0)
                && info_of(member.type_ref).and_then(|member| member.byte_size) == info.byte_size
        };

        let pointer = match variants.as_ref() {
            [null, some]
                if info.name.starts_with('?')
                    && common_members.is_empty()
                    && bases.is_empty()
                    && whole(discriminant)
                    && null.selection
                        == VariantSelection::Selectors(Arc::from([VariantSelector::Value(
                            IntegerValue::Unsigned(0),
                        )]))
                    && some.selection == VariantSelection::Default =>
            {
                match some.members.as_ref() {
                    [payload] if whole(payload) => info_of(payload.type_ref)
                        .filter(|payload| matches!(payload.kind, TypeKind::Pointer { .. })),
                    _ => None,
                }
            }
            _ => None,
        };

        match pointer {
            Some(pointer) => TypeInfo {
                kind: pointer.kind.clone(),
                ..info
            },
            None => info,
        }
    }

    pub(super) fn build_union_type(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        explicit_size: Option<u64>,
    ) -> Built {
        let incomplete = strict_flag(entry, gimli::DW_AT_declaration)?;
        if !incomplete && explicit_size.is_none() {
            return Err("complete union type has no byte size".into());
        }

        if self.has_direct_variant_part(entry, unit_index)? {
            let built = self.build_variant_type(
                entry,
                unit_index,
                reference,
                explicit_name,
                explicit_size,
                VariantStorageKind::Union,
            )?;
            return Ok(match built {
                TypeEntry::Resolved(info) if self.is_zig(unit_index) => {
                    TypeEntry::Resolved(self.zig_nullable_pointer(info))
                }
                built => built,
            });
        }

        let name = explicit_name
            .unwrap_or_else(|| Arc::from(format!("<anonymous union@0x{:x}>", entry.offset().0)));
        let mut members = Vec::new();
        let mut children = self.children(unit_index, entry.offset())?;

        while let Some(child) = children.next_child()? {
            match child.tag() {
                gimli::DW_TAG_member
                    if strict_flag(child, gimli::DW_AT_declaration).unwrap_or(false) => {}
                gimli::DW_TAG_member if members.len() >= MAX_RECORD_CHILDREN => {
                    return Ok(opaque(
                        reference,
                        name,
                        explicit_size,
                        "union member count exceeds its resource limit",
                    ));
                }
                gimli::DW_TAG_member => {
                    let index = members.len();
                    members.push(self.build_member(
                        child,
                        unit_index,
                        reference.id,
                        DynamicAggregateChild::Member(index),
                        AggregateMemberPath::Direct(index),
                        Some(0),
                        RecordKind::Struct,
                        "union member",
                    )?);
                }
                tag if is_scope_only_child(tag) => {}
                tag => {
                    return Ok(opaque(
                        reference,
                        name,
                        explicit_size,
                        format!("union contains unsupported direct child {tag:?}"),
                    ));
                }
            }
        }

        let kind = self
            .normalize_odin_union(unit_index, reference.id, &members, incomplete)
            .unwrap_or_else(|| TypeKind::Union {
                members: members.into(),
                incomplete,
            });

        Ok(resolved(reference, name, explicit_size, kind))
    }

    pub(super) fn normalize_odin_union(
        &mut self,
        unit_index: usize,
        aggregate: TypeId,
        members: &[RecordMember],
        incomplete: bool,
    ) -> Option<TypeKind> {
        if incomplete || self.language(unit_index) != SourceLanguage::Odin {
            return None;
        }

        let (tag_index, tag) = members
            .iter()
            .enumerate()
            .find(|(_, member)| member.name.as_deref() == Some("tag"))?;
        let TypeKind::Base(base) = &self.unnamed(tag.type_ref.id)?.kind else {
            return None;
        };

        let signed = match base.encoding {
            BaseTypeEncoding::Signed => true,
            BaseTypeEncoding::Unsigned => false,
            _ => return None,
        };

        let value = |number: u64| {
            if signed {
                IntegerValue::Signed(i128::from(number))
            } else {
                IntegerValue::Unsigned(u128::from(number))
            }
        };

        let mut variants = Vec::with_capacity(members.len());
        let mut tags = Vec::with_capacity(members.len());

        for (index, member) in members.iter().enumerate() {
            if index == tag_index {
                continue;
            }

            let number = member
                .name
                .as_deref()?
                .strip_prefix('v')?
                .parse::<u64>()
                .ok()?;
            if member.layout != RecordMemberLayout::ByteOffset(0) || tags.contains(&number) {
                return None;
            }

            let TypeEntry::Resolved(info) = self.entries.get(member.type_ref.id.index())? else {
                return None;
            };

            tags.push(number);
            variants.push((
                index,
                Variant {
                    name: Some(Arc::clone(&info.name)),
                    selection: VariantSelection::Selectors(Arc::from([VariantSelector::Value(
                        value(number),
                    )])),
                    members: Arc::from([member.clone()]),
                },
            ));
        }

        let mut paths = Vec::new();
        for (position, metadata) in self.record_member_declarations.iter().enumerate() {
            if metadata.aggregate != aggregate {
                continue;
            }

            if let AggregateMemberPath::Direct(index) = metadata.member {
                let path = if index == tag_index {
                    AggregateMemberPath::Discriminant
                } else {
                    let variant = variants.iter().position(|(member, _)| *member == index)?;
                    AggregateMemberPath::Variant { variant, member: 0 }
                };

                paths.push((position, path));
            }
        }

        for (position, path) in paths {
            if let Some(metadata) = self.record_member_declarations.get_mut(position) {
                metadata.member = path;
            }
        }

        let mut variants = variants
            .into_iter()
            .map(|(_, variant)| variant)
            .collect::<Vec<_>>();
        if !tags.contains(&0) {
            variants.push(Variant {
                name: Some(Arc::from("nil")),
                selection: VariantSelection::Selectors(Arc::from([VariantSelector::Value(value(
                    0,
                ))])),
                members: Arc::from([]),
            });
        }

        Some(TypeKind::Variant {
            storage: VariantStorageKind::Union,
            common_members: Arc::from([]),
            bases: Arc::from([]),
            discriminant: Box::new(VariantDiscriminant::Stored(tag.clone())),
            variants: variants.into(),
            incomplete: false,
        })
    }

    pub(super) fn record_member_layout(
        &self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        target: TypeReference,
        absent_byte_offset: Option<u64>,
    ) -> std::result::Result<RecordMemberLayout, Arc<str>> {
        let bit_size = entry
            .attr(gimli::DW_AT_bit_size)
            .and_then(gimli::Attribute::udata_value);
        if let Some(bit_size) = bit_size {
            if bit_size == 0 {
                return Err("record bit-field has zero width".into());
            }

            if let Some(bit_offset) = entry
                .attr(gimli::DW_AT_data_bit_offset)
                .and_then(gimli::Attribute::udata_value)
            {
                bit_offset
                    .checked_add(bit_size)
                    .ok_or_else(|| Arc::from("record bit-field range overflows"))?;
                return Ok(RecordMemberLayout::BitRange {
                    bit_offset,
                    bit_size,
                });
            }

            if let Some(legacy_offset) = entry
                .attr(gimli::DW_AT_bit_offset)
                .and_then(gimli::Attribute::udata_value)
            {
                let byte_offset = entry
                    .attr(gimli::DW_AT_data_member_location)
                    .and_then(gimli::Attribute::udata_value)
                    .or(absent_byte_offset)
                    .ok_or_else(|| Arc::from("record member location is not a constant"))?;
                let storage_bytes = entry
                    .attr(gimli::DW_AT_byte_size)
                    .and_then(gimli::Attribute::udata_value)
                    .or_else(|| self.byte_size_of(target.id))
                    .ok_or_else(|| Arc::from("legacy bit-field has no storage size"))?;
                let storage_bits = storage_bytes
                    .checked_mul(8)
                    .ok_or_else(|| Arc::from("legacy bit-field storage size overflows"))?;
                let within = match self.byte_order {
                    ByteOrder::Big => legacy_offset,
                    ByteOrder::Little => storage_bits
                        .checked_sub(legacy_offset)
                        .and_then(|value| value.checked_sub(bit_size))
                        .ok_or_else(|| Arc::from("legacy bit-field range exceeds storage"))?,
                };

                let bit_offset = byte_offset
                    .checked_mul(8)
                    .and_then(|value| value.checked_add(within))
                    .ok_or_else(|| Arc::from("legacy bit-field range overflows"))?;
                return Ok(RecordMemberLayout::BitRange {
                    bit_offset,
                    bit_size,
                });
            }

            return Err("bit-field has no bit offset".into());
        }

        if let Some(bit_offset) = entry
            .attr(gimli::DW_AT_data_bit_offset)
            .and_then(gimli::Attribute::udata_value)
        {
            if bit_offset % 8 == 0 {
                return Ok(RecordMemberLayout::ByteOffset(bit_offset / 8));
            }

            let bit_size = match self.entries.get(target.id.index()) {
                Some(TypeEntry::Resolved(TypeInfo {
                    kind: TypeKind::Base(base),
                    ..
                })) => base.bit_size.or_else(|| base.byte_size.checked_mul(8)),
                _ => None,
            }
            .ok_or_else(|| Arc::from("member placed by bit has no bit width"))?;
            bit_offset
                .checked_add(bit_size)
                .ok_or_else(|| Arc::from("record bit-field range overflows"))?;
            return Ok(RecordMemberLayout::BitRange {
                bit_offset,
                bit_size,
            });
        }

        Ok(entry.attr(gimli::DW_AT_data_member_location).map_or_else(
            || {
                absent_byte_offset
                    .map_or(RecordMemberLayout::Runtime, RecordMemberLayout::ByteOffset)
            },
            |attribute| {
                constant_member_offset(attribute)
                    .map_or(RecordMemberLayout::Runtime, RecordMemberLayout::ByteOffset)
            },
        ))
    }

    pub(super) fn build_array_type(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        explicit_size: Option<u64>,
    ) -> Built {
        self.build_array(
            entry,
            unit_index,
            reference,
            explicit_name,
            explicit_size,
            None,
        )
    }

    pub(super) fn ada_fat_pointer(
        &self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
    ) -> Option<gimli::UnitOffset> {
        if self.language(unit_index) != SourceLanguage::Ada
            || entry.attr_value(gimli::DW_AT_artificial) != Some(gimli::AttributeValue::Flag(true))
        {
            return None;
        }

        let unit = crate::debug_info::dwarf::variables::unit_at(self.units, unit_index);
        let mut children = self.children(unit_index, entry.offset()).ok()?;
        let mut members = Vec::new();

        while let Ok(Some(child)) = children.next_child() {
            if child.tag() != gimli::DW_TAG_member {
                continue;
            }

            let name = child
                .attr_value(gimli::DW_AT_name)
                .and_then(|name| unit_dwarf(self.dwarf, unit).attr_string(unit, name).ok())?;
            members.push((
                name.slice().to_vec(),
                child
                    .attr(gimli::DW_AT_data_member_location)
                    .and_then(constant_member_offset),
                child.attr_value(gimli::DW_AT_type),
            ));
        }

        let [
            (array, Some(0), Some(gimli::AttributeValue::UnitRef(pointer))),
            (bounds, ..),
        ] = members.as_slice()
        else {
            return None;
        };

        if array.as_slice() != b"P_ARRAY" || bounds.as_slice() != b"P_BOUNDS" {
            return None;
        }

        let pointer = unit.entry(*pointer).ok()?;
        if pointer.tag() != gimli::DW_TAG_pointer_type {
            return None;
        }

        let Some(gimli::AttributeValue::UnitRef(array)) = pointer.attr_value(gimli::DW_AT_type)
        else {
            return None;
        };

        (unit.entry(array).ok()?.tag() == gimli::DW_TAG_array_type).then_some(array)
    }

    pub(super) fn build_array(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        explicit_size: Option<u64>,
        data_location: Option<gimli::Expression<Reader<'data>>>,
    ) -> Built {
        let element = self
            .target(entry, unit_index)?
            .ok_or("array type has no element type")?;
        let name = || {
            explicit_name
                .clone()
                .unwrap_or_else(|| Arc::from("<dynamic array>"))
        };

        if entry.attr(gimli::DW_AT_byte_stride).is_some()
            || entry.attr(gimli::DW_AT_bit_stride).is_some()
        {
            return Ok(opaque(
                reference,
                name(),
                explicit_size,
                "arrays whose elements a stride of the whole array spaces are unsupported",
            ));
        }

        let default_lower =
            default_lower_bound(self.dwarf_language(unit_index), self.language(unit_index));
        let mut subranges = Vec::new();
        let mut children = self.children(unit_index, entry.offset())?;

        while let Some(child) = children.next_child()? {
            if child.tag() != gimli::DW_TAG_subrange_type {
                continue;
            }

            match self.read_subrange(unit_index, child, default_lower) {
                Ok(subrange) => subranges.push(subrange),
                Err(description) => {
                    return Ok(opaque(reference, name(), explicit_size, description));
                }
            }
        }

        if subranges.is_empty() {
            return Err("array type has no subrange dimensions".into());
        }

        let ordering = self.array_ordering(entry, unit_index, subranges.len())?;
        let located = [
            gimli::DW_AT_data_location,
            gimli::DW_AT_allocated,
            gimli::DW_AT_associated,
        ]
        .into_iter()
        .any(|attribute| entry.attr(attribute).is_some())
            || data_location.is_some();
        let statically = subranges
            .iter()
            .map(|(lower, extent, stride)| {
                let SubrangeBound::Constant(lower) = *lower else {
                    return None;
                };

                let count = match extent {
                    Extent::Count(SubrangeBound::Constant(count)) => u64::try_from(*count).ok()?,
                    Extent::Upper(SubrangeBound::Constant(upper)) => {
                        u64::try_from(upper.checked_sub(lower)?.checked_add(1)?).ok()?
                    }
                    _ => return None,
                };

                stride.is_none().then_some(ArrayDimension {
                    lower_bound: lower,
                    count,
                })
            })
            .collect::<Option<Vec<_>>>()
            .filter(|_| !located);
        let name =
            explicit_name.unwrap_or_else(|| Arc::from(format!("{}[]", self.target_name(element))));
        let Some(dimensions) = statically else {
            return self.build_runtime_array(
                entry,
                unit_index,
                reference,
                (name, explicit_size),
                element,
                subranges,
                ordering,
                data_location,
            );
        };

        let byte_size = explicit_size.or_else(|| {
            let element_size = self.byte_size_of(element.id)?;
            dimensions.iter().try_fold(element_size, |size, dimension| {
                size.checked_mul(dimension.count)
            })
        });

        Ok(resolved(
            reference,
            name,
            byte_size,
            TypeKind::Array {
                element,
                dimensions: dimensions.into(),
                ordering,
            },
        ))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "the array's entry, identity, and the subranges already read"
    )]
    pub(super) fn build_runtime_array(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        (name, explicit_size): (Arc<str>, Option<u64>),
        element: TypeReference,
        subranges: Vec<Subrange<'data>>,
        ordering: ArrayOrdering,
        data_location: Option<gimli::Expression<Reader<'data>>>,
    ) -> Built {
        let mut expressions = data_location
            .map(|expression| (DynamicAggregateChild::DataLocation, expression))
            .into_iter()
            .collect::<Vec<_>>();

        for (attribute, child) in [
            (
                gimli::DW_AT_data_location,
                DynamicAggregateChild::DataLocation,
            ),
            (gimli::DW_AT_allocated, DynamicAggregateChild::Allocated),
            (gimli::DW_AT_associated, DynamicAggregateChild::Associated),
        ] {
            match entry.attr_value(attribute) {
                None => {}
                Some(gimli::AttributeValue::Exprloc(expression)) => {
                    expressions.push((child, expression));
                }

                Some(gimli::AttributeValue::Flag(true))
                    if attribute != gimli::DW_AT_data_location => {}
                Some(_) => {
                    return Ok(opaque(
                        reference,
                        name,
                        explicit_size,
                        "array's place or allocation is not an expression",
                    ));
                }
            }
        }

        let mut bound = |bound: SubrangeBound<'data>, child| match bound {
            SubrangeBound::Constant(value) => ArrayBound::Constant(value),
            SubrangeBound::Computed {
                expression,
                byte_size,
                signed,
            } => {
                expressions.push((child, expression));
                ArrayBound::Computed { byte_size, signed }
            }

            SubrangeBound::Stored {
                expression,
                byte_size,
            } => {
                expressions.push((child, expression));
                ArrayBound::Stored {
                    byte_size,
                    signed: false,
                }
            }
            SubrangeBound::Variable(debug_info_offset) => {
                ArrayBound::Variable { debug_info_offset }
            }
        };

        let dimensions = subranges
            .into_iter()
            .enumerate()
            .map(|(dimension, (lower, extent, stride))| {
                let part = |part| DynamicAggregateChild::Bound { dimension, part };
                RuntimeDimension {
                    lower_bound: bound(lower, part(BoundPart::Lower)),
                    extent: match extent {
                        Extent::Upper(upper) => {
                            ArrayExtent::Upper(bound(upper, part(BoundPart::Extent)))
                        }
                        Extent::Count(count) => {
                            ArrayExtent::Count(bound(count, part(BoundPart::Extent)))
                        }
                        Extent::Unknown => ArrayExtent::Unknown,
                    },
                    byte_stride: stride.map(|stride| bound(stride, part(BoundPart::Stride))),
                }
            })
            .collect::<Arc<[_]>>();
        self.record_array_layouts(unit_index, reference.id, expressions)?;

        Ok(resolved(
            reference,
            name,
            explicit_size,
            TypeKind::RuntimeArray {
                element,
                dimensions,
                ordering,
            },
        ))
    }

    pub(super) fn record_array_layouts(
        &mut self,
        unit_index: usize,
        array: TypeId,
        expressions: Vec<(DynamicAggregateChild, gimli::Expression<Reader<'data>>)>,
    ) -> std::result::Result<(), Arc<str>> {
        let unit = crate::debug_info::dwarf::variables::unit_at(self.units, unit_index);
        for (child, expression) in expressions {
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
                    aggregate: array,
                    child,
                },
                expression,
            );
        }

        Ok(())
    }

    pub(super) fn array_ordering(
        &self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        rank: usize,
    ) -> std::result::Result<ArrayOrdering, Arc<str>> {
        let ordering = match entry.attr_value(gimli::DW_AT_ordering) {
            Some(gimli::AttributeValue::Ordering(gimli::DW_ORD_col_major)) => {
                ArrayOrdering::ColumnMajor
            }
            Some(gimli::AttributeValue::Ordering(gimli::DW_ORD_row_major)) => {
                ArrayOrdering::RowMajor
            }
            Some(_) => return Err("array ordering has an invalid encoding".into()),
            None if self.language(unit_index) == SourceLanguage::Fortran => {
                ArrayOrdering::ColumnMajor
            }
            None => ArrayOrdering::RowMajor,
        };

        Ok(if rank == 1 {
            ArrayOrdering::RowMajor
        } else {
            ordering
        })
    }

    pub(super) fn read_subrange(
        &self,
        unit_index: usize,
        child: &gimli::DebuggingInformationEntry<Reader<'data>>,
        default_lower: Option<i128>,
    ) -> std::result::Result<Subrange<'data>, &'static str> {
        if child.attr(gimli::DW_AT_bit_stride).is_some() {
            return Err("arrays whose elements a stride in bits spaces are unsupported");
        }

        let index = self.index_type(unit_index, child);
        let bound = |attribute: &gimli::Attribute<Reader<'data>>| {
            self.subrange_bound(unit_index, attribute, index)?
                .ok_or("array bound has an invalid encoding")
        };

        let lower = child.attr(gimli::DW_AT_lower_bound).map_or_else(
            || {
                default_lower
                    .map(SubrangeBound::Constant)
                    .ok_or("array lower bound is not stated and not its language's")
            },
            bound,
        )?;
        let extent = match (
            child.attr(gimli::DW_AT_count),
            child.attr(gimli::DW_AT_upper_bound),
        ) {
            (Some(count), _) => Extent::Count(bound(count)?),
            (None, Some(upper)) => Extent::Upper(bound(upper)?),
            (None, None) => Extent::Unknown,
        };

        let stride = child
            .attr(gimli::DW_AT_byte_stride)
            .map(bound)
            .transpose()?;

        Ok((lower, extent, stride))
    }

    pub(super) fn index_type(
        &self,
        unit_index: usize,
        subrange: &gimli::DebuggingInformationEntry<Reader<'data>>,
    ) -> (u8, bool) {
        let unit = crate::debug_info::dwarf::variables::unit_at(self.units, unit_index);
        let word = (unit.encoding().address_size, true);
        let Some(gimli::AttributeValue::UnitRef(offset)) = subrange.attr_value(gimli::DW_AT_type)
        else {
            return word;
        };

        let Ok(index_type) = unit.entry(offset) else {
            return word;
        };

        let size = index_type
            .attr(gimli::DW_AT_byte_size)
            .and_then(gimli::Attribute::udata_value)
            .and_then(|size| u8::try_from(size).ok())
            .filter(|size| (1..=16).contains(size));
        size.map_or(word, |size| (size, index_type_is_signed(unit, subrange)))
    }

    pub(super) fn subrange_bound(
        &self,
        unit_index: usize,
        attribute: &gimli::Attribute<Reader<'data>>,
        (byte_size, signed): (u8, bool),
    ) -> std::result::Result<Option<SubrangeBound<'data>>, &'static str> {
        if let Some(value) = array_bound(attribute, signed) {
            return Ok(Some(SubrangeBound::Constant(value)));
        }

        match attribute.value() {
            gimli::AttributeValue::Exprloc(expression) => Ok(Some(SubrangeBound::Computed {
                expression,
                byte_size,
                signed,
            })),
            gimli::AttributeValue::UnitRef(offset) => {
                let unit = crate::debug_info::dwarf::variables::unit_at(self.units, unit_index);
                let referenced = unit
                    .entry(offset)
                    .map_err(|_| "array bound refers to no entry")?;
                if !matches!(
                    referenced.tag(),
                    gimli::DW_TAG_variable | gimli::DW_TAG_formal_parameter
                ) {
                    return Err("array bounds a record's member gives are unsupported");
                }

                Ok(self
                    .units
                    .debug_info_offset(DieKey {
                        unit: unit_index,
                        offset: offset.0,
                    })
                    .map(SubrangeBound::Variable))
            }

            gimli::AttributeValue::Sdata(_)
            | gimli::AttributeValue::Udata(_)
            | gimli::AttributeValue::Data1(_)
            | gimli::AttributeValue::Data2(_)
            | gimli::AttributeValue::Data4(_)
            | gimli::AttributeValue::Data8(_) => Ok(None),
            _ => Err("array bound's form is unsupported"),
        }
    }

    pub(super) fn build_string_type(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        explicit_size: Option<u64>,
    ) -> Built {
        if let Some(length) = entry.attr(gimli::DW_AT_string_length) {
            let name = explicit_name.unwrap_or_else(|| Arc::from("character(len=:)"));
            let unit = crate::debug_info::dwarf::variables::unit_at(self.units, unit_index);
            let length = match length.value() {
                gimli::AttributeValue::Exprloc(expression) => SubrangeBound::Stored {
                    expression,
                    byte_size: [gimli::DW_AT_string_length_byte_size, gimli::DW_AT_byte_size]
                        .into_iter()
                        .find_map(|attribute| entry.attr(attribute))
                        .map_or_else(
                            || Some(unit.encoding().address_size),
                            |size| {
                                size.udata_value()
                                    .and_then(|size| u8::try_from(size).ok())
                                    .filter(|size| (1..=16).contains(size))
                            },
                        )
                        .ok_or("string length's size is invalid")?,
                },
                _ => match self.subrange_bound(unit_index, length, (0, false)) {
                    Ok(Some(length @ SubrangeBound::Variable(_))) => length,
                    Ok(_) => return Err("string length has an invalid encoding".into()),
                    Err(description) => {
                        return Ok(opaque(reference, name, None, description));
                    }
                },
            };

            let element = self
                .target(entry, unit_index)?
                .unwrap_or_else(|| self.character_type());
            self.explicit_names.insert(reference.id.index());
            return self.build_runtime_array(
                entry,
                unit_index,
                reference,
                (name, None),
                element,
                vec![(SubrangeBound::Constant(1), Extent::Count(length), None)],
                ArrayOrdering::RowMajor,
                None,
            );
        }

        let Some(byte_size) = explicit_size else {
            return Ok(opaque(
                reference,
                explicit_name.unwrap_or_else(|| Arc::from("character(len=?)")),
                None,
                "string has no length",
            ));
        };

        let element = self
            .target(entry, unit_index)?
            .unwrap_or_else(|| self.character_type());
        let count = self
            .byte_size_of(element.id)
            .filter(|&size| size > 0 && byte_size % size == 0)
            .map(|size| byte_size / size)
            .ok_or("string length is not a whole number of its characters")?;
        let name = explicit_name.unwrap_or_else(|| Arc::from(format!("character(len={count})")));
        self.explicit_names.insert(reference.id.index());

        Ok(resolved(
            reference,
            name,
            Some(byte_size),
            TypeKind::Array {
                element,
                dimensions: Arc::from([ArrayDimension {
                    lower_bound: 1,
                    count,
                }]),
                ordering: ArrayOrdering::RowMajor,
            },
        ))
    }

    pub(super) fn build_subrange_type(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        explicit_size: Option<u64>,
    ) -> Built {
        let Some(target) = self.target(entry, unit_index)? else {
            return Ok(opaque(
                reference,
                explicit_name.unwrap_or_else(|| Arc::from("<subrange>")),
                explicit_size,
                "subrange type names no base type",
            ));
        };

        let byte_size = explicit_size.or_else(|| self.byte_size_of(target.id));
        let name = explicit_name.unwrap_or_else(|| self.target_name(target));

        Ok(resolved(
            reference,
            name,
            byte_size,
            TypeKind::Named {
                target: Some(target),
                relationship: NamedTypeRelationship::Distinct,
            },
        ))
    }

    pub(super) fn build_slice_type(
        &mut self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
        reference: TypeReference,
        explicit_name: Option<Arc<str>>,
        explicit_size: Option<u64>,
        layout: SliceLayout,
    ) -> Built {
        let name = explicit_name.unwrap_or_else(|| Arc::from("<slice>"));
        let byte_size = explicit_size.ok_or("slice descriptor has no byte size")?;
        let unit = crate::debug_info::dwarf::variables::unit_at(self.units, unit_index);
        let address_size = u64::from(unit.encoding().address_size);
        let field_names = layout.members();
        let word_size = address_size;
        if word_size == 0 || byte_size != word_size * layout.word_count() {
            return Ok(opaque(
                reference,
                name,
                Some(byte_size),
                "slice descriptor does not use target-sized words",
            ));
        }

        let mut fields = Vec::new();
        let mut children = self.children(unit_index, entry.offset())?;

        while let Some(child) = children.next_child()? {
            if child.tag() != gimli::DW_TAG_member {
                continue;
            }

            let field_name = copy_name(self.dwarf, unit, child)
                .map_err(malformed)?
                .ok_or("slice member has no name")?;
            let offset = child
                .attr(gimli::DW_AT_data_member_location)
                .and_then(gimli::Attribute::udata_value)
                .ok_or("slice member has no constant offset")?;
            let type_value = child.attr_value(gimli::DW_AT_type);
            let type_key = self.reference(unit_index, type_value);
            let field_type = self
                .type_reference(unit_index, type_value)?
                .ok_or("slice member has no type")?;
            fields.push((field_name, offset, field_type, type_key));
        }

        if fields.len() != field_names.len()
            || fields.iter().zip(field_names).enumerate().any(
                |(index, ((name, offset, _, _), expected_name))| {
                    name.as_ref() != *expected_name || *offset != index as u64 * word_size
                },
            )
        {
            return Ok(opaque(
                reference,
                name,
                Some(byte_size),
                "unrecognized slice descriptor layout",
            ));
        }

        let words = layout.words();
        let field = |word| {
            fields
                .get(usize::from(word))
                .ok_or("slice descriptor layout names a word past its members")
        };
        let data = field(words.data)?.3;
        let element = super::helpers::slice_element(self, layout, data)?;
        let counts = [Some(words.length), words.capacity];

        for word in counts.into_iter().flatten() {
            let field_type = field(word)?.2;
            let valid = matches!(self.unnamed(field_type.id), Some(TypeInfo {
                kind: TypeKind::Base(BaseType {
                    encoding: BaseTypeEncoding::Unsigned | BaseTypeEncoding::Signed,
                    byte_size: size,
                    ..
                }),
                ..
            }) if *size == word_size);
            if !valid {
                return Err(
                    "slice length and capacity members must be target-sized unsigned integers"
                        .into(),
                );
            }
        }

        let text = layout.is_text(&name);

        Ok(resolved(
            reference,
            name,
            Some(byte_size),
            TypeKind::Slice {
                element,
                words,
                text,
            },
        ))
    }
}
