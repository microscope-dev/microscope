//! Deterministic simulation testing harness for Microscope's Linux debugging engine.

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::unwrap_used
)]

macro_rules! record {
    ($($argument:tt)*) => {{
        $crate::record!($($argument)*);
    }};
}

pub use microscope_core::*;
pub use microscope_data::{capture, object, sanitize, symbols, syscalls, view as capture_view};
pub use microscope_debuginfo::{
    CodeInstance, Function, ModuleImage, Symbol, ThreadLocal, cache, debug_info, disassembly,
    image, model, unwind,
};
pub use microscope_engine::{
    Breakpoint, BreakpointHit, BreakpointId, BreakpointOptions, CatchPhase, Catchpoint,
    CatchpointId, ConditionOwner, CoreDumpInfo, CoreDumpOptions, CoreModule, CoreModuleState,
    DebuggerEvent, DebuggerHandle, ExceptionDisposition, ExceptionInfo, ExecutionId, ExitStatus,
    FollowMode, FollowPolicy, FramePresentation, GlobalVariableQuery, HitComparison, HitCondition,
    InferiorState, InvalidatedWatchpoint, LanguageException, LaunchOptions, LogPart,
    MAX_DRAWING_BYTES, ModuleIdentity, NameMatch, NamedProcess, Numbers, PendingBreakpointLocation,
    ProcessId, ResolvedBreakpointLocation, ResumeScope, SignalPolicy, StateSnapshot, StepTarget,
    StopContext, StopReason, StopScope, StopView, SyscallStop, TaskEnding, ThreadSnapshot,
    ThreadState, TypeViews, ValueChildQuery, ViewCandidate, ViewCheck, ViewExplanation,
    VisualizerBinding, VisualizerInput, VisualizerInputs, VisualizerValue, WatchScope, WatchTarget,
    Watchpoint, WatchpointCapabilities, WatchpointHit, WatchpointId, WatchpointInvalidation,
    WatchpointOptions, WatchpointSpec, profiler, protocol,
};
pub use microscope_eval::{
    Condition, Evaluation, EvaluationMode, Expression, LogMessage, LogSegment, ViewFileError,
    condition, eval, view, view_files,
};
pub use microscope_runtimes::{ExceptionStops, runtime_model};

#[cfg(test)]
pub mod native_tracee;
pub mod sim;
pub mod sim_edge;

pub mod backend {
    #[cfg(test)]
    pub use crate::native_tracee;
    pub use crate::sim_edge;
    pub use microscope_engine::backend::*;
}
