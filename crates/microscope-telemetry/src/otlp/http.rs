//! OTLP HTTP + Prometheus Remote Write server (`axum`).

use std::{
    io::Read as _,
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use axum::{
    Router,
    body::Bytes,
    extract::{
        ConnectInfo, DefaultBodyLimit, Request as AxumRequest, State, connect_info::Connected,
    },
    http::{HeaderMap, HeaderValue, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::post,
    serve::IncomingStream,
};
use opentelemetry_proto::tonic::collector::{
    logs::v1::{ExportLogsPartialSuccess, ExportLogsServiceResponse},
    metrics::v1::{ExportMetricsPartialSuccess, ExportMetricsServiceResponse},
    trace::v1::{ExportTracePartialSuccess, ExportTraceServiceResponse},
};
use prost::Message as _;
use tokio::{net::TcpListener, sync::watch};

use crate::{
    Result,
    identity::PidIdentityResolver,
    normalizer::{RawSenderContext, TelemetryStats},
    otlp_json::{decode_otlp_logs_json, decode_otlp_metrics_json, decode_otlp_traces_json},
    prometheus::decode_remote_write,
};

use super::{
    MAX_DECOMPRESSED_BYTES, MAX_HTTP_BODY_BYTES, PushOutcome, RequestSender, apply_peer_context,
    convert::{decode_otlp_logs_proto, decode_otlp_metrics_proto, decode_otlp_traces_proto},
    grpc::{self, OtlpGrpcSvc},
    try_push_events,
};

static NEXT_HTTP_CONN_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug)]
pub(super) struct PeerConnInfo {
    pub(super) addr: SocketAddr,
    pub(super) conn_id: u64,
}

impl Connected<IncomingStream<'_, TcpListener>> for PeerConnInfo {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        Self {
            addr: *stream.remote_addr(),
            conn_id: NEXT_HTTP_CONN_ID.fetch_add(1, Ordering::Relaxed),
        }
    }
}

#[derive(Clone)]
struct OtlpHttpState {
    tx: RequestSender,
    stats: Arc<TelemetryStats>,
    pid_resolver: Option<Arc<dyn PidIdentityResolver>>,
    local_port: u16,
    enable_remote_write: bool,
}

fn decompress_http_body(
    headers: &HeaderMap,
    raw: &[u8],
) -> std::result::Result<Vec<u8>, (StatusCode, String)> {
    if raw.len() > MAX_HTTP_BODY_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("body exceeds {MAX_HTTP_BODY_BYTES} bytes"),
        ));
    }
    let encoding = headers
        .get(header::CONTENT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .map_or("", str::trim)
        .to_ascii_lowercase();
    match encoding.as_str() {
        "" | "identity" => Ok(raw.to_vec()),
        "gzip" => {
            let mut dec = flate2::read::GzDecoder::new(raw);
            let mut out = Vec::new();
            dec.by_ref()
                .take((MAX_DECOMPRESSED_BYTES + 1) as u64)
                .read_to_end(&mut out)
                .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid gzip body: {e}")))?;
            if out.len() > MAX_DECOMPRESSED_BYTES {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "decompressed body too large".into(),
                ));
            }
            Ok(out)
        }
        "zstd" => {
            let mut dec = zstd::stream::read::Decoder::new(raw)
                .map_err(|e| (StatusCode::BAD_REQUEST, format!("invalid zstd body: {e}")))?;
            let mut out = Vec::new();
            dec.by_ref()
                .take((MAX_DECOMPRESSED_BYTES + 1) as u64)
                .read_to_end(&mut out)
                .map_err(|e| (StatusCode::BAD_REQUEST, format!("zstd decode failed: {e}")))?;
            if out.len() > MAX_DECOMPRESSED_BYTES {
                return Err((
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "decompressed body too large".into(),
                ));
            }
            Ok(out)
        }
        other => Err((
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("unsupported Content-Encoding: {other}"),
        )),
    }
}

fn is_json_content(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("application/json"))
}

fn backpressure_503() -> Response {
    let mut resp = (
        StatusCode::SERVICE_UNAVAILABLE,
        "telemetry queue full; retry shortly",
    )
        .into_response();
    resp.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
    resp
}

fn json_export_response(rejected_field: &str, rejected: usize) -> Response {
    let val = if rejected > 0 {
        serde_json::json!({
            "partialSuccess": {
                rejected_field: rejected.to_string(),
                "errorMessage": "batch exceeds agent queue capacity"
            }
        })
    } else {
        serde_json::json!({})
    };
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/json")],
        val.to_string(),
    )
        .into_response()
}

async fn http_logs(
    ConnectInfo(peer): ConnectInfo<PeerConnInfo>,
    State(st): State<OtlpHttpState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let raw = match decompress_http_body(&headers, &body) {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let json = is_json_content(&headers);
    let mut events = match if json {
        decode_otlp_logs_json(&raw)
    } else {
        decode_otlp_logs_proto(&raw)
    } {
        Ok(ev) => ev,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("bad OTLP logs payload: {e}"),
            )
                .into_response();
        }
    };
    apply_peer_context(
        &mut events,
        Some(peer.addr),
        peer.conn_id,
        st.local_port,
        st.pid_resolver.as_ref(),
    );
    let rejected = match try_push_events("otlp_http", events, &st.tx, &st.stats) {
        PushOutcome::Accepted => 0,
        PushOutcome::Refused => return backpressure_503(),
        PushOutcome::OversizedPartial { rejected } => rejected,
    };
    if json {
        json_export_response("rejectedLogRecords", rejected)
    } else {
        let resp = ExportLogsServiceResponse {
            partial_success: (rejected > 0).then(|| ExportLogsPartialSuccess {
                rejected_log_records: i64::try_from(rejected).unwrap_or(i64::MAX),
                error_message: "batch exceeds agent queue capacity".into(),
            }),
        };
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/x-protobuf")],
            resp.encode_to_vec(),
        )
            .into_response()
    }
}

async fn http_traces(
    ConnectInfo(peer): ConnectInfo<PeerConnInfo>,
    State(st): State<OtlpHttpState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let raw = match decompress_http_body(&headers, &body) {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let json = is_json_content(&headers);
    let mut events = match if json {
        decode_otlp_traces_json(&raw)
    } else {
        decode_otlp_traces_proto(&raw)
    } {
        Ok(ev) => ev,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("bad OTLP traces payload: {e}"),
            )
                .into_response();
        }
    };
    apply_peer_context(
        &mut events,
        Some(peer.addr),
        peer.conn_id,
        st.local_port,
        st.pid_resolver.as_ref(),
    );
    let rejected = match try_push_events("otlp_http", events, &st.tx, &st.stats) {
        PushOutcome::Accepted => 0,
        PushOutcome::Refused => return backpressure_503(),
        PushOutcome::OversizedPartial { rejected } => rejected,
    };
    if json {
        json_export_response("rejectedSpans", rejected)
    } else {
        let resp = ExportTraceServiceResponse {
            partial_success: (rejected > 0).then(|| ExportTracePartialSuccess {
                rejected_spans: i64::try_from(rejected).unwrap_or(i64::MAX),
                error_message: "batch exceeds agent queue capacity".into(),
            }),
        };
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/x-protobuf")],
            resp.encode_to_vec(),
        )
            .into_response()
    }
}

async fn http_metrics(
    ConnectInfo(peer): ConnectInfo<PeerConnInfo>,
    State(st): State<OtlpHttpState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let raw = match decompress_http_body(&headers, &body) {
        Ok(b) => b,
        Err(e) => return e.into_response(),
    };
    let json = is_json_content(&headers);
    let mut events = match if json {
        decode_otlp_metrics_json(&raw)
    } else {
        decode_otlp_metrics_proto(&raw)
    } {
        Ok(ev) => ev,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("bad OTLP metrics payload: {e}"),
            )
                .into_response();
        }
    };
    apply_peer_context(
        &mut events,
        Some(peer.addr),
        peer.conn_id,
        st.local_port,
        st.pid_resolver.as_ref(),
    );
    let rejected = match try_push_events("otlp_http", events, &st.tx, &st.stats) {
        PushOutcome::Accepted => 0,
        PushOutcome::Refused => return backpressure_503(),
        PushOutcome::OversizedPartial { rejected } => rejected,
    };
    if json {
        json_export_response("rejectedDataPoints", rejected)
    } else {
        let resp = ExportMetricsServiceResponse {
            partial_success: (rejected > 0).then(|| ExportMetricsPartialSuccess {
                rejected_data_points: i64::try_from(rejected).unwrap_or(i64::MAX),
                error_message: "batch exceeds agent queue capacity".into(),
            }),
        };
        (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/x-protobuf")],
            resp.encode_to_vec(),
        )
            .into_response()
    }
}

async fn http_remote_write(
    ConnectInfo(peer): ConnectInfo<PeerConnInfo>,
    State(st): State<OtlpHttpState>,
    body: Bytes,
) -> Response {
    if !st.enable_remote_write {
        return StatusCode::NOT_FOUND.into_response();
    }
    if body.len() > MAX_HTTP_BODY_BYTES {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    }
    let mut events = match decode_remote_write(&body, &RawSenderContext::default()) {
        Ok(ev) => ev,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("bad Prometheus remote write payload: {e}"),
            )
                .into_response();
        }
    };
    apply_peer_context(
        &mut events,
        Some(peer.addr),
        peer.conn_id,
        st.local_port,
        st.pid_resolver.as_ref(),
    );
    match try_push_events("prometheus_remote_write", events, &st.tx, &st.stats) {
        PushOutcome::Refused => backpressure_503(),
        PushOutcome::Accepted | PushOutcome::OversizedPartial { .. } => {
            StatusCode::NO_CONTENT.into_response()
        }
    }
}

async fn count_payload_too_large(
    State(stats): State<Arc<TelemetryStats>>,
    req: AxumRequest,
    next: Next,
) -> Response {
    let source = if req.uri().path() == "/api/v1/write" {
        "prometheus_remote_write"
    } else {
        "otlp_http"
    };
    let resp = next.run(req).await;
    if resp.status() == StatusCode::PAYLOAD_TOO_LARGE {
        stats.record_drop(source, "payload_too_large", 1);
    }
    resp
}

/// Starts the OTLP HTTP (+ optional Prometheus remote write) server on `bind_addr`.
pub async fn spawn_otlp_http(
    bind_addr: SocketAddr,
    enable_remote_write: bool,
    tx: RequestSender,
    stats: Arc<TelemetryStats>,
    pid_resolver: Option<Arc<dyn PidIdentityResolver>>,
    mut stop: watch::Receiver<bool>,
) -> Result<SocketAddr> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    // Exporters set up for gRPC may be given this address too.
    let grpc = grpc::routes(OtlpGrpcSvc {
        tx: Arc::clone(&tx),
        stats: Arc::clone(&stats),
        pid_resolver: pid_resolver.clone(),
        local_port: local_addr.port(),
    });
    let http_state = OtlpHttpState {
        tx,
        stats: Arc::clone(&stats),
        pid_resolver,
        local_port: local_addr.port(),
        enable_remote_write,
    };
    let app = Router::new()
        .route("/v1/logs", post(http_logs))
        .route("/v1/traces", post(http_traces))
        .route("/v1/metrics", post(http_metrics))
        .route("/api/v1/write", post(http_remote_write))
        .layer(DefaultBodyLimit::max(MAX_HTTP_BODY_BYTES))
        .layer(middleware::from_fn_with_state(
            stats,
            count_payload_too_large,
        ))
        .with_state(http_state)
        .merge(grpc.into_axum_router().reset_fallback());

    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<PeerConnInfo>(),
        )
        .with_graceful_shutdown(async move {
            while !*stop.borrow() {
                if stop.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
    });
    Ok(local_addr)
}
