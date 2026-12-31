//! OTLP protobuf decoders, gRPC (`tonic`) server, and HTTP/remote-write (`axum`) server.
//!
//! Supports gzip/zstd compression, partial-success reporting, and `503`/`UNAVAILABLE` backpressure.

mod convert;
mod grpc;
mod http;
#[cfg(test)]
mod tests;

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex, PoisonError},
};

use tokio::sync::mpsc;

use crate::{
    identity::PidIdentityResolver,
    normalizer::{TelemetryEvent, TelemetryStats, unix_now_ns},
    otlp_json::{decode_otlp_logs_json, decode_otlp_metrics_json, decode_otlp_traces_json},
    peer_identity::LoopbackPeer,
};

pub use convert::{
    convert_otlp_logs, convert_otlp_metrics, convert_otlp_traces, decode_otlp_logs_proto,
    decode_otlp_metrics_proto, decode_otlp_traces_proto,
};
pub use grpc::spawn_otlp_grpc;
pub use http::spawn_otlp_http;

pub(crate) const MAX_HTTP_BODY_BYTES: usize = 16 * 1024 * 1024;
pub(crate) const MAX_DECOMPRESSED_BYTES: usize = 32 * 1024 * 1024;

/// Locked while a request is queued, so whoever holds the lock sees only whole requests.
pub type RequestSender = Arc<Mutex<mpsc::Sender<TelemetryEvent>>>;

pub(super) enum PushOutcome {
    /// Entire batch accepted into the channel.
    Accepted,
    /// Whole batch refused (0 events accepted); caller should return 503 / `UNAVAILABLE`
    /// so the client retries instead of losing data.
    Refused,
    /// Single batch exceeded the channel's total capacity, so only what fit was accepted
    /// and the remainder was dropped to prevent an infinite retry loop.
    OversizedPartial { rejected: usize },
}

pub(super) fn try_push_events(
    source: &str,
    events: Vec<TelemetryEvent>,
    tx: &RequestSender,
    stats: &TelemetryStats,
) -> PushOutcome {
    let total = events.len();
    if total == 0 {
        return PushOutcome::Accepted;
    }
    let (accepted, rejected, closed, depth, max_cap) = {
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
            let depth = max_cap.saturating_sub(guard.capacity());
            drop(guard);
            stats.update_queue_occupancy(depth, max_cap);
            return match res {
                Ok(()) => {
                    stats.record_accepted(source, None, unix_now_ns());
                    PushOutcome::Accepted
                }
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
        let mut closed = false;
        for ev in events {
            match guard.try_send(ev) {
                Ok(()) => accepted += 1,
                Err(mpsc::error::TrySendError::Full(_)) => rejected += 1,
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    closed = true;
                    rejected += 1;
                }
            }
        }
        let depth = max_cap.saturating_sub(guard.capacity());
        drop(guard);
        (accepted, rejected, closed, depth, max_cap)
    };
    stats.update_queue_occupancy(depth, max_cap);

    if accepted == 0 {
        if closed {
            stats.record_drop(source, "queue_closed", total as u64);
        } else {
            stats.record_refused(source, "queue_full", total as u64);
        }
        PushOutcome::Refused
    } else if rejected > 0 {
        stats.record_accepted(source, None, unix_now_ns());
        stats.record_drop(source, "batch_exceeds_queue", rejected as u64);
        PushOutcome::OversizedPartial { rejected }
    } else {
        stats.record_accepted(source, None, unix_now_ns());
        PushOutcome::Accepted
    }
}

pub(super) fn apply_peer_context(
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
