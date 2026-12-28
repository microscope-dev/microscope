use super::*;
use microscope_data::object::MetricSeriesRecord;
use microscope_data::object::{
    LogRecord, LogsChunk, MetricHistogramRecord, MetricPointRecord, MetricsChunk, SpanEventRecord,
    SpanRecord, TelemetryMeta, TracesChunk,
};
use microscope_sql::{
    AttrScope, AttributeRow, CATALOG_QUERIES, Interval, LogRow, MetricRow, PlanOptions, SeriesRow,
    SignalKind, SpanEvent, SpanRow, check, parse, plan, quantile::EXPLICIT_HISTOGRAM_SCALE,
};

const NOW_NS: i64 = 1_796_990_400_000_000_000;
const DEFAULT_HOST: &str = "h1";

fn hex_trace(hex: &str) -> [u8; 16] {
    let mut out = [0_u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    out
}

fn resource_for(host: &str, pod: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        ("host.name".to_owned(), host.to_owned()),
        ("k8s.pod.name".to_owned(), pod.to_owned()),
    ])
}

#[expect(
    clippy::too_many_lines,
    reason = "builds a representative multi-signal batch fixture for differential SQL tests"
)]
fn sample_batch() -> NormalizedBatch {
    let trace_a = hex_trace("4bf92f3577b34da6a3ce929d0e0e4736");
    let res_checkout = resource_for("h1", "checkout-0");
    let make_log = |service: &str,
                    version: &str,
                    ts_ns: i64,
                    observed_ts_ns: i64,
                    severity: u8,
                    body: &str,
                    event: &str,
                    trace_id: [u8; 16],
                    span_id: u64,
                    pid: u32,
                    tid: u32,
                    attrs: BTreeMap<String, String>,
                    resource: BTreeMap<String, String>| LogRecord {
        ts_ns,
        observed_ts_ns,
        trace_id,
        span_id,
        pid,
        tid,
        severity,
        severity_text: String::new(),
        event: event.to_owned(),
        body: body.to_owned(),
        service: service.to_owned(),
        env: "prod".to_owned(),
        version: version.to_owned(),
        process: service.to_owned(),
        container: service.to_owned(),
        namespace: "shop".to_owned(),
        scope: String::new(),
        resource,
        attrs,
    };

    let logs = vec![
        make_log(
            "checkout",
            "v2",
            NOW_NS - 5 * Interval::MINUTE,
            NOW_NS - 5 * Interval::MINUTE + 1_000,
            17,
            "Upstream connection refused while charging card",
            "",
            trace_a,
            0x1111,
            100,
            101,
            BTreeMap::from([("user.id".to_owned(), "8812".to_owned())]),
            res_checkout.clone(),
        ),
        make_log(
            "checkout",
            "v1",
            NOW_NS - 2 * Interval::HOUR,
            NOW_NS - 2 * Interval::HOUR,
            18,
            "timeout waiting on inventory",
            "",
            [0; 16],
            0,
            100,
            102,
            BTreeMap::new(),
            res_checkout.clone(),
        ),
        make_log(
            "payments",
            "v1",
            NOW_NS - 10 * Interval::MINUTE,
            NOW_NS - 10 * Interval::MINUTE,
            13,
            "retryable warning",
            "",
            trace_a,
            0x2222,
            200,
            201,
            BTreeMap::from([("user.id".to_owned(), "8812".to_owned())]),
            resource_for("h2", "payments-0"),
        ),
        make_log(
            "checkout",
            "v2",
            NOW_NS - 30 * Interval::MINUTE,
            NOW_NS - 30 * Interval::MINUTE,
            21,
            "Killed process checkout",
            "oom_kill",
            [0; 16],
            0,
            100,
            100,
            BTreeMap::new(),
            res_checkout.clone(),
        ),
        make_log(
            "checkout",
            "v2",
            NOW_NS - 29 * Interval::MINUTE,
            NOW_NS - 29 * Interval::MINUTE,
            17,
            "Container restarted",
            "container_restart",
            [0; 16],
            0,
            0,
            0,
            BTreeMap::from([("reason".to_owned(), "OOMKilled".to_owned())]),
            res_checkout.clone(),
        ),
    ];

    let mut spans: Vec<SpanRecord> = (0..105_i64)
        .map(|i| {
            let dur_ms = if i == 104 { 800 } else { 10 + (i % 100) };
            SpanRecord {
                ts_ns: NOW_NS - (i + 1) * Interval::SECOND,
                duration_ns: u64::try_from(dur_ms * Interval::MILLISECOND).unwrap(),
                trace_id: trace_a,
                span_id: u64::try_from(i + 1).unwrap(),
                parent_span_id: 0,
                pid: 100,
                tid: 101,
                name: "POST /orders".to_owned(),
                kind: SpanKind::Server as u8,
                status: if i < 21 {
                    SpanStatus::Error as u8
                } else {
                    SpanStatus::Ok as u8
                },
                status_message: String::new(),
                service: "checkout".to_owned(),
                env: "prod".to_owned(),
                version: if i % 2 == 0 { "v2" } else { "v1" }.to_owned(),
                process: "checkout".to_owned(),
                container: "checkout".to_owned(),
                namespace: "shop".to_owned(),
                scope: String::new(),
                resource: res_checkout.clone(),
                attrs: BTreeMap::new(),
                events: Vec::new(),
                links: Vec::new(),
            }
        })
        .collect();
    spans.push(SpanRecord {
        ts_ns: NOW_NS - 10 * Interval::SECOND,
        duration_ns: u64::try_from(250 * Interval::MILLISECOND).unwrap(),
        trace_id: trace_a,
        span_id: 9001,
        parent_span_id: 1,
        pid: 100,
        tid: 101,
        name: "SELECT orders".to_owned(),
        kind: SpanKind::Client as u8,
        status: SpanStatus::Ok as u8,
        status_message: String::new(),
        service: "checkout".to_owned(),
        env: "prod".to_owned(),
        version: "v2".to_owned(),
        process: "checkout".to_owned(),
        container: "checkout".to_owned(),
        namespace: "shop".to_owned(),
        scope: String::new(),
        resource: res_checkout,
        attrs: BTreeMap::from([("server.address".to_owned(), "postgres.shop.svc".to_owned())]),
        events: vec![
            SpanEventRecord {
                ts_ns: NOW_NS - 9 * Interval::SECOND,
                name: "exception".to_owned(),
                attrs: BTreeMap::from([
                    ("exception.type".to_owned(), "TimeoutError".to_owned()),
                    (
                        "exception.stacktrace".to_owned(),
                        "File \"db.py\", line 3\n\tit's {late}, \\ 雪".to_owned(),
                    ),
                ]),
            },
            SpanEventRecord {
                ts_ns: NOW_NS - 8 * Interval::SECOND,
                name: "retry".to_owned(),
                attrs: BTreeMap::new(),
            },
        ],
        links: Vec::new(),
    });

    let make_series = |id: u64,
                       metric: &str,
                       service: &str,
                       version: &str,
                       ns: &str,
                       host: &str,
                       pod: &str,
                       kind: &str,
                       unit: &str,
                       bounds: Vec<f64>,
                       attrs: BTreeMap<String, String>| MetricSeriesRecord {
        series: id,
        metric: metric.to_owned(),
        service: service.to_owned(),
        env: "prod".to_owned(),
        version: version.to_owned(),
        process: service.to_owned(),
        container: service.to_owned(),
        namespace: ns.to_owned(),
        kind: kind.to_owned(),
        unit: unit.to_owned(),
        temporality: 2,
        monotonic: kind == "counter",
        bounds,
        resource: resource_for(host, pod),
        attrs,
    };
    let series = vec![
        make_series(
            1,
            "http_requests_total",
            "api",
            "v1",
            "shop",
            "h1",
            "api-0",
            "counter",
            "1",
            Vec::new(),
            BTreeMap::from([("code".to_owned(), "200".to_owned())]),
        ),
        make_series(
            2,
            "container.memory.usage",
            "checkout",
            "v2",
            "shop",
            "h1",
            "checkout-0",
            "gauge",
            "By",
            Vec::new(),
            BTreeMap::new(),
        ),
        make_series(
            3,
            "container.memory.limit",
            "checkout",
            "v2",
            "shop",
            "h1",
            "checkout-0",
            "gauge",
            "By",
            Vec::new(),
            BTreeMap::new(),
        ),
        make_series(
            4,
            "container.cpu.throttled_time",
            "checkout",
            "v2",
            "shop",
            "h1",
            "checkout-0",
            "counter",
            "s",
            Vec::new(),
            BTreeMap::new(),
        ),
        make_series(
            5,
            "pg_stat_activity_count",
            "postgres",
            "18",
            "data",
            "db1",
            "pg-0",
            "gauge",
            "1",
            Vec::new(),
            BTreeMap::new(),
        ),
        make_series(
            6,
            "http.server.request.duration",
            "api",
            "v1",
            "shop",
            "h1",
            "api-0",
            "histogram",
            "s",
            vec![0.1, 0.5, 1.0],
            BTreeMap::new(),
        ),
    ];
    let ms = |ns: i64| ns / 1_000_000;
    let points = vec![
        MetricPointRecord {
            series: 1,
            metric: "http_requests_total".to_owned(),
            ts_ms: ms(NOW_NS - 30 * Interval::SECOND),
            value: 120.0,
            increase: 120.0,
        },
        MetricPointRecord {
            series: 2,
            metric: "container.memory.usage".to_owned(),
            ts_ms: ms(NOW_NS - 2 * Interval::MINUTE),
            value: 768.0,
            increase: 0.0,
        },
        MetricPointRecord {
            series: 3,
            metric: "container.memory.limit".to_owned(),
            ts_ms: ms(NOW_NS - 2 * Interval::MINUTE),
            value: 1024.0,
            increase: 0.0,
        },
        MetricPointRecord {
            series: 4,
            metric: "container.cpu.throttled_time".to_owned(),
            ts_ms: ms(NOW_NS - 5 * Interval::MINUTE),
            value: 360.0,
            increase: 360.0,
        },
        MetricPointRecord {
            series: 5,
            metric: "pg_stat_activity_count".to_owned(),
            ts_ms: ms(NOW_NS - 20 * Interval::SECOND),
            value: 12.0,
            increase: 0.0,
        },
        MetricPointRecord {
            series: 5,
            metric: "pg_stat_activity_count".to_owned(),
            ts_ms: ms(NOW_NS - 5 * Interval::SECOND),
            value: 42.0,
            increase: 0.0,
        },
    ];
    let histograms = vec![MetricHistogramRecord {
        series: 6,
        metric: "http.server.request.duration".to_owned(),
        ts_ms: ms(NOW_NS - 30 * Interval::MINUTE),
        count_increase: 100,
        sum_increase: 25.0,
        scale: EXPLICIT_HISTOGRAM_SCALE,
        bounds: vec![0.1, 0.5, 1.0],
        counts_increase: vec![50, 40, 10, 0],
        zero_count_increase: 0,
        positive_offset: 0,
        negative_offset: 0,
        negative_counts_increase: Vec::new(),
    }];

    NormalizedBatch {
        project: Some("prod".to_owned()),
        logs: Some(LogsChunk {
            meta: TelemetryMeta::default(),
            records: logs,
        }),
        traces: Some(TracesChunk {
            meta: TelemetryMeta::default(),
            spans,
        }),
        metrics: Some(MetricsChunk {
            meta: TelemetryMeta {
                start_ns: NOW_NS - Interval::DAY,
                end_ns: NOW_NS,
                ..TelemetryMeta::default()
            },
            series,
            points,
            histograms,
        }),
        restart_gap: None,
    }
}

/// Mirrors `LocalStore::ingest_batch` into an in-memory `Dataset` for differential checks.
#[expect(
    clippy::too_many_lines,
    reason = "mirrors LocalStore::ingest_batch into in-memory Dataset for differential SQL testing"
)]
fn dataset_from_batch(batch: &NormalizedBatch) -> Dataset {
    type AttrAcc = BTreeMap<(String, String, SignalKind, AttrScope, String), (u64, Vec<String>)>;
    let project = batch.project.as_deref().unwrap_or("");
    let mut ds = Dataset::default();
    let mut attrs: AttrAcc = BTreeMap::new();
    let mut record_map =
        |service: &str, signal: SignalKind, scope: AttrScope, map: &BTreeMap<String, String>| {
            for (k, v) in map {
                let entry = attrs
                    .entry((
                        project.to_owned(),
                        service.to_owned(),
                        signal,
                        scope,
                        k.clone(),
                    ))
                    .or_insert_with(|| (0, Vec::new()));
                entry.0 = entry.0.saturating_add(1);
                if entry.1.len() < 5 && !v.is_empty() && !entry.1.contains(v) {
                    entry.1.push(v.clone());
                }
            }
        };
    let identity = |service: &str,
                    env: &str,
                    version: &str,
                    process: &str,
                    container: &str,
                    namespace: &str,
                    resource: &BTreeMap<String, String>| Identity {
        project: project.to_owned(),
        service: service.to_owned(),
        env: env.to_owned(),
        version: version.to_owned(),
        host: resource
            .get("host.name")
            .map_or(DEFAULT_HOST, String::as_str)
            .to_owned(),
        process: process.to_owned(),
        container: container.to_owned(),
        namespace: namespace.to_owned(),
        pod: resource
            .get("k8s.pod.name")
            .map_or("", String::as_str)
            .to_owned(),
    };

    if let Some(logs) = &batch.logs {
        for r in &logs.records {
            record_map(&r.service, SignalKind::Logs, AttrScope::Attrs, &r.attrs);
            record_map(
                &r.service,
                SignalKind::Logs,
                AttrScope::Resource,
                &r.resource,
            );
            ds.logs.push(LogRow {
                id: identity(
                    &r.service,
                    &r.env,
                    &r.version,
                    &r.process,
                    &r.container,
                    &r.namespace,
                    &r.resource,
                ),
                ts_ns: r.ts_ns,
                observed_ts_ns: r.observed_ts_ns,
                severity: r.severity,
                body: r.body.clone(),
                event: r.event.clone(),
                trace_id: r.trace_id,
                span_id: r.span_id,
                pid: i64::from(r.pid),
                tid: i64::from(r.tid),
                attrs: r.attrs.clone(),
                resource: r.resource.clone(),
            });
        }
    }
    if let Some(traces) = &batch.traces {
        for r in &traces.spans {
            record_map(&r.service, SignalKind::Spans, AttrScope::Attrs, &r.attrs);
            record_map(
                &r.service,
                SignalKind::Spans,
                AttrScope::Resource,
                &r.resource,
            );
            ds.spans.push(SpanRow {
                id: identity(
                    &r.service,
                    &r.env,
                    &r.version,
                    &r.process,
                    &r.container,
                    &r.namespace,
                    &r.resource,
                ),
                ts_ns: r.ts_ns,
                duration_ns: i64::try_from(r.duration_ns).unwrap_or(i64::MAX),
                name: r.name.clone(),
                kind: r.kind,
                status: r.status,
                status_message: r.status_message.clone(),
                trace_id: r.trace_id,
                span_id: r.span_id,
                parent_id: r.parent_span_id,
                pid: i64::from(r.pid),
                tid: i64::from(r.tid),
                attrs: r.attrs.clone(),
                events: r
                    .events
                    .iter()
                    .map(|e| SpanEvent {
                        ts_ns: e.ts_ns,
                        name: e.name.clone(),
                        attrs: e.attrs.clone(),
                    })
                    .collect(),
                resource: r.resource.clone(),
            });
        }
    }
    if let Some(metrics) = &batch.metrics {
        let by_id: BTreeMap<u64, &MetricSeriesRecord> =
            metrics.series.iter().map(|s| (s.series, s)).collect();
        let mut series_ts: BTreeMap<u64, (i64, i64)> = BTreeMap::new();
        for p in &metrics.points {
            let ts_ns = p.ts_ms.saturating_mul(1_000_000);
            series_ts
                .entry(p.series)
                .and_modify(|(lo, hi)| {
                    *lo = (*lo).min(ts_ns);
                    *hi = (*hi).max(ts_ns);
                })
                .or_insert((ts_ns, ts_ns));
            let s = by_id[&p.series];
            ds.metrics.push(MetricRow {
                id: identity(
                    &s.service,
                    &s.env,
                    &s.version,
                    &s.process,
                    &s.container,
                    &s.namespace,
                    &s.resource,
                ),
                ts_ns,
                name: p.metric.clone(),
                kind: s.kind.clone(),
                unit: s.unit.clone(),
                value: p.value,
                increase: p.increase,
                labels: s.attrs.clone(),
            });
        }
        for h in &metrics.histograms {
            let ts_ns = h.ts_ms.saturating_mul(1_000_000);
            series_ts
                .entry(h.series)
                .and_modify(|(lo, hi)| {
                    *lo = (*lo).min(ts_ns);
                    *hi = (*hi).max(ts_ns);
                })
                .or_insert((ts_ns, ts_ns));
            let s = by_id[&h.series];
            ds.histograms.push(HistogramRow {
                id: identity(
                    &s.service,
                    &s.env,
                    &s.version,
                    &s.process,
                    &s.container,
                    &s.namespace,
                    &s.resource,
                ),
                ts_ns,
                name: h.metric.clone(),
                unit: s.unit.clone(),
                count: i64::try_from(h.count_increase).unwrap(),
                sum: h.sum_increase,
                scale: h.scale,
                bounds: h.bounds.clone(),
                counts_increase: h.counts_increase.clone(),
                zero_count_increase: h.zero_count_increase,
                positive_offset: h.positive_offset,
                negative_offset: h.negative_offset,
                negative_counts_increase: h.negative_counts_increase.clone(),
                labels: s.attrs.clone(),
            });
        }
        for s in &metrics.series {
            record_map(&s.service, SignalKind::Metrics, AttrScope::Attrs, &s.attrs);
            record_map(
                &s.service,
                SignalKind::Metrics,
                AttrScope::Resource,
                &s.resource,
            );
            let (first_seen_ns, last_seen_ns) = series_ts
                .get(&s.series)
                .copied()
                .unwrap_or((metrics.meta.start_ns, metrics.meta.end_ns));
            ds.series.push(SeriesRow {
                id: identity(
                    &s.service,
                    &s.env,
                    &s.version,
                    &s.process,
                    &s.container,
                    &s.namespace,
                    &s.resource,
                ),
                name: s.metric.clone(),
                kind: s.kind.clone(),
                unit: s.unit.clone(),
                labels: s.attrs.clone(),
                first_seen_ns,
                last_seen_ns,
            });
        }
    }
    for ((project, service, signal, scope, key), (count, examples)) in attrs {
        ds.attributes.push(AttributeRow {
            project,
            service,
            signal,
            scope,
            key,
            count: i64::try_from(count).unwrap(),
            examples,
        });
    }
    ds
}

fn seeded_store() -> (LocalStore, Dataset) {
    let batch = sample_batch();
    let store = LocalStore::open_in_memory().unwrap();
    store.ingest_batch(&batch, DEFAULT_HOST).unwrap();
    (store, dataset_from_batch(&batch))
}

fn rows_match(a: &[Vec<Value>], b: &[Vec<Value>]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut sa: Vec<Vec<_>> = a.to_vec();
    let mut sb: Vec<Vec<_>> = b.to_vec();
    // Compare row-by-row if order is identical, allowing float epsilon.
    for (ra, rb) in sa.iter_mut().zip(sb.iter_mut()) {
        if ra.len() != rb.len() {
            return false;
        }
        for (va, vb) in ra.iter().zip(rb.iter()) {
            match (va, vb) {
                (Value::Float(x), Value::Float(y)) => {
                    if (x - y).abs() > 1e-6 * (1.0 + x.abs().max(y.abs())) {
                        return false;
                    }
                }
                _ if va != vb => return false,
                _ => {}
            }
        }
    }
    true
}

#[test]
fn duckdb_matches_reference_interpreter_on_all_twenty_catalog_queries() {
    let (store, ds) = seeded_store();

    for cq in CATALOG_QUERIES {
        let ast = parse(cq.sql).unwrap();
        let checked = check(ast.clone()).unwrap();
        let planned = plan(
            checked,
            PlanOptions {
                now_ns: NOW_NS,
                window: None,
                enforce_raw_retention: false,
            },
        )
        .unwrap();

        let expected = eval_query(
            &ast,
            &ds,
            EvalContext {
                now_ns: NOW_NS,
                window: None,
            },
        )
        .unwrap();
        let actual = store
            .execute_plan(&planned)
            .unwrap_or_else(|e| panic!("Q{} DuckDB execution failed: {e}", cq.id));

        // For unordered queries (Q12 has no ORDER BY), sort both sets before comparing.
        let mut exp_rows = expected.rows.clone();
        let mut act_rows = actual.rows.clone();
        if ast.order_by.is_empty() {
            exp_rows.sort_by_key(|r| r.iter().map(Value::canonical_key).collect::<Vec<_>>());
            act_rows.sort_by_key(|r| r.iter().map(Value::canonical_key).collect::<Vec<_>>());
        }

        assert!(
            rows_match(&exp_rows, &act_rows),
            "Q{} ({}) mismatch!\nexpected: {exp_rows:?}\nactual:   {act_rows:?}",
            cq.id,
            cq.title
        );
    }
}

fn run_differential_batch(seed: u64, count: usize) {
    let (store, ds) = seeded_store();

    for gq in microscope_sql::querygen::generate_queries(seed, count) {
        let ast = parse(&gq.sql)
            .unwrap_or_else(|e| panic!("gen #{} parse failed: {e}\nSQL: {}", gq.index, gq.sql));
        let printed = microscope_sql::format_query(&ast);
        let reparsed = parse(&printed).unwrap_or_else(|e| {
            panic!(
                "gen #{} round-trip failed: {e}\nprinted: {printed}",
                gq.index
            )
        });
        assert_eq!(
            microscope_sql::format_query(&reparsed),
            printed,
            "gen #{} round-trip canonical print mismatch",
            gq.index
        );

        let checked = check(ast.clone())
            .unwrap_or_else(|e| panic!("gen #{} check failed: {e}\nSQL: {}", gq.index, gq.sql));
        let planned = plan(
            checked,
            PlanOptions {
                now_ns: NOW_NS,
                window: None,
                enforce_raw_retention: false,
            },
        )
        .unwrap_or_else(|e| panic!("gen #{} plan failed: {e}\nSQL: {}", gq.index, gq.sql));

        let expected = eval_query(
            &ast,
            &ds,
            EvalContext {
                now_ns: NOW_NS,
                window: None,
            },
        )
        .unwrap_or_else(|e| panic!("gen #{} interp failed: {e}\nSQL: {}", gq.index, gq.sql));
        let actual = store
            .execute_plan(&planned)
            .unwrap_or_else(|e| panic!("gen #{} DuckDB failed: {e}\nSQL: {}", gq.index, gq.sql));

        assert!(
            rows_match(&expected.rows, &actual.rows),
            "gen #{} DuckDB vs interpreter mismatch!\nSQL: {}\nexpected: {:?}\nactual:   {:?}",
            gq.index,
            gq.sql,
            expected.rows,
            actual.rows
        );
    }
}

#[test]
fn duckdb_matches_interpreter_on_generated_queries() {
    run_differential_batch(0x2026_1211, 200);
}

#[test]
fn nested_columns_come_back_whole() {
    let (store, ds) = seeded_store();
    let run = |sql: &str| {
        let plan = plan(
            check(parse(sql).unwrap()).unwrap(),
            PlanOptions {
                now_ns: NOW_NS,
                window: None,
                enforce_raw_retention: false,
            },
        )
        .unwrap();
        store.execute_plan(&plan).unwrap().rows
    };
    let span = ds.spans.iter().find(|s| s.span_id == 9001).unwrap();
    assert_eq!(span.events.len(), 2);
    assert_eq!(
        run("SELECT attrs, events, resource FROM spans WHERE span_id = '0000000000002329'"),
        [[
            Value::Map(span.attrs.clone()),
            Value::Events(span.events.clone()),
            Value::Map(span.resource.clone()),
        ]]
    );
    assert_eq!(
        run("SELECT events FROM spans WHERE span_id = '0000000000000001'"),
        [[Value::Events(Vec::new())]]
    );
}

#[test]
fn duckdb_matches_interpreter_on_nested_duration_aggregates_and_nullable_search() {
    let (store, ds) = seeded_store();
    for sql in [
        "SELECT avg(abs(duration)), quantile(0.9, abs(duration)), \
         sum(CASE WHEN status = 'error' THEN duration ELSE CAST(0 AS DURATION) END) FROM spans",
        "SELECT count(*) FROM logs WHERE NOT search(attrs['missing_key'], '')",
        "SELECT count(*) FROM logs WHERE NOT search(attrs['missing_key'], 'needle')",
        "SELECT count(*) FROM logs WHERE search(attrs['user.id'], '')",
        "SELECT count(*) FROM logs WHERE NOT search(attrs['user.id'], '')",
    ] {
        let ast = parse(sql).unwrap();
        let planned = plan(
            check(ast.clone()).unwrap(),
            PlanOptions {
                now_ns: NOW_NS,
                window: None,
                enforce_raw_retention: false,
            },
        )
        .unwrap();
        let expected = eval_query(
            &ast,
            &ds,
            EvalContext {
                now_ns: NOW_NS,
                window: None,
            },
        )
        .unwrap();
        let actual = store.execute_plan(&planned).unwrap();
        assert!(
            rows_match(&expected.rows, &actual.rows),
            "DuckDB vs interpreter mismatch!\nSQL: {sql}\nexpected: {:?}\nactual:   {:?}",
            expected.rows,
            actual.rows
        );
    }
}

#[test]
fn appender_staging_handles_repeated_large_batches_without_leftovers() {
    let store = LocalStore::open_in_memory().unwrap();
    let trace_a = hex_trace("4bf92f3577b34da6a3ce929d0e0e4736");
    let mut total_spans = 0_usize;
    for batch_idx in 0..4_u64 {
        let spans: Vec<SpanRecord> = (0..1_000_u64)
            .map(|i| SpanRecord {
                ts_ns: NOW_NS + i64::try_from(batch_idx * 1_000 + i).unwrap() * 1_000,
                duration_ns: 1_500_000,
                trace_id: trace_a,
                span_id: batch_idx * 1_000 + i + 1,
                parent_span_id: 0,
                pid: 42,
                tid: 43,
                name: "GET /items".to_owned(),
                kind: SpanKind::Server as u8,
                status: SpanStatus::Ok as u8,
                status_message: String::new(),
                service: "api".to_owned(),
                env: "prod".to_owned(),
                version: "1.0".to_owned(),
                process: "node".to_owned(),
                container: String::new(),
                namespace: String::new(),
                scope: String::new(),
                resource: resource_for("h1", "api-0"),
                attrs: BTreeMap::from([("http.route".to_owned(), "/items".to_owned())]),
                events: Vec::new(),
                links: Vec::new(),
            })
            .collect();
        let batch = NormalizedBatch {
            project: Some("local".to_owned()),
            traces: Some(TracesChunk {
                meta: TelemetryMeta::default(),
                spans,
            }),
            ..NormalizedBatch::default()
        };
        let counts = store.ingest_batch(&batch, DEFAULT_HOST).unwrap();
        assert_eq!(counts.spans, 1_000);
        total_spans += counts.spans;
    }

    let stored: i64 = store
        .connection()
        .query_row("SELECT count(*) FROM spans", [], |r| r.get(0))
        .unwrap();
    assert_eq!(stored, i64::try_from(total_spans).unwrap());
    let staged: i64 = store
        .connection()
        .query_row("SELECT count(*) FROM temp.main._stage_spans", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(staged, 0, "staging table must be cleared after ingest");
}

fn make_test_span(
    trace_id: [u8; 16],
    span_id: u64,
    parent_span_id: u64,
    name: &str,
    kind: SpanKind,
    status: SpanStatus,
    duration_ns: u64,
) -> SpanRecord {
    SpanRecord {
        ts_ns: NOW_NS - 30 * Interval::SECOND,
        duration_ns,
        trace_id,
        span_id,
        parent_span_id,
        pid: 42,
        tid: 43,
        name: name.to_owned(),
        kind: kind as u8,
        status: status as u8,
        status_message: String::new(),
        service: "api".to_owned(),
        env: "prod".to_owned(),
        version: "1.0".to_owned(),
        process: "python".to_owned(),
        container: String::new(),
        namespace: String::new(),
        scope: String::new(),
        resource: resource_for("h1", "api-0"),
        attrs: BTreeMap::new(),
        events: Vec::new(),
        links: Vec::new(),
    }
}

#[test]
fn service_health_dashboard_counts_only_server_spans_for_errors_and_p95() {
    let store = LocalStore::open_in_memory().unwrap();
    let trace_a = hex_trace("4bf92f3577b34da6a3ce929d0e0e4736");
    let mut spans = Vec::new();
    for (idx, (name, status, dur)) in [
        ("GET /ok", SpanStatus::Ok, 100_000_000_u64),
        ("GET /ok", SpanStatus::Ok, 120_000_000),
        ("GET /raise", SpanStatus::Error, 130_000_000),
    ]
    .into_iter()
    .enumerate()
    {
        let root_id = (idx as u64) * 3 + 1;
        spans.push(make_test_span(
            trace_a,
            root_id,
            0,
            name,
            SpanKind::Server,
            status,
            dur,
        ));
        spans.push(make_test_span(
            trace_a,
            root_id + 1,
            root_id,
            &format!("{name} http send"),
            SpanKind::Internal,
            status,
            50_000,
        ));
        spans.push(make_test_span(
            trace_a,
            root_id + 2,
            root_id,
            "SELECT 1",
            SpanKind::Client,
            SpanStatus::Ok,
            1_000_000,
        ));
    }
    let batch = NormalizedBatch {
        project: Some("local".to_owned()),
        traces: Some(TracesChunk {
            meta: TelemetryMeta::default(),
            spans,
        }),
        ..NormalizedBatch::default()
    };
    store.ingest_batch(&batch, DEFAULT_HOST).unwrap();

    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../web/src/dashboards/service-health.json");
    let dashboard: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let eval_panel = |id: &str| {
        let sql = dashboard["panels"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["id"].as_str() == Some(id))
            .unwrap()["sql"]
            .as_str()
            .unwrap();
        let planned = plan(
            check(parse(sql).unwrap()).unwrap(),
            PlanOptions {
                now_ns: NOW_NS,
                window: None,
                enforce_raw_retention: false,
            },
        )
        .unwrap();
        store.execute_plan(&planned).unwrap()
    };

    let errors = eval_panel("errors");
    assert_eq!(errors.rows.len(), 1);
    assert_eq!(errors.rows[0][1], Value::Int(1));

    let duration = eval_panel("duration");
    assert_eq!(duration.rows.len(), 1);
    let Value::Duration(p95_ns) = duration.rows[0][1] else {
        panic!("expected duration value, got {:?}", duration.rows[0][1]);
    };
    assert!(p95_ns >= 120_000_000, "expected >= 120ms, got {p95_ns}ns");
}

#[test]
#[ignore = "stress: 100k differential queries run under just stress"]
fn duckdb_matches_interpreter_on_100k_generated_queries() {
    run_differential_batch(0x5712_E550, 100_000);
}
