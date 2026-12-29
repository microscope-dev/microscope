//! Operator, comparison, conditional, assignment, and type-conversion binding.

use std::sync::Arc;

use microscope_core::TypeKind;

use super::super::error::{ErrorKind, ExpressionError};
use super::super::ir::{Comparison, Constant, Conversion, Op};
use super::super::number::{BitOperator, Exact, FloatFormat, FloatOperator};
use super::super::syntax::ast::{BinaryOp, Field, NodeId, NodeKind, UnaryOp};
use super::super::syntax::{self, Span};
use super::super::target::{Scope, StepKind};
use super::super::types::{Category, Ty, interface_type_field, representation, size_of, type_name};
use super::{BindResult, Binder, Bound, aggregate};

impl<S: Scope> Binder<'_, S> {
    pub(super) fn unary(&mut self, op: UnaryOp, operand: NodeId, span: Span) -> BindResult<S> {
        if op == UnaryOp::Neg
            && let NodeKind::Integer { value, suffix } = self.tree().kind(operand).clone()
        {
            return self.integer(value, suffix, true, span);
        }

        let operand = self.bind(operand)?;
        if matches!(op, UnaryOp::Neg | UnaryOp::BitNot) && self.is_dynamic(&operand) {
            let operand = self.dynamic_value(operand)?;
            return self.node(
                Op::DynamicUnary {
                    op,
                    operand: Box::new(operand),
                },
                Ty::Dynamic,
                span,
            );
        }

        match op {
            UnaryOp::Neg => {
                let operand = self.value(operand)?;
                match self.category(&operand.ty) {
                    Category::Integer { .. } => {
                        self.node(Op::Negate(Box::new(operand)), Ty::Exact, span)
                    }
                    Category::Float(format) => {
                        self.node(Op::FloatNegate(Box::new(operand)), Ty::Float(format), span)
                    }
                    category => Err(self.type_error(&operand, &category, "is not a number")),
                }
            }
            UnaryOp::Not => {
                let operand = self.truth(operand)?;
                self.node(Op::Not(Box::new(operand)), Ty::Bool, span)
            }
            UnaryOp::BitNot => {
                let operand = self.integer_value(operand)?;
                let ty = operand.ty.clone();
                self.node(Op::BitNot(Box::new(operand)), ty, span)
            }
            UnaryOp::Deref => self.deref(operand, span),
            UnaryOp::AddressOf => {
                let operand = self.settle(operand)?;
                if !operand.is_place() {
                    return Err(Self::error(
                        operand.span,
                        ErrorKind::NotAnLvalue,
                        format!(
                            "`{}` is a computed value, which has no address",
                            self.quote(operand.span)
                        ),
                    ));
                }

                let pointee = if matches!(operand.ty, Ty::Dynamic) {
                    Ty::Void
                } else {
                    operand.ty.clone()
                };

                let ty = Ty::Pointer(Arc::new(pointee));
                self.node(Op::AddressOf(Box::new(operand)), ty, span)
            }
        }
    }

    fn bind_beside(&mut self, id: NodeId, other: Option<&Bound<S>>) -> BindResult<S> {
        let bound = self.bind(id);
        let Err(error) = &bound else {
            return bound;
        };

        let (Some(other), NodeKind::Name(path)) = (other, self.tree().kind(id)) else {
            return bound;
        };

        if !matches!(
            error.kind,
            ErrorKind::UnknownName | ErrorKind::AmbiguousName
        ) {
            return bound;
        }

        let ([segment], false) = (path.segments.as_slice(), path.global) else {
            return bound;
        };

        let Category::Integer {
            enumerators: Some(enumerators),
            ..
        } = self.category(&other.ty)
        else {
            return bound;
        };

        let Ty::Program(enumeration) = other.ty else {
            return bound;
        };

        let name = &segment.name;
        let Some(found) = enumerators
            .iter()
            .find(|enumerator| enumerator.name.as_ref() == name)
        else {
            return bound;
        };

        self.enumerator(Exact::from(found.value), enumeration, self.tree().span(id))
    }

    fn operands(
        &mut self,
        left: NodeId,
        right: NodeId,
    ) -> Result<(Bound<S>, Bound<S>), ExpressionError> {
        match self.bind(left) {
            Ok(left) => {
                let right = self.bind_beside(right, Some(&left))?;
                Ok((left, right))
            }
            Err(error) => {
                let Ok(right) = self.bind(right) else {
                    return Err(error);
                };

                let left = self.bind_beside(left, Some(&right))?;
                Ok((left, right))
            }
        }
    }

    pub(super) fn binary(
        &mut self,
        op: BinaryOp,
        left: NodeId,
        right: NodeId,
        span: Span,
    ) -> BindResult<S> {
        if matches!(op, BinaryOp::And | BinaryOp::Or) {
            let left = self.bind(left)?;
            let left = self.truth(left)?;
            let right = self.bind(right)?;
            let right = self.truth(right)?;
            return self.node(
                Op::Logical {
                    and: op == BinaryOp::And,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                Ty::Bool,
                span,
            );
        }

        if matches!(op, BinaryOp::Eq | BinaryOp::Ne) {
            let negate = op == BinaryOp::Ne;
            if let Some(test) = self.holds_variant(left, right, negate, span)? {
                return Ok(test);
            }

            if let Some(test) = self.holds_variant(right, left, negate, span)? {
                return Ok(test);
            }
        }

        let (left, right) = self.operands(left, right)?;
        self.binary_bound(op, left, right, span)
    }

    fn holds_variant(
        &mut self,
        value: NodeId,
        name: NodeId,
        negate: bool,
        span: Span,
    ) -> Result<Option<Bound<S>>, ExpressionError> {
        let NodeKind::Name(path) = self.tree().kind(name) else {
            return Ok(None);
        };

        let ([segment], false) = (path.segments.as_slice(), path.global) else {
            return Ok(None);
        };

        let variant = segment.name.clone();
        if let Err(error) = self.bind(name) {
            if !matches!(
                error.kind,
                ErrorKind::UnknownName | ErrorKind::AmbiguousName
            ) {
                return Ok(None);
            }
        } else {
            return Ok(None);
        }

        let Ok(bound) = self.bind(value) else {
            return Ok(None);
        };

        let base = self.settle(bound)?;
        let Ty::Program(from) = base.ty else {
            return Ok(None);
        };

        let Ok((_, info)) = representation(self.scope, from) else {
            return Ok(None);
        };

        let TypeKind::Variant { variants, .. } = &info.kind else {
            return Ok(None);
        };

        let names = |variant: &microscope_core::Variant| {
            variant
                .name
                .clone()
                .into_iter()
                .chain(match &*variant.members {
                    [member] => member.name.clone(),
                    _ => None,
                })
        };

        if !variants
            .iter()
            .any(|candidate| names(candidate).any(|known| *known == *variant))
        {
            return Ok(None);
        }

        if !base.is_place() {
            return Err(Self::error(
                base.span,
                ErrorKind::Type,
                format!(
                    "`{}` is a computed value, whose variant cannot be read",
                    self.quote(base.span)
                ),
            ));
        }

        let step = self
            .scope
            .plan(from, StepKind::Member(&variant))
            .map_err(|refusal| Self::refused(self.tree().span(name), refusal))?
            .step;
        self.node(
            Op::Holds {
                base: Box::new(base),
                step,
                negate,
            },
            Ty::Bool,
            span,
        )
        .map(Some)
    }

    fn binary_bound(
        &mut self,
        op: BinaryOp,
        left: Bound<S>,
        right: Bound<S>,
        span: Span,
    ) -> BindResult<S> {
        let comparison = matches!(
            op,
            BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
        );
        if !comparison && (self.is_dynamic(&left) || self.is_dynamic(&right)) {
            return self.dynamic_arithmetic(op, left, right, span);
        }

        match op {
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul | BinaryOp::Div | BinaryOp::Rem => {
                self.arithmetic(op, left, right, span)
            }
            BinaryOp::BitAnd | BinaryOp::BitOr | BinaryOp::BitXor => {
                let left = self.integer_value(left)?;
                let right = self.integer_value(right)?;
                let ty = self.bitwise_type(&left.ty, &right.ty);
                let op = match op {
                    BinaryOp::BitAnd => BitOperator::And,
                    BinaryOp::BitOr => BitOperator::Or,
                    _ => BitOperator::Xor,
                };

                self.node(
                    Op::Bitwise {
                        op,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    ty,
                    span,
                )
            }
            BinaryOp::Shl | BinaryOp::Shr => {
                let value = self.integer_value(left)?;
                let amount = self.integer_value(right)?;
                let ty = value.ty.clone();
                self.node(
                    Op::Shift {
                        left: op == BinaryOp::Shl,
                        value: Box::new(value),
                        amount: Box::new(amount),
                    },
                    ty,
                    span,
                )
            }
            _ => self.comparison(op, left, right, span),
        }
    }

    fn bitwise_type(&self, left: &Ty, right: &Ty) -> Ty {
        let int = |ty: &Ty| match self.category(ty) {
            Category::Integer { int, .. } => int,
            _ => None,
        };

        match (int(left), int(right)) {
            (None, None) => Ty::Exact,
            (Some(_), None) => left.clone(),
            (None, Some(_)) => right.clone(),
            (Some(left_int), Some(right_int)) => {
                let common = left_int.common(right_int);
                if common == left_int {
                    left.clone()
                } else if common == right_int {
                    right.clone()
                } else {
                    Ty::Int(common)
                }
            }
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one arm per pair of operand categories"
    )]
    fn arithmetic(
        &mut self,
        op: BinaryOp,
        left: Bound<S>,
        right: Bound<S>,
        span: Span,
    ) -> BindResult<S> {
        let left = self.operand(left)?;
        let right = self.operand(right)?;
        let (left_category, right_category) = (self.category(&left.ty), self.category(&right.ty));
        match (&left_category, &right_category) {
            (Category::Integer { .. }, Category::Integer { .. }) => self.node(
                Op::Arithmetic {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                Ty::Exact,
                span,
            ),
            (
                Category::Float(_) | Category::Integer { .. },
                Category::Float(_) | Category::Integer { .. },
            ) => {
                let format = [&left_category, &right_category]
                    .into_iter()
                    .filter_map(|category| match category {
                        Category::Float(format) => Some(*format),
                        _ => None,
                    })
                    .max()
                    .ok_or_else(|| Self::broken(span, "one operand is a float"))?;
                let left = self.float_operand(left, format)?;
                let right = self.float_operand(right, format)?;
                let op = match op {
                    BinaryOp::Add => FloatOperator::Add,
                    BinaryOp::Sub => FloatOperator::Sub,
                    BinaryOp::Mul => FloatOperator::Mul,
                    BinaryOp::Div => FloatOperator::Div,
                    _ => FloatOperator::Rem,
                };

                self.node(
                    Op::FloatArithmetic {
                        op,
                        left: Box::new(left),
                        right: Box::new(right),
                    },
                    Ty::Float(format),
                    span,
                )
            }

            (Category::Pointer(pointee), Category::Integer { .. })
                if matches!(op, BinaryOp::Add | BinaryOp::Sub) =>
            {
                let scale = self.element_size(&left, pointee.as_ref())?;
                let ty = left.ty.clone();
                self.node(
                    Op::Offset {
                        pointer: Box::new(left),
                        count: Box::new(right),
                        scale,
                        backward: op == BinaryOp::Sub,
                    },
                    ty,
                    span,
                )
            }
            (Category::Integer { .. }, Category::Pointer(pointee)) if op == BinaryOp::Add => {
                let scale = self.element_size(&right, pointee.as_ref())?;
                let ty = right.ty.clone();
                self.node(
                    Op::Offset {
                        pointer: Box::new(right),
                        count: Box::new(left),
                        scale,
                        backward: false,
                    },
                    ty,
                    span,
                )
            }

            (Category::Pointer(left_pointee), Category::Pointer(right_pointee))
                if op == BinaryOp::Sub =>
            {
                let scale = self.element_size(&left, left_pointee.as_ref())?;
                let right_scale = self.element_size(&right, right_pointee.as_ref())?;
                if scale != right_scale {
                    return Err(Self::error(
                        span,
                        ErrorKind::Type,
                        "the pointers point at types of different sizes",
                    ));
                }

                if scale == 0 {
                    return Err(Self::error(
                        span,
                        ErrorKind::Type,
                        "the pointers point at a zero-sized type, whose elements share one address",
                    ));
                }

                self.node(
                    Op::Difference {
                        left: Box::new(left),
                        right: Box::new(right),
                        scale,
                    },
                    Ty::Exact,
                    span,
                )
            }
            (Category::Bool, _) | (_, Category::Bool) => {
                let operand = if matches!(left_category, Category::Bool) {
                    &left
                } else {
                    &right
                };

                Err(Self::error(
                    operand.span,
                    ErrorKind::Type,
                    format!(
                        "`{}` is a truth value, not a number",
                        self.quote(operand.span)
                    ),
                )
                .with_hint("convert it with `as u8`"))
            }

            (category, _)
                if !matches!(
                    category,
                    Category::Integer { .. } | Category::Float(_) | Category::Pointer(_)
                ) =>
            {
                Err(self.type_error(&left, category, "is not a number"))
            }

            (_, category)
                if !matches!(
                    category,
                    Category::Integer { .. } | Category::Float(_) | Category::Pointer(_)
                ) =>
            {
                Err(self.type_error(&right, category, "is not a number"))
            }
            _ => Err(Self::error(
                span,
                ErrorKind::Type,
                format!(
                    "`{}` cannot be applied to `{}` and `{}`",
                    syntax::binary_text(op),
                    type_name(self.scope, &left.ty),
                    type_name(self.scope, &right.ty)
                ),
            )),
        }
    }

    pub(super) fn element_size(
        &self,
        pointer: &Bound<S>,
        target: Option<&Ty>,
    ) -> Result<u64, ExpressionError> {
        let Some(target) = target else {
            return Err(Self::error(
                pointer.span,
                ErrorKind::Type,
                format!(
                    "`{}` points at void, which has no size",
                    self.quote(pointer.span)
                ),
            )
            .with_hint("cast it to `u8*` to count bytes"));
        };

        size_of(self.scope, target).ok_or_else(|| {
            Self::error(
                pointer.span,
                ErrorKind::Type,
                format!(
                    "`{}` points at a type without a size",
                    self.quote(pointer.span)
                ),
            )
        })
    }

    fn float_operand(&mut self, node: Bound<S>, format: FloatFormat) -> BindResult<S> {
        let span = node.span;
        let conversion = match self.category(&node.ty) {
            Category::Float(own) if own == format => return Ok(node),
            Category::Float(_) => Conversion::FloatToFloat(format),
            _ => Conversion::IntegerToFloat(format),
        };

        self.node(
            Op::Convert {
                operand: Box::new(node),
                conversion,
            },
            Ty::Float(format),
            span,
        )
    }

    fn comparison(
        &mut self,
        op: BinaryOp,
        left: Bound<S>,
        right: Bound<S>,
        span: Span,
    ) -> BindResult<S> {
        let ordering = !matches!(op, BinaryOp::Eq | BinaryOp::Ne);
        let left = self.settle(left)?;
        let right = self.settle(right)?;
        if self.is_dynamic(&left) || self.is_dynamic(&right) {
            let left = self.dynamic_operand(left, true)?;
            let right = self.dynamic_operand(right, true)?;
            return self.node(
                Op::Compare {
                    op,
                    how: Comparison::Dynamic,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                Ty::Bool,
                span,
            );
        }

        if matches!(left.ty, Ty::Text) || matches!(right.ty, Ty::Text) {
            return self.text_comparison(op, left, right, span);
        }

        if !ordering && self.interface(&left).is_some() && self.interface(&right).is_some() {
            return self.node(
                Op::Compare {
                    op,
                    how: Comparison::Interfaces,
                    left: Box::new(left),
                    right: Box::new(right),
                },
                Ty::Bool,
                span,
            );
        }

        let left = self.beside_nil(left, &right.ty)?;
        let right = self.beside_nil(right, &left.ty)?;
        let left = self.referent(left, &right.ty)?;
        let right = self.referent(right, &left.ty)?;
        let left = self.operand(left)?;
        let right = self.operand(right)?;
        let how = match (self.category(&left.ty), self.category(&right.ty)) {
            (Category::Integer { .. }, Category::Integer { .. }) => Comparison::Integers,
            (Category::Float(_), Category::Float(_)) => Comparison::Floats,
            (Category::Float(_), Category::Integer { .. }) => Comparison::FloatInteger,
            (Category::Integer { .. }, Category::Float(_)) => Comparison::IntegerFloat,
            (Category::Pointer(_) | Category::Null, Category::Pointer(_) | Category::Null) => {
                Comparison::Addresses
            }
            (Category::Pointer(_), Category::Integer { .. }) if Self::is_zero(&right) => {
                Comparison::Addresses
            }
            (Category::Integer { .. }, Category::Pointer(_)) if Self::is_zero(&left) => {
                Comparison::Addresses
            }
            (Category::Bool, Category::Bool) if !ordering => Comparison::Bools,
            (left_category, right_category) => {
                for (node, category) in [(&left, &left_category), (&right, &right_category)] {
                    if let Category::Opaque(reason) = category {
                        return Err(self.unsupported(node.span, reason));
                    }
                }

                return Err(Self::error(
                    span,
                    ErrorKind::Type,
                    format!(
                        "`{}` cannot compare `{}` with `{}`",
                        syntax::binary_text(op),
                        type_name(self.scope, &left.ty),
                        type_name(self.scope, &right.ty)
                    ),
                ));
            }
        };

        self.node(
            Op::Compare {
                op,
                how,
                left: Box::new(left),
                right: Box::new(right),
            },
            Ty::Bool,
            span,
        )
    }

    fn text_comparison(
        &mut self,
        op: BinaryOp,
        left: Bound<S>,
        right: Bound<S>,
        span: Span,
    ) -> BindResult<S> {
        let ordering = !matches!(op, BinaryOp::Eq | BinaryOp::Ne);
        let (text, other) = if matches!(left.ty, Ty::Text) {
            (left, right)
        } else {
            (right, left)
        };

        if !ordering && matches!(other.ty, Ty::Text) {
            return self.node(
                Op::Compare {
                    op,
                    how: Comparison::Texts,
                    left: Box::new(other),
                    right: Box::new(text),
                },
                Ty::Bool,
                span,
            );
        }

        if ordering || !other.is_place() {
            return Err(Self::error(
                span,
                ErrorKind::Type,
                "a string only compares, by `==` or `!=`, with text the program holds",
            ));
        }

        self.node(
            Op::Compare {
                op,
                how: Comparison::Text,
                left: Box::new(other),
                right: Box::new(text),
            },
            Ty::Bool,
            span,
        )
    }

    /// The field that tells what a Go interface holds.
    fn interface(&self, node: &Bound<S>) -> Option<&'static str> {
        let Ty::Program(ty) = node.ty else {
            return None;
        };
        let (_, record) = representation(self.scope, ty).ok()?;
        interface_type_field(&record.name).filter(|_| node.is_place())
    }

    /// A Go interface is nil when it has no type. One that holds a nil pointer is
    /// not nil.
    fn beside_nil(&mut self, node: Bound<S>, beside: &Ty) -> BindResult<S> {
        match self.interface(&node) {
            Some(field) if matches!(self.category(beside), Category::Null) => {
                let span = node.span;
                self.member(node, &Field::Named(field.into()), span, false, span)
            }
            _ => Ok(node),
        }
    }

    /// A Rust reference of the program beside a number means the number it
    /// points to.
    fn referent(&mut self, node: Bound<S>, beside: &Ty) -> BindResult<S> {
        if matches!(
            self.category(beside),
            Category::Integer { .. } | Category::Float(_) | Category::Bool
        ) {
            return self.follow_references(node);
        }

        Ok(node)
    }

    /// What a Rust reference or `Box` of the program points to. Anything else,
    /// a raw pointer too, stays as it is.
    pub(super) fn follow_references(&mut self, mut node: Bound<S>) -> BindResult<S> {
        while matches!(node.ty, Ty::Program(_))
            && matches!(self.category(&node.ty), Category::Pointer(_))
        {
            let name = type_name(self.scope, &node.ty);
            if !name.starts_with('&') && !name.starts_with("alloc::boxed::Box<") {
                break;
            }

            let span = node.span;
            node = self.deref(node, span)?;
        }

        Ok(node)
    }

    fn is_zero(node: &Bound<S>) -> bool {
        matches!(&node.op, Op::Constant(Constant::Integer(integer)) if integer.value().is_zero())
    }

    pub(super) fn conditional(
        &mut self,
        condition: NodeId,
        then: NodeId,
        otherwise: NodeId,
        span: Span,
    ) -> BindResult<S> {
        let condition = self.bind(condition)?;
        let condition = self.truth(condition)?;
        let (then, otherwise) = self.operands(then, otherwise)?;
        let then = self.settle(then)?;
        let otherwise = self.settle(otherwise)?;
        if then.is_place() && otherwise.is_place() && then.ty == otherwise.ty {
            let ty = then.ty.clone();
            return self.node(
                Op::Choose {
                    condition: Box::new(condition),
                    then: Box::new(then),
                    otherwise: Box::new(otherwise),
                    places: true,
                },
                ty,
                span,
            );
        }

        // A branch that cannot be computed fails only when chosen, so the
        // condition can guard it.
        let (then, otherwise) = match (self.operand(then), self.operand(otherwise)) {
            (Ok(then), Ok(otherwise)) => (then, otherwise),
            (Err(error), Ok(otherwise)) => (self.failed(error, &otherwise)?, otherwise),
            (Ok(then), Err(error)) => {
                let otherwise = self.failed(error, &then)?;
                (then, otherwise)
            }
            (Err(error), Err(_)) => return Err(error),
        };
        let (then_category, otherwise_category) =
            (self.category(&then.ty), self.category(&otherwise.ty));
        let (then, otherwise, ty) = if then.ty == otherwise.ty {
            let ty = then.ty.clone();
            (then, otherwise, ty)
        } else {
            match (then_category, otherwise_category) {
                (Category::Integer { .. }, Category::Integer { .. }) => {
                    (then, otherwise, Ty::Exact)
                }

                (
                    Category::Float(_) | Category::Integer { .. },
                    Category::Float(_) | Category::Integer { .. },
                ) => {
                    let format = [&then.ty, &otherwise.ty]
                        .into_iter()
                        .filter_map(|ty| match ty {
                            Ty::Float(format) => Some(*format),
                            _ => match self.category(ty) {
                                Category::Float(format) => Some(format),
                                _ => None,
                            },
                        })
                        .max()
                        .ok_or_else(|| Self::broken(span, "one branch is a float"))?;
                    let then = self.float_operand(then, format)?;
                    let otherwise = self.float_operand(otherwise, format)?;
                    (then, otherwise, Ty::Float(format))
                }
                (Category::Pointer(_), Category::Null) => {
                    let ty = then.ty.clone();
                    (then, otherwise, ty)
                }
                (Category::Null, Category::Pointer(_)) => {
                    let ty = otherwise.ty.clone();
                    (then, otherwise, ty)
                }
                _ => {
                    return Err(Self::error(
                        span,
                        ErrorKind::Type,
                        format!(
                            "the branches have different types, `{}` and `{}`",
                            type_name(self.scope, &then.ty),
                            type_name(self.scope, &otherwise.ty)
                        ),
                    ));
                }
            }
        };

        self.node(
            Op::Choose {
                condition: Box::new(condition),
                then: Box::new(then),
                otherwise: Box::new(otherwise),
                places: false,
            },
            ty,
            span,
        )
    }

    fn failed(&mut self, error: ExpressionError, other: &Bound<S>) -> BindResult<S> {
        let span = error.span;
        self.node(Op::Fail(error), other.ty.clone(), span)
    }

    fn dynamic_assignment(
        &mut self,
        op: Option<BinaryOp>,
        target: Bound<S>,
        value: NodeId,
        span: Span,
    ) -> BindResult<S> {
        if !matches!(target.op, Op::Object(_)) {
            return Err(Self::error(
                target.span,
                ErrorKind::NotAnLvalue,
                format!(
                    "`{}` is part of a value of a dynamic type; only a variable is assigned",
                    self.quote(target.span)
                ),
            ));
        }

        let value = self.bind_beside(value, None)?;
        let value = match op {
            None => value,
            Some(op) => self.binary_bound(op, target.clone(), value, span)?,
        };
        let value = self.operand(value)?;
        self.node(
            Op::Assign {
                target: Box::new(target),
                value: Box::new(value),
            },
            Ty::Dynamic,
            span,
        )
    }

    pub(super) fn assignment(
        &mut self,
        op: Option<BinaryOp>,
        target: NodeId,
        value: NodeId,
        span: Span,
    ) -> BindResult<S> {
        let target = self.bind(target)?;
        if matches!(target.op, Op::Register(_)) {
            return self.register_assignment(op, target, value, span);
        }

        let target = self.settle(target)?;
        if matches!(target.ty, Ty::Dynamic) {
            return self.dynamic_assignment(op, target, value, span);
        }

        if !target.is_place() || !matches!(target.ty, Ty::Program(_)) {
            return Err(Self::error(
                target.span,
                ErrorKind::NotAnLvalue,
                format!(
                    "`{}` is a computed value, which cannot be assigned",
                    self.quote(target.span)
                ),
            ));
        }

        let category = self.category(&target.ty);
        if !matches!(
            category,
            Category::Integer { .. } | Category::Float(_) | Category::Bool | Category::Pointer(_)
        ) {
            return Err(self.type_error(
                &target,
                &category,
                "cannot be assigned; only numbers, truth values, and pointers can",
            ));
        }

        let value = self.bind_beside(value, Some(&target))?;
        let value = match op {
            None => value,
            Some(op) => self.binary_bound(op, target.clone(), value, span)?,
        };

        let value = self.operand(value)?;
        let source = self.category(&value.ty);
        let compatible = match category {
            Category::Integer { .. } => {
                matches!(
                    source,
                    Category::Integer { .. } | Category::Float(_) | Category::Bool
                )
            }
            Category::Float(_) => matches!(source, Category::Integer { .. } | Category::Float(_)),
            Category::Bool => matches!(source, Category::Bool | Category::Integer { .. }),
            _ => matches!(
                source,
                Category::Pointer(_) | Category::Null | Category::Integer { .. }
            ),
        };

        if !compatible {
            return Err(Self::error(
                value.span,
                ErrorKind::Type,
                format!(
                    "`{}` cannot be assigned to `{}`",
                    type_name(self.scope, &value.ty),
                    type_name(self.scope, &target.ty)
                ),
            ));
        }

        let (ty, value_span) = (target.ty.clone(), value.span);
        let fitted = self.node(Op::Fit(Box::new(value)), ty.clone(), value_span)?;
        self.node(
            Op::Assign {
                target: Box::new(target),
                value: Box::new(fitted),
            },
            ty,
            span,
        )
    }

    fn register_assignment(
        &mut self,
        op: Option<BinaryOp>,
        target: Bound<S>,
        value: NodeId,
        span: Span,
    ) -> BindResult<S> {
        let value = self.bind(value)?;
        let value = match op {
            None => value,
            Some(op) => self.binary_bound(op, target.clone(), value, span)?,
        };

        let value = self.operand(value)?;
        if !matches!(
            self.category(&value.ty),
            Category::Integer { .. }
                | Category::Float(_)
                | Category::Bool
                | Category::Pointer(_)
                | Category::Null
        ) {
            return Err(Self::error(
                value.span,
                ErrorKind::Type,
                format!(
                    "`{}` cannot be assigned to a register; only numbers and pointers can",
                    type_name(self.scope, &value.ty)
                ),
            ));
        }

        let (ty, value_span) = (target.ty.clone(), value.span);
        let fitted = self.node(Op::Fit(Box::new(value)), ty.clone(), value_span)?;
        self.node(
            Op::Assign {
                target: Box::new(target),
                value: Box::new(fitted),
            },
            ty,
            span,
        )
    }

    pub(super) fn upcast(
        &mut self,
        operand: &Bound<S>,
        target: &Ty,
        target_category: &Category,
        span: Span,
    ) -> Result<Option<Bound<S>>, ExpressionError> {
        let (Ty::Program(from), Ty::Program(base), Category::Record) =
            (&operand.ty, target, target_category)
        else {
            return Ok(None);
        };

        if !operand.is_place() || !matches!(self.category(&operand.ty), Category::Record) {
            return Ok(None);
        }

        match self.scope.plan(*from, StepKind::Base(*base)) {
            Ok(planned) => {
                let ty = Self::reached(planned.result, span, || {
                    format!(
                        "`{}` has a type the debugger cannot compute with",
                        self.quote(span)
                    )
                })?;
                self.node(
                    Op::Step {
                        base: Box::new(operand.clone()),
                        step: planned.step,
                        indices: Vec::new(),
                        follows: false,
                    },
                    ty,
                    span,
                )
                .map(Some)
            }
            Err(refusal) if refusal.kind == ErrorKind::AmbiguousName => {
                Err(Self::refused(span, refusal))
            }
            Err(_) => Ok(None),
        }
    }

    pub(super) fn convert(&mut self, operand: Bound<S>, target: Ty, span: Span) -> BindResult<S> {
        let operand = self.settle(operand)?;
        if operand.ty == target {
            let mut operand = operand;
            operand.span = span;
            return Ok(operand);
        }

        let target_category = self.category(&target);
        if let Some(base) = self.upcast(&operand, &target, &target_category, span)? {
            return Ok(base);
        }

        let operand = match target_category {
            Category::Pointer(_) | Category::Integer { .. } | Category::Bool => {
                self.operand(operand)?
            }
            _ => self.value(operand)?,
        };

        let source = self.category(&operand.ty);
        let conversion = match (&source, &target_category) {
            (_, Category::Bool) => {
                return self.truth(operand).map(|mut node| {
                    node.span = span;
                    node
                });
            }
            (Category::Integer { .. }, Category::Integer { int: Some(int), .. }) => {
                Conversion::Truncate(*int)
            }
            (Category::Float(_), Category::Integer { int: Some(int), .. }) => {
                Conversion::FloatToInteger(*int)
            }
            (Category::Bool, Category::Integer { int: Some(int), .. }) => {
                Conversion::BoolToInteger(*int)
            }
            (Category::Pointer(_) | Category::Null, Category::Integer { int: Some(int), .. }) => {
                Conversion::PointerToInteger(*int)
            }
            (Category::Integer { .. }, Category::Float(format)) => {
                Conversion::IntegerToFloat(*format)
            }
            (Category::Float(_), Category::Float(format)) => Conversion::FloatToFloat(*format),
            (Category::Integer { .. }, Category::Pointer(_)) => Conversion::IntegerToPointer,
            (Category::Pointer(_) | Category::Null, Category::Pointer(_)) => {
                Conversion::PointerToPointer
            }
            (category @ Category::Opaque(_), _) => {
                return Err(self.type_error(&operand, category, "cannot be converted"));
            }
            (_, Category::Opaque(reason)) => {
                return Err(Self::error(
                    span,
                    ErrorKind::Unsupported,
                    format!(
                        "`{}` cannot be computed with: {reason}",
                        type_name(self.scope, &target)
                    ),
                ));
            }
            (from, to) if aggregate(from) || aggregate(to) => {
                return Err(Self::error(
                    span,
                    ErrorKind::Type,
                    format!(
                        "`{}` cannot be converted to `{}` by value",
                        type_name(self.scope, &operand.ty),
                        type_name(self.scope, &target)
                    ),
                )
                .with_hint("convert a pointer to it instead"));
            }
            _ => {
                return Err(Self::error(
                    span,
                    ErrorKind::Type,
                    format!(
                        "`{}` cannot be converted to `{}`",
                        type_name(self.scope, &operand.ty),
                        type_name(self.scope, &target)
                    ),
                ));
            }
        };

        self.node(
            Op::Convert {
                operand: Box::new(operand),
                conversion,
            },
            target,
            span,
        )
    }
}
