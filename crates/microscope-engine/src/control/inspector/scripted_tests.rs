use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tungstenite::{Message, WebSocket};

use super::super::cdp::{Incoming, Session};
use super::InspectorMessage;
use crate::backend::ControllerMessage;
use crate::protocol::{BreakpointSpec, DebuggerEvent, StopReason};
use crate::target::fake::{
    FlatUnwindInfo, ScriptedRuntime, WatchHarness, scripted_runtime, watch_harness,
};
use crate::{Breakpoint, ImageAddress, RuntimeId};
use microscope_lang_node::inspector_protocol as cdp;

const DEADLINE: Duration = Duration::from_secs(5);

/// How many searches begin when an isolate connects.
const LOADERS: usize = cdp::LOADERS.len();

const HOOK: u64 = 0x50;

#[derive(Debug, Clone)]
pub(super) struct Request {
    pub(super) session: Vec<String>,
    id: u64,
    pub(super) method: String,
    pub(super) params: Value,
}

impl Request {
    pub(super) fn named(&self) -> String {
        match self.session.as_slice() {
            [] => self.method.clone(),
            path => format!("{} {}", path.join("/"), self.method),
        }
    }
}

enum Command {
    Send(Value),
    Close,
}

pub(super) struct FakeInspector {
    pub(super) address: SocketAddr,
    requests: mpsc::Receiver<Request>,

    read: Arc<AtomicU64>,
    commands: mpsc::Sender<Command>,
    gone: mpsc::Receiver<()>,
}

impl FakeInspector {
    pub(super) fn start() -> Self {
        Self::lagging(Duration::ZERO)
    }

    pub(super) fn lagging(lag: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("local address");
        let (request_sender, requests) = mpsc::channel();
        let (commands, command_receiver) = mpsc::channel();
        let (gone_sender, gone) = mpsc::channel();
        let read = Arc::new(AtomicU64::new(0));
        let last_read = Arc::clone(&read);
        thread::spawn(move || {
            if let Some(socket) = accept(&listener, lag) {
                thread::sleep(lag); // sleep-ok: race
                serve(socket, &request_sender, &command_receiver, &last_read);
            }
            let _ = gone_sender.send(());
        });
        Self {
            address,
            requests,
            read,
            commands,
            gone,
        }
    }

    pub(super) fn last_read(&self) -> u64 {
        self.read.load(Ordering::Acquire)
    }

    fn request(&self) -> Request {
        self.requests
            .recv_timeout(DEADLINE)
            .expect("a request from the controller")
    }

    pub(super) fn methods(&self) -> Vec<String> {
        self.requests
            .try_iter()
            .map(|request| request.method)
            .collect()
    }

    fn send(&self, session: &[String], mut message: Value) {
        for worker in session.iter().rev() {
            message = json!({
                "method": "NodeWorker.receivedMessageFromWorker",
                "params": {"sessionId": worker, "message": message.to_string()},
            });
        }
        self.commands
            .send(Command::Send(message))
            .expect("the fake inspector runs");
    }

    pub(super) fn reply(&self, request: &Request, result: Value) {
        let mut message = json!({"id": request.id});
        message["result"] = result;
        self.send(&request.session, message);
    }

    pub(super) fn refuse(&self, request: &Request) {
        let error = json!({"code": -32000, "message": "refused"});
        self.send(&request.session, json!({"id": request.id, "error": error}));
    }

    pub(super) fn event(&self, session: &[&str], method: &str, params: Value) {
        let session = session.iter().map(|&id| id.to_owned()).collect::<Vec<_>>();
        let mut message = json!({"method": method});
        message["params"] = params;
        self.send(&session, message);
    }

    pub(super) fn close(&self) {
        self.commands
            .send(Command::Close)
            .expect("the fake inspector runs");
    }

    fn wait_gone(&self) {
        self.gone
            .recv_timeout(DEADLINE)
            .expect("the controller closes the connection");
    }
}

fn accept(listener: &TcpListener, lag: Duration) -> Option<WebSocket<TcpStream>> {
    listener.set_nonblocking(true).ok()?;
    let started = Instant::now();
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if started.elapsed() > DEADLINE * 4 {
                    return None;
                }
                thread::sleep(Duration::from_millis(1)); // sleep-ok: poll
            }
            Err(_) => return None,
        }
    };
    stream.set_nonblocking(false).ok()?;
    thread::sleep(lag); // sleep-ok: race
    let socket = tungstenite::accept(stream).ok()?;
    socket
        .get_ref()
        .set_read_timeout(Some(Duration::from_millis(2)))
        .ok()?;
    Some(socket)
}

fn serve(
    mut socket: WebSocket<TcpStream>,
    requests: &mpsc::Sender<Request>,
    commands: &mpsc::Receiver<Command>,
    read: &AtomicU64,
) {
    loop {
        loop {
            match commands.try_recv() {
                Ok(Command::Send(message)) => {
                    if socket.send(Message::text(message.to_string())).is_err() {
                        return;
                    }
                }
                Ok(Command::Close) => {
                    let _ = socket.close(None);
                    let _ = socket.flush();
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        match socket.read() {
            Ok(Message::Text(text)) => {
                let message: Value = serde_json::from_str(text.as_str()).expect("a JSON request");
                let id = message["id"].as_u64().expect("a request id");
                let _ = requests.send(untunnel(message));
                read.store(id, Ordering::Release);
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return,
        }
    }
}

fn untunnel(mut message: Value) -> Request {
    let mut session = Vec::new();
    while message["method"] == "NodeWorker.sendMessageToWorker" {
        let params = &message["params"];
        session.push(params["sessionId"].as_str().expect("a worker").to_owned());
        message = serde_json::from_str(params["message"].as_str().expect("a tunneled message"))
            .expect("a JSON tunneled message");
    }
    Request {
        session,
        id: message["id"].as_u64().expect("a request id"),
        method: message["method"].as_str().expect("a method").to_owned(),
        params: message["params"].clone(),
    }
}

pub(super) struct Scripted {
    pub(super) harness: WatchHarness,
    pub(super) inspector: FakeInspector,
    runtime: RuntimeId,
    _model: Arc<ScriptedRuntime>,
}

impl Scripted {
    /// Connects to a Node that lacks the loader's functions.
    fn connected(threads: i32) -> Self {
        let mut scripted = Self::connecting(threads);
        assert_eq!(scripted.pump(), Incoming::Connected);
        scripted.lack_loader();
        scripted
    }

    fn lack_loader(&mut self) {
        let sent = self.sent();
        let search = sent
            .iter()
            .find(|request| request.method == cdp::EVALUATE)
            .expect("a search for the loader");
        self.inspector.reply(search, json!({}));
        self.pump_reply();
    }

    pub(super) fn connecting(threads: i32) -> Self {
        let mut harness = watch_harness(threads);
        harness.controller.modules.main.unwind = Arc::new(FlatUnwindInfo);
        let model = scripted_runtime(
            &harness,
            ScriptedRuntime::inspected(ImageAddress::new(HOOK)),
        );
        let inferior = harness.controller.session.inferior().expect("inferior");
        let runtime = crate::inspect::runtimes::runtimes(
            &harness.controller.target_view(),
            &harness.controller.process_view(inferior),
        )[0]
        .id;
        let mut scripted = Self {
            harness,
            inspector: FakeInspector::start(),
            runtime,
            _model: model,
        };
        scripted.open();
        scripted
    }

    fn open(&mut self) {
        let server = super::Server {
            target: "0f2b5c1e-uuid".into(),
            address: self.inspector.address,
        };
        super::open_connection(&mut self.harness.controller, self.runtime, server);
    }

    pub(super) fn record(&mut self) -> &mut super::Inspector {
        let runtime = self.runtime;
        self.harness
            .controller
            .session
            .inferior_mut()
            .expect("inferior")
            .runtimes
            .inspectors
            .records
            .entry(runtime)
            .or_default()
    }

    fn message(&self) -> InspectorMessage {
        let started = Instant::now();
        loop {
            match self
                .harness
                .controller
                .inbox
                .messages
                .borrow_mut()
                .try_recv()
            {
                Ok(ControllerMessage::Inspector(message)) => return message,
                Ok(_) => panic!("a controller message that is not the inspector's"),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    assert!(started.elapsed() < DEADLINE, "no inspector message came");
                    thread::sleep(Duration::from_millis(1)); // sleep-ok: poll
                }
                Err(error) => panic!("the controller's queue failed: {error}"),
            }
        }
    }

    pub(super) fn pump(&mut self) -> Incoming {
        let message = self.message();
        let incoming = message.incoming.clone();
        assert!(
            self.harness
                .controller
                .handle_message(ControllerMessage::Inspector(message)),
            "the controller ends"
        );
        incoming
    }

    pub(super) fn pump_event(&mut self, method: &str) {
        let incoming = self.pump();
        assert!(
            matches!(&incoming, Incoming::Event { method: sent, .. } if &**sent == method),
            "expected {method}, got {incoming:?}"
        );
    }

    pub(super) fn pump_reply(&mut self) {
        let incoming = self.pump();
        assert!(
            matches!(incoming, Incoming::Reply { .. }),
            "expected a reply, got {incoming:?}"
        );
    }

    fn pump_closed(&mut self) -> Incoming {
        loop {
            let incoming = self.pump();
            if matches!(incoming, Incoming::Closed { .. }) {
                return incoming;
            }
        }
    }

    pub(super) fn sent(&mut self) -> Vec<Request> {
        let link = self.record().status.link().expect("a connection");
        link.connection
            .send(&Session::main(), "Test.marker", json!({}))
            .expect("the marker is sent");
        std::iter::from_fn(|| Some(self.inspector.request()))
            .take_while(|request| request.method != "Test.marker")
            .collect()
    }

    pub(super) fn sent_names(&mut self) -> Vec<String> {
        self.sent().iter().map(Request::named).collect()
    }

    pub(super) fn add_line(
        &mut self,
        path: &str,
        line: u64,
        options: crate::BreakpointOptions,
    ) -> Breakpoint {
        let spec = BreakpointSpec::Source {
            path: path.into(),
            line: crate::LineNumber::new(line).expect("a line"),
        };
        self.add(spec, options)
    }

    pub(super) fn add(
        &mut self,
        spec: BreakpointSpec,
        options: crate::BreakpointOptions,
    ) -> Breakpoint {
        self.harness
            .edit(|reply| super::super::Edit::AddBreakpoint {
                spec,
                options: Box::new(options),
                reply,
            })
            .try_recv()
            .expect("a reply")
            .expect("added")
    }

    fn arm_line(&mut self, path: &str, line: u64, id: &str) -> Breakpoint {
        self.arm_line_with(path, line, id, crate::BreakpointOptions::default())
    }

    fn arm_line_with(
        &mut self,
        path: &str,
        line: u64,
        id: &str,
        options: crate::BreakpointOptions,
    ) -> Breakpoint {
        let breakpoint = self.add_line(path, line, options);
        for request in self.sent() {
            if request.method != cdp::SET_BREAKPOINT {
                continue;
            }
            let placed = if request.params["lineNumber"] == 0 {
                json!({"breakpointId": format!("sentinel-{}", request.id), "locations": []})
            } else {
                let location = json!({"scriptId": "7", "lineNumber": line - 1, "columnNumber": 4});
                json!({"breakpointId": id, "locations": [location]})
            };
            self.inspector.reply(&request, placed);
            self.pump_reply();
        }
        breakpoint
    }

    fn pending(&self) -> Option<Arc<str>> {
        let snapshot = self.harness.controller.snapshot();
        snapshot.breakpoints[0]
            .pending_locations
            .first()
            .map(|pending| Arc::clone(&pending.reason))
    }

    fn actions(&self) -> Vec<String> {
        self.harness.trace().take_action_strings()
    }

    pub(super) fn main(&self) -> crate::ThreadId {
        self.harness.threads[0]
    }

    fn resume(&mut self) {
        self.harness.resume().expect("continue");
    }

    pub(super) fn stops(&mut self) -> Vec<(crate::ThreadId, StopReason)> {
        self.harness
            .published()
            .into_iter()
            .filter_map(|event| match event {
                DebuggerEvent::InferiorStopped {
                    thread_id, reason, ..
                } => Some((thread_id, reason)),
                _ => None,
            })
            .collect()
    }
}

pub(super) fn paused(reason: &str, hits: &[&str], depth: u64) -> Value {
    let frames = (0..depth)
        .map(|index| {
            json!({
                "callFrameId": index.to_string(),
                "location": {"scriptId": "7", "lineNumber": 2 + index, "columnNumber": 4},
                "scopeChain": [],
            })
        })
        .collect::<Vec<_>>();
    json!({"reason": reason, "hitBreakpoints": hits, "callFrames": frames})
}

#[test]
fn removing_a_breakpoint_before_v8_answers_removes_its_late_placements() {
    let mut scripted = Scripted::connected(1);
    scripted.sent();
    let breakpoint = scripted.add_line("app.scripted", 3, crate::BreakpointOptions::default());
    let requests = scripted.sent();
    let placements = requests
        .iter()
        .filter(|request| request.method == cdp::SET_BREAKPOINT)
        .collect::<Vec<_>>();
    assert_eq!(
        placements.len(),
        2,
        "the sentinel and the user's breakpoint"
    );
    scripted
        .harness
        .edit(|reply| super::super::Edit::RemoveBreakpoint {
            id: breakpoint.id,
            reply,
        })
        .try_recv()
        .expect("a reply")
        .expect("removed");
    scripted.sent();
    for request in placements {
        let id = format!("late-{}", request.id);
        scripted
            .inspector
            .reply(request, json!({"breakpointId": id, "locations": []}));
        scripted.pump_reply();
        let removed = scripted.sent();
        assert!(
            removed.iter().any(|request| {
                request.method == cdp::REMOVE_BREAKPOINT && request.params["breakpointId"] == id
            }),
            "the withdrawn placement {id} remains in V8: {removed:?}"
        );
    }
}

fn managed_hit(breakpoint: &Breakpoint, count: u64) -> StopReason {
    StopReason::Breakpoint {
        address: None,
        hits: Arc::from([crate::BreakpointHit {
            breakpoint: breakpoint.id,
            hit_count: count,
        }]),
    }
}

const TRAP: u64 = 0x40;

fn pause_beside_a_native_trap(v8_first: bool) {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    let managed = scripted.arm_line("app.scripted", 3, "app");
    let native = scripted.harness.add_breakpoint(TRAP);
    let (main, other) = (scripted.main(), scripted.harness.threads[1]);
    scripted.harness.start_continue();
    scripted.actions();

    let pause = |scripted: &mut Scripted| {
        scripted
            .inspector
            .event(&[], cdp::PAUSED, paused("other", &["app"], 1));
        scripted.pump_event(cdp::PAUSED);
    };
    if v8_first {
        pause(&mut scripted);
        let actions = scripted.actions();
        assert!(
            actions.contains(&format!("request_stop {other}")),
            "{actions:?}"
        );
        scripted
            .harness
            .hit_at(other, TRAP)
            .expect("the native trap");
    } else {
        scripted
            .harness
            .hit_at(other, TRAP)
            .expect("the native trap");
        let actions = scripted.actions();
        assert!(
            actions.contains(&format!("request_stop {main}")),
            "{actions:?}"
        );
        pause(&mut scripted);
    }
    scripted.harness.settle_requested_stops();
    let native_hit = StopReason::Breakpoint {
        address: Some(crate::VirtualAddress::new(TRAP)),
        hits: Arc::from([crate::BreakpointHit {
            breakpoint: native.id,
            hit_count: 1,
        }]),
    };
    assert_eq!(
        scripted.stops(),
        [(super::super::debug_thread_id(other), native_hit)]
    );
    assert_eq!(scripted.sent_names(), Vec::<String>::new());

    scripted.resume();
    scripted
        .harness
        .finish_step(other)
        .expect("the repair step");
    let actions = scripted.actions();
    assert!(
        actions.contains(&format!("request_stop {main}")),
        "{actions:?}"
    );
    assert_eq!(
        scripted.sent_names(),
        Vec::<String>::new(),
        "the unpublished pause stays held"
    );
    scripted.harness.settle_requested_stops();
    assert_eq!(
        scripted.stops(),
        [(
            super::super::debug_thread_id(main),
            managed_hit(&managed, 1)
        )],
        "the held pause stops on its own, its hit counted once"
    );

    scripted.resume();
    assert_eq!(scripted.sent_names(), [cdp::RESUME]);
    assert_eq!(scripted.stops(), []);
}

#[test]
fn a_v8_pause_then_a_native_trap_in_one_all_stop_publish_one_each() {
    pause_beside_a_native_trap(true);
}

#[test]
fn a_native_trap_then_a_v8_pause_in_one_all_stop_publish_one_each() {
    pause_beside_a_native_trap(false);
}

#[test]
fn an_interrupt_answered_by_a_breakpoint_stop_ends_with_it() {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    let managed = scripted.arm_line("app.scripted", 3, "app");
    scripted.harness.start_continue();
    scripted.actions();

    let mut pause = paused("other", &["app"], 1);
    pause["callFrames"][0]["scopeChain"] =
        json!([{"type": "local", "object": {"objectId": "scope"}}]);
    scripted.inspector.event(&[], cdp::PAUSED, pause);
    scripted.pump_event(cdp::PAUSED);
    let listing = scripted.sent();
    let process = crate::ProcessId::new(scripted.main().get());
    super::super::run_control::begin_pause(&mut scripted.harness.controller, process)
        .expect("the pause begins");
    assert_eq!(scripted.sent_names(), [cdp::PAUSE]);

    scripted.inspector.reply(&listing[0], json!({"result": []}));
    scripted.pump_reply();
    scripted.harness.settle_requested_stops();
    assert_eq!(
        scripted.stops(),
        [(
            super::super::debug_thread_id(scripted.main()),
            managed_hit(&managed, 1)
        )]
    );

    scripted.resume();
    scripted.actions();
    super::interrupts::interrupt_expired(
        &mut scripted.harness.controller,
        Instant::now() + Duration::from_secs(1),
    )
    .expect("the deadline is looked at");
    assert_eq!(
        scripted.actions(),
        Vec::<String>::new(),
        "the interrupt ended with the stop that answered it"
    );
}

#[test]
fn callers_are_listed_only_for_a_hit_that_stops() {
    let mut scripted = Scripted::connected(1);
    scripted.sent();
    let second = crate::BreakpointOptions {
        hit_condition: Some("==2".parse().expect("a hit condition")),
        ..Default::default()
    };
    let managed = scripted.arm_line_with("app.scripted", 3, "app", second);
    scripted.harness.start_continue();

    let mut pause = paused("other", &["app"], 2);
    for (frame, scope) in ["inner", "outer"].into_iter().enumerate() {
        pause["callFrames"][frame]["scopeChain"] =
            json!([{"type": "local", "object": {"objectId": scope}}]);
    }
    let hit = |scripted: &mut Scripted| {
        scripted.inspector.event(&[], cdp::PAUSED, pause.clone());
        scripted.pump_event(cdp::PAUSED);
        let listing = scripted.sent();
        assert_eq!(listing.len(), 1);
        assert_eq!(listing[0].params["objectId"], "inner");
        scripted.inspector.reply(&listing[0], json!({"result": []}));
        scripted.pump_reply();
        scripted.harness.settle_requested_stops();
    };

    hit(&mut scripted);
    assert_eq!(scripted.sent_names(), [cdp::RESUME]);

    hit(&mut scripted);
    let listing = scripted.sent();
    assert_eq!(listing.len(), 1);
    assert_eq!(listing[0].params["objectId"], "outer");
    assert_eq!(scripted.stops(), []);

    scripted.inspector.reply(&listing[0], json!({"result": []}));
    scripted.pump_reply();
    scripted.harness.settle_requested_stops();
    let main = super::super::debug_thread_id(scripted.main());
    assert_eq!(scripted.stops(), [(main, managed_hit(&managed, 2))]);
}

#[test]
fn a_pause_at_an_unknown_breakpoint_resumes_unseen() {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    scripted.arm_line("app.scripted", 3, "app");
    scripted.harness.start_continue();
    scripted.actions();

    scripted
        .inspector
        .event(&[], cdp::PAUSED, paused("other", &["not-microscopes"], 1));
    scripted.pump_event(cdp::PAUSED);
    let actions = scripted.actions();
    assert!(
        actions
            .iter()
            .any(|action| action.starts_with("request_stop")),
        "the pause is judged at an internal stop: {actions:?}"
    );
    scripted.harness.settle_requested_stops();
    assert_eq!(scripted.stops(), []);
    assert_eq!(scripted.sent_names(), [cdp::RESUME]);
    let actions = scripted.actions();
    for pid in scripted.harness.threads.clone() {
        assert!(
            actions.contains(&format!("continue {pid} None")),
            "{actions:?}"
        );
    }
}

#[test]
fn a_sentinel_that_keeps_pausing_in_a_script_leaves_it_out() {
    let mut scripted = Scripted::connected(1);
    scripted.sent();
    scripted.arm_line("app.scripted", 3, "app");
    let isolate = &scripted.record().status.isolates()[&Session::main()];
    let sentinel = isolate.sentinel.as_ref().expect("a sentinel");
    let sentinel = sentinel.placement.id.clone().expect("V8's name for it");
    let script = json!({"scriptId": "7", "url": "file:///srv/hot.mjs"});
    scripted.inspector.event(&[], cdp::SCRIPT_PARSED, script);
    scripted.pump_event(cdp::SCRIPT_PARSED);

    let pause = paused("other", &[&sentinel], 1);
    for _ in 0..=super::pauses::REPEATED_PAUSES {
        scripted.inspector.event(&[], cdp::PAUSED, pause.clone());
        scripted.pump_event(cdp::PAUSED);
    }

    let mut sent = scripted.sent();
    let moved = sent.split_off(super::pauses::REPEATED_PAUSES);
    assert!(sent.iter().all(|request| request.method == cdp::RESUME));
    assert_eq!(
        moved.iter().map(Request::named).collect::<Vec<_>>(),
        [cdp::REMOVE_BREAKPOINT, cdp::SET_BREAKPOINT, cdp::RESUME]
    );
    assert_eq!(moved[0].params["breakpointId"], *sentinel);
    let pattern = moved[1].params["urlRegex"].as_str().expect("a pattern");
    assert!(pattern.contains(r"\/srv\/hot\.mjs"), "{pattern}");
}

fn interrupt_unanswered(scripted: &mut Scripted) {
    scripted.harness.start_continue();
    scripted.actions();
    let before = Instant::now();
    let process = crate::ProcessId::new(scripted.main().get());
    super::super::run_control::begin_pause(&mut scripted.harness.controller, process)
        .expect("the pause begins");
    assert_eq!(scripted.sent_names(), [cdp::PAUSE]);
    assert_eq!(scripted.actions(), Vec::<String>::new());

    super::interrupts::interrupt_expired(&mut scripted.harness.controller, before)
        .expect("too early to expire");
    assert_eq!(scripted.actions(), Vec::<String>::new(), "V8 has time yet");
    super::interrupts::interrupt_expired(
        &mut scripted.harness.controller,
        Instant::now() + Duration::from_secs(1),
    )
    .expect("the interrupt expires");
    let actions = scripted.actions();
    for pid in scripted.harness.threads.clone() {
        assert!(
            actions.contains(&format!("request_stop {pid}")),
            "{actions:?}"
        );
    }
    scripted.harness.settle_requested_stops();
    assert_eq!(
        scripted.stops(),
        [(
            super::super::debug_thread_id(scripted.main()),
            StopReason::Pause
        )]
    );
    scripted.actions();
}

#[test]
fn an_interrupt_during_an_internal_stop_still_waits_for_v8() {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    scripted.harness.start_continue();
    super::super::internal_stops::queue_internal_edit(
        &mut scripted.harness.controller,
        super::super::Edit::RefreshModules,
    )
    .expect("the internal stop begins");
    let process = crate::ProcessId::new(scripted.main().get());
    super::super::run_control::begin_pause(&mut scripted.harness.controller, process)
        .expect("the interrupt begins");
    scripted.harness.settle_requested_stops();
    assert_eq!(
        scripted.stops(),
        [],
        "V8 has not answered the interrupt yet"
    );

    scripted
        .inspector
        .event(&[], cdp::PAUSED, paused("other", &[], 1));
    scripted.pump_event(cdp::PAUSED);
    scripted.harness.settle_requested_stops();
    assert_eq!(
        scripted.stops(),
        [(
            super::super::debug_thread_id(scripted.main()),
            StopReason::Pause
        )]
    );
}

#[test]
fn an_unanswered_interrupt_stops_natively_and_absorbs_its_late_pause() {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    interrupt_unanswered(&mut scripted);

    scripted.resume();
    assert_eq!(scripted.sent_names(), Vec::<String>::new());
    scripted.actions();
    scripted
        .inspector
        .event(&[], cdp::PAUSED, paused("other", &[], 1));
    scripted.pump_event(cdp::PAUSED);
    scripted.harness.settle_requested_stops();
    assert_eq!(scripted.stops(), [], "the late pause is absorbed");
    assert_eq!(scripted.sent_names(), [cdp::RESUME]);
}

#[test]
fn an_interrupt_pause_reported_at_the_native_stop_is_judged_at_the_resume() {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    interrupt_unanswered(&mut scripted);

    scripted
        .inspector
        .event(&[], cdp::PAUSED, paused("other", &[], 1));
    scripted.pump_event(cdp::PAUSED);
    assert_eq!(scripted.actions(), Vec::<String>::new());
    assert_eq!(scripted.sent_names(), Vec::<String>::new());

    scripted.resume();
    let actions = scripted.actions();
    assert!(
        actions
            .iter()
            .any(|action| action.starts_with("request_stop")),
        "the held pause is judged at an internal stop: {actions:?}"
    );
    assert_eq!(scripted.sent_names(), Vec::<String>::new());
    scripted.harness.settle_requested_stops();
    assert_eq!(scripted.stops(), []);
    assert_eq!(scripted.sent_names(), [cdp::RESUME]);
}

#[test]
fn a_pause_listed_after_another_stop_resumed_stops_at_its_own() {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    let managed = scripted.arm_line("app.scripted", 3, "app");
    scripted.harness.add_breakpoint(TRAP);
    let (main, other) = (scripted.main(), scripted.harness.threads[1]);
    scripted.harness.start_continue();

    let mut pause = paused("other", &["app"], 1);
    pause["callFrames"][0]["scopeChain"] =
        json!([{"type": "local", "object": {"objectId": "scope"}}]);
    scripted.inspector.event(&[], cdp::PAUSED, pause);
    scripted.pump_event(cdp::PAUSED);
    let listing = scripted.sent();
    assert_eq!(
        listing.iter().map(Request::named).collect::<Vec<_>>(),
        [cdp::GET_PROPERTIES]
    );
    scripted.actions();

    scripted
        .harness
        .hit_at(other, TRAP)
        .expect("the native trap");
    scripted.harness.settle_requested_stops();
    let stops = scripted.stops();
    assert_eq!(stops.len(), 1, "{stops:?}");
    assert_eq!(stops[0].0, super::super::debug_thread_id(other));

    scripted.resume();
    scripted
        .harness
        .finish_step(other)
        .expect("the repair step");
    assert_eq!(
        scripted.sent_names(),
        Vec::<String>::new(),
        "a pause still listing is not let go"
    );
    scripted.actions();

    let local = json!({"name": "late", "value": {"type": "number", "value": 7}});
    scripted
        .inspector
        .reply(&listing[0], json!({"result": [local]}));
    scripted.pump_reply();
    let actions = scripted.actions();
    assert!(
        actions.contains(&format!("request_stop {main}")),
        "{actions:?}"
    );
    scripted.harness.settle_requested_stops();
    assert_eq!(
        scripted.stops(),
        [(
            super::super::debug_thread_id(main),
            managed_hit(&managed, 1)
        )]
    );
    assert!(
        scripted.record().status.isolates()[&Session::main()]
            .paused
            .is_some(),
        "V8 holds the pause published"
    );
}

#[test]
fn a_disconnect_mid_request_leaves_the_breakpoint_pending() {
    let mut scripted = Scripted::connected(1);
    scripted.sent();
    scripted.add_line("app.scripted", 3, crate::BreakpointOptions::default());
    let outstanding = scripted.sent();
    assert!(
        outstanding
            .iter()
            .any(|request| request.method == cdp::SET_BREAKPOINT
                && request.params["lineNumber"] == 2),
        "{outstanding:?}"
    );
    let ended = scripted
        .record()
        .status
        .link()
        .expect("a connection")
        .generation;

    scripted.inspector.close();
    let mut replies = 0;
    loop {
        match scripted.pump() {
            Incoming::Reply { result, .. } => {
                assert!(
                    matches!(result, Err(super::super::cdp::CdpError::Closed(_))),
                    "{result:?}"
                );
                replies += 1;
            }
            Incoming::Closed { .. } => break,
            other => panic!("{other:?} as the connection closes"),
        }
    }
    assert!(replies >= outstanding.len(), "every request is answered");
    assert_eq!(
        scripted.pending().as_deref(),
        Some("the inspector connection closed: the inspector closed the connection")
    );
    scripted.inspector.wait_gone();

    scripted.inspector = FakeInspector::start();
    scripted.open();
    assert_eq!(scripted.pump(), Incoming::Connected);
    scripted.sent();
    scripted.harness.start_continue();
    scripted.actions();
    let stale = |incoming| {
        ControllerMessage::Inspector(InspectorMessage {
            generation: ended,
            runtime: scripted.runtime,
            incoming,
        })
    };
    let pause = stale(Incoming::Event {
        session: Session::main(),
        method: cdp::PAUSED.into(),
        params: paused("other", &[], 1),
    });
    let closed = stale(Incoming::Closed {
        reason: "an old close".into(),
        answered: false,
    });
    for message in [pause, closed] {
        assert!(scripted.harness.controller.handle_message(message));
    }
    assert_eq!(scripted.actions(), Vec::<String>::new());
    let record = scripted.record();
    assert!(record.status.link().is_some(), "the new connection stays");
    assert!(record.status.isolates()[&Session::main()].paused.is_none());
}

fn attach_worker(scripted: &mut Scripted, id: &str) {
    let params = json!({"sessionId": id, "waitingForDebugger": true, "workerInfo": {}});
    scripted.inspector.event(&[], cdp::WORKER_ATTACHED, params);
    scripted.pump_event(cdp::WORKER_ATTACHED);
    let readied = scripted.sent();
    let named = |method: &str| format!("{id} {method}");
    assert_eq!(
        readied.iter().map(Request::named).collect::<Vec<_>>(),
        [
            vec![named(cdp::ENABLE_DEBUGGER), named(cdp::ENABLE_WORKERS)],
            vec![named(cdp::EVALUATE); LOADERS],
            vec![named(cdp::PAUSE_ON_EXCEPTIONS), named(cdp::SET_BREAKPOINT)],
        ]
        .concat()
    );
    scripted.inspector.reply(&readied[2], json!({}));
    scripted.pump_reply();
    let settled = scripted.sent();
    assert_eq!(
        settled.iter().map(Request::named).collect::<Vec<_>>(),
        [named(cdp::SET_BREAKPOINT), named(cdp::RELEASE)],
        "the worker runs once the search for the loader ends"
    );
    for request in readied
        .iter()
        .chain(&settled)
        .filter(|request| request.method == cdp::SET_BREAKPOINT)
    {
        let placed = if request.params["lineNumber"] == 0 {
            json!({"breakpointId": format!("{id}-sentinel"), "locations": []})
        } else {
            let location = json!({"scriptId": "7", "lineNumber": 2, "columnNumber": 4});
            json!({"breakpointId": format!("{id}-app"), "locations": [location]})
        };
        scripted.inspector.reply(request, placed);
        scripted.pump_reply();
    }

    let start = paused(cdp::BREAK_ON_START, &[], 1);
    scripted.inspector.event(&[id], cdp::PAUSED, start);
    scripted.pump_event(cdp::PAUSED);
    assert_eq!(scripted.sent_names(), [named(cdp::RESUME)]);
}

#[test]
fn a_process_exiting_while_armed_closes_the_connection() {
    let mut scripted = Scripted::connecting(2);
    assert_eq!(scripted.pump(), Incoming::Connected);
    let mut requests = scripted.sent().len() + 1;
    scripted.add_line("app.scripted", 3, crate::BreakpointOptions::default());
    requests += scripted.sent().len() + 1;
    scripted.harness.start_continue();

    for pid in scripted.harness.threads.clone().into_iter().rev() {
        scripted
            .harness
            .controller
            .process_wait(super::super::WaitEvent::Exited(pid, 0))
            .expect("exit");
    }
    assert!(scripted.harness.controller.session.inferior().is_none());
    scripted.inspector.wait_gone();

    let mut replies = 0;
    loop {
        match scripted.pump() {
            Incoming::Reply { result, .. } => {
                assert!(
                    matches!(result, Err(super::super::cdp::CdpError::Closed(_))),
                    "{result:?}"
                );
                replies += 1;
            }
            Incoming::Closed { reason, .. } => {
                assert_eq!(&*reason, "closed by microscope");
                break;
            }
            other => panic!("{other:?} as the connection closes"),
        }
    }
    assert_eq!(replies, requests, "every request, markers too, is answered");
}

#[test]
fn an_unidentified_worker_pause_does_not_replace_a_concurrent_breakpoint() {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    let managed = scripted.arm_line("app.scripted", 3, "app");
    attach_worker(&mut scripted, "w1");
    scripted.harness.start_continue();
    scripted.actions();

    scripted
        .inspector
        .event(&[], cdp::PAUSED, paused("other", &["app"], 1));
    scripted
        .inspector
        .event(&["w1"], cdp::PAUSED, paused("other", &["w1-app"], 1));
    scripted.pump_event(cdp::PAUSED);
    scripted.pump_event(cdp::PAUSED);
    scripted.harness.settle_requested_stops();
    assert_eq!(
        scripted.stops(),
        [(
            super::super::debug_thread_id(scripted.main()),
            managed_hit(&managed, 1)
        )]
    );
    assert_eq!(scripted.sent_names(), Vec::<String>::new());

    scripted.resume();
    assert_eq!(scripted.sent_names(), [cdp::RESUME]);
    scripted.harness.settle_requested_stops();
    let stops = scripted.stops();
    assert!(
        matches!(stops.as_slice(), [(_, StopReason::RuntimeEvent { description })] if description.contains("no native thread")),
        "{stops:?}"
    );
    scripted.resume();
    assert_eq!(scripted.sent_names(), [format!("w1 {}", cdp::RESUME)]);
    assert_eq!(scripted.stops(), []);
}

#[test]
fn an_assignment_holds_v8_s_pause_until_its_own_stop_resumes() {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    let managed = scripted.arm_line("app.scripted", 3, "app");
    scripted.harness.start_continue();
    scripted.actions();

    let mut pause = paused("other", &["app"], 1);
    pause["callFrames"][0]["scopeChain"] = json!([
        {"type": "block", "object": {"objectId": "block"}},
        {"type": "local", "object": {"objectId": "local"}},
    ]);
    scripted.inspector.event(&[], cdp::PAUSED, pause);
    scripted.pump_event(cdp::PAUSED);
    for listing in scripted.sent() {
        scripted.inspector.reply(&listing, json!({"result": []}));
        scripted.pump_reply();
    }
    scripted.harness.settle_requested_stops();
    let main = scripted.main();
    assert_eq!(
        scripted.stops(),
        [(
            super::super::debug_thread_id(main),
            managed_hit(&managed, 1)
        )]
    );

    let runtime = scripted.runtime;
    super::assignments::await_javascript_assignment(
        &mut scripted.harness.controller,
        runtime,
        Some(super::assignments::Assigning::scripted(
            1,
            main,
            "x",
            json!({"value": 5}),
        )),
    );
    assert_eq!(
        scripted.sent_names(),
        Vec::<String>::new(),
        "nothing is sent at a published stop"
    );

    let inferior = scripted
        .harness
        .controller
        .session
        .inferior()
        .expect("inferior");
    let process = super::super::process_id(inferior.tgid);
    let stop = inferior.run.stop().expect("a stop").id;
    super::super::run_control::begin_execution(
        &mut scripted.harness.controller,
        process,
        stop,
        crate::protocol::ResumeScope::Process(process),
        super::super::ActiveKind::RuntimeAssignment {
            thread: main,
            runtime,
            number: 1,
        },
        crate::protocol::ExceptionDisposition::Pass,
    )
    .expect("the assignment runs");
    let sent = scripted.sent();
    assert_eq!(
        sent.iter().map(Request::named).collect::<Vec<_>>(),
        ["Debugger.setVariableValue"],
        "V8 keeps its pause"
    );
    assert_eq!(sent[0].params["scopeNumber"], 0, "the block first");
    assert_eq!(sent[0].params["callFrameId"], "0");
    assert_eq!(sent[0].params["newValue"], json!({"value": 5}));

    scripted.inspector.send(
        &[],
        json!({"id": sent[0].id, "error": {"code": -32603, "message": "Internal error"}}),
    );
    scripted.pump_reply();
    let sent = scripted.sent();
    assert_eq!(
        sent.iter().map(Request::named).collect::<Vec<_>>(),
        ["Debugger.setVariableValue"]
    );
    assert_eq!(
        sent[0].params["scopeNumber"], 1,
        "then the function's scope"
    );

    scripted.inspector.reply(&sent[0], json!({}));
    scripted.pump_reply();
    scripted.harness.settle_requested_stops();
    assert_eq!(
        scripted.stops(),
        [(super::super::debug_thread_id(main), StopReason::Assignment)]
    );
    assert_eq!(scripted.sent_names(), Vec::<String>::new());

    scripted.resume();
    assert_eq!(scripted.sent_names(), [cdp::RESUME]);
}

#[test]
fn a_thread_exiting_in_the_cleanup_stop_of_a_shutdown_lets_it_detach() {
    use super::super::{Signal, WaitEvent};

    let mut scripted = Scripted::connected(2);
    scripted.sent();
    scripted.record().ownership = super::super::node_launch::Ownership::Borrowed;
    let [main, worker] = scripted.harness.threads[..] else {
        unreachable!("two threads");
    };
    scripted
        .harness
        .controller
        .session
        .inferior_mut()
        .expect("inferior")
        .origin = super::super::InferiorOrigin::Attached;

    let (reply, mut result) = tokio::sync::oneshot::channel();
    super::super::lifecycle::begin_shutdown(&mut scripted.harness.controller, Some(reply));
    let release = scripted
        .sent()
        .into_iter()
        .find(|request| request.method == "Runtime.getIsolateId")
        .expect("the cleanup asks the borrowed inspector to acknowledge");

    scripted
        .harness
        .controller
        .handle_wait(WaitEvent::PtraceEvent(
            worker,
            Signal::SIGTRAP,
            crate::target::events::EVENT_EXIT,
        ));
    scripted.inspector.reply(&release, json!({"id": "isolate"}));
    scripted.pump_reply();
    let closed = scripted.pump_closed();
    assert!(
        matches!(closed, Incoming::Closed { answered: true, .. }),
        "{closed:?}"
    );
    scripted
        .harness
        .controller
        .handle_wait(WaitEvent::PtraceEvent(
            main,
            Signal::SIGTRAP,
            crate::target::events::EVENT_STOP,
        ));
    assert!(
        result.try_recv().is_err(),
        "the detach awaits the exiting worker"
    );

    scripted
        .harness
        .controller
        .handle_wait(WaitEvent::Exited(worker, 0));
    assert!(
        matches!(result.try_recv(), Ok(Ok(()))),
        "the worker's exit ends the cleanup's stop and the detach: {:?}",
        scripted.actions()
    );
}

#[test]
fn a_borrowed_inspector_answers_the_close_of_its_session_before_the_detach() {
    use super::super::{Signal, WaitEvent};

    let mut scripted = Scripted::connected(1);
    scripted.sent();
    scripted.record().ownership = super::super::node_launch::Ownership::Borrowed;
    scripted
        .harness
        .controller
        .session
        .inferior_mut()
        .expect("inferior")
        .origin = super::super::InferiorOrigin::Attached;

    let (reply, mut result) = tokio::sync::oneshot::channel();
    super::super::lifecycle::begin_shutdown(&mut scripted.harness.controller, Some(reply));
    let release = scripted
        .sent()
        .into_iter()
        .find(|request| request.method == "Runtime.getIsolateId")
        .expect("the cleanup asks the borrowed inspector to acknowledge");
    scripted.actions();

    scripted.inspector.reply(&release, json!({"id": "isolate"}));
    scripted.pump_reply();
    let early = scripted.actions();
    assert!(
        !early
            .iter()
            .any(|action| action.starts_with("interrupt") || action.starts_with("detach")),
        "the program runs on until its inspector answers the close: {early:?}"
    );
    assert!(result.try_recv().is_err(), "the detach awaits the close");

    scripted.inspector.wait_gone();
    let closed = scripted.pump_closed();
    assert!(
        matches!(closed, Incoming::Closed { answered: true, .. }),
        "{closed:?}"
    );
    let main = scripted.main();
    scripted
        .harness
        .controller
        .handle_wait(WaitEvent::PtraceEvent(
            main,
            Signal::SIGTRAP,
            crate::target::events::EVENT_STOP,
        ));
    assert!(
        matches!(result.try_recv(), Ok(Ok(()))),
        "the answered close lets the detach finish: {:?}",
        scripted.actions()
    );
}

#[test]
fn a_detach_during_the_handshake_waits_for_the_connection_then_closes_it() {
    use super::super::{Signal, WaitEvent};

    let mut scripted = Scripted::connecting(1);
    scripted.record().ownership = super::super::node_launch::Ownership::Borrowed;
    scripted
        .harness
        .controller
        .session
        .inferior_mut()
        .expect("inferior")
        .origin = super::super::InferiorOrigin::Attached;

    let (reply, mut result) = tokio::sync::oneshot::channel();
    super::super::lifecycle::begin_shutdown(&mut scripted.harness.controller, Some(reply));
    let early = scripted.sent();
    assert!(
        early.is_empty(),
        "nothing is sent over a connection still being made: {early:?}"
    );
    assert!(
        result.try_recv().is_err(),
        "the detach awaits the connection"
    );

    assert_eq!(scripted.pump(), Incoming::Connected);
    let readied = scripted.sent();
    assert_eq!(
        readied.first().map(|request| request.method.as_str()),
        Some(cdp::NOTIFY_END),
        "the connection is readied before the cleanup: {readied:?}"
    );
    assert!(
        !readied
            .iter()
            .any(|request| request.method == "Runtime.getIsolateId"),
        "the cleanup waits for the inspector to answer: {readied:?}"
    );

    scripted.inspector.reply(&readied[0], json!({}));
    scripted.pump_reply();
    let main = scripted.main();
    let interrupted = scripted.actions();
    assert!(
        interrupted.contains(&format!("interrupt {main}")),
        "{interrupted:?}"
    );
    scripted
        .harness
        .controller
        .handle_wait(WaitEvent::PtraceEvent(
            main,
            Signal::SIGTRAP,
            crate::target::events::EVENT_STOP,
        ));
    let release = scripted
        .sent()
        .into_iter()
        .find(|request| request.method == "Runtime.getIsolateId")
        .expect("the cleanup asks the borrowed inspector to acknowledge");
    scripted.actions();

    scripted.inspector.reply(&release, json!({"id": "isolate"}));
    scripted.pump_reply();
    scripted.inspector.wait_gone();
    let closed = scripted.pump_closed();
    assert!(
        matches!(closed, Incoming::Closed { answered: true, .. }),
        "{closed:?}"
    );
    scripted
        .harness
        .controller
        .handle_wait(WaitEvent::PtraceEvent(
            main,
            Signal::SIGTRAP,
            crate::target::events::EVENT_STOP,
        ));
    assert!(
        matches!(result.try_recv(), Ok(Ok(()))),
        "the detach finishes: {:?}",
        scripted.actions()
    );
}

#[test]
fn a_step_from_a_native_stop_holds_the_main_thread_until_its_pause_is_handed_on() {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    let [main, io] = scripted.harness.threads[..] else {
        unreachable!("two threads");
    };
    let entry = {
        let controller = &scripted.harness.controller;
        let inferior = controller.session.inferior().expect("inferior");
        crate::inspect::runtimes::runtimes(
            &controller.target_view(),
            &controller.process_view(inferior),
        )[0]
        .module
        .virtual_address(crate::ImageAddress::new(0x60))
        .expect("the entry")
        .get()
    };
    scripted.actions();

    let process = crate::ProcessId::new(main.get());
    let stop = scripted.harness.stop_id();
    super::super::runtime_steps::begin_runtime_step(
        &mut scripted.harness.controller,
        process,
        stop,
        main,
        (scripted.runtime, None),
        crate::StepKind::OverSource,
        crate::protocol::ResumeScope::Process(process),
        crate::protocol::ExceptionDisposition::Pass,
    )
    .expect("the step begins");
    assert!(scripted.sent_names().contains(&cdp::PAUSE.to_owned()));
    let actions = scripted.actions();
    assert!(
        actions.contains(&format!("continue {io} None")),
        "{actions:?}"
    );
    assert!(
        !actions.contains(&format!("continue {main} None")),
        "the main thread waits for the pause to be handed on: {actions:?}"
    );

    let trace = scripted.harness.trace();
    trace.set_pc(io, entry + 1);
    trace.stack_pointers.borrow_mut().insert(io, 0x9000);
    scripted.harness.store(0x9000, 0x8000);
    scripted
        .harness
        .trap(io, crate::target::events::SI_KERNEL, 0)
        .expect("the entry trap");
    let mut actions = scripted.actions();
    if actions.contains(&format!("step {io}")) {
        scripted.harness.finish_step(io).expect("the repair step");
        actions.extend(scripted.actions());
    }
    assert!(
        !actions.contains(&format!("continue {main} None")),
        "the main thread waits while the request is handed on: {actions:?}"
    );

    let trace = scripted.harness.trace();
    trace.set_pc(io, 0x8001);
    trace.stack_pointers.borrow_mut().insert(io, 0x9008);
    scripted
        .harness
        .trap(io, crate::target::events::SI_KERNEL, 0)
        .expect("the return trap");
    scripted.harness.settle_requested_stops();
    for _ in 0..4 {
        let actions = scripted.actions();
        if actions.contains(&format!("continue {main} None")) {
            return;
        }
        if let Some(step) = actions.iter().find(|action| action.starts_with("step ")) {
            let pid = crate::ThreadId::new(step[5..].parse::<u64>().expect("a pid"));
            scripted.harness.finish_step(pid).expect("the repair step");
            continue;
        }
        panic!("the main thread never runs: {actions:?}");
    }
    panic!("the main thread never runs");
}

fn begin_native_step(scripted: &mut Scripted) -> crate::VirtualAddress {
    let entry = {
        let controller = &scripted.harness.controller;
        let inferior = controller.session.inferior().expect("inferior");
        crate::inspect::runtimes::runtimes(
            &controller.target_view(),
            &controller.process_view(inferior),
        )[0]
        .module
        .virtual_address(crate::ImageAddress::new(0x60))
        .expect("the entry")
    };
    begin_step(scripted, crate::StepKind::OverSource);
    entry
}

pub(super) fn begin_step(scripted: &mut Scripted, kind: crate::StepKind) {
    let main = scripted.main();
    let process = crate::ProcessId::new(main.get());
    let stop = scripted.harness.stop_id();
    super::super::runtime_steps::begin_runtime_step(
        &mut scripted.harness.controller,
        process,
        stop,
        main,
        (scripted.runtime, None),
        kind,
        crate::protocol::ResumeScope::Process(process),
        crate::protocol::ExceptionDisposition::Pass,
    )
    .expect("the step begins");
}

#[test]
fn a_step_whose_pause_waits_for_a_resume_lets_the_main_thread_take_it() {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    let main = scripted.main();
    scripted
        .record()
        .status
        .connected_isolate(&Session::main())
        .expect("the main isolate")
        .1
        .resuming = true;
    scripted.actions();
    begin_native_step(&mut scripted);
    let actions = scripted.actions();
    assert!(
        actions.contains(&format!("continue {main} None")),
        "the main thread runs to take the resume: {actions:?}"
    );
}

#[test]
fn a_gate_ending_keeps_the_repair_of_a_trap_it_shares() {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    let io = scripted.harness.threads[1];
    let entry = begin_native_step(&mut scripted);
    let inferior = scripted
        .harness
        .controller
        .session
        .inferior_mut()
        .expect("inferior");
    inferior
        .traps
        .breakpoints
        .get_mut(&entry)
        .expect("the gate's trap")
        .owners
        .insert(super::super::BreakpointOwner::User(
            crate::BreakpointId::new(9),
        ));
    inferior.thread_mut(io).expect("io").trap =
        super::super::trap::AtTrap::MustStepOver { at: entry };
    scripted.record().gate = None;
    super::steps::sync_step_gates(&mut scripted.harness.controller, true)
        .expect("the gate's traps are removed");
    let inferior = scripted
        .harness
        .controller
        .session
        .inferior()
        .expect("inferior");
    assert_eq!(
        inferior.traps.breakpoints[&entry].trap,
        super::super::trap::Trap::Installed,
        "the user's trap stays"
    );
    assert_eq!(
        inferior.thread(io).expect("io").trap,
        super::super::trap::AtTrap::MustStepOver { at: entry },
        "the thread still steps over the trap"
    );
}

#[test]
fn a_pause_still_listing_leaves_the_interrupt_its_deadline() {
    let mut scripted = Scripted::connected(2);
    scripted.sent();
    scripted.harness.start_continue();
    scripted.actions();
    let process = crate::ProcessId::new(scripted.main().get());
    super::super::run_control::begin_pause(&mut scripted.harness.controller, process)
        .expect("the pause begins");
    assert_eq!(scripted.sent_names(), [cdp::PAUSE]);

    let mut pause = paused("other", &[], 1);
    pause["callFrames"][0]["scopeChain"] =
        json!([{"type": "local", "object": {"objectId": "scope"}}]);
    scripted.inspector.event(&[], cdp::PAUSED, pause);
    scripted.pump_event(cdp::PAUSED);
    let listing = scripted.sent();
    assert_eq!(listing.len(), 1);

    super::interrupts::interrupt_expired(
        &mut scripted.harness.controller,
        Instant::now() + Duration::from_secs(1),
    )
    .expect("the interrupt expires");
    scripted.harness.settle_requested_stops();
    assert_eq!(
        scripted.stops(),
        [(
            super::super::debug_thread_id(scripted.main()),
            StopReason::Pause
        )]
    );

    scripted.inspector.reply(&listing[0], json!({"result": []}));
    scripted.pump_reply();
    scripted.resume();
    scripted.harness.settle_requested_stops();
    assert_eq!(scripted.stops(), [], "the pause was answered natively");
    assert_eq!(scripted.sent_names(), [cdp::RESUME]);
}
