//! Parser and AST for `.views` visualizer definition files (`microscope-views 1`).
//!
//! Embedded expressions are parsed with `eval::syntax::Dialect::View`.

mod parser;
mod pattern;

use std::sync::Arc;

use parser::Parser;
pub use pattern::type_pattern;

use microscope_core::IntegerValue;
use microscope_expr::eval::syntax::Expression;

pub const VERSION: u32 = 1;

pub const MAX_FILE_BYTES: usize = 256 * 1024;

pub const MAX_VIEWS: usize = 1024;

const MAX_STATEMENTS: usize = 256;

const MAX_SHAPE_DEPTH: usize = 16;

pub const MAX_RECORD_MEMBERS: usize = 64;

const MAX_ARMS: usize = 64;

const MAX_PATTERN_DEPTH: usize = 16;

pub const MAX_CLAUSES: usize = 4;

pub const KERNEL_NAME: &str = "a kernel's name is 1 to 64 letters, digits, `_`, and `-`";

pub const RENDERER_NAME: &str = "a renderer's name is 1 to 64 letters, digits, `_`, and `-`";

pub const MAX_INPUTS: usize = 64;

#[must_use]
pub fn is_kernel_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || "_-".contains(character))
}

#[must_use]
pub fn is_renderer_name(name: &str) -> bool {
    is_kernel_name(name)
}

const STOP_WORDS: [&str; 5] = ["or", "for", "if", "else", "let"];

const STATEMENTS: [&str; 13] = [
    "let",
    "type",
    "check",
    "summary",
    "field",
    "show",
    "if",
    "match",
    "hide",
    "format",
    "visualize",
    "view",
    "extend",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    C,
    Cpp,
    Rust,
    Go,
    Zig,
    Odin,
    D,
    Nim,
    Ada,

    Python,

    JavaScript,

    Any,
}

impl Language {
    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "c" => Self::C,
            "c++" => Self::Cpp,
            "rust" => Self::Rust,
            "go" => Self::Go,
            "zig" => Self::Zig,
            "odin" => Self::Odin,
            "d" => Self::D,
            "nim" => Self::Nim,
            "ada" => Self::Ada,
            "python" => Self::Python,
            "javascript" => Self::JavaScript,
            "any" => Self::Any,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    pub source: Arc<str>,
    pub line: u32,
    pub column: u32,
    pub message: String,
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{}:{}:{}: {}",
            self.source, self.line, self.column, self.message
        )
    }
}

#[derive(Debug, Clone)]
pub struct File {
    pub views: Vec<Arc<View>>,
    pub errors: Vec<Error>,
}

#[derive(Debug, Clone)]
pub struct View {
    pub source: Arc<str>,

    pub line: u32,
    pub language: Language,
    pub pattern: Pattern,

    pub header: Arc<str>,

    pub extend: bool,
    pub statements: Vec<Statement>,
}

impl View {
    #[must_use]
    pub fn kernel_names(&self) -> Vec<&str> {
        fn walk<'v>(shape: &'v Shape, names: &mut Vec<&'v str>) {
            match shape {
                Shape::Sequence { clauses, .. } | Shape::Map { clauses, .. } => {
                    names.extend(clauses.iter().filter_map(|clause| match &clause.generator {
                        Generator::Kernel { name, .. } => Some(name.as_str()),
                        _ => None,
                    }));
                }

                Shape::If {
                    then, otherwise, ..
                } => {
                    walk(then, names);
                    walk(otherwise, names);
                }
                _ => {}
            }
        }

        let mut names = Vec::new();
        for statement in &self.statements {
            if let Statement::Show(shape) = statement {
                walk(shape, &mut names);
            }
        }

        names
    }

    #[must_use]
    pub fn renderer_names(&self) -> Vec<&str> {
        self.statements
            .iter()
            .filter_map(|statement| match statement {
                Statement::Visualize(visualize) => Some(visualize.name.as_str()),
                _ => None,
            })
            .collect()
    }
}

#[derive(Debug, Clone)]
pub struct Expr {
    pub expression: Expression,
    pub line: u32,
}

impl Expr {
    #[must_use]
    pub fn text(&self) -> &str {
        self.expression.text().trim()
    }
}

#[derive(Debug, Clone)]
pub enum TypeExpr {
    Named { name: String, pointers: u8 },

    TypeOf(Expr),

    Arg { of: Box<Self>, index: u32 },

    Nested { of: Box<Self>, name: String },
}

#[derive(Debug, Clone)]
pub enum Piece {
    Literal(String),

    /// `{EXPR}`, or `{EXPR as FORMAT}`.
    Hole {
        value: Expr,
        format: Option<Format>,
    },
}

#[derive(Debug, Clone)]
pub enum Statement {
    Let {
        name: String,
        alternatives: Vec<Expr>,
        line: u32,
    },

    Type {
        name: String,
        alternatives: Vec<TypeExpr>,
        line: u32,
    },

    /// `check EXPR`: an invariant checked before the value is presented.
    Check(Expr),

    /// `summary "TEXT {EXPR} TEXT"`.
    Summary(Vec<Piece>),

    /// `field NAME = EXPR`: a named child.
    Field { name: String, value: Expr },

    /// `show SHAPE`.
    Show(Shape),

    /// `hide NAME, …`: members and fields left out of the children.
    Hide { names: Vec<String>, line: u32 },

    Format {
        names: Vec<String>,
        format: Format,
        line: u32,
    },

    /// `visualize NAME { ... }`: custom drawing produced by renderer `NAME`.
    Visualize(Visualize),
}

#[derive(Debug, Clone)]
pub struct Visualize {
    pub name: String,
    pub line: u32,
    pub inputs: Vec<Input>,
}

#[derive(Debug, Clone)]
pub struct Input {
    pub name: String,
    pub line: u32,
    pub value: InputValue,
}

#[derive(Debug, Clone)]
pub enum InputValue {
    Value(Vec<Expr>),

    Bytes { pointer: Expr, length: Expr },

    Text(String),
}

#[derive(Debug, Clone)]
pub enum Format {
    Hex,

    Char,

    Bytes,

    Utf8,

    Utf16,

    Flags(TypeExpr),

    Enum(TypeExpr),

    Duration(TimeUnit),

    Time(TimeUnit),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeUnit {
    Nanoseconds,
    Microseconds,
    Milliseconds,
    Seconds,
}

impl TimeUnit {
    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "ns" => Self::Nanoseconds,
            "us" => Self::Microseconds,
            "ms" => Self::Milliseconds,
            "s" => Self::Seconds,
            _ => return None,
        })
    }

    #[must_use]
    pub const fn nanoseconds(self) -> u128 {
        match self {
            Self::Nanoseconds => 1,
            Self::Microseconds => 1_000,
            Self::Milliseconds => 1_000_000,
            Self::Seconds => 1_000_000_000,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Count {
    Known(Expr),

    Unknown,
}

#[derive(Debug, Clone)]
pub struct Link {
    pub parameter: String,
    pub expression: Expr,
}

#[derive(Debug, Clone)]
pub enum Generator {
    /// `range(N)`: 0, 1, …, N - 1.
    Range(Expr),

    /// `list(HEAD, P => NEXT)`: walks `HEAD` and each node's `NEXT` until null or returning to `HEAD` (other cycles fail with `ViewProblem::Cycle`).
    List { head: Expr, next: Link },

    /// `inorder(ROOT, P => LEFT, P => RIGHT)`: in-order traversal of a binary tree.
    Inorder { root: Expr, left: Link, right: Link },

    Kernel {
        name: String,
        line: u32,
        arguments: Vec<Expr>,
    },
}

#[derive(Debug, Clone)]
pub enum Item {
    Filter(Expr),
    Let { name: String, value: Expr },
}

#[derive(Debug, Clone)]
pub struct Clause {
    pub variables: Vec<String>,
    pub generator: Generator,
    pub items: Vec<Item>,
}

#[derive(Debug, Clone)]
pub enum Shape {
    /// `text(PTR [, LEN])`.
    Text { pointer: Expr, length: Option<Expr> },

    /// `value(EXPR)`: present the value as another.
    Value(Expr),

    /// `empty("TEXT {EXPR} TEXT")`: a value that holds nothing, summarized by the template.
    Empty(Vec<Piece>),

    Sequence {
        count: Count,
        clauses: Vec<Clause>,
        element: Expr,
    },

    Map {
        count: Count,
        clauses: Vec<Clause>,
        key: Expr,
        value: Expr,
    },

    If {
        condition: Expr,
        then: Box<Self>,
        otherwise: Box<Self>,
    },

    Record {
        members: Vec<(String, Expr)>,
        tuple: bool,
    },

    /// `dynamic(PTR, TYPE)`: dereferences `PTR` using a concrete type resolved at runtime.
    Dynamic { pointer: Expr, ty: DynamicType },

    /// Fallback emitted when a `match` has no `_` arm and no arm matches at runtime.
    Unmatched(Expr),
}

#[derive(Debug, Clone)]
pub enum DynamicType {
    Fixed(TypeExpr),

    Argument { of: TypeExpr, index: Expr },

    Function { ty: TypeExpr, code: Expr },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Name(String),

    AnyRun,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pattern {
    pub path: Vec<Segment>,
    pub base: String,

    pub arguments: Option<Vec<ArgumentPattern>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArgumentPattern {
    Wildcard,

    Capture(String),

    Value(IntegerValue),

    Type(Pattern),
}

#[must_use]
pub fn parse(source: &str, text: &str) -> File {
    let source: Arc<str> = source.into();
    let mut parser = Parser::new(&source, text);
    if text.len() > MAX_FILE_BYTES {
        return File {
            views: Vec::new(),
            errors: vec![parser.error_at(
                0,
                format!("a view file may be at most {MAX_FILE_BYTES} bytes long"),
            )],
        };
    }

    let mut views = Vec::new();
    let mut errors = Vec::new();
    if let Err(error) = parser.header() {
        return File {
            views,
            errors: vec![error],
        };
    }

    loop {
        parser.skip_blank();
        if parser.at_end() {
            break;
        }

        let start = parser.position;

        match parser.view() {
            Ok(view) => {
                debug_assert!(
                    parser.position > start,
                    "the view at offset {start} was parsed without consuming it"
                );
                if views.len() == MAX_VIEWS {
                    errors.push(parser.error_at(
                        start,
                        format!("a view file may hold at most {MAX_VIEWS} views"),
                    ));
                    break;
                }

                views.push(Arc::new(view));
            }
            Err(error) => {
                errors.push(error);

                parser.position = start;
                let resumed = parser.skip_to_next_view();
                debug_assert!(
                    parser.position > start,
                    "resuming after the view at offset {start} did not advance"
                );
                if !resumed {
                    break;
                }
            }
        }
    }

    File { views, errors }
}
