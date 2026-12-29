use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use microscope_engine::{
    Backtrace, DebuggerEvent, DebuggerHandle, ExecutionContext, MemberNumber, ModuleId,
    ModuleImage, StackFrameId, StepKind, StopContext, ThreadId, VariableSnapshot,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use super::breakpoints::Breakpoints;
use super::config::{self, Start};
use super::handles::References;
use super::protocol::{self, ErrorBody};
use super::run::{Run, Stop};

use super::signals::Selection;
use super::threads::ThreadHandles;
use crate::cli::CommandSession;

mod events;
mod lifecycle;
mod traps;
mod types;

pub use types::{
    Answer, Cancelled, Client, ClientSupport, Closed, Inbound, Responses, error,
    language_exception_text, parse, signal_text_for, stop_kind,
};
use types::{Header, Input, Phase, Unshown, capabilities, next_event, next_group_event};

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
            let _ = lifecycle::end(&mut self, None).await;
        }

        lifecycle::release(&mut self).await;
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
                return lifecycle::launch(self, header, arguments)
                    .await
                    .map(|body| body.map(Answer::from));
            }
            "attach" => {
                return lifecycle::attach(self, header, arguments)
                    .await
                    .map(|body| body.map(Answer::from));
            }
            "configurationDone" => {
                return lifecycle::configuration_done(self, header)
                    .await
                    .map(|body| body.map(Answer::from));
            }
            "disconnect" => lifecycle::disconnect(self, arguments).await?,
            "terminate" => lifecycle::terminate(self).await?,
            "restart" => lifecycle::restart(self, arguments).await?,
            "cancel" => json!({}),
            "threads" => self.threads().await?,
            "stackTrace" => self.stack_trace(arguments).await?,
            "scopes" => self.scopes(arguments).await?,
            "variables" => self.variables_request(arguments).await?,
            "evaluate" => super::inspect::eval::evaluate(self, arguments).await?,
            "exceptionInfo" => super::inspect::eval::exception_info(self, arguments)?,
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
            "setVariable" => super::inspect::eval::set_variable(self, arguments).await?,
            "setExpression" => super::inspect::eval::set_expression(self, arguments).await?,
            "dataBreakpointInfo" => self.data_breakpoint_info(arguments).await?,
            "modules" => self.modules(arguments).await?,
            "microscope/mapSource" => self.map_source(&arguments)?,
            "microscope/symbols" => self.source_symbols(&arguments)?,
            "loadedSources" => self.loaded_sources().await?,
            "breakpointLocations" => self.breakpoint_locations(arguments)?,
            "gotoTargets" => self.goto_targets(arguments)?,
            "goto" => events::goto(self, arguments).await?,
            "completions" => super::inspect::eval::completions(self, arguments).await?,
            "setDataBreakpoints" => self.set_data_breakpoints(arguments).await?,
            "disassemble" => self.disassemble(arguments).await?,
            "locations" => super::inspect::eval::locations(self, arguments)?,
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
            exact_paths: arguments.require_exact_source_paths.unwrap_or(false),
        };
        self.phase = Phase::Initialized { configured: false };
        self.client.respond(header, Ok(capabilities())).await?;
        self.client.event("initialized", Value::Null).await?;
        Ok(None)
    }

    pub(super) const fn support(&self) -> ClientSupport {
        self.support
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

    fn map_source(&mut self, args: &Value) -> Result<Value, ErrorBody> {
        let from = args
            .get("recorded")
            .and_then(Value::as_str)
            .map(Path::new)
            .ok_or_else(|| ErrorBody::new("Missing recorded path"))?;
        let local = args
            .get("local")
            .and_then(Value::as_str)
            .map(Path::new)
            .filter(|p| p.is_absolute() && p.is_file())
            .and_then(|p| p.canonicalize().ok())
            .ok_or_else(|| ErrorBody::new("Choose an existing file by absolute path"))?;
        let target = self
            .phase
            .target_mut()
            .ok_or_else(|| ErrorBody::new("Load a target first"))?;
        if !target
            .handle
            .module_image()
            .source_files()
            .iter()
            .any(|file| file.path.as_path() == from)
        {
            return Err(ErrorBody::new("This path isn't recorded in the program"));
        }
        let directory = args.get("directory") == Some(&Value::Bool(true));
        let (old, new) = if directory {
            if from.file_name() != local.file_name() {
                return Err(ErrorBody::new("Folder mapping requires matching filenames"));
            }
            (
                from.parent()
                    .filter(|p| p.parent().is_some())
                    .ok_or_else(|| ErrorBody::new("Choose a more specific folder"))?,
                local
                    .parent()
                    .ok_or_else(|| ErrorBody::new("Missing folder"))?,
            )
        } else {
            (from, local.as_path())
        };
        let mut map = microscope_engine::SourcePathMap::new();
        map.push(old, new).map_err(error)?;
        let mut matches = BTreeMap::new();
        for file in target.handle.module_image().source_files() {
            let candidates = map.candidates(&file.path);
            if let Some(candidate) = candidates
                .first()
                .filter(|p| *p != file.path.as_path() && p.is_file())
            {
                let real = candidate
                    .canonicalize()
                    .map_err(|_| ErrorBody::new("Cannot resolve source"))?;
                if directory && !real.starts_with(new)
                    || matches.insert(real, file.path.clone()).is_some()
                {
                    return Err(ErrorBody::new("This folder mapping is ambiguous"));
                }
            }
        }
        if !matches.contains_key(&local) {
            return Err(ErrorBody::new("The mapping does not resolve this path"));
        }
        for file in target.handle.module_image().source_files() {
            for path in target.source_paths.candidates(&file.path) {
                if let Ok(real) = path.canonicalize() {
                    if matches.get(&real).is_some_and(|other| other != &file.path) {
                        return Err(ErrorBody::new(
                            "Another recorded source already uses this local file",
                        ));
                    }
                    if path != *file.path && matches.values().any(|old| old == &file.path) {
                        return Err(ErrorBody::new("This source is already mapped"));
                    }
                }
            }
        }
        target.source_paths.push(old, new).map_err(error)?;
        target.recorded_paths = None;
        target.handle = target
            .handle
            .clone()
            .with_source_paths(target.source_paths.clone());
        Ok(json!({"path":local}))
    }

    pub(super) fn local_path(&self, recorded: &Path) -> PathBuf {
        let Some(target) = self.phase.target() else {
            return recorded.to_owned();
        };

        target
            .source_paths
            .candidates(recorded)
            .into_iter()
            .find_map(|candidate| candidate.canonicalize().ok())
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

        // Project browsers can open unrelated files. They only bind canonical
        // identities or explicit maps. External editors also support Go trimpath
        // builds via unique multi-component suffixes of relative build paths.
        if self.support.exact_paths {
            return client.to_owned();
        }

        let components = client.components().collect::<Vec<_>>();

        let minimum = if client.is_absolute() { 2 } else { 1 };
        for kept in (minimum..=components.len()).rev() {
            let suffix = components
                .iter()
                .skip(components.len() - kept)
                .collect::<PathBuf>();
            let mut matches = image.source_files().iter().filter(|file| {
                (!client.is_absolute() || file.path.is_relative()) && file.path.ends_with(&suffix)
            });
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
