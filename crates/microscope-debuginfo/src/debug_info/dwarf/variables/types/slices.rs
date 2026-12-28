//! Slice-layout detection and unsized-tail analysis for Rust, Go, Zig, Odin, and D types.

use super::attrs::malformed;
use super::{
    Arc, DieKey, GoKind, MAX_RECORD_CHILDREN, Reader, SliceWords, SourceLanguage, TypeArenaBuilder,
    TypeReference, copy_name, die_reference_with_signatures,
};

pub(super) fn slice_element(
    builder: &mut TypeArenaBuilder<'_, '_>,
    layout: SliceLayout,
    data: Option<DieKey>,
) -> std::result::Result<TypeReference, Arc<str>> {
    if let SliceLayout::RustBytes(bytes) = layout {
        let array = crate::debug_info::dwarf::variables::unit_at(builder.units, bytes.unit)
            .entry(gimli::UnitOffset(bytes.offset))
            .map_err(malformed)?;
        return builder
            .type_reference(bytes.unit, array.attr_value(gimli::DW_AT_type))?
            .ok_or_else(|| "string type's bytes have no type".into());
    }

    let pointer = builder.canonical_type_key(data.ok_or("slice data member has no type")?)?;
    let entry = crate::debug_info::dwarf::variables::unit_at(builder.units, pointer.unit)
        .entry(gimli::UnitOffset(pointer.offset))
        .map_err(malformed)?;
    if entry.tag() != gimli::DW_TAG_pointer_type {
        return Err("slice data member is not a typed pointer".into());
    }

    builder
        .type_reference(pointer.unit, entry.attr_value(gimli::DW_AT_type))?
        .ok_or_else(|| "slice data member is not a typed pointer".into())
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

pub(super) fn slice_layout<'data>(
    builder: &TypeArenaBuilder<'_, 'data>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    key: DieKey,
    name: Option<&str>,
) -> Option<SliceLayout> {
    match builder.language(key.unit) {
        SourceLanguage::Go => TypeArenaBuilder::go_kind(entry)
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

            let members = member_types(builder, entry, key.unit)?;
            let [(length, _), (pointer, _)] = members.as_slice() else {
                return None;
            };

            (length.as_ref() == "length" && pointer.as_ref() == "ptr").then_some(SliceLayout::D)
        }
        SourceLanguage::Rust if !builder.context.type_scopes.contains_key(&key) => {
            let members = member_types(builder, entry, key.unit)?;
            let [(first, data), (second, _)] = members.as_slice() else {
                return None;
            };

            if first.as_ref() != "data_ptr" || second.as_ref() != "length" {
                return None;
            }

            let data = (*data)?;
            if !points_to_unsized(builder, data) {
                return Some(SliceLayout::Rust);
            }

            string_bytes(builder, data).map(SliceLayout::RustBytes)
        }
        _ => None,
    }
}

fn member_types<'data>(
    builder: &TypeArenaBuilder<'_, 'data>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    unit_index: usize,
) -> Option<Vec<(Arc<str>, Option<DieKey>)>> {
    let unit = builder.units.get(unit_index)?;
    let mut members = Vec::new();
    let mut children = builder.children(unit_index, entry.offset()).ok()?;

    while let Some(child) = children.next_child().ok()? {
        if child.tag() != gimli::DW_TAG_member {
            continue;
        }

        if members.len() >= MAX_RECORD_CHILDREN {
            return None;
        }

        let name = copy_name(builder.dwarf, unit, child).ok()??;
        let target = die_reference_with_signatures(
            child.attr_value(gimli::DW_AT_type),
            unit_index,
            builder.units,
            builder.type_signatures,
        )
        .ok()?;
        members.push((name, target));
    }

    Some(members)
}

fn points_to_unsized<'data>(builder: &TypeArenaBuilder<'_, 'data>, pointer: DieKey) -> bool {
    const MAX_DEPTH: usize = 16;
    let target = |key: DieKey| -> Option<(
        gimli::DebuggingInformationEntry<Reader<'data>>,
        Option<DieKey>,
    )> {
        let unit = builder.units.get(key.unit)?;
        let entry = unit.entry(gimli::UnitOffset(key.offset)).ok()?;
        let target = die_reference_with_signatures(
            entry.attr_value(gimli::DW_AT_type),
            key.unit,
            builder.units,
            builder.type_signatures,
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
            gimli::DW_TAG_array_type => return array_is_unsized(builder, current),
            gimli::DW_TAG_structure_type => {
                if tail_overruns(builder, &entry, current.unit) {
                    return true;
                }

                let Some(members) = member_types(builder, &entry, current.unit) else {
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

fn tail_overruns<'data>(
    builder: &TypeArenaBuilder<'_, 'data>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    unit_index: usize,
) -> bool {
    let Some(size) = entry
        .attr(gimli::DW_AT_byte_size)
        .and_then(gimli::Attribute::udata_value)
    else {
        return false;
    };

    let Ok(mut children) = builder.children(unit_index, entry.offset()) else {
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
            builder.units,
            builder.type_signatures,
        )
        .ok()
        .flatten();
        last = Some((offset, target));
    }

    let Some((Some(offset), Some(target))) = last else {
        return false;
    };

    die_byte_size(builder, target)
        .and_then(|member| offset.checked_add(member))
        .is_some_and(|end| end > size)
}

fn die_byte_size(builder: &TypeArenaBuilder<'_, '_>, mut key: DieKey) -> Option<u64> {
    const MAX_DEPTH: usize = 16;

    for _ in 0..MAX_DEPTH {
        let entry = builder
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
            builder.units,
            builder.type_signatures,
        )
        .ok()??;
    }

    None
}

fn string_bytes<'data>(builder: &TypeArenaBuilder<'_, 'data>, pointer: DieKey) -> Option<DieKey> {
    const MAX_DEPTH: usize = 16;
    let entry = |key: DieKey| {
        builder
            .units
            .get(key.unit)?
            .entry(gimli::UnitOffset(key.offset))
            .ok()
    };

    let target = |entry: &gimli::DebuggingInformationEntry<Reader<'data>>, unit| {
        die_reference_with_signatures(
            entry.attr_value(gimli::DW_AT_type),
            unit,
            builder.units,
            builder.type_signatures,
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
                let mut children = builder
                    .children(current.unit, current_entry.offset())
                    .ok()?;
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
            gimli::DW_TAG_array_type if wrapped && array_is_unsized(builder, current) => {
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

pub(in crate::debug_info::dwarf::variables) fn array_is_unsized(
    builder: &TypeArenaBuilder<'_, '_>,
    array: DieKey,
) -> bool {
    let Ok(mut children) = builder.children(array.unit, gimli::UnitOffset(array.offset)) else {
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
