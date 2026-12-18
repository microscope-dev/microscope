use std::fmt;

macro_rules! address_type {
    ($name:ident, $description:literal) => {
        #[doc = $description]
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(u64);

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({:#x})", stringify!($name), self.0)
            }
        }

        impl $name {
            #[must_use]
            pub const fn new(value: u64) -> Self {
                Self(value)
            }

            #[must_use]
            pub const fn get(self) -> u64 {
                self.0
            }

            #[must_use]
            pub const fn wrapping_add(self, bytes: u64) -> Self {
                Self(self.0.wrapping_add(bytes))
            }

            #[must_use]
            pub const fn checked_add(self, bytes: u64) -> Option<Self> {
                match self.0.checked_add(bytes) {
                    Some(address) => Some(Self(address)),
                    None => None,
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{:#x}", self.0)
            }
        }

        impl fmt::LowerHex for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::LowerHex::fmt(&self.0, f)
            }
        }

        impl fmt::UpperHex for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::UpperHex::fmt(&self.0, f)
            }
        }
    };
}

address_type!(
    ImageAddress,
    "An address in the address space described by a module image."
);
address_type!(
    VirtualAddress,
    "An address in the virtual address space of a running process."
);

pub use microscope_primitives::model::{
    Architecture, ByteOrder, CodeRole, Pid, PointerWidth, TargetDescription, TargetOs, Tid,
};

/// Offset added to an [`ImageAddress`] to obtain its [`VirtualAddress`].
///
/// Stored as a wrapping `u64` difference because a PIE or relocated mapping can
/// sit either above or below its link-time address.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LoadBias(u64);

impl LoadBias {
    #[must_use]
    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> u64 {
        self.0
    }

    #[must_use]
    pub const fn between(image: ImageAddress, loaded: VirtualAddress) -> Self {
        Self(loaded.get().wrapping_sub(image.get()))
    }

    #[must_use]
    pub const fn load(self, address: ImageAddress) -> Option<VirtualAddress> {
        match self.0.checked_add(address.get()) {
            Some(loaded) => Some(VirtualAddress::new(loaded)),
            None => None,
        }
    }

    #[must_use]
    pub const fn unload(self, address: VirtualAddress) -> Option<ImageAddress> {
        match address.get().checked_sub(self.0) {
            Some(image) => Some(ImageAddress::new(image)),
            None => None,
        }
    }

    #[must_use]
    pub const fn wrapping_load(self, address: ImageAddress) -> VirtualAddress {
        VirtualAddress::new(address.get().wrapping_add(self.0))
    }

    #[must_use]
    pub const fn wrapping_unload(self, address: VirtualAddress) -> ImageAddress {
        ImageAddress::new(address.get().wrapping_sub(self.0))
    }
}

impl fmt::Debug for LoadBias {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LoadBias({:#x})", self.0)
    }
}

impl fmt::Display for LoadBias {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x}", self.0)
    }
}

impl fmt::LowerHex for LoadBias {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::LowerHex::fmt(&self.0, f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AddressRange<A> {
    pub start: A,

    pub end: A,
}

impl<A: Copy + Ord> AddressRange<A> {
    #[must_use]
    pub fn contains(self, address: A) -> bool {
        self.start <= address && address < self.end
    }

    #[must_use]
    pub fn is_empty(self) -> bool {
        self.end <= self.start
    }
}

#[macro_export]
#[doc(hidden)]
macro_rules! id_type {
    ($name:ident, $description:literal) => {
        #[doc = $description]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(u32);

        impl $name {
            #[doc(hidden)]
            #[must_use]
            pub const fn new(value: u32) -> Self {
                Self(value)
            }

            #[must_use]
            #[allow(dead_code, reason = "a crate's own identifier may only index")]
            pub const fn get(self) -> u32 {
                self.0
            }

            #[doc(hidden)]
            #[must_use]
            #[allow(dead_code, reason = "not every identifier indexes a slice")]
            pub const fn index(self) -> usize {
                self.0 as usize
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

pub use crate::id_type;

#[macro_export]
#[doc(hidden)]
macro_rules! numeric_id {
    ($name:ident, $description:literal) => {
        #[doc = $description]
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(u64);

        impl $name {
            #[must_use]
            pub const fn new(value: u64) -> Self {
                Self(value)
            }

            #[must_use]
            pub const fn get(self) -> u64 {
                self.0
            }
        }

        impl ::std::fmt::Display for $name {
            fn fmt(&self, f: &mut ::std::fmt::Formatter<'_>) -> ::std::fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

pub use crate::numeric_id;

id_type!(
    ModuleImageId,
    "Identifies a module image within a debug session."
);
id_type!(
    ModuleId,
    "Identifies a loaded module within a debug session."
);
id_type!(FunctionId, "Identifies a function within a module image.");
id_type!(
    CodeInstanceId,
    "Identifies one concrete code instance within a module image."
);
id_type!(
    LineSequenceId,
    "Identifies one contiguous line-program sequence within a module image."
);
id_type!(
    SourceFileId,
    "Identifies a source file within a module image."
);
id_type!(
    SymbolId,
    "Identifies a linker symbol within a module image."
);
id_type!(
    SectionId,
    "Identifies an allocated section within a module image."
);
id_type!(
    GlobalVariableId,
    "Identifies a global variable within a module image."
);
id_type!(
    TypeId,
    "Identifies a normalized type within a module image."
);

id_type!(
    StackFrameId,
    "Identifies a frame of one thread's backtrace at one stop by its level."
);
id_type!(
    RegisterId,
    "Identifies a register within a target architecture."
);

impl StackFrameId {
    pub const INNERMOST: Self = Self(0);
}

numeric_id!(
    ProcessId,
    "Identifies an inferior process; local attach accepts an operating-system process ID."
);
numeric_id!(
    ThreadId,
    "Identifies a thread within a debug session by its platform value."
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuntimeId(u32);

impl RuntimeId {
    #[must_use]
    pub const fn new(value: u32) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn get(self) -> u32 {
        self.0
    }
}

impl fmt::Display for RuntimeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}
