use std::path::{Path, PathBuf};
use std::sync::Arc;

use microscope_engine::{BreakpointSpec, Error, LineNumber, VirtualAddress};
use serde_json::{Value, json};

use super::super::breakpoints::{Breakpoints, Change, Entry, Group, Key, Placement, State, Want};
use super::super::protocol::{
    self, ErrorBody, SetBreakpointsArguments, SetExceptionBreakpointsArguments,
    SetFunctionBreakpointsArguments,
};
use super::super::signals::Selection;
use super::super::sources::source_json;
use super::Session;
use super::types::{Closed, Owner, error, parse};

pub(super) async fn set_breakpoints(
    session: &mut Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<SetBreakpointsArguments>(arguments, "setBreakpoints arguments")?;
    let path = arguments.source.path.ok_or_else(|| {
        ErrorBody::new("breakpoints need a source with a path; source references are not supported")
    })?;
    let lines_start_at1 = session.support().lines_start_at1;
    let to_line = |line: i64| -> Key {
        let from_one = if lines_start_at1 {
            line
        } else {
            line.saturating_add(1)
        };

        match u64::try_from(from_one) {
            Ok(from_one) if from_one > 0 => Key::Line(from_one),
            _ => Key::Invalid(format!("line {line} does not exist")),
        }
    };

    let wants = match (arguments.breakpoints, arguments.lines) {
        (Some(breakpoints), _) => breakpoints
            .into_iter()
            .map(|breakpoint| {
                Want::new(
                    to_line(breakpoint.line),
                    breakpoint.condition,
                    breakpoint.hit_condition,
                    breakpoint.log_message,
                )
            })
            .collect(),
        (None, Some(lines)) => lines
            .into_iter()
            .map(|line| Want::at(to_line(line)))
            .collect(),
        (None, None) => Vec::new(),
    };

    replace_group(session, Group::Source(PathBuf::from(path)), wants).await
}

pub(super) async fn set_function_breakpoints(
    session: &mut Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments =
        parse::<SetFunctionBreakpointsArguments>(arguments, "setFunctionBreakpoints arguments")?;
    let wants = arguments
        .breakpoints
        .into_iter()
        .map(|breakpoint| {
            Want::new(
                Key::Function(breakpoint.name.trim().to_owned()),
                breakpoint.condition,
                breakpoint.hit_condition,
                None,
            )
        })
        .collect();
    replace_group(session, Group::Functions, wants).await
}

pub(super) async fn set_instruction_breakpoints(
    session: &mut Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<protocol::SetInstructionBreakpointsArguments>(
        arguments,
        "setInstructionBreakpoints arguments",
    )?;
    let wants = arguments
        .breakpoints
        .into_iter()
        .map(|breakpoint| {
            let key = protocol::address(&breakpoint.instruction_reference)
                .and_then(|address| protocol::offset(address, breakpoint.offset))
                .map_or_else(
                    || {
                        Key::Invalid(format!(
                            "invalid instruction reference '{}' with offset {}",
                            breakpoint.instruction_reference,
                            breakpoint.offset.unwrap_or(0)
                        ))
                    },
                    Key::Instruction,
                );
            Want::new(key, breakpoint.condition, breakpoint.hit_condition, None)
        })
        .collect();
    replace_group(session, Group::Instructions, wants).await
}

async fn replace_group(
    session: &mut Session,
    group: Group,
    wants: Vec<Want>,
) -> Result<Value, ErrorBody> {
    let entries = super::super::breakpoints::replace_group(session, group.clone(), wants).await?;
    let body = entries
        .iter()
        .map(|entry| breakpoint_json(session, &group, entry))
        .collect::<Vec<_>>();

    Ok(json!({"breakpoints": body}))
}

pub(super) async fn resolve_unresolved(session: &mut Session) -> Result<(), Closed> {
    for (group, entry) in session.breakpoints.unresolved() {
        let state = super::super::breakpoints::resolve(session, &group, &entry.want).await;
        let entry = Entry { state, ..entry };
        session.breakpoints.replace(&group, entry.clone());
        session.client
            .event(
                "breakpoint",
                json!({"reason": "changed", "breakpoint": breakpoint_json(session, &group, &entry)}),
            )
            .await?;
    }

    Ok(())
}

pub(super) async fn sync_breakpoints(session: &mut Session) -> Result<(), Closed> {
    let Some(handle) = session.handle().cloned() else {
        return Ok(());
    };

    let Ok(snapshot) = handle.snapshot().await else {
        return Ok(());
    };

    for change in session.breakpoints.sync(&snapshot.breakpoints) {
        let (reason, mut entry) = match change {
            Change::New(entry) => ("new", entry),
            Change::Removed(entry) => ("removed", entry),
        };

        if reason == "new"
            && let Some(core) = snapshot
                .breakpoints
                .iter()
                .find(|core| Some(core.id) == entry.breakpoint())
        {
            entry.state = state_of(session, core).await;
            session.breakpoints.replace(&Group::Console, entry.clone());
        }

        session.client
            .event(
                "breakpoint",
                json!({"reason": reason, "breakpoint": breakpoint_json(session, &Group::Console, &entry)}),
            )
            .await?;
    }

    for (group, entry) in session.breakpoints.owned_entries() {
        let Some(core) = snapshot
            .breakpoints
            .iter()
            .find(|core| Some(core.id) == entry.breakpoint())
        else {
            continue;
        };

        let state = state_of(session, core).await;
        if state == entry.state {
            continue;
        }

        let entry = Entry { state, ..entry };
        session.breakpoints.replace(&group, entry.clone());
        session.client
            .event(
                "breakpoint",
                json!({"reason": "changed", "breakpoint": breakpoint_json(session, &group, &entry)}),
            )
            .await?;
    }

    Ok(())
}

pub(super) async fn state_of(
    session: &mut Session,
    breakpoint: &microscope_engine::Breakpoint,
) -> State {
    if !breakpoint.enabled {
        let mut resolved = placement(session, breakpoint).await;
        if resolved.source.is_none() && resolved.address.is_none() {
            resolved = placement_from_spec(session, &breakpoint.spec);
        }
        return State::Disabled {
            breakpoint: breakpoint.id,
            placement: resolved,
        };
    }

    if breakpoint.ready_locations().next().is_none() {
        return State::Pending {
            breakpoint: breakpoint.id,
            placement: placement_from_spec(session, &breakpoint.spec),
            message: crate::present::breakpoints::pending_message(breakpoint).unwrap_or_else(|| format!(
                "no loaded module has code for {}; the breakpoint resolves when one that does loads",
                breakpoint.spec
            )),
        };
    }

    let placement = placement(session, breakpoint).await;
    let message = crate::present::breakpoints::pending_message(breakpoint).or_else(|| {
        (placement.source.is_none() && placement.address.is_none())
            .then(|| breakpoint.spec.to_string())
    });

    State::Resolved {
        breakpoint: breakpoint.id,
        placement,
        message,
    }
}

fn placement_from_spec(session: &Session, spec: &BreakpointSpec) -> Placement {
    match spec {
        BreakpointSpec::Source { path, line } => Placement {
            source: Some((resolve_script_path(session, path), line.get())),
            address: None,
        },
        BreakpointSpec::Address(address) => Placement {
            source: None,
            address: Some(address.get()),
        },
        BreakpointSpec::Function(_) | BreakpointSpec::FileFunction { .. } => Placement::default(),
    }
}

fn resolve_script_path(session: &Session, path: &Path) -> PathBuf {
    if path.is_absolute() {
        return session.local_path(path);
    }
    if let Some(loaded) = &session.loaded_sources
        && let Some(matched) = loaded.find_script_path(path)
    {
        return matched.clone();
    }
    if let Some(base) = session
        .working_directory()
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
    {
        let candidate = base.join(path);
        if candidate.is_file() {
            return std::fs::canonicalize(&candidate).unwrap_or(candidate);
        }
    }
    session.local_path(path)
}

async fn resolve_managed_script_path(
    session: &Session,
    handle: &microscope_engine::DebuggerHandle,
    path: &Path,
) -> PathBuf {
    if path.is_absolute() || session.loaded_sources.is_some() {
        return resolve_script_path(session, path);
    }
    if let Ok(loaded) = handle.loaded_scripts().await
        && let Some(matched) = loaded
            .iter()
            .map(|script| session.local_path(Path::new(&**script)))
            .filter(|script| script.ends_with(path))
            .min_by_key(|script| crate::dap::sources::classify_script(script))
    {
        return matched;
    }
    resolve_script_path(session, path)
}

async fn placement(session: &mut Session, breakpoint: &microscope_engine::Breakpoint) -> Placement {
    let Some(handle) = session.handle().cloned() else {
        return Placement::default();
    };

    let Some(first) = breakpoint.ready_locations().next() else {
        return Placement::default();
    };

    let (image, address, virtual_address) = match (&first.location, first.library) {
        (microscope_engine::BreakpointLocation::Image(address), _) => {
            (handle.module_image(), *address, None)
        }

        (microscope_engine::BreakpointLocation::Managed(managed), _) => {
            return Placement {
                source: match &managed.place {
                    microscope_engine::ManagedPlace::Line { path, line } => Some((
                        resolve_managed_script_path(session, &handle, Path::new(&**path)).await,
                        u64::from(*line),
                    )),
                    microscope_engine::ManagedPlace::Function { .. } => None,
                },
                address: None,
            };
        }
        (microscope_engine::BreakpointLocation::Virtual(address), Some(library)) => {
            let bias = handle.loaded_modules().await.ok().and_then(|snapshot| {
                snapshot
                    .modules
                    .iter()
                    .find(|record| record.module.id == library)
                    .map(|record| record.module.load_bias)
            });
            match (session.image(library).await, bias) {
                (Some(image), Some(bias)) => {
                    (image, bias.wrapping_unload(*address), Some(*address))
                }
                _ => {
                    return Placement {
                        source: None,
                        address: Some(address.get()),
                    };
                }
            }
        }
        (microscope_engine::BreakpointLocation::Virtual(address), None) => {
            return Placement {
                source: None,
                address: Some(address.get()),
            };
        }
    };

    let source = image.source_location(address).and_then(|location| {
        let file = image.source_file(location.file)?;
        let line = match &breakpoint.spec {
            BreakpointSpec::Source { path, line } => image
                .source_file_matching(path)
                .ok()
                .and_then(|file| image.breakpoint_line(file.id, *line))
                .unwrap_or(location.line),
            _ => location.line,
        };

        Some((session.local_path(&file.path), line.get()))
    });

    Placement {
        source,
        address: virtual_address.map(microscope_engine::VirtualAddress::get),
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "the body is a JSON object built here, and indexing an object by key inserts"
)]
fn breakpoint_json(session: &Session, group: &Group, entry: &Entry) -> Value {
    let mut body = json!({"id": entry.id});
    let (message, reason, placement) = match &entry.state {
        State::Resolved {
            placement, message, ..
        } => {
            body["verified"] = true.into();
            if let Some(message) = message {
                body["message"] = message.clone().into();
            }
            if let Some((path, line)) = &placement.source {
                body["line"] = session.line_to_client(*line).into();
                body["source"] = match group {
                    Group::Source(client) => source_json(client),
                    _ => source_json(path),
                };
            }

            if let Some(address) = placement.address {
                body["instructionReference"] = format!("{address:#x}").into();
            }

            return body;
        }
        State::Pending {
            placement, message, ..
        } => (message.clone(), Some("pending"), Some(placement)),
        State::Disabled {
            breakpoint,
            placement,
        } => (
            format!("disabled; enable {breakpoint} in the debug console"),
            None,
            Some(placement),
        ),
        State::Unresolved { message, pending } => (
            message.clone(),
            Some(if *pending { "pending" } else { "failed" }),
            None,
        ),
    };

    body["verified"] = false.into();
    body["message"] = message.into();
    if let Some(reason) = reason {
        body["reason"] = reason.into();
    }

    if let (Group::Source(client), Key::Line(line)) = (group, &entry.want.key) {
        body["line"] = session.line_to_client(*line).into();
        body["source"] = source_json(client);
    } else if let Some(placement) = placement {
        if let Some((path, line)) = &placement.source {
            body["line"] = session.line_to_client(*line).into();
            body["source"] = source_json(path);
        }
        if let Some(address) = placement.address {
            body["instructionReference"] = format!("{address:#x}").into();
        }
    }

    body
}

pub(super) async fn remove_console_breakpoint(
    session: &Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<protocol::RemoveBreakpointArguments>(
        arguments,
        "microscope/removeBreakpoint arguments",
    )?;
    let breakpoint = session
        .breakpoints
        .console_breakpoint(arguments.id)
        .ok_or_else(|| {
            ErrorBody::new(format!(
                "breakpoint {} is not a console breakpoint",
                arguments.id
            ))
        })?;
    let handle = session.target_handle()?;
    match handle.remove_breakpoint(breakpoint).await {
        Ok(_) | Err(Error::BreakpointNotFound(_)) => Ok(json!({})),
        Err(err) => Err(error(err)),
    }
}

pub(super) async fn set_exception_breakpoints(
    session: &mut Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments =
        parse::<SetExceptionBreakpointsArguments>(arguments, "setExceptionBreakpoints arguments")?;
    let target_os = session.phase.target().map(|t| t.handle.target_os());
    let (selection, breakpoints) = Selection::parse_for(target_os, &arguments);
    session.exceptions = selection;
    apply_signal_policies(session).await?;
    Ok(json!({"breakpoints": breakpoints}))
}

pub(super) async fn apply_signal_policies(session: &mut Session) -> Result<(), ErrorBody> {
    let Some(target) = session.phase.target_mut() else {
        return Ok(());
    };

    let exceptions = session.exceptions.exceptions();
    if target.applied_exceptions != exceptions {
        target
            .handle
            .set_exception_stops(exceptions.clone())
            .await
            .map_err(error)?;
        target.applied_exceptions = exceptions;
    }

    let syscalls = session
        .exceptions
        .syscalls()
        .filter(|_| !matches!(target.owner, Owner::Member(..)));
    if target.applied_syscalls.as_ref().map(|(calls, _)| calls) != syscalls {
        if let Some((_, id)) = target.applied_syscalls.take() {
            target.handle.remove_catchpoint(id).await.map_err(error)?;
        }

        if let Some(calls) = syscalls {
            let catchpoint = target
                .handle
                .add_catchpoint(Arc::clone(calls), microscope_engine::CatchPhase::Both, None)
                .await
                .map_err(error)?;
            target.applied_syscalls = Some((Arc::clone(calls), catchpoint.id));
        }
    }

    let target_os = target.handle.target_os();
    for code in microscope_engine::signal_codes_for(target_os) {
        let mut policy = *target
            .default_policies
            .get(&code)
            .ok_or_else(|| ErrorBody::new(format!("signal {code} has no default policy")))?;
        policy.stop = session.exceptions.stops_for(target_os, code);
        policy.print |= policy.stop;

        for (_, actions) in target
            .signals
            .iter()
            .filter(|(name, _)| microscope_engine::signal_named_for(target_os, name) == Some(code))
        {
            for action in actions {
                crate::present::command_specs::apply_signal_action(&mut policy, action)
                    .map_err(|error| ErrorBody::new(error.to_string()))?;
            }
        }

        if target.applied_policies.get(&code) != Some(&policy) {
            target
                .handle
                .set_signal_policy(code, policy)
                .await
                .map_err(error)?;
            target.applied_policies.insert(code, policy);
        }
    }

    Ok(())
}

pub(super) async fn set_value_format(
    session: &mut Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<protocol::SetValueFormatArguments>(
        arguments,
        "microscope/setValueFormat arguments",
    )?;
    if session.display.hex != arguments.hex {
        session.display.hex = arguments.hex;
        if session.stop().is_some() {
            session.invalidate_values().await;
        }
    }

    Ok(json!({}))
}

/// Reads view files again after they change on disk, so values present
/// and draw with them as they are now.
pub(super) async fn reload_views(session: &Session, arguments: Value) -> Result<Value, ErrorBody> {
    let arguments =
        parse::<protocol::ReloadViewsArguments>(arguments, "microscope/reloadViews arguments")?;
    let target = session
        .phase
        .target()
        .ok_or_else(|| ErrorBody::new("no program is loaded"))?;
    let warnings = target
        .console
        .reload_view_files(session.views.as_ref(), &arguments.view_files)
        .await;
    for warning in &warnings {
        session
            .client
            .important(format!("views: {warning}"))
            .await?;
    }

    if session.stop().is_some() {
        session.invalidate_values().await;
    }

    Ok(json!({"warnings": warnings}))
}

impl super::super::breakpoints::Debugger for Session {
    fn breakpoints(&mut self) -> &mut Breakpoints {
        &mut self.breakpoints
    }

    async fn remove(
        &mut self,
        breakpoint: microscope_engine::BreakpointId,
    ) -> Result<(), ErrorBody> {
        let Some(handle) = self.handle() else {
            return Ok(());
        };

        match handle.remove_breakpoint(breakpoint).await {
            Ok(_) | Err(Error::BreakpointNotFound(_)) => Ok(()),
            Err(err) => Err(error(err)),
        }
    }

    async fn add(&mut self, group: &Group, want: &Want) -> State {
        let failed = |message: String| State::Unresolved {
            message,
            pending: false,
        };

        let Some(handle) = self.handle().cloned() else {
            return State::Unresolved {
                message: "the program is not loaded yet".to_owned(),
                pending: true,
            };
        };

        if let Key::Invalid(message) = &want.key {
            return failed(message.clone());
        }

        let spec = match (group, &want.key) {
            (Group::Source(path), Key::Line(line)) => {
                let Some(line) = LineNumber::new(*line) else {
                    return failed("line 0 does not exist".to_owned());
                };

                BreakpointSpec::Source {
                    path: self.recorded_path(path),
                    line,
                }
            }
            (_, Key::Function(name)) => {
                match crate::present::command_specs::parse_breakpoint_location(name) {
                    Ok(Some(spec)) => spec,
                    Ok(None) => {
                        return failed(format!(
                            "'{name}' is not a function, 0xaddress, file:line, or file:function"
                        ));
                    }
                    Err(error) => return failed(format!("{error:#}")),
                }
            }
            (_, Key::Instruction(address)) => {
                BreakpointSpec::Address(VirtualAddress::new(*address))
            }
            _ => return failed("this breakpoint cannot be placed".to_owned()),
        };

        let runtime_syntax = crate::present::breakpoints::uses_runtime_syntax(&spec, false);
        let options = match crate::present::breakpoints::build_options(
            crate::present::breakpoints::BreakpointOptionSpec {
                hit_condition: want.hit_condition.as_deref(),
                condition: want.condition.as_deref(),
                log_message: want.log_message.as_deref(),
                enabled: true,
                temporary: false,
                pending: true,
                runtime_syntax,
            },
        ) {
            Ok(options) => options,
            Err(error) => return failed(error.to_string()),
        };

        let added = handle.add_breakpoint_with(spec, options).await;
        match added {
            Ok(breakpoint) => state_of(self, &breakpoint).await,
            Err(error) => failed(error.to_string()),
        }
    }
}
