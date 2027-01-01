//! Local `axum` HTTP-over-UDS server on `<run_dir>/query.sock`.
//!
//! Serves the exact same `POST /api/query/sql` and `POST /api/query/sql/follow`
//! wire protocol as `services`, allowing live queries while `microscope run`
//! holds the sole `DuckDB` writer lock.

use std::{
    collections::{BTreeSet, VecDeque},
    path::{Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, OnceLock},
    task::{Context, Poll},
    time::Duration,
};

use anyhow::{Context as _, Result};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderValue, StatusCode, header},
    response::Response,
    routing::{get, post},
};
use http_body::Frame;
use microscope_sql::{PlanOptions, TimeWindow, Value, check, parse, plan};
use microscope_telemetry::normalizer::{TelemetryStats, unix_now_ns};
use serde::{Deserialize, Serialize};
use tokio::{
    net::UnixListener,
    sync::{broadcast, mpsc, watch},
};

use crate::local_store::LocalStore;

pub const SCHEMA_VERSION: u32 = 1;
const FOLLOW_LOOKBACK_NS: i64 = 2_000_000_000;
const FOLLOW_POLL_INTERVAL: Duration = Duration::from_secs(1);
const FOLLOW_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const FOLLOW_DEDUP_CAPACITY: usize = 16_384;

/// Shared state for the local UDS query server.
#[derive(Clone)]
pub struct UdsQueryState {
    pub store: Arc<Mutex<LocalStore>>,
    pub updates: broadcast::Sender<()>,
    pub shutdown: watch::Receiver<bool>,
    pub telemetry_stats: Arc<OnceLock<Arc<TelemetryStats>>>,
    pub dashboard_path: Arc<OnceLock<PathBuf>>,
}

/// Wire payload returned by `GET /api/telemetry/status` on the local UDS server.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalTelemetryStatus {
    #[serde(flatten)]
    pub snapshot: microscope_telemetry::normalizer::TelemetryStatusSnapshot,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dashboard_path: Option<String>,
}

/// Wire request for `POST /api/query/histograms`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistogramBucketsRequest {
    pub metric_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub from_ns: i64,
    pub to_ns: i64,
}

/// Wire bucket row returned by `POST /api/query/histograms`.
/// `None` for `lower`/`upper` represents `-inf` / `+inf`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireHistogramBucket {
    pub metric_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    pub unit: String,
    pub lower: Option<f64>,
    pub upper: Option<f64>,
    pub count: u64,
    pub label: String,
    pub from_ns: i64,
    pub to_ns: i64,
}

/// Wire request for `POST /api/query/sql` and `POST /api/query/sql/follow`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqlApiRequest {
    pub sql: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_ns: Option<i64>,
    #[serde(default)]
    pub explain: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowJson {
    pub from_ns: i64,
    pub to_ns: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnJson {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireMeta {
    #[serde(rename = "type")]
    pub kind: String,
    pub schema_version: u32,
    pub engine: String,
    pub physical_table: String,
    pub window: Option<WindowJson>,
    pub columns: Vec<ColumnJson>,
    pub estimated_rows: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireRow {
    #[serde(rename = "type")]
    pub kind: String,
    pub values: Vec<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireExplain {
    pub schema_version: u32,
    pub engine: String,
    pub physical_table: String,
    pub translated_sql: String,
    pub params: Vec<String>,
    pub estimated_rows: u64,
    pub window: Option<WindowJson>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireError {
    pub error: String,
}

/// Converts a `microscope_sql::Value` into an untagged JSON scalar.
#[must_use]
pub fn value_to_json(v: &Value) -> serde_json::Value {
    match v {
        Value::Null => serde_json::Value::Null,
        Value::Bool(b) => serde_json::Value::Bool(*b),
        Value::Int(n) | Value::Timestamp(n) | Value::Duration(n) => serde_json::json!(n),
        Value::Float(f) => serde_json::Number::from_f64(*f)
            .map_or(serde_json::Value::Null, serde_json::Value::Number),
        Value::String(s) => serde_json::Value::String(s.clone()),
        Value::Severity(n) => serde_json::Value::String(
            microscope_sql::Severity::from_number(*n)
                .as_str()
                .to_owned(),
        ),
        Value::StringList(list) => serde_json::Value::Array(
            list.iter()
                .map(|s| serde_json::Value::String(s.clone()))
                .collect(),
        ),
        Value::Map(map) => serde_json::json!(map),
        Value::Events(events) => events
            .iter()
            .map(|e| serde_json::json!({ "ts": e.ts_ns, "name": e.name, "attrs": e.attrs }))
            .collect(),
    }
}

/// Handle to a running UDS query server; removes `query.sock` on drop.
pub struct UdsServerHandle {
    sock_path: PathBuf,
    stop_tx: watch::Sender<bool>,
    telemetry_stats: Arc<OnceLock<Arc<TelemetryStats>>>,
    dashboard_path: Arc<OnceLock<PathBuf>>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl UdsServerHandle {
    /// Spawns the `axum` HTTP-over-UDS server on `sock_path`.
    pub fn spawn(
        sock_path: &Path,
        store: Arc<Mutex<LocalStore>>,
        updates: broadcast::Sender<()>,
    ) -> Result<Self> {
        Self::spawn_with_stats(sock_path, store, updates, None)
    }

    /// Spawns the `axum` HTTP-over-UDS server on `sock_path` with optional `OTel` receiver stats.
    pub fn spawn_with_stats(
        sock_path: &Path,
        store: Arc<Mutex<LocalStore>>,
        updates: broadcast::Sender<()>,
        telemetry: Option<Arc<TelemetryStats>>,
    ) -> Result<Self> {
        if sock_path.exists() {
            let _ = std::fs::remove_file(sock_path);
        }
        let listener = super::socket_address(sock_path)
            .and_then(|(address, _directory)| UnixListener::bind(address))
            .with_context(|| format!("failed to bind query socket {}", sock_path.display()))?;
        let (stop_tx, stop_rx) = watch::channel(false);
        let telemetry_stats = Arc::new(OnceLock::new());
        if let Some(s) = telemetry {
            let _ = telemetry_stats.set(s);
        }
        let dashboard_path = Arc::new(OnceLock::new());
        let state = UdsQueryState {
            store,
            updates,
            shutdown: stop_rx.clone(),
            telemetry_stats: Arc::clone(&telemetry_stats),
            dashboard_path: Arc::clone(&dashboard_path),
        };
        let app = Router::new()
            .route("/api/query/sql", post(handle_sql))
            .route("/api/query/sql/follow", post(handle_sql_follow))
            .route("/api/query/histograms", post(handle_histograms))
            .route("/api/telemetry/status", get(handle_telemetry_status))
            .with_state(state);

        let mut shutdown_wait = stop_rx;
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_wait.wait_for(|v| *v).await;
                })
                .await;
        });

        Ok(Self {
            sock_path: sock_path.to_path_buf(),
            stop_tx,
            telemetry_stats,
            dashboard_path,
            task: Some(task),
        })
    }

    /// Attaches the live [`TelemetryStats`] handle once the telemetry runtime starts.
    pub fn attach_telemetry_stats(&self, stats: Arc<TelemetryStats>) {
        let _ = self.telemetry_stats.set(stats);
    }

    /// Advertises the `--dashboard <FILE>` passed to `microscope run` so companion
    /// terminal dashboards inherit it automatically.
    pub fn set_dashboard_path(&self, path: PathBuf) {
        let _ = self.dashboard_path.set(path);
    }

    /// Stops the UDS server and deletes `query.sock`.
    pub async fn stop(mut self) {
        let _ = self.stop_tx.send(true);
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
        }
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

impl Drop for UdsServerHandle {
    fn drop(&mut self) {
        let _ = self.stop_tx.send(true);
        let _ = std::fs::remove_file(&self.sock_path);
    }
}

async fn handle_histograms(State(state): State<UdsQueryState>, body: Bytes) -> Response {
    let req: HistogramBucketsRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("invalid JSON request: {e}"),
            );
        }
    };
    let Some(interval) =
        microscope_visual::TimeIntervalNs::new(i128::from(req.from_ns), i128::from(req.to_ns))
    else {
        return json_error(StatusCode::BAD_REQUEST, "to_ns must be > from_ns");
    };
    let store = Arc::clone(&state.store);
    let res = tokio::task::spawn_blocking(move || {
        let guard = store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        super::cross_signal::query_histogram_buckets_from_store(
            &guard,
            &req.metric_name,
            req.service.as_deref(),
            interval,
        )
    })
    .await;
    match res {
        Ok(Ok(buckets)) => {
            let wire: Vec<WireHistogramBucket> = buckets
                .into_iter()
                .map(|b| WireHistogramBucket {
                    metric_name: b.metric_name,
                    service: b.service,
                    unit: b.unit,
                    lower: b.lower.is_finite().then_some(b.lower),
                    upper: b.upper.is_finite().then_some(b.upper),
                    count: b.count,
                    label: b.label,
                    from_ns: req.from_ns,
                    to_ns: req.to_ns,
                })
                .collect();
            match serde_json::to_vec(&wire) {
                Ok(bytes) => {
                    let mut resp = Response::new(Body::from(bytes));
                    resp.headers_mut().insert(
                        header::CONTENT_TYPE,
                        HeaderValue::from_static("application/json"),
                    );
                    resp
                }
                Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            }
        }
        Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn handle_telemetry_status(State(state): State<UdsQueryState>) -> Response {
    let Some(telemetry) = state.telemetry_stats.get() else {
        return json_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "telemetry status unavailable",
        );
    };
    let payload = LocalTelemetryStatus {
        snapshot: telemetry.snapshot(),
        dashboard_path: state.dashboard_path.get().map(|p| p.display().to_string()),
    };
    match serde_json::to_vec(&payload) {
        Ok(bytes) => {
            let mut resp = Response::new(Body::from(bytes));
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            resp
        }
        Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

fn json_error(status: StatusCode, msg: impl Into<String>) -> Response {
    let body = serde_json::to_vec(&WireError { error: msg.into() })
        .unwrap_or_else(|_| b"{\"error\":\"internal serialization error\"}".to_vec());
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = status;
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    resp
}

fn build_plan(
    sql: &str,
    now_ns: i64,
    from_ns: Option<i64>,
    to_ns: Option<i64>,
) -> std::result::Result<microscope_sql::Plan, String> {
    let parsed = parse(sql).map_err(|e| e.to_string())?;
    let checked = check(parsed).map_err(|e| e.to_string())?;
    let window = match (from_ns, to_ns) {
        (Some(from), Some(to)) => {
            if to < from {
                return Err("to_ns must be >= from_ns".to_owned());
            }
            Some(TimeWindow {
                from_ns: from,
                to_ns: to,
            })
        }
        _ => None,
    };
    let opts = PlanOptions {
        now_ns,
        window,
        enforce_raw_retention: false,
    };
    plan(checked, opts).map_err(|e| e.to_string())
}

#[expect(
    clippy::too_many_lines,
    reason = "executes SQL query over local DuckDB with explain, pagination, and JSON/NDJSON serialization"
)]
async fn handle_sql(State(state): State<UdsQueryState>, body: Bytes) -> Response {
    let req: SqlApiRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("invalid JSON request: {e}"),
            );
        }
    };
    let now_ns = unix_now_ns();
    let planned = match build_plan(&req.sql, now_ns, req.from_ns, req.to_ns) {
        Ok(p) => p,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };

    let store = Arc::clone(&state.store);
    if req.explain {
        let res = tokio::task::spawn_blocking(move || {
            let guard = store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.explain_plan(&planned)
        })
        .await;
        return match res {
            Ok(Ok(info)) => {
                let payload = WireExplain {
                    schema_version: SCHEMA_VERSION,
                    engine: "duckdb".to_owned(),
                    physical_table: info.table,
                    translated_sql: info.translated_sql,
                    params: info.param_types,
                    estimated_rows: 0,
                    window: info.window.map(|w| WindowJson {
                        from_ns: w.from_ns,
                        to_ns: w.to_ns,
                    }),
                };
                match serde_json::to_vec(&payload) {
                    Ok(bytes) => {
                        let mut resp = Response::new(Body::from(bytes));
                        resp.headers_mut().insert(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        );
                        resp
                    }
                    Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
                }
            }
            Ok(Err(e)) => json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
            Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
    }

    let table_name = planned.checked.query.from.as_str().to_owned();
    let exec_res = tokio::task::spawn_blocking(move || {
        let guard = store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.execute_plan(&planned)
    })
    .await;

    let result = match exec_res {
        Ok(Ok(r)) => r,
        Ok(Err(e)) => return json_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };

    let mut out = Vec::with_capacity(4096);
    let meta = WireMeta {
        kind: "meta".to_owned(),
        schema_version: SCHEMA_VERSION,
        engine: "duckdb".to_owned(),
        physical_table: table_name,
        window: result.window.map(|w| WindowJson {
            from_ns: w.from_ns,
            to_ns: w.to_ns,
        }),
        columns: result
            .columns
            .iter()
            .map(|c| ColumnJson {
                name: c.name.clone(),
                ty: c.ty.as_str().to_owned(),
            })
            .collect(),
        estimated_rows: result.rows.len() as u64,
    };
    if let Err(e) = serde_json::to_writer(&mut out, &meta) {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    out.push(b'\n');
    for row in &result.rows {
        let wire_row = WireRow {
            kind: "row".to_owned(),
            values: row.iter().map(value_to_json).collect(),
        };
        if let Err(e) = serde_json::to_writer(&mut out, &wire_row) {
            return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
        out.push(b'\n');
    }

    let mut resp = Response::new(Body::from(out));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    resp
}

pub(crate) struct ChannelBody {
    pub(crate) rx: mpsc::Receiver<Bytes>,
}

impl axum::body::HttpBody for ChannelBody {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(bytes)) => Poll::Ready(Some(Ok(Frame::data(bytes)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

struct DedupRing {
    seen: BTreeSet<(i64, u64)>,
    order: VecDeque<(i64, u64)>,
}

impl DedupRing {
    const fn new() -> Self {
        Self {
            seen: BTreeSet::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, key: (i64, u64)) -> bool {
        if !self.seen.insert(key) {
            return false;
        }
        self.order.push_back(key);
        while self.order.len() > FOLLOW_DEDUP_CAPACITY {
            if let Some(old) = self.order.pop_front() {
                self.seen.remove(&old);
            }
        }
        true
    }
}

fn row_fingerprint(values: &[Value]) -> (i64, u64) {
    let ts = values
        .first()
        .and_then(|v| match v {
            Value::Timestamp(t) => Some(*t),
            _ => None,
        })
        .unwrap_or(0);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for v in values {
        let s = format!("{v:?}");
        for b in s.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        h ^= 0xff;
    }
    (ts, h)
}

#[expect(
    clippy::too_many_lines,
    reason = "streams live follow SQL rows over NDJSON SSE/chunked response with cursor tracking"
)]
async fn handle_sql_follow(State(state): State<UdsQueryState>, body: Bytes) -> Response {
    let req: SqlApiRequest = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("invalid JSON request: {e}"),
            );
        }
    };
    let now_ns = unix_now_ns();
    let initial_plan = match build_plan(&req.sql, now_ns, req.from_ns, req.to_ns) {
        Ok(p) => p,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e),
    };

    let (tx, rx) = mpsc::channel::<Bytes>(64);
    let mut updates_rx = state.updates.subscribe();
    let mut shutdown_rx = state.shutdown.clone();
    let store = Arc::clone(&state.store);
    let sql_text = req.sql.clone();
    let table_name = initial_plan.checked.query.from.as_str().to_owned();

    tokio::spawn(async move {
        let mut dedup = DedupRing::new();
        let mut last_ts_ns = req
            .from_ns
            .unwrap_or_else(|| now_ns.saturating_sub(FOLLOW_LOOKBACK_NS));
        let mut sent_meta = false;

        let mut poll_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + FOLLOW_POLL_INTERVAL,
            FOLLOW_POLL_INTERVAL,
        );
        let mut hb_tick = tokio::time::interval_at(
            tokio::time::Instant::now() + FOLLOW_HEARTBEAT_INTERVAL,
            FOLLOW_HEARTBEAT_INTERVAL,
        );

        let mut run_once = true;
        loop {
            if !run_once {
                tokio::select! {
                    biased;
                    () = tx.closed() => break,
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = updates_rx.recv() => {}
                    _ = poll_tick.tick() => {}
                    _ = hb_tick.tick() => {
                        if tx.send(Bytes::from_static(b"{\"type\":\"heartbeat\"}\n")).await.is_err() {
                            break;
                        }
                        continue;
                    }
                }
            }
            run_once = false;

            let tick_now = unix_now_ns();
            let from = last_ts_ns.saturating_sub(FOLLOW_LOOKBACK_NS);
            let Ok(planned) = build_plan(&sql_text, tick_now, Some(from), Some(tick_now)) else {
                break;
            };
            let store_c = Arc::clone(&store);
            let Ok(Ok(res)) = tokio::task::spawn_blocking(move || {
                let guard = store_c
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.execute_plan(&planned)
            })
            .await
            else {
                break;
            };

            if !sent_meta {
                let meta = WireMeta {
                    kind: "meta".to_owned(),
                    schema_version: SCHEMA_VERSION,
                    engine: "duckdb".to_owned(),
                    physical_table: table_name.clone(),
                    window: res.window.map(|w| WindowJson {
                        from_ns: w.from_ns,
                        to_ns: w.to_ns,
                    }),
                    columns: res
                        .columns
                        .iter()
                        .map(|c| ColumnJson {
                            name: c.name.clone(),
                            ty: c.ty.as_str().to_owned(),
                        })
                        .collect(),
                    estimated_rows: res.rows.len() as u64,
                };
                if let Ok(mut buf) = serde_json::to_vec(&meta) {
                    buf.push(b'\n');
                    if tx.send(Bytes::from(buf)).await.is_err() {
                        break;
                    }
                }
                sent_meta = true;
            }

            for row in &res.rows {
                let key = row_fingerprint(row);
                if key.0 > last_ts_ns {
                    last_ts_ns = key.0;
                }
                if !dedup.insert(key) {
                    continue;
                }
                let wire_row = WireRow {
                    kind: "row".to_owned(),
                    values: row.iter().map(value_to_json).collect(),
                };
                if let Ok(mut buf) = serde_json::to_vec(&wire_row) {
                    buf.push(b'\n');
                    if tx.send(Bytes::from(buf)).await.is_err() {
                        return;
                    }
                }
            }
        }
    });

    let mut resp = Response::new(Body::new(ChannelBody { rx }));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    resp
}
