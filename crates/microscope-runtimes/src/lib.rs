//! Language runtime models (Go, Tokio, Rust, CPython, Node.js/V8, async futures).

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

use std::fmt;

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
    ViewProblem, VirtualAddress, Visualizer, VisualizerReference, WatchAccess, count, demangle,
    error, inspection, pool, rust_names, source_map, span, step_skip, suggest, sync, timings,
    type_identity,
};
pub use microscope_debuginfo::{
    CodeInstance, Function, ModuleImage, Symbol, ThreadLocal, cache, debug_info, disassembly,
    image, model, unwind,
};
pub use microscope_eval::{condition, eval, view, view_files};

pub mod runtime_model;

#[cfg(test)]
pub(crate) use microscope_test_strategies as test_strategies;

pub mod protocol {
    pub use crate::ExceptionStops;
    pub use microscope_core::{ExceptionFilter, LanguageExceptionKind};
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ExceptionStops {
    stopping: u64,
}

const _: () = assert!(runtime_model::EXCEPTION_FILTERS.len() <= 64);

impl Default for ExceptionStops {
    fn default() -> Self {
        Self::filters()
            .iter()
            .enumerate()
            .filter(|(_, filter)| filter.default)
            .fold(Self::NONE, |stops, (index, _)| Self {
                stopping: stops.stopping | Self::bit_at(index),
            })
    }
}

impl fmt::Debug for ExceptionStops {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_set()
            .entries(
                Self::filters()
                    .iter()
                    .filter(|filter| self.stops(filter.id))
                    .map(|filter| filter.id),
            )
            .finish()
    }
}

impl ExceptionStops {
    pub const NONE: Self = Self { stopping: 0 };

    #[must_use]
    pub const fn filters() -> &'static [ExceptionFilter] {
        &runtime_model::EXCEPTION_FILTERS
    }

    fn bit(filter: &str) -> Option<u64> {
        Self::filters()
            .iter()
            .position(|known| known.id == filter)
            .map(Self::bit_at)
    }

    const fn bit_at(index: usize) -> u64 {
        1 << index
    }

    #[must_use]
    pub fn stops(self, filter: &str) -> bool {
        Self::bit(filter).is_some_and(|bit| self.stopping & bit != 0)
    }

    #[must_use]
    pub fn with(self, filter: &str, stops: bool) -> Option<Self> {
        let bit = Self::bit(filter)?;
        Some(Self {
            stopping: if stops {
                self.stopping | bit
            } else {
                self.stopping & !bit
            },
        })
    }
}
