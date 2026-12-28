//! Telemetry integration, multi-language SDK fixture, OTLP gRPC, and spool
//! round-trip tests.

use std::{
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

use microscope_data::sanitize::{Builtin, HashKey, Sanitizer};
use opentelemetry_proto::tonic::{
    collector::logs::v1::{ExportLogsServiceRequest, logs_service_client::LogsServiceClient},
    common::v1::{AnyValue, KeyValue, any_value},
    logs::v1::{LogRecord as ProtoLogRecord, ResourceLogs, ScopeLogs},
    resource::v1::Resource,
};

use super::{
    TelemetryConfig, TelemetryRuntime,
    normalizer::{
        NormalizedBatch, Normalizer, NormalizerConfig, RawLog, TelemetryEvent, TelemetrySink,
        TelemetryStats,
    },
};

struct CollectSink(Arc<(Mutex<Vec<NormalizedBatch>>, Condvar)>);

impl TelemetrySink for CollectSink {
    fn emit(&mut self, batch: NormalizedBatch) -> anyhow::Result<()> {
        let (lock, cv) = &*self.0;
        lock.lock().unwrap().push(batch);
        cv.notify_all();
        Ok(())
    }
}

fn wait_until(
    out: &Arc<(Mutex<Vec<NormalizedBatch>>, Condvar)>,
    timeout: Duration,
    pred: impl Fn(&[NormalizedBatch]) -> bool,
) {
    let deadline = Instant::now() + timeout;
    let (lock, cv) = &**out;
    let mut guard = lock.lock().unwrap();
    while !pred(&guard) {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        guard = cv.wait_timeout(guard, rem).unwrap().0;
    }
    drop(guard);
}

fn test_sanitizer() -> Sanitizer {
    Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"phase4-test"))
}

#[test]
fn otlp_grpc_receives_compressed_logs_end_to_end() {
    let mut cfg = TelemetryConfig::disabled();
    cfg.otlp_grpc.enabled = true;
    cfg.otlp_grpc.bind = "127.0.0.1:0".parse().unwrap();
    cfg.chunk_ms = 80;

    let out = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
    let runtime = TelemetryRuntime::start(
        &cfg,
        NormalizerConfig {
            agent_id: 9,
            default_project: Some("grpc-proj".into()),
            ..NormalizerConfig::default()
        },
        test_sanitizer(),
        None,
        false,
        Box::new(CollectSink(Arc::clone(&out))),
    )
    .unwrap();
    let grpc_addr = runtime.bound.otlp_grpc.unwrap();

    let client_rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    client_rt.block_on(async move {
        let mut client = LogsServiceClient::connect(format!("http://{grpc_addr}"))
            .await
            .unwrap()
            .send_compressed(tonic::codec::CompressionEncoding::Gzip);
        let req = ExportLogsServiceRequest {
            resource_logs: vec![ResourceLogs {
                resource: Some(Resource {
                    attributes: vec![KeyValue {
                        key: "service.name".into(),
                        value: Some(AnyValue {
                            value: Some(any_value::Value::StringValue("grpc-svc".into())),
                        }),
                        key_strindex: 0,
                    }],
                    ..Resource::default()
                }),
                scope_logs: vec![ScopeLogs {
                    log_records: vec![ProtoLogRecord {
                        time_unix_nano: 1_700_000_000_000_000_000,
                        severity_number: 17,
                        body: Some(AnyValue {
                            value: Some(any_value::Value::StringValue(
                                "hello over grpc gzip".into(),
                            )),
                        }),
                        ..ProtoLogRecord::default()
                    }],
                    ..ScopeLogs::default()
                }],
                ..ResourceLogs::default()
            }],
        };
        let resp = client.export(req).await.unwrap().into_inner();
        assert!(resp.partial_success.is_none());
    });

    wait_until(&out, Duration::from_secs(5), |batches| {
        batches
            .iter()
            .filter_map(|b| b.logs.as_ref())
            .flat_map(|c| &c.records)
            .any(|r| r.service == "grpc-svc" && r.body == "hello over grpc gzip")
    });
    runtime.stop();

    let found = {
        let batches = out.0.lock().unwrap();
        batches
            .iter()
            .filter_map(|b| b.logs.as_ref())
            .flat_map(|c| &c.records)
            .any(|r| r.service == "grpc-svc" && r.body == "hello over grpc gzip")
    };
    assert!(found, "OTLP gRPC gzip log must reach normalizer sink");
}

#[test]
fn telemetry_multipart_post_round_trips_through_spool() {
    let dir = crate::scratch::Scratch::new();
    let mut spool = crate::spool::Spool::open(dir.path(), 8 * 1024 * 1024).unwrap();
    let stats = Arc::new(TelemetryStats::default());
    let mut norm = Normalizer::new(
        NormalizerConfig {
            agent_id: 55,
            default_project: Some("spool-proj".into()),
            ..NormalizerConfig::default()
        },
        test_sanitizer(),
        stats,
        None,
        false,
    );
    norm.ingest(TelemetryEvent::Log(RawLog {
        ts_ns: 1_700_000_000_000_000_000,
        observed_ts_ns: 1_700_000_000_000_000_000,
        severity: 17,
        body: "spooled telemetry log".into(),
        ..RawLog::default()
    }));
    let batches = norm.cut_batches(1_700_000_005_000_000_000);
    let posts = batches[0]
        .encode_posts(
            1,
            2,
            55,
            1_700_000_005_000_000_000,
            crate::spool::MAX_POST_BYTES,
        )
        .unwrap();
    assert_eq!(posts.len(), 1);
    let number = spool.allocate_chunk().unwrap();
    let written = spool.push_raw_post(number, &posts[0]).unwrap();
    assert!(written > 0);

    let sanitizer = test_sanitizer();
    let batch = spool
        .peek_batch(
            crate::spool::MAX_POST_BYTES,
            55,
            1_700_000_006_000_000_000,
            &sanitizer,
        )
        .unwrap()
        .expect("telemetry post must dequeue from spool");
    // The batch re-packs the chunk's parts, so compare what they decode to.
    let logs = |post: &[u8]| {
        let reader = microscope_data::object::ObjectReader::open(post).unwrap();
        assert_eq!(reader.parts().len(), 1);
        let sections = reader.part_sections(0, None).unwrap();
        microscope_data::object::decode_logs_sections(&sections).unwrap()
    };
    assert_eq!(logs(batch.post.as_bytes()), logs(&posts[0]));
    assert_eq!(spool.ack(batch.owner_gen, &batch.numbers).unwrap(), 1);
    assert!(spool.is_empty());
}
