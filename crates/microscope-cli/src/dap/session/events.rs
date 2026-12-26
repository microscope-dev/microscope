use std::collections::BTreeSet;
use std::path::Path;

use microscope_engine::{
    DebuggerEvent, Error, ExceptionDisposition, ExecutionContext, ExitStatus, GroupEvent,
    InferiorState, MemberNumber, ModuleId, ProcessId, ResumeScope, StackFrameId, StepKind, StopId,
    StopReason, ThreadId,
};
use serde_json::{Value, json};

use super::super::config;
use super::super::protocol::{self, ErrorBody, GotoArguments, ThreadArguments};
use super::super::run::{News, Run, Stop};
use super::Session;
use super::types::{
    Closed, OUTPUT_DRAIN, Owner, describe_stop_for, error, exit_code, parse, signal_text_for,
};

pub(super) async fn group_event(session: &mut Session, event: GroupEvent) -> Result<(), Closed> {
    match event {
        GroupEvent::MemberJoined { member, .. } => show_member(session, member).await,
        GroupEvent::MemberWatched { member, program } => {
            session
                .client
                .console(format!(
                    "process [{member}] executed {}, which microscope watches until it runs \
                     a program to debug",
                    program.display()
                ))
                .await
        }
        GroupEvent::ProcessUnfollowed {
            process,
            program,
            reason,
        } => {
            session
                .client
                .important(format!(
                    "process {process} executed {}, which microscope cannot debug: {reason}",
                    program.display()
                ))
                .await
        }
        GroupEvent::BreakpointNotMirrored {
            member,
            breakpoint,
            reason,
        } => {
            session
                .client
                .important(format!(
                    "breakpoint {breakpoint} could not be updated in process [{member}]: \
                     {reason}"
                ))
                .await
        }
        GroupEvent::MemberLost { member } => {
            session
                .client
                .important(format!(
                    "the session of process [{member}] failed, and released or killed it"
                ))
                .await
        }
        GroupEvent::GroupStopped { member, .. } if session.hidden.contains(&member) => {
            session
                .client
                .important(format!(
                    "process [{member}] stopped, which no session shows; continue to resume \
                     it with the others"
                ))
                .await
        }
        GroupEvent::MemberExited { .. }
        | GroupEvent::ProcessWatched { .. }
        | GroupEvent::GroupStopped { .. }
        | GroupEvent::MemberDetached { .. }
        | GroupEvent::GroupExited => Ok(()),
    }
}

pub(super) async fn show_member(session: &mut Session, number: MemberNumber) -> Result<(), Closed> {
    let start_debugging = session.support().start_debugging;
    let log = session.log.clone();
    let Some(target) = session.phase.target_mut() else {
        return Ok(());
    };
    let Owner::Group { group, routes } = &mut target.owner else {
        return Ok(());
    };
    let Some(member) = group
        .members()
        .into_iter()
        .find(|member| member.number == number)
    else {
        return Ok(());
    };

    if !start_debugging {
        return unshown(
            session,
            number,
            "this client cannot start sessions".to_owned(),
        )
        .await;
    }

    if routes.is_none() {
        match super::super::group::Routes::open(group.handle(), log) {
            Ok(opened) => *routes = Some(opened),
            Err(error) => {
                return unshown(
                    session,
                    number,
                    format!("its session has no socket: {error}"),
                )
                .await;
            }
        }
    }
    let Some(routes) = routes.as_ref() else {
        return Ok(());
    };

    let program = target.handle.executable().file_name().map_or_else(
        || target.handle.executable().display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    );
    let arguments = routes.start_arguments(&target.inherited, &program, &member);
    let client = session.client.clone();
    let unshown = session.unshown.0.clone();
    session.follows.retain(|follow| !follow.is_finished());
    session.follows.push(tokio::spawn(async move {
        if let Ok(Err(message)) = client.request("startDebugging", arguments).await {
            let _ = unshown.send((number, format!("the client did not start it: {message}")));
        }
    }));
    Ok(())
}

pub(super) async fn unshown(
    session: &mut Session,
    member: MemberNumber,
    reason: String,
) -> Result<(), Closed> {
    session.hidden.insert(member);
    session
        .client
        .important(format!(
            "process [{member}] is debugged with the program, but no session shows it: \
             {reason}; set \"follow\" to \"none\" to let the processes the program starts \
             run on their own"
        ))
        .await
}

pub(super) async fn continue_execution(
    session: &mut Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<ThreadArguments>(arguments, "continue arguments")?;
    let stop = session.current_stop()?;
    let single = arguments.single_thread.unwrap_or(false);
    let scope = resume_scope(session, single, &arguments)?;
    let group = session
        .phase
        .target()
        .and_then(|target| target.owner.group())
        .filter(|group| !single && group.stops() == microscope_engine::StopScope::Group)
        .cloned();
    if let Some(group) = group {
        let observed = session
            .phase
            .target()
            .and_then(|target| target.owner.member())
            .map(|member| (member, stop.id));
        group.resume_all(observed).await.map_err(error)?;
    } else {
        let handle = session.target_handle()?;
        handle
            .continue_execution(stop.id, scope, ExceptionDisposition::Pass)
            .await
            .map_err(error)?;
    }
    session.set_run(session.shown().resumed());
    session.cancel_inspections();

    Ok(json!({"allThreadsContinued": !single}))
}

fn resume_scope(
    session: &Session,
    single: bool,
    arguments: &ThreadArguments,
) -> Result<ResumeScope, ErrorBody> {
    if single {
        let context = session.thread_ids.context(arguments.thread_id)?;
        return context
            .as_thread()
            .map(ResumeScope::Thread)
            .ok_or_else(|| ErrorBody::new(format!("{context} cannot run alone")));
    }

    session
        .shown()
        .process()
        .map(ResumeScope::Process)
        .ok_or_else(|| ErrorBody::new("the program is not running"))
}

pub(super) async fn step(
    session: &mut Session,
    arguments: Value,
    source: StepKind,
    instruction: StepKind,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<ThreadArguments>(arguments, "step arguments")?;
    let stop = session.current_stop()?;
    let context = session.thread_ids.context(arguments.thread_id)?;
    let single = arguments.single_thread.unwrap_or(false);
    let scope = resume_scope(session, single, &arguments)?;
    let kind = if arguments.granularity.as_deref() == Some("instruction") {
        instruction
    } else {
        source
    };

    let handle = session.target_handle()?;

    let call = match arguments.target_id {
        Some(target) if kind == StepKind::IntoSource => Some(
            session
                .references
                .call_of(target)
                .ok_or_else(|| ErrorBody::new("the step-in target belongs to an earlier stop"))?,
        ),
        _ => None,
    };

    match call {
        Some(call) => {
            handle
                .start_step_into(stop.id, context, call, scope, ExceptionDisposition::Pass)
                .await
        }
        None => {
            handle
                .start_step(
                    stop.id,
                    context,
                    StackFrameId::INNERMOST,
                    kind,
                    scope,
                    ExceptionDisposition::Pass,
                )
                .await
        }
    }
    .map_err(error)?;
    session.set_run(session.shown().resumed());
    session.cancel_inspections();

    session
        .client
        .event(
            "continued",
            json!({"threadId": arguments.thread_id, "allThreadsContinued": !single}),
        )
        .await?;

    Ok(json!({}))
}

pub(super) async fn step_in_targets(
    session: &mut Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<protocol::ScopesArguments>(arguments, "stepInTargets arguments")?;
    session.current_stop()?;
    let context = session
        .references
        .frame_context(arguments.frame_id)
        .ok_or_else(|| ErrorBody::new("the frame belongs to an earlier stop"))?;
    if context.frame != StackFrameId::INNERMOST {
        return Ok(json!({"targets": []}));
    }

    let handle = session.target_handle()?;
    let listed = handle.at(context).step_targets().await.map_err(error)?;
    let mut targets = Vec::with_capacity(listed.len());

    for target in listed.iter() {
        let id = session.references.step_target(target.call)?;
        let label = match (&target.callee, target.target) {
            (Some(callee), _) => callee.to_string(),
            (None, Some(address)) => format!("call to {address}"),
            (None, None) => format!("indirect call at {}", target.call),
        };

        targets.push(json!({"id": id, "label": label}));
    }

    Ok(json!({"targets": targets}))
}

pub(super) async fn goto(session: &Session, arguments: Value) -> Result<Value, ErrorBody> {
    let arguments = parse::<GotoArguments>(arguments, "goto arguments")?;
    let stop = session.current_stop()?;
    let context = session.thread_ids.context(arguments.thread_id)?;
    let target = session
        .references
        .target_of(arguments.target_id)
        .cloned()
        .ok_or_else(|| ErrorBody::new("the goto target belongs to an earlier stop"))?;
    let handle = session.target_handle()?;
    handle
        .start_jump(stop.id, context, target)
        .await
        .map_err(error)?;

    Ok(json!({}))
}

pub(super) async fn pause(session: &Session) -> Result<Value, ErrorBody> {
    if matches!(session.shown(), Run::NoProcess)
        && let Some(handle) = session.handle()
        && handle
            .snapshot()
            .await
            .map_err(error)?
            .inferior
            .live_process()
            .is_none()
    {
        return Err(ErrorBody::new("the program is not running"));
    }

    let paused = if let Some(group) = session
        .phase
        .target()
        .and_then(|target| target.owner.group())
        .filter(|group| group.stops() == microscope_engine::StopScope::Group)
    {
        group.pause_all().await.map(drop)
    } else {
        session.target_handle()?.pause().await.map(drop)
    };

    match paused {
        Ok(()) | Err(Error::AlreadyStopped) => Ok(json!({})),
        Err(Error::NotRunning) => Err(ErrorBody::new("the program is not running")),
        Err(error) => Err(self::error(error)),
    }
}

pub(super) async fn program_changed(
    session: &mut Session,
    process: Option<microscope_engine::ProcessId>,
    program: &Path,
) -> Result<(), Closed> {
    if let Some(target) = session.phase.target_mut() {
        target.recorded_paths = None;
    }

    let Some(process) = process else {
        return Ok(());
    };

    session
        .client
        .console(crate::present::format::program_changed(
            process,
            program,
            crate::present::terminal::Renderer::new(false),
        ))
        .await
}

pub(super) async fn event(session: &mut Session, event: DebuggerEvent) -> Result<(), Closed> {
    match event {
        DebuggerEvent::InferiorLaunched { .. }
        | DebuggerEvent::InferiorAttached { .. }
        | DebuggerEvent::InferiorContinued { .. }
        | DebuggerEvent::InferiorStopped { .. }
        | DebuggerEvent::InferiorExited { .. }
        | DebuggerEvent::InferiorDetached { .. } => run_event(session, event).await?,
        DebuggerEvent::ThreadStarted { thread_id, .. } => {
            announce_thread(session, thread_id).await?;
        }
        DebuggerEvent::ThreadExited { thread_id, .. } => {
            if let Some(id) = session.threads.remove(&thread_id) {
                session.client.thread("exited", id).await?;
            }
        }
        DebuggerEvent::ModuleLoaded { module, .. } => session.announce_module(&module).await?,
        DebuggerEvent::ModuleUnloaded { module, .. } => {
            forget_module(session, module.module.id).await?;
        }
        DebuggerEvent::ScriptsLoaded { paths, .. } => {
            let mut any_new = false;
            for path in paths.iter() {
                if session.announce_script(path).await? {
                    any_new = true;
                }
            }
            if any_new {
                super::traps::sync_breakpoints(session).await?;
            }
        }
        DebuggerEvent::SignalReceived {
            thread_id,
            exception,
            ..
        } => {
            session
                .client
                .console(crate::present::format::signal_received(
                    thread_id,
                    &exception,
                    crate::present::terminal::Renderer::new(false),
                ))
                .await?;
        }
        DebuggerEvent::ChildReleased {
            process_id, child, ..
        } => {
            session
                .client
                .console(crate::present::format::child_released(
                    process_id,
                    child,
                    crate::present::terminal::Renderer::new(false),
                ))
                .await?;
        }
        DebuggerEvent::ProgramChanged {
            process_id,
            program,
            ..
        } => program_changed(session, process_id, &program.path).await?,
        DebuggerEvent::BreakpointsChanged { .. } => super::traps::sync_breakpoints(session).await?,
        DebuggerEvent::LogMessage { parts, .. } => {
            session
                .client
                .console(crate::present::format::log_message(&parts))
                .await?;
        }
        DebuggerEvent::ConditionFailed { owner, error, .. } => {
            condition_failed(session, owner, &error).await?;
        }
        DebuggerEvent::WatchpointsInvalidated { invalidated, .. } => {
            session.data_invalidated(&invalidated).await?;
        }
        DebuggerEvent::WatchpointsChanged { .. } => session.sync_data().await?,
        DebuggerEvent::CatchpointsChanged { .. } | DebuggerEvent::StateChanged { .. } => {}
    }

    Ok(())
}

pub(super) async fn run_event(session: &mut Session, event: DebuggerEvent) -> Result<(), Closed> {
    let Some(target) = session.phase.target() else {
        return Ok(());
    };

    match super::super::run::news(&target.run, target.resynced, event) {
        News::Started(process) => {
            session.set_run(Run::Running(process));

            announce_thread(session, ThreadId::new(process.get())).await
        }
        News::Stopped {
            process,
            stop,
            thread,
            reason,
        } => stopped(session, process, stop, thread, reason).await,
        News::ResumedElsewhere => resumed_elsewhere(session).await,
        News::Exited(status) => exited(session, &status, true).await,
        News::Detached => {
            session.set_run(Run::NoProcess);
            session.client.event("terminated", json!({})).await
        }
        News::None => Ok(()),
    }
}

async fn resumed_elsewhere(session: &mut Session) -> Result<(), Closed> {
    let Some(stop) = session.stop().cloned() else {
        return Ok(());
    };

    session.set_run(session.shown().resumed());
    let Some(id) = client_id(session, stop.context) else {
        return Ok(());
    };

    session
        .client
        .event(
            "continued",
            json!({"threadId": id, "allThreadsContinued": true}),
        )
        .await
}

async fn condition_failed(
    session: &Session,
    owner: microscope_engine::ConditionOwner,
    error: &str,
) -> Result<(), Closed> {
    let subject = match owner {
        microscope_engine::ConditionOwner::Breakpoint(breakpoint) => {
            let id = session
                .breakpoints
                .entries()
                .find(|(_, entry)| entry.breakpoint() == Some(breakpoint))
                .map_or_else(|| breakpoint.to_string(), |(_, entry)| entry.id.to_string());
            format!("breakpoint {id}")
        }
        microscope_engine::ConditionOwner::Watchpoint(watchpoint) => session
            .data
            .entries
            .iter()
            .find(|entry| entry.watchpoint == Ok(watchpoint))
            .map_or_else(
                || format!("watchpoint {watchpoint}"),
                |entry| format!("data breakpoint {}", entry.id),
            ),
        microscope_engine::ConditionOwner::Catchpoint(catchpoint) => {
            format!("system-call catchpoint {catchpoint}")
        }
    };

    session
        .client
        .important(format!(
            "{subject} stopped because its condition could not be evaluated: {error}"
        ))
        .await
}

#[expect(
    clippy::indexing_slicing,
    reason = "the body is a JSON object built here, and indexing an object by key inserts"
)]
pub(super) async fn stopped(
    session: &mut Session,
    process: ProcessId,
    stop: StopId,
    thread: ThreadId,
    reason: StopReason,
) -> Result<(), Closed> {
    session.set_run(Run::Running(process));
    let snapshot = match session.target_handle() {
        Ok(handle) => handle.snapshot().await.ok(),
        Err(_) => None,
    };

    let context = stopped_context(session, snapshot.as_ref(), thread);
    let selected = snapshot
        .as_ref()
        .filter(|snapshot| snapshot.selected == Some(ExecutionContext::Thread(thread)))
        .and_then(|snapshot| snapshot.selected_frame)
        .unwrap_or(StackFrameId::INNERMOST);
    announce(session, context).await?;
    let mut body = json!({
        "allThreadsStopped": true,
        "preserveFocusHint": false,
    });
    if let Some(id) = client_id(session, context) {
        body["threadId"] = id.into();
    }

    let (kind, description, text) = match &reason {
        StopReason::Breakpoint { hits, .. } => {
            let (ids, kind) = session.breakpoints.hit(hits);
            body["hitBreakpointIds"] = ids.into();
            (kind, None, None)
        }
        StopReason::Watchpoint { hits } => {
            body["hitBreakpointIds"] = session.data.hit(hits).into();
            (
                "data breakpoint",
                Some(session.watch_description(hits).await),
                None,
            )
        }
        StopReason::WatchpointInvalidated { invalidated } => {
            session.data_invalidated(invalidated).await?;
            (
                "data breakpoint",
                Some(
                    invalidated
                        .iter()
                        .map(|entry| {
                            format!(
                                "the watch on {} ended: {}",
                                crate::present::format::watch_subject(&entry.watchpoint),
                                crate::present::format::invalidation_text(entry.reason)
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("; "),
                ),
                None,
            )
        }
        StopReason::Exited(_) => return Ok(()),
        other => {
            let os = session
                .phase
                .target()
                .map_or(microscope_engine::backend::HOST_OS, |t| {
                    t.handle.target_os()
                });
            describe_stop_for(os, other)
        }
    };

    body["reason"] = kind.into();
    let told = kind;
    if let Some(description) = description {
        body["description"] = description.into();
    }

    if let Some(text) = text {
        body["text"] = text.into();
    }

    session.set_run(Run::Stopped(
        process,
        Stop {
            id: stop,
            thread,
            context,
            reason,
            told,
            selected,
        },
    ));

    session.client.event("stopped", body).await
}

pub(super) async fn exited(
    session: &mut Session,
    status: &ExitStatus,
    ends_session: bool,
) -> Result<(), Closed> {
    if let Some(target) = session.phase.target_mut() {
        for pump in target.pumps.drain(..) {
            pump.finish(OUTPUT_DRAIN).await;
        }
    }

    let target_os = session
        .phase
        .target()
        .map_or(microscope_engine::backend::HOST_OS, |t| {
            t.handle.target_os()
        });
    session.set_run(Run::NoProcess);
    if let ExitStatus::Terminated(info) = status {
        session
            .client
            .important(format!(
                "the program was terminated by {} ({})",
                signal_text_for(target_os, info.code),
                info.description
            ))
            .await?;
    }

    session
        .client
        .event("exited", json!({"exitCode": exit_code(status)}))
        .await?;

    if ends_session {
        ended_target(session).await
    } else {
        forget_program(session).await
    }
}

pub(super) async fn ended_target(session: &mut Session) -> Result<(), Closed> {
    forget_program(session).await?;
    session.client.event("terminated", json!({})).await
}

pub(super) async fn forget_program(session: &mut Session) -> Result<(), Closed> {
    session.set_run(Run::NoProcess);
    let tasks = std::mem::take(&mut session.tasks).into_values();

    for id in std::mem::take(&mut session.threads)
        .into_values()
        .chain(tasks)
    {
        session.client.thread("exited", id).await?;
    }

    Ok(())
}

pub(super) async fn forget_tasks(
    session: &mut Session,
    live: &[microscope_engine::TaskSnapshot],
) -> Result<(), Closed> {
    let live = live.iter().map(|task| task.id).collect::<BTreeSet<_>>();
    let gone = session
        .tasks
        .keys()
        .filter(|task| !live.contains(task))
        .copied()
        .collect::<Vec<_>>();

    for task in gone {
        if let Some(id) = session.tasks.remove(&task) {
            session.client.thread("exited", id).await?;
        }
    }

    Ok(())
}

pub(super) fn thread_listing(session: &Session) -> Option<config::ThreadListing> {
    session.phase.target().map(|target| target.threads)
}

fn stopped_context(
    session: &Session,
    snapshot: Option<&microscope_engine::StateSnapshot>,
    thread: ThreadId,
) -> ExecutionContext {
    let lists_tasks = session
        .phase
        .target()
        .is_some_and(|target| target.threads.tasks);
    snapshot
        .filter(|_| lists_tasks)
        .and_then(|snapshot| {
            snapshot
                .threads
                .iter()
                .find(|listed| listed.id == thread)
                .and_then(|listed| match listed.activity {
                    Some(microscope_engine::ThreadActivity::Task { task, .. }) => {
                        Some(ExecutionContext::Task(task))
                    }
                    _ => None,
                })
        })
        .unwrap_or(ExecutionContext::Thread(thread))
}

fn client_id(session: &Session, context: ExecutionContext) -> Option<i64> {
    match context {
        ExecutionContext::Thread(thread) => session.threads.get(&thread).copied(),
        ExecutionContext::Task(task) => session.tasks.get(&task).copied(),
    }
}

async fn announce(session: &mut Session, context: ExecutionContext) -> Result<(), Closed> {
    let task = match context {
        ExecutionContext::Thread(thread) => return announce_thread(session, thread).await,
        ExecutionContext::Task(task) => task,
    };

    if session.tasks.contains_key(&task) {
        return Ok(());
    }

    match session.thread_ids.id(context) {
        Ok(id) => {
            session.tasks.insert(task, id);
            session.client.thread("started", id).await
        }
        Err(error) => session.client.important(error.short).await,
    }
}

async fn announce_thread(session: &mut Session, thread: ThreadId) -> Result<(), Closed> {
    if session.threads.contains_key(&thread) {
        return Ok(());
    }

    match session.thread_ids.id(ExecutionContext::Thread(thread)) {
        Ok(id) => {
            session.threads.insert(thread, id);
            session.client.thread("started", id).await
        }
        Err(error) => session.client.important(error.short).await,
    }
}

pub(super) async fn announce_threads(
    session: &mut Session,
    snapshot: &microscope_engine::StateSnapshot,
) -> Result<(), Closed> {
    let live = snapshot
        .threads
        .iter()
        .map(|thread| thread.id)
        .collect::<BTreeSet<_>>();
    let gone = session
        .threads
        .keys()
        .filter(|thread| !live.contains(thread))
        .copied()
        .collect::<Vec<_>>();

    for thread in gone {
        if let Some(id) = session.threads.remove(&thread) {
            session.client.thread("exited", id).await?;
        }
    }

    for thread in live {
        announce_thread(session, thread).await?;
    }

    Ok(())
}

pub(super) async fn forget_module(session: &mut Session, id: ModuleId) -> Result<(), Closed> {
    if let Some(target) = session.phase.target_mut() {
        target.images.remove(&id);
    }

    let Some(record) = session.modules.remove(&id) else {
        return Ok(());
    };

    session.client
        .event(
            "module",
            json!({"reason": "removed", "module": super::super::sources::module_json(&record, None)}),
        )
        .await?;

    session.remove_loaded_sources(id).await
}

pub(super) async fn resync(session: &mut Session) -> Result<(), Closed> {
    let Some(handle) = session.handle().cloned() else {
        return Ok(());
    };

    let Ok(snapshot) = handle.snapshot().await else {
        return Ok(());
    };

    if let Some(target) = session.phase.target_mut() {
        target.resynced = snapshot.revision;
    }

    announce_threads(session, &snapshot).await?;
    session.announce_modules().await?;
    match snapshot.inferior {
        InferiorState::Stopped {
            process_id,
            stop_id,
            thread_id,
            reason,
        } => show_stop(session, process_id, stop_id, thread_id, reason).await,
        InferiorState::Running { process_id, .. } => match session.shown() {
            Run::NoProcess => {
                session.set_run(Run::Running(process_id));
                Ok(())
            }
            Run::Running(_) => Ok(()),
            Run::Stopped(..) => resumed_elsewhere(session).await,
        },

        InferiorState::Exited { status, .. }
            if session.shown().process().is_some() && !session.events_queued() =>
        {
            exited(session, &status, true).await
        }
        InferiorState::Detached { .. }
            if session.shown().process().is_some() && !session.events_queued() =>
        {
            ended_target(session).await
        }
        InferiorState::NotStarted
        | InferiorState::Exited { .. }
        | InferiorState::Detached { .. } => Ok(()),
    }
}

pub(super) async fn show_stop(
    session: &mut Session,
    process: ProcessId,
    stop: StopId,
    thread: ThreadId,
    reason: StopReason,
) -> Result<(), Closed> {
    if session.stop().is_some_and(|shown| shown.id == stop) {
        return Ok(());
    }

    stopped(session, process, stop, thread, reason).await
}
