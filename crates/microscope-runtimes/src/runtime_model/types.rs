//! Data types exchanged between [`RuntimeModel`] implementations and the
//! debugger/profiler engine.

use std::sync::Arc;

use microscope_core::{
    CodeRole, ExceptionFilter, ImageAddress, RecordedPlace, SourceLanguage, StackSegment,
    TaskState, ThreadId, TypeReference, VirtualAddress,
};
use microscope_debuginfo::unwind::RegisterFile;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CodeAddress {
    pub address: VirtualAddress,

    pub after_call: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskStarter {
    pub entry: ImageAddress,
    pub names_at_entry: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartedTask {
    pub task: RuntimeTask,
    pub coroutine: Option<microscope_core::TypeReference>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeTask {
    pub number: u64,

    pub locator: u64,
    pub state: TaskState,

    pub detail: Option<Arc<str>>,

    pub thread: Option<ThreadId>,

    pub resume: Option<CodeAddress>,

    pub creation: Option<CodeAddress>,

    pub spawned: Option<microscope_core::RecordedPlace>,

    pub entry: Option<VirtualAddress>,

    pub parent: Option<u64>,

    pub internal: bool,

    pub labels: TaskLabels,

    pub callback: Option<TaskCallback>,

    pub stackless: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCallback {
    pub function: Arc<str>,
    pub place: Option<microscope_core::RecordedPlace>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskRef {
    pub number: u64,
    pub locator: Option<u64>,
}

pub type TaskLabels = Vec<(Arc<str>, Arc<str>)>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPage {
    pub tasks: Vec<RuntimeTask>,

    pub next: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadActivity {
    Task { number: u64, stack: StackSegment },

    Idle,

    Outside,

    Unknown(Arc<str>),
}

#[derive(Debug, Clone)]
pub enum TaskContext {
    OnThread(ThreadId),

    Saved {
        registers: Box<RegisterFile>,

        after_call: bool,
    },

    Suspended {
        future: VirtualAddress,
        ty: TypeReference,
    },

    Interpreted {
        frames: Arc<[InterpretedFrame]>,
        end: Option<Arc<str>>,
    },

    /// The task has finished, so it has no stack.
    Ended(Arc<str>),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RuntimeSignals {
    pub deferrable: &'static [i32],

    pub handled: &'static [i32],
}

#[derive(Debug, Clone)]
pub struct Unbound {
    pub reason: Arc<str>,

    pub deferrable: &'static [i32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RuntimeHook {
    pub filter: &'static ExceptionFilter,
    pub address: ImageAddress,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeException {
    pub message: Arc<str>,

    pub value: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HookPlace {
    Own(ImageAddress),

    Companion(&'static str),
}

/// Compare-and-swap patch against target memory.
///
/// Callers verify `expected` matches current target bytes before writing
/// `bytes` so stale arming writes cannot clobber concurrent runtime state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeWrite {
    pub address: VirtualAddress,

    pub expected: Vec<u8>,

    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookEvent {
    /// A safe entry point at which installation can be retried.
    AgentEntry,

    AgentFailed {
        generation: u64,
        description: Arc<str>,
    },

    /// The agent applied this generation of its whole desired state.
    Armed { generation: u64 },

    /// Nothing the user sees: the thread goes on.
    Continue,

    Exception {
        filter: &'static ExceptionFilter,
        report: RuntimeException,
    },

    /// One or more managed breakpoints hit together at a single thread event.
    Breakpoint { numbers: Vec<u64> },

    /// One or more managed breakpoints evaluated in-process by the agent,
    /// carrying exact agent-tracked hit counts and optional condition errors.
    ManagedHits(Vec<ManagedHitReport>),

    /// A batch of logpoint messages evaluated in-process by the agent.
    LogBatch(Vec<ManagedLogEntry>),

    /// Per-breakpoint binding confirmations, moved lines, or unbound reasons
    /// reported by the agent when matching code loads.
    Bindings(Vec<ManagedBindingReport>),

    /// The agent stopped a user thread at a line in response to a pause request.
    Paused,

    /// The armed runtime step finished at its target location.
    StepEnded {
        number: u64,
        returned: Option<RuntimeReturned>,
    },

    /// An explicit runtime call/expression evaluation finished in a stopped frame.
    Evaluated {
        number: u64,
        result: RuntimeEvalResult,
    },

    /// The armed runtime step stopped before reaching its target location.
    StepIncomplete { number: u64, description: Arc<str> },

    /// The armed runtime step is about to enter native code at `target`.
    StepCalls { number: u64, target: VirtualAddress },

    Assigned {
        number: u64,
        failure: Option<Arc<str>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Arming<'a> {
    pub breakpoints: &'a [ManagedArm],

    pub step: Option<&'a RuntimeStep>,

    pub assignment: Option<&'a RuntimeAssignment>,

    pub eval: Option<&'a RuntimeEval>,

    pub exceptions: crate::protocol::ExceptionStops,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeEval {
    pub number: u64,
    pub thread: ThreadId,
    pub frame: VirtualAddress,
    pub expression: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeEvalResult {
    pub ok: bool,
    pub object: Option<InterpretedHandle>,
    pub text: Arc<str>,
    pub type_name: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeReturned {
    pub function: Arc<str>,
    pub object: InterpretedHandle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeAssignment {
    pub number: u64,

    pub thread: ThreadId,
    pub frame: VirtualAddress,
    pub slot: u32,
    pub value: AssignedValue,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssignedValue {
    Integer(Arc<str>),

    Float(u64),
    Bool(bool),
    Text(Arc<str>),
    Nothing,
    Object(InterpretedHandle),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeStep {
    pub number: u64,
    pub kind: microscope_core::StepKind,

    pub thread: ThreadId,

    pub frame: Option<VirtualAddress>,

    pub returning: bool,

    /// True when the step begins from a native stop (e.g. Pause/Ctrl-C) rather
    /// than a stop inside the agent's own hook.
    pub from_native: bool,

    /// Whether the step may stop in the language's standard library.
    pub library: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedBindingReport {
    pub number: u64,
    pub bound: bool,
    pub line: Option<u32>,
    pub reason: Option<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedHitReport {
    pub number: u64,
    pub hit_count: u64,
    pub condition_error: Option<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedLogEntry {
    pub number: u64,
    pub hit_count: u64,
    pub parts: Vec<ManagedLogPart>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ManagedLogPart {
    Text(Arc<str>),
    Integer {
        expression: Arc<str>,
        value: i64,
    },
    Value {
        expression: Arc<str>,
        type_name: Arc<str>,
        value: Arc<str>,
    },
    Error {
        expression: Arc<str>,
        error: Arc<str>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagedHitComparison {
    Equal,
    NotEqual,
    Less,
    LessOrEqual,
    Greater,
    GreaterOrEqual,
    Multiple,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManagedHitCondition {
    pub comparison: ManagedHitComparison,
    pub target: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManagedArm {
    pub number: u64,
    pub place: microscope_core::ManagedPlace,
    pub condition: Option<Arc<str>>,
    pub hit_condition: Option<ManagedHitCondition>,
    pub log_message: Option<Arc<str>>,
    pub hit_count: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoredValue<'a> {
    Memory(VirtualAddress),

    Bytes(&'a [u8]),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DynamicValue {
    Nil,

    Held {
        descriptor: VirtualAddress,

        offset: u64,
        place: HeldPlace,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldPlace {
    Memory(VirtualAddress),

    Within(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEntries {
    pub task: TaskRef,

    pub runs: Vec<VirtualAddress>,

    pub frees: Vec<VirtualAddress>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InterpretedStacks {
    pub threads: Vec<InterpretedThread>,

    pub frames: Vec<InterpretedFrame>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalkedThread {
    pub native: u64,
    pub state: VirtualAddress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampledFrame {
    pub code: VirtualAddress,
    pub proof: SampledCode,

    pub offset: Option<i64>,
    pub owner: u32,

    pub function: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SampledCode {
    pub qualname: u64,
    pub linetable: u64,
    pub first_line: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampledCodeFrame {
    pub frame_pointer: u64,
    pub instruction: VirtualAddress,
    pub after_call: bool,

    pub generated: bool,

    pub function: u64,
    pub shared: u64,
    pub script: u64,
    pub script_id: u64,
    pub literal_id: i32,

    pub bytecode: u64,
    pub bytecode_offset: u64,
}

#[derive(Debug, Clone, Copy)]
pub struct CodeFrame<'a> {
    pub thread: ThreadId,

    pub instruction: VirtualAddress,

    pub after_call: bool,

    pub generated: bool,

    pub image_instruction: Option<ImageAddress>,

    pub entered: bool,

    pub registers: &'a RegisterFile,
}

#[derive(Clone)]
pub struct LiveThread<'a> {
    pub thread: ThreadId,
    pub stack_pointer: u64,

    pub stack: std::ops::Range<u64>,

    pub code: &'a dyn Fn(VirtualAddress) -> CodeAt,
}

impl std::fmt::Debug for LiveThread<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LiveThread")
            .field("thread", &self.thread)
            .field("stack_pointer", &self.stack_pointer)
            .field("stack", &self.stack)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeAt {
    Image(ImageAddress),

    Generated,

    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LiveFrames {
    None,

    Frames(Vec<InterpretedFrame>),

    Unread(Arc<str>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescribedFrame {
    pub functions: Vec<microscope_core::RecordedFrame>,

    pub role: CodeRole,

    pub live_registers: bool,

    pub awaiting: Option<Awaiting>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Awaiting {
    pub frames: Vec<InterpretedFrame>,

    pub end: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InterpretedFrameRef {
    pub address: VirtualAddress,
    pub live_registers: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadLabels {
    pub thread: ThreadId,
    pub labels: Vec<(Arc<str>, Arc<str>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadHolding {
    pub kind: &'static str,
    pub identity: Result<HeldIdentity, Arc<str>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct HeldIdentity(u64);

impl HeldIdentity {
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpretedThread {
    pub thread: ThreadId,

    pub interpreter: i64,

    pub frames: std::ops::Range<usize>,

    pub end: Option<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpretedFrame {
    pub frame: VirtualAddress,

    pub language: SourceLanguage,

    pub function: Option<Arc<str>>,
    pub place: Option<RecordedPlace>,
    pub problem: Option<Arc<str>>,

    pub first_line: Option<u32>,

    pub outermost: bool,

    pub role: microscope_core::CodeRole,
}

impl InterpretedStacks {
    #[must_use]
    pub fn frames_of(&self, thread: &InterpretedThread) -> &[InterpretedFrame] {
        self.frames.get(thread.frames.clone()).unwrap_or_default()
    }

    #[must_use]
    pub fn whole(&self, thread: &InterpretedThread) -> bool {
        thread.end.is_none()
            && self
                .frames_of(thread)
                .iter()
                .all(|frame| frame.problem.is_none())
    }

    pub fn check_invariants(&self) {
        let mut next = 0;

        for (index, thread) in self.threads.iter().enumerate() {
            debug_assert!(
                index
                    .checked_sub(1)
                    .and_then(|previous| self.threads.get(previous))
                    .is_none_or(|previous| {
                        (previous.thread, previous.interpreter)
                            <= (thread.thread, thread.interpreter)
                    }),
                "thread {index} is out of order"
            );
            debug_assert_eq!(
                thread.frames.start, next,
                "thread {index}'s frames do not follow the previous thread's"
            );
            debug_assert!(
                thread.frames.start < thread.frames.end,
                "thread {index} has no frames"
            );
            debug_assert!(
                self.frames_of(thread)
                    .last()
                    .is_some_and(|frame| frame.outermost),
                "thread {index}'s outermost frame ends no activation's frames"
            );
            next = thread.frames.end;
        }

        debug_assert_eq!(
            next,
            self.frames.len(),
            "frames {next}.. belong to no thread"
        );
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct InterpretedLocal {
    pub name: Arc<str>,

    pub kind: microscope_core::VariableKind,

    pub unnamed: Option<Arc<str>>,
    pub slot: InterpretedSlot,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InterpretedSlot {
    Value(InterpretedValue),

    Number(InterpretedNumber),

    Unbound,

    Limit(microscope_core::InspectionExhaustion),

    Unreadable(Arc<str>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectTypes {
    pub native: &'static str,

    pub cast: &'static str,
}

pub use microscope_core::interpreted_identity;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InterpretedHandle(u64);

impl InterpretedHandle {
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct InterpretedValue {
    pub object: InterpretedHandle,

    pub address: Option<VirtualAddress>,

    pub class: InterpretedHandle,

    pub module: Option<Arc<str>>,
    pub type_name: Arc<str>,
    pub kind: InterpretedKind,

    pub attributes: u64,

    pub summary: Arc<str>,

    pub detail: Option<Arc<str>>,

    pub problem: Option<Arc<str>>,

    pub part: Arc<[u64]>,

    pub array: Option<Arc<InterpretedArray>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpretedArray {
    pub data: VirtualAddress,
    pub shape: Arc<[u64]>,
    pub strides: Arc<[i64]>,
    pub element: ArrayElement,

    pub element_name: Arc<str>,
}

impl InterpretedArray {
    #[must_use]
    pub fn contiguous(&self) -> Option<(VirtualAddress, u64, microscope_core::NumberKind)> {
        let (&[count], &[stride], ArrayElement::Number(kind)) =
            (&*self.shape, &*self.strides, self.element)
        else {
            return None;
        };

        let next = u64::try_from(stride).is_ok_and(|stride| stride == kind.size());
        (next || count <= 1).then_some((self.data, count, kind))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayElement {
    Bool,
    Number(microscope_core::NumberKind),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterpretedNumber {
    pub address: VirtualAddress,
    pub value: microscope_core::ScalarValue,
    pub element: ArrayElement,
    pub module: Option<Arc<str>>,
    pub type_name: Arc<str>,

    pub summary: Arc<str>,
}

impl InterpretedValue {
    #[must_use]
    pub const fn elements(&self) -> u64 {
        match self.kind {
            InterpretedKind::Sequence { length } | InterpretedKind::Map { length } => length,
            _ => 0,
        }
    }

    #[must_use]
    pub const fn children(&self) -> u64 {
        self.elements().saturating_add(self.attributes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InterpretedKind {
    Nothing,

    Undefined,
    Bool(bool),

    Int(Option<i128>),
    Float(f64),
    Text,
    Bytes,
    Sequence {
        length: u64,
    },
    Map {
        length: u64,
    },

    /// User-defined class instance without a built-in scalar or collection value.
    Instance,

    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub enum InterpretedChild {
    Element(InterpretedSlot),
    Entry {
        key: InterpretedSlot,
        value: InterpretedSlot,
    },
    Attribute {
        name: Arc<str>,
        value: InterpretedSlot,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssignedBinding {
    pub name: Arc<str>,
    pub reach: BindingReach,

    pub refusable: Option<Arc<str>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BindingReach {
    Frame,

    Enclosing,

    Script,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterpretedWatch {
    pub address: VirtualAddress,
    pub byte_size: u64,

    pub code: VirtualAddress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameReplacer {
    pub entry: ImageAddress,

    pub links: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterpretedPlace {
    Frame(VirtualAddress),

    Scope { depth: u32, offset: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterpretedName {
    Variable(u32),

    Object(InterpretedHandle),
}

#[derive(Debug, Clone, Copy)]
pub enum InterpretedStep<'a> {
    Attribute(&'a str),

    Item(&'a InterpretedKey),
}

#[derive(Debug, Clone, PartialEq)]
pub enum InterpretedComputed {
    Number(InterpretedNumber),
    Int(i128),
    Float(f64),
    Bool(bool),
    Text(Arc<str>),
    Bytes(Arc<[u8]>),
    Tuple(Arc<[Self]>),
    ArraySlice {
        object: InterpretedHandle,
        part: Arc<[u64]>,
    },
    Other {
        module: Option<Arc<str>>,
        type_name: Arc<str>,
        summary: Arc<str>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub enum InterpretedStepOutcome {
    Object(InterpretedHandle),
    Computed(InterpretedComputed),
}

#[derive(Debug, Clone, PartialEq)]
pub enum InterpretedKey {
    Int(i128),
    Float(f64),
    Bool(bool),

    Text(Vec<u8>),

    Nothing,

    Tuple(Vec<Self>),

    Object(InterpretedHandle),
}

#[derive(Debug, Clone, PartialEq)]
pub struct InterpretedOperand {
    pub type_name: Arc<str>,
    pub kind: InterpretedKind,

    pub text: Option<microscope_core::TextSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterpretedFailure {
    Refused(microscope_core::ExpressionErrorKind, Arc<str>),

    Unavailable(microscope_core::VariableUnavailableReason),
}

impl InterpretedFailure {
    pub(super) fn interprets_nothing() -> Self {
        Self::Refused(
            microscope_core::ExpressionErrorKind::Unsupported,
            "the runtime interprets no code".into(),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Driven {
    Future { variable: &'static str },

    Interpreted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskEnd {
    Finished,

    Cancelled,
}
