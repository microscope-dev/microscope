use std::sync::Arc;

use super::{
    Architecture, ModuleImageId, PointerWidth, SourceLocation, TargetDescription, TargetOs, TypeId,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BaseTypeEncoding {
    Boolean,
    Signed,
    SignedCharacter,
    Unsigned,
    UnsignedCharacter,
    Floating,

    ComplexFloating,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatLayout {
    Binary16,
    BFloat16,
    Binary32,
    Binary64,
    X87Extended,
    Binary128,
}

impl BaseType {
    #[must_use]
    pub fn float_layout(&self, target: TargetDescription) -> Option<FloatLayout> {
        if self.encoding != BaseTypeEncoding::Floating {
            return None;
        }

        let name = self.base_name.as_ref();
        Some(match (self.byte_size, name) {
            (2, "_Float16" | "__fp16" | "f16") => FloatLayout::Binary16,
            (2, "__bf16") => FloatLayout::BFloat16,
            (4, _) => FloatLayout::Binary32,
            (8, _) => FloatLayout::Binary64,
            (10 | 12, "long double" | "__float80" | "_Float64x" | "f80" | "c_longdouble")
                if target.architecture == Architecture::X86_64 =>
            {
                FloatLayout::X87Extended
            }
            (16, "__float80" | "_Float64x" | "f80") => FloatLayout::X87Extended,
            (16, "long double" | "c_longdouble") => match target.architecture {
                Architecture::X86_64 => FloatLayout::X87Extended,
                Architecture::Aarch64 => FloatLayout::Binary128,
            },
            (16, "_Float128" | "__float128" | "f128") => FloatLayout::Binary128,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BaseType {
    pub name: Arc<str>,

    pub base_name: Arc<str>,

    pub encoding: BaseTypeEncoding,

    pub byte_size: u64,

    pub bit_size: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IntegerValue {
    Signed(i128),
    Unsigned(u128),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EnumerationOrigin {
    Language,

    NamedConstants,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Enumerator {
    pub name: Arc<str>,

    pub value: IntegerValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TypeReference {
    pub image: ModuleImageId,

    pub id: TypeId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TypeModifier {
    Const,

    Volatile,

    Restrict,

    Atomic,

    Immutable,

    Packed,

    Shared,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NamedTypeRelationship {
    Synonym,

    Distinct,

    Encoding,

    Unspecified,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReferenceKind {
    Lvalue,
    Rvalue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordKind {
    Struct,
    Class,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VariantStorageKind {
    Struct,
    Class,
    Union,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Accessibility {
    Public,
    Protected,
    Private,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RecordMemberLayout {
    ByteOffset(u64),

    BitRange {
        bit_offset: u64,

        /// The field width in bits.
        bit_size: u64,
    },

    Runtime,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RecordMember {
    pub name: Option<Arc<str>>,
    pub type_ref: TypeReference,

    pub layout: RecordMemberLayout,

    pub accessibility: Accessibility,

    pub artificial: bool,

    pub embedded: bool,

    pub declaration: Option<SourceLocation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BaseClassVirtuality {
    None,
    Virtual,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct BaseClass {
    pub type_ref: TypeReference,

    pub layout: RecordMemberLayout,

    pub accessibility: Accessibility,

    pub virtuality: BaseClassVirtuality,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum VariantSelector {
    Value(IntegerValue),

    Range {
        low: IntegerValue,

        high: IntegerValue,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum VariantSelection {
    Default,

    Selectors(Arc<[VariantSelector]>),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum VariantDiscriminant {
    Stored(RecordMember),

    TagType(TypeReference),

    Absent,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Variant {
    pub name: Option<Arc<str>>,

    pub selection: VariantSelection,

    pub members: Arc<[RecordMember]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TypeKind {
    Base(BaseType),

    Enumeration {
        representation: BaseType,

        underlying: Option<TypeReference>,

        enumerators: Arc<[Enumerator]>,

        origin: EnumerationOrigin,

        scoped: bool,
    },

    Pointer {
        target: Option<TypeReference>,

        address_class: u64,
    },

    Reference {
        kind: ReferenceKind,
        target: TypeReference,

        address_class: u64,
    },

    Array {
        element: TypeReference,

        dimensions: Arc<[ArrayDimension]>,

        ordering: ArrayOrdering,
    },

    RuntimeArray {
        element: TypeReference,

        dimensions: Arc<[RuntimeDimension]>,

        ordering: ArrayOrdering,
    },

    Slice {
        element: TypeReference,

        words: SliceWords,

        text: bool,
    },

    Record {
        kind: RecordKind,

        members: Arc<[RecordMember]>,

        bases: Arc<[BaseClass]>,

        incomplete: bool,
    },

    Union {
        members: Arc<[RecordMember]>,

        incomplete: bool,
    },

    Variant {
        storage: VariantStorageKind,

        common_members: Arc<[RecordMember]>,

        bases: Arc<[BaseClass]>,

        discriminant: Box<VariantDiscriminant>,

        variants: Arc<[Variant]>,

        incomplete: bool,
    },

    Modified {
        modifier: TypeModifier,
        target: TypeReference,
    },

    Named {
        target: Option<TypeReference>,

        relationship: NamedTypeRelationship,
    },

    Unspecified,

    Function,

    Signature {
        returns: Option<TypeReference>,

        parameters: Arc<[TypeReference]>,

        variadic: bool,

        prototyped: bool,
    },

    Opaque {
        description: Arc<str>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SliceWords {
    pub data: u8,

    pub length: u8,

    pub capacity: Option<u8>,
}

impl SliceWords {
    pub const POINTER_LENGTH: Self = Self {
        data: 0,
        length: 1,
        capacity: None,
    };

    pub const LENGTH_POINTER: Self = Self {
        data: 1,
        length: 0,
        capacity: None,
    };

    pub const POINTER_LENGTH_CAPACITY: Self = Self {
        data: 0,
        length: 1,
        capacity: Some(2),
    };

    #[must_use]
    pub fn span(self) -> u64 {
        u64::from(self.data.max(self.length).max(self.capacity.unwrap_or(0))) + 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArrayOrdering {
    RowMajor,

    ColumnMajor,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ArrayDimension {
    pub lower_bound: i128,

    pub count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RuntimeDimension {
    pub lower_bound: ArrayBound,

    pub extent: ArrayExtent,

    pub byte_stride: Option<ArrayBound>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArrayExtent {
    Upper(ArrayBound),

    Count(ArrayBound),

    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArrayBound {
    Constant(i128),

    Computed { byte_size: u8, signed: bool },

    Stored { byte_size: u8, signed: bool },

    Variable { debug_info_offset: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TypeInfo {
    pub reference: TypeReference,

    pub name: Arc<str>,

    pub byte_size: Option<u64>,

    pub kind: TypeKind,

    pub identity: Option<Arc<TypeIdentity>>,
}

impl TypeInfo {
    #[must_use]
    pub fn qualified_name(&self) -> String {
        let Some(identity) = self.identity.as_deref() else {
            return self.name.to_string();
        };

        let spells_path = identity.path.first().is_none_or(|first| {
            self.name
                .strip_prefix(first.as_ref())
                .is_some_and(|rest| rest.starts_with("::"))
        });
        if spells_path
            || !matches!(
                identity.language,
                SourceLanguage::C | SourceLanguage::Cpp | SourceLanguage::Rust
            )
        {
            return self.name.to_string();
        }

        let mut name = String::new();

        for segment in identity.path.iter() {
            name.push_str(segment);
            name.push_str("::");
        }

        name.push_str(&self.name);
        name
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SourceLanguage {
    C,

    Cpp,
    Rust,
    Go,

    Zig,

    Odin,

    Fortran,

    D,

    Nim,

    Ada,

    Python,

    JavaScript,

    TypeScript,

    Other(u16),

    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TypeIdentity {
    pub language: SourceLanguage,

    pub path: Arc<[Arc<str>]>,

    pub inline_namespaces: Arc<[Arc<str>]>,

    pub base: Arc<str>,

    pub arguments: Arc<[TypeArgument]>,

    pub pack: Option<usize>,

    pub origin: ArgumentOrigin,

    pub go: Option<GoTypeAttributes>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TypeArgument {
    Type(TypeReference),

    Value(IntegerValue),

    Unknown(Arc<str>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ArgumentOrigin {
    Dwarf,

    ParsedName,

    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GoTypeAttributes {
    pub kind: GoKind,

    pub runtime_type: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GoKind {
    Bool,
    Int,
    Int8,
    Int16,
    Int32,
    Int64,
    Uint,
    Uint8,
    Uint16,
    Uint32,
    Uint64,
    Uintptr,
    Float32,
    Float64,
    Complex64,
    Complex128,
    Array,
    Chan,
    Func,
    Interface,
    Map,
    Pointer,
    Slice,
    String,
    Struct,
    UnsafePointer,

    Other(u8),
}

impl GoKind {
    #[must_use]
    pub const fn from_abi(value: u8) -> Self {
        match value {
            1 => Self::Bool,
            2 => Self::Int,
            3 => Self::Int8,
            4 => Self::Int16,
            5 => Self::Int32,
            6 => Self::Int64,
            7 => Self::Uint,
            8 => Self::Uint8,
            9 => Self::Uint16,
            10 => Self::Uint32,
            11 => Self::Uint64,
            12 => Self::Uintptr,
            13 => Self::Float32,
            14 => Self::Float64,
            15 => Self::Complex64,
            16 => Self::Complex128,
            17 => Self::Array,
            18 => Self::Chan,
            19 => Self::Func,
            20 => Self::Interface,
            21 => Self::Map,
            22 => Self::Pointer,
            23 => Self::Slice,
            24 => Self::String,
            25 => Self::Struct,
            26 => Self::UnsafePointer,
            other => Self::Other(other),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TypeNode {
    Resolved(TypeInfo),

    Malformed {
        reference: TypeReference,

        description: Arc<str>,
    },
}

impl TypeNode {
    #[must_use]
    pub const fn reference(&self) -> TypeReference {
        match self {
            Self::Resolved(info) => info.reference,
            Self::Malformed { reference, .. } => *reference,
        }
    }
}

#[must_use]
pub fn c_base_type(target: TargetDescription, ty: CBaseType) -> Option<BaseType> {
    use BaseTypeEncoding as E;
    if target.pointer_width != PointerWidth::Bits64 {
        return None;
    }

    let (char_encoding, long_bytes, long_double_bytes) = match (target.architecture, target.os) {
        (Architecture::X86_64, TargetOs::Linux | TargetOs::Macos) => (E::SignedCharacter, 8, 16),
        (Architecture::Aarch64, TargetOs::Macos) => (E::SignedCharacter, 8, 8),
        (Architecture::Aarch64, TargetOs::Linux) => (E::UnsignedCharacter, 8, 16),
    };

    let (encoding, byte_size) = match ty {
        CBaseType::Char => (char_encoding, 1),
        CBaseType::SignedChar => (E::SignedCharacter, 1),
        CBaseType::UnsignedChar => (E::UnsignedCharacter, 1),
        CBaseType::Short => (E::Signed, 2),
        CBaseType::UnsignedShort => (E::Unsigned, 2),
        CBaseType::Int => (E::Signed, 4),
        CBaseType::UnsignedInt => (E::Unsigned, 4),
        CBaseType::Long => (E::Signed, long_bytes),
        CBaseType::UnsignedLong => (E::Unsigned, long_bytes),
        CBaseType::LongLong => (E::Signed, 8),
        CBaseType::UnsignedLongLong => (E::Unsigned, 8),
        CBaseType::Float => (E::Floating, 4),
        CBaseType::Double => (E::Floating, 8),
        CBaseType::LongDouble => (E::Floating, long_double_bytes),
    };

    let name: Arc<str> = ty.name().into();

    Some(BaseType {
        name: Arc::clone(&name),
        base_name: name,
        encoding,
        byte_size,
        bit_size: None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CBaseType {
    Char,
    SignedChar,
    UnsignedChar,
    Short,
    UnsignedShort,
    Int,
    UnsignedInt,
    Long,
    UnsignedLong,
    LongLong,
    UnsignedLongLong,
    Float,
    Double,
    LongDouble,
}

impl CBaseType {
    pub const ALL: [Self; 14] = [
        Self::Char,
        Self::SignedChar,
        Self::UnsignedChar,
        Self::Short,
        Self::UnsignedShort,
        Self::Int,
        Self::UnsignedInt,
        Self::Long,
        Self::UnsignedLong,
        Self::LongLong,
        Self::UnsignedLongLong,
        Self::Float,
        Self::Double,
        Self::LongDouble,
    ];

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Char => "char",
            Self::SignedChar => "signed char",
            Self::UnsignedChar => "unsigned char",
            Self::Short => "short",
            Self::UnsignedShort => "unsigned short",
            Self::Int => "int",
            Self::UnsignedInt => "unsigned int",
            Self::Long => "long",
            Self::UnsignedLong => "unsigned long",
            Self::LongLong => "long long",
            Self::UnsignedLongLong => "unsigned long long",
            Self::Float => "float",
            Self::Double => "double",
            Self::LongDouble => "long double",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|ty| ty.name() == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_base_types_reflect_target_abi() {
        let x86_char = c_base_type(TargetDescription::X86_64, CBaseType::Char).unwrap();
        assert_eq!(x86_char.encoding, BaseTypeEncoding::SignedCharacter);
        assert_eq!(x86_char.byte_size, 1);

        let x86_ld = c_base_type(TargetDescription::X86_64, CBaseType::LongDouble).unwrap();
        assert_eq!(x86_ld.byte_size, 16);
        assert_eq!(
            x86_ld.float_layout(TargetDescription::X86_64),
            Some(FloatLayout::X87Extended)
        );

        let mac_char = c_base_type(TargetDescription::AARCH64_MACOS, CBaseType::Char).unwrap();
        assert_eq!(mac_char.encoding, BaseTypeEncoding::SignedCharacter);
        assert_eq!(mac_char.byte_size, 1);

        let mac_ld = c_base_type(TargetDescription::AARCH64_MACOS, CBaseType::LongDouble).unwrap();
        assert_eq!(mac_ld.byte_size, 8);
        assert_eq!(
            mac_ld.float_layout(TargetDescription::AARCH64_MACOS),
            Some(FloatLayout::Binary64)
        );

        let arm_linux_char =
            c_base_type(TargetDescription::AARCH64_LINUX, CBaseType::Char).unwrap();
        assert_eq!(arm_linux_char.encoding, BaseTypeEncoding::UnsignedCharacter);
        assert_eq!(arm_linux_char.byte_size, 1);

        let arm_linux_ld =
            c_base_type(TargetDescription::AARCH64_LINUX, CBaseType::LongDouble).unwrap();
        assert_eq!(arm_linux_ld.byte_size, 16);
        assert_eq!(
            arm_linux_ld.float_layout(TargetDescription::AARCH64_LINUX),
            Some(FloatLayout::Binary128)
        );

        let c_longdouble_16 = BaseType {
            name: "c_longdouble".into(),
            base_name: "c_longdouble".into(),
            encoding: BaseTypeEncoding::Floating,
            byte_size: 16,
            bit_size: None,
        };
        assert_eq!(
            c_longdouble_16.float_layout(TargetDescription::X86_64),
            Some(FloatLayout::X87Extended)
        );
        assert_eq!(
            c_longdouble_16.float_layout(TargetDescription::AARCH64_LINUX),
            Some(FloatLayout::Binary128)
        );
        assert_eq!(
            c_longdouble_16.float_layout(TargetDescription::AARCH64_MACOS),
            Some(FloatLayout::Binary128)
        );
    }
}
