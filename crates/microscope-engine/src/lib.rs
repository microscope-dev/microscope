//! Core debugging, symbolication, expression evaluation, and profiling library.
//!
//! Frontends (CLI, DAP, web) drive sessions through [`DebuggerHandle`] and
//! [`ProcessGroup`], while the platform backend owns the tracer thread.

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

macro_rules! record {
    ($($argument:tt)*) => {{
        microscope_core::record!($($argument)*);
    }};
}

use std::sync::Arc;

#[cfg(debug_assertions)]
#[doc(hidden)]
pub use microscope_core::flight_recorder;
pub use microscope_core::{
    CallingConvention, ObjectFormat, TargetComponent, TargetPath, TargetRoot, demangle, error,
    inspection, record, rust_names, source_map, suggest, type_identity,
};
pub use microscope_data::{object, sanitize, symbols, syscalls, view as capture_view};
pub use microscope_debuginfo::{
    CodeInstance, Function, Symbol, cache, debug_info, disassembly, image, model, unwind,
};
pub use microscope_expr::{condition, eval};
pub use microscope_infra::{count, credentials, pool, span, timings};
pub use microscope_runtimes::runtime_model;
pub use microscope_view_dsl::{
    ReplayedRun, built_in_views, is_built_in_view, replay_kernel_runs, view, view_files,
};

use microscope_data::analysis;
pub(crate) use microscope_data::capture;
#[cfg(test)]
pub(crate) use microscope_primitives::test_strategies;

#[doc(hidden)]
pub mod arch;
#[doc(hidden)]
pub mod backend;
pub(crate) mod control;
pub(crate) mod core_file;
mod fuzz;
mod group;
mod handle;
pub(crate) mod inspect;
pub(crate) mod process_atlas;
pub mod profiler;
#[doc(hidden)]
pub mod protocol;
pub mod runtime_extensions;
mod session;
pub mod step_skip;
mod stop_view;
pub mod target;
#[cfg(test)]
mod test_scratch;

pub use backend::syscall_engines;
#[doc(hidden)]
pub use backend::unsafe_parts;

/// Semantic release version of this Microscope build.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Reproducible build identifier (Git revision or `MICROSCOPE_BUILD_ID`, or `"unknown"`).
pub const BUILD_ID: &str = env!("MICROSCOPE_RESOLVED_BUILD_ID");

/// Human-readable version string including the build identifier.
pub const VERSION_WITH_BUILD: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (",
    env!("MICROSCOPE_RESOLVED_BUILD_ID"),
    ")"
);
pub use fuzz::*;
pub use handle::DebuggerHandle;
pub use protocol::RuntimeEvalResult;
pub use session::{Debugger, Program};
pub(crate) use session::{SHUTDOWN_TIMEOUT, event_capacity, execution_end};
pub use stop_view::{StopContext, StopView, StoppedSelection};

/// Returns the user-facing reason when `image` carries a Python runtime whose
/// frames cannot be read in this build (for example CPython 3.9–3.11,
/// free-threaded CPython 3.13, or `PyPy`).
pub use microscope_lang_python::unsupported_python_layout;

#[doc(hidden)]
pub mod python_agent {
    pub use microscope_lang_python::runtime::hook;
    pub use microscope_lang_python::{
        agent_bootstrap as bootstrap, agent_script as script, is_agent_filename,
    };
}

#[doc(hidden)]
pub mod agent_hooks {
    pub mod perf {
        pub fn online_cpus() -> std::io::Result<Vec<u32>> {
            crate::backend::perf::online_cpus()
        }

        #[must_use]
        pub fn descendants(pid: u32) -> Vec<u32> {
            crate::backend::perf::descendants(pid)
        }
    }
    pub use crate::backend::bpf::lifecycle::{LifecycleBpf, LifecycleEvent, LifecycleKind};
    pub use crate::debug_info::DebugFileSearch;
    pub use crate::model::Pid;
    pub const SMALLEST_BPF_RING: usize =
        crate::backend::syscall_engines::bpf::SMALLEST_RING as usize;
}

pub use condition::{Condition, LogMessage, LogSegment};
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
    MAX_WINDOW_AFTER, MAX_WINDOW_BEFORE, TargetBoundary,
};
pub use step_skip::{StepRuntime, StepSkips};

pub use error::{Error, Result};
pub use eval::Evaluation;
pub use eval::bind::Mode as EvaluationMode;
pub use eval::error::{ErrorKind as ExpressionErrorKind, ExpressionError};
pub use eval::syntax::{Expression, Span};
pub use inspection::MAX_INSPECTION_LIMITS;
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
    MemoryReadUnavailableReason, ModuleAddress, ModuleId, ModuleImage, ModuleImageId,
    NamedTypeRelationship, OptimizedOutReason, PointerWidth, Presentation, PresentedCount,
    PresentedShape, RecordKind, RecordMember, RecordMemberLayout, RecordedFrame, RecordedPlace,
    ReferenceKind, RegisterDescriptor, RegisterId, RegisterRole, RegisterSnapshot, RegisterValue,
    ResumePoint, ResumePoints, RuntimeDimension, RuntimeId, ScalarValue, SectionId, SectionInfo,
    SectionLocation, ShapeUnresolvedReason, SliceWords, SourceContext, SourceFile, SourceFileId,
    SourceLanguage, SourceLine, SourceLocation, StackFrame, StackFrameId, StackSegment,
    StateMember, StatementFlags, StatementRow, SymbolBinding, SymbolExtent, SymbolExtentProvenance,
    SymbolId, SymbolInfo, SymbolKind, SymbolLocation, SymbolTableSources, TargetDescription,
    TargetOs, TaskCursor, TaskId, TaskLocation, TaskPage, TaskSnapshot, TaskState, TextCompletion,
    TextSummary, ThreadActivity, ThreadId, ThreadLabel, ThreadLocal, TlsUnavailableReason,
    TrapAddress, TypeArgument, TypeId, TypeIdentity, TypeInfo, TypeKind, TypeModifier, TypeNode,
    TypeReference, Unfollowed, UnsupportedVariableFeature, UnwindTermination,
    ValueAccessUnavailableReason, ValueBitRange, ValueChild, ValueChildPage,
    ValueChildRelationship, ValueChildren, ValueChildrenReference, Variable, VariableInvalidReason,
    VariableKind, VariableMalformedKind, VariableMalformedReason, VariableSnapshot, VariableState,
    VariableUnavailableReason, VariableValue, VariableValueSource, Variant, VariantDiscriminant,
    VariantSelection, VariantSelector, VariantStorageKind, ViewName, ViewProblem, VirtualAddress,
    Visualizer, VisualizerReference, wide_decimal,
};
pub use runtime_model::has_exception_hook;

pub use group::{
    GroupEvent, GroupExecutionId, GroupHandle, GroupStop, Member, MemberNumber, MemberState,
    ProcessGroup,
};
pub use protocol::{
    Breakpoint, BreakpointHit, BreakpointId, BreakpointOptions, BreakpointSpec, CatchPhase,
    Catchpoint, CatchpointId, ConditionOwner, CoreDumpInfo, CoreDumpOptions, CoreModule,
    CoreModuleState, DebugFileOptions, DebuggerEvent, ExceptionDisposition, ExceptionFilter,
    ExceptionInfo, ExceptionStops, ExecutionId, ExitStatus, FollowMode, FollowPolicy,
    FramePresentation, GlobalVariableQuery, HitComparison, HitCondition, InferiorState,
    InvalidatedWatchpoint, KernelSource, LanguageException, LanguageExceptionKind, LaunchOptions,
    LogPart, MAX_DRAWING_BYTES, ModuleIdentity, NameMatch, NamedProcess, NumberKind, Numbers,
    PendingBreakpointLocation, PresentedFrame, ProcessId, Renderer, ResolvedBreakpointLocation,
    ResumeScope, SignalPolicy, StateSnapshot, StepKind, StepTarget, StopId, StopReason, StopScope,
    SyscallStop, TaskEnding, ThreadSnapshot, ThreadState, TypeViews, ValueChildQuery,
    VariableQuery, ViewCandidate, ViewCheck, ViewExplanation, VisualizerBinding, VisualizerInput,
    VisualizerInputs, VisualizerValue, WatchAccess, WatchScope, WatchTarget, Watchpoint,
    WatchpointCapabilities, WatchpointHit, WatchpointId, WatchpointInvalidation, WatchpointOptions,
    WatchpointSpec,
};

pub use microscope_lang_node::JAVASCRIPT_EXTENSIONS;
pub use runtime_extensions::{TASK_NOUNS, names_runtime_function};
pub use source_map::SourcePathMap;
pub use view::summary::{
    Characters, characters as characters_of, float as float_text, function as function_text,
    integer as integer_text, quoted as quoted_text, scalar as scalar_text, symbol as symbol_text,
    value as value_summary,
};
pub use view::syntax::Error as ViewFileError;

#[must_use]
pub fn embedded_view_set(image: &ModuleImage) -> Arc<view::ViewSet> {
    let bytes = image.embedded_views();
    if bytes.is_empty() {
        return view::ViewSet::empty();
    }

    let module = image
        .path()
        .file_name()
        .map_or_else(|| "module".into(), |name| name.to_string_lossy());
    Arc::new(view::embedded::view_set(&module, bytes))
}

#[must_use]
pub fn embedded_view_errors(image: &ModuleImage) -> Vec<ViewFileError> {
    embedded_view_set(image).errors().to_vec()
}

/// Returns the user-facing reason when `image` carries a V8/Node runtime whose
/// layout is unsupported in this build (for example Node 18 / V8 10.2 or Node 20 / V8 11.3).
#[must_use]
pub fn unsupported_v8_layout(image: &ModuleImage) -> Option<Arc<str>> {
    microscope_lang_node::runtime_from_image(image).and_then(|runtime| runtime.layout.err())
}

/// Returns `(shape, dtype_name)` when `reference` points to an interpreted
/// multidimensional array (such as a `numpy.ndarray`).
#[must_use]
pub fn interpreted_array_info(
    reference: &ValueChildrenReference,
) -> Option<(Arc<[u64]>, Arc<str>)> {
    inspect::interpreted::interpreted_array_info(reference)
}

/// Returns true when `path` is a Node.js executable (or dynamically links `libnode`).
#[must_use]
pub fn is_node_executable(path: &std::path::Path) -> bool {
    control::node_launch::launches_node(path)
}

pub fn processes_named(name: &str) -> Result<Vec<NamedProcess>> {
    backend::processes_named(name)
}

#[must_use]
pub fn signal_named(name: &str) -> Option<u64> {
    backend::signal_named(name)
}

#[must_use]
pub fn signal_named_for(os: TargetOs, name: &str) -> Option<u64> {
    target::signals::Signal::named_for(os, name).map(target::signals::Signal::code)
}

#[must_use]
pub fn signal_name(code: u64) -> Option<String> {
    backend::signal_name(code)
}

#[must_use]
pub fn signal_name_for(os: TargetOs, code: u64) -> Option<String> {
    target::signals::Signal::from_code_for(os, code).map(|signal| signal.name_for(os))
}

pub fn signal_codes() -> impl Iterator<Item = u64> {
    backend::signal_codes()
}

pub fn signal_codes_for(os: TargetOs) -> impl Iterator<Item = u64> {
    target::signals::Signal::all_for(os).map(target::signals::Signal::code)
}

#[must_use]
pub const fn target_page_size(target: TargetDescription) -> u64 {
    target.min_page_size()
}
