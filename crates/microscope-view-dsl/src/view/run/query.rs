//! Presentation, child pagination, visualizer input extraction, and container queries.

use std::sync::Arc;

use microscope_core::{
    InspectedValue, PresentedShape, TextCompletion, TextSummary, TypeReference,
    ValueAccessUnavailableReason, VariableState, VariableUnavailableReason, VariableValue,
    ViewProblem,
};
use microscope_expr::eval::interp::{self, Outcome, Value};
use microscope_expr::eval::target::{Key, Machine, Stop};
use microscope_expr::eval::types::{Category, category};

use super::super::bind::{
    self, BoundInputValue, BoundScan, BoundShape, BoundView, BoundVisualizer, TextSource,
    ViewObject, ViewProgram,
};
use super::super::format;
use super::super::scan::{Checkpoints, Scanner};
use super::super::summary;
use super::{
    Child, Failure, PAGE_SIZE, Presented, ViewMachine, Walk, code_address, count, declared_length,
    dynamic_place, element, formatted, internal, item, named, named_value, refused, resolve,
    run_value, unsupported,
};

pub fn present<M: Machine>(
    bound: &BoundView<M::Step>,
    machine: &mut M,
    this: M::Place,
    checkpoints: &mut Checkpoints,
) -> Result<Presented, Failure> {
    let mut machine = ViewMachine::new(machine, bound, this);
    let shape = resolve(bound, &mut machine)?;
    let mut presented = match shape {
        BoundShape::Text { source, length } => {
            let text = read_text(source, length.as_ref(), &mut machine)?;
            Presented {
                summary: summary::quoted(&text),
                text: Some(text),
                ..Presented::new(PresentedShape::Text, String::new())
            }
        }
        BoundShape::Value(program) => {
            let inner = run_value(program, &mut machine)?;
            Presented::value(formatted(bound, "self", inner, &mut machine)?)
        }
        BoundShape::Empty(pieces) => {
            Presented::new(PresentedShape::Empty, rendered(pieces, &mut machine)?)
        }
        BoundShape::Sequence { scan, .. } | BoundShape::Map { scan, .. } => {
            preview(shape, scan, &mut machine, checkpoints)?
        }
        BoundShape::Record { members, .. } => {
            let shown = named(bound, shape)
                .into_iter()
                .filter(|named| {
                    members
                        .iter()
                        .any(|member| std::ptr::eq(member, named.field))
                })
                .collect::<Vec<_>>();
            let mut parts = Vec::new();
            for named in shown.iter().take(summary::MAX_ELEMENTS) {
                let value = named_value(bound, named, &mut machine)?;
                parts.push((
                    Arc::clone(&named.field.name),
                    summary::value(value.type_info.as_ref(), &value.state),
                ));
            }

            Presented::new(
                PresentedShape::Record,
                summary::record(&parts, parts.len() == shown.len()),
            )
        }
        BoundShape::Dynamic { pointer, ty } => {
            let place = dynamic_place(pointer, ty, &mut machine)?;
            Presented::value(machine.present(&place)?)
        }
        BoundShape::Stored => {
            let this = machine.this.clone();
            Presented::value(machine.base.present_stored(&this)?)
        }
        BoundShape::If { .. } | BoundShape::Unmatched { .. } => {
            return Err(internal("`if` and `match` are resolved"));
        }
    };

    presented.named = named(bound, shape).len() as u64;

    if !matches!(
        shape,
        BoundShape::Value(_) | BoundShape::Text { .. } | BoundShape::Stored
    ) && let Some(text) = self_text(bound, &mut machine)?
    {
        presented.shape = PresentedShape::Text;
        presented.summary = summary::quoted(&text);
        presented.text = Some(text);
    }

    if let Some(pieces) = &bound.summary {
        presented.summary = rendered(pieces, &mut machine)?;
    }

    Ok(presented)
}

fn rendered<M: Machine>(
    pieces: &[bind::BoundPiece<M::Step>],
    machine: &mut ViewMachine<'_, M>,
) -> Result<String, Failure> {
    let mut text = String::new();
    for piece in pieces {
        match piece {
            bind::BoundPiece::Literal(literal) => text.push_str(literal),
            bind::BoundPiece::Hole { program, format } => {
                let value = run_value(program, machine)?;
                let written = match format {
                    Some(format) => format::write(*format, &value, machine)?,
                    None => None,
                };

                text.push_str(
                    &written
                        .unwrap_or_else(|| summary::value(value.type_info.as_ref(), &value.state)),
                );
            }
        }
    }

    Ok(text)
}

fn self_text<M: Machine>(
    bound: &BoundView<M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<Option<TextSummary>, Failure> {
    let owner = bound
        .extensions
        .iter()
        .rev()
        .map(AsRef::as_ref)
        .chain(std::iter::once(bound))
        .find(|view| {
            view.formats
                .iter()
                .any(|(name, ..)| name.as_ref() == "self")
        });
    let Some((owner, source)) =
        owner.and_then(|owner| owner.self_text.as_ref().map(|source| (owner, source)))
    else {
        return Ok(None);
    };

    let text = if std::ptr::eq(owner, bound) {
        machine.set_variables(&[]);
        read_text(source, None, machine)
    } else {
        let this = machine.this.clone();
        let mut extension = ViewMachine::new(&mut *machine.base, owner, this);
        read_text(source, None, &mut extension)
    };

    match text {
        Ok(text) => Ok(format::utf8_text(&text)),
        Err(Failure::Problem(_)) => Ok(None),
        Err(failure) => Err(failure),
    }
}

fn preview<M: Machine>(
    shape: &BoundShape<M::Step>,
    scan: &BoundScan<M::Step>,
    machine: &mut ViewMachine<'_, M>,
    checkpoints: &mut Checkpoints,
) -> Result<Presented, Failure> {
    let declared = declared_length(scan, machine)?;
    let is_map = matches!(shape, BoundShape::Map { .. });
    let mut items = Vec::new();
    let mut characters = 0;
    let mut partial = None;
    let mut counted = 0;
    let mut ended = false;
    let mut walk = Walk::at(scan, declared, 0, machine, checkpoints)?;

    while let Some(current) = walk.as_mut() {
        let previewing = partial.is_none()
            && items.len() < summary::MAX_ELEMENTS
            && characters < summary::MAX_CHARACTERS;

        if !previewing && declared.is_some() {
            break;
        }

        let index = match current.next(machine, checkpoints) {
            Ok(Some(index)) => index,
            Ok(None) => {
                ended = true;
                break;
            }

            Err(Failure::Problem(ViewProblem::Unavailable(reason))) if !previewing => {
                partial = Some(ViewProblem::Unavailable(reason));
                break;
            }

            Err(Failure::Problem(ViewProblem::Unavailable(
                reason @ VariableUnavailableReason::InspectionLimit(_),
            ))) => {
                items.push(summary::value(
                    None,
                    &VariableState::Unavailable(reason.clone()),
                ));
                partial = Some(ViewProblem::Unavailable(reason));
                break;
            }
            Err(failure) => return Err(failure),
        };

        counted = index + 1;
        if !previewing {
            continue;
        }

        let child = item(shape, machine, index)?;
        let (rendered, states) = match &child {
            Child::Element(_, value) => (
                summary::value(value.type_info.as_ref(), &value.state),
                vec![&value.state],
            ),
            Child::Entry(_, key, value) => (
                format!(
                    "{}: {}",
                    summary::value(key.type_info.as_ref(), &key.state),
                    summary::value(value.type_info.as_ref(), &value.state)
                ),
                vec![&key.state, &value.state],
            ),
            _ => return Err(internal("items are elements or entries")),
        };

        characters += rendered.chars().count() + 2;
        items.push(rendered);

        for state in states {
            match state {
                VariableState::Unavailable(reason) => {
                    partial = Some(ViewProblem::Unavailable(reason.clone()));
                }
                VariableState::Malformed(reason) => {
                    partial = Some(ViewProblem::Refused(reason.description.clone()));
                }
                _ => {}
            }

            if partial.is_some() {
                break;
            }
        }
    }

    let count = match declared {
        Some(declared) => microscope_core::PresentedCount::Exact(declared),
        None if ended || walk.is_none() => microscope_core::PresentedCount::Exact(counted),
        None => microscope_core::PresentedCount::AtLeast(counted),
    };

    let complete = items.len() as u64 == count.known()
        && matches!(count, microscope_core::PresentedCount::Exact(_));
    let presented = if is_map {
        Presented::new(PresentedShape::Map, summary::map(count, &items, complete))
    } else {
        Presented::new(
            PresentedShape::Sequence,
            summary::sequence(count, &items, complete),
        )
    };

    Ok(Presented {
        count: Some(count),
        partial,
        ..presented
    })
}

pub fn children<M: Machine>(
    bound: &BoundView<M::Step>,
    machine: &mut M,
    this: M::Place,
    elements: u64,
    offset: u64,
    limit: u64,
    checkpoints: &mut Checkpoints,
) -> Result<Vec<Child>, Failure> {
    let mut machine = ViewMachine::new(machine, bound, this);
    let shape = resolve(bound, &mut machine)?;

    let named = named(bound, shape);
    let end = offset.saturating_add(limit).min(
        elements
            .saturating_add(named.len() as u64)
            .saturating_add(1),
    );
    let mut children = Vec::new();

    if offset < elements
        && let BoundShape::Sequence { scan, .. } | BoundShape::Map { scan, .. } = shape
    {
        let declared = declared_length(scan, &mut machine)?;
        let mut walk = Walk::at(scan, declared, offset, &mut machine, checkpoints)?.ok_or(
            Failure::Problem(ViewProblem::CountMismatch {
                declared: elements,
                generated: offset,
            }),
        )?;

        for _ in offset..end.min(elements) {
            let index = match walk.next(&mut machine, checkpoints) {
                Ok(Some(index)) => index,
                Ok(None) => {
                    return Err(Failure::Problem(ViewProblem::CountMismatch {
                        declared: elements,
                        generated: children.len() as u64 + offset,
                    }));
                }

                Err(failure) if out_of_work(&failure) && !children.is_empty() => {
                    return Ok(children);
                }
                Err(failure) => return Err(failure),
            };

            let child = item(shape, &mut machine, index)?;

            if out_of_budget(&child) {
                return Ok(children);
            }

            children.push(child);
        }
    }

    for index in offset.max(elements)..end {
        let position = usize::try_from(index - elements).unwrap_or(usize::MAX);

        let child = match named.get(position) {
            Some(child) => Child::Field(
                Arc::clone(&child.field.name),
                named_value(bound, child, &mut machine)?,
            ),
            None => Child::Raw,
        };

        if out_of_budget(&child) {
            break;
        }

        children.push(child);
    }

    Ok(children)
}

pub fn visualizers<St>(bound: &BoundView<St>) -> Vec<(&BoundView<St>, &BoundVisualizer<St>)> {
    std::iter::once(bound)
        .chain(bound.extensions.iter().map(AsRef::as_ref))
        .flat_map(|view| {
            view.visualizers
                .iter()
                .map(move |visualizer| (view, visualizer))
        })
        .collect()
}

#[derive(Debug)]
pub enum Input {
    Value(Box<InspectedValue>),

    Range {
        base: Box<InspectedValue>,
        start: u64,
        count: u64,
    },

    Bytes {
        address: u64,
        length: u64,
    },

    /// A string the `visualize` writes.
    Text(Arc<str>),

    /// A per-input evaluation failure, reported with the input's name.
    Problem(Arc<str>),
}

pub type NamedInput = (Arc<str>, Input, Option<Arc<str>>);

fn visualizer_value<M: Machine>(
    program: &ViewProgram<M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<Input, Failure> {
    match interp::run(program, machine) {
        Ok(Outcome::Value { value, .. }) => Ok(Input::Value(Box::new(value))),
        Ok(Outcome::Range { base, start, end }) => {
            let lower = match &base.state {
                VariableState::Available {
                    value: VariableValue::Array { dimensions },
                    ..
                } => dimensions.first().map_or(0, |d| d.lower_bound),
                _ => 0,
            };
            let offset = u64::try_from(start - lower).unwrap_or(0);
            let count = u64::try_from(end - start).unwrap_or(0);
            Ok(Input::Range {
                base: Box::new(base),
                start: offset,
                count,
            })
        }
        Ok(_) => Err(refused("a view's value is one value")),
        Err(interp::Failure::Debugger(error)) => Err(Failure::Debugger(error)),
        Err(interp::Failure::Expression(error)) => Ok(Input::Problem(error.message.into())),
    }
}

pub fn inputs<M: Machine>(
    bound: &BoundView<M::Step>,
    index: usize,
    machine: &mut M,
    this: M::Place,
) -> Result<Vec<NamedInput>, Failure> {
    let listed = visualizers(bound);
    let Some(&(owner, visualizer)) = listed.get(index) else {
        return Err(internal("no such visualizer"));
    };

    let drawing = visualizer
        .bound
        .as_ref()
        .map_err(|rejection| refused(rejection.to_string()))?;
    let mut machine = ViewMachine::new(machine, bound, this.clone());
    resolve(bound, &mut machine)?;
    let mut extension;
    let machine = if std::ptr::eq(owner, bound) {
        &mut machine
    } else {
        extension = ViewMachine::new(&mut *machine.base, owner, this);
        &mut extension
    };

    let mut inputs = Vec::new();

    for input in &drawing.inputs {
        machine.set_variables(&[]);
        let value = match &input.value {
            BoundInputValue::Value(program) => match visualizer_value(program, machine) {
                Ok(value) => value,
                Err(Failure::Problem(problem)) => Input::Problem(problem.to_string().into()),
                Err(Failure::Debugger(error)) => return Err(Failure::Debugger(error)),
            },
            BoundInputValue::Bytes { pointer, length } => Input::Bytes {
                address: code_address(pointer, machine)?,
                length: count(length, machine, "length")?,
            },
            BoundInputValue::Text(text) => Input::Text(Arc::clone(text)),
        };

        inputs.push((Arc::clone(&input.name), value, input.path.clone()));
    }

    Ok(inputs)
}

pub fn contiguous<M: Machine>(
    bound: &BoundView<M::Step>,
    machine: &mut M,
    this: M::Place,
) -> Result<Option<(u64, u64, TypeReference, u64)>, Failure>
where
    M::Step: Clone,
{
    let mut machine = ViewMachine::new(machine, bound, this);
    let shape = resolve(bound, &mut machine)?;
    let BoundShape::Sequence { scan, element } = shape else {
        return Ok(None);
    };

    if !scan.random_access()
        || scan
            .clauses
            .first()
            .is_none_or(|clause| !clause.items.is_empty())
    {
        return Ok(None);
    }

    let Some((pointer, scale, element_type)) =
        element.indexed_pointer(|object| matches!(object, ViewObject::Variable(0)))
    else {
        return Ok(None);
    };

    if pointer.mentions(&|object| matches!(object, ViewObject::Variable(_))) {
        return Ok(None);
    }

    let Some(count) = declared_length(scan, &mut machine)? else {
        return Ok(None);
    };

    machine.set_variables(&[]);
    let Value::Pointer(address) = interp::value(&pointer, &mut machine)? else {
        return Ok(None);
    };

    Ok(Some((address, count, element_type, scale)))
}

const fn out_of_work(failure: &Failure) -> bool {
    matches!(
        failure,
        Failure::Problem(ViewProblem::Unavailable(
            VariableUnavailableReason::InspectionLimit(_)
        ))
    )
}

fn out_of_budget(child: &Child) -> bool {
    let limited = |value: &InspectedValue| {
        matches!(
            value.state,
            VariableState::Unavailable(VariableUnavailableReason::InspectionLimit(_))
        )
    };

    match child {
        Child::Element(_, value) | Child::Field(_, value) => limited(value),
        Child::Entry(_, key, value) => limited(key) || limited(value),
        Child::Raw => false,
    }
}

const NO_LENGTH: &str = "the value it presents has no length";

pub fn length<M: Machine>(
    bound: &BoundView<M::Step>,
    machine: &mut M,
    this: M::Place,
    checkpoints: &mut Checkpoints,
) -> Result<u64, Failure> {
    let mut machine = ViewMachine::new(machine, bound, this);
    match resolve(bound, &mut machine)? {
        BoundShape::Sequence { scan, .. } | BoundShape::Map { scan, .. } => {
            if let Some(length) = declared_length(scan, &mut machine)? {
                return Ok(length);
            }

            let mut scanner = Scanner::<_, M::Place>::at(scan, None, checkpoints, u64::MAX);

            while scanner.next(&mut machine, checkpoints)?.is_some() {}
            Ok(scanner.position())
        }
        BoundShape::Text { source, length } => {
            let text = read_text(source, length.as_ref(), &mut machine)?;
            match text.completion {
                TextCompletion::Complete => Ok(text.bytes.len() as u64),
                TextCompletion::Truncated {
                    length: Some(length),
                }
                | TextCompletion::Limited {
                    length: Some(length),
                    ..
                } => Ok(length),
                _ => Err(refused("the text's length could not be read")),
            }
        }

        BoundShape::Empty(_) => Ok(0),

        BoundShape::Value(program) => {
            let Value::Place(place) = interp::value(program, &mut machine)? else {
                return Err(refused(NO_LENGTH));
            };

            machine
                .presented_length(&place)?
                .ok_or_else(|| refused(NO_LENGTH))
        }
        BoundShape::Dynamic { pointer, ty } => {
            let place = dynamic_place(pointer, ty, &mut machine)?;
            machine
                .presented_length(&place)?
                .ok_or_else(|| refused(NO_LENGTH))
        }
        BoundShape::Record { .. } => Err(refused("a record has no length")),
        BoundShape::Stored => Err(refused(NO_LENGTH)),
        BoundShape::If { .. } | BoundShape::Unmatched { .. } => {
            Err(internal("`if` and `match` are resolved"))
        }
    }
}

pub fn presented_place<M: Machine>(
    bound: &BoundView<M::Step>,
    machine: &mut M,
    this: M::Place,
) -> Result<M::Place, Failure> {
    let mut machine = ViewMachine::new(machine, bound, this);
    match resolve(bound, &mut machine)? {
        BoundShape::Value(program) => match interp::value(program, &mut machine)? {
            Value::Place(place) => Ok(place),
            _ => Err(refused("the view computes the value it presents")),
        },
        BoundShape::Empty(pieces) => Err(refused(format!(
            "the value is `{}`, which holds no value",
            rendered(pieces, &mut machine)?
        ))),
        _ => Err(refused("the view presents no value it stands for")),
    }
}

pub fn element_place<M: Machine>(
    bound: &BoundView<M::Step>,
    machine: &mut M,
    this: M::Place,
    index: i128,
    checkpoints: &mut Checkpoints,
) -> Result<M::Place, Failure> {
    let mut machine = ViewMachine::new(machine, bound, this);
    let shape = resolve(bound, &mut machine)?;

    if let BoundShape::Value(program) = shape {
        let Value::Place(place) = interp::value(program, &mut machine)? else {
            return Err(refused("the view computes the value it presents"));
        };

        return machine
            .presented_element(&place, index)?
            .ok_or_else(|| refused("the value the view presents has no elements"));
    }

    let BoundShape::Sequence { scan, element } = shape else {
        return Err(refused(if matches!(shape, BoundShape::Map { .. }) {
            "a map's entries are not indexed by position"
        } else {
            "the view presents no elements"
        }));
    };

    let declared = declared_length(scan, &mut machine)?;

    let out_of_bounds = |count: u64| {
        Failure::Problem(ViewProblem::Unavailable(
            VariableUnavailableReason::IndexOutOfBounds {
                index,
                lower_bound: 0,
                count,
            },
        ))
    };

    let Ok(wanted) = u64::try_from(index) else {
        return Err(out_of_bounds(declared.unwrap_or(0)));
    };

    if declared.is_some_and(|declared| wanted >= declared) {
        return Err(out_of_bounds(declared.unwrap_or(0)));
    }

    let Some(mut walk) = Walk::at(scan, declared, wanted, &mut machine, checkpoints)? else {
        return Err(out_of_bounds(wanted));
    };

    if walk.next(&mut machine, checkpoints)?.is_none() {
        return Err(out_of_bounds(wanted));
    }

    match interp::value(element, &mut machine)? {
        Value::Place(place) => Ok(place),
        _ => Err(refused(
            "the view computes its elements, which have no place",
        )),
    }
}

pub fn tuple_places<M: Machine>(
    bound: &BoundView<M::Step>,
    machine: &mut M,
    this: M::Place,
) -> Result<Option<Vec<M::Place>>, Failure> {
    let mut machine = ViewMachine::new(machine, bound, this);
    let BoundShape::Record {
        members,
        tuple: true,
    } = resolve(bound, &mut machine)?
    else {
        return Ok(None);
    };

    let mut places = Vec::with_capacity(members.len());
    for member in members {
        machine.set_variables(&[]);
        match interp::value(&member.program, &mut machine)? {
            Value::Place(place) => places.push(place),
            _ => {
                return Err(refused(format!(
                    "the view computes the tuple's element `{}`, which has no place",
                    member.name
                )));
            }
        }
    }

    Ok(Some(places))
}

fn read_text<M: Machine>(
    source: &TextSource<M::Step>,
    length: Option<&ViewProgram<M::Step>>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<TextSummary, Failure> {
    let (address, length) = text_location(source, length, machine)?;
    if address == 0 && length != Some(0) {
        return Err(Failure::Problem(ViewProblem::Unavailable(
            VariableUnavailableReason::ValueAccess(ValueAccessUnavailableReason::NullPointer),
        )));
    }

    let width = source.width();
    if width == 1 {
        return read_bytes(machine, address, length);
    }

    read_units(machine, address, length, width)
}

fn read_units<M: Machine>(
    machine: &mut M,
    address: u64,
    length: Option<u64>,
    width: usize,
) -> Result<TextSummary, Failure> {
    let limit = TextSummary::MAX_BYTES as u64;
    let wide = width as u64;
    let wanted = length.map_or(limit, |length| length.min(limit)) * wide;
    let in_bytes = |length: Option<u64>| length.and_then(|length| length.checked_mul(wide));
    let mut bytes = Vec::new();
    let stopped = loop {
        let read = bytes.len() as u64;
        if read == wanted {
            break None;
        }

        let Some(next) = address.checked_add(read) else {
            break None;
        };

        let size = (PAGE_SIZE - next % PAGE_SIZE).min(wanted - read);
        let chunk = match machine.read(next, usize::try_from(size).unwrap_or(usize::MAX)) {
            Ok(chunk) => chunk,
            Err(Stop::Missing(state)) => {
                break Some(match *state {
                    VariableState::Unavailable(VariableUnavailableReason::InspectionLimit(
                        exhaustion,
                    )) => TextCompletion::Limited {
                        length: in_bytes(length),
                        exhaustion,
                    },
                    _ => TextCompletion::Unreadable {
                        address: microscope_core::VirtualAddress::new(next),
                    },
                });
            }
            Err(stop) => return Err(stop.into()),
        };

        let first = bytes.len() - bytes.len() % width;
        bytes.extend_from_slice(&chunk);
        if length.is_none()
            && let Some(position) = bytes
                .chunks_exact(width)
                .skip(first / width)
                .position(|unit| unit.iter().all(|byte| *byte == 0))
        {
            bytes.truncate(first + position * width);
            break Some(TextCompletion::Complete);
        }
    };

    let completion = match (stopped, length) {
        (Some(completion), _) => completion,
        (None, Some(length)) if bytes.len() as u64 == length * wide => TextCompletion::Complete,
        (None, length) => TextCompletion::Truncated {
            length: in_bytes(length),
        },
    };

    Ok(TextSummary::from_units(
        &bytes,
        width,
        machine.byte_order(),
        completion,
    ))
}

fn text_location<M: Machine>(
    source: &TextSource<M::Step>,
    length: Option<&ViewProgram<M::Step>>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<(u64, Option<u64>), Failure> {
    let declared = length
        .map(|program| count(program, machine, "text's length"))
        .transpose()?;

    Ok(match source {
        TextSource::Pointer { program, .. } => match interp::value(program, machine)? {
            Value::Pointer(address) => (address, declared),
            _ => return Err(internal("a text's pointer is not a pointer")),
        },
        TextSource::Elements { program, first, .. } => {
            let Value::Place(place) = interp::value(program, machine)? else {
                return Err(internal("a text's elements are not a place"));
            };

            let available = match category(machine, program.result()) {
                Category::Array { dimensions, .. } => {
                    dimensions.first().map_or(0, |dimension| dimension.count)
                }
                _ => machine.length(&place)?,
            };

            let length = declared.unwrap_or(available);
            if length > available {
                return Err(refused(format!(
                    "the text's length {length} exceeds its {available} elements"
                )));
            }

            if length == 0 {
                return Ok((0, Some(0)));
            }

            let first = machine.step(&place, first, &[0])?;
            (machine.address(&first)?, Some(length))
        }
    })
}

pub fn text_span<M: Machine>(
    bound: &BoundView<M::Step>,
    machine: &mut M,
    this: M::Place,
) -> Result<Option<(u64, Option<u64>)>, Failure> {
    let mut machine = ViewMachine::new(machine, bound, this);
    match resolve(bound, &mut machine)? {
        BoundShape::Text { source, .. } if source.width() != 1 => Ok(None),
        BoundShape::Text { source, length } => {
            let (address, length) = text_location(source, length.as_ref(), &mut machine)?;
            if address == 0 && length != Some(0) {
                return Err(Failure::Problem(ViewProblem::Unavailable(
                    VariableUnavailableReason::ValueAccess(
                        ValueAccessUnavailableReason::NullPointer,
                    ),
                )));
            }

            Ok(Some((address, length)))
        }

        BoundShape::Value(program) => {
            let Value::Place(place) = interp::value(program, &mut machine)? else {
                return Ok(None);
            };

            Ok(machine
                .text_span(&place)?
                .map(|span| (span.address, Some(span.length))))
        }
        _ => Ok(None),
    }
}

pub fn capacity<M: Machine>(
    bound: &BoundView<M::Step>,
    machine: &mut M,
    this: M::Place,
) -> Result<Option<u64>, Failure> {
    let mut machine = ViewMachine::new(machine, bound, this.clone());
    let shape = resolve(bound, &mut machine)?;
    if let Some(field) = bound.fields.iter().find(|field| &*field.name == "capacity") {
        machine.set_variables(&[]);
        return capacity_of(&field.program, &mut machine).map(Some);
    }

    for extension in &bound.extensions {
        if let Some(field) = extension
            .fields
            .iter()
            .find(|field| &*field.name == "capacity")
        {
            let mut extended = ViewMachine::new(&mut *machine.base, extension, this);
            return capacity_of(&field.program, &mut extended).map(Some);
        }
    }

    let place = match shape {
        BoundShape::Value(program) => match interp::value(program, &mut machine)? {
            Value::Place(place) => place,
            _ => return Ok(None),
        },
        BoundShape::Dynamic { pointer, ty } => dynamic_place(pointer, ty, &mut machine)?,
        _ => return Ok(None),
    };

    Ok(machine.presented_capacity(&place)?)
}

fn capacity_of<M: Machine>(
    program: &ViewProgram<M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<u64, Failure> {
    let Value::Int(integer) = interp::scalar(interp::value(program, machine)?) else {
        return Err(refused("its `capacity` field is not an integer"));
    };

    let value = integer.value();

    value
        .to_u128()
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| refused(format!("its capacity is {value}")))
}

pub fn entry_place<M: Machine>(
    bound: &BoundView<M::Step>,
    machine: &mut M,
    this: M::Place,
    key: &Key,
    checkpoints: &mut Checkpoints,
) -> Result<Option<M::Place>, Failure> {
    let mut machine = ViewMachine::new(machine, bound, this);
    let shape = resolve(bound, &mut machine)?;

    if let BoundShape::Value(program) = shape {
        let Value::Place(place) = interp::value(program, &mut machine)? else {
            return Err(refused("the view computes the value it presents"));
        };

        return Ok(machine.presented_entry(&place, key)?);
    }

    let BoundShape::Map {
        scan,
        key: key_program,
        value,
    } = shape
    else {
        return Err(refused(if matches!(shape, BoundShape::Sequence { .. }) {
            "a sequence's elements are indexed by position"
        } else {
            "the view presents no map"
        }));
    };

    let declared = declared_length(scan, &mut machine)?;
    let Some(mut walk) = Walk::at(scan, declared, 0, &mut machine, checkpoints)? else {
        return Ok(None);
    };

    let mut unreadable = None;

    while walk.next(&mut machine, checkpoints)?.is_some() {
        let matched = if let Key::Tuple(items) = key {
            tuple_key_matches(items, key_program, &mut machine)
        } else {
            let candidate = element(key_program, &mut machine)?;
            key.matches(&candidate)
        };

        match matched {
            Ok(true) => {
                return match interp::value(value, &mut machine)? {
                    Value::Place(place) => Ok(Some(place)),
                    _ => Err(refused("the view computes its values, which have no place")),
                };
            }
            Ok(false) => {}
            Err(Stop::Missing(state)) => {
                unreadable.get_or_insert(Stop::Missing(state));
            }
            Err(stop) => return Err(stop.into()),
        }
    }

    unreadable.map_or_else(|| Ok(None), |stop| Err(stop.into()))
}

fn tuple_key_matches<M: Machine>(
    key: &[Key],
    key_program: &ViewProgram<M::Step>,
    machine: &mut ViewMachine<'_, M>,
) -> Result<bool, Stop> {
    let place = match interp::value(key_program, machine) {
        Ok(Value::Place(place)) => place,
        Ok(_) => {
            return Err(unsupported(
                "the view computes its keys, whose elements have no places",
            ));
        }
        Err(Stop::Refused(refusal)) => {
            return Err(Stop::missing(VariableState::Malformed(
                microscope_core::VariableMalformedReason {
                    kind: microscope_core::VariableMalformedKind::InvalidExpression,
                    description: refusal.message.into(),
                },
            )));
        }
        Err(stop) => return Err(stop),
    };

    microscope_expr::eval::target::tuple_matches(key, &place, machine, &mut |machine, at| {
        machine.present(at)
    })
}

fn read_bytes<M: Machine>(
    machine: &mut M,
    address: u64,
    length: Option<u64>,
) -> Result<TextSummary, Failure> {
    let limit = TextSummary::MAX_BYTES as u64;
    let wanted = length.map_or(limit, |length| length.min(limit));
    let mut bytes = Vec::new();
    let stopped = loop {
        let read = bytes.len() as u64;
        if read == wanted {
            break None;
        }

        let Some(next) = address.checked_add(read) else {
            break None;
        };

        let size = (PAGE_SIZE - next % PAGE_SIZE).min(wanted - read);
        let chunk = match machine.read(next, usize::try_from(size).unwrap_or(usize::MAX)) {
            Ok(chunk) => chunk,
            Err(Stop::Missing(state)) => {
                break Some(match *state {
                    VariableState::Unavailable(VariableUnavailableReason::InspectionLimit(
                        exhaustion,
                    )) => TextCompletion::Limited { length, exhaustion },
                    _ => TextCompletion::Unreadable {
                        address: microscope_core::VirtualAddress::new(next),
                    },
                });
            }
            Err(stop) => return Err(stop.into()),
        };

        if length.is_none()
            && let Some(position) = chunk.iter().position(|byte| *byte == 0)
        {
            bytes.extend(chunk.iter().take(position));
            return Ok(TextSummary {
                extent: None,
                bytes: bytes.into(),
                completion: TextCompletion::Complete,
            });
        }

        bytes.extend_from_slice(&chunk);
    };

    let completion = match (stopped, length) {
        (Some(completion), _) => completion,
        (None, Some(length)) if bytes.len() as u64 == length => TextCompletion::Complete,
        (None, length) => TextCompletion::Truncated { length },
    };

    Ok(TextSummary {
        extent: None,
        bytes: bytes.into(),
        completion,
    })
}
