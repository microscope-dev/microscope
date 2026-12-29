use std::sync::Arc;

use tokio::sync::oneshot;

use super::{
    Breakpoint, BreakpointId, BreakpointOptions, BreakpointSpec, CatchPhase, Catchpoint,
    CatchpointId, ExceptionDisposition, ExceptionStops, ExecutionId, GlobalVariableQuery,
    HitCondition, LaunchOptions, Numbers, ProcessId, Renderer, ResumeScope, SignalPolicy,
    StateSnapshot, StepKind, StepTarget, StopId, TypeViews, ValueChildQuery, VariableQuery,
    ViewCheck, ViewExplanation, VisualizerInputs, WatchAccess, WatchTarget, Watchpoint,
    WatchpointId, WatchpointOptions, WatchpointSpec,
};
use crate::{
    AddressDescription, Backtrace, Error, ExecutionContext, ExecutionLocation, GlobalVariablePage,
    LoadedModule, LoadedModuleSnapshot, RegisterSnapshot, Result, StackFrame, StackFrameId,
    ValueChildPage, ValueChildrenReference, VariableSnapshot, VirtualAddress,
};

pub type Reply<T> = oneshot::Sender<Result<T>>;

/// Single FIFO request envelope carried on the controller's `mpsc` channel.
///
/// Categorizing requests inside one channel preserves causal ordering (for example
/// `AddBreakpoint` / `SelectFrame` / `SetViews` before `Continue`) and queue-jumping
/// preemption while allowing exhaustive dispatch for live vs. post-mortem sessions.
pub enum Request {
    /// Read-only inspection of the current stop, loaded modules, views, or signal policy.
    Inspect(InspectRequest),
    /// Session-scoped configuration and selection valid on both live and post-mortem targets.
    SessionConfig(ConfigRequest),
    /// Live process control, trap mutations, and target memory writes (rejected on core dumps).
    Control(ControlRequest),
    /// Full session state snapshot.
    Snapshot { reply: Reply<StateSnapshot> },
    /// Orderly session shutdown.
    Shutdown { reply: Reply<()> },
}

pub enum InspectRequest {
    ReadMemory {
        process_id: ProcessId,
        stop_id: StopId,
        address: VirtualAddress,
        byte_count: u64,
        reply: Reply<crate::MemoryRead>,
    },
    LoadedModule {
        reply: Reply<LoadedModule>,
    },
    LoadedModules {
        reply: Reply<LoadedModuleSnapshot>,
    },
    LoadedScripts {
        reply: Reply<Arc<[Arc<str>]>>,
    },
    ModuleImage {
        module: crate::ModuleId,
        reply: Reply<Arc<crate::ModuleImage>>,
    },
    Disassemble {
        query: crate::DisassemblyQuery,
        stop_id: StopId,
        context: ExecutionContext,
        reply: Reply<crate::Disassembly>,
    },
    DescribeAddress {
        stop_id: StopId,
        address: VirtualAddress,
        reply: Reply<AddressDescription>,
    },
    StoppedLocation {
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
        reply: Reply<ExecutionLocation>,
    },
    Tasks {
        stop_id: StopId,
        from: Option<crate::TaskCursor>,
        limit: usize,
        program_only: bool,
        reply: Reply<crate::TaskPage>,
    },
    StoppedSelection {
        reply: Reply<crate::StoppedSelection>,
    },
    Backtrace {
        stop_id: StopId,
        context: ExecutionContext,
        reply: Reply<Backtrace>,
    },
    Registers {
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
        reply: Reply<RegisterSnapshot>,
    },
    StepTargets {
        stop_id: StopId,
        context: ExecutionContext,
        reply: Reply<Arc<[StepTarget]>>,
    },
    Variables {
        query: VariableQuery,
        limits: crate::InspectionLimits,
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
        reply: Reply<VariableSnapshot>,
    },
    /// Dual-mode evaluation: `EvaluationMode::Assign` is accepted on post-mortem targets
    /// for pure expressions (e.g. DAP Debug Console `1 + 1`) and rejects actual mutations
    /// with `ExpressionErrorKind::Mode`.
    Evaluate {
        expression: crate::Expression,
        mode: crate::EvaluationMode,
        limits: crate::InspectionLimits,
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
        reply: Reply<crate::Evaluation>,
    },
    ExpressionType {
        expression: crate::Expression,
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
        reply: Reply<crate::TypeInfo>,
    },
    Dereference {
        reference: Box<crate::DereferenceReference>,
        limits: crate::InspectionLimits,
        reply: Reply<crate::DereferencedValue>,
    },
    ValueChildren {
        reference: Arc<ValueChildrenReference>,
        query: ValueChildQuery,
        limits: crate::InspectionLimits,
        reply: Reply<ValueChildPage>,
    },
    VisualizerInputs {
        reference: Arc<crate::VisualizerReference>,
        limits: crate::InspectionLimits,
        reply: Reply<VisualizerInputs>,
    },
    Numbers {
        reference: Arc<ValueChildrenReference>,
        start: u64,
        count: Option<u64>,
        most_bytes: u64,
        reply: Reply<Option<Numbers>>,
    },
    Renderers {
        reply: Reply<Arc<[Arc<Renderer>]>>,
    },
    Globals {
        query: GlobalVariableQuery,
        reply: Reply<GlobalVariablePage>,
    },
    ExplainView {
        expression: crate::Expression,
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
        reply: Reply<ViewExplanation>,
    },
    RecordKernels {
        expression: crate::Expression,
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
        reply: Reply<Vec<String>>,
    },
    ExplainType {
        name: String,
        reply: Reply<Vec<TypeViews>>,
    },
    CheckViews {
        reply: Reply<ViewCheck>,
    },
    SignalPolicy {
        signal: u64,
        reply: Reply<SignalPolicy>,
    },
}

pub enum ConfigRequest {
    SetViews {
        views: Arc<crate::view::ViewSet>,
        reply: Reply<()>,
    },
    EnableViews {
        enabled: bool,
        reply: Reply<()>,
    },
    SetStepRuntime {
        runtime: crate::StepRuntime,
        reply: Reply<crate::StepRuntime>,
    },
    SetStepSkips {
        skips: crate::StepSkips,
        reply: Reply<()>,
    },
    SelectContext {
        stop_id: StopId,
        context: ExecutionContext,
        reply: Reply<()>,
    },
    SelectFrame {
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
        reply: Reply<StackFrame>,
    },
    SetSignalPolicy {
        signal: u64,
        policy: SignalPolicy,
        reply: Reply<SignalPolicy>,
    },
    SetExceptionStops {
        stops: ExceptionStops,
        reply: Reply<ExceptionStops>,
    },
    SetExecStops {
        stops: bool,
        reply: Reply<bool>,
    },
}

pub enum ControlRequest {
    AddBreakpoint {
        spec: BreakpointSpec,
        options: Box<BreakpointOptions>,
        reply: Reply<Breakpoint>,
    },
    SetBreakpointHitCondition {
        id: BreakpointId,
        hit_condition: Option<HitCondition>,
        reply: Reply<Breakpoint>,
    },
    SetBreakpointCondition {
        id: BreakpointId,
        condition: Option<crate::Condition>,
        reply: Reply<Breakpoint>,
    },
    SetBreakpointLogMessage {
        id: BreakpointId,
        log_message: Option<crate::LogMessage>,
        reply: Reply<Breakpoint>,
    },
    SetBreakpointEnabled {
        id: BreakpointId,
        enabled: bool,
        reply: Reply<Breakpoint>,
    },
    RemoveBreakpoint {
        id: BreakpointId,
        reply: Reply<Breakpoint>,
    },
    RemoveAllBreakpoints {
        reply: Reply<Arc<[Breakpoint]>>,
    },
    ResolveWatchTarget {
        expression: crate::Expression,
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
        reply: Reply<WatchTarget>,
    },
    AddWatchpoint {
        spec: WatchpointSpec,
        access: WatchAccess,
        options: WatchpointOptions,
        reply: Reply<Watchpoint>,
    },
    SetWatchpointHitCondition {
        id: WatchpointId,
        hit_condition: Option<HitCondition>,
        reply: Reply<Watchpoint>,
    },
    SetWatchpointCondition {
        id: WatchpointId,
        condition: Option<crate::Condition>,
        reply: Reply<Watchpoint>,
    },
    SetWatchpointEnabled {
        id: WatchpointId,
        enabled: bool,
        reply: Reply<Watchpoint>,
    },
    RemoveWatchpoint {
        id: WatchpointId,
        reply: Reply<Watchpoint>,
    },
    RemoveAllWatchpoints {
        reply: Reply<Arc<[Watchpoint]>>,
    },
    AddCatchpoint {
        calls: Arc<[crate::syscalls::SyscallId]>,
        phase: CatchPhase,
        condition: Option<crate::Condition>,
        reply: Reply<Catchpoint>,
    },
    RemoveCatchpoint {
        id: CatchpointId,
        reply: Reply<Catchpoint>,
    },
    Launch {
        options: Box<LaunchOptions>,
        reply: Reply<ExecutionId>,
    },
    Attach {
        process_id: ProcessId,
        observe: bool,
        reply: Reply<StopId>,
    },
    LaunchByExec {
        process_id: ProcessId,
        stop_at_entry: bool,
        release: Box<dyn FnOnce() + Send>,
        reply: Reply<ExecutionId>,
    },
    Continue {
        process_id: ProcessId,
        stop_id: StopId,
        scope: ResumeScope,
        exception: ExceptionDisposition,
        reply: Reply<ExecutionId>,
    },
    Step {
        process_id: ProcessId,
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
        kind: StepKind,
        call: Option<VirtualAddress>,
        scope: ResumeScope,
        exception: ExceptionDisposition,
        reply: Reply<ExecutionId>,
    },
    Advance {
        process_id: ProcessId,
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
        spec: BreakpointSpec,
        scope: ResumeScope,
        exception: ExceptionDisposition,
        reply: Reply<ExecutionId>,
    },
    Jump {
        process_id: ProcessId,
        stop_id: StopId,
        context: ExecutionContext,
        spec: BreakpointSpec,
        reply: Reply<ExecutionId>,
    },
    Pause {
        process_id: ProcessId,
        reply: Reply<ExecutionId>,
    },
    WriteMemory {
        process_id: ProcessId,
        stop_id: StopId,
        address: VirtualAddress,
        bytes: Arc<[u8]>,
        reply: Reply<u64>,
    },
    EvaluateCall {
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
        expression: Arc<str>,
        reply: Reply<crate::RuntimeEvalResult>,
    },
    Kill {
        reply: Reply<()>,
    },
    Terminate {
        reply: Reply<()>,
    },
    ReleaseOnShutdown {
        reply: Reply<()>,
    },
}

fn reject<T>(reply: Reply<T>) {
    let _ = reply.send(Err(Error::PostMortemTarget));
}

impl ControlRequest {
    /// Exhaustively rejects every live-only control request on post-mortem targets.
    pub fn reject_post_mortem(self) {
        match self {
            Self::AddBreakpoint { reply, .. }
            | Self::RemoveBreakpoint { reply, .. }
            | Self::SetBreakpointEnabled { reply, .. }
            | Self::SetBreakpointHitCondition { reply, .. }
            | Self::SetBreakpointCondition { reply, .. }
            | Self::SetBreakpointLogMessage { reply, .. } => reject(reply),
            Self::RemoveAllBreakpoints { reply } => reject(reply),
            Self::ResolveWatchTarget { reply, .. } => reject(reply),
            Self::AddWatchpoint { reply, .. }
            | Self::RemoveWatchpoint { reply, .. }
            | Self::SetWatchpointEnabled { reply, .. }
            | Self::SetWatchpointHitCondition { reply, .. }
            | Self::SetWatchpointCondition { reply, .. } => reject(reply),
            Self::RemoveAllWatchpoints { reply } => reject(reply),
            Self::AddCatchpoint { reply, .. } | Self::RemoveCatchpoint { reply, .. } => {
                reject(reply);
            }
            Self::Launch { reply, .. }
            | Self::LaunchByExec { reply, .. }
            | Self::Continue { reply, .. }
            | Self::Step { reply, .. }
            | Self::Advance { reply, .. }
            | Self::Jump { reply, .. }
            | Self::Pause { reply, .. } => reject(reply),
            Self::Attach { reply, .. } => reject(reply),
            Self::WriteMemory { reply, .. } => reject(reply),
            Self::EvaluateCall { reply, .. } => reject(reply),
            Self::Kill { reply }
            | Self::Terminate { reply }
            | Self::ReleaseOnShutdown { reply } => reject(reply),
        }
    }

    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Launch { options, .. } => format!("launch {:?}", options.arguments),
            Self::Attach { process_id, .. } => format!("attach {process_id}"),
            Self::LaunchByExec {
                process_id,
                stop_at_entry,
                ..
            } => format!("launch by exec {process_id}, stop at entry {stop_at_entry}"),
            Self::Continue {
                stop_id,
                scope,
                exception,
                ..
            } => format!("continue {stop_id:?} {scope:?} {exception:?}"),
            Self::Step {
                stop_id,
                context,
                frame,
                kind,
                call,
                scope,
                exception,
                ..
            } => format!(
                "step {kind:?}{} {stop_id:?} {context:?} {frame:?} {scope:?} {exception:?}",
                call.map(|call| format!(" into the call at {call}"))
                    .unwrap_or_default()
            ),
            Self::Advance {
                stop_id,
                context,
                frame,
                spec,
                scope,
                exception,
                ..
            } => format!(
                "advance to {spec:?} {stop_id:?} {context:?} {frame:?} {scope:?} {exception:?}"
            ),
            Self::Jump {
                stop_id,
                context,
                spec,
                ..
            } => format!("jump to {spec:?} {stop_id:?} {context:?}"),
            Self::Pause { process_id, .. } => format!("pause {process_id}"),
            Self::AddBreakpoint { spec, .. } => format!("add breakpoint {spec:?}"),
            Self::SetBreakpointEnabled { id, enabled, .. } => {
                format!("set {id:?} enabled {enabled}")
            }
            Self::RemoveBreakpoint { id, .. } => format!("remove breakpoint {id:?}"),
            Self::SetBreakpointCondition { id, .. } => format!("set condition of {id:?}"),
            Self::SetBreakpointHitCondition { id, .. } => format!("set hit condition of {id:?}"),
            Self::SetBreakpointLogMessage { id, .. } => format!("set log message of {id:?}"),
            Self::AddWatchpoint { spec, access, .. } => {
                format!("add watchpoint {spec:?} {access:?}")
            }
            Self::SetWatchpointCondition { id, .. } => format!("set condition of {id:?}"),
            Self::SetWatchpointHitCondition { id, .. } => format!("set hit condition of {id:?}"),
            Self::SetWatchpointEnabled { id, enabled, .. } => {
                format!("set {id:?} enabled {enabled}")
            }
            Self::RemoveWatchpoint { id, .. } => format!("remove watchpoint {id:?}"),
            Self::WriteMemory {
                stop_id,
                address,
                bytes,
                ..
            } => format!("write {} bytes at {address} {stop_id:?}", bytes.len()),
            Self::ReleaseOnShutdown { .. } => "release on shutdown".to_owned(),
            Self::RemoveAllBreakpoints { .. } => "remove all breakpoints".to_owned(),
            Self::ResolveWatchTarget { .. } => "resolve watch target".to_owned(),
            Self::RemoveAllWatchpoints { .. } => "remove all watchpoints".to_owned(),
            Self::AddCatchpoint { calls, phase, .. } => {
                format!("add catchpoint {phase:?} {} calls", calls.len())
            }
            Self::RemoveCatchpoint { id, .. } => format!("remove catchpoint {id:?}"),
            Self::Kill { .. } => "kill".to_owned(),
            Self::Terminate { .. } => "terminate".to_owned(),
            Self::EvaluateCall { expression, .. } => format!("evaluate call `{expression}`"),
        }
    }
}

impl ConfigRequest {
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::SetViews { .. } => "set views".to_owned(),
            Self::EnableViews { enabled, .. } => format!("enable views {enabled}"),
            Self::SetStepRuntime { runtime, .. } => format!("step runtime {runtime:?}"),
            Self::SetStepSkips { skips, .. } => format!("step skips {:?}", skips.patterns()),
            Self::SelectContext { context, .. } => format!("select {context}"),
            Self::SelectFrame { .. } => "select frame".to_owned(),
            Self::SetSignalPolicy { signal, policy, .. } => {
                format!("set signal policy {signal} {policy:?}")
            }
            Self::SetExceptionStops { stops, .. } => format!("set exception stops {stops:?}"),
            Self::SetExecStops { stops, .. } => format!("set exec stops {stops}"),
        }
    }
}

impl InspectRequest {
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::ReadMemory { .. } => "read memory".to_owned(),
            Self::LoadedModule { .. } => "loaded module".to_owned(),
            Self::LoadedModules { .. } => "loaded modules".to_owned(),
            Self::LoadedScripts { .. } => "loaded scripts".to_owned(),
            Self::ModuleImage { .. } => "module image".to_owned(),
            Self::Disassemble { .. } => "disassemble".to_owned(),
            Self::DescribeAddress { .. } => "describe address".to_owned(),
            Self::StoppedLocation { .. } => "stopped location".to_owned(),
            Self::Tasks { stop_id, from, .. } => format!("tasks {stop_id:?} from {from:?}"),
            Self::StoppedSelection { .. } => "stopped selection".to_owned(),
            Self::Backtrace { .. } => "backtrace".to_owned(),
            Self::Registers { .. } => "registers".to_owned(),
            Self::StepTargets { .. } => "step targets".to_owned(),
            Self::Variables { .. } => "variables".to_owned(),
            Self::Evaluate { expression, .. } => format!("evaluate `{}`", expression.text()),
            Self::ExpressionType { expression, .. } => format!("type of `{}`", expression.text()),
            Self::Dereference { .. } => "dereference".to_owned(),
            Self::ValueChildren { .. } => "value children".to_owned(),
            Self::VisualizerInputs { .. } => "visualizer inputs".to_owned(),
            Self::Numbers { .. } => "numbers".to_owned(),
            Self::Renderers { .. } => "renderers".to_owned(),
            Self::Globals { .. } => "globals".to_owned(),
            Self::ExplainView { expression, .. } => {
                format!("explain the view of `{}`", expression.text())
            }
            Self::RecordKernels { expression, .. } => {
                format!("record the kernels of `{}`", expression.text())
            }
            Self::ExplainType { name, .. } => format!("explain the views of `{name}`"),
            Self::CheckViews { .. } => "check views".to_owned(),
            Self::SignalPolicy { .. } => "signal policy".to_owned(),
        }
    }
}

impl Request {
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Inspect(inspect) => inspect.describe(),
            Self::SessionConfig(config) => config.describe(),
            Self::Control(control) => control.describe(),
            Self::Snapshot { .. } => "snapshot".to_owned(),
            Self::Shutdown { .. } => "shutdown".to_owned(),
        }
    }
}
