use std::{
    collections::{BTreeMap, BTreeSet},
    net::TcpListener,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use microscope_data::object::{
    LogRecord, LogsChunk, MetricPointRecord, MetricSeriesRecord, MetricsChunk, SpanRecord,
    TracesChunk, compute_series_hash,
};
use microscope_sql::{SpanEvent, Value};
use microscope_telemetry::normalizer::{NormalizedBatch, unix_now_ns};
use tokio::sync::broadcast;

use super::{
    FollowStreamEvent, QueryTarget, execute_query, explain_query, find_latest_run, follow_query,
    format_rfc3339_ns, parse_byte_size, parse_compound_duration_ns, parse_rfc3339_ns,
    run_local::{find_listening_tcp_ports, parse_proc_net_tcp_listen},
    uds_server::{UdsServerHandle, value_to_json},
};
use crate::local_store::{LocalStore, prune_old_runs};

fn unique_temp_dir(prefix: &str) -> std::path::PathBuf {
    let mut rand_bytes = [0u8; 4];
    getrandom::fill(&mut rand_bytes).expect("getrandom::fill");
    let dir = std::env::temp_dir().join(format!(
        "microscope-{prefix}-{}-{:02x}{:02x}{:02x}{:02x}",
        std::process::id(),
        rand_bytes[0],
        rand_bytes[1],
        rand_bytes[2],
        rand_bytes[3]
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn parses_compound_durations_and_byte_sizes_and_rfc3339() {
    assert_eq!(
        parse_compound_duration_ns("15m").unwrap(),
        15 * 60 * 1_000_000_000
    );
    assert_eq!(
        parse_compound_duration_ns("1d12h").unwrap(),
        36 * 3600 * 1_000_000_000
    );
    assert_eq!(
        parse_compound_duration_ns("2w3d4h5m6s500ms").unwrap(),
        ((17 * 86_400 + 4 * 3600 + 5 * 60 + 6) * 1000 + 500) * 1_000_000
    );
    assert!(parse_compound_duration_ns("").is_err());
    assert!(parse_compound_duration_ns("15x").is_err());
    assert!(parse_compound_duration_ns("0s").is_err());

    assert_eq!(parse_byte_size("2GB").unwrap(), 2_000_000_000);
    assert_eq!(parse_byte_size("512MiB").unwrap(), 512 * 1024 * 1024);
    assert_eq!(parse_byte_size("1024").unwrap(), 1024);
    assert!(parse_byte_size("abc").is_err());

    let ts = parse_rfc3339_ns("2026-12-11T15:30:45.123Z").unwrap();
    assert_eq!(format_rfc3339_ns(ts), "2026-12-11T15:30:45.123Z");
    let ts_offset = parse_rfc3339_ns("2026-12-11T10:30:45.123-05:00").unwrap();
    assert_eq!(ts_offset, ts);
    assert_eq!(parse_rfc3339_ns(" 1234567890 ").unwrap(), 1_234_567_890);
    assert!(parse_rfc3339_ns("not-a-timestamp").is_err());
    assert!(parse_rfc3339_ns("2026-12-11T15:30:45").is_err());
}

#[test]
fn proc_net_tcp_listen_parser_and_live_socket_discovery() {
    let sample = "\
  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:2382 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 55555 1 0000000000000000 100 0 0 10 0
   1: 0100007F:1F90 0100007F:C001 01 00000000:00000000 00:00000000 00000000  1000        0 55556 1 0000000000000000 100 0 0 10 0
";
    let inodes = BTreeSet::from([55555_u64, 55556_u64]);
    let mut ports = BTreeSet::new();
    parse_proc_net_tcp_listen(sample, &inodes, &mut ports);
    assert_eq!(ports, BTreeSet::from([0x2382_u16]));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let expected_port = listener.local_addr().unwrap().port();
    let live_ports = find_listening_tcp_ports(&[std::process::id()]);
    assert!(
        live_ports.contains(&expected_port),
        "expected port {expected_port} in {live_ports:?}"
    );
    drop(listener);
}

#[test]
fn retention_prunes_oldest_finished_runs_and_preserves_active() {
    let root = unique_temp_dir("retain");
    let run_old = root.join("run-001");
    let run_mid = root.join("run-002");
    let run_active = root.join("run-003");
    for d in [&run_old, &run_mid, &run_active] {
        std::fs::create_dir_all(d).unwrap();
        std::fs::write(d.join("telemetry.duckdb"), vec![0u8; 4096]).unwrap();
    }
    std::fs::write(run_active.join("query.sock"), b"").unwrap();

    let removed = prune_old_runs(&root, 5000, Some(&run_active)).unwrap();
    assert!(removed >= 2, "expected >= 2 pruned runs, got {removed}");
    assert!(run_active.exists(), "active run must never be pruned");
    assert_eq!(find_latest_run(&root), Some(run_active));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn nested_values_become_json_objects() {
    let event = SpanEvent {
        ts_ns: 1_796_990_400_000_000_001,
        name: "exception".to_owned(),
        attrs: BTreeMap::from([("exception.type".to_owned(), "Timeout".to_owned())]),
    };
    assert_eq!(
        value_to_json(&Value::Events(vec![event])),
        serde_json::json!([{
            "ts": 1_796_990_400_000_000_001_i64,
            "name": "exception",
            "attrs": { "exception.type": "Timeout" },
        }])
    );
    assert_eq!(
        value_to_json(&Value::Map(BTreeMap::from([(
            "a".to_owned(),
            "1".to_owned()
        )]))),
        serde_json::json!({ "a": "1" })
    );
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end UDS server test covering SQL, explain, and live follow streaming"
)]
async fn live_uds_server_handles_sql_explain_and_follow_streaming() {
    let dir = unique_temp_dir("uds-live");
    let db_path = dir.join("telemetry.duckdb");
    let sock_path = dir.join("query.sock");

    let store = Arc::new(Mutex::new(LocalStore::open(&db_path).unwrap()));
    let (updates_tx, _) = broadcast::channel::<()>(32);

    let now = unix_now_ns();
    let series_hash = compute_series_hash(
        "http_requests_total",
        "checkout",
        "prod",
        "1.0",
        0,
        0,
        "1",
        &[],
        &BTreeMap::new(),
        &BTreeMap::from([("code".to_owned(), "200".to_owned())]),
    );
    let initial = NormalizedBatch {
        project: Some("local".to_owned()),
        logs: Some(LogsChunk {
            records: vec![LogRecord {
                ts_ns: now - 5_000_000_000,
                observed_ts_ns: now - 5_000_000_000,
                severity: 17,
                body: "payment timeout".to_owned(),
                service: "checkout".to_owned(),
                trace_id: [0x11; 16],
                span_id: 0x22,
                attrs: BTreeMap::from([("order_id".to_owned(), "ord-1".to_owned())]),
                ..LogRecord::default()
            }],
            ..LogsChunk::default()
        }),
        traces: Some(TracesChunk {
            spans: vec![SpanRecord {
                ts_ns: now - 5_000_000_000,
                duration_ns: 45_000_000,
                trace_id: [0x11; 16],
                span_id: 0x22,
                name: "POST /orders".to_owned(),
                kind: 2,
                status: 2,
                status_message: "timeout".to_owned(),
                service: "checkout".to_owned(),
                ..SpanRecord::default()
            }],
            ..TracesChunk::default()
        }),
        metrics: Some(MetricsChunk {
            series: vec![MetricSeriesRecord {
                series: series_hash,
                metric: "http_requests_total".to_owned(),
                service: "checkout".to_owned(),
                kind: "counter".to_owned(),
                unit: "1".to_owned(),
                attrs: BTreeMap::from([("code".to_owned(), "200".to_owned())]),
                ..MetricSeriesRecord::default()
            }],
            points: vec![MetricPointRecord {
                series: series_hash,
                metric: "http_requests_total".to_owned(),
                ts_ms: (now - 5_000_000_000) / 1_000_000,
                value: 10.0,
                increase: 10.0,
            }],
            ..MetricsChunk::default()
        }),
        restart_gap: None,
    };
    store
        .lock()
        .unwrap()
        .ingest_batch(&initial, "devbox")
        .unwrap();

    let server =
        UdsServerHandle::spawn(&sock_path, Arc::clone(&store), updates_tx.clone()).unwrap();

    let target = QueryTarget::LocalUds {
        run_dir: dir.clone(),
        sock_path: sock_path.clone(),
        run_id: "test-run".to_owned(),
    };

    let t_sql = target.clone();
    let res = tokio::task::spawn_blocking(move || {
        execute_query(
            &t_sql,
            "SELECT service, severity, body FROM logs WHERE severity >= 'error'",
            now - 60_000_000_000,
            now + 60_000_000_000,
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(res.engine, "duckdb");
    assert_eq!(res.rows.len(), 1);
    assert_eq!(res.rows[0][2], serde_json::json!("payment timeout"));

    let t_exp = target.clone();
    let exp = tokio::task::spawn_blocking(move || {
        explain_query(
            &t_exp,
            "SELECT service, count(*) AS n FROM spans GROUP BY service",
            now - 60_000_000_000,
            now + 60_000_000_000,
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(exp.engine, "duckdb");
    assert_eq!(exp.table, "spans");
    assert!(exp.translated_sql.contains("FROM spans"));

    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let t_fol = target.clone();
    let follow_handle = tokio::task::spawn_blocking(move || {
        let mut bodies = Vec::new();
        let _ = follow_query(
            &t_fol,
            "SELECT ts, body FROM logs ORDER BY ts ASC",
            now - 60_000_000_000,
            |ev| {
                if let FollowStreamEvent::Row(vals) = ev
                    && let Some(b) = vals.get(1).and_then(serde_json::Value::as_str)
                {
                    bodies.push(b.to_owned());
                    if bodies.len() == 1 {
                        let _ = ready_tx.send(());
                    }
                    if bodies.len() >= 2 {
                        return Ok(false);
                    }
                }
                Ok(true)
            },
        );
        bodies
    });

    tokio::task::spawn_blocking(move || {
        ready_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("follower did not receive initial row");
    })
    .await
    .unwrap();

    let later = unix_now_ns();
    let second = NormalizedBatch {
        project: Some("local".to_owned()),
        logs: Some(LogsChunk {
            records: vec![LogRecord {
                ts_ns: later,
                observed_ts_ns: later,
                severity: 9,
                body: "second live line".to_owned(),
                service: "checkout".to_owned(),
                ..LogRecord::default()
            }],
            ..LogsChunk::default()
        }),
        ..NormalizedBatch::default()
    };
    store
        .lock()
        .unwrap()
        .ingest_batch(&second, "devbox")
        .unwrap();
    let _ = updates_tx.send(());

    let started = Instant::now();
    let bodies = tokio::time::timeout(Duration::from_secs(5), follow_handle)
        .await
        .expect("follow stream timed out")
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(bodies, vec!["payment timeout", "second live line"]);

    server.stop().await;
    assert!(!sock_path.exists(), "query.sock should be removed on stop");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn local_trace_sample_correlation_handles_nested_overlapping_and_multi_thread_spans() {
    use super::commands::{TraceSpanNode, correlate_capture_samples};
    use microscope_data::capture::{
        builder::{CaptureBuilder, LineInput},
        records::{FrameKind, NONE},
    };
    use microscope_engine::model::{Pid, Tid};

    let mut builder = CaptureBuilder::new();
    let module = builder.module("/bin/app", Some("abcd"), [1; 16], 4096);
    let t1 = builder.thread(Pid::new(42), Tid::new(100), 0);
    let t2 = builder.thread(Pid::new(42), Tid::new(200), 0);

    let f_parent = builder.frame(FrameKind::Native, module, 0x1000, 0);
    let f_child = builder.frame(FrameKind::Native, module, 0x2000, 0);
    let f_other = builder.frame(FrameKind::Native, module, 0x3000, 0);
    for (frame, name) in [
        (f_parent, "handle_request"),
        (f_child, "hash_password"),
        (f_other, "worker_job"),
    ] {
        builder.symbolize(
            frame,
            module,
            &[LineInput {
                function: name,
                file: Some("app.rs"),
                line: 10,
                column: 1,
                declared: Some(("app.rs", 1)),
                role: 0,
            }],
        );
    }

    let s_parent = builder.stack(&[f_parent]);
    let s_child = builder.stack(&[f_child, f_parent]);
    let s_other = builder.stack(&[f_other]);

    // Thread 100 samples: before trace (50), in parent before child (150),
    // inside nested child (250), after child inside parent (350),
    // inside overlapping sibling extending past parent (550), after trace (700).
    builder.sample(t1, 50, 10, s_parent, NONE);
    builder.sample(t1, 150, 20, s_parent, NONE);
    builder.sample(t1, 250, 30, s_child, NONE);
    builder.sample(t1, 350, 40, s_parent, NONE);
    builder.sample(t1, 550, 50, s_child, NONE);
    builder.sample(t1, 700, 60, s_parent, NONE);

    // Thread 200 sample inside child2 window [200, 400).
    builder.sample(t2, 300, 70, s_other, NONE);

    let cap = builder.finish();
    let span = |id: &str, ts: i64, dur: i64, pid: i64, tid: i64| TraceSpanNode {
        span_id: id.to_owned(),
        parent_id: String::new(),
        depth: 0,
        service: "api".to_owned(),
        name: id.to_owned(),
        ts_ns: ts,
        duration_ns: dur,
        status: "ok".to_owned(),
        status_message: String::new(),
        exceptions: Vec::new(),
        pid,
        tid,
        host: "web-1".to_owned(),
    };

    let spans = vec![
        // Parent covers [100, 500) on tid 100.
        span("parent", 100, 400, 42, 100),
        // Nested child covers [200, 300) on tid 100 (must not double-count t=250).
        span("child", 200, 100, 42, 100),
        // Overlapping sibling covers [450, 600) on tid 100 (must include t=550).
        span("overlap", 450, 150, 42, 100),
        // Child on tid 200 covers [200, 400) (must include t=300 without interference).
        span("worker", 200, 200, 42, 200),
    ];

    let got = correlate_capture_samples(&cap, &spans);
    let by_key: BTreeMap<(u32, String), (u64, u64)> = got
        .iter()
        .map(|s| ((s.tid, s.function.clone()), (s.samples, s.weight)))
        .collect();

    assert_eq!(
        by_key.get(&(100, "hash_password".to_owned())),
        Some(&(2, 80)),
        "t=250 (30) and t=550 (50) must each be counted exactly once: {got:?}"
    );
    assert_eq!(
        by_key.get(&(100, "handle_request".to_owned())),
        Some(&(2, 60)),
        "t=150 (20) and t=350 (40) must be counted; t=50 and t=700 excluded: {got:?}"
    );
    assert_eq!(
        by_key.get(&(200, "worker_job".to_owned())),
        Some(&(1, 70)),
        "t=300 on tid 200 must be correlated independently: {got:?}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises remote flame scope construction, sample aggregation, and text/JSON trace rendering"
)]
fn remote_trace_correlation_builds_flame_scope_aggregates_and_renders_text_and_json() {
    use super::commands::{
        TraceSpanNode, TraceViewOutput, accumulate_flame_samples, build_remote_flame_request,
        finalize_remote_samples, remote_trace_groups, render_trace_text,
    };

    let spans = vec![
        TraceSpanNode {
            span_id: "1111111111111111".to_owned(),
            parent_id: String::new(),
            depth: 0,
            service: "orders-api".to_owned(),
            name: "POST /orders".to_owned(),
            ts_ns: 1_700_000_000_000_000_000,
            duration_ns: 80_000_000,
            status: "ok".to_owned(),
            status_message: String::new(),
            exceptions: Vec::new(),
            pid: 1234,
            tid: 1235,
            host: "node-a".to_owned(),
        },
        TraceSpanNode {
            span_id: "2222222222222222".to_owned(),
            parent_id: "1111111111111111".to_owned(),
            depth: 1,
            service: "orders-api".to_owned(),
            name: "hashPassword".to_owned(),
            ts_ns: 1_700_000_000_010_000_000,
            duration_ns: 50_000_000,
            status: "ok".to_owned(),
            status_message: String::new(),
            exceptions: Vec::new(),
            pid: 1234,
            tid: 1235,
            host: "node-a".to_owned(),
        },
    ];

    let groups = remote_trace_groups(&spans);
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].service, "orders-api");
    assert_eq!(groups[0].host, "node-a");
    assert_eq!(groups[0].start_ns, 1_700_000_000_000_000_000);
    assert_eq!(groups[0].end_ns, 1_700_000_000_080_000_000);
    assert_eq!(groups[0].pids, BTreeSet::from([1234]));

    let with_pid = build_remote_flame_request(Some(7), Some(99), &groups[0], true);
    assert_eq!(with_pid["scope"]["org_id"], 7);
    assert_eq!(with_pid["scope"]["project_ids"], serde_json::json!([99]));
    assert_eq!(
        with_pid["scope"]["filters"],
        serde_json::json!([
            { "dimension": "service.name", "value": "orders-api" },
            { "dimension": "host.name", "value": "node-a" },
            { "dimension": "process.pid", "value": "1234" },
        ])
    );
    let without_pid = build_remote_flame_request(None, Some(99), &groups[0], false);
    assert!(without_pid["scope"].get("org_id").is_none());
    assert_eq!(without_pid["scope"]["filters"].as_array().unwrap().len(), 2);

    let flame_resp = serde_json::json!({
        "nodes": 3,
        "weight": 50_000_000_u64,
        "samples": 5_u64,
        "unit": "nanoseconds",
        "locked": false,
        "keys": [
            { "name": "handleRequest", "kind": "function" },
            { "name": "pbkdf2Sync", "kind": "function" },
            { "name": "jsonEncode", "kind": "function" },
        ],
        "own": [0.0, 40_000_000.0, 10_000_000.0],
        "total": [50_000_000.0, 40_000_000.0, 10_000_000.0],
        "key": [0, 1, 2],
        "depth": [0, 1, 1],
    });
    let mut agg = BTreeMap::new();
    assert!(accumulate_flame_samples(&flame_resp, &mut agg));
    assert!(!accumulate_flame_samples(
        &serde_json::json!({ "locked": true, "weight": 100.0 }),
        &mut agg
    ));

    let samples = finalize_remote_samples(agg);
    assert_eq!(samples.len(), 2);
    assert_eq!(samples[0].function, "pbkdf2Sync");
    assert_eq!(samples[0].weight, 40_000_000);
    assert_eq!(samples[0].samples, 4);
    assert_eq!(samples[0].tid, 0);
    assert_eq!(samples[1].function, "jsonEncode");
    assert_eq!(samples[1].weight, 10_000_000);
    assert_eq!(samples[1].samples, 1);

    let view = TraceViewOutput {
        schema_version: 1,
        trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".to_owned(),
        span_count: spans.len(),
        log_count: 0,
        spans,
        logs: Vec::new(),
        profile_samples: samples,
    };

    // JSON keeps schema parity (no unexpected `host` field on spans).
    let json_val = serde_json::to_value(&view).unwrap();
    assert!(json_val["spans"][0].get("host").is_none());
    assert_eq!(json_val["profile_samples"].as_array().unwrap().len(), 2);

    let mut remote_text = Vec::new();
    render_trace_text(&view, true, &mut remote_text).unwrap();
    let rendered = String::from_utf8(remote_text).unwrap();
    assert!(
        rendered.contains("Profile samples (time overlap only, 5 samples, ~10.00ms/sample):"),
        "{rendered}"
    );
    assert!(
        rendered.contains("4 samples (~40.00ms est. CPU)  pbkdf2Sync"),
        "{rendered}"
    );
    assert!(
        rendered.contains("1 sample (~10.00ms est. CPU)  jsonEncode"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("tid=0"),
        "remote text should not print tid=0: {rendered}"
    );

    // Coarse fleet sampling (e.g. 1 sample = 500 ms on a 174 ms span) makes coarseness explicit.
    let coarse_view = TraceViewOutput {
        schema_version: 1,
        trace_id: view.trace_id.clone(),
        span_count: view.span_count,
        log_count: 0,
        spans: Vec::new(),
        logs: Vec::new(),
        profile_samples: vec![super::commands::TraceProfileSample {
            function: "coarseHotspot".to_owned(),
            samples: 1,
            weight: 500_000_000,
            tid: 0,
        }],
    };
    let mut coarse_text = Vec::new();
    render_trace_text(&coarse_view, true, &mut coarse_text).unwrap();
    let coarse_rendered = String::from_utf8(coarse_text).unwrap();
    assert!(
        coarse_rendered
            .contains("Profile samples (time overlap only, 1 sample, ~500.00ms/sample):"),
        "{coarse_rendered}"
    );
    assert!(
        coarse_rendered.contains("1 sample (~500.00ms est. CPU)  coarseHotspot"),
        "{coarse_rendered}"
    );

    // Local trace text also labels CPU samples as `time overlap only` with sample count.
    let mut local_view = view;
    local_view.profile_samples[0].tid = 1235;
    let mut local_text = Vec::new();
    render_trace_text(&local_view, false, &mut local_text).unwrap();
    let local_rendered = String::from_utf8(local_text).unwrap();
    assert!(
        local_rendered.contains("Profile samples (time overlap only, 5 samples):"),
        "{local_rendered}"
    );
    assert!(
        local_rendered.contains("tid=1235  4 samples (weight=40000000)  pbkdf2Sync"),
        "{local_rendered}"
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises histogram detection, quantile queries, and DuckDB execution end-to-end"
)]
fn metrics_command_detects_and_queries_histograms_with_quantiles() {
    use super::QueryTargetArgs;
    use super::commands::{MetricsArgs, build_histograms_sql, detect_histogram_series};
    use microscope_data::object::MetricHistogramRecord;
    use microscope_sql::quantile::EXPLICIT_HISTOGRAM_SCALE;

    let dir = unique_temp_dir("metrics-hist");
    let db_path = dir.join("telemetry.duckdb");
    let store = LocalStore::open(&db_path).unwrap();
    let now = unix_now_ns();
    let ts_ms = (now - 10_000_000_000) / 1_000_000;
    let bounds = vec![10.0, 50.0, 100.0, 500.0];
    let hist_series = compute_series_hash(
        "http.server.request.duration",
        "api",
        "prod",
        "1.0",
        0,
        0,
        "ms",
        &bounds,
        &BTreeMap::new(),
        &BTreeMap::from([("route".to_owned(), "/orders".to_owned())]),
    );
    let gauge_series = compute_series_hash(
        "process.memory.rss",
        "api",
        "prod",
        "1.0",
        0,
        0,
        "By",
        &[],
        &BTreeMap::new(),
        &BTreeMap::new(),
    );
    let batch = NormalizedBatch {
        project: Some("local".to_owned()),
        metrics: Some(MetricsChunk {
            series: vec![
                MetricSeriesRecord {
                    series: hist_series,
                    metric: "http.server.request.duration".to_owned(),
                    service: "api".to_owned(),
                    kind: "histogram".to_owned(),
                    unit: "ms".to_owned(),
                    bounds: bounds.clone(),
                    attrs: BTreeMap::from([("route".to_owned(), "/orders".to_owned())]),
                    ..MetricSeriesRecord::default()
                },
                MetricSeriesRecord {
                    series: gauge_series,
                    metric: "process.memory.rss".to_owned(),
                    service: "api".to_owned(),
                    kind: "gauge".to_owned(),
                    unit: "By".to_owned(),
                    ..MetricSeriesRecord::default()
                },
            ],
            points: vec![MetricPointRecord {
                series: gauge_series,
                metric: "process.memory.rss".to_owned(),
                ts_ms,
                value: 1024.0,
                increase: 0.0,
            }],
            histograms: vec![MetricHistogramRecord {
                series: hist_series,
                metric: "http.server.request.duration".to_owned(),
                ts_ms,
                count_increase: 100,
                sum_increase: 4_500.0,
                scale: EXPLICIT_HISTOGRAM_SCALE,
                bounds,
                counts_increase: vec![20, 50, 20, 8, 2],
                zero_count_increase: 0,
                positive_offset: 0,
                negative_offset: 0,
                negative_counts_increase: Vec::new(),
            }],
            ..MetricsChunk::default()
        }),
        ..NormalizedBatch::default()
    };
    store.ingest_batch(&batch, "devbox").unwrap();
    drop(store);

    let target = QueryTarget::LocalDuckDb {
        run_dir: dir.clone(),
        db_path,
        run_id: "hist-run".to_owned(),
    };
    assert_eq!(
        detect_histogram_series(&target, "http.server.request.duration", None, 0, now),
        Some(true)
    );
    assert_eq!(
        detect_histogram_series(&target, "process.memory.rss", None, 0, now),
        Some(false)
    );
    assert_eq!(
        detect_histogram_series(&target, "nonexistent.metric", None, 0, now),
        None
    );

    let args = MetricsArgs {
        name: Some("http.server.request.duration".to_owned()),
        service_health: false,
        service: None,
        by: None,
        bucket: "1 minute".to_owned(),
        limit: 100,
        target: QueryTargetArgs::default(),
    };
    let hist_sql = build_histograms_sql(&args).unwrap();
    assert!(hist_sql.contains("FROM histograms"), "{hist_sql}");

    let exp = explain_query(&target, &hist_sql, 0, now).unwrap();
    assert_eq!(exp.table, "histograms");
    assert!(exp.translated_sql.contains("metric_histograms"), "{exp:?}");

    let res = execute_query(&target, &hist_sql, 0, now).unwrap();
    assert_eq!(res.rows.len(), 1);
    let row = super::row_to_object(&res.columns, &res.rows[0]);
    assert_eq!(row["service"], serde_json::json!("api"));
    assert_eq!(row["count"], serde_json::json!(100));
    assert_eq!(row["sum"], serde_json::json!(4500.0));
    let p50 = row["p50"].as_f64().unwrap();
    let p95 = row["p95"].as_f64().unwrap();
    let p99 = row["p99"].as_f64().unwrap();
    assert!(p50 > 10.0 && p50 <= 50.0, "p50={p50}");
    assert!(p95 > p50 && p99 >= p95, "p50={p50} p95={p95} p99={p99}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn local_queries_report_real_run_window_instead_of_1970_epoch() {
    use super::{OutputFormat, render_query_result};

    let dir = unique_temp_dir("local-window");
    let db_path = dir.join("telemetry.duckdb");
    let store = LocalStore::open(&db_path).unwrap();
    let start_ns = 1_796_990_400_000_000_000_i64;
    let end_ns = start_ns + 12_000_000_000;
    let log_ts = start_ns + 5_000_000_000;
    let batch = NormalizedBatch {
        project: Some("local".to_owned()),
        logs: Some(LogsChunk {
            records: vec![LogRecord {
                ts_ns: log_ts,
                observed_ts_ns: log_ts,
                severity: 9,
                body: "hello".to_owned(),
                service: "api".to_owned(),
                ..LogRecord::default()
            }],
            ..LogsChunk::default()
        }),
        ..NormalizedBatch::default()
    };
    store.ingest_batch(&batch, "devbox").unwrap();
    drop(store);

    let target = QueryTarget::LocalDuckDb {
        run_dir: dir.clone(),
        db_path,
        run_id: "win-run".to_owned(),
    };

    // 1. Without meta.json, falls back to actual data time bounds (never 1970-01-01).
    let res_no_meta = execute_query(
        &target,
        "SELECT ts, body FROM logs",
        0,
        end_ns + 60_000_000_000,
    )
    .unwrap();
    let w_no_meta = res_no_meta.window.as_ref().expect("data window");
    assert_eq!(w_no_meta.from_ns, log_ts);
    assert_eq!(w_no_meta.to_ns, log_ts);

    // 2. With meta.json (finished run), reports the run's real started_at_ns..ended_at_ns.
    std::fs::write(
        dir.join("meta.json"),
        serde_json::json!({
            "schema_version": 1,
            "run_id": "win-run",
            "started_at": format_rfc3339_ns(start_ns),
            "started_at_ns": start_ns,
            "ended_at": format_rfc3339_ns(end_ns),
            "ended_at_ns": end_ns
        })
        .to_string(),
    )
    .unwrap();
    let res_meta = execute_query(
        &target,
        "SELECT ts, body FROM logs",
        0,
        end_ns + 60_000_000_000,
    )
    .unwrap();
    let w_meta = res_meta.window.as_ref().expect("run meta window");
    assert_eq!(w_meta.from_ns, start_ns);
    assert_eq!(w_meta.to_ns, end_ns);

    let mut out = Vec::new();
    let mut err = Vec::new();
    render_query_result(&res_meta, OutputFormat::Table, &mut out, &mut err).unwrap();
    let err_str = String::from_utf8(err).unwrap();
    assert!(!err_str.contains("1970-01-01"), "{err_str}");
    assert!(
        err_str.contains(&format!(
            "window={}..{}",
            format_rfc3339_ns(start_ns),
            format_rfc3339_ns(end_ns)
        )),
        "{err_str}"
    );

    // 3. Explain also reports real run window.
    let exp = explain_query(
        &target,
        "SELECT ts, body FROM logs",
        0,
        end_ns + 60_000_000_000,
    )
    .unwrap();
    let w_exp = exp.window.as_ref().expect("explain window");
    assert_eq!(w_exp.from_ns, start_ns);
    assert_eq!(w_exp.to_ns, end_ns);

    // 4. Explicit user window (from_ns > 0) is preserved as-is.
    let explicit_from = start_ns - 60_000_000_000;
    let explicit_to = end_ns + 60_000_000_000;
    let res_explicit = execute_query(
        &target,
        "SELECT ts, body FROM logs",
        explicit_from,
        explicit_to,
    )
    .unwrap();
    let w_exp_user = res_explicit.window.as_ref().expect("explicit window");
    assert_eq!(w_exp_user.from_ns, explicit_from);
    assert_eq!(w_exp_user.to_ns, explicit_to);

    let _ = std::fs::remove_dir_all(&dir);
}
