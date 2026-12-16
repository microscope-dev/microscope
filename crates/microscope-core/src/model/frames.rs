use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::{Error, Result};

use super::{
    AddressRange, CodeInstanceId, CodeRole, ExecutionContext, FunctionId, FunctionInfo,
    ImageAddress, LineSequenceId, LoadBias, ModuleId, ModuleImageId, RecordedPlace, SourceLanguage,
    SourceLocation, StackFrameId, StackSegment, SymbolLocation, TypeReference, VirtualAddress,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameKind {
    /// A normal machine-code activation.
    Physical,

    /// A source-level inline expansion within a physical activation.
    Inline,

    /// A signal trampoline activation.
    Signal,

    /// A synthetic tail-call frame whose caller state is gone.
    TailCall,

    /// An async function or block of a suspended task at `object`.
    Async { object: VirtualAddress },

    Awaited {
        object: VirtualAddress,
        ty: TypeReference,
    },

    /// An interpreter frame whose runtime record is at `frame`.
    Interpreted { frame: VirtualAddress },
}

impl FrameKind {
    #[must_use]
    pub const fn is_suspended(self) -> bool {
        matches!(self, Self::Async { .. } | Self::Awaited { .. })
    }

    #[must_use]
    pub const fn has_registers(self) -> bool {
        !self.is_suspended() && !matches!(self, Self::Interpreted { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedFrame {
    pub function: Arc<str>,

    pub language: SourceLanguage,

    pub place: Option<RecordedPlace>,

    pub generated: Option<RecordedPlace>,

    pub first_line: Option<u32>,

    pub declared_in: Option<Arc<str>>,

    pub problem: Option<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StackFrame {
    pub id: StackFrameId,

    pub level: u32,

    pub kind: FrameKind,

    pub module: Option<ModuleId>,

    pub instruction: Option<VirtualAddress>,

    pub segment: StackSegment,

    pub code_instance: Option<CodeInstanceId>,

    pub function: Option<FunctionInfo>,

    pub source: Option<SourceLocation>,

    pub symbol: Option<SymbolLocation>,

    pub role: CodeRole,

    pub awaiting: Option<Arc<str>>,

    pub recorded: Option<RecordedFrame>,
}

pub struct FrameMetadata {
    pub code_instance: Option<CodeInstanceId>,
    pub function: Option<FunctionInfo>,
    pub source: Option<SourceLocation>,
    pub symbol: Option<SymbolLocation>,
    pub role: CodeRole,
}

impl StackFrame {
    #[doc(hidden)]
    #[must_use]
    pub fn new(
        level: u32,
        kind: FrameKind,
        module: Option<ModuleId>,
        instruction: VirtualAddress,
    ) -> Self {
        Self::from_parts(
            level,
            kind,
            module,
            Some(instruction),
            FrameMetadata {
                code_instance: None,
                function: None,
                source: None,
                symbol: None,
                role: CodeRole::Ordinary,
            },
        )
    }

    #[doc(hidden)]
    #[must_use]
    pub fn from_parts(
        level: u32,
        kind: FrameKind,
        module: Option<ModuleId>,
        instruction: Option<VirtualAddress>,
        metadata: FrameMetadata,
    ) -> Self {
        Self {
            id: StackFrameId::new(level),
            level,
            kind,
            module,
            instruction,
            segment: StackSegment::Thread,
            code_instance: metadata.code_instance,
            function: metadata.function,
            source: metadata.source,
            symbol: metadata.symbol,
            role: metadata.role,
            awaiting: None,
            recorded: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnwindTermination {
    Complete,

    NoUnwindInfo { address: VirtualAddress },

    ModuleNotFound { address: VirtualAddress },

    UnsupportedUnwindInfo { feature: Arc<str> },

    CorruptUnwindInfo { description: Arc<str> },

    RegisterUnavailable { register: Arc<str> },

    MemoryReadFailed { address: VirtualAddress },

    StackNotSaved { address: VirtualAddress },

    InvalidCaller { description: Arc<str> },

    UnresolvedStackSwitch { reason: Arc<str> },

    BrokenAwaitChain { reason: Arc<str> },

    CycleDetected,

    DepthLimit,
}

impl fmt::Display for UnwindTermination {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Complete => formatter.write_str("the outermost frame has no caller"),
            Self::NoUnwindInfo { address } => {
                write!(formatter, "no unwind information covers {address}")
            }
            Self::ModuleNotFound { address } => {
                write!(formatter, "no loaded module contains {address}")
            }
            Self::UnsupportedUnwindInfo { feature } => {
                write!(formatter, "unsupported unwind feature: {feature}")
            }
            Self::CorruptUnwindInfo { description } => {
                write!(formatter, "malformed unwind information: {description}")
            }
            Self::RegisterUnavailable { register } => {
                write!(formatter, "register {register} is unavailable")
            }
            Self::MemoryReadFailed { address } => {
                write!(formatter, "unwind memory is unreadable at {address}")
            }
            Self::StackNotSaved { address } => write!(
                formatter,
                "the core dump did not save the thread's stack at {address}, so its callers are missing"
            ),
            Self::InvalidCaller { description } => {
                write!(formatter, "invalid unwind caller: {description}")
            }
            Self::UnresolvedStackSwitch { reason } => {
                write!(
                    formatter,
                    "the stack continues where its runtime switched stacks: {reason}"
                )
            }
            Self::BrokenAwaitChain { reason } => {
                write!(formatter, "the chain of awaits ends early: {reason}")
            }
            Self::CycleDetected => formatter.write_str("unwind metadata produced a frame cycle"),
            Self::DepthLimit => formatter.write_str("unwind depth limit reached"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Backtrace {
    pub context: ExecutionContext,

    pub frames: Arc<[StackFrame]>,

    pub termination: UnwindTermination,

    pub unfollowed: Arc<[Unfollowed]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unfollowed {
    pub driver: StackFrameId,
    pub driven: DrivenFrames,

    pub reason: Arc<str>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DrivenFrames {
    Future,

    Interpreted,

    Awaiting,
}

impl Backtrace {
    #[must_use]
    pub fn user_frame(&self) -> Option<&StackFrame> {
        let interprets = self
            .frames
            .iter()
            .any(|frame| matches!(frame.kind, FrameKind::Interpreted { .. }));

        self.frames
            .iter()
            .take_while(|frame| frame.role != CodeRole::Dispatch)
            .find(|frame| {
                frame.role == CodeRole::Ordinary
                    && !matches!(frame.kind, FrameKind::Awaited { .. })
                    && (!interprets
                        || matches!(frame.kind, FrameKind::Interpreted { .. })
                        || frame.source.is_some()
                        || frame.recorded.is_some())
            })
    }

    #[must_use]
    pub fn loop_iterators(&self) -> Vec<Option<u32>> {
        let mut iterators = vec![None; self.frames.len()];

        let mut open: Vec<(Option<ModuleId>, FunctionId, usize)> = Vec::new();

        for (index, frame) in self.frames.iter().enumerate() {
            let Some(function) = &frame.function else {
                continue;
            };

            if let Some(&(module, enclosing, start)) = open.last()
                && module == frame.module
                && enclosing == function.id
            {
                open.pop();
                for iterator in iterators.iter_mut().take(index).skip(start) {
                    *iterator = Some(frame.level);
                }
            }

            if let Some(enclosing) = function.enclosing {
                open.push((frame.module, enclosing, index + 1));
            }
        }

        iterators
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineEntry {
    pub range: AddressRange<ImageAddress>,
    pub location: SourceLocation,

    pub statement: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatementRow {
    pub address: ImageAddress,

    pub operation_index: u64,

    pub location: Option<SourceLocation>,

    pub discriminator: u64,

    pub flags: StatementFlags,

    pub isa: u64,

    pub sequence: LineSequenceId,

    pub ordinal: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatementFlags(u8);

impl StatementFlags {
    const IS_STATEMENT: u8 = 1 << 0;
    const PROLOGUE_END: u8 = 1 << 1;
    const EPILOGUE_BEGIN: u8 = 1 << 2;

    #[doc(hidden)]
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn with_statement(self, enabled: bool) -> Self {
        self.with(Self::IS_STATEMENT, enabled)
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn with_prologue_end(self, enabled: bool) -> Self {
        self.with(Self::PROLOGUE_END, enabled)
    }

    #[doc(hidden)]
    #[must_use]
    pub const fn with_epilogue_begin(self, enabled: bool) -> Self {
        self.with(Self::EPILOGUE_BEGIN, enabled)
    }

    const fn with(self, flag: u8, enabled: bool) -> Self {
        if enabled { Self(self.0 | flag) } else { self }
    }

    #[must_use]
    pub const fn is_statement(self) -> bool {
        self.0 & Self::IS_STATEMENT != 0
    }

    #[must_use]
    pub const fn prologue_end(self) -> bool {
        self.0 & Self::PROLOGUE_END != 0
    }

    #[must_use]
    pub const fn epilogue_begin(self) -> bool {
        self.0 & Self::EPILOGUE_BEGIN != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadedModule {
    pub id: ModuleId,

    pub image: ModuleImageId,

    pub load_bias: LoadBias,

    pub window: Option<AddressRange<ImageAddress>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedModuleRecord {
    pub module: LoadedModule,

    pub path: Arc<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedModuleSnapshot {
    pub revision: u64,

    pub modules: Arc<[LoadedModuleRecord]>,

    pub main: ModuleId,
}

impl LoadedModule {
    #[doc(hidden)]
    #[must_use]
    pub const fn main(image: ModuleImageId, load_bias: LoadBias) -> Self {
        Self {
            id: ModuleId::new(0),
            image,
            load_bias,
            window: None,
        }
    }

    pub fn virtual_address(self, address: ImageAddress) -> Result<VirtualAddress> {
        if !self.windows(address) {
            return Err(Error::AddressOutsideModule);
        }
        self.load_bias.load(address).ok_or(Error::AddressOverflow)
    }

    pub fn image_address(self, address: VirtualAddress) -> Result<ImageAddress> {
        self.load_bias
            .unload(address)
            .filter(|address| self.windows(*address))
            .ok_or(Error::AddressOutsideModule)
    }

    #[doc(hidden)]
    #[must_use]
    pub fn windows(self, address: ImageAddress) -> bool {
        self.window.is_none_or(|window| window.contains(address))
    }
}
