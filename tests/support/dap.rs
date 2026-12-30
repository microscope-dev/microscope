use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead as _, BufReader, Read as _, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use microscope_cli::dap::serve_io;
use microscope_cli::dap::transport::{read_frame, write_frame};
use serde_json::{Value, json};
use tokio::io::{BufReader as TokioBufReader, DuplexStream, WriteHalf};
use tokio::sync::mpsc as tokio_mpsc;
use tokio::task::JoinHandle;

use crate::support::flight_recordings;

const REQUEST_TIMEOUT: Duration = Duration::from_mins(1);
const EVENT_TIMEOUT: Duration = Duration::from_mins(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Mark(usize);

impl Mark {
    pub const START: Self = Self(0);
}

#[derive(Debug, Clone, Copy)]
pub struct Sent {
    pub seq: u64,

    pub mark: Mark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    VsCode,
    Neovim,
    Helix,
    DeferredLaunch,
}

impl Profile {
    pub const ALL: [Self; 4] = [
        Self::VsCode,
        Self::Neovim,
        Self::Helix,
        Self::DeferredLaunch,
    ];

    fn initialize_arguments(self) -> Value {
        let id = match self {
            Self::VsCode => "vscode",
            Self::Neovim => "neovim",
            Self::Helix => "hx",
            Self::DeferredLaunch => "dape",
        };

        json!({
            "clientID": id,
            "clientName": id,
            "adapterID": "microscope",
            "pathFormat": "path",
            "linesStartAt1": true,
            "columnsStartAt1": true,
            "supportsVariableType": true,
            "supportsVariablePaging": self == Self::VsCode,
            "supportsRunInTerminalRequest": self != Self::Helix,
            "supportsStartDebuggingRequest": matches!(self, Self::VsCode | Self::Neovim),
            "supportsMemoryReferences": self == Self::VsCode,
            "supportsProgressReporting": self == Self::VsCode,
            "supportsInvalidatedEvent": self == Self::VsCode,
            "supportsMemoryEvent": self == Self::VsCode,
            "supportsANSIStyling": false,
            "locale": "en",
        })
    }
}

#[derive(Debug, Clone, Default)]
pub struct Configuration {
    pub sources: Vec<(PathBuf, Vec<u64>)>,
    pub functions: Vec<String>,

    pub exceptions: Option<Value>,
}

#[derive(Debug)]
pub struct Started {
    pub capabilities: Value,

    pub source_breakpoints: Vec<Vec<Value>>,
    pub function_breakpoints: Vec<Value>,

    pub mark: Mark,
}

#[derive(Debug, Clone)]
pub struct Stopped {
    pub thread: i64,
    pub reason: String,
    pub body: Value,
}

struct Received {
    message: Value,
    consumed: bool,
}

pub struct Dap {
    name: String,
    child: Option<Child>,
    stdin: Option<Box<dyn std::io::Write + Send>>,
    inbox: Receiver<Result<Value, String>>,
    transcript: Arc<Mutex<Vec<String>>>,
    started: Instant,
    seq: u64,
    received: Vec<Received>,
    outstanding: BTreeMap<u64, String>,
    checks: Checks,
    process: Option<(u32, bool)>,
    finished: bool,
    reported: std::cell::Cell<bool>,
    terminals: Vec<Child>,
    terminal_output: (mpsc::Sender<String>, Receiver<String>),
    refused_terminal: Option<String>,
    reference: bool,
    held_terminals: Option<Vec<Value>>,
    recording: Option<PathBuf>,
    children: Children,
}

struct MemberStream(std::os::unix::net::UnixStream);

impl std::io::Write for MemberStream {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Drop for MemberStream {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Write);
    }
}

enum Children {
    Unexpected,
    Refused(String),
    Unattachable(Vec<String>),
    Followed {
        configuration: Configuration,
        started: Vec<Dap>,
        relayed: bool,
    },
}

#[derive(Default)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each tracks one protocol state"
)]
struct Checks {
    next_seq: u64,
    initialized_response: bool,
    initialized_event: bool,
    stopped: bool,
    threads: BTreeSet<i64>,

    modules: BTreeSet<String>,

    relaxed: bool,
}

impl Dap {
    pub fn start(name: impl Into<String>) -> Self {
        Self::start_in(name, &[])
    }

    pub fn start_in(name: impl Into<String>, environment: &[(&str, &str)]) -> Self {
        let mut command = Command::new(crate::support::microscope_bin());
        command.arg("dap").envs(environment.iter().copied());
        let recording = flight_recordings::watch_adapter(&mut command);
        let mut dap = Self::spawn(name, &mut command);
        dap.recording = recording;
        dap
    }

    pub fn reference(name: impl Into<String>, command: &mut Command) -> Self {
        let mut dap = Self::spawn(name, command);
        dap.reference = true;
        dap
    }

    fn spawn(name: impl Into<String>, command: &mut Command) -> Self {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|error| panic!("start {command:?}: {error}"));

        let stdout = child.stdout.take().expect("adapter stdout");
        let stderr = child.stderr.take().expect("adapter stderr");
        let stdin = child.stdin.take().expect("adapter stdin");

        let dap = Self::over(name, Box::new(stdin), stdout, Some(child));
        let errors = Arc::clone(&dap.transcript);
        let started = dap.started;

        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                errors.lock().expect("transcript").push(format!(
                    "[{:8.3}] !! adapter stderr: {line}",
                    started.elapsed().as_secs_f64()
                ));
            }
        });

        dap
    }

    pub fn connect_member(name: impl Into<String>, socket: &std::path::Path) -> Self {
        let stream = std::os::unix::net::UnixStream::connect(socket)
            .unwrap_or_else(|error| panic!("connect to {}: {error}", socket.display()));
        let output = stream.try_clone().expect("clone the socket");
        Self::over(name, Box::new(MemberStream(stream)), output, None)
    }

    pub fn connect(name: impl Into<String>, address: SocketAddr) -> Self {
        let stream = TcpStream::connect(address).expect("connect to the adapter");
        let output = stream.try_clone().expect("clone the socket");
        Self::over(name, Box::new(stream), output, None)
    }

    fn over(
        name: impl Into<String>,
        input: Box<dyn std::io::Write + Send>,
        output: impl std::io::Read + Send + 'static,
        child: Option<Child>,
    ) -> Self {
        let transcript = Arc::new(Mutex::new(Vec::new()));
        let started = Instant::now();
        let (send, inbox) = mpsc::channel();

        std::thread::spawn(move || read_frames(output, &send));

        Self {
            name: name.into(),
            stdin: Some(input),
            child,
            inbox,
            transcript,
            started,
            seq: 0,
            received: Vec::new(),
            outstanding: BTreeMap::new(),
            checks: Checks {
                next_seq: 1,
                ..Checks::default()
            },
            process: None,
            finished: false,
            reported: std::cell::Cell::new(false),
            terminals: Vec::new(),
            terminal_output: mpsc::channel(),
            refused_terminal: None,
            reference: false,
            held_terminals: None,
            recording: None,
            children: Children::Unexpected,
        }
    }

    pub fn follow_children(&mut self, configuration: Configuration) {
        self.children = Children::Followed {
            configuration,
            started: Vec::new(),
            relayed: false,
        };
    }

    pub fn follow_children_relayed(&mut self, configuration: Configuration) {
        self.children = Children::Followed {
            configuration,
            started: Vec::new(),
            relayed: true,
        };
    }

    pub fn refuse_children(&mut self, message: &str) {
        self.children = Children::Refused(message.to_owned());
    }

    pub fn fail_children(&mut self) {
        self.children = Children::Unattachable(Vec::new());
    }

    pub fn child_failure(&mut self) -> String {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        loop {
            if let Children::Unattachable(failures) = &mut self.children
                && !failures.is_empty()
            {
                return failures.remove(0);
            }
            self.receive(deadline, "a startDebugging request");
        }
    }

    pub fn child(&mut self) -> (Self, Mark) {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        loop {
            if let Children::Followed { started, .. } = &mut self.children
                && !started.is_empty()
            {
                return (started.remove(0), Mark::START);
            }
            self.receive(deadline, "a startDebugging request");
        }
    }

    fn start_debugging(&mut self, request: &Value) {
        let arguments = &request["arguments"];
        let result = match &mut self.children {
            Children::Unexpected => None,
            Children::Refused(message) => Some(Err(message.clone())),
            Children::Unattachable(failures) => {
                let name = arguments["configuration"]["name"]
                    .as_str()
                    .expect("child name");
                let mut child = Self::start(format!("{} › {name}", self.name));
                let start = arguments["configuration"].clone();
                child.initialize(Profile::VsCode);
                let attach = child.send("attach", start);
                let failure = child.failure(attach);
                child.finish();
                failures.push(failure.clone());
                Some(Err(failure))
            }

            Children::Followed {
                configuration,
                started,
                relayed,
            } => {
                let request = arguments["request"].as_str().expect("request");
                let child_configuration = &arguments["configuration"];
                let name = child_configuration["name"].as_str().expect("child name");
                let socket = child_configuration["__microscopeMember"]["socket"]
                    .as_str()
                    .expect("a member's session names the socket that serves it");
                let name = format!("{} › {name}", self.name);
                let mut child = if *relayed {
                    Self::spawn(
                        name,
                        Command::new(crate::support::microscope_bin()).args([
                            "dap",
                            "--connect",
                            socket,
                        ]),
                    )
                } else {
                    Self::connect_member(name, socket.as_ref())
                };
                let mut start = child_configuration.clone();
                start["type"] = "microscope".into();
                start["request"] = request.into();
                child.begin(Profile::VsCode, (request, start), configuration);
                started.push(child);
                Some(Ok(()))
            }
        };

        let Some(result) = result else {
            self.fail("an unexpected startDebugging request");
        };

        self.seq += 1;
        let mut response = json!({
            "seq": self.seq,
            "type": "response",
            "request_seq": request["seq"],
            "command": "startDebugging",
            "success": result.is_ok(),
        });

        if let Err(message) = result {
            response["message"] = message.into();
        }

        self.write(&response.to_string());
    }

    pub fn refuse_terminals(&mut self, message: &str) {
        self.refused_terminal = Some(message.to_owned());
    }

    pub fn hold_terminals(&mut self) {
        self.held_terminals = Some(Vec::new());
    }

    pub fn release_terminals(&mut self) {
        self.held_terminal();

        for request in self.held_terminals.take().unwrap_or_default() {
            self.run_in_terminal(&request);
        }
    }

    pub fn held_terminal(&mut self) {
        let deadline = Instant::now() + EVENT_TIMEOUT;

        while self.held_terminals.as_ref().is_some_and(Vec::is_empty) {
            self.receive(deadline, "a runInTerminal request");
        }
    }

    pub fn terminal_line(&self) -> String {
        self.terminal_output
            .1
            .recv_timeout(EVENT_TIMEOUT)
            .unwrap_or_else(|_| self.fail("no output arrived from the terminal"))
    }

    fn run_in_terminal(&mut self, request: &Value) {
        let arguments = &request["arguments"];

        let result = self
            .refused_terminal
            .clone()
            .map_or_else(|| Ok(self.spawn_terminal(arguments)), Err);

        self.seq += 1;
        let mut response = json!({
            "seq": self.seq,
            "type": "response",
            "request_seq": request["seq"],
            "command": "runInTerminal",
            "success": result.is_ok(),
        });

        match result {
            Ok(body) => response["body"] = body,
            Err(message) => response["message"] = message.into(),
        }

        self.write(&response.to_string());
    }

    fn spawn_terminal(&mut self, arguments: &Value) -> Value {
        let args = arguments["args"]
            .as_array()
            .expect("args")
            .iter()
            .map(|argument| argument.as_str().expect("string argument"))
            .collect::<Vec<_>>();

        let mut command = Command::new(args[0]);
        command
            .args(&args[1..])
            .current_dir(arguments["cwd"].as_str().expect("cwd"))
            .stdin(Stdio::null());

        let (output, input) = std::io::pipe().expect("create the terminal's pipe");

        command
            .stdout(input.try_clone().expect("share the terminal's pipe"))
            .stderr(input);

        for (name, value) in arguments["env"].as_object().into_iter().flatten() {
            match value.as_str() {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            };
        }

        let child = command.spawn().expect("run the terminal's command");

        drop(command);

        let lines = self.terminal_output.0.clone();

        std::thread::spawn(move || {
            for line in BufReader::new(output).lines().map_while(Result::ok) {
                let _ = lines.send(line);
            }
        });

        let process = child.id();
        self.terminals.push(child);

        json!({"processId": process})
    }

    fn reap_terminals(&mut self) {
        for mut child in self.terminals.drain(..) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub const fn relax_ordering_checks(&mut self) {
        self.checks.relaxed = true;
    }

    pub fn send_raw(&mut self, seq: u64, command: &str, text: &str) -> Sent {
        let mark = self.mark();
        self.outstanding.insert(seq, command.to_owned());
        self.write(text);
        Sent { seq, mark }
    }

    fn record(&self, direction: &str, text: &str) {
        let mut text = text.to_owned();
        if text.len() > 2000 {
            let mut end = 2000;
            while !text.is_char_boundary(end) {
                end -= 1;
            }

            text.truncate(end);
            text.push('…');
        }

        self.transcript.lock().expect("transcript").push(format!(
            "[{:8.3}] {direction} {text}",
            self.started.elapsed().as_secs_f64()
        ));
    }

    pub fn mark(&mut self) -> Mark {
        self.drain();
        Mark(self.received.len())
    }

    pub fn send(&mut self, command: &str, arguments: Value) -> Sent {
        let mark = self.mark();

        self.seq += 1;

        let mut message = json!({"seq": self.seq, "type": "request", "command": command});

        if !arguments.is_null() {
            message["arguments"] = arguments;
        }

        self.outstanding.insert(self.seq, command.to_owned());
        self.write(&message.to_string());

        Sent {
            seq: self.seq,
            mark,
        }
    }

    pub fn write(&mut self, text: &str) {
        self.record("->", text);
        self.write_bytes(format!("Content-Length: {}\r\n\r\n{text}", text.len()).as_bytes());
    }

    pub fn write_bytes(&mut self, bytes: &[u8]) {
        let stdin = self.stdin.as_mut().expect("adapter stdin is open");
        stdin.write_all(bytes).expect("write to adapter");
        stdin.flush().expect("flush adapter stdin");
    }

    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    pub fn response(&mut self, sent: Sent) -> Value {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        loop {
            if let Some(msg) = take_response(&mut self.received, sent.seq) {
                return msg;
            }
            self.receive(deadline, &format!("the response to request {}", sent.seq));
        }
    }

    pub fn request(&mut self, command: &str, arguments: Value) -> Value {
        let sent = self.send(command, arguments);
        self.success(sent)
    }

    pub fn success(&mut self, sent: Sent) -> Value {
        let response = self.response(sent);
        if response["success"] != true {
            self.fail(&format!("request {} failed: {response}", sent.seq));
        }
        response["body"].clone()
    }

    pub fn request_error(&mut self, command: &str, arguments: Value) -> String {
        let sent = self.send(command, arguments);
        self.failure(sent)
    }

    pub fn failure(&mut self, sent: Sent) -> String {
        let response = self.response(sent);
        if response["success"] != false {
            self.fail(&format!(
                "request {} unexpectedly succeeded: {response}",
                sent.seq
            ));
        }
        format_error(&response)
    }

    pub fn event(&mut self, mark: Mark, event: &str, predicate: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        let mut searched = mark.0;
        loop {
            if let Some(body) = take_event(&mut self.received, &mut searched, event, &predicate) {
                return body;
            }
            self.receive(deadline, &format!("a {event} event"));
        }
    }

    pub fn events(&mut self, mark: Mark, event: &str) -> Vec<Value> {
        self.drain();
        take_events(&mut self.received, mark, event)
    }

    pub fn next_event(&mut self, mark: Mark, kinds: &[&str]) -> (String, Value) {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        let mut searched = mark.0;
        loop {
            if let Some(found) = take_next_event(&mut self.received, &mut searched, kinds) {
                return found;
            }
            self.receive(deadline, &format!("one of the events {kinds:?}"));
        }
    }

    pub fn stopped(&mut self, mark: Mark) -> Stopped {
        stopped_from(self.event(mark, "stopped", |_| true))
    }

    pub fn messages_since(&mut self, mark: Mark) -> Vec<Value> {
        self.drain();
        collect_messages(&self.received, mark)
    }

    pub fn output_containing(&mut self, mark: Mark, category: &str, expected: &str) -> String {
        let deadline = Instant::now() + EVENT_TIMEOUT;
        loop {
            let text = self.output_text(mark, category);
            if text.contains(expected) {
                return text;
            }
            self.receive(
                deadline,
                &format!("{category} output containing {expected:?}"),
            );
        }
    }

    pub fn output_text(&mut self, mark: Mark, category: &str) -> String {
        self.drain();
        collect_output(&self.received, mark, category)
    }

    fn drain(&mut self) {
        while let Ok(message) = self.inbox.try_recv() {
            self.accept(message);
        }
    }

    fn receive(&mut self, deadline: Instant, waiting_for: &str) {
        let remaining = deadline.saturating_duration_since(Instant::now());

        match self.inbox.recv_timeout(remaining) {
            Ok(message) => self.accept(message),
            Err(RecvTimeoutError::Timeout) => {
                self.fail(&format!("timed out waiting for {waiting_for}"))
            }
            Err(RecvTimeoutError::Disconnected) => {
                self.fail(&format!(
                    "the adapter closed its output while waiting for {waiting_for}"
                ));
            }
        }
    }

    fn accept(&mut self, message: Result<Value, String>) {
        let message = match message {
            Ok(message) => message,
            Err(violation) => self.fail(&format!("the adapter broke framing: {violation}")),
        };

        self.record("<-", &message.to_string());

        if self.reference {
            self.received.push(Received {
                message,
                consumed: false,
            });
            return;
        }

        if let Err(problem) = self.check(&message) {
            self.fail(&format!(
                "protocol violation: {problem}\nmessage: {message}"
            ));
        }

        if message["type"] == "request" && message["command"] == "startDebugging" {
            self.start_debugging(&message);
        } else if message["type"] == "request" {
            match &mut self.held_terminals {
                Some(held) => held.push(message.clone()),
                None => self.run_in_terminal(&message),
            }
        }

        update_process(&mut self.process, &message);
        self.received.push(Received {
            message,
            consumed: false,
        });
    }

    fn check(&mut self, message: &Value) -> Result<(), String> {
        validate_schema(message)?;
        check_ids(message)?;

        let checks = &mut self.checks;
        if message["seq"] != checks.next_seq {
            return Err(format!("expected seq {}", checks.next_seq));
        }

        checks.next_seq += 1;
        if message["type"] != "request" && !message["body"].is_object() {
            return Err("every response and event needs a body object".to_owned());
        }

        match message["type"].as_str() {
            Some("request")
                if matches!(
                    message["command"].as_str(),
                    Some("runInTerminal" | "startDebugging")
                ) => {}
            Some("response") => {
                let request_seq = message["request_seq"]
                    .as_u64()
                    .ok_or("request_seq is not a number")?;

                let command = self
                    .outstanding
                    .remove(&request_seq)
                    .ok_or_else(|| format!("no outstanding request {request_seq}"))?;

                if message["command"] != command.as_str() {
                    return Err(format!("the response to {command} names another command"));
                }

                if command == "initialize" && message["success"] == true {
                    checks.initialized_response = true;
                }

                if message["success"] == true
                    && matches!(command.as_str(), "continue" | "next" | "stepIn" | "stepOut")
                {
                    checks.stopped = false;
                }
            }
            Some("event") => {
                if !checks.initialized_response {
                    return Err("an event preceded the initialize response".to_owned());
                }

                self.check_event(message)?;
            }
            other => return Err(format!("unexpected message type {other:?}")),
        }

        Ok(())
    }

    fn check_event(&mut self, message: &Value) -> Result<(), String> {
        let checks = &mut self.checks;
        let body = &message["body"];
        match message["event"].as_str() {
            Some("initialized") => {
                if checks.initialized_event {
                    return Err("a second initialized event".to_owned());
                }

                checks.initialized_event = true;
            }
            Some("stopped") => {
                if !checks.relaxed {
                    if checks.stopped && body["reason"] != "goto" {
                        return Err("a second stopped event without a resume between".to_owned());
                    }

                    if let Some(command) = self.outstanding.values().find(|command| {
                        matches!(
                            command.as_str(),
                            "continue" | "next" | "stepIn" | "stepOut" | "goto"
                        )
                    }) {
                        return Err(format!("a stop preceded the response to {command}"));
                    }
                }

                checks.stopped = true;
                let thread = body["threadId"]
                    .as_i64()
                    .ok_or("stopped without threadId")?;

                if !checks.threads.contains(&thread) {
                    return Err(format!(
                        "stopped names thread {thread} before its thread event"
                    ));
                }

                if body["allThreadsStopped"] != true {
                    return Err("an all-stop debugger stops every thread".to_owned());
                }
            }
            Some("continued") => checks.stopped = false,
            Some("thread") => {
                let thread = body["threadId"].as_i64().ok_or("thread without threadId")?;

                match body["reason"].as_str() {
                    Some("started") => {
                        if !checks.threads.insert(thread) {
                            return Err(format!("thread {thread} started twice"));
                        }
                    }
                    Some("exited") => {
                        if !checks.threads.remove(&thread) {
                            return Err(format!("thread {thread} exited without starting"));
                        }
                    }
                    other => return Err(format!("unexpected thread reason {other:?}")),
                }
            }
            Some("exited") => {
                if body["exitCode"].as_i64().is_none_or(|code| code < 0) {
                    return Err("exit codes must be non-negative".to_owned());
                }

                checks.stopped = false;
            }
            Some("terminated") => {
                checks.stopped = false;
                checks.threads.clear();
            }
            Some("module") => {
                let id = body["module"]["id"]
                    .as_str()
                    .ok_or("module without a string id")?
                    .to_owned();

                match body["reason"].as_str() {
                    Some("new") => {
                        if !checks.modules.insert(id.clone()) {
                            return Err(format!("module {id} is new twice"));
                        }
                    }
                    Some("changed") => {
                        if !checks.modules.contains(&id) {
                            return Err(format!("module {id} changed before it was new"));
                        }
                    }
                    Some("removed") => {
                        if !checks.modules.remove(&id) {
                            return Err(format!("module {id} was removed without being new"));
                        }
                    }
                    other => return Err(format!("unexpected module reason {other:?}")),
                }
            }
            _ => {}
        }

        Ok(())
    }

    fn fail(&self, problem: &str) -> ! {
        self.reported.set(true);
        panic!("{}: {problem}\n{}", self.name, self.transcript())
    }

    fn transcript(&self) -> String {
        self.transcript.lock().expect("transcript").join("\n")
    }

    pub fn initialize(&mut self, profile: Profile) -> Value {
        let mark = self.mark();
        let capabilities = self.request("initialize", profile.initialize_arguments());
        self.event(mark, "initialized", |_| true);

        capabilities
    }

    pub fn begin(
        &mut self,
        profile: Profile,
        start: (&str, Value),
        configuration: &Configuration,
    ) -> Started {
        let mark = self.mark();
        let initialize = self.send("initialize", profile.initialize_arguments());
        let (command, arguments) = start;
        let capabilities = self.success(initialize);

        let mut launch =
            (profile != Profile::DeferredLaunch).then(|| self.send(command, arguments.clone()));

        self.event(mark, "initialized", |_| true);

        let exceptions = configuration
            .exceptions
            .clone()
            .unwrap_or_else(|| default_exception_filters(&capabilities));

        let mut sent = Vec::new();
        for (path, lines) in &configuration.sources {
            sent.push(self.send("setBreakpoints", source_breakpoints_args(path, lines)));
            if profile != Profile::VsCode {
                let last = *sent.last().expect("just sent");
                self.success(last);
            }
        }

        let functions = (!configuration.functions.is_empty()).then(|| {
            self.send(
                "setFunctionBreakpoints",
                function_breakpoints_args(&configuration.functions),
            )
        });

        let exceptions = self.send("setExceptionBreakpoints", exceptions);
        let done = self.send("configurationDone", Value::Null);
        let threads = (profile == Profile::VsCode).then(|| self.send("threads", Value::Null));

        if profile == Profile::DeferredLaunch {
            launch = Some(self.send(command, arguments));
        }

        let source_breakpoints = sent
            .into_iter()
            .map(|sent| breakpoints(&self.success(sent)))
            .collect();

        let function_breakpoints = functions
            .map(|sent| breakpoints(&self.success(sent)))
            .unwrap_or_default();

        self.success(exceptions);
        self.success(done);

        if let Some(threads) = threads {
            let body = self.success(threads);
            assert!(
                !body["threads"].as_array().is_none_or(Vec::is_empty),
                "threads is never empty"
            );
        }

        let launch = launch.expect("the profile sent the start request");
        self.success(launch);

        Started {
            capabilities,
            source_breakpoints,
            function_breakpoints,
            mark,
        }
    }

    pub fn launch(
        &mut self,
        profile: Profile,
        program: &Path,
        extra: Value,
        configuration: &Configuration,
    ) -> Started {
        self.begin(
            profile,
            ("launch", build_launch_args(program, extra)),
            configuration,
        )
    }

    pub fn inspect_as(&mut self, profile: Profile, stopped: &Stopped) -> Vec<Value> {
        match profile {
            Profile::VsCode => {
                let threads = self.request("threads", Value::Null);

                assert!(
                    threads["threads"]
                        .as_array()
                        .expect("threads")
                        .iter()
                        .any(|thread| thread["id"] == stopped.thread)
                );

                let first = self.request(
                    "stackTrace",
                    json!({"threadId": stopped.thread, "startFrame": 0, "levels": 1}),
                );
                let rest = self.request(
                    "stackTrace",
                    json!({"threadId": stopped.thread, "startFrame": 1, "levels": 19}),
                );

                let mut frames = first["stackFrames"].as_array().expect("frames").clone();
                frames.extend(
                    rest["stackFrames"]
                        .as_array()
                        .expect("frames")
                        .iter()
                        .cloned(),
                );

                assert_eq!(first["totalFrames"], rest["totalFrames"]);

                let scopes = self.request("scopes", json!({"frameId": frames[0]["id"]}));
                if let Some(scope) = scopes["scopes"]
                    .as_array()
                    .expect("scopes")
                    .iter()
                    .find(|scope| scope["expensive"] == false && scope["variablesReference"] != 0)
                {
                    self.request(
                        "variables",
                        json!({"variablesReference": scope["variablesReference"]}),
                    );
                }

                frames
            }
            Profile::Neovim | Profile::DeferredLaunch => {
                let trace = self.request("stackTrace", json!({"threadId": stopped.thread}));
                let frames = trace["stackFrames"].as_array().expect("frames").clone();

                let scopes = self.request("scopes", json!({"frameId": frames[0]["id"]}));
                for scope in scopes["scopes"].as_array().expect("scopes") {
                    if scope["expensive"] == false && scope["variablesReference"] != 0 {
                        self.request(
                            "variables",
                            json!({"variablesReference": scope["variablesReference"]}),
                        );
                    }
                }

                frames
            }
            Profile::Helix => {
                let threads = self.request("threads", Value::Null);
                let mut stopped_frames = Vec::new();
                for thread in threads["threads"].as_array().expect("threads") {
                    let trace = self.request("stackTrace", json!({"threadId": thread["id"]}));
                    if thread["id"] == stopped.thread {
                        stopped_frames.clone_from(trace["stackFrames"].as_array().expect("frames"));
                    }
                }

                stopped_frames
            }
        }
    }

    pub fn known_threads(&self) -> BTreeSet<i64> {
        self.checks.threads.clone()
    }

    pub fn known_modules(&self) -> BTreeSet<String> {
        self.checks.modules.clone()
    }

    pub fn process_id(&self) -> Option<u32> {
        self.process.map(|(pid, _)| pid)
    }

    pub fn finish(mut self) {
        self.finish_with(json!({}));
    }

    pub fn finish_with(&mut self, arguments: Value) {
        self.drain();
        if self.stdin.is_some() {
            let sent = self.send("disconnect", arguments);
            self.success(sent);
            self.close_stdin();
        }

        if self.child.is_some() {
            self.wait_for_exit();
        } else {
            self.wait_for_end();
        }

        self.drain();

        let unexpected_stops = self
            .received
            .iter()
            .filter(|received| !received.consumed && received.message["event"] == "stopped")
            .map(|received| received.message.to_string())
            .collect::<Vec<_>>();

        if !unexpected_stops.is_empty() && !self.checks.relaxed {
            self.fail(&format!("stops nobody waited for: {unexpected_stops:?}"));
        }

        if !self.outstanding.is_empty() {
            self.fail(&format!("requests never answered: {:?}", self.outstanding));
        }

        if let Some((pid, attached)) = self.process {
            #[cfg(target_os = "linux")]
            {
                let status = std::fs::read_to_string(format!("/proc/{pid}/status"));
                if attached {
                    let status =
                        status.unwrap_or_else(|_| self.fail("the attached process is gone"));
                    if !status
                        .lines()
                        .any(|line| line.split_whitespace().eq(["TracerPid:", "0"]))
                    {
                        self.fail("the attached process is still traced");
                    }
                } else if status.is_ok_and(|status| !status.contains("State:\tZ")) {
                    self.fail(&format!("the launched process {pid} outlived the session"));
                }
            }
            #[cfg(not(target_os = "linux"))]
            {
                if attached {
                    let exists = i32::try_from(pid).is_ok_and(|raw| {
                        nix::sys::signal::kill(nix::unistd::Pid::from_raw(raw), None).is_ok()
                    });
                    if !exists {
                        self.fail("the attached process is gone");
                    }
                } else if crate::support::process_alive(i64::from(pid)) {
                    self.fail(&format!("the launched process {pid} outlived the session"));
                }
            }
        }

        self.reap_terminals();
        self.finished = true;
    }

    pub fn wait_for_exit(&mut self) {
        let mut child = self.child.take().expect("adapter process");
        let pid = child.id();
        let (send, exited) = mpsc::channel();

        std::thread::spawn(move || {
            let _ = send.send(child.wait());
        });

        match exited.recv_timeout(REQUEST_TIMEOUT) {
            Ok(Ok(status)) if status.success() => {}
            Ok(Ok(status)) => self.fail(&format!("the adapter exited with {status}")),
            Ok(Err(error)) => self.fail(&format!("cannot wait for the adapter: {error}")),
            Err(_) => {
                let _ = nix::sys::signal::kill(
                    nix::unistd::Pid::from_raw(i32::try_from(pid).expect("pid fits i32")),
                    nix::sys::signal::Signal::SIGKILL,
                );
                self.fail("the adapter did not exit");
            }
        }

        self.wait_for_end();
    }

    fn wait_for_end(&mut self) {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        loop {
            match self
                .inbox
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(message) => self.accept(message),
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => self.fail("the adapter's output did not end"),
            }
        }
    }

    pub fn signal(&self, signal: nix::sys::signal::Signal) {
        let pid = self.child.as_ref().expect("adapter process").id();

        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(i32::try_from(pid).expect("pid fits i32")),
            signal,
        )
        .expect("signal the adapter");
    }

    pub fn abandon(mut self) {
        self.finished = true;

        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Dap {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }

        self.reap_terminals();

        if let Some(recording) = &self.recording {
            flight_recordings::adapter_finished(recording);
        }

        if std::thread::panicking() {
            if !self.reported.get() {
                eprintln!("{} transcript:\n{}", self.name, self.transcript());
            }
        } else if !self.finished {
            panic!("{}: the scenario never finished its session", self.name);
        }
    }
}

pub struct InProcessDap {
    name: String,
    writer: Option<WriteHalf<DuplexStream>>,
    inbox: tokio_mpsc::UnboundedReceiver<Result<Value, String>>,
    server: Option<JoinHandle<()>>,
    reader: Option<JoinHandle<()>>,
    seq: u64,
    received: Vec<Received>,
    process: Option<(u32, bool)>,
    validate: bool,
}

impl InProcessDap {
    pub fn start(name: impl Into<String>) -> Self {
        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (server_read, server_write) = tokio::io::split(server_io);
        let server = tokio::spawn(serve_io(server_read, server_write));

        let (client_read, client_write) = tokio::io::split(client_io);
        let (tx, inbox) = tokio_mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            let mut reader = TokioBufReader::new(client_read);
            loop {
                match read_frame(&mut reader).await {
                    Ok(Some(frame)) => {
                        let parsed = serde_json::from_slice::<Value>(&frame.body)
                            .map_err(|error| format!("invalid JSON: {error}"));
                        if tx.send(parsed).is_err() {
                            return;
                        }
                    }
                    Ok(None) => return,
                    Err(error) => {
                        let _ = tx.send(Err(error.to_string()));
                        return;
                    }
                }
            }
        });

        Self {
            name: name.into(),
            writer: Some(client_write),
            inbox,
            server: Some(server),
            reader: Some(reader),
            seq: 0,
            received: Vec::new(),
            process: None,
            validate: true,
        }
    }

    fn drain(&mut self) {
        while let Ok(message) = self.inbox.try_recv() {
            self.accept(message);
        }
    }

    fn accept(&mut self, message: Result<Value, String>) {
        let message =
            message.unwrap_or_else(|error| panic!("{}: adapter framing error: {error}", self.name));
        if self.validate
            && let Err(problem) = validate_schema(&message).and_then(|()| check_ids(&message))
        {
            panic!(
                "{}: protocol violation: {problem}\nmessage: {message}",
                self.name
            );
        }
        update_process(&mut self.process, &message);
        self.received.push(Received {
            message,
            consumed: false,
        });
    }

    async fn receive(&mut self, deadline: tokio::time::Instant, waiting_for: &str) {
        let message = tokio::time::timeout_at(deadline, self.inbox.recv())
            .await
            .unwrap_or_else(|_| panic!("{}: timed out waiting for {waiting_for}", self.name))
            .unwrap_or_else(|| {
                panic!(
                    "{}: adapter closed output while waiting for {waiting_for}",
                    self.name
                )
            });
        self.accept(message);
    }

    pub fn mark(&mut self) -> Mark {
        self.drain();
        Mark(self.received.len())
    }

    pub async fn send(&mut self, command: &str, arguments: Value) -> Sent {
        let mark = self.mark();
        self.seq += 1;
        let mut message = json!({"seq": self.seq, "type": "request", "command": command});
        if !arguments.is_null() {
            message["arguments"] = arguments;
        }
        let writer = self.writer.as_mut().expect("adapter input is open");
        write_frame(writer, message.to_string().as_bytes())
            .await
            .unwrap_or_else(|error| panic!("{}: write {command}: {error}", self.name));
        Sent {
            seq: self.seq,
            mark,
        }
    }

    pub async fn response(&mut self, sent: Sent) -> Value {
        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        loop {
            if let Some(msg) = take_response(&mut self.received, sent.seq) {
                return msg;
            }
            self.receive(deadline, &format!("response to request {}", sent.seq))
                .await;
        }
    }

    pub async fn success(&mut self, sent: Sent) -> Value {
        let response = self.response(sent).await;
        assert_eq!(
            response["success"], true,
            "{}: request {} failed: {response}",
            self.name, sent.seq
        );
        response["body"].clone()
    }

    pub async fn failure(&mut self, sent: Sent) -> String {
        let response = self.response(sent).await;
        assert_eq!(
            response["success"], false,
            "{}: request {} unexpectedly succeeded: {response}",
            self.name, sent.seq
        );
        format_error(&response)
    }

    pub async fn request(&mut self, command: &str, arguments: Value) -> Value {
        let sent = self.send(command, arguments).await;
        self.success(sent).await
    }

    pub async fn request_error(&mut self, command: &str, arguments: Value) -> String {
        let sent = self.send(command, arguments).await;
        self.failure(sent).await
    }

    pub async fn event(
        &mut self,
        mark: Mark,
        event: &str,
        predicate: impl Fn(&Value) -> bool + Send,
    ) -> Value {
        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        let mut searched = mark.0;
        loop {
            if let Some(body) = take_event(&mut self.received, &mut searched, event, &predicate) {
                return body;
            }
            self.receive(deadline, &format!("a {event} event")).await;
        }
    }

    pub fn events(&mut self, mark: Mark, event: &str) -> Vec<Value> {
        self.drain();
        take_events(&mut self.received, mark, event)
    }

    pub async fn next_event(&mut self, mark: Mark, kinds: &[&str]) -> (String, Value) {
        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        let mut searched = mark.0;
        loop {
            if let Some(found) = take_next_event(&mut self.received, &mut searched, kinds) {
                return found;
            }
            self.receive(deadline, &format!("one of the events {kinds:?}"))
                .await;
        }
    }

    pub async fn stopped(&mut self, mark: Mark) -> Stopped {
        stopped_from(self.event(mark, "stopped", |_| true).await)
    }

    pub fn messages_since(&mut self, mark: Mark) -> Vec<Value> {
        self.drain();
        collect_messages(&self.received, mark)
    }

    pub fn output_text(&mut self, mark: Mark, category: &str) -> String {
        self.drain();
        collect_output(&self.received, mark, category)
    }

    pub async fn output_containing(
        &mut self,
        mark: Mark,
        category: &str,
        expected: &str,
    ) -> String {
        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        loop {
            let text = self.output_text(mark, category);
            if text.contains(expected) {
                return text;
            }
            self.receive(
                deadline,
                &format!("{category} output containing {expected:?}"),
            )
            .await;
        }
    }

    pub fn process_id(&self) -> Option<u32> {
        self.process.map(|(pid, _)| pid)
    }

    pub async fn initialize(&mut self, profile: Profile) -> Value {
        let mark = self.mark();
        let capabilities = self
            .request("initialize", profile.initialize_arguments())
            .await;
        self.event(mark, "initialized", |_| true).await;
        capabilities
    }

    pub async fn begin(
        &mut self,
        profile: Profile,
        start: (&str, Value),
        configuration: &Configuration,
    ) -> Started {
        let mark = self.mark();
        let init = self
            .send("initialize", profile.initialize_arguments())
            .await;
        let (command, arguments) = start;
        let capabilities = self.success(init).await;
        let mut launch = if profile == Profile::DeferredLaunch {
            None
        } else {
            Some(self.send(command, arguments.clone()).await)
        };
        self.event(mark, "initialized", |_| true).await;

        let exceptions = configuration
            .exceptions
            .clone()
            .unwrap_or_else(|| default_exception_filters(&capabilities));

        let mut sent = Vec::new();
        for (path, lines) in &configuration.sources {
            let bp = self
                .send("setBreakpoints", source_breakpoints_args(path, lines))
                .await;
            sent.push(bp);
            if profile != Profile::VsCode {
                self.success(bp).await;
            }
        }

        let functions = if configuration.functions.is_empty() {
            None
        } else {
            Some(
                self.send(
                    "setFunctionBreakpoints",
                    function_breakpoints_args(&configuration.functions),
                )
                .await,
            )
        };

        let exceptions = self.send("setExceptionBreakpoints", exceptions).await;
        let done = self.send("configurationDone", Value::Null).await;
        let threads = if profile == Profile::VsCode {
            Some(self.send("threads", Value::Null).await)
        } else {
            None
        };
        if profile == Profile::DeferredLaunch {
            launch = Some(self.send(command, arguments).await);
        }

        let mut source_breakpoints = Vec::with_capacity(sent.len());
        for bp in sent {
            source_breakpoints.push(breakpoints(&self.success(bp).await));
        }
        let function_breakpoints = match functions {
            Some(bp) => breakpoints(&self.success(bp).await),
            None => Vec::new(),
        };
        self.success(exceptions).await;
        self.success(done).await;
        if let Some(threads) = threads {
            let body = self.success(threads).await;
            assert!(!body["threads"].as_array().is_none_or(Vec::is_empty));
        }
        self.success(launch.expect("start request")).await;

        Started {
            capabilities,
            source_breakpoints,
            function_breakpoints,
            mark,
        }
    }

    pub async fn launch(
        &mut self,
        profile: Profile,
        program: &Path,
        extra: Value,
        configuration: &Configuration,
    ) -> Started {
        self.begin(
            profile,
            ("launch", build_launch_args(program, extra)),
            configuration,
        )
        .await
    }

    pub async fn close_input(&mut self) {
        if let Some(mut writer) = self.writer.take() {
            let _ = tokio::io::AsyncWriteExt::shutdown(&mut writer).await;
        }
    }

    pub async fn finish(&mut self) {
        self.close_input().await;
        let deadline = tokio::time::Instant::now() + REQUEST_TIMEOUT;
        while let Some(message) = tokio::time::timeout_at(deadline, self.inbox.recv())
            .await
            .unwrap_or_else(|_| panic!("{}: timed out waiting for adapter shutdown", self.name))
        {
            self.accept(message);
        }
        if let Some(server) = self.server.take() {
            tokio::time::timeout(REQUEST_TIMEOUT, server)
                .await
                .unwrap_or_else(|_| panic!("{}: server timed out on shutdown", self.name))
                .expect("in-process DAP server panicked");
        }
        if let Some(reader) = self.reader.take() {
            let _ = reader.await;
        }
    }

    pub async fn disconnect_and_finish(mut self) {
        if self.writer.is_some() {
            self.request("disconnect", json!({})).await;
        }
        self.finish().await;
    }
}

fn update_process(process: &mut Option<(u32, bool)>, message: &Value) {
    if message["event"] == "exited" && process.is_some_and(|(_, attached)| attached) {
        *process = None;
    }
    if message["event"] == "process" {
        let attached = message["body"]["startMethod"] == "attach";
        *process = message["body"]["systemProcessId"]
            .as_u64()
            .map(|pid| (u32::try_from(pid).expect("pid fits u32"), attached));
    }
}

fn take_response(received: &mut [Received], seq: u64) -> Option<Value> {
    let index = received
        .iter()
        .position(|r| r.message["type"] == "response" && r.message["request_seq"] == seq)?;
    received[index].consumed = true;
    Some(received[index].message.clone())
}

fn take_event(
    received: &mut [Received],
    searched: &mut usize,
    event: &str,
    predicate: &dyn Fn(&Value) -> bool,
) -> Option<Value> {
    while *searched < received.len() {
        let item = &mut received[*searched];
        *searched += 1;
        if !item.consumed
            && item.message["type"] == "event"
            && item.message["event"] == event
            && predicate(&item.message["body"])
        {
            item.consumed = true;
            return Some(item.message["body"].clone());
        }
    }
    None
}

fn take_events(received: &mut [Received], mark: Mark, event: &str) -> Vec<Value> {
    let mut bodies = Vec::new();
    for item in &mut received[mark.0..] {
        if item.message["type"] == "event" && item.message["event"] == event {
            item.consumed = true;
            bodies.push(item.message["body"].clone());
        }
    }
    bodies
}

fn take_next_event(
    received: &mut [Received],
    searched: &mut usize,
    kinds: &[&str],
) -> Option<(String, Value)> {
    while *searched < received.len() {
        let item = &mut received[*searched];
        *searched += 1;
        if let Some(kind) = item.message["event"]
            .as_str()
            .filter(|kind| kinds.contains(kind))
            && !item.consumed
            && item.message["type"] == "event"
        {
            item.consumed = true;
            return Some((kind.to_owned(), item.message["body"].clone()));
        }
    }
    None
}

fn stopped_from(body: Value) -> Stopped {
    Stopped {
        thread: body["threadId"].as_i64().expect("threadId"),
        reason: body["reason"].as_str().expect("reason").to_owned(),
        body,
    }
}

fn collect_messages(received: &[Received], mark: Mark) -> Vec<Value> {
    received[mark.0..]
        .iter()
        .map(|item| item.message.clone())
        .collect()
}

fn collect_output(received: &[Received], mark: Mark, category: &str) -> String {
    received[mark.0..]
        .iter()
        .filter(|item| {
            item.message["event"] == "output" && item.message["body"]["category"] == category
        })
        .filter_map(|item| item.message["body"]["output"].as_str())
        .collect()
}

fn format_error(response: &Value) -> String {
    response["body"]["error"]["format"]
        .as_str()
        .unwrap_or_default()
        .replace("{{", "{")
        .replace("}}", "}")
}

fn default_exception_filters(capabilities: &Value) -> Value {
    let filters = capabilities["exceptionBreakpointFilters"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|filter| filter["default"] == true)
        .filter_map(|filter| filter["filter"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    json!({"filters": filters})
}

fn source_breakpoints_args(path: &Path, lines: &[u64]) -> Value {
    json!({
        "source": {"name": path.file_name().map(|name| name.to_string_lossy()), "path": path},
        "breakpoints": lines.iter().map(|line| json!({"line": line})).collect::<Vec<_>>(),
        "sourceModified": false,
    })
}

fn function_breakpoints_args(functions: &[String]) -> Value {
    json!({
        "breakpoints": functions.iter().map(|name| json!({"name": name})).collect::<Vec<_>>()
    })
}

fn build_launch_args(program: &Path, extra: Value) -> Value {
    let mut arguments = json!({
        "type": "microscope",
        "request": "launch",
        "name": "Launch",
        "program": program,
        "__sessionId": "d3e5c1a0-0000-4000-8000-000000000000",
    });
    if let (Some(arguments), Value::Object(extra)) = (arguments.as_object_mut(), extra) {
        arguments.extend(extra);
    }
    arguments
}

pub fn breakpoints(body: &Value) -> Vec<Value> {
    body["breakpoints"].as_array().expect("breakpoints").clone()
}

fn read_frames(stdout: impl std::io::Read, send: &mpsc::Sender<Result<Value, String>>) {
    let mut reader = BufReader::new(stdout);
    loop {
        let mut length = None;
        loop {
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) if length.is_none() => return,
                Ok(0) => {
                    let _ = send.send(Err("the stream ended inside a header".to_owned()));
                    return;
                }
                Ok(_) => {}
                Err(error) => {
                    let _ = send.send(Err(format!("unreadable header: {error}")));
                    return;
                }
            }

            if line == "\r\n" {
                break;
            }

            let Some(value) = line
                .strip_suffix("\r\n")
                .and_then(|line| line.strip_prefix("Content-Length: "))
            else {
                let _ = send.send(Err(format!("unexpected header line {line:?}")));
                return;
            };

            length = value.parse::<usize>().ok();
        }

        let Some(length) = length else {
            let _ = send.send(Err("a frame without Content-Length".to_owned()));
            return;
        };

        let mut body = vec![0; length];
        if let Err(error) = reader.read_exact(&mut body) {
            let _ = send.send(Err(format!("a truncated body: {error}")));
            return;
        }

        let message = serde_json::from_slice::<Value>(&body)
            .map_err(|error| format!("invalid JSON: {error}"));

        if send.send(message).is_err() {
            return;
        }
    }
}

fn validate_schema(message: &Value) -> Result<(), String> {
    static VALIDATORS: OnceLock<Mutex<HashMap<String, Arc<jsonschema::Validator>>>> =
        OnceLock::new();
    static SCHEMA: OnceLock<Value> = OnceLock::new();

    let schema = SCHEMA.get_or_init(|| {
        serde_json::from_str(include_str!("../dap/schema/debugAdapterProtocol.json"))
            .expect("schema")
    });

    let custom = message["command"]
        .as_str()
        .is_some_and(|command| command.starts_with("microscope/"));

    let definition = match message["type"].as_str() {
        Some("response") if message["success"] == false => "ErrorResponse".to_owned(),
        Some("response") if custom => "Response".to_owned(),
        Some("request") if custom => "Request".to_owned(),
        Some("response") => format!(
            "{}Response",
            capitalized(message["command"].as_str().unwrap_or_default())
        ),
        Some("event") => format!(
            "{}Event",
            capitalized(message["event"].as_str().unwrap_or_default())
        ),
        Some("request") => format!(
            "{}Request",
            capitalized(message["command"].as_str().unwrap_or_default())
        ),
        _ => return Err("not a request, response, or event".to_owned()),
    };

    if schema["definitions"].get(&definition).is_none() {
        return Err(format!("the protocol defines no {definition}"));
    }

    let validator = {
        let mut validators = VALIDATORS
            .get_or_init(Mutex::default)
            .lock()
            .expect("validators");
        Arc::clone(validators.entry(definition.clone()).or_insert_with(|| {
            let document = json!({
                "$ref": format!("#/definitions/{definition}"),
                "definitions": schema["definitions"],
            });
            Arc::new(jsonschema::validator_for(&document).expect("valid schema"))
        }))
    };

    let errors = validator
        .iter_errors(message)
        .map(|error| format!("{} at {}", error, error.instance_path()))
        .collect::<Vec<_>>();

    if errors.is_empty() {
        Ok(())
    } else {
        Err(format!("{definition} schema: {}", errors.join("; ")))
    }
}

fn capitalized(name: &str) -> String {
    let mut characters = name.chars();
    characters
        .next()
        .map(|first| first.to_ascii_uppercase().to_string() + characters.as_str())
        .unwrap_or_default()
}

fn check_ids(value: &Value) -> Result<(), String> {
    match value {
        Value::Object(object) => {
            for (key, value) in object {
                let positive = matches!(key.as_str(), "id" | "threadId" | "frameId");
                let reference = matches!(key.as_str(), "variablesReference" | "sourceReference");

                if (positive || reference)
                    && let Some(number) = value.as_i64()
                    && !(i64::from(!reference)..=i64::from(i32::MAX)).contains(&number)
                {
                    return Err(format!("{key} {number} is not a valid 32-bit id"));
                }

                if key == "hitBreakpointIds" {
                    for id in value.as_array().into_iter().flatten() {
                        if id
                            .as_i64()
                            .is_none_or(|id| !(1..=i64::from(i32::MAX)).contains(&id))
                        {
                            return Err(format!("hit breakpoint id {id} is not a valid 32-bit id"));
                        }
                    }
                }

                check_ids(value)?;
            }
        }
        Value::Array(values) => {
            for value in values {
                check_ids(value)?;
            }
        }
        _ => {}
    }

    Ok(())
}

pub fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("build/test-programs")
        .join(name)
}

pub fn source(path: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(path)
}

pub fn line_of(path: &Path, marker: &str) -> u64 {
    let text = std::fs::read_to_string(path)
        .unwrap_or_else(|error| panic!("read {}: {error}", path.display()));

    text.lines()
        .position(|line| line.contains(marker))
        .map_or_else(
            || panic!("{} has no line containing {marker:?}", path.display()),
            |index| index as u64 + 1,
        )
}
