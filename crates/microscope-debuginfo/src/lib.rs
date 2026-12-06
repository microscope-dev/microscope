//! ELF/DWARF/V8/CPython debug information, module images, unwinding,
//! disassembly, and the on-disk image cache.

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

#[cfg(test)]
extern crate self as microscope;

macro_rules! record {
    ($($argument:tt)*) => {{
        $crate::record!($($argument)*);
    }};
}

#[cfg(debug_assertions)]
#[doc(hidden)]
pub use microscope_core::flight_recorder;
pub use microscope_core::{
    Accessibility, AddressDescription, AddressRange, AddressValue, Architecture, ArgumentOrigin,
    ArrayBound, ArrayDimension, ArrayExtent, ArrayOrdering, Backtrace, BaseClass,
    BaseClassVirtuality, BaseType, BaseTypeEncoding, BreakpointEntry, BreakpointLocation,
    BreakpointSpec, ByteOrder, CBaseType, CallFrameUnavailableReason, CodeInstanceId,
    CodeInstanceInfo, CodeInstanceKind, CodeRole, ColumnNumber, CoroutineInfo, CoroutineKind,
    CoroutineState, CoroutineStateKind, DebugFile, DebugFileOptions, DebugInformation,
    DereferenceReference, DereferenceState, DereferenceUnavailableReason, DereferencedValue,
    DrivenFrames, EmbeddedSymbolTable, EntryProvenance, EntryValueUnavailableReason,
    EnumerationOrigin, Enumerator, Error, ExceptionFilter, ExecutionContext, ExecutionLocation,
    ExpressionError, ExpressionErrorKind, FloatValue, FrameKind, FunctionGenerics, FunctionId,
    FunctionInfo, GlobalVariableCandidate, GlobalVariableId, GlobalVariableInfo,
    GlobalVariablePage, GlobalVariableReference, GlobalVariableType, GlobalVariableVisibility,
    GoKind, GoTypeAttributes, GotSlot, GotTarget, ImageAddress, ImageAddressDescription,
    ImageLocation, InlineChain, InlineFrameLookup, InspectedValue, InspectionCompletion,
    InspectionExhaustion, InspectionLimit, InspectionLimits, InspectionUsage, IntegerValue,
    KernelSource, LanguageExceptionKind, LineNumber, LineSequenceId, LoadBias,
    LoadedGlobalVariableInfo, LoadedModule, LoadedModuleRecord, LoadedModuleSnapshot,
    MAX_INSPECTION_LIMITS, MAX_WINDOW_AFTER, MAX_WINDOW_BEFORE, ManagedLocation, ManagedPlace,
    MapKey, MemoryRead, MemoryReadCompletion, MemoryReadUnavailableReason, ModuleAddress, ModuleId,
    ModuleImageId, NamedTypeRelationship, NumberKind, OptimizedOutReason, PointerWidth,
    Presentation, PresentedCount, PresentedFrame, PresentedShape, RecordKind, RecordMember,
    RecordMemberLayout, RecordedFrame, RecordedPlace, ReferenceKind, RegisterDescriptor,
    RegisterId, RegisterRole, RegisterSnapshot, RegisterValue, Renderer, Result, ResumePoint,
    ResumePoints, RuntimeDimension, RuntimeId, ScalarValue, SectionId, SectionInfo,
    SectionLocation, ShapeUnresolvedReason, SliceWords, SourceContext, SourceFile, SourceFileId,
    SourceLanguage, SourceLine, SourceLocation, SourcePathMap, Span, StackFrame, StackFrameId,
    StackSegment, StateMember, StatementFlags, StatementRow, StepKind, StepSkips, StopId,
    SymbolBinding, SymbolExtent, SymbolExtentProvenance, SymbolId, SymbolInfo, SymbolKind,
    SymbolLocation, SymbolTableSources, TargetDescription, TaskCursor, TaskId, TaskLocation,
    TaskPage, TaskSnapshot, TaskState, TextCompletion, TextSummary, ThreadActivity, ThreadId,
    ThreadLabel, TrapAddress, TypeArgument, TypeId, TypeIdentity, TypeInfo, TypeKind, TypeModifier,
    TypeNode, TypeReference, Unfollowed, UnsupportedVariableFeature, UnwindTermination,
    ValueAccessUnavailableReason, ValueBitRange, ValueChild, ValueChildPage,
    ValueChildRelationship, ValueChildren, ValueChildrenReference, Variable, VariableInvalidReason,
    VariableKind, VariableMalformedKind, VariableMalformedReason, VariableQuery, VariableSnapshot,
    VariableState, VariableUnavailableReason, VariableValue, VariableValueSource, Variant,
    VariantDiscriminant, VariantSelection, VariantSelector, VariantStorageKind, ViewName,
    ViewProblem, VirtualAddress, Visualizer, VisualizerReference, WatchAccess, count, credentials,
    demangle, error, inspection, pool, record, rust_names, source_map, span, step_skip, suggest,
    sync, timings, type_identity,
};
pub use microscope_data::{capture, object, sanitize, symbols, syscalls, view as capture_view};
pub use microscope_eval::{ViewFileError, condition, eval, view, view_files};

pub mod cache;
pub mod debug_info;
pub mod disassembly;
#[cfg(feature = "tools")]
#[doc(hidden)]
pub mod dump;
pub mod image;
pub mod model {
    pub use microscope_core::model::*;
    mod image;
    pub use image::free;
    pub use image::{
        Binding, ModuleImage, ModuleMetadata, PackageInfo, SealError, ThreadLocal, seal,
    };
}
pub mod symbolize_line;
pub mod unwind;

pub(crate) mod profiler {
    pub use crate::symbolize_line::{
        OwnedLine, is_anonymous_callable, qualify_anonymous_callable, symbolize_lines,
    };
}

#[cfg(feature = "tools")]
#[allow(unused_imports)]
pub(crate) mod tools {
    pub use crate::dump;
}

#[cfg(test)]
mod test_memory;
#[cfg(test)]
pub(crate) use microscope_test_strategies as test_strategies;

pub use disassembly::static_elf::{
    StaticDisassemblyTarget, disassemble_image, disassemble_inlined_symbol, static_module_snapshot,
    static_symbol_address, static_type_info,
};
pub use disassembly::{
    AssemblySyntax, BlockCompletion, BoundaryConflict, BoundaryEvidence, ContextShortfall,
    ControlFlow, DecodedInstruction, DisassembledFunction, DisassembledInstruction, Disassembly,
    DisassemblyBlock, DisassemblyQuery, DisassemblyRange, DisassemblyView, FunctionOrigin,
    IndirectTarget, InstructionContent, InstructionReference, InstructionReferenceKind,
    InstructionToken, InstructionTokenKind, MAX_BACKWARD_DISTANCE, MAX_FUNCTION_INSTRUCTIONS,
    TargetBoundary,
};
pub use image::functions::{CodeInstance, Function};
pub use image::symbols::Symbol;
pub use model::{ModuleImage, ThreadLocal};

pub const SOURCES_DIGEST: &str = include_str!(concat!(env!("OUT_DIR"), "/sources_digest.txt"));
