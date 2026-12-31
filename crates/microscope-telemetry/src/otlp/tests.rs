use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

use opentelemetry_proto::tonic::collector::trace::v1::{
    ExportTraceServiceRequest, trace_service_server::TraceService,
};
use tokio::sync::{mpsc, watch};
use tonic::Request;

use crate::{
    normalizer::{RawLog, TelemetryEvent, TelemetryStats},
    otlp_json::decode_otlp_traces_json,
};

use super::{MAX_HTTP_BODY_BYTES, grpc::OtlpGrpcSvc, spawn_otlp_http};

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
                    0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e,
                    0x0e, 0x47, 0x36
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

        let body =
            r#"{"resourceLogs":[{"scopeLogs":[{"logRecords":[{"body":{"stringValue":"hi"}}]}]}]}"#;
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
        assert_eq!(
            code, 503,
            "whole batch must be refused with 503, not 200 partialSuccess"
        );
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
        assert_eq!(
            code, 200,
            "oversized batch must return partialSuccess, not loop on 503"
        );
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
    use crate::normalizer::{Normalizer, NormalizerConfig};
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

/// `microscope run` gives a program one address, the HTTP one. An exporter that
/// the program set up for gRPC, as Rust's `with_tonic()`, sends there too.
#[tokio::test]
async fn the_http_address_takes_grpc_as_well() {
    use opentelemetry_proto::tonic::{
        collector::trace::v1::trace_service_client::TraceServiceClient,
        trace::v1::{ResourceSpans, ScopeSpans, Span},
    };

    let (tx, mut rx) = mpsc::channel(16);
    let stats = Arc::new(TelemetryStats::default());
    let (stop_tx, stop_rx) = watch::channel(false);
    let bind = "127.0.0.1:0".parse().unwrap();
    let tx = Arc::new(Mutex::new(tx));
    let addr = spawn_otlp_http(bind, true, tx, stats, None, stop_rx)
        .await
        .unwrap();

    let request = ExportTraceServiceRequest {
        resource_spans: vec![ResourceSpans {
            scope_spans: vec![ScopeSpans {
                spans: vec![Span {
                    name: "over grpc".to_owned(),
                    ..Span::default()
                }],
                ..ScopeSpans::default()
            }],
            ..ResourceSpans::default()
        }],
    };
    TraceServiceClient::connect(format!("http://{addr}"))
        .await
        .unwrap()
        .export(request)
        .await
        .unwrap();
    let Some(TelemetryEvent::Span(span)) = rx.recv().await else {
        panic!("expected a span");
    };
    assert_eq!(span.name, "over grpc");
    assert_eq!(span.sender.local_port, Some(addr.port()));
    assert!(span.sender.peer_addr.is_some(), "{:?}", span.sender);

    let unknown = tokio::task::spawn_blocking(move || {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .new_agent();
        let url = format!("http://{addr}/v1/unknown");
        agent.post(&url).send("{}").unwrap().status().as_u16()
    });
    assert_eq!(unknown.await.unwrap(), 404);
    let _ = stop_tx.send(true);
}

#[test]
fn oversized_batch_on_closed_channel_counts_queue_closed_drop_not_refused() {
    let (tx, rx) = mpsc::channel::<TelemetryEvent>(2);
    drop(rx);
    let req_tx: super::RequestSender = Arc::new(Mutex::new(tx));
    let stats = TelemetryStats::default();
    let events = vec![
        TelemetryEvent::Log(RawLog::default()),
        TelemetryEvent::Log(RawLog::default()),
        TelemetryEvent::Log(RawLog::default()),
        TelemetryEvent::Log(RawLog::default()),
    ];
    let outcome = super::try_push_events("otlp_http", events, &req_tx, &stats);
    assert!(matches!(outcome, super::PushOutcome::Refused));
    assert_eq!(stats.drops_for("otlp_http", "queue_closed"), 4);
    assert_eq!(stats.total_refused(), 0);
}
