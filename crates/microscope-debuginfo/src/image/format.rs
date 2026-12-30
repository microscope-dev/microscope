//! Wire layout of the `USCOPEIM` image header, table directory, and trailer.

use zerocopy::little_endian::{U32, U64};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

pub const MAGIC: [u8; 8] = *b"USCOPEIM";

/// Outer container framing version; bump only when `Header`, `DirectoryEntry`,
/// or `Trailer` layout changes.
pub const FORMAT_VERSION: u32 = 3;

/// Semantic normalization revision; bump when indexer output changes for the
/// same input binary even if table record layouts stay identical.
pub const NORMALIZATION_REVISION: u32 = 46;

pub const TABLE_ALIGNMENT: usize = 64;

/// Fixed 64-byte container header.
///
/// Compatibility is gated by three orthogonal checks: `format` (container
/// framing), `normalization` (semantic rules), and `layout` (a structural
/// fingerprint of record sizes so schema drift invalidates caches automatically).
#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
pub struct Header {
    pub magic: [u8; 8],
    pub format: U32,
    pub normalization: U32,

    pub layout: U64,

    pub length: U64,

    pub tables: U32,
    pub architecture: u8,
    pub byte_order: u8,
    pub address_size: u8,
    pub flags: u8,
    pub os: u8,
    pub reserved: [u8; 23],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
pub struct DirectoryEntry {
    pub kind: U32,

    pub stride: U32,
    pub count: U64,

    pub offset: U64,

    pub length: U64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned)]
pub struct Trailer {
    pub checksum: U64,
}

const _: () = assert!(size_of::<Header>() == 64);
const _: () = assert!(size_of::<DirectoryEntry>() == 32);
const _: () = assert!(size_of::<Trailer>() == 8);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u32)]
pub enum TableKind {
    Strings = 1,
    Files,
    LineAddresses,
    LineRows,
    LineExtras,
    LineSequences,
    LineRanges,
    StatementIndex,
    ControlBoundaries,
    Paths,
    Symbols,
    SymbolNames,
    SymbolExtents,
    SymbolStorage,
    UnsizedData,
    Sections,
    SectionRanges,
    GotSlots,
    Functions,
    FunctionNames,
    Generics,
    FunctionInstances,
    CodeInstances,
    InstanceRanges,
    CodeRanges,
    RecommendedEntries,
    InstructionStarts,
    Unwind,
    EhFrame,
    DebugFrame,
    EhFrameIndex,
    DebugFrameIndex,
    GoCode,
    GoTable,
    GoFrameSaves,
    Facts,
    ThreadLocals,
    Packages,
    Types,
    TypeMembers,
    TypeBases,
    TypeVariants,
    TypeSelectors,
    TypeEnumerators,
    TypeDimensions,
    TypeParameters,
    TypeIdentities,
    IdentityStrings,
    TypeArguments,
    TypeNames,
    TypeBaseNames,
    TypeClasses,
    EnumeratorNames,
    GoRuntimeTypes,
    ExpressionBytes,
    Expressions,
    IndexedAddresses,
    Procedures,
    LocationLists,
    LocationEntries,
    EvaluationUnits,
    BaseTypes,
    ScopeRanges,
    Scopes,
    DataObjects,
    Constants,
    ConstantBytes,
    VariableFunctions,
    FunctionObjects,
    Captures,
    FunctionStarts,
    GoEntries,
    ObjectOffsets,
    DwarfProcedures,
    Globals,
    CallingFunctions,
    TailCalls,
    CallSites,
    SiteParameters,
    CallReturns,
    DictionaryIndices,
    PassedByValue,
    ComplexParts,
    DynamicLayouts,
    ResumeRanges,
    Resumes,
    ResumePoints,
    Held,
    Declarations,
    EmbeddedViews,
    RuntimeDimensions,
    StubFrames,
    RestoredFrames,
    ProvedFrames,
    ProvedFunctions,
    Extensions,
    CompactUnwind,
}

impl TableKind {
    pub const ALL: [Self; 97] = [
        Self::Strings,
        Self::Files,
        Self::LineAddresses,
        Self::LineRows,
        Self::LineExtras,
        Self::LineSequences,
        Self::LineRanges,
        Self::StatementIndex,
        Self::ControlBoundaries,
        Self::Paths,
        Self::Symbols,
        Self::SymbolNames,
        Self::SymbolExtents,
        Self::SymbolStorage,
        Self::UnsizedData,
        Self::Sections,
        Self::SectionRanges,
        Self::GotSlots,
        Self::Functions,
        Self::FunctionNames,
        Self::Generics,
        Self::FunctionInstances,
        Self::CodeInstances,
        Self::InstanceRanges,
        Self::CodeRanges,
        Self::RecommendedEntries,
        Self::InstructionStarts,
        Self::Unwind,
        Self::EhFrame,
        Self::DebugFrame,
        Self::EhFrameIndex,
        Self::DebugFrameIndex,
        Self::GoCode,
        Self::GoTable,
        Self::GoFrameSaves,
        Self::Facts,
        Self::ThreadLocals,
        Self::Packages,
        Self::Types,
        Self::TypeMembers,
        Self::TypeBases,
        Self::TypeVariants,
        Self::TypeSelectors,
        Self::TypeEnumerators,
        Self::TypeDimensions,
        Self::TypeParameters,
        Self::TypeIdentities,
        Self::IdentityStrings,
        Self::TypeArguments,
        Self::TypeNames,
        Self::TypeBaseNames,
        Self::TypeClasses,
        Self::EnumeratorNames,
        Self::GoRuntimeTypes,
        Self::ExpressionBytes,
        Self::Expressions,
        Self::IndexedAddresses,
        Self::Procedures,
        Self::LocationLists,
        Self::LocationEntries,
        Self::EvaluationUnits,
        Self::BaseTypes,
        Self::ScopeRanges,
        Self::Scopes,
        Self::DataObjects,
        Self::Constants,
        Self::ConstantBytes,
        Self::VariableFunctions,
        Self::FunctionObjects,
        Self::Captures,
        Self::FunctionStarts,
        Self::GoEntries,
        Self::ObjectOffsets,
        Self::DwarfProcedures,
        Self::Globals,
        Self::CallingFunctions,
        Self::TailCalls,
        Self::CallSites,
        Self::SiteParameters,
        Self::CallReturns,
        Self::DictionaryIndices,
        Self::PassedByValue,
        Self::ComplexParts,
        Self::DynamicLayouts,
        Self::ResumeRanges,
        Self::Resumes,
        Self::ResumePoints,
        Self::Held,
        Self::Declarations,
        Self::EmbeddedViews,
        Self::RuntimeDimensions,
        Self::StubFrames,
        Self::RestoredFrames,
        Self::ProvedFrames,
        Self::ProvedFunctions,
        Self::Extensions,
        Self::CompactUnwind,
    ];

    pub const COUNT: usize = Self::ALL.len();

    #[must_use]
    pub const fn index(self) -> usize {
        self as usize - 1
    }

    #[must_use]
    pub fn from_number(number: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| *kind as u32 == number)
    }
}

const _: () = assert!(TableKind::CompactUnwind as usize == TableKind::COUNT);

#[must_use]
pub const fn aligned(offset: usize) -> Option<usize> {
    match offset.checked_add(TABLE_ALIGNMENT - 1) {
        Some(end) => Some(end / TABLE_ALIGNMENT * TABLE_ALIGNMENT),
        None => None,
    }
}
