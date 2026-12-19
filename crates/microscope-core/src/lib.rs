//! Core data model, errors, demangling, type identity, and shared utilities.

#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

#[macro_export]
#[doc(hidden)]
macro_rules! record {
    ($($argument:tt)*) => {{
        #[cfg(debug_assertions)]
        $crate::flight_recorder::record(::std::format_args!($($argument)*));
    }};
}

pub mod demangle;
pub mod error;
#[cfg(debug_assertions)]
#[doc(hidden)]
pub mod flight_recorder;
pub mod inspection;
pub mod js_number;
pub mod model;
pub mod rust_names;
pub mod shared;
pub mod source_map;
pub mod suggest;
pub mod type_identity;

#[cfg(test)]
pub(crate) use microscope_primitives::test_strategies;

pub use error::{Error, Result};
pub use inspection::MAX_INSPECTION_LIMITS;
pub use microscope_primitives::{
    CallingConvention, ObjectFormat, TargetComponent, TargetPath, TargetRoot,
};
pub use model::{
    Accessibility, AddressDescription, AddressRange, AddressValue, Architecture, ArgumentOrigin,
    ArrayBound, ArrayDimension, ArrayExtent, ArrayOrdering, Backtrace, BaseClass,
    BaseClassVirtuality, BaseType, BaseTypeEncoding, BreakpointEntry, BreakpointLocation,
    ByteOrder, CBaseType, CallFrameUnavailableReason, CodeInstanceId, CodeInstanceInfo,
    CodeInstanceKind, CodeRole, ColumnNumber, CoroutineInfo, CoroutineKind, CoroutineState,
    CoroutineStateKind, DebugFile, DebugInformation, DereferenceReference, DereferenceState,
    DereferenceUnavailableReason, DereferencedValue, DrivenFrames, EmbeddedSymbolTable,
    EntryProvenance, EntryValueUnavailableReason, EnumerationOrigin, Enumerator, ExecutionContext,
    ExecutionLocation, FloatValue, FrameKind, FunctionGenerics, FunctionId, FunctionInfo,
    GlobalVariableCandidate, GlobalVariableId, GlobalVariableInfo, GlobalVariablePage,
    GlobalVariableReference, GlobalVariableType, GlobalVariableVisibility, GoKind,
    GoTypeAttributes, GotSlot, GotTarget, ImageAddress, ImageAddressDescription, ImageLocation,
    InlineChain, InlineFrameLookup, InspectedValue, InspectionCompletion, InspectionExhaustion,
    InspectionLimit, InspectionLimits, InspectionUsage, IntegerValue, LineNumber, LineSequenceId,
    LoadBias, LoadedGlobalVariableInfo, LoadedModule, LoadedModuleRecord, LoadedModuleSnapshot,
    ManagedLocation, ManagedPlace, MapKey, MemoryRead, MemoryReadCompletion,
    MemoryReadUnavailableReason, ModuleAddress, ModuleId, ModuleImageId, NamedTypeRelationship,
    OptimizedOutReason, PointerWidth, Presentation, PresentedCount, PresentedShape, ProcessId,
    RecordKind, RecordMember, RecordMemberLayout, RecordedFrame, RecordedPlace, ReferenceKind,
    RegisterDescriptor, RegisterId, RegisterRole, RegisterSnapshot, RegisterValue, ResumePoint,
    ResumePoints, RuntimeDimension, RuntimeId, ScalarValue, SectionId, SectionInfo,
    SectionLocation, ShapeUnresolvedReason, SliceWords, SourceContext, SourceFile, SourceFileId,
    SourceLanguage, SourceLine, SourceLocation, StackFrame, StackFrameId, StackSegment,
    StateMember, StatementFlags, StatementRow, SymbolBinding, SymbolExtent, SymbolExtentProvenance,
    SymbolId, SymbolInfo, SymbolKind, SymbolLocation, SymbolTableSources, TargetDescription,
    TargetOs, TaskCursor, TaskId, TaskLocation, TaskPage, TaskSnapshot, TaskState, TextCompletion,
    TextSummary, ThreadActivity, ThreadId, ThreadLabel, TrapAddress, TypeArgument, TypeId,
    TypeIdentity, TypeInfo, TypeKind, TypeModifier, TypeNode, TypeReference, Unfollowed,
    UnsupportedVariableFeature, UnwindTermination, ValueAccessUnavailableReason, ValueBitRange,
    ValueChild, ValueChildPage, ValueChildRelationship, ValueChildren, ValueChildrenReference,
    Variable, VariableInvalidReason, VariableKind, VariableMalformedKind, VariableMalformedReason,
    VariableSnapshot, VariableState, VariableUnavailableReason, VariableValue, VariableValueSource,
    Variant, VariantDiscriminant, VariantSelection, VariantSelector, VariantStorageKind, ViewName,
    ViewProblem, VirtualAddress, Visualizer, VisualizerReference, wide_decimal,
};
pub use shared::{
    BreakpointSpec, CWord, DebugFileOptions, ExceptionFilter, ExpressionError, ExpressionErrorKind,
    KernelSource, LanguageExceptionKind, MAX_WINDOW_AFTER, MAX_WINDOW_BEFORE, NumberKind,
    PresentedFrame, Renderer, Span, StepKind, StopId, VariableQuery, WatchAccess, c_type_key,
    c_type_key_of_name, interpreted_identity,
};
pub use source_map::SourcePathMap;

pub const EMBEDDED_VIEWS_SECTION: &str = ".debug_microscope_views";
pub const EMBEDDED_VIEWS_MACHO_SECTION: &str = "__uscope_views";
pub const EMBEDDED_VIEWS_PE_SECTION: &str = ".uscopev";
pub const EMBEDDED_VIEWS_SECTIONS: [&str; 5] = [
    EMBEDDED_VIEWS_SECTION,
    EMBEDDED_VIEWS_MACHO_SECTION,
    // 16-byte Mach-O section-name truncations of `.debug_microscope_views` / `__debug_microscope_views`.
    ".debug_microscop",
    "__debug_microsco",
    EMBEDDED_VIEWS_PE_SECTION,
];
pub const MAX_TUPLE_DEPTH: usize = 8;
pub const MAX_TUPLE_KEYS: usize = 64;
