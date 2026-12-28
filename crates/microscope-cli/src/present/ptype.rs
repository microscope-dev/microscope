use microscope_engine as microscope;
use std::fmt::Write as _;

use microscope::{IntegerValue, ModuleImage, TypeInfo, TypeKind};

use super::terminal::{Renderer, Role};

fn member_byte_offset(layout: &microscope::RecordMemberLayout) -> Option<u64> {
    match layout {
        microscope::RecordMemberLayout::ByteOffset(offset) => Some(*offset),
        microscope::RecordMemberLayout::BitRange { bit_offset, .. } => Some(bit_offset / 8),
        microscope::RecordMemberLayout::Runtime => None,
    }
}

fn format_layout_prefix(offset: Option<u64>, size: Option<u64>) -> String {
    match (offset, size) {
        (Some(offset), Some(size)) => format!("/* {offset:#04x} ({size}) */ "),
        (Some(offset), None) => format!("/* {offset:#04x} */ "),
        (None, Some(size)) => format!("/* ({size}) */ "),
        (None, None) => String::new(),
    }
}

fn format_integer_value(value: IntegerValue) -> String {
    match value {
        IntegerValue::Signed(value) => value.to_string(),
        IntegerValue::Unsigned(value) => value.to_string(),
    }
}

fn sort_members_by_layout<'a, 'm>(
    members: &'m [microscope::RecordMember],
    base_offset: u64,
    info_of: &impl Fn(microscope::TypeReference) -> Option<&'a TypeInfo>,
) -> Vec<&'m microscope::RecordMember> {
    let mut ordered: Vec<&microscope::RecordMember> = members.iter().collect();
    // Stable sort by (byte_offset, byte_size) puts #[repr(Rust)] reordered
    // fields in memory order while keeping ZSTs at the same offset in
    // declaration order before non-ZST fields.
    ordered.sort_by_key(|member| {
        let offset = member_byte_offset(&member.layout)
            .map_or(u64::MAX, |off| base_offset.saturating_add(off));
        let size = info_of(member.type_ref)
            .and_then(|info| info.byte_size)
            .unwrap_or(u64::MAX);
        (offset, size)
    });
    ordered
}

fn format_member_type_name<'a>(
    type_ref: microscope::TypeReference,
    info_of: &impl Fn(microscope::TypeReference) -> Option<&'a TypeInfo>,
) -> String {
    info_of(type_ref).map_or_else(|| "<unknown>".to_owned(), |info| info.name.to_string())
}

#[expect(
    clippy::too_many_arguments,
    reason = "formats a single record definition"
)]
fn format_record_members<'a>(
    keyword: &str,
    name: &str,
    is_union: bool,
    members: &[microscope::RecordMember],
    total_size: Option<u64>,
    show_layout: bool,
    info_of: &impl Fn(microscope::TypeReference) -> Option<&'a TypeInfo>,
    renderer: Renderer<'_>,
) -> String {
    let mut output = format!("type = {keyword} {name} {{\n");
    let mut cursor = 0_u64;

    let ordered: Vec<&microscope::RecordMember> = if show_layout && !is_union {
        sort_members_by_layout(members, 0, info_of)
    } else {
        members.iter().collect()
    };

    for member in ordered {
        write_record_member(
            &mut output,
            member,
            is_union,
            show_layout,
            &mut cursor,
            info_of,
            renderer,
        );
    }

    if show_layout
        && !is_union
        && let Some(total) = total_size
        && total > cursor
    {
        let pad = total - cursor;
        let _ = writeln!(
            output,
            "    /* {cursor:#04x} ({pad}) */  /* tail padding */"
        );
    }

    output.push('}');
    if show_layout && let Some(total) = total_size {
        let _ = write!(output, "\n/* total size: {total} */");
    }
    output
}

fn write_record_member<'a>(
    output: &mut String,
    member: &microscope::RecordMember,
    is_union: bool,
    show_layout: bool,
    cursor: &mut u64,
    info_of: &impl Fn(microscope::TypeReference) -> Option<&'a TypeInfo>,
    renderer: Renderer<'_>,
) {
    let bits = match member.layout {
        microscope::RecordMemberLayout::BitRange { bit_size, .. } => format!(" : {bit_size}"),
        _ => String::new(),
    };
    let type_name = format_member_type_name(member.type_ref, info_of);
    let member_name = member.name.as_deref().unwrap_or("<anonymous>");

    if !show_layout {
        let _ = writeln!(
            output,
            "    {} {member_name}{bits};",
            renderer.paint(Role::Type, type_name),
        );
        return;
    }

    let offset = member_byte_offset(&member.layout);
    let size = info_of(member.type_ref).and_then(|info| info.byte_size);
    if !is_union && let Some(offset) = offset {
        if offset > *cursor {
            let pad = offset - *cursor;
            let _ = writeln!(output, "    /* {cursor:#04x} ({pad}) */  /* padding */");
        }
        if let Some(size) = size {
            *cursor = (*cursor).max(offset.saturating_add(size));
        }
    }
    let prefix = format_layout_prefix(offset, size);
    let _ = writeln!(
        output,
        "    {prefix}{} {member_name}{bits};",
        renderer.paint(Role::Type, type_name),
    );
}

fn write_variant_discriminant<'a>(
    output: &mut String,
    discriminant: &microscope::VariantDiscriminant,
    show_layout: bool,
    info_of: &impl Fn(microscope::TypeReference) -> Option<&'a TypeInfo>,
    renderer: Renderer<'_>,
) {
    match discriminant {
        microscope::VariantDiscriminant::Stored(member) => {
            let disc_info = info_of(member.type_ref);
            let disc_type =
                disc_info.map_or_else(|| "<unknown>".to_owned(), |info| info.name.to_string());
            let prefix = if show_layout {
                format_layout_prefix(
                    member_byte_offset(&member.layout),
                    disc_info.and_then(|info| info.byte_size),
                )
            } else {
                String::new()
            };
            let _ = writeln!(
                output,
                "    {prefix}discriminant: {};",
                renderer.paint(Role::Type, disc_type),
            );
        }
        microscope::VariantDiscriminant::TagType(type_ref) => {
            let disc_type = format_member_type_name(*type_ref, info_of);
            let _ = writeln!(
                output,
                "    discriminant: {};",
                renderer.paint(Role::Type, disc_type),
            );
        }
        microscope::VariantDiscriminant::Absent => {}
    }
}

fn format_variant_selection(
    selection: &microscope::VariantSelection,
    has_stored_discriminant: bool,
) -> String {
    match selection {
        microscope::VariantSelection::Default => {
            if has_stored_discriminant {
                "default (niche)".to_owned()
            } else {
                "default".to_owned()
            }
        }
        microscope::VariantSelection::Selectors(selectors) => {
            let values = selectors
                .iter()
                .map(|selector| match selector {
                    microscope::VariantSelector::Value(value) => format_integer_value(*value),
                    microscope::VariantSelector::Range { low, high } => format!(
                        "{}..={}",
                        format_integer_value(*low),
                        format_integer_value(*high)
                    ),
                })
                .collect::<Vec<_>>()
                .join(" | ");
            format!("discriminant = {values}")
        }
    }
}

fn resolve_variant_payload<'a>(
    variant: &'a microscope::Variant,
    info_of: &impl Fn(microscope::TypeReference) -> Option<&'a TypeInfo>,
) -> (&'a str, u64, &'a [microscope::RecordMember]) {
    // Rust emits each DW_TAG_variant with a single member whose type is a
    // DW_TAG_structure_type holding the variant's fields.
    if let [single] = variant.members.as_ref() {
        let vname = variant
            .name
            .as_deref()
            .or(single.name.as_deref())
            .unwrap_or("<anonymous>");
        let base = member_byte_offset(&single.layout).unwrap_or(0);
        if let Some(TypeInfo {
            kind: TypeKind::Record { members, .. },
            ..
        }) = info_of(single.type_ref)
        {
            return (vname, base, members.as_ref());
        }
        return (vname, 0, variant.members.as_ref());
    }
    (
        variant.name.as_deref().unwrap_or("<anonymous>"),
        0,
        variant.members.as_ref(),
    )
}

fn write_variant_entry<'a>(
    output: &mut String,
    variant: &'a microscope::Variant,
    has_stored_discriminant: bool,
    show_layout: bool,
    info_of: &impl Fn(microscope::TypeReference) -> Option<&'a TypeInfo>,
    renderer: Renderer<'_>,
) {
    let selection = format_variant_selection(&variant.selection, has_stored_discriminant);
    let (variant_name, base_offset, fields) = resolve_variant_payload(variant, info_of);

    if fields.is_empty() {
        let _ = writeln!(output, "    variant {variant_name} ({selection});");
        return;
    }

    let ordered: Vec<&microscope::RecordMember> = if show_layout {
        sort_members_by_layout(fields, base_offset, info_of)
    } else {
        fields.iter().collect()
    };

    let _ = writeln!(output, "    variant {variant_name} ({selection}) {{");
    for field in ordered {
        let info = info_of(field.type_ref);
        let type_name = info.map_or_else(|| "<unknown>".to_owned(), |info| info.name.to_string());
        let prefix = if show_layout {
            let offset =
                member_byte_offset(&field.layout).map(|off| base_offset.saturating_add(off));
            format_layout_prefix(offset, info.and_then(|info| info.byte_size))
        } else {
            String::new()
        };
        let _ = writeln!(
            output,
            "        {prefix}{} {};",
            renderer.paint(Role::Type, type_name),
            field.name.as_deref().unwrap_or("<anonymous>"),
        );
    }
    output.push_str("    }\n");
}

#[expect(
    clippy::too_many_arguments,
    reason = "formats a Rust/Ada discriminated variant definition"
)]
fn format_variant_type<'a>(
    name: &str,
    common_members: &[microscope::RecordMember],
    discriminant: &microscope::VariantDiscriminant,
    variants: &'a [microscope::Variant],
    total_size: Option<u64>,
    show_layout: bool,
    info_of: &impl Fn(microscope::TypeReference) -> Option<&'a TypeInfo>,
    renderer: Renderer<'_>,
) -> String {
    let mut output = format!("type = enum {name} {{\n");

    write_variant_discriminant(&mut output, discriminant, show_layout, info_of, renderer);

    if !common_members.is_empty() {
        let ordered: Vec<&microscope::RecordMember> = if show_layout {
            sort_members_by_layout(common_members, 0, info_of)
        } else {
            common_members.iter().collect()
        };
        for member in ordered {
            let info = info_of(member.type_ref);
            let type_name =
                info.map_or_else(|| "<unknown>".to_owned(), |info| info.name.to_string());
            let prefix = if show_layout {
                format_layout_prefix(
                    member_byte_offset(&member.layout),
                    info.and_then(|info| info.byte_size),
                )
            } else {
                String::new()
            };
            let _ = writeln!(
                output,
                "    {prefix}{} {};",
                renderer.paint(Role::Type, type_name),
                member.name.as_deref().unwrap_or("<anonymous>"),
            );
        }
    }

    let has_stored_discriminant =
        matches!(discriminant, microscope::VariantDiscriminant::Stored(_));
    for variant in variants {
        write_variant_entry(
            &mut output,
            variant,
            has_stored_discriminant,
            show_layout,
            info_of,
            renderer,
        );
    }

    output.push('}');
    if show_layout && let Some(total) = total_size {
        let _ = write!(output, "\n/* total size: {total} */");
    }
    output
}

pub fn type_definition(
    type_info: &TypeInfo,
    images: &[std::sync::Arc<ModuleImage>],
    show_layout: bool,
    renderer: Renderer<'_>,
) -> String {
    let info_of = |reference: microscope::TypeReference| {
        images.iter().find_map(|image| image.type_info(reference))
    };

    let name = type_info.qualified_name();
    let mut output = match &type_info.kind {
        TypeKind::Record {
            kind,
            members: fields,
            ..
        } => format_record_members(
            if *kind == microscope::RecordKind::Class {
                "class"
            } else {
                "struct"
            },
            &name,
            false,
            fields,
            type_info.byte_size,
            show_layout,
            &info_of,
            renderer,
        ),
        TypeKind::Union {
            members: fields, ..
        } => format_record_members(
            "union",
            &name,
            true,
            fields,
            type_info.byte_size,
            show_layout,
            &info_of,
            renderer,
        ),
        TypeKind::Variant {
            common_members,
            discriminant,
            variants,
            ..
        } => format_variant_type(
            &name,
            common_members,
            discriminant,
            variants,
            type_info.byte_size,
            show_layout,
            &info_of,
            renderer,
        ),
        TypeKind::Enumeration { enumerators, .. } => {
            let mut text = format!(
                "type = enum {name} {{{}}}",
                enumerators
                    .iter()
                    .map(|enumerator| {
                        let value = format_integer_value(enumerator.value);
                        format!("{} = {value}", enumerator.name)
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            if show_layout && let Some(size) = type_info.byte_size {
                let _ = write!(text, " /* size: {size} */");
            }
            text
        }
        _ => {
            let mut text = format!("type = {}", renderer.paint(Role::Type, &type_info.name));
            if show_layout && let Some(size) = type_info.byte_size {
                let _ = write!(text, " /* size: {size} */");
            }
            text
        }
    };

    if let Some(identity) = type_info.identity.as_deref()
        && !identity.arguments.is_empty()
    {
        let arguments = identity
            .arguments
            .iter()
            .map(|argument| match argument {
                microscope::TypeArgument::Type(reference) => info_of(*reference).map_or_else(
                    || "<unknown>".to_owned(),
                    microscope::TypeInfo::qualified_name,
                ),
                microscope::TypeArgument::Value(IntegerValue::Signed(value)) => value.to_string(),
                microscope::TypeArgument::Value(IntegerValue::Unsigned(value)) => value.to_string(),
                microscope::TypeArgument::Unknown(text) => text.to_string(),
            })
            .map(|argument| renderer.paint(Role::Type, argument).to_string())
            .collect::<Vec<_>>();

        let _ = write!(output, "\narguments: {}", arguments.join(", "));
    }

    output
}
