use super::{
    AggregateMemberPath, Arc, BaseTypeEncoding, ByteSize, DieKey, GoKind, MAX_RECORD_CHILDREN,
    NamedTypeRelationship, Reader, SliceWords, SourceLanguage, SourceLocation, TypeArenaBuilder,
    TypeEntry, TypeId, TypeInfo, TypeKind, TypeModifier, TypeReference, UnsignedConstant,
    VariantDiscriminant, VecDeque, byte_size_attribute, copy_name, die_reference_with_signatures,
    unsigned_constant,
};

impl TypeArenaBuilder<'_, '_> {
    pub(super) fn slice_element(
        &mut self,
        layout: SliceLayout,
        data: Option<DieKey>,
    ) -> std::result::Result<TypeReference, Arc<str>> {
        if let SliceLayout::RustBytes(bytes) = layout {
            let array = crate::debug_info::dwarf::variables::unit_at(self.units, bytes.unit)
                .entry(gimli::UnitOffset(bytes.offset))
                .map_err(malformed)?;
            return self
                .type_reference(bytes.unit, array.attr_value(gimli::DW_AT_type))?
                .ok_or_else(|| "string type's bytes have no type".into());
        }

        let pointer = self.canonical_type_key(data.ok_or("slice data member has no type")?)?;
        let entry = crate::debug_info::dwarf::variables::unit_at(self.units, pointer.unit)
            .entry(gimli::UnitOffset(pointer.offset))
            .map_err(malformed)?;
        if entry.tag() != gimli::DW_TAG_pointer_type {
            return Err("slice data member is not a typed pointer".into());
        }

        self.type_reference(pointer.unit, entry.attr_value(gimli::DW_AT_type))?
            .ok_or_else(|| "slice data member is not a typed pointer".into())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::debug_info::dwarf::variables) enum SliceLayout {
    Rust,

    RustBytes(DieKey),

    Zig,

    Go,

    Odin,

    OdinDynamic,

    D,
}

impl SliceLayout {
    pub(super) const fn members(self) -> &'static [&'static str] {
        match self {
            Self::Rust | Self::RustBytes(_) => &["data_ptr", "length"],
            Self::Zig => &["ptr", "len"],
            Self::Go => &["array", "len", "cap"],
            Self::Odin => &["data", "len"],
            Self::OdinDynamic => &["data", "len", "cap", "allocator"],
            Self::D => &["length", "ptr"],
        }
    }

    pub(super) const fn word_count(self) -> u64 {
        match self {
            Self::OdinDynamic => 5,
            layout => layout.members().len() as u64,
        }
    }

    pub(super) const fn words(self) -> SliceWords {
        match self {
            Self::Rust | Self::RustBytes(_) | Self::Zig | Self::Odin => SliceWords::POINTER_LENGTH,
            Self::Go | Self::OdinDynamic => SliceWords::POINTER_LENGTH_CAPACITY,
            Self::D => SliceWords::LENGTH_POINTER,
        }
    }

    pub(super) fn is_text(self, name: &str) -> bool {
        match self {
            Self::Rust => {
                matches!(name, "&str" | "&mut str" | "*const str" | "*mut str")
                    || name
                        .strip_prefix("alloc::boxed::Box<str")
                        .is_some_and(|rest| rest.starts_with([',', '>']))
            }
            Self::RustBytes(_) => true,
            Self::Zig => matches!(name, "[]const u8" | "[:0]const u8" | "[:0]u8"),
            Self::Odin => name == "string",
            Self::D => {
                matches!(name, "string" | "wstring" | "dstring")
                    || name.strip_suffix("[]").is_some_and(|element| {
                        let element = ["const(", "immutable(", "shared(", "inout("]
                            .into_iter()
                            .find_map(|qualifier| {
                                element.strip_prefix(qualifier)?.strip_suffix(')')
                            })
                            .unwrap_or(element);
                        matches!(element, "char" | "wchar" | "dchar")
                    })
            }
            Self::Go | Self::OdinDynamic => false,
        }
    }
}

impl<'data> TypeArenaBuilder<'_, 'data> {
    pub(super) fn slice_layout(
        &self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        key: DieKey,
        name: Option<&str>,
    ) -> Option<SliceLayout> {
        match self.language(key.unit) {
            SourceLanguage::Go => Self::go_kind(entry)
                .map_or_else(
                    || name.is_some_and(|name| name.starts_with("[]")),
                    |kind| kind == GoKind::Slice,
                )
                .then_some(SliceLayout::Go),
            SourceLanguage::Zig => name
                .is_some_and(|name| name.starts_with("[]") || name.starts_with("[:"))
                .then_some(SliceLayout::Zig),
            SourceLanguage::Odin => match name? {
                "string" => Some(SliceLayout::Odin),
                name if name.starts_with("[]") => Some(SliceLayout::Odin),
                name if name.starts_with("[dynamic]") => Some(SliceLayout::OdinDynamic),
                _ => None,
            },
            SourceLanguage::D => {
                let name = name?;
                if !(name.ends_with("[]") || matches!(name, "string" | "wstring" | "dstring")) {
                    return None;
                }

                let members = self.member_types(entry, key.unit)?;
                let [(length, _), (pointer, _)] = members.as_slice() else {
                    return None;
                };

                (length.as_ref() == "length" && pointer.as_ref() == "ptr").then_some(SliceLayout::D)
            }
            SourceLanguage::Rust if !self.context.type_scopes.contains_key(&key) => {
                let members = self.member_types(entry, key.unit)?;
                let [(first, data), (second, _)] = members.as_slice() else {
                    return None;
                };

                if first.as_ref() != "data_ptr" || second.as_ref() != "length" {
                    return None;
                }

                let data = (*data)?;
                if !self.points_to_unsized(data) {
                    return Some(SliceLayout::Rust);
                }

                self.string_bytes(data).map(SliceLayout::RustBytes)
            }
            _ => None,
        }
    }

    pub(super) fn member_types(
        &self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
    ) -> Option<Vec<(Arc<str>, Option<DieKey>)>> {
        let unit = self.units.get(unit_index)?;
        let mut members = Vec::new();
        let mut children = self.children(unit_index, entry.offset()).ok()?;

        while let Some(child) = children.next_child().ok()? {
            if child.tag() != gimli::DW_TAG_member {
                continue;
            }

            if members.len() >= MAX_RECORD_CHILDREN {
                return None;
            }

            let name = copy_name(self.dwarf, unit, child).ok()??;
            let target = die_reference_with_signatures(
                child.attr_value(gimli::DW_AT_type),
                unit_index,
                self.units,
                self.type_signatures,
            )
            .ok()?;
            members.push((name, target));
        }

        Some(members)
    }

    pub(super) fn points_to_unsized(&self, pointer: DieKey) -> bool {
        const MAX_DEPTH: usize = 16;
        let target = |key: DieKey| -> Option<(
            gimli::DebuggingInformationEntry<Reader<'data>>,
            Option<DieKey>,
        )> {
            let unit = self.units.get(key.unit)?;
            let entry = unit.entry(gimli::UnitOffset(key.offset)).ok()?;
            let target = die_reference_with_signatures(
                entry.attr_value(gimli::DW_AT_type),
                key.unit,
                self.units,
                self.type_signatures,
            )
            .ok()?;
            Some((entry, target))
        };

        let Some((pointer_entry, Some(mut current))) = target(pointer) else {
            return true;
        };

        if pointer_entry.tag() != gimli::DW_TAG_pointer_type {
            return true;
        }

        for _ in 0..MAX_DEPTH {
            let Some((entry, next)) = target(current) else {
                return true;
            };

            match entry.tag() {
                gimli::DW_TAG_typedef | gimli::DW_TAG_const_type | gimli::DW_TAG_volatile_type => {
                    match next {
                        Some(next) => current = next,
                        None => return false,
                    }
                }
                gimli::DW_TAG_array_type => return self.array_is_unsized(current),
                gimli::DW_TAG_structure_type => {
                    if self.tail_overruns(&entry, current.unit) {
                        return true;
                    }

                    let Some(members) = self.member_types(&entry, current.unit) else {
                        return true;
                    };

                    match members.last() {
                        Some((_, Some(last))) => current = *last,
                        Some((_, None)) => return true,
                        None => return false,
                    }
                }
                _ => return false,
            }
        }

        true
    }

    pub(super) fn tail_overruns(
        &self,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
        unit_index: usize,
    ) -> bool {
        let Some(size) = entry
            .attr(gimli::DW_AT_byte_size)
            .and_then(gimli::Attribute::udata_value)
        else {
            return false;
        };

        let Ok(mut children) = self.children(unit_index, entry.offset()) else {
            return false;
        };

        let mut last = None;

        while let Ok(Some(child)) = children.next_child() {
            if child.tag() != gimli::DW_TAG_member {
                continue;
            }

            let offset = child
                .attr(gimli::DW_AT_data_member_location)
                .and_then(gimli::Attribute::udata_value);
            let target = die_reference_with_signatures(
                child.attr_value(gimli::DW_AT_type),
                unit_index,
                self.units,
                self.type_signatures,
            )
            .ok()
            .flatten();
            last = Some((offset, target));
        }

        let Some((Some(offset), Some(target))) = last else {
            return false;
        };

        self.die_byte_size(target)
            .and_then(|member| offset.checked_add(member))
            .is_some_and(|end| end > size)
    }

    pub(super) fn die_byte_size(&self, mut key: DieKey) -> Option<u64> {
        const MAX_DEPTH: usize = 16;

        for _ in 0..MAX_DEPTH {
            let entry = self
                .units
                .get(key.unit)?
                .entry(gimli::UnitOffset(key.offset))
                .ok()?;
            if let Some(size) = entry
                .attr(gimli::DW_AT_byte_size)
                .and_then(gimli::Attribute::udata_value)
            {
                return Some(size);
            }

            if !matches!(
                entry.tag(),
                gimli::DW_TAG_typedef | gimli::DW_TAG_const_type | gimli::DW_TAG_volatile_type
            ) {
                return None;
            }

            key = die_reference_with_signatures(
                entry.attr_value(gimli::DW_AT_type),
                key.unit,
                self.units,
                self.type_signatures,
            )
            .ok()??;
        }

        None
    }

    pub(super) fn string_bytes(&self, pointer: DieKey) -> Option<DieKey> {
        const MAX_DEPTH: usize = 16;
        let entry = |key: DieKey| {
            self.units
                .get(key.unit)?
                .entry(gimli::UnitOffset(key.offset))
                .ok()
        };

        let target = |entry: &gimli::DebuggingInformationEntry<Reader<'data>>, unit| {
            die_reference_with_signatures(
                entry.attr_value(gimli::DW_AT_type),
                unit,
                self.units,
                self.type_signatures,
            )
            .ok()
            .flatten()
        };

        let pointer_entry = entry(pointer)?;
        let mut current = target(&pointer_entry, pointer.unit)?;
        let mut wrapped = false;

        for _ in 0..MAX_DEPTH {
            let current_entry = entry(current)?;

            match current_entry.tag() {
                gimli::DW_TAG_structure_type => {
                    let mut children = self.children(current.unit, current_entry.offset()).ok()?;
                    let mut only = None;

                    while let Ok(Some(child)) = children.next_child() {
                        if child.tag() != gimli::DW_TAG_member {
                            continue;
                        }

                        if only.is_some() {
                            return None;
                        }

                        let at_start = child
                            .attr(gimli::DW_AT_data_member_location)
                            .and_then(gimli::Attribute::udata_value)
                            == Some(0);
                        only = Some((at_start, target(child, current.unit)));
                    }

                    let (at_start, member_type) = only?;
                    if !at_start {
                        return None;
                    }

                    current = member_type?;
                    wrapped = true;
                }
                gimli::DW_TAG_array_type if wrapped && self.array_is_unsized(current) => {
                    let element = entry(target(&current_entry, current.unit)?)?;
                    let byte = element.tag() == gimli::DW_TAG_base_type
                        && element
                            .attr(gimli::DW_AT_byte_size)
                            .and_then(gimli::Attribute::udata_value)
                            == Some(1);

                    return byte.then_some(current);
                }
                _ => return None,
            }
        }

        None
    }

    pub(in crate::debug_info::dwarf::variables) fn array_is_unsized(&self, array: DieKey) -> bool {
        let Ok(mut children) = self.children(array.unit, gimli::UnitOffset(array.offset)) else {
            return true;
        };

        while let Ok(Some(child)) = children.next_child() {
            if child.tag() == gimli::DW_TAG_subrange_type
                && child.attr(gimli::DW_AT_count).is_none()
                && child.attr(gimli::DW_AT_upper_bound).is_none()
            {
                return true;
            }
        }

        false
    }
}

pub(super) fn default_lower_bound(
    language: Option<gimli::DwLang>,
    source: SourceLanguage,
) -> Option<i128> {
    if matches!(
        source,
        SourceLanguage::C
            | SourceLanguage::Cpp
            | SourceLanguage::Rust
            | SourceLanguage::Go
            | SourceLanguage::Zig
            | SourceLanguage::Odin
            | SourceLanguage::Nim
    ) {
        return Some(0);
    }

    let language = language?;

    match language {
        gimli::DW_LANG_Kotlin | gimli::DW_LANG_Crystal => Some(0),
        gimli::DW_LANG_Fortran18 | gimli::DW_LANG_Ada2005 | gimli::DW_LANG_Ada2012 => Some(1),
        language => language
            .default_lower_bound()
            .and_then(|bound| i128::try_from(bound).ok()),
    }
}

pub(super) fn resolve_address_class(
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
    reference: TypeReference,
    explicit_name: Option<Arc<str>>,
) -> std::result::Result<u64, Box<TypeEntry>> {
    let Some(attribute) = entry.attr(gimli::DW_AT_address_class) else {
        return Ok(0);
    };

    match unsigned_constant(attribute) {
        UnsignedConstant::Value(value) => Ok(value),
        UnsignedConstant::Oversized => Err(Box::new(opaque(
            reference,
            explicit_name.unwrap_or_else(|| Arc::from("<unsupported type>")),
            None,
            "DW_AT_address_class exceeds the supported u64 range",
        ))),
        UnsignedConstant::NonConstant => Err(Box::new(TypeEntry::Malformed(
            "DW_AT_address_class is not an unsigned integer constant".into(),
        ))),
    }
}

pub(super) fn resolve_explicit_size(
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
    reference: TypeReference,
    explicit_name: Option<Arc<str>>,
) -> std::result::Result<Option<u64>, Box<TypeEntry>> {
    match byte_size_attribute(entry) {
        ByteSize::Absent => Ok(None),
        ByteSize::Constant(size) => Ok(Some(size)),
        ByteSize::Unsupported(description) => Err(Box::new(opaque(
            reference,
            explicit_name.unwrap_or_else(|| Arc::from("<oversized type>")),
            None,
            description,
        ))),
        ByteSize::Dynamic => Err(Box::new(opaque(
            reference,
            explicit_name.unwrap_or_else(|| Arc::from("<dynamically sized type>")),
            None,
            "dynamic DW_AT_byte_size is unsupported",
        ))),
        ByteSize::Malformed => Err(Box::new(TypeEntry::Malformed(
            "DW_AT_byte_size is neither a constant nor a supported dynamic form".into(),
        ))),
    }
}

pub(super) type Built = std::result::Result<TypeEntry, Arc<str>>;

pub(super) fn malformed(error: impl std::fmt::Display) -> Arc<str> {
    error.to_string().into()
}

pub(super) fn declare_members(
    kind: &mut TypeKind,
    declarations: impl Iterator<Item = (AggregateMemberPath, Option<SourceLocation>)>,
) {
    let (mut direct, mut discriminant, mut variants) = match kind {
        TypeKind::Record { members, .. } | TypeKind::Union { members, .. } => {
            (Some(members), None, None)
        }

        TypeKind::Variant {
            common_members,
            discriminant,
            variants,
            ..
        } => (Some(common_members), Some(discriminant), Some(variants)),
        _ => (None, None, None),
    };

    for (path, declaration) in declarations {
        match path {
            AggregateMemberPath::Direct(member) => {
                if let Some(members) = &mut direct
                    && member < members.len()
                    && let Some(target) = Arc::make_mut(members).get_mut(member)
                {
                    target.declaration = declaration;
                }
            }
            AggregateMemberPath::Discriminant => {
                if let Some(discriminant) = &mut discriminant
                    && let VariantDiscriminant::Stored(member) = discriminant.as_mut()
                {
                    member.declaration = declaration;
                }
            }
            AggregateMemberPath::Variant { variant, member } => {
                if let Some(variants) = &mut variants
                    && variants
                        .get(variant)
                        .is_some_and(|variant| member < variant.members.len())
                    && let Some(arm) = Arc::make_mut(variants).get_mut(variant)
                    && let Some(target) = Arc::make_mut(&mut arm.members).get_mut(member)
                {
                    target.declaration = declaration;
                }
            }
        }
    }
}

pub(super) const fn resolved(
    reference: TypeReference,
    name: Arc<str>,
    byte_size: Option<u64>,
    kind: TypeKind,
) -> TypeEntry {
    TypeEntry::Resolved(TypeInfo {
        reference,
        name,
        byte_size,
        kind,
        identity: None,
    })
}

pub(super) fn opaque(
    reference: TypeReference,
    name: Arc<str>,
    byte_size: Option<u64>,
    description: impl Into<Arc<str>>,
) -> TypeEntry {
    resolved(
        reference,
        name,
        byte_size,
        TypeKind::Opaque {
            description: description.into(),
        },
    )
}

pub(super) const DW_AT_GO_DICT_INDEX: gimli::DwAt = gimli::DwAt(0x2906);

pub(super) const fn is_floating(encoding: BaseTypeEncoding) -> bool {
    matches!(
        encoding,
        BaseTypeEncoding::Floating | BaseTypeEncoding::ComplexFloating
    )
}

pub(super) const fn integer_encoding(encoding: gimli::DwAte) -> Option<BaseTypeEncoding> {
    Some(match encoding {
        gimli::DW_ATE_boolean => BaseTypeEncoding::Boolean,
        gimli::DW_ATE_signed => BaseTypeEncoding::Signed,
        gimli::DW_ATE_signed_char => BaseTypeEncoding::SignedCharacter,
        gimli::DW_ATE_unsigned => BaseTypeEncoding::Unsigned,
        gimli::DW_ATE_unsigned_char => BaseTypeEncoding::UnsignedCharacter,
        _ => return None,
    })
}

#[derive(Default)]
pub(in crate::debug_info::dwarf::variables) struct DieBuffers<'data>(
    std::sync::Mutex<Vec<gimli::DebuggingInformationEntry<Reader<'data>>>>,
);

impl<'data> DieBuffers<'data> {
    pub(super) fn take(&self) -> gimli::DebuggingInformationEntry<Reader<'data>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_else(gimli::DebuggingInformationEntry::null)
    }

    pub(super) fn give_back(&self, entry: gimli::DebuggingInformationEntry<Reader<'data>>) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(entry);
    }

    pub(super) fn read(
        &self,
        mut raw: gimli::EntriesRaw<'_, Reader<'data>>,
        offset: gimli::UnitOffset,
    ) -> gimli::Result<SpareEntry<'_, 'data>> {
        let mut spare = SpareEntry {
            entry: self.take(),
            buffers: self,
        };

        raw.read_entry(&mut spare.entry)?;
        if spare.entry.is_null() {
            return Err(gimli::Error::NoEntryAtGivenOffset(offset.0 as u64));
        }

        Ok(spare)
    }
}

pub(in crate::debug_info::dwarf::variables) struct SpareEntry<'a, 'data> {
    entry: gimli::DebuggingInformationEntry<Reader<'data>>,
    buffers: &'a DieBuffers<'data>,
}

impl<'data> std::ops::Deref for SpareEntry<'_, 'data> {
    type Target = gimli::DebuggingInformationEntry<Reader<'data>>;

    fn deref(&self) -> &Self::Target {
        &self.entry
    }
}

impl Drop for SpareEntry<'_, '_> {
    fn drop(&mut self) {
        let entry = std::mem::replace(&mut self.entry, gimli::DebuggingInformationEntry::null());
        self.buffers.give_back(entry);
    }
}

pub(in crate::debug_info::dwarf::variables) struct Children<'a, 'data> {
    raw: gimli::EntriesRaw<'a, Reader<'data>>,
    entry: gimli::DebuggingInformationEntry<Reader<'data>>,
    buffers: &'a DieBuffers<'data>,
    started: bool,
    done: bool,
}

impl<'a, 'data> Children<'a, 'data> {
    pub(super) fn new(
        raw: gimli::EntriesRaw<'a, Reader<'data>>,
        buffers: &'a DieBuffers<'data>,
    ) -> Self {
        Self {
            entry: buffers.take(),
            raw,
            buffers,
            started: false,
            done: false,
        }
    }

    pub(in crate::debug_info::dwarf::variables) fn next_child(
        &mut self,
    ) -> std::result::Result<Option<&gimli::DebuggingInformationEntry<Reader<'data>>>, Arc<str>>
    {
        if self.done {
            return Ok(None);
        }

        match self.advance() {
            Ok(true) => Ok(Some(&self.entry)),
            Ok(false) => {
                self.done = true;
                Ok(None)
            }
            Err(error) => {
                self.done = true;
                Err(malformed(error))
            }
        }
    }

    pub(super) fn advance(&mut self) -> gimli::Result<bool> {
        if !self.started {
            self.started = true;

            let Some(parent) = self.raw.read_abbreviation()? else {
                return Ok(false);
            };

            self.raw.skip_attributes(parent.attributes())?;
            if !parent.has_children() {
                return Ok(false);
            }
        }

        while !self.raw.is_empty() {
            if self.raw.next_depth() <= 1 {
                return self.raw.read_entry(&mut self.entry);
            }

            if let Some(abbreviation) = self.raw.read_abbreviation()? {
                self.raw.skip_attributes(abbreviation.attributes())?;
            }
        }

        Ok(false)
    }
}

impl Drop for Children<'_, '_> {
    fn drop(&mut self) {
        let entry = std::mem::replace(&mut self.entry, gimli::DebuggingInformationEntry::null());
        self.buffers.give_back(entry);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TargetRequirement {
    Required,
    Optional,
}

pub(super) fn named_type_relationship(
    tag: gimli::DwTag,
    language: SourceLanguage,
) -> NamedTypeRelationship {
    if tag == gimli::DW_TAG_template_alias {
        return NamedTypeRelationship::Synonym;
    }

    match language {
        SourceLanguage::C | SourceLanguage::Cpp | SourceLanguage::Nim => {
            NamedTypeRelationship::Synonym
        }

        SourceLanguage::Rust => NamedTypeRelationship::Synonym,

        SourceLanguage::Go | SourceLanguage::Odin | SourceLanguage::Ada => {
            NamedTypeRelationship::Distinct
        }
        SourceLanguage::Zig => NamedTypeRelationship::Encoding,
        _ => NamedTypeRelationship::Unspecified,
    }
}

pub(super) const fn type_modifier(tag: gimli::DwTag) -> Option<TypeModifier> {
    match tag {
        gimli::DW_TAG_const_type => Some(TypeModifier::Const),
        gimli::DW_TAG_volatile_type => Some(TypeModifier::Volatile),
        gimli::DW_TAG_restrict_type => Some(TypeModifier::Restrict),
        gimli::DW_TAG_atomic_type => Some(TypeModifier::Atomic),
        gimli::DW_TAG_immutable_type => Some(TypeModifier::Immutable),
        gimli::DW_TAG_packed_type => Some(TypeModifier::Packed),
        gimli::DW_TAG_shared_type => Some(TypeModifier::Shared),
        _ => None,
    }
}

pub(in crate::debug_info::dwarf::variables) const fn is_type_die_tag(tag: gimli::DwTag) -> bool {
    matches!(
        tag,
        gimli::DW_TAG_base_type
            | gimli::DW_TAG_pointer_type
            | gimli::DW_TAG_reference_type
            | gimli::DW_TAG_rvalue_reference_type
            | gimli::DW_TAG_ptr_to_member_type
            | gimli::DW_TAG_array_type
            | gimli::DW_TAG_structure_type
            | gimli::DW_TAG_class_type
            | gimli::DW_TAG_union_type
            | gimli::DW_TAG_enumeration_type
            | gimli::DW_TAG_typedef
            | gimli::DW_TAG_template_alias
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_volatile_type
            | gimli::DW_TAG_restrict_type
            | gimli::DW_TAG_atomic_type
            | gimli::DW_TAG_immutable_type
            | gimli::DW_TAG_packed_type
            | gimli::DW_TAG_shared_type
            | gimli::DW_TAG_subroutine_type
            | gimli::DW_TAG_string_type
            | gimli::DW_TAG_set_type
            | gimli::DW_TAG_subrange_type
            | gimli::DW_TAG_file_type
            | gimli::DW_TAG_interface_type
            | gimli::DW_TAG_unspecified_type
            | gimli::DW_TAG_coarray_type
            | gimli::DW_TAG_dynamic_type
    )
}

pub(in crate::debug_info::dwarf::variables) trait TypeMetadataEntry {
    fn type_info(&self) -> std::result::Result<&TypeInfo, Arc<str>>;
}

impl TypeMetadataEntry for TypeEntry {
    fn type_info(&self) -> std::result::Result<&TypeInfo, Arc<str>> {
        match self {
            Self::Resolved(info) => Ok(info),
            Self::Malformed(reason) => Err(Arc::clone(reason)),
            Self::Building => Err("type graph did not finish building".into()),
        }
    }
}

pub(in crate::debug_info::dwarf::variables) trait TypeEntries {
    fn entry(&self, id: TypeId) -> std::result::Result<&TypeInfo, Arc<str>>;
}

impl<T: TypeMetadataEntry> TypeEntries for [T] {
    fn entry(&self, id: TypeId) -> std::result::Result<&TypeInfo, Arc<str>> {
        self.get(id.index()).map_or_else(
            || Err("type ID is outside the module arena".into()),
            TypeMetadataEntry::type_info,
        )
    }
}

impl TypeEntries for crate::image::types::TypeTable {
    fn entry(&self, id: TypeId) -> std::result::Result<&TypeInfo, Arc<str>> {
        match self.node(id) {
            Some(microscope_core::TypeNode::Resolved(info)) => Ok(info),
            Some(microscope_core::TypeNode::Malformed { description, .. }) => {
                Err(Arc::clone(description))
            }
            None => Err("type ID is outside the module arena".into()),
        }
    }
}

pub(in crate::debug_info::dwarf::variables) fn type_info_from(
    types: &(impl TypeEntries + ?Sized),
    id: TypeId,
) -> std::result::Result<&TypeInfo, Arc<str>> {
    types.entry(id)
}

pub(in crate::debug_info::dwarf::variables) fn propagate_wrapper_sizes(types: &mut [TypeEntry]) {
    let mut dependents = vec![Vec::new(); types.len()];
    let mut ready = VecDeque::new();

    for (index, entry) in types.iter().enumerate() {
        let TypeEntry::Resolved(info) = entry else {
            continue;
        };

        if info.byte_size.is_some() {
            ready.push_back(index);
            continue;
        }

        let (TypeKind::Modified { target, .. }
        | TypeKind::Named {
            target: Some(target),
            ..
        }) = info.kind
        else {
            continue;
        };

        if let Some(target_dependents) = dependents.get_mut(target.id.index()) {
            target_dependents.push(index);
        }
    }

    while let Some(target) = ready.pop_front() {
        let Some(size) = types
            .get(target)
            .and_then(|entry| entry.type_info().ok())
            .and_then(|info| info.byte_size)
        else {
            continue;
        };

        let waiting = dependents
            .get_mut(target)
            .map(std::mem::take)
            .unwrap_or_default();

        for dependent in waiting {
            let Some(TypeEntry::Resolved(info)) = types.get_mut(dependent) else {
                continue;
            };

            if info.byte_size.is_none() {
                info.byte_size = Some(size);
                ready.push_back(dependent);
            }
        }
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "every node is below `types.len()`, since the edges keep only targets below it, \
              and `visited` and `assigned` hold that many"
)]
pub(in crate::debug_info::dwarf::variables) fn inline_storage_cycle_nodes(
    types: &[TypeEntry],
) -> Vec<usize> {
    let mut targets = Vec::new();
    let mut edges = Edges::default();

    for entry in types {
        if let TypeEntry::Resolved(info) = entry {
            targets.clear();
            inline_storage_targets(&info.kind, &mut targets);
            edges
                .targets
                .extend(targets.iter().filter(|target| **target < types.len()));
        }

        edges.ends.push(edges.targets.len());
    }

    let reverse = edges.reversed();

    let mut visited = vec![false; types.len()];
    let mut finish = Vec::with_capacity(types.len());
    let mut stack = Vec::new();
    for start in 0..types.len() {
        if visited[start] {
            continue;
        }

        visited[start] = true;
        stack.push((start, 0_usize));

        while let Some((node, edge_index)) = stack.last_mut() {
            if let Some(next) = edges.of(*node).get(*edge_index).copied() {
                *edge_index += 1;
                if !visited[next] {
                    visited[next] = true;
                    stack.push((next, 0));
                }
            } else {
                finish.push(*node);
                stack.pop();
            }
        }
    }

    let mut assigned = vec![false; types.len()];
    let mut cyclic_nodes = Vec::new();
    let mut component = Vec::new();
    let mut stack = Vec::new();

    for start in finish.into_iter().rev() {
        if assigned[start] {
            continue;
        }

        assigned[start] = true;
        component.clear();
        stack.push(start);

        while let Some(node) = stack.pop() {
            component.push(node);
            for predecessor in reverse.of(node) {
                if !assigned[*predecessor] {
                    assigned[*predecessor] = true;
                    stack.push(*predecessor);
                }
            }
        }

        let cyclic = component.len() > 1
            || component
                .first()
                .is_some_and(|node| edges.of(*node).contains(node));
        if cyclic {
            cyclic_nodes.extend_from_slice(&component);
        }
    }

    cyclic_nodes
}

#[derive(Default)]
pub(super) struct Edges {
    targets: Vec<usize>,

    ends: Vec<usize>,
}

impl Edges {
    #[expect(
        clippy::indexing_slicing,
        reason = "`ends` holds where each node's targets end, in order, within `targets`"
    )]
    pub(super) fn of(&self, node: usize) -> &[usize] {
        let start = node.checked_sub(1).map_or(0, |before| self.ends[before]);
        &self.targets[start..self.ends[node]]
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "every target is a node, below `ends.len()`, and the counted predecessors fill \
                  `targets`"
    )]
    pub(super) fn reversed(&self) -> Self {
        let mut ends = vec![0; self.ends.len()];
        for target in &self.targets {
            ends[*target] += 1;
        }

        let mut total = 0;

        for end in &mut ends {
            total += *end;
            *end = total;
        }

        let mut next = ends.clone();
        let mut targets = vec![0; self.targets.len()];

        for source in (0..self.ends.len()).rev() {
            for target in self.of(source).iter().rev() {
                next[*target] -= 1;
                targets[next[*target]] = source;
            }
        }

        Self { targets, ends }
    }
}

pub(super) fn inline_storage_targets(kind: &TypeKind, targets: &mut Vec<usize>) {
    let mut push = |reference: TypeReference| {
        targets.push(reference.id.index());
    };

    match kind {
        TypeKind::Enumeration {
            underlying: Some(target),
            ..
        }
        | TypeKind::Modified { target, .. }
        | TypeKind::Named {
            target: Some(target),
            ..
        } => push(*target),
        TypeKind::Array { element, .. } => push(*element),
        TypeKind::Record { members, bases, .. } => {
            for member in members.iter() {
                push(member.type_ref);
            }

            for base in bases.iter() {
                push(base.type_ref);
            }
        }
        TypeKind::Union { members, .. } => {
            for member in members.iter() {
                push(member.type_ref);
            }
        }

        TypeKind::Variant {
            common_members,
            bases,
            discriminant,
            variants,
            ..
        } => {
            for member in common_members.iter() {
                push(member.type_ref);
            }

            for base in bases.iter() {
                push(base.type_ref);
            }

            if let VariantDiscriminant::Stored(member) = discriminant.as_ref() {
                push(member.type_ref);
            }

            for variant in variants.iter() {
                for member in variant.members.iter() {
                    push(member.type_ref);
                }
            }
        }

        TypeKind::Signature {
            returns,
            parameters,
            ..
        } => {
            if let Some(returns) = returns {
                push(*returns);
            }

            for parameter in parameters.iter() {
                push(*parameter);
            }
        }

        TypeKind::Base(_)
        | TypeKind::Function
        | TypeKind::Enumeration {
            underlying: None, ..
        }
        | TypeKind::Pointer { .. }
        | TypeKind::Reference { .. }
        | TypeKind::Slice { .. }
        | TypeKind::RuntimeArray { .. }
        | TypeKind::Named { target: None, .. }
        | TypeKind::Unspecified
        | TypeKind::Opaque { .. } => {}
    }
}

pub(super) const fn modifier_keyword(modifier: TypeModifier) -> Option<&'static str> {
    Some(match modifier {
        TypeModifier::Const => "const",
        TypeModifier::Volatile => "volatile",
        TypeModifier::Restrict => "restrict",
        TypeModifier::Immutable => "immutable",
        TypeModifier::Packed => "packed",
        TypeModifier::Shared => "shared",
        TypeModifier::Atomic => return None,
    })
}

pub(super) fn modifier_type_name(
    modifier: TypeModifier,
    target: &str,
    indirection: bool,
) -> String {
    let Some(keyword) = modifier_keyword(modifier) else {
        return format!("_Atomic({target})");
    };

    if indirection {
        format!("{target} {keyword}")
    } else {
        format!("{keyword} {target}")
    }
}
