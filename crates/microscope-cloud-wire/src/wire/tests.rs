use aws_lc_rs::signature::{ED25519, ML_DSA_65, UnparsedPublicKey};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use proptest::prelude::*;

use super::{
    EnrollKey, EnrollKeyError, KeyAlg, KeyPair, PollResponse, Server, ServerError,
    SignedMessageError, signed_message,
};

#[test]
fn requests_are_signed_exactly_as_services_checks_them() {
    let message = signed_message(
        KeyAlg::Ed25519MlDsa65,
        "https://microscope.dev",
        "/api/agent/v1/refresh",
        b"{\"agent_id\":7}",
    )
    .unwrap();
    assert_eq!(
        message,
        b"ed25519+ml-dsa-65\0microscope agent request v1\0https://microscope.dev\0POST /api/agent/v1/refresh\0{\"agent_id\":7}"
    );
}

#[test]
fn signed_message_rejects_nul_bytes_with_error_instead_of_panicking() {
    assert_eq!(
        signed_message(
            KeyAlg::Ed25519MlDsa65,
            "https://microscope.dev\0evil",
            "/api/agent/v1/refresh",
            b"{}",
        ),
        Err(SignedMessageError)
    );
    assert_eq!(
        signed_message(
            KeyAlg::Ed25519MlDsa65,
            "https://microscope.dev",
            "/api/agent/v1/refresh\0evil",
            b"{}",
        ),
        Err(SignedMessageError)
    );
}

#[test]
fn hybrid_ed25519_ml_dsa_65_keys_encode_sign_and_verify() {
    let pair = KeyPair::generate().unwrap();
    assert_eq!(pair.alg(), KeyAlg::Ed25519MlDsa65);
    assert_eq!(pair.seed().len(), 64);

    let pubkey = pair.public_key();
    assert_eq!(pubkey.alg(), KeyAlg::Ed25519MlDsa65);
    assert_eq!(pubkey.bytes().len(), 32 + 1952);
    let wire = serde_json::to_value(&pubkey).unwrap();
    assert_eq!(wire["alg"], "ed25519+ml-dsa-65");

    let header = pair
        .signature_header(
            "https://microscope.dev",
            "/api/agent/v1/enroll",
            b"{\"agent_id\":7}",
        )
        .unwrap();
    let (alg, encoded) = header.split_once(' ').unwrap();
    assert_eq!(alg, "ed25519+ml-dsa-65");
    let sig = URL_SAFE_NO_PAD.decode(encoded).unwrap();
    assert_eq!(sig.len(), 64 + 3309);

    let msg = signed_message(
        KeyAlg::Ed25519MlDsa65,
        "https://microscope.dev",
        "/api/agent/v1/enroll",
        b"{\"agent_id\":7}",
    )
    .unwrap();
    UnparsedPublicKey::new(&ED25519, &pubkey.bytes()[..32])
        .verify(&msg, &sig[..64])
        .unwrap();
    UnparsedPublicKey::new(&ML_DSA_65, &pubkey.bytes()[32..])
        .verify(&msg, &sig[64..])
        .unwrap();

    let decoded = KeyPair::decode(&pair.encode()).unwrap();
    assert_eq!(decoded.alg(), KeyAlg::Ed25519MlDsa65);
    assert_eq!(decoded.public_key(), pubkey);
    assert_eq!(decoded.seed(), pair.seed());
    assert!(
        KeyPair::decode(&format!("ed25519 {}\n", URL_SAFE_NO_PAD.encode([1_u8; 32]))).is_none()
    );
}

#[test]
fn enrollment_keys_are_checked_before_they_are_sent() {
    let key = "mse_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaasnb47oni";
    assert_eq!(EnrollKey::parse(key).unwrap().expose(), key);
    assert_eq!(
        format!("{:?}", EnrollKey::parse(key).unwrap()),
        "mse_[redacted]"
    );

    let typo = key.replacen("aaaa", "aaab", 1);
    assert_eq!(EnrollKey::parse(&typo), Err(EnrollKeyError::Mistyped));
    for not in [
        "",
        "mse_",
        "hunter2",
        &key.to_uppercase(),
        &format!("{key}a"),
        &key.replace('a', "1"),
    ] {
        assert_eq!(EnrollKey::parse(not), Err(EnrollKeyError::NotAKey), "{not}");
    }
}

#[test]
fn a_server_url_carries_the_origin_and_maybe_the_key() {
    let (server, key) = Server::parse("https://mse_abc@App.Microscope.dev").unwrap();
    assert_eq!(server.origin(), "https://app.microscope.dev");
    assert_eq!(key.as_deref(), Some("mse_abc"));
    assert_eq!(
        server.url("/api/agent/v1/refresh"),
        "https://app.microscope.dev/api/agent/v1/refresh"
    );
    assert!(!server.loopback());

    let (server, key) = Server::parse("https://microscope.example:8443/").unwrap();
    assert_eq!(server.origin(), "https://microscope.example:8443");
    assert_eq!(key, None);

    assert_eq!(
        Server::parse("http://127.0.0.1:9000").unwrap().0.origin(),
        "http://127.0.0.1:9000"
    );
    assert!(Server::parse("http://[::1]:9000").unwrap().0.loopback());
    assert!(Server::parse("http://localhost").unwrap().0.loopback());

    assert_eq!(
        Server::parse("http://microscope.dev"),
        Err(ServerError::Scheme)
    );
    assert_eq!(
        Server::parse("ftp://microscope.dev"),
        Err(ServerError::Scheme)
    );
    assert_eq!(Server::parse("microscope.dev"), Err(ServerError::Scheme));
    assert_eq!(Server::parse("https://"), Err(ServerError::NoHost));
    assert_eq!(Server::parse("https://key@"), Err(ServerError::NoHost));
    assert_eq!(
        Server::parse("https://microscope.dev/app"),
        Err(ServerError::Path)
    );
    assert_eq!(
        Server::parse("https://microscope.dev?x=1"),
        Err(ServerError::Path)
    );
    assert_eq!(
        Server::parse("http://127.0.0.1.evil.test"),
        Err(ServerError::Scheme)
    );
}

#[test]
fn poll_response_decodes_services_sanitizer_pattern_and_concurrent_bursts() {
    let raw = r#"{
        "version": 42,
        "revoked": false,
        "watch": null,
        "flush": null,
        "policy": {
            "version": 7,
            "sanitizer_version": 3,
            "preset": "prod",
            "time_unit": "1ms",
            "rules": [],
            "project_policies": [
                { "project": "checkout", "preset": "dev", "time_unit": "1us" }
            ],
            "sanitizer": {
                "enabled_builtins": ["emails"],
                "rules": [
                    {
                        "name": "stripe key",
                        "fields": ["syscall.string"],
                        "pattern": "sk_live_[0-9a-zA-Z]+",
                        "action": "redact",
                        "project": "checkout"
                    }
                ],
                "hash_key": "dGVzdGtleQ"
            }
        },
        "bursts": [
            { "id": 10, "duration_ms": 60000, "preset": "dev", "time_unit": "1us", "project": "checkout", "ends_at_ns": 999999999999 },
            { "id": 11, "duration_ms": 60000, "preset": "max", "time_unit": "1ns", "project": "billing", "ends_at_ns": 999999999999 }
        ],
        "unknown_projects": ["typo-proj"],
        "poll_after_ms": 50
    }"#;
    let decoded: PollResponse = serde_json::from_str(raw).expect("decode services PollResponse");
    let policy = decoded.policy.expect("policy present");
    let san = policy.sanitizer.expect("sanitizer present");
    assert_eq!(san.rules.len(), 1);
    assert_eq!(san.rules[0].pattern, "sk_live_[0-9a-zA-Z]+");
    assert_eq!(san.rules[0].project.as_deref(), Some("checkout"));
    assert_eq!(decoded.bursts.len(), 2);
    assert_eq!(decoded.bursts[0].project.as_deref(), Some("checkout"));
    assert_eq!(decoded.bursts[1].project.as_deref(), Some("billing"));
    assert_eq!(decoded.unknown_projects, vec!["typo-proj"]);

    let req = super::PollRequest {
        agent_cpu_percent: Some(3.25),
        ..super::PollRequest::default()
    };
    let encoded = serde_json::to_string(&req).expect("encode PollRequest");
    assert!(encoded.contains("\"agent_cpu_percent\":3.25"), "{encoded}");
    let roundtrip: super::PollRequest = serde_json::from_str(&encoded).expect("decode PollRequest");
    assert_eq!(roundtrip.agent_cpu_percent, Some(3.25));
}

impl PartialEq for super::KeyPair {
    fn eq(&self, other: &Self) -> bool {
        self.alg() == other.alg() && self.seed() == other.seed()
    }
}

#[test]
fn a_stored_hybrid_key_reads_back_as_the_same_key() {
    for fill in [0x00_u8, 0x5a, 0xa5, 0xff] {
        let pair = KeyPair::from_seed([fill; 64]).unwrap();
        let read = KeyPair::decode(&pair.encode()).unwrap();
        assert_eq!(
            read.public_key().fingerprint(),
            pair.public_key().fingerprint()
        );
        assert_eq!(read, pair);
    }
}

proptest! {
    #[test]
    fn a_damaged_key_file_never_reads_as_a_key(text in "\\PC{0,80}") {
        if let Some(pair) = KeyPair::decode(&text) {
            let encoded = pair.encode();
            prop_assert_eq!(encoded.trim_end(), text.trim_end_matches('\n'));
        }
    }

    #[test]
    fn server_urls_never_panic_and_keep_their_scheme(url in "\\PC{0,60}") {
        if let Ok((server, _)) = Server::parse(&url) {
            prop_assert!(server.origin().starts_with("https://") || server.loopback());
        }
    }
}
