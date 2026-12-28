//! In-cluster collector for scripts/kind.sh. Use the real agent sources with the CLI's local store.

#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::{
    collections::BTreeSet,
    fs,
    path::Path,
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant},
};

#[cfg(target_os = "linux")]
use microscope_agent::telemetry::{
    Error as TelemetryError, Result as TelemetryResult, TelemetryConfig, TelemetryRuntime,
    lifecycle_starter,
    normalizer::{NormalizedBatch, NormalizerConfig, TelemetrySink},
};
use microscope_cli::local_store::LocalStore;
#[cfg(not(target_os = "linux"))]
use microscope_cli::microscope_telemetry::{
    Error as TelemetryError, Result as TelemetryResult, TelemetryConfig, TelemetryRuntime,
    normalizer::{NormalizedBatch, NormalizerConfig, TelemetrySink},
};
use microscope_data::sanitize::{Builtin, HashKey, Sanitizer};

struct Sink {
    store: Arc<Mutex<LocalStore>>,
    observed: mpsc::Sender<String>,
}

impl TelemetrySink for Sink {
    fn emit(&mut self, batch: NormalizedBatch) -> TelemetryResult<()> {
        self.emit_inner(batch).map_err(TelemetryError::sink)
    }
}

impl Sink {
    fn emit_inner(&self, mut batch: NormalizedBatch) -> anyhow::Result<()> {
        // The lifecycle probe sees the host. Never export unrelated process activity.
        if let Some(logs) = &mut batch.logs {
            logs.records.retain(|r| match r.event.as_str() {
                "oom_kill" => {
                    fs::read_to_string("/test/trigger").is_ok_and(|pid| pid == r.pid.to_string())
                }
                "container_restart" | "k8s_event" => r
                    .resource
                    .get("k8s.pod.name")
                    .is_some_and(|p| p == "victim"),
                _ => false,
            });
        }
        self.store
            .lock()
            .expect("lock store")
            .ingest_batch(&batch, "kind")?;
        if let Some(logs) = batch.logs {
            for r in logs.records {
                if r.event != "container_restart"
                    || r.attrs.get("restart_count").is_some_and(|v| v == "1")
                {
                    self.observed.send(r.event)?;
                }
            }
        }
        if batch
            .metrics
            .is_some_and(|m| m.points.iter().any(|p| p.metric == "kind_restart_value"))
        {
            self.observed.send("scrape".into())?;
        }
        Ok(())
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() -> anyhow::Result<()> {
    let node = std::env::var("KIND_TEST_NODE")?;
    let dir = Path::new("/out");
    let store = Arc::new(Mutex::new(LocalStore::open(&dir.join("telemetry.duckdb"))?));
    let (tx, rx) = mpsc::channel();
    let mut runtimes = Vec::new();
    for cluster in [false, true] {
        let mut cfg = TelemetryConfig::disabled();
        cfg.chunk_ms = 250;
        cfg.k8s.enabled = true;
        cfg.host_metrics.enabled = !cluster;
        cfg.prometheus.scrape_enabled = !cluster;
        cfg.prometheus.interval_secs = 1;
        let runtime = TelemetryRuntime::start(
            &cfg,
            NormalizerConfig {
                default_project: Some("kind".into()),
                ..NormalizerConfig::default()
            },
            Sanitizer::new(&Builtin::DEFAULT, vec![], HashKey::new(b"kind-test")),
            None,
            false,
            Box::new(Sink {
                store: Arc::clone(&store),
                observed: tx.clone(),
            }),
        )?;
        runtime.start_sources_with_lifecycle(
            &cfg,
            dir,
            &node,
            None,
            cluster,
            cfg.host_metrics.lifecycle_bpf.then(lifecycle_starter),
        );
        if cfg.k8s.enabled {
            microscope_agent::telemetry::k8s::start(&runtime, &node, dir, cluster, None);
        }
        runtimes.push(runtime);
    }
    fs::write(dir.join("started"), [])?;
    let mut pending = BTreeSet::from(["oom_kill", "container_restart", "k8s_event", "scrape"]);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !pending.is_empty() {
        let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) else {
            break;
        };
        pending.remove(event.as_str());
    }
    for runtime in runtimes {
        eprintln!("{:?}", runtime.stats.snapshot());
        runtime.stop();
    }
    anyhow::ensure!(pending.is_empty(), "missing signals: {pending:?}");
    Ok(())
}
