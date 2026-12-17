//! Executes a [`BoundView`] against a target value to produce summaries, children, and drawings.

mod query;

pub use query::{
    Input, capacity, children, contiguous, element_place, entry_place, inputs, length, present,
    presented_place, text_span, tuple_places, visualizers,
};

use std::sync::Arc;

use microscope_core::{
    InspectedValue, PresentedShape, TextSummary, TypeInfo, TypeReference,
    ValueAccessUnavailableReason, VariableState, VariableUnavailableReason, VariableValue,
    ViewProblem,
};
use microscope_expr::eval::interp::{self, Outcome, Value};
use microscope_expr::eval::target::{Key, Machine, Refusal, Register, Stop, TextSpan};
use microscope_expr::eval::types::TypeSource;

use super::bind::{
    BoundDynamic, BoundField, BoundFormat, BoundScan, BoundShape, BoundView, ViewObject,
    ViewProgram,
};

use super::pattern::{Captured, Captures};
use super::scan::{Checkpoints, Scanner, Var};
use super::summary;
use super::syntax::Pattern;

const PAGE_SIZE: u64 = 4096;

#[derive(Debug)]
pub enum Failure {
    Problem(ViewProblem),

    Debugger(microscope_core::Error),
}

impl From<Stop> for Failure {
    fn from(stop: Stop) -> Self {
        match stop {
            Stop::Missing(state) => Self::Problem(match *state {
                VariableState::Unavailable(reason) => ViewProblem::Unavailable(reason),
                VariableState::Malformed(reason) => ViewProblem::Refused(reason.description),
                VariableState::Invalid { reason, .. } => {
                    ViewProblem::Refused(reason.to_string().into())
                }
                VariableState::Available { .. } => {
                    ViewProblem::Internal("an available value stopped the view".into())
                }
            }),
            Stop::Refused(refusal) => Self::Problem(ViewProblem::Refused(refusal.message.into())),
            Stop::Failed(error) => Self::Debugger(error),
        }
    }
}

impl From<interp::Failure> for Failure {
    fn from(failure: interp::Failure) -> Self {
        match failure {
            interp::Failure::Expression(error) => {
                Self::Problem(ViewProblem::Refused(error.message.into()))
            }
            interp::Failure::Debugger(error) => Self::Debugger(error),
        }
    }
}

pub(super) fn internal(message: &str) -> Failure {
    Failure::Problem(ViewProblem::Internal(message.into()))
}

fn refused(message: impl Into<Arc<str>>) -> Failure {
    Failure::Problem(ViewProblem::Refused(message.into()))
}

fn unsupported(message: &str) -> Stop {
    Stop::Refused(Refusal::new(
        microscope_expr::ExpressionErrorKind::Unsupported,
        message,
    ))
}

#[derive(Debug)]
pub struct Presented {
    pub shape: PresentedShape,

    pub count: Option<microscope_core::PresentedCount>,
    pub text: Option<TextSummary>,
    pub summary: String,

    pub inner: Option<InspectedValue>,

    pub partial: Option<ViewProblem>,

    pub named: u64,
}

impl Presented {
    const fn new(shape: PresentedShape, summary: String) -> Self {
        Self {
            shape,
            count: None,
            text: None,
            summary,
            inner: None,
            partial: None,
            named: 0,
        }
    }

    fn value(inner: InspectedValue) -> Self {
        Self {
            summary: summary::value(inner.type_info.as_ref(), &inner.state),
            inner: Some(inner),
            ..Self::new(PresentedShape::Value, String::new())
        }
    }
}

#[derive(Debug)]
pub enum Child {
    Element(u64, InspectedValue),

    Entry(u64, Box<InspectedValue>, InspectedValue),
    Field(Arc<str>, InspectedValue),

    Raw,
}

/// [`Machine`] adapter for evaluating expressions inside a bound view.
///
/// Memoizes `let` bindings per inspected value, injects active generator loop
/// variables, and refuses register or task reads so views depend only on value
/// state and memory.
pub struct ViewMachine<'m, M: Machine> {
    base: &'m mut M,
    this: M::Place,
    lets: &'m [ViewProgram<M::Step>],
    values: Vec<Option<Value<M::Place>>>,

    variables: Vec<Value<M::Place>>,
}

impl<'m, M: Machine> ViewMachine<'m, M> {
    fn new(base: &'m mut M, bound: &'m BoundView<M::Step>, this: M::Place) -> Self {
        Self {
            base,
            this,
            lets: &bound.lets,
            values: vec![None; bound.lets.len()],
            variables: Vec::new(),
        }
    }

    pub fn set_variables(&mut self, variables: &[Value<M::Place>]) {
        self.variables.clear();
        self.variables.extend_from_slice(variables);
    }

    fn let_value(&mut self, index: usize) -> Result<Value<M::Place>, Stop> {
        if let Some(Some(value)) = self.values.get(index) {
            return Ok(value.clone());
        }

        let lets = self.lets;
        let program = lets
            .get(index)
            .ok_or_else(|| unsupported("no such `let`"))?;
        let value = interp::value(program, self)?;
        if let Some(slot) = self.values.get_mut(index) {
            *slot = Some(value.clone());
        }

        Ok(value)
    }
}

impl<M: Machine> TypeSource for ViewMachine<'_, M> {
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

impl<M: Machine> Machine for ViewMachine<'_, M> {
    type Object = ViewObject<M::Step>;
    type Step = M::Step;
    type Place = M::Place;

    fn charge(&mut self) -> Result<(), Stop> {
        self.base.charge()
    }

    fn locate(&mut self, object: &Self::Object) -> Result<Self::Place, Stop> {
        match object {
            ViewObject::This => Ok(self.this.clone()),

            ViewObject::Member(step) | ViewObject::Global(step) => {
                let this = self.this.clone();
                self.base.step(&this, step, &[])
            }
            ViewObject::Let(index) => match self.let_value(*index)? {
                Value::Place(place) => Ok(place),
                _ => Err(unsupported("the `let` is not a place")),
            },
            ViewObject::Variable(depth) => match self.variables.get(*depth) {
                Some(Value::Place(place)) => Ok(place.clone()),
                _ => Err(unsupported("a generator's variable is not a place")),
            },
        }
    }

    fn check_indices(&self, step: &Self::Step, indices: &[i128]) -> Result<(), Stop> {
        self.base.check_indices(step, indices)
    }

    fn step(
        &mut self,
        from: &Self::Place,
        step: &Self::Step,
        indices: &[i128],
    ) -> Result<Self::Place, Stop> {
        self.base.step(from, step, indices)
    }

    fn place_at(&mut self, address: u64, ty: TypeReference) -> Result<Self::Place, Stop> {
        self.base.place_at(address, ty)
    }

    fn address(&self, at: &Self::Place) -> Result<u64, Stop> {
        self.base.address(at)
    }

    fn load(&mut self, at: &Self::Place) -> Result<VariableValue, Stop> {
        self.base.load(at)
    }

    fn read(&mut self, address: u64, size: usize) -> Result<Vec<u8>, Stop> {
        self.base.read(address, size)
    }

    fn text(&mut self, at: &Self::Place) -> Result<Option<TextSummary>, Stop> {
        self.base.text(at)
    }

    fn length(&mut self, at: &Self::Place) -> Result<u64, Stop> {
        self.base.length(at)
    }

    fn presented_length(&mut self, at: &Self::Place) -> Result<Option<u64>, Stop> {
        self.base.presented_length(at)
    }

    fn capacity(&mut self, at: &Self::Place) -> Result<u64, Stop> {
        self.base.capacity(at)
    }

    fn presented_capacity(&mut self, at: &Self::Place) -> Result<Option<u64>, Stop> {
        self.base.presented_capacity(at)
    }

    fn presented_element(
        &mut self,
        at: &Self::Place,
        index: i128,
    ) -> Result<Option<Self::Place>, Stop> {
        self.base.presented_element(at, index)
    }

    fn presented_entry(
        &mut self,
        at: &Self::Place,
        key: &Key,
    ) -> Result<Option<Self::Place>, Stop> {
        self.base.presented_entry(at, key)
    }

    fn tuple_elements(&mut self, at: &Self::Place) -> Result<Option<Vec<Self::Place>>, Stop> {
        self.base.tuple_elements(at)
    }

    fn text_span(&mut self, at: &Self::Place) -> Result<Option<TextSpan>, Stop> {
        self.base.text_span(at)
    }

    fn entry(
        &mut self,
        from: &Self::Place,
        step: &Self::Step,
        key: &Key,
    ) -> Result<Option<Self::Place>, Stop> {
        self.base.entry(from, step, key)
    }

    fn function_generics(&mut self, address: u64) -> Result<Vec<(Arc<str>, TypeReference)>, Stop> {
        self.base.function_generics(address)
    }

    fn task(&mut self) -> Result<u64, Stop> {
        Err(unsupported("views read no tasks"))
    }

    fn register(&mut self, _register: &Register) -> Result<u128, Stop> {
        Err(unsupported("views read no registers"))
    }

    fn present(&mut self, at: &Self::Place) -> Result<InspectedValue, Stop> {
        self.base.present(at)
    }

    fn present_stored(&mut self, at: &Self::Place) -> Result<InspectedValue, Stop> {
        self.base.present_stored(at)
    }

    fn dynamic_at(&mut self, ty: &str, address: u64) -> Result<Self::Place, Stop> {
        self.base.dynamic_at(ty, address)
    }

    fn dynamic_key(&mut self, at: &Self::Place) -> Result<u64, Stop> {
        self.base.dynamic_key(at)
    }

    fn load_dynamic(
        &mut self,
        at: &Self::Place,
    ) -> Result<microscope_expr::eval::target::Loaded, Stop> {
        self.base.load_dynamic(at)
    }

    fn present_bytes(&mut self, ty: TypeReference, bytes: &[u8]) -> Result<InspectedValue, Stop> {
        self.base.present_bytes(ty, bytes)
    }

    fn present_pointer(
        &mut self,
        address: u64,
        pointee: Option<TypeReference>,
        type_info: TypeInfo,
    ) -> Result<InspectedValue, Stop> {
        self.base.present_pointer(address, pointee, type_info)
    }

    fn finish(&self, type_info: Option<TypeInfo>, state: VariableState) -> InspectedValue {
        self.base.finish(type_info, state)
    }

    fn bound(&mut self, object: &Self::Object) -> Result<Value<Self::Place>, Stop> {
        match object {
            ViewObject::Let(index) => self.let_value(*index),
            ViewObject::Variable(depth) => self
                .variables
                .get(*depth)
                .cloned()
                .ok_or_else(|| unsupported("the generator's variable is out of scope")),
            ViewObject::This | ViewObject::Member(_) | ViewObject::Global(_) => {
                Err(unsupported("a place is not a bound value"))
            }
        }
    }
}

pub(in crate::view) fn truth<M: Machine>(
    program: &ViewProgram<M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<bool, Failure> {
    match interp::value(program, machine)? {
        Value::Bool(value) => Ok(value),
        _ => Err(internal("a condition is not a truth value")),
    }
}

pub(in crate::view) fn count<M: Machine>(
    program: &ViewProgram<M::Step>,
    machine: &mut ViewMachine<'_, M>,
    what: &str,
) -> Result<u64, Failure> {
    let Value::Int(integer) = interp::scalar(interp::value(program, machine)?) else {
        return Err(internal("a count is not an integer"));
    };

    let value = integer.value();

    value
        .to_u128()
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| refused(format!("the {what} is {value}")))
}

fn side_text<P>(value: &Value<P>) -> String {
    match value {
        Value::Int(integer) => integer.value().to_string(),
        Value::Float(float) => float.to_string(),
        Value::Bool(value) => value.to_string(),
        Value::Pointer(address) | Value::Raw(address) => format!("{address:#x}"),
        Value::Place(_) | Value::Text(_) | Value::Loaded(_) => "…".to_owned(),
    }
}

fn checks<M: Machine>(
    bound: &BoundView<M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<(), Failure> {
    for check in &bound.checks {
        if truth(&check.program, machine)? {
            continue;
        }

        let detail = check.sides.as_ref().and_then(|sides| {
            let mut parts = Vec::new();
            for (text, program) in sides {
                let value = interp::value(program, machine).ok()?;
                parts.push(format!("`{text}` is {}", side_text(&value)));
            }

            Some(Arc::from(parts.join(", ")))
        });
        return Err(Failure::Problem(ViewProblem::CheckFailed {
            check: check.text.as_str().into(),
            detail,
        }));
    }

    Ok(())
}

fn resolve<'b, M: Machine>(
    bound: &'b BoundView<M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<&'b BoundShape<M::Step>, Failure> {
    checks(bound, machine)?;
    let mut shape = &bound.shape;

    while let BoundShape::If {
        condition,
        then,
        otherwise,
    } = shape
    {
        shape = if truth(condition, machine)? {
            then
        } else {
            otherwise
        };
    }

    if let BoundShape::Unmatched { text, program } = shape {
        let value = interp::value(program, machine)?;
        return Err(refused(format!(
            "`{text}` is {}, which no arm of the match names",
            side_text(&value)
        )));
    }

    Ok(shape)
}

struct Named<'b, St> {
    owner: &'b BoundView<St>,
    field: &'b BoundField<St>,
}

fn named<'b, St>(bound: &'b BoundView<St>, shape: &'b BoundShape<St>) -> Vec<Named<'b, St>> {
    let hidden = |name: &Arc<str>| {
        std::iter::once(bound)
            .chain(bound.extensions.iter().map(AsRef::as_ref))
            .any(|view| view.hidden.iter().any(|(hidden, _)| hidden == name))
    };

    let members = match shape {
        BoundShape::Record { members, .. } => members.as_slice(),
        _ => &[],
    };

    members
        .iter()
        .chain(&bound.fields)
        .map(|field| Named {
            owner: bound,
            field,
        })
        .chain(bound.extensions.iter().flat_map(|extension| {
            extension.fields.iter().map(move |field| Named {
                owner: extension,
                field,
            })
        }))
        .filter(|named| !hidden(&named.field.name))
        .collect()
}

fn format_of<St>(bound: &BoundView<St>, name: &str) -> Option<BoundFormat> {
    bound
        .extensions
        .iter()
        .rev()
        .map(AsRef::as_ref)
        .chain(std::iter::once(bound))
        .find_map(|view| {
            view.formats
                .iter()
                .rev()
                .find(|(formatted, ..)| formatted.as_ref() == name)
                .map(|(_, format, _)| *format)
        })
}

fn named_value<M: Machine>(
    bound: &BoundView<M::Step>,
    named: &Named<'_, M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<InspectedValue, Failure> {
    let value = if std::ptr::eq(named.owner, bound) {
        machine.set_variables(&[]);
        element(&named.field.program, machine)?
    } else {
        let this = machine.this.clone();
        let mut extension = ViewMachine::new(&mut *machine.base, named.owner, this);
        element(&named.field.program, &mut extension)?
    };

    formatted(bound, &named.field.name, value, machine)
}

fn formatted<M: Machine>(
    bound: &BoundView<M::Step>,
    name: &str,
    mut value: InspectedValue,
    machine: &mut ViewMachine<'_, M>,
) -> Result<InspectedValue, Failure> {
    let Some(format) = format_of(bound, name) else {
        return Ok(value);
    };

    let Some(summary) = super::format::write(format, &value, machine)? else {
        return Ok(value);
    };

    if let VariableState::Available {
        presentation,
        children,
        ..
    } = &mut value.state
    {
        *presentation = Some(Arc::new(microscope_core::Presentation {
            view: super::name_of(&bound.view),
            shape: PresentedShape::Formatted,
            count: None,
            summary: summary.into(),
            detail: None,
            children: children.clone(),
            problem: None,
            number: None,
            presented: None,
            visualizers: Arc::from([]),
        }));
    }

    Ok(value)
}

fn declared_length<M: Machine>(
    scan: &BoundScan<M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<Option<u64>, Failure> {
    let declared = scan
        .count
        .as_ref()
        .map(|program| count(program, machine, "count"))
        .transpose()?;
    if !scan.random_access() {
        return Ok(declared);
    }

    let [
        super::bind::BoundClause {
            generator: super::bind::BoundGenerator::Range(length),
            ..
        },
    ] = scan.clauses.as_slice()
    else {
        return Err(internal("random access is one range"));
    };

    machine.set_variables(&[]);
    let generated = count(length, machine, "range's length")?;
    match declared {
        Some(declared) if declared != generated => {
            Err(Failure::Problem(ViewProblem::CountMismatch {
                declared,
                generated,
            }))
        }
        _ => Ok(Some(generated)),
    }
}

fn run_value<M: Machine>(
    program: &ViewProgram<M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<InspectedValue, Failure> {
    match interp::run(program, machine)? {
        Outcome::Value { value, .. } => Ok(value),
        _ => Err(refused("a view's value is one value")),
    }
}

fn dynamic_place<M: Machine>(
    pointer: &ViewProgram<M::Step>,
    ty: &BoundDynamic<M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<M::Place, Failure> {
    let Value::Pointer(address) = interp::value(pointer, machine)? else {
        return Err(internal("a dynamic value's pointer is not a pointer"));
    };

    let ty = match ty {
        BoundDynamic::Fixed(ty) => *ty,
        BoundDynamic::Function {
            code,
            name,
            argument,
            pattern,
            known,
            candidates,
        } => {
            if *argument {
                function_argument(code, name, machine)?
            } else {
                function_type(code, name, pattern, known, candidates, machine)?
            }
        }
        BoundDynamic::Argument { types, index } => {
            let index = count(index, machine, "type argument's position")?;
            usize::try_from(index)
                .ok()
                .and_then(|index| types.get(index).copied().flatten())
                .ok_or_else(|| refused(format!("the type has no type argument {index}")))?
        }
    };

    if address == 0 {
        return Err(Failure::Problem(ViewProblem::Unavailable(
            VariableUnavailableReason::ValueAccess(ValueAccessUnavailableReason::NullPointer),
        )));
    }

    Ok(machine.place_at(address, ty)?)
}

fn code_address<M: Machine>(
    code: &ViewProgram<M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<u64, Failure> {
    match interp::value(code, machine)? {
        Value::Pointer(address) => Ok(address),
        Value::Int(_) => count(code, machine, "code's address"),
        _ => Err(internal("a function's code is not an address")),
    }
}

fn function_argument<M: Machine>(
    code: &ViewProgram<M::Step>,
    name: &str,
    machine: &mut ViewMachine<'_, M>,
) -> Result<TypeReference, Failure> {
    let address = code_address(code, machine)?;
    machine
        .function_generics(address)?
        .into_iter()
        .find_map(|(parameter, ty)| (*parameter == *name).then_some(ty))
        .ok_or_else(|| {
            refused(format!(
                "the function at {address:#x} has no type parameter `{name}`"
            ))
        })
}

fn function_type<M: Machine>(
    code: &ViewProgram<M::Step>,
    name: &str,
    pattern: &Pattern,
    known: &Captures,
    candidates: &[TypeReference],
    machine: &mut ViewMachine<'_, M>,
) -> Result<TypeReference, Failure> {
    let address = code_address(code, machine)?;
    let mut captures = known.clone();

    for (parameter, ty) in machine.function_generics(address)? {
        captures.retain(|(captured, _)| **captured != *parameter);
        captures.push((parameter.to_string(), Captured::Type(ty)));
    }

    let mut found = Vec::<TypeReference>::new();

    for candidate in candidates {
        let Some(identity) = machine
            .type_info(*candidate)
            .and_then(|info| info.identity.as_deref())
        else {
            continue;
        };

        if super::pattern::matches_with(pattern, identity, machine, captures.clone()).is_some()
            && !found
                .iter()
                .any(|other| machine.same_type(*other, *candidate))
        {
            found.push(*candidate);
        }
    }

    match found.as_slice() {
        [ty] => Ok(*ty),
        [] => Err(refused(format!(
            "no type is `{name}` of the function at {address:#x}"
        ))),
        _ => Err(refused(format!(
            "`{name}` of the function at {address:#x} names several types"
        ))),
    }
}

fn element<M: Machine>(
    program: &ViewProgram<M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<InspectedValue, Failure> {
    match run_value(program, machine) {
        Err(Failure::Problem(ViewProblem::Unavailable(reason))) => {
            Ok(machine.finish(None, VariableState::Unavailable(reason)))
        }
        Err(Failure::Problem(problem)) => Ok(machine.finish(
            None,
            VariableState::Malformed(microscope_core::VariableMalformedReason {
                kind: microscope_core::VariableMalformedKind::InvalidExpression,
                description: problem.to_string().into(),
            }),
        )),
        value => value,
    }
}

enum Walk<'b, St, P> {
    Direct {
        scan: &'b BoundScan<St>,
        length: u64,
        next: u64,
    },
    Scan(Scanner<'b, St, P>),
}

impl<'b, St, P: Clone> Walk<'b, St, P> {
    fn at<M: Machine<Step = St, Place = P>>(
        scan: &'b BoundScan<St>,
        declared: Option<u64>,
        index: u64,
        machine: &mut ViewMachine<'_, M>,
        checkpoints: &mut Checkpoints,
    ) -> Result<Option<Self>, Failure> {
        if scan.random_access() {
            let length = declared.unwrap_or(0);
            return Ok((index <= length).then_some(Self::Direct {
                scan,
                length,
                next: index,
            }));
        }

        let mut scanner = Scanner::at(scan, declared, checkpoints, index);
        Ok(scanner
            .skip_to(index, machine, checkpoints)?
            .then_some(Self::Scan(scanner)))
    }

    fn next<M: Machine<Step = St, Place = P>>(
        &mut self,
        machine: &mut ViewMachine<'_, M>,
        checkpoints: &mut Checkpoints,
    ) -> Result<Option<u64>, Failure> {
        match self {
            Self::Direct { scan, length, next } => {
                if *next >= *length {
                    return Ok(None);
                }

                let index = *next;
                *next += 1;
                let mut values = vec![Var::Integer(i128::from(index)).value()];
                machine.set_variables(&values);

                let [clause] = scan.clauses.as_slice() else {
                    return Err(internal("random access is one range"));
                };

                for item in &clause.items {
                    if let super::bind::BoundItem::Let(program) = item {
                        values.push(interp::value(program, machine)?);
                        machine.set_variables(&values);
                    }
                }

                Ok(Some(index))
            }
            Self::Scan(scanner) => scanner.next(machine, checkpoints),
        }
    }
}

fn item<M: Machine>(
    shape: &BoundShape<M::Step>,
    machine: &mut ViewMachine<'_, M>,
    index: u64,
) -> Result<Child, Failure> {
    match shape {
        BoundShape::Sequence {
            element: program, ..
        } => Ok(Child::Element(index, element(program, machine)?)),
        BoundShape::Map { key, value, .. } => Ok(Child::Entry(
            index,
            Box::new(element(key, machine)?),
            element(value, machine)?,
        )),
        _ => Err(internal("only sequences and maps have elements")),
    }
}
