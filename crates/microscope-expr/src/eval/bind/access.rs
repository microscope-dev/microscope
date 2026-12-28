//! Member access, indexing, slicing, container queries, and dynamic-language binding.

use microscope_core::TypeKind;

use super::super::error::{ErrorKind, ExpressionError};
use super::super::ir::{Capacity, Constant, KeyNode, Length, Op};
use super::super::number::{Exact, Integer};
use super::super::syntax::Span;
use super::super::syntax::ast::{BinaryOp, Field, NodeId, NodeKind};
use super::super::target::{MAX_TUPLE_DEPTH, MAX_TUPLE_KEYS, Planned, Refusal, Scope, StepKind};
use super::super::types::{Category, Ty, is_character, representation};
use super::{BindResult, Binder, Bound};

impl<S: Scope> Binder<'_, S> {
    pub(super) fn represents(&self, ty: &Ty) -> bool {
        matches!(ty, Ty::Program(reference) if self.scope.stands_for_container(*reference))
    }

    pub(super) fn member(
        &mut self,
        base: Bound<S>,
        field: &Field,
        field_span: Span,
        arrow: bool,
        span: Span,
    ) -> BindResult<S> {
        let base = self.settle(base)?;
        if self.is_dynamic(&base) {
            return self.dynamic_member(base, field, field_span, arrow, span);
        }

        let base = match self.category(&base.ty) {
            Category::Pointer(_) => self.deref(base, span)?,
            _ if arrow => {
                let category = self.category(&base.ty);
                return Err(self.type_error(&base, &category, "is not a pointer"));
            }
            _ => base,
        };

        let base = self.settle(base)?;
        let category = self.category(&base.ty);
        if !matches!(category, Category::Record) {
            let what = if matches!(category, Category::Pointer(_)) {
                "is a pointer to a pointer; `.` and `->` follow one pointer"
            } else {
                "has no members"
            };

            return Err(self.type_error(&base, &category, what));
        }

        let Ty::Program(from) = base.ty else {
            return Err(Self::broken(base.span, "records are program types"));
        };

        if !base.is_place() {
            return Err(Self::error(
                base.span,
                ErrorKind::Type,
                format!(
                    "`{}` is a computed value, whose members cannot be selected",
                    self.quote(base.span)
                ),
            ));
        }

        let names = match field {
            Field::Named(name) => vec![name.clone()],
            Field::Index(index) => vec![format!("__{index}"), index.to_string()],
        };

        let mut planned = Err(Refusal::new(ErrorKind::Type, String::new()));
        for name in &names {
            planned = self.scope.plan(from, StepKind::Member(name));
            if planned.is_ok() {
                break;
            }
        }

        let planned = match planned {
            Ok(planned) => planned,
            Err(refusal) => {
                // As in Rust, a smart pointer without the field stands for its value.
                return self
                    .deref(base, span)
                    .and_then(|value| self.member(value, field, field_span, false, span))
                    .map_err(|_| Self::refused(field_span, refusal));
            }
        };
        let ty = Self::reached(planned.result, field_span, || {
            format!(
                "`{}` has a type the debugger cannot compute with",
                self.quote(span)
            )
        })?;
        self.node(
            Op::Step {
                base: Box::new(base),
                step: planned.step,
                indices: Vec::new(),
                follows: false,
            },
            ty,
            span,
        )
    }

    pub(super) fn index(&mut self, id: NodeId) -> BindResult<S> {
        let mut chain = Vec::new();
        let mut current = id;
        while let NodeKind::Index { base, index } = self.tree().kind(current) {
            chain.push((*index, self.tree().span(current)));
            current = *base;
        }

        chain.reverse();
        let mut node = self.bind(current)?;
        let mut pending = chain.as_slice();
        while let [(first, span), later @ ..] = pending {
            node = self.settle(node)?;
            // As in Rust, `r[0]` is an element of what a reference or `Box` points to.
            node = self.follow_references(node)?;
            let category = self.category(&node.ty);
            match category {
                Category::Dynamic if node.is_place() => {
                    node = self.dynamic_index(node, *first, *span)?;
                    pending = later;
                }
                Category::Pointer(target) if !self.represents(&node.ty) => {
                    node = self.pointer_index(node, target, *first, *span)?;
                    pending = later;
                }

                ref category @ (Category::Array { .. }
                | Category::RuntimeArray
                | Category::Slice(_)
                | Category::Record
                | Category::Pointer(_))
                    if node.is_place() =>
                {
                    let Ty::Program(from) = node.ty else {
                        return Err(Self::broken(*span, "indexed places are program types"));
                    };

                    let native = matches!(
                        category,
                        Category::Array { .. } | Category::RuntimeArray | Category::Slice(_)
                    );

                    if !native && let Ok(planned) = self.scope.plan(from, StepKind::Entry) {
                        node = self.entry(node, planned, *first, *span)?;
                        pending = later;
                        continue;
                    }

                    if native {
                        self.one_index(&node, *first)?;
                    }

                    let available = pending.len();
                    let planned = self
                        .scope
                        .plan(from, StepKind::Index { available })
                        .map_err(|refusal| {
                            if native {
                                Self::refused(*span, refusal)
                            } else {
                                self.type_error(&node, category, "cannot be indexed")
                            }
                        })?;
                    let consumed = if native {
                        planned.consumed.clamp(1, available)
                    } else {
                        1
                    };

                    let (taken, rest) = pending.split_at(consumed);
                    let mut indices = Vec::new();
                    for (index, _) in taken {
                        self.one_index(&node, *index)?;
                        let index = self.bind(*index)?;
                        indices.push(self.integer_value(index)?);
                    }

                    let span = taken.last().map_or(*span, |(_, span)| *span);
                    let ty = Self::reached(planned.result, span, || {
                        "the element has a type the debugger cannot compute with".to_owned()
                    })?;
                    node = self.node(
                        Op::Step {
                            base: Box::new(node),
                            step: planned.step,
                            indices,
                            follows: !matches!(category, Category::Array { .. }),
                        },
                        ty,
                        span,
                    )?;
                    pending = rest;
                }
                category => return Err(self.type_error(&node, &category, "cannot be indexed")),
            }
        }

        Ok(node)
    }

    fn pointer_index(
        &mut self,
        node: Bound<S>,
        target: Option<Ty>,
        index: NodeId,
        span: Span,
    ) -> BindResult<S> {
        self.one_index(&node, index)?;
        let pointer = self.value(node)?;
        let scale = self.element_size(&pointer, target.as_ref())?;
        let index = self.bind(index)?;
        let index = self.integer_value(index)?;
        let ty = pointer.ty.clone();
        let moved = self.node(
            Op::Offset {
                pointer: Box::new(pointer),
                count: Box::new(index),
                scale,
                backward: false,
            },
            ty,
            span,
        )?;
        let target = target.ok_or_else(|| Self::broken(span, "a sized pointee"))?;
        self.deref_value(moved, &target, span)
    }

    fn one_index(&self, base: &Bound<S>, index: NodeId) -> Result<(), ExpressionError> {
        if !matches!(self.tree().kind(index), NodeKind::Tuple(_)) {
            return Ok(());
        }

        Err(Self::error(
            self.tree().span(index),
            ErrorKind::Type,
            format!(
                "`{}` is indexed by one integer in each pair of brackets, not by a tuple",
                self.quote(base.span)
            ),
        )
        .with_hint("write `a[1][2]` for an element of an array of arrays"))
    }

    fn measured_as_text(&self, category: &Category, ty: &Ty) -> bool {
        match category {
            Category::Pointer(Some(pointee)) if is_character(self.scope, pointee) => true,
            Category::Pointer(_) => matches!(ty, Ty::Program(ty) if self.scope.has_view(*ty)),
            _ => true,
        }
    }

    pub(super) fn length(&mut self, operand: Bound<S>, span: Span) -> BindResult<S> {
        let operand = self.settle(operand)?;
        let category = self.category(&operand.ty);
        let constant =
            |count: u64| Constant::Integer(Integer::Exact(Exact::from(u128::from(count))));
        match category {
            Category::Array { dimensions, .. } => {
                let count = dimensions.first().map_or(0, |dimension| dimension.count);
                self.node(Op::Constant(constant(count)), Ty::Exact, span)
            }
            Category::Slice(_) | Category::RuntimeArray if operand.is_place() => self.node(
                Op::Length {
                    operand: Box::new(operand),
                    how: Length::Slice,
                },
                Ty::Exact,
                span,
            ),
            Category::Pointer(_) | Category::Record
                if operand.is_place() && self.measured_as_text(&category, &operand.ty) =>
            {
                self.node(
                    Op::Length {
                        operand: Box::new(operand),
                        how: Length::Text,
                    },
                    Ty::Exact,
                    span,
                )
            }
            Category::Text => self.node(
                Op::Length {
                    operand: Box::new(operand),
                    how: Length::Bytes,
                },
                Ty::Exact,
                span,
            ),
            Category::Dynamic if operand.is_place() => self.node(
                Op::Length {
                    operand: Box::new(operand),
                    how: Length::Dynamic,
                },
                Ty::Exact,
                span,
            ),
            category => Err(self.type_error(&operand, &category, "has no length")),
        }
    }

    pub(super) fn capacity(&mut self, operand: Bound<S>, span: Span) -> BindResult<S> {
        let operand = self.settle(operand)?;
        let category = self.category(&operand.ty);
        match category {
            Category::Array { dimensions, .. } => {
                let count = dimensions.first().map_or(0, |dimension| dimension.count);
                self.node(
                    Op::Constant(Constant::Integer(Integer::Exact(Exact::from(u128::from(
                        count,
                    ))))),
                    Ty::Exact,
                    span,
                )
            }
            Category::Slice(_) if operand.is_place() => {
                if !self.records_capacity(&operand.ty) {
                    return Err(self.type_error(&operand, &category, "records no capacity"));
                }

                self.node(
                    Op::Capacity {
                        operand: Box::new(operand),
                        how: Capacity::Slice,
                    },
                    Ty::Exact,
                    span,
                )
            }

            Category::Record if operand.is_place() => self.node(
                Op::Capacity {
                    operand: Box::new(operand),
                    how: Capacity::Presented,
                },
                Ty::Exact,
                span,
            ),
            Category::Pointer(_) if operand.is_place() && self.represents(&operand.ty) => self
                .node(
                    Op::Capacity {
                        operand: Box::new(operand),
                        how: Capacity::Presented,
                    },
                    Ty::Exact,
                    span,
                ),
            category => Err(self.type_error(&operand, &category, "has no capacity")),
        }
    }

    fn records_capacity(&self, ty: &Ty) -> bool {
        let Ty::Program(reference) = ty else {
            return false;
        };

        representation(self.scope, *reference).is_ok_and(|(_, info)| {
            matches!(info.kind, TypeKind::Slice { words, .. } if words.capacity.is_some())
        })
    }

    fn is_text_slice(&self, ty: &Ty) -> bool {
        let Ty::Program(reference) = ty else {
            return false;
        };

        representation(self.scope, *reference)
            .is_ok_and(|(_, info)| matches!(info.kind, TypeKind::Slice { text: true, .. }))
    }

    fn has_elements(&self, ty: &Ty) -> bool {
        match self.category(ty) {
            Category::Array { .. } | Category::RuntimeArray => true,
            Category::Slice(_) => !self.is_text_slice(ty),
            _ => false,
        }
    }

    pub(super) fn bound_index(&mut self, id: NodeId) -> BindResult<S> {
        let node = self.bind(id)?;
        self.integer_value(node)
    }

    pub(super) fn slice(
        &mut self,
        id: NodeId,
        base: NodeId,
        start: Option<NodeId>,
        end: Option<NodeId>,
        span: Span,
    ) -> BindResult<S> {
        let base = self.bind(base)?;
        let base = self.settle(base)?;
        let start = start.map(|start| self.bound_index(start)).transpose()?;
        let end = end.map(|end| self.bound_index(end)).transpose()?;
        let (start, end) = (start.map(Box::new), end.map(Box::new));
        if base.is_place() && self.has_elements(&base.ty) {
            if id != self.tree().root() {
                return Err(Self::error(
                    span,
                    ErrorKind::Type,
                    "a slice of an array or slice is a range of its elements, which must be \
                     the whole expression",
                ));
            }

            let ty = base.ty.clone();
            return self.node(
                Op::Range {
                    base: Box::new(base),
                    start,
                    end,
                },
                ty,
                span,
            );
        }

        let category = self.category(&base.ty);
        let text = match &category {
            Category::Text | Category::Record | Category::Slice(_) => true,
            Category::Pointer(Some(pointee)) => {
                is_character(self.scope, pointee) && !self.represents(&base.ty)
            }
            _ => false,
        };

        if !text || !(base.is_place() || matches!(category, Category::Text)) {
            return Err(self.type_error(&base, &category, "is not an array, slice, or text"));
        }

        self.node(
            Op::TextSlice {
                base: Box::new(base),
                start,
                end,
            },
            Ty::Text,
            span,
        )
    }

    fn entry(
        &mut self,
        map: Bound<S>,
        planned: Planned<S::Step>,
        key: NodeId,
        span: Span,
    ) -> BindResult<S> {
        let ty = Self::reached(planned.result, span, || {
            "the map's values have a type the debugger cannot compute with".to_owned()
        })?;
        let key = self.key_node(key, false, 0)?;
        self.node(
            Op::Entry {
                base: Box::new(map),
                step: planned.step,
                key,
            },
            ty,
            span,
        )
    }

    fn key_node(
        &mut self,
        id: NodeId,
        held: bool,
        depth: usize,
    ) -> Result<KeyNode<S::Object, S::Step>, ExpressionError> {
        let NodeKind::Tuple(items) = self.tree().kind(id) else {
            let node = self.bind(id)?;
            return Ok(KeyNode::Value(Box::new(self.key(node, held)?)));
        };

        let span = self.tree().span(id);
        if items.len() > MAX_TUPLE_KEYS {
            return Err(Self::error(
                span,
                ErrorKind::Limit,
                format!("a tuple key may hold at most {MAX_TUPLE_KEYS} keys"),
            ));
        }

        if depth >= MAX_TUPLE_DEPTH {
            return Err(Self::error(
                span,
                ErrorKind::Limit,
                format!("tuples in a key may nest at most {MAX_TUPLE_DEPTH} deep"),
            ));
        }

        items
            .clone()
            .into_iter()
            .map(|item| self.key_node(item, held, depth + 1))
            .collect::<Result<_, _>>()
            .map(KeyNode::Tuple)
    }

    fn key(&mut self, node: Bound<S>, held: bool) -> BindResult<S> {
        let node = self.value(node)?;
        match self.category(&node.ty) {
            Category::Integer { .. }
            | Category::Float(_)
            | Category::Bool
            | Category::Pointer(_)
            | Category::Null
            | Category::Text => Ok(node),
            Category::Record | Category::Slice(_) if node.is_place() => Ok(node),
            Category::Dynamic if held && node.is_place() => Ok(node),
            Category::Dynamic => self.dynamic_value(node),
            category => Err(self.type_error(
                &node,
                &category,
                "is no key: a key is a number, truth value, pointer, or string",
            )),
        }
    }

    pub(super) fn is_dynamic(&self, node: &Bound<S>) -> bool {
        matches!(self.category(&node.ty), Category::Dynamic)
    }

    pub(super) fn dynamic_value(&mut self, node: Bound<S>) -> BindResult<S> {
        if !node.is_place() {
            return Ok(node);
        }

        let span = node.span;
        self.node(Op::Load(Box::new(node)), Ty::Dynamic, span)
    }

    pub(super) fn dynamic_operand(&mut self, node: Bound<S>, text: bool) -> BindResult<S> {
        let node = self.operand(node)?;
        match self.category(&node.ty) {
            Category::Dynamic => self.dynamic_value(node),
            Category::Integer { .. } | Category::Float(_) | Category::Bool => Ok(node),
            Category::Text if text => Ok(node),
            category => Err(self.type_error(
                &node,
                &category,
                if text {
                    "is not a number, truth value, or string"
                } else {
                    "is not a number"
                },
            )),
        }
    }

    pub(super) fn dynamic_arithmetic(
        &mut self,
        op: BinaryOp,
        left: Bound<S>,
        right: Bound<S>,
        span: Span,
    ) -> BindResult<S> {
        let left = self.dynamic_operand(left, false)?;
        let right = self.dynamic_operand(right, false)?;
        self.node(
            Op::DynamicArithmetic {
                op,
                left: Box::new(left),
                right: Box::new(right),
            },
            Ty::Dynamic,
            span,
        )
    }

    pub(super) fn dynamic_index(
        &mut self,
        base: Bound<S>,
        key: NodeId,
        span: Span,
    ) -> BindResult<S> {
        let step = self
            .scope
            .plan_dynamic(StepKind::Entry)
            .map_err(|refusal| Self::refused(span, refusal))?;
        let key = self.key_node(key, true, 0)?;
        self.node(
            Op::Entry {
                base: Box::new(base),
                step,
                key,
            },
            Ty::Dynamic,
            span,
        )
    }

    pub(super) fn dynamic_member(
        &mut self,
        base: Bound<S>,
        field: &Field,
        field_span: Span,
        arrow: bool,
        span: Span,
    ) -> BindResult<S> {
        if arrow {
            return Err(Self::error(
                base.span,
                ErrorKind::Type,
                format!(
                    "`{}` has a dynamic type, which is no pointer; `.` reaches its attributes",
                    self.quote(base.span)
                ),
            ));
        }

        let Field::Named(name) = field else {
            return Err(Self::error(
                field_span,
                ErrorKind::Type,
                format!(
                    "`{}` has attributes by name, not by number",
                    self.quote(base.span)
                ),
            ));
        };

        if !base.is_place() {
            return Err(Self::error(
                base.span,
                ErrorKind::Type,
                format!(
                    "`{}` is a computed value, whose members cannot be selected",
                    self.quote(base.span)
                ),
            ));
        }

        let step = self
            .scope
            .plan_dynamic(StepKind::Member(name))
            .map_err(|refusal| Self::refused(field_span, refusal))?;
        self.node(
            Op::Step {
                base: Box::new(base),
                step,
                indices: Vec::new(),
                follows: true,
            },
            Ty::Dynamic,
            span,
        )
    }
}
