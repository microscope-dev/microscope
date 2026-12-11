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
use microscope_sql::{
    AttributeRow, ColumnType, DUCKDB_SCHEMA_SQL, Dataset, DuckParam, EvalContext, HistogramRow,
    Identity, LogRow, MetricRow, Plan, QueryResult, SeriesRow, Severity, SpanKind, SpanRow,
    SpanStatus, Value, duckdb as sql_duckdb, eval_query,
};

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

    /// Inserts a full `Dataset` inside one transaction (used by tests and batch writers).
    pub fn insert_dataset(&self, ds: &Dataset) -> Result<()> {
        self.conn.execute_batch("BEGIN TRANSACTION")?;
        let res = (|| -> Result<()> {
            self.insert_logs(&ds.logs)?;
            self.insert_spans(&ds.spans)?;
            self.insert_metrics(&ds.metrics)?;
            self.insert_histograms(&ds.histograms)?;
            self.insert_series(&ds.series)?;
            self.insert_attributes(&ds.attributes)?;
            Ok(())
        })();
        match res {
            Ok(()) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(())
            }
            Err(err) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(err)
            }
        }
    }

    pub fn insert_logs(&self, rows: &[LogRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut stmt = self.conn.prepare(
            "INSERT INTO logs VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
             CAST(?::JSON AS MAP(VARCHAR, VARCHAR)), CAST(?::JSON AS MAP(VARCHAR, VARCHAR)))",
        )?;
        for r in rows {
            let attrs_json = serde_json::to_string(&r.attrs)?;
            let resource_json = serde_json::to_string(&r.resource)?;
            stmt.execute(duckdb::params![
                r.id.project,
                r.id.service,
                r.id.env,
                r.id.version,
                r.id.host,
                r.id.process,
                r.id.container,
                r.id.namespace,
                r.id.pod,
                r.ts_ns,
                r.observed_ts_ns,
                r.severity,
                r.body,
                r.event,
                microscope_sql::interp::format_trace_id(r.trace_id),
                microscope_sql::interp::format_span_id(r.span_id),
                r.pid,
                r.tid,
                attrs_json,
                resource_json,
            ])?;
        }
        Ok(())
    }

    pub fn insert_spans(&self, rows: &[SpanRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut stmt = self.conn.prepare(
            "INSERT INTO spans VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
             CAST(?::JSON AS MAP(VARCHAR, VARCHAR)), CAST(?::JSON AS MAP(VARCHAR, VARCHAR)))",
        )?;
        for r in rows {
            let attrs_json = serde_json::to_string(&r.attrs)?;
            let resource_json = serde_json::to_string(&r.resource)?;
            stmt.execute(duckdb::params![
                r.id.project,
                r.id.service,
                r.id.env,
                r.id.version,
                r.id.host,
                r.id.process,
                r.id.container,
                r.id.namespace,
                r.id.pod,
                r.ts_ns,
                r.duration_ns,
                r.name,
                r.kind,
                r.status,
                r.status_message,
                microscope_sql::interp::format_trace_id(r.trace_id),
                microscope_sql::interp::format_span_id(r.span_id),
                microscope_sql::interp::format_span_id(r.parent_id),
                r.pid,
                r.tid,
                attrs_json,
                resource_json,
            ])?;
        }
        Ok(())
    }

    pub fn insert_metrics(&self, rows: &[MetricRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut stmt = self.conn.prepare(
            "INSERT INTO metric_points VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
             CAST(?::JSON AS MAP(VARCHAR, VARCHAR)), ?, ?, ?)",
        )?;
        for (i, r) in rows.iter().enumerate() {
            let labels_json = serde_json::to_string(&r.labels)?;
            let series = (i as u64).wrapping_add(1);
            stmt.execute(duckdb::params![
                series,
                r.id.project,
                r.id.service,
                r.id.env,
                r.id.version,
                r.id.host,
                r.id.process,
                r.id.container,
                r.id.namespace,
                r.id.pod,
                r.name,
                r.kind,
                r.unit,
                labels_json,
                r.ts_ns,
                r.value,
                r.increase,
            ])?;
        }
        Ok(())
    }

    pub fn insert_histograms(&self, rows: &[HistogramRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut stmt = self.conn.prepare(
            "INSERT INTO metric_histograms VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
             CAST(?::JSON AS MAP(VARCHAR, VARCHAR)), ?, ?, ?, ?, \
             CAST(?::JSON AS DOUBLE[]), CAST(?::JSON AS UBIGINT[]), ?, ?, ?, \
             CAST(?::JSON AS UBIGINT[]))",
        )?;
        for (i, r) in rows.iter().enumerate() {
            let labels_json = serde_json::to_string(&r.labels)?;
            let bounds_json = serde_json::to_string(&r.bounds)?;
            let counts_json = serde_json::to_string(&r.counts_increase)?;
            let neg_counts_json = serde_json::to_string(&r.negative_counts_increase)?;
            let series = (i as u64).wrapping_add(1);
            stmt.execute(duckdb::params![
                series,
                r.id.project,
                r.id.service,
                r.id.env,
                r.id.version,
                r.id.host,
                r.id.process,
                r.id.container,
                r.id.namespace,
                r.id.pod,
                r.name,
                r.unit,
                labels_json,
                r.ts_ns,
                r.count,
                r.sum,
                r.scale,
                bounds_json,
                counts_json,
                r.zero_count_increase,
                r.positive_offset,
                r.negative_offset,
                neg_counts_json,
            ])?;
        }
        Ok(())
    }

    pub fn insert_series(&self, rows: &[SeriesRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut stmt = self.conn.prepare(
            "INSERT INTO metric_series VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, \
             CAST('[]'::JSON AS DOUBLE[]), CAST(?::JSON AS MAP(VARCHAR, VARCHAR)), ?, ?)",
        )?;
        for (i, r) in rows.iter().enumerate() {
            let labels_json = serde_json::to_string(&r.labels)?;
            let series = (i as u64).wrapping_add(1);
            stmt.execute(duckdb::params![
                series,
                r.id.project,
                r.id.service,
                r.id.env,
                r.id.version,
                r.id.host,
                r.id.process,
                r.id.container,
                r.id.namespace,
                r.id.pod,
                r.name,
                r.kind,
                r.unit,
                labels_json,
                r.first_seen_ns,
                r.last_seen_ns,
            ])?;
        }
        Ok(())
    }

    pub fn insert_attributes(&self, rows: &[AttributeRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut stmt = self.conn.prepare(
            "INSERT INTO attribute_keys VALUES (?, ?, ?, ?, ?, ?, CAST(?::JSON AS VARCHAR[]))",
        )?;
        for r in rows {
            let examples_json = serde_json::to_string(&r.examples)?;
            stmt.execute(duckdb::params![
                r.project,
                r.service,
                r.signal.as_str(),
                r.scope.as_str(),
                r.key,
                r.count,
                examples_json,
            ])?;
        }
        Ok(())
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
    use microscope_sql::{
        AttrScope, CATALOG_QUERIES, Interval, PlanOptions, SignalKind, check, parse, plan,
        quantile::EXPLICIT_HISTOGRAM_SCALE,
    };

    const NOW_NS: i64 = 1_796_990_400_000_000_000;

    fn sample_id(service: &str, version: &str, host: &str, ns: &str, pod: &str) -> Identity {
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

    #[allow(clippy::too_many_lines)]
    fn build_dataset() -> Dataset {
        let mut ds = Dataset::default();
        let trace_a = hex_trace("4bf92f3577b34da6a3ce929d0e0e4736");
        let res_a = BTreeMap::from([("k8s.pod.name".to_owned(), "checkout-0".to_owned())]);

        ds.logs.push(LogRow {
            id: sample_id("checkout", "v2", "h1", "shop", "checkout-0"),
            ts_ns: NOW_NS - 5 * Interval::MINUTE,
            observed_ts_ns: NOW_NS - 5 * Interval::MINUTE + 1_000,
            severity: 17,
            body: "Upstream connection refused while charging card".to_owned(),
            event: String::new(),
            trace_id: trace_a,
            span_id: 0x1111,
            pid: 100,
            tid: 101,
            attrs: BTreeMap::from([("user.id".to_owned(), "8812".to_owned())]),
            resource: res_a.clone(),
        });
        ds.logs.push(LogRow {
            id: sample_id("checkout", "v1", "h1", "shop", "checkout-0"),
            ts_ns: NOW_NS - 2 * Interval::HOUR,
            observed_ts_ns: NOW_NS - 2 * Interval::HOUR,
            severity: 18,
            body: "timeout waiting on inventory".to_owned(),
            event: String::new(),
            trace_id: [0; 16],
            span_id: 0,
            pid: 100,
            tid: 102,
            attrs: BTreeMap::new(),
            resource: res_a.clone(),
        });
        ds.logs.push(LogRow {
            id: sample_id("payments", "v1", "h2", "shop", "payments-0"),
            ts_ns: NOW_NS - 10 * Interval::MINUTE,
            observed_ts_ns: NOW_NS - 10 * Interval::MINUTE,
            severity: 13,
            body: "retryable warning".to_owned(),
            event: String::new(),
            trace_id: trace_a,
            span_id: 0x2222,
            pid: 200,
            tid: 201,
            attrs: BTreeMap::from([("user.id".to_owned(), "8812".to_owned())]),
            resource: BTreeMap::from([("k8s.pod.name".to_owned(), "payments-0".to_owned())]),
        });
        ds.logs.push(LogRow {
            id: sample_id("checkout", "v2", "h1", "shop", "checkout-0"),
            ts_ns: NOW_NS - 30 * Interval::MINUTE,
            observed_ts_ns: NOW_NS - 30 * Interval::MINUTE,
            severity: 21,
            body: "Killed process checkout".to_owned(),
            event: "oom_kill".to_owned(),
            trace_id: [0; 16],
            span_id: 0,
            pid: 100,
            tid: 100,
            attrs: BTreeMap::new(),
            resource: res_a.clone(),
        });
        ds.logs.push(LogRow {
            id: sample_id("checkout", "v2", "h1", "shop", "checkout-0"),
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
            resource: res_a,
        });

        for i in 0..105_i64 {
            let is_err = i < 21;
            let dur_ms = if i == 104 { 800 } else { 10 + (i % 100) };
            let version = if i % 2 == 0 { "v2" } else { "v1" };
            ds.spans.push(SpanRow {
                id: sample_id("checkout", version, "h1", "shop", "checkout-0"),
                ts_ns: NOW_NS - (i + 1) * Interval::SECOND,
                duration_ns: dur_ms * Interval::MILLISECOND,
                name: "POST /orders".to_owned(),
                kind: SpanKind::Server as u8,
                status: if is_err {
                    SpanStatus::Error as u8
                } else {
                    SpanStatus::Ok as u8
                },
                status_message: String::new(),
                trace_id: trace_a,
                span_id: u64::try_from(i + 1).unwrap(),
                parent_id: 0,
                pid: 100,
                tid: 101,
                attrs: BTreeMap::new(),
                resource: BTreeMap::from([("k8s.pod.name".to_owned(), "checkout-0".to_owned())]),
            });
        }
        ds.spans.push(SpanRow {
            id: sample_id("checkout", "v2", "h1", "shop", "checkout-0"),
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
            resource: BTreeMap::from([("k8s.pod.name".to_owned(), "checkout-0".to_owned())]),
        });

        ds.metrics.push(MetricRow {
            id: sample_id("api", "v1", "h1", "shop", "api-0"),
            ts_ns: NOW_NS - 30 * Interval::SECOND,
            name: "http_requests_total".to_owned(),
            kind: "counter".to_owned(),
            unit: "1".to_owned(),
            value: 120.0,
            increase: 120.0,
            labels: BTreeMap::from([("code".to_owned(), "200".to_owned())]),
        });
        ds.metrics.push(MetricRow {
            id: sample_id("checkout", "v2", "h1", "shop", "checkout-0"),
            ts_ns: NOW_NS - 2 * Interval::MINUTE,
            name: "container.memory.usage".to_owned(),
            kind: "gauge".to_owned(),
            unit: "By".to_owned(),
            value: 768.0,
            increase: 0.0,
            labels: BTreeMap::new(),
        });
        ds.metrics.push(MetricRow {
            id: sample_id("checkout", "v2", "h1", "shop", "checkout-0"),
            ts_ns: NOW_NS - 2 * Interval::MINUTE,
            name: "container.memory.limit".to_owned(),
            kind: "gauge".to_owned(),
            unit: "By".to_owned(),
            value: 1024.0,
            increase: 0.0,
            labels: BTreeMap::new(),
        });
        ds.metrics.push(MetricRow {
            id: sample_id("checkout", "v2", "h1", "shop", "checkout-0"),
            ts_ns: NOW_NS - 5 * Interval::MINUTE,
            name: "container.cpu.throttled_time".to_owned(),
            kind: "counter".to_owned(),
            unit: "s".to_owned(),
            value: 360.0,
            increase: 360.0,
            labels: BTreeMap::new(),
        });
        ds.metrics.push(MetricRow {
            id: sample_id("postgres", "18", "db1", "data", "pg-0"),
            ts_ns: NOW_NS - 20 * Interval::SECOND,
            name: "pg_stat_activity_count".to_owned(),
            kind: "gauge".to_owned(),
            unit: "1".to_owned(),
            value: 12.0,
            increase: 0.0,
            labels: BTreeMap::new(),
        });
        ds.metrics.push(MetricRow {
            id: sample_id("postgres", "18", "db1", "data", "pg-0"),
            ts_ns: NOW_NS - 5 * Interval::SECOND,
            name: "pg_stat_activity_count".to_owned(),
            kind: "gauge".to_owned(),
            unit: "1".to_owned(),
            value: 42.0,
            increase: 0.0,
            labels: BTreeMap::new(),
        });

        ds.histograms.push(HistogramRow {
            id: sample_id("api", "v1", "h1", "shop", "api-0"),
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

        ds.series.push(SeriesRow {
            id: sample_id("postgres", "18", "db1", "data", "pg-0"),
            name: "pg_stat_activity_count".to_owned(),
            kind: "gauge".to_owned(),
            unit: "1".to_owned(),
            labels: BTreeMap::new(),
            first_seen_ns: NOW_NS - Interval::DAY,
            last_seen_ns: NOW_NS,
        });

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
        let ds = build_dataset();
        let store = LocalStore::open_in_memory().unwrap();
        store.insert_dataset(&ds).unwrap();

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
        let ds = build_dataset();
        let store = LocalStore::open_in_memory().unwrap();
        store.insert_dataset(&ds).unwrap();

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
