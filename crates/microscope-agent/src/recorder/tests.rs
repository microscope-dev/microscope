use std::{collections::BTreeMap, sync::Arc, time::Duration};

use microscope_data::{
    object::{ObjectReader, TimeUnit},
    sanitize::{Action, Builtin, HashKey, Rule, RuleSpec, Sanitizer, sanitize_chunk},
};

use super::{
    AuthState, FlushTracker, PendingFlush, PlannedTarget, PolicyState, SharedState, SpoolState,
    cut::{
        CutOutcome, bucket_targets, build_selected_chunk_data, finish_cut_locked,
        over_budget_warnings,
    },
    policy::{
        bpf_max_ring_bytes_for_cpus, build_record_options_for_cpus, effective_policy_for_process,
        max_concurrent_groups_for_cpus, page_size_bytes, syscalls_fit_memory_limit_for_cpus,
    },
};
use microscope_engine::profiler::{Preset, SyscallLevel};

use crate::{
    config::Limits,
    scratch::Scratch,
    select::{ProcessMetadata, SelectedProcess},
    spool::{MAX_POST_BYTES, Spool},
    wire::BurstDirective,
};

fn receiver_config(scratch: &Scratch) -> crate::config::Config {
    let env = BTreeMap::from([
        (
            "MICROSCOPE_ENROLL",
            "https://mse_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaasnb47oni@a.test",
        ),
        ("MICROSCOPE_RECORD_ENABLED", "true"),
        ("MICROSCOPE_DEFAULT_PROJECT", "checkout"),
    ]);
    let mut cfg = crate::config::load(None, &env).unwrap();
    cfg.state_dir = scratch.path().to_owned();
    cfg.telemetry = crate::telemetry::TelemetryConfig::disabled();
    cfg.telemetry.otlp_http.enabled = true;
    cfg.telemetry.otlp_http.bind.set_port(0);
    cfg
}

#[test]
fn cumulative_increase_survives_agent_restart_and_resets_on_producer_restart() {
    use microscope_data::object::{Signal, decode_metrics_sections};

    let scratch = Scratch::new();
    let cfg = receiver_config(&scratch);
    let record = cfg.record.as_ref().unwrap();
    let mut start = super::unix_now_ns() - 1_000_000_000;
    for (value, expected) in [(10, 0.0), (25, 15.0), (30, 30.0)] {
        let mut pipeline =
            super::Pipeline::start(&cfg, record, crate::wire::AgentKind::Node, 93, false).unwrap();
        let addr = pipeline
            .telemetry
            .as_ref()
            .unwrap()
            .bound
            .otlp_http
            .unwrap();
        if value == 30 {
            start = super::unix_now_ns();
        }
        let payload = serde_json::json!({"resourceMetrics":[{"scopeMetrics":[{"metrics":[{
            "name":"requests", "sum":{"aggregationTemporality":2,"isMonotonic":true,
                "dataPoints":[{"startTimeUnixNano":start.to_string(),
                    "timeUnixNano":super::unix_now_ns().to_string(),"asInt":value.to_string()}]}
        }]}]}]});
        ureq::post(&format!("http://{addr}/v1/metrics"))
            .header("Content-Type", "application/json")
            .send(payload.to_string())
            .unwrap();
        pipeline.stop();
        let mut state = pipeline.shared.0.lock().unwrap();
        let san = Arc::clone(&state.policy.sanitizer);
        let batch = state
            .spool
            .spool
            .peek_batch(MAX_POST_BYTES, 93, 0, &san)
            .unwrap()
            .unwrap();
        let reader = ObjectReader::open(batch.post.as_bytes()).unwrap();
        let index = reader
            .parts()
            .iter()
            .position(|p| p.signal == Signal::Metrics)
            .unwrap();
        let metrics = decode_metrics_sections(&reader.part_sections(index, None).unwrap()).unwrap();
        assert_eq!(metrics.points.len(), 1);
        assert!(
            (metrics.points[0].increase - expected).abs() < f64::EPSILON,
            "{:?}",
            metrics.points
        );
        state
            .spool
            .spool
            .ack(batch.owner_gen, &batch.numbers)
            .unwrap();
        drop(state);
    }
}

#[test]
fn telemetry_without_profile_targets_survives_restart_with_durable_ack_numbers() {
    use crate::wire::AgentKind;
    use microscope_data::object::{Signal, decode_logs_sections};

    let scratch = Scratch::new();
    let mut cfg = receiver_config(&scratch);
    cfg.telemetry.chunk_ms = 60_000;
    let record = cfg.record.as_ref().unwrap();
    for expected in 1..=2 {
        let mut pipeline =
            super::Pipeline::start(&cfg, record, AgentKind::Node, 93, false).unwrap();
        let bound = &pipeline.telemetry.as_ref().unwrap().bound;
        assert!(bound.statsd_udp.is_none());
        let addr = bound.otlp_http.unwrap();
        ureq::post(&format!("http://{addr}/v1/logs"))
            .header("Content-Type", "application/json")
            .send(r#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"body":{"stringValue":"checkout complete"}}]}]}]}"#)
            .unwrap();
        pipeline.stop();
        let mut state = pipeline.shared.0.lock().unwrap();
        let san = Arc::clone(&state.policy.sanitizer);
        let batch = state
            .spool
            .spool
            .peek_batch(MAX_POST_BYTES, 93, 0, &san)
            .unwrap()
            .unwrap();
        let reader = ObjectReader::open(batch.post.as_bytes()).unwrap();
        let index = reader
            .parts()
            .iter()
            .position(|p| p.signal == Signal::Logs)
            .unwrap();
        let logs = decode_logs_sections(&reader.part_sections(index, None).unwrap()).unwrap();
        assert_eq!(logs.meta.agent, 93);
        assert_eq!(logs.meta.number, expected);
        assert_eq!(logs.records.len(), 1);
        assert_eq!(logs.records[0].body, "checkout complete");
        assert_eq!(logs.records[0].resource["microscope.project"], "checkout");
        assert_eq!(
            state
                .spool
                .spool
                .ack(batch.owner_gen, &[logs.meta.number])
                .unwrap(),
            1
        );
        assert!(state.spool.spool.is_empty());
        drop(state);
    }
}

#[test]
fn concurrent_bursts_select_per_project_policy() {
    let sel_alpha = SelectedProcess {
        pid: 100,
        program: "alpha-bin".into(),
        project: Some("alpha".into()),
        service: "alpha-svc".into(),
        service_explicit: true,
        matched_by: "rule: process alpha-*".into(),
        meta: ProcessMetadata {
            pid: 100,
            comm: "alpha-bin".into(),
            ..ProcessMetadata::default()
        },
    };
    let sel_beta = SelectedProcess {
        pid: 101,
        program: "beta-bin".into(),
        project: Some("beta".into()),
        service: "beta-svc".into(),
        service_explicit: true,
        matched_by: "rule: process beta-*".into(),
        meta: ProcessMetadata {
            pid: 101,
            comm: "beta-bin".into(),
            ..ProcessMetadata::default()
        },
    };
    let bursts = vec![
        BurstDirective {
            id: 1,
            duration_ms: 60_000,
            preset: "dev".into(),
            time_unit: Some("1us".into()),
            project: Some("alpha".into()),
            ends_at_ns: Some(2_000),
        },
        BurstDirective {
            id: 2,
            duration_ms: 60_000,
            preset: "max".into(),
            time_unit: Some("1ns".into()),
            project: Some("beta".into()),
            ends_at_ns: Some(2_000),
        },
    ];
    let limits = Limits {
        cpu_percent: Some(4),
        memory_mib: Some(32),
        ..Limits::default()
    };
    assert_eq!(
        effective_policy_for_process(
            &sel_alpha,
            Preset::Production,
            TimeUnit::Ms,
            None,
            &bursts,
            &limits,
            1_000,
        ),
        (Preset::Development, TimeUnit::Us)
    );
    assert_eq!(
        effective_policy_for_process(
            &sel_beta,
            Preset::Production,
            TimeUnit::Ms,
            None,
            &bursts,
            &limits,
            1_000,
        ),
        (Preset::Maximum, TimeUnit::Ns)
    );

    // Host `limits.min_time_unit = Some(TimeUnit::Ms)` still clamps the `1us` prod default.
    let clamped_limits = Limits {
        min_time_unit: Some(TimeUnit::Ms),
        ..limits
    };
    assert_eq!(
        effective_policy_for_process(
            &sel_alpha,
            Preset::Production,
            TimeUnit::Us,
            None,
            &[],
            &clamped_limits,
            1_000,
        ),
        (Preset::Production, TimeUnit::Ms)
    );
}

#[test]
fn divided_cpu_and_memory_limits_cap_rings() {
    let limits = Limits {
        cpu_percent: Some(4),
        memory_mib: Some(32),
        ..Limits::default()
    };
    let opts_one =
        build_record_options_for_cpus(Preset::Development, 5_000, &limits, 1, 8, None, false);
    let opts_two =
        build_record_options_for_cpus(Preset::Development, 5_000, &limits, 2, 8, None, false);
    assert!((opts_one.budget.unwrap().cpu - 0.04).abs() < 1e-9);
    assert!((opts_two.budget.unwrap().cpu - 0.02).abs() < 1e-9);
    assert!(opts_two.ring_pages <= opts_one.ring_pages);
    assert!(opts_two.ring_pages < Preset::Maximum.ring_pages());

    let tight_limits = Limits {
        memory_mib: Some(16),
        ..Limits::default()
    };
    let opts_8 =
        build_record_options_for_cpus(Preset::Development, 5_000, &tight_limits, 1, 8, None, true);
    assert_eq!(opts_8.syscalls.max_ring_bytes, Some(512 * 1024));
    assert_eq!(
        bpf_max_ring_bytes_for_cpus(&tight_limits, 8),
        Some(512 * 1024)
    );
    let bpf_bytes_8 = usize::try_from(opts_8.syscalls.max_ring_bytes.unwrap()).unwrap() * 8;
    let perf_bytes_8 = (opts_8.ring_pages + 1) * page_size_bytes() * 8;
    let queue_bytes_8 = opts_8.max_queue_bytes.unwrap();
    assert!(
        bpf_bytes_8 + perf_bytes_8 + queue_bytes_8 <= 16 * 1024 * 1024,
        "8-CPU BPF ({bpf_bytes_8}) + perf ({perf_bytes_8}) + queue ({queue_bytes_8}) must stay within 16 MiB cap"
    );

    let groups_128 = 3_usize.min(max_concurrent_groups_for_cpus(&tight_limits, 128));
    let opts_128 = build_record_options_for_cpus(
        Preset::Maximum,
        5_000,
        &tight_limits,
        groups_128,
        128,
        None,
        true,
    );
    let mapped_bytes = groups_128 * 128 * (opts_128.ring_pages + 1) * page_size_bytes();
    assert!(
        mapped_bytes <= 16 * 1024 * 1024,
        "128-CPU 3-group ring mapping ({mapped_bytes} bytes) must stay within 16 MiB cap"
    );
    assert_eq!(opts_128.syscalls.level, SyscallLevel::Off);
    assert!(!syscalls_fit_memory_limit_for_cpus(&tight_limits, 128));
    assert!(
        opts_128
            .max_queue_bytes
            .is_some_and(|q| q <= 4 * 1024 * 1024)
    );
    assert_eq!(
        max_concurrent_groups_for_cpus(&tight_limits, 2048),
        0,
        "2048-CPU host cannot fit even minimum rings inside 16 MiB cap and must refuse"
    );
}

#[test]
fn unhinted_processes_with_different_programs_bucket_separately() {
    let unhinted_a = PlannedTarget {
        selected: SelectedProcess {
            pid: 200,
            program: "prog-one".into(),
            project: None,
            service: "prog-one".into(),
            service_explicit: false,
            matched_by: "rule: process *".into(),
            meta: ProcessMetadata {
                pid: 200,
                comm: "prog-one".into(),
                build_id: Some("aaaa".into()),
                ..ProcessMetadata::default()
            },
        },
        preset: Preset::Production,
        time_unit: TimeUnit::Ms,
    };
    let unhinted_b = PlannedTarget {
        selected: SelectedProcess {
            pid: 201,
            program: "prog-two".into(),
            project: None,
            service: "prog-two".into(),
            service_explicit: false,
            matched_by: "rule: process *".into(),
            meta: ProcessMetadata {
                pid: 201,
                comm: "prog-two".into(),
                build_id: Some("bbbb".into()),
                ..ProcessMetadata::default()
            },
        },
        preset: Preset::Production,
        time_unit: TimeUnit::Ms,
    };
    let unhinted = [unhinted_a, unhinted_b];
    let buckets = bucket_targets(&unhinted);
    assert_eq!(
        buckets.len(),
        2,
        "unhinted processes with different programs must be split into separate chunks"
    );
}

#[test]
fn derived_service_names_never_bypass_sanitizer() {
    let secret_prog = SelectedProcess {
        pid: 300,
        program: "worker-SECRET_TOKEN_99".into(),
        project: Some("alpha".into()),
        service: "worker-SECRET_TOKEN_99".into(),
        service_explicit: false,
        matched_by: "env: MICROSCOPE_PROJECT".into(),
        meta: ProcessMetadata {
            pid: 300,
            comm: "worker-SECRET_TOKEN_99".into(),
            ..ProcessMetadata::default()
        },
    };
    let raw = build_selected_chunk_data(
        microscope_data::capture::Capture::default(),
        1,
        1,
        Some("alpha"),
        &[&secret_prog],
        Preset::Production,
        TimeUnit::Ms,
        "host",
        &BTreeMap::new(),
        1_000,
        0,
    );
    assert!(
        !raw.dimensions.iter().any(|d| d.name == "service.name"),
        "derived service name must not emit raw service.name dimension"
    );
    let custom_rule = Rule::new(&RuleSpec {
        name: "tok".into(),
        fields: vec!["syscall.string".into()],
        pattern: "SECRET_TOKEN_[0-9]+".into(),
        action: Action::Redact,
    })
    .unwrap();
    let san = Sanitizer::new(&Builtin::DEFAULT, vec![custom_rule], HashKey::new(b"k"));
    let clean = sanitize_chunk(raw, TimeUnit::Ms, &san);
    let post = microscope_data::sanitize::encode_post(
        &[clean],
        1,
        1_000,
        microscope_data::object::DEFAULT_ZSTD_LEVEL,
    )
    .unwrap();
    assert!(
        !post
            .as_bytes()
            .windows(b"SECRET_TOKEN_99".len())
            .any(|w| w == b"SECRET_TOKEN_99"),
        "derived service name must never bypass sanitizer"
    );
}

#[test]
fn build_selected_chunk_data_emits_service_version_dimension() {
    let with_version = SelectedProcess {
        pid: 310,
        program: "node".into(),
        project: Some("shop".into()),
        service: "orders-api".into(),
        service_explicit: true,
        matched_by: "env: MICROSCOPE_PROJECT".into(),
        meta: ProcessMetadata {
            pid: 310,
            comm: "node".into(),
            env_service: Some("orders-api".into()),
            env_service_version: Some("2.4.0+rc1".into()),
            ..ProcessMetadata::default()
        },
    };
    let raw = build_selected_chunk_data(
        microscope_data::capture::Capture::default(),
        1,
        1,
        Some("shop"),
        &[&with_version],
        Preset::Production,
        TimeUnit::Ms,
        "host",
        &BTreeMap::new(),
        1_000,
        0,
    );
    assert!(
        raw.dimensions
            .iter()
            .any(|d| d.name == "service.name" && d.value == "orders-api")
    );
    assert!(
        raw.dimensions
            .iter()
            .any(|d| d.name == "service.version" && d.value == "2.4.0+rc1")
    );

    let san = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"k"));
    let clean = sanitize_chunk(raw, TimeUnit::Ms, &san);
    assert!(
        clean
            .data()
            .dimensions
            .iter()
            .any(|d| d.name == "service.version" && d.value == "2.4.0+rc1")
    );

    let mut without_version = with_version;
    without_version.meta.env_service_version = None;
    let raw_no_ver = build_selected_chunk_data(
        microscope_data::capture::Capture::default(),
        1,
        2,
        Some("shop"),
        &[&without_version],
        Preset::Production,
        TimeUnit::Ms,
        "host",
        &BTreeMap::new(),
        1_000,
        0,
    );
    assert!(
        !raw_no_ver
            .dimensions
            .iter()
            .any(|d| d.name == "service.version")
    );
}

#[test]
fn spool_eviction_of_fresh_chunk_fails_pending_flush() {
    let scratch = Scratch::new();
    let policy = Arc::new(Sanitizer::new(
        &Builtin::DEFAULT,
        Vec::new(),
        HashKey::new(b"test-key"),
    ));
    let sel = SelectedProcess {
        pid: 100,
        program: "alpha-bin".into(),
        project: Some("alpha".into()),
        service: "alpha-svc".into(),
        service_explicit: true,
        matched_by: "env: MICROSCOPE_PROJECT".into(),
        meta: ProcessMetadata {
            pid: 100,
            comm: "alpha-bin".into(),
            ..ProcessMetadata::default()
        },
    };
    let make_chunk = |num: u64| {
        let raw = build_selected_chunk_data(
            microscope_data::capture::Capture::default(),
            1,
            num,
            Some("alpha"),
            &[&sel],
            Preset::Production,
            TimeUnit::Ms,
            "host-1",
            &BTreeMap::new(),
            1_000,
            0,
        );
        sanitize_chunk(raw, TimeUnit::Ms, &policy)
    };
    let mut spool = Spool::open(&scratch.path().join("tiny-spool"), 1).expect("spool");
    let c1 = spool.allocate_chunk().expect("alloc 1");
    spool.push(c1, &make_chunk(c1), 1, 1_000).expect("push 1");
    let c2 = spool.allocate_chunk().expect("alloc 2");
    spool.push(c2, &make_chunk(c2), 1, 1_000).expect("push 2");
    assert!(
        spool.highest_lost_chunk() >= c1,
        "pushing second chunk over 1-byte spool cap must record eviction of chunk {c1}"
    );

    let mut state = SharedState {
        auth: AuthState {
            server: "http://127.0.0.1".into(),
            token: None,
            agent_id: Some(1),
            need_token: false,
        },
        spool: SpoolState {
            seq: 0,
            spool,
            symbol_queue: crate::symbols::SymbolUploadQueue::default(),
        },
        flush: FlushTracker {
            attached: true,
            active_groups: 1,
            group_cut_seqs: vec![0],
            requested: Some(PendingFlush {
                id: 42,
                deadline: std::time::Instant::now() + Duration::from_secs(10),
                target_group_cuts: vec![1],
                min_fresh_chunk: c1,
                required_chunk: None,
                any_failed: false,
            }),
            ..FlushTracker::default()
        },
        policy: PolicyState {
            policy: None,
            telemetry_rules: Arc::default(),
            tracked: Arc::default(),
            policy_seq: 0,
            bursts: Vec::new(),
            burst_seq: 0,
            applied_policy_version: 0,
            applied_sanitizer_version: 0,
            active_projects: Vec::new(),
            active_services: Vec::new(),
            sanitizer: Arc::clone(&policy),
            project_sanitizers: BTreeMap::new(),
            telemetry_sanitizers: Arc::new(std::sync::RwLock::new(
                crate::telemetry::normalizer::SanitizerBundle {
                    policy_version: 0,
                    default: policy,
                    by_project: BTreeMap::new(),
                },
            )),
        },
    };
    finish_cut_locked(&mut state, 0, CutOutcome::Pushed(c2));
    assert_eq!(state.flush.failed_id, 42);
    assert_eq!(state.flush.completed, 0);
    assert!(state.flush.requested.is_none());
}

#[test]
fn over_budget_warnings_extracts_only_warning_markers() {
    use microscope_data::capture::{CaptureBuilder, records::MarkerKind};
    use microscope_engine::profiler::budget::{Budget, OVER_BUDGET_SUSTAINED, OverBudget};

    let warning = OverBudget {
        used: 0.205,
        fixed: 0.20,
        sampling: 0.005,
        budget: Budget::PRODUCTION.cpu,
        sustained: OVER_BUDGET_SUSTAINED,
    }
    .to_string();

    let mut builder = CaptureBuilder::new();
    builder.marker(
        1_000,
        MarkerKind::Budget,
        "keeping 50% of samples: recording used 1.50% of a CPU, against a budget of 1.00%",
    );
    builder.marker(2_000, MarkerKind::Budget, &warning);
    builder.marker(3_000, MarkerKind::Message, "unrelated message");

    let capture = builder.finish();
    assert_eq!(over_budget_warnings(&capture), vec![warning.as_str()]);
}

#[test]
fn session_snapshot_debounces_transient_subprocesses_and_attaches_persistent_services() {
    use std::collections::BTreeSet;

    use super::{NEW_PID_STABLE_SCANS, SessionSnapshot};

    let make_target = |pid: u32, project: &str, service: &str| PlannedTarget {
        selected: SelectedProcess {
            pid,
            program: service.into(),
            project: Some(project.into()),
            service: service.into(),
            service_explicit: true,
            matched_by: "env: MICROSCOPE_PROJECT".into(),
            meta: ProcessMetadata {
                pid,
                comm: service.into(),
                ..ProcessMetadata::default()
            },
        },
        preset: Preset::Production,
        time_unit: TimeUnit::Ms,
    };

    let base = vec![make_target(100, "node-shop", "api")];
    let snap = SessionSnapshot::from_targets(&base);
    let excluded = BTreeSet::new();
    let cooldown = Duration::from_secs(15);
    let mut pending = BTreeMap::new();

    // A 2-second transient subprocess with a brand-new service (e.g. `sleep 2` every 10 s)
    // is seen on 2 consecutive 1 s rescans, then exits. Must NEVER restart the session,
    // even well after churn_cooldown has elapsed.
    for cycle in 0..5_u32 {
        let short_pid = 2000 + cycle;
        let with_short = vec![
            make_target(100, "node-shop", "api"),
            make_target(short_pid, "node-shop", "sleep"),
        ];
        for tick in 0..2 {
            assert!(
                !snap.should_restart(
                    &with_short,
                    &excluded,
                    &mut pending,
                    Duration::from_secs(60 + u64::from(cycle) * 10 + tick),
                    cooldown,
                ),
                "transient 2s subprocess must not restart session (cycle {cycle}, tick {tick})"
            );
        }
        // Subprocess exits on the next rescan.
        assert!(!snap.should_restart(
            &base,
            &excluded,
            &mut pending,
            Duration::from_secs(60 + u64::from(cycle) * 10 + 2),
            cooldown,
        ));
    }

    // A persistent new service still respects churn_cooldown and attaches once stable.
    let with_new_svc = vec![
        make_target(100, "node-shop", "api"),
        make_target(3000, "node-shop", "worker"),
    ];
    for scan in 1..NEW_PID_STABLE_SCANS {
        assert!(
            !snap.should_restart(
                &with_new_svc,
                &excluded,
                &mut pending,
                Duration::from_secs(30),
                cooldown,
            ),
            "must wait until scan {NEW_PID_STABLE_SCANS} (at scan {scan})"
        );
    }
    // Stable on scan NEW_PID_STABLE_SCANS, but still blocked during cooldown.
    assert!(!snap.should_restart(
        &with_new_svc,
        &excluded,
        &mut pending,
        Duration::from_secs(5),
        cooldown,
    ));
    // Once cooldown elapsed, persistent new service triggers restart cleanly.
    assert!(snap.should_restart(
        &with_new_svc,
        &excluded,
        &mut pending,
        Duration::from_secs(15),
        cooldown,
    ));

    // Urgent changes on already-attached PIDs (excluded or preset change) still restart immediately.
    let mut excl = BTreeSet::new();
    excl.insert(100);
    assert!(snap.should_restart(&base, &excl, &mut pending, Duration::ZERO, cooldown));
}
