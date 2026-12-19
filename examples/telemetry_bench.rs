//! Telemetry pipeline performance benchmark harness for profiling with
//! `microscope record --preset dev -o bench.usprof -- target/profiling/examples/telemetry_bench`.

#![allow(
    clippy::cast_possible_wrap,
    clippy::cast_precision_loss,
    clippy::too_many_lines
)]

use std::{collections::BTreeMap, fmt::Write as _, hint::black_box, sync::Arc, time::Instant};

use microscope_cli::local_store::LocalStore;
use microscope_cli::microscope_telemetry::{
    normalizer::{
        MetricKindTag, Normalizer, NormalizerConfig, RawLog, RawMetric, RawSenderContext, RawSpan,
        TelemetryEvent, TelemetryStats,
    },
    otlp_json::decode_otlp_traces_json,
    prometheus::parse_prometheus_text,
    statsd::StatsdAggregator,
};
use microscope_data::sanitize::{Builtin, HashKey, Sanitizer};
use microscope_sql::{PlanOptions, TimeWindow, check, parse, plan};

fn bench_statsd(iters: usize) -> f64 {
    let packets: [&[u8]; 4] = [
        b"http.requests:1|c|#service:api,env:prod,code:200,region:us-east",
        b"http.requests:1|c|#service:api,env:prod,code:500,region:us-west",
        b"http.latency_ms:14.7|ms|#service:checkout,route:/orders",
        b"db.pool.active:42|g|#service:checkout,pool:primary",
    ];
    let t0 = Instant::now();
    let mut agg = StatsdAggregator::new(10_000);
    for i in 0..iters {
        let pkt = packets[i & 3];
        agg.ingest_packet(pkt, None, None);
    }
    let flushed = agg.flush(1_796_990_400_000_000_000);
    black_box(flushed.len());
    let secs = t0.elapsed().as_secs_f64();
    println!(
        "statsd_parse_agg   iters={iters:>7}  elapsed={:.3}s  throughput={:.0} pkt/s",
        secs,
        (iters as f64) / secs
    );
    secs
}

fn bench_prometheus(lines: usize) -> f64 {
    let mut payload = String::with_capacity(lines * 96);
    payload.push_str("# HELP http_requests_total Total HTTP requests\n");
    payload.push_str("# TYPE http_requests_total counter\n");
    for i in 0..lines {
        let _ = writeln!(
            payload,
            "http_requests_total{{service=\"api\",method=\"POST\",code=\"{}\",instance=\"pod-{}\"}} {}",
            200 + (i % 5),
            i % 64,
            i * 3 + 1
        );
    }
    let bytes = payload.as_bytes();
    let ctx = RawSenderContext {
        service: "api".to_owned(),
        ..RawSenderContext::default()
    };
    let t0 = Instant::now();
    let out = parse_prometheus_text(bytes, 1_796_990_400_000_000_000, &ctx);
    black_box(out.events.len());
    let secs = t0.elapsed().as_secs_f64();
    println!(
        "prom_text_parse    lines={lines:>7}  elapsed={:.3}s  throughput={:.0} lines/s  ({:.1} MB/s)",
        secs,
        (lines as f64) / secs,
        (bytes.len() as f64 / 1_000_000.0) / secs
    );
    secs
}

fn bench_otlp_json(batches: usize, spans_per_batch: usize) -> f64 {
    let mut spans = Vec::with_capacity(spans_per_batch);
    for i in 0..spans_per_batch {
        spans.push(serde_json::json!({
            "traceId": format!("{:032x}", i + 1),
            "spanId": format!("{:016x}", i + 100),
            "name": "POST /orders",
            "kind": "SPAN_KIND_SERVER",
            "startTimeUnixNano": "1796990400000000000",
            "endTimeUnixNano": "1796990400045000000",
            "status": {"code": "STATUS_CODE_OK"},
            "attributes": [
                {"key": "http.method", "value": {"stringValue": "POST"}},
                {"key": "http.status_code", "value": {"intValue": "200"}},
                {"key": "db.statement", "value": {"stringValue": "SELECT * FROM orders WHERE id = 42"}}
            ]
        }));
    }
    let body = serde_json::to_vec(&serde_json::json!({
        "resourceSpans": [{
            "resource": {"attributes": [{"key": "service.name", "value": {"stringValue": "checkout"}}]},
            "scopeSpans": [{"scope": {"name": "bench"}, "spans": spans}]
        }]
    }))
    .unwrap();
    let total = batches * spans_per_batch;
    let t0 = Instant::now();
    let mut decoded = 0usize;
    for _ in 0..batches {
        let evs = decode_otlp_traces_json(&body).unwrap();
        decoded += evs.len();
    }
    black_box(decoded);
    let secs = t0.elapsed().as_secs_f64();
    println!(
        "otlp_json_decode   spans={total:>7}  elapsed={:.3}s  throughput={:.0} spans/s",
        secs,
        (total as f64) / secs
    );
    secs
}

fn bench_normalizer_and_encode(n_logs: usize, n_metrics: usize, n_spans: usize) -> f64 {
    let sanitizer = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"bench-key"));
    let stats = Arc::new(TelemetryStats::default());
    let mut norm = Normalizer::new(
        NormalizerConfig {
            agent_id: 1,
            default_project: Some("bench".to_owned()),
            host_name: "bench-host".to_owned(),
            ..NormalizerConfig::default()
        },
        sanitizer,
        stats,
        None,
        false,
    );

    let t0 = Instant::now();
    let base_ts = 1_796_990_400_000_000_000_i64;
    for i in 0..n_logs {
        norm.ingest(TelemetryEvent::Log(RawLog {
            ts_ns: base_ts + (i as i64) * 1000,
            observed_ts_ns: base_ts + (i as i64) * 1000,
            severity: if i % 20 == 0 { 17 } else { 9 },
            body: format!("handled order id={i} status=200 latency_ms=14"),
            attrs: BTreeMap::from([
                ("route".to_owned(), "/orders".to_owned()),
                ("region".to_owned(), "us-east".to_owned()),
            ]),
            sender: RawSenderContext {
                service: "checkout".to_owned(),
                ..RawSenderContext::default()
            },
            ..RawLog::default()
        }));
    }
    for i in 0..n_metrics {
        norm.ingest(TelemetryEvent::Metric(RawMetric {
            ts_ns: base_ts + (i as i64) * 1000,
            start_ts_ns: base_ts,
            name: "http_requests_total".to_owned(),
            kind: MetricKindTag::Counter,
            unit: "1".to_owned(),
            is_delta: false,
            monotonic: true,
            value: ((i / 64) + 1) as f64,
            labels: BTreeMap::from([
                ("code".to_owned(), format!("{}", 200 + (i % 4))),
                ("pod".to_owned(), format!("pod-{}", i % 16)),
            ]),
            sender: RawSenderContext {
                service: "checkout".to_owned(),
                ..RawSenderContext::default()
            },
        }));
    }
    for i in 0..n_spans {
        norm.ingest(TelemetryEvent::Span(RawSpan {
            ts_ns: base_ts + (i as i64) * 1000,
            duration_ns: 25_000_000,
            trace_id: [0x11; 16],
            span_id: (i as u64) + 1,
            name: "POST /orders".to_owned(),
            kind: 2,
            status: 1,
            attrs: BTreeMap::from([(
                "db.statement".to_owned(),
                "SELECT * FROM orders WHERE customer_id = 12345".to_owned(),
            )]),
            sender: RawSenderContext {
                service: "checkout".to_owned(),
                ..RawSenderContext::default()
            },
            ..RawSpan::default()
        }));
    }
    let batches = norm.cut_batches(base_ts + 5_000_000_000);
    let mut encoded_bytes = 0usize;
    for b in &batches {
        let posts = b
            .encode_posts(1, 1, 1, base_ts + 5_000_000_000, 8 * 1024 * 1024)
            .unwrap();
        for p in posts {
            encoded_bytes += p.len();
        }
    }
    black_box(encoded_bytes);
    let secs = t0.elapsed().as_secs_f64();
    let total = n_logs + n_metrics + n_spans;
    println!(
        "norm_scrub_encode  items={total:>7}  elapsed={:.3}s  throughput={:.0} rec/s  wire={} KiB",
        secs,
        (total as f64) / secs,
        encoded_bytes / 1024
    );
    secs
}

fn bench_sql_and_duckdb(queries: usize) -> f64 {
    let store = LocalStore::open_in_memory().unwrap();
    let sanitizer = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"bench-key"));
    let stats = Arc::new(TelemetryStats::default());
    let mut norm = Normalizer::new(
        NormalizerConfig {
            agent_id: 1,
            default_project: Some("local".to_owned()),
            host_name: "bench-host".to_owned(),
            ..NormalizerConfig::default()
        },
        sanitizer,
        stats,
        None,
        false,
    );
    let base_ts = 1_796_990_400_000_000_000_i64;
    for i in 0..2_000_i64 {
        norm.ingest(TelemetryEvent::Log(RawLog {
            ts_ns: base_ts + i * 1_000_000,
            observed_ts_ns: base_ts + i * 1_000_000,
            severity: if i % 10 == 0 { 17 } else { 9 },
            body: format!("request {i} checkout timeout"),
            sender: RawSenderContext {
                service: if i % 2 == 0 { "checkout" } else { "api" }.to_owned(),
                ..RawSenderContext::default()
            },
            ..RawLog::default()
        }));
    }
    let t_ing = Instant::now();
    for b in norm.cut_batches(base_ts + 5_000_000_000) {
        store.ingest_batch(&b, "bench-host").unwrap();
    }
    let ing_secs = t_ing.elapsed().as_secs_f64();
    println!(
        "duckdb_ingest_2k   rows =    2000  elapsed={:.3}s  throughput={:.0} rows/s",
        ing_secs,
        2_000.0 / ing_secs
    );

    let sql = "SELECT service, count(*) AS errors FROM logs \
               WHERE severity >= 'error' AND search(body, 'timeout') \
               GROUP BY service ORDER BY errors DESC";
    let t0 = Instant::now();
    let mut total_rows = 0usize;
    for _ in 0..queries {
        let parsed = parse(sql).unwrap();
        let checked = check(parsed).unwrap();
        let planned = plan(
            checked,
            PlanOptions {
                now_ns: base_ts + 10_000_000_000,
                window: Some(TimeWindow {
                    from_ns: base_ts - 1_000_000_000,
                    to_ns: base_ts + 10_000_000_000,
                }),
                enforce_raw_retention: false,
            },
        )
        .unwrap();
        let res = store.execute_plan(&planned).unwrap();
        total_rows += res.rows.len();
    }
    black_box(total_rows);
    let secs = t0.elapsed().as_secs_f64();
    println!(
        "sql_duckdb_query   iters={queries:>7}  elapsed={:.3}s  throughput={:.0} q/s",
        secs,
        (queries as f64) / secs
    );
    secs
}

fn main() {
    let mut total = 0.0;
    total += bench_statsd(1_000_000);
    total += bench_prometheus(300_000);
    total += bench_otlp_json(400, 100);
    total += bench_normalizer_and_encode(80_000, 80_000, 20_000);
    total += bench_sql_and_duckdb(400);
    println!("TOTAL elapsed={total:.3}s");
}
