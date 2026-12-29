//! Shares one debug session among every page connected to `microscope web`.
//!
//! Pages speak JSON over a WebSocket. A request is
//! `{"type":"request","id":N,"command":C,"arguments":{..}}`, where N is a u32
//! the page picks, and C is a DAP request or a `microscope/` one. Its answer
//! is `{"type":"response","id":N,"command":C,"success":..,"body":..}`. When
//! the answer carries bulk bytes, such as memory or a drawing's buffer, it
//! names the body field they belong in as `"binary"`, and the bytes come in
//! one binary frame of N as a little-endian u32 followed by the bytes. The
//! two frames may arrive in either order. Events go to every page as
//! `{"type":"event","event":E,"body":..}`.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use super::auth::Role;
use crate::dap::{Binary, Embedded, ErrorBody, Outgoing, Refuser};
use crate::views::ViewsDir;

/// Frames a page has not taken yet. A page this far behind is dropped
/// rather than let it hold up the debugger for everyone else.
const QUEUE: usize = 1024;

/// Requests a viewer may send: they read the program and change nothing.
const VIEWER_COMMANDS: &[&str] = &[
    "threads",
    "stackTrace",
    "scopes",
    "variables",
    "loadedSources",
    "modules",
    "readMemory",
    "disassemble",
    "exceptionInfo",
    "locations",
    "breakpointLocations",
    "gotoTargets",
    "stepInTargets",
    "microscope/renderers",
    "microscope/renderer",
    "microscope/draw",
];

#[derive(Debug)]
pub enum Frame {
    Text(String),
    Binary(Vec<u8>),
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum FromPage {
    Request {
        id: u32,
        command: String,
        #[serde(default)]
        arguments: Value,
    },
    Cancel {
        id: u32,
    },
}

enum Route {
    Page { client: u64, id: u32 },
    Hub(oneshot::Sender<Result<Value, String>>),
    Capabilities,
}

struct Page {
    role: Role,
    frames: mpsc::Sender<Frame>,
    in_flight: BTreeMap<u32, u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    /// No program yet.
    Idle,
    /// Loaded, waiting for `configurationDone` to run it.
    Loaded,
    Running,
    Stopped,
    Ended,
}

struct State {
    session: Option<Embedded>,
    pump: Option<JoinHandle<()>>,
    closing: bool,
    next_seq: u64,
    routes: BTreeMap<u64, Route>,
    pages: BTreeMap<u64, Page>,
    next_client: u64,
    session_key: String,
    capabilities: Value,
    status: Status,
    stop: Value,
    /// The last `process` event, so pages that join later know what runs.
    process: Value,
    /// The breakpoints a controller set, as its page keeps them (disabled ones and
    /// conditions included), so a reload or another page shows the same list.
    breakpoints: Value,
    /// Local view directory, fixed by the server rather than page requests.
    views: Option<ViewsDir>,
}

#[derive(Clone)]
pub struct Hub(Arc<Mutex<State>>);

impl Hub {
    pub fn new(views: Option<ViewsDir>) -> Self {
        let hub = Self(Arc::new(Mutex::new(State {
            session: None,
            pump: None,
            closing: false,
            next_seq: 1,
            routes: BTreeMap::new(),
            pages: BTreeMap::new(),
            next_client: 1,
            session_key: String::new(),
            capabilities: Value::Null,
            status: Status::Idle,
            stop: Value::Null,
            process: Value::Null,
            breakpoints: Value::Null,
            views,
        })));
        hub.with(|state| hub.begin_session(state));
        hub
    }

    /// Runs `change` with the state locked. Nothing awaits while it is held.
    fn with<R>(&self, change: impl FnOnce(&mut State) -> R) -> R {
        let mut state = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        change(&mut state)
    }

    /// Starts a fresh session and initializes it for a page that draws.
    fn begin_session(&self, state: &mut State) {
        let (session, messages) = Embedded::start(std::future::pending(), state.views.clone());
        let refuser = session.refuser();
        let seq = state.next_seq;
        state.next_seq += 1;
        state.routes.insert(seq, Route::Capabilities);
        state.status = Status::Idle;
        state.stop = Value::Null;
        state.process = Value::Null;
        state.breakpoints = Value::Null;
        state.capabilities = Value::Null;
        // Queued at once, so no request can reach the session before it.
        let _ = session.queue(seq, "initialize", initialize());
        state.session = Some(session);

        let hub = self.clone();
        state.pump = Some(tokio::spawn(async move {
            hub.pump(messages, refuser).await;
        }));
    }

    /// Sends a request of the hub's own and waits for its answer.
    async fn ask(
        &self,
        command: &str,
        arguments: Value,
    ) -> Result<oneshot::Receiver<Result<Value, String>>> {
        let (answer, answered) = oneshot::channel();
        let (seq, session) = self.with(|state| {
            let session = state
                .session
                .clone()
                .ok_or_else(|| anyhow!("the debug session ended"))?;
            let seq = state.next_seq;
            state.next_seq += 1;
            state.routes.insert(seq, Route::Hub(answer));
            anyhow::Ok((seq, session))
        })?;

        session
            .request(seq, command.to_owned(), arguments)
            .await
            .map_err(|ended| anyhow!(ended))?;
        Ok(answered)
    }

    /// Loads a program, leaving it for a page's `configurationDone` to run.
    /// Fails if it cannot be loaded.
    pub async fn load(&self, command: &str, arguments: Value) -> Result<()> {
        let mut loaded = self.ask(command, arguments).await?;
        // A load that works is not answered until `configurationDone`; one
        // that fails is answered at once. The session takes requests in
        // order, so once this is answered, `loaded` holds any failure.
        let probe = self.ask("cancel", json!({})).await?;
        // Only that it was answered matters, not what it said.
        let _ = probe
            .await
            .map_err(|_| anyhow!("the debug session ended while loading"))?;
        match loaded.try_recv() {
            Ok(Err(message)) => return Err(anyhow!(message)),
            Err(oneshot::error::TryRecvError::Closed) => {
                return Err(anyhow!("the debug session ended while loading"));
            }
            Ok(Ok(_)) | Err(oneshot::error::TryRecvError::Empty) => {}
        }

        self.with(|state| {
            // A reload can restore tabs. Never use a bearer token as a storage key.
            state.session_key =
                format!("{}-{:?}", std::process::id(), std::time::SystemTime::now());
            state.status = Status::Loaded;
            broadcast(
                state,
                &event("microscope/status", &json!({"status": Status::Loaded})),
            );
        });

        // A process or core already exists, so there is nothing to start: run the
        // configuration, which stops an attached process (with stopOnEntry) or
        // reports a core's signal, and pages land on a program to inspect.
        if command == "attach" {
            let done = self.ask("configurationDone", json!({})).await?;
            done.await
                .map_err(|_| anyhow!("the debug session ended while attaching"))?
                .map_err(|message| anyhow!(message))?;
        }
        Ok(())
    }

    /// A page's launch or attach. DAP answers those only after
    /// `configurationDone`, so the page could not tell a slow load from one
    /// that worked; the hub answers once the program is loaded instead, the
    /// way it loads one given on the command line.
    async fn start(&self, client: u64, id: u32, command: &str, arguments: Value) {
        let Some(role) = self.with(|state| state.pages.get(&client).map(|page| page.role)) else {
            return;
        };
        let answer = match permitted(role, command, &arguments) {
            Err(reason) => failure(id, command, "refused", &reason),
            Ok(()) => match self.load(command, arguments).await {
                Ok(()) => success(id, command, &json!({}), None),
                Err(error) => failure(id, command, "failed", &format!("{error:#}")),
            },
        };
        self.with(|state| {
            if let Some(page) = state.pages.get_mut(&client) {
                send(page, Frame::Text(answer.to_string()));
            }
        });
    }

    async fn pump(&self, mut messages: mpsc::Receiver<Outgoing>, refuser: Refuser) {
        while let Some(message) = messages.recv().await {
            self.route(message, &refuser);
        }

        self.with(|state| self.ended(state));
    }

    fn ended(&self, state: &mut State) {
        state.session = None;
        state.status = Status::Ended;
        for (_, route) in std::mem::take(&mut state.routes) {
            if let Route::Page { client, id } = route
                && let Some(page) = state.pages.get_mut(&client)
            {
                page.in_flight.remove(&id);
                send(
                    page,
                    Frame::Text(failure(id, "", "ended", "the debug session ended").to_string()),
                );
            }
        }

        broadcast(state, &event("microscope/sessionEnded", &json!({})));
        if !state.closing {
            self.begin_session(state);
        }
    }

    fn route(&self, message: Outgoing, refuser: &Refuser) {
        if let Outgoing::Request { ticket, .. } = message {
            refuser.refuse(ticket);
            return;
        }

        self.with(|state| {
            route(state, message);
            drop_lagging(state);
        });
    }

    /// Adds a page, which hears its hello and then every event.
    pub fn join(&self, role: Role, links: Value, version: &str) -> (u64, mpsc::Receiver<Frame>) {
        let (frames, taken) = mpsc::channel(QUEUE);
        let client = self.with(|state| join(state, role, links, version, frames));
        (client, taken)
    }

    pub fn leave(&self, client: u64) {
        self.with(|state| leave(state, client));
    }

    pub async fn receive(&self, client: u64, message: FromPage) {
        match message {
            FromPage::Cancel { id } => self.with(|state| {
                if let (Some(session), Some(seq)) = (
                    &state.session,
                    state
                        .pages
                        .get(&client)
                        .and_then(|page| page.in_flight.get(&id)),
                ) {
                    session.cancel(*seq);
                }
            }),
            FromPage::Request {
                id,
                command,
                arguments,
            } if command == "launch" || command == "attach" => {
                // A load can take seconds and the events it raises fill the page's
                // queue, so the page's loop must go on reading and sending meanwhile.
                let hub = self.clone();
                tokio::spawn(async move { hub.start(client, id, &command, arguments).await });
            }
            FromPage::Request {
                id,
                command,
                arguments,
            } if command == BREAKPOINTS => {
                self.with(|state| share_breakpoints(state, client, id, arguments));
            }
            FromPage::Request {
                id,
                command,
                arguments,
            } => self.request(client, id, command, arguments).await,
        }
    }

    async fn request(&self, client: u64, id: u32, command: String, arguments: Value) {
        let routed = self.with(|state| {
            let next = state.next_seq;
            let session = state.session.clone();
            let page = state.pages.get_mut(&client)?;
            let refused = permitted(page.role, &command, &arguments)
                .err()
                .or_else(|| {
                    page.in_flight
                        .contains_key(&id)
                        .then(|| format!("request {id} is already waiting for its answer"))
                });
            if let Some(reason) = refused {
                send(
                    page,
                    Frame::Text(failure(id, &command, "refused", &reason).to_string()),
                );
                return None;
            }

            let Some(session) = session else {
                send(
                    page,
                    Frame::Text(
                        failure(id, &command, "ended", "the debug session ended").to_string(),
                    ),
                );
                return None;
            };

            page.in_flight.insert(id, next);
            state.next_seq += 1;
            // Route before sending, so even the fastest answer finds its page.
            state.routes.insert(next, Route::Page { client, id });
            Some((next, session))
        });
        let Some((seq, session)) = routed else {
            return;
        };

        if session
            .request(seq, command.clone(), arguments)
            .await
            .is_err()
        {
            self.with(|state| {
                state.routes.remove(&seq);
                if let Some(page) = state.pages.get_mut(&client) {
                    page.in_flight.remove(&id);
                    send(
                        page,
                        Frame::Text(
                            failure(id, &command, "ended", "the debug session ended").to_string(),
                        ),
                    );
                }
            });
        }
    }

    /// Reads the view files again and tells every page, which draws again.
    pub async fn reload_views(&self) {
        let loaded = self.with(|state| {
            matches!(
                state.status,
                Status::Loaded | Status::Running | Status::Stopped
            )
        });
        let warnings = if loaded {
            match self.ask("microscope/reloadViews", json!({})).await {
                Ok(answer) => match answer.await {
                    Ok(Ok(body)) => body.get("warnings").cloned().unwrap_or_else(|| json!([])),
                    Ok(Err(message)) => json!([message]),
                    Err(_) => json!(["the debug session ended while reloading views"]),
                },
                Err(error) => json!([format!("{error:#}")]),
            }
        } else {
            json!([])
        };
        self.with(|state| {
            broadcast(state, &event(VIEWS_CHANGED, &json!({"warnings": warnings})));
        });
    }

    /// Ends the session, which stops a program it launched and detaches from
    /// one it attached to, and closes every page.
    pub async fn shutdown(&self) {
        let pump = self.with(|state| {
            state.closing = true;
            state.session = None;
            state.pages.clear();
            state.pump.take()
        });

        if let Some(pump) = pump {
            let _ = pump.await;
        }
    }
}

fn route(state: &mut State, message: Outgoing) {
    match message {
        Outgoing::Request { .. } => {}
        Outgoing::Event { event: name, body } => {
            match name {
                "stopped" => {
                    state.status = Status::Stopped;
                    state.stop = body.clone();
                }
                "continued" => {
                    state.status = Status::Running;
                    state.stop = Value::Null;
                }
                // A core dump's process never runs; it stays stopped at its signal.
                "process" => {
                    state.process = body.clone();
                    if body.get("coreDump") != Some(&Value::Bool(true)) {
                        state.status = Status::Running;
                        state.stop = Value::Null;
                    }
                }
                "exited" | "terminated" => {
                    state.status = Status::Ended;
                    state.stop = Value::Null;
                }
                _ => {}
            }
            broadcast(state, &event(name, &body));
        }
        Outgoing::Response {
            request_seq,
            command,
            result,
            binary,
        } => {
            // DAP has no `continued` event for a continue the client asked for; its
            // answer says so. Pages that did not ask need to hear it all the same.
            if command == "continue"
                && let Ok(body) = &result
            {
                state.status = Status::Running;
                state.stop = Value::Null;
                let all = body
                    .get("allThreadsContinued")
                    .cloned()
                    .unwrap_or(Value::Bool(true));
                broadcast(
                    state,
                    &event("continued", &json!({"allThreadsContinued": all})),
                );
            }

            let Some(route) = request_seq
                .as_u64()
                .and_then(|seq| state.routes.remove(&seq))
            else {
                return;
            };

            match route {
                // Pages that joined before this have a hello without them.
                Route::Capabilities => {
                    if let Ok(capabilities) = result {
                        state.capabilities = capabilities;
                        let body = json!({"capabilities": state.capabilities});
                        broadcast(state, &event("capabilities", &body));
                    }
                }
                Route::Hub(answer) => {
                    let result = result.map_err(|error| text(&error));
                    // A launch's answer outlives the hub's wait for it.
                    if let Err(Err(message)) = answer.send(result) {
                        let notice = json!({"level": "error", "message": message});
                        broadcast(state, &event("microscope/notice", &notice));
                    }
                }
                Route::Page { client, id } => {
                    let Some(page) = state.pages.get_mut(&client) else {
                        return;
                    };
                    page.in_flight.remove(&id);
                    respond(page, id, &command, result, binary);
                }
            }
        }
    }
}

/// Sends a page its answer. Bulk bytes go first in a binary frame, so a page
/// has them by the time it reads the response that names them.
fn respond(
    page: &mut Page,
    id: u32,
    command: &str,
    result: Result<Value, ErrorBody>,
    binary: Option<Binary>,
) {
    let response = match result {
        Ok(body) => {
            let field = binary.map(|Binary { field, bytes }| {
                let mut frame = Vec::with_capacity(4 + bytes.len());
                frame.extend_from_slice(&id.to_le_bytes());
                frame.extend_from_slice(&bytes);
                send(page, Frame::Binary(frame));
                field
            });
            success(id, command, &body, field)
        }
        Err(error) => failure(id, command, &error.short, &text(&error)),
    };
    send(page, Frame::Text(response.to_string()));
}

fn join(
    state: &mut State,
    role: Role,
    links: Value,
    version: &str,
    frames: mpsc::Sender<Frame>,
) -> u64 {
    let client = state.next_client;
    state.next_client += 1;
    let mut page = Page {
        role,
        frames,
        in_flight: BTreeMap::new(),
    };
    let hello = hello(client, role, version, state, links);
    send(&mut page, Frame::Text(hello.to_string()));
    state.pages.insert(client, page);
    presence(
        state,
        Some(client),
        &format!("{} {client} joined", name(role)),
    );
    client
}

fn hello(client: u64, role: Role, version: &str, state: &State, links: Value) -> Value {
    json!({
        "type": "hello",
        "sessionKey":state.session_key,
        "client": client,
        "role": role,
        "version": version,
        "capabilities": state.capabilities,
        "status": state.status,
        "stop": state.stop,
        "process": state.process,
        "breakpoints": state.breakpoints,
        "links": if role == Role::Control { links } else { Value::Null },
    })
}

fn leave(state: &mut State, client: u64) {
    if let Some(page) = state.pages.remove(&client) {
        forget(state, &page);
        let notice = format!("{} {client} left", name(page.role));
        presence(state, Some(client), &notice);
    }
}

/// A removed page will never read its answers, so let the session skip work
/// it has not started.
fn forget(state: &mut State, page: &Page) {
    for seq in page.in_flight.values() {
        if let Some(session) = &state.session {
            session.cancel(*seq);
        }
        state.routes.remove(seq);
    }
}

/// Not DAP: the views changed on disk, so drawings and values may differ now.
const VIEWS_CHANGED: &str = "microscope/viewsChanged";

/// Not DAP: a controller's page publishes its breakpoint list for the others.
const BREAKPOINTS: &str = "microscope/breakpoints";

fn share_breakpoints(state: &mut State, client: u64, id: u32, list: Value) {
    let Some(page) = state.pages.get_mut(&client) else {
        return;
    };
    if let Err(reason) = permitted(page.role, BREAKPOINTS, &list) {
        send(
            page,
            Frame::Text(failure(id, BREAKPOINTS, "refused", &reason).to_string()),
        );
        return;
    }
    send(
        page,
        Frame::Text(success(id, BREAKPOINTS, &json!({}), None).to_string()),
    );
    state.breakpoints = list;
    let body = json!({"client": client, "breakpoints": state.breakpoints});
    broadcast(state, &event(BREAKPOINTS, &body));
}

fn initialize() -> Value {
    json!({
        "clientID": "microscope-web",
        "clientName": "microscope web",
        "adapterID": "microscope",
        "pathFormat": "path",
        "linesStartAt1": true,
        "columnsStartAt1": true,
        "supportsVariableType": true,
        "supportsMemoryReferences": true,
        "supportsInvalidatedEvent": true,
        "supportsMemoryEvent": true,
        "supportsProgressReporting": true,
        "supportsMicroscopeDrawings": true,
        "requireExactSourcePaths":true,
    })
}

fn permitted(role: Role, command: &str, arguments: &Value) -> Result<(), String> {
    if command == "initialize" {
        return Err("microscope web initializes the session itself".to_owned());
    }

    let reads = VIEWER_COMMANDS.contains(&command)
        // The console's evaluations may assign and call; the others only read.
        || (command == "evaluate" && arguments.get("context").and_then(Value::as_str) != Some("repl"));
    match role {
        Role::Control => Ok(()),
        Role::View if reads => Ok(()),
        Role::View => Err(format!(
            "a viewer cannot send {command}; it needs the link that controls the session"
        )),
    }
}

const fn name(role: Role) -> &'static str {
    match role {
        Role::Control => "Controller",
        Role::View => "Viewer",
    }
}

/// `ErrorBody` keeps its message escaped for DAP's `format`.
fn text(error: &ErrorBody) -> String {
    error.format.replace("{{", "{").replace("}}", "}")
}

fn success(id: u32, command: &str, body: &Value, binary: Option<&str>) -> Value {
    let mut response =
        json!({"type": "response", "id": id, "command": command, "success": true, "body": body});
    if let Some(field) = binary
        && let Some(response) = response.as_object_mut()
    {
        response.insert("binary".into(), field.into());
    }
    response
}

pub(super) fn failure(id: u32, command: &str, code: &str, message: &str) -> Value {
    json!({
        "type": "response",
        "id": id,
        "command": command,
        "success": false,
        "error": code,
        "message": message,
    })
}

fn event(name: &str, body: &Value) -> Frame {
    Frame::Text(json!({"type": "event", "event": name, "body": body}).to_string())
}

/// Tells every page who is here, and what changed: `about` is the page the
/// notice is about, so that page can skip its own.
fn presence(state: &mut State, about: Option<u64>, notice: &str) {
    let viewers = state
        .pages
        .iter()
        .map(|(client, page)| json!({"client": client, "role": page.role}))
        .collect::<Vec<_>>();
    broadcast(
        state,
        &event(
            "microscope/presence",
            &json!({"pages": viewers, "notice": notice, "client": about}),
        ),
    );
}

fn broadcast(state: &mut State, frame: &Frame) {
    let Frame::Text(text) = frame else {
        return;
    };

    for page in state.pages.values_mut() {
        send(page, Frame::Text(text.clone()));
    }

    drop_lagging(state);
}

/// Queues a frame, closing the page's queue when it is full.
fn send(page: &mut Page, frame: Frame) {
    if page.frames.try_send(frame).is_err() {
        let (closed, _) = mpsc::channel(1);
        page.frames = closed;
    }
}

fn drop_lagging(state: &mut State) {
    let lagging = state
        .pages
        .iter()
        .filter(|(_, page)| page.frames.is_closed())
        .map(|(client, _)| *client)
        .collect::<Vec<_>>();
    for client in &lagging {
        if let Some(page) = state.pages.remove(client) {
            forget(state, &page);
        }
    }
    if !lagging.is_empty() {
        presence(
            state,
            None,
            "A page fell too far behind and was disconnected",
        );
    }
}

#[cfg(test)]
mod tests {
    use std::fmt::Write as _;

    use super::*;

    /// The frames the page's client (web/src/debugger/protocol.ts) reads in its own test.
    fn contract() -> Value {
        serde_json::from_str(include_str!(
            "../../../../web/test/fixtures/debugger-protocol.json"
        ))
        .expect("the fixture is JSON")
    }

    fn state() -> State {
        State {
            session: None,
            pump: None,
            closing: false,
            next_seq: 1,
            routes: BTreeMap::new(),
            pages: BTreeMap::new(),
            next_client: 3,
            session_key: "test-session".to_owned(),
            capabilities: Value::Null,
            status: Status::Idle,
            stop: Value::Null,
            process: Value::Null,
            breakpoints: Value::Null,
            views: None,
        }
    }

    fn texts(frames: &mut mpsc::Receiver<Frame>) -> Vec<Value> {
        let mut texts = Vec::new();
        while let Ok(frame) = frames.try_recv() {
            let Frame::Text(text) = frame else {
                panic!("a binary frame among the text ones");
            };
            texts.push(serde_json::from_str(&text).expect("JSON"));
        }
        texts
    }

    #[test]
    fn the_hub_sends_exactly_the_frames_the_page_expects() {
        let contract = contract();
        let server = &contract["server"];
        let mut state = state();
        state.capabilities = json!({"supportsReadMemoryRequest": true});
        state.status = Status::Stopped;
        state.stop = json!({"reason": "breakpoint", "threadId": 1});
        state.process = server["hello"]["process"].clone();
        state.breakpoints = server["hello"]["breakpoints"].clone();
        let links = server["hello"]["links"].clone();

        let (sender, mut control) = mpsc::channel(QUEUE);
        assert_eq!(
            join(&mut state, Role::Control, links.clone(), "0.1.0", sender),
            3
        );
        let mut seen = texts(&mut control);
        assert_eq!(seen.remove(0), server["hello"]);

        state.capabilities = Value::Null;
        state.status = Status::Idle;
        state.stop = Value::Null;
        state.process = Value::Null;
        state.breakpoints = Value::Null;
        let (sender, mut viewer) = mpsc::channel(QUEUE);
        join(&mut state, Role::View, links, "0.1.0", sender);
        assert_eq!(texts(&mut viewer)[0], server["viewerHello"]);
        assert_eq!(texts(&mut control), [server["presence"].clone()]);

        let page = state.pages.get_mut(&3).expect("the controller");
        respond(
            page,
            7,
            "threads",
            Ok(json!({"threads": [{"id": 1, "name": "main"}]})),
            None,
        );
        let error = ErrorBody {
            short: "notStopped".to_owned(),
            ..ErrorBody::new("the program is running; {braces} stay as written")
        };
        respond(page, 8, "evaluate", Err(error), None);
        assert_eq!(
            texts(&mut control),
            [server["success"].clone(), server["failure"].clone()]
        );

        let bytes = 0x1122_3344_5566_7788_u64.to_le_bytes().to_vec();
        let binary = Some(Binary {
            field: "data",
            bytes,
        });
        respond(
            page,
            u32::MAX,
            "readMemory",
            Ok(json!({"address": "0x1000"})),
            binary,
        );
        let Ok(Frame::Binary(frame)) = control.try_recv() else {
            panic!("the bytes come first");
        };
        let hex = frame.iter().fold(String::new(), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        });
        assert_eq!(hex, contract["binaryFrame"]["hex"]);
        assert_eq!(texts(&mut control), [server["successWithBytes"].clone()]);

        let Frame::Text(stopped) = event("stopped", &json!({"reason": "step", "threadId": 1}))
        else {
            panic!("events are text");
        };
        assert_eq!(
            serde_json::from_str::<Value>(&stopped).expect("JSON"),
            server["event"]
        );
    }

    #[test]
    fn a_page_that_joins_before_initialize_answers_hears_the_capabilities() {
        let mut state = state();
        let (sender, mut page) = mpsc::channel(QUEUE);
        join(&mut state, Role::Control, Value::Null, "0.1.0", sender);
        let hello = texts(&mut page).remove(0);
        assert_eq!(hello["capabilities"], Value::Null);

        state.routes.insert(1, Route::Capabilities);
        let capabilities = json!({"supportsReadMemoryRequest": true});
        route(
            &mut state,
            Outgoing::Response {
                request_seq: 1.into(),
                command: "initialize".to_owned(),
                result: Ok(capabilities.clone()),
                binary: None,
            },
        );
        assert_eq!(
            texts(&mut page),
            [
                json!({"type": "event", "event": "capabilities", "body": {"capabilities": capabilities}})
            ]
        );
    }

    #[test]
    fn a_page_dropped_for_lagging_leaves_no_routes_behind() {
        let mut state = state();
        let (sender, page) = mpsc::channel(QUEUE);
        let client = join(&mut state, Role::Control, Value::Null, "0.1.0", sender);
        state
            .pages
            .get_mut(&client)
            .expect("the page")
            .in_flight
            .insert(5, 42);
        state.routes.insert(42, Route::Page { client, id: 5 });
        drop(page);

        drop_lagging(&mut state);
        assert!(state.pages.is_empty());
        assert!(state.routes.is_empty(), "the route outlived its page");
    }

    #[test]
    fn the_hub_reads_what_the_page_sends() {
        let contract = contract();
        let request = serde_json::from_value::<FromPage>(contract["page"]["request"].clone());
        assert!(
            matches!(
                &request,
                Ok(FromPage::Request { id: 9, command, arguments })
                    if command == "readMemory" && arguments["count"] == 8
            ),
            "{request:?}"
        );
        let cancel = serde_json::from_value::<FromPage>(contract["page"]["cancel"].clone());
        assert!(
            matches!(cancel, Ok(FromPage::Cancel { id: 9 })),
            "{cancel:?}"
        );

        for wrong in [
            json!({"type": "request", "id": -1, "command": "threads"}),
            json!({"type": "request", "id": 4_294_967_296_u64, "command": "threads"}),
            json!({"type": "request", "command": "threads"}),
            json!({"type": "cancel"}),
            json!({"type": "event", "event": "x"}),
        ] {
            assert!(
                serde_json::from_value::<FromPage>(wrong.clone()).is_err(),
                "{wrong}"
            );
        }
    }

    #[test]
    fn viewers_read_and_controllers_do_anything_but_initialize() {
        let repl = json!({"context": "repl"});
        let watch = json!({"context": "watch"});
        for command in [
            "continue",
            "setVariable",
            "writeMemory",
            "launch",
            "disconnect",
        ] {
            assert!(
                permitted(Role::View, command, &json!({})).is_err(),
                "{command}"
            );
            assert!(
                permitted(Role::Control, command, &json!({})).is_ok(),
                "{command}"
            );
        }
        assert!(permitted(Role::View, "evaluate", &repl).is_err());
        assert!(permitted(Role::View, "evaluate", &watch).is_ok());
        assert!(permitted(Role::View, "evaluate", &json!({})).is_ok());
        assert!(permitted(Role::View, "readMemory", &json!({})).is_ok());
        assert!(permitted(Role::Control, "initialize", &json!({})).is_err());
        assert!(permitted(Role::View, "initialize", &json!({})).is_err());
    }

    #[tokio::test]
    async fn a_page_is_answered_while_its_launch_loads() {
        let (session, mut inbox) = Embedded::stalled();
        let mut initial = state();
        initial.session = Some(session);
        let hub = Hub(Arc::new(Mutex::new(initial)));

        let (client, mut frames) = hub.join(Role::Control, Value::Null, "0.1.0");
        assert_eq!(texts(&mut frames)[0]["type"], "hello");

        // `launch` spawns its load so `receive` returns while the session has not answered yet.
        hub.receive(
            client,
            FromPage::Request {
                id: 1,
                command: "launch".to_owned(),
                arguments: json!({"program": "slow"}),
            },
        )
        .await;
        hub.receive(
            client,
            FromPage::Request {
                id: 2,
                command: BREAKPOINTS.to_owned(),
                arguments: json!({"functions": []}),
            },
        )
        .await;

        let answered = texts(&mut frames);
        let responses: Vec<_> = answered
            .iter()
            .filter(|message| message["type"] == "response")
            .collect();
        assert_eq!(responses.len(), 1, "{answered:?}");
        assert_eq!(responses[0]["id"], 2);
        assert_eq!(responses[0]["success"], true);

        let Some(crate::dap::Inbound::Request { command, .. }) = inbox.recv().await else {
            panic!("expected launch request");
        };
        assert_eq!(command, "launch");

        let Some(crate::dap::Inbound::Request { seq, command, .. }) = inbox.recv().await else {
            panic!("expected cancel probe");
        };
        assert_eq!(command, "cancel");

        hub.with(|state| {
            route(
                state,
                Outgoing::Response {
                    request_seq: seq,
                    command,
                    result: Ok(json!({})),
                    binary: None,
                },
            );
        });

        let mut loaded = None;
        let mut launched = None;
        while loaded.is_none() || launched.is_none() {
            let Some(Frame::Text(text)) = frames.recv().await else {
                panic!("expected text frame");
            };
            let message: Value = serde_json::from_str(&text).expect("JSON");
            match message["type"].as_str() {
                Some("event") if message["event"] == "microscope/status" => loaded = Some(message),
                Some("response") if message["id"] == 1 => launched = Some(message),
                _ => {}
            }
        }
        assert_eq!(loaded.expect("status")["body"]["status"], "loaded");
        assert_eq!(launched.expect("launch")["success"], true);
    }
}
