//! Shared cross-crate core types used across `microscope-core`, `microscope-eval`,
//! `microscope-debuginfo`, `microscope-runtimes`, and `microscope-engine`.

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::model::{
    ArgumentOrigin, CodeInstanceId, GlobalVariableReference, LineNumber, SourceLanguage,
    TypeIdentity, VirtualAddress,
};
use crate::numeric_id;

pub const MAX_WINDOW_BEFORE: u32 = 1024;
pub const MAX_WINDOW_AFTER: u32 = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Span {
    pub start: u32,
    pub end: u32,
}

impl Span {
    #[must_use]
    pub fn new(start: usize, end: usize) -> Self {
        let offset = |value: usize| u32::try_from(value).unwrap_or(u32::MAX);
        Self {
            start: offset(start),
            end: offset(end),
        }
    }

    #[must_use]
    pub fn to(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
        }
    }

    #[must_use]
    pub fn text(self, text: &str) -> &str {
        text.get(self.start as usize..self.end as usize)
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExpressionErrorKind {
    Syntax,

    Limit,

    UnknownName,

    AmbiguousName,

    Type,

    Bounds,

    MissingKey,

    Arithmetic,

    NotAnLvalue,

    Mode,

    Assignment,

    Unsupported,
}

impl ExpressionErrorKind {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Syntax => "syntax",
            Self::Limit => "limit",
            Self::UnknownName => "unknown-name",
            Self::AmbiguousName => "ambiguous-name",
            Self::Type => "type",
            Self::Bounds => "bounds",
            Self::MissingKey => "missing-key",
            Self::Arithmetic => "arithmetic",
            Self::NotAnLvalue => "not-an-lvalue",
            Self::Mode => "mode",
            Self::Assignment => "assignment",
            Self::Unsupported => "unsupported",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpressionError {
    pub kind: ExpressionErrorKind,

    pub span: Span,
    pub message: String,

    pub hint: Option<String>,
}

impl ExpressionError {
    pub fn new(kind: ExpressionErrorKind, span: Span, message: impl Into<String>) -> Self {
        Self {
            kind,
            span,
            message: message.into(),
            hint: None,
        }
    }

    #[must_use]
    pub fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.hint = Some(hint.into());
        self
    }

    pub fn syntax(span: Span, message: impl Into<String>) -> Self {
        Self::new(ExpressionErrorKind::Syntax, span, message)
    }
}

impl fmt::Display for ExpressionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)?;
        if let Some(hint) = &self.hint {
            write!(formatter, " ({hint})")?;
        }

        Ok(())
    }
}

impl std::error::Error for ExpressionError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CWord {
    Signed,
    Unsigned,
    Short,
    Long,
    Char,
    Int,
    Float,
    Double,
}

impl CWord {
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "signed" => Self::Signed,
            "unsigned" => Self::Unsigned,
            "short" => Self::Short,
            "long" => Self::Long,
            "char" => Self::Char,
            "int" => Self::Int,
            "float" => Self::Float,
            "double" => Self::Double,
            _ => return None,
        })
    }

    #[must_use]
    pub const fn text(self) -> &'static str {
        match self {
            Self::Signed => "signed",
            Self::Unsigned => "unsigned",
            Self::Short => "short",
            Self::Long => "long",
            Self::Char => "char",
            Self::Int => "int",
            Self::Float => "float",
            Self::Double => "double",
        }
    }
}

#[must_use]
pub fn c_type_key(words: &[CWord]) -> Option<String> {
    let count = |word| words.iter().filter(|&&found| found == word).count();
    let (signed, unsigned) = (count(CWord::Signed), count(CWord::Unsigned));
    let (short, long, char) = (count(CWord::Short), count(CWord::Long), count(CWord::Char));
    let (int, float, double) = (count(CWord::Int), count(CWord::Float), count(CWord::Double));
    if words.is_empty() || signed + unsigned > 1 || int > 1 || char > 1 || short > 1 {
        return None;
    }

    let sign = if unsigned == 1 { "unsigned " } else { "" };
    let key = match (short, long, char, float, double) {
        (0, 0, 0, 1, 0) if signed + unsigned + int == 0 => "float".to_owned(),
        (0, 0, 0, 0, 1) if signed + unsigned + int == 0 => "double".to_owned(),
        (0, 1, 0, 0, 1) if signed + unsigned + int == 0 => "long double".to_owned(),
        (0, 0, 1, 0, 0) if int == 0 => match (signed, unsigned) {
            (1, _) => "signed char".to_owned(),
            (_, 1) => "unsigned char".to_owned(),
            _ => "char".to_owned(),
        },
        (1, 0, 0, 0, 0) => format!("{sign}short"),
        (0, 1, 0, 0, 0) => format!("{sign}long"),
        (0, 2, 0, 0, 0) => format!("{sign}long long"),
        (0, 0, 0, 0, 0) => format!("{sign}int"),
        _ => return None,
    };

    Some(key)
}

#[must_use]
pub fn c_type_key_of_name(name: &str) -> Option<String> {
    let words: Option<Vec<CWord>> = name.split_whitespace().map(CWord::parse).collect();
    c_type_key(&words?)
}

numeric_id!(
    StopId,
    "Identifies an externally observable stopped snapshot."
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WatchAccess {
    Change,

    Write,

    Read,

    ReadWrite,
}

impl fmt::Display for WatchAccess {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Change => "change",
            Self::Write => "write",
            Self::Read => "read",
            Self::ReadWrite => "read/write",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KernelSource {
    pub name: Arc<str>,

    pub origin: Arc<str>,

    pub source: Arc<str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Renderer {
    pub name: Arc<str>,

    pub origin: Arc<str>,

    pub wasm: Arc<[u8]>,

    pub digest: Arc<str>,
}

impl Renderer {
    #[must_use]
    pub fn new(name: &str, origin: &str, wasm: &[u8]) -> Self {
        let digest = twox_hash::XxHash3_128::oneshot(wasm);
        Self {
            name: name.into(),
            origin: origin.into(),
            wasm: Arc::from(wasm),
            digest: format!("{digest:032x}").into(),
        }
    }

    #[must_use]
    pub fn from_shared(name: &str, origin: &str, wasm: Arc<[u8]>, digest: Arc<str>) -> Self {
        Self {
            name: name.into(),
            origin: origin.into(),
            wasm,
            digest,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresentedFrame {
    Physical,

    Inline(CodeInstanceId),

    Ambiguous(Arc<[CodeInstanceId]>),
}

#[must_use]
pub fn interpreted_identity(
    language: SourceLanguage,
    module: Option<&str>,
    qualified: &str,
) -> TypeIdentity {
    let mut path: Vec<Arc<str>> = module
        .into_iter()
        .flat_map(|module| module.split('.'))
        .chain(qualified.split('.'))
        .map(Arc::from)
        .collect();
    let base = path.pop().unwrap_or_else(|| Arc::from(qualified));

    TypeIdentity {
        language,
        path: path.into(),
        inline_namespaces: Arc::from([]),
        base,
        arguments: Arc::from([]),
        pack: None,
        origin: ArgumentOrigin::None,
        go: None,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DebugFileOptions {
    pub directories: Vec<PathBuf>,

    pub debuginfod: bool,

    pub debuginfod_urls: Option<Vec<String>>,

    pub debuginfod_cache: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VariableQuery {
    All,

    Name(String),

    Global(GlobalVariableReference),

    InterpretedGlobals,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BreakpointSpec {
    Function(String),

    Source { path: PathBuf, line: LineNumber },

    FileFunction { path: PathBuf, function: String },

    Address(VirtualAddress),
}

impl fmt::Display for BreakpointSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Function(function) => f.write_str(function),
            Self::Source { path, line } => write!(f, "{}:{line}", path.display()),
            Self::FileFunction { path, function } => write!(f, "{}:{function}", path.display()),
            Self::Address(address) => address.fmt(f),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LanguageExceptionKind {
    Raised,

    Unhandled,

    Fatal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExceptionFilter {
    pub id: &'static str,

    pub language: &'static str,
    pub kind: LanguageExceptionKind,

    pub label: &'static str,

    pub description: &'static str,

    pub default: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NumberKind {
    I8,
    U8,
    I16,
    U16,
    I32,
    U32,
    I64,
    U64,
    F32,
    F64,
}

impl NumberKind {
    #[must_use]
    pub const fn size(self) -> u64 {
        match self {
            Self::I8 | Self::U8 => 1,
            Self::I16 | Self::U16 => 2,
            Self::I32 | Self::U32 | Self::F32 => 4,
            Self::I64 | Self::U64 | Self::F64 => 8,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepKind {
    Instruction,

    OverInstruction,

    IntoSource,

    OverSource,

    Out,

    Advance,

    IntoNewTask,
}
