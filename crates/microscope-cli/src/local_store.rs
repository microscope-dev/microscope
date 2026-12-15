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
use microscope_agent::telemetry::normalizer::NormalizedBatch;
use microscope_data::object::MetricSeriesRecord;
use microscope_sql::{
    ColumnType, DUCKDB_SCHEMA_SQL, Dataset, DuckParam, EvalContext, HistogramRow, Identity, Plan,
    QueryResult, Severity, SpanKind, SpanStatus, Value, duckdb as sql_duckdb, eval_query,
};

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
        conn.execute_batch("SET threads = 2; SET memory_limit = '512MB';")
            .context("failed to set DuckDB runtime limits")?;
        conn.execute_batch(DUCKDB_SCHEMA_SQL)
            .context("failed to initialize DuckDB telemetry schema")?;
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
            const BATCH_CHUNK: usize = 256;
            fn build_multi_insert(table: &str, row_tpl: &str, n: usize) -> String {
                let mut sql = String::with_capacity(24 + table.len() + n * (row_tpl.len() + 2));
                sql.push_str("INSERT INTO ");
                sql.push_str(table);
                sql.push_str(" VALUES ");
                for i in 0..n {
                    if i > 0 {
                        sql.push(',');
                    }
                    sql.push_str(row_tpl);
                }
                sql
            }
            fn map_to_json(map: &BTreeMap<String, String>) -> Result<String> {
                if map.is_empty() {
                    Ok("{}".to_owned())
                } else {
                    Ok(serde_json::to_string(map)?)
                }
            }

            if let Some(logs) = &batch.logs
                && !logs.records.is_empty()
            {
                const LOG_CHUNK: usize = 128;
                const LOG_TPL_FULL: &str = "(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,CAST(?::JSON AS MAP(VARCHAR,VARCHAR)),CAST(?::JSON AS MAP(VARCHAR,VARCHAR)))";
                const LOG_TPL_NOMAPS: &str = "(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,MAP{},MAP{})";

                let any_maps_batch = logs
                    .records
                    .iter()
                    .any(|r| !r.attrs.is_empty() || !r.resource.is_empty());
                let tpl = if any_maps_batch {
                    LOG_TPL_FULL
                } else {
                    LOG_TPL_NOMAPS
                };
                let full_sql = (logs.records.len() >= LOG_CHUNK)
                    .then(|| build_multi_insert("logs", tpl, LOG_CHUNK));
                let mut full_stmt = match &full_sql {
                    Some(sql) => Some(self.conn.prepare(sql)?),
                    None => None,
                };
                let mut params: Vec<duckdb::types::Value> = Vec::with_capacity(LOG_CHUNK * 20);
                for chunk in logs.records.chunks(LOG_CHUNK) {
                    params.clear();
                    for r in chunk {
                        let host = r
                            .resource
                            .get("host.name")
                            .map_or(default_host, String::as_str);
                        let pod = r.resource.get("k8s.pod.name").map_or("", String::as_str);
                        params.push(duckdb::types::Value::Text(project.to_owned()));
                        params.push(duckdb::types::Value::Text(r.service.clone()));
                        params.push(duckdb::types::Value::Text(r.env.clone()));
                        params.push(duckdb::types::Value::Text(r.version.clone()));
                        params.push(duckdb::types::Value::Text(host.to_owned()));
                        params.push(duckdb::types::Value::Text(r.process.clone()));
                        params.push(duckdb::types::Value::Text(r.container.clone()));
                        params.push(duckdb::types::Value::Text(r.namespace.clone()));
                        params.push(duckdb::types::Value::Text(pod.to_owned()));
                        params.push(duckdb::types::Value::BigInt(r.ts_ns));
                        params.push(duckdb::types::Value::BigInt(r.observed_ts_ns));
                        params.push(duckdb::types::Value::UTinyInt(r.severity));
                        params.push(duckdb::types::Value::Text(r.body.clone()));
                        params.push(duckdb::types::Value::Text(r.event.clone()));
                        params.push(duckdb::types::Value::Text(
                            microscope_sql::interp::format_trace_id(r.trace_id),
                        ));
                        params.push(duckdb::types::Value::Text(
                            microscope_sql::interp::format_span_id(r.span_id),
                        ));
                        params.push(duckdb::types::Value::UInt(r.pid));
                        params.push(duckdb::types::Value::UInt(r.tid));
                        if any_maps_batch {
                            params.push(duckdb::types::Value::Text(map_to_json(&r.attrs)?));
                            params.push(duckdb::types::Value::Text(map_to_json(&r.resource)?));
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
                        }
                        counts.logs += 1;
                    }
                    if chunk.len() == LOG_CHUNK
                        && let Some(stmt) = &mut full_stmt
                    {
                        stmt.execute(params_from_iter(params.iter()))?;
                    } else {
                        let sql = build_multi_insert("logs", tpl, chunk.len());
                        let mut stmt = self.conn.prepare(&sql)?;
                        stmt.execute(params_from_iter(params.iter()))?;
                    }
                }
            }

            if let Some(traces) = &batch.traces
                && !traces.spans.is_empty()
            {
                const SPAN_TPL: &str = "(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,CAST(?::JSON AS MAP(VARCHAR,VARCHAR)),CAST(?::JSON AS MAP(VARCHAR,VARCHAR)))";
                let full_sql = (traces.spans.len() >= BATCH_CHUNK)
                    .then(|| build_multi_insert("spans", SPAN_TPL, BATCH_CHUNK));
                let mut full_stmt = match &full_sql {
                    Some(sql) => Some(self.conn.prepare(sql)?),
                    None => None,
                };
                let mut params: Vec<duckdb::types::Value> = Vec::with_capacity(BATCH_CHUNK * 22);
                for chunk in traces.spans.chunks(BATCH_CHUNK) {
                    params.clear();
                    for r in chunk {
                        let host = r
                            .resource
                            .get("host.name")
                            .map_or(default_host, String::as_str);
                        let pod = r.resource.get("k8s.pod.name").map_or("", String::as_str);
                        params.push(duckdb::types::Value::Text(project.to_owned()));
                        params.push(duckdb::types::Value::Text(r.service.clone()));
                        params.push(duckdb::types::Value::Text(r.env.clone()));
                        params.push(duckdb::types::Value::Text(r.version.clone()));
                        params.push(duckdb::types::Value::Text(host.to_owned()));
                        params.push(duckdb::types::Value::Text(r.process.clone()));
                        params.push(duckdb::types::Value::Text(r.container.clone()));
                        params.push(duckdb::types::Value::Text(r.namespace.clone()));
                        params.push(duckdb::types::Value::Text(pod.to_owned()));
                        params.push(duckdb::types::Value::BigInt(r.ts_ns));
                        params.push(duckdb::types::Value::BigInt(
                            i64::try_from(r.duration_ns).unwrap_or(i64::MAX),
                        ));
                        params.push(duckdb::types::Value::Text(r.name.clone()));
                        params.push(duckdb::types::Value::UTinyInt(r.kind));
                        params.push(duckdb::types::Value::UTinyInt(r.status));
                        params.push(duckdb::types::Value::Text(r.status_message.clone()));
                        params.push(duckdb::types::Value::Text(
                            microscope_sql::interp::format_trace_id(r.trace_id),
                        ));
                        params.push(duckdb::types::Value::Text(
                            microscope_sql::interp::format_span_id(r.span_id),
                        ));
                        params.push(duckdb::types::Value::Text(
                            microscope_sql::interp::format_span_id(r.parent_span_id),
                        ));
                        params.push(duckdb::types::Value::UInt(r.pid));
                        params.push(duckdb::types::Value::UInt(r.tid));
                        params.push(duckdb::types::Value::Text(map_to_json(&r.attrs)?));
                        params.push(duckdb::types::Value::Text(map_to_json(&r.resource)?));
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
                    if chunk.len() == BATCH_CHUNK
                        && let Some(stmt) = &mut full_stmt
                    {
                        stmt.execute(params_from_iter(params.iter()))?;
                    } else {
                        let sql = build_multi_insert("spans", SPAN_TPL, chunk.len());
                        let mut stmt = self.conn.prepare(&sql)?;
                        stmt.execute(params_from_iter(params.iter()))?;
                    }
                }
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
                        .prepare("DELETE FROM metric_series WHERE series = ?")?;
                    let mut ins_stmt = self.conn.prepare(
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
                    const PT_TPL: &str =
                        "(?,?,?,?,?,?,?,?,?,?,?,?,?,CAST(?::JSON AS MAP(VARCHAR,VARCHAR)),?,?,?)";
                    let full_sql = (metrics.points.len() >= BATCH_CHUNK)
                        .then(|| build_multi_insert("metric_points", PT_TPL, BATCH_CHUNK));
                    let mut full_stmt = match &full_sql {
                        Some(sql) => Some(self.conn.prepare(sql)?),
                        None => None,
                    };
                    let mut params: Vec<duckdb::types::Value> =
                        Vec::with_capacity(BATCH_CHUNK * 17);
                    for chunk in metrics.points.chunks(BATCH_CHUNK) {
                        params.clear();
                        for p in chunk {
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
                                None => "{}".to_owned(),
                            };
                            let ts_ns = p.ts_ms.saturating_mul(1_000_000);
                            params.push(duckdb::types::Value::UBigInt(p.series));
                            params.push(duckdb::types::Value::Text(project.to_owned()));
                            params.push(duckdb::types::Value::Text(service.to_owned()));
                            params.push(duckdb::types::Value::Text(env.to_owned()));
                            params.push(duckdb::types::Value::Text(version.to_owned()));
                            params.push(duckdb::types::Value::Text(host.to_owned()));
                            params.push(duckdb::types::Value::Text(process.to_owned()));
                            params.push(duckdb::types::Value::Text(container.to_owned()));
                            params.push(duckdb::types::Value::Text(namespace.to_owned()));
                            params.push(duckdb::types::Value::Text(pod.to_owned()));
                            params.push(duckdb::types::Value::Text(p.metric.clone()));
                            params.push(duckdb::types::Value::Text(kind.to_owned()));
                            params.push(duckdb::types::Value::Text(unit.to_owned()));
                            params.push(duckdb::types::Value::Text(labels_json));
                            params.push(duckdb::types::Value::BigInt(ts_ns));
                            params.push(duckdb::types::Value::Double(p.value));
                            params.push(duckdb::types::Value::Double(p.increase));
                            counts.metric_points += 1;
                        }
                        if chunk.len() == BATCH_CHUNK
                            && let Some(stmt) = &mut full_stmt
                        {
                            stmt.execute(params_from_iter(params.iter()))?;
                        } else {
                            let sql = build_multi_insert("metric_points", PT_TPL, chunk.len());
                            let mut stmt = self.conn.prepare(&sql)?;
                            stmt.execute(params_from_iter(params.iter()))?;
                        }
                    }
                }

                if !metrics.histograms.is_empty() {
                    let mut stmt = self.conn.prepare(
                        "INSERT INTO metric_histograms VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
                         CAST(?::JSON AS MAP(VARCHAR, VARCHAR)), ?, ?, ?, ?, \
                         CAST(?::JSON AS DOUBLE[]), CAST(?::JSON AS UBIGINT[]), ?, ?, ?, \
                         CAST(?::JSON AS UBIGINT[]))",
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
                            Some(r) => serde_json::to_string(&r.attrs)?,
                            None => "{}".to_owned(),
                        };
                        let bounds_json = serde_json::to_string(&h.bounds)?;
                        let counts_json = serde_json::to_string(&h.counts_increase)?;
                        let neg_counts_json = serde_json::to_string(&h.negative_counts_increase)?;
                        let ts_ns = h.ts_ms.saturating_mul(1_000_000);
                        stmt.execute(duckdb::params![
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
                            h.metric,
                            unit,
                            labels_json,
                            ts_ns,
                            h.count_increase,
                            h.sum_increase,
                            h.scale,
                            bounds_json,
                            counts_json,
                            h.zero_count_increase,
                            h.positive_offset,
                            h.negative_offset,
                            neg_counts_json,
                        ])?;
                        counts.histograms += 1;
                    }
                }
            }

            if !attr_acc.is_empty() {
                let mut sel_stmt = self.conn.prepare(
                    "SELECT count, examples FROM attribute_keys \
                     WHERE project = ? AND service = ? AND signal = ? AND scope = ? AND key = ?",
                )?;
                let mut del_stmt = self.conn.prepare(
                    "DELETE FROM attribute_keys \
                     WHERE project = ? AND service = ? AND signal = ? AND scope = ? AND key = ?",
                )?;
                let mut ins_stmt = self.conn.prepare(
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
        if min_ts >= max_ts || min_ts == i64::MAX {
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
            let labels = duck_map_to_btree(row.get_ref(11)?)?;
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

fn duck_map_to_btree(raw: ValueRef<'_>) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    match raw.to_owned() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use microscope_data::object::{
        LogRecord, LogsChunk, MetricHistogramRecord, MetricPointRecord, MetricsChunk, SpanRecord,
        TelemetryMeta, TracesChunk,
    };
    use microscope_sql::{
        AttrScope, AttributeRow, CATALOG_QUERIES, Interval, LogRow, MetricRow, PlanOptions,
        SeriesRow, SignalKind, SpanRow, check, parse, plan, quantile::EXPLICIT_HISTOGRAM_SCALE,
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

    #[allow(clippy::too_many_lines)]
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
            events: Vec::new(),
            links: Vec::new(),
        });

        let make_series =
            |id: u64,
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
    #[allow(clippy::too_many_lines)]
    fn dataset_from_batch(batch: &NormalizedBatch) -> Dataset {
        type AttrAcc =
            BTreeMap<(String, String, SignalKind, AttrScope, String), (u64, Vec<String>)>;
        let project = batch.project.as_deref().unwrap_or("");
        let mut ds = Dataset::default();
        let mut attrs: AttrAcc = BTreeMap::new();
        let mut record_map = |service: &str,
                              signal: SignalKind,
                              scope: AttrScope,
                              map: &BTreeMap<String, String>| {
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
            let actual = store.execute_plan(&planned).unwrap_or_else(|e| {
                panic!("gen #{} DuckDB failed: {e}\nSQL: {}", gq.index, gq.sql)
            });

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
    #[ignore = "stress: 100k differential queries run under just stress"]
    fn duckdb_matches_interpreter_on_100k_generated_queries() {
        run_differential_batch(0x5712_E550, 100_000);
    }
}
