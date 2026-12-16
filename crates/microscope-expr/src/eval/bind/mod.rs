//! Name resolution, type checking, and lowering from syntax trees to [`Program`].
//!
//! Resolves C-cast ambiguities against [`Scope`], splits dotted names between
//! scope lookups and member accesses, inserts explicit loads/conversions, and
//! enforces read-only vs assignment [`Mode`].

mod access;
mod ops;

use std::sync::Arc;

use super::error::{ErrorKind, ExpressionError};
use super::ir::{Constant, Conversion, Node, Op, Program};
use super::number::{Bits, Exact, IntType, Integer};
use super::syntax::ast::{
    Builtin, Field, NodeId, NodeKind, Path, Separator, SizeOf, Suffix, Tree, TypeBase, TypeName,
};

use super::syntax::{Expression, Span};
use super::target::{Lookup, Refusal, Scope, StepKind, TypeLookup, TypeQuery};
use super::types::{
    Category, Ty, builtin, c_type_key, category, representation, size_of, type_name,
};

use microscope_core::{CBaseType, RecordMemberLayout, TypeKind, TypeReference};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Read,

    Assign,
}

const MAX_BOUND_NODES: usize = 4096;

const MAX_INNER_STEPS: usize = 64;

type Bound<S> = Node<<S as Scope>::Object, <S as Scope>::Step>;
type BindResult<S> = Result<Bound<S>, ExpressionError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Finish {
    AsWritten,

    Truth,

    Value,
}

pub fn bind<S: Scope>(
    expression: &Expression,
    scope: &S,
    mode: Mode,
) -> Result<Program<S::Object, S::Step>, ExpressionError> {
    bind_as(expression, scope, mode, Finish::AsWritten)
}

pub fn bind_condition<S: Scope>(
    expression: &Expression,
    scope: &S,
) -> Result<Program<S::Object, S::Step>, ExpressionError> {
    bind_as(expression, scope, Mode::Read, Finish::Truth)
}

pub fn bind_value<S: Scope>(
    expression: &Expression,
    scope: &S,
) -> Result<Program<S::Object, S::Step>, ExpressionError> {
    bind_as(expression, scope, Mode::Read, Finish::Value)
}

fn dynamic_type<'p, S: Scope>(scope: &S, path: &'p Path) -> Option<&'p str> {
    match path.segments.as_slice() {
        [segment] if !path.global && scope.dynamic_type(&segment.name) => Some(&segment.name),
        _ => None,
    }
}

const fn aggregate(category: &Category) -> bool {
    matches!(
        category,
        Category::Record | Category::Array { .. } | Category::RuntimeArray | Category::Slice(_)
    )
}

fn bind_as<S: Scope>(
    expression: &Expression,
    scope: &S,
    mode: Mode,
    finish: Finish,
) -> Result<Program<S::Object, S::Step>, ExpressionError> {
    let tree = expression.resolve(|path, span| {
        if Binder::names_value(scope, path)? {
            return Ok(false);
        }

        if dynamic_type(scope, path).is_some() {
            return Ok(true);
        }

        let ty = TypeName {
            base: TypeBase::Named(path.clone()),
            pointers: 0,
            span,
        };

        if Binder::resolve_type(scope, &ty).is_ok() {
            return Ok(true);
        }

        Err(ExpressionError::new(
            ErrorKind::UnknownName,
            span,
            format!(
                "`{}` names neither a value nor a type",
                super::syntax::path_text(path)
            ),
        ))
    })?;
    let tree = tree.as_ref();
    let mut binder = Binder::new(scope, expression.text(), mode, tree);
    let root = match tree.kind(tree.root()) {
        NodeKind::Assign { op, target, value } if mode == Mode::Assign => {
            binder.assignment(*op, *target, *value, tree.span(tree.root()))?
        }
        _ => binder.bind(tree.root())?,
    };

    let root = if matches!(root.op, Op::Range { .. } | Op::Assign { .. }) {
        root
    } else {
        binder.settle(root)?
    };

    let root = match finish {
        Finish::AsWritten => root,
        Finish::Truth => binder.truth(root)?,
        Finish::Value => binder.value(root)?,
    };

    if matches!(root.op, Op::Constant(Constant::Text(_)))
        && !matches!(tree.kind(tree.root()), NodeKind::Register(_))
    {
        return Err(ExpressionError::new(
            ErrorKind::Type,
            root.span,
            "a string is only compared with the program's text",
        ));
    }

    Ok(Program { root })
}

struct Binder<'a, S: Scope> {
    scope: &'a S,
    text: &'a str,
    mode: Mode,
    tree: &'a Tree,
    nodes: usize,
}

impl<'a, S: Scope> Binder<'a, S> {
    const fn new(scope: &'a S, text: &'a str, mode: Mode, tree: &'a Tree) -> Self {
        Self {
            scope,
            text,
            mode,
            tree,
            nodes: 0,
        }
    }

    const fn tree(&self) -> &'a Tree {
        self.tree
    }

    fn error(span: Span, kind: ErrorKind, message: impl Into<String>) -> ExpressionError {
        ExpressionError::new(kind, span, message)
    }

    fn broken(span: Span, fact: &str) -> ExpressionError {
        Self::error(span, ErrorKind::Unsupported, format!("internal: {fact}"))
    }

    fn call_value(&mut self, name: &str, span: Span) -> BindResult<S> {
        let unsupported = |message: &str| Self::error(span, ErrorKind::Unsupported, message);
        let call = self
            .scope
            .call_values()
            .ok_or_else(|| unsupported("only a system call's stop has its arguments and result"))?;
        let (constant, ty) = match name {
            "ret" => {
                let returned = call
                    .returned
                    .ok_or_else(|| unsupported("the call has not returned"))?;
                (Integer::Exact(Exact::from(i128::from(returned))), Ty::Exact)
            }
            "path" => {
                let path = call
                    .path
                    .clone()
                    .ok_or_else(|| unsupported("the call names no path microscope could read"))?;
                return self.node(Op::Constant(Constant::Text(path)), Ty::Text, span);
            }
            _ => {
                let argument = name
                    .strip_prefix("arg")
                    .and_then(|index| index.parse::<usize>().ok())
                    .and_then(|index| call.args.get(index).copied())
                    .ok_or_else(|| unsupported("a call has six arguments"))?;
                (Integer::Exact(Exact::from(argument)), Ty::Exact)
            }
        };

        self.node(Op::Constant(Constant::Integer(constant)), ty, span)
    }

    fn refused(span: Span, refusal: Refusal) -> ExpressionError {
        ExpressionError::new(refusal.kind, span, refusal.message)
    }

    fn ambiguous(span: Span, name: &str, candidates: &[String]) -> ExpressionError {
        let candidates: Vec<String> = candidates
            .iter()
            .map(|candidate| format!("`{candidate}`"))
            .collect();
        Self::error(
            span,
            ErrorKind::AmbiguousName,
            format!(
                "`{name}` is ambiguous; select one of {}",
                candidates.join(", ")
            ),
        )
    }

    fn reached(
        result: Option<TypeReference>,
        span: Span,
        message: impl FnOnce() -> String,
    ) -> Result<Ty, ExpressionError> {
        result
            .map(Ty::Program)
            .ok_or_else(|| Self::error(span, ErrorKind::Unsupported, message()))
    }

    fn unsupported(&self, span: Span, reason: &str) -> ExpressionError {
        Self::error(
            span,
            ErrorKind::Unsupported,
            format!("`{}` cannot be computed with: {reason}", self.quote(span)),
        )
    }

    fn quote(&self, span: Span) -> &str {
        span.text(self.text)
    }

    fn node(&mut self, op: Op<S::Object, S::Step>, ty: Ty, span: Span) -> BindResult<S> {
        self.nodes += 1;
        if self.nodes > MAX_BOUND_NODES {
            return Err(Self::error(
                span,
                ErrorKind::Limit,
                "the expression binds to too many operations",
            ));
        }

        Ok(Node { op, ty, span })
    }

    fn category(&self, ty: &Ty) -> Category {
        category(self.scope, ty)
    }

    #[expect(clippy::too_many_lines, reason = "one arm per kind of syntax node")]
    fn bind(&mut self, id: NodeId) -> BindResult<S> {
        let span = self.tree().span(id);
        match self.tree().kind(id).clone() {
            NodeKind::Name(path) => self.name(&path, span),
            NodeKind::Register(name) if name == "task" => self.node(Op::Task, Ty::Exact, span),
            NodeKind::Register(name) if name == "future" => {
                match self
                    .scope
                    .lookup("$future", false)
                    .map_err(|refusal| Self::refused(span, refusal))?
                {
                    Lookup::Object { object, ty } => self.object("$future", object, ty, span),
                    _ => Err(Self::error(
                        span,
                        ErrorKind::UnknownName,
                        "the selected frame runs no future",
                    )),
                }
            }
            NodeKind::Register(name) if call_value(&name) => self.call_value(&name, span),
            NodeKind::Register(name) => {
                let register = self.scope.register(&name).ok_or_else(|| {
                    Self::error(
                        span,
                        ErrorKind::UnknownName,
                        format!("there is no register `${name}`"),
                    )
                })?;
                let Some(int) = IntType::new(register.width, false) else {
                    return Err(Self::error(
                        span,
                        ErrorKind::Unsupported,
                        format!("`${name}` has a width of {} bits", register.width),
                    ));
                };

                let ty = Ty::Int(int);
                self.node(Op::Register(register), ty, span)
            }
            NodeKind::Integer { value, suffix } => self.integer(value, suffix, false, span),
            NodeKind::Float(value) => self.node(
                Op::Constant(Constant::Float(value)),
                Ty::Float(value.format()),
                span,
            ),
            NodeKind::Char(value) => self.node(
                Op::Constant(Constant::Integer(Integer::Exact(Exact::from(u128::from(
                    value,
                ))))),
                Ty::Exact,
                span,
            ),
            NodeKind::Text(bytes) => self.node(Op::Constant(Constant::Text(bytes)), Ty::Text, span),
            NodeKind::Bool(value) => self.node(Op::Constant(Constant::Bool(value)), Ty::Bool, span),
            NodeKind::Null => self.node(Op::Constant(Constant::Pointer(0)), Ty::Null, span),
            NodeKind::Unary { op, operand } => self.unary(op, operand, span),
            NodeKind::Binary { op, left, right } => self.binary(op, left, right, span),
            NodeKind::Conditional {
                condition,
                then,
                otherwise,
            } => self.conditional(condition, then, otherwise, span),
            NodeKind::Assign { .. } => match self.mode {
                Mode::Read => Err(Self::error(
                    span,
                    ErrorKind::Mode,
                    "assignments are only made in the console and with `set var`",
                )),
                Mode::Assign => Err(Self::error(
                    span,
                    ErrorKind::Mode,
                    "an assignment must be the whole expression",
                )),
            },
            NodeKind::Cast { ty, operand, .. } => {
                if let TypeBase::Named(path) = &ty.base
                    && ty.pointers == 0
                    && let Some(name) = dynamic_type(self.scope, path)
                {
                    let operand = self.bind(operand)?;
                    return self.interpreted(name, operand, span);
                }

                let target = Self::resolve_type(self.scope, &ty)?;
                let operand = self.bind(operand)?;
                self.convert(operand, target, span)
            }

            NodeKind::AmbiguousPrefix { .. } => {
                Err(ExpressionError::syntax(span, "unresolved cast ambiguity"))
            }

            NodeKind::Member {
                base,
                field,
                field_span,
                arrow,
            } => {
                if let Some(path) = self.dotted(id) {
                    return self.name(&path, span);
                }

                let base = self.bind(base)?;
                self.member(base, &field, field_span, arrow, span)
            }
            NodeKind::Index { .. } => self.index(id),
            NodeKind::Range { base, start, end } => {
                let base = self.bind(base)?;
                let base = self.settle(base)?;
                if !base.is_place()
                    || !matches!(
                        self.category(&base.ty),
                        Category::Array { .. } | Category::Slice(_)
                    )
                {
                    return Err(Self::error(
                        base.span,
                        ErrorKind::Type,
                        format!("`{}` is not an array or slice", self.quote(base.span)),
                    ));
                }

                let start = self.bound_index(start)?;
                let end = self.bound_index(end)?;
                let ty = base.ty.clone();
                self.node(
                    Op::Range {
                        base: Box::new(base),
                        start: Some(Box::new(start)),
                        end: Some(Box::new(end)),
                    },
                    ty,
                    span,
                )
            }
            NodeKind::Slice { base, start, end } => self.slice(id, base, start, end, span),
            NodeKind::SizeOf(SizeOf::Type(ty)) => {
                let ty = Self::resolve_type(self.scope, &ty)?;
                self.size_constant(&ty, span)
            }
            NodeKind::SizeOf(SizeOf::Operand(operand)) => {
                if let Some(path) = self.dotted(operand)
                    && !Self::names_value(self.scope, &path)?
                {
                    let name = TypeName {
                        base: TypeBase::Named(path),
                        pointers: 0,
                        span: self.tree().span(operand),
                    };

                    let ty = Self::resolve_type(self.scope, &name)?;
                    return self.size_constant(&ty, span);
                }

                let operand = self.bind(operand)?;
                let operand = self.settle(operand)?;
                self.size_constant(&operand.ty, span)
            }
            NodeKind::OffsetOf { ty, member } => {
                let ty = Self::resolve_type(self.scope, &ty)?;
                self.offset_constant(&ty, &member, span)
            }

            NodeKind::ContainerOf {
                pointer,
                ty,
                member,
            } => {
                let pointer = self.bind(pointer)?;
                let target = Self::resolve_type(self.scope, &ty)?;
                self.container_of(pointer, target, &member, span)
            }
            NodeKind::Global(name) => match self.scope.global(&name) {
                Ok(Lookup::Object { object, ty }) => self.object(&name, object, ty, span),
                Ok(Lookup::Ambiguous(candidates)) => Err(Self::ambiguous(span, &name, &candidates)),
                Ok(_) => Err(Self::error(
                    span,
                    ErrorKind::UnknownName,
                    format!("the module defines no global `{name}`"),
                )),
                Err(refusal) => Err(Self::refused(span, refusal)),
            },
            NodeKind::Len(operand) => {
                let operand = self.bind(operand)?;
                self.length(operand, span)
            }
            NodeKind::Cap(operand) => {
                let operand = self.bind(operand)?;
                self.capacity(operand, span)
            }

            NodeKind::Call {
                function: Builtin::Inner,
                operand,
            } => {
                let operand = self.bind(operand)?;
                self.inner(operand, span)
            }

            NodeKind::Tuple(_) => Err(Self::error(
                span,
                ErrorKind::Type,
                "a tuple is only a map's key, as in `d[(1, 2)]`",
            )),
        }
    }

    /// Peels single-field wrapper structs (ignoring zero-sized fields like
    /// `PhantomData`) so views can reach through Rust newtypes/wrappers.
    fn inner(&mut self, mut node: Bound<S>, span: Span) -> BindResult<S> {
        for _ in 0..MAX_INNER_STEPS {
            node = self.settle(node)?;
            let Ty::Program(reference) = node.ty else {
                return Ok(node);
            };

            if !node.is_place() {
                return Ok(node);
            }

            let Ok((_, info)) = representation(self.scope, reference) else {
                return Ok(node);
            };

            let TypeKind::Record { members, bases, .. } = &info.kind else {
                return Ok(node);
            };

            let sized = members
                .iter()
                .filter(|member| {
                    representation(self.scope, member.type_ref)
                        .ok()
                        .and_then(|(_, info)| info.byte_size)
                        != Some(0)
                })
                .collect::<Vec<_>>();
            let ([member], true) = (sized.as_slice(), bases.is_empty()) else {
                return Ok(node);
            };

            let Some(name) = member.name.as_deref() else {
                return Ok(node);
            };

            node = self.member(node, &Field::Named(name.to_owned()), span, false, span)?;
        }

        Err(Self::error(
            span,
            ErrorKind::Limit,
            format!("`inner` stepped through {MAX_INNER_STEPS} wrappers"),
        ))
    }

    fn dotted(&self, id: NodeId) -> Option<Path> {
        match self.tree().kind(id) {
            NodeKind::Name(path) => Some(path.clone()),
            NodeKind::Member {
                base,
                field: Field::Named(name),
                field_span,
                arrow: false,
            } => {
                let mut path = self.dotted(*base)?;
                path.segments.push(super::syntax::ast::Segment {
                    separator: Separator::Dot,
                    name: name.clone(),
                    span: *field_span,
                });
                Some(path)
            }
            _ => None,
        }
    }

    fn prefix_text(path: &Path, count: usize) -> String {
        let mut text = String::new();
        for (index, segment) in path.segments.iter().take(count).enumerate() {
            if index > 0 {
                text.push_str(match segment.separator {
                    Separator::Colons => "::",
                    Separator::Dot => ".",
                });
            }

            text.push_str(&segment.name);
        }

        text
    }

    fn splits(path: &Path) -> impl Iterator<Item = usize> + '_ {
        (1..=path.segments.len()).rev().filter(|&count| {
            path.segments
                .get(count)
                .is_none_or(|next| next.separator == Separator::Dot)
        })
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "`splits` yields counts from one to the number of segments"
    )]
    fn prefix_span(path: &Path, count: usize) -> Span {
        debug_assert!(
            (1..=path.segments.len()).contains(&count),
            "a prefix of {count} segments of a path of {}",
            path.segments.len(),
        );
        path.segments[0].span.to(path.segments[count - 1].span)
    }

    fn names_value(scope: &S, path: &Path) -> Result<bool, ExpressionError> {
        for count in Self::splits(path) {
            let span = Self::prefix_span(path, count);
            match scope
                .lookup(&Self::prefix_text(path, count), path.global)
                .map_err(|refusal| Self::refused(span, refusal))?
            {
                Lookup::NotFound => {}
                _ => return Ok(true),
            }
        }

        Ok(false)
    }

    fn name(&mut self, path: &Path, span: Span) -> BindResult<S> {
        for count in Self::splits(path) {
            let name = Self::prefix_text(path, count);
            let name_span = Self::prefix_span(path, count);
            let found = self
                .scope
                .lookup(&name, path.global)
                .map_err(|refusal| Self::refused(name_span, refusal))?;
            let mut node = match found {
                Lookup::NotFound => continue,
                Lookup::Ambiguous(candidates) => {
                    return Err(Self::ambiguous(name_span, &name, &candidates));
                }
                Lookup::Enumerator { value, ty } => {
                    if count < path.segments.len() {
                        return Err(Self::error(
                            span,
                            ErrorKind::Type,
                            format!("the enumerator `{name}` has no members"),
                        ));
                    }

                    return self.enumerator(value, ty, span);
                }
                Lookup::Constant(value) => {
                    if count < path.segments.len() {
                        return Err(Self::error(
                            span,
                            ErrorKind::Type,
                            format!("the constant `{name}` has no members"),
                        ));
                    }

                    return self.node(
                        Op::Constant(Constant::Integer(Integer::Exact(value))),
                        Ty::Exact,
                        span,
                    );
                }
                Lookup::Bound { object, ty } => self.node(Op::Bound(object), ty, name_span)?,
                Lookup::Object { object, ty } => self.object(&name, object, ty, name_span)?,
                Lookup::Dynamic(object) => self.node(Op::Object(object), Ty::Dynamic, name_span)?,
            };

            for segment in path.segments.iter().skip(count) {
                let member_span = name_span.to(segment.span);
                node = self.member(
                    node,
                    &Field::Named(segment.name.clone()),
                    segment.span,
                    false,
                    member_span,
                )?;
            }

            return Ok(node);
        }

        let name = Self::prefix_text(path, path.segments.len());
        Err(Self::error(
            span,
            ErrorKind::UnknownName,
            format!("no variable is named `{name}` here"),
        ))
    }

    fn object(
        &mut self,
        name: &str,
        object: S::Object,
        ty: Result<TypeReference, Arc<str>>,
        span: Span,
    ) -> BindResult<S> {
        let ty = ty.map_err(|reason| {
            Self::error(
                span,
                ErrorKind::Unsupported,
                format!("`{name}` has a malformed type: {reason}"),
            )
        })?;
        self.node(Op::Object(object), Ty::Program(ty), span)
    }

    fn enumerator(&mut self, value: Exact, ty: TypeReference, span: Span) -> BindResult<S> {
        let ty = Ty::Program(ty);
        let integer = match self.category(&ty) {
            Category::Integer { int: Some(int), .. } => Integer::Typed(Bits::truncate(int, value)),
            _ => Integer::Exact(value),
        };

        self.node(Op::Constant(Constant::Integer(integer)), ty, span)
    }

    fn integer(
        &mut self,
        value: u128,
        suffix: Option<Suffix>,
        negated: bool,
        span: Span,
    ) -> BindResult<S> {
        let exact = Exact::from(value);
        let exact = if negated {
            exact
                .neg()
                .map_err(|error| Self::error(span, ErrorKind::Arithmetic, error.to_string()))?
        } else {
            exact
        };

        let int = match suffix {
            Some(Suffix::BigInt) => {
                return self.node(Op::Constant(Constant::BigInt(exact)), Ty::Dynamic, span);
            }
            None => {
                return self.node(
                    Op::Constant(Constant::Integer(Integer::Exact(exact))),
                    Ty::Exact,
                    span,
                );
            }
            Some(Suffix::Int { width, signed }) => IntType::new(width, signed),
            Some(Suffix::Size { signed }) => {
                IntType::new(self.scope.pointer_size().saturating_mul(8), signed)
            }
            Some(Suffix::F32 | Suffix::F64) => None,
        };

        let int =
            int.ok_or_else(|| Self::error(span, ErrorKind::Syntax, "the suffix names no type"))?;
        let bits = Bits::exactly(int, exact).map_err(|_| {
            Self::error(
                span,
                ErrorKind::Arithmetic,
                format!(
                    "{exact} does not fit {}",
                    type_name(self.scope, &Ty::Int(int))
                ),
            )
        })?;
        self.node(
            Op::Constant(Constant::Integer(Integer::Typed(bits))),
            Ty::Int(int),
            span,
        )
    }

    fn resolve_type(scope: &S, name: &TypeName) -> Result<Ty, ExpressionError> {
        let span = name.span;
        let query = match &name.base {
            TypeBase::Named(path) => {
                if let [segment] = path.segments.as_slice()
                    && !path.global
                    && let Some(ty) = builtin(&segment.name, scope.pointer_size())
                {
                    return Ok(Self::pointers(ty, name.pointers));
                }

                TypeQuery {
                    name: Self::prefix_text(path, path.segments.len()),
                    tag: None,
                }
            }
            TypeBase::CWords(words) => TypeQuery {
                name: c_type_key(words).ok_or_else(|| {
                    Self::error(span, ErrorKind::UnknownName, "the words spell no C type")
                })?,
                tag: None,
            },
            TypeBase::Tagged(tag, path) => TypeQuery {
                name: Self::prefix_text(path, path.segments.len()),
                tag: Some(*tag),
            },
        };

        match scope.lookup_type(&query) {
            TypeLookup::Found(ty) => Ok(Self::pointers(Ty::Program(ty), name.pointers)),
            TypeLookup::Ambiguous(candidates) => Err(Self::error(
                span,
                ErrorKind::AmbiguousName,
                format!(
                    "several types are named `{}`: {}",
                    query.name,
                    candidates.join(", ")
                ),
            )),
            TypeLookup::NotFound => match &name.base {
                TypeBase::CWords(_)
                    if let Some(c) = CBaseType::from_name(&query.name)
                        && scope.c_base_type(c).is_some() =>
                {
                    Ok(Self::pointers(Ty::C(c), name.pointers))
                }
                _ => Err(Self::error(
                    span,
                    ErrorKind::UnknownName,
                    format!("no type is named `{}`", query.name),
                )),
            },
        }
    }

    fn pointers(mut ty: Ty, count: u8) -> Ty {
        for _ in 0..count {
            ty = Ty::Pointer(Arc::new(ty));
        }

        ty
    }

    fn size_constant(&mut self, ty: &Ty, span: Span) -> BindResult<S> {
        let size = size_of(self.scope, ty).ok_or_else(|| {
            Self::error(
                span,
                ErrorKind::Type,
                format!("`{}` has no size", type_name(self.scope, ty)),
            )
        })?;
        self.node(
            Op::Constant(Constant::Integer(Integer::Exact(Exact::from(u128::from(
                size,
            ))))),
            Ty::Exact,
            span,
        )
    }

    fn offset_constant(&mut self, ty: &Ty, member: &str, span: Span) -> BindResult<S> {
        let name = type_name(self.scope, ty);
        let Ty::Program(reference) = ty else {
            return Err(Self::error(
                span,
                ErrorKind::Type,
                format!("`{name}` has no members"),
            ));
        };

        let info = representation(self.scope, *reference)
            .map_err(|reason| Self::error(span, ErrorKind::Type, reason.to_string()))?
            .1;
        let TypeKind::Record { members, .. } = &info.kind else {
            return Err(Self::error(
                span,
                ErrorKind::Type,
                format!("`{name}` has no members"),
            ));
        };

        let found = members
            .iter()
            .find(|candidate| candidate.name.as_deref() == Some(member))
            .ok_or_else(|| {
                Self::error(
                    span,
                    ErrorKind::Type,
                    format!("`{name}` has no member `{member}` of its own"),
                )
            })?;
        let RecordMemberLayout::ByteOffset(offset) = found.layout else {
            return Err(Self::error(
                span,
                ErrorKind::Type,
                format!("`{member}` of `{name}` is not at a whole byte"),
            ));
        };

        self.node(
            Op::Constant(Constant::Integer(Integer::Exact(Exact::from(u128::from(
                offset,
            ))))),
            Ty::Exact,
            span,
        )
    }

    fn container_of(
        &mut self,
        pointer: Bound<S>,
        target: Ty,
        member: &str,
        span: Span,
    ) -> BindResult<S> {
        let pointer = self.value(pointer)?;
        let category = self.category(&pointer.ty);
        let Category::Pointer(target_of) = &category else {
            return Err(self.type_error(&pointer, &category, "is not a pointer"));
        };

        let offset = self.offset_constant(&target, member, span)?;
        let member_type = match &target {
            Ty::Program(reference) => {
                representation(self.scope, *reference)
                    .ok()
                    .and_then(|(_, info)| match &info.kind {
                        TypeKind::Record { members, .. } => members
                            .iter()
                            .find(|candidate| candidate.name.as_deref() == Some(member))
                            .map(|candidate| candidate.type_ref),
                        _ => None,
                    })
            }
            _ => None,
        };

        let canonical = |ty: TypeReference| representation(self.scope, ty).ok().map(|(ty, _)| ty);
        let points_to_member = match (target_of, member_type) {
            (None | Some(Ty::Void), _) => true,
            (Some(Ty::Program(points_to)), Some(member_type)) => canonical(*points_to)
                .zip(canonical(member_type))
                .is_some_and(|(left, right)| self.scope.same_type(left, right)),
            _ => false,
        };

        if !points_to_member {
            return Err(Self::error(
                pointer.span,
                ErrorKind::Type,
                format!(
                    "points to `{}`, not to the type of `{member}`",
                    target_of
                        .as_ref()
                        .map_or_else(|| "void".to_owned(), |ty| type_name(self.scope, ty))
                ),
            ));
        }

        let ty = pointer.ty.clone();
        let moved = self.node(
            Op::Offset {
                pointer: Box::new(pointer),
                count: Box::new(offset),
                scale: 1,
                backward: true,
            },
            ty,
            span,
        )?;
        self.convert(moved, Ty::Pointer(Arc::new(target)), span)
    }

    fn settle(&mut self, node: Bound<S>) -> BindResult<S> {
        if matches!(self.category(&node.ty), Category::Reference) {
            return self.deref_place(node);
        }

        Ok(node)
    }

    fn deref_place(&mut self, node: Bound<S>) -> BindResult<S> {
        let span = node.span;
        let Ty::Program(from) = node.ty else {
            return Err(Self::broken(
                span,
                "only program types are stored in places",
            ));
        };

        let planned = self
            .scope
            .plan(from, StepKind::Deref)
            .map_err(|refusal| Self::refused(span, refusal))?;
        let ty = planned.result.map_or_else(
            || {
                Err(Self::error(
                    span,
                    ErrorKind::Type,
                    format!("`{}` points at nothing usable", self.quote(span)),
                ))
            },
            |ty| Ok(Ty::Program(ty)),
        )?;
        self.node(
            Op::Step {
                base: Box::new(node),
                step: planned.step,
                indices: Vec::new(),
                follows: true,
            },
            ty,
            span,
        )
    }

    fn deref_value(&mut self, pointer: Bound<S>, target: &Ty, span: Span) -> BindResult<S> {
        match target {
            Ty::Program(reference) => self.node(
                Op::At {
                    address: Box::new(pointer),
                    pointee: *reference,
                },
                target.clone(),
                span,
            ),
            Ty::Void => Err(Self::error(
                pointer.span,
                ErrorKind::Type,
                format!("`{}` points at void", self.quote(pointer.span)),
            )
            .with_hint("cast it to a pointer to the type it points at")),
            other => self.node(
                Op::Raw {
                    address: Box::new(pointer),
                },
                other.clone(),
                span,
            ),
        }
    }

    fn interpreted(&mut self, ty: &str, operand: Bound<S>, span: Span) -> BindResult<S> {
        let operand = self.settle(operand)?;
        if matches!(operand.ty, Ty::Dynamic) {
            let mut operand = operand;
            operand.span = span;
            return Ok(operand);
        }

        let operand = self.operand(operand)?;
        let address = match self.category(&operand.ty) {
            Category::Pointer(_) => operand,
            Category::Integer { .. } => self.node(
                Op::Convert {
                    operand: Box::new(operand),
                    conversion: Conversion::IntegerToPointer,
                },
                Ty::Pointer(Arc::new(Ty::Void)),
                span,
            )?,
            _ => {
                return Err(Self::error(
                    operand.span,
                    ErrorKind::Type,
                    format!(
                        "a cast to `{ty}` takes an address, not a `{}`",
                        type_name(self.scope, &operand.ty)
                    ),
                ));
            }
        };

        self.node(
            Op::Interpreted {
                ty: ty.into(),
                address: Box::new(address),
            },
            Ty::Dynamic,
            span,
        )
    }

    fn deref(&mut self, node: Bound<S>, span: Span) -> BindResult<S> {
        let node = self.settle(node)?;
        match self.category(&node.ty) {
            Category::Pointer(Some(_)) if node.is_place() && matches!(node.ty, Ty::Program(_)) => {
                let mut stepped = self.deref_place(node)?;
                stepped.span = span;
                Ok(stepped)
            }
            Category::Pointer(Some(pointee)) => {
                let value = self.value(node)?;
                self.deref_value(value, &pointee, span)
            }
            Category::Pointer(None) => Err(Self::error(
                node.span,
                ErrorKind::Type,
                format!("`{}` points at void", self.quote(node.span)),
            )
            .with_hint("cast it to a pointer to the type it points at")),
            Category::Array { .. } => {
                let pointer = self.operand(node)?;
                let Ty::Pointer(element) = pointer.ty.clone() else {
                    return Err(Self::broken(span, "an array decays to a pointer"));
                };

                self.deref_value(pointer, &element, span)
            }

            category => match &node.ty {
                Ty::Program(from)
                    if node.is_place() && !matches!(category, Category::Opaque(_)) =>
                {
                    match self.scope.plan(*from, StepKind::Deref) {
                        Ok(super::target::Planned {
                            step,
                            result: Some(ty),
                            ..
                        }) => self.node(
                            Op::Step {
                                base: Box::new(node),
                                step,
                                indices: Vec::new(),
                                follows: true,
                            },
                            Ty::Program(ty),
                            span,
                        ),
                        _ => Err(self.type_error(&node, &category, "is not a pointer")),
                    }
                }
                _ => Err(self.type_error(&node, &category, "is not a pointer")),
            },
        }
    }

    fn type_error(&self, node: &Bound<S>, category: &Category, what: &str) -> ExpressionError {
        if let Category::Opaque(reason) = category {
            return self.unsupported(node.span, reason);
        }

        Self::error(
            node.span,
            ErrorKind::Type,
            format!(
                "`{}` {what}; its type is `{}`",
                self.quote(node.span),
                type_name(self.scope, &node.ty)
            ),
        )
    }

    fn value(&mut self, node: Bound<S>) -> BindResult<S> {
        let node = self.settle(node)?;
        if !node.is_place() {
            return Ok(node);
        }

        match self.category(&node.ty) {
            Category::Integer { .. }
            | Category::Float(_)
            | Category::Bool
            | Category::Pointer(_) => {
                let (ty, span) = (node.ty.clone(), node.span);
                self.node(Op::Load(Box::new(node)), ty, span)
            }
            Category::Opaque(reason) => Err(self.unsupported(node.span, &reason)),
            _ => Ok(node),
        }
    }

    fn operand(&mut self, node: Bound<S>) -> BindResult<S> {
        let node = self.settle(node)?;
        if let Category::Array { element, .. } = self.category(&node.ty)
            && node.is_place()
        {
            let span = node.span;
            return self.node(
                Op::Decay(Box::new(node)),
                Ty::Pointer(Arc::new(Ty::Program(element))),
                span,
            );
        }

        self.value(node)
    }

    fn integer_value(&mut self, node: Bound<S>) -> BindResult<S> {
        let node = self.value(node)?;
        match self.category(&node.ty) {
            Category::Integer { .. } => Ok(node),
            category => Err(self.type_error(&node, &category, "is not an integer")),
        }
    }

    fn truth(&mut self, node: Bound<S>) -> BindResult<S> {
        let node = self.operand(node)?;
        match self.category(&node.ty) {
            Category::Bool => Ok(node),
            category @ (Category::Integer { .. }
            | Category::Float(_)
            | Category::Pointer(_)
            | Category::Null
            | Category::Dynamic) => {
                let node = if matches!(category, Category::Dynamic) {
                    self.dynamic_value(node)?
                } else {
                    node
                };

                let span = node.span;
                self.node(
                    Op::Convert {
                        operand: Box::new(node),
                        conversion: Conversion::Truth,
                    },
                    Ty::Bool,
                    span,
                )
            }
            category => Err(self.type_error(&node, &category, "has no truth value")),
        }
    }
}

fn call_value(name: &str) -> bool {
    matches!(
        name,
        "arg0" | "arg1" | "arg2" | "arg3" | "arg4" | "arg5" | "ret" | "path"
    )
}
