//! Compiles a matched [`View`] against a concrete type into a [`BoundView`].
//!
//! Binding runs once per type and returns a [`Rejection`] on missing fields or
//! type mismatches so `view::choose_among` can fall through to another candidate
//! (for example, views targeting different standard-library versions).

mod shape;

use std::sync::Arc;

use shape::{
    bind_category, bind_check, bind_integer, bind_part, bind_pieces, bind_shape, bind_text_source,
    conjuncts, resolve_type,
};

use microscope_expr::eval::bind::{Mode, bind_value};
use microscope_expr::eval::error::ErrorKind;
use microscope_expr::eval::ir::Program;
use microscope_expr::eval::number::Exact;
use microscope_expr::eval::syntax::Expression;
use microscope_expr::eval::target::{
    Lookup, Planned, Refusal, Register, Scope, StepKind, TypeLookup, TypeQuery,
};

use microscope_core::{BaseTypeEncoding, TypeInfo, TypeKind, TypeReference};
use microscope_expr::eval::types::{Category, Ty, TypeSource, category, representation};

use super::pattern::{Captured, Captures};
use super::syntax::{Expr, Format, InputValue, Pattern, Statement, TypeExpr, View, Visualize};

#[derive(Debug, Clone)]
pub enum ViewObject<St> {
    This,

    Member(St),

    Let(usize),

    Variable(usize),

    Global(St),
}

pub type ViewProgram<St> = Program<ViewObject<St>, St>;

#[derive(Debug, Clone)]
pub struct BoundCheck<St> {
    pub text: String,
    pub program: ViewProgram<St>,
    pub sides: Option<[(String, ViewProgram<St>); 2]>,
}

#[derive(Debug, Clone)]
pub struct BoundField<St> {
    pub name: Arc<str>,
    pub program: ViewProgram<St>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundFormat {
    Hex,
    Char,
    Bytes,
    Utf8,
    Utf16,
    Flags(TypeReference),
    Enum(TypeReference),
    Duration(super::syntax::TimeUnit),
    Time(super::syntax::TimeUnit),
}

#[derive(Debug, Clone)]
pub enum BoundPiece<St> {
    Literal(String),

    Hole {
        program: ViewProgram<St>,
        format: Option<BoundFormat>,
    },
}

#[derive(Debug, Clone)]
pub enum TextSource<St> {
    Pointer {
        program: ViewProgram<St>,
        width: usize,
    },

    Elements {
        program: ViewProgram<St>,
        first: St,
        width: usize,
    },
}

impl<St> TextSource<St> {
    pub const fn width(&self) -> usize {
        match self {
            Self::Pointer { width, .. } | Self::Elements { width, .. } => *width,
        }
    }
}

#[derive(Debug, Clone)]
pub enum BoundGenerator<St> {
    Range(ViewProgram<St>),
    List {
        head: ViewProgram<St>,
        next: ViewProgram<St>,
    },
    Inorder {
        root: ViewProgram<St>,
        left: ViewProgram<St>,
        right: ViewProgram<St>,
    },

    Kernel {
        kernel: Arc<super::kernel::Kernel>,
        arguments: Vec<ViewProgram<St>>,
        words: usize,
    },
}

#[derive(Debug, Clone)]
pub enum BoundItem<St> {
    Filter(ViewProgram<St>),

    Let(ViewProgram<St>),
}

#[derive(Debug, Clone)]
pub struct BoundClause<St> {
    pub generator: BoundGenerator<St>,
    pub items: Vec<BoundItem<St>>,
}

impl<St> BoundClause<St> {
    pub fn width(&self) -> usize {
        let variables = match &self.generator {
            BoundGenerator::Kernel { words, .. } => *words,
            _ => 1,
        };

        variables
            + self
                .items
                .iter()
                .filter(|item| matches!(item, BoundItem::Let(_)))
                .count()
    }
}

#[derive(Debug, Clone)]
pub struct BoundScan<St> {
    pub count: Option<ViewProgram<St>>,
    pub clauses: Vec<BoundClause<St>>,
}

impl<St> BoundScan<St> {
    /// True when a single unfiltered `range(N)` clause drives the scan, allowing `O(1)` seeks.
    pub fn random_access(&self) -> bool {
        matches!(
            self.clauses.as_slice(),
            [BoundClause {
                generator: BoundGenerator::Range(_),
                items,
            }] if items.iter().all(|item| matches!(item, BoundItem::Let(_)))
        )
    }
}

#[derive(Debug, Clone)]
pub enum BoundShape<St> {
    Text {
        source: TextSource<St>,
        length: Option<ViewProgram<St>>,
    },
    Value(ViewProgram<St>),
    Empty(Vec<BoundPiece<St>>),
    Sequence {
        scan: BoundScan<St>,
        element: ViewProgram<St>,
    },
    Map {
        scan: BoundScan<St>,
        key: ViewProgram<St>,
        value: ViewProgram<St>,
    },
    If {
        condition: ViewProgram<St>,
        then: Box<Self>,
        otherwise: Box<Self>,
    },

    Record {
        members: Vec<BoundField<St>>,
        tuple: bool,
    },

    Stored,

    Dynamic {
        pointer: ViewProgram<St>,
        ty: BoundDynamic<St>,
    },

    Unmatched {
        text: String,
        program: ViewProgram<St>,
    },
}

#[derive(Debug, Clone)]
pub enum BoundDynamic<St> {
    Fixed(TypeReference),

    Argument {
        types: Arc<[Option<TypeReference>]>,
        index: ViewProgram<St>,
    },

    Function {
        code: ViewProgram<St>,
        name: Arc<str>,

        argument: bool,
        pattern: Arc<Pattern>,
        known: Captures,
        candidates: Arc<[TypeReference]>,
    },
}

impl<St> BoundShape<St> {
    fn any_branch(&self, test: fn(&Self) -> bool) -> bool {
        match self {
            Self::If {
                then, otherwise, ..
            } => then.any_branch(test) || otherwise.any_branch(test),
            shape => test(shape),
        }
    }

    pub fn has_text(&self) -> bool {
        self.any_branch(|shape| matches!(shape, Self::Text { .. }))
    }

    pub fn has_elements(&self) -> bool {
        self.any_branch(|shape| matches!(shape, Self::Sequence { .. } | Self::Map { .. }))
    }
}

#[derive(Debug, Clone)]
pub struct BoundVisualizer<St> {
    pub name: Arc<str>,
    pub line: u32,
    pub bound: Result<BoundDrawing<St>, Rejection>,
}

#[derive(Debug, Clone)]
pub struct BoundDrawing<St> {
    pub renderer: Arc<microscope_core::Renderer>,
    pub inputs: Vec<BoundInput<St>>,
}

#[derive(Debug, Clone)]
pub struct BoundInput<St> {
    pub name: Arc<str>,
    pub value: BoundInputValue<St>,

    pub path: Option<Arc<str>>,
}

#[derive(Debug, Clone)]
pub enum BoundInputValue<St> {
    Value(ViewProgram<St>),

    Bytes {
        pointer: ViewProgram<St>,
        length: ViewProgram<St>,
    },

    Text(Arc<str>),
}

#[derive(Debug, Clone)]
pub struct BoundView<St> {
    pub view: Arc<View>,

    pub lets: Vec<ViewProgram<St>>,
    pub checks: Vec<BoundCheck<St>>,
    pub fields: Vec<BoundField<St>>,
    pub summary: Option<Vec<BoundPiece<St>>>,
    pub shape: BoundShape<St>,

    pub hidden: Vec<(Arc<str>, u32)>,

    pub formats: Vec<(Arc<str>, BoundFormat, u32)>,

    pub self_text: Option<TextSource<St>>,

    pub extensions: Vec<Arc<Self>>,

    pub visualizers: Vec<BoundVisualizer<St>>,
}

impl<St> BoundView<St> {
    pub fn named_programs(&self) -> Vec<(Arc<str>, &ViewProgram<St>)> {
        fn record_members<'b, St>(
            shape: &'b BoundShape<St>,
            out: &mut Vec<(Arc<str>, &'b ViewProgram<St>)>,
        ) {
            match shape {
                BoundShape::Record { members, .. } => out.extend(
                    members
                        .iter()
                        .map(|member| (Arc::clone(&member.name), &member.program)),
                ),
                BoundShape::If {
                    then, otherwise, ..
                } => {
                    record_members(then, out);
                    record_members(otherwise, out);
                }
                _ => {}
            }
        }

        let mut named = Vec::new();
        record_members(&self.shape, &mut named);
        named.extend(
            self.fields
                .iter()
                .map(|field| (Arc::clone(&field.name), &field.program)),
        );
        named
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rejection {
    pub line: u32,

    pub part: String,
    pub reason: String,
}

impl std::fmt::Display for Rejection {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "line {}: `{}`: {}",
            self.line, self.part, self.reason
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfType {
    Program(TypeReference),

    Dynamic,
}

impl SelfType {
    #[must_use]
    pub const fn program(self) -> Option<TypeReference> {
        match self {
            Self::Program(reference) => Some(reference),
            Self::Dynamic => None,
        }
    }

    const fn ty(self) -> Ty {
        match self {
            Self::Program(reference) => Ty::Program(reference),
            Self::Dynamic => Ty::Dynamic,
        }
    }
}

pub struct ViewScope<'a, S: Scope> {
    base: &'a S,
    self_type: SelfType,
    captures: &'a Captures,

    set: &'a super::ViewSet,
    types: Vec<(String, TypeReference)>,
    lets: Vec<(String, Ty, bool)>,

    variables: Vec<(String, Ty, bool)>,
}

impl<'a, S: Scope> ViewScope<'a, S> {
    pub const fn new(
        base: &'a S,
        self_type: SelfType,
        captures: &'a Captures,
        set: &'a super::ViewSet,
    ) -> Self {
        Self {
            base,
            self_type,
            captures,
            set,
            types: Vec::new(),
            lets: Vec::new(),
            variables: Vec::new(),
        }
    }

    fn self_name(&self) -> String {
        self.self_type
            .program()
            .and_then(|reference| self.base.type_info(reference))
            .map_or_else(|| "self".to_owned(), |info| info.name.to_string())
    }
}

impl<S: Scope> TypeSource for ViewScope<'_, S> {
    fn type_info(&self, ty: TypeReference) -> Option<&TypeInfo> {
        self.base.type_info(ty)
    }

    fn pointer_size(&self) -> u8 {
        self.base.pointer_size()
    }

    fn byte_order(&self) -> microscope_core::ByteOrder {
        self.base.byte_order()
    }

    fn target(&self) -> microscope_core::TargetDescription {
        self.base.target()
    }

    fn c_base_type(&self, ty: microscope_core::CBaseType) -> Option<microscope_core::BaseType> {
        self.base.c_base_type(ty)
    }

    fn same_type(&self, left: TypeReference, right: TypeReference) -> bool {
        self.base.same_type(left, right)
    }
}

impl<S: Scope> Scope for ViewScope<'_, S> {
    type Object = ViewObject<S::Step>;
    type Step = S::Step;

    fn lookup(&self, name: &str, outermost: bool) -> Result<Lookup<Self::Object>, Refusal> {
        if outermost {
            return Ok(Lookup::NotFound);
        }

        let named = |names: &[(String, Ty, bool)], object: fn(usize) -> Self::Object| {
            let (index, (_, ty, place)) = names
                .iter()
                .enumerate()
                .rev()
                .find(|(_, (named, ..))| named == name)?;
            Some(match (place, ty) {
                (true, Ty::Program(reference)) => Lookup::Object {
                    object: object(index),
                    ty: Ok(*reference),
                },
                _ => Lookup::Bound {
                    object: object(index),
                    ty: ty.clone(),
                },
            })
        };

        if let Some(found) = named(&self.variables, ViewObject::Variable)
            .or_else(|| named(&self.lets, ViewObject::Let))
        {
            return Ok(found);
        }

        match self.captures.iter().find(|(captured, _)| captured == name) {
            Some((_, Captured::Value(value))) => {
                return Ok(Lookup::Constant(Exact::from(*value)));
            }
            Some((_, Captured::Type(_))) => return Ok(Lookup::NotFound),
            None => {}
        }

        let self_type = match self.self_type {
            SelfType::Program(reference) => reference,
            SelfType::Dynamic if name == "self" => return Ok(Lookup::Dynamic(ViewObject::This)),
            SelfType::Dynamic => return Ok(Lookup::NotFound),
        };

        if name == "self" {
            return Ok(Lookup::Object {
                object: ViewObject::This,
                ty: Ok(self_type),
            });
        }

        match self.base.plan(self_type, StepKind::Member(name)) {
            Ok(Planned { step, result, .. }) => Ok(Lookup::Object {
                object: ViewObject::Member(step),
                ty: result.ok_or_else(|| {
                    Arc::from(format!(
                        "the member `{name}` has a type the debugger cannot compute with"
                    ))
                }),
            }),
            Err(refusal) if refusal.kind == ErrorKind::Type => Ok(Lookup::NotFound),
            Err(refusal) => Err(refusal),
        }
    }

    fn lookup_type(&self, query: &TypeQuery) -> TypeLookup {
        if query.tag.is_none() {
            if let Some((_, reference)) = self
                .types
                .iter()
                .rev()
                .find(|(name, _)| *name == query.name)
            {
                return TypeLookup::Found(*reference);
            }

            if let Some((_, Captured::Type(reference))) = self
                .captures
                .iter()
                .find(|(captured, _)| *captured == query.name)
            {
                return TypeLookup::Found(*reference);
            }
        }

        self.base.lookup_type(query)
    }

    fn plan(
        &self,
        from: TypeReference,
        step: StepKind<'_>,
    ) -> Result<Planned<Self::Step>, Refusal> {
        self.base.plan(from, step)
    }

    fn register(&self, _name: &str) -> Option<Register> {
        None
    }

    fn plan_dynamic(&self, step: StepKind<'_>) -> Result<Self::Step, Refusal> {
        self.base.plan_dynamic(step)
    }

    fn types_with_base(&self, base: &str) -> Vec<TypeReference> {
        self.base.types_with_base(base)
    }

    fn stands_for_container(&self, ty: TypeReference) -> bool {
        self.base.stands_for_container(ty)
    }

    fn global(&self, name: &str) -> Result<Lookup<Self::Object>, Refusal> {
        Ok(match self.base.global_step(name)? {
            Some((step, ty)) => Lookup::Object {
                object: ViewObject::Global(step),
                ty: Ok(ty),
            },
            None => Lookup::NotFound,
        })
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "each statement binds in its own arm, in the order the view writes them"
)]
pub fn bind<S: Scope>(
    view: &Arc<View>,
    set: &super::ViewSet,
    self_type: SelfType,
    captures: &Captures,
    base: &S,
) -> Result<BoundView<S::Step>, Rejection> {
    let mut scope = ViewScope::new(base, self_type, captures, set);
    let mut lets = Vec::new();

    for statement in &view.statements {
        match statement {
            Statement::Let {
                name,
                alternatives,
                line,
            } => {
                let program = first_alternative(alternatives, |alternative| {
                    bind_value(&alternative.expression, &scope)
                        .map_err(|error| explain(&scope, alternative, &error))
                })
                .map_err(|reason| Rejection {
                    line: *line,
                    part: format!("let {name}"),
                    reason,
                })?;
                let ty = program.result().clone();
                let place = program.is_place() && matches!(ty, Ty::Program(_));
                scope.lets.push((name.clone(), ty, place));
                lets.push(program);
            }

            Statement::Type {
                name,
                alternatives,
                line,
            } => {
                let reference = first_alternative(alternatives, |alternative| {
                    resolve_type(alternative, &scope)
                })
                .map_err(|reason| Rejection {
                    line: *line,
                    part: format!("type {name}"),
                    reason,
                })?;
                scope.types.push((name.clone(), reference));
            }
            _ => {}
        }
    }

    let mut checks = Vec::new();
    let mut fields = Vec::new();
    let mut summary = None;
    let mut shape = None;
    let mut hidden = Vec::new();
    let mut formats = Vec::new();
    let mut visualizers = Vec::new();

    for statement in &view.statements {
        match statement {
            Statement::Check(expr) => {
                for conjunct in conjuncts(expr) {
                    checks.push(bind_check(&conjunct, &scope)?);
                }
            }
            Statement::Field { name, value } => fields.push(BoundField {
                name: name.as_str().into(),
                program: bind_part(value, &scope, Mode::Read)?,
            }),
            Statement::Summary(pieces) => summary = Some(bind_pieces(pieces, &scope)?),
            Statement::Show(shown) => shape = Some(bind_shape(shown, &mut scope)?),
            Statement::Hide { names, line } => {
                hidden.extend(
                    names
                        .iter()
                        .map(|name| (Arc::<str>::from(name.as_str()), *line)),
                );
            }

            Statement::Format {
                names,
                format,
                line,
            } => {
                let format = bind_format(format, *line, &scope)?;
                formats.extend(
                    names
                        .iter()
                        .map(|name| (Arc::<str>::from(name.as_str()), format, *line)),
                );
            }
            Statement::Visualize(visualize) => {
                visualizers.push(bind_visualizer(visualize, set, &scope));
            }
            Statement::Let { .. } | Statement::Type { .. } => {}
        }
    }

    let shape = match shape {
        Some(shape) => shape,
        None if view.extend => BoundShape::Record {
            members: Vec::new(),
            tuple: false,
        },
        None => members(&mut scope, view.line)?,
    };

    let self_text = match formats
        .iter()
        .rev()
        .find(|(name, ..)| name.as_ref() == "self")
    {
        Some((_, BoundFormat::Utf8, line))
            if suits(BoundFormat::Utf8, &scope.self_type.ty(), &scope).is_ok() =>
        {
            Some(bind_text_source(&synthetic("self", *line)?, &scope)?)
        }
        _ => None,
    };

    let bound = BoundView {
        view: Arc::clone(view),
        lets,
        checks,
        fields,
        summary,
        shape,
        hidden,
        formats,
        self_text,
        extensions: Vec::new(),
        visualizers,
    };

    if !view.extend {
        let self_ty = presented(&bound.shape, scope.self_type);
        check_against(&bound, &bound.named_programs(), &self_ty, &scope)?;
    }

    Ok(bound)
}

fn bind_visualizer<S: Scope>(
    visualize: &Visualize,
    set: &super::ViewSet,
    scope: &ViewScope<'_, S>,
) -> BoundVisualizer<S::Step> {
    let bound = (|| {
        let renderer = set
            .renderer(&visualize.name)
            .cloned()
            .or_else(|| {
                super::ViewSet::built_in()
                    .renderer(&visualize.name)
                    .cloned()
            })
            .ok_or_else(|| Rejection {
                line: visualize.line,
                part: format!("visualize \"{}\"", visualize.name),
                reason: "no renderer has that name".to_owned(),
            })?;
        let mut inputs = Vec::new();

        for input in &visualize.inputs {
            let mut path = None;
            let value = match &input.value {
                InputValue::Value(alternatives) => {
                    let (program, part) = first_alternative(alternatives, |alternative| {
                        bind_part(alternative, scope, Mode::Read)
                            .map(|program| {
                                let part = input_path(alternative, &program);
                                (program, part)
                            })
                            .map_err(|rejection| rejection.reason)
                    })
                    .map_err(|reason| Rejection {
                        line: input.line,
                        part: input.name.clone(),
                        reason,
                    })?;
                    path = part;
                    BoundInputValue::Value(program)
                }
                InputValue::Bytes { pointer, length } => BoundInputValue::Bytes {
                    pointer: bind_category(
                        pointer,
                        scope,
                        |category| {
                            matches!(category, Category::Pointer(_) | Category::Integer { .. })
                        },
                        "`bytes` reads at a pointer or an address",
                    )?,
                    length: bind_integer(length, scope)?,
                },
                InputValue::Text(text) => BoundInputValue::Text(text.as_str().into()),
            };

            inputs.push(BoundInput {
                name: input.name.as_str().into(),
                value,
                path,
            });
        }

        Ok(BoundDrawing { renderer, inputs })
    })();
    BoundVisualizer {
        name: visualize.name.as_str().into(),
        line: visualize.line,
        bound,
    }
}

fn input_path<St>(expr: &Expr, program: &ViewProgram<St>) -> Option<Arc<str>> {
    if !matches!(
        program.root_object(),
        Some(ViewObject::This | ViewObject::Member(_))
    ) {
        return None;
    }

    let text = match program.range_base_span() {
        Some(span) => expr.text().get(span.start as usize..span.end as usize)?,
        None => expr.text(),
    };
    let path = match text.strip_prefix("self") {
        Some(rest) if rest.is_empty() || rest.starts_with('[') => rest,
        Some(rest) if rest.starts_with('.') => &rest[1..],
        _ => text,
    };

    is_part_path(path).then(|| path.into())
}

fn is_part_path(path: &str) -> bool {
    let mut rest = path;
    let mut first = true;
    while !rest.is_empty() {
        if let Some(index) = rest.strip_prefix('[') {
            let Some(end) = index.find(']') else {
                return false;
            };

            if end == 0 || !index[..end].bytes().all(|byte| byte.is_ascii_digit()) {
                return false;
            }

            rest = &index[end + 1..];
        } else {
            if !first {
                let Some(after) = rest.strip_prefix('.') else {
                    return false;
                };

                rest = after;
            }

            let end = rest
                .find(|character: char| !(character.is_ascii_alphanumeric() || character == '_'))
                .unwrap_or(rest.len());
            if end == 0 || rest.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                return false;
            }

            rest = &rest[end..];
        }

        first = false;
    }

    true
}

fn first_alternative<A, T>(
    alternatives: &[A],
    mut bind: impl FnMut(&A) -> Result<T, String>,
) -> Result<T, String> {
    let mut reasons = Vec::new();

    for alternative in alternatives {
        match bind(alternative) {
            Ok(bound) => return Ok(bound),
            Err(reason) => reasons.push(reason),
        }
    }

    Err(reasons.join("; or "))
}

fn members<S: Scope>(
    scope: &mut ViewScope<'_, S>,
    line: u32,
) -> Result<BoundShape<S::Step>, Rejection> {
    let SelfType::Program(self_type) = scope.self_type else {
        return Ok(BoundShape::Stored);
    };

    let record = representation(scope, self_type)
        .ok()
        .and_then(|(_, info)| match &info.kind {
            TypeKind::Record { members, bases, .. } => {
                Some((Arc::clone(members), Arc::clone(bases)))
            }
            _ => None,
        });
    let Some((members, bases)) = record else {
        return Ok(BoundShape::Value(bind_part(
            &synthetic("self", line)?,
            scope,
            Mode::Read,
        )?));
    };

    let mut fields = Vec::new();

    for (index, base) in bases.iter().enumerate() {
        let name = scope
            .type_info(base.type_ref)
            .map_or_else(|| format!("<base {index}>"), |info| info.name.to_string());
        let alias = format!("__base{index}");
        scope.types.push((alias.clone(), base.type_ref));
        fields.push(BoundField {
            name: name.into(),
            program: bind_part(
                &synthetic(&format!("({alias})self"), line)?,
                scope,
                Mode::Read,
            )?,
        });
    }

    for member in members.iter().filter(|member| !member.artificial) {
        let Some(name) = member.name.as_deref() else {
            continue;
        };

        fields.push(BoundField {
            name: name.into(),
            program: bind_part(
                &synthetic(&format!("self.`{name}`"), line)?,
                scope,
                Mode::Read,
            )?,
        });
    }

    Ok(BoundShape::Record {
        members: fields,
        tuple: false,
    })
}

fn synthetic(text: &str, line: u32) -> Result<Expr, Rejection> {
    Expression::parse_view(text)
        .map(|expression| Expr { expression, line })
        .map_err(|error| Rejection {
            line,
            part: text.to_owned(),
            reason: error.to_string(),
        })
}

fn bind_format<S: Scope>(
    format: &Format,
    line: u32,
    scope: &ViewScope<'_, S>,
) -> Result<BoundFormat, Rejection> {
    let enumeration = |ty: &TypeExpr| {
        let reference = resolve_type(ty, scope).map_err(|reason| Rejection {
            line,
            part: "format".to_owned(),
            reason,
        })?;
        match representation(scope, reference) {
            Ok((_, info)) if matches!(info.kind, TypeKind::Enumeration { .. }) => Ok(reference),
            _ => Err(Rejection {
                line,
                part: "format".to_owned(),
                reason: "`flags` and `enum` name an enumeration".to_owned(),
            }),
        }
    };

    Ok(match format {
        Format::Hex => BoundFormat::Hex,
        Format::Char => BoundFormat::Char,
        Format::Bytes => BoundFormat::Bytes,
        Format::Utf8 => BoundFormat::Utf8,
        Format::Utf16 => BoundFormat::Utf16,
        Format::Flags(ty) => BoundFormat::Flags(enumeration(ty)?),
        Format::Enum(ty) => BoundFormat::Enum(enumeration(ty)?),
        Format::Duration(unit) => BoundFormat::Duration(*unit),
        Format::Time(unit) => BoundFormat::Time(*unit),
    })
}

pub fn check_extension<St>(
    base: &BoundView<St>,
    extension: &BoundView<St>,
    self_type: SelfType,
    types: &dyn TypeSource,
) -> Result<(), Rejection> {
    let mut named = base.named_programs();
    named.extend(extension.named_programs());

    check_against(extension, &named, &presented(&base.shape, self_type), types)
}

fn presented<St>(shape: &BoundShape<St>, self_type: SelfType) -> Ty {
    match shape {
        BoundShape::Value(program) => program.result().clone(),
        _ => self_type.ty(),
    }
}

fn check_against<St>(
    bound: &BoundView<St>,
    named: &[(Arc<str>, &ViewProgram<St>)],
    self_ty: &Ty,
    types: &dyn TypeSource,
) -> Result<(), Rejection> {
    for (name, line) in &bound.hidden {
        let line = *line;
        if !named.iter().any(|(candidate, _)| candidate == name) {
            return Err(Rejection {
                line,
                part: format!("hide {name}"),
                reason: format!("`{name}` is neither a member nor a field the view shows"),
            });
        }
    }

    for (name, format, line) in &bound.formats {
        let line = *line;
        let result = if name.as_ref() == "self" {
            Some(self_ty.clone())
        } else {
            named
                .iter()
                .find(|(candidate, _)| candidate == name)
                .map(|(_, program)| program.result().clone())
        };

        let Some(ty) = result else {
            return Err(Rejection {
                line,
                part: format!("format {name}"),
                reason: format!("`{name}` is neither a member nor a field the view shows"),
            });
        };

        if let Err(reason) = suits(*format, &ty, types) {
            return Err(Rejection {
                line,
                part: format!("format {name}"),
                reason,
            });
        }
    }

    Ok(())
}

fn suits(format: BoundFormat, ty: &Ty, types: &dyn TypeSource) -> Result<(), String> {
    let category = category(types, ty);
    let ok = match format {
        BoundFormat::Hex
        | BoundFormat::Char
        | BoundFormat::Flags(_)
        | BoundFormat::Enum(_)
        | BoundFormat::Duration(_)
        | BoundFormat::Time(_) => matches!(category, Category::Integer { .. }),
        BoundFormat::Bytes => matches!(ty, Ty::Program(_)),
        BoundFormat::Utf8 => match category {
            Category::Array { element, .. } | Category::Slice(element) => {
                representation(types, element).is_ok_and(|(_, info)| {
                    matches!(&info.kind, TypeKind::Base(base) if base.byte_size == 1
                        && !matches!(base.encoding, BaseTypeEncoding::Boolean | BaseTypeEncoding::Floating))
                })
            }
            _ => false,
        },
        BoundFormat::Utf16 => match category {
            Category::Array { element, .. } => representation(types, element)
                .is_ok_and(|(_, info)| info.byte_size == Some(2)),
            _ => false,
        },
    };

    if ok {
        return Ok(());
    }

    let what = match format {
        BoundFormat::Bytes => "a value in memory",
        BoundFormat::Utf8 => "an array or slice of bytes",
        BoundFormat::Utf16 => "an array of 16-bit units",
        _ => "an integer",
    };

    Err(format!("the format writes {what}"))
}

fn explain<S: Scope>(
    scope: &ViewScope<'_, S>,
    expr: &Expr,
    error: &microscope_expr::ExpressionError,
) -> String {
    let at = error.span.text(expr.expression.text());
    if error.kind == ErrorKind::UnknownName {
        return format!(
            "`{at}` is neither a member of `{}` nor a name the view declares",
            scope.self_name()
        );
    }

    if at.is_empty() || at == expr.text() {
        error.message.clone()
    } else {
        format!("`{at}`: {}", error.message)
    }
}

fn rejection<S: Scope>(
    scope: &ViewScope<'_, S>,
    expr: &Expr,
    error: &microscope_expr::ExpressionError,
) -> Rejection {
    Rejection {
        line: expr.line,
        part: expr.text().to_owned(),
        reason: explain(scope, expr, error),
    }
}
