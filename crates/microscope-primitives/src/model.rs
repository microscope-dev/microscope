use std::fmt;

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(transparent)]
pub struct Pid(u32);

#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(transparent)]
pub struct Tid(u32);

macro_rules! os_id {
    ($name:ident) => {
        impl $name {
            #[must_use]
            pub const fn new(id: u32) -> Self {
                Self(id)
            }

            #[must_use]
            pub const fn get(self) -> u32 {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(formatter)
            }
        }
    };
}

os_id!(Pid);
os_id!(Tid);

impl Pid {
    /// Converts a thread-group leader's `Tid` into its `Pid`.
    ///
    /// On Linux the process ID equals the leader thread's ID; keeping this
    /// conversion explicit prevents accidentally mixing `Pid` and `Tid`.
    #[must_use]
    pub const fn led_by(leader: Tid) -> Self {
        Self(leader.0)
    }

    #[must_use]
    pub const fn leader(self) -> Tid {
        Tid(self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Architecture {
    X86_64,
    Aarch64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TargetOs {
    Linux,
    Macos,
}

/// Binary container format of a target executable, shared library, or core dump.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectFormat {
    Elf,
    MachO,
    PeCoff,
}

/// Default C / C++ integer and aggregate calling convention of a target ABI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CallingConvention {
    SystemV,
    Aapcs64,
    Win64,
    Arm64Windows,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ByteOrder {
    Little,

    Big,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PointerWidth {
    Bits32,
    Bits64,
}

impl PointerWidth {
    #[must_use]
    pub const fn bytes(self) -> u8 {
        match self {
            Self::Bits32 => 4,
            Self::Bits64 => 8,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TargetDescription {
    pub architecture: Architecture,
    pub os: TargetOs,
    pub byte_order: ByteOrder,
    pub pointer_width: PointerWidth,
}

impl TargetDescription {
    pub const X86_64: Self = Self {
        architecture: Architecture::X86_64,
        os: TargetOs::Linux,
        byte_order: ByteOrder::Little,
        pointer_width: PointerWidth::Bits64,
    };

    pub const AARCH64_LINUX: Self = Self {
        architecture: Architecture::Aarch64,
        os: TargetOs::Linux,
        byte_order: ByteOrder::Little,
        pointer_width: PointerWidth::Bits64,
    };

    pub const AARCH64_MACOS: Self = Self {
        architecture: Architecture::Aarch64,
        os: TargetOs::Macos,
        byte_order: ByteOrder::Little,
        pointer_width: PointerWidth::Bits64,
    };

    pub const X86_64_MACOS: Self = Self {
        architecture: Architecture::X86_64,
        os: TargetOs::Macos,
        byte_order: ByteOrder::Little,
        pointer_width: PointerWidth::Bits64,
    };

    #[must_use]
    pub const fn for_arch_os(architecture: Architecture, os: TargetOs) -> Self {
        Self {
            architecture,
            os,
            byte_order: ByteOrder::Little,
            pointer_width: PointerWidth::Bits64,
        }
    }

    #[must_use]
    pub const fn object_format(self) -> ObjectFormat {
        match (self.architecture, self.os) {
            (Architecture::X86_64 | Architecture::Aarch64, TargetOs::Linux) => ObjectFormat::Elf,
            (Architecture::X86_64 | Architecture::Aarch64, TargetOs::Macos) => ObjectFormat::MachO,
        }
    }

    #[must_use]
    pub const fn calling_convention(self) -> CallingConvention {
        match (self.architecture, self.os) {
            (Architecture::X86_64, TargetOs::Linux | TargetOs::Macos) => CallingConvention::SystemV,
            (Architecture::Aarch64, TargetOs::Linux | TargetOs::Macos) => {
                CallingConvention::Aapcs64
            }
        }
    }

    #[must_use]
    pub const fn min_page_size(self) -> u64 {
        match (self.architecture, self.os) {
            (Architecture::Aarch64, TargetOs::Macos) => 16 * 1024,
            (Architecture::X86_64, TargetOs::Linux | TargetOs::Macos)
            | (Architecture::Aarch64, TargetOs::Linux) => 4 * 1024,
        }
    }
}

/// Semantic classification of a frame or function (e.g. runtime internal,
/// signal trampoline, interpreter) so unwinders and UIs can filter or annotate
/// non-user code without hardcoding symbol names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum CodeRole {
    #[default]
    Ordinary,

    Wrapper,

    RuntimeInternal,

    Panic,

    StackSwitch,

    Outermost,

    TrapEntry,

    SignalTrampoline,

    Dispatch,

    Interpreter,

    /// A standard library, which is not the user's code: steps pass over it.
    /// Unlike the runtime, it is what the program chose to call, so profiles
    /// list it.
    Library,
}

#[must_use]
pub const fn role_number(role: CodeRole) -> u8 {
    match role {
        CodeRole::Ordinary => 0,
        CodeRole::Wrapper => 1,
        CodeRole::RuntimeInternal => 2,
        CodeRole::Panic => 3,
        CodeRole::StackSwitch => 4,
        CodeRole::Outermost => 5,
        CodeRole::TrapEntry => 6,
        CodeRole::SignalTrampoline => 7,
        CodeRole::Dispatch => 8,
        CodeRole::Interpreter => 9,
        CodeRole::Library => 10,
    }
}

#[must_use]
pub const fn role_of(number: u8) -> Option<CodeRole> {
    Some(match number {
        0 => CodeRole::Ordinary,
        1 => CodeRole::Wrapper,
        2 => CodeRole::RuntimeInternal,
        3 => CodeRole::Panic,
        4 => CodeRole::StackSwitch,
        5 => CodeRole::Outermost,
        6 => CodeRole::TrapEntry,
        7 => CodeRole::SignalTrampoline,
        8 => CodeRole::Dispatch,
        9 => CodeRole::Interpreter,
        10 => CodeRole::Library,
        _ => return None,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u8)]
pub enum Truncation {
    NoUnwindInfo = 1,

    FramePointerNotKept = 2,

    StackCopyExhausted = 3,

    UnmappedAddress = 4,

    DepthLimit = 5,

    ChainEnded = 6,

    InvalidCaller = 7,

    NoStack = 8,

    StackSwitch = 9,

    AwaitChainEnded = 10,

    Unreadable = 11,

    InterpretedUnknown = 12,

    InterpretedEnded = 13,

    InterpretedUnplaced = 14,

    ChainLimit = 15,

    StackShortened = 16,
}

impl Truncation {
    pub const ALL: [Self; 16] = [
        Self::NoUnwindInfo,
        Self::FramePointerNotKept,
        Self::StackCopyExhausted,
        Self::UnmappedAddress,
        Self::DepthLimit,
        Self::ChainEnded,
        Self::InvalidCaller,
        Self::NoStack,
        Self::StackSwitch,
        Self::AwaitChainEnded,
        Self::Unreadable,
        Self::InterpretedUnknown,
        Self::InterpretedEnded,
        Self::InterpretedUnplaced,
        Self::ChainLimit,
        Self::StackShortened,
    ];

    #[must_use]
    pub fn from_number(number: u64) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| *kind as u64 == number)
    }

    #[must_use]
    pub const fn describe(self) -> &'static str {
        match self {
            Self::NoUnwindInfo => "no unwind information",
            Self::FramePointerNotKept => "frame pointer not kept",
            Self::StackCopyExhausted => "stack copy exhausted",
            Self::UnmappedAddress => "unmapped return address",
            Self::DepthLimit => "depth limit",
            Self::ChainEnded => "frame chain ended",
            Self::InvalidCaller => "invalid caller",
            Self::NoStack => "no stack",
            Self::StackSwitch => "frames before a stack switch not captured",
            Self::AwaitChainEnded => "chain of awaits ended",
            Self::Unreadable => "unwinding could not read the stack",
            Self::InterpretedUnknown => "interpreted frames unknown",
            Self::InterpretedEnded => "interpreted frames ended early",
            Self::InterpretedUnplaced => "interpreted frames not placed among the native ones",
            Self::ChainLimit => "kernel call chain limit",
            Self::StackShortened => "stack copy shortened while microscope caught up",
        }
    }
}
