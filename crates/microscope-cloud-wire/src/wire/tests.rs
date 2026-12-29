use aws_lc_rs::signature::{ED25519, ML_DSA_65, UnparsedPublicKey};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use proptest::prelude::*;

use super::{
    AgentKind, BootId, Cloud, ENROLL_KEY_LEN, EnrollKey, EnrollKeyError, EnrollRequest, ErrorBody,
    ErrorCode, Interface, Inventory, InventoryHash, KeyAlg, KeyPair, Kubernetes, Network,
    PollResponse, Previous, PreviousReason, PreviousRun, Primary, PublicKey, RefreshRequest,
    RekeyRequest, Server, ServerError, Signature, SignedMessageError, TokenResponse, fingerprint,
    inventory_hash, signed_message,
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

#[test]
fn public_key_verify_and_signature_parse_header_roundtrip() {
    let pair = KeyPair::generate().unwrap();
    let pubkey = pair.public_key();
    assert_eq!(
        pubkey.bytes().len(),
        KeyAlg::Ed25519MlDsa65.public_key_len()
    );
    assert_eq!(
        pubkey.fingerprint(),
        fingerprint(pubkey.alg(), pubkey.bytes())
    );

    let encoded_pk = serde_json::to_string(&pubkey).unwrap();
    let decoded_pk: PublicKey = serde_json::from_str(&encoded_pk).unwrap();
    assert_eq!(decoded_pk, pubkey);
    assert!(PublicKey::new(KeyAlg::Ed25519MlDsa65, vec![0; 32]).is_none());

    let origin = "https://microscope.dev";
    let path = "/api/agent/v1/refresh";
    let body = b"{\"agent_id\":7}";
    let header = pair.signature_header(origin, path, body).unwrap();
    let sig = Signature::parse_header(&header).expect("parse valid signature header");
    assert_eq!(sig.alg(), KeyAlg::Ed25519MlDsa65);
    assert_eq!(sig.header_value(), header);
    assert_eq!(format!("{sig:?}"), "ed25519+ml-dsa-65 signature");

    assert!(pubkey.verify(|alg| signed_message(alg, origin, path, body).unwrap(), &sig));
    assert!(!pubkey.verify(
        |alg| signed_message(alg, origin, path, b"{\"agent_id\":8}").unwrap(),
        &sig
    ));

    assert!(Signature::parse_header("bad").is_none());
    assert!(Signature::parse_header("unknown aaaa").is_none());
    assert!(Signature::parse_header("ed25519+ml-dsa-65 aaaa").is_none());
    assert!(Signature::new(KeyAlg::Ed25519MlDsa65, vec![0; 64]).is_none());
}

#[test]
fn enroll_key_generate_seed_parse_and_hash() {
    let generated = EnrollKey::generate().unwrap();
    assert_eq!(generated.expose().len(), ENROLL_KEY_LEN);
    let reparsed = EnrollKey::parse(generated.expose()).unwrap();
    assert_eq!(reparsed, generated);
    assert_eq!(reparsed.hash(), generated.hash());

    let seeded = EnrollKey::from_seed_bytes(&[0_u8; 30]);
    assert_eq!(
        seeded.expose(),
        "mse_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaasnb47oni"
    );
    assert_eq!(EnrollKey::from_random(&[0_u8; 30]), seeded);
    assert_ne!(seeded.hash(), [0_u8; 32]);
}

#[test]
fn boot_id_and_inventory_hash_roundtrip() {
    let uuid = "0c4f8e57-2b8a-4d3e-9f61-0d2c5a1b7e93";
    let parsed: BootId = uuid.parse().unwrap();
    assert_eq!(parsed.to_string(), uuid);
    assert_eq!(format!("{parsed:?}"), uuid);
    assert_eq!(BootId::from_bytes(*parsed.as_bytes()), parsed);

    let json = serde_json::to_string(&parsed).unwrap();
    assert_eq!(json, format!("\"{uuid}\""));
    let roundtrip: BootId = serde_json::from_str(&json).unwrap();
    assert_eq!(roundtrip, parsed);

    for bad in [
        "",
        "0C4F8E57-2B8A-4D3E-9F61-0D2C5A1B7E93",
        "0c4f8e572b8a4d3e9f610d2c5a1b7e93",
        "0c4f8e57-2b8a-4d3e-9f61-0d2c5a1b7e9g",
        "0c4f8e57_2b8a-4d3e-9f61-0d2c5a1b7e93",
    ] {
        assert!(bad.parse::<BootId>().is_err(), "{bad}");
    }

    let hash = InventoryHash::of(b"{\"hostname\":\"web-1\"}");
    let encoded = serde_json::to_string(&hash).unwrap();
    assert_eq!(
        encoded,
        format!("\"{}\"", inventory_hash(b"{\"hostname\":\"web-1\"}"))
    );
    let decoded: InventoryHash = serde_json::from_str(&encoded).unwrap();
    assert_eq!(decoded, hash);
    assert_eq!(format!("{hash:?}").len(), 12);
    assert!(serde_json::from_str::<InventoryHash>("\"short\"").is_err());
}

#[test]
fn server_wire_requests_responses_and_inventory_json_roundtrip() {
    let pair = KeyPair::generate().unwrap();
    let boot_id: BootId = "0c4f8e57-2b8a-4d3e-9f61-0d2c5a1b7e93".parse().unwrap();
    let inventory = Inventory {
        hostname: "node-1".to_owned(),
        agent_version: "0.9.0".to_owned(),
        key_algs: vec![KeyAlg::Ed25519MlDsa65.to_string()],
        tags: std::collections::BTreeMap::from([("env".to_owned(), "prod".to_owned())]),
        host_ids: vec!["machine:abc".to_owned()],
        cloud: Some(Cloud {
            provider: Some("aws".to_owned()),
            region: Some("us-east-1".to_owned()),
            zone: Some("us-east-1a".to_owned()),
            instance_type: Some("c7g.xlarge".to_owned()),
            instance_id: Some("i-123".to_owned()),
            private_ips: vec!["10.0.0.5".parse().unwrap()],
            public_ips: vec!["203.0.113.5".parse().unwrap()],
        }),
        kubernetes: Some(Kubernetes {
            node: Some("ip-10-0-0-5".to_owned()),
            node_ips: vec!["10.0.0.5".parse().unwrap()],
        }),
        network: Some(Network {
            interfaces: vec![Interface {
                name: "eth0".to_owned(),
                mac: Some("aa:bb:cc:dd:ee:ff".to_owned()),
                addresses: vec!["10.0.0.5/24".to_owned()],
            }],
            primary: Some(Primary {
                address: "10.0.0.5".parse().unwrap(),
                interface: Some("eth0".to_owned()),
            }),
        }),
    };
    let inv_bytes = serde_json::to_vec(&inventory).unwrap();
    let inv_hash = InventoryHash::of(&inv_bytes);

    assert_eq!(
        AgentKind::parse(AgentKind::Node.as_str()),
        Some(AgentKind::Node)
    );
    assert_eq!(
        AgentKind::parse(AgentKind::Cluster.as_str()),
        Some(AgentKind::Cluster)
    );
    assert_eq!(AgentKind::parse("unknown"), None);

    let alg_json = serde_json::to_string(&KeyAlg::Ed25519MlDsa65).unwrap();
    assert_eq!(alg_json, "\"ed25519+ml-dsa-65\"");
    assert_eq!(
        serde_json::from_str::<KeyAlg>(&alg_json).unwrap(),
        KeyAlg::Ed25519MlDsa65
    );

    let enroll = EnrollRequest {
        public_key: pair.public_key(),
        time: 1_700_000_000,
        boot_id,
        inventory_hash: inv_hash,
        inventory: inventory.clone(),
        previous: Some(Previous {
            agent_id: 42,
            reason: PreviousReason::Duplicate,
        }),
        kind: AgentKind::Cluster,
    };
    let enroll_json = serde_json::to_string(&enroll).unwrap();
    let enroll_rt: EnrollRequest = serde_json::from_str(&enroll_json).unwrap();
    assert_eq!(enroll_rt, enroll);
    let enroll_val: EnrollRequest<serde_json::Value> = serde_json::from_str(&enroll_json).unwrap();
    assert_eq!(enroll_val.inventory["hostname"], "node-1");

    let refresh = RefreshRequest {
        agent_id: 7,
        time: 1_700_000_100,
        boot_id,
        inventory_hash: inv_hash,
        inventory: Some(inventory),
        previous_run: Some(PreviousRun::HostDied),
    };
    let refresh_json = serde_json::to_string(&refresh).unwrap();
    let refresh_rt: RefreshRequest = serde_json::from_str(&refresh_json).unwrap();
    assert_eq!(refresh_rt, refresh);

    let rekey = RekeyRequest {
        agent_id: 7,
        time: 1_700_000_200,
        new_key: pair.public_key(),
    };
    let rekey_json = serde_json::to_string(&rekey).unwrap();
    let rekey_rt: RekeyRequest = serde_json::from_str(&rekey_json).unwrap();
    assert_eq!(rekey_rt, rekey);
}

#[test]
fn token_response_and_error_body_json_roundtrip() {
    let token = TokenResponse {
        agent_id: 7,
        token: "tok".to_owned(),
        expires_in: 3600,
        refresh_after: 1800,
        rekey: Some("ed25519+ml-dsa-65".to_owned()),
    };
    let token_json = serde_json::to_string(&token).unwrap();
    let token_rt: TokenResponse = serde_json::from_str(&token_json).unwrap();
    assert_eq!(token_rt.agent_id, 7);
    assert_eq!(token_rt.rekey.as_deref(), Some("ed25519+ml-dsa-65"));

    let err_body = ErrorBody {
        error: ErrorCode::Clock,
        message: "clock skew".to_owned(),
        time: Some(1_700_000_000),
    };
    let err_json = serde_json::to_string(&err_body).unwrap();
    let err_rt: ErrorBody = serde_json::from_str(&err_json).unwrap();
    assert_eq!(err_rt.error, ErrorCode::Clock);
    assert_eq!(err_rt.time, Some(1_700_000_000));
    let unknown_err: ErrorBody =
        serde_json::from_str(r#"{"error":"future_code","message":"hi"}"#).unwrap();
    assert_eq!(unknown_err.error, ErrorCode::Unknown);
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
