use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use microscope_engine::{
    Debugger, DebuggerEvent, DebuggerHandle, Error, ExitStatus, GroupEvent, GroupHandle,
    MemberNumber, ModuleId, ModuleImage, ProcessGroup, SignalPolicy, StopReason,
};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, oneshot};

use super::super::breakpoints::Want;
use super::super::config::{self, Start};
use super::super::output;
use super::super::protocol::{Binary, ErrorBody, Outgoing};
use super::super::run::Run;
use crate::cli::CommandSession;

pub(super) const OUTPUT_DRAIN: std::time::Duration = std::time::Duration::from_secs(1);

#[derive(Clone)]
pub struct Client {
    pub(super) outgoing: mpsc::Sender<Outgoing>,
    pub(super) responses: Arc<Mutex<Responses>>,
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

    pub async fn request(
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

    pub(super) async fn respond(
        &self,
        request: &Header,
        result: Result<Value, ErrorBody>,
    ) -> Result<(), Closed> {
        self.answer(request, result.map(Answer::from)).await
    }

    pub(super) async fn answer(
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

    pub async fn important(&self, text: impl Into<String>) -> Result<(), Closed> {
        let mut text = text.into();
        text.push('\n');
        self.event("output", json!({"category": "important", "output": text}))
            .await
    }

    pub(super) async fn thread(&self, reason: &str, id: i64) -> Result<(), Closed> {
        self.event("thread", json!({"reason": reason, "threadId": id}))
            .await
    }

    pub async fn console(&self, text: impl Into<String>) -> Result<(), Closed> {
        let mut text = text.into();
        text.push('\n');
        self.event("output", json!({"category": "console", "output": text}))
            .await
    }
}

pub type Cancelled = Arc<Mutex<HashSet<String>>>;

/// A successful response: its JSON body and any bulk bytes beside it.
pub struct Answer {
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
pub(super) struct Header {
    pub(super) seq: Value,
    pub(super) command: String,
}

#[derive(Debug, Clone, Copy)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each is an independent capability the client reports"
)]
pub struct ClientSupport {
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
    pub(super) const UNDECLARED: Self = Self {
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
pub(super) enum Owner {
    Single(Debugger),

    Group {
        group: ProcessGroup,
        routes: Option<super::super::group::Routes>,
    },

    Member(GroupHandle, MemberNumber),

    Ended,
}

impl Owner {
    pub(super) const fn member(&self) -> Option<MemberNumber> {
        match self {
            Self::Group { .. } => Some(1),
            Self::Member(_, number) => Some(*number),
            Self::Single(_) | Self::Ended => None,
        }
    }

    pub(super) fn group(&self) -> Option<&GroupHandle> {
        match self {
            Self::Group { group, .. } => Some(group),
            Self::Member(group, _) => Some(group),
            Self::Single(_) | Self::Ended => None,
        }
    }

    pub(super) async fn end(&mut self) -> microscope_engine::Result<()> {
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

pub(super) type Unshown = (MemberNumber, String);

pub(super) struct Target {
    pub(super) owner: Owner,
    pub(super) handle: DebuggerHandle,

    pub(super) events: Option<broadcast::Receiver<DebuggerEvent>>,
    pub(super) group_events: Option<broadcast::Receiver<GroupEvent>>,

    pub(super) run: Run,

    pub(super) resynced: u64,
    pub(super) start: Start,
    pub(super) stop_on_entry: bool,
    pub(super) source_paths: microscope_engine::SourcePathMap,
    pub(super) signals: Vec<(String, Vec<String>)>,

    pub(super) default_policies: HashMap<u64, SignalPolicy>,
    pub(super) applied_policies: HashMap<u64, SignalPolicy>,
    pub(super) applied_exceptions: microscope_engine::ExceptionStops,

    pub(super) applied_syscalls: Option<(
        Arc<[microscope_engine::syscalls::SyscallId]>,
        microscope_engine::CatchpointId,
    )>,
    pub(super) console: CommandSession,
    pub(super) syntax: microscope_engine::AssemblySyntax,
    pub(super) images: HashMap<ModuleId, Arc<ModuleImage>>,

    pub(super) recorded_paths: Option<HashMap<PathBuf, PathBuf>>,
    pub(super) pumps: Vec<output::Forwarder>,

    pub(super) inherited: serde_json::Map<String, Value>,
    pub(super) threads: config::ThreadListing,
}

/// Tracks the DAP startup barrier. `initialized` is emitted right after
/// `initialize` so clients can configure breakpoints, while the `launch` or
/// `attach` reply is held in `Adopted` until both `adopt` and
/// `configurationDone` arrive in either order.
pub(super) enum Phase {
    New,

    Initialized { configured: bool },

    Adopted { target: Target, reply: Header },

    Started { target: Target, configured: bool },

    Ended,
}

impl Phase {
    pub(super) const fn target(&self) -> Option<&Target> {
        match self {
            Self::Adopted { target, .. } | Self::Started { target, .. } => Some(target),
            Self::New | Self::Initialized { .. } | Self::Ended => None,
        }
    }

    pub(super) const fn target_mut(&mut self) -> Option<&mut Target> {
        match self {
            Self::Adopted { target, .. } | Self::Started { target, .. } => Some(target),
            Self::New | Self::Initialized { .. } | Self::Ended => None,
        }
    }

    pub(super) fn into_target(self) -> Option<Target> {
        match self {
            Self::Adopted { target, .. } | Self::Started { target, .. } => Some(target),
            Self::New | Self::Initialized { .. } | Self::Ended => None,
        }
    }
}

pub(super) fn capabilities() -> Value {
    let platform = microscope_engine::target::capability::PlatformCapabilities::host();
    let supports_watchpoints = platform.hardware_layout.watchpoint_slots > 0;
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
        "exceptionBreakpointFilters": super::super::signals::filters(),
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
        "supportsDataBreakpoints": supports_watchpoints,
        "supportsDataBreakpointBytes": supports_watchpoints,
        "breakpointModes": super::super::watch::modes(),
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

pub(super) enum Input {
    Message(Inbound),
    Event(Result<DebuggerEvent, broadcast::error::RecvError>),

    Group(Result<GroupEvent, broadcast::error::RecvError>),

    Unshown((MemberNumber, String)),
}

pub(super) async fn next_group_event(
    events: &mut Option<broadcast::Receiver<GroupEvent>>,
) -> Result<GroupEvent, broadcast::error::RecvError> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

pub(super) async fn next_event(
    events: &mut Option<broadcast::Receiver<DebuggerEvent>>,
) -> Result<DebuggerEvent, broadcast::error::RecvError> {
    match events {
        Some(events) => events.recv().await,
        None => std::future::pending().await,
    }
}

pub(super) async fn step_settings(
    handle: &DebuggerHandle,
    step_into_runtime: bool,
    step_skips: microscope_engine::StepSkips,
) -> Result<HashMap<u64, SignalPolicy>, ErrorBody> {
    let mut default_policies = HashMap::new();
    let target_os = handle.target_os();

    for code in microscope_engine::signal_codes_for(target_os) {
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

pub(super) fn breakpoint_options(
    want: &Want,
    runtime_syntax: bool,
) -> microscope_engine::Result<microscope_engine::BreakpointOptions> {
    Ok(microscope_engine::BreakpointOptions {
        hit_condition: want.hit_condition.as_deref().map(str::parse).transpose()?,
        condition: want
            .condition
            .as_deref()
            .map(if runtime_syntax {
                microscope_engine::Condition::parse_runtime
            } else {
                microscope_engine::Condition::parse
            })
            .transpose()?,
        log_message: want
            .log_message
            .as_deref()
            .map(if runtime_syntax {
                microscope_engine::LogMessage::parse_runtime
            } else {
                microscope_engine::LogMessage::parse
            })
            .transpose()?,

        pending: true,
        ..microscope_engine::BreakpointOptions::default()
    })
}

pub fn parse<T: serde::de::DeserializeOwned>(arguments: Value, what: &str) -> Result<T, ErrorBody> {
    config::parse(arguments, what).map_err(ErrorBody::new)
}

pub fn error(error: Error) -> ErrorBody {
    match error {
        Error::NotStopped => ErrorBody::not_stopped(),
        error => ErrorBody::new(error.to_string()),
    }
}

pub(super) fn exit_code(status: &ExitStatus) -> i64 {
    match status {
        ExitStatus::Code(code) | ExitStatus::CodeWithRaw { code, .. } => *code,
        ExitStatus::Terminated(info) => 128 + i64::try_from(info.code).unwrap_or(0),
    }
}

const DESCRIBED_ELSEWHERE: &str = "internal: the session describes this stop itself";

pub fn stop_kind(reason: &StopReason) -> &'static str {
    describe_stop_for(microscope_engine::backend::HOST_OS, reason).0
}

pub(super) fn describe_stop_for(
    os: microscope_engine::TargetOs,
    reason: &StopReason,
) -> (&'static str, Option<String>, Option<String>) {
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
            Some(signal_text_for(os, info.code)),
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

pub(super) fn describe_step_stop(
    reason: &StopReason,
) -> (&'static str, Option<String>, Option<String>) {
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

pub const fn language_exception_text(
    kind: microscope_engine::LanguageExceptionKind,
) -> &'static str {
    match kind {
        microscope_engine::LanguageExceptionKind::Raised => "exception raised",
        microscope_engine::LanguageExceptionKind::Unhandled => "unhandled exception",
        microscope_engine::LanguageExceptionKind::Fatal => "fatal error",
    }
}

pub fn signal_text_for(os: microscope_engine::TargetOs, code: u64) -> String {
    microscope_engine::signal_name_for(os, code).unwrap_or_else(|| format!("signal {code}"))
}
