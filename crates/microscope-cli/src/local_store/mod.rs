//! Local `DuckDB` telemetry store and Microscope SQL executor.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::doc_markdown
)]

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use duckdb::{AccessMode, Config, Connection, params_from_iter, types::ValueRef};
use microscope_data::object::{MetricSeriesRecord, SpanEventRecord};
use microscope_sql::{
    ColumnType, DUCKDB_SCHEMA_SQL, Dataset, DuckParam, EvalContext, HistogramRow, Identity, Plan,
    QueryResult, Severity, SpanEvent, SpanKind, SpanStatus, Value, duckdb as sql_duckdb,
    eval_query,
};
use microscope_telemetry::normalizer::NormalizedBatch;

/// Counts of rows inserted into `LocalStore` from one `NormalizedBatch`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestCounts {
    pub logs: usize,
    pub spans: usize,
    pub metric_points: usize,
    pub histograms: usize,
    pub series: usize,
}

/// Explain output for a local DuckDB query.
#[derive(Debug, Clone)]
pub struct LocalExplain {
    pub table: String,
    pub translated_sql: String,
    pub param_types: Vec<String>,
    pub window: Option<microscope_sql::TimeWindow>,
}

const STAGE_TABLES_SQL: &str = "
CREATE TEMP TABLE IF NOT EXISTS _stage_logs (
    project VARCHAR NOT NULL,
    service VARCHAR NOT NULL,
    env VARCHAR NOT NULL,
    version VARCHAR NOT NULL,
    host VARCHAR NOT NULL,
    process VARCHAR NOT NULL,
    container VARCHAR NOT NULL,
    namespace VARCHAR NOT NULL,
    pod VARCHAR NOT NULL,
    ts_ns BIGINT NOT NULL,
    observed_ts_ns BIGINT NOT NULL,
    severity UTINYINT NOT NULL,
    body VARCHAR NOT NULL,
    event VARCHAR NOT NULL,
    trace_id VARCHAR NOT NULL,
    span_id VARCHAR NOT NULL,
    pid BIGINT NOT NULL,
    tid BIGINT NOT NULL,
    attrs_json VARCHAR NOT NULL,
    resource_json VARCHAR NOT NULL
);

CREATE TEMP TABLE IF NOT EXISTS _stage_spans (
    project VARCHAR NOT NULL,
    service VARCHAR NOT NULL,
    env VARCHAR NOT NULL,
    version VARCHAR NOT NULL,
    host VARCHAR NOT NULL,
    process VARCHAR NOT NULL,
    container VARCHAR NOT NULL,
    namespace VARCHAR NOT NULL,
    pod VARCHAR NOT NULL,
    ts_ns BIGINT NOT NULL,
    duration_ns BIGINT NOT NULL,
    name VARCHAR NOT NULL,
    kind UTINYINT NOT NULL,
    status UTINYINT NOT NULL,
    status_message VARCHAR NOT NULL,
    trace_id VARCHAR NOT NULL,
    span_id VARCHAR NOT NULL,
    parent_id VARCHAR NOT NULL,
    pid BIGINT NOT NULL,
    tid BIGINT NOT NULL,
    attrs_json VARCHAR NOT NULL,
    events_json VARCHAR NOT NULL,
    resource_json VARCHAR NOT NULL
);

CREATE TEMP TABLE IF NOT EXISTS _stage_metric_points (
    series UBIGINT NOT NULL,
    project VARCHAR NOT NULL,
    service VARCHAR NOT NULL,
    env VARCHAR NOT NULL,
    version VARCHAR NOT NULL,
    host VARCHAR NOT NULL,
    process VARCHAR NOT NULL,
    container VARCHAR NOT NULL,
    namespace VARCHAR NOT NULL,
    pod VARCHAR NOT NULL,
    name VARCHAR NOT NULL,
    kind VARCHAR NOT NULL,
    unit VARCHAR NOT NULL,
    labels_json VARCHAR NOT NULL,
    ts_ns BIGINT NOT NULL,
    value DOUBLE NOT NULL,
    increase DOUBLE NOT NULL
);

CREATE TEMP TABLE IF NOT EXISTS _stage_metric_histograms (
    series UBIGINT NOT NULL,
    project VARCHAR NOT NULL,
    service VARCHAR NOT NULL,
    env VARCHAR NOT NULL,
    version VARCHAR NOT NULL,
    host VARCHAR NOT NULL,
    process VARCHAR NOT NULL,
    container VARCHAR NOT NULL,
    namespace VARCHAR NOT NULL,
    pod VARCHAR NOT NULL,
    name VARCHAR NOT NULL,
    unit VARCHAR NOT NULL,
    labels_json VARCHAR NOT NULL,
    ts_ns BIGINT NOT NULL,
    count BIGINT NOT NULL,
    sum DOUBLE NOT NULL,
    scale TINYINT NOT NULL,
    bounds_json VARCHAR NOT NULL,
    counts_json VARCHAR NOT NULL,
    zero_count_increase UBIGINT NOT NULL,
    positive_offset INTEGER NOT NULL,
    negative_offset INTEGER NOT NULL,
    neg_counts_json VARCHAR NOT NULL
);
";

/// Handle to a local `telemetry.duckdb` database.
pub struct LocalStore {
    conn: Connection,
}

impl LocalStore {
    /// Opens (or creates) a writable local DuckDB database and initializes tables.
    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path)
            .with_context(|| format!("failed to open DuckDB at {}", path.display()))?;
        Self::configure_and_init(conn)
    }

    /// Opens an in-memory DuckDB database (for tests and ephemeral queries).
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().context("failed to open in-memory DuckDB")?;
        Self::configure_and_init(conn)
    }

    /// Opens an existing local DuckDB database in read-only mode.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        let config = Config::default()
            .access_mode(AccessMode::ReadOnly)
            .context("failed to configure read-only DuckDB")?;
        let conn = Connection::open_with_flags(path, config)
            .with_context(|| format!("failed to open read-only DuckDB at {}", path.display()))?;
        conn.execute_batch("SET threads = 2; SET memory_limit = '512MB';")
            .context("failed to set DuckDB runtime limits")?;
        Ok(Self { conn })
    }

    fn configure_and_init(conn: Connection) -> Result<Self> {
        conn.set_prepared_statement_cache_capacity(32);
        conn.execute_batch("SET threads = 2; SET memory_limit = '512MB';")
            .context("failed to set DuckDB runtime limits")?;
        conn.execute_batch(DUCKDB_SCHEMA_SQL)
            .context("failed to initialize DuckDB telemetry schema")?;
        conn.execute_batch(STAGE_TABLES_SQL)
            .context("failed to initialize DuckDB staging tables")?;
        Ok(Self { conn })
    }

    /// Returns a reference to the underlying DuckDB connection.
    #[must_use]
    pub const fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Deletes rows older than `cutoff_ns` and runs `CHECKPOINT` to reclaim internal blocks.
    pub fn prune_older_than(&self, cutoff_ns: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM logs WHERE ts_ns < ?", [cutoff_ns])?;
        self.conn
            .execute("DELETE FROM spans WHERE ts_ns < ?", [cutoff_ns])?;
        self.conn
            .execute("DELETE FROM metric_points WHERE ts_ns < ?", [cutoff_ns])?;
        self.conn
            .execute("DELETE FROM metric_histograms WHERE ts_ns < ?", [cutoff_ns])?;
        self.conn.execute_batch("CHECKPOINT")?;
        Ok(())
    }

    /// Ingests one `NormalizedBatch` from `TelemetryRuntime` into DuckDB tables
    /// and updates `metric_series` and `attribute_keys` metadata tables.
    #[allow(clippy::too_many_lines)]
    pub fn ingest_batch(
        &self,
        batch: &NormalizedBatch,
        default_host: &str,
    ) -> Result<IngestCounts> {
        type AttrAcc =
            BTreeMap<(String, String, &'static str, &'static str, String), (u64, Vec<String>)>;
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
        if batch.is_empty() {
            return Ok(IngestCounts::default());
        }
        let project = batch.project.as_deref().unwrap_or("");
        let mut counts = IngestCounts::default();

        // Accumulate attribute key occurrences across the batch:
        // (project, service, signal, scope, key) -> (count, example_values)
        let mut attr_acc: AttrAcc = BTreeMap::new();

        self.conn.execute_batch("BEGIN TRANSACTION")?;
        let res = (|| -> Result<()> {
            fn map_to_json(
                map: &BTreeMap<String, String>,
            ) -> Result<std::borrow::Cow<'static, str>> {
                if map.is_empty() {
                    Ok(std::borrow::Cow::Borrowed("{}"))
                } else {
                    Ok(std::borrow::Cow::Owned(serde_json::to_string(map)?))
                }
            }
            fn events_to_json(
                events: &[SpanEventRecord],
            ) -> Result<std::borrow::Cow<'static, str>> {
                if events.is_empty() {
                    return Ok(std::borrow::Cow::Borrowed("[]"));
                }
                let events: Vec<_> = events
                    .iter()
                    .map(|e| serde_json::json!({ "ts_ns": e.ts_ns, "name": e.name, "attrs": e.attrs }))
                    .collect();
                Ok(std::borrow::Cow::Owned(serde_json::to_string(&events)?))
            }

            if let Some(logs) = &batch.logs
                && !logs.records.is_empty()
            {
                let any_maps_batch = logs
                    .records
                    .iter()
                    .any(|r| !r.attrs.is_empty() || !r.resource.is_empty());
                {
                    let mut app =
                        self.conn
                            .appender_to_catalog_and_db("_stage_logs", "temp", "main")?;
                    for r in &logs.records {
                        let host = r
                            .resource
                            .get("host.name")
                            .map_or(default_host, String::as_str);
                        let pod = r.resource.get("k8s.pod.name").map_or("", String::as_str);
                        let trace_id = microscope_sql::interp::format_trace_id(r.trace_id);
                        let span_id = microscope_sql::interp::format_span_id(r.span_id);
                        let (attrs_json, resource_json) = if any_maps_batch {
                            record_attrs(
                                &mut attr_acc,
                                project,
                                &r.service,
                                "logs",
                                "attrs",
                                &r.attrs,
                            );
                            record_attrs(
                                &mut attr_acc,
                                project,
                                &r.service,
                                "logs",
                                "resource",
                                &r.resource,
                            );
                            (map_to_json(&r.attrs)?, map_to_json(&r.resource)?)
                        } else {
                            (
                                std::borrow::Cow::Borrowed("{}"),
                                std::borrow::Cow::Borrowed("{}"),
                            )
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
                        counts.logs += 1;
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
                self.conn.prepare_cached(insert_sql)?.execute([])?;
                self.conn
                    .prepare_cached("DELETE FROM temp.main._stage_logs")?
                    .execute([])?;
            }

            if let Some(traces) = &batch.traces
                && !traces.spans.is_empty()
            {
                {
                    let mut app =
                        self.conn
                            .appender_to_catalog_and_db("_stage_spans", "temp", "main")?;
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
                        record_attrs(
                            &mut attr_acc,
                            project,
                            &r.service,
                            "spans",
                            "attrs",
                            &r.attrs,
                        );
                        record_attrs(
                            &mut attr_acc,
                            project,
                            &r.service,
                            "spans",
                            "resource",
                            &r.resource,
                        );
                        counts.spans += 1;
                    }
                    app.flush()?;
                }
                self.conn
                    .prepare_cached(
                        "INSERT INTO spans SELECT project, service, env, version, host, process, \
                         container, namespace, pod, ts_ns, duration_ns, name, kind, status, \
                         status_message, trace_id, span_id, parent_id, pid, tid, \
                         CAST(attrs_json::JSON AS MAP(VARCHAR, VARCHAR)), \
                         CAST(events_json::JSON AS STRUCT(ts_ns BIGINT, name VARCHAR, attrs MAP(VARCHAR, VARCHAR))[]), \
                         CAST(resource_json::JSON AS MAP(VARCHAR, VARCHAR)) \
                         FROM temp.main._stage_spans",
                    )?
                    .execute([])?;
                self.conn
                    .prepare_cached("DELETE FROM temp.main._stage_spans")?
                    .execute([])?;
            }

            if let Some(metrics) = &batch.metrics {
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
                    let mut del_stmt = self
                        .conn
                        .prepare_cached("DELETE FROM metric_series WHERE series = ?")?;
                    let mut ins_stmt = self.conn.prepare_cached(
                        "INSERT INTO metric_series VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
                         CAST(?::JSON AS DOUBLE[]), CAST(?::JSON AS MAP(VARCHAR, VARCHAR)), ?, ?)",
                    )?;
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
                        record_attrs(
                            &mut attr_acc,
                            project,
                            &s.service,
                            "metrics",
                            "attrs",
                            &s.attrs,
                        );
                        record_attrs(
                            &mut attr_acc,
                            project,
                            &s.service,
                            "metrics",
                            "resource",
                            &s.resource,
                        );
                        counts.series += 1;
                    }
                }

                if !metrics.points.is_empty() {
                    {
                        let mut app = self.conn.appender_to_catalog_and_db(
                            "_stage_metric_points",
                            "temp",
                            "main",
                        )?;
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
                                None => std::borrow::Cow::Borrowed("{}"),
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
                            counts.metric_points += 1;
                        }
                        app.flush()?;
                    }
                    self.conn
                        .prepare_cached(
                            "INSERT INTO metric_points SELECT series, project, service, env, \
                             version, host, process, container, namespace, pod, name, kind, unit, \
                             CAST(labels_json::JSON AS MAP(VARCHAR, VARCHAR)), ts_ns, value, increase \
                             FROM temp.main._stage_metric_points",
                        )?
                        .execute([])?;
                    self.conn
                        .prepare_cached("DELETE FROM temp.main._stage_metric_points")?
                        .execute([])?;
                }

                if !metrics.histograms.is_empty() {
                    {
                        let mut app = self.conn.appender_to_catalog_and_db(
                            "_stage_metric_histograms",
                            "temp",
                            "main",
                        )?;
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
                                None => std::borrow::Cow::Borrowed("{}"),
                            };
                            let bounds_json = serde_json::to_string(&h.bounds)?;
                            let counts_json = serde_json::to_string(&h.counts_increase)?;
                            let neg_counts_json =
                                serde_json::to_string(&h.negative_counts_increase)?;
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
                            counts.histograms += 1;
                        }
                        app.flush()?;
                    }
                    self.conn
                        .prepare_cached(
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
                    self.conn
                        .prepare_cached("DELETE FROM temp.main._stage_metric_histograms")?
                        .execute([])?;
                }
            }

            if !attr_acc.is_empty() {
                let mut sel_stmt = self.conn.prepare_cached(
                    "SELECT count, examples FROM attribute_keys \
                     WHERE project = ? AND service = ? AND signal = ? AND scope = ? AND key = ?",
                )?;
                let mut del_stmt = self.conn.prepare_cached(
                    "DELETE FROM attribute_keys \
                     WHERE project = ? AND service = ? AND signal = ? AND scope = ? AND key = ?",
                )?;
                let mut ins_stmt = self.conn.prepare_cached(
                    "INSERT INTO attribute_keys VALUES (?, ?, ?, ?, ?, ?, CAST(?::JSON AS VARCHAR[]))",
                )?;
                for ((proj, svc, sig, scope, key), (add_cnt, examples)) in attr_acc {
                    let mut existing_cnt: u64 = 0;
                    let mut existing_ex: Vec<String> = Vec::new();
                    {
                        let mut rows =
                            sel_stmt.query(duckdb::params![proj, svc, sig, scope, key])?;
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
            }
            Ok(())
        })();

        match res {
            Ok(()) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(counts)
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    /// Returns `(min_ts_ns, max_ts_ns)` across all stored telemetry tables, or `None` if empty.
    pub fn time_bounds(&self) -> Result<Option<(i64, i64)>> {
        let mut min_ts = i64::MAX;
        let mut max_ts = i64::MIN;
        for tbl in ["logs", "spans", "metric_points", "metric_histograms"] {
            let sql = format!("SELECT MIN(ts_ns), MAX(ts_ns) FROM {tbl}");
            let mut stmt = self.conn.prepare(&sql)?;
            let mut rows = stmt.query([])?;
            if let Some(row) = rows.next()? {
                let lo: Option<i64> = row.get(0).ok();
                let hi: Option<i64> = row.get(1).ok();
                if let (Some(lo), Some(hi)) = (lo, hi) {
                    min_ts = min_ts.min(lo);
                    max_ts = max_ts.max(hi);
                }
            }
        }
        if min_ts == i64::MAX || max_ts == i64::MIN {
            Ok(None)
        } else {
            Ok(Some((min_ts, max_ts)))
        }
    }

    /// Enforces `--retain` cap on the active `telemetry.duckdb`: when the file
    /// reaches 80% of `retain_bytes`, deletes the oldest 10% time slice and
    /// runs `CHECKPOINT` so internal blocks are reused.
    pub fn enforce_retention(&self, db_path: &Path, retain_bytes: u64) -> Result<bool> {
        if retain_bytes == 0 {
            return Ok(false);
        }
        let Ok(meta) = std::fs::metadata(db_path) else {
            return Ok(false);
        };
        let threshold = retain_bytes.saturating_mul(8) / 10;
        if meta.len() < threshold {
            return Ok(false);
        }

        let Some((min_ts, max_ts)) = self.time_bounds()? else {
            return Ok(false);
        };
        if min_ts >= max_ts {
            return Ok(false);
        }
        let span = max_ts.saturating_sub(min_ts);
        let cutoff = min_ts.saturating_add((span / 10).max(1));
        self.prune_older_than(cutoff)?;
        Ok(true)
    }

    /// Explains how a planned Microscope SQL query translates to DuckDB SQL.
    pub fn explain_plan(&self, plan: &Plan) -> Result<LocalExplain> {
        let translated = sql_duckdb::translate(plan).map_err(|e| anyhow::anyhow!("{e}"))?;
        let param_types = translated
            .params
            .iter()
            .map(|p| match p {
                DuckParam::String(_) => "string".to_owned(),
                DuckParam::Int(_) => "int".to_owned(),
                DuckParam::Float(_) => "float".to_owned(),
                DuckParam::Bool(_) => "bool".to_owned(),
            })
            .collect();
        Ok(LocalExplain {
            table: plan.checked.query.from.as_str().to_owned(),
            translated_sql: translated.sql,
            param_types,
            window: translated.window,
        })
    }

    /// Executes a planned Microscope SQL query against this DuckDB database.
    pub fn execute_plan(&self, plan: &Plan) -> Result<QueryResult> {
        let translated = sql_duckdb::translate(plan).map_err(|e| anyhow::anyhow!("{e}"))?;

        // Enforce gauge guard before executing rate()/increase() queries.
        if let Some(ref check) = translated.gauge_check {
            let mut stmt = self.conn.prepare(&check.sql)?;
            let params: Vec<duckdb::types::Value> =
                check.params.iter().map(to_duck_value).collect();
            let mut rows = stmt.query(params_from_iter(params))?;
            if let Some(row) = rows.next()? {
                let metric: String = row.get(0)?;
                bail!(
                    "rate()/increase() cannot be applied to gauge metric '{metric}'; \
                     use avg(value) or last(value) instead"
                );
            }
        }

        if translated.histogram_post_eval {
            return self.execute_histogram_post_eval(plan, &translated);
        }

        let mut stmt = self
            .conn
            .prepare(&translated.sql)
            .with_context(|| format!("DuckDB prepare failed for SQL: {}", translated.sql))?;
        let params: Vec<duckdb::types::Value> =
            translated.params.iter().map(to_duck_value).collect();
        let mut duck_rows = stmt.query(params_from_iter(params))?;

        let mut out_rows = Vec::new();
        while let Some(row) = duck_rows.next()? {
            let mut values = Vec::with_capacity(translated.columns.len());
            for (idx, col) in translated.columns.iter().enumerate() {
                let raw = row.get_ref(idx)?;
                values.push(from_duck_value(raw, col.ty)?);
            }
            out_rows.push(values);
        }

        Ok(QueryResult {
            columns: translated.columns,
            rows: out_rows,
            window: translated.window,
        })
    }

    fn execute_histogram_post_eval(
        &self,
        plan: &Plan,
        translated: &sql_duckdb::DuckQuery,
    ) -> Result<QueryResult> {
        let mut stmt = self.conn.prepare(&translated.sql)?;
        let params: Vec<duckdb::types::Value> =
            translated.params.iter().map(to_duck_value).collect();
        let mut duck_rows = stmt.query(params_from_iter(params))?;
        let mut ds = Dataset::default();
        while let Some(row) = duck_rows.next()? {
            let labels = duck_map(row.get_ref(11)?.to_owned())?;
            let bounds = duck_f64_vec(row.get_ref(16)?)?;
            let counts_increase = duck_u64_vec(row.get_ref(17)?)?;
            let negative_counts_increase = duck_u64_vec(row.get_ref(21)?)?;
            ds.histograms.push(HistogramRow {
                id: Identity {
                    project: row.get(0)?,
                    service: row.get(1)?,
                    env: row.get(2)?,
                    version: row.get(3)?,
                    host: row.get(4)?,
                    process: row.get(5)?,
                    container: row.get(6)?,
                    namespace: row.get(7)?,
                    pod: row.get(8)?,
                },
                name: row.get(9)?,
                unit: row.get(10)?,
                labels,
                ts_ns: row.get(12)?,
                count: row.get(13)?,
                sum: row.get(14)?,
                scale: row.get(15)?,
                bounds,
                counts_increase,
                zero_count_increase: row.get(18)?,
                positive_offset: row.get(19)?,
                negative_offset: row.get(20)?,
                negative_counts_increase,
            });
        }
        eval_query(
            &plan.checked.query,
            &ds,
            EvalContext {
                now_ns: plan.now_ns,
                window: plan.window,
            },
        )
        .map_err(|e| anyhow::anyhow!("{e}"))
    }
}

/// Computes total byte size of a directory tree (best-effort, non-recursive symlink-safe).
fn dir_size_bytes(path: &Path) -> u64 {
    let mut total: u64 = 0;
    let Ok(rd) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in rd.flatten() {
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if meta.is_file() {
            total = total.saturating_add(meta.len());
        } else if meta.is_dir() {
            total = total.saturating_add(dir_size_bytes(&entry.path()));
        }
    }
    total
}

/// Prunes the oldest finished run directories under `runs_dir` whenever their
/// combined disk usage exceeds `retain_bytes`. Never deletes `active_run_dir` or
/// any run whose `query.sock` is still present.
pub fn prune_old_runs(
    runs_dir: &Path,
    retain_bytes: u64,
    active_run_dir: Option<&Path>,
) -> Result<usize> {
    if retain_bytes == 0 || !runs_dir.is_dir() {
        return Ok(0);
    }
    let mut runs: Vec<(std::time::SystemTime, u64, std::path::PathBuf, bool)> = Vec::new();
    let mut total_bytes: u64 = 0;
    for entry in std::fs::read_dir(runs_dir)?.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let size = dir_size_bytes(&path);
        total_bytes = total_bytes.saturating_add(size);
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let is_active =
            active_run_dir.is_some_and(|a| a == path) || path.join("query.sock").exists();
        runs.push((modified, size, path, is_active));
    }
    if total_bytes <= retain_bytes {
        return Ok(0);
    }
    runs.sort_by_key(|(modified, _, _, _)| *modified);
    let mut removed = 0usize;
    for (_, size, path, is_active) in runs {
        if total_bytes <= retain_bytes {
            break;
        }
        if is_active {
            continue;
        }
        if std::fs::remove_dir_all(&path).is_ok() {
            total_bytes = total_bytes.saturating_sub(size);
            removed += 1;
        }
    }
    Ok(removed)
}

fn to_duck_value(p: &DuckParam) -> duckdb::types::Value {
    match p {
        DuckParam::String(s) => duckdb::types::Value::Text(s.clone()),
        DuckParam::Int(i) => duckdb::types::Value::BigInt(*i),
        DuckParam::Float(f) => duckdb::types::Value::Double(*f),
        DuckParam::Bool(b) => duckdb::types::Value::Boolean(*b),
    }
}

fn duck_val_to_i64(v: ValueRef<'_>) -> Result<i64> {
    match v {
        ValueRef::TinyInt(n) => Ok(i64::from(n)),
        ValueRef::SmallInt(n) => Ok(i64::from(n)),
        ValueRef::Int(n) => Ok(i64::from(n)),
        ValueRef::BigInt(n) => Ok(n),
        ValueRef::HugeInt(n) => Ok(i64::try_from(n).unwrap_or(i64::MAX)),
        ValueRef::UTinyInt(n) => Ok(i64::from(n)),
        ValueRef::USmallInt(n) => Ok(i64::from(n)),
        ValueRef::UInt(n) => Ok(i64::from(n)),
        ValueRef::UBigInt(n) => Ok(i64::try_from(n).unwrap_or(i64::MAX)),
        ValueRef::Float(f) => Ok(f.round() as i64),
        ValueRef::Double(f) => Ok(f.round() as i64),
        other => bail!("unexpected DuckDB integer value: {other:?}"),
    }
}

fn duck_val_to_f64(v: ValueRef<'_>) -> Result<f64> {
    match v {
        ValueRef::Float(f) => Ok(f64::from(f)),
        ValueRef::Double(f) => Ok(f),
        ValueRef::TinyInt(n) => Ok(f64::from(n)),
        ValueRef::SmallInt(n) => Ok(f64::from(n)),
        ValueRef::Int(n) => Ok(f64::from(n)),
        ValueRef::BigInt(n) => Ok(n as f64),
        ValueRef::HugeInt(n) => Ok(n as f64),
        ValueRef::UTinyInt(n) => Ok(f64::from(n)),
        ValueRef::USmallInt(n) => Ok(f64::from(n)),
        ValueRef::UInt(n) => Ok(f64::from(n)),
        ValueRef::UBigInt(n) => Ok(n as f64),
        ValueRef::Decimal(d) => Ok(d.to_string().parse::<f64>().unwrap_or(0.0)),
        other => bail!("unexpected DuckDB float value: {other:?}"),
    }
}

fn from_duck_value(raw: ValueRef<'_>, ty: ColumnType) -> Result<Value> {
    if matches!(raw, ValueRef::Null) {
        return Ok(Value::Null);
    }
    match ty {
        ColumnType::Timestamp => Ok(Value::Timestamp(duck_val_to_i64(raw)?)),
        ColumnType::Duration => Ok(Value::Duration(duck_val_to_i64(raw)?)),
        ColumnType::Int => Ok(Value::Int(duck_val_to_i64(raw)?)),
        ColumnType::Float => Ok(Value::Float(duck_val_to_f64(raw)?)),
        ColumnType::Bool => match raw {
            ValueRef::Boolean(b) => Ok(Value::Bool(b)),
            other => bail!("expected bool, got {other:?}"),
        },
        ColumnType::Severity => {
            let n = u8::try_from(duck_val_to_i64(raw)?.clamp(0, 24)).unwrap_or(0);
            Ok(Value::String(Severity::from_number(n).as_str().to_owned()))
        }
        ColumnType::SpanKind => {
            let n = u8::try_from(duck_val_to_i64(raw)?.clamp(0, 255)).unwrap_or(0);
            Ok(Value::String(SpanKind::from_u8(n).as_str().to_owned()))
        }
        ColumnType::SpanStatus => {
            let n = u8::try_from(duck_val_to_i64(raw)?.clamp(0, 255)).unwrap_or(0);
            Ok(Value::String(SpanStatus::from_u8(n).as_str().to_owned()))
        }
        ColumnType::StringList => Ok(Value::StringList(duck_str_vec(raw)?)),
        ColumnType::Map => Ok(Value::Map(duck_map(raw.to_owned())?)),
        ColumnType::Events => Ok(Value::Events(duck_events(raw)?)),
        _ => match raw {
            ValueRef::Text(bytes) => Ok(Value::String(
                std::str::from_utf8(bytes)
                    .context("non-UTF-8 string from DuckDB")?
                    .to_owned(),
            )),
            other => Ok(Value::String(format!("{other:?}"))),
        },
    }
}

fn duck_str_vec(raw: ValueRef<'_>) -> Result<Vec<String>> {
    match raw.to_owned() {
        duckdb::types::Value::List(items) => items
            .into_iter()
            .map(|item| match item {
                duckdb::types::Value::Text(s) => Ok(s),
                other => bail!("expected text element in list, got {other:?}"),
            })
            .collect(),
        other => bail!("expected list, got {other:?}"),
    }
}

fn duck_f64_vec(raw: ValueRef<'_>) -> Result<Vec<f64>> {
    match raw.to_owned() {
        duckdb::types::Value::List(items) => items
            .into_iter()
            .map(|item| match item {
                duckdb::types::Value::Double(f) => Ok(f),
                duckdb::types::Value::Float(f) => Ok(f64::from(f)),
                other => bail!("expected double element in list, got {other:?}"),
            })
            .collect(),
        other => bail!("expected list, got {other:?}"),
    }
}

fn duck_u64_vec(raw: ValueRef<'_>) -> Result<Vec<u64>> {
    match raw.to_owned() {
        duckdb::types::Value::List(items) => items
            .into_iter()
            .map(|item| match item {
                duckdb::types::Value::UBigInt(n) => Ok(n),
                duckdb::types::Value::BigInt(n) => Ok(u64::try_from(n).unwrap_or(0)),
                other => bail!("expected ubigint element in list, got {other:?}"),
            })
            .collect(),
        other => bail!("expected list, got {other:?}"),
    }
}

fn duck_map(raw: duckdb::types::Value) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    match raw {
        duckdb::types::Value::Map(map) => {
            for (k, v) in map.iter() {
                if let (duckdb::types::Value::Text(ks), duckdb::types::Value::Text(vs)) = (k, v) {
                    out.insert(ks.clone(), vs.clone());
                }
            }
            Ok(out)
        }
        other => bail!("expected map, got {other:?}"),
    }
}

fn duck_events(raw: ValueRef<'_>) -> Result<Vec<SpanEvent>> {
    use duckdb::types::Value as Duck;

    let Duck::List(items) = raw.to_owned() else {
        bail!("expected a list of events, got {raw:?}");
    };
    items
        .into_iter()
        .map(|item| {
            let Duck::Struct(fields) = item else {
                bail!("expected an event, got {item:?}");
            };
            let field = |name: &str| {
                fields
                    .get(&name.to_owned())
                    .cloned()
                    .with_context(|| format!("event has no {name}"))
            };
            let (Duck::BigInt(ts_ns), Duck::Text(name)) = (field("ts_ns")?, field("name")?) else {
                bail!("malformed event: {fields:?}");
            };
            Ok(SpanEvent {
                ts_ns,
                name,
                attrs: duck_map(field("attrs")?)?,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
