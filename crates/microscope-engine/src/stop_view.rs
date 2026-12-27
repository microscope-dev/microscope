use std::path::PathBuf;
use std::sync::Arc;

use crate::protocol::{self, Request};
use crate::{
    Backtrace, ColumnNumber, DebuggerHandle, Disassembly, DisassemblyQuery, Error, Evaluation,
    EvaluationMode, ExecutionContext, ExecutionLocation, Expression, GlobalVariableReference,
    InspectedValue, InspectionLimits, LineNumber, ProcessId, RegisterSnapshot, Result,
    SourceContext, StackFrame, StackFrameId, StepTarget, StopId, TypeInfo, Variable, VariableQuery,
    VariableSnapshot, ViewExplanation, WatchTarget,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopContext {
    pub stop: StopId,

    pub execution: ExecutionContext,

    pub frame: StackFrameId,
}

#[derive(Clone, Copy)]
pub struct StopView<'a> {
    pub(crate) handle: &'a DebuggerHandle,
    pub(crate) context: StopContext,
}

impl StopView<'_> {
    pub async fn backtrace(&self) -> Result<Backtrace> {
        let context = self.context;
        self.handle
            .request(|reply| {
                Request::Inspect(protocol::InspectRequest::Backtrace {
                    stop_id: context.stop,
                    context: context.execution,
                    reply,
                })
            })
            .await
    }

    pub async fn registers(&self) -> Result<RegisterSnapshot> {
        let context = self.context;
        self.handle
            .request(|reply| {
                Request::Inspect(protocol::InspectRequest::Registers {
                    stop_id: context.stop,
                    context: context.execution,
                    frame: context.frame,
                    reply,
                })
            })
            .await
    }

    pub async fn step_targets(&self) -> Result<Arc<[StepTarget]>> {
        let context = self.context;
        if context.frame != StackFrameId::INNERMOST {
            return Err(Error::FrameStepUnsupported(
                "only the innermost frame's line can be stepped into".into(),
            ));
        }

        self.handle
            .request(|reply| {
                Request::Inspect(protocol::InspectRequest::StepTargets {
                    stop_id: context.stop,
                    context: context.execution,
                    reply,
                })
            })
            .await
    }

    pub async fn location(&self) -> Result<ExecutionLocation> {
        let context = self.context;
        self.handle
            .request(|reply| {
                Request::Inspect(protocol::InspectRequest::StoppedLocation {
                    stop_id: context.stop,
                    context: context.execution,
                    frame: context.frame,
                    reply,
                })
            })
            .await
    }

    pub async fn source_context(&self, radius: u32) -> Result<SourceContext> {
        let (module, source) = match self.location().await {
            Ok(location) if location.image.source.is_some() => {
                (location.module, location.image.source)
            }
            Ok(location) => {
                let frame = self.selected_trace_frame().await?;
                if let Some(context) = self.recorded_source(&frame, radius).await {
                    return context;
                }
                (location.module, location.image.source)
            }
            Err(Error::FrameSuspended | Error::FrameInterpreted) => {
                let frame = self.selected_trace_frame().await?;
                if let Some(context) = self.recorded_source(&frame, radius).await {
                    return context;
                }
                (
                    frame.module.ok_or(Error::SourceLocationUnavailable)?,
                    frame.source.clone(),
                )
            }
            Err(error) => return Err(error),
        };

        self.handle.source_context_at(module, source, radius).await
    }

    async fn selected_trace_frame(&self) -> Result<StackFrame> {
        let trace = self.backtrace().await?;
        trace
            .frames
            .iter()
            .find(|frame| frame.id == self.context.frame)
            .cloned()
            .ok_or(Error::SourceLocationUnavailable)
    }

    async fn recorded_source(
        &self,
        frame: &StackFrame,
        radius: u32,
    ) -> Option<Result<SourceContext>> {
        let place = frame.recorded.as_ref()?.place.as_ref()?;
        let Some(line) = LineNumber::new(u64::from(place.line)) else {
            return Some(Err(Error::SourceLocationUnavailable));
        };
        let column = ColumnNumber::new(u64::from(place.column));
        if !place.names_file() {
            return Some(Err(Error::SourceNotAFile {
                name: Arc::clone(&place.path),
            }));
        }
        let recorded = Arc::new(PathBuf::from(&*place.path));
        Some(
            self.handle
                .source_around(recorded, line, column, radius)
                .await,
        )
    }

    pub async fn variables(&self) -> Result<VariableSnapshot> {
        self.variables_with_limits(InspectionLimits::default())
            .await
    }

    pub async fn variables_with_limits(
        &self,
        limits: InspectionLimits,
    ) -> Result<VariableSnapshot> {
        self.variable_query(VariableQuery::All, limits).await
    }

    pub async fn interpreted_globals(&self, limits: InspectionLimits) -> Result<VariableSnapshot> {
        self.variable_query(VariableQuery::InterpretedGlobals, limits)
            .await
    }

    pub async fn global_with_limits(
        &self,
        global: GlobalVariableReference,
        limits: InspectionLimits,
    ) -> Result<Variable> {
        let snapshot = self
            .variable_query(VariableQuery::Global(global), limits)
            .await?;

        snapshot
            .variables
            .first()
            .cloned()
            .ok_or_else(|| Error::VariableNotFound(global.variable.to_string()))
    }

    pub(crate) async fn variable_query(
        &self,
        query: VariableQuery,
        limits: InspectionLimits,
    ) -> Result<VariableSnapshot> {
        let context = self.context;
        self.handle
            .request(|reply| {
                Request::Inspect(protocol::InspectRequest::Variables {
                    query,
                    limits,
                    stop_id: context.stop,
                    context: context.execution,
                    frame: context.frame,
                    reply,
                })
            })
            .await
    }

    pub async fn evaluate(&self, expression: &Expression) -> Result<Evaluation> {
        self.evaluate_with(
            expression,
            EvaluationMode::Read,
            InspectionLimits::default(),
        )
        .await
    }

    pub async fn evaluate_with(
        &self,
        expression: &Expression,
        mode: EvaluationMode,
        limits: InspectionLimits,
    ) -> Result<Evaluation> {
        let context = self.context;
        let expression = expression.clone();

        self.handle
            .request(|reply| {
                Request::Inspect(protocol::InspectRequest::Evaluate {
                    expression,
                    mode,
                    limits,
                    stop_id: context.stop,
                    context: context.execution,
                    frame: context.frame,
                    reply,
                })
            })
            .await
    }

    pub async fn evaluate_call(&self, expression: &str) -> Result<crate::RuntimeEvalResult> {
        let context = self.context;
        let expression: Arc<str> = Arc::from(expression);
        self.handle
            .request(|reply| {
                Request::Control(protocol::ControlRequest::EvaluateCall {
                    stop_id: context.stop,
                    context: context.execution,
                    frame: context.frame,
                    expression,
                    reply,
                })
            })
            .await
    }

    pub async fn explain_view(&self, expression: &Expression) -> Result<ViewExplanation> {
        let context = self.context;
        let expression = expression.clone();

        self.handle
            .request(|reply| {
                Request::Inspect(protocol::InspectRequest::ExplainView {
                    expression,
                    stop_id: context.stop,
                    context: context.execution,
                    frame: context.frame,
                    reply,
                })
            })
            .await
    }

    pub async fn record_kernels(&self, expression: &Expression) -> Result<Vec<String>> {
        let context = self.context;
        let expression = expression.clone();

        self.handle
            .request(|reply| {
                Request::Inspect(protocol::InspectRequest::RecordKernels {
                    expression,
                    stop_id: context.stop,
                    context: context.execution,
                    frame: context.frame,
                    reply,
                })
            })
            .await
    }

    pub async fn expression_type(&self, expression: &Expression) -> Result<TypeInfo> {
        let context = self.context;
        let expression = expression.clone();

        self.handle
            .request(|reply| {
                Request::Inspect(protocol::InspectRequest::ExpressionType {
                    expression,
                    stop_id: context.stop,
                    context: context.execution,
                    frame: context.frame,
                    reply,
                })
            })
            .await
    }

    pub async fn inspect_with_limits(
        &self,
        expression: &Expression,
        limits: InspectionLimits,
    ) -> Result<InspectedValue> {
        match self
            .evaluate_with(expression, EvaluationMode::Read, limits)
            .await?
        {
            Evaluation::Value { value, .. } => Ok(value),
            _ => Err(Error::InvalidValueRange(
                "a range has no single value; evaluate it for its elements".into(),
            )),
        }
    }

    pub async fn resolve_watch_target(&self, expression: &Expression) -> Result<WatchTarget> {
        let context = self.context;
        let expression = expression.clone();

        self.handle
            .request(|reply| {
                Request::Control(protocol::ControlRequest::ResolveWatchTarget {
                    expression,
                    stop_id: context.stop,
                    context: context.execution,
                    frame: context.frame,
                    reply,
                })
            })
            .await
    }

    pub async fn disassemble(&self, query: DisassemblyQuery) -> Result<Disassembly> {
        let context = self.context;
        self.handle
            .request(|reply| {
                Request::Inspect(protocol::InspectRequest::Disassemble {
                    query,
                    stop_id: context.stop,
                    context: context.execution,
                    reply,
                })
            })
            .await
    }
}

#[derive(Clone, Copy)]
#[doc(hidden)]
pub struct StoppedSelection {
    pub(crate) process: ProcessId,
    pub(crate) stop: StopId,
    pub(crate) execution: ExecutionContext,
    pub(crate) frame: StackFrameId,

    pub(crate) interpreted: bool,
}
