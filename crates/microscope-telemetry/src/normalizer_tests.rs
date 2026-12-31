use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

struct MockResolver;
impl PidIdentityResolver for MockResolver {
    fn resolve_pid(&self, pid: u32) -> Option<ObservedPidContext> {
        (pid == 42).then(|| ObservedPidContext {
            host_pid: Some(42),
            process: "real-proc".into(),
            service: "real-svc".into(),
            project: Some("prod-proj".into()),
            container: "real-ctr".into(),
            namespace: "real-ns".into(),
            pod: Some("real-pod-0".into()),
            ..ObservedPidContext::default()
        })
    }
}

struct SliceResolver(Vec<ObservedPidContext>);
impl PidIdentityResolver for SliceResolver {
    fn resolve_pid(&self, pid: u32) -> Option<ObservedPidContext> {
        self.0.iter().find(|obs| obs.host_pid == Some(pid)).cloned()
    }

    fn resolve_sender(&self, sender: &RawSenderContext) -> Option<ObservedPidContext> {
        resolve_sender_against(sender, &self.0)
    }
}

struct CountingResolver {
    calls: Arc<AtomicUsize>,
    entries: Vec<ObservedPidContext>,
}

impl PidIdentityResolver for CountingResolver {
    fn resolve_pid(&self, pid: u32) -> Option<ObservedPidContext> {
        self.entries
            .iter()
            .find(|obs| obs.host_pid == Some(pid))
            .cloned()
    }

    fn resolve_sender(&self, sender: &RawSenderContext) -> Option<ObservedPidContext> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        resolve_sender_against(sender, &self.entries)
    }
}

#[test]
fn excludes_only_matching_signals_and_prefers_explicit_projects() {
    let rule = SelectionRule {
        kind: microscope_cloud_wire::select::RuleKind::Process,
        pattern: "checkout*".into(),
        action: RuleAction::Record,
        project: Some("orders".into()),
        service: Some("api".into()),
        signals: SignalSet::ALL,
    };
    let cfg = NormalizerConfig {
        default_project: Some("default".into()),
        rules: vec![rule.clone()],
        ..Default::default()
    };
    let remote = Arc::clone(&cfg.remote_rules);
    let norm = Normalizer::new(
        cfg,
        Sanitizer::new(
            &microscope_data::sanitize::Builtin::DEFAULT,
            Vec::new(),
            microscope_data::sanitize::HashKey::new(b"test-key"),
        ),
        Arc::default(),
        None,
        false,
    );
    let mut sender = RawSenderContext {
        process: "checkout-worker".into(),
        ..Default::default()
    };
    norm.enrich_identity(&mut sender);
    assert!(norm.route(&mut sender, SignalSet::LOGS));
    assert_eq!(sender.service, "api");
    assert_eq!(sender.resource["microscope.project"], "orders");
    remote.write().unwrap().push(SelectionRule {
        action: RuleAction::Exclude,
        signals: SignalSet::parse_list(&["logs".into()]).unwrap(),
        ..rule
    });
    sender.project = Some("explicit".into());
    assert!(!norm.route(&mut sender, SignalSet::LOGS));
    assert!(norm.route(&mut sender, SignalSet::METRICS));
    assert_eq!(sender.resource["microscope.project"], "explicit");
}

#[test]
fn normalizer_enforces_limits_scrubs_secrets_and_overrides_kernel_verified_pid() {
    let stats = Arc::new(TelemetryStats::default());
    let mut norm = Normalizer::new(
        NormalizerConfig {
            agent_id: 7,
            default_project: Some("infra".into()),
            default_env: "prod".into(),
            ..NormalizerConfig::default()
        },
        Sanitizer::new(
            &microscope_data::sanitize::Builtin::DEFAULT,
            Vec::new(),
            microscope_data::sanitize::HashKey::new(b"test-key"),
        ),
        Arc::clone(&stats),
        Some(Arc::new(MockResolver)),
        false,
    );

    let big_body = format!(
        "token=ghp_1234567890abcdef1234567890abcdef1234 {}",
        "x".repeat(MAX_LOG_BODY_BYTES + 100)
    );
    let mut attrs = BTreeMap::new();
    attrs.insert(
        "http.request.header.authorization".into(),
        "Bearer supersecret".into(),
    );
    for i in 0..140 {
        attrs.insert(format!("k{i:03}"), "v".into());
    }

    norm.ingest(TelemetryEvent::Log(RawLog {
        ts_ns: 1_700_000_000_000_000_000,
        observed_ts_ns: 1_700_000_000_000_000_000,
        severity: 17,
        body: big_body,
        attrs,
        sender: RawSenderContext {
            process: "spoofed-proc".into(),
            container: "spoofed-ctr".into(),
            pid: Some(42),
            kernel_verified_pid: true,
            ..RawSenderContext::default()
        },
        ..RawLog::default()
    }));

    let batches = norm.cut_batches(1_700_000_005_000_000_000);
    let prod = batches
        .iter()
        .find(|b| b.project.as_deref() == Some("prod-proj"))
        .unwrap();
    let rec = &prod.logs.as_ref().unwrap().records[0];
    assert!(rec.body.len() <= MAX_LOG_BODY_BYTES);
    assert!(
        !rec.body
            .contains("ghp_1234567890abcdef1234567890abcdef1234")
    );
    assert_eq!(rec.attrs.len(), MAX_ATTRS_PER_RECORD);
    assert_eq!(
        rec.attrs
            .get("http.request.header.authorization")
            .map(String::as_str),
        Some("[redacted]")
    );
    // Kernel-verified PID overrode spoofed process & container!
    assert_eq!(rec.process, "real-proc");
    assert_eq!(rec.container, "real-ctr");
    assert_eq!(rec.namespace, "real-ns");
    assert_eq!(
        rec.resource.get("k8s.pod.name").map(String::as_str),
        Some("real-pod-0")
    );

    let snap = stats.snapshot();
    assert!(
        snap.truncations
            .get("normalizer.log_body")
            .copied()
            .unwrap_or(0)
            >= 1
    );
    assert!(
        snap.truncations
            .get("normalizer.log_attrs")
            .copied()
            .unwrap_or(0)
            >= 13
    );
    assert!(!snap.redactions.is_empty());
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises container.id, corroborated nspid, and ambiguous collision routing in one normalizer"
)]
fn normalizer_routes_container_spans_and_logs_without_host_pid_collision() {
    let cid_a = "1111111111111111111111111111111111111111111111111111111111111111";
    let cid_b = "2222222222222222222222222222222222222222222222222222222222222222";
    let cid_c = "3333333333333333333333333333333333333333333333333333333333333333";
    let resolver = Arc::new(SliceResolver(vec![
        ObservedPidContext {
            host_pid: Some(1),
            process: "systemd".into(),
            executable_name: Some("systemd".into()),
            command_args: vec!["/sbin/init".into()],
            service: "systemd".into(),
            project: Some("host-infra".into()),
            ..ObservedPidContext::default()
        },
        ObservedPidContext {
            host_pid: Some(8),
            process: "kworker".into(),
            executable_name: Some("kworker".into()),
            command_args: vec!["kworker".into()],
            service: "kworker".into(),
            project: Some("host-infra".into()),
            ..ObservedPidContext::default()
        },
        ObservedPidContext {
            host_pid: Some(48_001),
            ns_pid: Some(1),
            process: "MainThread".into(),
            executable_name: Some("node".into()),
            command_args: vec!["node".into(), "server.cjs".into()],
            service: "orders-api".into(),
            project: Some("proj-orders".into()),
            container_id: Some(cid_a.into()),
            container: "orders".into(),
            ..ObservedPidContext::default()
        },
        ObservedPidContext {
            host_pid: Some(48_008),
            ns_pid: Some(8),
            process: "MainThread".into(),
            executable_name: Some("node".into()),
            command_args: vec![
                "node".into(),
                "--require".into(),
                "./otel.cjs".into(),
                "server.cjs".into(),
            ],
            service: "in-docker".into(),
            project: Some("proj-services".into()),
            container_id: Some(cid_b.into()),
            container: "fastify-svc".into(),
            ..ObservedPidContext::default()
        },
        ObservedPidContext {
            host_pid: Some(48_002),
            ns_pid: Some(1),
            process: "MainThread".into(),
            executable_name: Some("node".into()),
            command_args: vec!["node".into(), "server.cjs".into()],
            service: "orders-api".into(),
            project: Some("proj-other".into()),
            container_id: Some(cid_c.into()),
            container: "orders-other".into(),
            ..ObservedPidContext::default()
        },
    ]));

    let mut norm = Normalizer::new(
        NormalizerConfig {
            agent_id: 9,
            default_project: None,
            ..NormalizerConfig::default()
        },
        Sanitizer::new(
            &microscope_data::sanitize::Builtin::DEFAULT,
            Vec::new(),
            microscope_data::sanitize::HashKey::new(b"test-key"),
        ),
        Arc::default(),
        Some(resolver),
        false,
    );

    // 1. Container sender WITH container.id + process.pid=1 -> proj-orders, host PID 48001.
    let mut attrs_with_cid = BTreeMap::new();
    attrs_with_cid.insert("container.id".into(), cid_a.into());
    attrs_with_cid.insert("process.pid".into(), "1".into());
    attrs_with_cid.insert("service.name".into(), "orders-api".into());
    norm.ingest(TelemetryEvent::Span(RawSpan {
        ts_ns: 1_700_000_000_000_000_000,
        name: "with-cid".into(),
        sender: RawSenderContext::from_otlp_resource(attrs_with_cid),
        ..RawSpan::default()
    }));

    // 2. Container sender WITHOUT container.id (docker --network host + fastify/otel.cjs)
    //    with process.pid=8 -> proj-services, host PID 48008 (not host PID 8).
    let mut attrs_no_cid = BTreeMap::new();
    attrs_no_cid.insert("process.pid".into(), "8".into());
    attrs_no_cid.insert("service.name".into(), "orders-api".into());
    attrs_no_cid.insert("process.executable.name".into(), "node".into());
    attrs_no_cid.insert(
        "process.command_args".into(),
        r#"["/usr/local/bin/node","/app/server.cjs"]"#.into(),
    );
    norm.ingest(TelemetryEvent::Log(RawLog {
        ts_ns: 1_700_000_000_000_000_000,
        observed_ts_ns: 1_700_000_000_000_000_000,
        body: "fastify-log".into(),
        sender: RawSenderContext::from_otlp_resource(attrs_no_cid),
        ..RawLog::default()
    }));

    // 3. Ambiguous sender WITHOUT container.id with process.pid=1 matching two containers
    //    in proj-orders and proj-other -> refuses to guess, stays unassigned (project None).
    let mut attrs_ambig = BTreeMap::new();
    attrs_ambig.insert("process.pid".into(), "1".into());
    attrs_ambig.insert("service.name".into(), "orders-api".into());
    attrs_ambig.insert("process.executable.name".into(), "node".into());
    attrs_ambig.insert(
        "process.command_args".into(),
        r#"["/usr/local/bin/node","/app/server.cjs"]"#.into(),
    );
    norm.ingest(TelemetryEvent::Span(RawSpan {
        ts_ns: 1_700_000_000_000_000_000,
        name: "ambiguous".into(),
        sender: RawSenderContext::from_otlp_resource(attrs_ambig),
        ..RawSpan::default()
    }));

    let batches = norm.cut_batches(1_700_000_005_000_000_000);
    assert!(
        batches
            .iter()
            .all(|b| b.project.as_deref() != Some("host-infra")),
        "container telemetry must never misattribute to host PID 1 or 8"
    );

    let orders = batches
        .iter()
        .find(|b| b.project.as_deref() == Some("proj-orders"))
        .expect("proj-orders batch");
    let orders_spans = &orders.traces.as_ref().expect("spans").spans;
    assert_eq!(orders_spans.len(), 1);
    assert_eq!(orders_spans[0].name, "with-cid");
    assert_eq!(orders_spans[0].pid, 48_001);
    assert_eq!(
        orders_spans[0]
            .resource
            .get("microscope.project")
            .map(String::as_str),
        Some("proj-orders")
    );

    let services = batches
        .iter()
        .find(|b| b.project.as_deref() == Some("proj-services"))
        .expect("proj-services batch");
    let svc_logs = &services.logs.as_ref().expect("logs").records;
    assert_eq!(svc_logs.len(), 1);
    assert_eq!(svc_logs[0].body, "fastify-log");
    assert_eq!(svc_logs[0].pid, 48_008);
    assert_eq!(
        svc_logs[0].resource.get("container.id").map(String::as_str),
        Some(cid_b)
    );

    let unassigned = batches
        .iter()
        .find(|b| b.project.is_none())
        .expect("unassigned batch for ambiguous collision");
    let ambig_spans = &unassigned.traces.as_ref().expect("ambig spans").spans;
    assert_eq!(ambig_spans.len(), 1);
    assert_eq!(ambig_spans[0].name, "ambiguous");
}

#[test]
fn normalizer_resolves_sender_once_per_otlp_resource_batch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let resolver = Arc::new(CountingResolver {
        calls: Arc::clone(&calls),
        entries: vec![ObservedPidContext {
            host_pid: Some(4242),
            process: "node".into(),
            executable_name: Some("node".into()),
            service: "shop-api".into(),
            project: Some("node-shop".into()),
            ..ObservedPidContext::default()
        }],
    });
    let mut norm = Normalizer::new(
        NormalizerConfig::default(),
        Sanitizer::new(
            &microscope_data::sanitize::Builtin::DEFAULT,
            Vec::new(),
            microscope_data::sanitize::HashKey::new(b"test-key"),
        ),
        Arc::default(),
        Some(resolver),
        false,
    );

    let mut attrs = BTreeMap::new();
    attrs.insert("process.pid".into(), "4242".into());
    attrs.insert("process.executable.name".into(), "node".into());
    attrs.insert("service.name".into(), "shop-api".into());
    let shared_sender = RawSenderContext::from_otlp_resource(attrs);
    assert_ne!(shared_sender.resource_batch_id, 0);

    for i in 0..16_u64 {
        norm.ingest(TelemetryEvent::Span(RawSpan {
            ts_ns: 1_700_000_000_000_000_000 + i64::try_from(i).unwrap(),
            span_id: i + 1,
            name: format!("req-{i}"),
            sender: shared_sender.clone(),
            ..RawSpan::default()
        }));
    }

    assert_eq!(
        calls.load(Ordering::Relaxed),
        1,
        "resolve_sender must run once per OTLP Resource batch, not per span"
    );
    let batches = norm.cut_batches(1_700_000_005_000_000_000);
    let shop = batches
        .iter()
        .find(|b| b.project.as_deref() == Some("node-shop"))
        .expect("node-shop batch");
    let spans = &shop.traces.as_ref().unwrap().spans;
    assert_eq!(spans.len(), 16);
    assert!(
        spans
            .iter()
            .all(|s| s.pid == 4242 && s.service == "shop-api")
    );
}

#[test]
fn normalizer_uses_dynamic_project_sanitizers_and_stamps_policy_version() {
    use microscope_data::sanitize::{HashKey, PolicyBuiltins, PolicyRuleInput};

    let default_san = Arc::new(
        Sanitizer::from_policy(PolicyBuiltins::default(), &[], HashKey::new(b"test-key")).unwrap(),
    );
    let proj_san = Arc::new(
        Sanitizer::from_policy(
            PolicyBuiltins::default(),
            &[PolicyRuleInput {
                name: "redact-secret-tag",
                fields: &["span.attr".to_owned()],
                pattern: "TOPSECRET",
                action: "redact",
            }],
            HashKey::new(b"test-key"),
        )
        .unwrap(),
    );
    let bundle = Arc::new(RwLock::new(SanitizerBundle {
        policy_version: 7,
        default: Arc::clone(&default_san),
        by_project: BTreeMap::from([("alpha".to_owned(), proj_san)]),
    }));
    let mut norm = Normalizer::new(
        NormalizerConfig {
            dynamic_sanitizers: Some(bundle),
            ..NormalizerConfig::default()
        },
        Sanitizer::new(
            &microscope_data::sanitize::Builtin::DEFAULT,
            Vec::new(),
            microscope_data::sanitize::HashKey::new(b"test-key"),
        ),
        Arc::default(),
        None,
        false,
    );

    for (proj, name) in [("alpha", "s-alpha"), ("beta", "s-beta")] {
        norm.ingest(TelemetryEvent::Span(RawSpan {
            ts_ns: 1_700_000_000_000_000_000,
            name: name.into(),
            attrs: BTreeMap::from([("note".into(), "contains TOPSECRET value".into())]),
            sender: RawSenderContext {
                project: Some(proj.into()),
                service: "svc".into(),
                ..RawSenderContext::default()
            },
            ..RawSpan::default()
        }));
    }

    let batches = norm.cut_batches(1_700_000_005_000_000_000);
    let alpha = batches
        .iter()
        .find(|b| b.project.as_deref() == Some("alpha"))
        .unwrap();
    let alpha_chunk = alpha.traces.as_ref().unwrap();
    assert_eq!(alpha_chunk.meta.policy, 7);
    assert!(!alpha_chunk.spans[0].attrs["note"].contains("TOPSECRET"));

    let beta = batches
        .iter()
        .find(|b| b.project.as_deref() == Some("beta"))
        .unwrap();
    let beta_chunk = beta.traces.as_ref().unwrap();
    assert_eq!(beta_chunk.meta.policy, 7);
    assert!(beta_chunk.spans[0].attrs["note"].contains("TOPSECRET"));
}

#[expect(
    clippy::too_many_lines,
    reason = "compact table test covering unavailable vs 0, backpressure vs drops, bounded keys, and legacy JSON compat"
)]
#[test]
fn otel_receiver_status_table_unavailable_vs_zero_and_bounded_keys() {
    struct Case {
        name: &'static str,
        value: Option<u64>,
        expected_label: &'static str,
    }
    let cases = [
        Case {
            name: "missing metric renders unavailable never zero",
            value: None,
            expected_label: "unavailable",
        },
        Case {
            name: "observed zero renders 0",
            value: Some(0),
            expected_label: "0",
        },
        Case {
            name: "positive metric renders exact count",
            value: Some(42),
            expected_label: "42",
        },
    ];
    for c in cases {
        assert_eq!(
            format_optional_metric(c.value),
            c.expected_label,
            "case: {}",
            c.name
        );
        assert_eq!(
            format_metric_availability(MetricAvailability::from_option(c.value)),
            c.expected_label,
            "availability case: {}",
            c.name
        );
    }

    // Fresh TelemetryStats starts with unknown freshness & occupancy -> "unavailable", not "0".
    let stats = TelemetryStats::default();
    let empty_snap = stats.snapshot();
    assert_eq!(empty_snap.queue_occupancy_label(), "unavailable");
    assert_eq!(
        empty_snap.freshness_label(1_700_000_000_000_000_000),
        "unavailable"
    );
    assert_eq!(
        empty_snap.queue_depth_availability(),
        MetricAvailability::Unavailable
    );

    // Retryable backpressure refusals remain distinct from permanent drops and truncations.
    stats.record_refused("otlp_http", "queue_full", 5);
    stats.record_drop("otlp_http", "batch_exceeds_queue", 2);
    stats.record_truncation("normalizer", "log_body", 3);
    stats.record_accepted("otlp_http", Some("traces"), 1_700_000_000_000_000_000);
    stats.update_queue_occupancy(4, 1024);

    let snap = stats.snapshot();
    assert_eq!(snap.total_refused(), 5);
    assert_eq!(snap.total_drops(), 2);
    assert_eq!(snap.total_truncations(), 3);
    assert_eq!(snap.queue_occupancy_label(), "4/1024");
    assert_eq!(snap.freshness_label(1_700_000_000_250_000_000), "250ms");
    assert_eq!(
        snap.receiver_freshness_ns.get("otlp_http"),
        Some(&1_700_000_000_000_000_000)
    );
    assert_eq!(
        snap.signal_freshness_ns.get("traces"),
        Some(&1_700_000_000_000_000_000)
    );

    // High-cardinality keys fold into `_overflow`, keeping every snapshot map <= MAX_STATUS_MAP_KEYS.
    for i in 0..(MAX_STATUS_MAP_KEYS + 40) {
        stats.record_drop("src", &format!("reason_{i}"), 1);
        stats.record_refused("src", &format!("refuse_{i}"), 1);
        stats.record_truncation("src", &format!("trunc_{i}"), 1);
        stats.record_redaction(&format!("rule_{i}"), 1);
        stats.set_receiver_status(&format!("rx_{i}"), "listening");
        stats.record_accepted(
            &format!("rx_{i}"),
            Some(&format!("sig_{i}")),
            1000 + i64::try_from(i).unwrap_or(0),
        );
    }
    let bounded = stats.snapshot();
    assert!(bounded.drops.len() <= MAX_STATUS_MAP_KEYS);
    assert!(bounded.refused.len() <= MAX_STATUS_MAP_KEYS);
    assert!(bounded.truncations.len() <= MAX_STATUS_MAP_KEYS);
    assert!(bounded.redactions.len() <= MAX_STATUS_MAP_KEYS);
    assert!(bounded.receivers.len() <= MAX_STATUS_MAP_KEYS);
    assert!(bounded.receiver_freshness_ns.len() <= MAX_STATUS_MAP_KEYS);
    assert!(bounded.signal_freshness_ns.len() <= MAX_STATUS_MAP_KEYS);
    assert!(bounded.drops.contains_key("_overflow._overflow"));

    // Legacy TelemetryStatusSnapshot JSON (without new fields) still deserializes cleanly.
    let legacy_json = r#"{
        "receivers": {"otlp_http": "listening 127.0.0.1:4318"},
        "drops": {},
        "truncations": {},
        "redactions": {},
        "counter_entries": 1,
        "counter_evictions": 0
    }"#;
    let decoded: TelemetryStatusSnapshot =
        serde_json::from_str(legacy_json).expect("legacy snapshot deserialization");
    assert_eq!(decoded.last_accepted_ns, None);
    assert_eq!(decoded.queue_depth, None);
    assert_eq!(decoded.queue_capacity, None);
    assert_eq!(decoded.queue_occupancy_label(), "unavailable");
}

#[test]
fn synthetic_self_metrics_never_corrupt_freshness() {
    let stats = Arc::new(TelemetryStats::default());
    stats.record_refused("otlp_http", "queue_full", 3);
    assert_eq!(stats.last_accepted_ns(), None);

    let mut norm = Normalizer::new(
        NormalizerConfig {
            default_project: Some("local".into()),
            ..NormalizerConfig::default()
        },
        Sanitizer::new(
            &microscope_data::sanitize::Builtin::DEFAULT,
            Vec::new(),
            microscope_data::sanitize::HashKey::new(b"test-key"),
        ),
        Arc::clone(&stats),
        None,
        false,
    );
    let batches = norm.cut_batches(1_700_000_000_000_000_000);
    assert!(!batches.is_empty(), "expected emitted self-metrics batch");
    let snap = stats.snapshot();
    assert_eq!(
        snap.last_accepted_ns, None,
        "synthetic self-metrics must not populate last_accepted_ns"
    );
    assert!(snap.signal_freshness_ns.is_empty());
    assert!(snap.receiver_freshness_ns.is_empty());
    assert_eq!(
        snap.freshness_label(1_700_000_005_000_000_000),
        "unavailable"
    );
}
