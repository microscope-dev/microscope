//! `microscope web` end to end: the real binary, real fixtures, and a
//! WebSocket client that speaks to it the way the page does.

use crate::support;

use std::collections::BTreeMap;
use std::io::{BufRead as _, BufReader};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use serde_json::{Value, json};
use tungstenite::client::IntoClientRequest as _;
use tungstenite::{Message, WebSocket};

use support::{Scenario, ScratchDir};

const DEADLINE: Duration = Duration::from_secs(30);

struct Web {
    child: Option<Child>,
    origin: String,
    control: String,
    view: String,
}

impl Web {
    fn start(arguments: &[&str]) -> Self {
        Self::spawn(
            Path::new("."),
            &["web", "--no-open", "--port", "0"],
            arguments,
            &[],
        )
    }

    fn start_debug(arguments: &[&str]) -> Self {
        Self::start_debug_in(Path::new("."), arguments)
    }

    fn start_debug_in(root: &Path, arguments: &[&str]) -> Self {
        Self::spawn(
            root,
            &["debug", "--web", "--no-open", "--port", "0"],
            arguments,
            &[],
        )
    }

    fn spawn(root: &Path, prefix: &[&str], arguments: &[&str], envs: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(crate::support::microscope_bin());
        cmd.current_dir(root)
            .args(prefix)
            .args(arguments)
            .env("MICROSCOPE_CACHE_DIR", cache_dir())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("start microscope web");
        let mut lines = BufReader::new(child.stdout.take().expect("stdout")).lines();
        let mut control = None;
        let mut view = None;
        for line in lines.by_ref() {
            let line = line.expect("read stdout");
            if let Some(rest) = line.strip_prefix("Open ") {
                control = Some(rest.to_owned());
            } else if let Some(rest) = line.strip_prefix("View-only link: ") {
                view = Some(rest.to_owned());
                if control.is_some() {
                    break;
                }
            }
        }
        let control = control.expect("microscope exited before printing Open link");
        let view = view.expect("microscope exited before printing View-only link");
        let origin = control.split('/').take(3).collect::<Vec<_>>().join("/");

        Self {
            child: Some(child),
            origin,
            control,
            view,
        }
    }

    fn host(&self) -> &str {
        self.origin.trim_start_matches("http://")
    }

    /// Follows a link the way a browser does and returns its cookie.
    fn cookie(&self, link: &str) -> String {
        let response = get(self.host(), link.trim_start_matches(&self.origin), &[]);
        assert!(response.starts_with("HTTP/1.1 303"), "{response}");
        let cookie = header(&response, "set-cookie").expect("a cookie");
        cookie.split(';').next().expect("a pair").to_owned()
    }

    fn page(&self, link: &str) -> Page {
        let cookie = self.cookie(link);
        Page::connect(self.host(), Some(&cookie), Some(&self.origin)).expect("the page connects")
    }

    fn control(&self) -> Page {
        self.page(&self.control.clone())
    }

    fn stop(mut self) -> std::process::ExitStatus {
        let mut child = self.child.take().expect("running");
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(i32::try_from(child.id()).expect("a pid")),
            nix::sys::signal::Signal::SIGTERM,
        )
        .expect("signal microscope web");
        let (exited, exit) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = exited.send(child.wait());
            child
        });
        exit.recv_timeout(DEADLINE)
            .expect("microscope web exits on SIGTERM")
            .expect("wait")
    }
}

impl Drop for Web {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn cache_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("target/image-cache")
}

/// A plain HTTP/1.1 GET to `address`, naming `host`, returning the head and body as text.
fn get_as(address: &str, host: &str, path: &str, headers: &[(&str, &str)]) -> String {
    use std::io::{Read as _, Write as _};

    let mut stream = TcpStream::connect(address).expect("connect");
    stream.set_read_timeout(Some(DEADLINE)).expect("timeout");
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n");
    for (name, value) in headers {
        request.extend([name, ": ", value, "\r\n"]);
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).expect("send");
    let mut response = Vec::new();
    stream.read_to_end(&mut response).expect("read");
    String::from_utf8_lossy(&response).into_owned()
}

fn get(host: &str, path: &str, headers: &[(&str, &str)]) -> String {
    get_as(host, host, path, headers)
}

fn raw_get(address: &str, host: &str, path: &str) -> String {
    get_as(address, host, path, &[])
}

fn header<'a>(response: &'a str, name: &str) -> Option<&'a str> {
    response.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

struct Page {
    socket: WebSocket<TcpStream>,
    hello: Value,
    events: Vec<Value>,
    responses: BTreeMap<u64, Value>,
    binaries: BTreeMap<u32, Vec<u8>>,
    next: u32,
}

impl Page {
    fn connect(host: &str, cookie: Option<&str>, origin: Option<&str>) -> Result<Self, u16> {
        let mut request = format!("ws://{host}/api/ws")
            .into_client_request()
            .expect("a request");
        if let Some(cookie) = cookie {
            request
                .headers_mut()
                .insert("Cookie", cookie.parse().expect("a header"));
        }
        if let Some(origin) = origin {
            request
                .headers_mut()
                .insert("Origin", origin.parse().expect("a header"));
        }

        let stream = TcpStream::connect(host).expect("connect");
        stream.set_read_timeout(Some(DEADLINE)).expect("timeout");
        let (socket, _) = match tungstenite::client(request, stream) {
            Ok(connected) => connected,
            Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response))) => {
                return Err(response.status().as_u16());
            }
            Err(error) => panic!("the handshake failed: {error}"),
        };

        let mut page = Self {
            socket,
            hello: Value::Null,
            events: Vec::new(),
            responses: BTreeMap::new(),
            binaries: BTreeMap::new(),
            next: 1,
        };
        page.hello = page.read().expect("a hello");
        assert_eq!(page.hello["type"], "hello", "{}", page.hello);
        Ok(page)
    }

    /// Reads the next text frame, keeping binary frames by their id.
    fn read(&mut self) -> Option<Value> {
        loop {
            match self.socket.read() {
                Ok(Message::Text(text)) => {
                    return Some(serde_json::from_str(text.as_str()).expect("JSON"));
                }
                Ok(Message::Binary(bytes)) => {
                    let (id, rest) = bytes.split_at(4);
                    let id = u32::from_le_bytes(id.try_into().expect("four bytes"));
                    assert!(
                        self.binaries.insert(id, rest.to_vec()).is_none(),
                        "two binary frames for {id}"
                    );
                }
                Ok(Message::Close(_))
                | Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    return None;
                }
                Ok(_) => {}
                Err(error) => panic!("reading the socket failed: {error}"),
            }
        }
    }

    fn pump(&mut self) {
        let message = self.read().expect("the socket closed");
        match message["type"].as_str() {
            Some("event") => self.events.push(message),
            Some("response") => {
                let id = message["id"].as_u64().expect("an id");
                assert!(self.responses.insert(id, message).is_none(), "two answers");
            }
            _ => panic!("an unexpected message: {message}"),
        }
    }

    fn send(&mut self, command: &str, arguments: impl Into<Value>) -> u32 {
        let arguments: Value = arguments.into();
        let id = self.next;
        self.next += 1;
        self.send_raw(
            &json!({"type": "request", "id": id, "command": command, "arguments": arguments}),
        );
        id
    }

    fn send_raw(&mut self, message: &Value) {
        self.socket
            .send(Message::Text(message.to_string().into()))
            .expect("send");
    }

    fn answer(&mut self, id: u32) -> Value {
        while !self.responses.contains_key(&u64::from(id)) {
            self.pump();
        }
        self.responses.remove(&u64::from(id)).expect("just seen")
    }

    fn ok(&mut self, command: &str, arguments: Value) -> Value {
        let id = self.send(command, arguments);
        let answer = self.answer(id);
        assert_eq!(answer["success"], true, "{command}: {answer}");
        answer["body"].clone()
    }

    /// Waits for an event, skipping the ones before it.
    fn event(&mut self, name: &str, matches: impl Fn(&Value) -> bool) -> Value {
        loop {
            if let Some(index) = self
                .events
                .iter()
                .position(|event| event["event"] == name && matches(&event["body"]))
            {
                return self.events.drain(..=index).next_back().expect("one");
            }
            self.pump();
        }
    }

    /// Breaks at `function` and runs the program to it, returning the
    /// stopped thread's top frame.
    fn stop_in(&mut self, function: &str) -> (i64, i64) {
        self.ok(
            "setFunctionBreakpoints",
            json!({"breakpoints": [{"name": function}]}),
        );
        self.ok("configurationDone", json!({}));
        self.top_frame()
    }

    fn top_frame(&mut self) -> (i64, i64) {
        let stopped = self.event("stopped", |_| true);
        let thread = stopped["body"]["threadId"].as_i64().expect("a thread");
        let trace = self.ok("stackTrace", json!({"threadId": thread, "levels": 1}));
        (
            thread,
            trace["stackFrames"][0]["id"].as_i64().expect("a frame"),
        )
    }
}

fn fixture(name: &str) -> String {
    Scenario::fixture(name).display().to_string()
}

#[test]
fn concurrent_requests_each_get_their_own_answer_and_bytes() {
    let web = Web::start_debug(&[&fixture("basic")]);
    let mut page = web.control();
    assert_eq!(page.hello["role"], "control");
    assert_eq!(page.hello["status"], "loaded");
    assert!(
        page.hello["links"]["view"].as_str().is_some(),
        "{}",
        page.hello
    );

    let (thread, frame) = page.stop_in("breakpoint_target");
    let value = page.ok(
        "evaluate",
        json!({"expression": "microscope_value", "frameId": frame, "context": "watch"}),
    );
    let address = value["memoryReference"]
        .as_str()
        .expect("an address")
        .to_owned();

    // Every request goes out before any answer is read. Reads of different
    // lengths make bytes that land with the wrong request fail.
    let reads = [8_u32, 4, 2, 1, 7];
    let ids = reads
        .iter()
        .map(|count| {
            page.send(
                "readMemory",
                json!({"memoryReference": address, "count": count}),
            )
        })
        .collect::<Vec<_>>();
    let threads = page.send("threads", json!({}));
    let trace = page.send("stackTrace", json!({"threadId": thread}));
    let wrong = page.send("evaluate", json!({"expression": "1 +", "frameId": frame}));

    assert!(
        page.answer(threads)["body"]["threads"]
            .as_array()
            .is_some_and(|threads| !threads.is_empty())
    );
    assert_eq!(
        page.answer(trace)["body"]["stackFrames"][0]["name"],
        "breakpoint_target"
    );
    let wrong = page.answer(wrong);
    assert_eq!(wrong["success"], false, "{wrong}");
    assert!(
        wrong["message"]
            .as_str()
            .is_some_and(|message| !message.is_empty()),
        "{wrong}"
    );

    let value = 0x1122_3344_5566_7788_u64.to_le_bytes();
    for (id, count) in ids.into_iter().zip(reads) {
        let answer = page.answer(id);
        assert_eq!(answer["success"], true, "{answer}");
        assert_eq!(answer["binary"], "data", "{answer}");
        assert!(
            answer["body"].get("data").is_none(),
            "bytes stay out of JSON: {answer}"
        );
        let bytes = page.binaries.remove(&id).expect("the bytes came first");
        assert_eq!(bytes, value[..count as usize], "request {id}");
    }
    assert!(page.binaries.is_empty(), "{:?}", page.binaries.keys());
}

#[test]
fn a_drawing_brings_its_buffer_as_one_binary_frame() {
    let web = Web::start_debug(&[&fixture("life")]);
    let mut page = web.control();
    page.ok(
        "setBreakpoints",
        json!({
            "source": {"path": Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c/life/life.c")},
            "breakpoints": [{"line": 55}],
        }),
    );
    page.ok("configurationDone", json!({}));
    let (_, frame) = page.top_frame();

    let renderers = page.ok("microscope/renderers", json!({}));
    let heatmap = renderers["renderers"]
        .as_array()
        .expect("renderers")
        .iter()
        .find(|renderer| renderer["name"] == "heatmap")
        .expect("the built-in heatmap")
        .clone();
    let renderer_req = page.send("microscope/renderer", json!({"digest": heatmap["digest"]}));
    let renderer_reply = page.answer(renderer_req);
    assert_eq!(renderer_reply["binary"], "wasm", "{renderer_reply}");
    assert_eq!(
        renderer_reply["body"]["renderer"]["digest"],
        heatmap["digest"]
    );

    let draw = page.send(
        "microscope/draw",
        json!({"frameId": frame, "expression": "life.cells", "renderer": "heatmap"}),
    );
    let drawing = page.answer(draw);
    assert_eq!(drawing["binary"], "data", "{drawing}");
    let raw = page.binaries.remove(&draw).expect("bytes");
    let microscope_cli::dap::draw::HostValue::Record(fields) =
        microscope_cli::dap::draw::decode_value(&raw).expect("decode visual inputs")
    else {
        panic!("expected record input");
    };
    let (_, microscope_cli::dap::draw::HostValue::List(rows)) = &fields[0] else {
        panic!("expected list of rows");
    };
    assert_eq!(rows.len(), 48);
    let mut flat = Vec::new();
    for row in rows {
        let microscope_cli::dap::draw::HostValue::Array { kind, bytes } = row else {
            panic!("expected u8 array row");
        };
        assert_eq!(*kind, microscope_cli::dap::draw::ArrayKind::U8);
        assert_eq!(bytes.len(), 64);
        flat.extend_from_slice(bytes);
    }
    assert_eq!(flat, life_step(&life_seed()));

    let missing = page.send(
        "microscope/draw",
        json!({"frameId": frame, "expression": "life", "renderer": "nowhere"}),
    );
    let missing = page.answer(missing);
    assert_eq!(missing["success"], false);
    assert!(
        missing["message"]
            .as_str()
            .is_some_and(|text| text.contains("nowhere")),
        "{missing}"
    );
}

#[test]
fn a_viewer_watches_and_the_controller_sees_who_is_here() {
    let web = Web::start_debug(&[&fixture("basic")]);
    let mut control = web.control();
    let mut viewer = web.page(&web.view.clone());
    assert_eq!(viewer.hello["role"], "view");
    assert_eq!(
        viewer.hello["links"],
        Value::Null,
        "a viewer never sees the control link"
    );
    control.event("microscope/presence", |body| {
        body["notice"]
            .as_str()
            .is_some_and(|notice| notice.starts_with("Viewer"))
            && body["pages"]
                .as_array()
                .is_some_and(|pages| pages.len() == 2)
    });

    for (command, arguments) in [
        ("configurationDone", json!({})),
        ("continue", json!({"threadId": 1})),
        (
            "evaluate",
            json!({"expression": "x = 1", "context": "repl"}),
        ),
        (
            "writeMemory",
            json!({"memoryReference": "0x1000", "data": "AA=="}),
        ),
    ] {
        let id = viewer.send(command, arguments);
        let answer = viewer.answer(id);
        assert_eq!(answer["error"], "refused", "{command}: {answer}");
    }

    control.stop_in("breakpoint_target");
    viewer.event("stopped", |_| true);
    let (_, frame) = viewer.top_frame_after_stop();
    viewer.ok(
        "evaluate",
        json!({"expression": "microscope_value", "frameId": frame}),
    );

    drop(viewer);
    control.event("microscope/presence", |body| {
        body["pages"]
            .as_array()
            .is_some_and(|pages| pages.len() == 1)
    });
}

impl Page {
    fn top_frame_after_stop(&mut self) -> (i64, i64) {
        let threads = self.ok("threads", json!({}));
        let thread = threads["threads"][0]["id"].as_i64().expect("a thread");
        let trace = self.ok("stackTrace", json!({"threadId": thread, "levels": 1}));
        (
            thread,
            trace["stackFrames"][0]["id"].as_i64().expect("a frame"),
        )
    }
}

#[test]
fn only_this_servers_own_pages_may_connect() {
    let web = Web::start_debug(&[]);
    let cookie = web.cookie(&web.control.clone());
    let host = web.host().to_owned();
    let origin = web.origin.clone();

    assert_eq!(
        Page::connect(&host, None, Some(&origin)).err(),
        Some(403),
        "no cookie"
    );
    assert_eq!(
        Page::connect(&host, Some(&cookie), None).err(),
        Some(403),
        "no Origin"
    );
    for elsewhere in [
        "http://evil.example",
        "http://127.0.0.1:1",
        "https://127.0.0.1",
    ] {
        assert_eq!(
            Page::connect(&host, Some(&cookie), Some(elsewhere)).err(),
            Some(403),
            "{elsewhere}"
        );
    }
    assert_eq!(
        Page::connect(&host, Some("microscope-1=c-guess"), Some(&origin)).err(),
        Some(403),
        "a guessed token"
    );
    assert!(Page::connect(&host, Some(&cookie), Some(&origin)).is_ok());

    // DNS rebinding: a page on evil.example that resolves to this server.
    for path in ["/api/local", "/app/debug/start", "/api/captures/0"] {
        let rebound = raw_get(&host, "evil.example:7341", path);
        assert!(
            rebound.starts_with("HTTP/1.1 421") || rebound.starts_with("HTTP/1.1 403"),
            "{path}: {rebound}"
        );
    }
}

#[test]
fn the_app_and_its_routes_are_served_and_the_token_leaves_the_address_bar() {
    let web = Web::start_debug(&[]);
    let host = web.host().to_owned();

    let link = web.control.trim_start_matches(&web.origin).to_owned();
    let redirect = raw_get(&host, &host, &link);
    assert_eq!(
        header(&redirect, "location"),
        Some("/app/debug/start"),
        "{redirect}"
    );
    let cookie = header(&redirect, "set-cookie").expect("a cookie");
    assert!(
        cookie.ends_with("; Path=/; HttpOnly; SameSite=Strict"),
        "{cookie}"
    );
    let kept = raw_get(&host, &host, "/app/debug/s/local?frame=0&token=v-x&line=3");
    assert!(
        kept.starts_with("HTTP/1.1 403"),
        "a wrong token is refused: {kept}"
    );

    let index =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("build/web/index.html"));
    for route in [
        "/",
        "/app",
        "/app/debug/start",
        "/app/dashboards/local",
        "/app/no/such/page",
    ] {
        let page = raw_get(&host, &host, route);
        assert!(page.starts_with("HTTP/1.1 200"), "{route}: {page}");
        assert_eq!(
            header(&page, "content-type"),
            Some("text/html; charset=utf-8")
        );
        assert_eq!(header(&page, "cache-control"), Some("no-store"));
        if let Ok(index) = &index {
            assert!(page.ends_with(index.as_str()), "{route} is the app");
        }
    }

    for missing in [
        "/elsewhere",
        "/assets/nothing.js",
        "/api/nothing",
        "/../Cargo.toml",
    ] {
        let answer = raw_get(&host, &host, missing);
        assert!(answer.starts_with("HTTP/1.1 404"), "{missing}: {answer}");
    }

    let local = raw_get(&host, &host, "/api/local");
    let body: Value =
        serde_json::from_str(local.split("\r\n\r\n").nth(1).expect("a body")).expect("JSON");
    assert_eq!(body["mode"], "local");
    assert_eq!(body["target"], "launcher");
    assert_eq!(body["page"], "/app/debug/start");
    assert_eq!(body["role"], Value::Null, "no cookie, no role");
}

#[test]
fn the_launcher_starts_a_program_and_starts_over_when_it_ends() {
    let web = Web::start_debug(&[]);
    let mut page = web.control();
    assert_eq!(page.hello["status"], "idle");

    // A launch is answered once the program is loaded, before it runs, and every page hears it.
    let mut viewer = web.page(&web.view.clone());
    page.ok("launch", json!({"program": fixture("basic")}));
    let loaded = viewer.event("microscope/status", |_| true);
    assert_eq!(loaded["body"]["status"], "loaded");
    assert_eq!(web.control().hello["status"], "loaded");
    page.stop_in("breakpoint_target");

    page.ok("disconnect", json!({"terminateDebuggee": true}));
    page.event("microscope/sessionEnded", |_| true);

    // A fresh session takes the next program, and a bad one fails at once with the reason.
    let missing = page.send("launch", json!({"program": "/no/such/program"}));
    let failed = page.answer(missing);
    assert_eq!(failed["success"], false);
    assert!(
        failed["message"]
            .as_str()
            .is_some_and(|text| text.contains("/no/such/program")),
        "{failed}"
    );
    page.ok("launch", json!({"program": fixture("basic")}));
    page.stop_in("breakpoint_target");

    // A viewer may not start anything.
    let refused = viewer.send("launch", json!({"program": fixture("basic")}));
    assert_eq!(viewer.answer(refused)["error"], "refused");
}

#[test]
fn every_page_hears_that_a_continued_program_runs() {
    let web = Web::start_debug(&[&fixture("basic")]);
    let mut page = web.control();
    let mut viewer = web.page(&web.view.clone());
    let (thread, _) = page.stop_in("breakpoint_target");
    viewer.event("stopped", |_| true);

    // DAP sends no event for a continue a client asked for, but every page must know the
    // program runs, until it stops at the second call.
    page.ok("continue", json!({"threadId": thread}));
    viewer.events.clear();
    loop {
        viewer.pump();
        let names: Vec<_> = viewer.events.iter().map(|event| &event["event"]).collect();
        assert!(
            !names.contains(&&json!("stopped")),
            "the program stopped again before it was said to run: {names:?}"
        );
        if names.contains(&&json!("continued")) {
            break;
        }
    }
    viewer.event("stopped", |_| true);
}

#[test]
fn breakpoints_a_controller_sets_reach_every_page_and_new_ones() {
    let web = Web::start_debug(&[]);
    let mut control = web.control();
    let mut viewer = web.page(&web.view.clone());
    assert_eq!(control.hello["breakpoints"], Value::Null);

    let list =
        json!({"lines": [{"path": "/src/a.rs", "breakpoints": [{"line": 7, "enabled": false}]}]});
    control.ok("microscope/breakpoints", list.clone());
    let heard = viewer.event("microscope/breakpoints", |_| true);
    assert_eq!(heard["body"]["breakpoints"], list);
    assert_eq!(web.page(&web.view.clone()).hello["breakpoints"], list);

    let refused = viewer.send("microscope/breakpoints", json!({}));
    assert_eq!(viewer.answer(refused)["error"], "refused");
    assert_eq!(web.control().hello["breakpoints"], list);
}

#[test]
fn only_controllers_list_processes_to_attach_to() {
    let web = Web::start_debug(&[]);
    let host = web.host().to_owned();
    let control = web.cookie(&web.control.clone());
    let view = web.cookie(&web.view.clone());

    let listed = get(&host, "/api/processes", &[("Cookie", &control)]);
    assert!(listed.starts_with("HTTP/1.1 200"), "{listed}");
    let body: Value =
        serde_json::from_str(listed.split("\r\n\r\n").nth(1).expect("a body")).expect("JSON");
    assert!(
        body["processes"]
            .as_array()
            .is_some_and(|all| !all.is_empty())
    );

    assert!(get(&host, "/api/processes", &[("Cookie", &view)]).starts_with("HTTP/1.1 403"));
    assert!(get(&host, "/api/processes", &[]).starts_with("HTTP/1.1 403"));
}

#[test]
fn malformed_messages_are_answered_and_binary_ones_close_the_page() {
    let web = Web::start_debug(&[]);
    let mut page = web.control();
    page.send_raw(&json!({"type": "nonsense"}));
    let notice = page.event("microscope/notice", |_| true);
    assert!(
        notice["body"]["message"]
            .as_str()
            .is_some_and(|text| text.contains("malformed")),
        "{notice}"
    );
    let initialize = page.send("initialize", json!({}));
    assert_eq!(page.answer(initialize)["error"], "refused");

    page.socket
        .send(Message::Binary(vec![1, 2, 3].into()))
        .expect("send");
    while page.read().is_some() {}
}

#[test]
fn stopping_the_server_ends_the_program_it_launched() {
    let web = Web::start_debug(&[&fixture("basic")]);
    let mut page = web.control();
    page.ok(
        "setFunctionBreakpoints",
        json!({"breakpoints": [{"name": "breakpoint_target"}]}),
    );
    page.ok("configurationDone", json!({}));
    let process = page.event("process", |_| true)["body"]["systemProcessId"]
        .as_i64()
        .expect("the process id");
    page.event("stopped", |_| true);
    assert!(support::process_alive(process));

    let status = web.stop();
    assert!(status.success(), "{status}");
    assert!(
        !support::process_alive(process),
        "the debuggee outlived microscope web"
    );
}

#[test]
fn captures_are_served_by_number_to_pages_with_a_link() {
    let scratch = ScratchDir::new("web-captures");
    let mut bytes = microscope::object::OBJECT_MAGIC.to_vec();
    bytes.extend(b"rest of the capture");
    let capture = scratch.path().join("a.usprof");
    std::fs::write(&capture, &bytes).expect("write a capture");

    let web = Web::start(&[&capture.display().to_string()]);
    assert!(
        web.control.contains("/app/dashboards/local?token="),
        "{}",
        web.control
    );
    let cookie = web.cookie(&web.control.clone());
    let host = web.host().to_owned();

    let served = get(&host, "/api/captures/0", &[("Cookie", &cookie)]);
    assert!(served.starts_with("HTTP/1.1 200"), "{served}");
    assert!(served.as_bytes().ends_with(&bytes));
    assert!(get(&host, "/api/captures/0", &[]).starts_with("HTTP/1.1 403"));
    assert!(get(&host, "/api/captures/1", &[("Cookie", &cookie)]).starts_with("HTTP/1.1 404"));
}

fn recording_checkout(run: &Path) -> Child {
    let mut recorder = Command::new(support::microscope_bin())
        .args(["run", "--collect", "metrics,logs,traces", "-o"])
        .arg(run)
        .args([
            "--",
            "python3",
            "-B",
            "-c",
            "import checkout; checkout.checkout(); print('ready', flush=True); input()",
        ])
        .env("PYTHONPATH", "tests/fixtures/telemetry/python")
        .env_remove("OTEL_EXPORTER_OTLP_ENDPOINT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut ready = String::new();
    BufReader::new(recorder.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready.trim(), "ready");
    recorder
}

#[test]
fn dashboard_reads_the_same_run_live_and_after_recording() {
    use std::io::Write as _;

    let scratch = ScratchDir::new("web-run");
    let run = scratch.path().join("run");
    let mut recorder = recording_checkout(&run);
    let board = scratch.path().join("board.json");
    std::fs::write(&board, r#"{"title":"Checkout"}"#).unwrap();
    let web = Web::start(&[
        "--run",
        run.to_str().unwrap(),
        "--dashboard",
        board.to_str().unwrap(),
    ]);
    std::fs::remove_file(board).unwrap();
    assert!(web.control.contains("/app/dashboards/local?token="));
    let cookie = web.cookie(&web.view);
    let read = |path| {
        let response = get(web.host(), path, &[("Cookie", &cookie)]);
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    assert_eq!(read("/api/local")["target"], "run");
    let info = read("/api/run");
    assert_eq!(info["active"], true);
    assert_eq!(info["dashboard"]["title"], "Checkout");
    assert!(info["capture"].is_null());
    assert!(!info.to_string().contains(".sock"));
    assert!(get(web.host(), "/api/run", &[]).starts_with("HTTP/1.1 403"));
    assert!(
        get(
            web.host(),
            "/api/source/README.md",
            &[("Cookie", &web.cookie(&web.control))]
        )
        .starts_with("HTTP/1.1 404")
    );
    assert!(read("/api/run/schema")["tables"].is_array());
    assert!(get(web.host(), "/visualizer-frame", &[]).starts_with("HTTP/1.1 200"));

    let client = ureq::Agent::config_builder()
        .timeout_global(Some(DEADLINE))
        .http_status_as_error(false)
        .build()
        .new_agent();
    let post = |op: &str, origin: &str, request: &Value| {
        client
            .post(format!("{}/api/run/{op}", web.origin))
            .header("Cookie", &cookie)
            .header("Origin", origin)
            .header("Content-Type", "application/json")
            .send(request.to_string().as_bytes())
            .unwrap()
    };
    let query = |op, request: &Value| {
        let mut response = post(op, &web.origin, request);
        let body = response.body_mut().read_to_string().unwrap();
        assert_eq!(response.status(), 200, "{body}");
        serde_json::from_str::<Value>(&body).unwrap()
    };
    let sql = "SELECT ts, value FROM metrics WHERE name = 'checkout.latency_ms' ORDER BY ts";
    let req = json!({"sql": sql, "service":"checkout", "environment":"staging"});
    assert_eq!(post("query", "http://elsewhere", &req).status(), 403);
    for invalid in [
        json!({"sql":sql,"path":"/tmp"}),
        json!({"sql":sql,"from_ns":1}),
        json!({"sql":sql,"from_ns":"2","to_ns":"1"}),
        json!({"sql":"DROP TABLE logs"}),
    ] {
        assert_eq!(post("query", &web.origin, &invalid).status(), 400);
    }
    let mut stream =
        BufReader::new(post("follow", &web.origin, &req).into_body().into_reader()).lines();
    let mut next = || serde_json::from_str::<Value>(&stream.next().unwrap().unwrap()).unwrap();
    assert_eq!(next()["type"], "meta");
    let first = next()["values"].clone();
    assert!(first[0].is_string());
    let live = query("query", &req);
    assert_eq!(live["rows"][0], first);
    assert_eq!(live["rows"].as_array().unwrap().len(), 3);
    let window = json!({"sql": sql, "from_ns":live["rows"][2][0]});
    assert_eq!(query("query", &window)["rows"].as_array().unwrap().len(), 1);
    let bounded = json!({"sql":"SELECT value FROM metrics WHERE ts < now() AND name = 'checkout.latency_ms'", "to_ns":first[0]});
    assert_eq!(query("query", &bounded)["rows"], json!([[0.0]]));
    assert_eq!(
        query("explain", &window)["window"]["from_ns"],
        window["from_ns"]
    );
    let count = json!({"sql":"SELECT count(*) AS n FROM spans WHERE service = 'checkout' OR service = 'inventory'", "service":"checkout"});
    assert_eq!(query("query", &count)["rows"], json!([["3"]]));
    let linked = json!({"sql":"SELECT count(*) AS n FROM logs", "trace_id":"0123456789abcdef0123456789abcdef"});
    assert_eq!(query("query", &linked)["rows"], json!([["2"]]));

    recorder.stdin.take().unwrap().write_all(b"\n").unwrap();
    assert!(recorder.wait().unwrap().success());
    assert_eq!(read("/api/run")["active"], false);
    assert_eq!(query("query", &linked)["rows"], json!([["2"]]));
    assert_eq!(query("query", &req), live);
    assert_eq!(post("follow", &web.origin, &req).status(), 409);
    assert_run_matches_cli(&run, sql, &live["rows"]);
}

fn assert_run_matches_cli(run: &Path, sql: &str, expected: &Value) {
    let cli = Command::new(support::microscope_bin())
        .args(["sql", sql, "--format", "json", "--run"])
        .arg(run)
        .output()
        .unwrap();
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let result = serde_json::from_slice::<Value>(&cli.stdout).unwrap();
    let rows = result["rows"].as_array().unwrap();
    assert_eq!(rows.len(), expected.as_array().unwrap().len());
    for (index, row) in rows.iter().enumerate() {
        assert_eq!(row["ts"].to_string(), expected[index][0]);
        assert_eq!(row["value"], expected[index][1]);
    }
}

#[test]
fn controllers_read_any_source_and_viewers_only_theirs() {
    let web = Web::start_debug(&[]);
    let host = web.host().to_owned();
    let control = web.cookie(&web.control.clone());
    let view = web.cookie(&web.view.clone());
    let read = |cookie: &str, path: &Path| {
        get(
            &host,
            &format!("/api/source{}", path.display()),
            &[("Cookie", cookie)],
        )
    };

    // The test runs in the crate's root, which microscope web serves.
    let inside = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c/basic.c");
    let text = std::fs::read_to_string(&inside).expect("the fixture");
    for cookie in [&control, &view] {
        let answer = read(cookie, &inside);
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.ends_with(&text));
    }

    let scratch = ScratchDir::new("web-sources");
    let outside = scratch.path().join("secret.c");
    std::fs::write(&outside, "int secret;").expect("write");
    let link = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/web-test-link.c");
    let _ = std::fs::remove_file(&link);
    std::os::unix::fs::symlink(&outside, &link).expect("symlink");
    let missing = scratch.path().join("missing.c");
    // Climbs out of the root by its text: a missing file there must not look
    // as if it were inside.
    let climb = |to: &Path| {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../".repeat(64))
            .join(to.strip_prefix("/").expect("an absolute path"))
    };
    let (climbed_outside, climbed_missing) = (climb(&outside), climb(&missing));

    assert!(read(&control, &outside).ends_with("int secret;"));
    assert!(read(&control, &missing).starts_with("HTTP/1.1 404"));
    // A viewer cannot read outside the root, through a link either, nor tell
    // a missing file from one that exists.
    for path in [
        &outside,
        &link,
        &missing,
        &climbed_outside,
        &climbed_missing,
    ] {
        let answer = read(&view, path);
        assert!(
            answer.starts_with("HTTP/1.1 403"),
            "{}: {answer}",
            path.display()
        );
    }
    let _ = std::fs::remove_file(&link);

    let directory = read(&control, scratch.path());
    assert!(directory.starts_with("HTTP/1.1 404"), "{directory}");
    let unauthenticated = get(&host, &format!("/api/source{}", inside.display()), &[]);
    assert!(
        unauthenticated.starts_with("HTTP/1.1 403"),
        "{unauthenticated}"
    );
}

#[test]
fn bad_targets_fail_at_once_with_a_clear_message() {
    let scratch = ScratchDir::new("web-errors");
    let text = scratch.path().join("notes.txt");
    std::fs::write(&text, "hello").expect("write");
    let missing = scratch.path().join("missing");

    for (prefix, arguments, says) in [
        (
            &["web", "--no-open", "--port", "0"][..],
            vec![
                "--run".into(),
                scratch.path().display().to_string(),
                text.display().to_string(),
            ],
            "cannot be combined",
        ),
        (
            &["web", "--no-open", "--port", "0"][..],
            vec![missing.display().to_string()],
            "missing does not exist",
        ),
        (
            &["web", "--no-open", "--port", "0"][..],
            vec![text.display().to_string()],
            "is not a program, a core dump, or a .usprof capture",
        ),
        (
            &["web", "--no-open", "--port", "0"][..],
            vec![fixture("basic")],
            "use `microscope debug --web",
        ),
        (
            &["debug", "--web", "--no-open", "--port", "0"][..],
            vec!["-p".to_owned(), "0".to_owned()],
            "positive process id",
        ),
        (
            &["debug", "--web", "--no-open", "--port", "0"][..],
            vec!["--stop-at-entry".to_owned()],
            "--stop-at-entry applies",
        ),
        (
            &["debug", "--web", "--no-open", "--port", "0"][..],
            vec!["--views-dir".to_owned(), text.display().to_string()],
            "is not a directory",
        ),
    ] {
        let output = Command::new(crate::support::microscope_bin())
            .args(prefix)
            .args(&arguments)
            .output()
            .expect("run microscope");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{prefix:?} {arguments:?}: {stderr}"
        );
        assert!(stderr.contains(says), "{prefix:?} {arguments:?}: {stderr}");
        assert!(output.stdout.is_empty(), "no link for a target that fails");
    }

    let taken = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = taken.local_addr().expect("address").port().to_string();
    let output = Command::new(crate::support::microscope_bin())
        .args(["debug", "--web", "--no-open", "--port", &port])
        .output()
        .expect("run microscope debug --web");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!("failed to listen on 127.0.0.1:{port}")),
        "{stderr}"
    );
}

#[test]
fn repository_views_reload_and_only_dashboard_sources_are_listed() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let scratch = ScratchDir::new("web-repository-views");
    let root = scratch.path();
    let web = Web::start_debug_in(root, &["--cwd", "/", &fixture("life")]);
    let mut page = web.control();
    let cookie = web.cookie(&web.view);
    let list = || {
        let response = get(web.host(), "/api/visualizers", &[("Cookie", &cookie)]);
        assert!(response.starts_with("HTTP/1.1 200"));
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    assert!(get(web.host(), "/api/visualizers", &[]).starts_with("HTTP/1.1 403"));
    assert!(
        get(
            web.host(),
            "/api/visualizers",
            &[("Cookie", &cookie), ("Origin", "null")]
        )
        .starts_with("HTTP/1.1 403")
    );
    assert_eq!(list(), json!([]));

    let staging = root.join("staging");
    fs::create_dir(&staging).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c/life");
    fs::copy(fixtures.join("life.views"), staging.join("life.views")).unwrap();
    fs::copy(fixture("life.wasm"), staging.join("life.wasm")).unwrap();
    let life_wasm = fs::read(fixture("life.wasm")).unwrap();
    fs::write(staging.join("not-wasm.wasm"), b"not a wasm module").unwrap();
    fs::write(staging.join("big.wasm"), vec![0u8; 5 * 1024 * 1024]).unwrap();
    fs::write(root.join("outside.wasm"), &life_wasm).unwrap();
    symlink(root.join("outside.wasm"), staging.join("escape.wasm")).unwrap();
    let views = root.join(".microscope/views");
    fs::create_dir(root.join(".microscope")).unwrap();
    fs::rename(&staging, &views).unwrap();
    let listed = list();
    let entries = listed.as_array().expect("visualizer list");
    assert_eq!(entries.len(), 1, "{listed}");
    assert_eq!(entries[0]["file"], "life.wasm");
    assert_eq!(entries[0]["names"], json!(["life"]));
    assert!(entries[0]["wasm"].as_str().is_some_and(|s| !s.is_empty()));
    page.event("microscope/viewsChanged", |_| true);
    let renderers = page.ok("microscope/renderers", json!({}));
    assert!(
        renderers["renderers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["name"] == "life")
    );

    symlink(root.join("outside.wasm"), root.join("link")).unwrap();
    fs::rename(root.join("link"), views.join("life.wasm")).unwrap();
    page.event("microscope/viewsChanged", |_| true);
    let renderers = page.ok("microscope/renderers", json!({}));
    assert!(
        renderers["renderers"]
            .as_array()
            .unwrap()
            .iter()
            .all(|r| r["name"] != "life")
    );

    fs::rename(&views, &staging).unwrap();
    symlink(&staging, &views).unwrap();
    assert_eq!(list(), json!([]));
}

#[test]
fn views_given_on_the_command_line_draw_and_reload_when_their_files_change() {
    let scratch = ScratchDir::new("web-views");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c/life");
    std::fs::copy(
        fixtures.join("life.views"),
        scratch.path().join("life.views"),
    )
    .expect("copy");
    std::fs::copy(fixture("life.wasm"), scratch.path().join("life.wasm")).expect("copy");
    let views = scratch.path().display().to_string();
    let web = Web::start_debug(&["--views-dir", &views, &fixture("life")]);

    // The sandbox page: renderers run where they reach nothing.
    let frame = raw_get(web.host(), web.host(), "/visualizer-frame");
    assert!(frame.starts_with("HTTP/1.1 200"), "{frame}");
    let policy = header(&frame, "content-security-policy").expect("a policy");
    for directive in [
        "sandbox allow-scripts",
        "default-src 'none'",
        "'wasm-unsafe-eval'",
        "worker-src blob:",
    ] {
        assert!(policy.contains(directive), "{policy}");
    }
    assert!(!policy.contains("'unsafe-eval'"), "{policy}");
    assert!(frame.contains("const WORKER_SOURCE = \""), "{frame}");

    let mut page = web.control();
    page.ok(
        "setBreakpoints",
        json!({
            "source": {"path": fixtures.join("life.c")},
            "breakpoints": [{"line": 55}],
        }),
    );
    page.ok("configurationDone", json!({}));
    let (_, frame) = page.top_frame();

    let digest = |page: &mut Page| {
        let renderers = page.ok("microscope/renderers", json!({}));
        let life = renderers["renderers"]
            .as_array()
            .expect("renderers")
            .iter()
            .find(|renderer| renderer["name"] == "life")
            .unwrap_or_else(|| panic!("the views' own renderer: {renderers}"))
            .clone();
        assert!(
            life["origin"]
                .as_str()
                .is_some_and(|origin| origin.ends_with("life.wasm")),
            "{life}"
        );
        life["digest"].as_str().expect("a digest").to_owned()
    };
    let before = digest(&mut page);
    let draw = page.ok(
        "microscope/draw",
        json!({"frameId": frame, "expression": "life", "renderer": "life"}),
    );
    assert_eq!(draw["offered"], true, "{draw}");

    // Append a benign custom Wasm section ("note") so the module stays valid with a new digest.
    let mut wasm = std::fs::read(scratch.path().join("life.wasm")).expect("read");
    wasm.extend_from_slice(&[0, 6, 4, b'n', b'o', b't', b'e', 1]);
    std::fs::write(scratch.path().join("life.wasm"), &wasm).expect("write");
    let changed = page.event("microscope/viewsChanged", |_| true);
    assert_eq!(changed["body"]["warnings"], json!([]), "{changed}");

    let after = digest(&mut page);
    assert_ne!(after, before);
    let reloaded_req = page.send("microscope/renderer", json!({"digest": after}));
    let reloaded = page.answer(reloaded_req);
    assert_eq!(reloaded["binary"], "wasm", "{reloaded}");

    // A broken view is reported, not fatal, and the session goes on.
    std::fs::write(
        scratch.path().join("broken.views"),
        "microscope-views 1\nnonsense\n",
    )
    .expect("write");
    let broken = page.event("microscope/viewsChanged", |_| true);
    assert!(
        broken["body"]["warnings"]
            .as_array()
            .is_some_and(|warnings| warnings.iter().any(|warning| warning
                .as_str()
                .is_some_and(|text| text.contains("broken.views")))),
        "{broken}"
    );
    page.ok("threads", json!({}));
}

fn life_step(cells: &[u8]) -> Vec<u8> {
    let (rows, columns) = (48_usize, 64_usize);
    let mut next = vec![0; cells.len()];
    for row in 0..rows {
        for column in 0..columns {
            let mut around = 0;
            for dr in [rows - 1, 0, 1] {
                for dc in [columns - 1, 0, 1] {
                    if (dr, dc) != (0, 0) {
                        around += cells[(row + dr) % rows * columns + (column + dc) % columns];
                    }
                }
            }

            let alive = cells[row * columns + column] == 1;
            next[row * columns + column] = u8::from(around == 3 || (around == 2 && alive));
        }
    }

    next
}

fn life_seed() -> Vec<u8> {
    let mut cells = vec![0; 48 * 64];
    for (row, column) in [
        (1, 2),
        (2, 3),
        (3, 1),
        (3, 2),
        (3, 3),
        (20, 30),
        (20, 31),
        (20, 32),
    ] {
        cells[row * 64 + column] = 1;
    }

    cells
}

#[test]
fn run_with_web_serves_live_and_stays_open_after_target_exits() {
    let scratch = ScratchDir::new("web-run-flag");
    let run_dir = scratch.path().join("run");
    let web = Web::spawn(
        Path::new("."),
        &["run", "--web", "--no-open", "--port", "0"],
        &[
            "--collect",
            "output",
            "-o",
            run_dir.to_str().unwrap(),
            "--",
            "python3",
            "-c",
            "print('hello-run-web', flush=True)",
        ],
        &[],
    );
    assert!(web.control.contains("/app/dashboards/local?token="));
    let cookie = web.cookie(&web.view);
    let read = |path| {
        let response = get(web.host(), path, &[("Cookie", &cookie)]);
        assert!(response.starts_with("HTTP/1.1 200"), "{path}: {response}");
        serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
    };
    assert_eq!(read("/api/local")["target"], "run");

    // Wait until the short-lived child finishes and meta.json records ended_at,
    // confirming the web UI stays alive and serves the finalized DuckDB run.
    let deadline = std::time::Instant::now() + DEADLINE;
    while std::time::Instant::now() < deadline {
        if read("/api/run")["active"] == false {
            break;
        }
        // sleep-ok: poll until short-lived child finishes and meta.json flushes
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(read("/api/run")["active"], false);
    assert!(web.stop().success());
}

#[test]
fn record_with_web_opens_recorded_capture() {
    let scratch = ScratchDir::new("web-record-flag");
    let capture = scratch.path().join("recorded.usprof");
    let web = Web::spawn(
        Path::new("."),
        &["record", "--web", "--no-open", "--port", "0"],
        &[
            "--syscalls",
            "off",
            "-o",
            capture.to_str().unwrap(),
            "--",
            "true",
        ],
        &[],
    );
    assert!(web.control.contains("/app/dashboards/local?token="));
    let cookie = web.cookie(&web.control);
    let served = get(web.host(), "/api/captures/0", &[("Cookie", &cookie)]);
    assert!(served.starts_with("HTTP/1.1 200"), "{served}");
    assert!(capture.is_file());
    assert!(web.stop().success());
}

#[test]
fn web_without_args_and_profile_without_args_open_latest_local_run() {
    let scratch = ScratchDir::new("web-latest-run");
    let state_home = scratch.path().join("state");
    let status = Command::new(support::microscope_bin())
        .env("XDG_STATE_HOME", &state_home)
        .args([
            "run",
            "--collect",
            "output,profile",
            "--",
            "python3",
            "-c",
            "print('latest-run-check')",
        ])
        .stdin(Stdio::null())
        .status()
        .expect("run microscope run");
    assert!(status.success());

    // `microscope run list --json` lists the recorded run.
    let list_out = Command::new(support::microscope_bin())
        .env("XDG_STATE_HOME", &state_home)
        .args(["run", "list", "--json"])
        .output()
        .expect("run microscope run list");
    assert!(list_out.status.success());
    let listed: Value = serde_json::from_slice(&list_out.stdout).expect("parse run list json");
    assert_eq!(listed.as_array().map(Vec::len), Some(1), "{listed}");

    // `microscope web` with no arguments opens the latest run.
    let state_str = state_home.to_str().unwrap();
    let web = Web::spawn(
        Path::new("."),
        &["web", "--no-open", "--port", "0"],
        &[],
        &[("XDG_STATE_HOME", state_str)],
    );
    assert!(web.control.contains("/app/dashboards/local?token="));
    let cookie = web.cookie(&web.view);
    let response = get(web.host(), "/api/local", &[("Cookie", &cookie)]);
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    assert!(web.stop().success());

    // `microscope web --run` with no value also opens the latest run.
    let web_run = Web::spawn(
        Path::new("."),
        &["web", "--run", "--no-open", "--port", "0"],
        &[],
        &[("XDG_STATE_HOME", state_str)],
    );
    assert!(web_run.control.contains("/app/dashboards/local?token="));
    assert!(web_run.stop().success());
}

fn setup_cpp_slice_views(scratch: &Path) -> std::path::PathBuf {
    let views_dir = scratch.join("views");
    std::fs::create_dir_all(&views_dir).expect("create views dir");
    let tree_src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/cpp/tree");
    std::fs::copy(tree_src.join("tree.views"), views_dir.join("tree.views")).expect("copy views");
    std::fs::copy(fixture("tree.wasm"), views_dir.join("tree.wasm")).expect("copy tree.wasm");
    std::fs::write(
        views_dir.join("extra.views"),
        "\
microscope-views 1
extend c++ Tree {
    visualize \"bar-chart\" {
        prefix = pool[:count]
        suffix = pool[62:]
        mid = pool[1..3]
        empty = pool[0..0]
    }
    visualize \"line-plot\" {
        too_big = pool[0..100]
    }
    visualize \"histogram\" {
        neg = pool[0..-1]
    }
}
",
    )
    .expect("write extra.views");
    views_dir
}

fn assert_cpp_slice_draw(scratch: &Path) {
    let views_dir = setup_cpp_slice_views(scratch);
    let web = Web::start_debug(&["--views-dir", views_dir.to_str().unwrap(), &fixture("tree")]);
    let mut page = web.control();
    let bp = page.ok(
        "setBreakpoints",
        json!({
            "source": {"path": "tree.cpp"},
            "breakpoints": [{"line": 44}],
        }),
    );
    assert_eq!(bp["breakpoints"][0]["verified"], true, "tree bp: {bp}");
    page.ok("configurationDone", json!({}));
    let (thread, _) = page.top_frame();
    for _ in 0..2 {
        page.ok("continue", json!({"threadId": thread}));
        page.event("stopped", |_| true);
    }
    let (_, frame) = page.top_frame_after_stop();

    let mut draw_ok = |renderer: &str| {
        let req = page.send(
            "microscope/draw",
            json!({"frameId": frame, "expression": "tree", "renderer": renderer}),
        );
        let reply = page.answer(req);
        assert_eq!(reply["body"]["problem"], Value::Null, "{reply}");
        let raw = page.binaries.remove(&req).expect("binary frame");
        let microscope_cli::dap::draw::HostValue::Record(values) =
            microscope_cli::dap::draw::decode_value(&raw).expect("decode visual inputs")
        else {
            panic!("expected record");
        };
        (
            reply["body"]["inputs"].as_array().expect("inputs").clone(),
            values,
        )
    };

    let (inputs, values) = draw_ok("tree");
    assert_eq!(
        inputs.len(),
        2,
        "tree.views should pass only nodes and root"
    );
    assert_eq!(
        (&inputs[0]["name"], &inputs[0]["path"]),
        (&json!("nodes"), &json!("pool"))
    );
    assert!(matches!(
        &values[0].1,
        microscope_cli::dap::draw::HostValue::List(items) if items.len() == 3
    ));

    let (inputs, values) = draw_ok("bar-chart");
    let expected: &[(&str, Option<u64>, usize)] = &[
        ("prefix", None, 3),
        ("suffix", Some(62), 2),
        ("mid", Some(1), 2),
        ("empty", None, 0),
    ];
    for (idx, &(name, offset, len)) in expected.iter().enumerate() {
        assert_eq!(inputs[idx]["name"], name);
        assert_eq!(inputs[idx]["path"], "pool");
        assert_eq!(inputs[idx]["pathOffset"].as_u64(), offset);
        assert!(matches!(
            &values[idx].1,
            microscope_cli::dap::draw::HostValue::List(items) if items.len() == len
        ));
    }

    for (renderer, a, b) in [("line-plot", "100", "64"), ("histogram", "-1", "64")] {
        let req = page.send(
            "microscope/draw",
            json!({"frameId": frame, "expression": "tree", "renderer": renderer}),
        );
        let problem = page.answer(req)["body"]["problem"]
            .as_str()
            .expect("slice problem")
            .to_owned();
        assert!(problem.contains(a) && problem.contains(b), "{problem}");
    }
    assert!(web.stop().success());
}

fn assert_rust_slice_draw(scratch: &Path) {
    let rust_views = scratch.join("rust-views");
    std::fs::create_dir_all(&rust_views).expect("create rust views dir");
    std::fs::write(
        rust_views.join("outer.views"),
        "\
microscope-views 1
extend rust **::Outer {
    visualize \"bar-chart\" {
        head = values[:1]
        tail = values[1:]
        empty = values[1..1]
    }
    visualize \"line-plot\" {
        over = values[0..5]
    }
}
",
    )
    .expect("write outer.views");
    let web = Web::start_debug(&[
        "--views-dir",
        rust_views.to_str().unwrap(),
        &fixture("records-rust-o0"),
    ]);
    let mut page = web.control();
    let (_, frame) = page.stop_in("inspect_records");
    let draw = page.send(
        "microscope/draw",
        json!({"frameId": frame, "expression": "record", "renderer": "bar-chart"}),
    );
    let reply = page.answer(draw);
    assert_eq!(reply["body"]["problem"], Value::Null, "{reply}");
    let inputs = reply["body"]["inputs"].as_array().expect("rust inputs");
    assert_eq!(
        (&inputs[0]["name"], &inputs[0]["path"]),
        (&json!("head"), &json!("values"))
    );
    assert_eq!(
        (
            &inputs[1]["name"],
            &inputs[1]["path"],
            &inputs[1]["pathOffset"]
        ),
        (&json!("tail"), &json!("values"), &json!(1))
    );
    let raw = page.binaries.remove(&draw).expect("rust binary frame");
    let microscope_cli::dap::draw::HostValue::Record(values) =
        microscope_cli::dap::draw::decode_value(&raw).expect("decode rust inputs")
    else {
        panic!("expected record");
    };
    let microscope_cli::dap::draw::HostValue::Array {
        kind: microscope_cli::dap::draw::ArrayKind::I32,
        bytes: head_bytes,
    } = &values[0].1
    else {
        panic!("expected i32 array for head");
    };
    let microscope_cli::dap::draw::HostValue::Array {
        kind: microscope_cli::dap::draw::ArrayKind::I32,
        bytes: tail_bytes,
    } = &values[1].1
    else {
        panic!("expected i32 array for tail");
    };
    assert!(matches!(
        &values[2].1,
        microscope_cli::dap::draw::HostValue::Array { bytes, .. } if bytes.is_empty()
    ));
    let first = i32::from_le_bytes(head_bytes[0..4].try_into().unwrap());
    let second = i32::from_le_bytes(tail_bytes[0..4].try_into().unwrap());
    assert_eq!((first, second), (20, 22));

    let draw = page.send(
        "microscope/draw",
        json!({"frameId": frame, "expression": "record", "renderer": "line-plot"}),
    );
    let problem = page.answer(draw)["body"]["problem"]
        .as_str()
        .expect("rust over problem")
        .to_owned();
    assert!(problem.contains('5') && problem.contains('2'), "{problem}");
    assert!(web.stop().success());
}

fn assert_go_slice_draw(scratch: &Path) {
    let go_views = scratch.join("go-views");
    std::fs::create_dir_all(&go_views).expect("create go views dir");
    std::fs::write(
        go_views.join("hours.views"),
        "\
microscope-views 1
extend go **::Hours {
    visualize \"bar-chart\" {
        morning = self[0..6]
        evening = self[20:]
        mid = self[2..5]
        empty = self[0..0]
    }
    visualize \"line-plot\" {
        over = self[0..30]
    }
}
",
    )
    .expect("write hours.views");
    let web = Web::start_debug(&[
        "--views-dir",
        go_views.to_str().unwrap(),
        &fixture("charts"),
    ]);
    let mut page = web.control();
    let bp = page.ok(
        "setBreakpoints",
        json!({
            "source": {"path": "main.go"},
            "breakpoints": [{"line": 38}],
        }),
    );
    assert_eq!(bp["breakpoints"][0]["verified"], true, "go bp: {bp}");
    page.ok("configurationDone", json!({}));
    let (_, frame) = page.top_frame();
    let draw = page.send(
        "microscope/draw",
        json!({"frameId": frame, "expression": "hours", "renderer": "bar-chart"}),
    );
    let reply = page.answer(draw);
    assert_eq!(reply["body"]["problem"], Value::Null, "{reply}");
    let inputs = reply["body"]["inputs"].as_array().expect("go inputs");
    assert_eq!(
        (&inputs[0]["name"], &inputs[0]["path"]),
        (&json!("morning"), &json!(""))
    );
    assert_eq!(
        (
            &inputs[1]["name"],
            &inputs[1]["path"],
            &inputs[1]["pathOffset"]
        ),
        (&json!("evening"), &json!(""), &json!(20))
    );
    assert_eq!(
        (
            &inputs[2]["name"],
            &inputs[2]["path"],
            &inputs[2]["pathOffset"]
        ),
        (&json!("mid"), &json!(""), &json!(2))
    );
    let raw = page.binaries.remove(&draw).expect("go binary frame");
    let microscope_cli::dap::draw::HostValue::Record(values) =
        microscope_cli::dap::draw::decode_value(&raw).expect("decode go inputs")
    else {
        panic!("expected record");
    };
    let count_of = |v: &microscope_cli::dap::draw::HostValue| match v {
        microscope_cli::dap::draw::HostValue::Array { kind, bytes } => {
            bytes.len() / kind.element_size()
        }
        other => panic!("expected array, got {other:?}"),
    };
    assert_eq!(count_of(&values[0].1), 6);
    assert_eq!(count_of(&values[1].1), 4);
    assert_eq!(count_of(&values[2].1), 3);
    assert_eq!(count_of(&values[3].1), 0);

    let draw = page.send(
        "microscope/draw",
        json!({"frameId": frame, "expression": "hours", "renderer": "line-plot"}),
    );
    let problem = page.answer(draw)["body"]["problem"]
        .as_str()
        .expect("go over problem")
        .to_owned();
    assert!(
        problem.contains("30") && problem.contains("24"),
        "{problem}"
    );
    assert!(web.stop().success());
}

#[test]
fn visualize_rules_slice_arrays_in_cpp_rust_and_go() {
    let scratch = ScratchDir::new("visualize-slices");
    assert_cpp_slice_draw(scratch.path());
    assert_rust_slice_draw(scratch.path());
    assert_go_slice_draw(scratch.path());
}
