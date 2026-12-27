use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use microscope_engine::{
    Backtrace, DebuggerEvent, DebuggerHandle, Error, ExceptionDisposition, ExecutionContext,
    InferiorState, LaunchOptions, MemberNumber, ModuleId, ModuleImage, ResumeScope, StackFrameId,
    StepKind, StopContext, StopReason, ThreadId, VariableSnapshot,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use super::breakpoints::Breakpoints;
use super::config::{self, Configuration, Start};
use super::handles::References;
use super::output;
use super::protocol::{self, ErrorBody};
use super::run::{Run, Stop};

use super::signals::Selection;
use super::threads::ThreadHandles;
use crate::cli::{CommandSession, Renderers};

mod events;
mod traps;
mod types;

pub use types::{
    Answer, Cancelled, Client, ClientSupport, Closed, Inbound, Responses, error,
    language_exception_text, parse, signal_text_for, stop_kind,
};
use types::{
    Header, Input, Owner, Phase, Target, Unshown, capabilities, next_event, next_group_event,
    step_settings,
};

pub struct Session {
    pub(super) client: Client,
    pub(super) views: Option<crate::views::ViewsDir>,
    phase: Phase,

    support: ClientSupport,

    route: Option<super::group::Route>,
    log: super::Log,

    follows: Vec<JoinHandle<()>>,

    unshown: (
        mpsc::UnboundedSender<Unshown>,
        mpsc::UnboundedReceiver<Unshown>,
    ),

    hidden: BTreeSet<MemberNumber>,
    pub(super) breakpoints: Breakpoints,
    pub(super) data: super::watch::Data,
    exceptions: Selection,

    pub(super) references: References,
    backtraces: HashMap<ExecutionContext, Arc<Backtrace>>,
    variables: HashMap<(ExecutionContext, StackFrameId), Arc<VariableSnapshot>>,

    pub(super) thread_ids: ThreadHandles,

    threads: BTreeMap<ThreadId, i64>,

    pub(super) tasks: BTreeMap<microscope_engine::TaskId, i64>,

    pub(super) stackless: BTreeSet<microscope_engine::TaskId>,

    pub(super) modules: BTreeMap<ModuleId, microscope_engine::LoadedModuleRecord>,

    pub(super) display: super::values::Display,

    pub(super) loaded_sources: Option<super::sources::LoadedSources>,

    queue: VecDeque<Inbound>,

    cancelled: Cancelled,
}

impl Session {
    pub fn new(client: Client, cancelled: Cancelled) -> Self {
        Self {
            cancelled,
            client,
            views: None,
            phase: Phase::New,
            support: ClientSupport::UNDECLARED,
            route: None,
            log: super::Log::default(),
            follows: Vec::new(),
            unshown: mpsc::unbounded_channel(),
            hidden: BTreeSet::new(),
            breakpoints: Breakpoints::default(),
            data: super::watch::Data::default(),
            exceptions: Selection::default(),
            references: References::default(),
            backtraces: HashMap::new(),
            variables: HashMap::new(),
            thread_ids: ThreadHandles::default(),
            threads: BTreeMap::new(),
            tasks: BTreeMap::new(),
            stackless: BTreeSet::new(),
            modules: BTreeMap::new(),
            display: super::values::Display::default(),
            loaded_sources: None,
            queue: VecDeque::new(),
        }
    }

    pub(super) fn serving(mut self, route: Option<super::group::Route>, log: super::Log) -> Self {
        self.route = route;
        self.log = log;
        self
    }

    pub async fn run(
        mut self,
        mut inbox: mpsc::Receiver<Inbound>,
        shutdown: impl std::future::Future<Output = ()>,
    ) {
        tokio::pin!(shutdown);

        loop {
            while let Ok(message) = inbox.try_recv() {
                self.queue.push_back(message);
            }

            let input = if let Some(message) = self.queue.pop_front() {
                Some(Input::Message(message))
            } else {
                let (events, group_events) = match self.phase.target_mut() {
                    Some(target) => (&mut target.events, &mut target.group_events),
                    None => (&mut None, &mut None),
                };
                tokio::select! {
                    biased;
                    () = &mut shutdown => None,
                    message = inbox.recv() => message.map(Input::Message),
                    event = next_event(events) => Some(Input::Event(event)),
                    event = next_group_event(group_events) => Some(Input::Group(event)),
                    Some(unshown) = self.unshown.1.recv() => Some(Input::Unshown(unshown)),
                }
            };

            let result = match input {
                None => break,
                Some(Input::Message(message)) => self.message(message).await,
                Some(Input::Group(Ok(event))) => events::group_event(&mut self, event).await,
                Some(Input::Group(Err(broadcast::error::RecvError::Lagged(missed)))) => {
                    self.client
                        .important(format!(
                            "missed {missed} events of the process group; processes may have \
                             joined or ended unannounced"
                        ))
                        .await
                }
                Some(Input::Group(Err(broadcast::error::RecvError::Closed))) => {
                    if let Some(target) = self.phase.target_mut() {
                        target.group_events = None;
                    }
                    Ok(())
                }
                Some(Input::Unshown((member, reason))) => {
                    events::unshown(&mut self, member, reason).await
                }
                Some(Input::Event(Ok(event))) => events::event(&mut self, event).await,
                Some(Input::Event(Err(broadcast::error::RecvError::Lagged(_)))) => {
                    events::resync(&mut self).await
                }
                Some(Input::Event(Err(broadcast::error::RecvError::Closed))) => {
                    if let Some(target) = self.phase.target_mut() {
                        target.events = None;
                    }
                    Ok(())
                }
            };

            if result.is_err() || matches!(self.phase, Phase::Ended) {
                break;
            }
        }

        if !matches!(self.phase, Phase::Ended) {
            let _ = self.end(None).await;
        }

        self.release().await;
    }

    async fn message(&mut self, message: Inbound) -> Result<(), Closed> {
        let (header, arguments) = match message {
            Inbound::Request { seq, command, .. }
                if self.take_cancellation(&seq) && command != "configurationDone" =>
            {
                return self
                    .client
                    .respond(&Header { seq, command }, Err(ErrorBody::cancelled()))
                    .await;
            }

            Inbound::Request {
                seq,
                command,
                arguments,
            } => (Header { seq, command }, arguments),
            Inbound::Cancelled { seq, command } => {
                return self
                    .client
                    .respond(&Header { seq, command }, Err(ErrorBody::cancelled()))
                    .await;
            }

            Inbound::Malformed {
                seq,
                command,
                message,
            } => {
                return self
                    .client
                    .respond(&Header { seq, command }, Err(ErrorBody::new(message)))
                    .await;
            }
        };

        match self.dispatch(&header, arguments).await {
            Ok(Some(answer)) => self.client.answer(&header, Ok(answer)).await,
            Ok(None) => Ok(()),
            Err(error) => self.client.respond(&header, Err(error)).await,
        }
    }

    async fn dispatch(
        &mut self,
        header: &Header,
        arguments: Value,
    ) -> Result<Option<Answer>, ErrorBody> {
        let command = header.command.as_str();
        if matches!(self.phase, Phase::New) && command != "initialize" {
            return Err(ErrorBody::new(format!(
                "the client must send initialize before {command}"
            )));
        }

        let body = match command {
            "initialize" => {
                return self
                    .initialize(header, arguments)
                    .await
                    .map(|body| body.map(Answer::from));
            }
            "launch" => {
                return self
                    .launch(header, arguments)
                    .await
                    .map(|body| body.map(Answer::from));
            }
            "attach" => {
                return self
                    .attach(header, arguments)
                    .await
                    .map(|body| body.map(Answer::from));
            }
            "configurationDone" => {
                return self
                    .configuration_done(header)
                    .await
                    .map(|body| body.map(Answer::from));
            }
            "disconnect" => self.disconnect(arguments).await?,
            "terminate" => self.terminate().await?,
            "restart" => self.restart(arguments).await?,
            "cancel" => json!({}),
            "threads" => self.threads().await?,
            "stackTrace" => self.stack_trace(arguments).await?,
            "scopes" => self.scopes(arguments).await?,
            "variables" => self.variables_request(arguments).await?,
            "evaluate" => self.evaluate(arguments).await?,
            "exceptionInfo" => self.exception_info(arguments)?,
            "continue" => events::continue_execution(self, arguments).await?,
            "next" => {
                events::step(
                    self,
                    arguments,
                    StepKind::OverSource,
                    StepKind::OverInstruction,
                )
                .await?
            }
            "stepIn" => {
                events::step(self, arguments, StepKind::IntoSource, StepKind::Instruction).await?
            }
            "stepOut" => events::step(self, arguments, StepKind::Out, StepKind::Out).await?,
            "stepInTargets" => events::step_in_targets(self, arguments).await?,
            "pause" => events::pause(self).await?,
            "setBreakpoints" => traps::set_breakpoints(self, arguments).await?,
            "setFunctionBreakpoints" => traps::set_function_breakpoints(self, arguments).await?,
            "setExceptionBreakpoints" => traps::set_exception_breakpoints(self, arguments).await?,
            "setInstructionBreakpoints" => {
                traps::set_instruction_breakpoints(self, arguments).await?
            }
            "readMemory" => return self.read_memory(arguments).await.map(Some),
            "writeMemory" => self.write_memory(arguments).await?,
            "setVariable" => self.set_variable(arguments).await?,
            "setExpression" => self.set_expression(arguments).await?,
            "dataBreakpointInfo" => self.data_breakpoint_info(arguments).await?,
            "modules" => self.modules(arguments).await?,
            "loadedSources" => self.loaded_sources().await?,
            "breakpointLocations" => self.breakpoint_locations(arguments)?,
            "gotoTargets" => self.goto_targets(arguments)?,
            "goto" => events::goto(self, arguments).await?,
            "completions" => self.completions(arguments).await?,
            "setDataBreakpoints" => self.set_data_breakpoints(arguments).await?,
            "disassemble" => self.disassemble(arguments).await?,
            "locations" => self.locations(arguments)?,
            "microscope/setValueFormat" => traps::set_value_format(self, arguments).await?,
            "microscope/reloadViews" => traps::reload_views(self, arguments).await?,
            "microscope/removeBreakpoint" => {
                traps::remove_console_breakpoint(self, arguments).await?
            }
            "microscope/renderers" => self.renderers().await?,
            "microscope/renderer" => return self.renderer(arguments).await.map(Some),
            "microscope/draw" => return self.draw(arguments).await.map(Some),
            "source" => {
                return Err(ErrorBody::new(
                    "source contents are not available from the debugger; open the file locally",
                ));
            }
            _ => {
                return Err(ErrorBody::new(format!(
                    "the '{command}' request is not supported"
                )));
            }
        };

        Ok(Some(body.into()))
    }

    async fn initialize(
        &mut self,
        header: &Header,
        arguments: Value,
    ) -> Result<Option<Value>, ErrorBody> {
        if !matches!(self.phase, Phase::New) {
            return Err(ErrorBody::new("the session is already initialized"));
        }

        let arguments = parse::<protocol::InitializeArguments>(arguments, "initialize arguments")?;
        self.support = ClientSupport {
            lines_start_at1: arguments.lines_start_at1.unwrap_or(true),
            columns_start_at1: arguments.columns_start_at1.unwrap_or(true),
            progress: arguments.supports_progress_reporting.unwrap_or(false),
            variable_type: arguments.supports_variable_type.unwrap_or(false),
            memory_references: arguments.supports_memory_references.unwrap_or(false),
            ansi: arguments.supports_ansi_styling.unwrap_or(false),
            invalidated: arguments.supports_invalidated_event.unwrap_or(false),
            memory_events: arguments.supports_memory_event.unwrap_or(false),
            run_in_terminal: arguments.supports_run_in_terminal_request.unwrap_or(false),
            start_debugging: arguments.supports_start_debugging_request.unwrap_or(false),
            drawings: arguments.supports_microscope_drawings.unwrap_or(false),
        };
        self.phase = Phase::Initialized { configured: false };
        self.client.respond(header, Ok(capabilities())).await?;
        self.client.event("initialized", Value::Null).await?;
        Ok(None)
    }

    pub(super) const fn support(&self) -> ClientSupport {
        self.support
    }

    async fn launch(
        &mut self,
        header: &Header,
        arguments: Value,
    ) -> Result<Option<Value>, ErrorBody> {
        self.check_unstarted()?;
        let configuration = config::launch(arguments).map_err(ErrorBody::shown)?;
        let Start::Launch(launch) = &configuration.start else {
            return Err(ErrorBody::new(
                "internal: a launch configuration does not launch",
            ));
        };

        let target = crate::target::DebugTarget::Program(launch.program.clone());
        let (owner, handle) = self
            .open_dap_target(&target, &configuration)
            .await
            .map_err(|error| {
                ErrorBody::shown(format!(
                    "failed to load {}: {error}",
                    launch.program.display()
                ))
            })?;

        self.adopt(owner, handle, configuration, header).await
    }

    async fn attach(
        &mut self,
        header: &Header,
        arguments: Value,
    ) -> Result<Option<Value>, ErrorBody> {
        self.check_unstarted()?;
        let configuration = config::attach(arguments).map_err(ErrorBody::shown)?;
        let (owner, handle) = match &configuration.start {
            Start::Attach {
                member: Some(member),
                ..
            } => self.member(member)?,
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
                self.open_dap_target(&target, &configuration)
                    .await
                    .map_err(|error| {
                        ErrorBody::shown(format!("failed to attach to process {process}: {error}"))
                    })?
            }
            Start::Core(options) => {
                let core = options.core.display().to_string();
                let target = crate::target::DebugTarget::Core(options.clone());
                self.open_dap_target(&target, &configuration)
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

        self.adopt(owner, handle, configuration, header).await
    }

    async fn open_dap_target(
        &self,
        target: &crate::target::DebugTarget,
        configuration: &config::Configuration,
    ) -> anyhow::Result<(Owner, DebuggerHandle)> {
        let opened = self
            .with_progress(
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

    fn member(&self, member: &config::MemberRoute) -> Result<(Owner, DebuggerHandle), ErrorBody> {
        let Some(route) = self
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
        &self,
        title: String,
        work: impl std::future::Future<Output = T>,
    ) -> T {
        if !self.support().progress {
            return work.await;
        }

        let _ = self
            .client
            .event(
                "progressStart",
                json!({"progressId": "load", "title": title, "cancellable": false}),
            )
            .await;
        let result = work.await;
        let _ = self
            .client
            .event("progressEnd", json!({"progressId": "load"}))
            .await;

        result
    }

    fn check_unstarted(&self) -> Result<(), ErrorBody> {
        if self.phase.target().is_some() {
            return Err(ErrorBody::new(
                "the session already has a program; start a new session for another",
            ));
        }

        Ok(())
    }

    async fn adopt(
        &mut self,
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
        let Phase::Initialized { configured } = self.phase else {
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
        let renderers = Renderers::console(self.support().ansi, root.clone());
        let mut settings = crate::cli::config::Settings::defaults(root);
        settings.config.disassembly.syntax = syntax.into();
        let console = CommandSession::new(handle.clone(), renderers, settings);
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
            applied_exceptions: microscope_engine::ExceptionStops::default(),
            applied_syscalls: None,
            console,
            syntax,
            images: HashMap::new(),
            recorded_paths: None,
            pumps: Vec::new(),
            inherited,
            threads,
        };
        self.phase = Phase::Adopted {
            target,
            reply: header.clone(),
        };
        self.warn_debug_information().await?;
        self.load_views(working_directory, &view_files).await?;
        if let Err(error) = traps::apply_signal_policies(self).await {
            let phase = std::mem::replace(&mut self.phase, Phase::Initialized { configured });
            if let Some(mut target) = phase.into_target() {
                let _ = target.owner.end().await;
            }
            return Err(error);
        }

        if !launched {
            self.client
                .event(
                    "capabilities",
                    json!({"capabilities": {"supportsRestartRequest": false}}),
                )
                .await?;
        }

        if core {
            self.warn_core_modules().await?;
        }

        traps::resolve_unresolved(self).await?;
        if configured {
            self.start().await?;
        }

        Ok(None)
    }

    async fn load_views(
        &self,
        working_directory: Option<PathBuf>,
        view_files: &[PathBuf],
    ) -> Result<(), Closed> {
        let Some(target) = self.phase.target() else {
            return Ok(());
        };

        let warnings = if let Some(views) = &self.views {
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
            self.client.important(format!("views: {warning}")).await?;
        }

        Ok(())
    }

    async fn warn_debug_information(&self) -> Result<(), Closed> {
        let Some(handle) = self.handle() else {
            return Ok(());
        };

        let program = handle.module_image();
        for warning in crate::present::debug_information::warnings(&program, true)
            .into_iter()
            .chain(crate::present::debug_information::unkept_images(&[program]))
        {
            self.client.important(warning).await?;
        }

        Ok(())
    }

    async fn warn_core_modules(&self) -> Result<(), Closed> {
        let Some(core) = self.handle().and_then(DebuggerHandle::core_dump) else {
            return Ok(());
        };

        for warning in crate::present::format::core_module_warnings(core) {
            self.client.important(format!("warning: {warning}")).await?;
        }

        Ok(())
    }

    async fn configuration_done(&mut self, header: &Header) -> Result<Option<Value>, ErrorBody> {
        match &mut self.phase {
            Phase::Initialized { configured } | Phase::Started { configured, .. }
                if !*configured =>
            {
                *configured = true;
                Ok(Some(json!({})))
            }
            Phase::Adopted { .. } => {
                self.client.respond(header, Ok(json!({}))).await?;
                self.start().await?;
                Ok(None)
            }
            _ => Err(ErrorBody::new("configuration is already done")),
        }
    }

    async fn start(&mut self) -> Result<(), Closed> {
        let reply = match std::mem::replace(&mut self.phase, Phase::Ended) {
            Phase::Adopted { target, reply } => {
                self.phase = Phase::Started {
                    target,
                    configured: true,
                };
                reply
            }
            other => {
                self.phase = other;
                return Ok(());
            }
        };

        let (method, pipes) = match self.begin().await {
            Ok(begun) => begun,
            Err(error) => {
                self.client.respond(&reply, Err(error)).await?;
                events::ended_target(self).await?;
                return Ok(());
            }
        };

        self.client.respond(&reply, Ok(json!({}))).await?;
        let Some(snapshot) = self.announce_process(method, pipes).await? else {
            return Ok(());
        };

        let Some(target) = self.phase.target_mut() else {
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

        let attached = matches!(target.start, Start::Attach { .. })
            && !matches!(target.owner, Owner::Member(..));
        if !attached {
            return events::show_stop(self, process_id, stop_id, thread_id, reason).await;
        }

        if target.stop_on_entry {
            return events::stopped(self, process_id, stop_id, thread_id, StopReason::Entry).await;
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
                self.set_run(Run::Running(process_id));
                Ok(())
            }
            Err(error) => {
                self.client
                    .important(format!("cannot resume the process: {error}"))
                    .await?;
                events::stopped(self, process_id, stop_id, thread_id, StopReason::Attach).await
            }
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "the body is a JSON object built here, and indexing an object by key inserts"
    )]
    async fn announce_process(
        &mut self,
        method: &'static str,
        pipes: Vec<(OwnedFd, &'static str)>,
    ) -> Result<Option<microscope_engine::StateSnapshot>, Closed> {
        let Some(handle) = self.handle().cloned() else {
            self.client
                .important("internal: the started target is gone")
                .await?;
            return Ok(None);
        };

        let snapshot = handle.snapshot().await.ok();
        let process = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.inferior.live_process());
        let process = process.or_else(|| handle.core_dump().map(|core| core.process_id));

        if let (None, Some(process)) = (self.shown().process(), process) {
            self.set_run(Run::Running(process));
        }

        let Some(target) = self.phase.target_mut() else {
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

        self.client.event("process", body).await?;

        for (read, category) in pipes {
            match output::spawn(read, category, self.client.clone()) {
                Ok(pump) => target.pumps.push(pump),
                Err(error) => {
                    self.client
                        .important(format!("cannot forward the program's {category}: {error}"))
                        .await?;
                }
            }
        }

        self.announce_modules().await?;
        if let Some(snapshot) = &snapshot {
            events::announce_threads(self, snapshot).await?;
        }

        Ok(snapshot)
    }

    async fn restart(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let target = match &mut self.phase {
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
            Err(error) => Err(self::error(error)),
        };

        while let Some(event) = self.queued_event() {
            match event {
                DebuggerEvent::InferiorExited { status, .. } => {
                    events::exited(self, &status, false).await?;
                }
                event => events::event(self, event).await?,
            }
        }

        killed?;
        let (method, pipes) = self.begin().await?;
        self.announce_process(method, pipes).await?;
        Ok(json!({}))
    }

    async fn begin(&mut self) -> Result<(&'static str, Vec<(OwnedFd, &'static str)>), ErrorBody> {
        let supported = self.support().run_in_terminal;
        let Some(target) = self.phase.target_mut() else {
            return Err(ErrorBody::new("internal: no target is ready to start"));
        };

        let Start::Launch(launch) = &target.start else {
            return Ok(("attach", Vec::new()));
        };

        if launch.console != config::Console::Internal {
            super::terminal::launch(
                &self.client,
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

    async fn disconnect(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<protocol::DisconnectArguments>(arguments, "disconnect arguments")?;

        let attached = matches!(
            self.phase.target().map(|target| &target.start),
            Some(Start::Attach { .. })
        );
        let terminate = if attached && arguments.restart == Some(true) {
            Some(false)
        } else {
            arguments.terminate_debuggee
        };

        self.end(terminate).await?;
        Ok(json!({}))
    }

    async fn end(&mut self, terminate: Option<bool>) -> Result<(), Closed> {
        if let Some(reply) = self.abandon_start() {
            self.client
                .respond(
                    &reply,
                    Err(ErrorBody::new(
                        "the session ended before its configuration was done",
                    )),
                )
                .await?;
        }

        if let Some(target) = self.phase.target_mut() {
            let launched = matches!(target.start, Start::Launch(_));

            let member = matches!(target.owner, Owner::Member(..));
            if terminate.unwrap_or(launched && !member)
                && target.run.process().is_some()
                && target.handle.core_dump().is_none()
                && let Err(error) = target.handle.kill().await
                && !matches!(error, Error::NotRunning)
            {
                self.client
                    .important(format!("cannot kill the program: {error}"))
                    .await?;
            }
        }

        if let Some(target) = self.phase.target_mut()
            && let Err(error) = target.owner.end().await
        {
            self.client
                .important(format!("the debugger did not shut down cleanly: {error}"))
                .await?;
        }

        while let Some(event) = self.queued_event() {
            events::event(self, event).await?;
        }

        if self.shown().process().is_some() {
            events::ended_target(self).await?;
        }

        self.release().await;
        Ok(())
    }

    fn queued_event(&mut self) -> Option<DebuggerEvent> {
        try_recv_past_lag(self.phase.target_mut()?.events.as_mut()?)
    }

    fn abandon_start(&mut self) -> Option<Header> {
        match std::mem::replace(&mut self.phase, Phase::Ended) {
            Phase::Adopted { target, reply } => {
                self.phase = Phase::Started {
                    target,
                    configured: false,
                };
                Some(reply)
            }
            other => {
                self.phase = other;
                None
            }
        }
    }

    async fn terminate(&mut self) -> Result<Value, ErrorBody> {
        if let Some(reply) = self.abandon_start() {
            self.client
                .respond(
                    &reply,
                    Err(ErrorBody::new(
                        "the session was terminated before its configuration was done",
                    )),
                )
                .await?;
            events::ended_target(self).await?;
            return Ok(json!({}));
        }

        let Some(handle) = self.handle() else {
            return Ok(json!({}));
        };

        match handle.terminate().await {
            Ok(()) | Err(Error::NotRunning) => Ok(json!({})),
            Err(error) => Err(self::error(error)),
        }
    }

    async fn release(&mut self) {
        if let Some(mut target) = std::mem::replace(&mut self.phase, Phase::Ended).into_target() {
            let _ = target.owner.end().await;
            for pump in target.pumps.drain(..) {
                pump.stop();
            }
        }

        for follow in self.follows.drain(..) {
            #[expect(
                clippy::disallowed_methods,
                reason = "a follow only waits for the client's answer, which no one takes now"
            )]
            follow.abort();
        }
    }

    fn handle(&self) -> Option<&DebuggerHandle> {
        self.phase.target().map(|target| &target.handle)
    }

    pub(super) fn target_handle(&self) -> Result<DebuggerHandle, ErrorBody> {
        self.handle()
            .cloned()
            .ok_or_else(|| ErrorBody::new("no program is loaded"))
    }

    fn shown(&self) -> &Run {
        const NO_PROCESS: &Run = &Run::NoProcess;
        self.phase.target().map_or(NO_PROCESS, |target| &target.run)
    }

    fn events_queued(&self) -> bool {
        self.phase
            .target()
            .and_then(|target| target.events.as_ref())
            .is_some_and(|events| !events.is_empty())
    }

    pub(super) fn stop(&self) -> Option<&Stop> {
        self.shown().stop()
    }

    fn set_run(&mut self, run: Run) {
        let Some(target) = self.phase.target_mut() else {
            return;
        };

        if target.run.stop().map(|stop| stop.id) != run.stop().map(|stop| stop.id) {
            self.references.clear();
            self.backtraces.clear();
            self.variables.clear();
        }

        target.run = run;
    }

    pub(super) fn current_stop(&self) -> Result<Stop, ErrorBody> {
        match self.shown() {
            Run::Stopped(_, stop) => Ok(stop.clone()),
            Run::Running(_) => Err(ErrorBody::not_stopped()),
            Run::NoProcess => Err(ErrorBody::new("the program is not running")),
        }
    }

    fn take_cancellation(&self, seq: &Value) -> bool {
        self.cancelled
            .lock()
            .is_ok_and(|mut cancelled| cancelled.remove(&seq.to_string()))
    }

    fn cancel_inspections(&mut self) {
        for message in &mut self.queue {
            if let Inbound::Request {
                seq,
                command,
                arguments,
            } = message
                && matches!(
                    command.as_str(),
                    "stackTrace"
                        | "scopes"
                        | "variables"
                        | "evaluate"
                        | "disassemble"
                        | "readMemory"
                )
                && arguments["context"] != "repl"
            {
                *message = Inbound::Cancelled {
                    seq: seq.clone(),
                    command: std::mem::take(command),
                };
            }
        }
    }

    pub(super) fn local_path(&self, recorded: &Path) -> PathBuf {
        let Some(target) = self.phase.target() else {
            return recorded.to_owned();
        };

        target
            .source_paths
            .candidates(recorded)
            .into_iter()
            .find(|candidate| candidate.exists())
            .unwrap_or_else(|| recorded.to_owned())
    }

    pub(super) fn recorded_path(&mut self, client: &Path) -> PathBuf {
        let Some(target) = self.phase.target_mut() else {
            return client.to_owned();
        };

        let image = target.handle.module_image();
        let index = target.recorded_paths.get_or_insert_with(|| {
            let mut index = HashMap::new();
            for file in image.source_files() {
                for candidate in target.source_paths.candidates(&file.path) {
                    if let Ok(canonical) = std::fs::canonicalize(&candidate) {
                        index
                            .entry(canonical)
                            .or_insert_with(|| file.path.as_ref().clone());
                    }
                }
            }

            index
        });
        let canonical = std::fs::canonicalize(client).unwrap_or_else(|_| client.to_owned());
        if let Some(recorded) = index.get(&canonical) {
            return recorded.clone();
        }

        let components = client.components().collect::<Vec<_>>();

        for kept in (1..=components.len()).rev() {
            let suffix = components
                .iter()
                .skip(components.len() - kept)
                .collect::<PathBuf>();
            let mut matches = image
                .source_files()
                .iter()
                .filter(|file| file.path.ends_with(&suffix));
            if let (Some(only), None) = (matches.next(), matches.next()) {
                return only.path.as_ref().clone();
            }
        }

        client.to_owned()
    }

    pub(super) async fn image(&mut self, module: ModuleId) -> Option<Arc<ModuleImage>> {
        let target = self.phase.target_mut()?;
        if let Some(image) = target.images.get(&module) {
            return Some(Arc::clone(image));
        }

        let image = target.handle.loaded_module_image(module).await.ok()?;
        target.images.insert(module, Arc::clone(&image));
        Some(image)
    }

    pub(super) async fn backtrace(
        &mut self,
        stop: &Stop,
        context: ExecutionContext,
    ) -> Result<Arc<Backtrace>, ErrorBody> {
        if let Some(trace) = self.backtraces.get(&context) {
            return Ok(Arc::clone(trace));
        }

        let handle = self.target_handle()?;
        let trace = Arc::new(
            handle
                .at(StopContext {
                    stop: stop.id,
                    execution: context,
                    frame: StackFrameId::INNERMOST,
                })
                .backtrace()
                .await
                .map_err(error)?,
        );
        self.backtraces.insert(context, Arc::clone(&trace));
        Ok(trace)
    }

    pub(super) async fn invalidate_values(&self) {
        if self.support().invalidated {
            let _ = self
                .client
                .event("invalidated", json!({"areas": ["variables"]}))
                .await;
        }
    }

    pub(super) fn forget_reads(&mut self) {
        self.backtraces.clear();
        self.variables.clear();
    }

    pub(super) async fn frame_variables(
        &mut self,
        context: StopContext,
    ) -> Result<Arc<VariableSnapshot>, ErrorBody> {
        if let Some(snapshot) = self.variables.get(&(context.execution, context.frame)) {
            return Ok(Arc::clone(snapshot));
        }

        let handle = self.target_handle()?;
        let snapshot = Arc::new(handle.at(context).variables().await.map_err(error)?);
        self.variables
            .insert((context.execution, context.frame), Arc::clone(&snapshot));
        Ok(snapshot)
    }

    pub(super) fn loaded_image(&self, module: ModuleId) -> Option<Arc<ModuleImage>> {
        self.phase.target()?.images.get(&module).cloned()
    }

    pub(super) fn code(&self) -> crate::present::Code {
        let Some(target) = self.phase.target() else {
            return crate::present::Code::default();
        };

        crate::present::Code::new(
            self.modules
                .values()
                .filter_map(|record| {
                    let image = target.images.get(&record.module.id)?;
                    Some((record.module.load_bias, Arc::clone(image)))
                })
                .collect(),
        )
    }

    pub(super) fn syntax(&self) -> microscope_engine::AssemblySyntax {
        self.phase
            .target()
            .map_or_else(microscope_engine::AssemblySyntax::default, |target| {
                target.syntax
            })
    }

    pub(super) fn console(&self) -> Result<&CommandSession, ErrorBody> {
        self.phase
            .target()
            .map(|target| &target.console)
            .ok_or_else(|| ErrorBody::new("no program is loaded"))
    }

    pub(super) fn target_start(&self) -> Option<&Start> {
        self.phase.target().map(|target| &target.start)
    }

    pub(super) fn working_directory(&self) -> Option<&Path> {
        match self.target_start()? {
            Start::Launch(launch) => launch.working_directory.as_deref(),
            Start::Attach { .. } | Start::Core(_) => None,
        }
    }

    pub(super) fn line_from_client(&self, line: i64) -> Option<u64> {
        let line = u64::try_from(line).ok()?;
        if self.support().lines_start_at1 {
            Some(line)
        } else {
            line.checked_add(1)
        }
    }

    pub(super) const fn line_to_client(&self, line: u64) -> u64 {
        if self.support().lines_start_at1 {
            line
        } else {
            line.saturating_sub(1)
        }
    }

    pub(super) const fn column_to_client(&self, column: u64) -> u64 {
        if self.support().columns_start_at1 {
            column
        } else {
            column.saturating_sub(1)
        }
    }

    pub(super) async fn forget_tasks(
        &mut self,
        live: &[microscope_engine::TaskSnapshot],
    ) -> Result<(), Closed> {
        events::forget_tasks(self, live).await
    }

    pub(super) fn thread_listing(&self) -> Option<config::ThreadListing> {
        events::thread_listing(self)
    }

    pub(super) async fn forget_module(&mut self, id: ModuleId) -> Result<(), Closed> {
        events::forget_module(self, id).await
    }
}

pub(super) fn try_recv_past_lag<T: Clone>(rx: &mut broadcast::Receiver<T>) -> Option<T> {
    loop {
        match rx.try_recv() {
            Ok(item) => return Some(item),
            Err(broadcast::error::TryRecvError::Lagged(_)) => {}
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed) => {
                return None;
            }
        }
    }
}

#[cfg(test)]
mod tests;
