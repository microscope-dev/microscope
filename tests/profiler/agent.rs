use crate::support;

use std::{
    collections::{BTreeMap, VecDeque},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

use aws_lc_rs::signature::{ED25519, ML_DSA_65, UnparsedPublicKey};
use axum::{
    Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use microscope::agent::wire::{KeyAlg, KeyPair, signed_message};
use nix::{
    sys::signal::{Signal, kill},
    unistd::Pid,
};
use serde_json::{Value, json};

const KEY: &str = "mse_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaasnb47oni";
const OTHER_KEY: &str = "mse_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbblgterh7w";

#[derive(Clone, Debug)]
struct Seen {
    path: &'static str,
    body: Value,
    authorization: Option<String>,
    verified: bool,
    public_key: Option<String>,
}

#[derive(Default)]
struct Books {
    keys: BTreeMap<i64, (KeyAlg, Vec<u8>)>,
    hashes: BTreeMap<i64, String>,
    overrides: VecDeque<(&'static str, StatusCode, Value)>,
    next_id: i64,
}

#[derive(Clone)]
struct Fake {
    origin: String,
    books: Arc<Mutex<Books>>,
    seen: Arc<Mutex<mpsc::Sender<Seen>>>,
}

fn verified_header(
    origin: &str,
    path: &str,
    headers: &HeaderMap,
    header_name: &str,
    body: &[u8],
    alg: KeyAlg,
    key: &[u8],
) -> bool {
    let Some((alg_name, encoded)) = headers
        .get(header_name)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
    else {
        return false;
    };
    if KeyAlg::parse(alg_name) != Some(alg) {
        return false;
    }
    let Ok(signature) = URL_SAFE_NO_PAD.decode(encoded) else {
        return false;
    };
    let msg = signed_message(alg, origin, path, body);
    match alg {
        KeyAlg::Ed25519 => UnparsedPublicKey::new(&ED25519, key)
            .verify(&msg, &signature)
            .is_ok(),
        KeyAlg::Ed25519MlDsa65 => {
            key.len() == 32 + 1952
                && signature.len() == 64 + 3309
                && UnparsedPublicKey::new(&ED25519, &key[..32])
                    .verify(&msg, &signature[..64])
                    .is_ok()
                && UnparsedPublicKey::new(&ML_DSA_65, &key[32..])
                    .verify(&msg, &signature[64..])
                    .is_ok()
        }
    }
}

fn verified(
    origin: &str,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    alg: KeyAlg,
    key: &[u8],
) -> bool {
    verified_header(
        origin,
        path,
        headers,
        "microscope-signature",
        body,
        alg,
        key,
    )
}

fn token(agent_id: i64, status: StatusCode) -> Response {
    let body = json!({ "agent_id": agent_id, "token": format!("msa1.{agent_id}"), "expires_in": 900, "refresh_after": 1 });
    (
        status,
        [("content-type", "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn answer(status: StatusCode, body: &Value) -> Response {
    if status == StatusCode::NO_CONTENT {
        return status.into_response();
    }
    (
        status,
        [("content-type", "application/json")],
        body.to_string(),
    )
        .into_response()
}

fn handle(fake: &Fake, path: &'static str, headers: &HeaderMap, bytes: &Bytes) -> Response {
    let body: Value = serde_json::from_slice(bytes).unwrap_or(Value::Null);
    let known = body["agent_id"]
        .as_i64()
        .and_then(|id| fake.books.lock().unwrap().keys.get(&id).cloned());
    let public_key = body["public_key"]["key"].as_str().map(str::to_owned);
    let key = match path {
        "/api/agent/v1/enroll" => body["public_key"]["alg"]
            .as_str()
            .and_then(KeyAlg::parse)
            .zip(
                public_key
                    .as_ref()
                    .and_then(|key| URL_SAFE_NO_PAD.decode(key).ok()),
            ),
        _ => known,
    };
    let new_key = (path == "/api/agent/v1/rekey").then(|| {
        body["new_key"]["alg"].as_str().and_then(KeyAlg::parse).zip(
            body["new_key"]["key"]
                .as_str()
                .and_then(|k| URL_SAFE_NO_PAD.decode(k).ok()),
        )
    });
    let old_ok = key
        .as_ref()
        .is_some_and(|(alg, key)| verified(&fake.origin, path, headers, bytes, *alg, key));
    let new_ok = match &new_key {
        Some(Some((alg, key))) => verified_header(
            &fake.origin,
            path,
            headers,
            "microscope-new-signature",
            bytes,
            *alg,
            key,
        ),
        Some(None) => false,
        None => true,
    };
    let seen = Seen {
        path,
        verified: old_ok && new_ok,
        authorization: headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned),
        body: body.clone(),
        public_key,
    };
    let _ = fake.seen.lock().unwrap().send(seen.clone());
    decide(
        &mut fake.books.lock().unwrap(),
        path,
        &seen,
        &body,
        key,
        new_key.flatten(),
    )
}

fn decide(
    books: &mut Books,
    path: &'static str,
    seen: &Seen,
    body: &Value,
    key: Option<(KeyAlg, Vec<u8>)>,
    new_key: Option<(KeyAlg, Vec<u8>)>,
) -> Response {
    if let Some(at) = books.overrides.iter().position(|(on, ..)| *on == path) {
        let (_, status, reply) = books.overrides.remove(at).unwrap();
        return answer(status, &reply);
    }
    match path {
        "/api/agent/v1/enroll"
            if seen.verified && seen.authorization.as_deref() == Some(&format!("Enroll {KEY}")) =>
        {
            books.next_id += 1;
            let id = books.next_id;
            books.keys.insert(id, key.unwrap());
            books.hashes.insert(
                id,
                body["inventory_hash"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned(),
            );
            token(id, StatusCode::CREATED)
        }
        "/api/agent/v1/enroll" => answer(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "enroll_key", "message": "no" }),
        ),
        "/api/agent/v1/refresh" if seen.verified => {
            let id = body["agent_id"].as_i64().unwrap();
            let hash = body["inventory_hash"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            if books.hashes.get(&id) != Some(&hash) && body.get("inventory").is_none() {
                return answer(
                    StatusCode::CONFLICT,
                    &json!({ "error": "inventory", "message": "send it" }),
                );
            }
            books.hashes.insert(id, hash);
            token(id, StatusCode::OK)
        }
        "/api/agent/v1/rekey" if seen.verified => {
            let id = body["agent_id"].as_i64().unwrap();
            books.keys.insert(id, new_key.unwrap());
            token(id, StatusCode::OK)
        }
        "/api/agent/v1/refresh" | "/api/agent/v1/rekey" => answer(
            StatusCode::UNAUTHORIZED,
            &json!({ "error": "signature", "message": "no" }),
        ),
        _ => StatusCode::NO_CONTENT.into_response(),
    }
}

struct Server {
    _runtime: tokio::runtime::Runtime,
    fake: Fake,
    events: mpsc::Receiver<Seen>,
}

impl Server {
    fn start() -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let (sender, events) = mpsc::channel();
        let fake = Fake {
            origin: format!("http://{}", listener.local_addr().unwrap()),
            books: Arc::default(),
            seen: Arc::new(Mutex::new(sender)),
        };
        let route = |path: &'static str| {
            post(
                move |State(fake): State<Fake>, headers: HeaderMap, bytes: Bytes| async move {
                    handle(&fake, path, &headers, &bytes)
                },
            )
        };
        let app = Router::new()
            .route("/api/agent/v1/enroll", route("/api/agent/v1/enroll"))
            .route("/api/agent/v1/refresh", route("/api/agent/v1/refresh"))
            .route("/api/agent/v1/rekey", route("/api/agent/v1/rekey"))
            .route("/api/agent/v1/goodbye", route("/api/agent/v1/goodbye"))
            .with_state(fake.clone());
        runtime.spawn(async move { axum::serve(listener, app).await });
        Self {
            _runtime: runtime,
            fake,
            events,
        }
    }

    fn next(&self, path: &str) -> Seen {
        let deadline = Instant::now() + support::DEADLINE;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let seen = self
                .events
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no {path} within {:?}", support::DEADLINE));
            if seen.path == path {
                return seen;
            }
        }
    }

    fn answer_next(&self, path: &'static str, status: StatusCode, body: Value) {
        self.fake
            .books
            .lock()
            .unwrap()
            .overrides
            .push_back((path, status, body));
    }

    fn enroll(&self, key: &str) -> String {
        let with_key = self.fake.origin.replacen("://", &format!("://{key}@"), 1);
        format!("enroll = \"{with_key}\"\n")
    }
}

struct Agent {
    child: Option<Child>,
    state: PathBuf,
    config: PathBuf,
}

fn start(scratch: &support::ScratchDir, config: &str) -> Agent {
    let state = scratch.path().join("state");
    let path = scratch.path().join("agent.toml");
    std::fs::write(&path, config).unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_microscope"))
        .args(["agent", "run", "--config"])
        .arg(&path)
        .env("MICROSCOPE_STATE_DIR", &state)
        .env("MICROSCOPE_CLOUD_METADATA", "false")
        .env_remove("KUBERNETES_SERVICE_HOST")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    Agent {
        child: Some(child),
        state,
        config: path,
    }
}

impl Agent {
    fn signal(&self, signal: Signal) {
        let id = self.child.as_ref().unwrap().id();
        kill(Pid::from_raw(i32::try_from(id).unwrap()), signal).unwrap();
    }

    fn exit_within(mut self, limit: Duration) -> (std::process::ExitStatus, String) {
        let mut child = self.child.take().unwrap();
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let status = child.wait();
            let mut stderr = String::new();
            let _ = std::io::Read::read_to_string(child.stderr.as_mut().unwrap(), &mut stderr);
            let _ = sender.send((status, stderr, child));
        });
        let (status, stderr, _child) = receiver
            .recv_timeout(limit)
            .unwrap_or_else(|_| panic!("still running after {limit:?}"));
        (status.unwrap(), stderr)
    }

    fn status(&self) -> (i32, String) {
        let output = Command::new(env!("CARGO_BIN_EXE_microscope"))
            .args(["agent", "status", "--config"])
            .arg(&self.config)
            .env("MICROSCOPE_STATE_DIR", &self.state)
            .output()
            .unwrap();
        (
            output.status.code().unwrap(),
            String::from_utf8(output.stdout).unwrap(),
        )
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn mode(path: &Path) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn an_agent_enrolls_refreshes_and_says_goodbye_on_sigterm() {
    let server = Server::start();
    let scratch = support::ScratchDir::new("agent-lifecycle");
    let agent = start(
        &scratch,
        &format!("{}[tags]\nenvironment = \"test\"\n", server.enroll(KEY)),
    );

    let enroll = server.next("/api/agent/v1/enroll");
    assert!(enroll.verified, "{enroll:?}");
    assert_eq!(
        enroll.authorization.as_deref(),
        Some(format!("Enroll {KEY}").as_str())
    );
    assert_eq!(
        enroll.body["inventory"]["tags"],
        json!({ "environment": "test" })
    );
    assert_eq!(
        enroll.body["inventory"]["key_algs"],
        json!(["ed25519+ml-dsa-65", "ed25519"])
    );
    assert_eq!(enroll.body["public_key"]["alg"], "ed25519+ml-dsa-65");
    assert_eq!(enroll.body.get("previous"), None);

    let refresh = server.next("/api/agent/v1/refresh");
    assert!(refresh.verified);
    assert_eq!(refresh.body["agent_id"], 1);
    assert_eq!(refresh.body.get("previous_run"), None);
    assert_eq!(refresh.body.get("inventory"), None);
    server.next("/api/agent/v1/refresh");

    assert_eq!(mode(&agent.state), 0o700);
    assert_eq!(mode(&agent.state.join("key")), 0o600);
    assert!(agent.state.join("running").exists());
    let (code, status) = agent.status();
    assert_eq!(code, 0, "{status}");
    assert!(status.contains("agent        1\n"), "{status}");
    assert!(status.contains("state        enrolled since"), "{status}");
    assert!(status.contains("key          SHA256:"), "{status}");

    agent.signal(Signal::SIGTERM);
    let goodbye = server.next("/api/agent/v1/goodbye");
    assert_eq!(goodbye.authorization.as_deref(), Some("Bearer msa1.1"));
    let state = agent.state.clone();
    let config = agent.config.clone();
    let (exit, stderr) = agent.exit_within(Duration::from_secs(3));
    assert!(exit.success(), "{exit:?} {stderr}");
    assert!(
        stderr.contains("enrolled with http://127.0.0.1"),
        "{stderr}"
    );
    assert!(!state.join("running").exists());

    let after = Agent {
        child: None,
        state,
        config,
    };
    let (code, status) = after.status();
    assert_eq!(code, 3);
    assert!(status.contains("state        not running"), "{status}");
}

#[test]
fn a_restart_keeps_the_agent_and_a_kill_is_reported_as_a_death() {
    let server = Server::start();
    let scratch = support::ScratchDir::new("agent-restart");
    let config = server.enroll(KEY);

    let first = start(&scratch, &config);
    let enrolled = server.next("/api/agent/v1/enroll");
    server.next("/api/agent/v1/refresh");
    first.signal(Signal::SIGTERM);
    server.next("/api/agent/v1/goodbye");
    first.exit_within(Duration::from_secs(3));

    let second = start(&scratch, &config);
    let refresh = server.next("/api/agent/v1/refresh");
    assert_eq!(refresh.body["agent_id"], 1);
    assert_eq!(refresh.body["previous_run"], "clean");
    assert!(refresh.verified);
    second.signal(Signal::SIGKILL);
    second.exit_within(Duration::from_secs(3));

    let third = start(&scratch, &config);
    let refresh = server.next("/api/agent/v1/refresh");
    assert_eq!(refresh.body["agent_id"], 1);
    assert_eq!(refresh.body["previous_run"], "agent_died");
    let again = server.next("/api/agent/v1/refresh");
    assert_eq!(again.body.get("previous_run"), None);
    assert!(enrolled.public_key.is_some());
    third.signal(Signal::SIGINT);
    server.next("/api/agent/v1/goodbye");
    assert!(third.exit_within(Duration::from_secs(3)).0.success());
}

#[test]
fn reenroll_makes_a_new_key_that_points_back() {
    let server = Server::start();
    let scratch = support::ScratchDir::new("agent-reenroll");
    let agent = start(&scratch, &server.enroll(KEY));

    let first = server.next("/api/agent/v1/enroll");
    server.answer_next(
        "/api/agent/v1/refresh",
        StatusCode::CONFLICT,
        json!({ "error": "reenroll", "message": "copied" }),
    );
    server.next("/api/agent/v1/refresh");
    let second = server.next("/api/agent/v1/enroll");
    assert_ne!(first.public_key, second.public_key);
    assert_eq!(
        second.body["previous"],
        json!({ "agent_id": 1, "reason": "duplicate" })
    );
    assert!(second.verified);

    let refresh = server.next("/api/agent/v1/refresh");
    assert_eq!(refresh.body["agent_id"], 2);
    assert!(refresh.verified);
    drop(agent);
}

#[test]
fn a_revoked_agent_drops_its_key_and_starts_over_when_told() {
    let server = Server::start();
    let scratch = support::ScratchDir::new("agent-revoked");
    let agent = start(&scratch, &server.enroll(KEY));

    let first = server.next("/api/agent/v1/enroll");
    server.answer_next(
        "/api/agent/v1/refresh",
        StatusCode::UNAUTHORIZED,
        json!({ "error": "revoked", "message": "an owner revoked it" }),
    );
    server.next("/api/agent/v1/refresh");
    agent.signal(Signal::SIGHUP);

    let second = server.next("/api/agent/v1/enroll");
    assert_ne!(first.public_key, second.public_key);
    assert_eq!(second.body.get("previous"), None);
    agent.signal(Signal::SIGTERM);
    let (exit, stderr) = agent.exit_within(Duration::from_secs(3));
    assert!(exit.success());
    assert!(
        stderr.contains("revoked: the server answered 401: an owner revoked it"),
        "{stderr}"
    );
}

#[test]
fn a_wrong_enrollment_key_waits_for_a_fixed_config() {
    let server = Server::start();
    let scratch = support::ScratchDir::new("agent-blocked");
    let agent = start(&scratch, &server.enroll(OTHER_KEY));

    let refused = server.next("/api/agent/v1/enroll");
    assert_eq!(
        refused.authorization.as_deref(),
        Some(format!("Enroll {OTHER_KEY}").as_str())
    );
    std::fs::write(&agent.config, server.enroll(KEY)).unwrap();
    agent.signal(Signal::SIGHUP);

    let accepted = server.next("/api/agent/v1/enroll");
    assert_eq!(
        accepted.authorization.as_deref(),
        Some(format!("Enroll {KEY}").as_str())
    );
    assert_eq!(server.next("/api/agent/v1/refresh").body["agent_id"], 1);
    drop(agent);
}

#[test]
fn a_host_clock_hours_off_is_corrected_from_the_server() {
    let server = Server::start();
    let scratch = support::ScratchDir::new("agent-clock");
    let server_time = microscope::agent::client::unix_now() + 3 * 3600;
    server.answer_next(
        "/api/agent/v1/enroll",
        StatusCode::UNAUTHORIZED,
        json!({ "error": "clock", "message": "skew", "time": server_time }),
    );
    let agent = start(&scratch, &server.enroll(KEY));

    let skewed = server.next("/api/agent/v1/enroll");
    let corrected = server.next("/api/agent/v1/enroll");
    assert!((skewed.body["time"].as_i64().unwrap() - server_time).abs() > 3600);
    assert!((corrected.body["time"].as_i64().unwrap() - server_time).abs() <= 2);
    assert!(corrected.verified);
    let refresh = server.next("/api/agent/v1/refresh");
    assert!((refresh.body["time"].as_i64().unwrap() - server_time).abs() <= 3);
    drop(agent);
}

#[test]
fn an_ed25519_agent_upgrades_to_hybrid_pq_key_when_told_to_rekey() {
    let server = Server::start();
    let scratch = support::ScratchDir::new("agent-rekey");
    let state = scratch.path().join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o700)).unwrap();

    let old_key = KeyPair::from_seed([11; 32]).unwrap();
    std::fs::write(state.join("key"), old_key.encode()).unwrap();
    std::fs::set_permissions(state.join("key"), std::fs::Permissions::from_mode(0o600)).unwrap();
    std::fs::write(
        state.join("agent.json"),
        json!({ "agent_id": 1, "server": server.fake.origin }).to_string(),
    )
    .unwrap();
    server
        .fake
        .books
        .lock()
        .unwrap()
        .keys
        .insert(1, (KeyAlg::Ed25519, old_key.public_key().bytes().to_vec()));
    server.answer_next(
        "/api/agent/v1/refresh",
        StatusCode::OK,
        json!({
            "agent_id": 1,
            "token": "msa1.1",
            "expires_in": 900,
            "refresh_after": 1,
            "rekey": "ed25519+ml-dsa-65"
        }),
    );

    let agent = start(&scratch, &server.enroll(KEY));
    let first_refresh = server.next("/api/agent/v1/refresh");
    assert!(first_refresh.verified, "{first_refresh:?}");

    let rekey = server.next("/api/agent/v1/rekey");
    assert!(rekey.verified, "{rekey:?}");
    assert_eq!(rekey.body["agent_id"], 1);
    assert_eq!(rekey.body["new_key"]["alg"], "ed25519+ml-dsa-65");

    let next_refresh = server.next("/api/agent/v1/refresh");
    assert!(next_refresh.verified, "{next_refresh:?}");
    assert!(!state.join("key.next").exists());
    let stored = std::fs::read_to_string(state.join("key")).unwrap();
    assert!(stored.starts_with("ed25519+ml-dsa-65 "), "{stored}");

    agent.signal(Signal::SIGTERM);
    server.next("/api/agent/v1/goodbye");
    assert!(agent.exit_within(Duration::from_secs(3)).0.success());
}

#[test]
fn a_bad_config_fails_at_start_with_a_reason() {
    let scratch = support::ScratchDir::new("agent-bad-config");
    let path = scratch.path().join("agent.toml");
    std::fs::write(&path, "enroll = \"http://mse_x@microscope.dev\"\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_microscope"))
        .args(["agent", "run", "--config"])
        .arg(&path)
        .env_remove("MICROSCOPE_ENROLL")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("must start with https://"), "{stderr}");
}

mod bpf {
    use super::*;

    fn tracer_threads(pid: u32) -> usize {
        std::fs::read_dir(format!("/proc/{pid}/task")).map_or(0, |tasks| {
            tasks
                .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
                .filter(|name| name.trim_end() == "microscope-reco")
                .count()
        })
    }

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON; run with `just test-bpf`"]
    fn a_session_that_panics_stops_its_system_call_trace() {
        let launcher = std::env::var_os("MICROSCOPE_BPF_LAUNCHER").expect("the BPF launcher");
        let server = Server::start();
        let scratch = support::ScratchDir::new("agent-session-panic");
        let program = scratch.path().join("panicky-hot");
        std::os::unix::fs::symlink(support::Scenario::fixture("hot-calls"), &program).unwrap();
        let mut workload = Command::new(&program)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();

        let config = scratch.path().join("agent.toml");
        std::fs::write(
            &config,
            format!(
                "{}[record]\nprocess = \"panicky-hot\"\npreset = \"dev\"\nchunk_ms = 200\n",
                server.enroll(KEY)
            ),
        )
        .unwrap();
        let mut agent = Command::new(launcher)
            .arg(env!("CARGO_BIN_EXE_microscope"))
            .args(["agent", "run", "--config"])
            .arg(&config)
            .env("MICROSCOPE_STATE_DIR", scratch.path().join("state"))
            .env("MICROSCOPE_CLOUD_METADATA", "false")
            .env("MICROSCOPE_TEST_SEGMENT_PANIC", "1")
            .env_remove("KUBERNETES_SERVICE_HOST")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();

        let stderr = Arc::new(Mutex::new(String::new()));
        let reader = {
            let stderr = Arc::clone(&stderr);
            let mut pipe = agent.stderr.take().unwrap();
            std::thread::spawn(move || {
                let mut chunk = [0; 4096];
                while let Ok(read) = std::io::Read::read(&mut pipe, &mut chunk)
                    && read > 0
                {
                    stderr
                        .lock()
                        .unwrap()
                        .push_str(&String::from_utf8_lossy(&chunk[..read]));
                }
            })
        };
        let panics = || {
            stderr
                .lock()
                .unwrap()
                .matches("a panic injected by")
                .count()
        };

        let mut most = 0;
        let deadline = Instant::now() + Duration::from_secs(60);
        while panics() < 4 && Instant::now() < deadline {
            most = most.max(tracer_threads(agent.id()));
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = kill(
            Pid::from_raw(i32::try_from(agent.id()).unwrap()),
            Signal::SIGKILL,
        );
        let _ = agent.wait();
        let _ = workload.kill();
        let _ = workload.wait();
        reader.join().unwrap();
        let stderr = stderr.lock().unwrap().clone();

        let panics = stderr.matches("a panic injected by").count();
        assert!(!stderr.contains("syscall BPF unavailable"), "{stderr}");
        assert!(
            panics >= 4,
            "{panics} sessions panicked, with {most} system call traces at once: {stderr}"
        );
        assert!(
            most <= 2,
            "{most} system call traces ran at once after {panics} panics"
        );
    }
}
