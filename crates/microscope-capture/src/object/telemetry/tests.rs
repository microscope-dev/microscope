use super::*;
use crate::object::ObjectReader;

fn sample_logs_chunk() -> LogsChunk {
    LogsChunk {
        meta: TelemetryMeta {
            agent: 7,
            number: 1,
            start_ns: 1_000,
            end_ns: 2_000,
            policy: 3,
            rules: "default".into(),
            sanitizer_counts: vec![SanitizerCountRow {
                rule: "tokens".into(),
                field: 10,
                fired: 2,
            }],
        },
        records: vec![LogRecord {
            ts_ns: 1_500,
            observed_ts_ns: 1_510,
            trace_id: [0xAB; 16],
            span_id: 42,
            pid: 100,
            tid: 101,
            severity: 17,
            severity_text: "ERROR".into(),
            event: "oom_kill".into(),
            body: "connection refused".into(),
            service: "checkout".into(),
            env: "prod".into(),
            version: "v2".into(),
            process: "checkout".into(),
            container: "checkout".into(),
            namespace: "shop".into(),
            scope: "app".into(),
            resource: BTreeMap::from([("k8s.pod.name".into(), "checkout-0".into())]),
            attrs: BTreeMap::from([("user.id".into(), "8812".into())]),
        }],
    }
}

fn sample_traces_chunk() -> TracesChunk {
    TracesChunk {
        meta: TelemetryMeta {
            agent: 7,
            number: 1,
            start_ns: 1_000,
            end_ns: 2_000,
            policy: 3,
            rules: "default".into(),
            sanitizer_counts: Vec::new(),
        },
        spans: vec![SpanRecord {
            ts_ns: 1_200,
            duration_ns: 50_000_000,
            trace_id: [0xAB; 16],
            span_id: 42,
            parent_span_id: 1,
            pid: 100,
            tid: 101,
            name: "POST /orders".into(),
            kind: 2,
            status: 1,
            status_message: String::new(),
            service: "checkout".into(),
            env: "prod".into(),
            version: "v2".into(),
            process: "checkout".into(),
            container: "checkout".into(),
            namespace: "shop".into(),
            scope: "http".into(),
            resource: BTreeMap::from([("k8s.pod.name".into(), "checkout-0".into())]),
            attrs: BTreeMap::from([("http.status_code".into(), "200".into())]),
            events: vec![SpanEventRecord {
                ts_ns: 1_250,
                name: "db.query".into(),
                attrs: BTreeMap::from([("rows".into(), "5".into())]),
            }],
            links: vec![SpanLinkRecord {
                trace_id: [0xCD; 16],
                span_id: 99,
                attrs: BTreeMap::from([("link.kind".into(), "retry".into())]),
            }],
        }],
    }
}

fn sample_metrics_chunk(s_hash: u64) -> MetricsChunk {
    MetricsChunk {
        meta: TelemetryMeta {
            agent: 7,
            number: 1,
            start_ns: 1_000,
            end_ns: 2_000,
            policy: 3,
            rules: "default".into(),
            sanitizer_counts: Vec::new(),
        },
        series: vec![MetricSeriesRecord {
            series: s_hash,
            metric: "http_requests_total".into(),
            service: "api".into(),
            env: "prod".into(),
            version: "v1".into(),
            process: "api".into(),
            container: "api".into(),
            namespace: "shop".into(),
            kind: "counter".into(),
            unit: "1".into(),
            temporality: 2,
            monotonic: true,
            bounds: Vec::new(),
            resource: BTreeMap::new(),
            attrs: BTreeMap::from([("code".into(), "200".into())]),
        }],
        points: vec![MetricPointRecord {
            series: s_hash,
            metric: "http_requests_total".into(),
            ts_ms: 1_796_990_000_000,
            value: 120.0,
            increase: 15.0,
        }],
        histograms: vec![MetricHistogramRecord {
            series: s_hash,
            metric: "http.server.request.duration".into(),
            ts_ms: 1_796_990_000_000,
            count_increase: 10,
            sum_increase: 2.5,
            scale: i8::MIN,
            bounds: vec![0.1, 0.5, 1.0],
            counts_increase: vec![5, 3, 2, 0],
            zero_count_increase: 0,
            positive_offset: 0,
            negative_offset: 0,
            negative_counts_increase: Vec::new(),
        }],
    }
}

#[test]
fn logs_traces_metrics_round_trip_in_multipart_post() {
    let mut logs = sample_logs_chunk();
    let trunc = logs.enforce_limits();
    assert_eq!(trunc.total(), 0);

    let traces = sample_traces_chunk();

    let s_hash = compute_series_hash(
        "http_requests_total",
        "api",
        "prod",
        "v1",
        7,
        101,
        "counter",
        &[],
        &BTreeMap::new(),
        &BTreeMap::from([("code".into(), "200".into())]),
    );
    assert!(s_hash > 0);

    let metrics = sample_metrics_chunk(s_hash);

    let log_secs = encode_logs_sections(&logs, 1, DEFAULT_ZSTD_LEVEL).unwrap();
    let trace_secs = encode_traces_sections(&traces, 1, DEFAULT_ZSTD_LEVEL).unwrap();
    let metric_secs = encode_metrics_sections(&metrics, 1, DEFAULT_ZSTD_LEVEL).unwrap();

    let post = encode_multipart_post(
        1,
        2,
        7,
        2_000,
        &[
            MultipartPart {
                signal: Signal::Logs,
                starts_at: 1_000,
                ends_at: 2_000,
                sections: log_secs,
            },
            MultipartPart {
                signal: Signal::Traces,
                starts_at: 1_000,
                ends_at: 2_000,
                sections: trace_secs,
            },
            MultipartPart {
                signal: Signal::Metrics,
                starts_at: 1_000,
                ends_at: 2_000,
                sections: metric_secs,
            },
        ],
    )
    .unwrap();

    let reader = ObjectReader::open(&post).unwrap();
    assert_eq!(reader.parts().len(), 3);
    assert_eq!(reader.parts()[0].signal, Signal::Logs);
    assert_eq!(reader.parts()[1].signal, Signal::Traces);
    assert_eq!(reader.parts()[2].signal, Signal::Metrics);

    let dec_logs = decode_logs_sections(&reader.part_sections(0, None).unwrap()).unwrap();
    let dec_traces = decode_traces_sections(&reader.part_sections(1, None).unwrap()).unwrap();
    let dec_metrics = decode_metrics_sections(&reader.part_sections(2, None).unwrap()).unwrap();
    assert_eq!(dec_logs, logs);
    assert_eq!(dec_traces, traces);
    assert_eq!(dec_metrics, metrics);
}

#[test]
fn hard_limits_truncate_body_and_attrs() {
    let mut attrs = BTreeMap::new();
    for i in 0..150 {
        attrs.insert(format!("k{i:03}"), "x".repeat(MAX_ATTR_VALUE_BYTES + 10));
    }
    let mut chunk = LogsChunk {
        meta: TelemetryMeta::default(),
        records: vec![LogRecord {
            body: "a".repeat(MAX_LOG_BODY_BYTES + 100),
            attrs,
            ..LogRecord::default()
        }],
    };
    let trunc = chunk.enforce_limits();
    assert_eq!(trunc.log_bodies, 1);
    assert_eq!(trunc.attr_entries, 22);
    assert_eq!(trunc.attr_values, 128);
    assert_eq!(chunk.records[0].body.len(), MAX_LOG_BODY_BYTES);
    assert_eq!(chunk.records[0].attrs.len(), MAX_ATTRS_PER_RECORD);
    assert!(
        chunk.records[0]
            .attrs
            .values()
            .all(|v| v.len() == MAX_ATTR_VALUE_BYTES)
    );
}
