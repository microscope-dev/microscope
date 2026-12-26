//! OTLP protobuf decoders, gRPC (`tonic`) server, and HTTP/remote-write (`axum`) server.
//!
//! Supports gzip/zstd compression, partial-success reporting, and `503`/`UNAVAILABLE` backpressure.

use std::{
    collections::BTreeMap,
    io::Read as _,
    net::SocketAddr,
    sync::{
        Arc, Mutex, PoisonError,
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
use opentelemetry_proto::tonic::{
    collector::{
        logs::v1::{
            ExportLogsPartialSuccess, ExportLogsServiceRequest, ExportLogsServiceResponse,
            logs_service_server::{LogsService, LogsServiceServer},
        },
        metrics::v1::{
            ExportMetricsPartialSuccess, ExportMetricsServiceRequest, ExportMetricsServiceResponse,
            metrics_service_server::{MetricsService, MetricsServiceServer},
        },
        trace::v1::{
            ExportTracePartialSuccess, ExportTraceServiceRequest, ExportTraceServiceResponse,
            trace_service_server::{TraceService, TraceServiceServer},
        },
    },
    common::v1::{AnyValue, KeyValue, any_value},
    metrics::v1::{metric, number_data_point},
    resource::v1::Resource,
};
use prost::Message as _;
use tokio::{
    net::TcpListener,
    sync::{mpsc, watch},
};
use tonic::{Request, Response as TonicResponse, Status, codec::CompressionEncoding};

use super::{
    identity::PidIdentityResolver,
    normalizer::{
        MetricKindTag, RawHistogram, RawLog, RawMetric, RawSenderContext, RawSpan, RawSpanEvent,
        RawSpanLink, TelemetryEvent, TelemetryStats, unix_now_ns,
    },
    otlp_json::{decode_otlp_logs_json, decode_otlp_metrics_json, decode_otlp_traces_json},
    peer_identity::LoopbackPeer,
    prometheus::decode_remote_write,
};

const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;

// ---------------------------------------------------------------------------
// OTLP Protobuf -> TelemetryEvent conversion
// ---------------------------------------------------------------------------

#[must_use]
pub fn convert_otlp_logs(req: ExportLogsServiceRequest) -> Vec<TelemetryEvent> {
    let mut out = Vec::new();
    let now = unix_now_ns();
    for rl in req.resource_logs {
        let res_ctx = convert_resource(rl.resource.as_ref());
        for sl in rl.scope_logs {
            let scope = sl.scope.map(|s| s.name).unwrap_or_default();
            for rec in sl.log_records {
                let ts_ns = i64::try_from(rec.time_unix_nano).unwrap_or(0);
                let obs_ns = i64::try_from(rec.observed_time_unix_nano).unwrap_or(now);
                let effective_ts = if ts_ns != 0 { ts_ns } else { obs_ns };
                let severity = u8::try_from(rec.severity_number.clamp(0, 24)).unwrap_or(0);
                let body = rec.body.as_ref().map(any_value_to_str).unwrap_or_default();
                let trace_id = bytes_to_trace_id(&rec.trace_id);
                let span_id = bytes_to_span_id(&rec.span_id);
                let attrs = convert_kvs(&rec.attributes);
                let event = if rec.event_name.is_empty() {
                    attrs.get("event.name").cloned().unwrap_or_default()
                } else {
                    rec.event_name
                };
                out.push(TelemetryEvent::Log(RawLog {
                    ts_ns: effective_ts,
                    observed_ts_ns: obs_ns,
                    trace_id,
                    span_id,
                    severity,
                    severity_text: rec.severity_text,
                    event,
                    body,
                    scope: scope.clone(),
                    attrs,
                    sender: res_ctx.clone(),
                }));
            }
        }
    }
    out
}

#[must_use]
pub fn convert_otlp_traces(req: ExportTraceServiceRequest) -> Vec<TelemetryEvent> {
    let mut out = Vec::new();
    for rs in req.resource_spans {
        let res_ctx = convert_resource(rs.resource.as_ref());
        for ss in rs.scope_spans {
            let scope = ss.scope.map(|s| s.name).unwrap_or_default();
            for sp in ss.spans {
                let start_ns = i64::try_from(sp.start_time_unix_nano).unwrap_or(0);
                let end_ns = i64::try_from(sp.end_time_unix_nano).unwrap_or(start_ns);
                let duration_ns = end_ns.saturating_sub(start_ns).max(0).cast_unsigned();
                let kind = u8::try_from(sp.kind.clamp(0, 5)).unwrap_or(0);
                let (status, status_message) = sp.status.map_or((0, String::new()), |s| {
                    (u8::try_from(s.code.clamp(0, 2)).unwrap_or(0), s.message)
                });
                let events = sp
                    .events
                    .into_iter()
                    .map(|ev| RawSpanEvent {
                        ts_ns: i64::try_from(ev.time_unix_nano).unwrap_or(start_ns),
                        name: ev.name,
                        attrs: convert_kvs(&ev.attributes),
                    })
                    .collect();
                let links = sp
                    .links
                    .into_iter()
                    .map(|lk| RawSpanLink {
                        trace_id: bytes_to_trace_id(&lk.trace_id),
                        span_id: bytes_to_span_id(&lk.span_id),
                        attrs: convert_kvs(&lk.attributes),
                    })
                    .collect();

                out.push(TelemetryEvent::Span(RawSpan {
                    ts_ns: start_ns,
                    duration_ns,
                    trace_id: bytes_to_trace_id(&sp.trace_id),
                    span_id: bytes_to_span_id(&sp.span_id),
                    parent_span_id: bytes_to_span_id(&sp.parent_span_id),
                    name: sp.name,
                    kind,
                    status,
                    status_message,
                    scope: scope.clone(),
                    attrs: convert_kvs(&sp.attributes),
                    events,
                    links,
                    sender: res_ctx.clone(),
                }));
            }
        }
    }
    out
}

#[must_use]
#[allow(clippy::too_many_lines)]
pub fn convert_otlp_metrics(req: ExportMetricsServiceRequest) -> Vec<TelemetryEvent> {
    let mut out = Vec::new();
    let now = unix_now_ns();
    for rm in req.resource_metrics {
        let res_ctx = convert_resource(rm.resource.as_ref());
        for sm in rm.scope_metrics {
            for m in sm.metrics {
                if m.name.is_empty() {
                    continue;
                }
                let Some(data) = m.data else { continue };
                match data {
                    metric::Data::Gauge(g) => {
                        for dp in g.data_points {
                            let ts_ns = i64::try_from(dp.time_unix_nano).unwrap_or(now);
                            let start_ts_ns = i64::try_from(dp.start_time_unix_nano).unwrap_or(0);
                            out.push(TelemetryEvent::Metric(RawMetric {
                                ts_ns,
                                start_ts_ns,
                                name: m.name.clone(),
                                kind: MetricKindTag::Gauge,
                                unit: m.unit.clone(),
                                is_delta: false,
                                monotonic: false,
                                value: dp_value(dp.value),
                                labels: convert_kvs(&dp.attributes),
                                sender: res_ctx.clone(),
                            }));
                        }
                    }
                    metric::Data::Sum(s) => {
                        let is_delta = s.aggregation_temporality == 1;
                        let kind = if s.is_monotonic {
                            MetricKindTag::Counter
                        } else {
                            MetricKindTag::UpDownCounter
                        };
                        for dp in s.data_points {
                            let ts_ns = i64::try_from(dp.time_unix_nano).unwrap_or(now);
                            let start_ts_ns = i64::try_from(dp.start_time_unix_nano).unwrap_or(0);
                            out.push(TelemetryEvent::Metric(RawMetric {
                                ts_ns,
                                start_ts_ns,
                                name: m.name.clone(),
                                kind,
                                unit: m.unit.clone(),
                                is_delta,
                                monotonic: s.is_monotonic,
                                value: dp_value(dp.value),
                                labels: convert_kvs(&dp.attributes),
                                sender: res_ctx.clone(),
                            }));
                        }
                    }
                    metric::Data::Histogram(h) => {
                        let is_delta = h.aggregation_temporality == 1;
                        for dp in h.data_points {
                            let ts_ns = i64::try_from(dp.time_unix_nano).unwrap_or(now);
                            let start_ts_ns = i64::try_from(dp.start_time_unix_nano).unwrap_or(0);
                            out.push(TelemetryEvent::Histogram(RawHistogram {
                                ts_ns,
                                start_ts_ns,
                                name: m.name.clone(),
                                unit: m.unit.clone(),
                                is_delta,
                                count: dp.count,
                                sum: dp.sum.unwrap_or(0.0),
                                scale: i8::MIN,
                                bounds: dp.explicit_bounds,
                                counts: dp.bucket_counts,
                                zero_count: 0,
                                positive_offset: 0,
                                negative_offset: 0,
                                negative_counts: Vec::new(),
                                labels: convert_kvs(&dp.attributes),
                                sender: res_ctx.clone(),
                            }));
                        }
                    }
                    metric::Data::ExponentialHistogram(eh) => {
                        let is_delta = eh.aggregation_temporality == 1;
                        for dp in eh.data_points {
                            let ts_ns = i64::try_from(dp.time_unix_nano).unwrap_or(now);
                            let start_ts_ns = i64::try_from(dp.start_time_unix_nano).unwrap_or(0);
                            let scale = i8::try_from(
                                dp.scale.clamp(i32::from(i8::MIN + 1), i32::from(i8::MAX)),
                            )
                            .unwrap_or(0);
                            let (pos_off, pos_counts) = dp
                                .positive
                                .map_or((0, Vec::new()), |b| (b.offset, b.bucket_counts));
                            let (neg_off, neg_counts) = dp
                                .negative
                                .map_or((0, Vec::new()), |b| (b.offset, b.bucket_counts));
                            out.push(TelemetryEvent::Histogram(RawHistogram {
                                ts_ns,
                                start_ts_ns,
                                name: m.name.clone(),
                                unit: m.unit.clone(),
                                is_delta,
                                count: dp.count,
                                sum: dp.sum.unwrap_or(0.0),
                                scale,
                                bounds: Vec::new(),
                                counts: pos_counts,
                                zero_count: dp.zero_count,
                                positive_offset: pos_off,
                                negative_offset: neg_off,
                                negative_counts: neg_counts,
                                labels: convert_kvs(&dp.attributes),
                                sender: res_ctx.clone(),
                            }));
                        }
                    }
                    metric::Data::Summary(sum) => {
                        for dp in sum.data_points {
                            let ts_ns = i64::try_from(dp.time_unix_nano).unwrap_or(now);
                            let start_ts_ns = i64::try_from(dp.start_time_unix_nano).unwrap_or(0);
                            let labels = convert_kvs(&dp.attributes);
                            out.push(TelemetryEvent::Metric(RawMetric {
                                ts_ns,
                                start_ts_ns,
                                name: format!("{}_sum", m.name),
                                kind: MetricKindTag::Counter,
                                unit: m.unit.clone(),
                                is_delta: false,
                                monotonic: true,
                                value: dp.sum,
                                labels: labels.clone(),
                                sender: res_ctx.clone(),
                            }));
                            #[allow(clippy::cast_precision_loss)]
                            let count_val = dp.count as f64;
                            out.push(TelemetryEvent::Metric(RawMetric {
                                ts_ns,
                                start_ts_ns,
                                name: format!("{}_count", m.name),
                                kind: MetricKindTag::Counter,
                                unit: String::new(),
                                is_delta: false,
                                monotonic: true,
                                value: count_val,
                                labels,
                                sender: res_ctx.clone(),
                            }));
                        }
                    }
                }
            }
        }
    }
    out
}

pub fn decode_otlp_logs_proto(bytes: &[u8]) -> anyhow::Result<Vec<TelemetryEvent>> {
    let req = ExportLogsServiceRequest::decode(bytes)?;
    Ok(convert_otlp_logs(req))
}

pub fn decode_otlp_traces_proto(bytes: &[u8]) -> anyhow::Result<Vec<TelemetryEvent>> {
    let req = ExportTraceServiceRequest::decode(bytes)?;
    Ok(convert_otlp_traces(req))
}

pub fn decode_otlp_metrics_proto(bytes: &[u8]) -> anyhow::Result<Vec<TelemetryEvent>> {
    let req = ExportMetricsServiceRequest::decode(bytes)?;
    Ok(convert_otlp_metrics(req))
}

fn convert_resource(res: Option<&Resource>) -> RawSenderContext {
    let attrs = res.map_or_else(BTreeMap::new, |r| convert_kvs(&r.attributes));
    RawSenderContext::from_otlp_resource(attrs)
}

fn convert_kvs(kvs: &[KeyValue]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for kv in kvs {
        if !kv.key.is_empty() {
            let val = kv.value.as_ref().map(any_value_to_str).unwrap_or_default();
            map.insert(kv.key.clone(), val);
        }
    }
    map
}

fn any_value_to_str(v: &AnyValue) -> String {
    match v.value.as_ref() {
        Some(any_value::Value::StringValue(s)) => s.clone(),
        Some(any_value::Value::BoolValue(b)) => if *b { "true" } else { "false" }.to_owned(),
        Some(any_value::Value::IntValue(i)) => i.to_string(),
        Some(any_value::Value::DoubleValue(d)) => d.to_string(),
        Some(any_value::Value::BytesValue(b)) => {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(b)
        }
        Some(any_value::Value::ArrayValue(arr)) => {
            let items: Vec<String> = arr.values.iter().map(any_value_to_str).collect();
            serde_json::to_string(&items).unwrap_or_default()
        }
        Some(any_value::Value::KvlistValue(kv)) => {
            let map = convert_kvs(&kv.values);
            serde_json::to_string(&map).unwrap_or_default()
        }
        Some(any_value::Value::StringValueStrindex(idx)) => idx.to_string(),
        None => String::new(),
    }
}

#[allow(clippy::cast_precision_loss)]
const fn dp_value(v: Option<number_data_point::Value>) -> f64 {
    match v {
        Some(number_data_point::Value::AsDouble(d)) => d,
        Some(number_data_point::Value::AsInt(i)) => i as f64,
        None => 0.0,
    }
}

const fn bytes_to_trace_id(b: &[u8]) -> [u8; 16] {
    let mut out = [0_u8; 16];
    if b.len() == 16 {
        let mut i = 0;
        while i < 16 {
            out[i] = b[i];
            i += 1;
        }
    }
    out
}

const fn bytes_to_span_id(b: &[u8]) -> u64 {
    if b.len() == 8 {
        u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    } else {
        0
    }
}

// ---------------------------------------------------------------------------
// Backpressure push helper
// ---------------------------------------------------------------------------

/// Locked while a request is queued, so whoever holds the lock sees only whole requests.
pub type RequestSender = Arc<Mutex<mpsc::Sender<TelemetryEvent>>>;

enum PushOutcome {
    /// Entire batch accepted into the channel.
    Accepted,
    /// Whole batch refused (0 events accepted); caller should return 503 / `UNAVAILABLE`
    /// so the client retries instead of losing data.
    Refused,
    /// Single batch exceeded the channel's total capacity, so only what fit was accepted
    /// and the remainder was dropped to prevent an infinite retry loop.
    OversizedPartial { rejected: usize },
}

fn try_push_events(
    source: &str,
    events: Vec<TelemetryEvent>,
    tx: &RequestSender,
    stats: &TelemetryStats,
) -> PushOutcome {
    let total = events.len();
    if total == 0 {
        return PushOutcome::Accepted;
    }
    let (accepted, rejected) = {
        let guard = tx.lock().unwrap_or_else(PoisonError::into_inner);
        let max_cap = guard.max_capacity();
        if total <= max_cap {
            let res = match guard.try_reserve_many(total) {
                Ok(permits) => {
                    for (permit, ev) in permits.zip(events) {
                        permit.send(ev);
                    }
                    Ok(())
                }
                Err(err) => Err(err),
            };
            drop(guard);
            return match res {
                Ok(()) => PushOutcome::Accepted,
                Err(mpsc::error::TrySendError::Full(())) => {
                    stats.record_refused(source, "queue_full", total as u64);
                    PushOutcome::Refused
                }
                Err(mpsc::error::TrySendError::Closed(())) => {
                    stats.record_drop(source, "queue_closed", total as u64);
                    PushOutcome::Refused
                }
            };
        }

        // A single batch larger than the entire channel can never be reserved atomically.
        // Refuse with 503/UNAVAILABLE if zero slots are free; otherwise accept what fits
        // and report partialSuccess so clients do not retry forever.
        let mut accepted = 0_usize;
        let mut rejected = 0_usize;
        for ev in events {
            if guard.try_send(ev).is_ok() {
                accepted += 1;
            } else {
                rejected += 1;
            }
        }
        (accepted, rejected)
    };

    if accepted == 0 {
        stats.record_refused(source, "queue_full", total as u64);
        PushOutcome::Refused
    } else if rejected > 0 {
        stats.record_drop(source, "batch_exceeds_queue", rejected as u64);
        PushOutcome::OversizedPartial { rejected }
    } else {
        PushOutcome::Accepted
    }
}

static NEXT_HTTP_CONN_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug)]
struct PeerConnInfo {
    addr: SocketAddr,
    conn_id: u64,
}

impl Connected<IncomingStream<'_, TcpListener>> for PeerConnInfo {
    fn connect_info(stream: IncomingStream<'_, TcpListener>) -> Self {
        Self {
            addr: *stream.remote_addr(),
            conn_id: NEXT_HTTP_CONN_ID.fetch_add(1, Ordering::Relaxed),
        }
    }
}

fn apply_peer_context(
    events: &mut [TelemetryEvent],
    peer_addr: Option<SocketAddr>,
    conn_id: u64,
    local_port: u16,
    pid_resolver: Option<&Arc<dyn PidIdentityResolver>>,
) {
    let Some(peer) = peer_addr else {
        return;
    };
    let loopback_outcome = if peer.ip().is_loopback() {
        pid_resolver.map_or(LoopbackPeer::Unknown, |r| {
            r.resolve_loopback_peer(conn_id, peer, local_port)
        })
    } else {
        LoopbackPeer::Unknown
    };
    for ev in events {
        let sender = match ev {
            TelemetryEvent::Log(r) => &mut r.sender,
            TelemetryEvent::Span(r) => &mut r.sender,
            TelemetryEvent::Metric(r) => &mut r.sender,
            TelemetryEvent::Histogram(r) => &mut r.sender,
        };
        sender.peer_addr = Some(peer);
        sender.local_port = Some(local_port);
        match loopback_outcome {
            LoopbackPeer::HostPid(host_pid) => {
                sender.pid = Some(host_pid);
                sender.kernel_verified_pid = true;
            }
            LoopbackPeer::NotAnyTracked => {
                sender.pid = None;
                sender.kernel_verified_pid = true;
            }
            LoopbackPeer::Unknown => {}
        }
    }
}

// ---------------------------------------------------------------------------
// OTLP gRPC server (tonic)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct OtlpGrpcSvc {
    tx: RequestSender,
    stats: Arc<TelemetryStats>,
    pid_resolver: Option<Arc<dyn PidIdentityResolver>>,
    local_port: u16,
}

#[tonic::async_trait]
impl LogsService for OtlpGrpcSvc {
    async fn export(
        &self,
        request: Request<ExportLogsServiceRequest>,
    ) -> Result<TonicResponse<ExportLogsServiceResponse>, Status> {
        let peer_addr = request.remote_addr();
        let mut events = convert_otlp_logs(request.into_inner());
        apply_peer_context(
            &mut events,
            peer_addr,
            0,
            self.local_port,
            self.pid_resolver.as_ref(),
        );
        let partial = match try_push_events("otlp_grpc", events, &self.tx, &self.stats) {
            PushOutcome::Accepted => None,
            PushOutcome::Refused => {
                return Err(Status::unavailable("telemetry queue full; retry shortly"));
            }
            PushOutcome::OversizedPartial { rejected } => Some(ExportLogsPartialSuccess {
                rejected_log_records: i64::try_from(rejected).unwrap_or(i64::MAX),
                error_message: "batch exceeds agent queue capacity".into(),
            }),
        };
        Ok(TonicResponse::new(ExportLogsServiceResponse {
            partial_success: partial,
        }))
    }
}

#[tonic::async_trait]
impl TraceService for OtlpGrpcSvc {
    async fn export(
        &self,
        request: Request<ExportTraceServiceRequest>,
    ) -> Result<TonicResponse<ExportTraceServiceResponse>, Status> {
        let peer_addr = request.remote_addr();
        let mut events = convert_otlp_traces(request.into_inner());
        apply_peer_context(
            &mut events,
            peer_addr,
            0,
            self.local_port,
            self.pid_resolver.as_ref(),
        );
        let partial = match try_push_events("otlp_grpc", events, &self.tx, &self.stats) {
            PushOutcome::Accepted => None,
            PushOutcome::Refused => {
                return Err(Status::unavailable("telemetry queue full; retry shortly"));
            }
            PushOutcome::OversizedPartial { rejected } => Some(ExportTracePartialSuccess {
                rejected_spans: i64::try_from(rejected).unwrap_or(i64::MAX),
                error_message: "batch exceeds agent queue capacity".into(),
            }),
        };
        Ok(TonicResponse::new(ExportTraceServiceResponse {
            partial_success: partial,
        }))
    }
}

#[tonic::async_trait]
impl MetricsService for OtlpGrpcSvc {
    async fn export(
        &self,
        request: Request<ExportMetricsServiceRequest>,
    ) -> Result<TonicResponse<ExportMetricsServiceResponse>, Status> {
        let peer_addr = request.remote_addr();
        let mut events = convert_otlp_metrics(request.into_inner());
        apply_peer_context(
            &mut events,
            peer_addr,
            0,
            self.local_port,
            self.pid_resolver.as_ref(),
        );
        let partial = match try_push_events("otlp_grpc", events, &self.tx, &self.stats) {
            PushOutcome::Accepted => None,
            PushOutcome::Refused => {
                return Err(Status::unavailable("telemetry queue full; retry shortly"));
            }
            PushOutcome::OversizedPartial { rejected } => Some(ExportMetricsPartialSuccess {
                rejected_data_points: i64::try_from(rejected).unwrap_or(i64::MAX),
                error_message: "batch exceeds agent queue capacity".into(),
            }),
        };
        Ok(TonicResponse::new(ExportMetricsServiceResponse {
            partial_success: partial,
        }))
    }
}

/// Starts the OTLP gRPC server on `bind_addr` and returns its bound `SocketAddr`.
pub async fn spawn_otlp_grpc(
    bind_addr: SocketAddr,
    tx: RequestSender,
    stats: Arc<TelemetryStats>,
    pid_resolver: Option<Arc<dyn PidIdentityResolver>>,
    mut stop: watch::Receiver<bool>,
) -> anyhow::Result<SocketAddr> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    let incoming = tonic::transport::server::TcpIncoming::from(listener);
    let svc = OtlpGrpcSvc {
        tx,
        stats,
        pid_resolver,
        local_port: local_addr.port(),
    };

    let logs_svc = LogsServiceServer::new(svc.clone())
        .accept_compressed(CompressionEncoding::Gzip)
        .accept_compressed(CompressionEncoding::Zstd)
        .max_decoding_message_size(MAX_HTTP_BODY_BYTES);
    let traces_svc = TraceServiceServer::new(svc.clone())
        .accept_compressed(CompressionEncoding::Gzip)
        .accept_compressed(CompressionEncoding::Zstd)
        .max_decoding_message_size(MAX_HTTP_BODY_BYTES);
    let metrics_svc = MetricsServiceServer::new(svc)
        .accept_compressed(CompressionEncoding::Gzip)
        .accept_compressed(CompressionEncoding::Zstd)
        .max_decoding_message_size(MAX_HTTP_BODY_BYTES);

    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_service(logs_svc)
            .add_service(traces_svc)
            .add_service(metrics_svc)
            .serve_with_incoming_shutdown(incoming, async move {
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

// ---------------------------------------------------------------------------
// OTLP HTTP + Prometheus Remote Write server (axum)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct OtlpHttpState {
    tx: RequestSender,
    stats: Arc<TelemetryStats>,
    pid_resolver: Option<Arc<dyn PidIdentityResolver>>,
    local_port: u16,
    enable_remote_write: bool,
}

fn decompress_http_body(headers: &HeaderMap, raw: &[u8]) -> Result<Vec<u8>, (StatusCode, String)> {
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
        let val = if rejected > 0 {
            serde_json::json!({
                "partialSuccess": {
                    "rejectedLogRecords": rejected.to_string(),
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
        let val = if rejected > 0 {
            serde_json::json!({
                "partialSuccess": {
                    "rejectedSpans": rejected.to_string(),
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
        let val = if rejected > 0 {
            serde_json::json!({
                "partialSuccess": {
                    "rejectedDataPoints": rejected.to_string(),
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
) -> anyhow::Result<SocketAddr> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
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
        .with_state(http_state);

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

/// Fuzz entry point for OTLP protobuf decoders (logs, traces, metrics).
pub fn fuzz_otlp_proto(data: &[u8]) {
    let _ = decode_otlp_logs_proto(data);
    let _ = decode_otlp_traces_proto(data);
    let _ = decode_otlp_metrics_proto(data);
}

/// Fuzz entry point for OTLP JSON decoders (logs, traces, metrics).
pub fn fuzz_otlp_json(data: &[u8]) {
    let _ = decode_otlp_logs_json(data);
    let _ = decode_otlp_traces_json(data);
    let _ = decode_otlp_metrics_json(data);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn otlp_json_hex_ids_and_string_ints_decode_accurately() {
        let traces_json = br#"{
          "resourceSpans": [{
            "resource": {
              "attributes": [
                {"key": "service.name", "value": {"stringValue": "checkout"}},
                {"key": "deployment.environment.name", "value": {"stringValue": "prod"}}
              ]
            },
            "scopeSpans": [{
              "scope": {"name": "http"},
              "spans": [{
                "traceId": "4bf92f3577b34da6a3ce929d0e0e4736",
                "spanId": "00f067aa0ba902b7",
                "parentSpanId": "0000000000000001",
                "name": "POST /orders",
                "kind": "SPAN_KIND_SERVER",
                "startTimeUnixNano": "1700000000000000000",
                "endTimeUnixNano": "1700000000250000000",
                "status": {"code": "STATUS_CODE_OK"},
                "attributes": [{"key": "http.status_code", "value": {"intValue": "200"}}]
              }]
            }]
          }]
        }"#;
        let spans = decode_otlp_traces_json(traces_json).unwrap();
        assert_eq!(spans.len(), 1);
        match &spans[0] {
            TelemetryEvent::Span(s) => {
                assert_eq!(
                    s.trace_id,
                    [
                        0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d,
                        0x0e, 0x0e, 0x47, 0x36
                    ]
                );
                assert_eq!(s.span_id, 0x00f0_67aa_0ba9_02b7);
                assert_eq!(s.parent_span_id, 1);
                assert_eq!(s.duration_ns, 250_000_000);
                assert_eq!(s.kind, 2);
                assert_eq!(s.status, 1);
                assert_eq!(s.sender.service, "checkout");
                assert_eq!(s.sender.env, "prod");
                assert_eq!(
                    s.attrs.get("http.status_code").map(String::as_str),
                    Some("200")
                );
            }
            _ => panic!("expected span"),
        }
    }

    #[test]
    fn otlp_http_backpressure_returns_503_with_retry_after() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (tx, _rx) = mpsc::channel(1);
            // Fill the channel to trigger backpressure.
            tx.try_send(TelemetryEvent::Log(RawLog::default())).unwrap();
            let stats = Arc::new(TelemetryStats::default());
            let (stop_tx, stop_rx) = watch::channel(false);
            let addr = spawn_otlp_http(
                "127.0.0.1:0".parse().unwrap(),
                true,
                Arc::new(Mutex::new(tx)),
                Arc::clone(&stats),
                None,
                stop_rx,
            )
            .await
            .unwrap();

            let body = r#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"body":{"stringValue":"hi"}}]}]}]}"#;
            let status_and_retry = tokio::task::spawn_blocking(move || {
                let agent = ureq::Agent::config_builder()
                    .http_status_as_error(false)
                    .build()
                    .new_agent();
                let resp = agent
                    .post(&format!("http://{addr}/v1/logs"))
                    .header("Content-Type", "application/json")
                    .send(body)
                    .unwrap();
                let http_code = resp.status().as_u16();
                let retry = resp
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_owned);
                (http_code, retry)
            })
            .await
            .unwrap();
            assert_eq!(status_and_retry.0, 503);
            assert_eq!(status_and_retry.1.as_deref(), Some("2"));
            assert_eq!(stats.refused_for("otlp_http", "queue_full"), 1);
            assert_eq!(stats.drops_for("otlp_http", "queue_full"), 0);
            let _ = stop_tx.send(true);
        });
    }

    #[test]
    fn otlp_http_refuses_whole_batch_when_queue_lacks_room_instead_of_partial_success() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (tx, mut rx) = mpsc::channel(4);
            // Occupy 2 of 4 slots, leaving only 2 free.
            tx.try_send(TelemetryEvent::Log(RawLog::default())).unwrap();
            tx.try_send(TelemetryEvent::Log(RawLog::default())).unwrap();
            let stats = Arc::new(TelemetryStats::default());
            let (stop_tx, stop_rx) = watch::channel(false);
            let addr = spawn_otlp_http(
                "127.0.0.1:0".parse().unwrap(),
                false,
                Arc::new(Mutex::new(tx)),
                Arc::clone(&stats),
                None,
                stop_rx,
            )
            .await
            .unwrap();

            // Send a 3-span batch: fits in max_capacity (4) but exceeds free slots (2).
            let body = r#"{"resourceSpans":[{"scopeSpans":[{"spans":[
                {"traceId":"00000000000000000000000000000001","spanId":"0000000000000001","name":"s1"},
                {"traceId":"00000000000000000000000000000001","spanId":"0000000000000002","name":"s2"},
                {"traceId":"00000000000000000000000000000001","spanId":"0000000000000003","name":"s3"}
            ]}]}]}"#;
            let code = tokio::task::spawn_blocking(move || {
                let agent = ureq::Agent::config_builder()
                    .http_status_as_error(false)
                    .build()
                    .new_agent();
                agent
                    .post(&format!("http://{addr}/v1/traces"))
                    .header("Content-Type", "application/json")
                    .send(body)
                    .unwrap()
                    .status()
                    .as_u16()
            })
            .await
            .unwrap();
            assert_eq!(code, 503, "whole batch must be refused with 503, not 200 partialSuccess");
            assert_eq!(stats.refused_for("otlp_http", "queue_full"), 3);
            assert_eq!(stats.total_drops(), 0);
            // Channel must still hold only the 2 pre-existing logs (zero partial enqueue).
            assert_eq!(rx.len(), 2);

            // Drain queue and retry: whole batch succeeds with 200 OK.
            assert!(rx.try_recv().is_ok());
            assert!(rx.try_recv().is_ok());
            let retry_code = tokio::task::spawn_blocking(move || {
                let agent = ureq::Agent::config_builder()
                    .http_status_as_error(false)
                    .build()
                    .new_agent();
                agent
                    .post(&format!("http://{addr}/v1/traces"))
                    .header("Content-Type", "application/json")
                    .send(body)
                    .unwrap()
                    .status()
                    .as_u16()
            })
            .await
            .unwrap();
            assert_eq!(retry_code, 200);
            assert_eq!(rx.len(), 3);
            let _ = stop_tx.send(true);
        });
    }

    #[test]
    fn otlp_http_oversized_single_batch_does_not_deadlock_with_503() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            // Channel max capacity is 2; incoming single batch has 4 spans.
            let (tx, mut rx) = mpsc::channel(2);
            let stats = Arc::new(TelemetryStats::default());
            let (stop_tx, stop_rx) = watch::channel(false);
            let addr = spawn_otlp_http(
                "127.0.0.1:0".parse().unwrap(),
                false,
                Arc::new(Mutex::new(tx)),
                Arc::clone(&stats),
                None,
                stop_rx,
            )
            .await
            .unwrap();

            let body = r#"{"resourceSpans":[{"scopeSpans":[{"spans":[
                {"traceId":"00000000000000000000000000000001","spanId":"0000000000000001","name":"s1"},
                {"traceId":"00000000000000000000000000000001","spanId":"0000000000000002","name":"s2"},
                {"traceId":"00000000000000000000000000000001","spanId":"0000000000000003","name":"s3"},
                {"traceId":"00000000000000000000000000000001","spanId":"0000000000000004","name":"s4"}
            ]}]}]}"#;
            let (code, resp_body) = tokio::task::spawn_blocking(move || {
                let agent = ureq::Agent::config_builder()
                    .http_status_as_error(false)
                    .build()
                    .new_agent();
                let mut resp = agent
                    .post(&format!("http://{addr}/v1/traces"))
                    .header("Content-Type", "application/json")
                    .send(body)
                    .unwrap();
                let code = resp.status().as_u16();
                let text = resp.body_mut().read_to_string().unwrap();
                (code, text)
            })
            .await
            .unwrap();
            assert_eq!(code, 200, "oversized batch must return partialSuccess, not loop on 503");
            let parsed: serde_json::Value = serde_json::from_str(&resp_body).unwrap();
            assert_eq!(parsed["partialSuccess"]["rejectedSpans"], "2");
            assert_eq!(rx.len(), 2);
            assert_eq!(stats.drops_for("otlp_http", "batch_exceeds_queue"), 2);
            assert_eq!(stats.total_refused(), 0);
            assert!(rx.try_recv().is_ok());
            let _ = stop_tx.send(true);
        });
    }

    #[test]
    fn otlp_grpc_refuses_whole_batch_with_unavailable_and_counts_refused_separately() {
        use opentelemetry_proto::tonic::trace::v1::{ResourceSpans, ScopeSpans, Span};

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (tx, rx) = mpsc::channel(3);
            tx.try_send(TelemetryEvent::Log(RawLog::default())).unwrap();
            let stats = Arc::new(TelemetryStats::default());
            let svc = OtlpGrpcSvc {
                tx: Arc::new(Mutex::new(tx)),
                stats: Arc::clone(&stats),
                pid_resolver: None,
                local_port: 4317,
            };
            let req = ExportTraceServiceRequest {
                resource_spans: vec![ResourceSpans {
                    scope_spans: vec![ScopeSpans {
                        spans: vec![Span::default(), Span::default(), Span::default()],
                        ..ScopeSpans::default()
                    }],
                    ..ResourceSpans::default()
                }],
            };
            let err = TraceService::export(&svc, Request::new(req))
                .await
                .unwrap_err();
            assert_eq!(err.code(), tonic::Code::Unavailable);
            assert_eq!(rx.len(), 1, "no partial enqueue on UNAVAILABLE");
            assert_eq!(stats.refused_for("otlp_grpc", "queue_full"), 3);
            assert_eq!(stats.total_drops(), 0);
        });
    }

    #[test]
    fn normalizer_emits_refused_and_drops_as_separate_self_metrics() {
        use super::super::normalizer::{Normalizer, NormalizerConfig};
        use microscope_data::sanitize::{Builtin, HashKey, Sanitizer};

        let stats = Arc::new(TelemetryStats::default());
        stats.record_refused("otlp_http", "queue_full", 17);
        stats.record_drop("otlp_http", "batch_exceeds_queue", 3);

        let sanitizer = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(&[0_u8; 32]));
        let mut norm = Normalizer::new(
            NormalizerConfig::default(),
            sanitizer,
            Arc::clone(&stats),
            None,
            false,
        );
        let batches = norm.cut_batches(1_700_000_000_000_000_000);
        assert_eq!(batches.len(), 1);
        let metrics = batches[0].metrics.as_ref().expect("self-metrics batch");
        let by_name: BTreeMap<&str, f64> = metrics
            .points
            .iter()
            .map(|p| (p.metric.as_str(), p.value))
            .collect();
        assert_eq!(by_name.get("microscope.agent.refused"), Some(&17.0));
        assert_eq!(by_name.get("microscope.agent.drops"), Some(&3.0));
    }

    #[test]
    fn otlp_http_payload_too_large_is_counted_as_drop() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (tx, _rx) = mpsc::channel(16);
            let stats = Arc::new(TelemetryStats::default());
            let (stop_tx, stop_rx) = watch::channel(false);
            let addr = spawn_otlp_http(
                "127.0.0.1:0".parse().unwrap(),
                true,
                Arc::new(Mutex::new(tx)),
                Arc::clone(&stats),
                None,
                stop_rx,
            )
            .await
            .unwrap();

            // Send a small gzip stream that decompresses beyond MAX_DECOMPRESSED_BYTES (32 MiB).
            let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            let zeros = vec![b' '; 1024 * 1024];
            for _ in 0..33 {
                std::io::Write::write_all(&mut gz, &zeros).unwrap();
            }
            let compressed = gz.finish().unwrap();
            assert!(compressed.len() < 1024 * 1024);

            let http_code = tokio::task::spawn_blocking(move || {
                let agent = ureq::Agent::config_builder()
                    .http_status_as_error(false)
                    .build()
                    .new_agent();
                agent
                    .post(&format!("http://{addr}/v1/traces"))
                    .header("Content-Type", "application/json")
                    .header("Content-Encoding", "gzip")
                    .send(&compressed[..])
                    .unwrap()
                    .status()
                    .as_u16()
            })
            .await
            .unwrap();
            assert_eq!(http_code, 413);
            assert_eq!(stats.drops_for("otlp_http", "payload_too_large"), 1);

            // Also test raw body exceeding MAX_HTTP_BODY_BYTES (16 MiB) on /api/v1/write.
            let oversized = vec![b'a'; MAX_HTTP_BODY_BYTES + 1];
            let rw_status = tokio::task::spawn_blocking(move || {
                let agent = ureq::Agent::config_builder()
                    .http_status_as_error(false)
                    .build()
                    .new_agent();
                agent
                    .post(&format!("http://{addr}/api/v1/write"))
                    .send(&oversized[..])
                    .unwrap()
                    .status()
                    .as_u16()
            })
            .await
            .unwrap();
            assert_eq!(rw_status, 413);
            assert_eq!(
                stats.drops_for("prometheus_remote_write", "payload_too_large"),
                1
            );
            let _ = stop_tx.send(true);
        });
    }
}
