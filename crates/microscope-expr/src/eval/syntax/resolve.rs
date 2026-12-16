//! Single-pass disambiguation of `NodeKind::AmbiguousPrefix` nodes once `Scope`
//! determines whether each parenthesized path names a type or a value.

use super::Span;
use super::ast::{
    BinaryOp, CastForm, Field, Node, NodeId, NodeKind, Path, Separator, SizeOf, Tree, TypeBase,
    TypeName, UnaryOp,
};
use super::parser::{AS, ASSIGN, CONDITIONAL, binary_precedence};
use crate::eval::error::ExpressionError;

pub(super) fn resolve(
    source: &Tree,
    is_type: impl FnMut(&Path, Span) -> Result<bool, ExpressionError>,
) -> Result<Tree, ExpressionError> {
    let mut resolver = Resolver {
        source,
        nodes: Vec::with_capacity(source.nodes.len() + 4),
        is_type,
    };
    let root = resolver.resolve_subexpr(source.root())?;
    Ok(Tree {
        nodes: resolver.nodes,
        root,
    })
}

enum PrefixItem {
    Unary { op: UnaryOp, start: u32 },
    Cast { ty: TypeName, start: u32 },
}

enum Item {
    Prefix(PrefixItem),
    Atom(NodeId),
    AsCast { ty: TypeName },
    Binary(BinaryOp),
    Ternary { then: NodeId },
    Assign(Option<BinaryOp>),
}

struct Resolver<'a, F> {
    source: &'a Tree,
    nodes: Vec<Node>,
    is_type: F,
}

impl<F> Resolver<'_, F>
where
    F: FnMut(&Path, Span) -> Result<bool, ExpressionError>,
{
    fn push(&mut self, kind: NodeKind, span: Span, ungrouped_span: Option<Span>) -> NodeId {
        let id = NodeId(u32::try_from(self.nodes.len()).unwrap_or(u32::MAX));
        self.nodes.push(Node {
            kind,
            span,
            ungrouped_span,
        });
        id
    }

    fn span(&self, id: NodeId) -> Span {
        self.nodes
            .get(id.0 as usize)
            .map_or_else(|| Span::new(0, 0), |node| node.span)
    }

    fn resolve_subexpr(&mut self, id: NodeId) -> Result<NodeId, ExpressionError> {
        let source_node = self.source.node(id);
        let outer_span = source_node.span;
        let was_grouped = source_node.ungrouped_span.is_some();

        let mut items = Vec::new();
        self.flatten(id, true, &mut items)?;
        let mut cursor = 0;
        let root = self.parse_expr(&items, &mut cursor, ASSIGN);
        debug_assert_eq!(
            cursor,
            items.len(),
            "unresolved trailing items in expression disambiguation",
        );

        if was_grouped && let Some(node) = self.nodes.get_mut(root.0 as usize) {
            node.ungrouped_span.get_or_insert(node.span);
            node.span = outer_span;
        }

        Ok(root)
    }

    fn flatten(
        &mut self,
        id: NodeId,
        is_root: bool,
        items: &mut Vec<Item>,
    ) -> Result<(), ExpressionError> {
        let node = self.source.node(id);
        if !is_root && node.ungrouped_span.is_some() {
            let atom = self.resolve_subexpr(id)?;
            items.push(Item::Atom(atom));
            return Ok(());
        }

        let inner_start = node.ungrouped_span.unwrap_or(node.span).start;
        match &node.kind {
            NodeKind::Unary { op, operand } => {
                items.push(Item::Prefix(PrefixItem::Unary {
                    op: *op,
                    start: inner_start,
                }));
                self.flatten(*operand, false, items)
            }
            NodeKind::Cast {
                ty,
                operand,
                form: CastForm::Prefix,
            } => {
                items.push(Item::Prefix(PrefixItem::Cast {
                    ty: ty.clone(),
                    start: inner_start,
                }));
                self.flatten(*operand, false, items)
            }
            NodeKind::AmbiguousPrefix {
                path,
                prefix_span,
                path_span,
                op,
                op_span,
                operand,
            } => {
                if (self.is_type)(path, *prefix_span)? {
                    let ty = TypeName {
                        base: TypeBase::Named(path.clone()),
                        pointers: 0,
                        span: *path_span,
                    };
                    items.push(Item::Prefix(PrefixItem::Cast {
                        ty,
                        start: prefix_span.start,
                    }));
                    items.push(Item::Prefix(PrefixItem::Unary {
                        op: op.unary(),
                        start: op_span.start,
                    }));
                } else {
                    let value = self.push_path_as_value(path, *prefix_span);
                    items.push(Item::Atom(value));
                    items.push(Item::Binary(op.binary()));
                }
                self.flatten(*operand, false, items)
            }
            NodeKind::Cast {
                ty,
                operand,
                form: CastForm::As,
            } => {
                self.flatten(*operand, false, items)?;
                items.push(Item::AsCast { ty: ty.clone() });
                Ok(())
            }
            NodeKind::Binary { op, left, right } => {
                self.flatten(*left, false, items)?;
                items.push(Item::Binary(*op));
                self.flatten(*right, false, items)
            }
            NodeKind::Conditional {
                condition,
                then,
                otherwise,
            } => {
                self.flatten(*condition, false, items)?;
                let then = self.resolve_subexpr(*then)?;
                items.push(Item::Ternary { then });
                self.flatten(*otherwise, false, items)
            }
            NodeKind::Assign { op, target, value } => {
                self.flatten(*target, false, items)?;
                items.push(Item::Assign(*op));
                self.flatten(*value, false, items)
            }
            _ => {
                let atom = self.resolve_atom(id)?;
                items.push(Item::Atom(atom));
                Ok(())
            }
        }
    }

    fn resolve_atom(&mut self, id: NodeId) -> Result<NodeId, ExpressionError> {
        let node = self.source.node(id);
        let span = node.span;
        let ungrouped_span = node.ungrouped_span;
        let kind = match &node.kind {
            NodeKind::Member {
                base,
                field,
                field_span,
                arrow,
            } => {
                let base = self.resolve_subexpr(*base)?;
                NodeKind::Member {
                    base,
                    field: field.clone(),
                    field_span: *field_span,
                    arrow: *arrow,
                }
            }
            NodeKind::Index { base, index } => {
                let base = self.resolve_subexpr(*base)?;
                let index = self.resolve_subexpr(*index)?;
                NodeKind::Index { base, index }
            }
            NodeKind::Range { base, start, end } => {
                let base = self.resolve_subexpr(*base)?;
                let start = self.resolve_subexpr(*start)?;
                let end = self.resolve_subexpr(*end)?;
                NodeKind::Range { base, start, end }
            }
            NodeKind::Slice { base, start, end } => {
                let base = self.resolve_subexpr(*base)?;
                let start = match start {
                    Some(start) => Some(self.resolve_subexpr(*start)?),
                    None => None,
                };
                let end = match end {
                    Some(end) => Some(self.resolve_subexpr(*end)?),
                    None => None,
                };
                NodeKind::Slice { base, start, end }
            }
            NodeKind::SizeOf(SizeOf::Operand(operand)) => {
                NodeKind::SizeOf(SizeOf::Operand(self.resolve_subexpr(*operand)?))
            }
            NodeKind::ContainerOf {
                pointer,
                ty,
                member,
            } => {
                let pointer = self.resolve_subexpr(*pointer)?;
                NodeKind::ContainerOf {
                    pointer,
                    ty: ty.clone(),
                    member: member.clone(),
                }
            }
            NodeKind::Len(operand) => NodeKind::Len(self.resolve_subexpr(*operand)?),
            NodeKind::Cap(operand) => NodeKind::Cap(self.resolve_subexpr(*operand)?),
            NodeKind::Call { function, operand } => NodeKind::Call {
                function: *function,
                operand: self.resolve_subexpr(*operand)?,
            },
            NodeKind::Tuple(items) => {
                let mut resolved = Vec::with_capacity(items.len());
                for &item in items {
                    resolved.push(self.resolve_subexpr(item)?);
                }
                NodeKind::Tuple(resolved)
            }
            NodeKind::Name(_)
            | NodeKind::Register(_)
            | NodeKind::Integer { .. }
            | NodeKind::Float(_)
            | NodeKind::Char(_)
            | NodeKind::Text(_)
            | NodeKind::Bool(_)
            | NodeKind::Null
            | NodeKind::SizeOf(SizeOf::Type(_))
            | NodeKind::OffsetOf { .. }
            | NodeKind::Global(_)
            | NodeKind::Unary { .. }
            | NodeKind::Binary { .. }
            | NodeKind::Conditional { .. }
            | NodeKind::Assign { .. }
            | NodeKind::Cast { .. }
            | NodeKind::AmbiguousPrefix { .. } => node.kind.clone(),
        };

        Ok(self.push(kind, span, ungrouped_span))
    }

    /// Converts a parenthesized type-style `Path` (where `.` may appear as a
    /// separator) into the exact value-position AST produced by `path(false)` +
    /// `postfix()`: segments up to the last `::` stay in `NodeKind::Name`, and
    /// trailing `.`-separated segments become `NodeKind::Member`.
    fn push_path_as_value(&mut self, path: &Path, prefix_span: Span) -> NodeId {
        let last_colons = path
            .segments
            .iter()
            .rposition(|segment| segment.separator == Separator::Colons)
            .unwrap_or(0);

        let name_segments = path
            .segments
            .get(..=last_colons)
            .unwrap_or(&path.segments)
            .to_vec();
        let trailing = path.segments.get(last_colons + 1..).unwrap_or(&[]);

        let name_start = name_segments
            .first()
            .map_or(prefix_span.start, |segment| segment.span.start);
        let name_end = name_segments
            .last()
            .map_or(prefix_span.end, |segment| segment.span.end);
        let inner_name_span = Span {
            start: name_start,
            end: name_end,
        };
        let (name_span, name_ungrouped) = if trailing.is_empty() {
            (prefix_span, Some(inner_name_span))
        } else {
            (inner_name_span, None)
        };

        let mut base = self.push(
            NodeKind::Name(Path {
                global: path.global,
                segments: name_segments,
            }),
            name_span,
            name_ungrouped,
        );

        for (index, segment) in trailing.iter().enumerate() {
            let is_last = index + 1 == trailing.len();
            let member_inner = Span {
                start: name_start,
                end: segment.span.end,
            };
            let (span, ungrouped) = if is_last {
                (prefix_span, Some(member_inner))
            } else {
                (member_inner, None)
            };
            base = self.push(
                NodeKind::Member {
                    base,
                    field: Field::Named(segment.name.clone()),
                    field_span: segment.span,
                    arrow: false,
                },
                span,
                ungrouped,
            );
        }

        base
    }

    fn parse_prefix(&mut self, items: &[Item], cursor: &mut usize) -> NodeId {
        match items.get(*cursor) {
            Some(Item::Prefix(PrefixItem::Unary { op, start })) => {
                *cursor += 1;
                let operand = self.parse_prefix(items, cursor);
                let span = Span {
                    start: *start,
                    end: self.span(operand).end,
                };
                self.push(NodeKind::Unary { op: *op, operand }, span, None)
            }
            Some(Item::Prefix(PrefixItem::Cast { ty, start })) => {
                *cursor += 1;
                let operand = self.parse_prefix(items, cursor);
                let span = Span {
                    start: *start,
                    end: self.span(operand).end,
                };
                self.push(
                    NodeKind::Cast {
                        ty: ty.clone(),
                        operand,
                        form: CastForm::Prefix,
                    },
                    span,
                    None,
                )
            }
            Some(Item::Atom(id)) => {
                *cursor += 1;
                *id
            }
            _ => {
                debug_assert!(false, "expected prefix or atom in disambiguation stream");
                NodeId(0)
            }
        }
    }

    fn parse_expr(&mut self, items: &[Item], cursor: &mut usize, minimum: u8) -> NodeId {
        let mut left = self.parse_prefix(items, cursor);
        while let Some(item) = items.get(*cursor) {
            match item {
                Item::AsCast { ty } => {
                    if AS < minimum {
                        break;
                    }
                    *cursor += 1;
                    let span = self.span(left).to(ty.span);
                    left = self.push(
                        NodeKind::Cast {
                            ty: ty.clone(),
                            operand: left,
                            form: CastForm::As,
                        },
                        span,
                        None,
                    );
                }
                Item::Binary(op) => {
                    let strength = binary_precedence(*op);
                    if strength < minimum {
                        break;
                    }
                    *cursor += 1;
                    let right = self.parse_expr(items, cursor, strength + 1);
                    let span = self.span(left).to(self.span(right));
                    left = self.push(
                        NodeKind::Binary {
                            op: *op,
                            left,
                            right,
                        },
                        span,
                        None,
                    );
                }
                Item::Ternary { then } => {
                    if CONDITIONAL < minimum {
                        break;
                    }
                    *cursor += 1;
                    let otherwise = self.parse_expr(items, cursor, CONDITIONAL);
                    let span = self.span(left).to(self.span(otherwise));
                    left = self.push(
                        NodeKind::Conditional {
                            condition: left,
                            then: *then,
                            otherwise,
                        },
                        span,
                        None,
                    );
                }
                Item::Assign(op) => {
                    if ASSIGN < minimum {
                        break;
                    }
                    *cursor += 1;
                    let value = self.parse_expr(items, cursor, ASSIGN);
                    let span = self.span(left).to(self.span(value));
                    left = self.push(
                        NodeKind::Assign {
                            op: *op,
                            target: left,
                            value,
                        },
                        span,
                        None,
                    );
                }
                Item::Prefix(_) | Item::Atom(_) => break,
            }
        }
        left
    }
}
