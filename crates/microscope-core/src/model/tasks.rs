use std::fmt;
use std::sync::Arc;

use super::{
    ModuleId, RegisterId, RuntimeId, SourceLocation, TargetDescription, ThreadId, VirtualAddress,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskId {
    pub runtime: RuntimeId,

    pub number: u64,
}

impl std::fmt::Display for TaskId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.number.fmt(f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskState {
    Running,

    Runnable,

    Blocked,

    Exited,

    Unknown(Arc<str>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskLocation {
    pub address: Option<VirtualAddress>,

    pub module: Option<ModuleId>,

    pub function: Option<Arc<str>>,
    pub source: Option<SourceLocation>,

    pub recorded: Option<RecordedPlace>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedPlace {
    pub path: Arc<str>,
    pub line: u32,
    pub column: u32,
}

impl RecordedPlace {
    #[must_use]
    pub fn names_file(&self) -> bool {
        let bracketed = self.path.starts_with('<') && self.path.ends_with('>');
        let module_id = self.path.split_once(':').is_some_and(|(scheme, _)| {
            scheme.len() > 1 && scheme.bytes().all(|byte| byte.is_ascii_alphabetic())
        });
        !bracketed && !module_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSnapshot {
    pub id: TaskId,

    pub noun: &'static str,
    pub state: TaskState,

    pub detail: Option<Arc<str>>,

    pub thread: Option<ThreadId>,

    pub resume: Option<TaskLocation>,

    pub creation: Option<TaskLocation>,

    pub entry: Option<TaskLocation>,

    pub parent: Option<TaskId>,

    pub internal: bool,

    pub labels: Arc<[(Arc<str>, Arc<str>)]>,

    pub object: Option<VirtualAddress>,

    pub stackless: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackSegment {
    Thread,

    Task,

    System,

    Signal,

    Future,

    Unplaced,

    Awaiting,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreadActivity {
    Task { task: TaskId, stack: StackSegment },

    Idle,

    Outside,

    Unknown(Arc<str>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadLabel {
    pub runtime: RuntimeId,

    pub kind: Arc<str>,

    pub value: std::result::Result<Arc<str>, Arc<str>>,
}

impl fmt::Display for ThreadLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.value {
            Ok(value) => write!(f, "{} {value}", self.kind),
            Err(reason) => write!(f, "{} unknown: {reason}", self.kind),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskCursor {
    #[doc(hidden)]
    pub runtime: usize,
    #[doc(hidden)]
    pub position: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskPage {
    pub tasks: Arc<[TaskSnapshot]>,

    pub next: Option<TaskCursor>,

    pub gaps: Arc<[Arc<str>]>,

    pub notes: Arc<[Arc<str>]>,

    pub usage: crate::InspectionUsage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ExecutionContext {
    Thread(ThreadId),

    Task(TaskId),
}

impl ExecutionContext {
    #[must_use]
    pub const fn as_thread(self) -> Option<ThreadId> {
        match self {
            Self::Thread(thread) => Some(thread),
            Self::Task(_) => None,
        }
    }
}

impl From<ThreadId> for ExecutionContext {
    fn from(thread: ThreadId) -> Self {
        Self::Thread(thread)
    }
}

impl From<TaskId> for ExecutionContext {
    fn from(task: TaskId) -> Self {
        Self::Task(task)
    }
}

impl std::fmt::Display for ExecutionContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Thread(thread) => write!(f, "thread {thread}"),
            Self::Task(task) => write!(f, "task {task}"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegisterRole {
    ProgramCounter,

    StackPointer,

    FramePointer,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterDescriptor {
    pub id: RegisterId,

    pub name: Arc<str>,

    pub bits: u16,

    pub role: Option<RegisterRole>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterValue {
    pub register: RegisterDescriptor,

    pub bytes: Option<Arc<[u8]>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterSnapshot {
    pub revision: u64,

    pub context: ExecutionContext,

    pub target: TargetDescription,

    pub registers: Arc<[RegisterValue]>,
}
