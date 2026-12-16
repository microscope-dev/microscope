use std::fmt;
use std::sync::Arc;

use super::{
    ArrayDimension, BaseClass, Enumerator, ExecutionContext, ImageAddress, IntegerValue, ModuleId,
    ModuleImageId, RecordMember, RegisterDescriptor, StackFrameId, TargetDescription, TypeId,
    TypeInfo, VariableState, VariableUnavailableReason, Variant, VirtualAddress,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FloatValue {
    Binary16(u16),

    BFloat16(u16),

    Binary32(u32),

    Binary64(u64),

    Binary128(u128),

    X87Extended {
        significand: u64,

        sign_exponent: u16,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScalarValue {
    Boolean(bool),

    Signed(i128),
    Unsigned(u128),

    /// An integer too wide for 128 bits, as its little-endian bytes.
    Wide {
        signed: bool,
        bytes: Arc<[u8]>,
    },

    Floating(FloatValue),

    Complex {
        real: FloatValue,
        imaginary: FloatValue,
    },
}

/// Writes a wide integer's little-endian two's complement bytes in decimal.
#[must_use]
pub fn wide_decimal(signed: bool, bytes: &[u8]) -> String {
    let negative = signed && bytes.last().is_some_and(|top| top & 0x80 != 0);
    let mut magnitude = bytes.to_vec();
    if negative {
        let mut carry = true;
        for byte in &mut magnitude {
            (*byte, carry) = (!*byte).overflowing_add(u8::from(carry));
        }
    }

    let mut digits = Vec::new();
    while magnitude.iter().any(|byte| *byte != 0) {
        let mut remainder = 0_u32;
        for byte in magnitude.iter_mut().rev() {
            let value = (remainder << 8) | u32::from(*byte);
            *byte = u8::try_from(value / 10).unwrap_or(u8::MAX);
            remainder = value % 10;
        }
        digits.push(char::from_digit(remainder, 10).unwrap_or('?'));
    }

    if digits.is_empty() {
        digits.push('0');
    }
    if negative {
        digits.push('-');
    }
    digits.iter().rev().collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressValue {
    pub address: VirtualAddress,

    pub function: Option<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VariableValue {
    /// A supported scalar value.
    Scalar(ScalarValue),

    Enumeration {
        value: IntegerValue,

        matches: Arc<[Enumerator]>,
    },

    /// A concrete thin pointer or reference address.
    Address(AddressValue),

    Function {
        code: Option<VirtualAddress>,

        function: Option<Arc<str>>,
    },

    /// An optimized pointer with no concrete address representation.
    ImplicitPointer,

    /// An array whose elements are available through explicit child pages.
    Array { dimensions: Arc<[ArrayDimension]> },

    /// A Fortran allocatable array the program has not allocated.
    NotAllocated,

    /// A Fortran pointer array that is not associated with a target.
    NotAssociated,

    Slice {
        length: u64,

        /// Runtime capacity when present in the descriptor.
        capacity: Option<u64>,
    },

    /// A structure or class whose bases and members are available through child pages.
    Record,

    /// Overlapping union storage whose interpretations are available through child pages.
    Union,

    Variant {
        discriminant: Option<IntegerValue>,

        active: Option<Arc<Variant>>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueChildRelationship {
    ArrayElement {
        index: u64,

        /// One index per source dimension, including each declared lower bound.
        indices: Arc<[i128]>,
    },

    SliceElement {
        index: u64,
    },

    Member(RecordMember),

    Base(BaseClass),

    Element {
        index: u64,
    },

    Entry {
        index: u64,

        key: Arc<MapKey>,
    },

    Field {
        name: Arc<str>,
    },

    Raw,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MapKey {
    pub type_info: TypeInfo,

    pub state: VariableState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectionLimit {
    Variables,

    MemoryBytes,

    MemoryReads,

    ValueNodes,

    AggregateDepth,

    ExpressionWork,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InspectionLimits {
    pub variables: u64,

    pub value_nodes: u64,

    pub aggregate_depth: u64,

    pub memory_reads: u64,

    pub memory_bytes: u64,

    pub expression_work: u64,
}

impl Default for InspectionLimits {
    fn default() -> Self {
        Self {
            variables: 256,
            value_nodes: 512,
            aggregate_depth: 64,
            memory_reads: 1_024,
            memory_bytes: 256 * 1_024,
            expression_work: 5_120_000,
        }
    }
}

impl InspectionLimits {
    #[must_use]
    pub const fn remaining_after(self, usage: InspectionUsage) -> Self {
        Self {
            variables: self.variables.saturating_sub(usage.variables),
            value_nodes: self.value_nodes.saturating_sub(usage.value_nodes),
            aggregate_depth: self.aggregate_depth.saturating_sub(usage.aggregate_depth),
            memory_reads: self.memory_reads.saturating_sub(usage.memory_reads),
            memory_bytes: self.memory_bytes.saturating_sub(usage.memory_bytes),
            expression_work: self.expression_work.saturating_sub(usage.expression_work),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InspectionUsage {
    pub variables: u64,

    pub value_nodes: u64,

    pub aggregate_depth: u64,

    pub memory_reads: u64,

    pub memory_bytes: u64,

    pub expression_work: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InspectionExhaustion {
    pub resource: InspectionLimit,

    pub limit: u64,

    pub used: u64,

    pub requested: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectionCompletion {
    Complete,

    Truncated(InspectionExhaustion),
}

impl InspectionCompletion {
    #[must_use]
    pub const fn exhaustion(self) -> Option<InspectionExhaustion> {
        match self {
            Self::Complete => None,
            Self::Truncated(exhaustion) => Some(exhaustion),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueStorage {
    Memory(VirtualAddress),

    Bytes {
        source: VariableValueSource,
        raw: Arc<[u8]>,
        start: usize,
        end: usize,
        address: Option<VirtualAddress>,
    },

    ImplicitPointer {
        debug_info_offset: u64,
        byte_offset: i64,
    },

    Composite(CompositeStorage),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositeStorage {
    pub pieces: Arc<[StoragePiece]>,

    pub start: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoragePiece {
    pub offset: u64,
    pub size: u64,
    pub location: PieceLocation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PieceLocation {
    Memory {
        address: VirtualAddress,
        bit_offset: u64,
    },

    Bytes {
        source: VariableValueSource,
        raw: Arc<[u8]>,
        bit_offset: u64,
    },

    ImplicitPointer {
        debug_info_offset: u64,
        byte_offset: i64,
    },

    Undefined,

    Unavailable(VariableUnavailableReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueChildrenReference {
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
    pub storage: ValueStorage,
    #[doc(hidden)]
    pub total: u64,
    #[doc(hidden)]
    pub active_variant: Option<usize>,

    #[doc(hidden)]
    pub view: Option<ViewChildren>,

    #[doc(hidden)]
    pub placement: Option<Arc<ArrayPlacement>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrayPlacement {
    #[doc(hidden)]
    pub dimensions: Arc<[ArrayDimension]>,

    #[doc(hidden)]
    pub strides: Arc<[i64]>,
}

#[derive(Clone)]
pub struct ViewChildren {
    #[doc(hidden)]
    pub bound: Option<Arc<dyn std::any::Any + Send + Sync>>,

    #[doc(hidden)]
    pub elements: u64,

    #[doc(hidden)]
    pub fields: u64,

    #[doc(hidden)]
    pub inner: Option<Arc<ValueChildrenReference>>,

    #[doc(hidden)]
    pub picked: Option<Arc<[u64]>>,
}

impl fmt::Debug for ViewChildren {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ViewChildren")
            .field("elements", &self.elements)
            .field("fields", &self.fields)
            .finish_non_exhaustive()
    }
}

impl PartialEq for ViewChildren {
    fn eq(&self, other: &Self) -> bool {
        let same_view = match (&self.bound, &other.bound) {
            (Some(left), Some(right)) => Arc::ptr_eq(left, right),
            (None, None) => true,
            _ => false,
        };

        same_view
            && self.elements == other.elements
            && self.fields == other.fields
            && self.inner == other.inner
            && self.picked == other.picked
    }
}

impl Eq for ViewChildren {}

impl ValueChildrenReference {
    #[must_use]
    pub const fn stop_id(&self) -> crate::StopId {
        self.stop_id
    }

    #[must_use]
    pub const fn total(&self) -> u64 {
        self.total
    }

    #[must_use]
    pub const fn elements(&self) -> Option<u64> {
        match &self.view {
            Some(view) => Some(view.elements),
            None => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueChildren {
    NotApplicable,

    Available(Arc<ValueChildrenReference>),

    Unavailable(VariableUnavailableReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueChild {
    pub relationship: ValueChildRelationship,

    pub type_info: TypeInfo,

    pub state: VariableState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValueChildPage {
    pub stop_id: crate::StopId,

    pub offset: u64,

    pub total: u64,

    pub children: Arc<[ValueChild]>,

    pub completion: InspectionCompletion,

    pub usage: InspectionUsage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VariableValueSource {
    Memory(VirtualAddress),

    Register(RegisterDescriptor),

    Constant,

    Computed,

    ImplicitPointer,

    Composite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryReadUnavailableReason {
    Inaccessible,
}

impl fmt::Display for MemoryReadUnavailableReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inaccessible => formatter.write_str("memory inaccessible"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryReadCompletion {
    Complete,

    Incomplete {
        next_address: VirtualAddress,

        reason: MemoryReadUnavailableReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryRead {
    pub revision: u64,

    pub stop_id: crate::StopId,

    pub target: TargetDescription,

    pub address: VirtualAddress,

    pub requested: u64,

    pub bytes: Arc<[u8]>,

    pub completion: MemoryReadCompletion,
}
