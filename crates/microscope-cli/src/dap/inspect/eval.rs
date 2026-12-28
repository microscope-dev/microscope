//! DAP expression evaluation, variable/expression assignment, locations,
//! exception info, and REPL completions.

use std::sync::Arc;

use microscope::{ExecutionContext, StopContext, StopReason};
use microscope_engine as microscope;
use serde_json::{Map, Value, json};

use super::super::handles::{Location, Variables};
use super::super::protocol::{
    CompletionsArguments, ErrorBody, EvaluateArguments, ExceptionInfoArguments, LocationsArguments,
    SetExpressionArguments, SetVariableArguments,
};
use super::super::run::Stop;
use super::super::session::{Session, error, parse, signal_text_for};
use super::super::values::Options;
use super::{MAX_COMPLETIONS, presenter, stale};
use crate::present::{self, Item, complete};

pub(in crate::dap) async fn evaluate(
    session: &mut Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<EvaluateArguments>(arguments, "evaluate arguments")?;
    let context = match arguments.frame_id {
        Some(frame) => Some(session.frame_context(frame)?),
        None => session.stop().map(Stop::innermost),
    };

    let expression = arguments.expression.trim();
    let repl = arguments.context.as_deref() == Some("repl");
    let command = repl
        .then(|| crate::present::command_specs::line_command(expression))
        .flatten();
    let parsed = match (microscope::Expression::parse(expression), command) {
        (Ok(parsed), _) => parsed,
        (Err(_), Some(_)) => return console_line(session, expression, context).await,
        (Err(failure), None) => return Err(expression_failure(expression, &failure, repl)),
    };

    let Some(context) = context else {
        if command.is_some() {
            return console_line(session, expression, None).await;
        }

        return Err(ErrorBody::not_stopped());
    };

    let options = session.value_options(arguments.format.as_ref());
    let handle = session.target_handle()?;
    let mode = if repl {
        microscope::EvaluationMode::Assign
    } else {
        microscope::EvaluationMode::Read
    };

    let evaluation = match handle
        .at(context)
        .evaluate_with(&parsed, mode, microscope::InspectionLimits::default())
        .await
    {
        Ok(evaluation) => evaluation,
        Err(microscope::Error::Expression(failure))
            if command.is_some_and(|(_, name)| present::names_only(&failure, name)) =>
        {
            return console_line(session, expression, Some(context)).await;
        }
        Err(microscope::Error::Expression(failure)) => {
            return Err(expression_failure(expression, &failure, repl));
        }
        Err(other) => return Err(error(other)),
    };

    if parsed.assignment_target().is_some() {
        session.forget_reads();
        session.invalidate_values().await;
    }

    let whole = match (&evaluation, arguments.context.as_deref()) {
        (microscope::Evaluation::Value { value, .. }, Some("hover" | "clipboard" | "repl")) => {
            match &value.state {
                microscope::VariableState::Available {
                    presentation: Some(presentation),
                    ..
                } => presentation.detail.clone(),
                _ => None,
            }
        }
        _ => None,
    };

    let mut body = match evaluation {
        microscope::Evaluation::Value { value, .. } => session.present(
            Item {
                name: expression,
                path: Some(parsed),
                raw: false,
                type_info: value.type_info.as_ref(),
                state: &value.state,
                declaration: None,
            },
            context,
            options,
        )?,
        microscope::Evaluation::Range(page) => {
            let length = page.children.len();
            let reference = session.references.variables(Variables::Range {
                context,
                expression: parsed,
            })?;
            let mut body = Map::new();
            body.insert("value".to_owned(), format!("[<{length} elements>]").into());
            body.insert("variablesReference".to_owned(), reference.into());
            body.insert("indexedVariables".to_owned(), length.into());
            body
        }
        _ => {
            return Err(ErrorBody::new(
                "the evaluation produced an unknown kind of result",
            ));
        }
    };

    body.remove("name");
    body.remove("evaluateName");
    let value = body.remove("value").unwrap_or_default();
    let value = whole.map_or(value, |whole| whole.to_string().into());
    body.insert("result".to_owned(), value);

    Ok(Value::Object(body))
}

async fn console_line(
    session: &mut Session,
    line: &str,
    context: Option<StopContext>,
) -> Result<Value, ErrorBody> {
    let console = session.console()?;
    if let Some(context) = context {
        let handle = session.target_handle()?;
        handle
            .select_context(context.execution)
            .await
            .map_err(error)?;
        handle.select_frame(context.frame).await.map_err(error)?;
    }

    let output = console
        .console(line)
        .await
        .map_err(|error| ErrorBody::new(format!("{error:#}")))?
        .ok_or_else(|| ErrorBody::new(format!("'{line}' is not a command")))?;

    if crate::present::command_specs::line_command(line).is_some_and(|(spec, _)| {
        matches!(
            spec.command,
            crate::present::command_specs::Command::Set
                | crate::present::command_specs::Command::Call
        )
    }) {
        session.forget_reads();
        session.invalidate_values().await;
    }

    Ok(json!({"result": output, "variablesReference": 0}))
}

#[expect(
    clippy::indexing_slicing,
    reason = "the body is a JSON object built here, and indexing an object by key inserts"
)]
pub(in crate::dap) fn locations(session: &Session, arguments: Value) -> Result<Value, ErrorBody> {
    let arguments = parse::<LocationsArguments>(arguments, "locations arguments")?;
    let reference = arguments.location_reference;
    let (image, location) = match session
        .references
        .location_of(reference)
        .ok_or_else(|| stale("location", reference))?
    {
        Location::Code(address) => {
            let code = session.code();
            let entry = code.function_entry(microscope::VirtualAddress::new(*address));
            let (image, address) = entry.ok_or_else(|| {
                ErrorBody::new(format!("no loaded module has code at {address:#x}"))
            })?;
            let located = image.locate(address);
            let location = located
                .function
                .and_then(|function| function.declaration)
                .or(located.source)
                .ok_or_else(|| {
                    ErrorBody::new(format!(
                        "the code at {:#x} has no source location",
                        address.get()
                    ))
                })?;
            (Arc::clone(image), location)
        }
        Location::Declared { module, location } => (
            session
                .loaded_image(*module)
                .ok_or_else(|| ErrorBody::new("the module is no longer loaded"))?,
            location.clone(),
        ),
    };

    let file = image
        .source_file(location.file)
        .ok_or_else(|| ErrorBody::new("the source file is missing from its module"))?;
    let path = session.local_path(&file.path);
    let mut body = json!({
        "source": super::super::sources::source_json(&path),
        "line": session.line_to_client(location.line.get()),
    });

    if let Some(column) = location.column {
        body["column"] = session.column_to_client(column.get()).into();
    }

    Ok(body)
}

#[expect(
    clippy::indexing_slicing,
    reason = "the body is a JSON object built here, and indexing an object by key inserts"
)]
pub(in crate::dap) fn exception_info(
    session: &Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<ExceptionInfoArguments>(arguments, "exceptionInfo arguments")?;
    let stop = session.current_stop()?;
    let context = session.thread_ids.context(arguments.thread_id)?;
    if context != stop.context && context != ExecutionContext::Thread(stop.thread) {
        return Err(ErrorBody::new(format!(
            "thread {} did not cause the stop",
            arguments.thread_id
        )));
    }

    let target_os = session
        .target_handle()
        .map_or(microscope_engine::backend::HOST_OS, |h| h.target_os());
    let (id, description) = match &stop.reason {
        StopReason::Exception(info)
        | StopReason::CoreDump {
            exception: Some(info),
        } => (
            signal_text_for(target_os, info.code),
            info.description.to_string(),
        ),
        StopReason::CoreDump { exception: None } => (
            "core dump".to_owned(),
            "the core dump records no signal".to_owned(),
        ),
        StopReason::Exec { followed: true } => (
            "exec".to_owned(),
            "the process executed a program".to_owned(),
        ),
        StopReason::Exec { followed: false } => (
            "exec".to_owned(),
            "the process executed a program microscope cannot load".to_owned(),
        ),
        StopReason::Unclassifiable { description } => {
            ("unclassifiable stop".to_owned(), description.to_string())
        }
        StopReason::WatchpointArmFailed { description, .. } => {
            ("watchpoint failure".to_owned(), description.to_string())
        }
        StopReason::Syscall(stop) => (
            "system call".to_owned(),
            crate::present::syscalls::caught(stop),
        ),
        StopReason::LanguageException(exception) => {
            let id = super::super::session::language_exception_text(exception.kind).to_owned();
            let mut body = json!({
                "exceptionId": id,
                "description": exception.message.as_ref(),
                "breakMode": if exception.kind == microscope::LanguageExceptionKind::Raised {
                    "always"
                } else {
                    "unhandled"
                },
                "details": {"message": exception.message.as_ref(), "typeName": id},
            });
            if let Some(value) = &exception.value {
                body["details"]["evaluateName"] = value.as_ref().into();
            }

            return Ok(body);
        }
        StopReason::ProgramBreakpoint {
            address: Some(address),
        } => (
            "program breakpoint".to_owned(),
            format!("the program executed a breakpoint instruction at {address}"),
        ),
        _ => return Err(ErrorBody::new("the stop was not caused by an exception")),
    };

    Ok(json!({
        "exceptionId": id,
        "description": description,
        "breakMode": "always",
        "details": {"message": description, "typeName": id},
    }))
}

pub(in crate::dap) async fn set_variable(
    session: &mut Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<SetVariableArguments>(arguments, "setVariable arguments")?;
    session.current_stop()?;
    let (context, path) = session
        .references
        .child_path(arguments.variables_reference, &arguments.name)
        .ok_or_else(|| {
            ErrorBody::new(format!(
                "{} cannot be changed: it has no name the debugger can evaluate",
                arguments.name
            ))
        })?;
    let options = session.value_options(arguments.format.as_ref());
    let register = matches!(
        session
            .references
            .variables_of(arguments.variables_reference),
        Some(Variables::Registers { .. })
    );
    let mut set = assign(
        session,
        context,
        &arguments.name,
        path,
        &arguments.value,
        options,
    )
    .await?;

    if register
        && let Some(object) = set.as_object_mut()
        && let Some(value) = object
            .get("value")
            .and_then(Value::as_str)
            .and_then(|value| value.parse::<u64>().ok())
    {
        let bits = object
            .get("type")
            .and_then(Value::as_str)
            .and_then(|kind| kind.strip_prefix('u')?.parse::<usize>().ok())
            .unwrap_or(64);
        object.insert(
            "value".into(),
            format!("{value:#0width$x}", width = bits / 4 + 2).into(),
        );
    }

    Ok(set)
}

pub(in crate::dap) async fn set_expression(
    session: &mut Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<SetExpressionArguments>(arguments, "setExpression arguments")?;
    let stop = session.current_stop()?;
    let context = match arguments.frame_id {
        Some(frame) => session.frame_context(frame)?,
        None => stop.innermost(),
    };

    let expression = arguments.expression.trim();
    let parsed = microscope::Expression::parse(expression)
        .map_err(|failure| error(microscope::Error::Expression(failure)))?;
    let options = session.value_options(arguments.format.as_ref());

    assign(
        session,
        context,
        expression,
        parsed,
        &arguments.value,
        options,
    )
    .await
}

async fn assign(
    session: &mut Session,
    context: StopContext,
    name: &str,
    path: microscope::Expression,
    value: &str,
    options: Options,
) -> Result<Value, ErrorBody> {
    let handle = session.target_handle()?;
    let assignment = microscope::Expression::parse(&format!("{path} = {value}"))
        .map_err(|failure| error(microscope::Error::Expression(failure)))?;
    let evaluation = handle
        .at(context)
        .evaluate_with(
            &assignment,
            microscope::EvaluationMode::Assign,
            microscope::InspectionLimits::default(),
        )
        .await
        .map_err(error)?;
    let microscope::Evaluation::Value {
        value: assigned, ..
    } = evaluation
    else {
        return Err(ErrorBody::new("the assignment produced no value"));
    };

    session.forget_reads();
    let mut body = session.present(
        Item {
            name,
            path: Some(path),
            raw: false,
            type_info: assigned.type_info.as_ref(),
            state: &assigned.state,
            declaration: None,
        },
        context,
        options,
    )?;

    for key in ["name", "evaluateName", "presentationHint"] {
        body.remove(key);
    }

    session.invalidate_values().await;
    Ok(Value::Object(body))
}

pub(in crate::dap) async fn completions(
    session: &mut Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<CompletionsArguments>(arguments, "completions arguments")?;

    let column = usize::try_from(arguments.column).unwrap_or(0);
    let offset = if session.support().columns_start_at1 {
        column.saturating_sub(1)
    } else {
        column
    };

    let typed = arguments
        .text
        .char_indices()
        .nth(offset)
        .map_or(arguments.text.as_str(), |(index, _)| {
            &arguments.text[..index]
        });
    let context = match arguments.frame_id {
        Some(frame) => session.references.frame_context(frame),
        None => session.stop().map(Stop::innermost),
    };

    let (completing, partial, start) = complete::completing(typed);
    let command = typed.split_whitespace().next().unwrap_or_default();
    let variables = match (context, completing) {
        (Some(context), complete::Completing::Name { .. }) => {
            session.frame_variables(context).await.ok()
        }
        _ => None,
    };

    let handle = session.target_handle().ok();
    let code = session.code();
    let candidates = match &handle {
        Some(handle) => {
            complete::candidates(
                &presenter(handle, &code, Options::default()),
                completing,
                partial,
                command,
                context,
                variables.as_deref(),
            )
            .await
        }
        None => Vec::new(),
    };

    let start = u64::try_from(typed[..start].chars().count()).unwrap_or(0)
        + u64::from(session.support().columns_start_at1);
    let length = partial.chars().count();
    let targets = complete::matching(candidates, partial, MAX_COMPLETIONS)
        .into_iter()
        .map(|(label, kind)| {
            json!({
                "label": label,
                "type": kind,
                "start": start,
                "length": length,
            })
        })
        .collect::<Vec<_>>();

    Ok(json!({"targets": targets}))
}

fn expression_failure(
    text: &str,
    failure: &microscope::ExpressionError,
    console: bool,
) -> ErrorBody {
    if console {
        ErrorBody::new(crate::present::format::expression_error(text, failure))
    } else {
        error(microscope::Error::Expression(failure.clone()))
    }
}
