use std::net::{SocketAddr, TcpListener};
use std::os::fd::OwnedFd;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::cdp::Incoming;
use super::InspectorMessage;
use super::scripted_tests::FakeInspector;
use crate::backend::ControllerMessage;
use crate::protocol::BreakpointSpec;
use crate::target::fake::{
    FlatUnwindInfo, ScriptedRuntime, WatchHarness, scripted_runtime, watch_harness,
};
use crate::{ImageAddress, RuntimeId};

const HOOK: u64 = 0x50;

const QUIET: Duration = Duration::from_millis(50);

const TARGET: &str = "0f2b5c1e-uuid";

struct Node {
    harness: WatchHarness,
    model: Arc<ScriptedRuntime>,
    runtime: RuntimeId,

    inspectors: Vec<FakeInspector>,

    silent: Option<TcpListener>,

    refusing: Vec<OwnedFd>,

    closing: bool,
}

fn scrub(text: &str) -> String {
    let mut scrubbed = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("127.0.0.1:") {
        let (before, after) = rest.split_at(at + "127.0.0.1:".len());
        scrubbed.push_str(before);
        scrubbed.push_str("PORT");
        rest = after.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    scrubbed.push_str(rest);
    let mut normalized = String::new();
    let mut tail = scrubbed.as_str();
    while let Some(at) = tail.find("(os error ") {
        let (before, after) = tail.split_at(at + "(os error ".len());
        normalized.push_str(before);
        normalized.push_str("ERRNO");
        tail = after.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    normalized.push_str(tail);
    normalized
}

impl Node {
    fn new() -> Self {
        let mut harness = watch_harness(2);
        harness.controller.modules.main.unwind = Arc::new(FlatUnwindInfo);
        harness
            .controller
            .session
            .inferior_mut()
            .expect("inferior")
            .origin = super::super::InferiorOrigin::Attached;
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
        super::sync_inspector_hooks(&mut harness.controller)
            .expect("the target's entry is planted");
        let mut node = Self {
            harness,
            model,
            runtime,
            inspectors: Vec::new(),
            silent: None,
            refusing: Vec::new(),
            closing: false,
        };
        let said = node.add(3);
        assert_eq!(said, "ok", "the setup's breakpoint");
        node.harness.trace().take_actions();
        node.harness.published();
        node
    }

    fn add(&mut self, line: u64) -> String {
        let spec = BreakpointSpec::Source {
            path: "app.scripted".into(),
            line: crate::LineNumber::new(line).expect("a line"),
        };
        let said = self
            .harness
            .edit(|reply| super::super::Edit::AddBreakpoint {
                spec,
                options: Box::default(),
                reply,
            })
            .try_recv();
        match said {
            Ok(Ok(_)) => "ok".to_owned(),
            Ok(Err(error)) => format!("{error:?}"),
            Err(_) => "pending".to_owned(),
        }
    }

    fn endpoint(&self, endpoint: Result<SocketAddr, &str>) {
        *self.model.inspector_endpoint.lock().expect("the script") = Some(
            endpoint
                .map(|address| (address, Arc::from(TARGET)))
                .map_err(Arc::from),
        );
    }

    fn listen(&mut self) -> SocketAddr {
        let inspector = FakeInspector::lagging(QUIET * 2);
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
            .is_some_and(|inferior| inferior.run.stop().is_some());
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
        let inferior = self
            .harness
            .controller
            .session
            .inferior()
            .expect("inferior");
        let Some(inspector) = inferior.runtimes.inspectors.records.get(&self.runtime) else {
            return true;
        };
        match &inspector.status {
            super::Status::Connecting(server, _) => {
                let silent = self
                    .silent
                    .as_ref()
                    .and_then(|silent| silent.local_addr().ok());
                silent == Some(server.address)
            }
            super::Status::Connected(server, link, _) => {
                let closing = self.closing && server.address == self.inspectors[0].address;
                !closing
                    && self
                        .inspectors
                        .iter()
                        .filter(|inspector| inspector.address == server.address)
                        .all(|inspector| inspector.last_read() == link.connection.last_id())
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
                "the connection never settled: {delivered:?}"
            );
            let next = self
                .harness
                .controller
                .inbox
                .messages
                .borrow_mut()
                .try_recv();
            match next {
                Ok(ControllerMessage::Inspector(message)) => {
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
                        "the controller ends"
                    );
                    last = Instant::now();
                }
                Ok(_) => panic!("a controller message that is not the inspector's"),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => {
                    assert!(
                        started.elapsed() < Duration::from_secs(5),
                        "the connection never settled: {delivered:?}"
                    );
                    std::thread::sleep(Duration::from_millis(1)); // sleep-ok: poll
                }
                Err(error) => panic!("the controller's queue failed: {error}"),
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
            .map(|breakpoint| {
                let state = breakpoint
                    .pending_locations
                    .first()
                    .map_or_else(|| "ready".into(), |pending| Arc::clone(&pending.reason));
                format!("b{} {state}", breakpoint.id)
            })
            .collect::<Vec<_>>()
            .join("; ");
        let requests = self
            .inspectors
            .iter()
            .flat_map(FakeInspector::methods)
            .collect::<Vec<_>>();
        let published = self
            .harness
            .published()
            .iter()
            .map(|event| {
                let event = format!("{event:?}");
                event
                    .split([' ', '{', '('])
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect::<Vec<_>>();
        let actions = self
            .harness
            .trace()
            .take_action_strings()
            .into_iter()
            .filter(|action| !action.starts_with("read") && !action.starts_with("write"))
            .collect::<Vec<_>>();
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
                .expect("inferior")
                .origin = super::super::InferiorOrigin::Launched;
            node.open();
        }
        "endpoint unreadable" => {
            node.endpoint(Err("scripted unreadable endpoint"));
            node.open();
        }
        "connecting" => {
            let address = node.silent();
            node.endpoint(Ok(address));
            node.open();
        }
        "connected" | "closed by node" => {
            let address = node.listen();
            node.endpoint(Ok(address));
            node.open();
            if name == "closed by node" {
                node.quiet();
                node.close();
            }
        }
        "refused" => {
            let address = node.refusing();
            #[cfg(target_os = "linux")]
            assert!(
                TcpListener::bind(address).is_err(),
                "another socket can take the refused port"
            );
            node.endpoint(Ok(address));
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
    if event == "node closes" && name != "connected" {
        return None;
    }
    if name == "launched" && !event.starts_with("listing") {
        return None;
    }
    if matches!(name, "connected" | "closed by node") && event.starts_with("listing") {
        return None;
    }
    let mut node = phase(name);
    let said = match event {
        "add" => node.add(4),
        "open" => node.open(),
        "listing, no sockets" => node.listing(),
        "listing, one listener" => {
            let address = node.listen();
            node.harness.trace().loopback.replace(Some(vec![address]));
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
            .filter_map(|row| row.join().expect("a row"))
            .collect()
    });
    let rows = actual.join("\n");
    assert_eq!(
        EXPECTED,
        actual.as_slice(),
        "the inspector table changed; its rows are now:\n{rows}"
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
fn connecting_disarms_the_inspector_hook() {
    let hook = crate::VirtualAddress::new(HOOK);
    let unopened = phase("unopened");
    let inferior = unopened
        .harness
        .controller
        .session
        .inferior()
        .expect("inferior");
    assert!(inferior.traps.breakpoints.contains_key(&hook));
    assert!(inferior.runtimes.inspectors.planted().contains(&hook));

    let connected = phase("connected");
    let inferior = connected
        .harness
        .controller
        .session
        .inferior()
        .expect("inferior");
    assert!(
        !inferior.traps.breakpoints.contains_key(&hook),
        "GetTargetIds trap must be removed once connected"
    );
    assert!(
        !inferior.runtimes.inspectors.planted().contains(&hook),
        "GetTargetIds entry must not remain tracked once connected"
    );

    let closed = phase("closed by node");
    let inferior = closed
        .harness
        .controller
        .session
        .inferior()
        .expect("inferior");
    assert!(
        !inferior.traps.breakpoints.contains_key(&hook),
        "GetTargetIds trap must stay disarmed after disconnect"
    );
}

#[test]
fn inspector_port_from_parses_default_and_configured_ports() {
    assert_eq!(super::inspector_port_from(b"node\0app.js\0", b""), 9229);
    assert_eq!(
        super::inspector_port_from(b"node\0--inspect-port=9333\0app.js\0", b""),
        9333
    );
    assert_eq!(
        super::inspector_port_from(b"node\0--inspect-port\x00127.0.0.1:9444\0app.js\0", b""),
        9444
    );
    assert_eq!(
        super::inspector_port_from(b"node\0--inspect-port=0\0app.js\0", b""),
        0
    );
    assert_eq!(
        super::inspector_port_from(b"node\0app.js\0", b"NODE_OPTIONS=--inspect-port=9555\0"),
        9555
    );
    assert_eq!(
        super::inspector_port_from(b"node\0--\0--inspect-port=9666\0", b""),
        9229
    );
}

#[test]
fn attached_inspector_open_timeout_fails_fast_when_port_is_occupied() {
    let mut node = Node::new();
    node.harness
        .trace()
        .occupied_ports
        .borrow_mut()
        .insert(9229);
    let deadline = Instant::now();
    {
        let inferior = node
            .harness
            .controller
            .session
            .inferior_mut()
            .expect("inferior");
        let inspector = inferior
            .runtimes
            .inspectors
            .records
            .entry(node.runtime)
            .or_default();
        inspector.ownership = super::super::node_launch::Ownership::Created;
        inspector.status = super::Status::Awaited {
            unstarted: None,
            deadline: Some(deadline),
            port: Some(9229),
        };
    }

    super::inspector_open_timeout(&mut node.harness.controller, deadline)
        .expect("timeout handler succeeds");

    let inferior = node
        .harness
        .controller
        .session
        .inferior()
        .expect("inferior");
    let inspector = inferior
        .runtimes
        .inspectors
        .records
        .get(&node.runtime)
        .expect("inspector record");
    assert_eq!(
        inspector.ownership,
        super::super::node_launch::Ownership::Pending,
        "timed-out attach on an occupied port must not claim ownership of an inspector that never opened"
    );
    assert_eq!(
        inferior.runtimes.inspectors.open_deadline(),
        None,
        "deadline clears after timeout"
    );

    let snapshot = node.harness.controller.snapshot();
    let reason = &snapshot.breakpoints[0].pending_locations[0].reason;
    assert!(
        reason.contains("9229")
            && reason.contains("already in use")
            && reason.contains("--inspect-port=0")
            && reason.contains("--inspect=127.0.0.1:0"),
        "unexpected timeout reason: {reason}"
    );
}

#[test]
fn attached_inspector_open_timeout_waits_when_port_is_free_and_keeps_ownership() {
    let mut node = Node::new();
    let deadline = Instant::now();
    {
        let inferior = node
            .harness
            .controller
            .session
            .inferior_mut()
            .expect("inferior");
        let inspector = inferior
            .runtimes
            .inspectors
            .records
            .entry(node.runtime)
            .or_default();
        inspector.ownership = super::super::node_launch::Ownership::Created;
        inspector.status = super::Status::Awaited {
            unstarted: None,
            deadline: Some(deadline),
            port: Some(9229),
        };
    }

    super::inspector_open_timeout(&mut node.harness.controller, deadline)
        .expect("timeout handler succeeds");

    let inferior = node
        .harness
        .controller
        .session
        .inferior()
        .expect("inferior");
    let inspector = inferior
        .runtimes
        .inspectors
        .records
        .get(&node.runtime)
        .expect("inspector record");
    assert_eq!(
        inspector.ownership,
        super::super::node_launch::Ownership::Created,
        "free-port wait must preserve Created ownership so a late-opening inspector is closed on detach"
    );
    assert!(
        inferior
            .runtimes
            .inspectors
            .open_deadline()
            .is_some_and(|next| next > deadline),
        "deadline advances for periodic re-check while waiting on busy JS"
    );

    let snapshot = node.harness.controller.snapshot();
    let reason = &snapshot.breakpoints[0].pending_locations[0].reason;
    assert!(
        reason.contains("waiting for Node's JS event loop") && !reason.contains("already in use"),
        "unexpected waiting reason: {reason}"
    );
}

#[test]
fn attaching_without_inspect_on_macos_explains_inspect_is_required() {
    use crate::target::fake::{FakeTrace, TargetPersonality, watch_harness_with};
    use crate::target::traits::RuntimeEnvOps as _;

    // Default trait fallback for any target that does not implement SIGUSR1 activation.
    let mut interrupted = None;
    let fallback = FakeTrace::default()
        .open_inspector_signal(crate::ThreadId::new(1), 0, &mut interrupted)
        .expect_err("default open_inspector_signal must explain --inspect");
    assert!(
        fallback.contains("--inspect"),
        "default fallback should mention --inspect: {fallback}"
    );

    // macOS target without an already-open inspector surfaces the macOS --inspect guidance.
    let mut harness = watch_harness_with(2, TargetPersonality::DarwinMach);
    harness.controller.modules.main.unwind = Arc::new(FlatUnwindInfo);
    harness
        .controller
        .session
        .inferior_mut()
        .expect("inferior")
        .origin = super::super::InferiorOrigin::Attached;
    let _model = scripted_runtime(
        &harness,
        ScriptedRuntime::inspected(ImageAddress::new(HOOK)),
    );
    super::sync_inspector_hooks(&mut harness.controller).expect("sync inspector hooks");

    let spec = BreakpointSpec::Source {
        path: "app.scripted".into(),
        line: crate::LineNumber::new(3).expect("a line"),
    };
    let reply = harness
        .edit(|reply| super::super::Edit::AddBreakpoint {
            spec,
            options: Box::default(),
            reply,
        })
        .try_recv()
        .expect("add breakpoint reply")
        .expect("breakpoint added");
    let reason = &reply.pending_locations[0].reason;
    assert!(
        reason.contains("macOS") && reason.contains("--inspect"),
        "macOS attach without --inspect should explain --inspect requirement: {reason}"
    );

    // macOS target WITH an already-open --inspect endpoint connects instead of failing.
    let mut with_inspect = watch_harness_with(2, TargetPersonality::DarwinMach);
    with_inspect.controller.modules.main.unwind = Arc::new(FlatUnwindInfo);
    with_inspect
        .controller
        .session
        .inferior_mut()
        .expect("inferior")
        .origin = super::super::InferiorOrigin::Attached;
    let model = scripted_runtime(
        &with_inspect,
        ScriptedRuntime::inspected(ImageAddress::new(HOOK)),
    );
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    *model.inspector_endpoint.lock().expect("script") = Some(Ok((addr, Arc::from(TARGET))));
    super::sync_inspector_hooks(&mut with_inspect.controller).expect("sync inspector hooks");
    let inferior = with_inspect
        .controller
        .session
        .inferior()
        .expect("inferior");
    assert!(
        inferior
            .runtimes
            .inspectors
            .records
            .values()
            .any(|inspector| matches!(inspector.status, super::Status::Connecting(..))),
        "macOS attach with existing --inspect endpoint should connect"
    );
}

#[test]
fn attached_inspector_skips_runtime_enable() {
    let mut attached = Node::new();
    let address = attached.listen();
    attached.endpoint(Ok(address));
    attached.open();
    attached.quiet();
    let attached_methods: Vec<String> = attached
        .inspectors
        .iter()
        .flat_map(FakeInspector::methods)
        .collect();
    assert!(
        !attached_methods.iter().any(|m| m == "Runtime.enable"),
        "attached target should skip Runtime.enable: {attached_methods:?}"
    );
}

#[test]
fn launched_inspector_disables_runtime_after_ownership_handshake() {
    let mut launched = phase("launched");
    let address = launched.listen();
    launched
        .harness
        .trace()
        .loopback
        .replace(Some(vec![address]));
    launched.listing();
    launched.quiet();
    let methods = |node: &Node| -> Vec<String> {
        node.inspectors
            .iter()
            .flat_map(FakeInspector::methods)
            .collect()
    };
    let initial = methods(&launched);
    assert!(
        initial.iter().any(|m| m == "Runtime.enable"),
        "launched target should enable Runtime for ownership handshake: {initial:?}"
    );
    assert!(
        !initial.iter().any(|m| m == "Runtime.disable"),
        "launched target must not disable Runtime before handshake completes: {initial:?}"
    );

    let nonce = "0123456789abcdef0123456789abcdef";
    let env = format!("MICROSCOPE_NODE_OWNERSHIP={nonce}\0");
    let target = launched
        .harness
        .controller
        .session
        .inferior()
        .expect("inferior")
        .runtimes
        .inspectors
        .records
        .get(&launched.runtime)
        .expect("inspector")
        .status
        .target()
        .expect("target")
        .clone();

    let unrelated = serde_json::json!({
        "type": "log",
        "args": [{"type": "string", "value": "hello"}],
    });
    super::inspector_preload_acknowledged_in(
        &mut launched.harness.controller,
        launched.runtime,
        env.as_bytes(),
        &unrelated,
    )
    .expect("unrelated console event");
    launched.quiet();
    let after_log = methods(&launched);
    assert!(
        !after_log.iter().any(|m| m == "Runtime.disable"),
        "unrelated console event must not disable Runtime: {after_log:?}"
    );

    let handshake = serde_json::json!({
        "type": "debug",
        "args": [
            {"type": "string", "value": "microscope ownership"},
            {"type": "string", "value": nonce},
            {"type": "string", "value": &*target},
            {"type": "string", "value": "created"},
        ],
    });
    super::inspector_preload_acknowledged_in(
        &mut launched.harness.controller,
        launched.runtime,
        env.as_bytes(),
        &handshake,
    )
    .expect("ownership handshake");
    launched.quiet();
    let after_handshake = methods(&launched);
    assert!(
        after_handshake.iter().any(|m| m == "Runtime.disable"),
        "launched target must send Runtime.disable after handshake: {after_handshake:?}"
    );
    assert_eq!(
        launched
            .harness
            .controller
            .session
            .inferior()
            .expect("inferior")
            .runtimes
            .inspectors
            .records
            .get(&launched.runtime)
            .expect("inspector")
            .ownership,
        super::super::node_launch::Ownership::Created,
    );
}

#[test]
fn large_source_map_batches_scripts_loaded_without_overflowing_event_channel() {
    let mut node = Node::new();
    let mut events = node.harness.subscribe_events();
    while events.try_recv().is_ok() {}
    let paths: Vec<Arc<str>> = (0..400)
        .map(|i| Arc::from(format!("/proj/src/mod_{i}.ts")))
        .collect();
    super::publish_scripts_loaded(&mut node.harness.controller, paths.clone());

    let mut received = Vec::new();
    loop {
        match events.try_recv() {
            Ok(ev) => received.push(ev),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
            Err(other) => panic!("event channel lagged or closed: {other:?}"),
        }
    }
    let scripts_events: Vec<_> = received
        .into_iter()
        .filter_map(|ev| match ev {
            crate::DebuggerEvent::ScriptsLoaded { paths, .. } => Some(paths),
            _ => None,
        })
        .collect();
    assert_eq!(
        scripts_events.len(),
        1,
        "expected exactly one batched ScriptsLoaded event for 400 sources"
    );
    assert_eq!(&*scripts_events[0], paths.as_slice());
}
