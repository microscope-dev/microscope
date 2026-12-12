use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use microscope_engine::{
    Backtrace, BreakpointSpec, Debugger, DebuggerEvent, DebuggerHandle, Error,
    ExceptionDisposition, ExecutionContext, ExitStatus, GroupEvent, GroupHandle, InferiorState,
    LaunchOptions, LineNumber, MemberNumber, ModuleId, ModuleImage, ProcessGroup, ProcessId,
    ResumeScope, SignalPolicy, StackFrameId, StepKind, StopContext, StopId, StopReason, ThreadId,
    VariableSnapshot, VirtualAddress,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;

use super::breakpoints::{self, Breakpoints, Change, Entry, Group, Key, Placement, State, Want};
use super::config::{self, Configuration, Start};
use super::handles::References;
use super::output;
use super::protocol::{
    self, Binary, ErrorBody, GotoArguments, Outgoing, SetBreakpointsArguments,
    SetExceptionBreakpointsArguments, SetFunctionBreakpointsArguments, ThreadArguments,
};
use super::run::{News, Run, Stop};

use super::signals::Selection;
use super::sources::source_json;
use super::threads::ThreadHandles;
use crate::cli::{Cli, LaunchSettings, Renderers};

const OUTPUT_DRAIN: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Clone)]
pub struct Client {
    outgoing: mpsc::Sender<Outgoing>,
    responses: Arc<Mutex<Responses>>,
}

pub type Response = Result<Value, String>;

/// Correlates adapter-initiated reverse requests (`runInTerminal`, `startDebugging`)
/// with their eventual client responses.
///
/// Entries start in `unsent` keyed by an internal ticket until the writer task assigns
/// the wire `seq` and promotes them to `sent`.
#[derive(Default)]
pub struct Responses {
    next_ticket: u64,

    unsent: HashMap<u64, oneshot::Sender<Response>>,

    sent: HashMap<u64, oneshot::Sender<Response>>,

    closed: bool,
}

impl Responses {
    pub fn sent(&mut self, ticket: u64, seq: u64) {
        if let Some(caller) = self.unsent.remove(&ticket) {
            self.sent.insert(seq, caller);
        }
    }

    pub fn settle(&mut self, seq: u64, response: Response) {
        if let Some(caller) = self.sent.remove(&seq) {
            let _ = caller.send(response);
        }
    }

    pub fn refuse(&mut self, ticket: u64) {
        if let Some(caller) = self.unsent.remove(&ticket) {
            let _ = caller.send(Err("the client cannot do that".to_owned()));
        }
    }

    pub fn close(&mut self) {
        self.closed = true;
        self.unsent.clear();
        self.sent.clear();
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Closed;

impl From<Closed> for ErrorBody {
    fn from(Closed: Closed) -> Self {
        Self::new("the connection to the client closed")
    }
}

impl Client {
    pub fn new(outgoing: mpsc::Sender<Outgoing>) -> Self {
        Self {
            outgoing,
            responses: Arc::default(),
        }
    }

    pub fn responses(&self) -> Arc<Mutex<Responses>> {
        Arc::clone(&self.responses)
    }

    pub(super) async fn request(
        &self,
        command: &'static str,
        arguments: Value,
    ) -> Result<Response, Closed> {
        let (caller, response) = oneshot::channel();
        let ticket = {
            let mut responses = self.responses.lock().map_err(|_| Closed)?;
            if responses.closed {
                return Err(Closed);
            }

            responses.next_ticket += 1;
            let ticket = responses.next_ticket;
            responses.unsent.insert(ticket, caller);
            ticket
        };

        self.outgoing
            .send(Outgoing::Request {
                command,
                arguments,
                ticket,
            })
            .await
            .map_err(|_| Closed)?;
        response.await.map_err(|_| Closed)
    }

    pub async fn event(&self, event: &'static str, body: Value) -> Result<(), Closed> {
        self.outgoing
            .send(Outgoing::Event { event, body })
            .await
            .map_err(|_| Closed)
    }

    async fn respond(
        &self,
        request: &Header,
        result: Result<Value, ErrorBody>,
    ) -> Result<(), Closed> {
        self.answer(request, result.map(Answer::from)).await
    }

    async fn answer(
        &self,
        request: &Header,
        result: Result<Answer, ErrorBody>,
    ) -> Result<(), Closed> {
        let (result, binary) = match result {
            Ok(answer) => (Ok(answer.body), answer.binary),
            Err(error) => (Err(error), None),
        };

        self.outgoing
            .send(Outgoing::Response {
                request_seq: request.seq.clone(),
                command: request.command.clone(),
                result,
                binary,
            })
            .await
            .map_err(|_| Closed)
    }

    pub(super) async fn important(&self, text: impl Into<String>) -> Result<(), Closed> {
        let mut text = text.into();
        text.push('\n');
        self.event("output", json!({"category": "important", "output": text}))
            .await
    }

    async fn thread(&self, reason: &str, id: i64) -> Result<(), Closed> {
        self.event("thread", json!({"reason": reason, "threadId": id}))
            .await
    }

    pub(super) async fn console(&self, text: impl Into<String>) -> Result<(), Closed> {
        let mut text = text.into();
        text.push('\n');
        self.event("output", json!({"category": "console", "output": text}))
            .await
    }
}

pub type Cancelled = Arc<Mutex<HashSet<String>>>;

/// A successful response: its JSON body and any bulk bytes beside it.
pub(super) struct Answer {
    pub body: Value,
    pub binary: Option<Binary>,
}

impl From<Value> for Answer {
    fn from(body: Value) -> Self {
        Self { body, binary: None }
    }
}

#[derive(Debug)]
pub enum Inbound {
    /// A request the client cancelled before the session reached it.
    Cancelled { seq: Value, command: String },
    Request {
        seq: Value,
        command: String,
        arguments: Value,
    },

    Malformed {
        seq: Value,
        command: String,
        message: String,
    },
}

#[derive(Debug, Clone)]
struct Header {
    seq: Value,
    command: String,
}

#[derive(Debug, Clone, Copy)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each is an independent capability the client reports"
)]
pub(super) struct ClientSupport {
    pub lines_start_at1: bool,
    pub columns_start_at1: bool,
    pub progress: bool,
    pub variable_type: bool,
    pub memory_references: bool,
    pub ansi: bool,
    pub invalidated: bool,
    pub memory_events: bool,
    pub run_in_terminal: bool,
    pub start_debugging: bool,

    /// The client draws values with renderers, as `microscope web` does.
    pub drawings: bool,
}

impl ClientSupport {
    const UNDECLARED: Self = Self {
        lines_start_at1: true,
        columns_start_at1: true,
        progress: false,
        variable_type: false,
        memory_references: false,
        ansi: false,
        invalidated: false,
        memory_events: false,
        run_in_terminal: false,
        start_debugging: false,
        drawings: false,
    };
}

/// Owns the underlying debugger or process group; child `Member` sessions borrow the
/// parent's `GroupHandle` and do not shut the group down when they disconnect.
enum Owner {
    Single(Debugger),

    Group {
        group: ProcessGroup,
        routes: Option<super::group::Routes>,
    },

    Member(GroupHandle, MemberNumber),

    Ended,
}

impl Owner {
    const fn member(&self) -> Option<MemberNumber> {
        match self {
            Self::Group { .. } => Some(1),
            Self::Member(_, number) => Some(*number),
            Self::Single(_) | Self::Ended => None,
        }
    }

    fn group(&self) -> Option<&GroupHandle> {
        match self {
            Self::Group { group, .. } => Some(group),
            Self::Member(group, _) => Some(group),
            Self::Single(_) | Self::Ended => None,
        }
    }

    async fn end(&mut self) -> microscope_engine::Result<()> {
        match std::mem::replace(self, Self::Ended) {
            Self::Single(debugger) => debugger.shutdown().await,
            Self::Group { group, routes } => {
                if let Some(routes) = routes {
                    routes.close().await;
                }
                group.shutdown().await
            }
            Self::Member(..) | Self::Ended => Ok(()),
        }
    }
}

type Unshown = (MemberNumber, String);

struct Target {
    owner: Owner,
    handle: DebuggerHandle,

    events: Option<broadcast::Receiver<DebuggerEvent>>,
    group_events: Option<broadcast::Receiver<GroupEvent>>,

    run: Run,

    resynced: u64,
    start: Start,
    stop_on_entry: bool,
    source_paths: microscope_engine::SourcePathMap,
    signals: Vec<(u64, Vec<String>)>,

    default_policies: HashMap<u64, SignalPolicy>,
    applied_policies: HashMap<u64, SignalPolicy>,
    applied_exceptions: microscope_engine::ExceptionStops,

    applied_syscalls: Option<(
        Arc<[microscope_engine::syscalls::SyscallId]>,
        microscope_engine::CatchpointId,
    )>,
    console: Cli,
    syntax: microscope_engine::AssemblySyntax,
    images: HashMap<ModuleId, Arc<ModuleImage>>,

    recorded_paths: Option<HashMap<PathBuf, PathBuf>>,
    pumps: Vec<output::Forwarder>,

    inherited: serde_json::Map<String, Value>,
    threads: config::ThreadListing,
}

/// Tracks the DAP startup barrier. `initialized` is emitted right after
/// `initialize` so clients can configure breakpoints, while the `launch` or
/// `attach` reply is held in `Adopted` until both `adopt` and
/// `configurationDone` arrive in either order.
enum Phase {
    New,

    Initialized { configured: bool },

    Adopted { target: Target, reply: Header },

    Started { target: Target, configured: bool },

    Ended,
}

impl Phase {
    const fn target(&self) -> Option<&Target> {
        match self {
            Self::Adopted { target, .. } | Self::Started { target, .. } => Some(target),
            Self::New | Self::Initialized { .. } | Self::Ended => None,
        }
    }

    const fn target_mut(&mut self) -> Option<&mut Target> {
        match self {
            Self::Adopted { target, .. } | Self::Started { target, .. } => Some(target),
            Self::New | Self::Initialized { .. } | Self::Ended => None,
        }
    }

    fn into_target(self) -> Option<Target> {
        match self {
            Self::Adopted { target, .. } | Self::Started { target, .. } => Some(target),
            Self::New | Self::Initialized { .. } | Self::Ended => None,
        }
    }
}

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

    pub(super) loaded_sources: Option<BTreeMap<PathBuf, BTreeSet<ModuleId>>>,

    queue: VecDeque<Inbound>,

    cancelled: Cancelled,

    pub(super) console_runs: super::Console,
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
            console_runs: super::Console::Commands,
        }
    }

    pub(super) fn serving(mut self, route: Option<super::group::Route>, log: super::Log) -> Self {
        self.route = route;
        self.log = log;
        self
    }

    pub(super) const fn with_console(mut self, console: super::Console) -> Self {
        self.console_runs = console;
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
                Some(Input::Group(Ok(event))) => self.group_event(event).await,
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
                Some(Input::Unshown((member, reason))) => self.unshown(member, reason).await,
                Some(Input::Event(Ok(event))) => self.event(event).await,
                Some(Input::Event(Err(broadcast::error::RecvError::Lagged(_)))) => {
                    self.resync().await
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
            "continue" => self.continue_execution(arguments).await?,
            "next" => {
                self.step(arguments, StepKind::OverSource, StepKind::OverInstruction)
                    .await?
            }
            "stepIn" => {
                self.step(arguments, StepKind::IntoSource, StepKind::Instruction)
                    .await?
            }
            "stepOut" => self.step(arguments, StepKind::Out, StepKind::Out).await?,
            "stepInTargets" => self.step_in_targets(arguments).await?,
            "pause" => self.pause().await?,
            "setBreakpoints" => self.set_breakpoints(arguments).await?,
            "setFunctionBreakpoints" => self.set_function_breakpoints(arguments).await?,
            "setExceptionBreakpoints" => self.set_exception_breakpoints(arguments).await?,
            "setInstructionBreakpoints" => self.set_instruction_breakpoints(arguments).await?,
            "readMemory" => return self.read_memory(arguments).await.map(Some),
            "writeMemory" => self.write_memory(arguments).await?,
            "setVariable" => self.set_variable(arguments).await?,
            "setExpression" => self.set_expression(arguments).await?,
            "dataBreakpointInfo" => self.data_breakpoint_info(arguments).await?,
            "modules" => self.modules(arguments).await?,
            "loadedSources" => self.loaded_sources().await?,
            "breakpointLocations" => self.breakpoint_locations(arguments)?,
            "gotoTargets" => self.goto_targets(arguments)?,
            "goto" => self.goto(arguments).await?,
            "completions" => self.completions(arguments).await?,
            "setDataBreakpoints" => self.set_data_breakpoints(arguments).await?,
            "disassemble" => self.disassemble(arguments).await?,
            "locations" => self.locations(arguments)?,
            "microscope/setValueFormat" => self.set_value_format(arguments).await?,
            "microscope/reloadViews" => self.reload_views(arguments).await?,
            "microscope/renderers" => self.renderers().await?,
            "microscope/renderer" => self.renderer(arguments).await?,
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

        let program = launch.program.clone();
        let title = format!("Loading {}", launch.program.display());
        let debug_files = configuration.debug_files.clone();
        let failed = |error: &dyn std::fmt::Display| {
            ErrorBody::shown(format!(
                "failed to load {}: {error}",
                launch.program.display()
            ))
        };
        let loaded = self
            .with_progress(
                title,
                tokio::task::spawn_blocking(move || {
                    microscope_engine::Program::load(&program, &debug_files)
                }),
            )
            .await
            .map_err(|error| ErrorBody::shown(error.to_string()))?
            .map_err(|error| failed(&error))?;
        let group = ProcessGroup::new(loaded, configuration.follow.clone())
            .map_err(|error| failed(&error))?;
        let handle = group.root();

        self.adopt(
            Owner::Group {
                group,
                routes: None,
            },
            handle,
            configuration,
            header,
        )
        .await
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
                let attached = ProcessGroup::attach(
                    process,
                    executable.as_deref(),
                    configuration.follow.clone(),
                    &configuration.debug_files,
                );
                let group = self
                    .with_progress(format!("Attaching to process {process}"), attached)
                    .await
                    .map_err(|error| {
                        ErrorBody::shown(format!("failed to attach to process {process}: {error}"))
                    })?;
                let handle = group.root();
                (
                    Owner::Group {
                        group,
                        routes: None,
                    },
                    handle,
                )
            }
            Start::Core(options) => {
                let core = options.core.display().to_string();
                let options = options.clone();
                self.with_progress(
                    format!("Opening {core}"),
                    tokio::task::spawn_blocking(move || Debugger::open_core(&options)),
                )
                .await
                .map_err(|error| ErrorBody::shown(error.to_string()))?
                .map_err(|error| {
                    ErrorBody::shown(format!("failed to open the core dump {core}: {error}"))
                })
                .map(|debugger| {
                    let handle = debugger.handle();
                    (Owner::Single(debugger), handle)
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
        let console = Cli::new(
            handle.clone(),
            renderers,
            settings,
            LaunchSettings::default(),
        );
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
        if let Err(error) = self.apply_signal_policies().await {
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

        self.resolve_unresolved().await?;
        if configured {
            self.start().await?;
        }

        Ok(None)
    }

    async fn group_event(&mut self, event: GroupEvent) -> Result<(), Closed> {
        match event {
            GroupEvent::MemberJoined { member, .. } => self.show_member(member).await,
            GroupEvent::MemberWatched { member, program } => {
                self.client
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
                self.client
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
                self.client
                    .important(format!(
                        "breakpoint {breakpoint} could not be updated in process [{member}]: \
                         {reason}"
                    ))
                    .await
            }
            GroupEvent::MemberLost { member } => {
                self.client
                    .important(format!(
                        "the session of process [{member}] failed, and released or killed it"
                    ))
                    .await
            }
            GroupEvent::GroupStopped { member, .. } if self.hidden.contains(&member) => {
                self.client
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

    async fn show_member(&mut self, number: MemberNumber) -> Result<(), Closed> {
        let start_debugging = self.support().start_debugging;
        let log = self.log.clone();
        let Some(target) = self.phase.target_mut() else {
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
            return self
                .unshown(number, "this client cannot start sessions".to_owned())
                .await;
        }

        if routes.is_none() {
            match super::group::Routes::open(group.handle(), log) {
                Ok(opened) => *routes = Some(opened),
                Err(error) => {
                    return self
                        .unshown(number, format!("its session has no socket: {error}"))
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
        let client = self.client.clone();
        let unshown = self.unshown.0.clone();
        self.follows.retain(|follow| !follow.is_finished());
        self.follows.push(tokio::spawn(async move {
            if let Ok(Err(message)) = client.request("startDebugging", arguments).await {
                let _ = unshown.send((number, format!("the client did not start it: {message}")));
            }
        }));
        Ok(())
    }

    async fn unshown(&mut self, member: MemberNumber, reason: String) -> Result<(), Closed> {
        self.hidden.insert(member);
        self.client
            .important(format!(
                "process [{member}] is debugged with the program, but no session shows it: \
                 {reason}; set \"follow\" to \"none\" to let the processes the program starts \
                 run on their own"
            ))
            .await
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

        for warning in crate::cli::format::core_module_warnings(core) {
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
                self.ended_target().await?;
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
            return self.show_stop(process_id, stop_id, thread_id, reason).await;
        }

        if target.stop_on_entry {
            return self
                .stopped(process_id, stop_id, thread_id, StopReason::Entry)
                .await;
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
                self.stopped(process_id, stop_id, thread_id, StopReason::Attach)
                    .await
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
            self.announce_threads(snapshot).await?;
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
                    self.exited(&status, false).await?;
                }
                event => self.event(event).await?,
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
            self.event(event).await?;
        }

        if self.shown().process().is_some() {
            self.ended_target().await?;
        }

        self.release().await;
        Ok(())
    }

    fn queued_event(&mut self) -> Option<DebuggerEvent> {
        self.phase.target_mut()?.events.as_mut()?.try_recv().ok()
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
            self.ended_target().await?;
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

    async fn continue_execution(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<ThreadArguments>(arguments, "continue arguments")?;
        let stop = self.current_stop()?;
        let single = arguments.single_thread.unwrap_or(false);
        let scope = self.resume_scope(single, &arguments)?;
        let group = self
            .phase
            .target()
            .and_then(|target| target.owner.group())
            .filter(|group| !single && group.stops() == microscope_engine::StopScope::Group)
            .cloned();
        if let Some(group) = group {
            let observed = self
                .phase
                .target()
                .and_then(|target| target.owner.member())
                .map(|member| (member, stop.id));
            group.resume_all(observed).await.map_err(error)?;
        } else {
            let handle = self.target_handle()?;
            handle
                .continue_execution(stop.id, scope, ExceptionDisposition::Pass)
                .await
                .map_err(error)?;
        }
        self.set_run(self.shown().resumed());
        self.cancel_inspections();

        Ok(json!({"allThreadsContinued": !single}))
    }

    fn resume_scope(
        &self,
        single: bool,
        arguments: &ThreadArguments,
    ) -> Result<ResumeScope, ErrorBody> {
        if single {
            let context = self.thread_ids.context(arguments.thread_id)?;
            return context
                .as_thread()
                .map(ResumeScope::Thread)
                .ok_or_else(|| ErrorBody::new(format!("{context} cannot run alone")));
        }

        self.shown()
            .process()
            .map(ResumeScope::Process)
            .ok_or_else(|| ErrorBody::new("the program is not running"))
    }

    async fn step(
        &mut self,
        arguments: Value,
        source: StepKind,
        instruction: StepKind,
    ) -> Result<Value, ErrorBody> {
        let arguments = parse::<ThreadArguments>(arguments, "step arguments")?;
        let stop = self.current_stop()?;
        let context = self.thread_ids.context(arguments.thread_id)?;
        let single = arguments.single_thread.unwrap_or(false);
        let scope = self.resume_scope(single, &arguments)?;
        let kind = if arguments.granularity.as_deref() == Some("instruction") {
            instruction
        } else {
            source
        };

        let handle = self.target_handle()?;

        let call = match arguments.target_id {
            Some(target) if kind == StepKind::IntoSource => {
                Some(self.references.call_of(target).ok_or_else(|| {
                    ErrorBody::new("the step-in target belongs to an earlier stop")
                })?)
            }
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
        self.set_run(self.shown().resumed());
        self.cancel_inspections();

        self.client
            .event(
                "continued",
                json!({"threadId": arguments.thread_id, "allThreadsContinued": !single}),
            )
            .await?;

        Ok(json!({}))
    }

    async fn step_in_targets(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<protocol::ScopesArguments>(arguments, "stepInTargets arguments")?;
        self.current_stop()?;
        let context = self
            .references
            .frame_context(arguments.frame_id)
            .ok_or_else(|| ErrorBody::new("the frame belongs to an earlier stop"))?;
        if context.frame != StackFrameId::INNERMOST {
            return Ok(json!({"targets": []}));
        }

        let handle = self.target_handle()?;
        let listed = handle.at(context).step_targets().await.map_err(error)?;
        let mut targets = Vec::with_capacity(listed.len());

        for target in listed.iter() {
            let id = self.references.step_target(target.call)?;
            let label = match (&target.callee, target.target) {
                (Some(callee), _) => callee.to_string(),
                (None, Some(address)) => format!("call to {address}"),
                (None, None) => format!("indirect call at {}", target.call),
            };

            targets.push(json!({"id": id, "label": label}));
        }

        Ok(json!({"targets": targets}))
    }

    async fn goto(&self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<GotoArguments>(arguments, "goto arguments")?;
        let stop = self.current_stop()?;
        let context = self.thread_ids.context(arguments.thread_id)?;
        let target = self
            .references
            .target_of(arguments.target_id)
            .cloned()
            .ok_or_else(|| ErrorBody::new("the goto target belongs to an earlier stop"))?;
        let handle = self.target_handle()?;
        handle
            .start_jump(stop.id, context, target)
            .await
            .map_err(error)?;

        Ok(json!({}))
    }

    async fn pause(&self) -> Result<Value, ErrorBody> {
        if matches!(self.shown(), Run::NoProcess)
            && let Some(handle) = self.handle()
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

        let paused = if let Some(group) = self
            .phase
            .target()
            .and_then(|target| target.owner.group())
            .filter(|group| group.stops() == microscope_engine::StopScope::Group)
        {
            group.pause_all().await.map(drop)
        } else {
            self.target_handle()?.pause().await.map(drop)
        };

        match paused {
            Ok(()) | Err(Error::AlreadyStopped) => Ok(json!({})),
            Err(Error::NotRunning) => Err(ErrorBody::new("the program is not running")),
            Err(error) => Err(self::error(error)),
        }
    }

    async fn program_changed(
        &mut self,
        process: Option<microscope_engine::ProcessId>,
        program: &Path,
    ) -> Result<(), Closed> {
        if let Some(target) = self.phase.target_mut() {
            target.recorded_paths = None;
        }

        let Some(process) = process else {
            return Ok(());
        };

        self.client
            .console(crate::cli::format::program_changed(
                process,
                program,
                crate::cli::terminal::Renderer::new(false),
            ))
            .await
    }

    async fn event(&mut self, event: DebuggerEvent) -> Result<(), Closed> {
        match event {
            DebuggerEvent::InferiorLaunched { .. }
            | DebuggerEvent::InferiorAttached { .. }
            | DebuggerEvent::InferiorContinued { .. }
            | DebuggerEvent::InferiorStopped { .. }
            | DebuggerEvent::InferiorExited { .. }
            | DebuggerEvent::InferiorDetached { .. } => self.run_event(event).await?,
            DebuggerEvent::ThreadStarted { thread_id, .. } => {
                self.announce_thread(thread_id).await?;
            }
            DebuggerEvent::ThreadExited { thread_id, .. } => {
                if let Some(id) = self.threads.remove(&thread_id) {
                    self.client.thread("exited", id).await?;
                }
            }
            DebuggerEvent::ModuleLoaded { module, .. } => self.announce_module(&module).await?,
            DebuggerEvent::ModuleUnloaded { module, .. } => {
                self.forget_module(module.module.id).await?;
            }
            DebuggerEvent::SignalReceived {
                thread_id,
                exception,
                ..
            } => {
                self.client
                    .console(crate::cli::format::signal_received(
                        thread_id,
                        &exception,
                        crate::cli::terminal::Renderer::new(false),
                    ))
                    .await?;
            }
            DebuggerEvent::ChildReleased {
                process_id, child, ..
            } => {
                self.client
                    .console(crate::cli::format::child_released(
                        process_id,
                        child,
                        crate::cli::terminal::Renderer::new(false),
                    ))
                    .await?;
            }
            DebuggerEvent::ProgramChanged {
                process_id,
                program,
                ..
            } => self.program_changed(process_id, &program.path).await?,
            DebuggerEvent::BreakpointsChanged { .. } => self.sync_breakpoints().await?,
            DebuggerEvent::LogMessage { parts, .. } => {
                self.client
                    .console(crate::cli::format::log_message(&parts))
                    .await?;
            }
            DebuggerEvent::ConditionFailed { owner, error, .. } => {
                self.condition_failed(owner, &error).await?;
            }
            DebuggerEvent::WatchpointsInvalidated { invalidated, .. } => {
                self.data_invalidated(&invalidated).await?;
            }
            DebuggerEvent::WatchpointsChanged { .. } => self.sync_data().await?,
            DebuggerEvent::CatchpointsChanged { .. } | DebuggerEvent::StateChanged { .. } => {}
        }

        Ok(())
    }

    async fn run_event(&mut self, event: DebuggerEvent) -> Result<(), Closed> {
        let Some(target) = self.phase.target() else {
            return Ok(());
        };

        match super::run::news(&target.run, target.resynced, event) {
            News::Started(process) => {
                self.set_run(Run::Running(process));

                self.announce_thread(ThreadId::new(process.get())).await
            }
            News::Stopped {
                process,
                stop,
                thread,
                reason,
            } => self.stopped(process, stop, thread, reason).await,
            News::ResumedElsewhere => self.resumed_elsewhere().await,
            News::Exited(status) => self.exited(&status, true).await,
            News::Detached => {
                self.set_run(Run::NoProcess);
                self.client.event("terminated", json!({})).await
            }
            News::None => Ok(()),
        }
    }

    async fn resumed_elsewhere(&mut self) -> Result<(), Closed> {
        let Some(stop) = self.stop().cloned() else {
            return Ok(());
        };

        self.set_run(self.shown().resumed());
        let Some(id) = self.client_id(stop.context) else {
            return Ok(());
        };

        self.client
            .event(
                "continued",
                json!({"threadId": id, "allThreadsContinued": true}),
            )
            .await
    }

    async fn condition_failed(
        &self,
        owner: microscope_engine::ConditionOwner,
        error: &str,
    ) -> Result<(), Closed> {
        let subject = match owner {
            microscope_engine::ConditionOwner::Breakpoint(breakpoint) => {
                let id = self
                    .breakpoints
                    .entries()
                    .find(|(_, entry)| entry.breakpoint() == Some(breakpoint))
                    .map_or_else(|| breakpoint.to_string(), |(_, entry)| entry.id.to_string());
                format!("breakpoint {id}")
            }
            microscope_engine::ConditionOwner::Watchpoint(watchpoint) => self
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

        self.client
            .important(format!(
                "{subject} stopped because its condition could not be evaluated: {error}"
            ))
            .await
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "the body is a JSON object built here, and indexing an object by key inserts"
    )]
    async fn stopped(
        &mut self,
        process: ProcessId,
        stop: StopId,
        thread: ThreadId,
        reason: StopReason,
    ) -> Result<(), Closed> {
        self.set_run(Run::Running(process));
        let snapshot = match self.target_handle() {
            Ok(handle) => handle.snapshot().await.ok(),
            Err(_) => None,
        };

        let context = self.stopped_context(snapshot.as_ref(), thread);
        let selected = snapshot
            .as_ref()
            .filter(|snapshot| snapshot.selected == Some(ExecutionContext::Thread(thread)))
            .and_then(|snapshot| snapshot.selected_frame)
            .unwrap_or(StackFrameId::INNERMOST);
        self.announce(context).await?;
        let mut body = json!({
            "allThreadsStopped": true,
            "preserveFocusHint": false,
        });
        if let Some(id) = self.client_id(context) {
            body["threadId"] = id.into();
        }

        let (kind, description, text) = match &reason {
            StopReason::Breakpoint { hits, .. } => {
                let (ids, kind) = self.breakpoints.hit(hits);
                body["hitBreakpointIds"] = ids.into();
                (kind, None, None)
            }
            StopReason::Watchpoint { hits } => {
                body["hitBreakpointIds"] = self.data.hit(hits).into();
                (
                    "data breakpoint",
                    Some(self.watch_description(hits).await),
                    None,
                )
            }
            StopReason::WatchpointInvalidated { invalidated } => {
                self.data_invalidated(invalidated).await?;
                (
                    "data breakpoint",
                    Some(
                        invalidated
                            .iter()
                            .map(|entry| {
                                format!(
                                    "the watch on {} ended: {}",
                                    crate::cli::format::watch_subject(&entry.watchpoint),
                                    crate::cli::format::invalidation_text(entry.reason)
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("; "),
                    ),
                    None,
                )
            }
            StopReason::Exited(_) => return Ok(()),
            other => describe_stop(other),
        };

        body["reason"] = kind.into();
        let told = kind;
        if let Some(description) = description {
            body["description"] = description.into();
        }

        if let Some(text) = text {
            body["text"] = text.into();
        }

        self.set_run(Run::Stopped(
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

        self.client.event("stopped", body).await
    }

    async fn exited(&mut self, status: &ExitStatus, ends_session: bool) -> Result<(), Closed> {
        if let Some(target) = self.phase.target_mut() {
            for pump in target.pumps.drain(..) {
                pump.finish(OUTPUT_DRAIN).await;
            }
        }

        self.set_run(Run::NoProcess);
        if let ExitStatus::Terminated(info) = status {
            self.client
                .important(format!(
                    "the program was terminated by {} ({})",
                    signal_text(info.code),
                    info.description
                ))
                .await?;
        }

        self.client
            .event("exited", json!({"exitCode": exit_code(status)}))
            .await?;

        if ends_session {
            self.ended_target().await
        } else {
            self.forget_program().await
        }
    }

    async fn ended_target(&mut self) -> Result<(), Closed> {
        self.forget_program().await?;
        self.client.event("terminated", json!({})).await
    }

    async fn forget_program(&mut self) -> Result<(), Closed> {
        self.set_run(Run::NoProcess);
        let tasks = std::mem::take(&mut self.tasks).into_values();

        for id in std::mem::take(&mut self.threads).into_values().chain(tasks) {
            self.client.thread("exited", id).await?;
        }

        Ok(())
    }

    pub(super) async fn forget_tasks(
        &mut self,
        live: &[microscope_engine::TaskSnapshot],
    ) -> Result<(), Closed> {
        let live = live.iter().map(|task| task.id).collect::<BTreeSet<_>>();
        let gone = self
            .tasks
            .keys()
            .filter(|task| !live.contains(task))
            .copied()
            .collect::<Vec<_>>();

        for task in gone {
            if let Some(id) = self.tasks.remove(&task) {
                self.client.thread("exited", id).await?;
            }
        }

        Ok(())
    }

    pub(super) fn thread_listing(&self) -> Option<config::ThreadListing> {
        self.phase.target().map(|target| target.threads)
    }

    fn stopped_context(
        &self,
        snapshot: Option<&microscope_engine::StateSnapshot>,
        thread: ThreadId,
    ) -> ExecutionContext {
        let lists_tasks = self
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

    fn client_id(&self, context: ExecutionContext) -> Option<i64> {
        match context {
            ExecutionContext::Thread(thread) => self.threads.get(&thread).copied(),
            ExecutionContext::Task(task) => self.tasks.get(&task).copied(),
        }
    }

    async fn announce(&mut self, context: ExecutionContext) -> Result<(), Closed> {
        let task = match context {
            ExecutionContext::Thread(thread) => return self.announce_thread(thread).await,
            ExecutionContext::Task(task) => task,
        };

        if self.tasks.contains_key(&task) {
            return Ok(());
        }

        match self.thread_ids.id(context) {
            Ok(id) => {
                self.tasks.insert(task, id);
                self.client.thread("started", id).await
            }
            Err(error) => self.client.important(error.short).await,
        }
    }

    async fn announce_thread(&mut self, thread: ThreadId) -> Result<(), Closed> {
        if self.threads.contains_key(&thread) {
            return Ok(());
        }

        match self.thread_ids.id(ExecutionContext::Thread(thread)) {
            Ok(id) => {
                self.threads.insert(thread, id);
                self.client.thread("started", id).await
            }
            Err(error) => self.client.important(error.short).await,
        }
    }

    async fn announce_threads(
        &mut self,
        snapshot: &microscope_engine::StateSnapshot,
    ) -> Result<(), Closed> {
        let live = snapshot
            .threads
            .iter()
            .map(|thread| thread.id)
            .collect::<BTreeSet<_>>();
        let gone = self
            .threads
            .keys()
            .filter(|thread| !live.contains(thread))
            .copied()
            .collect::<Vec<_>>();

        for thread in gone {
            if let Some(id) = self.threads.remove(&thread) {
                self.client.thread("exited", id).await?;
            }
        }

        for thread in live {
            self.announce_thread(thread).await?;
        }

        Ok(())
    }

    pub(super) async fn forget_module(&mut self, id: ModuleId) -> Result<(), Closed> {
        if let Some(target) = self.phase.target_mut() {
            target.images.remove(&id);
        }

        let Some(record) = self.modules.remove(&id) else {
            return Ok(());
        };

        self.client
            .event(
                "module",
                json!({"reason": "removed", "module": super::sources::module_json(&record, None)}),
            )
            .await?;

        self.remove_loaded_sources(id).await
    }

    async fn resync(&mut self) -> Result<(), Closed> {
        let Some(handle) = self.handle().cloned() else {
            return Ok(());
        };

        let Ok(snapshot) = handle.snapshot().await else {
            return Ok(());
        };

        if let Some(target) = self.phase.target_mut() {
            target.resynced = snapshot.revision;
        }

        self.announce_threads(&snapshot).await?;
        self.announce_modules().await?;
        match snapshot.inferior {
            InferiorState::Stopped {
                process_id,
                stop_id,
                thread_id,
                reason,
            } => self.show_stop(process_id, stop_id, thread_id, reason).await,
            InferiorState::Running { process_id, .. } => match self.shown() {
                Run::NoProcess => {
                    self.set_run(Run::Running(process_id));
                    Ok(())
                }
                Run::Running(_) => Ok(()),
                Run::Stopped(..) => self.resumed_elsewhere().await,
            },

            InferiorState::Exited { status, .. }
                if self.shown().process().is_some() && !self.events_queued() =>
            {
                self.exited(&status, true).await
            }
            InferiorState::Detached { .. }
                if self.shown().process().is_some() && !self.events_queued() =>
            {
                self.ended_target().await
            }
            InferiorState::NotStarted
            | InferiorState::Exited { .. }
            | InferiorState::Detached { .. } => Ok(()),
        }
    }

    async fn show_stop(
        &mut self,
        process: ProcessId,
        stop: StopId,
        thread: ThreadId,
        reason: StopReason,
    ) -> Result<(), Closed> {
        if self.stop().is_some_and(|shown| shown.id == stop) {
            return Ok(());
        }

        self.stopped(process, stop, thread, reason).await
    }

    async fn set_breakpoints(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<SetBreakpointsArguments>(arguments, "setBreakpoints arguments")?;
        let path = arguments.source.path.ok_or_else(|| {
            ErrorBody::new(
                "breakpoints need a source with a path; source references are not supported",
            )
        })?;
        let lines_start_at1 = self.support().lines_start_at1;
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

        self.replace_group(Group::Source(PathBuf::from(path)), wants)
            .await
    }

    async fn set_function_breakpoints(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<SetFunctionBreakpointsArguments>(
            arguments,
            "setFunctionBreakpoints arguments",
        )?;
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
        self.replace_group(Group::Functions, wants).await
    }

    async fn set_instruction_breakpoints(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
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
        self.replace_group(Group::Instructions, wants).await
    }

    async fn replace_group(&mut self, group: Group, wants: Vec<Want>) -> Result<Value, ErrorBody> {
        let entries = breakpoints::replace_group(self, group.clone(), wants).await?;
        let body = entries
            .iter()
            .map(|entry| self.breakpoint_json(&group, entry))
            .collect::<Vec<_>>();

        Ok(json!({"breakpoints": body}))
    }

    async fn resolve_unresolved(&mut self) -> Result<(), Closed> {
        for (group, entry) in self.breakpoints.unresolved() {
            let state = breakpoints::resolve(self, &group, &entry.want).await;
            let entry = Entry { state, ..entry };
            self.breakpoints.replace(&group, entry.clone());
            self.client
                .event(
                    "breakpoint",
                    json!({"reason": "changed", "breakpoint": self.breakpoint_json(&group, &entry)}),
                )
                .await?;
        }

        Ok(())
    }

    async fn sync_breakpoints(&mut self) -> Result<(), Closed> {
        let Some(handle) = self.handle().cloned() else {
            return Ok(());
        };

        let Ok(snapshot) = handle.snapshot().await else {
            return Ok(());
        };

        for change in self.breakpoints.sync(&snapshot.breakpoints) {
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
                entry.state = self.state_of(core).await;
                self.breakpoints.replace(&Group::Console, entry.clone());
            }

            self.client
                .event(
                    "breakpoint",
                    json!({"reason": reason, "breakpoint": self.breakpoint_json(&Group::Console, &entry)}),
                )
                .await?;
        }

        for (group, entry) in self.breakpoints.owned_entries() {
            let Some(core) = snapshot
                .breakpoints
                .iter()
                .find(|core| Some(core.id) == entry.breakpoint())
            else {
                continue;
            };

            let state = self.state_of(core).await;
            if state == entry.state {
                continue;
            }

            let entry = Entry { state, ..entry };
            self.breakpoints.replace(&group, entry.clone());
            self.client
                .event(
                    "breakpoint",
                    json!({"reason": "changed", "breakpoint": self.breakpoint_json(&group, &entry)}),
                )
                .await?;
        }

        Ok(())
    }

    async fn state_of(&mut self, breakpoint: &microscope_engine::Breakpoint) -> State {
        if !breakpoint.enabled {
            return State::Disabled {
                breakpoint: breakpoint.id,
            };
        }

        if breakpoint.ready_locations().next().is_none() {
            return State::Pending {
                breakpoint: breakpoint.id,
                message: crate::present::breakpoints::pending_message(breakpoint).unwrap_or_else(|| format!(
                    "no loaded module has code for {}; the breakpoint resolves when one that does loads",
                    breakpoint.spec
                )),
            };
        }

        State::Resolved {
            breakpoint: breakpoint.id,
            placement: self.placement(breakpoint).await,
            message: crate::present::breakpoints::pending_message(breakpoint),
        }
    }

    async fn placement(&mut self, breakpoint: &microscope_engine::Breakpoint) -> Placement {
        let Some(handle) = self.handle().cloned() else {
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
                        microscope_engine::ManagedPlace::Line { path, line } => {
                            Some((self.local_path(Path::new(&**path)), u64::from(*line)))
                        }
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
                match (self.image(library).await, bias) {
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

            Some((self.local_path(&file.path), line.get()))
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
    fn breakpoint_json(&self, group: &Group, entry: &Entry) -> Value {
        let mut body = json!({"id": entry.id});
        let (message, reason) = match &entry.state {
            State::Resolved {
                placement, message, ..
            } => {
                body["verified"] = true.into();
                if let Some(message) = message {
                    body["message"] = message.clone().into();
                }
                if let Some((path, line)) = &placement.source {
                    body["line"] = self.line_to_client(*line).into();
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
            State::Pending { message, .. } => (message.clone(), Some("pending")),
            State::Disabled { breakpoint } => (
                format!("disabled; enable {breakpoint} in the debug console"),
                None,
            ),
            State::Unresolved { message, pending } => (
                message.clone(),
                Some(if *pending { "pending" } else { "failed" }),
            ),
        };

        body["verified"] = false.into();
        body["message"] = message.into();
        if let Some(reason) = reason {
            body["reason"] = reason.into();
        }

        if let (Group::Source(client), Key::Line(line)) = (group, &entry.want.key) {
            body["line"] = self.line_to_client(*line).into();
            body["source"] = source_json(client);
        }

        body
    }

    async fn set_exception_breakpoints(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<SetExceptionBreakpointsArguments>(
            arguments,
            "setExceptionBreakpoints arguments",
        )?;
        let (selection, breakpoints) = Selection::parse(&arguments);
        self.exceptions = selection;
        self.apply_signal_policies().await?;
        Ok(json!({"breakpoints": breakpoints}))
    }

    async fn apply_signal_policies(&mut self) -> Result<(), ErrorBody> {
        let Some(target) = self.phase.target_mut() else {
            return Ok(());
        };

        let exceptions = self.exceptions.exceptions();
        if target.applied_exceptions != exceptions {
            target
                .handle
                .set_exception_stops(exceptions)
                .await
                .map_err(error)?;
            target.applied_exceptions = exceptions;
        }

        let syscalls = self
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

        for code in microscope_engine::signal_codes() {
            let mut policy = *target
                .default_policies
                .get(&code)
                .ok_or_else(|| ErrorBody::new(format!("signal {code} has no default policy")))?;
            policy.stop = self.exceptions.stops(code);
            policy.print |= policy.stop;

            for (_, actions) in target.signals.iter().filter(|(signal, _)| *signal == code) {
                for action in actions {
                    crate::cli::commands::apply_signal_action(&mut policy, action)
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

    async fn set_value_format(&mut self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments = parse::<protocol::SetValueFormatArguments>(
            arguments,
            "microscope/setValueFormat arguments",
        )?;
        if self.display.hex != arguments.hex {
            self.display.hex = arguments.hex;
            if self.stop().is_some() {
                self.invalidate_values().await;
            }
        }

        Ok(json!({}))
    }

    /// Reads view files again after they change on disk, so values present
    /// and draw with them as they are now.
    async fn reload_views(&self, arguments: Value) -> Result<Value, ErrorBody> {
        let arguments =
            parse::<protocol::ReloadViewsArguments>(arguments, "microscope/reloadViews arguments")?;
        let target = self
            .phase
            .target()
            .ok_or_else(|| ErrorBody::new("no program is loaded"))?;
        let warnings = target
            .console
            .reload_view_files(self.views.as_ref(), &arguments.view_files)
            .await;
        for warning in &warnings {
            self.client.important(format!("views: {warning}")).await?;
        }

        if self.stop().is_some() {
            self.invalidate_values().await;
        }

        Ok(json!({"warnings": warnings}))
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

    pub(super) fn console(&self) -> Result<&Cli, ErrorBody> {
        self.phase
            .target()
            .map(|target| &target.console)
            .ok_or_else(|| ErrorBody::new("no program is loaded"))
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
}

fn capabilities() -> Value {
    json!({
        "supportsConfigurationDoneRequest": true,
        "supportsFunctionBreakpoints": true,
        "supportsHitConditionalBreakpoints": true,
        "supportsConditionalBreakpoints": true,
        "supportsLogPoints": true,
        "supportsEvaluateForHovers": true,
        "supportsClipboardContext": true,
        "supportsExceptionInfoRequest": true,
        "supportsExceptionFilterOptions": true,
        "exceptionBreakpointFilters": super::signals::filters(),
        "supportTerminateDebuggee": true,
        "supportsTerminateRequest": true,
        "supportsInstructionBreakpoints": true,
        "supportsRestartRequest": true,
        "supportsWriteMemoryRequest": true,
        "supportsSetVariable": true,
        "supportsSetExpression": true,
        "supportsCancelRequest": true,
        "supportsDisassembleRequest": true,
        "supportsReadMemoryRequest": true,
        "supportsSteppingGranularity": true,
        "supportsSingleThreadExecutionRequests": true,
        "supportsDataBreakpoints": true,
        "supportsDataBreakpointBytes": true,
        "breakpointModes": super::watch::modes(),
        "supportsModulesRequest": true,
        "supportsLoadedSourcesRequest": true,
        "supportsBreakpointLocationsRequest": true,
        "supportsGotoTargetsRequest": true,
        "supportsStepInTargetsRequest": true,
        "supportsValueFormattingOptions": true,
        "supportsCompletionsRequest": true,
        "completionTriggerCharacters": [" ", ".", ">", "$"],
        "supportsANSIStyling": true,
        "supportsDelayedStackTraceLoading": true,
    })
}

enum Input {
    Message(Inbound),
    Event(Result<DebuggerEvent, broadcast::error::RecvError>),

    Group(Result<GroupEvent, broadcast::error::RecvError>),

    Unshown((MemberNumber, String)),
}

async fn next_group_event(
    events: &mut Option<broadcast::Receiver<GroupEvent>>,
) -> Result<GroupEvent, broadcast::error::RecvError> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

async fn next_event(
    events: &mut Option<broadcast::Receiver<DebuggerEvent>>,
) -> Result<DebuggerEvent, broadcast::error::RecvError> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

async fn step_settings(
    handle: &DebuggerHandle,
    step_into_runtime: bool,
    step_skips: microscope_engine::StepSkips,
) -> Result<HashMap<u64, SignalPolicy>, ErrorBody> {
    let mut default_policies = HashMap::new();

    for code in microscope_engine::signal_codes() {
        default_policies.insert(code, handle.signal_policy(code).await.map_err(error)?);
    }

    if step_into_runtime {
        handle.set_step_into_runtime(true).await.map_err(error)?;
    }
    if !step_skips.patterns().is_empty() {
        handle.set_step_skips(step_skips).await.map_err(error)?;
    }

    Ok(default_policies)
}

fn breakpoint_options(
    want: &Want,
) -> microscope_engine::Result<microscope_engine::BreakpointOptions> {
    Ok(microscope_engine::BreakpointOptions {
        hit_condition: want.hit_condition.as_deref().map(str::parse).transpose()?,
        condition: want
            .condition
            .as_deref()
            .map(microscope_engine::Condition::parse)
            .transpose()?,
        log_message: want
            .log_message
            .as_deref()
            .map(microscope_engine::LogMessage::parse)
            .transpose()?,

        pending: true,
        ..microscope_engine::BreakpointOptions::default()
    })
}

pub(super) fn parse<T: serde::de::DeserializeOwned>(
    arguments: Value,
    what: &str,
) -> Result<T, ErrorBody> {
    config::parse(arguments, what).map_err(ErrorBody::new)
}

pub(super) fn error(error: Error) -> ErrorBody {
    match error {
        Error::NotStopped => ErrorBody::not_stopped(),
        error => ErrorBody::new(error.to_string()),
    }
}

fn exit_code(status: &ExitStatus) -> i64 {
    match status {
        ExitStatus::Code(code) | ExitStatus::CodeWithRaw { code, .. } => *code,
        ExitStatus::Terminated(info) => 128 + i64::try_from(info.code).unwrap_or(0),
    }
}

const DESCRIBED_ELSEWHERE: &str = "internal: the session describes this stop itself";

pub(super) fn stop_kind(reason: &StopReason) -> &'static str {
    describe_stop(reason).0
}

fn describe_stop(reason: &StopReason) -> (&'static str, Option<String>, Option<String>) {
    match reason {
        StopReason::Step { .. }
        | StopReason::StepIncomplete { .. }
        | StopReason::TaskEnded { .. }
        | StopReason::FutureDropped { .. } => describe_step_stop(reason),
        StopReason::Pause => ("pause", None, None),
        StopReason::Jump => ("goto", None, None),
        StopReason::Assignment => ("step", None, Some("the variable was assigned".to_owned())),
        StopReason::Entry | StopReason::Attach => ("entry", None, None),
        StopReason::LanguageException(exception) => (
            "exception",
            Some(exception.message.to_string()),
            Some(language_exception_text(exception.kind).to_owned()),
        ),
        StopReason::RuntimeEvent { description } => (
            "exception",
            Some(format!(
                "the runtime reported an event that could not be read: {description}"
            )),
            Some("unreadable runtime event".to_owned()),
        ),
        StopReason::ProgramBreakpoint { address: None } => (
            "breakpoint",
            Some("Paused on debugger statement".to_owned()),
            None,
        ),
        StopReason::ProgramBreakpoint {
            address: Some(address),
        } => (
            "exception",
            Some(format!(
                "the program executed a breakpoint instruction at {address}"
            )),
            Some("program breakpoint".to_owned()),
        ),
        StopReason::Exception(info)
        | StopReason::CoreDump {
            exception: Some(info),
        } => (
            "exception",
            Some(info.description.to_string()),
            Some(signal_text(info.code)),
        ),
        StopReason::CoreDump { exception: None } => (
            "exception",
            Some("the core dump records no signal".to_owned()),
            Some("core dump".to_owned()),
        ),
        StopReason::ThreadExited { thread_id, .. } => (
            "step",
            Some(format!("thread {thread_id} exited during the step")),
            None,
        ),
        StopReason::Exec { followed: true } => (
            "entry",
            Some("the process executed a program".to_owned()),
            None,
        ),
        StopReason::Exec { followed: false } => (
            "exception",
            Some("the process executed a program microscope cannot load".to_owned()),
            Some("exec".to_owned()),
        ),
        StopReason::Unclassifiable { description } => (
            "exception",
            Some(format!(
                "stopped for an unclassifiable reason: {description}"
            )),
            Some("unclassifiable stop".to_owned()),
        ),
        StopReason::WatchpointArmFailed { description, .. } => (
            "exception",
            Some(format!("watchpoints could not be armed: {description}")),
            Some("watchpoint failure".to_owned()),
        ),
        StopReason::Syscall(stop) => (
            "exception",
            Some(crate::present::syscalls::caught(stop)),
            Some(
                if stop.returned.is_some() {
                    "system call returned"
                } else {
                    "system call"
                }
                .to_owned(),
            ),
        ),
        StopReason::Breakpoint { .. }
        | StopReason::Watchpoint { .. }
        | StopReason::WatchpointInvalidated { .. }
        | StopReason::Exited(_) => ("stopped", Some(DESCRIBED_ELSEWHERE.to_owned()), None),
    }
}

fn describe_step_stop(reason: &StopReason) -> (&'static str, Option<String>, Option<String>) {
    match reason {
        StopReason::StepIncomplete { description, .. } => (
            "step",
            Some(format!(
                "the step stopped before it completed: {description}"
            )),
            Some("step incomplete".to_owned()),
        ),
        StopReason::TaskEnded { task, ending, .. } => {
            let ending = match ending {
                microscope_engine::TaskEnding::Finished => "finished",
                microscope_engine::TaskEnding::Cancelled => "was cancelled",
            };

            (
                "step",
                Some(format!("the step's task {task} {ending}")),
                Some(format!("task {task} {ending}")),
            )
        }
        StopReason::FutureDropped { .. } => (
            "step",
            Some("the future the step waited for was dropped".to_owned()),
            Some("future dropped".to_owned()),
        ),
        _ => ("step", None, None),
    }
}

pub(super) const fn language_exception_text(
    kind: microscope_engine::LanguageExceptionKind,
) -> &'static str {
    match kind {
        microscope_engine::LanguageExceptionKind::Raised => "exception raised",
        microscope_engine::LanguageExceptionKind::Unhandled => "unhandled exception",
        microscope_engine::LanguageExceptionKind::Fatal => "fatal error",
    }
}

pub(super) fn signal_text(code: u64) -> String {
    microscope_engine::signal_name(code).unwrap_or_else(|| format!("signal {code}"))
}

impl breakpoints::Debugger for Session {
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
            Err(error) => Err(self::error(error)),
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

        let options = match breakpoint_options(want) {
            Ok(options) => options,
            Err(error) => return failed(error.to_string()),
        };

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
            (_, Key::Function(name)) => match crate::cli::commands::parse_breakpoint_location(name)
            {
                Ok(Some(spec)) => spec,
                Ok(None) => {
                    return failed(format!(
                        "'{name}' is not a function, 0xaddress, file:line, or file:function"
                    ));
                }
                Err(error) => return failed(format!("{error:#}")),
            },
            (_, Key::Instruction(address)) => {
                BreakpointSpec::Address(VirtualAddress::new(*address))
            }
            _ => return failed("this breakpoint cannot be placed".to_owned()),
        };

        let added = handle.add_breakpoint_with(spec, options).await;
        match added {
            Ok(breakpoint) => self.state_of(&breakpoint).await,
            Err(error) => failed(error.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(seq: u64, command: &str, arguments: Value) -> Inbound {
        Inbound::Request {
            seq: seq.into(),
            command: command.to_owned(),
            arguments,
        }
    }

    #[tokio::test]
    async fn a_reverse_request_after_the_connection_closed_fails_at_once() {
        let (outgoing, _messages) = mpsc::channel(8);
        let client = Client::new(outgoing);
        client.responses().lock().expect("responses").close();
        let request = client.request("runInTerminal", json!({}));
        let result = tokio::time::timeout(std::time::Duration::from_secs(1), request)
            .await
            .expect("the request fails without waiting for an answer");
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn a_resolved_runtime_location_is_pending_until_arming_recovers() {
        let (outgoing, _messages) = mpsc::channel(8);
        let mut session = Session::new(Client::new(outgoing), Cancelled::default());
        let location =
            microscope_engine::BreakpointLocation::Managed(microscope_engine::ManagedLocation {
                runtime: microscope_engine::RuntimeId::new(1),
                place: microscope_engine::ManagedPlace::Line {
                    path: "app.scripted".into(),
                    line: 3,
                },
            });
        let mut breakpoint = microscope_engine::Breakpoint {
            id: microscope_engine::BreakpointId::new(1),
            spec: microscope_engine::BreakpointSpec::Function("managed".into()),
            locations: Arc::from([microscope_engine::ResolvedBreakpointLocation {
                location: location.clone(),
                code_instances: Arc::from([]),
                library: None,
            }]),
            pending_locations: Arc::from([microscope_engine::PendingBreakpointLocation {
                location,
                reason: "waiting for a runtime acknowledgement".into(),
            }]),
            hit_condition: None,
            condition: None,
            log_message: None,
            hit_count: 0,
            enabled: true,
            temporary: false,
        };
        assert!(matches!(session.state_of(&breakpoint).await,
            State::Pending { message, .. } if message.contains("runtime acknowledgement")));
        breakpoint.enabled = false;
        assert!(matches!(
            session.state_of(&breakpoint).await,
            State::Disabled { .. }
        ));
        breakpoint.enabled = true;
        let mut locations = breakpoint.locations.to_vec();
        locations.push(microscope_engine::ResolvedBreakpointLocation {
            location: microscope_engine::BreakpointLocation::Virtual(VirtualAddress::new(0x1234)),
            code_instances: Arc::from([]),
            library: None,
        });
        breakpoint.locations = locations.into();
        assert!(matches!(
            session.state_of(&breakpoint).await,
            State::Resolved { message: Some(message), .. } if message.contains("some locations pending") && message.contains("runtime acknowledgement")
        ));
        breakpoint.pending_locations = Arc::from([]);
        assert!(matches!(
            session.state_of(&breakpoint).await,
            State::Resolved { .. }
        ));
    }

    #[tokio::test]
    async fn a_console_for_expressions_only_never_reaches_the_cli() {
        let (outgoing, _messages) = mpsc::channel(8);
        let mut local = Session::new(Client::new(outgoing.clone()), Cancelled::default());
        let mut remote = Session::new(Client::new(outgoing), Cancelled::default())
            .with_console(super::super::Console::ExpressionsOnly);
        for line in [
            "save breakpoints /tmp/x",
            "views load /etc/shadow",
            "list main",
            "profile save /tmp/p",
        ] {
            let arguments = json!({"expression": line, "context": "repl"});
            // Locally the line goes to the CLI, which has no program to run it against.
            let refused = local.evaluate(arguments.clone()).await.expect_err(line);
            assert!(refused.format.contains("no program is loaded"), "{line}");

            let refused = remote.evaluate(arguments).await.expect_err(line);
            assert!(refused.format.contains("expressions only"), "{line}");
        }
    }

    #[test]
    fn resuming_cancels_queued_inspections_but_not_console_commands() {
        let (outgoing, _messages) = mpsc::channel(8);
        let mut session = Session::new(Client::new(outgoing), Cancelled::default());
        session.queue.extend([
            request(2, "stackTrace", json!({"threadId": 1})),
            request(
                3,
                "evaluate",
                json!({"expression": "break f", "context": "repl"}),
            ),
            request(
                4,
                "evaluate",
                json!({"expression": "x", "context": "hover"}),
            ),
            request(5, "setBreakpoints", json!({})),
            request(6, "variables", json!({"variablesReference": 7})),
        ]);
        session.cancel_inspections();
        let kinds = session
            .queue
            .iter()
            .map(|message| match message {
                Inbound::Request { seq, .. } => format!("keep {seq}"),
                Inbound::Cancelled { seq, command } => format!("cancel {seq} {command}"),
                Inbound::Malformed { .. } => "malformed".to_owned(),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            kinds,
            [
                "cancel 2 stackTrace",
                "keep 3",
                "cancel 4 evaluate",
                "keep 5",
                "cancel 6 variables",
            ]
        );

        session
            .cancelled
            .lock()
            .expect("lock")
            .insert("9".to_owned());
        assert!(!session.take_cancellation(&json!("9")));
        assert!(session.take_cancellation(&json!(9)));
        assert!(!session.take_cancellation(&json!(9)));
    }
}
