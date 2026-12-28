//! DWARF type attribute decoding, tag classification, and modifier formatting.

use super::{
    AggregateMemberPath, Arc, BaseTypeEncoding, ByteSize, NamedTypeRelationship, Reader,
    SourceLanguage, SourceLocation, TypeEntry, TypeInfo, TypeKind, TypeModifier, TypeReference,
    UnsignedConstant, VariantDiscriminant, byte_size_attribute, unsigned_constant,
};

pub(super) const DW_AT_GO_DICT_INDEX: gimli::DwAt = gimli::DwAt(0x2906);

pub(super) type Built = std::result::Result<TypeEntry, Arc<str>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TargetRequirement {
    Required,
    Optional,
}

pub(super) fn malformed(error: impl std::fmt::Display) -> Arc<str> {
    error.to_string().into()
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

pub(super) fn named_type_relationship(
    tag: gimli::DwTag,
    language: SourceLanguage,
) -> NamedTypeRelationship {
    if tag == gimli::DW_TAG_template_alias {
        return NamedTypeRelationship::Synonym;
    }

    match language {
        SourceLanguage::C | SourceLanguage::Cpp | SourceLanguage::Nim | SourceLanguage::Rust => {
            NamedTypeRelationship::Synonym
        }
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
