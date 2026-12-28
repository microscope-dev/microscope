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

#[cfg(debug_assertions)]
#[doc(hidden)]
pub use microscope_core::flight_recorder;
pub use microscope_core::{
    CallingConvention, ObjectFormat, TargetComponent, TargetPath, TargetRoot, demangle, error,
    inspection, record, rust_names, source_map, suggest, type_identity,
};
pub use microscope_infra::{count, credentials, pool, span, timings};
pub mod step_skip;
pub use microscope_debuginfo::{
    CodeInstance, Function, Symbol, cache, debug_info, disassembly, image, model, unwind,
};
pub use microscope_expr::{condition, eval};
pub use microscope_view_dsl::{
    ReplayedRun, built_in_views, is_built_in_view, replay_kernel_runs, view, view_files,
};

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

/// Returns the user-facing reason when `image` carries a Python runtime whose
/// frames cannot be read in this build (for example CPython 3.9–3.11,
/// free-threaded CPython 3.13, or `PyPy`).
#[must_use]
pub fn unsupported_python_layout(image: &ModuleImage) -> Option<Arc<str>> {
    if let Some(runtime) = microscope_lang_python::runtime_from_image(image) {
        let Err(reason) = runtime.layout else {
            return None;
        };
        if runtime.version.0 == 0 {
            if let Some(version) = python_version_from_path(image.path()) {
                return Some(
                    format!(
                        "CPython {version} is not supported: microscope reads 3.12 through 3.15"
                    )
                    .into(),
                );
            }
            return Some(
                "CPython (< 3.11) is not supported: microscope reads 3.12 through 3.15".into(),
            );
        }
        return Some(reason);
    }

    let has_symbol = |name: &str| image.symbols_named(name).next().is_some();
    if has_symbol("PyPy_GetVersion")
        || has_symbol("_PyPy_GetVersion")
        || has_symbol("pypy_execute_source")
        || has_symbol("_pypy_execute_source")
    {
        return Some("PyPy is not supported: microscope reads CPython 3.12 through 3.15".into());
    }

    if (has_symbol("_PyRuntime") || has_symbol("__PyRuntime"))
        && (has_symbol("Py_GetVersion") || has_symbol("_Py_GetVersion"))
    {
        if let Some(version) = python_version_from_path(image.path()) {
            return Some(
                format!("CPython {version} is not supported: microscope reads 3.12 through 3.15")
                    .into(),
            );
        }
        return Some(
            "CPython (< 3.11) is not supported: microscope reads 3.12 through 3.15".into(),
        );
    }

    None
}

fn python_version_from_path(path: &std::path::Path) -> Option<String> {
    let text = path.to_string_lossy();
    for prefix in ["libpython", "cpython-", "python"] {
        let mut rest = text.as_ref();
        while let Some((_, after)) = rest.split_once(prefix) {
            if let Some(after_major) = after.strip_prefix("3.") {
                let minor_len = after_major.bytes().take_while(u8::is_ascii_digit).count();
                if let Some(minor) = after_major.get(..minor_len).filter(|s| !s.is_empty()) {
                    return Some(format!("3.{minor}"));
                }
            }
            rest = after;
        }
    }
    None
}

/// Returns true when `path` is a Node.js executable (or dynamically links `libnode`).
#[must_use]
pub fn is_node_executable(path: &std::path::Path) -> bool {
    control::node_launch::launches_node(path)
}
pub use microscope_runtimes::runtime_model;
pub use protocol::RuntimeEvalResult;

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
use microscope_data::analysis;
#[doc(hidden)]
#[allow(
    clippy::must_use_candidate,
    clippy::return_self_not_must_use,
    clippy::too_long_first_doc_paragraph
)]
pub mod arch;
#[doc(hidden)]
#[allow(
    private_interfaces,
    clippy::len_without_is_empty,
    clippy::missing_const_for_fn,
    clippy::must_use_candidate,
    clippy::new_without_default,
    clippy::result_unit_err,
    clippy::return_self_not_must_use,
    clippy::should_implement_trait,
    clippy::too_long_first_doc_paragraph
)]
pub mod backend;
#[allow(
    clippy::len_without_is_empty,
    clippy::must_use_candidate,
    clippy::new_without_default,
    clippy::redundant_pub_crate,
    clippy::result_unit_err,
    clippy::return_self_not_must_use,
    clippy::should_implement_trait,
    clippy::too_long_first_doc_paragraph
)]
pub(crate) mod control;
#[allow(
    clippy::len_without_is_empty,
    clippy::must_use_candidate,
    clippy::new_without_default,
    clippy::redundant_pub_crate,
    clippy::result_unit_err,
    clippy::return_self_not_must_use,
    clippy::should_implement_trait,
    clippy::too_long_first_doc_paragraph
)]
pub(crate) mod core_file;
mod handle;
mod stop_view;
#[allow(
    clippy::must_use_candidate,
    clippy::return_self_not_must_use,
    clippy::too_long_first_doc_paragraph
)]
pub mod target;

pub use handle::DebuggerHandle;
pub use stop_view::{StopContext, StopView, StoppedSelection};
#[allow(
    clippy::len_without_is_empty,
    clippy::must_use_candidate,
    clippy::new_without_default,
    clippy::redundant_pub_crate,
    clippy::result_unit_err,
    clippy::return_self_not_must_use,
    clippy::should_implement_trait,
    clippy::too_long_first_doc_paragraph
)]
pub(crate) mod inspect;
#[allow(clippy::redundant_pub_crate)]
pub(crate) mod process_atlas;
pub mod runtime_extensions;
pub(crate) use microscope_data::capture;

#[allow(clippy::redundant_pub_crate)]
mod group;

pub mod profiler;
#[doc(hidden)]
pub mod protocol;

pub use microscope_data::{object, sanitize, symbols, syscalls, view as capture_view};

pub use backend::syscall_engines;
#[cfg(test)]
mod test_scratch;
#[cfg(test)]
pub(crate) use microscope_primitives::test_strategies;

#[doc(hidden)]
pub use backend::unsafe_parts;

#[doc(hidden)]
pub mod python_agent {
    pub use microscope_lang_python::runtime::hook;
    pub use microscope_lang_python::{
        agent_bootstrap as bootstrap, agent_script as script, is_agent_filename,
    };
}

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::timeout;

use backend::ControllerMessage;
use protocol::Request;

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
pub use step_skip::StepSkips;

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
pub use runtime_model::{TASK_NOUNS, names_runtime_function};
pub use source_map::SourcePathMap;
pub use view::summary::{
    Characters, characters as characters_of, float as float_text, function as function_text,
    integer as integer_text, quoted as quoted_text, scalar as scalar_text, symbol as symbol_text,
    value as value_summary,
};

pub use view::syntax::Error as ViewFileError;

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

#[doc(hidden)]
pub fn fuzz_core_dump(data: &[u8]) {
    backend::fuzz_core_dump(data);
}

#[doc(hidden)]
pub fn fuzz_macho_core(data: &[u8]) {
    core_file::fuzz_macho_core(data);
}

#[doc(hidden)]
pub fn fuzz_image(data: &[u8]) {
    image::fuzz::fuzz(data);
}

#[doc(hidden)]
pub fn fuzz_perf_records(data: &[u8]) {
    backend::perf::decode::fuzz(data);
}

#[doc(hidden)]
pub fn fuzz_dwarf_load(data: &[u8]) {
    debug_info::fuzz_dwarf_load(data);
}

#[doc(hidden)]
pub fn fuzz_elf_symbols(data: &[u8]) {
    debug_info::fuzz_elf_symbols(data);
}

#[doc(hidden)]
pub fn fuzz_gopclntab(data: &[u8]) {
    debug_info::fuzz_gopclntab(data);
}

#[doc(hidden)]
pub fn fuzz_js_source_map(data: &[u8]) {
    debug_info::fuzz_js_source_map(data);
}

#[doc(hidden)]
pub fn fuzz_macho_image(data: &[u8]) {
    debug_info::fuzz_macho_image(data);
}

#[doc(hidden)]
pub fn fuzz_macho_signature(data: &[u8]) {
    debug_info::fuzz_macho_signature(data);
}

#[doc(hidden)]
pub fn fuzz_debug_map(data: &[u8]) {
    debug_info::fuzz_debug_map(data);
}

#[doc(hidden)]
pub fn fuzz_dyld_cache(data: &[u8]) {
    debug_info::fuzz_dyld_cache(data);
}

#[doc(hidden)]
pub fn fuzz_compact_unwind(data: &[u8]) {
    debug_info::fuzz_compact_unwind(data);
}

#[doc(hidden)]
pub fn fuzz_mach_exception(data: &[u8]) {
    backend::fuzz_mach_exception(data);
}

#[doc(hidden)]
pub fn fuzz_darwin_syscall_stubs(data: &[u8]) {
    backend::fuzz_darwin_syscall_stubs(data);
}

fn execution_end(event: DebuggerEvent, execution: ExecutionId) -> Option<Result<StopReason>> {
    match event {
        DebuggerEvent::InferiorStopped {
            execution_id: Some(event_execution),
            reason,
            ..
        } if event_execution == execution => Some(Ok(reason)),
        DebuggerEvent::InferiorExited {
            execution_id: Some(event_execution),
            status,
            ..
        } if event_execution == execution => Some(Ok(StopReason::Exited(status))),
        DebuggerEvent::InferiorDetached { .. } => Some(Err(Error::RequestCancelled)),
        _ => None,
    }
}

const REQUEST_CAPACITY: usize = 32;
/// Holds a full initial dyld shared-cache library load burst (300–600+ dylibs
/// on macOS) and logpoint bursts without dropping events before the client polls.
const EVENT_CAPACITY: usize = 4096;
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

fn event_capacity() -> usize {
    std::env::var("MICROSCOPE_EVENT_CAPACITY")
        .ok()
        .and_then(|capacity| capacity.parse().ok())
        .filter(|capacity| *capacity != 0)
        .unwrap_or(EVENT_CAPACITY)
}

/// Owns a live debug session and its backend controller thread.
///
/// Holds a reserved `shutdown_permit` on the request channel so shutdown and
/// `Drop` can always deliver a stop message even if the queue is full.
pub struct Debugger {
    handle: DebuggerHandle,
    controller: Option<backend::ControllerJoin>,
    shutdown_permit: Option<mpsc::OwnedPermit<ControllerMessage>>,
}

#[derive(Clone)]
pub struct Program {
    executable: backend::Executable,
    debug_info: debug_info::DebugInfo,
}

impl Program {
    pub fn load(executable: impl AsRef<Path>, debug_files: &DebugFileOptions) -> Result<Self> {
        let mut executable = backend::executable_source(executable.as_ref())?;
        executable.debug_files = runtime_extensions::with_default_extensions(
            debug_info::DebugFileSearch::new(debug_files),
        );
        Self::from_executable_source(executable)
    }

    async fn of_process(
        process: ProcessId,
        executable: Option<&Path>,
        debug_files: &DebugFileOptions,
    ) -> Result<Self> {
        let executable = executable.map(Path::to_owned);
        let debug_files = runtime_extensions::with_default_extensions(
            debug_info::DebugFileSearch::new(debug_files),
        );
        tokio::task::spawn_blocking(move || {
            let mut source = match executable {
                Some(executable) => backend::executable_source(&executable)?,
                None => backend::process_executable_source(process)?,
            };
            source.debug_files = debug_files;
            Self::from_executable_source(source)
        })
        .await
        .map_err(|_| Error::internal("reading the program to attach to panicked"))?
    }

    #[must_use]
    pub fn keeping_modules(mut self) -> Self {
        self.executable.kept = Some(backend::KeptModules::default());
        self
    }

    fn from_executable_source(executable: backend::ExecutableSource) -> Result<Self> {
        let debug_info = debug_info::load_program_static(
            &executable.display_path,
            &executable.data,
            &executable.debug_files,
        )?;

        Ok(Self {
            executable: executable.described(),
            debug_info,
        })
    }
}

impl Debugger {
    pub fn new(executable: impl AsRef<Path>) -> Result<Self> {
        Self::new_with(executable, &DebugFileOptions::default())
    }

    pub fn new_with(executable: impl AsRef<Path>, debug_files: &DebugFileOptions) -> Result<Self> {
        Self::for_program(Program::load(executable, debug_files)?)
    }

    pub fn for_program(program: Program) -> Result<Self> {
        let Program {
            executable,
            debug_info,
        } = program;

        let launched = Arc::clone(&executable.launch_path);
        Self::start(launched, |channels| {
            let (program, controller) =
                backend::spawn_controller(executable, debug_info, channels)?;
            Ok((program, None, controller))
        })
    }

    fn for_group(program: Program, policy: FollowPolicy) -> Result<(Self, backend::GroupBackend)> {
        let Program {
            executable,
            debug_info,
        } = program;

        let launched = Arc::clone(&executable.launch_path);
        let mut group = None;
        let debugger = Self::start(launched, |channels| {
            let (program, controller, backend) = backend::spawn_group(
                executable,
                debug_info,
                channels,
                policy,
                backend::Capacity {
                    requests: REQUEST_CAPACITY,
                    events: event_capacity(),
                },
            )?;
            group = Some(backend);
            Ok((program, None, controller))
        })?;

        let group = group.ok_or_else(|| Error::internal("a group's tracer started"))?;
        Ok((debugger, group))
    }

    fn joined(joined: backend::Joined) -> Result<(Self, backend::Started)> {
        let backend::Joined {
            requests,
            events,
            program,
            launched,
            controller,
            started,
            ..
        } = joined;
        let shutdown_permit = requests
            .clone()
            .try_reserve_owned()
            .map_err(|_| Error::internal("a new request channel has no shutdown capacity"))?;

        Ok((
            Self {
                handle: DebuggerHandle {
                    program,
                    launched,
                    core_dump: None,
                    source_paths: Arc::default(),
                    requests,
                    events,
                },
                controller: Some(controller),
                shutdown_permit: Some(shutdown_permit),
            },
            started,
        ))
    }

    pub async fn attach(process: ProcessId) -> Result<Self> {
        Self::attach_with(process, None, &DebugFileOptions::default()).await
    }

    pub async fn attach_with_executable(
        process: ProcessId,
        executable: impl AsRef<Path>,
    ) -> Result<Self> {
        Self::attach_with(
            process,
            Some(executable.as_ref()),
            &DebugFileOptions::default(),
        )
        .await
    }

    pub async fn attach_with(
        process: ProcessId,
        executable: Option<&Path>,
        debug_files: &DebugFileOptions,
    ) -> Result<Self> {
        let program = Program::of_process(process, executable, debug_files).await?;
        let debugger = Self::for_program(program)?;
        let attached = debugger
            .handle
            .request(|reply| {
                Request::Control(protocol::ControlRequest::Attach {
                    process_id: process,
                    observe: false,
                    reply,
                })
            })
            .await;
        if let Err(error) = attached {
            let _ = debugger.shutdown().await;
            return Err(error);
        }

        Ok(debugger)
    }

    pub fn open_core(options: &CoreDumpOptions) -> Result<Self> {
        Self::start(Arc::new(options.core.clone()), |channels| {
            let session = backend::open_core(options, channels)?;
            let (_, program) = watch::channel(session.image);
            Ok((
                program,
                Some(session.info),
                backend::ControllerJoin::Thread(session.controller),
            ))
        })
    }

    fn start(
        launched: Arc<PathBuf>,
        spawn: impl FnOnce(
            backend::ControllerChannels,
        ) -> Result<(
            watch::Receiver<Arc<ModuleImage>>,
            Option<Arc<CoreDumpInfo>>,
            backend::ControllerJoin,
        )>,
    ) -> Result<Self> {
        #[cfg(debug_assertions)]
        flight_recorder::record_panics();

        let (requests, receiver) = mpsc::channel(REQUEST_CAPACITY);
        let shutdown_permit = requests
            .clone()
            .try_reserve_owned()
            .map_err(|_| Error::internal("a new request channel has no shutdown capacity"))?;
        let (events, _) = broadcast::channel(event_capacity());
        let (program, core_dump, controller) = spawn(backend::ControllerChannels {
            sender: requests.clone(),
            receiver,
            events: events.clone().into(),
        })?;

        Ok(Self {
            handle: DebuggerHandle {
                program,
                launched,
                core_dump,
                source_paths: Arc::default(),
                requests,
                events,
            },
            controller: Some(controller),
            shutdown_permit: Some(shutdown_permit),
        })
    }

    #[must_use]
    pub fn handle(&self) -> DebuggerHandle {
        self.handle.clone()
    }

    pub async fn shutdown(mut self) -> Result<()> {
        let (send, mut receive) = oneshot::channel();
        self.shutdown_permit
            .take()
            .ok_or_else(|| Error::internal("the shutdown permit is present"))?
            .send(ControllerMessage::Request(Request::Shutdown {
                reply: send,
            }));

        let replied = timeout(SHUTDOWN_TIMEOUT, async {
            tokio::select! {
                biased;
                replied = &mut receive => Some(replied.ok()),
                () = self.handle.requests.closed() => None,
            }
        })
        .await
        .map_err(|_| Error::ShutdownTimedOut)?;

        if let Some(controller) = self.controller.take() {
            tokio::task::spawn_blocking(move || controller.join())
                .await
                .map_err(|_| Error::BackendThreadPanicked)?
                .map_err(|()| Error::BackendThreadPanicked)?;
        }

        replied
            .unwrap_or_else(|| receive.try_recv().ok())
            .unwrap_or(Err(Error::RequestCancelled))
    }
}

impl Drop for Debugger {
    fn drop(&mut self) {
        if let Some(permit) = self.shutdown_permit.take() {
            let (reply, _) = oneshot::channel();
            permit.send(ControllerMessage::Request(Request::Shutdown { reply }));
        }
    }
}

#[cfg(test)]
mod shutdown_tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    use tokio::sync::{mpsc, watch};

    use super::{ControllerMessage, Debugger, Error, Request, backend};

    fn debugger(
        start: impl FnOnce(mpsc::Receiver<ControllerMessage>) -> JoinHandle<()>,
    ) -> Debugger {
        Debugger::start(Arc::new(PathBuf::from("/test")), |channels| {
            let image = crate::ModuleImage::new(
                PathBuf::from("/test"),
                crate::TargetDescription::X86_64,
                crate::AddressRange {
                    start: crate::ImageAddress::new(0),
                    end: crate::ImageAddress::new(0x100),
                },
                crate::model::ModuleMetadata::default(),
            );
            let (_, program) = watch::channel(Arc::new(image));
            let controller = backend::ControllerJoin::Thread(start(channels.receiver));
            Ok((program, None, controller))
        })
        .expect("start the debugger")
    }

    #[tokio::test]
    async fn a_shutdown_answered_after_its_queue_closed_succeeds() {
        let debugger = debugger(|mut queue| {
            thread::spawn(move || {
                queue.close();
                while let Some(message) = queue.blocking_recv() {
                    if let ControllerMessage::Request(Request::Shutdown { reply }) = message {
                        let _ = reply.send(Ok(()));
                    }
                }
            })
        });
        assert!(matches!(debugger.shutdown().await, Ok(())));
    }

    #[tokio::test]
    async fn a_shutdown_dropped_unanswered_is_cancelled() {
        let debugger = debugger(|mut queue| thread::spawn(move || drop(queue.blocking_recv())));
        assert!(matches!(
            debugger.shutdown().await,
            Err(Error::RequestCancelled)
        ));
    }

    #[tokio::test]
    async fn a_shutdown_after_the_controller_panicked_says_so() {
        let debugger = debugger(|queue| {
            drop(queue);
            thread::spawn(|| panic!("the controller panics"))
        });
        assert!(matches!(
            debugger.shutdown().await,
            Err(Error::BackendThreadPanicked)
        ));
    }

    #[test]
    fn unsupported_v8_layout_surfaces_supported_node_versions() {
        let plain = crate::ModuleImage::new(
            PathBuf::from("/usr/bin/true"),
            crate::TargetDescription::X86_64,
            crate::AddressRange {
                start: crate::ImageAddress::new(0),
                end: crate::ImageAddress::new(0x100),
            },
            crate::model::ModuleMetadata::default(),
        );
        assert_eq!(crate::unsupported_v8_layout(&plain), None);

        let reason =
            "V8 10.2 has no layout in this build of microscope (supported: Node 22, 24, 26)";
        let runtime = microscope_lang_node::V8Runtime {
            version: microscope_lang_node::V8Version {
                major: 10,
                minor: 2,
                build: 154,
                patch: 26,
            },
            node: Err("no node version".into()),
            flags: 0,
            dispatch_table: Ok(None),
            embedded_blob: Err("no blob".into()),
            layout: Err(reason.into()),
            inspector: Err("no inspector".into()),
            tasks: Err("no tasks".into()),
            entry_stack: Err("no entry stack".into()),
        };
        let encoded = runtime.encode().expect("encode V8Runtime");
        let image = crate::ModuleImage::new(
            PathBuf::from("/usr/bin/node18"),
            crate::TargetDescription::X86_64,
            crate::AddressRange {
                start: crate::ImageAddress::new(0),
                end: crate::ImageAddress::new(0x100),
            },
            crate::model::ModuleMetadata {
                extensions: vec![(microscope_lang_node::EXTENSION_TAG, encoded)],
                ..crate::model::ModuleMetadata::default()
            },
        );
        assert_eq!(
            crate::unsupported_v8_layout(&image).as_deref(),
            Some(reason)
        );
    }

    #[test]
    fn default_event_capacity_absorbs_macos_startup_module_burst() {
        // macOS Python processes load 300+ system dylibs before the first stop;
        // the default broadcast capacity must absorb a 512-event burst without lagging.
        let (tx, mut rx) = tokio::sync::broadcast::channel::<u32>(super::EVENT_CAPACITY);
        for i in 0..512_u32 {
            let _ = tx.send(i);
        }
        assert_eq!(rx.try_recv(), Ok(0));
    }

    #[test]
    fn python_version_from_path_parses_legacy_python_paths() {
        assert_eq!(
            crate::python_version_from_path(std::path::Path::new("/usr/bin/python3.10")).as_deref(),
            Some("3.10")
        );
        assert_eq!(
            crate::python_version_from_path(std::path::Path::new("/usr/lib/libpython3.9.so.1.0"))
                .as_deref(),
            Some("3.9")
        );
        assert_eq!(
            crate::python_version_from_path(std::path::Path::new(
                "/opt/cpython-3.11.17-linux-x86_64-gnu/bin/python3"
            ))
            .as_deref(),
            Some("3.11")
        );
        assert_eq!(
            crate::python_version_from_path(std::path::Path::new("/usr/bin/python3")),
            None
        );
    }
}
