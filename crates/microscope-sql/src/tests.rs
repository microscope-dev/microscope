use std::collections::BTreeMap;

use proptest::prelude::*;

use crate::ast::{GroupItem, Interval};
use crate::catalog::{AttrScope, CATALOG_QUERIES, SignalKind, SpanKind, SpanStatus};
use crate::check::check;
use crate::duckdb;
use crate::interp::{
    AttributeRow, Dataset, EvalContext, HistogramRow, Identity, LogRow, MetricRow, SeriesRow,
    SpanEvent, SpanRow, TimeWindow, Value, eval_query,
};
use crate::parser::parse;
use crate::plan::{PhysicalTable, PlanOptions, plan};
use crate::print::format_query;
use crate::quantile::{
    EXPLICIT_HISTOGRAM_SCALE, exact_quantile_cont, explicit_histogram_quantile,
    exponential_histogram_quantile, log2_span_hist_quantile,
};

const NOW_NS: i64 = 1_796_990_400_000_000_000; // 2026-12-11T12:00:00Z

fn id(service: &str, version: &str, host: &str, ns: &str, pod: &str) -> Identity {
    Identity {
        project: "prod".to_owned(),
        service: service.to_owned(),
        env: "prod".to_owned(),
        version: version.to_owned(),
        host: host.to_owned(),
        process: service.to_owned(),
        container: service.to_owned(),
        namespace: ns.to_owned(),
        pod: pod.to_owned(),
    }
}

fn hex_trace(hex: &str) -> [u8; 16] {
    let mut out = [0_u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap();
    }
    out
}

fn add_catalog_logs(ds: &mut Dataset, trace_a: [u8; 16]) {
    let mut attrs_user = BTreeMap::new();
    attrs_user.insert("user.id".to_owned(), "8812".to_owned());
    let mut res_pod_a = BTreeMap::new();
    res_pod_a.insert("k8s.pod.name".to_owned(), "checkout-0".to_owned());

    ds.logs.push(LogRow {
        id: id("checkout", "v2", "h1", "shop", "checkout-0"),
        ts_ns: NOW_NS - 5 * Interval::MINUTE,
        observed_ts_ns: NOW_NS - 5 * Interval::MINUTE + 1_000,
        severity: 17, // error
        body: "Upstream connection refused while charging card".to_owned(),
        event: String::new(),
        trace_id: trace_a,
        span_id: 0x1111,
        pid: 100,
        tid: 101,
        attrs: attrs_user.clone(),
        resource: res_pod_a.clone(),
    });
    ds.logs.push(LogRow {
        id: id("checkout", "v1", "h1", "shop", "checkout-0"),
        ts_ns: NOW_NS - 2 * Interval::HOUR,
        observed_ts_ns: NOW_NS - 2 * Interval::HOUR,
        severity: 18, // error
        body: "timeout waiting on inventory".to_owned(),
        event: String::new(),
        trace_id: [0; 16],
        span_id: 0,
        pid: 100,
        tid: 102,
        attrs: BTreeMap::new(),
        resource: res_pod_a.clone(),
    });
    ds.logs.push(LogRow {
        id: id("payments", "v1", "h2", "shop", "payments-0"),
        ts_ns: NOW_NS - 10 * Interval::MINUTE,
        observed_ts_ns: NOW_NS - 10 * Interval::MINUTE,
        severity: 13, // warn
        body: "retryable warning".to_owned(),
        event: String::new(),
        trace_id: trace_a,
        span_id: 0x2222,
        pid: 200,
        tid: 201,
        attrs: attrs_user,
        resource: BTreeMap::from([("k8s.pod.name".to_owned(), "payments-0".to_owned())]),
    });
    ds.logs.push(LogRow {
        id: id("checkout", "v2", "h1", "shop", "checkout-0"),
        ts_ns: NOW_NS - 30 * Interval::MINUTE,
        observed_ts_ns: NOW_NS - 30 * Interval::MINUTE,
        severity: 21, // fatal
        body: "Killed process checkout".to_owned(),
        event: "oom_kill".to_owned(),
        trace_id: [0; 16],
        span_id: 0,
        pid: 100,
        tid: 100,
        attrs: BTreeMap::new(),
        resource: res_pod_a.clone(),
    });
    ds.logs.push(LogRow {
        id: id("checkout", "v2", "h1", "shop", "checkout-0"),
        ts_ns: NOW_NS - 29 * Interval::MINUTE,
        observed_ts_ns: NOW_NS - 29 * Interval::MINUTE,
        severity: 17,
        body: "Container restarted".to_owned(),
        event: "container_restart".to_owned(),
        trace_id: [0; 16],
        span_id: 0,
        pid: 0,
        tid: 0,
        attrs: BTreeMap::from([("reason".to_owned(), "OOMKilled".to_owned())]),
        resource: res_pod_a,
    });
}

fn add_catalog_spans(ds: &mut Dataset, trace_a: [u8; 16]) {
    // Spans: 105 POST /orders spans (so HAVING count(*) > 100 passes), plus 2 client spans.
    for i in 0..105_i64 {
        let is_err = i < 21; // 20% error rate
        let dur_ms = if i == 104 { 800 } else { 10 + (i % 100) };
        let version = if i % 2 == 0 { "v2" } else { "v1" };
        ds.spans.push(SpanRow {
            id: id("checkout", version, "h1", "shop", "checkout-0"),
            ts_ns: NOW_NS - (i + 1) * Interval::SECOND,
            duration_ns: dur_ms * Interval::MILLISECOND,
            name: "POST /orders".to_owned(),
            kind: SpanKind::Server as u8,
            status: if is_err {
                SpanStatus::Error as u8
            } else {
                SpanStatus::Ok as u8
            },
            status_message: if is_err {
                "failed".to_owned()
            } else {
                String::new()
            },
            trace_id: trace_a,
            span_id: u64::try_from(i + 1).unwrap(),
            parent_id: 0,
            pid: 100,
            tid: 101,
            attrs: BTreeMap::new(),
            events: Vec::new(),
            resource: BTreeMap::from([("k8s.pod.name".to_owned(), "checkout-0".to_owned())]),
        });
    }
    ds.spans.push(SpanRow {
        id: id("checkout", "v2", "h1", "shop", "checkout-0"),
        ts_ns: NOW_NS - 10 * Interval::SECOND,
        duration_ns: 250 * Interval::MILLISECOND,
        name: "SELECT orders".to_owned(),
        kind: SpanKind::Client as u8,
        status: SpanStatus::Ok as u8,
        status_message: String::new(),
        trace_id: trace_a,
        span_id: 9001,
        parent_id: 1,
        pid: 100,
        tid: 101,
        attrs: BTreeMap::from([("server.address".to_owned(), "postgres.shop.svc".to_owned())]),
        events: vec![SpanEvent {
            ts_ns: NOW_NS - 9 * Interval::SECOND,
            name: "exception".to_owned(),
            attrs: BTreeMap::from([("exception.type".to_owned(), "TimeoutError".to_owned())]),
        }],
        resource: BTreeMap::from([("k8s.pod.name".to_owned(), "checkout-0".to_owned())]),
    });
}

fn add_catalog_metrics(ds: &mut Dataset) {
    ds.metrics.push(MetricRow {
        id: id("api", "v1", "h1", "shop", "api-0"),
        ts_ns: NOW_NS - 30 * Interval::SECOND,
        name: "http_requests_total".to_owned(),
        kind: "counter".to_owned(),
        unit: "1".to_owned(),
        value: 120.0,
        increase: 120.0,
        labels: BTreeMap::from([("code".to_owned(), "200".to_owned())]),
    });
    ds.metrics.push(MetricRow {
        id: id("checkout", "v2", "h1", "shop", "checkout-0"),
        ts_ns: NOW_NS - 2 * Interval::MINUTE,
        name: "container.memory.usage".to_owned(),
        kind: "gauge".to_owned(),
        unit: "By".to_owned(),
        value: 768.0,
        increase: 0.0,
        labels: BTreeMap::new(),
    });
    ds.metrics.push(MetricRow {
        id: id("checkout", "v2", "h1", "shop", "checkout-0"),
        ts_ns: NOW_NS - 2 * Interval::MINUTE,
        name: "container.memory.limit".to_owned(),
        kind: "gauge".to_owned(),
        unit: "By".to_owned(),
        value: 1024.0,
        increase: 0.0,
        labels: BTreeMap::new(),
    });
    ds.metrics.push(MetricRow {
        id: id("checkout", "v2", "h1", "shop", "checkout-0"),
        ts_ns: NOW_NS - 5 * Interval::MINUTE,
        name: "container.cpu.throttled_time".to_owned(),
        kind: "counter".to_owned(),
        unit: "s".to_owned(),
        value: 360.0,
        increase: 360.0, // 360s over 3600s = 0.10 > 0.05
        labels: BTreeMap::new(),
    });
    ds.metrics.push(MetricRow {
        id: id("postgres", "18", "db1", "data", "pg-0"),
        ts_ns: NOW_NS - 20 * Interval::SECOND,
        name: "pg_stat_activity_count".to_owned(),
        kind: "gauge".to_owned(),
        unit: "1".to_owned(),
        value: 12.0,
        increase: 0.0,
        labels: BTreeMap::new(),
    });
    ds.metrics.push(MetricRow {
        id: id("postgres", "18", "db1", "data", "pg-0"),
        ts_ns: NOW_NS - 5 * Interval::SECOND,
        name: "pg_stat_activity_count".to_owned(),
        kind: "gauge".to_owned(),
        unit: "1".to_owned(),
        value: 42.0,
        increase: 0.0,
        labels: BTreeMap::new(),
    });
}

fn catalog_dataset() -> Dataset {
    let mut ds = Dataset::default();
    let trace_a = hex_trace("4bf92f3577b34da6a3ce929d0e0e4736");
    add_catalog_logs(&mut ds, trace_a);
    add_catalog_spans(&mut ds, trace_a);
    add_catalog_metrics(&mut ds);

    // Histograms
    ds.histograms.push(HistogramRow {
        id: id("api", "v1", "h1", "shop", "api-0"),
        ts_ns: NOW_NS - 30 * Interval::MINUTE,
        name: "http.server.request.duration".to_owned(),
        unit: "s".to_owned(),
        count: 100,
        sum: 25.0,
        scale: EXPLICIT_HISTOGRAM_SCALE,
        bounds: vec![0.1, 0.5, 1.0],
        counts_increase: vec![50, 40, 10, 0],
        zero_count_increase: 0,
        positive_offset: 0,
        negative_offset: 0,
        negative_counts_increase: Vec::new(),
        labels: BTreeMap::new(),
    });

    // Series (Q19)
    ds.series.push(SeriesRow {
        id: id("postgres", "18", "db1", "data", "pg-0"),
        name: "pg_stat_activity_count".to_owned(),
        kind: "gauge".to_owned(),
        unit: "1".to_owned(),
        labels: BTreeMap::new(),
        first_seen_ns: NOW_NS - Interval::DAY,
        last_seen_ns: NOW_NS,
    });

    // Attributes (Q20)
    ds.attributes.push(AttributeRow {
        project: "prod".to_owned(),
        service: "checkout".to_owned(),
        signal: SignalKind::Spans,
        scope: AttrScope::Attrs,
        key: "server.address".to_owned(),
        count: 150,
        examples: vec!["postgres.shop.svc".to_owned()],
    });

    ds
}

#[test]
fn canonical_sql_keeps_identifiers_distinct_from_prefix_keywords() {
    for sql in [
        "SELECT ts FROM logs WHERE ts > noT() - INTERVAL '1 day'",
        "SELECT ts FROM logs GROUP BY (0) ORDER BY (0)",
        r#"SELECT "distinct", "null", "two words"("case"), "select" + 1 FROM logs"#,
    ] {
        crate::roundtrip::assert_roundtrip(&parse(sql).unwrap());
    }
}

#[test]
fn canonical_sql_preserves_long_chains_and_right_hand_grouping() {
    for prefix in ["NOT ", "- ", "+ "] {
        let sql = format!("SELECT {}ts FROM logs", prefix.repeat(80));
        assert!(parse(&sql).is_err());
    }
    let predicates = vec!["ts > 0"; 80].join(" AND ");
    let sql = format!("SELECT 10 - 2 + 1 - (3 - 2) FROM logs WHERE {predicates}");
    let query = parse(&sql).unwrap();
    let printed = format_query(&query);
    assert!(printed.contains("10 - 2 + 1 - (3 - 2)"));
    crate::roundtrip::assert_roundtrip(&query);
}

#[test]
fn not_inside_is_null_keeps_its_meaning() {
    let query = parse("SELECT (NOT TRUE) IS NULL, NOT TRUE IS NULL FROM logs LIMIT 1").unwrap();
    let ctx = EvalContext {
        now_ns: NOW_NS,
        window: None,
    };
    let reparsed = parse(&format_query(&query)).unwrap();
    let result = eval_query(&reparsed, &catalog_dataset(), ctx).unwrap();
    assert_eq!(
        result.rows,
        vec![vec![Value::Bool(false), Value::Bool(true)]]
    );
}

#[test]
fn all_twenty_catalog_queries_parse_roundtrip_check_plan_translate_and_evaluate() {
    assert_eq!(CATALOG_QUERIES.len(), 20);
    let ds = catalog_dataset();
    let eval_ctx = EvalContext {
        now_ns: NOW_NS,
        window: None,
    };

    for cq in CATALOG_QUERIES {
        let ast = parse(cq.sql).unwrap_or_else(|e| panic!("Q{} parse failed: {e}", cq.id));

        crate::roundtrip::assert_roundtrip(&ast);

        let checked = check(ast.clone()).unwrap_or_else(|e| panic!("Q{} check failed: {e}", cq.id));
        let planned = plan(
            checked,
            PlanOptions {
                now_ns: NOW_NS,
                window: None,
                enforce_raw_retention: true,
            },
        )
        .unwrap_or_else(|e| panic!("Q{} plan failed: {e}", cq.id));

        let duck = duckdb::translate(&planned)
            .unwrap_or_else(|e| panic!("Q{} duckdb translate failed: {e}", cq.id));
        assert!(!duck.sql.is_empty(), "Q{} empty duckdb sql", cq.id);

        let res = eval_query(&ast, &ds, eval_ctx)
            .unwrap_or_else(|e| panic!("Q{} eval failed: {e}", cq.id));
        assert!(
            !res.rows.is_empty(),
            "Q{} ({}) returned 0 rows on catalog dataset",
            cq.id,
            cq.title
        );

        // Spot-check exact computed answers on representative queries.
        match cq.id {
            1 | 9 => assert_eq!(res.rows.len(), 1),
            2 => {
                // checkout has 3 warn+ logs in last hour, payments has 1.
                assert_eq!(res.rows[0][0], Value::String("checkout".to_owned()));
                assert_eq!(res.rows[0][1], Value::Int(3));
            }
            3 => {
                assert_eq!(res.rows[0][0], Value::String("checkout".to_owned()));
                assert_eq!(res.rows[0][2], Value::Int(1));
            }
            5 | 13 => assert_eq!(res.rows.len(), 2),
            6 => {
                assert_eq!(res.rows[0][1], Value::String("checkout-0".to_owned()));
                assert_eq!(res.rows[0][2], Value::Int(1));
            }
            7 => {
                assert_eq!(res.rows[0][1], Value::String("OOMKilled".to_owned()));
                assert_eq!(res.rows[0][2], Value::Int(1));
            }
            10 => {
                // 21 / 105 = 20.0%
                assert_eq!(res.rows[0][1], Value::Int(105));
                if let Value::Float(pct) = res.rows[0][2] {
                    assert!((pct - 20.0).abs() < 1e-9, "got {pct}");
                } else {
                    panic!("expected float error_pct");
                }
            }
            14 => {
                // 120 / 60s = 2.0 req/s
                if let Value::Float(rps) = res.rows[0][2] {
                    assert!((rps - 2.0).abs() < 1e-9, "got {rps}");
                } else {
                    panic!("expected float rate");
                }
            }
            15 => {
                // 768 / 1024 = 0.75
                if let Value::Float(ratio) = res.rows[0][1] {
                    assert!((ratio - 0.75).abs() < 1e-9, "got {ratio}");
                } else {
                    panic!("expected float ratio");
                }
            }
            16 => {
                // 360 / 3600 = 0.10
                if let Value::Float(rate) = res.rows[0][1] {
                    assert!((rate - 0.10).abs() < 1e-9, "got {rate}");
                } else {
                    panic!("expected float throttled rate");
                }
            }
            17 => {
                // 50 in [0, 0.1], 40 in [0.1, 0.5], 10 in [0.5, 1.0]:
                // p99 rank = 99 -> 9/10 of [0.5, 1.0] = 0.95
                if let Value::Float(p99) = res.rows[0][1] {
                    assert!((p99 - 0.95).abs() < 1e-9, "got {p99}");
                } else {
                    panic!("expected float histogram p99");
                }
            }
            18 => assert_eq!(res.rows[0][1], Value::Float(42.0)),
            19 => assert_eq!(res.rows[0][3], Value::Int(1)),
            20 => assert_eq!(res.rows[0][0], Value::String("server.address".to_owned())),
            _ => {}
        }
    }
}

#[test]
fn physical_table_routing_matches_spec() {
    // Q2: count(*) over logs by service -> log_stats_1m
    let q2 = check(parse(CATALOG_QUERIES[1].sql).unwrap()).unwrap();
    let p2 = plan(
        q2,
        PlanOptions {
            now_ns: NOW_NS,
            window: None,
            enforce_raw_retention: true,
        },
    )
    .unwrap();
    assert_eq!(p2.physical, PhysicalTable::LogStats1m);

    // Q3: search(body, ...) forces raw logs
    let q3 = check(parse(CATALOG_QUERIES[2].sql).unwrap()).unwrap();
    let p3 = plan(
        q3,
        PlanOptions {
            now_ns: NOW_NS,
            window: None,
            enforce_raw_retention: true,
        },
    )
    .unwrap();
    assert_eq!(p3.physical, PhysicalTable::Logs);

    // Error rate per operation -> span_stats_1m
    let q10 = check(parse(CATALOG_QUERIES[9].sql).unwrap()).unwrap();
    let p10 = plan(
        q10,
        PlanOptions {
            now_ns: NOW_NS,
            window: None,
            enforce_raw_retention: true,
        },
    )
    .unwrap();
    assert_eq!(p10.physical, PhysicalTable::SpanStats1m);

    // Grouping by an alias of raw duration needs raw spans.
    let buckets =
        "SELECT floor(duration / 10000000) AS bucket, count(*) FROM spans GROUP BY bucket";
    let options = PlanOptions {
        now_ns: NOW_NS,
        window: None,
        enforce_raw_retention: true,
    };
    let p = plan(check(parse(buckets).unwrap()).unwrap(), options).unwrap();
    assert_eq!(p.physical, PhysicalTable::Spans);

    // Histogram p99 over 7 days with 1h bucket -> metric_histograms_1h
    let q17 = check(parse(CATALOG_QUERIES[16].sql).unwrap()).unwrap();
    let p17 = plan(
        q17,
        PlanOptions {
            now_ns: NOW_NS,
            window: None,
            enforce_raw_retention: true,
        },
    )
    .unwrap();
    assert_eq!(p17.physical, PhysicalTable::MetricHistograms1h);

    // Raw logs requested older than 7 days must fail loudly with cutoff.
    let old_raw =
        check(parse("SELECT ts, body FROM logs WHERE ts > now() - INTERVAL '10 days'").unwrap())
            .unwrap();
    let err = plan(
        old_raw,
        PlanOptions {
            now_ns: NOW_NS,
            window: None,
            enforce_raw_retention: true,
        },
    )
    .unwrap_err();
    assert!(err.message.contains("7-day raw retention cutoff"), "{err}");
}

#[test]
fn short_windows_read_raw_spans_and_logs_instead_of_1m_summaries() {
    // Unaligned 60s window inside raw retention must read raw tables so partial
    // minutes are not dropped by minute-bucketed summary tables.
    let unaligned_now = NOW_NS + 19 * Interval::SECOND;
    let win_minute = Some(TimeWindow {
        from_ns: unaligned_now - 60 * Interval::SECOND,
        to_ns: unaligned_now,
    });
    let win_quarter_hour = Some(TimeWindow {
        from_ns: unaligned_now - 15 * Interval::MINUTE,
        to_ns: unaligned_now,
    });
    let one_hour = Some(TimeWindow {
        from_ns: unaligned_now - Interval::HOUR,
        to_ns: unaligned_now,
    });
    let old_short = Some(TimeWindow {
        from_ns: unaligned_now - 10 * Interval::DAY - 60 * Interval::SECOND,
        to_ns: unaligned_now - 10 * Interval::DAY,
    });

    for (sql, raw_tbl, sum_tbl) in [
        (
            "SELECT count(*) FROM spans",
            PhysicalTable::Spans,
            PhysicalTable::SpanStats1m,
        ),
        (
            "SELECT count(*) FROM logs",
            PhysicalTable::Logs,
            PhysicalTable::LogStats1m,
        ),
    ] {
        for (window, expected, label) in [
            (win_minute, raw_tbl, "60s"),
            (win_quarter_hour, raw_tbl, "15m"),
            (one_hour, sum_tbl, "1h"),
            (old_short, sum_tbl, "10d-old 60s"),
        ] {
            let checked = check(parse(sql).unwrap()).unwrap();
            let planned = plan(
                checked,
                PlanOptions {
                    now_ns: unaligned_now,
                    window,
                    enforce_raw_retention: true,
                },
            )
            .unwrap();
            assert_eq!(planned.physical, expected, "{sql} ({label})");
        }
    }

    // Explicit 1h bucket over a short window inside raw retention must not jump
    // to SpanStats1h and drop the partial hour.
    let hourly = check(
        parse("SELECT time_bucket(ts, '1 hour') AS t, count(*) FROM spans GROUP BY t").unwrap(),
    )
    .unwrap();
    let short_hourly = plan(
        hourly.clone(),
        PlanOptions {
            now_ns: unaligned_now,
            window: win_quarter_hour,
            enforce_raw_retention: true,
        },
    )
    .unwrap();
    assert_eq!(short_hourly.physical, PhysicalTable::Spans);

    let long_hourly = plan(
        hourly,
        PlanOptions {
            now_ns: unaligned_now,
            window: Some(TimeWindow {
                from_ns: unaligned_now - 12 * Interval::HOUR,
                to_ns: unaligned_now,
            }),
            enforce_raw_retention: true,
        },
    )
    .unwrap();
    assert_eq!(long_hourly.physical, PhysicalTable::SpanStats1h);
}

#[test]
fn diagnostics_hints_and_safety_guards() {
    // JOIN hint
    let err =
        parse("SELECT ts FROM logs JOIN spans ON logs.trace_id = spans.trace_id").unwrap_err();
    assert!(err.message.contains("JOIN is not supported"), "{err}");
    assert!(
        err.hint
            .as_deref()
            .unwrap_or("")
            .contains("microscope trace")
    );

    // DDL rejection
    let err = parse("DROP TABLE logs").unwrap_err();
    assert!(err.message.contains("only read-only SELECT"), "{err}");

    // Window function rejection
    let err = parse("SELECT sum(value) OVER () FROM metrics").unwrap_err();
    assert!(err.message.contains("window functions (OVER)"), "{err}");

    // Levenshtein suggestion on unknown column
    let err = check(parse("SELECT servce FROM logs").unwrap()).unwrap_err();
    assert!(
        err.hint.as_deref().unwrap_or("").contains("service"),
        "{err}"
    );

    // Gauge guard on rate()
    let ds = catalog_dataset();
    let q = parse(
        "SELECT host, rate(value) FROM metrics WHERE name = 'pg_stat_activity_count' GROUP BY host",
    )
    .unwrap();
    let err = eval_query(
        &q,
        &ds,
        EvalContext {
            now_ns: NOW_NS,
            window: None,
        },
    )
    .unwrap_err();
    assert!(
        err.message
            .contains("gauge metric 'pg_stat_activity_count'"),
        "{err}"
    );

    // Rate clipping on trailing partial minute bucket (30s overlap -> 60/30 = 2.0/s)
    let mut partial_ds = Dataset::default();
    partial_ds.metrics.push(MetricRow {
        id: id("api", "v1", "h1", "shop", "api-0"),
        ts_ns: NOW_NS + 10 * Interval::SECOND,
        name: "reqs".to_owned(),
        kind: "counter".to_owned(),
        unit: "1".to_owned(),
        value: 60.0,
        increase: 60.0,
        labels: BTreeMap::new(),
    });
    let q_rate = parse("SELECT time_bucket(ts, '1 minute') AS t, rate(value) FROM metrics WHERE name = 'reqs' GROUP BY t").unwrap();
    let res = eval_query(
        &q_rate,
        &partial_ds,
        EvalContext {
            now_ns: NOW_NS + 30 * Interval::SECOND,
            window: Some(TimeWindow {
                from_ns: NOW_NS,
                to_ns: NOW_NS + 30 * Interval::SECOND,
            }),
        },
    )
    .unwrap();
    if let Value::Float(r) = res.rows[0][1] {
        assert!((r - 2.0).abs() < 1e-9, "expected clipped rate 2.0, got {r}");
    } else {
        panic!("expected float");
    }

    // Bounds checks: > 16 KiB query
    let huge = format!("SELECT ts FROM logs WHERE body = '{}'", "a".repeat(17_000));
    assert!(parse(&huge).is_err());

    // Depth > 64
    let deep = format!("SELECT {}1{} FROM logs", "(".repeat(70), ")".repeat(70));
    assert!(parse(&deep).is_err());
}

#[test]
fn nested_columns_can_only_be_selected_whole() {
    let checks = |sql: &str| check(parse(sql).unwrap());
    for sql in [
        "SELECT attrs, resource, events FROM spans",
        "SELECT attrs AS a, ts FROM logs ORDER BY ts",
        "SELECT labels FROM metrics",
        "SELECT attrs['a'], count(*) FROM spans GROUP BY attrs['a']",
    ] {
        assert!(checks(sql).is_ok(), "{sql}");
    }
    for sql in [
        "SELECT DISTINCT attrs FROM spans",
        "SELECT attrs, count(*) FROM spans GROUP BY 1",
        "SELECT count(*) FROM spans GROUP BY attrs",
        "SELECT attrs AS a FROM spans ORDER BY a",
        "SELECT attrs FROM spans ORDER BY attrs",
        "SELECT attrs FROM spans ORDER BY 1",
        "SELECT ts FROM spans WHERE events IS NULL",
        "SELECT CAST(events AS STRING) FROM spans",
        "SELECT coalesce(attrs, 'x') FROM spans",
        "SELECT max(events) FROM spans",
        "SELECT events, count(*) FROM spans",
    ] {
        let err = checks(sql).unwrap_err();
        assert!(err.message.contains("selected as they are"), "{sql}: {err}");
    }

    let ds = catalog_dataset();
    let res = eval_query(
        &parse("SELECT attrs, events FROM spans WHERE name = 'SELECT orders'").unwrap(),
        &ds,
        EvalContext {
            now_ns: NOW_NS,
            window: None,
        },
    )
    .unwrap();
    let span = ds.spans.last().unwrap();
    assert_eq!(
        res.rows,
        [[
            Value::Map(span.attrs.clone()),
            Value::Events(span.events.clone())
        ]]
    );
}

#[test]
fn quantile_math_explicit_exponential_and_log2() {
    let mut vals = vec![10.0, 20.0, 30.0, 40.0];
    assert!((exact_quantile_cont(&mut vals, 0.5).unwrap() - 25.0).abs() < 1e-9);

    let p50 = explicit_histogram_quantile(&[1.0, 2.0, 5.0], &[10, 10, 0, 0], 0.5).unwrap();
    assert!((p50 - 1.0).abs() < 1e-9, "got {p50}");

    // Exponential histogram at scale 0: bucket 0 is [1, 2], bucket 1 is [2, 4].
    let pos = BTreeMap::from([(0, 10_u64), (1, 10_u64)]);
    let neg = BTreeMap::new();
    let exp_p50 = exponential_histogram_quantile(0, 0, &pos, &neg, 0.5).unwrap();
    assert!((exp_p50 - 2.0).abs() < 1e-9, "got {exp_p50}");

    // Log2 span stats bucket k=80 -> 2^(80/8) = 1024 ns to 2^(81/8) ~= 1116.7 ns.
    let log2_q = log2_span_hist_quantile(&BTreeMap::from([(80_u16, 100_u64)]), 0.5).unwrap();
    assert!((1024.0..=1117.0).contains(&log2_q), "got {log2_q}");
}

#[test]
fn duckdb_duration_aggregates_and_search_null_semantics_match_interp() {
    let opts = PlanOptions {
        now_ns: NOW_NS,
        window: None,
        enforce_raw_retention: false,
    };
    let q_dur = parse(
        "SELECT avg(abs(duration)), quantile(0.9, abs(duration)), \
         sum(CASE WHEN status = 'error' THEN duration ELSE CAST(0 AS DURATION) END) FROM spans",
    )
    .unwrap();
    let planned_dur = plan(check(q_dur).unwrap(), opts).unwrap();
    let duck_dur = duckdb::translate(&planned_dur).unwrap();
    assert!(
        duck_dur
            .sql
            .contains("CAST(ROUND(AVG(ABS(duration_ns))) AS BIGINT)"),
        "unexpected avg(abs(duration)) SQL: {}",
        duck_dur.sql
    );
    assert!(
        duck_dur
            .sql
            .contains("CAST(ROUND(quantile_cont(ABS(duration_ns), ?)) AS BIGINT)"),
        "unexpected quantile(0.9, abs(duration)) SQL: {}",
        duck_dur.sql
    );
    assert!(
        duck_dur.sql.contains("CAST(SUM(CASE WHEN"),
        "unexpected sum(CASE duration) SQL: {}",
        duck_dur.sql
    );

    let ds = catalog_dataset();
    let ctx = EvalContext {
        now_ns: NOW_NS,
        window: None,
    };
    let expected_logs = eval_query(&parse("SELECT count(*) FROM logs").unwrap(), &ds, ctx)
        .unwrap()
        .rows[0][0]
        .clone();
    for (sql, expected_fragment) in [
        (
            "SELECT count(*) FROM logs WHERE NOT search(attrs['missing_key'], '')",
            "((element_at(attrs, ?)[1]) IS NOT NULL)",
        ),
        (
            "SELECT count(*) FROM logs WHERE NOT search(attrs['missing_key'], 'needle')",
            "COALESCE((regexp_matches(lower(element_at(attrs, ?)[1]), ?)), FALSE)",
        ),
    ] {
        let q = parse(sql).unwrap();
        let res = eval_query(&q, &ds, ctx).unwrap();
        assert_eq!(res.rows[0][0], expected_logs, "interp: {sql}");
        let planned = plan(check(q).unwrap(), opts).unwrap();
        let duck = duckdb::translate(&planned).unwrap();
        assert!(
            duck.sql.contains(expected_fragment),
            "expected `{expected_fragment}` in `{}`",
            duck.sql
        );
    }
}

fn sql_expression() -> impl Strategy<Value = String> {
    let atom = prop_oneof![
        prop::sample::select(vec![
            "TRUE",
            "NULL",
            "pid",
            "\"when\"",
            "attrs['it''s']",
            "INTERVAL '1h30m'",
            "count(*)",
        ])
        .prop_map(str::to_owned),
        (0..1000, -20..20).prop_map(|(n, exp)| format!("{n}e{exp}")),
        "[a-z'λ水 ]{0,12}".prop_map(|s| format!("'{}'", s.replace('\'', "''"))),
        (0_u8..100).prop_map(|n| n.to_string()),
    ];
    atom.prop_recursive(5, 32, 3, |expr| {
        let op = prop::sample::select(vec!["+", "-", "*", "/", "=", "<>", "AND", "OR", "ILIKE"]);
        prop_oneof![
            4 => (expr.clone(), op, expr.clone()).prop_map(|(a, op, b)| format!("({a}) {op} ({b})")),
            2 => expr.clone().prop_map(|a| format!("NOT ({a})")),
            1 => expr.clone().prop_map(|a| format!("- ({a})")),
            1 => expr.clone().prop_map(|a| format!("({a}) IS NOT NULL")),
            1 => expr.clone().prop_map(|a| format!("({a}) NOT IN (1, 2)")),
            1 => expr.clone().prop_map(|a| format!("1 BETWEEN ({a}) AND 3")),
            1 => expr.clone().prop_map(|a| format!("CASE WHEN {a} THEN 1 ELSE 0 END")),
            1 => expr.prop_map(|a| format!("count(*) FILTER (WHERE {a})")),
        ]
    })
}

proptest! {
    #[test]
    fn canonical_sql_preserves_expression_trees(expr in sql_expression()) {
        let sql = format!("SELECT {expr} AS result FROM logs ORDER BY ({expr}) DESC");
        crate::roundtrip::assert_roundtrip(&parse(&sql).unwrap());
    }

    #[test]
    fn leading_integer_in_predicate_is_not_an_ordinal(
        n in 0..=i64::MAX,
        op in prop::sample::select(vec!["=", "<", ">=", "<>"]),
    ) {
        let pred = format!("{n} {op} pid");
        let sql = format!("SELECT {pred}, count(*) FROM logs GROUP BY {pred} ORDER BY {pred}, 2 DESC");
        let query = parse(&sql).unwrap();
        prop_assert!(matches!(query.group_by[0], GroupItem::Expr(_)));
        prop_assert!(matches!(query.order_by[0].expr, crate::OrderExpr::Expr(_)));
        prop_assert!(matches!(query.order_by[1].expr, crate::OrderExpr::Ordinal(2)));
        crate::roundtrip::assert_roundtrip(&query);
        check(query).unwrap();
    }

    #[test]
    fn metamorphic_three_valued_partition_holds(
        severities in prop::collection::vec(0_u8..=24, 1..40),
        threshold in prop::sample::select(vec!["trace", "debug", "info", "warn", "error", "fatal"])
    ) {
        let mut ds = Dataset::default();
        for (i, sev) in severities.iter().enumerate() {
            ds.logs.push(LogRow {
                id: id("svc", "v1", "h1", "ns", "p0"),
                ts_ns: NOW_NS - i64::try_from(i).unwrap() * Interval::SECOND,
                observed_ts_ns: NOW_NS,
                severity: *sev,
                body: format!("msg {i}"),
                event: String::new(),
                trace_id: [0; 16],
                span_id: 0,
                pid: 1,
                tid: 1,
                attrs: BTreeMap::new(),
                resource: BTreeMap::new(),
            });
        }
        let ctx = EvalContext { now_ns: NOW_NS, window: None };
        let q_all = parse("SELECT count(*) FROM logs").unwrap();
        let q_pos = parse(&format!("SELECT count(*) FROM logs WHERE severity >= '{threshold}'")).unwrap();
        let q_neg = parse(&format!("SELECT count(*) FROM logs WHERE NOT (severity >= '{threshold}')")).unwrap();
        let all = match eval_query(&q_all, &ds, ctx).unwrap().rows[0][0] { Value::Int(n) => n, _ => 0 };
        let pos = match eval_query(&q_pos, &ds, ctx).unwrap().rows[0][0] { Value::Int(n) => n, _ => 0 };
        let neg = match eval_query(&q_neg, &ds, ctx).unwrap().rows[0][0] { Value::Int(n) => n, _ => 0 };
        prop_assert_eq!(pos + neg, all);
    }
}
