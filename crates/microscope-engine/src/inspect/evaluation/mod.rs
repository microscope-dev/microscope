use crate::inspect::{ProcessView, TargetView};
use std::cell::{Cell, OnceCell};
use std::fmt;
use std::sync::Arc;

use crate::debug_info::{Located, ObjectKey, PlannedStep};
use crate::eval::Evaluation;
use crate::eval::bind::{Mode, bind};
use crate::eval::error::ErrorKind;
use crate::eval::interp::{Failure, Outcome, run};
use crate::eval::syntax::{Expression, Span};
use crate::eval::target::{Refusal, Register, StepKind, Stop};

use crate::eval::types::type_info;
use crate::inspection::InspectionBudget;
use crate::protocol::{DebuggerEvent, StopId};
use crate::{
    Error, InspectedValue, ModuleId, Result, StackFrameId, TypeId, TypeInfo, VirtualAddress,
};

use crate::inspect::frames::{ResolvedFrame, StackRoot};
use crate::inspect::inspection::validate_inspection_limits;

use crate::target::traits::TargetRead;

mod machine;
mod scope;
pub use machine::*;
pub use scope::*;

#[derive(Debug, Clone, Copy)]
pub struct StopObject {
    pub module: ModuleId,
    pub key: ObjectRef,

    pub local: bool,
}

#[derive(Debug, Clone, Copy)]
pub enum ObjectRef {
    /// One the debug information describes.
    Data(ObjectKey),

    /// A variable a suspended async frame keeps in its future, or the future itself.
    Saved { ty: TypeId, address: VirtualAddress },

    Interpreted {
        runtime: crate::RuntimeId,
        frame: crate::runtime_model::InterpretedFrameRef,
        name: crate::runtime_model::InterpretedName,
    },
}

impl StopObject {
    pub const fn interpreted_variable(
        &self,
    ) -> Option<(
        crate::RuntimeId,
        crate::runtime_model::InterpretedFrameRef,
        u32,
    )> {
        match self.key {
            ObjectRef::Interpreted {
                runtime,
                frame,
                name: crate::runtime_model::InterpretedName::Variable(slot),
            } => Some((runtime, frame, slot)),
            _ => None,
        }
    }

    pub const fn global(module: ModuleId, key: ObjectKey) -> Self {
        Self {
            module,
            key: ObjectRef::Data(key),
            local: false,
        }
    }

    pub const fn interpreted(
        module: ModuleId,
        runtime: crate::RuntimeId,
        frame: crate::runtime_model::InterpretedFrameRef,
        name: crate::runtime_model::InterpretedName,
    ) -> Self {
        Self {
            module,
            key: ObjectRef::Interpreted {
                runtime,
                frame,
                name,
            },
            local: true,
        }
    }
}

#[derive(Clone)]
pub enum StopStep {
    Provider { module: ModuleId, step: PlannedStep },

    Element(Arc<ViewBound>),

    Entry(Arc<ViewBound>),

    Presented(Arc<ViewBound>),

    Global(StopObject),

    Attribute(Arc<str>),

    Item,
}

pub type ViewBound = crate::view::bind::BoundView<StopStep>;

impl fmt::Debug for StopStep {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Provider { module, .. } => write!(formatter, "StopStep({module:?})"),
            Self::Element(bound) => write!(formatter, "StopStep(element of {})", bound.view.header),
            Self::Entry(bound) => write!(formatter, "StopStep(entry of {})", bound.view.header),
            Self::Presented(bound) => {
                write!(formatter, "StopStep(presented by {})", bound.view.header)
            }
            Self::Global(object) => write!(formatter, "StopStep(global {object:?})"),
            Self::Attribute(name) => write!(formatter, "StopStep(attribute {name})"),
            Self::Item => write!(formatter, "StopStep(item)"),
        }
    }
}

pub fn plan_interpreted(step: StepKind<'_>) -> std::result::Result<StopStep, Refusal> {
    match step {
        StepKind::Member(name) => Ok(StopStep::Attribute(name.into())),
        StepKind::Entry => Ok(StopStep::Item),
        _ => Err(Refusal::new(
            ErrorKind::Type,
            "an interpreter's object has attributes and items",
        )),
    }
}

#[derive(Debug, Clone)]
pub struct StopPlace {
    pub module: ModuleId,
    pub located: Located,
}

#[derive(Debug, Clone)]
pub enum Place {
    Native(StopPlace),

    Interpreted {
        runtime: crate::RuntimeId,
        object: crate::runtime_model::InterpretedHandle,
    },

    Computed {
        runtime: crate::RuntimeId,
        value: crate::runtime_model::InterpretedComputed,
    },
}

impl From<StopPlace> for Place {
    fn from(place: StopPlace) -> Self {
        Self::Native(place)
    }
}

impl Place {
    pub fn native(&self) -> std::result::Result<&StopPlace, Stop> {
        match self {
            Self::Native(place) => Ok(place),
            Self::Interpreted { .. } | Self::Computed { .. } => Err(Stop::Failed(Error::internal(
                "the binder gives an interpreter's object no native operation",
            ))),
        }
    }
}

pub enum Evaluated {
    Done(Box<Evaluation>),

    Write {
        target: StopPlace,
        bytes: Vec<u8>,
        whole: bool,
        span: Span,
    },

    WriteRegister {
        register: Register,
        bytes: Vec<u8>,
        span: Span,
    },

    WriteDynamic {
        target: Option<StopObject>,
        value: crate::eval::interp::Assigned<Place>,
        span: Span,
    },
}

pub enum Assigning {
    Made(Box<Evaluation>, Option<DebuggerEvent>),
    Running,
}

pub fn failure(failure: Failure) -> Error {
    match failure {
        Failure::Expression(error) => Error::Expression(error),
        Failure::Debugger(error) => error,
    }
}

pub fn evaluate<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    root: &StackRoot,
    frame: StackFrameId,
    expression: &Expression,
    mode: Mode,
    limits: crate::InspectionLimits,
) -> Result<Evaluation> {
    match run_expression(view, stop_id, root, frame, expression, mode, limits)? {
        Evaluated::Done(evaluation) => Ok(*evaluation),
        Evaluated::Write { span, .. }
        | Evaluated::WriteRegister { span, .. }
        | Evaluated::WriteDynamic { span, .. } => {
            Err(Error::Expression(crate::ExpressionError::new(
                ErrorKind::Mode,
                span,
                "this process's state cannot be changed",
            )))
        }
    }
}

pub fn run_expression<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    root: &StackRoot,
    frame: StackFrameId,
    expression: &Expression,
    mode: Mode,
    limits: crate::InspectionLimits,
) -> Result<Evaluated> {
    validate_inspection_limits(limits)?;
    let process = view.stopped_root(stop_id, root)?;
    let resolved = crate::inspect::frames::resolve_frame(view, process, root, frame)?;
    let scope = frame_for(view, process, stop_id, root, &resolved);
    let _span = crate::span!("eval expression");
    let program = bind(expression, &scope, mode).map_err(Error::Expression)?;
    let mut budget = InspectionBudget::new(limits);

    let mut machine = StopMachine::new(&scope, &mut budget, mode == Mode::Read);
    let outcome = run(&program, &mut machine);
    record!("evaluate `{}`: {outcome:?}", expression.text());

    Ok(match outcome.map_err(failure)? {
        Outcome::Value { value, cause } => {
            Evaluated::Done(Box::new(Evaluation::Value { value, cause }))
        }
        Outcome::Range { base, start, end } => Evaluated::Done(Box::new(Evaluation::Range(
            crate::inspect::inspection::range_page(view, stop_id, &base, start, end, &mut budget)?,
        ))),
        Outcome::Assign {
            target,
            bytes,
            whole,
            span,
        } => Evaluated::Write {
            target: match target {
                Place::Native(target) => target,
                Place::Interpreted { .. } | Place::Computed { .. } => {
                    return Err(Error::internal("an interpreter's object is assigned"));
                }
            },
            bytes,
            whole,
            span,
        },
        Outcome::AssignRegister {
            register,
            bytes,
            span,
        } => Evaluated::WriteRegister {
            register,
            bytes,
            span,
        },
        Outcome::AssignDynamic { value, span } => Evaluated::WriteDynamic {
            target: program.assigned_object().copied(),
            value,
            span,
        },
    })
}

pub fn expression_type<P: TargetRead>(
    view: &TargetView<'_, P>,
    stop_id: StopId,
    root: &StackRoot,
    frame: StackFrameId,
    expression: &Expression,
) -> Result<TypeInfo> {
    let process = view.stopped_root(stop_id, root)?;
    let resolved = crate::inspect::frames::resolve_frame(view, process, root, frame)?;
    let scope = frame_for(view, process, stop_id, root, &resolved);
    let program = bind(expression, &scope, Mode::Read).map_err(Error::Expression)?;
    if matches!(program.result(), crate::eval::types::Ty::Dynamic) {
        let mut budget = InspectionBudget::new(crate::InspectionLimits::default());
        let mut machine = StopMachine::new(&scope, &mut budget, true);
        if let Outcome::Value {
            value:
                InspectedValue {
                    type_info: Some(type_info),
                    ..
                },
            ..
        } = run(&program, &mut machine).map_err(failure)?
        {
            return Ok(type_info);
        }
    }

    Ok(type_info(&scope, program.result()))
}

pub fn frame_for<'a, P: TargetRead>(
    view: &TargetView<'a, P>,
    process: &ProcessView<'a>,
    stop_id: StopId,
    root: &'a StackRoot,
    resolved: &'a ResolvedFrame,
) -> Frame<'a, P> {
    Frame {
        view: *view,
        process: *process,
        root,
        stop_id,
        resolved,
        code: crate::inspect::inspection::frame_scope(view, resolved),
        registers: OnceCell::new(),
        charges: Cell::new(0),
        call: root
            .thread()
            .and_then(|pid| process.threads.reason(pid))
            .and_then(call_values),
    }
}
