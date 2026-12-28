//! DAP target lifecycle: `launch`, `attach`, `adopt`, `configurationDone`,
//! `start`, `restart`, `disconnect`, `terminate`, and cleanup.

use std::collections::HashMap;
use std::os::fd::OwnedFd;
use std::path::PathBuf;

use microscope_engine::{
    DebuggerEvent, DebuggerHandle, Error, ExceptionDisposition, InferiorState, LaunchOptions,
    ResumeScope, StopReason,
};
use serde_json::{Value, json};

use super::super::config::{self, Configuration, Start};
use super::super::output;
use super::super::protocol::{self, ErrorBody};
use super::super::run::Run;
use super::types::{Closed, Header, Owner, Phase, Target, error, parse, step_settings};
use super::{Session, events, traps};
use crate::cli::{CommandSession, Renderers};

pub(super) async fn launch(
    session: &mut Session,
    header: &Header,
    arguments: Value,
) -> Result<Option<Value>, ErrorBody> {
    check_unstarted(session)?;
    let configuration = config::launch(arguments).map_err(ErrorBody::shown)?;
    let Start::Launch(launch) = &configuration.start else {
        return Err(ErrorBody::new(
            "internal: a launch configuration does not launch",
        ));
    };

    let target = crate::target::DebugTarget::Program(launch.program.clone());
    let (owner, handle) = open_dap_target(session, &target, &configuration)
        .await
        .map_err(|error| {
            ErrorBody::shown(format!(
                "failed to load {}: {error}",
                launch.program.display()
            ))
        })?;

    adopt(session, owner, handle, configuration, header).await
}

pub(super) async fn attach(
    session: &mut Session,
    header: &Header,
    arguments: Value,
) -> Result<Option<Value>, ErrorBody> {
    check_unstarted(session)?;
    let configuration = config::attach(arguments).map_err(ErrorBody::shown)?;
    let (owner, handle) = match &configuration.start {
        Start::Attach {
            member: Some(member),
            ..
        } => member_target(session, member)?,
        Start::Attach {
            process,
            executable,
            member: None,
        } => {
            let process = *process;
            let target = crate::target::DebugTarget::Attach {
                process,
                executable: executable.clone(),
            };
            open_dap_target(session, &target, &configuration)
                .await
                .map_err(|error| {
                    ErrorBody::shown(format!("failed to attach to process {process}: {error}"))
                })?
        }
        Start::Core(options) => {
            let core = options.core.display().to_string();
            let target = crate::target::DebugTarget::Core(options.clone());
            open_dap_target(session, &target, &configuration)
                .await
                .map_err(|error| {
                    ErrorBody::shown(format!("failed to open the core dump {core}: {error}"))
                })?
        }
        Start::Launch(_) => {
            return Err(ErrorBody::new(
                "internal: an attach configuration does not attach",
            ));
        }
    };

    adopt(session, owner, handle, configuration, header).await
}

async fn open_dap_target(
    session: &Session,
    target: &crate::target::DebugTarget,
    configuration: &config::Configuration,
) -> anyhow::Result<(Owner, DebuggerHandle)> {
    let opened = with_progress(
        session,
        target.progress_title(),
        crate::target::open_target(
            target,
            configuration.follow.clone(),
            &configuration.debug_files,
        ),
    )
    .await?;
    let handle = opened.handle();
    let owner = match opened {
        crate::target::OpenedTarget::Single(debugger) => Owner::Single(debugger),
        crate::target::OpenedTarget::Group(group) => Owner::Group {
            group,
            routes: None,
        },
    };
    Ok((owner, handle))
}

fn member_target(
    session: &Session,
    member: &config::MemberRoute,
) -> Result<(Owner, DebuggerHandle), ErrorBody> {
    let Some(route) = session
        .route
        .as_ref()
        .filter(|route| route.socket == member.socket)
    else {
        return Err(ErrorBody::shown(format!(
            "this session shows process [{}] of a group the adapter at {} debugs, so the \
             client must connect it to that socket instead of starting an adapter for it, \
             as microscope's VS Code extension does, and as nvim-dap does with the adapter \
             function microscope's documentation gives",
            member.number,
            member.socket.display()
        )));
    };

    let handle = route.group.member(member.number).ok_or_else(|| {
        ErrorBody::shown(format!(
            "process [{}] is no longer debugged in its group",
            member.number
        ))
    })?;
    Ok((Owner::Member(route.group.clone(), member.number), handle))
}

async fn with_progress<T>(
    session: &Session,
    title: String,
    work: impl std::future::Future<Output = T>,
) -> T {
    if !session.support().progress {
        return work.await;
    }

    let _ = session
        .client
        .event(
            "progressStart",
            json!({"progressId": "load", "title": title, "cancellable": false}),
        )
        .await;
    let result = work.await;
    let _ = session
        .client
        .event("progressEnd", json!({"progressId": "load"}))
        .await;

    result
}

fn check_unstarted(session: &Session) -> Result<(), ErrorBody> {
    if session.phase.target().is_some() {
        return Err(ErrorBody::new(
            "the session already has a program; start a new session for another",
        ));
    }

    Ok(())
}

async fn adopt(
    session: &mut Session,
    owner: Owner,
    handle: DebuggerHandle,
    configuration: Configuration,
    header: &Header,
) -> Result<Option<Value>, ErrorBody> {
    let Configuration {
        start,
        stop_on_entry,
        source_paths,
        syntax,
        signals,
        view_files,
        working_directory,
        follow: _,
        inherited,
        threads,
        debug_files: _,
        step_into_runtime,
        step_skips,
    } = configuration;
    let Phase::Initialized { configured } = session.phase else {
        return Err(ErrorBody::new("internal: a program loaded twice"));
    };
    let launched = matches!(start, Start::Launch(_));
    let core = matches!(start, Start::Core(_));
    let handle = handle.with_source_paths(source_paths.clone());
    let events = Some(handle.subscribe());

    let root = crate::cli::config::project_root(
        &working_directory
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default(),
    );
    let renderers = Renderers::console(session.support().ansi, root.clone());
    let mut settings = crate::cli::config::Settings::defaults(root);
    settings.config.disassembly.syntax = syntax.into();
    let console = CommandSession::new(handle.clone(), renderers, settings);
    if matches!(start, Start::Attach { member: None, .. }) {
        console.mark_attached();
    }
    let default_policies = step_settings(&handle, step_into_runtime, step_skips).await?;
    let group_events = match &owner {
        Owner::Group { group, .. } => Some(group.subscribe()),
        Owner::Single(_) | Owner::Member(..) | Owner::Ended => None,
    };
    let target = Target {
        owner,
        handle,
        events,
        group_events,
        run: Run::NoProcess,
        resynced: 0,
        start,
        stop_on_entry,
        source_paths,
        signals,
        applied_policies: default_policies.clone(),
        default_policies,
        applied_syscalls: None,
        console,
        syntax,
        images: HashMap::new(),
        recorded_paths: None,
        pumps: Vec::new(),
        inherited,
        threads,
    };
    session.phase = Phase::Adopted {
        target,
        reply: header.clone(),
    };
    warn_debug_information(session).await?;
    load_views(session, working_directory, &view_files).await?;
    if let Err(error) = traps::apply_signal_policies(session).await {
        let phase = std::mem::replace(&mut session.phase, Phase::Initialized { configured });
        if let Some(mut target) = phase.into_target() {
            let _ = target.owner.end().await;
        }
        return Err(error);
    }

    if !launched {
        session
            .client
            .event(
                "capabilities",
                json!({"capabilities": {"supportsRestartRequest": false}}),
            )
            .await?;
    }

    if core {
        warn_core_modules(session).await?;
    }

    traps::resolve_unresolved(session).await?;
    if configured {
        start_target(session).await?;
    }

    Ok(None)
}

async fn load_views(
    session: &Session,
    working_directory: Option<PathBuf>,
    view_files: &[PathBuf],
) -> Result<(), Closed> {
    let Some(target) = session.phase.target() else {
        return Ok(());
    };

    let warnings = if let Some(views) = &session.views {
        target.console.load_view_sources(views, &[]).await
    } else {
        let cwd = working_directory
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        let root = crate::cli::config::project_root(&cwd);
        let views = crate::views::ViewsDir::project(&root);
        target.console.load_view_sources(&views, view_files).await
    };

    for warning in warnings {
        session
            .client
            .important(format!("views: {warning}"))
            .await?;
    }

    Ok(())
}

async fn warn_debug_information(session: &Session) -> Result<(), Closed> {
    let Some(handle) = session.handle() else {
        return Ok(());
    };

    let program = handle.module_image();
    for warning in crate::present::debug_information::warnings(&program, true)
        .into_iter()
        .chain(crate::present::debug_information::unkept_images(&[program]))
    {
        session.client.important(warning).await?;
    }

    Ok(())
}

async fn warn_core_modules(session: &Session) -> Result<(), Closed> {
    let Some(core) = session.handle().and_then(DebuggerHandle::core_dump) else {
        return Ok(());
    };

    for warning in crate::present::format::core_module_warnings(core) {
        session
            .client
            .important(format!("warning: {warning}"))
            .await?;
    }

    Ok(())
}

pub(super) async fn configuration_done(
    session: &mut Session,
    header: &Header,
) -> Result<Option<Value>, ErrorBody> {
    match &mut session.phase {
        Phase::Initialized { configured } | Phase::Started { configured, .. } if !*configured => {
            *configured = true;
            Ok(Some(json!({})))
        }
        Phase::Adopted { .. } => {
            session.client.respond(header, Ok(json!({}))).await?;
            start_target(session).await?;
            Ok(None)
        }
        _ => Err(ErrorBody::new("configuration is already done")),
    }
}

async fn start_target(session: &mut Session) -> Result<(), Closed> {
    let reply = match std::mem::replace(&mut session.phase, Phase::Ended) {
        Phase::Adopted { target, reply } => {
            session.phase = Phase::Started {
                target,
                configured: true,
            };
            reply
        }
        other => {
            session.phase = other;
            return Ok(());
        }
    };

    let (method, pipes) = match begin(session).await {
        Ok(begun) => begun,
        Err(error) => {
            session.client.respond(&reply, Err(error)).await?;
            events::ended_target(session).await?;
            return Ok(());
        }
    };

    session.client.respond(&reply, Ok(json!({}))).await?;
    let Some(snapshot) = announce_process(session, method, pipes).await? else {
        return Ok(());
    };

    let Some(target) = session.phase.target_mut() else {
        return Ok(());
    };

    if matches!(target.start, Start::Launch(_)) {
        return Ok(());
    }

    target.resynced = snapshot.revision;
    let InferiorState::Stopped {
        process_id,
        stop_id,
        thread_id,
        reason,
    } = snapshot.inferior
    else {
        return Ok(());
    };

    let attached =
        matches!(target.start, Start::Attach { .. }) && !matches!(target.owner, Owner::Member(..));
    if !attached {
        return events::show_stop(session, process_id, stop_id, thread_id, reason).await;
    }

    if target.stop_on_entry {
        return events::stopped(session, process_id, stop_id, thread_id, StopReason::Entry).await;
    }

    let resumed = target
        .handle
        .continue_execution(
            stop_id,
            ResumeScope::Process(process_id),
            ExceptionDisposition::Pass,
        )
        .await;
    match resumed {
        Ok(_) => {
            session.set_run(Run::Running(process_id));
            Ok(())
        }
        Err(error) => {
            session
                .client
                .important(format!("cannot resume the process: {error}"))
                .await?;
            events::stopped(session, process_id, stop_id, thread_id, StopReason::Attach).await
        }
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "the body is a JSON object built here, and indexing an object by key inserts"
)]
async fn announce_process(
    session: &mut Session,
    method: &'static str,
    pipes: Vec<(OwnedFd, &'static str)>,
) -> Result<Option<microscope_engine::StateSnapshot>, Closed> {
    let Some(handle) = session.handle().cloned() else {
        session
            .client
            .important("internal: the started target is gone")
            .await?;
        return Ok(None);
    };

    let snapshot = handle.snapshot().await.ok();
    let process = snapshot
        .as_ref()
        .and_then(|snapshot| snapshot.inferior.live_process());
    let process = process.or_else(|| handle.core_dump().map(|core| core.process_id));

    if let (None, Some(process)) = (session.shown().process(), process) {
        session.set_run(Run::Running(process));
    }

    let Some(target) = session.phase.target_mut() else {
        return Ok(None);
    };

    let mut body = json!({
        "name": target.handle.executable().display().to_string(),
        "isLocalProcess": true,
        "startMethod": method,
        "pointerSize": 64,
    });

    if let Some(process) = process.filter(|_| target.handle.core_dump().is_none()) {
        body["systemProcessId"] = process.get().into();
    }
    // Not DAP: tells microscope web the program can be read but never run.
    if target.handle.core_dump().is_some()
        && let Some(fields) = body.as_object_mut()
    {
        fields.insert("coreDump".into(), true.into());
    }

    session.client.event("process", body).await?;

    for (read, category) in pipes {
        match output::spawn(read, category, session.client.clone()) {
            Ok(pump) => target.pumps.push(pump),
            Err(error) => {
                session
                    .client
                    .important(format!("cannot forward the program's {category}: {error}"))
                    .await?;
            }
        }
    }

    session.announce_modules().await?;
    if let Some(snapshot) = &snapshot {
        events::announce_threads(session, snapshot).await?;
    }

    Ok(snapshot)
}

pub(super) async fn restart(session: &mut Session, arguments: Value) -> Result<Value, ErrorBody> {
    let target = match &mut session.phase {
        Phase::Started {
            target,
            configured: true,
        } => target,

        Phase::Started {
            configured: false, ..
        } => {
            return Err(ErrorBody::new(
                "the session was terminated before its configuration was done, \
                 so there is nothing to restart",
            ));
        }

        Phase::Adopted { .. } => {
            return Err(ErrorBody::new(
                "the program has not started yet, so there is nothing to restart",
            ));
        }
        Phase::New | Phase::Initialized { .. } | Phase::Ended => {
            return Err(ErrorBody::new("no program is loaded"));
        }
    };
    let Start::Launch(launch) = &mut target.start else {
        return Err(ErrorBody::new(
            "only a launched program can be restarted; start a new session instead",
        ));
    };

    if let Some(configuration) = arguments.get("arguments").filter(|value| value.is_object()) {
        let configuration = config::launch(configuration.clone()).map_err(ErrorBody::shown)?;
        let Start::Launch(new) = configuration.start else {
            return Err(ErrorBody::new(
                "internal: a launch configuration does not launch",
            ));
        };

        if new.program != launch.program {
            return Err(ErrorBody::shown(
                "a restart cannot change the program; start a new session for another",
            ));
        }
        *launch = new;
        target.stop_on_entry = configuration.stop_on_entry;
        target.threads = configuration.threads;
    }

    let handle = target.handle.clone();
    let killed = match handle.kill().await {
        Ok(()) | Err(Error::NotRunning) => Ok(()),
        Err(err) => Err(error(err)),
    };

    while let Some(event) = session.queued_event() {
        match event {
            DebuggerEvent::InferiorExited { status, .. } => {
                events::exited(session, &status, false).await?;
            }
            event => events::event(session, event).await?,
        }
    }

    killed?;
    let (method, pipes) = begin(session).await?;
    announce_process(session, method, pipes).await?;
    Ok(json!({}))
}

async fn begin(
    session: &mut Session,
) -> Result<(&'static str, Vec<(OwnedFd, &'static str)>), ErrorBody> {
    let supported = session.support().run_in_terminal;
    let Some(target) = session.phase.target_mut() else {
        return Err(ErrorBody::new("internal: no target is ready to start"));
    };

    let Start::Launch(launch) = &target.start else {
        return Ok(("attach", Vec::new()));
    };

    if launch.console != config::Console::Internal {
        super::super::terminal::launch(
            &session.client,
            supported,
            &target.handle,
            launch,
            target.stop_on_entry,
        )
        .await?;
        return Ok(("launch", Vec::new()));
    }

    let (stdout_read, stdout_write) =
        output::pipe().map_err(|error| ErrorBody::shown(error.to_string()))?;
    let (stderr_read, stderr_write) =
        output::pipe().map_err(|error| ErrorBody::shown(error.to_string()))?;
    let options = LaunchOptions {
        arguments: launch.arguments.clone(),
        environment: launch.environment.clone(),
        working_directory: launch.working_directory.clone(),
        stdin: Some(std::process::Stdio::null()),
        stdout: Some(stdout_write.into()),
        stderr: Some(stderr_write.into()),
        stop_at_entry: target.stop_on_entry,
    };

    target.handle.launch_with(options).await.map_err(|error| {
        ErrorBody::shown(format!(
            "failed to launch {}: {error}",
            launch.program.display()
        ))
    })?;
    Ok((
        "launch",
        vec![(stdout_read, "stdout"), (stderr_read, "stderr")],
    ))
}

pub(super) async fn disconnect(
    session: &mut Session,
    arguments: Value,
) -> Result<Value, ErrorBody> {
    let arguments = parse::<protocol::DisconnectArguments>(arguments, "disconnect arguments")?;

    let attached = matches!(
        session.phase.target().map(|target| &target.start),
        Some(Start::Attach { .. })
    );
    let terminate = if attached && arguments.restart == Some(true) {
        Some(false)
    } else {
        arguments.terminate_debuggee
    };

    end(session, terminate).await?;
    Ok(json!({}))
}

pub(super) async fn end(session: &mut Session, terminate: Option<bool>) -> Result<(), Closed> {
    if let Some(reply) = session.abandon_start() {
        session
            .client
            .respond(
                &reply,
                Err(ErrorBody::new(
                    "the session ended before its configuration was done",
                )),
            )
            .await?;
    }

    if let Some(target) = session.phase.target_mut() {
        let launched = matches!(target.start, Start::Launch(_));

        let member = matches!(target.owner, Owner::Member(..));
        if terminate.unwrap_or(launched && !member)
            && target.run.process().is_some()
            && target.handle.core_dump().is_none()
            && let Err(error) = target.handle.kill().await
            && !matches!(error, Error::NotRunning)
        {
            session
                .client
                .important(format!("cannot kill the program: {error}"))
                .await?;
        }
    }

    if let Some(target) = session.phase.target_mut()
        && let Err(error) = target.owner.end().await
    {
        session
            .client
            .important(format!("the debugger did not shut down cleanly: {error}"))
            .await?;
    }

    while let Some(event) = session.queued_event() {
        events::event(session, event).await?;
    }

    if session.shown().process().is_some() {
        events::ended_target(session).await?;
    }

    release(session).await;
    Ok(())
}

pub(super) async fn terminate(session: &mut Session) -> Result<Value, ErrorBody> {
    if let Some(reply) = session.abandon_start() {
        session
            .client
            .respond(
                &reply,
                Err(ErrorBody::new(
                    "the session was terminated before its configuration was done",
                )),
            )
            .await?;
        events::ended_target(session).await?;
        return Ok(json!({}));
    }

    let Some(handle) = session.handle() else {
        return Ok(json!({}));
    };

    match handle.terminate().await {
        Ok(()) | Err(Error::NotRunning) => Ok(json!({})),
        Err(err) => Err(error(err)),
    }
}

pub(super) async fn release(session: &mut Session) {
    if let Some(mut target) = std::mem::replace(&mut session.phase, Phase::Ended).into_target() {
        let _ = target.owner.end().await;
        for pump in target.pumps.drain(..) {
            pump.stop();
        }
    }

    for follow in session.follows.drain(..) {
        #[expect(
            clippy::disallowed_methods,
            reason = "a follow only waits for the client's answer, which no one takes now"
        )]
        follow.abort();
    }
}
