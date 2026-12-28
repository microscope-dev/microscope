use std::{
    collections::{BTreeMap, BTreeSet},
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use microscope_data::sanitize::{
    sanitize_logs_chunk, sanitize_metrics_chunk, sanitize_traces_chunk,
};

use super::{Config, MAX_POST_BYTES, RecordConfig, SharedState, build_sanitizers, unix_now_ns};
use crate::{
    select::ProcessMetadata,
    telemetry::{
        TelemetryConfig, TelemetryRuntime,
        normalizer::{
            NormalizedBatch, NormalizerConfig, ObservedPidContext, PidIdentityResolver,
            RawSenderContext, TelemetrySink, resolve_sender_against,
        },
        peer_identity::{LoopbackPeer, LoopbackPeerCache},
    },
};

#[derive(Default)]
struct TrackedSnapshot {
    entries: Vec<ObservedPidContext>,
    by_host_pid: BTreeMap<u32, usize>,
    tracked_pids: Vec<u32>,
    unassigned_pids: Vec<u32>,
}

#[derive(Default)]
pub(super) struct Tracked {
    snapshot: std::sync::RwLock<TrackedSnapshot>,
    pid_gen: AtomicU64,
    loopback_cache: LoopbackPeerCache,
}

impl Tracked {
    pub(super) fn update(
        &self,
        targets: &[super::PlannedTarget],
        unmatched: &[ProcessMetadata],
        container_ips: &BTreeMap<u32, Vec<IpAddr>>,
    ) {
        let mut entries = Vec::with_capacity(targets.len().saturating_add(unmatched.len()));
        let mut by_host_pid = BTreeMap::new();
        let mut tracked_pids = Vec::with_capacity(targets.len());
        let mut unassigned_pids = Vec::with_capacity(unmatched.len());
        for target in targets {
            let p = &target.selected;
            let idx = entries.len();
            entries.push(ObservedPidContext {
                host_pid: Some(p.pid),
                ns_pid: p.meta.ns_pid,
                process: p.meta.comm.clone(),
                executable_name: p.meta.exe_name.clone(),
                executable_path: p.meta.exe_path.clone(),
                command_args: p.meta.command_args.clone(),
                service: p.service.clone(),
                project: p.project.clone(),
                container_id: p.meta.container_id.clone(),
                container: p.meta.container_name.clone().unwrap_or_default(),
                namespace: p.meta.k8s_namespace.clone().unwrap_or_default(),
                pod: p.meta.k8s_pod_name.clone(),
                pod_uid: p.meta.k8s_pod_uid.clone(),
                container_ips: container_ips.get(&p.pid).cloned().unwrap_or_default(),
                unassigned: false,
            });
            by_host_pid.insert(p.pid, idx);
            tracked_pids.push(p.pid);
        }
        for meta in unmatched {
            if by_host_pid.contains_key(&meta.pid) {
                continue;
            }
            let idx = entries.len();
            entries.push(ObservedPidContext {
                host_pid: Some(meta.pid),
                ns_pid: meta.ns_pid,
                process: meta.comm.clone(),
                executable_name: meta.exe_name.clone(),
                executable_path: meta.exe_path.clone(),
                command_args: meta.command_args.clone(),
                service: meta.env_service.clone().unwrap_or_default(),
                project: None,
                container_id: meta.container_id.clone(),
                container: meta.container_name.clone().unwrap_or_default(),
                namespace: meta.k8s_namespace.clone().unwrap_or_default(),
                pod: meta.k8s_pod_name.clone(),
                pod_uid: meta.k8s_pod_uid.clone(),
                container_ips: container_ips.get(&meta.pid).cloned().unwrap_or_default(),
                unassigned: true,
            });
            by_host_pid.insert(meta.pid, idx);
            unassigned_pids.push(meta.pid);
        }
        let (pids_changed, live_pids) = {
            let mut guard = self
                .snapshot
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let changed =
                guard.tracked_pids != tracked_pids || guard.unassigned_pids != unassigned_pids;
            let live = changed.then(|| {
                tracked_pids
                    .iter()
                    .chain(unassigned_pids.iter())
                    .copied()
                    .collect::<BTreeSet<u32>>()
            });
            *guard = TrackedSnapshot {
                entries,
                by_host_pid,
                tracked_pids,
                unassigned_pids,
            };
            drop(guard);
            (changed, live)
        };
        if pids_changed {
            self.pid_gen.fetch_add(1, Ordering::Release);
            if let Some(live) = live_pids {
                self.loopback_cache.retain_live(&live);
            }
        }
    }
}

impl PidIdentityResolver for Tracked {
    fn resolve_pid(&self, pid: u32) -> Option<ObservedPidContext> {
        let guard = self.snapshot.read().unwrap_or_else(PoisonError::into_inner);
        guard
            .by_host_pid
            .get(&pid)
            .and_then(|&idx| guard.entries.get(idx))
            .cloned()
    }

    fn resolve_sender(&self, sender: &RawSenderContext) -> Option<ObservedPidContext> {
        let guard = self.snapshot.read().unwrap_or_else(PoisonError::into_inner);
        resolve_sender_against(sender, &guard.entries)
    }

    fn resolve_loopback_peer(
        &self,
        conn_id: u64,
        peer: SocketAddr,
        local_port: u16,
    ) -> LoopbackPeer {
        let tracked_gen = self.pid_gen.load(Ordering::Acquire);
        if let Some(cached) = self
            .loopback_cache
            .get_cached(conn_id, peer, local_port, tracked_gen)
        {
            return cached;
        }
        let (tracked_pids, unassigned_pids) = {
            let guard = self.snapshot.read().unwrap_or_else(PoisonError::into_inner);
            (guard.tracked_pids.clone(), guard.unassigned_pids.clone())
        };
        self.loopback_cache.resolve_and_cache(
            conn_id,
            peer,
            local_port,
            tracked_gen,
            &tracked_pids,
            &unassigned_pids,
        )
    }

    fn tracked_pids(&self) -> Vec<u32> {
        self.snapshot
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .tracked_pids
            .clone()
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
        let bpf = microscope_engine::agent_hooks::LifecycleBpf::start()
            .map_err(crate::telemetry::Error::lifecycle)?;
        Ok(Box::new(EngineLifecycleBpf(bpf)))
    })
}

impl TelemetrySink for SpoolSink {
    fn emit(&mut self, batch: NormalizedBatch) -> crate::telemetry::Result<()> {
        self.emit_inner(batch)
            .map_err(crate::telemetry::Error::sink)
    }
}

impl SpoolSink {
    fn emit_inner(&mut self, mut batch: NormalizedBatch) -> anyhow::Result<()> {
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
        // Normalizer already sanitized with the active project/org policy when cutting;
        // only re-sanitize if a newer remote policy version landed after the cut.
        if let Some(chunk) = &mut batch.logs {
            chunk.meta.number = number;
            if policy != 0 && chunk.meta.policy < policy {
                sanitize_logs_chunk(chunk, &sanitizer);
            }
            chunk.meta.policy = policy;
        }
        if let Some(chunk) = &mut batch.traces {
            chunk.meta.number = number;
            if policy != 0 && chunk.meta.policy < policy {
                sanitize_traces_chunk(chunk, &sanitizer);
            }
            chunk.meta.policy = policy;
        }
        if let Some(chunk) = &mut batch.metrics {
            chunk.meta.number = number;
            if policy != 0 && chunk.meta.policy < policy {
                sanitize_metrics_chunk(chunk, &sanitizer);
            }
            chunk.meta.policy = policy;
        }

        let posts = batch.encode_posts(0, 0, id, unix_now_ns(), MAX_POST_BYTES)?;
        if posts.len() > 1 {
            // Each independently acknowledged post needs a distinct durable sequence.
            let logs = batch.logs.take();
            let traces = batch.traces.take();
            if logs.is_some() {
                self.emit_inner(NormalizedBatch {
                    logs,
                    project: batch.project.clone(),
                    ..Default::default()
                })?;
            }
            if traces.is_some() {
                self.emit_inner(NormalizedBatch {
                    traces,
                    project: batch.project.clone(),
                    ..Default::default()
                })?;
            }
            if batch.metrics.is_some() {
                self.emit_inner(batch)?;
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
    let dynamic_sanitizers = Arc::clone(&state.policy.telemetry_sanitizers);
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
        dynamic_sanitizers: Some(dynamic_sanitizers),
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
mod tracked_identity_tests {
    use std::collections::BTreeMap;

    use microscope_data::{
        object::TimeUnit,
        sanitize::{Builtin, HashKey, Sanitizer},
    };
    use microscope_engine::profiler::Preset;

    use super::*;
    use crate::{
        host::Root,
        recorder::PlannedTarget,
        scratch::Scratch,
        select::{BuildIdCache, ScanOptions, scan_selected_processes},
        telemetry::normalizer::{Normalizer, RawLog, RawSpan, TelemetryEvent},
    };

    fn write_fake_proc(
        root: &std::path::Path,
        pid: u32,
        comm: &str,
        status: &str,
        cmdline: &[&str],
        cgroup: &str,
        environ: &[(&str, &str)],
    ) {
        let dir = root.join(format!("proc/{pid}"));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("comm"), format!("{comm}\n")).unwrap();
        std::fs::write(dir.join("status"), status).unwrap();
        let mut cmd_bytes = Vec::new();
        for arg in cmdline {
            cmd_bytes.extend_from_slice(arg.as_bytes());
            cmd_bytes.push(0);
        }
        std::fs::write(dir.join("cmdline"), cmd_bytes).unwrap();
        std::fs::write(dir.join("cgroup"), cgroup).unwrap();
        let mut env_bytes = Vec::new();
        for (k, v) in environ {
            env_bytes.extend_from_slice(k.as_bytes());
            env_bytes.push(b'=');
            env_bytes.extend_from_slice(v.as_bytes());
            env_bytes.push(0);
        }
        std::fs::write(dir.join("environ"), env_bytes).unwrap();
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end proc scan -> Tracked -> Normalizer matrix for host and container routing"
    )]
    fn tracked_from_proc_routes_container_and_host_telemetry_safely() {
        let scratch = Scratch::new();
        let root_path = scratch.path();
        let cid_with_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let cid_no_id = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let cid_ambig_1 = "cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc";
        let cid_ambig_2 = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";

        // Host PID 1 (systemd) and Host PID 8 (kworker) in infra project, plus normal host app.
        write_fake_proc(
            root_path,
            1,
            "systemd",
            "Name:\tsystemd\nNSpid:\t1\n",
            &["/sbin/init"],
            "0::/init.scope\n",
            &[("MICROSCOPE_PROJECT", "infra")],
        );
        write_fake_proc(
            root_path,
            8,
            "kworker",
            "Name:\tkworker\nNSpid:\t8\n",
            &["kworker"],
            "0::/system.slice/kworker.service\n",
            &[("MICROSCOPE_PROJECT", "infra")],
        );
        write_fake_proc(
            root_path,
            24_680,
            "node",
            "Name:\tnode\nNSpid:\t24680\n",
            &["/usr/local/bin/node", "/srv/host-app.cjs"],
            "0::/system.slice/host-app.service\n",
            &[
                ("MICROSCOPE_PROJECT", "host-services"),
                ("OTEL_SERVICE_NAME", "host-app"),
            ],
        );

        // Container with container.id + NSpid=1.
        write_fake_proc(
            root_path,
            40_001,
            "node",
            "Name:\tnode\nNSpid:\t40001\t1\n",
            &["node", "--require", "./otel.cjs", "api.cjs"],
            &format!("0::/system.slice/docker-{cid_with_id}.scope\n"),
            &[
                ("MICROSCOPE_PROJECT", "ctr-with-id"),
                ("OTEL_SERVICE_NAME", "ctr-api"),
            ],
        );

        // Container without container.id (docker --network host + fastify/otel.cjs) with NSpid=8
        // and MICROSCOPE_SERVICE=in-docker (explicit service != OTel service.name "orders-api").
        write_fake_proc(
            root_path,
            40_008,
            "node",
            "Name:\tnode\nNSpid:\t40008\t8\n",
            &["node", "--require", "./otel.cjs", "server.cjs"],
            &format!("0::/system.slice/docker-{cid_no_id}.scope\n"),
            &[
                ("MICROSCOPE_PROJECT", "services"),
                ("MICROSCOPE_SERVICE", "in-docker"),
            ],
        );

        // Two containers in different projects with identical NSpid=1, exe, cmdline, service.
        write_fake_proc(
            root_path,
            40_101,
            "node",
            "Name:\tnode\nNSpid:\t40101\t1\n",
            &["node", "dup.cjs"],
            &format!("0::/system.slice/docker-{cid_ambig_1}.scope\n"),
            &[
                ("MICROSCOPE_PROJECT", "tenant-a"),
                ("OTEL_SERVICE_NAME", "dup-svc"),
            ],
        );
        write_fake_proc(
            root_path,
            40_102,
            "node",
            "Name:\tnode\nNSpid:\t40102\t1\n",
            &["node", "dup.cjs"],
            &format!("0::/system.slice/docker-{cid_ambig_2}.scope\n"),
            &[
                ("MICROSCOPE_PROJECT", "tenant-b"),
                ("OTEL_SERVICE_NAME", "dup-svc"),
            ],
        );

        let root = Root::at(root_path);
        let opts = ScanOptions {
            runtime_dirs: Vec::new(),
            pod_annotations_dir: None,
            self_pid: 99_999,
        };
        let mut cache = BuildIdCache::default();
        let scan = scan_selected_processes(&root, &opts, &[], &[], false, &mut cache);
        let targets: Vec<PlannedTarget> = scan
            .selected
            .into_iter()
            .map(|selected| PlannedTarget {
                selected,
                preset: Preset::Production,
                time_unit: TimeUnit::Ns,
            })
            .collect();

        let tracked = Arc::new(Tracked::default());
        tracked.update(&targets, &scan.unmatched, &scan.container_ips);

        let mut norm = Normalizer::new(
            NormalizerConfig {
                agent_id: 42,
                default_project: None,
                ..NormalizerConfig::default()
            },
            Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"test")),
            Arc::default(),
            Some(tracked),
            false,
        );

        // 1. Container with container.id + pid=1 -> ctr-with-id (not infra host PID 1).
        let mut attrs1 = BTreeMap::new();
        attrs1.insert("container.id".into(), cid_with_id.into());
        attrs1.insert("process.pid".into(), "1".into());
        attrs1.insert("service.name".into(), "ctr-api".into());
        norm.ingest(TelemetryEvent::Span(RawSpan {
            ts_ns: 1_700_000_000_000_000_000,
            name: "span-with-cid".into(),
            sender: RawSenderContext::from_otlp_resource(attrs1),
            ..RawSpan::default()
        }));

        // 2. Container without container.id (fastify/otel.cjs) + pid=8 -> services (not infra PID 8).
        let mut attrs2 = BTreeMap::new();
        attrs2.insert("process.pid".into(), "8".into());
        attrs2.insert("service.name".into(), "orders-api".into());
        attrs2.insert("process.executable.name".into(), "node".into());
        attrs2.insert(
            "process.command_args".into(),
            r#"["/usr/local/bin/node","/app/server.cjs"]"#.into(),
        );
        norm.ingest(TelemetryEvent::Log(RawLog {
            ts_ns: 1_700_000_000_000_000_000,
            observed_ts_ns: 1_700_000_000_000_000_000,
            body: "fastify-no-cid".into(),
            sender: RawSenderContext::from_otlp_resource(attrs2),
            ..RawLog::default()
        }));

        // 3. Ambiguous two-container collision with pid=1 and no container.id -> unassigned.
        let mut attrs3 = BTreeMap::new();
        attrs3.insert("process.pid".into(), "1".into());
        attrs3.insert("service.name".into(), "dup-svc".into());
        attrs3.insert("process.executable.name".into(), "node".into());
        attrs3.insert(
            "process.command_args".into(),
            r#"["/usr/local/bin/node","/app/dup.cjs"]"#.into(),
        );
        norm.ingest(TelemetryEvent::Span(RawSpan {
            ts_ns: 1_700_000_000_000_000_000,
            name: "span-ambiguous".into(),
            sender: RawSenderContext::from_otlp_resource(attrs3),
            ..RawSpan::default()
        }));

        // 4. Normal host process -> host-services.
        let mut attrs4 = BTreeMap::new();
        attrs4.insert("process.pid".into(), "24680".into());
        attrs4.insert("service.name".into(), "host-app".into());
        attrs4.insert("process.executable.name".into(), "node".into());
        norm.ingest(TelemetryEvent::Span(RawSpan {
            ts_ns: 1_700_000_000_000_000_000,
            name: "span-host".into(),
            sender: RawSenderContext::from_otlp_resource(attrs4),
            ..RawSpan::default()
        }));

        let batches = norm.cut_batches(1_700_000_005_000_000_000);
        assert!(
            batches
                .iter()
                .all(|b| b.project.as_deref() != Some("infra")),
            "no container event may misroute to host PID 1 or 8"
        );
        assert!(
            batches
                .iter()
                .all(|b| b.project.as_deref() != Some("tenant-a")
                    && b.project.as_deref() != Some("tenant-b")),
            "ambiguous two-container collision must not cross-route to either tenant"
        );

        let with_cid = batches
            .iter()
            .find(|b| b.project.as_deref() == Some("ctr-with-id"))
            .expect("ctr-with-id batch");
        assert_eq!(with_cid.traces.as_ref().unwrap().spans[0].pid, 40_001);

        let svcs = batches
            .iter()
            .find(|b| b.project.as_deref() == Some("services"))
            .expect("services batch");
        assert_eq!(svcs.logs.as_ref().unwrap().records[0].pid, 40_008);

        let host = batches
            .iter()
            .find(|b| b.project.as_deref() == Some("host-services"))
            .expect("host-services batch");
        assert_eq!(host.traces.as_ref().unwrap().spans[0].pid, 24_680);

        let unassigned = batches
            .iter()
            .find(|b| b.project.is_none())
            .expect("unassigned batch");
        assert_eq!(
            unassigned.traces.as_ref().unwrap().spans[0].name,
            "span-ambiguous"
        );
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end proc scan with Docker config.v2.json + fib_trie + Tracked + Normalizer"
    )]
    fn proc_scan_extracts_bridge_ips_from_docker_config_and_fib_trie_and_isolates_unassigned_containers()
     {
        let scratch = Scratch::new();
        let root_path = scratch.path();
        let cid_mine = "1010101010101010101010101010101010101010101010101010101010101010";
        let cid_other = "2020202020202020202020202020202020202020202020202020202020202020";

        // Host's own fib_trie (bridge gateway 172.17.0.1 must be subtracted).
        std::fs::create_dir_all(root_path.join("proc/self/net")).unwrap();
        std::fs::write(
            root_path.join("proc/self/net/fib_trie"),
            "Local:\n  +-- 172.17.0.0/16 2 0 2\n     |-- 172.17.0.1\n        /32 host LOCAL\n",
        )
        .unwrap();

        // d-mine: PID 1 in container, MICROSCOPE_PROJECT=services, IP from Docker config.v2.json.
        write_fake_proc(
            root_path,
            60_001,
            "node",
            "Name:\tnode\nNSpid:\t60001\t1\n",
            &["node", "--require", "./otel.cjs", "server.cjs", "zz"],
            &format!("0::/system.slice/docker-{cid_mine}.scope\n"),
            &[("MICROSCOPE_PROJECT", "services")],
        );
        let docker_dir = root_path.join(format!("var/lib/docker/containers/{cid_mine}"));
        std::fs::create_dir_all(&docker_dir).unwrap();
        std::fs::write(
            docker_dir.join("config.v2.json"),
            r#"{"Name":"/d-mine","NetworkSettings":{"Networks":{"bridge":{"IPAddress":"172.17.0.10"}}}}"#,
        )
        .unwrap();

        // d-other: IDENTICAL PID 1 command, NO MICROSCOPE_PROJECT, IP only in /proc/<pid>/net/fib_trie.
        write_fake_proc(
            root_path,
            60_002,
            "node",
            "Name:\tnode\nNSpid:\t60002\t1\n",
            &["node", "--require", "./otel.cjs", "server.cjs", "zz"],
            &format!("0::/system.slice/docker-{cid_other}.scope\n"),
            &[],
        );
        std::fs::create_dir_all(root_path.join("proc/60002/net")).unwrap();
        std::fs::write(
            root_path.join("proc/60002/net/fib_trie"),
            "Local:\n  +-- 172.17.0.0/16 2 0 2\n     |-- 172.17.0.11\n        /32 host LOCAL\n",
        )
        .unwrap();

        let root = Root::at(root_path);
        let opts = ScanOptions {
            runtime_dirs: vec![std::path::PathBuf::from("/var/lib/docker/containers")],
            pod_annotations_dir: None,
            self_pid: 99_999,
        };
        let mut cache = BuildIdCache::default();
        let scan = scan_selected_processes(&root, &opts, &[], &[], false, &mut cache);
        assert_eq!(scan.selected.len(), 1);
        assert_eq!(scan.unmatched.len(), 1);
        assert_eq!(
            scan.container_ips.get(&60_001).map(Vec::as_slice),
            Some(&["172.17.0.10".parse::<IpAddr>().unwrap()][..])
        );
        assert_eq!(
            scan.container_ips.get(&60_002).map(Vec::as_slice),
            Some(&["172.17.0.11".parse::<IpAddr>().unwrap()][..])
        );

        let targets: Vec<PlannedTarget> = scan
            .selected
            .into_iter()
            .map(|selected| PlannedTarget {
                selected,
                preset: Preset::Production,
                time_unit: TimeUnit::Ns,
            })
            .collect();
        let tracked = Arc::new(Tracked::default());
        tracked.update(&targets, &scan.unmatched, &scan.container_ips);

        let mut norm = Normalizer::new(
            NormalizerConfig {
                agent_id: 42,
                default_project: None,
                ..NormalizerConfig::default()
            },
            Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(b"test")),
            Arc::default(),
            Some(tracked),
            false,
        );

        let mut base_attrs = BTreeMap::new();
        base_attrs.insert("process.pid".into(), "1".into());
        base_attrs.insert("process.executable.name".into(), "node".into());
        base_attrs.insert(
            "process.command_args".into(),
            r#"["/usr/local/bin/node","/app/server.cjs","zz"]"#.into(),
        );

        let mut s_mine = RawSenderContext::from_otlp_resource(base_attrs.clone());
        s_mine.peer_addr = Some("172.17.0.10:45001".parse().unwrap());
        norm.ingest(TelemetryEvent::Span(RawSpan {
            ts_ns: 1_700_000_000_000_000_000,
            name: "from-d-mine".into(),
            sender: s_mine,
            ..RawSpan::default()
        }));

        let mut s_other = RawSenderContext::from_otlp_resource(base_attrs);
        s_other.peer_addr = Some("172.17.0.11:45002".parse().unwrap());
        norm.ingest(TelemetryEvent::Span(RawSpan {
            ts_ns: 1_700_000_000_000_000_000,
            name: "from-d-other".into(),
            sender: s_other,
            ..RawSpan::default()
        }));

        let batches = norm.cut_batches(1_700_000_005_000_000_000);
        let svcs = batches
            .iter()
            .find(|b| b.project.as_deref() == Some("services"))
            .expect("d-mine lands in services");
        let svc_spans = &svcs.traces.as_ref().unwrap().spans;
        assert_eq!(svc_spans.len(), 1);
        assert_eq!(svc_spans[0].name, "from-d-mine");
        assert_eq!(svc_spans[0].pid, 60_001);

        let unassigned = batches
            .iter()
            .find(|b| b.project.is_none())
            .expect("d-other lands in Unassigned");
        let un_spans = &unassigned.traces.as_ref().unwrap().spans;
        assert_eq!(un_spans.len(), 1);
        assert_eq!(un_spans[0].name, "from-d-other");
        assert_eq!(un_spans[0].pid, 60_002);
    }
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
