use std::net::{SocketAddr, TcpListener};
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::cdp::Incoming;
use super::InspectorMessage;
use super::scripted_tests::{
    FakeInspector, HOOK, inspected_harness_with, recv_inspector, test_runtime,
};
use crate::RuntimeId;
use crate::backend::ControllerMessage;
use crate::protocol::BreakpointSpec;
use crate::target::fake::{ScriptedRuntime, TargetPersonality, WatchHarness};

const QUIET: Duration = Duration::from_millis(25);
const TARGET: &str = "0f2b5c1e-uuid";

struct Node {
    harness: WatchHarness,
    model: Arc<ScriptedRuntime>,
    runtime: RuntimeId,
    rt: tokio::runtime::Runtime,
    inspectors: Vec<FakeInspector>,
    silent: Option<TcpListener>,
    refusing: Vec<OwnedFd>,
    closing: bool,
}

fn scrub(text: &str) -> String {
    let replace_digits = |input: &str, prefix: &str, token: &str| {
        let mut out = String::new();
        let mut rest = input;
        while let Some(at) = rest.find(prefix) {
            let (before, after) = rest.split_at(at + prefix.len());
            out.push_str(before);
            out.push_str(token);
            rest = after.trim_start_matches(|c: char| c.is_ascii_digit());
        }
        out.push_str(rest);
        out
    };
    let s = replace_digits(text, "127.0.0.1:", "PORT");
    replace_digits(&s, "(os error ", "ERRNO")
}

impl Node {
    fn new() -> Self {
        let (mut harness, model, runtime) =
            inspected_harness_with(2, TargetPersonality::LinuxPtrace, true);
        super::sync_inspector_hooks(&mut harness.controller).expect("hook planted");
        let mut node = Self {
            harness,
            model,
            runtime,
            rt: test_runtime(),
            inspectors: Vec::new(),
            silent: None,
            refusing: Vec::new(),
            closing: false,
        };
        assert_eq!(node.add(3), "ok", "setup breakpoint");
        node.harness.trace().take_actions();
        node.harness.published();
        node
    }

    fn add(&mut self, line: u64) -> String {
        let spec = BreakpointSpec::Source {
            path: "app.scripted".into(),
            line: crate::LineNumber::new(line).expect("line"),
        };
        match self
            .harness
            .edit(|reply| super::super::Edit::AddBreakpoint {
                spec,
                options: Box::default(),
                reply,
            })
            .try_recv()
        {
            Ok(Ok(_)) => "ok".to_owned(),
            Ok(Err(error)) => format!("{error:?}"),
            Err(_) => "pending".to_owned(),
        }
    }

    fn endpoint(&self, endpoint: Result<SocketAddr, &str>) {
        *self.model.inspector_endpoint.lock().expect("script") = Some(
            endpoint
                .map(|address| (address, Arc::from(TARGET)))
                .map_err(Arc::from),
        );
    }

    fn listen(&mut self) -> SocketAddr {
        let inspector = FakeInspector::start();
        let address = inspector.address;
        self.inspectors.push(inspector);
        address
    }

    fn refusing(&mut self) -> SocketAddr {
        let (socket, address) =
            crate::backend::bind_unlistening_tcp_socket().expect("bind unlistening socket");
        self.refusing.push(socket);
        address
    }

    fn silent(&mut self) -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("local address");
        self.silent = Some(listener);
        address
    }

    fn open(&mut self) -> String {
        super::open_inspectors(&mut self.harness.controller);
        "-".to_owned()
    }

    fn listing(&mut self) -> String {
        let stopped = self
            .harness
            .controller
            .session
            .inferior()
            .is_some_and(|inf| inf.run.stop().is_some());
        if stopped && let Err(error) = self.harness.resume() {
            return format!("resume: {error:?}");
        }
        let main = self.harness.threads[0];
        match self.harness.hit_at(main, HOOK) {
            Ok(()) => "-".to_owned(),
            Err(error) => format!("{error:?}"),
        }
    }

    fn stale(&mut self) -> String {
        let message = ControllerMessage::Inspector(InspectorMessage {
            generation: 0,
            runtime: self.runtime,
            incoming: Incoming::Closed {
                reason: "an old close".into(),
                answered: false,
            },
        });
        assert!(self.harness.controller.handle_message(message));
        "-".to_owned()
    }

    fn close(&mut self) {
        self.closing = true;
        self.inspectors[0].close();
    }

    fn settled(&self) -> bool {
        let inf = self.harness.controller.session.inferior().expect("inf");
        let Some(inspector) = inf.runtimes.inspectors.records.get(&self.runtime) else {
            return true;
        };
        match &inspector.status {
            super::Status::Connecting(server, _) => {
                self.silent.as_ref().and_then(|s| s.local_addr().ok()) == Some(server.address)
            }
            super::Status::Connected(server, link, _) => {
                let closing = self.closing && server.address == self.inspectors[0].address;
                !closing
                    && self
                        .inspectors
                        .iter()
                        .filter(|i| i.address == server.address)
                        .all(|i| i.last_read() == link.connection.last_id())
            }
            _ => true,
        }
    }

    fn quiet(&mut self) -> Vec<String> {
        let mut delivered = Vec::new();
        let started = Instant::now();
        let mut last = Instant::now();
        while last.elapsed() < QUIET || !self.settled() {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "connection never settled: {delivered:?}"
            );
            let wait = if self.settled() {
                QUIET.saturating_sub(last.elapsed())
            } else {
                Duration::from_millis(5)
            };
            if let Some(message) = recv_inspector(&self.rt, &self.harness, wait) {
                delivered.push(match &message.incoming {
                    Incoming::Connected => "connected".to_owned(),
                    Incoming::Closed { reason, .. } => format!("closed: {reason}"),
                    Incoming::Reply { .. } => "reply".to_owned(),
                    Incoming::Event { method, .. } => format!("event {method}"),
                    Incoming::Malformed { reason, .. } => format!("malformed: {reason}"),
                });
                assert!(
                    self.harness
                        .controller
                        .handle_message(ControllerMessage::Inspector(message)),
                    "controller ended"
                );
                last = Instant::now();
            }
        }
        delivered
    }

    fn describe(&mut self) -> String {
        let delivered = self.quiet();
        let snapshot = self.harness.controller.snapshot();
        let breakpoints = snapshot
            .breakpoints
            .iter()
            .map(|bp| {
                let state = bp
                    .pending_locations
                    .first()
                    .map_or_else(|| "ready".into(), |p| Arc::clone(&p.reason));
                format!("b{} {state}", bp.id)
            })
            .collect::<Vec<_>>()
            .join("; ");
        let requests: Vec<_> = self
            .inspectors
            .iter()
            .flat_map(FakeInspector::methods)
            .collect();
        let published: Vec<_> = self
            .harness
            .published()
            .iter()
            .map(|e| {
                format!("{e:?}")
                    .split([' ', '{', '('])
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect();
        let actions: Vec<_> = self
            .harness
            .trace()
            .take_action_strings()
            .into_iter()
            .filter(|a| !a.starts_with("read") && !a.starts_with("write"))
            .collect();
        scrub(&format!(
            "({breakpoints}) messages [{}] requests [{}] published [{}] native [{}]",
            delivered.join(", "),
            requests.join(", "),
            published.join(", "),
            actions.join(", "),
        ))
    }
}

fn phase(name: &str) -> Node {
    let mut node = Node::new();
    match name {
        "unopened" => {}
        "launched" => {
            node.harness
                .controller
                .session
                .inferior_mut()
                .expect("inf")
                .origin = super::super::InferiorOrigin::Launched;
            node.open();
        }
        "endpoint unreadable" => {
            node.endpoint(Err("scripted unreadable endpoint"));
            node.open();
        }
        "connecting" => {
            let addr = node.silent();
            node.endpoint(Ok(addr));
            node.open();
        }
        "connected" | "closed by node" => {
            let addr = node.listen();
            node.endpoint(Ok(addr));
            node.open();
            if name == "closed by node" {
                node.quiet();
                node.close();
            }
        }
        "refused" => {
            let addr = node.refusing();
            #[cfg(target_os = "linux")]
            assert!(TcpListener::bind(addr).is_err());
            node.endpoint(Ok(addr));
            node.open();
        }
        "listed, no listener" | "listed, two listeners" => {
            let listeners = if name == "listed, no listener" {
                Vec::new()
            } else {
                vec![node.refusing(), node.refusing()]
            };
            node.harness.trace().loopback.replace(Some(listeners));
            node.listing();
        }
        _ => unreachable!("no phase {name}"),
    }
    node.describe();
    node
}

const PHASES: [&str; 9] = [
    "unopened",
    "launched",
    "endpoint unreadable",
    "listed, no listener",
    "listed, two listeners",
    "connecting",
    "connected",
    "refused",
    "closed by node",
];

const EVENTS: [&str; 6] = [
    "add",
    "open",
    "listing, no sockets",
    "listing, one listener",
    "node closes",
    "stale close",
];

fn outcome(name: &str, event: &str) -> Option<String> {
    if (event == "node closes" && name != "connected")
        || (name == "launched" && !event.starts_with("listing"))
        || (matches!(name, "connected" | "closed by node") && event.starts_with("listing"))
    {
        return None;
    }
    let mut node = phase(name);
    let said = match event {
        "add" => node.add(4),
        "open" => node.open(),
        "listing, no sockets" => node.listing(),
        "listing, one listener" => {
            let addr = node.listen();
            node.harness.trace().loopback.replace(Some(vec![addr]));
            node.listing()
        }
        "node closes" => {
            node.close();
            "-".to_owned()
        }
        "stale close" => node.stale(),
        _ => unreachable!("no event {event}"),
    };
    Some(format!("{name} / {event}: {said} -> {}", node.describe()))
}

#[test]
fn each_inspector_event_settles_the_same_in_each_phase() {
    let actual: Vec<String> = std::thread::scope(|scope| {
        #[expect(
            clippy::needless_collect,
            reason = "every row starts before any is joined"
        )]
        let rows: Vec<_> = PHASES
            .iter()
            .flat_map(|name| EVENTS.iter().map(move |event| (*name, *event)))
            .map(|(name, event)| scope.spawn(move || outcome(name, event)))
            .collect();
        rows.into_iter()
            .filter_map(|r| r.join().expect("row"))
            .collect()
    });
    assert_eq!(
        EXPECTED,
        actual.as_slice(),
        "the inspector table changed; its rows are now:\n{}",
        actual.join("\n")
    );
}

const EXPECTED: &[&str] = &[
    "unopened / add: ok -> (b1 Node's inspector has not started yet; b2 Node's inspector has not started yet) messages [] requests [] published [BreakpointsChanged] native []",
    "unopened / open: - -> (b1 Node's inspector has not started yet) messages [] requests [] published [] native []",
    "unopened / listing, no sockets: - -> (b1 this target has no sockets) messages [] requests [] published [] native [continue 5000 None, continue 5001 None, set_registers 5000 rip=0x50, set_registers 5000 rip=0x0, interrupt 5001]",
    "unopened / listing, one listener: - -> (b1 waiting for Node's inspector to set the breakpoint) messages [connected] requests [NodeRuntime.notifyWhenWaitingForDisconnect, Debugger.enable, NodeWorker.enable, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Debugger.setPauseOnExceptions, Debugger.setBreakpointByUrl, NodeRuntime.enable] published [BreakpointsChanged] native [continue 5000 None, continue 5001 None, set_registers 5000 rip=0x50, set_registers 5000 rip=0x0, interrupt 5001]",
    "unopened / stale close: - -> (b1 Node's inspector has not started yet) messages [] requests [] published [] native []",
    "launched / listing, no sockets: - -> (b1 this target has no sockets) messages [] requests [] published [] native [continue 5000 None, continue 5001 None, set_registers 5000 rip=0x50, set_registers 5000 rip=0x0, request_stop 5001]",
    "launched / listing, one listener: - -> (b1 waiting for Node's inspector to set the breakpoint) messages [connected] requests [NodeRuntime.notifyWhenWaitingForDisconnect, Debugger.enable, NodeWorker.enable, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Debugger.setPauseOnExceptions, Debugger.setBreakpointByUrl, Runtime.enable, NodeRuntime.enable] published [BreakpointsChanged] native [continue 5000 None, continue 5001 None, set_registers 5000 rip=0x50, set_registers 5000 rip=0x0, request_stop 5001]",
    "endpoint unreadable / add: ok -> (b1 scripted unreadable endpoint; b2 scripted unreadable endpoint) messages [] requests [] published [BreakpointsChanged] native []",
    "endpoint unreadable / open: - -> (b1 scripted unreadable endpoint) messages [] requests [] published [] native []",
    "endpoint unreadable / listing, no sockets: - -> (b1 this target has no sockets) messages [] requests [] published [] native [continue 5000 None, continue 5001 None, set_registers 5000 rip=0x50, set_registers 5000 rip=0x0, interrupt 5001]",
    "endpoint unreadable / listing, one listener: - -> (b1 waiting for Node's inspector to set the breakpoint) messages [connected] requests [NodeRuntime.notifyWhenWaitingForDisconnect, Debugger.enable, NodeWorker.enable, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Runtime.evaluate, Debugger.setPauseOnExceptions, Debugger.setBreakpointByUrl, NodeRuntime.enable] published [BreakpointsChanged] native [continue 5000 None, continue 5001 None, set_registers 5000 rip=0x50, set_registers 5000 rip=0x0, interrupt 5001]",
    "endpoint unreadable / stale close: - -> (b1 scripted unreadable endpoint) messages [] requests [] published [] native []",
    "listed, no listener / add: pending -> (b1 the inspector's server has no listening socket) messages [] requests [] published [] native []",
    "listed, no listener / open: - -> (b1 the inspector's server has no listening socket) messages [] requests [] published [] native []",
    "listed, no listener / listing, no sockets: - -> (b1 the inspector's server has no listening socket) messages [] requests [] published [] native [set_registers 5000 rip=0x50, set_registers 5000 rip=0x0]",
    "listed, no listener / listing, one listener: - -> (b1 the inspector's server has no listening socket) messages [] requests [] published [] native [set_registers 5000 rip=0x50, set_registers 5000 rip=0x0]",
    "listed, no listener / stale close: - -> (b1 the inspector's server has no listening socket) messages [] requests [] published [] native []",
    "listed, two listeners / add: pending -> (b1 the process listens on more than one loopback socket, so microscope cannot tell which is the inspector's) messages [] requests [] published [] native []",
    "listed, two listeners / open: - -> (b1 the process listens on more than one loopback socket, so microscope cannot tell which is the inspector's) messages [] requests [] published [] native []",
    "listed, two listeners / listing, no sockets: - -> (b1 the process listens on more than one loopback socket, so microscope cannot tell which is the inspector's) messages [] requests [] published [] native [set_registers 5000 rip=0x50, set_registers 5000 rip=0x0]",
    "listed, two listeners / listing, one listener: - -> (b1 the process listens on more than one loopback socket, so microscope cannot tell which is the inspector's) messages [] requests [] published [] native [set_registers 5000 rip=0x50, set_registers 5000 rip=0x0]",
    "listed, two listeners / stale close: - -> (b1 the process listens on more than one loopback socket, so microscope cannot tell which is the inspector's) messages [] requests [] published [] native []",
    "connecting / add: ok -> (b1 Node's inspector is not connected; b2 Node's inspector is not connected) messages [] requests [] published [BreakpointsChanged] native []",
    "connecting / open: - -> (b1 Node's inspector is not connected) messages [] requests [] published [] native []",
    "connecting / listing, no sockets: - -> (b1 Node's inspector is not connected) messages [] requests [] published [] native [continue 5000 None, continue 5001 None, set_registers 5000 rip=0x50, set_registers 5000 rip=0x0, interrupt 5001]",
    "connecting / listing, one listener: - -> (b1 Node's inspector is not connected) messages [] requests [] published [] native [continue 5000 None, continue 5001 None, set_registers 5000 rip=0x50, set_registers 5000 rip=0x0, interrupt 5001]",
    "connecting / stale close: - -> (b1 Node's inspector is not connected) messages [] requests [] published [] native []",
    "connected / add: ok -> (b1 waiting for Node's inspector to set the breakpoint; b2 waiting for Node's inspector to set the breakpoint) messages [] requests [Debugger.setBreakpointByUrl] published [BreakpointsChanged] native []",
    "connected / open: - -> (b1 waiting for Node's inspector to set the breakpoint) messages [] requests [] published [] native []",
    "connected / node closes: - -> (b1 the inspector connection closed: the inspector closed the connection) messages [reply, reply, reply, reply, reply, reply, reply, reply, reply, reply, reply, reply, reply, closed: the inspector closed the connection] requests [] published [BreakpointsChanged, BreakpointsChanged] native []",
    "connected / stale close: - -> (b1 waiting for Node's inspector to set the breakpoint) messages [] requests [] published [] native []",
    "refused / add: ok -> (b1 the inspector connection closed: cannot connect to 127.0.0.1:PORT: Connection refused (os error ERRNO); b2 the inspector connection closed: cannot connect to 127.0.0.1:PORT: Connection refused (os error ERRNO)) messages [] requests [] published [BreakpointsChanged] native []",
    "refused / open: - -> (b1 the inspector connection closed: cannot connect to 127.0.0.1:PORT: Connection refused (os error ERRNO)) messages [] requests [] published [] native []",
    "refused / listing, no sockets: - -> (b1 the inspector connection closed: cannot connect to 127.0.0.1:PORT: Connection refused (os error ERRNO)) messages [] requests [] published [] native [continue 5000 None, continue 5001 None, set_registers 5000 rip=0x50, set_registers 5000 rip=0x0, interrupt 5001]",
    "refused / listing, one listener: - -> (b1 the inspector connection closed: cannot connect to 127.0.0.1:PORT: Connection refused (os error ERRNO)) messages [] requests [] published [] native [continue 5000 None, continue 5001 None, set_registers 5000 rip=0x50, set_registers 5000 rip=0x0, interrupt 5001]",
    "refused / stale close: - -> (b1 the inspector connection closed: cannot connect to 127.0.0.1:PORT: Connection refused (os error ERRNO)) messages [] requests [] published [] native []",
    "closed by node / add: ok -> (b1 the inspector connection closed: the inspector closed the connection; b2 the inspector connection closed: the inspector closed the connection) messages [] requests [] published [BreakpointsChanged] native []",
    "closed by node / open: - -> (b1 the inspector connection closed: the inspector closed the connection) messages [] requests [] published [] native []",
    "closed by node / stale close: - -> (b1 the inspector connection closed: the inspector closed the connection) messages [] requests [] published [] native []",
];

#[test]
fn connecting_disarms_the_inspector_hook_and_parses_ports() {
    let hook = crate::VirtualAddress::new(HOOK);
    for (name, planted) in [
        ("unopened", true),
        ("connected", false),
        ("closed by node", false),
    ] {
        let node = phase(name);
        let inf = node.harness.controller.session.inferior().expect("inf");
        assert_eq!(inf.traps.breakpoints.contains_key(&hook), planted, "{name}");
        assert_eq!(
            inf.runtimes.inspectors.planted().contains(&hook),
            planted,
            "{name}"
        );
    }

    for (cmdline, env, port) in [
        (b"node\0app.js\0".as_slice(), b"".as_slice(), 9229),
        (b"node\0--inspect-port=9333\0app.js\0", b"", 9333),
        (
            b"node\0--inspect-port\x00127.0.0.1:9444\0app.js\0",
            b"",
            9444,
        ),
        (b"node\0--inspect-port=0\0app.js\0", b"", 0),
        (
            b"node\0app.js\0",
            b"NODE_OPTIONS=--inspect-port=9555\0",
            9555,
        ),
        (b"node\0--\0--inspect-port=9666\0", b"", 9229),
    ] {
        assert_eq!(super::inspector_port_from(cmdline, env), port);
    }
}

#[test]
fn attached_inspector_open_timeout_handles_occupied_and_free_ports() {
    for occupied in [true, false] {
        let mut node = Node::new();
        if occupied {
            node.harness
                .trace()
                .occupied_ports
                .borrow_mut()
                .insert(9229);
        }
        let deadline = Instant::now();
        let inf = node.harness.controller.session.inferior_mut().expect("inf");
        let rec = inf
            .runtimes
            .inspectors
            .records
            .entry(node.runtime)
            .or_default();
        rec.ownership = super::super::node_launch::Ownership::Created;
        rec.status = super::Status::Awaited {
            unstarted: None,
            deadline: Some(deadline),
            port: Some(9229),
        };
        super::inspector_open_timeout(&mut node.harness.controller, deadline).expect("timeout");
        let inf = node.harness.controller.session.inferior().expect("inf");
        let rec = inf
            .runtimes
            .inspectors
            .records
            .get(&node.runtime)
            .expect("rec");
        let reason = &node.harness.controller.snapshot().breakpoints[0].pending_locations[0].reason;
        if occupied {
            assert_eq!(rec.ownership, super::super::node_launch::Ownership::Pending);
            assert_eq!(inf.runtimes.inspectors.open_deadline(), None);
            assert!(
                reason.contains("9229")
                    && reason.contains("already in use")
                    && reason.contains("--inspect-port=0")
            );
        } else {
            assert_eq!(rec.ownership, super::super::node_launch::Ownership::Created);
            assert!(
                inf.runtimes
                    .inspectors
                    .open_deadline()
                    .is_some_and(|next| next > deadline)
            );
            assert!(
                reason.contains("waiting for Node's JS event loop")
                    && !reason.contains("already in use")
            );
        }
    }
}

#[test]
fn attaching_without_inspect_on_macos_explains_inspect_is_required() {
    use crate::target::fake::FakeTrace;
    use crate::target::traits::RuntimeEnvOps as _;

    let mut interrupted = None;
    let fallback = FakeTrace::default()
        .open_inspector_signal(crate::ThreadId::new(1), 0, &mut interrupted)
        .expect_err("default open_inspector_signal explains --inspect");
    assert!(fallback.contains("--inspect"), "{fallback}");

    let (mut harness, _model, _) = inspected_harness_with(2, TargetPersonality::DarwinMach, true);
    super::sync_inspector_hooks(&mut harness.controller).expect("sync hooks");
    let reply = harness
        .edit(|reply| super::super::Edit::AddBreakpoint {
            spec: BreakpointSpec::Source {
                path: "app.scripted".into(),
                line: crate::LineNumber::new(3).expect("line"),
            },
            options: Box::default(),
            reply,
        })
        .try_recv()
        .expect("reply")
        .expect("added");
    let reason = &reply.pending_locations[0].reason;
    assert!(
        reason.contains("macOS") && reason.contains("--inspect"),
        "{reason}"
    );

    let (mut with_inspect, model, _) =
        inspected_harness_with(2, TargetPersonality::DarwinMach, true);
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    *model.inspector_endpoint.lock().expect("script") = Some(Ok((
        listener.local_addr().expect("addr"),
        Arc::from(TARGET),
    )));
    super::sync_inspector_hooks(&mut with_inspect.controller).expect("sync hooks");
    assert!(
        with_inspect
            .controller
            .session
            .inferior()
            .expect("inf")
            .runtimes
            .inspectors
            .records
            .values()
            .any(|i| matches!(i.status, super::Status::Connecting(..)))
    );
}

#[test]
fn runtime_enable_ownership_handshake_and_scripts_loaded_batching() {
    // 1. Attached target skips Runtime.enable.
    let mut attached = Node::new();
    let addr = attached.listen();
    attached.endpoint(Ok(addr));
    attached.open();
    attached.quiet();
    assert!(
        !attached
            .inspectors
            .iter()
            .flat_map(FakeInspector::methods)
            .any(|m| m == "Runtime.enable")
    );

    // 2. Launched target enables Runtime, ignores unrelated logs, disables Runtime on handshake.
    let mut launched = phase("launched");
    let addr = launched.listen();
    launched.harness.trace().loopback.replace(Some(vec![addr]));
    launched.listing();
    launched.quiet();
    let methods = |n: &Node| {
        n.inspectors
            .iter()
            .flat_map(FakeInspector::methods)
            .collect::<Vec<_>>()
    };
    let initial = methods(&launched);
    assert!(
        initial.iter().any(|m| m == "Runtime.enable")
            && !initial.iter().any(|m| m == "Runtime.disable")
    );

    let nonce = "0123456789abcdef0123456789abcdef";
    let env = format!("MICROSCOPE_NODE_OWNERSHIP={nonce}\0");
    let target = launched
        .harness
        .controller
        .session
        .inferior()
        .expect("inf")
        .runtimes
        .inspectors
        .records[&launched.runtime]
        .status
        .target()
        .expect("target")
        .clone();
    super::inspector_preload_acknowledged_in(
        &mut launched.harness.controller,
        launched.runtime,
        env.as_bytes(),
        &serde_json::json!({"type": "log", "args": [{"type": "string", "value": "hello"}]}),
    )
    .expect("unrelated log");
    launched.quiet();
    assert!(!methods(&launched).iter().any(|m| m == "Runtime.disable"));

    super::inspector_preload_acknowledged_in(
        &mut launched.harness.controller,
        launched.runtime,
        env.as_bytes(),
        &serde_json::json!({
            "type": "debug",
            "args": [
                {"type": "string", "value": "microscope ownership"},
                {"type": "string", "value": nonce},
                {"type": "string", "value": &*target},
                {"type": "string", "value": "created"},
            ],
        }),
    )
    .expect("handshake");
    launched.quiet();
    assert!(methods(&launched).iter().any(|m| m == "Runtime.disable"));
    assert_eq!(
        launched
            .harness
            .controller
            .session
            .inferior()
            .expect("inf")
            .runtimes
            .inspectors
            .records[&launched.runtime]
            .ownership,
        super::super::node_launch::Ownership::Created,
    );

    // 3. Large source map emits one batched ScriptsLoaded event.
    let mut node = Node::new();
    let mut events = node.harness.subscribe_events();
    while events.try_recv().is_ok() {}
    let paths: Vec<Arc<str>> = (0..400)
        .map(|i| Arc::from(format!("/proj/src/mod_{i}.ts")))
        .collect();
    super::publish_scripts_loaded(&mut node.harness.controller, paths.clone());
    let mut scripts_events = Vec::new();
    loop {
        match events.try_recv() {
            Ok(crate::DebuggerEvent::ScriptsLoaded { paths, .. }) => scripts_events.push(paths),
            Ok(_) => {}
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
            Err(e) => panic!("event channel error: {e:?}"),
        }
    }
    assert_eq!(scripts_events.len(), 1);
    assert_eq!(&*scripts_events[0], paths.as_slice());
}
