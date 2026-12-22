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
    let _ = getrandom::fill(&mut rand_bytes);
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
#[allow(clippy::too_many_lines)]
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
