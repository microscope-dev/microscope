use std::{
    net::SocketAddr,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

use microscope_data::sanitize::Sanitizer;

use crate::{
    Error, Result, TelemetryConfig, TelemetryRuntime, journald,
    normalizer::{self, NormalizerConfig, PidIdentityResolver, TelemetryEvent, TelemetrySink},
    validate_memory_budget,
};

struct VecSink(Arc<(Mutex<Vec<normalizer::NormalizedBatch>>, Condvar)>);
impl TelemetrySink for VecSink {
    fn emit(&mut self, batch: normalizer::NormalizedBatch) -> Result<()> {
        let (lock, cv) = &*self.0;
        lock.lock().unwrap().push(batch);
        cv.notify_all();
        Ok(())
    }
}

#[test]
fn memory_budget_validation_fails_fast_with_breakdown() {
    let cfg = TelemetryConfig::default();
    // Default telemetry total is 128 MiB on Linux (112 MiB on macOS without journald)
    // plus 32 MiB profiler.
    let expected_telemetry = if cfg!(target_os = "linux") { 128 } else { 112 };
    let expected_total = expected_telemetry + 32;
    assert_eq!(cfg.total_telemetry_mib(), expected_telemetry);
    assert!(validate_memory_budget(true, Some(expected_total), &cfg).is_ok());
    let err = validate_memory_budget(true, Some(expected_telemetry), &cfg).unwrap_err();
    assert!(err.contains(&format!("{expected_total} MiB")));
    assert!(err.contains("profiler=32 MiB"));
    assert!(err.contains("normalizer=32 MiB"));
    assert!(err.contains(&format!("limits.memory_mib={expected_telemetry} MiB")));
}

#[test]
fn node_sources_deliver_logs_and_live_host_metrics_but_cluster_skips_them() {
    let dir = crate::scratch::Scratch::new();
    dir.file("example.log", "source test\ntrailing line\n");
    let journal = journald::tests::build_synthetic_journal(
        &[(1, 123, vec![("MESSAGE=journal test", 0)])],
        true,
    );
    std::fs::write(dir.path().join("system.journal"), journal).unwrap();
    let mut cfg = TelemetryConfig::disabled();
    cfg.journald.enabled = true;
    cfg.journald.paths = vec![dir.path().to_owned()];
    cfg.logs.enabled = true;
    cfg.logs.pod_logs = false;
    cfg.logs
        .globs
        .push(dir.path().join("*.log").display().to_string());
    cfg.host_metrics.enabled = true;
    cfg.host_metrics.lifecycle_bpf = false;
    cfg.chunk_ms = 50;
    let out = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
    for cluster in [true, false] {
        let rt = TelemetryRuntime::start(
            &cfg,
            NormalizerConfig::default(),
            Sanitizer::new(
                &microscope_data::sanitize::Builtin::DEFAULT,
                Vec::new(),
                microscope_data::sanitize::HashKey::new(b"test-key"),
            ),
            None,
            false,
            Box::new(VecSink(Arc::clone(&out))),
        )
        .unwrap();
        rt.start_sources(&cfg, dir.path(), "node", Some("demo".into()), cluster);
        if cluster {
            rt.stop();
            assert!(!dir.path().join("log_offsets.bin").exists());
            assert!(out.0.lock().unwrap().is_empty());
            continue;
        }
        let (guard, wait) =
            out.1
                .wait_timeout_while(out.0.lock().unwrap(), Duration::from_secs(3), |batches| {
                    let mut log = false;
                    let mut journal = false;
                    let mut metric = false;
                    for b in batches
                        .iter()
                        .filter(|b| b.project.as_deref() == Some("demo"))
                    {
                        if let Some(logs) = &b.logs {
                            log |= logs.records.iter().any(|r| r.body == "source test");
                            journal |= logs.records.iter().any(|r| r.body == "journal test");
                        }
                        metric |= b.metrics.as_ref().is_some_and(|c| {
                            c.points.iter().any(|p| p.metric == "node_time_seconds")
                        });
                    }
                    !log || !metric || !journal
                })
                .unwrap();
        drop(guard);
        assert!(!wait.timed_out(), "{:?}", rt.stats.snapshot());
        rt.stop();
        assert!(dir.path().join("log_offsets.bin").exists());
        assert_eq!(
            journald::JournalCursor::load(&dir.path().join("journal_cursor")).seqnum,
            1
        );
        assert!(
            out.0
                .lock()
                .unwrap()
                .iter()
                .filter_map(|b| b.logs.as_ref())
                .flat_map(|c| &c.records)
                .any(|r| r.body == "trailing line")
        );
    }
}

/// Looks up a process for longer than a chunk lasts.
struct SlowResolver;
impl PidIdentityResolver for SlowResolver {
    fn resolve_pid(&self, _pid: u32) -> Option<normalizer::ObservedPidContext> {
        thread::sleep(Duration::from_millis(60)); // sleep-ok: workload
        None
    }
}

#[test]
fn a_chunk_deadline_inside_a_request_does_not_split_it() {
    let mut cfg = TelemetryConfig::disabled();
    cfg.otlp_http.enabled = true;
    cfg.otlp_http.bind = "127.0.0.1:0".parse().unwrap();
    cfg.chunk_ms = 50;

    let out = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
    let rt = TelemetryRuntime::start(
        &cfg,
        NormalizerConfig::default(),
        Sanitizer::new(
            &microscope_data::sanitize::Builtin::DEFAULT,
            Vec::new(),
            microscope_data::sanitize::HashKey::new(b"test-key"),
        ),
        Some(Arc::new(SlowResolver)),
        false,
        Box::new(VecSink(Arc::clone(&out))),
    )
    .unwrap();

    let body = r#"{"resourceLogs":[{"resource":{"attributes":[{"key":"process.pid","value":{"intValue":"1"}}]},"scopeLogs":[{"logRecords":[{"body":{"stringValue":"a"}},{"body":{"stringValue":"b"}},{"body":{"stringValue":"c"}}]}]}]}"#;
    ureq::post(&format!("http://{}/v1/logs", rt.bound.otlp_http.unwrap()))
        .header("Content-Type", "application/json")
        .send(body)
        .unwrap();
    rt.stop();

    let batches: Vec<usize> = out
        .0
        .lock()
        .unwrap()
        .iter()
        .filter_map(|b| b.logs.as_ref())
        .map(|c| c.records.len())
        .collect();
    assert_eq!(batches, [3]);
}

#[test]
fn end_to_end_otlp_http_prom_rw_and_statsd_flow_through_normalizer() {
    let mut cfg = TelemetryConfig::disabled();
    cfg.otlp_http.enabled = true;
    cfg.otlp_http.bind = "127.0.0.1:0".parse().unwrap();
    cfg.prometheus.remote_write_enabled = true;
    cfg.statsd.enabled = true;
    cfg.statsd.bind = "127.0.0.1:0".parse().unwrap();
    cfg.statsd.flush_secs = 1;
    cfg.chunk_ms = 50;

    let out = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
    let rt = TelemetryRuntime::start(
        &cfg,
        NormalizerConfig {
            agent_id: 1,
            default_project: Some("demo".into()),
            ..NormalizerConfig::default()
        },
        Sanitizer::new(
            &microscope_data::sanitize::Builtin::DEFAULT,
            Vec::new(),
            microscope_data::sanitize::HashKey::new(b"test-key"),
        ),
        None,
        false,
        Box::new(VecSink(Arc::clone(&out))),
    )
    .unwrap();

    let http_addr = rt.bound.otlp_http.unwrap();
    let udp_addr = rt.bound.statsd_udp.unwrap();

    // 1. Send OTLP JSON log
    let log_body = r#"{"resourceLogs":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"web"}}]},"scopeLogs":[{"logRecords":[{"severityNumber":17,"body":{"stringValue":"hello otlp"}}]}]}]}"#;
    let r1 = ureq::post(&format!("http://{http_addr}/v1/logs"))
        .header("Content-Type", "application/json")
        .send(log_body)
        .unwrap();
    assert_eq!(r1.status().as_u16(), 200);

    // 2. Send StatsD counter over UDP
    let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    udp.send_to(b"hits:5|c|#service:web", udp_addr).unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    let (lock, cv) = &*out;
    let mut guard = lock.lock().unwrap();
    loop {
        let has_log = guard
            .iter()
            .filter_map(|b| b.logs.as_ref())
            .flat_map(|c| &c.records)
            .any(|r| r.body == "hello otlp" && r.service == "web");
        let has_metric = guard
            .iter()
            .filter_map(|b| b.metrics.as_ref())
            .flat_map(|c| &c.points)
            .any(|p| p.metric == "hits" && (p.increase - 5.0).abs() < 1e-6);
        if has_log && has_metric {
            break;
        }
        let rem = deadline.saturating_duration_since(Instant::now());
        assert!(
            !rem.is_zero(),
            "timed out waiting for OTLP log and StatsD metric"
        );
        guard = cv.wait_timeout(guard, rem).unwrap().0;
    }
    drop(guard);
    rt.stop();
}

#[test]
fn dropping_runtime_inside_tokio_async_context_does_not_panic() {
    let mut cfg = TelemetryConfig::disabled();
    cfg.otlp_http.enabled = true;
    cfg.otlp_http.bind = SocketAddr::from(([127, 0, 0, 1], 0));
    cfg.statsd.enabled = true;
    cfg.statsd.bind = SocketAddr::from(([127, 0, 0, 1], 0));
    cfg.statsd.flush_secs = 1;
    cfg.chunk_ms = 50;

    for flavor in ["current_thread", "multi_thread"] {
        let outer = if flavor == "current_thread" {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        } else {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap()
        };

        let cfg_clone = cfg.clone();
        outer.block_on(async move {
            let out = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
            let rt = tokio::task::spawn_blocking(move || {
                TelemetryRuntime::start(
                    &cfg_clone,
                    NormalizerConfig::default(),
                    Sanitizer::new(
                        &microscope_data::sanitize::Builtin::DEFAULT,
                        Vec::new(),
                        microscope_data::sanitize::HashKey::new(b"test-key"),
                    ),
                    None,
                    false,
                    Box::new(VecSink(out)),
                )
                .unwrap()
            })
            .await
            .unwrap();

            // Drop directly inside an async Tokio runtime context; must not panic.
            drop(rt);
        });
    }
}

#[test]
fn failed_sink_emit_records_actual_lost_item_counts_on_periodic_and_shutdown_flush() {
    struct FailingSink(Arc<std::sync::atomic::AtomicUsize>);
    impl TelemetrySink for FailingSink {
        fn emit(&mut self, _batch: normalizer::NormalizedBatch) -> Result<()> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Err(Error::sink("simulated disk full"))
        }
    }

    // Shutdown flush path (long chunk_ms so nothing cuts before stop).
    {
        let mut cfg = TelemetryConfig::disabled();
        cfg.chunk_ms = 60_000;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rt = TelemetryRuntime::start(
            &cfg,
            NormalizerConfig {
                agent_id: 1,
                default_project: Some("demo".into()),
                ..NormalizerConfig::default()
            },
            Sanitizer::new(
                &microscope_data::sanitize::Builtin::DEFAULT,
                Vec::new(),
                microscope_data::sanitize::HashKey::new(b"test-key"),
            ),
            None,
            false,
            Box::new(FailingSink(Arc::clone(&calls))),
        )
        .unwrap();
        let stats = Arc::clone(&rt.stats);
        let tx = rt.sender();
        for i in 0..7_u64 {
            tx.blocking_send(TelemetryEvent::Span(normalizer::RawSpan {
                ts_ns: 1_700_000_000_000_000_000 + i64::try_from(i).unwrap(),
                span_id: i + 1,
                name: format!("span-{i}"),
                ..normalizer::RawSpan::default()
            }))
            .unwrap();
        }
        rt.stop();
        assert!(calls.load(std::sync::atomic::Ordering::Relaxed) >= 1);
        assert_eq!(stats.drops_for("normalizer", "sink_error"), 7);
    }

    // Periodic flush path (50ms chunk_ms).
    {
        let mut cfg = TelemetryConfig::disabled();
        cfg.chunk_ms = 50;
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let rt = TelemetryRuntime::start(
            &cfg,
            NormalizerConfig {
                agent_id: 1,
                default_project: Some("demo".into()),
                ..NormalizerConfig::default()
            },
            Sanitizer::new(
                &microscope_data::sanitize::Builtin::DEFAULT,
                Vec::new(),
                microscope_data::sanitize::HashKey::new(b"test-key"),
            ),
            None,
            false,
            Box::new(FailingSink(Arc::clone(&calls))),
        )
        .unwrap();
        let stats = Arc::clone(&rt.stats);
        let tx = rt.sender();
        for i in 0..5_u64 {
            tx.blocking_send(TelemetryEvent::Span(normalizer::RawSpan {
                ts_ns: 1_700_000_000_000_000_000 + i64::try_from(i).unwrap(),
                span_id: i + 1,
                name: format!("periodic-{i}"),
                ..normalizer::RawSpan::default()
            }))
            .unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while stats.drops_for("normalizer", "sink_error") < 5 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for periodic sink_error drop count"
            );
            std::thread::yield_now();
        }
        assert_eq!(stats.drops_for("normalizer", "sink_error"), 5);
        rt.stop();
    }
}
