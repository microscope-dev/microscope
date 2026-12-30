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
use crate::inspect::presentation::Views;
use crate::target::signals::{Signal, SignalPolicies};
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

macro_rules! rpc_requests {
    (
        pub enum $name:ident {
            $(
                $(#[$meta:meta])*
                $variant:ident {
                    $( $field:ident : $ty:ty ),* $(,)?
                } -> $reply:ty
                => $describe_pat:pat => $describe_expr:expr
            ),* $(,)?
        }
    ) => {
        pub enum $name {
            $(
                $(#[$meta])*
                $variant {
                    $( $field: $ty, )*
                    reply: Reply<$reply>,
                },
            )*
        }

        impl $name {
            #[must_use]
            pub fn describe(&self) -> String {
                match self {
                    $(
                        $describe_pat => $describe_expr,
                    )*
                }
            }
        }
    };

    (
        reject_post_mortem;
        pub enum $name:ident {
            $(
                $(#[$meta:meta])*
                $variant:ident {
                    $( $field:ident : $ty:ty ),* $(,)?
                } -> $reply:ty
                => $describe_pat:pat => $describe_expr:expr
            ),* $(,)?
        }
    ) => {
        rpc_requests! {
            pub enum $name {
                $(
                    $(#[$meta])*
                    $variant { $( $field : $ty ),* } -> $reply
                    => $describe_pat => $describe_expr,
                )*
            }
        }

        impl $name {
            /// Exhaustively rejects every live-only control request on post-mortem targets.
            pub fn reject_post_mortem(self) {
                match self {
                    $(
                        Self::$variant { reply, .. } => reject(reply),
                    )*
                }
            }
        }
    };
}

rpc_requests! {
    pub enum InspectRequest {
        ReadMemory {
            process_id: ProcessId,
            stop_id: StopId,
            address: VirtualAddress,
            byte_count: u64,
        } -> crate::MemoryRead
            => Self::ReadMemory { .. } => "read memory".to_owned(),
        LoadedModule {} -> LoadedModule
            => Self::LoadedModule { .. } => "loaded module".to_owned(),
        LoadedModules {} -> LoadedModuleSnapshot
            => Self::LoadedModules { .. } => "loaded modules".to_owned(),
        LoadedScripts {} -> Arc<[Arc<str>]>
            => Self::LoadedScripts { .. } => "loaded scripts".to_owned(),
        ModuleImage {
            module: crate::ModuleId,
        } -> Arc<crate::ModuleImage>
            => Self::ModuleImage { .. } => "module image".to_owned(),
        Disassemble {
            query: crate::DisassemblyQuery,
            stop_id: StopId,
            context: ExecutionContext,
        } -> crate::Disassembly
            => Self::Disassemble { .. } => "disassemble".to_owned(),
        DescribeAddress {
            stop_id: StopId,
            address: VirtualAddress,
        } -> AddressDescription
            => Self::DescribeAddress { .. } => "describe address".to_owned(),
        StoppedLocation {
            stop_id: StopId,
            context: ExecutionContext,
            frame: StackFrameId,
        } -> ExecutionLocation
            => Self::StoppedLocation { .. } => "stopped location".to_owned(),
        Tasks {
            stop_id: StopId,
            from: Option<crate::TaskCursor>,
            limit: usize,
            program_only: bool,
        } -> crate::TaskPage
            => Self::Tasks { stop_id, from, .. } => format!("tasks {stop_id:?} from {from:?}"),
        StoppedSelection {} -> crate::StoppedSelection
            => Self::StoppedSelection { .. } => "stopped selection".to_owned(),
        Backtrace {
            stop_id: StopId,
            context: ExecutionContext,
        } -> Backtrace
            => Self::Backtrace { .. } => "backtrace".to_owned(),
        Registers {
            stop_id: StopId,
            context: ExecutionContext,
            frame: StackFrameId,
        } -> RegisterSnapshot
            => Self::Registers { .. } => "registers".to_owned(),
        StepTargets {
            stop_id: StopId,
            context: ExecutionContext,
        } -> Arc<[StepTarget]>
            => Self::StepTargets { .. } => "step targets".to_owned(),
        Variables {
            query: VariableQuery,
            limits: crate::InspectionLimits,
            stop_id: StopId,
            context: ExecutionContext,
            frame: StackFrameId,
        } -> VariableSnapshot
            => Self::Variables { .. } => "variables".to_owned(),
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
        } -> crate::Evaluation
            => Self::Evaluate { expression, .. } => format!("evaluate `{}`", expression.text()),
        ExpressionType {
            expression: crate::Expression,
            stop_id: StopId,
            context: ExecutionContext,
            frame: StackFrameId,
        } -> crate::TypeInfo
            => Self::ExpressionType { expression, .. } => format!("type of `{}`", expression.text()),
        Dereference {
            reference: Box<crate::DereferenceReference>,
            limits: crate::InspectionLimits,
        } -> crate::DereferencedValue
            => Self::Dereference { .. } => "dereference".to_owned(),
        ValueChildren {
            reference: Arc<ValueChildrenReference>,
            query: ValueChildQuery,
            limits: crate::InspectionLimits,
        } -> ValueChildPage
            => Self::ValueChildren { .. } => "value children".to_owned(),
        VisualizerInputs {
            reference: Arc<crate::VisualizerReference>,
            limits: crate::InspectionLimits,
        } -> VisualizerInputs
            => Self::VisualizerInputs { .. } => "visualizer inputs".to_owned(),
        Numbers {
            reference: Arc<ValueChildrenReference>,
            start: u64,
            count: Option<u64>,
            most_bytes: u64,
        } -> Option<Numbers>
            => Self::Numbers { .. } => "numbers".to_owned(),
        Renderers {} -> Arc<[Arc<Renderer>]>
            => Self::Renderers { .. } => "renderers".to_owned(),
        Globals {
            query: GlobalVariableQuery,
        } -> GlobalVariablePage
            => Self::Globals { .. } => "globals".to_owned(),
        ExplainView {
            expression: crate::Expression,
            stop_id: StopId,
            context: ExecutionContext,
            frame: StackFrameId,
        } -> ViewExplanation
            => Self::ExplainView { expression, .. } => format!("explain the view of `{}`", expression.text()),
        RecordKernels {
            expression: crate::Expression,
            stop_id: StopId,
            context: ExecutionContext,
            frame: StackFrameId,
        } -> Vec<String>
            => Self::RecordKernels { expression, .. } => format!("record the kernels of `{}`", expression.text()),
        ExplainType {
            name: String,
        } -> Vec<TypeViews>
            => Self::ExplainType { name, .. } => format!("explain the views of `{name}`"),
        CheckViews {} -> ViewCheck
            => Self::CheckViews { .. } => "check views".to_owned(),
        SignalPolicy {
            signal: u64,
        } -> SignalPolicy
            => Self::SignalPolicy { .. } => "signal policy".to_owned(),
    }
}

rpc_requests! {
    pub enum ConfigRequest {
        SetViews {
            views: Arc<crate::view::ViewSet>,
        } -> ()
            => Self::SetViews { .. } => "set views".to_owned(),
        EnableViews {
            enabled: bool,
        } -> ()
            => Self::EnableViews { enabled, .. } => format!("enable views {enabled}"),
        SetStepRuntime {
            runtime: crate::StepRuntime,
        } -> crate::StepRuntime
            => Self::SetStepRuntime { runtime, .. } => format!("step runtime {runtime:?}"),
        SetStepSkips {
            skips: crate::StepSkips,
        } -> ()
            => Self::SetStepSkips { skips, .. } => format!("step skips {:?}", skips.patterns()),
        SelectContext {
            stop_id: StopId,
            context: ExecutionContext,
        } -> ()
            => Self::SelectContext { context, .. } => format!("select {context}"),
        SelectFrame {
            stop_id: StopId,
            context: ExecutionContext,
            frame: StackFrameId,
        } -> StackFrame
            => Self::SelectFrame { .. } => "select frame".to_owned(),
        SetSignalPolicy {
            signal: u64,
            policy: SignalPolicy,
        } -> SignalPolicy
            => Self::SetSignalPolicy { signal, policy, .. } => format!("set signal policy {signal} {policy:?}"),
        SetExceptionStops {
            stops: ExceptionStops,
        } -> ExceptionStops
            => Self::SetExceptionStops { stops, .. } => format!("set exception stops {stops:?}"),
        SetExecStops {
            stops: bool,
        } -> bool
            => Self::SetExecStops { stops, .. } => format!("set exec stops {stops}"),
    }
}

rpc_requests! {
    reject_post_mortem;
    pub enum ControlRequest {
        AddBreakpoint {
            spec: BreakpointSpec,
            options: Box<BreakpointOptions>,
        } -> Breakpoint
            => Self::AddBreakpoint { spec, .. } => format!("add breakpoint {spec:?}"),
        SetBreakpointHitCondition {
            id: BreakpointId,
            hit_condition: Option<HitCondition>,
        } -> Breakpoint
            => Self::SetBreakpointHitCondition { id, .. } => format!("set hit condition of {id:?}"),
        SetBreakpointCondition {
            id: BreakpointId,
            condition: Option<crate::Condition>,
        } -> Breakpoint
            => Self::SetBreakpointCondition { id, .. } => format!("set condition of {id:?}"),
        SetBreakpointLogMessage {
            id: BreakpointId,
            log_message: Option<crate::LogMessage>,
        } -> Breakpoint
            => Self::SetBreakpointLogMessage { id, .. } => format!("set log message of {id:?}"),
        SetBreakpointEnabled {
            id: BreakpointId,
            enabled: bool,
        } -> Breakpoint
            => Self::SetBreakpointEnabled { id, enabled, .. } => format!("set {id:?} enabled {enabled}"),
        RemoveBreakpoint {
            id: BreakpointId,
        } -> Breakpoint
            => Self::RemoveBreakpoint { id, .. } => format!("remove breakpoint {id:?}"),
        RemoveAllBreakpoints {} -> Arc<[Breakpoint]>
            => Self::RemoveAllBreakpoints { .. } => "remove all breakpoints".to_owned(),
        ResolveWatchTarget {
            expression: crate::Expression,
            stop_id: StopId,
            context: ExecutionContext,
            frame: StackFrameId,
        } -> WatchTarget
            => Self::ResolveWatchTarget { .. } => "resolve watch target".to_owned(),
        AddWatchpoint {
            spec: WatchpointSpec,
            access: WatchAccess,
            options: WatchpointOptions,
        } -> Watchpoint
            => Self::AddWatchpoint { spec, access, .. } => format!("add watchpoint {spec:?} {access:?}"),
        SetWatchpointHitCondition {
            id: WatchpointId,
            hit_condition: Option<HitCondition>,
        } -> Watchpoint
            => Self::SetWatchpointHitCondition { id, .. } => format!("set hit condition of {id:?}"),
        SetWatchpointCondition {
            id: WatchpointId,
            condition: Option<crate::Condition>,
        } -> Watchpoint
            => Self::SetWatchpointCondition { id, .. } => format!("set condition of {id:?}"),
        SetWatchpointEnabled {
            id: WatchpointId,
            enabled: bool,
        } -> Watchpoint
            => Self::SetWatchpointEnabled { id, enabled, .. } => format!("set {id:?} enabled {enabled}"),
        RemoveWatchpoint {
            id: WatchpointId,
        } -> Watchpoint
            => Self::RemoveWatchpoint { id, .. } => format!("remove watchpoint {id:?}"),
        RemoveAllWatchpoints {} -> Arc<[Watchpoint]>
            => Self::RemoveAllWatchpoints { .. } => "remove all watchpoints".to_owned(),
        AddCatchpoint {
            calls: Arc<[crate::syscalls::SyscallId]>,
            phase: CatchPhase,
            condition: Option<crate::Condition>,
        } -> Catchpoint
            => Self::AddCatchpoint { calls, phase, .. } => format!("add catchpoint {phase:?} {} calls", calls.len()),
        RemoveCatchpoint {
            id: CatchpointId,
        } -> Catchpoint
            => Self::RemoveCatchpoint { id, .. } => format!("remove catchpoint {id:?}"),
        Launch {
            options: Box<LaunchOptions>,
        } -> ExecutionId
            => Self::Launch { options, .. } => format!("launch {:?}", options.arguments),
        Attach {
            process_id: ProcessId,
            observe: bool,
        } -> StopId
            => Self::Attach { process_id, .. } => format!("attach {process_id}"),
        LaunchByExec {
            process_id: ProcessId,
            stop_at_entry: bool,
            release: Box<dyn FnOnce() + Send>,
        } -> ExecutionId
            => Self::LaunchByExec { process_id, stop_at_entry, .. } => format!("launch by exec {process_id}, stop at entry {stop_at_entry}"),
        Continue {
            process_id: ProcessId,
            stop_id: StopId,
            scope: ResumeScope,
            exception: ExceptionDisposition,
        } -> ExecutionId
            => Self::Continue { stop_id, scope, exception, .. } => format!("continue {stop_id:?} {scope:?} {exception:?}"),
        Step {
            process_id: ProcessId,
            stop_id: StopId,
            context: ExecutionContext,
            frame: StackFrameId,
            kind: StepKind,
            call: Option<VirtualAddress>,
            scope: ResumeScope,
            exception: ExceptionDisposition,
        } -> ExecutionId
            => Self::Step { stop_id, context, frame, kind, call, scope, exception, .. } => format!(
                "step {kind:?}{} {stop_id:?} {context:?} {frame:?} {scope:?} {exception:?}",
                call.map(|call| format!(" into the call at {call}"))
                    .unwrap_or_default()
            ),
        Advance {
            process_id: ProcessId,
            stop_id: StopId,
            context: ExecutionContext,
            frame: StackFrameId,
            spec: BreakpointSpec,
            scope: ResumeScope,
            exception: ExceptionDisposition,
        } -> ExecutionId
            => Self::Advance { stop_id, context, frame, spec, scope, exception, .. } => format!(
                "advance to {spec:?} {stop_id:?} {context:?} {frame:?} {scope:?} {exception:?}"
            ),
        Jump {
            process_id: ProcessId,
            stop_id: StopId,
            context: ExecutionContext,
            spec: BreakpointSpec,
        } -> ExecutionId
            => Self::Jump { stop_id, context, spec, .. } => format!("jump to {spec:?} {stop_id:?} {context:?}"),
        Pause {
            process_id: ProcessId,
        } -> ExecutionId
            => Self::Pause { process_id, .. } => format!("pause {process_id}"),
        WriteMemory {
            process_id: ProcessId,
            stop_id: StopId,
            address: VirtualAddress,
            bytes: Arc<[u8]>,
        } -> u64
            => Self::WriteMemory { stop_id, address, bytes, .. } => format!("write {} bytes at {address} {stop_id:?}", bytes.len()),
        EvaluateCall {
            stop_id: StopId,
            context: ExecutionContext,
            frame: StackFrameId,
            expression: Arc<str>,
        } -> crate::RuntimeEvalResult
            => Self::EvaluateCall { expression, .. } => format!("evaluate call `{expression}`"),
        Kill {} -> ()
            => Self::Kill { .. } => "kill".to_owned(),
        Terminate {} -> ()
            => Self::Terminate { .. } => "terminate".to_owned(),
        ReleaseOnShutdown {} -> ()
            => Self::ReleaseOnShutdown { .. } => "release on shutdown".to_owned(),
    }
}

fn reject<T>(reply: Reply<T>) {
    let _ = reply.send(Err(Error::PostMortemTarget));
}

/// Shared session-configuration target implemented by both live `Controller`
/// and post-mortem `PostMortemDriver`.
pub trait SessionConfigSink {
    fn target_os(&self) -> crate::TargetOs;
    fn views_mut(&mut self) -> &mut Views;
    fn step_runtime_mut(&mut self) -> &mut crate::StepRuntime;
    fn step_skips_mut(&mut self) -> &mut crate::StepSkips;
    fn signals_mut(&mut self) -> &mut SignalPolicies;
    fn exception_stops_mut(&mut self) -> &mut ExceptionStops;
    fn exec_stops_mut(&mut self) -> &mut bool;
    fn select_context(&mut self, stop_id: StopId, context: ExecutionContext) -> Result<()>;
    fn select_frame(
        &mut self,
        stop_id: StopId,
        context: ExecutionContext,
        frame: StackFrameId,
    ) -> Result<StackFrame>;

    fn on_views_updated(&mut self, _views: &Arc<crate::view::ViewSet>) {}
    fn on_views_enabled(&mut self, _enabled: bool) {}
    fn on_step_runtime(&mut self, _runtime: crate::StepRuntime) {}
    fn on_step_skips(&mut self, _skips: &crate::StepSkips) {}
    fn on_signal_policy(&mut self, _signal: Signal, _policy: SignalPolicy) {}
}

impl ConfigRequest {
    /// Applies a session-configuration request to any live or post-mortem driver.
    pub(crate) fn apply(self, sink: &mut impl SessionConfigSink) {
        match self {
            Self::SetViews { views, reply } => {
                sink.on_views_updated(&views);
                sink.views_mut().replace(views);
                let _ = reply.send(Ok(()));
            }
            Self::EnableViews { enabled, reply } => {
                sink.on_views_enabled(enabled);
                sink.views_mut().enabled = enabled;
                let _ = reply.send(Ok(()));
            }
            Self::SetStepRuntime { runtime, reply } => {
                sink.on_step_runtime(runtime);
                let _ = reply.send(Ok(std::mem::replace(sink.step_runtime_mut(), runtime)));
            }
            Self::SetStepSkips { skips, reply } => {
                sink.on_step_skips(&skips);
                *sink.step_skips_mut() = skips;
                let _ = reply.send(Ok(()));
            }
            Self::SelectContext {
                stop_id,
                context,
                reply,
            } => {
                let result = sink.select_context(stop_id, context);
                let _ = reply.send(result);
            }
            Self::SelectFrame {
                stop_id,
                context,
                frame,
                reply,
            } => {
                let result = sink.select_frame(stop_id, context, frame);
                let _ = reply.send(result);
            }
            Self::SetSignalPolicy {
                signal,
                policy,
                reply,
            } => {
                let os = sink.target_os();
                let _ = reply.send(Signal::from_code_for(os, signal).map_or_else(
                    || Err(Error::UnknownSignal(signal)),
                    |signal| {
                        sink.on_signal_policy(signal, policy);
                        Ok(sink.signals_mut().set(signal, policy))
                    },
                ));
            }
            Self::SetExceptionStops { stops, reply } => {
                let _ = reply.send(Ok(std::mem::replace(sink.exception_stops_mut(), stops)));
            }
            Self::SetExecStops { stops, reply } => {
                let _ = reply.send(Ok(std::mem::replace(sink.exec_stops_mut(), stops)));
            }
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
