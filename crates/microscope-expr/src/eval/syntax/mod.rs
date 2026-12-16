//! Context-free expression parser, AST, and round-tripping printer.
//!
//! Parsing does not consult a symbol table. Because C-style casts like
//! `(T) - x`, `(T) * x`, and `(T) & x` are syntactically ambiguous with binary
//! operators until `T` is resolved as a type or value, [`Expression`] parses a
//! single pass containing [`ast::NodeKind::AmbiguousPrefix`] nodes and lets
//! `bind` disambiguate them via [`Expression::resolve`].

pub mod ast;
mod lexer;
mod parser;
mod print;
mod resolve;

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

pub use ast::Tree;
use ast::{Field, Node, NodeId, NodeKind, Path, Segment, Separator, UnaryOp};
pub(super) use parser::binary_text;

pub(super) use print::path_text;

use super::error::ExpressionError;
pub use microscope_core::Span;

/// Syntax dialect controlling which built-ins and forms are accepted.
///
/// `Console` accepts user REPL/watch expressions (including tuple keys for map
/// indexing). `View` is used inside `.views` files, enabling low-level layout
/// intrinsics (`offsetof`, `container_of`, `global`, `inner`) and forbidding
/// tuples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Console,

    View,
}

pub const MAX_AMBIGUITIES: usize = 4;

#[derive(Debug, Clone)]
pub struct Expression {
    parsed: Arc<Parsed>,
}

#[derive(Debug)]
struct Parsed {
    text: String,
    tree: Tree,
    has_ambiguities: bool,
}

impl Expression {
    pub fn parse(text: &str) -> Result<Self, ExpressionError> {
        Self::parse_in(text, Dialect::Console)
    }

    pub fn parse_view(text: &str) -> Result<Self, ExpressionError> {
        Self::parse_in(text, Dialect::View)
    }

    fn parse_in(text: &str, dialect: Dialect) -> Result<Self, ExpressionError> {
        let tree = parser::parse(text, dialect)?;
        let has_ambiguities = tree.has_ambiguities();
        Ok(Self {
            parsed: Arc::new(Parsed {
                text: text.to_owned(),
                tree,
                has_ambiguities,
            }),
        })
    }

    fn from_parts(text: String, tree: Tree, has_ambiguities: bool) -> Self {
        Self {
            parsed: Arc::new(Parsed {
                text,
                tree,
                has_ambiguities,
            }),
        }
    }

    #[must_use]
    pub fn text(&self) -> &str {
        &self.parsed.text
    }

    #[must_use]
    pub fn has_ambiguities(&self) -> bool {
        self.parsed.has_ambiguities
    }

    /// Resolves any [`ast::NodeKind::AmbiguousPrefix`] nodes using `is_type`.
    /// Returns a zero-copy borrow when the expression has no cast ambiguities.
    pub fn resolve(
        &self,
        is_type: impl FnMut(&Path, Span) -> Result<bool, ExpressionError>,
    ) -> Result<Cow<'_, Tree>, ExpressionError> {
        if !self.parsed.has_ambiguities {
            return Ok(Cow::Borrowed(&self.parsed.tree));
        }

        resolve::resolve(&self.parsed.tree, is_type).map(Cow::Owned)
    }

    #[must_use]
    pub fn tree(&self) -> Option<&Tree> {
        (!self.parsed.has_ambiguities).then_some(&self.parsed.tree)
    }

    #[must_use]
    pub fn contains_assignment(&self) -> bool {
        self.parsed
            .tree
            .nodes
            .iter()
            .any(|node| matches!(node.kind, NodeKind::Assign { .. }))
    }

    #[must_use]
    pub fn name(name: &str) -> Option<Self> {
        if name.is_empty() || name.contains('`') {
            return None;
        }

        let text = print::name_text(name);
        if text.len() > lexer::MAX_TEXT_BYTES {
            return None;
        }

        let span = Span::new(0, text.len());
        let tree = Tree {
            nodes: vec![Node {
                kind: NodeKind::Name(Path {
                    global: false,
                    segments: vec![Segment {
                        separator: Separator::Colons,
                        name: name.to_owned(),
                        span,
                    }],
                }),
                span,
                ungrouped_span: None,
            }],
            root: NodeId(0),
        };
        Some(Self::from_parts(text, tree, false))
    }

    #[must_use]
    pub fn outermost(name: &str) -> Option<Self> {
        if name.is_empty() || name.contains('`') {
            return None;
        }

        let formatted = print::name_text(name);
        let text = format!("::{formatted}");
        if text.len() > lexer::MAX_TEXT_BYTES {
            return None;
        }

        let span = Span::new(0, text.len());
        let segment_span = Span::new(2, text.len());
        let tree = Tree {
            nodes: vec![Node {
                kind: NodeKind::Name(Path {
                    global: true,
                    segments: vec![Segment {
                        separator: Separator::Colons,
                        name: name.to_owned(),
                        span: segment_span,
                    }],
                }),
                span,
                ungrouped_span: None,
            }],
            root: NodeId(0),
        };
        Some(Self::from_parts(text, tree, false))
    }

    #[must_use]
    pub fn member(&self, name: &str) -> Option<Self> {
        if name.is_empty()
            || name.contains('`')
            || matches!(
                self.parsed.tree.kind(self.parsed.tree.root()),
                NodeKind::Range { .. }
            )
        {
            return None;
        }

        let field_text = print::name_text(name);
        let base_len = self.parsed.text.len();
        let total_len = 1 + base_len + 2 + field_text.len();
        if total_len > lexer::MAX_TEXT_BYTES || self.parsed.tree.nodes.len() + 1 > parser::MAX_NODES
        {
            return None;
        }

        let text = format!("({}).{field_text}", self.parsed.text);
        let mut tree = self.parsed.tree.clone();
        tree.shift_spans(1);
        let old_root = tree.root;
        if let Some(root_node) = tree.nodes.get_mut(old_root.0 as usize) {
            root_node.ungrouped_span.get_or_insert(root_node.span);
            root_node.span = Span::new(0, base_len + 2);
        }

        let field_span = Span::new(base_len + 3, total_len);
        let new_root = NodeId(u32::try_from(tree.nodes.len()).ok()?);
        tree.nodes.push(Node {
            kind: NodeKind::Member {
                base: old_root,
                field: Field::Named(name.to_owned()),
                field_span,
                arrow: false,
            },
            span: Span::new(0, total_len),
            ungrouped_span: None,
        });
        tree.root = new_root;
        Some(Self::from_parts(text, tree, self.parsed.has_ambiguities))
    }

    #[must_use]
    pub fn indexed(&self, indices: &[i128]) -> Option<Self> {
        if matches!(
            self.parsed.tree.kind(self.parsed.tree.root()),
            NodeKind::Range { .. }
        ) {
            return None;
        }

        let base_len = self.parsed.text.len();
        let mut text = String::with_capacity(base_len + 2 + indices.len() * 4);
        text.push('(');
        text.push_str(&self.parsed.text);
        text.push(')');
        if text.len() > lexer::MAX_TEXT_BYTES {
            return None;
        }

        let mut tree = self.parsed.tree.clone();
        tree.shift_spans(1);
        let mut current = tree.root;
        if let Some(root_node) = tree.nodes.get_mut(current.0 as usize) {
            root_node.ungrouped_span.get_or_insert(root_node.span);
            root_node.span = Span::new(0, base_len + 2);
        }

        for &index in indices {
            use std::fmt::Write as _;

            let bracket_start = text.len();
            text.push('[');
            let value_start = text.len();
            if index < 0 {
                text.push('-');
            }
            let digits_start = text.len();
            let magnitude = index.unsigned_abs();
            let _ = write!(text, "{magnitude}");
            let digits_end = text.len();
            text.push(']');
            let end = text.len();

            let needed = if index < 0 { 3 } else { 2 };
            if end > lexer::MAX_TEXT_BYTES || tree.nodes.len() + needed > parser::MAX_NODES {
                return None;
            }

            let lit_id = NodeId(u32::try_from(tree.nodes.len()).ok()?);
            tree.nodes.push(Node {
                kind: NodeKind::Integer {
                    value: magnitude,
                    suffix: None,
                },
                span: Span::new(digits_start, digits_end),
                ungrouped_span: None,
            });

            let index_id = if index < 0 {
                let neg_id = NodeId(u32::try_from(tree.nodes.len()).ok()?);
                tree.nodes.push(Node {
                    kind: NodeKind::Unary {
                        op: UnaryOp::Neg,
                        operand: lit_id,
                    },
                    span: Span::new(value_start, digits_end),
                    ungrouped_span: None,
                });
                neg_id
            } else {
                lit_id
            };

            let next_id = NodeId(u32::try_from(tree.nodes.len()).ok()?);
            let _ = bracket_start;
            tree.nodes.push(Node {
                kind: NodeKind::Index {
                    base: current,
                    index: index_id,
                },
                span: Span::new(0, end),
                ungrouped_span: None,
            });
            current = next_id;
        }

        tree.root = current;
        Some(Self::from_parts(text, tree, self.parsed.has_ambiguities))
    }

    #[must_use]
    pub fn dereferenced(&self) -> Option<Self> {
        if matches!(
            self.parsed.tree.kind(self.parsed.tree.root()),
            NodeKind::Range { .. }
        ) {
            return None;
        }

        let base_len = self.parsed.text.len();
        let total_len = 2 + base_len + 1;
        if total_len > lexer::MAX_TEXT_BYTES || self.parsed.tree.nodes.len() + 1 > parser::MAX_NODES
        {
            return None;
        }

        let text = format!("*({})", self.parsed.text);
        let mut tree = self.parsed.tree.clone();
        tree.shift_spans(2);
        let old_root = tree.root;
        if let Some(root_node) = tree.nodes.get_mut(old_root.0 as usize) {
            root_node.ungrouped_span.get_or_insert(root_node.span);
            root_node.span = Span::new(1, total_len);
        }

        let new_root = NodeId(u32::try_from(tree.nodes.len()).ok()?);
        tree.nodes.push(Node {
            kind: NodeKind::Unary {
                op: UnaryOp::Deref,
                operand: old_root,
            },
            span: Span::new(0, total_len),
            ungrouped_span: None,
        });
        tree.root = new_root;
        Some(Self::from_parts(text, tree, self.parsed.has_ambiguities))
    }

    #[must_use]
    pub fn at(ty: &str, address: u64) -> Option<Self> {
        Self::parse(&format!("*({ty}*){address:#x}"))
            .ok()
            .or_else(|| Self::parse(&format!("*({}*){address:#x}", print::name_text(ty))).ok())
    }

    #[must_use]
    pub fn range(&self, start: i128, end: i128) -> Option<Self> {
        Self::parse(&format!("({self})[{start}..{end}]")).ok()
    }

    #[must_use]
    pub fn is_name(&self) -> bool {
        self.tree()
            .is_some_and(|tree| matches!(tree.kind(tree.root()), ast::NodeKind::Name(_)))
    }

    #[must_use]
    pub fn range_base(&self) -> Option<Self> {
        let tree = self.tree()?;
        match tree.kind(tree.root()) {
            ast::NodeKind::Range { base, .. } | ast::NodeKind::Slice { base, .. } => {
                Self::parse(tree.span(*base).text(self.text())).ok()
            }
            _ => None,
        }
    }

    #[must_use]
    pub fn assignment_target(&self) -> Option<&str> {
        let tree = self.tree()?;
        match tree.kind(tree.root()) {
            ast::NodeKind::Assign { target, .. } => Some(tree.span(*target).text(self.text())),
            _ => None,
        }
    }

    #[must_use]
    pub fn assigned_name(&self) -> Option<&str> {
        let tree = self.tree()?;
        match tree.kind(tree.root()) {
            ast::NodeKind::Assign {
                op: None, value, ..
            } => match tree.kind(*value) {
                ast::NodeKind::Name(_) => Some(tree.span(*value).text(self.text())),
                _ => None,
            },
            _ => None,
        }
    }

    #[must_use]
    pub fn same_shape(&self, other: &Self) -> bool {
        self.parsed.tree.same_shape(&other.parsed.tree)
    }
}

impl PartialEq for Expression {
    fn eq(&self, other: &Self) -> bool {
        self.parsed.text == other.parsed.text
    }
}

impl Eq for Expression {}

impl fmt::Display for Expression {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.tree() {
            Some(tree) => formatter.write_str(&print::print(tree)),
            None => formatter.write_str(self.parsed.text.trim()),
        }
    }
}

#[cfg(test)]
pub fn check_invariants(text: &str) -> Result<(), String> {
    check_invariants_in(text, Dialect::Console)?;
    check_invariants_in(text, Dialect::View)
}

#[cfg(test)]
fn check_invariants_in(text: &str, dialect: Dialect) -> Result<(), String> {
    let expression = match Expression::parse_in(text, dialect) {
        Ok(expression) => expression,
        Err(error)
            if error.span.start <= error.span.end
                && error.span.end as usize <= text.len().max(1) =>
        {
            return Ok(());
        }
        Err(error) => return Err(format!("{error:?} points outside `{text}`")),
    };

    expression.parsed.tree.check_spans(text)?;
    if expression.has_ambiguities() {
        let count = expression
            .parsed
            .tree
            .nodes
            .iter()
            .filter(|node| matches!(node.kind, NodeKind::AmbiguousPrefix { .. }))
            .count();
        let masks: Vec<usize> = if count <= 4 {
            (0..1_usize << count).collect()
        } else {
            vec![0, usize::MAX, 0x5555_5555, 0xAAAA_AAAA]
        };
        for mask in masks {
            let mut seen = 0_usize;
            let resolved = expression
                .resolve(|_, _| {
                    let is_cast = (mask >> (seen % usize::BITS as usize)) & 1 != 0;
                    seen += 1;
                    Ok(is_cast)
                })
                .map_err(|error| format!("resolve failed for `{text}`: {error}"))?;
            resolved.check_spans(text)?;
        }
    }

    let printed = expression.to_string();
    let reparsed = match Expression::parse_in(&printed, dialect) {
        Ok(reparsed) => reparsed,
        Err(error) if error.kind == super::error::ErrorKind::Limit => return Ok(()),
        Err(error) => return Err(format!("`{printed}` from `{text}`: {error}")),
    };

    if !reparsed.same_shape(&expression) {
        return Err(format!(
            "`{text}` printed as `{printed}`, which reads differently"
        ));
    }

    if reparsed.to_string() != printed {
        return Err(format!("`{printed}` printed again as `{reparsed}`"));
    }

    Ok(())
}

#[cfg(test)]
mod tests;
