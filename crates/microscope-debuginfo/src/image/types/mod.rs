//! Flattened DWARF type graph and lazy per-`TypeId` decode cache.
//!
//! Each [`TypeRecord`] stores a tagged `kind` plus polymorphic `parts`,
//! `detail`, and `value` fields indexing into kind-specific side tables
//! (members, bases, variants, enumerators, dimensions, and identities).

use std::sync::{Arc, OnceLock};

use zerocopy::little_endian::{I128, U16, U32, U64, U128};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

use super::functions::{
    FunctionRecord, GenericRecord, LocationRecord, language_code, language_of, valid_language,
};

use super::index::{self, NameEntry};
use super::strings::{StrId, Strings, StringsBuilder};
use super::{Builder, Image, NONE, Record, SharedRecord, Span, TableKind};
use microscope_core::{
    Accessibility, ArgumentOrigin, ArrayBound, ArrayDimension, ArrayExtent, ArrayOrdering,
    BaseClass, BaseClassVirtuality, BaseType, BaseTypeEncoding, EnumerationOrigin, Enumerator,
    GoKind, GoTypeAttributes, IntegerValue, ModuleImageId, NamedTypeRelationship, RecordKind,
    RecordMember, RecordMemberLayout, ReferenceKind, RuntimeDimension, SliceWords, TypeArgument,
    TypeId, TypeIdentity, TypeInfo, TypeKind, TypeModifier, TypeNode, TypeReference, Variant,
    VariantDiscriminant, VariantSelection, VariantSelector, VariantStorageKind,
};

pub enum TypeParts {}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct TypeRecord {
    pub name: U32,

    pub text: U32,

    pub base_name: U32,

    pub identity: U32,

    pub target: U32,

    pub parts: Span<TypeParts>,

    pub bases: Span<BaseRecord>,

    pub variants: Span<VariantRecord>,

    pub discriminant: U32,
    pub byte_size: U64,

    pub value: U64,

    pub bit_size: U64,
    pub flags: U16,
    pub kind: u8,

    pub detail: u8,
}

impl Record for TypeRecord {
    const KIND: TableKind = TableKind::Types;
}

impl TypeRecord {
    fn set(&mut self, flag: u16) {
        self.flags = (self.flags.get() | flag).into();
    }
}

pub mod kinds {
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

pub mod type_flags {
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

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct IntegerRecord {
    pub bits: U128,
    pub signed: u8,
}

impl IntegerRecord {
    const ZERO: Self = Self {
        bits: U128::ZERO,
        signed: 0,
    };

    fn of(value: IntegerValue) -> Self {
        match value {
            IntegerValue::Signed(value) => Self {
                bits: value.cast_unsigned().into(),
                signed: 1,
            },
            IntegerValue::Unsigned(value) => Self {
                bits: value.into(),
                signed: 0,
            },
        }
    }

    const fn get(self) -> IntegerValue {
        if self.signed == 0 {
            IntegerValue::Unsigned(self.bits.get())
        } else {
            IntegerValue::Signed(self.bits.get().cast_signed())
        }
    }
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct MemberRecord {
    pub name: U32,
    pub ty: U32,

    pub offset: U64,
    pub bit_size: U64,
    pub declaration: LocationRecord,
    pub layout: u8,
    pub accessibility: u8,
    pub flags: u8,
}

impl Record for MemberRecord {
    const KIND: TableKind = TableKind::TypeMembers;
}

pub mod member_flags {
    pub const ARTIFICIAL: u8 = 1 << 0;

    pub const EMBEDDED: u8 = 1 << 1;

    pub const ALL: u8 = ARTIFICIAL | EMBEDDED;
}

const BYTE_OFFSET: u8 = 0;
const BIT_RANGE: u8 = 1;
const RUNTIME: u8 = 2;

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct BaseRecord {
    pub ty: U32,
    pub offset: U64,
    pub bit_size: U64,
    pub layout: u8,
    pub accessibility: u8,
    pub virtual_base: u8,
}

impl Record for BaseRecord {
    const KIND: TableKind = TableKind::TypeBases;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct VariantRecord {
    pub name: U32,
    pub selectors: Span<SelectorRecord>,
    pub members: Span<MemberRecord>,

    pub default: u8,
}

impl Record for VariantRecord {
    const KIND: TableKind = TableKind::TypeVariants;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct SelectorRecord {
    pub low: IntegerRecord,

    pub high: IntegerRecord,
    pub range: u8,
}

impl Record for SelectorRecord {
    const KIND: TableKind = TableKind::TypeSelectors;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct EnumeratorRecord {
    pub name: U32,
    pub value: IntegerRecord,
}

impl Record for EnumeratorRecord {
    const KIND: TableKind = TableKind::TypeEnumerators;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct DimensionRecord {
    pub lower_bound: I128,
    pub count: U64,
}

impl Record for DimensionRecord {
    const KIND: TableKind = TableKind::TypeDimensions;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct BoundRecord {
    pub value: I128,

    pub kind: u8,

    pub byte_size: u8,
    pub signed: u8,
}

pub mod bound_kinds {
    pub const NONE: u8 = 0;

    pub const CONSTANT: u8 = 1;

    pub const COMPUTED: u8 = 2;

    pub const STORED: u8 = 3;

    pub const VARIABLE: u8 = 4;
}

pub mod ends {
    pub const UPPER: u8 = 0;

    pub const COUNT: u8 = 1;

    pub const UNKNOWN: u8 = 2;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct RuntimeDimensionRecord {
    pub lower: BoundRecord,
    pub extent: BoundRecord,

    pub stride: BoundRecord,

    pub ends: u8,
}

impl Record for RuntimeDimensionRecord {
    const KIND: TableKind = TableKind::RuntimeDimensions;
}

impl BoundRecord {
    const ABSENT: Self = Self {
        value: I128::ZERO,
        kind: bound_kinds::NONE,
        byte_size: 0,
        signed: 0,
    };

    fn of(bound: ArrayBound) -> Self {
        let sized = |kind, byte_size, signed: bool| Self {
            value: I128::ZERO,
            kind,
            byte_size,
            signed: u8::from(signed),
        };

        match bound {
            ArrayBound::Constant(value) => Self {
                value: value.into(),
                kind: bound_kinds::CONSTANT,
                byte_size: 0,
                signed: 0,
            },
            ArrayBound::Computed { byte_size, signed } => {
                sized(bound_kinds::COMPUTED, byte_size, signed)
            }
            ArrayBound::Stored { byte_size, signed } => {
                sized(bound_kinds::STORED, byte_size, signed)
            }
            ArrayBound::Variable { debug_info_offset } => Self {
                value: i128::from(debug_info_offset).into(),
                kind: bound_kinds::VARIABLE,
                byte_size: 0,
                signed: 0,
            },
        }
    }

    fn bound(self) -> Option<ArrayBound> {
        let value = self.value.get();
        let sized = (1..=16).contains(&self.byte_size) && self.signed <= 1;
        let plain = self.byte_size == 0 && self.signed == 0;
        match self.kind {
            bound_kinds::CONSTANT if plain => Some(ArrayBound::Constant(value)),
            bound_kinds::COMPUTED if sized && value == 0 => Some(ArrayBound::Computed {
                byte_size: self.byte_size,
                signed: self.signed == 1,
            }),
            bound_kinds::STORED if sized && value == 0 => Some(ArrayBound::Stored {
                byte_size: self.byte_size,
                signed: self.signed == 1,
            }),
            bound_kinds::VARIABLE if plain => Some(ArrayBound::Variable {
                debug_info_offset: u64::try_from(value).ok()?,
            }),
            _ => None,
        }
    }

    fn absent(self) -> bool {
        self == Self::ABSENT
    }
}

impl RuntimeDimensionRecord {
    fn of(dimension: &RuntimeDimension) -> Self {
        let (ends, extent) = match dimension.extent {
            ArrayExtent::Upper(bound) => (ends::UPPER, BoundRecord::of(bound)),
            ArrayExtent::Count(bound) => (ends::COUNT, BoundRecord::of(bound)),
            ArrayExtent::Unknown => (ends::UNKNOWN, BoundRecord::ABSENT),
        };

        Self {
            lower: BoundRecord::of(dimension.lower_bound),
            extent,
            stride: dimension
                .byte_stride
                .map_or(BoundRecord::ABSENT, BoundRecord::of),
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

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct Item {
    pub value: U32,
}

impl SharedRecord for Item {
    const NAME: &'static str = "Item";
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct IdentityRecord {
    pub path: Span<Item>,
    pub inline: Span<Item>,
    pub base: U32,
    pub arguments: Span<ArgumentRecord>,

    pub pack: U32,
    pub runtime_type: U64,
    pub other_language: U16,
    pub language: u8,
    pub origin: u8,

    pub go_kind: u8,
    pub flags: u8,
}

impl Record for IdentityRecord {
    const KIND: TableKind = TableKind::TypeIdentities;
}

pub mod identity_flags {
    pub const GO: u8 = 1 << 0;

    pub const RUNTIME_TYPE: u8 = 1 << 1;

    pub const ALL: u8 = GO | RUNTIME_TYPE;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct ArgumentRecord {
    pub value: IntegerRecord,

    pub reference: U32,
    pub kind: u8,
}

impl Record for ArgumentRecord {
    const KIND: TableKind = TableKind::TypeArguments;
}

const TYPE_ARGUMENT: u8 = 0;
const VALUE_ARGUMENT: u8 = 1;
const UNKNOWN_ARGUMENT: u8 = 2;

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct RuntimeTypeRecord {
    pub offset: U64,
    pub ty: U32,
}

impl Record for RuntimeTypeRecord {
    const KIND: TableKind = TableKind::GoRuntimeTypes;
}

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
pub(in crate::image) use view::validate;
pub use view::{TypeTable, TypeView};
