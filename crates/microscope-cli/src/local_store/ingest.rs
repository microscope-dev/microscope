//! Batched `DuckDB` ingestion for normalized telemetry chunks (logs, traces,
//! metric series/points/histograms, and attribute key discovery).

use std::borrow::Cow;
use std::collections::BTreeMap;

use anyhow::Result;
use duckdb::Connection;
use microscope_data::object::{
    LogsChunk, MetricSeriesRecord, MetricsChunk, SpanEventRecord, TracesChunk,
};
use microscope_telemetry::normalizer::NormalizedBatch;

use super::{IngestCounts, duck_str_vec};

type AttrAcc = BTreeMap<(String, String, &'static str, &'static str, String), (u64, Vec<String>)>;

fn record_attrs(
    attr_acc: &mut AttrAcc,
    project: &str,
    service: &str,
    signal: &'static str,
    scope: &'static str,
    map: &BTreeMap<String, String>,
) {
    for (k, v) in map {
        let entry = attr_acc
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
}

fn map_to_json(map: &BTreeMap<String, String>) -> Result<Cow<'static, str>> {
    if map.is_empty() {
        Ok(Cow::Borrowed("{}"))
    } else {
        Ok(Cow::Owned(serde_json::to_string(map)?))
    }
}

fn events_to_json(events: &[SpanEventRecord]) -> Result<Cow<'static, str>> {
    if events.is_empty() {
        return Ok(Cow::Borrowed("[]"));
    }
    let events: Vec<_> = events
        .iter()
        .map(|e| serde_json::json!({ "ts_ns": e.ts_ns, "name": e.name, "attrs": e.attrs }))
        .collect();
    Ok(Cow::Owned(serde_json::to_string(&events)?))
}

pub(super) fn ingest_batch(
    conn: &Connection,
    batch: &NormalizedBatch,
    default_host: &str,
) -> Result<IngestCounts> {
    if batch.is_empty() {
        return Ok(IngestCounts::default());
    }
    let project = batch.project.as_deref().unwrap_or("");
    let mut counts = IngestCounts::default();
    let mut attr_acc: AttrAcc = BTreeMap::new();

    conn.execute_batch("BEGIN TRANSACTION")?;
    let res = (|| -> Result<()> {
        if let Some(logs) = &batch.logs
            && !logs.records.is_empty()
        {
            counts.logs += ingest_logs(conn, logs, project, default_host, &mut attr_acc)?;
        }
        if let Some(traces) = &batch.traces
            && !traces.spans.is_empty()
        {
            counts.spans += ingest_traces(conn, traces, project, default_host, &mut attr_acc)?;
        }
        if let Some(metrics) = &batch.metrics {
            ingest_metrics(
                conn,
                metrics,
                project,
                default_host,
                &mut attr_acc,
                &mut counts,
            )?;
        }
        if !attr_acc.is_empty() {
            upsert_attribute_keys(conn, attr_acc)?;
        }
        Ok(())
    })();

    match res {
        Ok(()) => {
            conn.execute_batch("COMMIT")?;
            Ok(counts)
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(err)
        }
    }
}

fn ingest_logs(
    conn: &Connection,
    logs: &LogsChunk,
    project: &str,
    default_host: &str,
    attr_acc: &mut AttrAcc,
) -> Result<usize> {
    let any_maps_batch = logs
        .records
        .iter()
        .any(|r| !r.attrs.is_empty() || !r.resource.is_empty());
    let mut inserted = 0;
    {
        let mut app = conn.appender_to_catalog_and_db("_stage_logs", "temp", "main")?;
        for r in &logs.records {
            let host = r
                .resource
                .get("host.name")
                .map_or(default_host, String::as_str);
            let pod = r.resource.get("k8s.pod.name").map_or("", String::as_str);
            let trace_id = microscope_sql::interp::format_trace_id(r.trace_id);
            let span_id = microscope_sql::interp::format_span_id(r.span_id);
            let (attrs_json, resource_json) = if any_maps_batch {
                record_attrs(attr_acc, project, &r.service, "logs", "attrs", &r.attrs);
                record_attrs(
                    attr_acc,
                    project,
                    &r.service,
                    "logs",
                    "resource",
                    &r.resource,
                );
                (map_to_json(&r.attrs)?, map_to_json(&r.resource)?)
            } else {
                (Cow::Borrowed("{}"), Cow::Borrowed("{}"))
            };
            app.append_row(duckdb::params![
                project,
                &r.service,
                &r.env,
                &r.version,
                host,
                &r.process,
                &r.container,
                &r.namespace,
                pod,
                r.ts_ns,
                r.observed_ts_ns,
                r.severity,
                &r.body,
                &r.event,
                &trace_id,
                &span_id,
                i64::from(r.pid),
                i64::from(r.tid),
                attrs_json.as_ref(),
                resource_json.as_ref(),
            ])?;
            inserted += 1;
        }
        app.flush()?;
    }
    let insert_sql = if any_maps_batch {
        "INSERT INTO logs SELECT project, service, env, version, host, process, \
         container, namespace, pod, ts_ns, observed_ts_ns, severity, body, event, \
         trace_id, span_id, pid, tid, \
         CAST(attrs_json::JSON AS MAP(VARCHAR, VARCHAR)), \
         CAST(resource_json::JSON AS MAP(VARCHAR, VARCHAR)) \
         FROM temp.main._stage_logs"
    } else {
        "INSERT INTO logs SELECT project, service, env, version, host, process, \
         container, namespace, pod, ts_ns, observed_ts_ns, severity, body, event, \
         trace_id, span_id, pid, tid, MAP{}, MAP{} \
         FROM temp.main._stage_logs"
    };
    conn.prepare_cached(insert_sql)?.execute([])?;
    conn.prepare_cached("DELETE FROM temp.main._stage_logs")?
        .execute([])?;
    Ok(inserted)
}

fn ingest_traces(
    conn: &Connection,
    traces: &TracesChunk,
    project: &str,
    default_host: &str,
    attr_acc: &mut AttrAcc,
) -> Result<usize> {
    let mut inserted = 0;
    {
        let mut app = conn.appender_to_catalog_and_db("_stage_spans", "temp", "main")?;
        for r in &traces.spans {
            let host = r
                .resource
                .get("host.name")
                .map_or(default_host, String::as_str);
            let pod = r.resource.get("k8s.pod.name").map_or("", String::as_str);
            let trace_id = microscope_sql::interp::format_trace_id(r.trace_id);
            let span_id = microscope_sql::interp::format_span_id(r.span_id);
            let parent_id = microscope_sql::interp::format_span_id(r.parent_span_id);
            let attrs_json = map_to_json(&r.attrs)?;
            let events_json = events_to_json(&r.events)?;
            let resource_json = map_to_json(&r.resource)?;
            app.append_row(duckdb::params![
                project,
                &r.service,
                &r.env,
                &r.version,
                host,
                &r.process,
                &r.container,
                &r.namespace,
                pod,
                r.ts_ns,
                i64::try_from(r.duration_ns).unwrap_or(i64::MAX),
                &r.name,
                r.kind,
                r.status,
                &r.status_message,
                &trace_id,
                &span_id,
                &parent_id,
                i64::from(r.pid),
                i64::from(r.tid),
                attrs_json.as_ref(),
                events_json.as_ref(),
                resource_json.as_ref(),
            ])?;
            record_attrs(attr_acc, project, &r.service, "spans", "attrs", &r.attrs);
            record_attrs(
                attr_acc,
                project,
                &r.service,
                "spans",
                "resource",
                &r.resource,
            );
            inserted += 1;
        }
        app.flush()?;
    }
    conn.prepare_cached(
        "INSERT INTO spans SELECT project, service, env, version, host, process, \
         container, namespace, pod, ts_ns, duration_ns, name, kind, status, \
         status_message, trace_id, span_id, parent_id, pid, tid, \
         CAST(attrs_json::JSON AS MAP(VARCHAR, VARCHAR)), \
         CAST(events_json::JSON AS STRUCT(ts_ns BIGINT, name VARCHAR, attrs MAP(VARCHAR, VARCHAR))[]), \
         CAST(resource_json::JSON AS MAP(VARCHAR, VARCHAR)) \
         FROM temp.main._stage_spans",
    )?
    .execute([])?;
    conn.prepare_cached("DELETE FROM temp.main._stage_spans")?
        .execute([])?;
    Ok(inserted)
}

fn ingest_metrics(
    conn: &Connection,
    metrics: &MetricsChunk,
    project: &str,
    default_host: &str,
    attr_acc: &mut AttrAcc,
    counts: &mut IngestCounts,
) -> Result<()> {
    let mut series_by_id: BTreeMap<u64, &MetricSeriesRecord> = BTreeMap::new();
    for s in &metrics.series {
        series_by_id.insert(s.series, s);
    }

    // Compute min/max ts per series in this batch for first_seen/last_seen.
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
    }

    if !metrics.series.is_empty() {
        counts.series +=
            ingest_metric_series(conn, metrics, &series_ts, project, default_host, attr_acc)?;
    }
    if !metrics.points.is_empty() {
        counts.metric_points +=
            ingest_metric_points(conn, metrics, &series_by_id, project, default_host)?;
    }
    if !metrics.histograms.is_empty() {
        counts.histograms +=
            ingest_metric_histograms(conn, metrics, &series_by_id, project, default_host)?;
    }
    Ok(())
}

fn ingest_metric_series(
    conn: &Connection,
    metrics: &MetricsChunk,
    series_ts: &BTreeMap<u64, (i64, i64)>,
    project: &str,
    default_host: &str,
    attr_acc: &mut AttrAcc,
) -> Result<usize> {
    let mut del_stmt = conn.prepare_cached("DELETE FROM metric_series WHERE series = ?")?;
    let mut ins_stmt = conn.prepare_cached(
        "INSERT INTO metric_series VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
         CAST(?::JSON AS DOUBLE[]), CAST(?::JSON AS MAP(VARCHAR, VARCHAR)), ?, ?)",
    )?;
    let mut inserted = 0;
    for s in &metrics.series {
        let host = s
            .resource
            .get("host.name")
            .map_or(default_host, String::as_str);
        let pod = s.resource.get("k8s.pod.name").map_or("", String::as_str);
        let (first_ns, last_ns) = series_ts
            .get(&s.series)
            .copied()
            .unwrap_or((metrics.meta.start_ns, metrics.meta.end_ns));
        let bounds_json = serde_json::to_string(&s.bounds)?;
        let labels_json = serde_json::to_string(&s.attrs)?;
        let _ = del_stmt.execute(duckdb::params![s.series])?;
        ins_stmt.execute(duckdb::params![
            s.series,
            project,
            s.service,
            s.env,
            s.version,
            host,
            s.process,
            s.container,
            s.namespace,
            pod,
            s.metric,
            s.kind,
            s.unit,
            bounds_json,
            labels_json,
            first_ns,
            last_ns,
        ])?;
        record_attrs(attr_acc, project, &s.service, "metrics", "attrs", &s.attrs);
        record_attrs(
            attr_acc,
            project,
            &s.service,
            "metrics",
            "resource",
            &s.resource,
        );
        inserted += 1;
    }
    Ok(inserted)
}

fn ingest_metric_points(
    conn: &Connection,
    metrics: &MetricsChunk,
    series_by_id: &BTreeMap<u64, &MetricSeriesRecord>,
    project: &str,
    default_host: &str,
) -> Result<usize> {
    let mut inserted = 0;
    {
        let mut app = conn.appender_to_catalog_and_db("_stage_metric_points", "temp", "main")?;
        for p in &metrics.points {
            let s = series_by_id.get(&p.series).copied();
            let service = s.map_or("", |r| r.service.as_str());
            let env = s.map_or("", |r| r.env.as_str());
            let version = s.map_or("", |r| r.version.as_str());
            let host = s
                .and_then(|r| r.resource.get("host.name").map(String::as_str))
                .unwrap_or(default_host);
            let process = s.map_or("", |r| r.process.as_str());
            let container = s.map_or("", |r| r.container.as_str());
            let namespace = s.map_or("", |r| r.namespace.as_str());
            let pod = s
                .and_then(|r| r.resource.get("k8s.pod.name").map(String::as_str))
                .unwrap_or("");
            let kind = s.map_or("gauge", |r| r.kind.as_str());
            let unit = s.map_or("", |r| r.unit.as_str());
            let labels_json = match s {
                Some(r) => map_to_json(&r.attrs)?,
                None => Cow::Borrowed("{}"),
            };
            let ts_ns = p.ts_ms.saturating_mul(1_000_000);
            app.append_row(duckdb::params![
                p.series,
                project,
                service,
                env,
                version,
                host,
                process,
                container,
                namespace,
                pod,
                &p.metric,
                kind,
                unit,
                labels_json.as_ref(),
                ts_ns,
                p.value,
                p.increase,
            ])?;
            inserted += 1;
        }
        app.flush()?;
    }
    conn.prepare_cached(
        "INSERT INTO metric_points SELECT series, project, service, env, \
         version, host, process, container, namespace, pod, name, kind, unit, \
         CAST(labels_json::JSON AS MAP(VARCHAR, VARCHAR)), ts_ns, value, increase \
         FROM temp.main._stage_metric_points",
    )?
    .execute([])?;
    conn.prepare_cached("DELETE FROM temp.main._stage_metric_points")?
        .execute([])?;
    Ok(inserted)
}

fn ingest_metric_histograms(
    conn: &Connection,
    metrics: &MetricsChunk,
    series_by_id: &BTreeMap<u64, &MetricSeriesRecord>,
    project: &str,
    default_host: &str,
) -> Result<usize> {
    let mut inserted = 0;
    {
        let mut app =
            conn.appender_to_catalog_and_db("_stage_metric_histograms", "temp", "main")?;
        for h in &metrics.histograms {
            let s = series_by_id.get(&h.series).copied();
            let service = s.map_or("", |r| r.service.as_str());
            let env = s.map_or("", |r| r.env.as_str());
            let version = s.map_or("", |r| r.version.as_str());
            let host = s
                .and_then(|r| r.resource.get("host.name").map(String::as_str))
                .unwrap_or(default_host);
            let process = s.map_or("", |r| r.process.as_str());
            let container = s.map_or("", |r| r.container.as_str());
            let namespace = s.map_or("", |r| r.namespace.as_str());
            let pod = s
                .and_then(|r| r.resource.get("k8s.pod.name").map(String::as_str))
                .unwrap_or("");
            let unit = s.map_or("", |r| r.unit.as_str());
            let labels_json = match s {
                Some(r) => map_to_json(&r.attrs)?,
                None => Cow::Borrowed("{}"),
            };
            let bounds_json = serde_json::to_string(&h.bounds)?;
            let counts_json = serde_json::to_string(&h.counts_increase)?;
            let neg_counts_json = serde_json::to_string(&h.negative_counts_increase)?;
            let ts_ns = h.ts_ms.saturating_mul(1_000_000);
            app.append_row(duckdb::params![
                h.series,
                project,
                service,
                env,
                version,
                host,
                process,
                container,
                namespace,
                pod,
                &h.metric,
                unit,
                labels_json.as_ref(),
                ts_ns,
                i64::try_from(h.count_increase).unwrap_or(i64::MAX),
                h.sum_increase,
                h.scale,
                &bounds_json,
                &counts_json,
                h.zero_count_increase,
                h.positive_offset,
                h.negative_offset,
                &neg_counts_json,
            ])?;
            inserted += 1;
        }
        app.flush()?;
    }
    conn.prepare_cached(
        "INSERT INTO metric_histograms SELECT series, project, service, env, \
         version, host, process, container, namespace, pod, name, unit, \
         CAST(labels_json::JSON AS MAP(VARCHAR, VARCHAR)), ts_ns, count, sum, \
         scale, CAST(bounds_json::JSON AS DOUBLE[]), \
         CAST(counts_json::JSON AS UBIGINT[]), zero_count_increase, \
         positive_offset, negative_offset, \
         CAST(neg_counts_json::JSON AS UBIGINT[]) \
         FROM temp.main._stage_metric_histograms",
    )?
    .execute([])?;
    conn.prepare_cached("DELETE FROM temp.main._stage_metric_histograms")?
        .execute([])?;
    Ok(inserted)
}

fn upsert_attribute_keys(conn: &Connection, attr_acc: AttrAcc) -> Result<()> {
    let mut sel_stmt = conn.prepare_cached(
        "SELECT count, examples FROM attribute_keys \
         WHERE project = ? AND service = ? AND signal = ? AND scope = ? AND key = ?",
    )?;
    let mut del_stmt = conn.prepare_cached(
        "DELETE FROM attribute_keys \
         WHERE project = ? AND service = ? AND signal = ? AND scope = ? AND key = ?",
    )?;
    let mut ins_stmt = conn.prepare_cached(
        "INSERT INTO attribute_keys VALUES (?, ?, ?, ?, ?, ?, CAST(?::JSON AS VARCHAR[]))",
    )?;
    for ((proj, svc, sig, scope, key), (add_cnt, examples)) in attr_acc {
        let mut existing_cnt: u64 = 0;
        let mut existing_ex: Vec<String> = Vec::new();
        {
            let mut rows = sel_stmt.query(duckdb::params![proj, svc, sig, scope, key])?;
            if let Some(row) = rows.next()? {
                existing_cnt = row.get::<_, u64>(0).unwrap_or(0);
                existing_ex = duck_str_vec(row.get_ref(1)?).unwrap_or_default();
            }
        }
        let total_cnt = existing_cnt.saturating_add(add_cnt);
        for ex in examples {
            if existing_ex.len() < 5 && !existing_ex.contains(&ex) {
                existing_ex.push(ex);
            }
        }
        let _ = del_stmt.execute(duckdb::params![proj, svc, sig, scope, key])?;
        let ex_json = serde_json::to_string(&existing_ex)?;
        ins_stmt.execute(duckdb::params![
            proj, svc, sig, scope, key, total_cnt, ex_json
        ])?;
    }
    Ok(())
}
