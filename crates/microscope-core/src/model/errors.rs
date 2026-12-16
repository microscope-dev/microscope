use std::fmt;
use std::sync::Arc;

use super::{
    ExecutionContext, ImageAddress, InspectionExhaustion, LineNumber, ModuleId, ModuleImageId,
    StackFrameId, TypeId, TypeInfo, VirtualAddress,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DereferenceUnavailableReason {
    Null,

    UnspecifiedPointee,

    UnsupportedPointee(Arc<str>),

    AddressClass(u64),

    Unavailable(VariableUnavailableReason),

    Malformed(VariableMalformedReason),
}

impl fmt::Display for DereferenceUnavailableReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => formatter.write_str("cannot dereference a null pointer"),
            Self::UnspecifiedPointee => {
                formatter.write_str("the pointer has no concrete pointee type")
            }
            Self::UnsupportedPointee(description) => formatter.write_str(description),
            Self::AddressClass(class) => {
                write!(formatter, "address class {class} is unsupported")
            }
            Self::Unavailable(reason) => reason.fmt(formatter),
            Self::Malformed(reason) => write!(formatter, "malformed: {}", reason.description),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DereferenceTarget {
    Address(VirtualAddress),
    ImplicitPointer {
        debug_info_offset: u64,
        byte_offset: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DereferenceReference {
    #[doc(hidden)]
    pub stop_id: crate::StopId,
    #[doc(hidden)]
    pub context: ExecutionContext,
    #[doc(hidden)]
    pub frame: StackFrameId,
    #[doc(hidden)]
    pub module: ModuleId,
    #[doc(hidden)]
    pub image: ModuleImageId,
    #[doc(hidden)]
    pub context_address: Option<ImageAddress>,
    #[doc(hidden)]
    pub target_type: TypeId,
    #[doc(hidden)]
    pub target: DereferenceTarget,
}

impl DereferenceReference {
    #[must_use]
    pub const fn context(&self) -> ExecutionContext {
        self.context
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DereferenceState {
    NotApplicable,

    Available(Box<DereferenceReference>),

    Unavailable {
        pointee: Option<Box<TypeInfo>>,

        reason: DereferenceUnavailableReason,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsupportedVariableFeature {
    EntryValue,

    ParameterReference,

    CrossDieEvaluation,

    Tls,

    AddressSpace,

    CompositeLocation,

    ImplicitPointer,

    WasmLocation,

    RegisterClass,

    TypedValue,

    AlternativeLocations,

    TypeRepresentation,

    RuntimeAggregateLocation,

    ScalarRepresentation,

    ExpressionOperation,

    ReturnPlace,
}

impl fmt::Display for UnsupportedVariableFeature {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::EntryValue => "DWARF entry values",
            Self::ParameterReference => "DWARF parameter references",
            Self::CrossDieEvaluation => "cross-entry DWARF evaluation",
            Self::Tls => "thread-local storage",
            Self::AddressSpace => "non-default address spaces",
            Self::CompositeLocation => "composite DWARF locations",
            Self::ImplicitPointer => "DWARF implicit pointers",
            Self::WasmLocation => "WebAssembly locations",
            Self::RegisterClass => "the requested register class",
            Self::TypedValue => "the requested typed DWARF value",
            Self::AlternativeLocations => "simultaneous alternative DWARF locations",
            Self::TypeRepresentation => "the source type representation",
            Self::ExpressionOperation => "the DWARF expression operation",
            Self::RuntimeAggregateLocation => "the runtime aggregate location",
            Self::ScalarRepresentation => "the scalar representation",
            Self::ReturnPlace => "returning this type by the function's calling convention",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ValueBitRange {
    pub offset: u64,

    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OptimizedOutReason {
    NoLocation,

    EmptyLocation,

    UndefinedPieces {
        /// Undefined destination ranges in source-value bit coordinates.
        ranges: Arc<[ValueBitRange]>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CallFrameUnavailableReason {
    NoInstructionContext,

    UnwindTerminated(Arc<str>),

    TailCall,

    Suspended,

    Interpreted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EntryValueUnavailableReason {
    NoCaller,

    NoCallSite,

    TargetMismatch,

    UnknownTarget,

    TailCalls,

    NoParameter,

    DiscardedState,

    Caller(Box<VariableUnavailableReason>),
}

impl fmt::Display for EntryValueUnavailableReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoCaller => formatter.write_str("the frame has no caller to recover it from"),
            Self::NoCallSite => {
                formatter.write_str("the caller's debug information describes no call here")
            }
            Self::TargetMismatch => {
                formatter.write_str("the caller called another function, which jumped here")
            }
            Self::UnknownTarget => formatter.write_str("the caller's call target is unknown"),
            Self::TailCalls => {
                formatter.write_str("tail calls may have entered the function again since")
            }
            Self::NoParameter => formatter.write_str("the call site does not describe it"),
            Self::DiscardedState => {
                formatter.write_str("a tail call passed it from state its jump discarded")
            }
            Self::Caller(reason) => write!(formatter, "the caller cannot provide it: {reason}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TlsUnavailableReason {
    ModuleIdentityUnavailable,

    ProviderUnavailable,

    LookupFailed(Arc<str>),

    NoThread,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueAccessUnavailableReason {
    UnspecifiedPointee,

    NotPointerOrReference,

    AddressClass(u64),

    NullPointer,

    AddressOverflow,

    NoConcreteObjectAddress,

    NonIntegralBitField,

    InactiveVariant(Option<Arc<str>>),

    UndescribedClosure,

    UnknownLength,

    ImplicitPointerOutOfBounds {
        offset: i64,

        size: u64,

        containing_size: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VariableUnavailableReason {
    OptimizedOut(OptimizedOutReason),

    UnavailableAtInstruction,

    NoInstructionContext,

    Unsupported(UnsupportedVariableFeature),

    MemoryInaccessible {
        address: VirtualAddress,

        requested: u64,

        completed: u64,

        next_address: VirtualAddress,
    },

    RegisterUnavailable(Arc<str>),

    RegisterNotSaved(Arc<str>),

    CallFrameUnavailable(CallFrameUnavailableReason),

    EntryValue(EntryValueUnavailableReason),

    TlsUnavailable(TlsUnavailableReason),

    ValueAccess(ValueAccessUnavailableReason),

    EvaluationLimit,

    NoTask,

    InspectionLimit(InspectionExhaustion),

    BelowStackPointer {
        address: VirtualAddress,
    },

    NotSavedAcrossAwait {
        line: LineNumber,
    },

    Unbound,

    Interpreted(Arc<str>),

    IndexOutOfBounds {
        index: i128,

        lower_bound: i128,

        count: u64,
    },
}

impl fmt::Display for VariableUnavailableReason {
    #[expect(
        clippy::too_many_lines,
        reason = "every public unavailable category has one stable user-facing diagnosis"
    )]
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OptimizedOut(
                OptimizedOutReason::NoLocation | OptimizedOutReason::EmptyLocation,
            ) => formatter.write_str("the value is optimized out"),
            Self::OptimizedOut(OptimizedOutReason::UndefinedPieces { ranges }) => {
                formatter.write_str("the value is partially optimized out in ")?;
                for (index, range) in ranges.iter().enumerate() {
                    if index != 0 {
                        formatter.write_str(", ")?;
                    }

                    write!(
                        formatter,
                        "bits {}..{}",
                        range.offset,
                        range.offset.saturating_add(range.size)
                    )?;
                }

                Ok(())
            }
            Self::UnavailableAtInstruction => {
                formatter.write_str("the value is unavailable at the current instruction")
            }
            Self::NoInstructionContext => {
                formatter.write_str("no instruction context is available to select the value")
            }
            Self::Unsupported(feature) => {
                write!(formatter, "unsupported variable feature: {feature}")
            }

            Self::MemoryInaccessible {
                address,
                requested,
                completed,
                next_address,
            } => write!(
                formatter,
                "memory is inaccessible at {next_address}; read {completed} of {requested} bytes from {address}"
            ),
            Self::RegisterUnavailable(register) => {
                write!(formatter, "register {register} is unavailable")
            }
            Self::RegisterNotSaved(register) => write!(
                formatter,
                "register {register} was not saved by the frame's callees"
            ),
            Self::CallFrameUnavailable(CallFrameUnavailableReason::NoInstructionContext) => {
                formatter.write_str("the instruction has no call-frame context")
            }
            Self::CallFrameUnavailable(CallFrameUnavailableReason::UnwindTerminated(reason)) => {
                write!(formatter, "the call-frame address is unavailable: {reason}")
            }
            Self::CallFrameUnavailable(CallFrameUnavailableReason::TailCall) => {
                formatter.write_str("a tail call discarded the frame")
            }
            Self::CallFrameUnavailable(CallFrameUnavailableReason::Suspended) => {
                formatter.write_str("the frame is suspended, and is on no stack")
            }
            Self::CallFrameUnavailable(CallFrameUnavailableReason::Interpreted) => {
                formatter.write_str("the frame is interpreted, and has no machine frame")
            }
            Self::EntryValue(reason) => {
                write!(formatter, "the entry value is unavailable: {reason}")
            }
            Self::TlsUnavailable(TlsUnavailableReason::ModuleIdentityUnavailable) => {
                formatter.write_str("the module has no TLS loader identity")
            }
            Self::TlsUnavailable(TlsUnavailableReason::ProviderUnavailable) => {
                formatter.write_str("no compatible TLS provider is available")
            }
            Self::TlsUnavailable(TlsUnavailableReason::LookupFailed(reason)) => {
                write!(formatter, "TLS lookup failed: {reason}")
            }
            Self::TlsUnavailable(TlsUnavailableReason::NoThread) => {
                formatter.write_str("a parked task has no thread-local storage")
            }
            Self::ValueAccess(ValueAccessUnavailableReason::UnspecifiedPointee) => {
                formatter.write_str("the pointer has no concrete pointee type")
            }
            Self::ValueAccess(ValueAccessUnavailableReason::NotPointerOrReference) => {
                formatter.write_str("the value is not a pointer or reference")
            }
            Self::ValueAccess(ValueAccessUnavailableReason::AddressClass(class)) => {
                write!(formatter, "pointer address class {class} is unsupported")
            }
            Self::ValueAccess(ValueAccessUnavailableReason::NullPointer) => {
                formatter.write_str("cannot dereference a null pointer")
            }
            Self::ValueAccess(ValueAccessUnavailableReason::UnknownLength) => {
                formatter.write_str("the array's length is not described; index its elements")
            }
            Self::ValueAccess(ValueAccessUnavailableReason::AddressOverflow) => {
                formatter.write_str("value address arithmetic overflowed")
            }
            Self::ValueAccess(ValueAccessUnavailableReason::NoConcreteObjectAddress) => {
                formatter.write_str("the value has no concrete containing-object address")
            }
            Self::ValueAccess(ValueAccessUnavailableReason::NonIntegralBitField) => {
                formatter.write_str("non-integral bit-fields are unsupported")
            }
            Self::ValueAccess(ValueAccessUnavailableReason::UndescribedClosure) => {
                formatter.write_str("debug information does not describe what the closure captured")
            }
            Self::ValueAccess(ValueAccessUnavailableReason::InactiveVariant(name)) => {
                if let Some(name) = name {
                    write!(formatter, "the member belongs to inactive variant '{name}'")
                } else {
                    formatter.write_str("the member belongs to an inactive variant")
                }
            }

            Self::ValueAccess(ValueAccessUnavailableReason::ImplicitPointerOutOfBounds {
                offset,
                size,
                containing_size,
            }) => write!(
                formatter,
                "implicit-pointer range at offset {offset} with size {size} is outside its {containing_size}-byte object"
            ),
            Self::EvaluationLimit => {
                formatter.write_str("DWARF expression evaluation limit exceeded")
            }
            Self::NoTask => formatter.write_str("the thread runs no task"),
            Self::NotSavedAcrossAwait { line } => write!(
                formatter,
                "the value was not kept across the await at line {line}, which this call resumed from"
            ),
            Self::BelowStackPointer { address } => write!(
                formatter,
                "the pointer is stale: {address} is below the frame's stack pointer, in memory only its callees use"
            ),
            Self::InspectionLimit(exhaustion) => write!(
                formatter,
                "{:?} limit {} exhausted after {} while requesting {}",
                exhaustion.resource, exhaustion.limit, exhaustion.used, exhaustion.requested
            ),
            Self::Unbound => {
                formatter.write_str("the variable is unbound: not yet assigned, or deleted")
            }
            Self::Interpreted(reason) => write!(formatter, "the interpreter's object: {reason}"),
            Self::IndexOutOfBounds {
                index,
                lower_bound,
                count,
            } => write!(
                formatter,
                "index {index} is outside the source bounds starting at {lower_bound} with {count} elements"
            ),
        }
    }
}

impl From<UnsupportedVariableFeature> for VariableUnavailableReason {
    fn from(feature: UnsupportedVariableFeature) -> Self {
        Self::Unsupported(feature)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariableMalformedKind {
    InvalidAttribute,

    InvalidReference,

    InvalidTypeGraph,

    InvalidLocationList,

    InvalidExpression,

    InconsistentLayout,

    InvalidConstant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableMalformedReason {
    pub kind: VariableMalformedKind,

    pub description: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VariableInvalidReason {
    BooleanRepresentation(u128),
}

impl fmt::Display for VariableInvalidReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BooleanRepresentation(value) => {
                write!(formatter, "invalid boolean representation {value}")
            }
        }
    }
}
