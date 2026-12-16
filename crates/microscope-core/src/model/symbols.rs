use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use super::{
    AddressRange, CodeInstanceId, CodeRole, FunctionId, ImageAddress, ModuleId, RecordMember,
    RuntimeId, SectionId, SourceFileId, SourceLanguage, SymbolId, TypeId, VirtualAddress,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LineNumber(std::num::NonZeroU64);

impl LineNumber {
    #[must_use]
    pub const fn new(value: u64) -> Option<Self> {
        match std::num::NonZeroU64::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for LineNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ColumnNumber(std::num::NonZeroU64);

impl ColumnNumber {
    #[must_use]
    pub const fn new(value: u64) -> Option<Self> {
        match std::num::NonZeroU64::new(value) {
            Some(value) => Some(Self(value)),
            None => None,
        }
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0.get()
    }
}

impl fmt::Display for ColumnNumber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceFile {
    pub id: SourceFileId,

    pub path: Arc<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SourceLocation {
    pub file: SourceFileId,

    pub line: LineNumber,

    pub column: Option<ColumnNumber>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceLine {
    pub number: LineNumber,

    pub text: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceContext {
    pub recorded: Arc<PathBuf>,

    pub path: Arc<PathBuf>,

    pub line: LineNumber,

    pub column: Option<ColumnNumber>,

    pub lines: Arc<[SourceLine]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionInfo {
    pub id: FunctionId,

    pub name: Arc<str>,

    pub linkage_name: Option<Arc<str>>,

    pub declaration: Option<SourceLocation>,

    pub language: SourceLanguage,

    pub role: CodeRole,

    pub enclosing: Option<FunctionId>,

    pub coroutine: Option<TypeId>,

    pub generics: FunctionGenerics,

    pub main_subprogram: bool,
}

pub type FunctionGenerics = Arc<[(Arc<str>, TypeId)]>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoroutineInfo {
    pub kind: CoroutineKind,

    pub state: StateMember,

    pub states: Arc<[CoroutineState]>,

    pub captures: Arc<[RecordMember]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoroutineKind {
    AsyncFunction,

    AsyncBlock,

    AsyncClosure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StateMember {
    pub offset: u64,

    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoroutineState {
    pub value: u64,
    pub kind: CoroutineStateKind,

    pub location: Option<SourceLocation>,

    pub saved: Arc<[RecordMember]>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CoroutineStateKind {
    Unresumed,

    Returned,

    Panicked,

    Suspended { index: u32 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumePoints {
    pub dispatch: Arc<[AddressRange<ImageAddress>]>,

    pub points: Arc<[ResumePoint]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumePoint {
    pub state: u64,

    pub address: ImageAddress,

    pub resumption: Arc<[AddressRange<ImageAddress>]>,
}

impl ResumePoints {
    #[must_use]
    pub fn point(&self, state: u64) -> Option<&ResumePoint> {
        self.points.iter().find(|point| point.state == state)
    }
}

impl CoroutineInfo {
    #[must_use]
    pub fn state(&self, value: u64) -> Option<&CoroutineState> {
        self.states.iter().find(|state| state.value == value)
    }

    pub fn variables<'a>(
        &'a self,
        state: &'a CoroutineState,
    ) -> impl Iterator<Item = (&'a RecordMember, bool)> {
        let captured = state.kind == CoroutineStateKind::Unresumed
            || self.kind != CoroutineKind::AsyncFunction;
        let own = |member: &&RecordMember| {
            member
                .name
                .as_deref()
                .is_some_and(|name| !name.starts_with("__"))
        };

        state
            .saved
            .iter()
            .filter(own)
            .map(|member| (member, false))
            .chain(
                self.captures
                    .iter()
                    .filter(move |_| captured)
                    .filter(own)
                    .map(|member| (member, true)),
            )
    }

    #[must_use]
    pub fn unresumed(&self) -> Option<&CoroutineState> {
        self.states
            .iter()
            .find(|state| state.kind == CoroutineStateKind::Unresumed)
    }
}

impl CoroutineState {
    #[must_use]
    pub fn awaitee(&self) -> Option<&RecordMember> {
        self.saved
            .iter()
            .find(|member| member.name.as_deref() == Some("__awaitee"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeInstanceKind {
    OutOfLine,

    Inline {
        /// The call expression in the containing instance, when described.
        call_site: Option<SourceLocation>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryProvenance {
    Explicit,

    Statement,

    AnalyzedPrologue,

    RangeStart,

    CoroutineBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BreakpointEntry {
    pub address: ImageAddress,

    pub provenance: EntryProvenance,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeInstanceInfo {
    pub id: CodeInstanceId,

    pub function: FunctionId,

    pub parent: Option<CodeInstanceId>,

    pub kind: CodeInstanceKind,

    pub ranges: Arc<[AddressRange<ImageAddress>]>,

    pub breakpoint_entry: Option<BreakpointEntry>,
}

impl CodeInstanceInfo {
    #[must_use]
    pub fn contains(&self, address: ImageAddress) -> bool {
        self.ranges.iter().any(|range| range.contains(address))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SymbolKind {
    Function,

    IndirectFunction,

    Data,

    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SymbolBinding {
    Global,

    Weak,

    Local,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SymbolExtentProvenance {
    Declared,

    Inferred,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SymbolExtent {
    pub range: AddressRange<ImageAddress>,

    pub provenance: SymbolExtentProvenance,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolInfo {
    pub id: SymbolId,

    pub name: Arc<str>,

    pub address: ImageAddress,

    pub kind: SymbolKind,

    pub binding: SymbolBinding,

    pub exported: bool,

    pub extent: Option<SymbolExtent>,

    pub storage: Option<AddressRange<ImageAddress>>,

    pub role: CodeRole,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebugFile {
    Used(Arc<PathBuf>),

    Unusable {
        path: Arc<PathBuf>,
        reason: Arc<str>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DebugInformation {
    #[default]
    Absent,

    Loaded,

    Incomplete {
        reason: Arc<str>,
    },

    Unusable {
        reason: Arc<str>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GotSlot {
    pub address: ImageAddress,

    pub target: GotTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GotTarget {
    Import(Arc<str>),

    Indirect(ImageAddress),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolTableSources {
    pub static_table: bool,

    pub dynamic_table: bool,

    pub embedded_table: EmbeddedSymbolTable,

    pub runtime_function_table: EmbeddedSymbolTable,
}

impl Default for SymbolTableSources {
    fn default() -> Self {
        Self {
            static_table: false,
            dynamic_table: false,
            embedded_table: EmbeddedSymbolTable::Absent,
            runtime_function_table: EmbeddedSymbolTable::Absent,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EmbeddedSymbolTable {
    Absent,

    Loaded,

    Unusable {
        /// Why the table could not be read.
        reason: Arc<str>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolLocation {
    pub symbol: SymbolId,

    pub name: Arc<str>,

    pub kind: SymbolKind,

    pub offset: u64,

    pub provenance: SymbolExtentProvenance,
}

impl SymbolInfo {
    #[must_use]
    pub fn demangled_name(&self) -> Option<String> {
        crate::demangle::demangle(&self.name)
    }

    #[must_use]
    pub fn answers_to(&self, name: &str) -> bool {
        &*self.name == name
            || self.unversioned_name() == name
            || crate::demangle::spells(&self.name, name)
    }

    #[must_use]
    pub fn unversioned_name(&self) -> &str {
        match self.name.split_once('@') {
            Some((name, version)) if !name.is_empty() && version != "plt" => name,
            _ => &self.name,
        }
    }
}

impl SymbolLocation {
    #[must_use]
    pub fn demangled_name(&self) -> Option<String> {
        crate::demangle::demangle(&self.name)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionInfo {
    pub id: SectionId,

    pub name: Arc<str>,

    pub range: AddressRange<ImageAddress>,

    pub executable: bool,

    pub writable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionLocation {
    pub section: SectionId,

    pub name: Arc<str>,

    pub offset: u64,

    pub executable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageAddressDescription {
    pub address: ImageAddress,

    pub section: Option<SectionLocation>,

    pub symbol: Option<SymbolLocation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModuleAddress {
    pub module: ModuleId,

    pub path: Arc<PathBuf>,

    pub image: ImageAddressDescription,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressDescription {
    pub address: VirtualAddress,

    pub module: Option<ModuleAddress>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageLocation {
    pub address: ImageAddress,

    pub function: Option<FunctionInfo>,

    pub physical_instance: Option<CodeInstanceId>,

    pub inline_frames: InlineFrameLookup,

    pub source: Option<SourceLocation>,

    pub symbol: Option<SymbolLocation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineChain {
    pub instances: Arc<[CodeInstanceId]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineFrameLookup {
    None,

    Unique(InlineChain),

    Ambiguous(Arc<[InlineChain]>),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BreakpointLocation {
    Image(ImageAddress),

    Virtual(VirtualAddress),

    Managed(ManagedLocation),
}

impl BreakpointLocation {
    #[must_use]
    pub const fn address(&self) -> Option<TrapAddress> {
        match self {
            Self::Image(address) => Some(TrapAddress::Image(*address)),
            Self::Virtual(address) => Some(TrapAddress::Virtual(*address)),
            Self::Managed(_) => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TrapAddress {
    Image(ImageAddress),

    Virtual(VirtualAddress),
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ManagedLocation {
    pub runtime: RuntimeId,
    pub place: ManagedPlace,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ManagedPlace {
    Line { path: Arc<str>, line: u32 },

    Function { name: Arc<str> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionLocation {
    pub module: ModuleId,

    pub address: VirtualAddress,

    pub image: ImageLocation,
}
