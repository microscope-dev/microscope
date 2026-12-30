use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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
    Action, FlatUnwindInfo, ScriptedRuntime, TargetPersonality, WatchHarness, scripted_runtime,
    watch_harness_with,
};
use crate::{Breakpoint, ImageAddress, RuntimeId};
use microscope_lang_node::inspector_protocol as cdp;

const DEADLINE: Duration = Duration::from_secs(5);
const LOADERS: usize = cdp::LOADERS.len();
pub(super) const HOOK: u64 = 0x50;
const TRAP: u64 = 0x40;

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
    stopping: Arc<AtomicBool>,
}

impl FakeInspector {
    pub(super) fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("local address");
        let (request_sender, requests) = mpsc::channel();
        let (commands, command_receiver) = mpsc::channel();
        let (gone_sender, gone) = mpsc::channel();
        let read = Arc::new(AtomicU64::new(0));
        let last_read = Arc::clone(&read);
        let stopping = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stopping);
        thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept()
                && !stop_flag.load(Ordering::Acquire)
                && let Ok(socket) = tungstenite::accept(stream)
            {
                let _ = socket
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_millis(2)));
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
            stopping,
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
        self.requests.try_iter().map(|r| r.method).collect()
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
        self.send(
            &request.session,
            json!({"id": request.id, "error": {"code": -32000, "message": "refused"}}),
        );
    }

    pub(super) fn event(&self, session: &[&str], method: &str, params: Value) {
        let session: Vec<String> = session.iter().map(|&id| id.to_owned()).collect();
        let mut message = json!({"method": method});
        message["params"] = params;
        self.send(&session, message);
    }

    pub(super) fn close(&self) {
        let _ = self.commands.send(Command::Close);
    }

    fn wait_gone(&self) {
        self.gone
            .recv_timeout(DEADLINE)
            .expect("the controller closes the connection");
    }
}

impl Drop for FakeInspector {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        let _ = self.commands.send(Command::Close);
        let _ = TcpStream::connect(self.address);
    }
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
                let message: Value = serde_json::from_str(text.as_str()).expect("JSON request");
                let id = message["id"].as_u64().expect("request id");
                let _ = requests.send(untunnel(message));
                read.store(id, Ordering::Release);
            }
            Ok(_) => {}
            Err(tungstenite::Error::Io(e))
                if matches!(
                    e.kind(),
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
        session.push(params["sessionId"].as_str().expect("worker").to_owned());
        message =
            serde_json::from_str(params["message"].as_str().expect("tunneled")).expect("JSON");
    }
    Request {
        session,
        id: message["id"].as_u64().expect("request id"),
        method: message["method"].as_str().expect("method").to_owned(),
        params: message["params"].clone(),
    }
}

pub(super) fn inspected_harness_with(
    threads: i32,
    personality: TargetPersonality,
    attached: bool,
) -> (WatchHarness, Arc<ScriptedRuntime>, RuntimeId) {
    let mut harness = watch_harness_with(threads, personality);
    harness.controller.modules.main.unwind = Arc::new(FlatUnwindInfo);
    if attached {
        harness
            .controller
            .session
            .inferior_mut()
            .expect("inferior")
            .origin = super::super::InferiorOrigin::Attached;
    }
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
    (harness, model, runtime)
}

pub(super) fn test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("current-thread runtime")
}

pub(super) fn recv_inspector(
    rt: &tokio::runtime::Runtime,
    harness: &WatchHarness,
    timeout: Duration,
) -> Option<InspectorMessage> {
    let mut rx = harness.controller.inbox.messages.borrow_mut();
    match rt.block_on(async { tokio::time::timeout(timeout, rx.recv()).await }) {
        Ok(Some(ControllerMessage::Inspector(message))) => Some(message),
        Ok(Some(_)) => panic!("unexpected non-inspector controller message"),
        Ok(None) => panic!("controller message queue closed"),
        Err(_) => None,
    }
}

pub(super) struct Scripted {
    pub(super) harness: WatchHarness,
    pub(super) inspector: FakeInspector,
    runtime: RuntimeId,
    _model: Arc<ScriptedRuntime>,
    rt: tokio::runtime::Runtime,
}

impl Scripted {
    fn connected(threads: i32) -> Self {
        let mut scripted = Self::connecting(threads);
        assert_eq!(scripted.pump(), Incoming::Connected);
        let sent = scripted.sent();
        let search = sent
            .iter()
            .find(|r| r.method == cdp::EVALUATE)
            .expect("loader search");
        scripted.inspector.reply(search, json!({}));
        scripted.pump_reply();
        scripted.sent();
        scripted
    }

    pub(super) fn connecting(threads: i32) -> Self {
        let (harness, model, runtime) =
            inspected_harness_with(threads, TargetPersonality::LinuxPtrace, false);
        let mut scripted = Self {
            harness,
            inspector: FakeInspector::start(),
            runtime,
            _model: model,
            rt: test_runtime(),
        };
        scripted.open();
        scripted
    }

    fn open(&mut self) {
        super::open_connection(
            &mut self.harness.controller,
            self.runtime,
            super::Server {
                target: "0f2b5c1e-uuid".into(),
                address: self.inspector.address,
            },
        );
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

    pub(super) fn pump(&mut self) -> Incoming {
        let message = recv_inspector(&self.rt, &self.harness, DEADLINE)
            .expect("no inspector message arrived before deadline");
        let incoming = message.incoming.clone();
        assert!(
            self.harness
                .controller
                .handle_message(ControllerMessage::Inspector(message)),
            "controller ended unexpectedly"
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
            "expected reply, got {incoming:?}"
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

    fn drain_closed_replies(&mut self) -> (usize, Arc<str>) {
        let mut replies = 0;
        loop {
            match self.pump() {
                Incoming::Reply { result, .. } => {
                    assert!(
                        matches!(result, Err(super::super::cdp::CdpError::Closed(_))),
                        "{result:?}"
                    );
                    replies += 1;
                }
                Incoming::Closed { reason, .. } => return (replies, reason),
                other => panic!("unexpected {other:?} while closing"),
            }
        }
    }

    pub(super) fn sent(&mut self) -> Vec<Request> {
        let link = self.record().status.link().expect("connection");
        link.connection
            .send(&Session::main(), "Test.marker", json!({}))
            .expect("send marker");
        std::iter::from_fn(|| Some(self.inspector.request()))
            .take_while(|r| r.method != "Test.marker")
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
            line: crate::LineNumber::new(line).expect("line"),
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
            .expect("reply")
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
        let bp = self.add_line(path, line, options);
        for req in self.sent() {
            if req.method != cdp::SET_BREAKPOINT {
                continue;
            }
            let placed = if req.params["lineNumber"] == 0 {
                json!({"breakpointId": format!("sentinel-{}", req.id), "locations": []})
            } else {
                json!({"breakpointId": id, "locations": [{"scriptId": "7", "lineNumber": line - 1, "columnNumber": 4}]})
            };
            self.inspector.reply(&req, placed);
            self.pump_reply();
        }
        bp
    }

    fn pending(&self) -> Option<Arc<str>> {
        self.harness.controller.snapshot().breakpoints[0]
            .pending_locations
            .first()
            .map(|p| Arc::clone(&p.reason))
    }

    fn actions(&self) -> Vec<Action> {
        self.harness.trace().take_actions()
    }

    pub(super) fn main(&self) -> crate::ThreadId {
        self.harness.threads[0]
    }

    fn resume(&mut self) {
        self.harness.resume().expect("continue");
    }

    fn begin_pause(&mut self) {
        let process = crate::ProcessId::new(self.main().get());
        super::super::run_control::begin_pause(&mut self.harness.controller, process)
            .expect("begin pause");
    }

    fn emit_paused(&mut self, session: &[&str], params: Value) {
        self.inspector.event(session, cdp::PAUSED, params);
        self.pump_event(cdp::PAUSED);
    }

    fn begin_borrowed_shutdown(&mut self) -> tokio::sync::oneshot::Receiver<crate::Result<()>> {
        self.record().ownership = super::super::node_launch::Ownership::Borrowed;
        self.harness
            .controller
            .session
            .inferior_mut()
            .expect("inferior")
            .origin = super::super::InferiorOrigin::Attached;
        let (reply, rx) = tokio::sync::oneshot::channel();
        super::super::lifecycle::begin_shutdown(&mut self.harness.controller, Some(reply));
        rx
    }

    pub(super) fn stops(&mut self) -> Vec<(crate::ThreadId, StopReason)> {
        self.harness
            .published()
            .into_iter()
            .filter_map(|e| match e {
                DebuggerEvent::InferiorStopped {
                    thread_id, reason, ..
                } => Some((thread_id, reason)),
                _ => None,
            })
            .collect()
    }
}

pub(super) fn paused(reason: &str, hits: &[&str], depth: u64) -> Value {
    let frames: Vec<_> = (0..depth)
        .map(|i| {
            json!({
                "callFrameId": i.to_string(),
                "location": {"scriptId": "7", "lineNumber": 2 + i, "columnNumber": 4},
                "scopeChain": [],
            })
        })
        .collect();
    json!({"reason": reason, "hitBreakpoints": hits, "callFrames": frames})
}

fn paused_with_scopes(hits: &[&str], scopes: &[&str]) -> Value {
    let mut pause = paused("other", hits, scopes.len() as u64);
    for (i, scope) in scopes.iter().enumerate() {
        pause["callFrames"][i]["scopeChain"] =
            json!([{"type": "local", "object": {"objectId": scope}}]);
    }
    pause
}

fn managed_hit(bp: &Breakpoint, hit_count: u64) -> StopReason {
    StopReason::Breakpoint {
        address: None,
        hits: Arc::from([crate::BreakpointHit {
            breakpoint: bp.id,
            hit_count,
        }]),
    }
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
    .expect("step begins");
}

fn begin_native_step(scripted: &mut Scripted) -> crate::VirtualAddress {
    let entry = {
        let ctrl = &scripted.harness.controller;
        let inf = ctrl.session.inferior().expect("inferior");
        crate::inspect::runtimes::runtimes(&ctrl.target_view(), &ctrl.process_view(inf))[0]
            .module
            .virtual_address(ImageAddress::new(0x60))
            .expect("entry")
    };
    begin_step(scripted, crate::StepKind::OverSource);
    entry
}

#[test]
fn removing_a_breakpoint_before_v8_answers_removes_its_late_placements() {
    let mut s = Scripted::connected(1);
    let bp = s.add_line("app.scripted", 3, crate::BreakpointOptions::default());
    let placements: Vec<_> = s
        .sent()
        .into_iter()
        .filter(|r| r.method == cdp::SET_BREAKPOINT)
        .collect();
    assert_eq!(placements.len(), 2);
    s.harness
        .edit(|reply| super::super::Edit::RemoveBreakpoint { id: bp.id, reply })
        .try_recv()
        .expect("reply")
        .expect("removed");
    s.sent();
    for req in placements {
        let id = format!("late-{}", req.id);
        s.inspector
            .reply(&req, json!({"breakpointId": id, "locations": []}));
        s.pump_reply();
        assert!(
            s.sent()
                .iter()
                .any(|r| r.method == cdp::REMOVE_BREAKPOINT && r.params["breakpointId"] == id)
        );
    }
}

#[test]
fn v8_pause_and_native_trap_in_one_all_stop_publish_one_each() {
    for v8_first in [true, false] {
        let mut s = Scripted::connected(2);
        let managed = s.arm_line("app.scripted", 3, "app");
        let native = s.harness.add_breakpoint(TRAP);
        let (main, other) = (s.main(), s.harness.threads[1]);
        s.harness.start_continue();
        s.actions();

        if v8_first {
            s.emit_paused(&[], paused("other", &["app"], 1));
            assert!(s.actions().contains(&Action::RequestStop(other)));
            s.harness.hit_at(other, TRAP).expect("native trap");
        } else {
            s.harness.hit_at(other, TRAP).expect("native trap");
            assert!(s.actions().contains(&Action::RequestStop(main)));
            s.emit_paused(&[], paused("other", &["app"], 1));
        }
        s.harness.settle_requested_stops();
        let native_hit = StopReason::Breakpoint {
            address: Some(crate::VirtualAddress::new(TRAP)),
            hits: Arc::from([crate::BreakpointHit {
                breakpoint: native.id,
                hit_count: 1,
            }]),
        };
        assert_eq!(
            s.stops(),
            [(super::super::debug_thread_id(other), native_hit)]
        );
        assert!(s.sent_names().is_empty());

        s.resume();
        s.harness.finish_step(other).expect("repair");
        assert!(s.actions().contains(&Action::RequestStop(main)));
        assert!(s.sent_names().is_empty());
        s.harness.settle_requested_stops();
        assert_eq!(
            s.stops(),
            [(
                super::super::debug_thread_id(main),
                managed_hit(&managed, 1)
            )]
        );

        s.resume();
        assert_eq!(s.sent_names(), [cdp::RESUME]);
        assert!(s.stops().is_empty());
    }
}

#[test]
fn interrupt_answered_by_breakpoint_or_waiting_across_internal_stop() {
    // 1. Interrupt answered by a breakpoint stop ends with it (expired deadline is a no-op).
    let mut s = Scripted::connected(2);
    let managed = s.arm_line("app.scripted", 3, "app");
    s.harness.start_continue();
    s.actions();
    s.emit_paused(&[], paused_with_scopes(&["app"], &["scope"]));
    let listing = s.sent();
    s.begin_pause();
    assert_eq!(s.sent_names(), [cdp::PAUSE]);
    s.inspector.reply(&listing[0], json!({"result": []}));
    s.pump_reply();
    s.harness.settle_requested_stops();
    assert_eq!(
        s.stops(),
        [(
            super::super::debug_thread_id(s.main()),
            managed_hit(&managed, 1)
        )]
    );
    s.resume();
    s.actions();
    super::interrupts::interrupt_expired(
        &mut s.harness.controller,
        Instant::now() + Duration::from_secs(1),
    )
    .expect("deadline");
    assert!(s.actions().is_empty());

    // 2. Interrupt during an internal stop still waits for V8 before publishing Pause.
    let mut s = Scripted::connected(2);
    s.harness.start_continue();
    super::super::internal_stops::queue_internal_edit(
        &mut s.harness.controller,
        super::super::Edit::RefreshModules,
    )
    .expect("internal stop");
    s.begin_pause();
    s.harness.settle_requested_stops();
    assert!(s.stops().is_empty());
    s.emit_paused(&[], paused("other", &[], 1));
    s.harness.settle_requested_stops();
    assert_eq!(
        s.stops(),
        [(super::super::debug_thread_id(s.main()), StopReason::Pause)]
    );
}

#[test]
fn unanswered_interrupt_deadlines_absorb_late_and_listing_pauses() {
    let expire = |s: &mut Scripted| {
        s.harness.start_continue();
        s.actions();
        let before = Instant::now();
        s.begin_pause();
        assert_eq!(s.sent_names(), [cdp::PAUSE]);
        assert!(s.actions().is_empty());
        super::interrupts::interrupt_expired(&mut s.harness.controller, before).expect("early");
        assert!(s.actions().is_empty());
        super::interrupts::interrupt_expired(
            &mut s.harness.controller,
            Instant::now() + Duration::from_secs(1),
        )
        .expect("expired");
        let actions = s.actions();
        for pid in s.harness.threads.clone() {
            assert!(actions.contains(&Action::RequestStop(pid)));
        }
        s.harness.settle_requested_stops();
        assert_eq!(
            s.stops(),
            [(super::super::debug_thread_id(s.main()), StopReason::Pause)]
        );
        s.actions();
    };

    // 1. Late pause arriving after resume is absorbed and resumed.
    let mut s = Scripted::connected(2);
    expire(&mut s);
    s.resume();
    assert!(s.sent_names().is_empty());
    s.actions();
    s.emit_paused(&[], paused("other", &[], 1));
    s.harness.settle_requested_stops();
    assert!(s.stops().is_empty());
    assert_eq!(s.sent_names(), [cdp::RESUME]);

    // 2. Late pause arriving while natively stopped is judged on resume.
    let mut s = Scripted::connected(2);
    expire(&mut s);
    s.emit_paused(&[], paused("other", &[], 1));
    assert!(s.actions().is_empty() && s.sent_names().is_empty());
    s.resume();
    assert!(
        s.actions()
            .iter()
            .any(|a| matches!(a, Action::RequestStop(_)))
    );
    assert!(s.sent_names().is_empty());
    s.harness.settle_requested_stops();
    assert!(s.stops().is_empty());
    assert_eq!(s.sent_names(), [cdp::RESUME]);

    // 3. Pause still listing scopes leaves the interrupt deadline active.
    let mut s = Scripted::connected(2);
    s.harness.start_continue();
    s.actions();
    s.begin_pause();
    assert_eq!(s.sent_names(), [cdp::PAUSE]);
    s.emit_paused(&[], paused_with_scopes(&[], &["scope"]));
    let listing = s.sent();
    assert_eq!(listing.len(), 1);
    super::interrupts::interrupt_expired(
        &mut s.harness.controller,
        Instant::now() + Duration::from_secs(1),
    )
    .expect("expired");
    s.harness.settle_requested_stops();
    assert_eq!(
        s.stops(),
        [(super::super::debug_thread_id(s.main()), StopReason::Pause)]
    );
    s.inspector.reply(&listing[0], json!({"result": []}));
    s.pump_reply();
    s.resume();
    s.harness.settle_requested_stops();
    assert!(s.stops().is_empty());
    assert_eq!(s.sent_names(), [cdp::RESUME]);
}

#[test]
fn scope_listing_unknown_pauses_and_sentinel_exclusion() {
    // 1. Callers are listed only when a hit condition passes.
    let mut s = Scripted::connected(1);
    let opts = crate::BreakpointOptions {
        hit_condition: Some("==2".parse().expect("hit cond")),
        ..Default::default()
    };
    let managed = s.arm_line_with("app.scripted", 3, "app", opts);
    s.harness.start_continue();
    let pause = paused_with_scopes(&["app"], &["inner", "outer"]);
    for hit_no in 1..=2 {
        s.emit_paused(&[], pause.clone());
        let listing = s.sent();
        assert_eq!(listing[0].params["objectId"], "inner");
        s.inspector.reply(&listing[0], json!({"result": []}));
        s.pump_reply();
        s.harness.settle_requested_stops();
        if hit_no == 1 {
            assert_eq!(s.sent_names(), [cdp::RESUME]);
        } else {
            let outer = s.sent();
            assert_eq!(outer[0].params["objectId"], "outer");
            assert!(s.stops().is_empty());
            s.inspector.reply(&outer[0], json!({"result": []}));
            s.pump_reply();
            s.harness.settle_requested_stops();
            assert_eq!(
                s.stops(),
                [(
                    super::super::debug_thread_id(s.main()),
                    managed_hit(&managed, 2)
                )]
            );
        }
    }

    // 2. Pause at an unknown breakpoint resumes unseen.
    let mut s = Scripted::connected(2);
    s.arm_line("app.scripted", 3, "app");
    s.harness.start_continue();
    s.actions();
    s.emit_paused(&[], paused("other", &["not-microscopes"], 1));
    assert!(
        s.actions()
            .iter()
            .any(|a| matches!(a, Action::RequestStop(_)))
    );
    s.harness.settle_requested_stops();
    assert!(s.stops().is_empty() && s.sent_names() == [cdp::RESUME]);
    let actions = s.actions();
    for pid in s.harness.threads.clone() {
        assert!(actions.contains(&Action::cont(pid)));
    }

    // 3. Repeated sentinel pauses exclude the noisy script via urlRegex.
    let mut s = Scripted::connected(1);
    s.arm_line("app.scripted", 3, "app");
    let sentinel = s.record().status.isolates()[&Session::main()]
        .sentinel
        .as_ref()
        .and_then(|sen| sen.placement.id.clone())
        .expect("sentinel id");
    s.inspector.event(
        &[],
        cdp::SCRIPT_PARSED,
        json!({"scriptId": "7", "url": "file:///srv/hot.mjs"}),
    );
    s.pump_event(cdp::SCRIPT_PARSED);
    let pause = paused("other", &[&sentinel], 1);
    for _ in 0..=super::pauses::REPEATED_PAUSES {
        s.emit_paused(&[], pause.clone());
    }
    let mut sent = s.sent();
    let moved = sent.split_off(super::pauses::REPEATED_PAUSES);
    assert!(sent.iter().all(|r| r.method == cdp::RESUME));
    assert_eq!(
        moved.iter().map(Request::named).collect::<Vec<_>>(),
        [cdp::REMOVE_BREAKPOINT, cdp::SET_BREAKPOINT, cdp::RESUME]
    );
    assert!(
        moved[1].params["urlRegex"]
            .as_str()
            .expect("pattern")
            .contains(r"\/srv\/hot\.mjs")
    );
}

#[test]
fn pause_listed_after_native_stop_resumes_publishes_on_completion() {
    let mut s = Scripted::connected(2);
    let managed = s.arm_line("app.scripted", 3, "app");
    s.harness.add_breakpoint(TRAP);
    let (main, other) = (s.main(), s.harness.threads[1]);
    s.harness.start_continue();
    s.emit_paused(&[], paused_with_scopes(&["app"], &["scope"]));
    let listing = s.sent();
    assert_eq!(
        listing.iter().map(Request::named).collect::<Vec<_>>(),
        [cdp::GET_PROPERTIES]
    );
    s.actions();
    s.harness.hit_at(other, TRAP).expect("native trap");
    s.harness.settle_requested_stops();
    assert_eq!(s.stops()[0].0, super::super::debug_thread_id(other));
    s.resume();
    s.harness.finish_step(other).expect("repair");
    assert!(s.sent_names().is_empty());
    s.actions();
    s.inspector.reply(
        &listing[0],
        json!({"result": [{"name": "late", "value": {"type": "number", "value": 7}}]}),
    );
    s.pump_reply();
    assert!(s.actions().contains(&Action::RequestStop(main)));
    s.harness.settle_requested_stops();
    assert_eq!(
        s.stops(),
        [(
            super::super::debug_thread_id(main),
            managed_hit(&managed, 1)
        )]
    );
}

#[test]
fn disconnect_mid_request_stale_messages_and_process_exit_close() {
    // 1. Mid-request disconnect marks breakpoint pending and ignores stale generation messages.
    let mut s = Scripted::connected(1);
    s.add_line("app.scripted", 3, crate::BreakpointOptions::default());
    let outstanding = s.sent();
    assert!(
        outstanding
            .iter()
            .any(|r| r.method == cdp::SET_BREAKPOINT && r.params["lineNumber"] == 2)
    );
    let ended = s.record().status.link().expect("link").generation;
    s.inspector.close();
    let (replies, _) = s.drain_closed_replies();
    assert!(replies >= outstanding.len());
    assert_eq!(
        s.pending().as_deref(),
        Some("the inspector connection closed: the inspector closed the connection")
    );
    s.inspector.wait_gone();

    s.inspector = FakeInspector::start();
    s.open();
    assert_eq!(s.pump(), Incoming::Connected);
    s.sent();
    s.harness.start_continue();
    s.actions();
    for incoming in [
        Incoming::Event {
            session: Session::main(),
            method: cdp::PAUSED.into(),
            params: paused("other", &[], 1),
        },
        Incoming::Closed {
            reason: "an old close".into(),
            answered: false,
        },
    ] {
        assert!(
            s.harness
                .controller
                .handle_message(ControllerMessage::Inspector(InspectorMessage {
                    generation: ended,
                    runtime: s.runtime,
                    incoming,
                },))
        );
    }
    assert!(s.actions().is_empty() && s.record().status.link().is_some());

    // 2. Process exit while armed closes connection and answers every request.
    let mut s = Scripted::connecting(2);
    assert_eq!(s.pump(), Incoming::Connected);
    let mut requests = s.sent().len() + 1;
    s.add_line("app.scripted", 3, crate::BreakpointOptions::default());
    requests += s.sent().len() + 1;
    s.harness.start_continue();
    for pid in s.harness.threads.clone().into_iter().rev() {
        s.harness
            .controller
            .process_wait(super::super::WaitEvent::Exited(pid, 0))
            .expect("exit");
    }
    assert!(s.harness.controller.session.inferior().is_none());
    s.inspector.wait_gone();
    let (replies, reason) = s.drain_closed_replies();
    assert_eq!((replies, &*reason), (requests, "closed by microscope"));
}

#[test]
fn worker_tunneling_and_assignment_hold_v8_pause() {
    // 1. Concurrent worker pause does not replace main breakpoint; worker pause reports afterwards.
    let mut s = Scripted::connected(2);
    let managed = s.arm_line("app.scripted", 3, "app");
    s.inspector.event(
        &[],
        cdp::WORKER_ATTACHED,
        json!({"sessionId": "w1", "waitingForDebugger": true, "workerInfo": {}}),
    );
    s.pump_event(cdp::WORKER_ATTACHED);
    let readied = s.sent();
    let named = |m: &str| format!("w1 {m}");
    assert_eq!(
        readied.iter().map(Request::named).collect::<Vec<_>>(),
        [
            vec![named(cdp::ENABLE_DEBUGGER), named(cdp::ENABLE_WORKERS)],
            vec![named(cdp::EVALUATE); LOADERS],
            vec![named(cdp::PAUSE_ON_EXCEPTIONS), named(cdp::SET_BREAKPOINT)],
        ]
        .concat()
    );
    s.inspector.reply(&readied[2], json!({}));
    s.pump_reply();
    let settled = s.sent();
    assert_eq!(
        settled.iter().map(Request::named).collect::<Vec<_>>(),
        [named(cdp::SET_BREAKPOINT), named(cdp::RELEASE)]
    );
    for req in readied
        .iter()
        .chain(&settled)
        .filter(|r| r.method == cdp::SET_BREAKPOINT)
    {
        let placed = if req.params["lineNumber"] == 0 {
            json!({"breakpointId": "w1-sentinel", "locations": []})
        } else {
            json!({"breakpointId": "w1-app", "locations": [{"scriptId": "7", "lineNumber": 2, "columnNumber": 4}]})
        };
        s.inspector.reply(req, placed);
        s.pump_reply();
    }
    s.emit_paused(&["w1"], paused(cdp::BREAK_ON_START, &[], 1));
    assert_eq!(s.sent_names(), [named(cdp::RESUME)]);

    s.harness.start_continue();
    s.actions();
    s.inspector
        .event(&[], cdp::PAUSED, paused("other", &["app"], 1));
    s.inspector
        .event(&["w1"], cdp::PAUSED, paused("other", &["w1-app"], 1));
    s.pump_event(cdp::PAUSED);
    s.pump_event(cdp::PAUSED);
    s.harness.settle_requested_stops();
    assert_eq!(
        s.stops(),
        [(
            super::super::debug_thread_id(s.main()),
            managed_hit(&managed, 1)
        )]
    );
    s.resume();
    assert_eq!(s.sent_names(), [cdp::RESUME]);
    s.harness.settle_requested_stops();
    assert!(
        matches!(s.stops().as_slice(), [(_, StopReason::RuntimeEvent { description })] if description.contains("no native thread"))
    );
    s.resume();
    assert_eq!(s.sent_names(), [named(cdp::RESUME)]);
}

#[test]
fn assignment_holds_v8_pause_and_retries_outer_scope() {
    let mut s = Scripted::connected(2);
    let managed = s.arm_line("app.scripted", 3, "app");
    s.harness.start_continue();
    let mut pause = paused("other", &["app"], 1);
    pause["callFrames"][0]["scopeChain"] = json!([
        {"type": "block", "object": {"objectId": "block"}},
        {"type": "local", "object": {"objectId": "local"}},
    ]);
    s.emit_paused(&[], pause);
    for req in s.sent() {
        s.inspector.reply(&req, json!({"result": []}));
        s.pump_reply();
    }
    s.harness.settle_requested_stops();
    let main = s.main();
    assert_eq!(
        s.stops(),
        [(
            super::super::debug_thread_id(main),
            managed_hit(&managed, 1)
        )]
    );
    super::assignments::await_javascript_assignment(
        &mut s.harness.controller,
        s.runtime,
        Some(super::assignments::Assigning::scripted(
            1,
            main,
            "x",
            json!({"value": 5}),
        )),
    );
    assert!(s.sent_names().is_empty());
    let process =
        super::super::process_id(s.harness.controller.session.inferior().expect("inf").tgid);
    let stop = s.harness.stop_id();
    super::super::run_control::begin_execution(
        &mut s.harness.controller,
        process,
        stop,
        crate::protocol::ResumeScope::Process(process),
        super::super::ActiveKind::RuntimeAssignment {
            thread: main,
            runtime: s.runtime,
            number: 1,
        },
        crate::protocol::ExceptionDisposition::Pass,
    )
    .expect("assignment runs");
    let first = s.sent();
    assert_eq!(
        (first[0].method.as_str(), &first[0].params["scopeNumber"]),
        ("Debugger.setVariableValue", &json!(0))
    );
    s.inspector.send(
        &[],
        json!({"id": first[0].id, "error": {"code": -32603, "message": "Internal error"}}),
    );
    s.pump_reply();
    let second = s.sent();
    assert_eq!(second[0].params["scopeNumber"], 1);
    s.inspector.reply(&second[0], json!({}));
    s.pump_reply();
    s.harness.settle_requested_stops();
    assert_eq!(
        s.stops(),
        [(super::super::debug_thread_id(main), StopReason::Assignment)]
    );
    s.resume();
    assert_eq!(s.sent_names(), [cdp::RESUME]);
}

#[test]
fn borrowed_inspector_shutdown_waits_for_handshake_close_and_exiting_threads() {
    use super::super::{Signal, WaitEvent};

    // 1. Thread exiting during cleanup stop lets detach finish once it exits.
    let mut s = Scripted::connected(2);
    let [main, worker] = s.harness.threads[..] else {
        unreachable!()
    };
    let mut res = s.begin_borrowed_shutdown();
    let release = s
        .sent()
        .into_iter()
        .find(|r| r.method == "Runtime.getIsolateId")
        .expect("release");
    s.harness.controller.handle_wait(WaitEvent::PtraceEvent(
        worker,
        Signal::SIGTRAP,
        crate::target::events::EVENT_EXIT,
    ));
    s.inspector.reply(&release, json!({"id": "isolate"}));
    s.pump_reply();
    assert!(matches!(
        s.pump_closed(),
        Incoming::Closed { answered: true, .. }
    ));
    s.harness.controller.handle_wait(WaitEvent::PtraceEvent(
        main,
        Signal::SIGTRAP,
        crate::target::events::EVENT_STOP,
    ));
    assert!(res.try_recv().is_err());
    s.harness
        .controller
        .handle_wait(WaitEvent::Exited(worker, 0));
    assert!(matches!(res.try_recv(), Ok(Ok(()))));

    // 2. Borrowed inspector answers session close before interrupting/detaching target.
    let mut s = Scripted::connected(1);
    let main = s.main();
    let mut res = s.begin_borrowed_shutdown();
    let release = s
        .sent()
        .into_iter()
        .find(|r| r.method == "Runtime.getIsolateId")
        .expect("release");
    s.actions();
    s.inspector.reply(&release, json!({"id": "isolate"}));
    s.pump_reply();
    assert!(
        !s.actions()
            .iter()
            .any(|a| matches!(a, Action::Interrupt(_) | Action::Detach { .. }))
    );
    assert!(res.try_recv().is_err());
    s.inspector.wait_gone();
    assert!(matches!(
        s.pump_closed(),
        Incoming::Closed { answered: true, .. }
    ));
    s.harness.controller.handle_wait(WaitEvent::PtraceEvent(
        main,
        Signal::SIGTRAP,
        crate::target::events::EVENT_STOP,
    ));
    assert!(matches!(res.try_recv(), Ok(Ok(()))));

    // 3. Detach during handshake waits for Connected, readies connection, then closes cleanly.
    let mut s = Scripted::connecting(1);
    let main = s.main();
    let mut res = s.begin_borrowed_shutdown();
    assert!(s.sent().is_empty() && res.try_recv().is_err());
    assert_eq!(s.pump(), Incoming::Connected);
    let readied = s.sent();
    assert_eq!(
        readied.first().map(|r| r.method.as_str()),
        Some(cdp::NOTIFY_END)
    );
    assert!(!readied.iter().any(|r| r.method == "Runtime.getIsolateId"));
    s.inspector.reply(&readied[0], json!({}));
    s.pump_reply();
    assert!(s.actions().contains(&Action::Interrupt(main)));
    s.harness.controller.handle_wait(WaitEvent::PtraceEvent(
        main,
        Signal::SIGTRAP,
        crate::target::events::EVENT_STOP,
    ));
    let release = s
        .sent()
        .into_iter()
        .find(|r| r.method == "Runtime.getIsolateId")
        .expect("release");
    s.inspector.reply(&release, json!({"id": "isolate"}));
    s.pump_reply();
    s.inspector.wait_gone();
    assert!(matches!(
        s.pump_closed(),
        Incoming::Closed { answered: true, .. }
    ));
    s.harness.controller.handle_wait(WaitEvent::PtraceEvent(
        main,
        Signal::SIGTRAP,
        crate::target::events::EVENT_STOP,
    ));
    assert!(matches!(res.try_recv(), Ok(Ok(()))));
}

#[test]
fn native_step_gates_hand_off_pause_resume_and_preserve_shared_traps() {
    // 1. Step from native stop holds main thread until IO thread finishes handing pause on.
    let mut s = Scripted::connected(2);
    let [main, io] = s.harness.threads[..] else {
        unreachable!()
    };
    let entry = begin_native_step(&mut s).get();
    assert!(s.sent_names().contains(&cdp::PAUSE.to_owned()));
    let actions = s.actions();
    assert!(actions.contains(&Action::cont(io)) && !actions.contains(&Action::cont(main)));

    let trace = s.harness.trace();
    trace.set_pc(io, entry + 1);
    trace.stack_pointers.borrow_mut().insert(io, 0x9000);
    s.harness.store(0x9000, 0x8000);
    s.harness
        .trap(io, crate::target::events::SI_KERNEL, 0)
        .expect("entry trap");
    let mut actions = s.actions();
    if actions.contains(&Action::Step(io)) {
        s.harness.finish_step(io).expect("repair");
        actions.extend(s.actions());
    }
    assert!(!actions.contains(&Action::cont(main)));

    let trace = s.harness.trace();
    trace.set_pc(io, 0x8001);
    trace.stack_pointers.borrow_mut().insert(io, 0x9008);
    s.harness
        .trap(io, crate::target::events::SI_KERNEL, 0)
        .expect("return trap");
    s.harness.settle_requested_stops();
    let mut main_ran = false;
    for _ in 0..4 {
        let actions = s.actions();
        if actions.contains(&Action::cont(main)) {
            main_ran = true;
            break;
        }
        if let Some(Action::Step(pid)) = actions.iter().find(|a| matches!(a, Action::Step(_))) {
            s.harness.finish_step(*pid).expect("repair");
        }
    }
    assert!(main_ran, "main thread never resumed after handoff");

    // 2. Step whose pause waits for a resume lets main thread take it immediately.
    let mut s = Scripted::connected(2);
    let main = s.main();
    s.record()
        .status
        .connected_isolate(&Session::main())
        .expect("main")
        .1
        .resuming = true;
    s.actions();
    begin_native_step(&mut s);
    assert!(s.actions().contains(&Action::cont(main)));

    // 3. Ending a step gate keeps repair state for a trap shared with a user breakpoint.
    let mut s = Scripted::connected(2);
    let io = s.harness.threads[1];
    let entry = begin_native_step(&mut s);
    let inf = s.harness.controller.session.inferior_mut().expect("inf");
    inf.traps
        .breakpoints
        .get_mut(&entry)
        .expect("trap")
        .owners
        .insert(super::super::BreakpointOwner::User(
            crate::BreakpointId::new(9),
        ));
    inf.thread_mut(io).expect("io").trap = super::super::trap::AtTrap::MustStepOver { at: entry };
    s.record().gate = None;
    super::steps::sync_step_gates(&mut s.harness.controller, true).expect("sync gates");
    let inf = s.harness.controller.session.inferior().expect("inf");
    assert_eq!(
        inf.traps.breakpoints[&entry].trap,
        super::super::trap::Trap::Installed
    );
    assert_eq!(
        inf.thread(io).expect("io").trap,
        super::super::trap::AtTrap::MustStepOver { at: entry }
    );
}
