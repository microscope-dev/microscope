//! OTLP gRPC server (`tonic`).

use std::{net::SocketAddr, sync::Arc};

use axum::extract::ConnectInfo;
use opentelemetry_proto::tonic::collector::{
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
};
use tokio::{net::TcpListener, sync::watch};
use tonic::{
    Request, Response as TonicResponse, Status, codec::CompressionEncoding, service::Routes,
};

use crate::{Result, identity::PidIdentityResolver, normalizer::TelemetryStats};

use super::{
    MAX_HTTP_BODY_BYTES, PushOutcome, RequestSender, apply_peer_context,
    convert::{convert_otlp_logs, convert_otlp_metrics, convert_otlp_traces},
    http::PeerConnInfo,
    try_push_events,
};

#[derive(Clone)]
pub(super) struct OtlpGrpcSvc {
    pub(super) tx: RequestSender,
    pub(super) stats: Arc<TelemetryStats>,
    pub(super) pid_resolver: Option<Arc<dyn PidIdentityResolver>>,
    pub(super) local_port: u16,
}

/// Who sent a request, on the HTTP server or on the one below.
fn peer<T>(request: &Request<T>) -> (Option<SocketAddr>, u64) {
    let http = request.extensions().get::<ConnectInfo<PeerConnInfo>>();
    http.map_or_else(
        || (request.remote_addr(), 0),
        |ConnectInfo(peer)| (Some(peer.addr), peer.conn_id),
    )
}

#[tonic::async_trait]
impl LogsService for OtlpGrpcSvc {
    async fn export(
        &self,
        request: Request<ExportLogsServiceRequest>,
    ) -> std::result::Result<TonicResponse<ExportLogsServiceResponse>, Status> {
        let (peer_addr, conn_id) = peer(&request);
        let mut events = convert_otlp_logs(request.into_inner());
        apply_peer_context(
            &mut events,
            peer_addr,
            conn_id,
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
    ) -> std::result::Result<TonicResponse<ExportTraceServiceResponse>, Status> {
        let (peer_addr, conn_id) = peer(&request);
        let mut events = convert_otlp_traces(request.into_inner());
        apply_peer_context(
            &mut events,
            peer_addr,
            conn_id,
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
    ) -> std::result::Result<TonicResponse<ExportMetricsServiceResponse>, Status> {
        let (peer_addr, conn_id) = peer(&request);
        let mut events = convert_otlp_metrics(request.into_inner());
        apply_peer_context(
            &mut events,
            peer_addr,
            conn_id,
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

pub(super) fn routes(svc: OtlpGrpcSvc) -> Routes {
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

    Routes::new(logs_svc)
        .add_service(traces_svc)
        .add_service(metrics_svc)
}

/// Starts the OTLP gRPC server on `bind_addr` and returns its bound `SocketAddr`.
pub async fn spawn_otlp_grpc(
    bind_addr: SocketAddr,
    tx: RequestSender,
    stats: Arc<TelemetryStats>,
    pid_resolver: Option<Arc<dyn PidIdentityResolver>>,
    mut stop: watch::Receiver<bool>,
) -> Result<SocketAddr> {
    let listener = TcpListener::bind(bind_addr).await?;
    let local_addr = listener.local_addr()?;
    let incoming = tonic::transport::server::TcpIncoming::from(listener);
    let svc = OtlpGrpcSvc {
        tx,
        stats,
        pid_resolver,
        local_port: local_addr.port(),
    };

    tokio::spawn(async move {
        let _ = tonic::transport::Server::builder()
            .add_routes(routes(svc))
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
