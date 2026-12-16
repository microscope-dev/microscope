use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use super::{
    ByteOrder, DereferenceState, ExecutionContext, GlobalVariableId, InspectionCompletion,
    InspectionExhaustion, InspectionUsage, LoadedModule, ModuleId, ModuleImageId, SourceLocation,
    StackFrameId, TargetDescription, TypeInfo, ValueChildren, ValueChildrenReference,
    VariableInvalidReason, VariableMalformedReason, VariableUnavailableReason, VariableValue,
    VariableValueSource, VirtualAddress,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextSummary {
    pub bytes: Arc<[u8]>,

    pub completion: TextCompletion,

    pub extent: Option<u64>,
}

impl TextSummary {
    pub const MAX_BYTES: usize = 256;

    #[must_use]
    pub fn from_units(
        raw: &[u8],
        width: usize,
        byte_order: ByteOrder,
        completion: TextCompletion,
    ) -> Self {
        debug_assert!(
            matches!(width, 2 | 4),
            "text units are 2 or 4 bytes wide, not {width}",
        );
        let units = raw.chunks_exact(width).map(|unit| {
            let mut word = [0_u8; 4];
            let (bytes, from_bytes): (_, fn([u8; 4]) -> u32) = match byte_order {
                ByteOrder::Little => (word.get_mut(..unit.len()), u32::from_le_bytes),
                ByteOrder::Big => (
                    4_usize
                        .checked_sub(unit.len())
                        .and_then(|start| word.get_mut(start..)),
                    u32::from_be_bytes,
                ),
            };
            let Some(bytes) = bytes else {
                return 0xfffd;
            };

            bytes.copy_from_slice(unit);
            from_bytes(word)
        });
        let characters: Box<dyn Iterator<Item = char>> = if width == 2 {
            Box::new(
                char::decode_utf16(units.map(|unit| u16::try_from(unit).unwrap_or(0xfffd)))
                    .map(|character| character.unwrap_or(char::REPLACEMENT_CHARACTER)),
            )
        } else {
            Box::new(units.map(|unit| char::from_u32(unit).unwrap_or(char::REPLACEMENT_CHARACTER)))
        };

        let mut text = String::new();
        let mut cut = false;

        for character in characters {
            if text.len() + character.len_utf8() > Self::MAX_BYTES {
                cut = true;
                break;
            }

            text.push(character);
        }

        Self {
            extent: None,
            bytes: Arc::from(text.into_bytes()),
            completion: match completion {
                TextCompletion::Complete if cut => TextCompletion::Truncated { length: None },
                completion => completion,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextCompletion {
    /// Every byte was read.
    Complete,

    /// Reading stopped at the byte limit; `length` is set when the string records its length.
    Truncated { length: Option<u64> },

    /// The text continues into memory that could not be read.
    Unreadable { address: VirtualAddress },

    Limited {
        length: Option<u64>,
        exhaustion: InspectionExhaustion,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewName {
    pub source: Arc<str>,

    pub line: u32,

    pub header: Arc<str>,

    pub extend: bool,
}

impl fmt::Display for ViewName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let keyword = if self.extend { "extend " } else { "" };
        write!(
            formatter,
            "{}:{} `{keyword}{}`",
            self.source, self.line, self.header
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentedShape {
    Text,

    Value,

    Dynamic,

    Empty,

    Sequence,

    Map,

    Record,

    Formatted,

    Raw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentedCount {
    Exact(u64),

    AtLeast(u64),
}

impl PresentedCount {
    #[must_use]
    pub const fn known(self) -> u64 {
        match self {
            Self::Exact(count) | Self::AtLeast(count) => count,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ViewProblem {
    CheckFailed {
        check: Arc<str>,

        detail: Option<Arc<str>>,
    },

    /// The program state could not provide a value the view needed.
    Unavailable(VariableUnavailableReason),

    /// The view asked for something the debugger refuses at this stop.
    Refused(Arc<str>),

    /// The view declares one count and generates another.
    CountMismatch { declared: u64, generated: u64 },

    /// A generator repeated an earlier element at this position.
    Cycle { at: u64 },

    /// Nesting exceeded the maximum view depth.
    TooDeep { depth: u32 },

    /// Generators exceeded the maximum number of elements for a view.
    TooMany { limit: u64 },

    /// A visualizer Wasm kernel failed or misused the host interface.
    Kernel { kernel: Arc<str>, reason: Arc<str> },

    /// The debugger failed presenting the value; a defect in microscope.
    Internal(Arc<str>),
}

impl fmt::Display for ViewProblem {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CheckFailed {
                check,
                detail: Some(detail),
            } => write!(formatter, "check `{check}` failed: {detail}"),
            Self::CheckFailed {
                check,
                detail: None,
            } => write!(formatter, "check `{check}` failed"),
            Self::Unavailable(reason) => reason.fmt(formatter),
            Self::Refused(message) | Self::Internal(message) => formatter.write_str(message),
            Self::CountMismatch {
                declared,
                generated,
            } => write!(
                formatter,
                "the view declares {declared} elements and generates {generated}"
            ),
            Self::Cycle { at } => write!(
                formatter,
                "cycle at element {at}: it leads back to a node already visited"
            ),
            Self::TooDeep { depth } => {
                write!(formatter, "the tree is deeper than {depth} levels")
            }
            Self::TooMany { limit } => write!(
                formatter,
                "the view generates more than {limit} elements without a count"
            ),
            Self::Kernel { kernel, reason } => {
                write!(formatter, "kernel `{kernel}` failed: {reason}")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Presentation {
    pub view: Arc<ViewName>,
    pub shape: PresentedShape,

    pub count: Option<PresentedCount>,

    pub summary: Arc<str>,

    pub detail: Option<Arc<str>>,

    pub children: ValueChildren,

    pub problem: Option<ViewProblem>,

    pub number: Option<Arc<InspectedValue>>,

    pub presented: Option<Arc<InspectedValue>>,

    pub visualizers: Arc<[Visualizer]>,
}

pub const RUST_TUPLES: &str = "Rust tuples";

impl Presentation {
    #[must_use]
    pub fn text(&self) -> &Arc<str> {
        self.detail.as_ref().unwrap_or(&self.summary)
    }

    #[must_use]
    pub fn is_rust_tuple(&self) -> bool {
        &*self.view.source == "microscope" && &*self.view.header == RUST_TUPLES
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Visualizer {
    pub renderer: Arc<crate::Renderer>,
    pub inputs: Arc<VisualizerReference>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualizerReference {
    #[doc(hidden)]
    pub children: Arc<ValueChildrenReference>,

    #[doc(hidden)]
    pub index: usize,
}

impl VisualizerReference {
    #[must_use]
    pub fn stop_id(&self) -> crate::StopId {
        self.children.stop_id
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VariableState {
    Available {
        source: VariableValueSource,

        raw: Option<Arc<[u8]>>,

        value: VariableValue,

        dereference: DereferenceState,

        children: ValueChildren,

        text: Option<Arc<TextSummary>>,

        presentation: Option<Arc<Presentation>>,
    },

    Unavailable(VariableUnavailableReason),

    Invalid {
        source: VariableValueSource,

        raw: Arc<[u8]>,

        reason: VariableInvalidReason,
    },

    Malformed(VariableMalformedReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InspectedValue {
    pub type_info: Option<TypeInfo>,

    pub state: VariableState,

    pub completion: InspectionCompletion,

    pub usage: InspectionUsage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VariableKind {
    Parameter,

    Result,

    Local,

    Global,

    Returned,

    Captured,

    Module,

    Unnamed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlobalVariableVisibility {
    External,

    CompilationUnit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GlobalVariableType {
    Resolved(TypeInfo),

    Unsupported(Arc<str>),

    Malformed(VariableMalformedReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalVariableInfo {
    pub id: GlobalVariableId,

    pub name: Arc<str>,

    pub qualified_name: Arc<str>,

    pub linkage_name: Option<Arc<str>>,

    pub declaration: Option<SourceLocation>,

    pub type_info: GlobalVariableType,

    pub visibility: GlobalVariableVisibility,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalVariableCandidate {
    pub id: GlobalVariableId,

    pub qualified_name: Arc<str>,

    pub declaration_path: Option<Arc<PathBuf>>,

    pub declaration: Option<SourceLocation>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GlobalVariableReference {
    pub module: ModuleId,

    pub image: ModuleImageId,

    pub variable: GlobalVariableId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedGlobalVariableInfo {
    pub module: Option<LoadedModule>,

    pub image: ModuleImageId,

    pub variable: GlobalVariableInfo,

    pub selector: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalVariablePage {
    pub revision: u64,

    pub offset: u64,

    pub total: u64,

    pub variables: Arc<[LoadedGlobalVariableInfo]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variable {
    pub kind: VariableKind,

    pub global: Option<GlobalVariableReference>,

    pub name: Arc<str>,

    pub declaration: Option<SourceLocation>,

    pub type_info: Option<TypeInfo>,

    pub unresolved_shape: Option<ShapeUnresolvedReason>,

    pub state: VariableState,

    pub unnamed: Option<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShapeUnresolvedReason {
    NoDictionary,

    DictionaryUnavailable(VariableUnavailableReason),

    UnreliableDictionary,

    ModuleDataUnavailable(VariableUnavailableReason),

    ForeignType,

    UndescribedType,

    MismatchedShape,

    Malformed(Arc<str>),
}

impl fmt::Display for ShapeUnresolvedReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoDictionary => formatter.write_str("the function has no type dictionary here"),
            Self::DictionaryUnavailable(reason) => {
                write!(formatter, "the type dictionary is unavailable: {reason}")
            }
            Self::UnreliableDictionary => formatter.write_str(
                "optimized code may not have stored its type dictionary where described",
            ),
            Self::ModuleDataUnavailable(reason) => {
                write!(
                    formatter,
                    "the runtime's type table is unavailable: {reason}"
                )
            }
            Self::ForeignType => {
                formatter.write_str("the type argument is described by another module")
            }
            Self::UndescribedType => {
                formatter.write_str("no debug information describes the type argument")
            }
            Self::MismatchedShape => {
                formatter.write_str("the type argument is laid out unlike its shape")
            }
            Self::Malformed(description) => write!(
                formatter,
                "the type dictionary's debug information is malformed: {description}"
            ),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DereferencedValue {
    pub type_info: TypeInfo,

    pub state: VariableState,

    pub completion: InspectionCompletion,

    pub usage: InspectionUsage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariableSnapshot {
    pub revision: u64,

    pub stop_id: crate::StopId,

    pub context: ExecutionContext,

    pub stack_frame: StackFrameId,

    pub frame: crate::PresentedFrame,

    pub frame_address: Option<VirtualAddress>,

    pub target: TargetDescription,

    pub variables: Arc<[Variable]>,

    pub completion: InspectionCompletion,

    pub usage: InspectionUsage,
}
