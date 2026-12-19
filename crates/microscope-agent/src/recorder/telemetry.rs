use std::sync::{Arc, Condvar, Mutex, PoisonError};

use microscope_data::sanitize::{
    sanitize_logs_chunk, sanitize_metrics_chunk, sanitize_traces_chunk,
};

use super::{Config, MAX_POST_BYTES, RecordConfig, SharedState, build_sanitizers, unix_now_ns};
use crate::telemetry::{
    TelemetryConfig, TelemetryRuntime,
    normalizer::{
        NormalizedBatch, NormalizerConfig, ObservedPidContext, PidIdentityResolver, TelemetrySink,
    },
};

#[derive(Default)]
pub(super) struct Tracked(std::sync::RwLock<std::collections::BTreeMap<u32, ObservedPidContext>>);

impl Tracked {
    pub(super) fn update(&self, targets: &[super::PlannedTarget]) {
        let snapshot = targets
            .iter()
            .map(|target| {
                let p = &target.selected;
                (
                    p.pid,
                    ObservedPidContext {
                        process: p.meta.comm.clone(),
                        service: p.service.clone(),
                        project: p.project.clone(),
                        container: p.meta.container_name.clone().unwrap_or_default(),
                        namespace: p.meta.k8s_namespace.clone().unwrap_or_default(),
                        pod: p.meta.k8s_pod_name.clone(),
                    },
                )
            })
            .collect();
        *self.0.write().unwrap_or_else(PoisonError::into_inner) = snapshot;
    }
}

impl PidIdentityResolver for Tracked {
    fn resolve_pid(&self, pid: u32) -> Option<ObservedPidContext> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&pid)
            .cloned()
    }

    fn tracked_pids(&self) -> Vec<u32> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .copied()
            .collect()
    }
}

struct SpoolSink(Arc<(Mutex<SharedState>, Condvar)>);

struct EngineLifecycleBpf(microscope_engine::agent_hooks::LifecycleBpf);

impl crate::telemetry::host_metrics::LifecycleSource for EngineLifecycleBpf {
    fn drain(&mut self) -> Vec<crate::telemetry::host_metrics::LifecycleEvent> {
        use crate::telemetry::host_metrics::{LifecycleEvent, LifecycleKind};
        use microscope_engine::agent_hooks::LifecycleKind as RawKind;

        self.0
            .drain()
            .into_iter()
            .map(|ev| LifecycleEvent {
                ts_ns: ev.ts_ns,
                kind: match ev.kind {
                    RawKind::Exec => LifecycleKind::Exec,
                    RawKind::Exit => LifecycleKind::Exit,
                    RawKind::OomKill => LifecycleKind::OomKill,
                },
                pid: ev.pid,
                tgid: ev.tgid,
                ppid: ev.ppid,
                exit_code: ev.exit_code,
                comm: ev.comm,
                filename: ev.filename,
            })
            .collect()
    }
}

#[must_use]
pub fn lifecycle_starter() -> crate::telemetry::host_metrics::LifecycleStarter {
    Box::new(|| {
        let bpf = microscope_engine::agent_hooks::LifecycleBpf::start()?;
        Ok(Box::new(EngineLifecycleBpf(bpf)))
    })
}

impl TelemetrySink for SpoolSink {
    fn emit(&mut self, mut batch: NormalizedBatch) -> anyhow::Result<()> {
        let (lock, wake) = &*self.0;
        let (id, number, policy, sanitizer) = {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            let id = state
                .auth
                .agent_id
                .ok_or_else(|| anyhow::anyhow!("no spool owner"))?;
            let number = state.spool.spool.allocate_chunk()?;
            let sanitizer = batch
                .project
                .as_ref()
                .and_then(|p| state.policy.project_sanitizers.get(&p.to_ascii_lowercase()))
                .unwrap_or(&state.policy.sanitizer);
            (
                id,
                number,
                state.policy.applied_sanitizer_version,
                Arc::clone(sanitizer),
            )
        };

        // The server acknowledges the number inside each part, not the spool filename.
        if let Some(chunk) = &mut batch.logs {
            chunk.meta.number = number;
            chunk.meta.policy = policy;
            if policy != 0 {
                sanitize_logs_chunk(chunk, &sanitizer);
            }
        }
        if let Some(chunk) = &mut batch.traces {
            chunk.meta.number = number;
            chunk.meta.policy = policy;
            if policy != 0 {
                sanitize_traces_chunk(chunk, &sanitizer);
            }
        }
        if let Some(chunk) = &mut batch.metrics {
            chunk.meta.number = number;
            chunk.meta.policy = policy;
            if policy != 0 {
                sanitize_metrics_chunk(chunk, &sanitizer);
            }
        }

        let posts = batch.encode_posts(0, 0, id, unix_now_ns(), MAX_POST_BYTES)?;
        if posts.len() > 1 {
            // Each independently acknowledged post needs a distinct durable sequence.
            let logs = batch.logs.take();
            let traces = batch.traces.take();
            if logs.is_some() {
                self.emit(NormalizedBatch {
                    logs,
                    project: batch.project.clone(),
                    ..Default::default()
                })?;
            }
            if traces.is_some() {
                self.emit(NormalizedBatch {
                    traces,
                    project: batch.project.clone(),
                    ..Default::default()
                })?;
            }
            if batch.metrics.is_some() {
                self.emit(batch)?;
            }
        } else if let Some(post) = posts.first() {
            let mut state = lock.lock().unwrap_or_else(PoisonError::into_inner);
            anyhow::ensure!(state.auth.agent_id == Some(id), "spool owner changed");
            state.spool.spool.push_raw_post(number, post)?;
            state.spool.seq = state.spool.seq.saturating_add(1);
            drop(state);
            wake.notify_all();
        }
        Ok(())
    }
}

pub(super) fn start(
    config: &Config,
    record: &RecordConfig,
    node: &str,
    agent_id: u64,
    cluster: bool,
    shared: Arc<(Mutex<SharedState>, Condvar)>,
) -> anyhow::Result<TelemetryRuntime> {
    let cfg = if cluster {
        let mut cfg = TelemetryConfig::disabled();
        cfg.k8s.enabled = true;
        cfg.chunk_ms = config.telemetry.chunk_ms;
        cfg
    } else {
        config.telemetry.clone()
    };
    let checkpoint = config.state_dir.join("counters.bin");
    let prior = checkpoint.try_exists()?;
    let state = shared.0.lock().unwrap_or_else(PoisonError::into_inner);
    let remote_rules = Arc::clone(&state.policy.telemetry_rules);
    let tracked = Arc::clone(&state.policy.tracked);
    drop(state);
    let normalizer = NormalizerConfig {
        agent_id,
        rules: if cluster {
            Vec::new()
        } else {
            record.rules.clone()
        },
        remote_rules,
        default_project: record.default_project.clone(),
        default_env: config.tags.get("environment").cloned().unwrap_or_default(),
        host_name: node.to_owned(),
        checkpoint_path: Some(checkpoint),
        ..Default::default()
    };
    let (local, _) = build_sanitizers(&config.sanitize, None);
    let sanitizer =
        Arc::try_unwrap(local).map_err(|_| anyhow::anyhow!("shared local sanitizer"))?;
    let runtime = TelemetryRuntime::start(
        &cfg,
        normalizer,
        sanitizer,
        Some(tracked),
        prior,
        Box::new(SpoolSink(shared)),
    )?;
    runtime.start_sources_with_lifecycle(
        &cfg,
        &config.state_dir,
        node,
        record.default_project.clone(),
        cluster,
        cfg.host_metrics.lifecycle_bpf.then(lifecycle_starter),
    );
    if cfg.k8s.enabled {
        crate::telemetry::k8s::start(
            &runtime,
            node,
            &config.state_dir,
            cluster,
            record.default_project.clone(),
        );
    }
    Ok(runtime)
}

#[cfg(test)]
mod lifecycle_bpf_tests {
    use super::*;
    use crate::telemetry::{
        host_metrics::{LifecycleSource as _, lifecycle_event_to_telemetry},
        normalizer::TelemetryEvent,
    };
    use microscope_data::sanitize::{Builtin, HashKey, Sanitizer};

    #[test]
    #[ignore = "needs CAP_BPF and CAP_PERFMON via the microscope-bpf launcher"]
    fn live_lifecycle_records_child_exec_and_exit_status() {
        let mut bpf = EngineLifecycleBpf(
            microscope_engine::agent_hooks::LifecycleBpf::start().expect("start LifecycleBpf"),
        );
        let mut child = std::process::Command::new("sh")
            .args(["-c", "exit 37"])
            .spawn()
            .expect("spawn sh");
        assert_eq!(child.wait().expect("wait sh").code(), Some(37));
        let san = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"test"));
        let logs: Vec<_> = bpf
            .drain()
            .into_iter()
            .filter(|ev| ev.pid == child.id())
            .map(|ev| {
                let TelemetryEvent::Log(log) = lifecycle_event_to_telemetry(&ev, None, None, &san)
                else {
                    unreachable!()
                };
                log
            })
            .collect();
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].event, "process_exec");
        assert_eq!(
            logs[0].attrs["process.ppid"],
            std::process::id().to_string()
        );
        assert_eq!(logs[1].event, "process_exit");
        assert_eq!(logs[1].attrs["process.exit_code"], "37");
    }
}
