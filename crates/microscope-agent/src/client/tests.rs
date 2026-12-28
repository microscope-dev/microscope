#![allow(
    clippy::significant_drop_tightening,
    reason = "Fake holds the shared test server lock for the test body"
)]

use std::{
    sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError},
    time::Duration,
};

use aws_lc_rs::signature::{ED25519, ML_DSA_65, UnparsedPublicKey};
use axum::{
    Router,
    body::Bytes,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};

use super::{Client, Reply, outcome, tls13_crypto_provider};
use crate::{
    machine::Outcome,
    wire::{
        EnrollKey, ErrorBody, ErrorCode, KeyAlg, KeyPair, NEW_SIGNATURE_HEADER, PreviousRun,
        PublicKey, SIGNATURE_HEADER, Server, signed_message,
    },
};

const KEY: &str = "mse_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaasnb47oni";
const BOOT: &str = "0c4f8e57-2b8a-4d3e-9f61-0d2c5a1b7e93";

/// The host's wall clock in these tests, so every time sent is exact.
const WALL: i64 = 1_800_000_000;

#[derive(Clone, Debug)]
struct Seen {
    path: String,
    body: Value,
    authorization: Option<String>,
    verified: bool,
    new_verified: bool,
}

struct ServerState {
    public_key: Option<PublicKey>,
    new_public_key: Option<PublicKey>,
    script: Vec<(StatusCode, Value)>,
    seen: Vec<Seen>,
}

struct SharedServer {
    _runtime: tokio::runtime::Runtime,
    origin: String,
    state: Arc<Mutex<ServerState>>,
    lock: Mutex<()>,
}

struct Fake {
    _guard: MutexGuard<'static, ()>,
    origin: String,
    state: Arc<Mutex<ServerState>>,
}

impl Fake {
    fn seen(&self) -> Vec<Seen> {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .seen
            .clone()
    }
}

fn verify_header(
    origin: &str,
    path: &str,
    headers: &HeaderMap,
    header_name: &str,
    body: &[u8],
    public_key: &PublicKey,
) -> bool {
    let Some(header) = headers.get(header_name).and_then(|v| v.to_str().ok()) else {
        return false;
    };
    let Some((alg_name, encoded)) = header.split_once(' ') else {
        return false;
    };
    let Some(alg) = KeyAlg::parse(alg_name) else {
        return false;
    };
    if alg != public_key.alg() {
        return false;
    }
    let Ok(signature) = URL_SAFE_NO_PAD.decode(encoded) else {
        return false;
    };
    let Ok(msg) = signed_message(alg, origin, path, body) else {
        return false;
    };
    match alg {
        KeyAlg::Ed25519MlDsa65 => {
            if public_key.bytes().len() != 32 + 1952 || signature.len() != 64 + 3309 {
                return false;
            }
            UnparsedPublicKey::new(&ED25519, &public_key.bytes()[..32])
                .verify(&msg, &signature[..64])
                .is_ok()
                && UnparsedPublicKey::new(&ML_DSA_65, &public_key.bytes()[32..])
                    .verify(&msg, &signature[64..])
                    .is_ok()
        }
    }
}

fn shared_server() -> &'static SharedServer {
    static SERVER: OnceLock<SharedServer> = OnceLock::new();
    SERVER.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let listener = runtime
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(ServerState {
            public_key: None,
            new_public_key: None,
            script: Vec::new(),
            seen: Vec::new(),
        }));

        let handler = |path: &'static str| {
            let state = Arc::clone(&state);
            let origin = origin.clone();
            post(move |headers: HeaderMap, body: Bytes| async move {
                let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let (status, response_body) = {
                    let mut guard = state.lock().unwrap_or_else(PoisonError::into_inner);
                    let verified = guard.public_key.as_ref().is_some_and(|key| {
                        verify_header(&origin, path, &headers, SIGNATURE_HEADER, &body, key)
                    });
                    let new_verified = guard.new_public_key.as_ref().is_some_and(|key| {
                        verify_header(&origin, path, &headers, NEW_SIGNATURE_HEADER, &body, key)
                    });
                    guard.seen.push(Seen {
                        path: path.to_owned(),
                        verified,
                        new_verified,
                        body: parsed,
                        authorization: headers
                            .get("authorization")
                            .and_then(|v| v.to_str().ok())
                            .map(str::to_owned),
                    });
                    guard.script.remove(0)
                };
                let mut response: Response = if response_body.is_null() {
                    status.into_response()
                } else {
                    (
                        status,
                        [("content-type", "application/json")],
                        response_body.to_string(),
                    )
                        .into_response()
                };
                if status == StatusCode::TOO_MANY_REQUESTS {
                    response
                        .headers_mut()
                        .insert("retry-after", "42".parse().unwrap());
                }
                response
            })
        };
        let app = Router::new()
            .route("/api/agent/v1/enroll", handler("/api/agent/v1/enroll"))
            .route("/api/agent/v1/refresh", handler("/api/agent/v1/refresh"))
            .route("/api/agent/v1/rekey", handler("/api/agent/v1/rekey"))
            .route("/api/agent/v1/goodbye", handler("/api/agent/v1/goodbye"));
        runtime.spawn(async move { axum::serve(listener, app).await });
        SharedServer {
            _runtime: runtime,
            origin,
            state,
            lock: Mutex::new(()),
        }
    })
}

fn fake(public_key: &PublicKey, script: Vec<(StatusCode, Value)>) -> Fake {
    fake_with_new_key(public_key, None, script)
}

fn fake_with_new_key(
    public_key: &PublicKey,
    new_public_key: Option<&PublicKey>,
    script: Vec<(StatusCode, Value)>,
) -> Fake {
    let server = shared_server();
    let guard = server.lock.lock().unwrap_or_else(PoisonError::into_inner);
    {
        let mut state = server.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.public_key = Some(public_key.clone());
        state.new_public_key = new_public_key.cloned();
        state.script = script;
        state.seen.clear();
    }
    Fake {
        _guard: guard,
        origin: server.origin.clone(),
        state: Arc::clone(&server.state),
    }
}

fn token(agent_id: i64) -> (StatusCode, Value) {
    (
        StatusCode::CREATED,
        json!({ "agent_id": agent_id, "token": "msa1.x", "expires_in": 900, "refresh_after": 600 }),
    )
}

fn refused(status: StatusCode, error: &str) -> (StatusCode, Value) {
    (
        status,
        json!({ "error": error, "message": format!("said {error}") }),
    )
}

fn client(fake: &Fake) -> Client {
    let mut client = Client::new(Server::parse(&fake.origin).unwrap().0, None).unwrap();
    client.wall = || WALL;
    client
}

fn clock(server_time: i64) -> (StatusCode, Value) {
    (
        StatusCode::UNAUTHORIZED,
        json!({ "error": "clock", "message": "skew", "time": server_time }),
    )
}

fn sent_times(fake: &Fake) -> Vec<i64> {
    fake.seen()
        .iter()
        .map(|seen| seen.body["time"].as_i64().unwrap())
        .collect()
}

fn pair() -> KeyPair {
    KeyPair::from_seed([9; 64]).unwrap()
}

fn public(pair: &KeyPair) -> PublicKey {
    pair.public_key()
}

#[test]
fn enrollment_is_signed_by_the_new_key_and_carries_the_enrollment_key() {
    let pair = pair();
    let fake = fake(&public(&pair), vec![token(7)]);
    let mut client = client(&fake);
    let inventory = br#"{"hostname":"h","agent_version":"0.1.0"}"#;

    let reply = client.enroll(
        &pair,
        &EnrollKey::parse(KEY).unwrap(),
        BOOT,
        inventory,
        Some(3),
    );
    assert!(
        matches!(reply, Reply::Token(ref token) if token.agent_id == 7),
        "{reply:?}"
    );

    let seen = fake.seen()[0].clone();
    assert!(seen.verified);
    assert_eq!(
        seen.authorization.as_deref(),
        Some(format!("Enroll {KEY}").as_str())
    );
    assert_eq!(seen.body["boot_id"], BOOT);
    assert_eq!(seen.body["inventory"]["hostname"], "h");
    assert_eq!(seen.body["public_key"]["alg"], "ed25519+ml-dsa-65");
    assert_eq!(
        seen.body["previous"],
        json!({ "agent_id": 3, "reason": "duplicate" })
    );
    assert_eq!(seen.body["time"], WALL);
    assert_eq!(
        seen.body["inventory_hash"],
        crate::wire::inventory_hash(inventory)
    );
}

#[test]
fn a_refresh_sends_the_inventory_only_when_asked() {
    let pair = pair();
    let fake = fake(
        &public(&pair),
        vec![refused(StatusCode::CONFLICT, "inventory"), token(7)],
    );
    let mut client = client(&fake);
    let reply = client.refresh(
        &pair,
        7,
        BOOT,
        br#"{"hostname":"h"}"#,
        Some(PreviousRun::AgentDied),
    );
    assert!(matches!(reply, Reply::Token(_)), "{reply:?}");

    let seen = fake.seen();
    assert_eq!(seen.len(), 2);
    assert!(
        seen.iter()
            .all(|seen| seen.verified && seen.authorization.is_none())
    );
    assert_eq!(seen[0].body.get("inventory"), None);
    assert_eq!(seen[1].body["inventory"]["hostname"], "h");
    assert_eq!(seen[1].body["previous_run"], "agent_died");
    assert_eq!(seen[1].body["agent_id"], 7);
}

#[test]
fn a_clock_refusal_is_retried_once_with_the_servers_time_and_the_correction_is_kept() {
    let pair = pair();
    let ahead = WALL + 3600;
    let fake = fake(
        &public(&pair),
        vec![clock(ahead), token(7), clock(ahead), token(7), token(7)],
    );
    let mut client = client(&fake);
    let key = EnrollKey::parse(KEY).unwrap();

    let enrolled = client.enroll(&pair, &key, BOOT, b"{}", None);
    assert!(matches!(enrolled, Reply::Token(_)), "{enrolled:?}");
    assert_eq!(sent_times(&fake), [WALL, ahead]);

    // A fresh client learns the server's time from a refresh just the same.
    let mut fresh = self::client(&fake);
    let refreshed = fresh.refresh(&pair, 7, BOOT, b"{}", None);
    assert!(matches!(refreshed, Reply::Token(_)), "{refreshed:?}");
    let refreshed = fresh.refresh(&pair, 7, BOOT, b"{}", None);
    assert!(matches!(refreshed, Reply::Token(_)), "{refreshed:?}");
    assert_eq!(sent_times(&fake), [WALL, ahead, WALL, ahead, ahead]);
    assert!(fake.seen().iter().all(|seen| seen.verified));
}

#[test]
fn a_request_is_retried_for_the_clock_at_most_once() {
    let pair = pair();
    let fake = fake(&public(&pair), vec![clock(WALL + 3600), clock(WALL + 7200)]);
    let mut client = client(&fake);

    let reply = client.refresh(&pair, 7, BOOT, b"{}", None);
    assert!(
        matches!(&reply, Reply::Refused { status: 401, error: Some(error), .. } if error.error == ErrorCode::Clock),
        "{reply:?}"
    );
    assert_eq!(sent_times(&fake), [WALL, WALL + 3600]);
}

#[test]
fn only_a_time_outside_the_servers_window_is_corrected() {
    let pair = pair();
    let window = crate::wire::CLOCK_WINDOW_SECS;
    for (server_time, retried) in [
        (WALL + window, false),
        (WALL - window, false),
        (WALL + window + 1, true),
        (WALL - window - 1, true),
    ] {
        let script = if retried {
            vec![clock(server_time), token(7)]
        } else {
            vec![clock(server_time)]
        };
        let fake = fake(&public(&pair), script);
        let reply = client(&fake).refresh(&pair, 7, BOOT, b"{}", None);

        let expected: &[i64] = if retried {
            &[WALL, server_time]
        } else {
            &[WALL]
        };
        assert_eq!(sent_times(&fake), expected, "server at {server_time}");
        assert_eq!(
            matches!(reply, Reply::Token(_)),
            retried,
            "server at {server_time}: {reply:?}"
        );
    }
}

#[test]
fn a_clock_that_ticks_between_requests_does_not_retry_a_corrected_request_again() {
    static TICKS: std::sync::atomic::AtomicI64 = std::sync::atomic::AtomicI64::new(WALL);
    let pair = pair();
    let ahead = WALL + 3600;
    // The second refresh reads the clock a third time, so it sends ahead + 2,
    // and the server refuses that for a reason correcting cannot fix.
    let fake = fake(
        &public(&pair),
        vec![clock(ahead), token(7), clock(ahead + 2)],
    );
    let mut client = client(&fake);
    client.wall = || TICKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    assert!(matches!(
        client.refresh(&pair, 7, BOOT, b"{}", None),
        Reply::Token(_)
    ));
    let reply = client.refresh(&pair, 7, BOOT, b"{}", None);
    assert!(
        matches!(reply, Reply::Refused { status: 401, .. }),
        "{reply:?}"
    );
    assert_eq!(sent_times(&fake), [WALL, ahead + 1, ahead + 2]);
}

#[test]
fn goodbye_carries_only_the_token() {
    let pair = pair();
    let fake = fake(&public(&pair), vec![(StatusCode::NO_CONTENT, Value::Null)]);
    assert!(matches!(client(&fake).goodbye("msa1.tok"), Reply::Done));
    let seen = fake.seen()[0].clone();
    assert_eq!(seen.path, "/api/agent/v1/goodbye");
    assert_eq!(seen.authorization.as_deref(), Some("Bearer msa1.tok"));
    assert!(!seen.verified);
}

#[test]
fn every_answer_maps_to_an_outcome() {
    let refused_reply = |status, code: Option<ErrorCode>, retry_after| Reply::Refused {
        status,
        error: code.map(|error| ErrorBody {
            error,
            message: "msg".into(),
            time: None,
        }),
        retry_after,
    };

    let cases = [
        (
            refused_reply(401, Some(ErrorCode::EnrollKey), None),
            Outcome::EnrollKey,
        ),
        (
            refused_reply(401, Some(ErrorCode::Revoked), None),
            Outcome::Revoked,
        ),
        (
            refused_reply(409, Some(ErrorCode::Reenroll), None),
            Outcome::Reenroll,
        ),
        (
            refused_reply(403, Some(ErrorCode::Quota), None),
            Outcome::Retry { retry_after: None },
        ),
        (
            refused_reply(
                429,
                Some(ErrorCode::Throttled),
                Some(Duration::from_secs(42)),
            ),
            Outcome::Retry {
                retry_after: Some(Duration::from_secs(42)),
            },
        ),
        (
            refused_reply(502, None, None),
            Outcome::Retry { retry_after: None },
        ),
        (
            refused_reply(418, Some(ErrorCode::Unknown), None),
            Outcome::Retry { retry_after: None },
        ),
    ];
    for (reply, expected) in cases {
        assert_eq!(outcome(&reply).0, expected);
    }

    let (_, message) = outcome(&Reply::Refused {
        status: 403,
        error: Some(ErrorBody {
            error: ErrorCode::Quota,
            message: "full".into(),
            time: None,
        }),
        retry_after: None,
    });
    assert_eq!(message.as_deref(), Some("the server answered 403: full"));

    // Verify HTTP Retry-After header and non-JSON error status parsing end-to-end.
    let pair = pair();
    let fake = fake(
        &public(&pair),
        vec![
            refused(StatusCode::TOO_MANY_REQUESTS, "throttled"),
            (StatusCode::BAD_GATEWAY, Value::Null),
        ],
    );
    let mut client = client(&fake);
    assert_eq!(
        outcome(&client.refresh(&pair, 7, BOOT, b"{}", None)).0,
        Outcome::Retry {
            retry_after: Some(Duration::from_secs(42))
        }
    );
    assert_eq!(
        outcome(&client.refresh(&pair, 7, BOOT, b"{}", None)).0,
        Outcome::Retry { retry_after: None }
    );
}

#[test]
fn an_unreachable_server_is_a_retry() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let mut client = Client::new(Server::parse(&origin).unwrap().0, None).unwrap();
    let reply = client.refresh(&pair(), 7, BOOT, b"{}", None);
    assert!(matches!(reply, Reply::Unreachable(_)), "{reply:?}");
    let (outcome, message) = outcome(&reply);
    assert_eq!(outcome, Outcome::Retry { retry_after: None });
    assert!(message.unwrap().starts_with("cannot reach the server"));
}

#[test]
fn a_ca_file_must_hold_certificates() {
    let scratch = crate::scratch::Scratch::new();
    let empty = scratch.file("ca.pem", "");
    let server = Server::parse("https://a.test").unwrap().0;
    assert!(Client::new(server.clone(), Some(&empty)).is_err());
    assert!(Client::new(server, Some(&scratch.path().join("missing.pem"))).is_err());
}

#[test]
fn rekey_sends_dual_signed_request() {
    let old = KeyPair::from_seed([5; 64]).unwrap();
    let new = KeyPair::from_seed([6; 64]).unwrap();
    let fake = fake_with_new_key(&public(&old), Some(&public(&new)), vec![token(7)]);
    let mut client = client(&fake);

    let reply = client.rekey(&old, &new, 7);
    assert!(
        matches!(reply, Reply::Token(ref t) if t.agent_id == 7),
        "{reply:?}"
    );

    let seen = fake.seen()[0].clone();
    assert_eq!(seen.path, "/api/agent/v1/rekey");
    assert!(seen.verified);
    assert!(seen.new_verified);
    assert_eq!(seen.body["agent_id"], 7);
    assert_eq!(seen.body["new_key"]["alg"], "ed25519+ml-dsa-65");
    assert_eq!(seen.body["time"], WALL);
}

#[test]
fn tls_enforces_tls13_and_prefers_hybrid_post_quantum_key_exchange() {
    let provider = tls13_crypto_provider();
    assert_eq!(
        provider.kx_groups.first().map(|group| group.name()),
        Some(rustls::NamedGroup::X25519MLKEM768)
    );
    assert!(!provider.cipher_suites.is_empty());
    assert!(
        provider
            .cipher_suites
            .iter()
            .all(|suite| suite.version() == &rustls::version::TLS13),
        "non-TLS-1.3 cipher suite present"
    );
    assert!(
        rustls::ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(rustls::ALL_VERSIONS)
            .is_ok(),
        "ureq's ALL_VERSIONS builder must accept the TLS 1.3-only provider"
    );
    assert_eq!(
        ureq::tls::TlsConfig::default().provider(),
        ureq::tls::TlsProvider::Rustls
    );
}
