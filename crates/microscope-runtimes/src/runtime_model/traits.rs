//! Core [`RuntimeModel`] interface and its seven dyn-compatible capability
//! sub-traits.
//!
//! Each language or async runtime implements [`RuntimeModel`] plus only the
//! capability traits it actually supports, eliminating cross-language no-op
//! stubs.

use std::sync::Arc;

use microscope_core::inspection::InspectionBudget;
use microscope_core::{
    AddressRange, CodeRole, ImageAddress, RecordedFrame, StackFrame, StackSegment, ThreadId,
    TypeReference, VirtualAddress,
};
use microscope_debuginfo::unwind::RegisterFile;

use super::{
    AssignedBinding, CodeFrame, Crossing, DescribedFrame, Driven, DrivenFuture, DynamicValue,
    FrameReplacer, InterpretedChild, InterpretedComputed, InterpretedFailure, InterpretedFrame,
    InterpretedFrameRef, InterpretedHandle, InterpretedLocal, InterpretedName, InterpretedOperand,
    InterpretedPlace, InterpretedSlot, InterpretedStacks, InterpretedStep, InterpretedStepOutcome,
    InterpretedWatch, LiveFrames, LiveThread, ObjectTypes, Partial, RuntimeAgent, RuntimeException,
    RuntimeHook, RuntimeSignals, RuntimeStop, SampledCodeFrame, SampledFrame, StartedTask,
    StoredValue, TaskContext, TaskEnd, TaskEntries, TaskPage, TaskRef, TaskStarter, ThreadActivity,
    ThreadHolding, ThreadLabels, WalkedThread,
};

/// Runtime-specific inspection and control interface implemented per detected
/// language or async runtime (Go, Rust, Tokio, Python, Node).
///
/// Shared signal, exception, source-ownership, and dynamic-value hooks live
/// directly on this trait; optional runtime capabilities are exposed through
/// the seven `Option<&dyn ...>` capability accessors.
pub trait RuntimeModel: Send + Sync + std::fmt::Debug {
    fn signals(&self) -> RuntimeSignals {
        RuntimeSignals::default()
    }

    fn hooks(&self) -> &[RuntimeHook] {
        &[]
    }

    fn exception(
        &self,
        _stop: &dyn RuntimeStop,
        _hook: ImageAddress,
        _registers: &RegisterFile,
    ) -> Result<RuntimeException, Arc<str>> {
        Err("the runtime reports no exceptions to the debugger".into())
    }

    fn own_source(&self, _path: &std::path::Path) -> bool {
        false
    }

    fn dynamic_value(
        &self,
        _stop: &dyn RuntimeStop,
        _representation: &str,
        _value: StoredValue<'_>,
    ) -> Option<Result<DynamicValue, Arc<str>>> {
        None
    }

    /// Whether two dynamic values are equal, each with its representation.
    fn dynamic_values_equal(
        &self,
        _stop: &dyn RuntimeStop,
        _left: (&str, StoredValue<'_>),
        _right: (&str, StoredValue<'_>),
    ) -> Option<Result<bool, Arc<str>>> {
        None
    }

    fn task_runtime(&self) -> Option<&dyn TaskRuntime> {
        None
    }

    fn stack_switching(&self) -> Option<&dyn StackSwitchingRuntime> {
        None
    }

    fn async_futures(&self) -> Option<&dyn AsyncFutureRuntime> {
        None
    }

    fn interpreted_runtime(&self) -> Option<&dyn InterpretedRuntime> {
        None
    }

    fn jit_code(&self) -> Option<&dyn JitCodeRuntime> {
        None
    }

    fn native_inspector(&self) -> Option<&dyn NativeInspectorRuntime> {
        None
    }

    fn agent(&self) -> Option<&dyn RuntimeAgent> {
        None
    }
}

/// Runtime capability for enumerating and inspecting green threads, async
/// tasks, or worker jobs (Go, Tokio, Node, Python `asyncio`).
pub trait TaskRuntime: Send + Sync + std::fmt::Debug {
    fn task_noun(&self) -> &'static str;

    /// If this runtime cannot enumerate tasks (for example, CPython before 3.14),
    /// returns the user-facing reason.
    fn tasks_unsupported(&self) -> Option<&'static str> {
        None
    }

    fn tasks(
        &self,
        stop: &dyn RuntimeStop,
        start: u64,
        limit: usize,
        program_only: bool,
    ) -> Partial<TaskPage>;

    fn thread_activity(&self, stop: &dyn RuntimeStop, thread: ThreadId) -> ThreadActivity;

    fn current_task(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
    ) -> Result<Option<u64>, Arc<str>> {
        match self.thread_activity(stop, thread) {
            ThreadActivity::Task { number, .. } => Ok(Some(number)),
            ThreadActivity::Unknown(reason) => Err(reason),
            ThreadActivity::Idle | ThreadActivity::Outside => Ok(None),
        }
    }

    fn task_context(
        &self,
        stop: &dyn RuntimeStop,
        task: TaskRef,
    ) -> Result<Option<TaskContext>, Arc<str>>;

    fn task_starters(&self) -> Vec<TaskStarter> {
        Vec::new()
    }

    fn started_task(
        &self,
        _stop: &dyn RuntimeStop,
        _starter: ImageAddress,
        _registers: &RegisterFile,
    ) -> Result<Option<StartedTask>, Arc<str>> {
        Ok(None)
    }

    fn driver_role(&self) -> Option<CodeRole> {
        None
    }

    fn driven(&self, _frame: &StackFrame, _inner: Option<&StackFrame>) -> Option<Driven> {
        None
    }

    fn thread_labels(&self, _stop: &dyn RuntimeStop) -> Partial<Vec<ThreadLabels>> {
        Partial {
            value: Vec::new(),
            gaps: Vec::new(),
        }
    }
}

/// Runtime capability for split/movable stacks and cross-stack unwinding (Go).
pub trait StackSwitchingRuntime: Send + Sync + std::fmt::Debug {
    fn thread_stacks(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
    ) -> Result<Vec<(std::ops::Range<u64>, StackSegment)>, Arc<str>>;

    fn cross(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
        frame: &RegisterFile,
        after_call: bool,
    ) -> Result<Crossing, Arc<str>>;

    fn stack_mover(&self) -> Option<ImageAddress>;

    fn moving_task(
        &self,
        stop: &dyn RuntimeStop,
        registers: &RegisterFile,
    ) -> Result<u64, Arc<str>>;

    fn task_stack(
        &self,
        stop: &dyn RuntimeStop,
        task: TaskRef,
    ) -> Result<Option<std::ops::Range<u64>>, Arc<str>>;

    fn call_out(
        &self,
        entry: ImageAddress,
        registers: &RegisterFile,
    ) -> Option<Result<VirtualAddress, Arc<str>>>;

    /// Whether `entry` is a prologue stack check (such as Go's `runtime.morestack*`)
    /// whose caller immediately retries its own entry after returning.
    fn retries_prologue(&self, _entry: ImageAddress) -> bool {
        false
    }
}

/// Runtime capability for Rust `Future`-based executors with task sets and
/// await-following (Tokio).
pub trait AsyncFutureRuntime: Send + Sync + std::fmt::Debug {
    fn running_future(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
    ) -> Result<Option<(VirtualAddress, TypeReference)>, Arc<str>>;

    fn held_task_sets(&self, stop: &dyn RuntimeStop, driven: &DrivenFuture) -> Partial<Vec<u64>>;

    fn may_run_task_set(&self, ty: TypeReference) -> bool;

    fn has_task_sets(&self) -> bool;

    fn polling(&self, frame: &StackFrame) -> Option<&'static str>;

    fn task_entries(
        &self,
        stop: &dyn RuntimeStop,
        task: TaskRef,
    ) -> Result<Option<TaskEntries>, Arc<str>>;

    fn takes_up(
        &self,
        stop: &dyn RuntimeStop,
        task: &TaskEntries,
        entry: VirtualAddress,
        registers: &RegisterFile,
    ) -> bool;

    fn task_end(
        &self,
        stop: &dyn RuntimeStop,
        task: &TaskEntries,
    ) -> Result<Option<TaskEnd>, Arc<str>>;
}

/// Runtime capability for interpreted languages with managed breakpoints,
/// frames, locals, and dynamic objects (Python, Node).
pub trait InterpretedRuntime: Send + Sync + std::fmt::Debug {
    fn interpreted_language(&self) -> microscope_core::SourceLanguage;

    fn resolve_breakpoint(
        &self,
        stop: &dyn RuntimeStop,
        spec: &microscope_core::BreakpointSpec,
    ) -> Option<Result<Vec<microscope_core::ManagedPlace>, Arc<str>>>;

    fn breakpoint_problem(&self, _spec: &microscope_core::BreakpointSpec) -> Option<Arc<str>> {
        None
    }

    fn activation(&self, _name: &str, _inner: Option<&str>) -> bool {
        false
    }

    fn interpreted(&self, _stop: &dyn RuntimeStop) -> Option<Partial<InterpretedStacks>> {
        None
    }

    fn walked_threads(&self, _stop: &dyn RuntimeStop) -> Option<Partial<Vec<WalkedThread>>> {
        None
    }

    fn sampled_frames(
        &self,
        _stop: &dyn RuntimeStop,
        _frames: &[SampledFrame],
    ) -> (Vec<InterpretedFrame>, Option<Arc<str>>) {
        (
            Vec::new(),
            Some("the runtime reads no sampled frames".into()),
        )
    }

    /// Returns `Ok(Some(helper_threads))` when `thread` is the sole user thread in this
    /// runtime (listing any internal runtime-agent helper threads that may safely run alongside
    /// it), or `Ok(None)` when another user thread exists.
    fn sole_thread(
        &self,
        _stop: &dyn RuntimeStop,
        _thread: ThreadId,
    ) -> Result<Option<Vec<ThreadId>>, Arc<str>> {
        Err("the runtime cannot say which threads run it".into())
    }

    fn interpreted_locals(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        budget: &mut InspectionBudget,
    ) -> Result<Vec<InterpretedLocal>, Arc<str>>;

    fn interpreted_globals(
        &self,
        _stop: &dyn RuntimeStop,
        _frame: InterpretedFrameRef,
        _budget: &mut InspectionBudget,
    ) -> Result<Vec<InterpretedLocal>, Arc<str>> {
        Ok(Vec::new())
    }

    fn interpreted_children(
        &self,
        stop: &dyn RuntimeStop,
        target: (InterpretedHandle, &[u64]),
        range: std::ops::Range<u64>,
        budget: &mut InspectionBudget,
    ) -> Result<Vec<InterpretedChild>, Arc<str>>;

    fn interpreted_name(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        name: &str,
        budget: &mut InspectionBudget,
    ) -> Result<Option<InterpretedName>, InterpretedFailure>;

    fn interpreted_variable(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        slot: u32,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedHandle, InterpretedFailure>;

    fn assigned_binding(
        &self,
        _stop: &dyn RuntimeStop,
        _frame: InterpretedFrameRef,
        _slot: u32,
        _budget: &mut InspectionBudget,
    ) -> Result<AssignedBinding, InterpretedFailure> {
        Err(InterpretedFailure::interprets_nothing())
    }

    fn interpreted_watch(
        &self,
        stop: &dyn RuntimeStop,
        frame: InterpretedFrameRef,
        slot: u32,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedWatch, InterpretedFailure>;

    fn interpreted_frame_runs(
        &self,
        stop: &dyn RuntimeStop,
        thread: ThreadId,
        frame: VirtualAddress,
        code: VirtualAddress,
        watched: VirtualAddress,
    ) -> Result<bool, Arc<str>>;

    fn interpreted_watched(&self, bits: u64) -> Result<Option<InterpretedHandle>, Arc<str>>;

    fn interpreted_step(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        taken: InterpretedStep<'_>,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedHandle, InterpretedFailure>;

    fn interpreted_step_outcome(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        taken: InterpretedStep<'_>,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedStepOutcome, InterpretedFailure> {
        self.interpreted_step(stop, object, taken, budget)
            .map(InterpretedStepOutcome::Object)
    }

    fn interpreted_computed_step(
        &self,
        _stop: &dyn RuntimeStop,
        _value: &InterpretedComputed,
        _taken: InterpretedStep<'_>,
        _budget: &mut InspectionBudget,
    ) -> Result<InterpretedStepOutcome, InterpretedFailure> {
        Err(InterpretedFailure::interprets_nothing())
    }

    fn interpreted_computed_value(
        &self,
        _stop: &dyn RuntimeStop,
        _value: &InterpretedComputed,
        _budget: &mut InspectionBudget,
    ) -> InterpretedSlot {
        InterpretedSlot::Unreadable("the runtime interprets no computed values".into())
    }

    fn interpreted_computed_length(
        &self,
        _stop: &dyn RuntimeStop,
        _value: &InterpretedComputed,
        _budget: &mut InspectionBudget,
    ) -> Result<u64, InterpretedFailure> {
        Err(InterpretedFailure::interprets_nothing())
    }

    fn interpreted_computed_operand(
        &self,
        _stop: &dyn RuntimeStop,
        _value: &InterpretedComputed,
        _budget: &mut InspectionBudget,
    ) -> Result<InterpretedOperand, InterpretedFailure> {
        Err(InterpretedFailure::interprets_nothing())
    }

    fn interpreted_operand(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedOperand, InterpretedFailure>;

    fn interpreted_length(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        budget: &mut InspectionBudget,
    ) -> Result<u64, InterpretedFailure>;

    fn object_types(&self) -> Option<ObjectTypes>;

    fn interpreted_address(&self, handle: InterpretedHandle) -> Option<VirtualAddress>;

    fn interpreted_handle(
        &self,
        stop: &dyn RuntimeStop,
        address: VirtualAddress,
        budget: &mut InspectionBudget,
    ) -> Result<InterpretedHandle, InterpretedFailure>;

    fn interpreted_lineage(
        &self,
        stop: &dyn RuntimeStop,
        class: InterpretedHandle,
        budget: &mut InspectionBudget,
    ) -> Result<Vec<microscope_core::TypeIdentity>, InterpretedFailure>;

    fn interpreted_value(
        &self,
        stop: &dyn RuntimeStop,
        object: InterpretedHandle,
        budget: &mut InspectionBudget,
    ) -> InterpretedSlot;
}

/// Read-only runtime capability for JIT-compiled frames, mixed stacks, and
/// moving-GC watchpoint relocations (Node/V8).
///
/// Safe to invoke from `TargetView`, core dumps, and the profiler.
pub trait JitCodeRuntime: Send + Sync + std::fmt::Debug {
    fn frame_pointer_code(&self) -> Vec<AddressRange<ImageAddress>>;

    fn thread_holding(&self, stop: &dyn RuntimeStop, thread: ThreadId) -> Option<ThreadHolding>;

    fn sampled_code_frame(
        &self,
        stop: &dyn RuntimeStop,
        frame: &SampledCodeFrame,
    ) -> Option<Vec<RecordedFrame>>;

    fn stack_frame_builders(&self) -> Option<Vec<AddressRange<ImageAddress>>>;

    fn collector(&self) -> Option<ImageAddress>;

    fn frame_replacers(&self) -> Vec<FrameReplacer>;

    fn interpreted_place(
        &self,
        stop: &dyn RuntimeStop,
        frame: VirtualAddress,
        watched: VirtualAddress,
    ) -> Result<InterpretedPlace, Arc<str>>;

    fn interpreted_placed(
        &self,
        stop: &dyn RuntimeStop,
        frame: VirtualAddress,
        place: InterpretedPlace,
    ) -> Result<InterpretedWatch, Arc<str>>;

    fn owns_code(&self, address: ImageAddress) -> bool;

    fn process_code(&self, stop: &dyn RuntimeStop) -> Vec<AddressRange<VirtualAddress>>;

    fn owns_generated_code(&self) -> bool;

    fn code_frame(&self, stop: &dyn RuntimeStop, frame: &CodeFrame<'_>) -> Option<DescribedFrame>;

    fn live_frames(&self, stop: &dyn RuntimeStop, thread: &LiveThread<'_>) -> Option<LiveFrames>;
}

/// Live-control capability for runtimes driven through an embedded native
/// inspector protocol such as Node/V8's CDP inspector.
pub trait NativeInspectorRuntime: Send + Sync + std::fmt::Debug {
    fn inspector_hook(&self) -> Option<ImageAddress>;

    fn native_entry(&self) -> Option<ImageAddress> {
        None
    }

    fn native_callee(
        &self,
        _stop: &dyn RuntimeStop,
        _registers: &RegisterFile,
    ) -> Result<VirtualAddress, Arc<str>> {
        Err("the runtime enters no native functions of the program's".into())
    }

    fn inspector_target(
        &self,
        _stop: &dyn RuntimeStop,
        _caller: VirtualAddress,
        _delegate: VirtualAddress,
    ) -> Result<Option<Arc<str>>, Arc<str>> {
        Err("the runtime cannot prove its inspector target caller".into())
    }

    fn inspector_signal_handler(&self) -> Option<ImageAddress> {
        None
    }

    fn inspector_close_functions(&self) -> Option<(ImageAddress, ImageAddress)> {
        None
    }

    fn inspector_startup_hooks(&self) -> Option<[ImageAddress; 3]> {
        None
    }

    fn inspector_startup_pending(
        &self,
        _stop: &dyn RuntimeStop,
        _agent: VirtualAddress,
    ) -> Result<bool, Arc<str>> {
        Err("the runtime cannot prove inspector startup quiescence".into())
    }

    fn inspector_agent(
        &self,
        _stop: &dyn RuntimeStop,
    ) -> Result<Option<(VirtualAddress, Arc<str>)>, Arc<str>> {
        Err("the runtime cannot identify its native inspector agent".into())
    }

    /// The threads that hold the isolate which V8's inspector calls `id`.
    fn inspector_threads(
        &self,
        _stop: &dyn RuntimeStop,
        _id: i64,
    ) -> Result<Vec<ThreadId>, Arc<str>> {
        Err("the runtime cannot tell its inspector's isolates apart".into())
    }

    fn inspector_message_matches(
        &self,
        _stop: &dyn RuntimeStop,
        _view: VirtualAddress,
        _expected: &[u8],
    ) -> Result<bool, Arc<str>> {
        Err("the runtime cannot read a native inspector message".into())
    }

    fn inspector_message_received(&self) -> Option<ImageAddress> {
        None
    }

    fn inspector_received_matches(
        &self,
        _stop: &dyn RuntimeStop,
        _message: VirtualAddress,
        _expected: &[u8],
    ) -> Result<bool, Arc<str>> {
        Err("the runtime cannot read a message its inspector received".into())
    }

    fn inspector_endpoint(
        &self,
        _stop: &dyn RuntimeStop,
    ) -> Result<Option<(std::net::SocketAddr, Arc<str>)>, Arc<str>> {
        Ok(None)
    }
}
