//! Flattened DWARF type graph and lazy per-`TypeId` decode cache.
//!
//! Each [`TypeEntry`] stores a tagged `kind` plus polymorphic `parts`,
//! `detail`, and `value` fields indexing into kind-specific flat pools
//! (members, bases, variants, enumerators, dimensions, and identities).

use std::sync::{Arc, OnceLock};

use super::functions::{FunctionRecord, GenericRecord, language_code, language_of, valid_language};
use super::index;
use super::strings::{StrId, Strings, StringsBuilder};
use super::{Builder, Image, NONE, TableKind};
use microscope_core::{
    Accessibility, ArgumentOrigin, ArrayBound, ArrayDimension, ArrayExtent, ArrayOrdering,
    BaseClass, BaseClassVirtuality, BaseType, BaseTypeEncoding, ColumnNumber, EnumerationOrigin,
    Enumerator, GoKind, GoTypeAttributes, IntegerValue, LineNumber, ModuleImageId,
    NamedTypeRelationship, RecordKind, RecordMember, RecordMemberLayout, ReferenceKind,
    RuntimeDimension, SliceWords, SourceFileId, SourceLocation, TypeArgument, TypeId, TypeIdentity,
    TypeInfo, TypeKind, TypeModifier, TypeNode, TypeReference, Variant, VariantDiscriminant,
    VariantSelection, VariantSelector, VariantStorageKind,
};

#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct TypesBlob {
    pub types: Vec<TypeEntry>,
    pub members: Vec<MemberEntry>,
    pub bases: Vec<BaseEntry>,
    pub variants: Vec<VariantEntry>,
    pub selectors: Vec<SelectorEntry>,
    pub enumerators: Vec<EnumeratorEntry>,
    pub dimensions: Vec<DimensionEntry>,
    pub runtime_dimensions: Vec<RuntimeDimensionEntry>,
    pub parameters: Vec<u32>,
    pub identities: Vec<IdentityEntry>,
    pub identity_strings: Vec<u32>,
    pub arguments: Vec<ArgumentEntry>,
    pub names: Vec<NameIndexEntry>,
    pub base_names: Vec<NameIndexEntry>,
    pub classes: Vec<u32>,
    pub enumerator_names: Vec<NameIndexEntry>,
    pub runtime_types: Vec<(u64, u32)>,
}

impl TypesBlob {
    const fn estimated_bytes(&self) -> usize {
        self.types.len() * size_of::<ArchivedTypeEntry>()
            + self.members.len() * size_of::<ArchivedMemberEntry>()
            + self.bases.len() * size_of::<ArchivedBaseEntry>()
            + self.variants.len() * size_of::<ArchivedVariantEntry>()
            + self.selectors.len() * size_of::<ArchivedSelectorEntry>()
            + self.enumerators.len() * size_of::<ArchivedEnumeratorEntry>()
            + self.dimensions.len() * size_of::<ArchivedDimensionEntry>()
            + self.runtime_dimensions.len() * size_of::<ArchivedRuntimeDimensionEntry>()
            + self.parameters.len() * size_of::<rkyv::rend::u32_le>()
            + self.identities.len() * size_of::<ArchivedIdentityEntry>()
            + self.identity_strings.len() * size_of::<rkyv::rend::u32_le>()
            + self.arguments.len() * size_of::<ArchivedArgumentEntry>()
            + self.names.len() * size_of::<ArchivedNameIndexEntry>()
            + self.base_names.len() * size_of::<ArchivedNameIndexEntry>()
            + self.classes.len() * size_of::<rkyv::rend::u32_le>()
            + self.enumerator_names.len() * size_of::<ArchivedNameIndexEntry>()
            + self.runtime_types.len() * size_of::<rkyv::Archived<(u64, u32)>>()
            + size_of::<ArchivedTypesBlob>()
            + 512
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct NameIndexEntry {
    pub hash: u32,
    pub name: u32,
    pub value: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct TypeEntry {
    pub byte_size: u64,
    pub value: u64,
    pub bit_size: u64,
    pub name: u32,
    pub text: u32,
    pub base_name: u32,
    pub identity: u32,
    pub target: u32,
    pub parts_first: u32,
    pub parts_count: u32,
    pub bases_first: u32,
    pub bases_count: u32,
    pub variants_first: u32,
    pub variants_count: u32,
    pub discriminant: u32,
    pub flags: u16,
    pub kind: u8,
    pub detail: u8,
}

impl TypeEntry {
    const fn set(&mut self, flag: u16) {
        self.flags |= flag;
    }
}

pub(in crate::image) mod kinds {
    pub const MALFORMED: u8 = 0;
    pub const BASE: u8 = 1;
    pub const ENUMERATION: u8 = 2;
    pub const POINTER: u8 = 3;
    pub const REFERENCE: u8 = 4;
    pub const ARRAY: u8 = 5;
    pub const SLICE: u8 = 6;
    pub const RECORD: u8 = 7;
    pub const UNION: u8 = 8;
    pub const VARIANT: u8 = 9;
    pub const MODIFIED: u8 = 10;
    pub const NAMED: u8 = 11;
    pub const UNSPECIFIED: u8 = 12;
    pub const FUNCTION: u8 = 13;
    pub const SIGNATURE: u8 = 14;
    pub const OPAQUE: u8 = 15;
    pub const RUNTIME_ARRAY: u8 = 16;
}

mod type_flags {
    pub const SIZED: u16 = 1 << 0;
    pub const BIT_SIZED: u16 = 1 << 1;
    pub const INCOMPLETE: u16 = 1 << 2;
    pub const SCOPED: u16 = 1 << 3;
    pub const NAMED_CONSTANTS: u16 = 1 << 4;
    pub const TEXT: u16 = 1 << 6;
    pub const VARIADIC: u16 = 1 << 7;
    pub const PROTOTYPED: u16 = 1 << 8;
    pub const STORED: u16 = 1 << 9;
    pub const TAG_TYPE: u16 = 1 << 10;
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "intentionally splitting a 128-bit value into low and high 64-bit halves"
)]
const fn split_u128(value: u128) -> (u64, u64) {
    (value as u64, (value >> 64) as u64)
}

const fn join_u128(low: u64, high: u64) -> u128 {
    (low as u128) | ((high as u128) << 64)
}

const fn encode_integer(value: IntegerValue) -> (u64, u64, bool) {
    match value {
        IntegerValue::Signed(value) => {
            let (low, high) = split_u128(value.cast_unsigned());
            (low, high, true)
        }
        IntegerValue::Unsigned(value) => {
            let (low, high) = split_u128(value);
            (low, high, false)
        }
    }
}

const fn decode_integer(low: u64, high: u64, signed: bool) -> IntegerValue {
    let bits = join_u128(low, high);
    if signed {
        IntegerValue::Signed(bits.cast_signed())
    } else {
        IntegerValue::Unsigned(bits)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct MemberEntry {
    pub offset: u64,
    pub bit_size: u64,
    pub decl_line: u64,
    pub decl_column: u64,
    pub name: u32,
    pub ty: u32,
    pub decl_file: u32,
    pub layout: u8,
    pub accessibility: u8,
    pub flags: u8,
}

mod member_flags {
    pub const ARTIFICIAL: u8 = 1 << 0;
    pub const EMBEDDED: u8 = 1 << 1;
    pub const ALL: u8 = ARTIFICIAL | EMBEDDED;
}

const BYTE_OFFSET: u8 = 0;
const BIT_RANGE: u8 = 1;
const RUNTIME: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct BaseEntry {
    pub offset: u64,
    pub bit_size: u64,
    pub ty: u32,
    pub layout: u8,
    pub accessibility: u8,
    pub virtual_base: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct VariantEntry {
    pub name: u32,
    pub selectors_first: u32,
    pub selectors_count: u32,
    pub members_first: u32,
    pub members_count: u32,
    pub default: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct SelectorEntry {
    pub low_lo: u64,
    pub low_hi: u64,
    pub high_lo: u64,
    pub high_hi: u64,
    pub low_signed: bool,
    pub high_signed: bool,
    pub range: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct EnumeratorEntry {
    pub value_lo: u64,
    pub value_hi: u64,
    pub name: u32,
    pub signed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct DimensionEntry {
    pub lower_lo: u64,
    pub lower_hi: u64,
    pub count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct BoundEntry {
    pub value_lo: u64,
    pub value_hi: u64,
    pub kind: u8,
    pub byte_size: u8,
    pub signed: u8,
}

mod bound_kinds {
    pub const NONE: u8 = 0;
    pub const CONSTANT: u8 = 1;
    pub const COMPUTED: u8 = 2;
    pub const STORED: u8 = 3;
    pub const VARIABLE: u8 = 4;
}

mod ends {
    pub const UPPER: u8 = 0;
    pub const COUNT: u8 = 1;
    pub const UNKNOWN: u8 = 2;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct RuntimeDimensionEntry {
    pub lower: BoundEntry,
    pub extent: BoundEntry,
    pub stride: BoundEntry,
    pub ends: u8,
}

impl BoundEntry {
    const ABSENT: Self = Self {
        value_lo: 0,
        value_hi: 0,
        kind: bound_kinds::NONE,
        byte_size: 0,
        signed: 0,
    };

    fn of(bound: ArrayBound) -> Self {
        let sized = |kind, byte_size, signed: bool| Self {
            value_lo: 0,
            value_hi: 0,
            kind,
            byte_size,
            signed: u8::from(signed),
        };

        match bound {
            ArrayBound::Constant(value) => {
                let (value_lo, value_hi) = split_u128(value.cast_unsigned());
                Self {
                    value_lo,
                    value_hi,
                    kind: bound_kinds::CONSTANT,
                    byte_size: 0,
                    signed: 0,
                }
            }
            ArrayBound::Computed { byte_size, signed } => {
                sized(bound_kinds::COMPUTED, byte_size, signed)
            }
            ArrayBound::Stored { byte_size, signed } => {
                sized(bound_kinds::STORED, byte_size, signed)
            }
            ArrayBound::Variable { debug_info_offset } => {
                let (value_lo, value_hi) = split_u128(u128::from(debug_info_offset));
                Self {
                    value_lo,
                    value_hi,
                    kind: bound_kinds::VARIABLE,
                    byte_size: 0,
                    signed: 0,
                }
            }
        }
    }

    fn bound(self) -> Option<ArrayBound> {
        decode_bound(
            self.value_lo,
            self.value_hi,
            self.kind,
            self.byte_size,
            self.signed,
        )
    }

    const fn absent(self) -> bool {
        self.value_lo == 0
            && self.value_hi == 0
            && self.kind == bound_kinds::NONE
            && self.byte_size == 0
            && self.signed == 0
    }
}

fn decode_bound(
    value_lo: u64,
    value_hi: u64,
    kind: u8,
    byte_size: u8,
    signed: u8,
) -> Option<ArrayBound> {
    let value = join_u128(value_lo, value_hi).cast_signed();
    let sized = (1..=16).contains(&byte_size) && signed <= 1;
    let plain = byte_size == 0 && signed == 0;
    match kind {
        bound_kinds::CONSTANT if plain => Some(ArrayBound::Constant(value)),
        bound_kinds::COMPUTED if sized && value == 0 => Some(ArrayBound::Computed {
            byte_size,
            signed: signed == 1,
        }),
        bound_kinds::STORED if sized && value == 0 => Some(ArrayBound::Stored {
            byte_size,
            signed: signed == 1,
        }),
        bound_kinds::VARIABLE if plain => Some(ArrayBound::Variable {
            debug_info_offset: u64::try_from(value).ok()?,
        }),
        _ => None,
    }
}

impl RuntimeDimensionEntry {
    fn of(dimension: &RuntimeDimension) -> Self {
        let (ends, extent) = match dimension.extent {
            ArrayExtent::Upper(bound) => (ends::UPPER, BoundEntry::of(bound)),
            ArrayExtent::Count(bound) => (ends::COUNT, BoundEntry::of(bound)),
            ArrayExtent::Unknown => (ends::UNKNOWN, BoundEntry::ABSENT),
        };

        Self {
            lower: BoundEntry::of(dimension.lower_bound),
            extent,
            stride: dimension
                .byte_stride
                .map_or(BoundEntry::ABSENT, BoundEntry::of),
            ends,
        }
    }

    fn dimension(self) -> Option<RuntimeDimension> {
        let extent = match self.ends {
            ends::UPPER => ArrayExtent::Upper(self.extent.bound()?),
            ends::COUNT => ArrayExtent::Count(self.extent.bound()?),
            ends::UNKNOWN if self.extent.absent() => ArrayExtent::Unknown,
            _ => return None,
        };

        let byte_stride = if self.stride.absent() {
            None
        } else {
            Some(self.stride.bound()?)
        };

        Some(RuntimeDimension {
            lower_bound: self.lower.bound()?,
            extent,
            byte_stride,
        })
    }
}

impl ArchivedBoundEntry {
    const fn absent(&self) -> bool {
        self.value_lo.to_native() == 0
            && self.value_hi.to_native() == 0
            && self.kind == bound_kinds::NONE
            && self.byte_size == 0
            && self.signed == 0
    }

    fn bound(&self) -> Option<ArrayBound> {
        decode_bound(
            self.value_lo.to_native(),
            self.value_hi.to_native(),
            self.kind,
            self.byte_size,
            self.signed,
        )
    }
}

impl ArchivedRuntimeDimensionEntry {
    fn valid(&self) -> bool {
        let extent_ok = match self.ends {
            ends::UPPER | ends::COUNT => self.extent.bound().is_some(),
            ends::UNKNOWN => self.extent.absent(),
            _ => false,
        };
        let stride_ok = self.stride.absent() || self.stride.bound().is_some();
        self.lower.bound().is_some() && extent_ok && stride_ok
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct IdentityEntry {
    pub runtime_type: u64,
    pub path_first: u32,
    pub path_count: u32,
    pub inline_first: u32,
    pub inline_count: u32,
    pub base: u32,
    pub arguments_first: u32,
    pub arguments_count: u32,
    pub pack: u32,
    pub other_language: u16,
    pub language: u8,
    pub origin: u8,
    pub go_kind: u8,
    pub flags: u8,
}

mod identity_flags {
    pub const GO: u8 = 1 << 0;
    pub const RUNTIME_TYPE: u8 = 1 << 1;
    pub const ALL: u8 = GO | RUNTIME_TYPE;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct ArgumentEntry {
    pub value_lo: u64,
    pub value_hi: u64,
    pub reference: u32,
    pub value_signed: bool,
    pub kind: u8,
}

const TYPE_ARGUMENT: u8 = 0;
const VALUE_ARGUMENT: u8 = 1;
const UNKNOWN_ARGUMENT: u8 = 2;

const ENCODINGS: [BaseTypeEncoding; 7] = [
    BaseTypeEncoding::Boolean,
    BaseTypeEncoding::Signed,
    BaseTypeEncoding::SignedCharacter,
    BaseTypeEncoding::Unsigned,
    BaseTypeEncoding::UnsignedCharacter,
    BaseTypeEncoding::Floating,
    BaseTypeEncoding::ComplexFloating,
];
const MODIFIERS: [TypeModifier; 7] = [
    TypeModifier::Const,
    TypeModifier::Volatile,
    TypeModifier::Restrict,
    TypeModifier::Atomic,
    TypeModifier::Immutable,
    TypeModifier::Packed,
    TypeModifier::Shared,
];
const RELATIONSHIPS: [NamedTypeRelationship; 4] = [
    NamedTypeRelationship::Synonym,
    NamedTypeRelationship::Distinct,
    NamedTypeRelationship::Encoding,
    NamedTypeRelationship::Unspecified,
];
const REFERENCES: [ReferenceKind; 2] = [ReferenceKind::Lvalue, ReferenceKind::Rvalue];
const RECORDS: [RecordKind; 2] = [RecordKind::Struct, RecordKind::Class];
const ORDERINGS: [ArrayOrdering; 2] = [ArrayOrdering::RowMajor, ArrayOrdering::ColumnMajor];
const STORAGE: [VariantStorageKind; 3] = [
    VariantStorageKind::Struct,
    VariantStorageKind::Class,
    VariantStorageKind::Union,
];
const ACCESSIBILITY: [Accessibility; 3] = [
    Accessibility::Public,
    Accessibility::Protected,
    Accessibility::Private,
];

#[expect(
    clippy::indexing_slicing,
    reason = "type validation checks every code against the table it indexes"
)]
fn decoded<T: Copy>(table: &[T], code: u8) -> T {
    debug_assert!(
        usize::from(code) < table.len(),
        "code {code} is outside a table of {}",
        table.len()
    );
    table[usize::from(code)]
}

const ORIGINS: [ArgumentOrigin; 3] = [
    ArgumentOrigin::Dwarf,
    ArgumentOrigin::ParsedName,
    ArgumentOrigin::None,
];

fn code<T: PartialEq>(known: &[T], value: &T) -> Result<u8, TooMany> {
    super::functions::code_of(known, value).ok_or(TooMany)
}

#[derive(Debug)]
pub struct Types<'a> {
    pub nodes: &'a [TypeNode],

    pub classes: &'a [u32],
}

mod encode;
mod view;

pub use encode::{TooMany, add_to};
use encode::{slice_words_of, valid_slice_words};
pub use view::{TypeTable, TypeView};
pub(in crate::image) use view::{count, validate};
