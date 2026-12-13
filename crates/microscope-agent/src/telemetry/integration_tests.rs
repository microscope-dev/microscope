//! Phase 4 integration, multi-language SDK fixture, OTLP gRPC, spool round-trip,
//! and throughput budget tests.

use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use microscope_data::sanitize::{Builtin, HashKey, Sanitizer};
use opentelemetry_proto::tonic::{
    collector::logs::v1::{ExportLogsServiceRequest, logs_service_client::LogsServiceClient},
    common::v1::{AnyValue, KeyValue, any_value},
    logs::v1::{LogRecord as ProtoLogRecord, ResourceLogs, ScopeLogs},
    resource::v1::Resource,
};

use super::{
    TelemetryConfig, TelemetryRuntime,
    normalizer::{
        NormalizedBatch, Normalizer, NormalizerConfig, RawLog, TelemetryEvent, TelemetrySink,
        TelemetryStats,
    },
    prometheus::{ScrapeTarget, scrape_once},
    statsd::{StatsdAggregator, parse_statsd_packet},
};

struct CollectSink(Arc<(Mutex<Vec<NormalizedBatch>>, Condvar)>);

impl TelemetrySink for CollectSink {
    fn emit(&mut self, batch: NormalizedBatch) -> anyhow::Result<()> {
        let (lock, cv) = &*self.0;
        lock.lock().unwrap().push(batch);
        cv.notify_all();
        Ok(())
    }
}

fn wait_until(
    out: &Arc<(Mutex<Vec<NormalizedBatch>>, Condvar)>,
    timeout: Duration,
    pred: impl Fn(&[NormalizedBatch]) -> bool,
) {
    let deadline = Instant::now() + timeout;
    let (lock, cv) = &**out;
    let mut guard = lock.lock().unwrap();
    while !pred(&guard) {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        guard = cv.wait_timeout(guard, rem).unwrap().0;
    }
    drop(guard);
}

fn test_sanitizer() -> Sanitizer {
    Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"phase4-test"))
}

fn fixture_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .join("tests/fixtures/telemetry")
}

#[test]
fn otlp_grpc_receives_compressed_logs_end_to_end() {
    let mut cfg = TelemetryConfig::disabled();
    cfg.otlp_grpc.enabled = true;
    cfg.otlp_grpc.bind = "127.0.0.1:0".parse().unwrap();
    cfg.chunk_ms = 80;

    let out = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
    let runtime = TelemetryRuntime::start(
        &cfg,
        NormalizerConfig {
            agent_id: 9,
            default_project: Some("grpc-proj".into()),
            ..NormalizerConfig::default()
        },
        test_sanitizer(),
        None,
        false,
        Box::new(CollectSink(Arc::clone(&out))),
    )
    .unwrap();
    let grpc_addr = runtime.bound.otlp_grpc.unwrap();

    let client_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    client_rt.block_on(async move {
        let mut client = LogsServiceClient::connect(format!("http://{grpc_addr}"))
            .await
            .unwrap()
            .send_compressed(tonic::codec::CompressionEncoding::Gzip);
        let req = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "service.name".into(),
                        value: Some(AnyValue {
                            value: Some(any_value::Value::StringValue("grpc-svc".into())),
                        }),
                        key_strindex: 0,
                    }],
                    ..Resource::default()
                }),
                scope_logs: vec![ScopeLogs {
                    log_records: vec![ProtoLogRecord {
                        time_unix_nano: 1_700_000_000_000_000_000,
                        severity_number: 17,
                        body: Some(AnyValue {
                            value: Some(any_value::Value::StringValue(
                                "hello over grpc gzip".into(),
                            )),
                        }),
                        ..ProtoLogRecord::default()
                    }],
                    ..ScopeLogs::default()
                }],
                ..ResourceLogs::default()
            }],
        };
        let resp = client.export(req).await.unwrap().into_inner();
        assert!(resp.partial_success.is_none());
    });

    wait_until(&out, Duration::from_secs(5), |batches| {
        batches
            .iter()
            .filter_map(|b| b.logs.as_ref())
            .flat_map(|c| &c.records)
            .any(|r| r.service == "grpc-svc" && r.body == "hello over grpc gzip")
    });
    runtime.stop();

    let found = {
        let batches = out.0.lock().unwrap();
        batches
            .iter()
            .filter_map(|b| b.logs.as_ref())
            .flat_map(|c| &c.records)
            .any(|r| r.service == "grpc-svc" && r.body == "hello over grpc gzip")
    };
    assert!(found, "OTLP gRPC gzip log must reach normalizer sink");
}

#[test]
fn telemetry_multipart_post_round_trips_through_spool() {
    let dir = crate::scratch::Scratch::new();
    let mut spool = crate::spool::Spool::open(dir.path(), 8 * 1024 * 1024).unwrap();
    let stats = Arc::new(TelemetryStats::default());
    let mut norm = Normalizer::new(
        NormalizerConfig {
            agent_id: 55,
            default_project: Some("spool-proj".into()),
            ..NormalizerConfig::default()
        },
        test_sanitizer(),
        stats,
        None,
        false,
    );
    norm.ingest(TelemetryEvent::Log(RawLog {
        ts_ns: 1_700_000_000_000_000_000,
        observed_ts_ns: 1_700_000_000_000_000_000,
        severity: 17,
        body: "spooled telemetry log".into(),
        ..RawLog::default()
    }));
    let batches = norm.cut_batches(1_700_000_005_000_000_000);
    let posts = batches[0]
        .encode_posts(
            1,
            2,
            55,
            1_700_000_005_000_000_000,
            crate::spool::MAX_POST_BYTES,
        )
        .unwrap();
    assert_eq!(posts.len(), 1);
    let number = spool.allocate_chunk().unwrap();
    let written = spool.push_raw_post(number, &posts[0]).unwrap();
    assert!(written > 0);

    let sanitizer = test_sanitizer();
    let batch = spool
        .peek_batch(
            crate::spool::MAX_POST_BYTES,
            55,
            1_700_000_006_000_000_000,
            &sanitizer,
        )
        .unwrap()
        .expect("telemetry post must dequeue from spool");
    // The batch re-packs the chunk's parts, so compare what they decode to.
    let logs = |post: &[u8]| {
        let reader = microscope_data::object::ObjectReader::open(post).unwrap();
        assert_eq!(reader.parts().len(), 1);
        let sections = reader.part_sections(0, None).unwrap();
        microscope_data::object::decode_logs_sections(&sections).unwrap()
    };
    assert_eq!(logs(batch.post.as_bytes()), logs(&posts[0]));
    assert_eq!(spool.ack(batch.owner_gen, &batch.numbers).unwrap(), 1);
    assert!(spool.is_empty());
}

#[test]
fn throughput_exceeds_10k_logs_and_50k_statsd_packets_per_sec() {
    // 1. 50,000 StatsD packets parse + aggregate
    let sample_pkt = b"http.requests:1|c|#service:api,env:prod,code:200";
    let t0 = Instant::now();
    let mut agg = StatsdAggregator::new(1000);
    for _ in 0..50_000 {
        for m in parse_statsd_packet(sample_pkt) {
            agg.ingest(&m, None, None);
        }
    }
    let statsd_elapsed = t0.elapsed();
    let statsd_pps = 50_000.0 / statsd_elapsed.as_secs_f64();
    assert!(
        statsd_elapsed < Duration::from_secs(1),
        "50,000 StatsD packets took {:.3}s ({:.0} pkt/s < 50k/s budget)",
        statsd_elapsed.as_secs_f64(),
        statsd_pps
    );

    // 2. 10,000 log lines normalize + scrub + columnar encode + zstd
    let stats = Arc::new(TelemetryStats::default());
    let mut norm = Normalizer::new(
        NormalizerConfig {
            agent_id: 1,
            default_project: Some("bench".into()),
            ..NormalizerConfig::default()
        },
        test_sanitizer(),
        stats,
        None,
        false,
    );
    let t1 = Instant::now();
    for i in 0..10_000_i64 {
        norm.ingest(TelemetryEvent::Log(RawLog {
            ts_ns: 1_700_000_000_000_000_000 + i * 1000,
            observed_ts_ns: 1_700_000_000_000_000_000 + i * 1000,
            severity: 9,
            body: format!("handled request id={i} status=200 latency_ms=12"),
            ..RawLog::default()
        }));
    }
    let batches = norm.cut_batches(1_700_000_005_000_000_000);
    let posts = batches[0]
        .encode_posts(
            1,
            1,
            1,
            1_700_000_005_000_000_000,
            crate::spool::MAX_POST_BYTES,
        )
        .unwrap();
    let logs_elapsed = t1.elapsed();
    assert!(!posts.is_empty());
    assert!(
        logs_elapsed < Duration::from_secs(1),
        "10,000 log lines took {:.3}s (> 1s budget)",
        logs_elapsed.as_secs_f64()
    );
}

#[test]
#[allow(clippy::too_many_lines)]
fn all_five_language_fixtures_deliver_all_signals_accurately() {
    let root = fixture_root();
    let scratch = crate::scratch::Scratch::new();

    // Compile the Rust and Java fixtures into scratch so we never pollute the source tree.
    let rust_bin = scratch.path().join("rust-fixture");
    let rust_build = Command::new("rustc")
        .args(["-O", "-o"])
        .arg(&rust_bin)
        .arg(root.join("rust/app.rs"))
        .status()
        .expect("rustc must be available");
    assert!(rust_build.success(), "compiling Rust fixture failed");

    let java_dir = scratch.path().join("java-classes");
    std::fs::create_dir_all(&java_dir).unwrap();
    let java_build = Command::new("javac")
        .arg("-d")
        .arg(&java_dir)
        .arg(root.join("java/App.java"))
        .status()
        .expect("javac must be available");
    assert!(java_build.success(), "compiling Java fixture failed");

    let go_bin = scratch.path().join("go-fixture");
    let go_build = Command::new("go")
        .args(["build", "-o"])
        .arg(&go_bin)
        .arg(root.join("go/main.go"))
        .status()
        .expect("go must be available");
    assert!(go_build.success(), "compiling Go fixture failed");

    let mut cfg = TelemetryConfig::disabled();
    cfg.otlp_http.enabled = true;
    cfg.otlp_http.bind = "127.0.0.1:0".parse().unwrap();
    cfg.statsd.enabled = true;
    cfg.statsd.bind = "127.0.0.1:0".parse().unwrap();
    cfg.statsd.flush_secs = 1;
    cfg.chunk_ms = 100;

    let out = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
    let runtime = TelemetryRuntime::start(
        &cfg,
        NormalizerConfig {
            agent_id: 77,
            default_project: Some("fixtures".into()),
            ..NormalizerConfig::default()
        },
        test_sanitizer(),
        None,
        false,
        Box::new(CollectSink(Arc::clone(&out))),
    )
    .unwrap();
    let otlp_http = format!("http://{}", runtime.bound.otlp_http.unwrap());
    let statsd_addr = runtime.bound.statsd_udp.unwrap();
    let tx = runtime.sender();

    let cases: Vec<(&str, &str, Command)> = vec![
        ("python", "fixture-python", {
            let mut c = Command::new("python3");
            c.arg(root.join("python/app.py"));
            c
        }),
        ("node", "fixture-node", {
            let mut c = Command::new("node");
            c.arg(root.join("node/app.mjs"));
            c
        }),
        ("go", "fixture-go", Command::new(&go_bin)),
        ("java", "fixture-java", {
            let mut c = Command::new("java");
            c.arg("-cp").arg(&java_dir).arg("App");
            c
        }),
        ("rust", "fixture-rust", Command::new(&rust_bin)),
    ];

    for (lang, svc, mut cmd) in cases {
        let mut child = cmd
            .env("OTEL_EXPORTER_OTLP_ENDPOINT", &otlp_http)
            .env("OTEL_SERVICE_NAME", svc)
            .env("STATSD_HOST", statsd_addr.ip().to_string())
            .env("STATSD_PORT", statsd_addr.port().to_string())
            .env("FIXTURE_WAIT_STDIN", "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {lang} fixture: {e}"));

        let stdin = child.stdin.take();
        // Read ready line with listening Prometheus port and scrape it while alive!
        let stdout = child.stdout.take().unwrap();
        let mut reader = std::io::BufReader::new(stdout);
        let mut line = String::new();
        std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
        let ready: serde_json::Value = serde_json::from_str(line.trim())
            .unwrap_or_else(|e| panic!("{lang} stdout={line:?}: {e}"));
        let prom_port = ready["prom_port"].as_u64().unwrap();

        let target = ScrapeTarget {
            url: format!("http://127.0.0.1:{prom_port}/metrics"),
            job: svc.to_owned(),
            project: Some("fixtures".into()),
            service: Some(svc.to_owned()),
            namespace: String::new(),
            pod: String::new(),
            container: String::new(),
        };
        let scraped = scrape_once(&target, Duration::from_secs(3))
            .unwrap_or_else(|e| panic!("prometheus scrape failed for {lang}: {e}"));
        assert!(
            scraped.events.len() >= 2,
            "{lang} scrape returned {} events",
            scraped.events.len()
        );
        for ev in scraped.events {
            let _ = tx.try_send(ev);
        }

        drop(stdin);
        let status = child.wait().unwrap();
        assert!(status.success(), "{lang} fixture exited with {status}");
    }

    // Wait for StatsD 1s flush + normalizer cut via Condvar.
    wait_until(&out, Duration::from_secs(5), |batches| {
        let statsd_hits = batches
            .iter()
            .filter_map(|b| b.metrics.as_ref())
            .flat_map(|c| &c.points)
            .filter(|p| p.metric == "fixture.statsd.hits")
            .count();
        statsd_hits >= 5
    });
    runtime.stop();

    let batches = out.0.lock().unwrap().clone();
    for svc in [
        "fixture-python",
        "fixture-node",
        "fixture-go",
        "fixture-java",
        "fixture-rust",
    ] {
        // 1. Log with correlated trace_id
        let log = batches
            .iter()
            .filter_map(|b| b.logs.as_ref())
            .flat_map(|c| &c.records)
            .find(|r| r.service == svc && r.body.contains("connection refused"));
        assert!(log.is_some(), "{svc}: missing correlated error log");
        assert_ne!(
            log.unwrap().trace_id,
            [0; 16],
            "{svc}: trace_id must be non-zero"
        );

        // 2. Spans (root + child) with SQL literals scrubbed by default!
        let spans: Vec<_> = batches
            .iter()
            .filter_map(|b| b.traces.as_ref())
            .flat_map(|c| &c.spans)
            .filter(|s| s.service == svc)
            .collect();
        assert_eq!(spans.len(), 2, "{svc}: expected 2 spans");
        let db_span = spans.iter().find(|s| s.name == "SELECT orders").unwrap();
        let stmt = db_span.attrs.get("db.statement").unwrap();
        assert!(
            !stmt.contains("@example.com"),
            "{svc}: SQL literal email must be scrubbed by default, got {stmt:?}"
        );

        // 3. Cumulative counter increase across start_ts reset: 0 + (25-10) + 7 = 22.0!
        let total_inc: f64 = batches
            .iter()
            .filter_map(|b| b.metrics.as_ref())
            .flat_map(|c| &c.points)
            .filter(|p| p.metric == "fixture_requests_total")
            .filter(|p| {
                batches
                    .iter()
                    .filter_map(|b| b.metrics.as_ref())
                    .flat_map(|c| &c.series)
                    .any(|s| s.series == p.series && s.service == svc)
            })
            .map(|p| p.increase)
            .sum();
        assert!(
            (total_inc - 22.0).abs() < 1e-6,
            "{svc}: expected counter increase 22.0 across reset, got {total_inc}"
        );

        // 4. StatsD counter arrived
        let statsd_inc: f64 = batches
            .iter()
            .filter_map(|b| b.metrics.as_ref())
            .flat_map(|c| &c.points)
            .filter(|p| p.metric == "fixture.statsd.hits")
            .filter(|p| {
                batches
                    .iter()
                    .filter_map(|b| b.metrics.as_ref())
                    .flat_map(|c| &c.series)
                    .any(|s| s.series == p.series && s.service == svc)
            })
            .map(|p| p.increase)
            .sum();
        assert!(
            (statsd_inc - 5.0).abs() < 1e-6,
            "{svc}: expected StatsD hits increase 5.0, got {statsd_inc}"
        );

        // 5. Prometheus scraped gauge arrived
        let has_prom = batches
            .iter()
            .filter_map(|b| b.metrics.as_ref())
            .flat_map(|c| &c.points)
            .any(|p| p.metric == "fixture_prom_temp" && (p.value - 21.5).abs() < 1e-6);
        assert!(has_prom, "{svc}: missing Prometheus scraped gauge");

        // 6. Histogram arrived
        let has_hist = batches
            .iter()
            .filter_map(|b| b.metrics.as_ref())
            .flat_map(|c| &c.histograms)
            .any(|h| h.metric == "fixture_latency_seconds" && h.count_increase == 4);
        assert!(has_hist, "{svc}: missing delta histogram");
    }
}
