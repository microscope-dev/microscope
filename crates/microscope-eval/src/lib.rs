//! Pure expression evaluator, type visualizers (`.views`), breakpoint conditions,
//! and project view discovery.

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

pub mod condition;
pub mod eval;
pub mod view;
pub mod view_files;

pub(crate) use microscope_primitives::span;
#[cfg(test)]
pub(crate) use microscope_primitives::test_strategies;

pub use condition::{Condition, LogMessage, LogSegment};
pub use eval::Evaluation;
pub use eval::bind::Mode as EvaluationMode;
pub use eval::error::{ErrorKind as ExpressionErrorKind, ExpressionError};
pub use eval::syntax::{Expression, Span};
pub use microscope_core::{
    Accessibility, AddressDescription, AddressRange, AddressValue, Architecture, ArgumentOrigin,
    ArrayBound, ArrayDimension, ArrayExtent, ArrayOrdering, Backtrace, BaseClass,
    BaseClassVirtuality, BaseType, BaseTypeEncoding, BreakpointEntry, BreakpointLocation,
    ByteOrder, CBaseType, CallFrameUnavailableReason, CodeInstanceId, CodeInstanceInfo,
    CodeInstanceKind, CodeRole, ColumnNumber, CoroutineInfo, CoroutineKind, CoroutineState,
    CoroutineStateKind, DebugFile, DebugInformation, DereferenceReference, DereferenceState,
    DereferenceUnavailableReason, DereferencedValue, DrivenFrames, EmbeddedSymbolTable,
    EntryProvenance, EntryValueUnavailableReason, EnumerationOrigin, Enumerator, Error,
    ExecutionContext, ExecutionLocation, FloatValue, FrameKind, FunctionGenerics, FunctionId,
    FunctionInfo, GlobalVariableCandidate, GlobalVariableId, GlobalVariableInfo,
    GlobalVariablePage, GlobalVariableReference, GlobalVariableType, GlobalVariableVisibility,
    GoKind, GoTypeAttributes, GotSlot, GotTarget, ImageAddress, ImageAddressDescription,
    ImageLocation, InlineChain, InlineFrameLookup, InspectedValue, InspectionCompletion,
    InspectionExhaustion, InspectionLimit, InspectionLimits, InspectionUsage, IntegerValue,
    KernelSource, LineNumber, LineSequenceId, LoadBias, LoadedGlobalVariableInfo, LoadedModule,
    LoadedModuleRecord, LoadedModuleSnapshot, ManagedLocation, ManagedPlace, MapKey, MemoryRead,
    MemoryReadCompletion, MemoryReadUnavailableReason, ModuleAddress, ModuleId, ModuleImageId,
    NamedTypeRelationship, OptimizedOutReason, PointerWidth, Presentation, PresentedCount,
    PresentedFrame, PresentedShape, RecordKind, RecordMember, RecordMemberLayout, RecordedFrame,
    RecordedPlace, ReferenceKind, RegisterDescriptor, RegisterId, RegisterRole, RegisterSnapshot,
    RegisterValue, Renderer, Result, ResumePoint, ResumePoints, RuntimeDimension, RuntimeId,
    ScalarValue, SectionId, SectionInfo, SectionLocation, ShapeUnresolvedReason, SliceWords,
    SourceContext, SourceFile, SourceFileId, SourceLanguage, SourceLine, SourceLocation,
    StackFrame, StackFrameId, StackSegment, StateMember, StatementFlags, StatementRow, StopId,
    SymbolBinding, SymbolExtent, SymbolExtentProvenance, SymbolId, SymbolInfo, SymbolKind,
    SymbolLocation, SymbolTableSources, TargetDescription, TaskCursor, TaskId, TaskLocation,
    TaskPage, TaskSnapshot, TaskState, TextCompletion, TextSummary, ThreadActivity, ThreadId,
    ThreadLabel, TrapAddress, TypeArgument, TypeId, TypeIdentity, TypeInfo, TypeKind, TypeModifier,
    TypeNode, TypeReference, Unfollowed, UnsupportedVariableFeature, UnwindTermination,
    ValueAccessUnavailableReason, ValueBitRange, ValueChild, ValueChildPage,
    ValueChildRelationship, ValueChildren, ValueChildrenReference, Variable, VariableInvalidReason,
    VariableKind, VariableMalformedKind, VariableMalformedReason, VariableSnapshot, VariableState,
    VariableUnavailableReason, VariableValue, VariableValueSource, Variant, VariantDiscriminant,
    VariantSelection, VariantSelector, VariantStorageKind, ViewName, ViewProblem, VirtualAddress,
    Visualizer, VisualizerReference, WatchAccess, demangle, inspection, model, rust_names,
    type_identity,
};
pub use view::summary::{
    Characters, characters as characters_of, float as float_text, function as function_text,
    integer as integer_text, quoted as quoted_text, scalar as scalar_text, symbol as symbol_text,
    value as value_summary,
};
pub use view::syntax::Error as ViewFileError;

#[must_use]
pub fn built_in_views() -> Vec<std::sync::Arc<ViewName>> {
    view::ViewSet::built_in()
        .views()
        .iter()
        .map(|view| view::name_of(view))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplayedRun {
    pub kernel: String,

    pub events: usize,

    pub outcome: std::result::Result<usize, String>,
}

pub fn replay_kernel_runs(
    text: &str,
    wasm: Option<&[u8]>,
) -> std::result::Result<Vec<ReplayedRun>, String> {
    let recordings = view::kernel::parse_recordings(text)?;
    let mut replayed = Vec::new();

    for recording in &recordings {
        let kernel = match wasm {
            Some(wasm) => std::sync::Arc::new(view::kernel::Kernel::new(
                &recording.kernel,
                "replayed",
                wasm,
            )?),
            None => view::ViewSet::built_in()
                .kernel(&recording.kernel)
                .ok_or_else(|| format!("no built-in kernel is named `{}`", recording.kernel))?,
        };

        replayed.push(ReplayedRun {
            kernel: recording.kernel.clone(),
            events: recording.events.len(),
            outcome: view::kernel::replay(&kernel, recording),
        });
    }

    Ok(replayed)
}

#[must_use]
pub fn is_built_in_view(name: &ViewName) -> bool {
    view::ViewSet::built_in()
        .views()
        .iter()
        .any(|view| view.source == name.source && view.line == name.line)
}
