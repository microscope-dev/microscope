//! Unified telemetry collection pipeline shared between `microscope agent`
//! and `microscope run` (local mode).

#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

pub mod counters;
pub mod host_metrics;
pub mod identity;
pub mod journald;
pub mod kmsg;
mod logs_parse;
pub mod logs_tail;
pub mod normalizer;
pub mod otlp;
pub mod otlp_json;
pub mod peer_identity;
pub mod prometheus;
#[cfg(test)]
mod scratch;
pub mod statsd;
pub mod sys;

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, PoisonError, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use microscope_data::sanitize::Sanitizer;
use serde::Deserialize;
use tokio::sync::{mpsc, watch};

use self::{
    normalizer::{
        Normalizer, NormalizerConfig, PidIdentityResolver, TelemetryEvent, TelemetrySink,
        TelemetryStats, unix_now_ns,
    },
    prometheus::{DynamicScrapeTargets, ScrapeTarget},
    statsd::PodIpMap,
};

/// Minimum profiler memory reserve (MiB) when profiling is enabled.
pub const DEFAULT_PROFILER_RESERVE_MIB: u32 = 32;
pub const DEFAULT_OTLP_BUDGET_MIB: u32 = 32;
pub const DEFAULT_LOGS_BUDGET_MIB: u32 = 24;
pub const DEFAULT_JOURNALD_BUDGET_MIB: u32 = 16;
pub const DEFAULT_PROMETHEUS_BUDGET_MIB: u32 = 16;
pub const DEFAULT_STATSD_BUDGET_MIB: u32 = 8;
pub const DEFAULT_NORMALIZER_BUDGET_MIB: u32 = 32;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReceiverEndpointConfig {
    pub enabled: bool,
    pub bind: SocketAddr,
    pub budget_mib: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatsdConfig {
    pub enabled: bool,
    pub bind: SocketAddr,
    pub unix_socket: Option<PathBuf>,
    pub flush_secs: u64,
    pub budget_mib: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrometheusConfig {
    pub scrape_enabled: bool,
    pub remote_write_enabled: bool,
    pub interval_secs: u64,
    pub targets: Vec<ScrapeTarget>,
    pub budget_mib: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogSourceConfig {
    pub enabled: bool,
    pub pod_logs: bool,
    pub globs: Vec<String>,
    pub multiline_regex: Option<String>,
    pub budget_mib: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct JournaldConfig {
    pub enabled: bool,
    pub paths: Vec<PathBuf>,
    pub budget_mib: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KmsgConfig {
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostMetricsConfig {
    pub enabled: bool,
    pub interval_secs: u64,
    pub lifecycle_bpf: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct K8sConfig {
    pub enabled: bool,
}

/// Complete telemetry collector configuration (parsed from `agent.toml` or constructed by `microscope run`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TelemetryConfig {
    pub otlp_grpc: ReceiverEndpointConfig,
    pub otlp_http: ReceiverEndpointConfig,
    pub prometheus: PrometheusConfig,
    pub statsd: StatsdConfig,
    pub logs: LogSourceConfig,
    pub journald: JournaldConfig,
    pub kmsg: KmsgConfig,
    pub host_metrics: HostMetricsConfig,
    pub k8s: K8sConfig,
    pub normalizer_budget_mib: u32,
    pub chunk_ms: u64,
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            otlp_grpc: ReceiverEndpointConfig {
                enabled: true,
                bind: SocketAddr::from(([127, 0, 0, 1], 4317)),
                budget_mib: DEFAULT_OTLP_BUDGET_MIB / 2,
            },
            otlp_http: ReceiverEndpointConfig {
                enabled: true,
                bind: SocketAddr::from(([127, 0, 0, 1], 4318)),
                budget_mib: DEFAULT_OTLP_BUDGET_MIB / 2,
            },
            prometheus: PrometheusConfig {
                scrape_enabled: true,
                remote_write_enabled: true,
                interval_secs: 15,
                targets: Vec::new(),
                budget_mib: DEFAULT_PROMETHEUS_BUDGET_MIB,
            },
            statsd: StatsdConfig {
                enabled: true,
                bind: SocketAddr::from(([127, 0, 0, 1], 8125)),
                unix_socket: Some(PathBuf::from("/run/microscope/dogstatsd.sock")),
                flush_secs: 10,
                budget_mib: DEFAULT_STATSD_BUDGET_MIB,
            },
            logs: LogSourceConfig {
                enabled: true,
                pod_logs: true,
                globs: Vec::new(),
                multiline_regex: None,
                budget_mib: DEFAULT_LOGS_BUDGET_MIB,
            },
            journald: JournaldConfig {
                enabled: sys::SUPPORTS_LINUX_KERNEL_TELEMETRY,
                paths: vec![
                    PathBuf::from("/var/log/journal"),
                    PathBuf::from("/run/log/journal"),
                ],
                budget_mib: DEFAULT_JOURNALD_BUDGET_MIB,
            },
            kmsg: KmsgConfig {
                enabled: sys::SUPPORTS_LINUX_KERNEL_TELEMETRY,
            },
            host_metrics: HostMetricsConfig {
                enabled: true,
                interval_secs: 15,
                lifecycle_bpf: sys::SUPPORTS_LINUX_KERNEL_TELEMETRY,
            },
            k8s: K8sConfig { enabled: true },
            normalizer_budget_mib: DEFAULT_NORMALIZER_BUDGET_MIB,
            chunk_ms: 5_000,
        }
    }
}

impl TelemetryConfig {
    /// Returns a configuration with every collector disabled (used by `--cluster`
    /// agent or minimal unit tests).
    #[must_use]
    pub fn disabled() -> Self {
        let mut cfg = Self::default();
        cfg.otlp_grpc.enabled = false;
        cfg.otlp_http.enabled = false;
        cfg.prometheus.scrape_enabled = false;
        cfg.prometheus.remote_write_enabled = false;
        cfg.statsd.enabled = false;
        cfg.statsd.unix_socket = None;
        cfg.logs.enabled = false;
        cfg.journald.enabled = false;
        cfg.kmsg.enabled = false;
        cfg.host_metrics.enabled = false;
        cfg.k8s.enabled = false;
        cfg.normalizer_budget_mib = 8;
        cfg
    }

    /// Computes the itemized memory budget across enabled telemetry components.
    #[must_use]
    pub fn budget_items(&self) -> Vec<(&'static str, u32)> {
        let mut items = Vec::new();
        if self.otlp_grpc.enabled {
            items.push(("otlp_grpc", self.otlp_grpc.budget_mib));
        }
        if self.otlp_http.enabled {
            items.push(("otlp_http", self.otlp_http.budget_mib));
        }
        if self.prometheus.scrape_enabled || self.prometheus.remote_write_enabled {
            items.push(("prometheus", self.prometheus.budget_mib));
        }
        if self.statsd.enabled {
            items.push(("statsd", self.statsd.budget_mib));
        }
        if self.logs.enabled {
            items.push(("logs", self.logs.budget_mib));
        }
        if self.journald.enabled {
            items.push(("journald", self.journald.budget_mib));
        }
        items.push(("normalizer", self.normalizer_budget_mib));
        items
    }

    #[must_use]
    pub fn total_telemetry_mib(&self) -> u32 {
        self.budget_items()
            .into_iter()
            .fold(0_u32, |acc, (_, mib)| acc.saturating_add(mib))
    }

    #[must_use]
    pub fn channel_capacity(&self) -> usize {
        // Scale bounded event queue proportionally to normalizer/receiver budget (~1 KiB/event).
        let mib = usize::try_from(self.normalizer_budget_mib.max(4)).unwrap_or(4);
        (mib * 1024).clamp(4_096, 65_536)
    }
}

/// Deserializable TOML representation for `[telemetry]` in `agent.toml`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TelemetryToml {
    pub otlp_grpc: Option<EndpointToml>,
    pub otlp_http: Option<EndpointToml>,
    pub prometheus: Option<PrometheusToml>,
    pub statsd: Option<StatsdToml>,
    pub logs: Option<LogsToml>,
    pub journald: Option<JournaldToml>,
    pub kmsg: Option<BoolToml>,
    pub host_metrics: Option<HostMetricsToml>,
    pub k8s: Option<BoolToml>,
    pub normalizer_budget_mib: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointToml {
    pub enabled: Option<bool>,
    pub bind: Option<String>,
    pub budget_mib: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrometheusToml {
    pub scrape_enabled: Option<bool>,
    pub remote_write_enabled: Option<bool>,
    pub interval_secs: Option<u64>,
    pub budget_mib: Option<u32>,
    #[serde(default)]
    pub targets: Vec<ScrapeTargetToml>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScrapeTargetToml {
    pub url: String,
    pub job: String,
    pub project: Option<String>,
    pub service: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatsdToml {
    pub enabled: Option<bool>,
    pub bind: Option<String>,
    pub unix_socket: Option<PathBuf>,
    pub flush_secs: Option<u64>,
    pub budget_mib: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogsToml {
    pub enabled: Option<bool>,
    pub pod_logs: Option<bool>,
    #[serde(default)]
    pub globs: Vec<String>,
    pub multiline_regex: Option<String>,
    pub budget_mib: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JournaldToml {
    pub enabled: Option<bool>,
    pub paths: Option<Vec<PathBuf>>,
    pub budget_mib: Option<u32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoolToml {
    pub enabled: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostMetricsToml {
    pub enabled: Option<bool>,
    pub interval_secs: Option<u64>,
    pub lifecycle_bpf: Option<bool>,
}

impl TelemetryConfig {
    /// Applies overrides from a parsed `[telemetry]` TOML table.
    #[allow(clippy::too_many_lines)]
    pub fn apply_toml(&mut self, t: TelemetryToml) -> Result<(), String> {
        if let Some(ep) = t.otlp_grpc {
            if let Some(en) = ep.enabled {
                self.otlp_grpc.enabled = en;
            }
            if let Some(b) = ep.bind {
                self.otlp_grpc.bind = b
                    .parse()
                    .map_err(|e| format!("telemetry.otlp_grpc.bind {b:?}: {e}"))?;
            }
            if let Some(m) = ep.budget_mib {
                self.otlp_grpc.budget_mib = m;
            }
        }
        if let Some(ep) = t.otlp_http {
            if let Some(en) = ep.enabled {
                self.otlp_http.enabled = en;
            }
            if let Some(b) = ep.bind {
                self.otlp_http.bind = b
                    .parse()
                    .map_err(|e| format!("telemetry.otlp_http.bind {b:?}: {e}"))?;
            }
            if let Some(m) = ep.budget_mib {
                self.otlp_http.budget_mib = m;
            }
        }
        if let Some(p) = t.prometheus {
            if let Some(en) = p.scrape_enabled {
                self.prometheus.scrape_enabled = en;
            }
            if let Some(rw) = p.remote_write_enabled {
                self.prometheus.remote_write_enabled = rw;
            }
            if let Some(iv) = p.interval_secs {
                self.prometheus.interval_secs = iv.max(1);
            }
            if let Some(m) = p.budget_mib {
                self.prometheus.budget_mib = m;
            }
            for tgt in p.targets {
                self.prometheus.targets.push(ScrapeTarget {
                    url: tgt.url,
                    job: tgt.job,
                    project: tgt.project,
                    service: tgt.service,
                    namespace: String::new(),
                    pod: String::new(),
                    container: String::new(),
                });
            }
        }
        if let Some(s) = t.statsd {
            if let Some(en) = s.enabled {
                self.statsd.enabled = en;
            }
            if let Some(b) = s.bind {
                self.statsd.bind = b
                    .parse()
                    .map_err(|e| format!("telemetry.statsd.bind {b:?}: {e}"))?;
            }
            if let Some(sock) = s.unix_socket {
                self.statsd.unix_socket = if sock.as_os_str().is_empty() {
                    None
                } else {
                    Some(sock)
                };
            }
            if let Some(fs) = s.flush_secs {
                self.statsd.flush_secs = fs.max(1);
            }
            if let Some(m) = s.budget_mib {
                self.statsd.budget_mib = m;
            }
        }
        if let Some(l) = t.logs {
            if let Some(en) = l.enabled {
                self.logs.enabled = en;
            }
            if let Some(pl) = l.pod_logs {
                self.logs.pod_logs = pl;
            }
            if !l.globs.is_empty() {
                self.logs.globs = l.globs;
            }
            if l.multiline_regex.is_some() {
                self.logs.multiline_regex = l.multiline_regex;
            }
            if let Some(m) = l.budget_mib {
                self.logs.budget_mib = m;
            }
        }
        if let Some(j) = t.journald {
            if let Some(en) = j.enabled {
                self.journald.enabled = en;
            }
            if let Some(paths) = j.paths {
                self.journald.paths = paths;
            }
            if let Some(m) = j.budget_mib {
                self.journald.budget_mib = m;
            }
        }
        if let Some(k) = t.kmsg
            && let Some(en) = k.enabled
        {
            self.kmsg.enabled = en;
        }
        if let Some(h) = t.host_metrics {
            if let Some(en) = h.enabled {
                self.host_metrics.enabled = en;
            }
            if let Some(iv) = h.interval_secs {
                self.host_metrics.interval_secs = iv.max(1);
            }
            if let Some(bpf) = h.lifecycle_bpf {
                self.host_metrics.lifecycle_bpf = bpf;
            }
        }
        if let Some(k) = t.k8s
            && let Some(en) = k.enabled
        {
            self.k8s.enabled = en;
        }
        if let Some(m) = t.normalizer_budget_mib {
            self.normalizer_budget_mib = m.max(4);
        }
        Ok(())
    }
}

/// Validates that profiler + enabled telemetry budgets fit inside `limits_memory_mib`.
///
/// Fails fast with an itemized human-readable breakdown so `microscope agent run`
/// can exit with code 2.
pub fn validate_memory_budget(
    profiler_enabled: bool,
    limits_memory_mib: Option<u32>,
    telemetry: &TelemetryConfig,
) -> Result<(), String> {
    let Some(cap) = limits_memory_mib else {
        return Ok(());
    };
    let mut parts: Vec<(&'static str, u32)> = Vec::new();
    if profiler_enabled {
        parts.push(("profiler", DEFAULT_PROFILER_RESERVE_MIB));
    }
    parts.extend(telemetry.budget_items());
    let total: u32 = parts
        .iter()
        .fold(0_u32, |acc, (_, mib)| acc.saturating_add(*mib));
    if total > cap {
        let breakdown = parts
            .iter()
            .map(|(name, mib)| format!("{name}={mib} MiB"))
            .collect::<Vec<_>>()
            .join(", ");
        return Err(format!(
            "configured memory budgets total {total} MiB ({breakdown}) which exceeds limits.memory_mib={cap} MiB; raise limits.memory_mib or lower/disable collector budgets"
        ));
    }
    Ok(())
}

/// Actual bound listener addresses (useful when binding ephemeral port `0`).
#[derive(Clone, Debug, Default)]
pub struct BoundReceivers {
    pub otlp_grpc: Option<SocketAddr>,
    pub otlp_http: Option<SocketAddr>,
    pub statsd_udp: Option<SocketAddr>,
    pub statsd_uds: Option<PathBuf>,
}

/// Running telemetry runtime (2-thread Tokio async receivers + normalizer thread
/// + decoupled 5s chunk cutter).
pub struct TelemetryRuntime {
    pub bound: BoundReceivers,
    pub stats: Arc<TelemetryStats>,
    pub pod_ips: PodIpMap,
    pub dynamic_scrapes: DynamicScrapeTargets,
    tx: mpsc::Sender<TelemetryEvent>,
    stop_tx: watch::Sender<bool>,
    stop_flag: Arc<AtomicBool>,
    stop_normalizer: Arc<AtomicBool>,
    normalizer_project: Option<String>,
    resolver: Option<Arc<dyn PidIdentityResolver>>,
    sources: OnceLock<Vec<thread::JoinHandle<()>>>,
    runtime: Option<tokio::runtime::Runtime>,
    normalizer_thread: Option<thread::JoinHandle<()>>,
    udp_task: Option<tokio::task::JoinHandle<()>>,
    uds_thread: Option<thread::JoinHandle<()>>,
}

impl TelemetryRuntime {
    /// Starts all enabled telemetry receivers and the normalizer/chunk-cutter thread.
    #[allow(clippy::too_many_lines)]
    pub fn start(
        cfg: &TelemetryConfig,
        norm_cfg: NormalizerConfig,
        sanitizer: Sanitizer,
        pid_resolver: Option<Arc<dyn PidIdentityResolver>>,
        prior_run_existed: bool,
        mut sink: Box<dyn TelemetrySink>,
    ) -> anyhow::Result<Self> {
        let stats = Arc::new(TelemetryStats::default());
        let pod_ips: PodIpMap = Arc::new(RwLock::new(std::collections::BTreeMap::new()));
        let dynamic_scrapes: DynamicScrapeTargets = Arc::new(RwLock::new(Vec::new()));
        let (tx, mut rx) = mpsc::channel::<TelemetryEvent>(cfg.channel_capacity());
        let requests: otlp::RequestSender = Arc::new(Mutex::new(tx.clone()));
        let (stop_tx, stop_rx) = watch::channel(false);
        let stop_flag = Arc::new(AtomicBool::new(false));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("microscope-telemetry")
            .enable_all()
            .build()?;

        let mut bound = BoundReceivers::default();

        if cfg.otlp_grpc.enabled {
            match rt.block_on(otlp::spawn_otlp_grpc(
                cfg.otlp_grpc.bind,
                Arc::clone(&requests),
                Arc::clone(&stats),
                pid_resolver.clone(),
                stop_rx.clone(),
            )) {
                Ok(addr) => {
                    stats.set_receiver_status("otlp_grpc", format!("listening {addr}"));
                    bound.otlp_grpc = Some(addr);
                }
                Err(e) => {
                    stats.set_receiver_status("otlp_grpc", format!("error: {e}"));
                }
            }
        } else {
            stats.set_receiver_status("otlp_grpc", "disabled");
        }

        if cfg.otlp_http.enabled || cfg.prometheus.remote_write_enabled {
            match rt.block_on(otlp::spawn_otlp_http(
                cfg.otlp_http.bind,
                cfg.prometheus.remote_write_enabled,
                Arc::clone(&requests),
                Arc::clone(&stats),
                pid_resolver.clone(),
                stop_rx.clone(),
            )) {
                Ok(addr) => {
                    stats.set_receiver_status("otlp_http", format!("listening {addr}"));
                    bound.otlp_http = Some(addr);
                }
                Err(e) => {
                    stats.set_receiver_status("otlp_http", format!("error: {e}"));
                }
            }
        } else {
            stats.set_receiver_status("otlp_http", "disabled");
        }

        let mut udp_task = None;
        if cfg.statsd.enabled {
            let flush = Duration::from_secs(cfg.statsd.flush_secs.max(1));
            match rt.block_on(statsd::run_udp_listener(
                cfg.statsd.bind,
                flush,
                Arc::clone(&pod_ips),
                tx.clone(),
                Arc::clone(&stats),
                stop_rx.clone(),
            )) {
                Ok((addr, task)) => {
                    udp_task = Some(task);
                    stats.set_receiver_status("statsd_udp", format!("listening {addr}"));
                    bound.statsd_udp = Some(addr);
                }
                Err(e) => {
                    stats.set_receiver_status("statsd_udp", format!("error: {e}"));
                }
            }
        } else {
            stats.set_receiver_status("statsd_udp", "disabled");
        }

        let uds_thread = if cfg.statsd.enabled
            && let Some(sock_path) = &cfg.statsd.unix_socket
        {
            let flush = Duration::from_secs(cfg.statsd.flush_secs.max(1));
            match statsd::spawn_uds_listener(
                sock_path,
                flush,
                tx.clone(),
                Arc::clone(&stats),
                Arc::clone(&stop_flag),
            ) {
                Ok(handle) => {
                    stats.set_receiver_status(
                        "statsd_uds",
                        format!("listening {}", sock_path.display()),
                    );
                    bound.statsd_uds = Some(sock_path.clone());
                    Some(handle)
                }
                Err(e) => {
                    stats.set_receiver_status("statsd_uds", format!("disabled: {e}"));
                    None
                }
            }
        } else {
            stats.set_receiver_status("statsd_uds", "disabled");
            None
        };

        if cfg.prometheus.scrape_enabled {
            let interval = Duration::from_secs(cfg.prometheus.interval_secs.max(1));
            let static_targets = cfg.prometheus.targets.clone();
            let dyn_targets = Arc::clone(&dynamic_scrapes);
            let tx_c = tx.clone();
            let stats_c = Arc::clone(&stats);
            let stop_c = stop_rx;
            rt.block_on(async move {
                prometheus::spawn_scraper(
                    static_targets,
                    dyn_targets,
                    interval,
                    tx_c,
                    stats_c,
                    stop_c,
                );
            });
            stats.set_receiver_status("prometheus_scrape", "active");
        } else {
            stats.set_receiver_status("prometheus_scrape", "disabled");
        }

        // Dedicated normalizer + decoupled 5s chunk cutter thread.
        let chunk_interval = Duration::from_millis(cfg.chunk_ms.max(50));
        let stop_normalizer = Arc::new(AtomicBool::new(false));
        let normalizer_project = norm_cfg.default_project.clone();
        let resolver = pid_resolver.clone();
        let stop_norm = Arc::clone(&stop_normalizer);
        let stats_norm = Arc::clone(&stats);
        let normalizer_thread = thread::Builder::new()
            .name("microscope-normalizer".to_owned())
            .spawn(move || {
                let mut normalizer = Normalizer::new(
                    norm_cfg,
                    sanitizer,
                    Arc::clone(&stats_norm),
                    pid_resolver,
                    prior_run_existed,
                );
                let mut last_cut = Instant::now();
                let mut last_ckpt = Instant::now();
                let ckpt_interval = Duration::from_secs(60);

                loop {
                    let mut drained_any = false;
                    while let Ok(ev) = rx.try_recv() {
                        normalizer.ingest(ev);
                        drained_any = true;
                        if last_cut.elapsed() >= chunk_interval {
                            break;
                        }
                    }

                    if last_cut.elapsed() >= chunk_interval {
                        // Finish the requests already queued, so that no cut splits one.
                        let queued = {
                            let _requests = requests.lock().unwrap_or_else(PoisonError::into_inner);
                            rx.len()
                        };
                        for _ in 0..queued {
                            let Ok(ev) = rx.try_recv() else { break };
                            normalizer.ingest(ev);
                        }

                        for batch in normalizer.cut_batches(unix_now_ns()) {
                            let items = batch.item_count();
                            if sink.emit(batch).is_err() {
                                stats_norm.record_drop("normalizer", "sink_error", items);
                            }
                        }
                        last_cut = Instant::now();
                    }
                    if last_ckpt.elapsed() >= ckpt_interval {
                        let _ = normalizer.save_checkpoint(false);
                        last_ckpt = Instant::now();
                    }

                    if stop_norm.load(Ordering::Relaxed) {
                        // Drain remaining queued events before final flush + clean checkpoint.
                        while let Ok(ev) = rx.try_recv() {
                            normalizer.ingest(ev);
                        }
                        for batch in normalizer.cut_batches(unix_now_ns()) {
                            let items = batch.item_count();
                            if sink.emit(batch).is_err() {
                                stats_norm.record_drop("normalizer", "sink_error", items);
                            }
                        }
                        let _ = normalizer.save_checkpoint(true);
                        break;
                    }

                    if !drained_any {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            })?;

        Ok(Self {
            bound,
            stats,
            pod_ips,
            dynamic_scrapes,
            tx,
            stop_tx,
            stop_flag,
            stop_normalizer,
            normalizer_project,
            resolver,
            sources: OnceLock::new(),
            runtime: Some(rt),
            normalizer_thread: Some(normalizer_thread),
            udp_task,
            uds_thread,
        })
    }

    #[must_use]
    pub fn sender(&self) -> mpsc::Sender<TelemetryEvent> {
        self.tx.clone()
    }

    /// Starts the configured local collectors once per runtime.
    pub fn start_sources(
        &self,
        cfg: &TelemetryConfig,
        state_dir: &Path,
        node: &str,
        default_project: Option<String>,
        cluster: bool,
    ) {
        self.start_sources_with_lifecycle(cfg, state_dir, node, default_project, cluster, None);
    }

    /// Starts the configured local collectors with an optional process-lifecycle source.
    pub fn start_sources_with_lifecycle(
        &self,
        cfg: &TelemetryConfig,
        state_dir: &Path,
        _node: &str,
        default_project: Option<String>,
        cluster: bool,
        lifecycle: Option<host_metrics::LifecycleStarter>,
    ) {
        self.sources.get_or_init(|| {
            let default_project = self.effective_project(default_project);
            let mut handles = Vec::new();
            if !cluster {
                let source = Source {
                    tx: self.sender(),
                    stats: Arc::clone(&self.stats),
                    stop: Arc::clone(&self.stop_flag),
                    resolver: self.resolver.clone(),
                    project: default_project,
                };
                if cfg.logs.enabled {
                    let logs = cfg.logs.clone();
                    let checkpoint = state_dir.join("log_offsets.bin");
                    source.spawn(&mut handles, "logs_tail", move |src| {
                        logs_tail::run(src, logs, &checkpoint)
                    });
                }
                if cfg.journald.enabled {
                    let dirs = cfg.journald.paths.clone();
                    let checkpoint = state_dir.join("journal_cursor");
                    source.spawn(&mut handles, "journald", move |src| {
                        journald::run(src, &dirs, &checkpoint)
                    });
                }
                if cfg.kmsg.enabled {
                    source.spawn(&mut handles, "kmsg", kmsg::run);
                }
                if cfg.host_metrics.enabled {
                    let interval = Duration::from_secs(cfg.host_metrics.interval_secs.max(1));
                    source.spawn(&mut handles, "host_metrics", move |src| {
                        while src.running() {
                            for ev in host_metrics::collect_host_and_cgroup_metrics(
                                Path::new("/proc"),
                                Path::new("/sys/fs/cgroup"),
                                &src.tracked_pids(),
                                src.project.as_deref(),
                            ) {
                                src.send("host_metrics", ev);
                            }
                            thread::park_timeout(interval);
                        }
                        Ok(())
                    });
                    if cfg.host_metrics.lifecycle_bpf
                        && let Some(starter) = lifecycle
                    {
                        source.spawn(&mut handles, "lifecycle_bpf", move |src| {
                            host_metrics::run_lifecycle(src, starter)
                        });
                    }
                }
            }
            handles
        });
    }

    #[must_use]
    pub fn effective_project(&self, default_project: Option<String>) -> Option<String> {
        default_project.filter(|p| Some(p) != self.normalizer_project.as_ref())
    }

    pub fn spawn_async<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Some(rt) = &self.runtime {
            rt.spawn(fut);
        }
    }

    #[must_use]
    pub fn stop_receiver(&self) -> watch::Receiver<bool> {
        self.stop_tx.subscribe()
    }

    #[must_use]
    pub fn pod_ips(&self) -> PodIpMap {
        Arc::clone(&self.pod_ips)
    }

    #[must_use]
    pub fn dynamic_scrapes(&self) -> DynamicScrapeTargets {
        Arc::clone(&self.dynamic_scrapes)
    }

    /// Gracefully stops all receivers, flushes final chunks, and writes a clean
    /// counter checkpoint.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        let _ = self.stop_tx.send(true);
        self.stop_flag.store(true, Ordering::Relaxed);
        let sources = self.sources.take().unwrap_or_default();
        for handle in &sources {
            handle.thread().unpark();
        }
        if let Some(rt) = self.runtime.take() {
            let udp_task = self.udp_task.take();
            if tokio::runtime::Handle::try_current().is_ok() {
                // Blocking on or dropping a Tokio runtime from inside another
                // Tokio runtime panics. Tear it down on a plain OS thread so
                // pending StatsD flushes still complete; if thread creation
                // fails, `shutdown_background` avoids panicking in async context.
                let (tx, rx) = std::sync::mpsc::sync_channel::<(
                    tokio::runtime::Runtime,
                    Option<tokio::task::JoinHandle<()>>,
                )>(1);
                let stats = Arc::clone(&self.stats);
                match thread::Builder::new()
                    .name("microscope-telemetry-stop".to_owned())
                    .spawn(move || {
                        if let Ok((rt, udp_task)) = rx.recv() {
                            if let Some(task) = udp_task
                                && rt.block_on(task).is_err()
                            {
                                stats.record_drop("statsd", "listener_failed", 1);
                            }
                            rt.shutdown_timeout(Duration::from_secs(2));
                        }
                    }) {
                    Ok(handle) => {
                        let _ = tx.send((rt, udp_task));
                        let _ = handle.join();
                    }
                    Err(_) => {
                        rt.shutdown_background();
                    }
                }
            } else {
                // The last StatsD window lives in the listener until it handles stop.
                if let Some(task) = udp_task
                    && rt.block_on(task).is_err()
                {
                    self.stats.record_drop("statsd", "listener_failed", 1);
                }
                rt.shutdown_timeout(Duration::from_secs(2));
            }
        }
        for handle in sources {
            let _ = handle.join();
        }
        if let Some(h) = self.uds_thread.take() {
            let _ = h.join();
        }
        // Tailers flush pending multiline records before the normalizer's final drain.
        self.stop_normalizer.store(true, Ordering::Relaxed);
        if let Some(h) = self.normalizer_thread.take() {
            let _ = h.join();
        }
    }
}

#[derive(Clone)]
struct Source {
    resolver: Option<Arc<dyn PidIdentityResolver>>,
    tx: mpsc::Sender<TelemetryEvent>,
    stats: Arc<TelemetryStats>,
    stop: Arc<AtomicBool>,
    project: Option<String>,
}

impl Source {
    fn tracked_pids(&self) -> Vec<u32> {
        self.resolver
            .as_ref()
            .map_or_else(Vec::new, |r| r.tracked_pids())
    }

    fn running(&self) -> bool {
        !self.stop.load(Ordering::Relaxed) && !self.tx.is_closed()
    }

    fn send(&self, name: &str, ev: TelemetryEvent) {
        if self.tx.try_send(ev).is_err() {
            self.stats.record_drop(name, "queue_full", 1);
        }
    }

    fn spawn(
        &self,
        handles: &mut Vec<thread::JoinHandle<()>>,
        name: &'static str,
        run: impl FnOnce(&Self) -> anyhow::Result<()> + Send + 'static,
    ) {
        let source = self.clone();
        match thread::Builder::new()
            .name(format!("microscope-{name}"))
            .spawn(move || {
                source.stats.set_receiver_status(name, "active");
                if let Err(e) = run(&source) {
                    source
                        .stats
                        .set_receiver_status(name, format!("error: {e:#}"));
                }
            }) {
            Ok(handle) => handles.push(handle),
            Err(e) => self.stats.set_receiver_status(name, format!("error: {e}")),
        }
    }
}

impl Drop for TelemetryRuntime {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Condvar;

    struct VecSink(Arc<(Mutex<Vec<normalizer::NormalizedBatch>>, Condvar)>);
    impl TelemetrySink for VecSink {
        fn emit(&mut self, batch: normalizer::NormalizedBatch) -> anyhow::Result<()> {
            let (lock, cv) = &*self.0;
            lock.lock().unwrap().push(batch);
            cv.notify_all();
            Ok(())
        }
    }

    #[test]
    fn memory_budget_validation_fails_fast_with_breakdown() {
        let cfg = TelemetryConfig::default();
        // Default telemetry total is 128 MiB on Linux (112 MiB on macOS without journald)
        // plus 32 MiB profiler.
        let expected_telemetry = if cfg!(target_os = "linux") { 128 } else { 112 };
        let expected_total = expected_telemetry + 32;
        assert_eq!(cfg.total_telemetry_mib(), expected_telemetry);
        assert!(validate_memory_budget(true, Some(expected_total), &cfg).is_ok());
        let err = validate_memory_budget(true, Some(expected_telemetry), &cfg).unwrap_err();
        assert!(err.contains(&format!("{expected_total} MiB")));
        assert!(err.contains("profiler=32 MiB"));
        assert!(err.contains("normalizer=32 MiB"));
        assert!(err.contains(&format!("limits.memory_mib={expected_telemetry} MiB")));
    }

    #[test]
    fn node_sources_deliver_logs_and_live_host_metrics_but_cluster_skips_them() {
        let dir = crate::scratch::Scratch::new();
        dir.file("example.log", "source test\ntrailing line\n");
        let journal = journald::tests::build_synthetic_journal(
            &[(1, 123, vec![("MESSAGE=journal test", 0)])],
            true,
        );
        std::fs::write(dir.path().join("system.journal"), journal).unwrap();
        let mut cfg = TelemetryConfig::disabled();
        cfg.journald.enabled = true;
        cfg.journald.paths = vec![dir.path().to_owned()];
        cfg.logs.enabled = true;
        cfg.logs.pod_logs = false;
        cfg.logs
            .globs
            .push(dir.path().join("*.log").display().to_string());
        cfg.host_metrics.enabled = true;
        cfg.host_metrics.lifecycle_bpf = false;
        cfg.chunk_ms = 50;
        let out = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        for cluster in [true, false] {
            let rt = TelemetryRuntime::start(
                &cfg,
                NormalizerConfig::default(),
                Sanitizer::new(
                    &microscope_data::sanitize::Builtin::DEFAULT,
                    Vec::new(),
                    microscope_data::sanitize::HashKey::new(b"test-key"),
                ),
                None,
                false,
                Box::new(VecSink(Arc::clone(&out))),
            )
            .unwrap();
            rt.start_sources(&cfg, dir.path(), "node", Some("demo".into()), cluster);
            if cluster {
                rt.stop();
                assert!(!dir.path().join("log_offsets.bin").exists());
                assert!(out.0.lock().unwrap().is_empty());
                continue;
            }
            let (guard, wait) = out
                .1
                .wait_timeout_while(out.0.lock().unwrap(), Duration::from_secs(3), |batches| {
                    let mut log = false;
                    let mut journal = false;
                    let mut metric = false;
                    for b in batches
                        .iter()
                        .filter(|b| b.project.as_deref() == Some("demo"))
                    {
                        if let Some(logs) = &b.logs {
                            log |= logs.records.iter().any(|r| r.body == "source test");
                            journal |= logs.records.iter().any(|r| r.body == "journal test");
                        }
                        metric |= b.metrics.as_ref().is_some_and(|c| {
                            c.points.iter().any(|p| p.metric == "node_time_seconds")
                        });
                    }
                    !log || !metric || !journal
                })
                .unwrap();
            drop(guard);
            assert!(!wait.timed_out(), "{:?}", rt.stats.snapshot());
            rt.stop();
            assert!(dir.path().join("log_offsets.bin").exists());
            assert_eq!(
                journald::JournalCursor::load(&dir.path().join("journal_cursor")).seqnum,
                1
            );
            assert!(
                out.0
                    .lock()
                    .unwrap()
                    .iter()
                    .filter_map(|b| b.logs.as_ref())
                    .flat_map(|c| &c.records)
                    .any(|r| r.body == "trailing line")
            );
        }
    }

    /// Looks up a process for longer than a chunk lasts.
    struct SlowResolver;
    impl PidIdentityResolver for SlowResolver {
        fn resolve_pid(&self, _pid: u32) -> Option<normalizer::ObservedPidContext> {
            thread::sleep(Duration::from_millis(60)); // sleep-ok: workload
            None
        }
    }

    #[test]
    fn a_chunk_deadline_inside_a_request_does_not_split_it() {
        let mut cfg = TelemetryConfig::disabled();
        cfg.otlp_http.enabled = true;
        cfg.otlp_http.bind = "127.0.0.1:0".parse().unwrap();
        cfg.chunk_ms = 50;

        let out = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let rt = TelemetryRuntime::start(
            &cfg,
            NormalizerConfig::default(),
            Sanitizer::new(
                &microscope_data::sanitize::Builtin::DEFAULT,
                Vec::new(),
                microscope_data::sanitize::HashKey::new(b"test-key"),
            ),
            Some(Arc::new(SlowResolver)),
            false,
            Box::new(VecSink(Arc::clone(&out))),
        )
        .unwrap();

        let body = r#"{"resourceLogs":[{"resource":{"attributes":[{"key":"process.pid","value":{"intValue":"1"}}]},"scopeLogs":[{"logRecords":[{"body":{"stringValue":"a"}},{"body":{"stringValue":"b"}},{"body":{"stringValue":"c"}}]}]}]}"#;
        ureq::post(&format!("http://{}/v1/logs", rt.bound.otlp_http.unwrap()))
            .header("Content-Type", "application/json")
            .send(body)
            .unwrap();
        rt.stop();

        let batches: Vec<usize> = out
            .0
            .lock()
            .unwrap()
            .iter()
            .filter_map(|b| b.logs.as_ref())
            .map(|c| c.records.len())
            .collect();
        assert_eq!(batches, [3]);
    }

    #[test]
    fn end_to_end_otlp_http_prom_rw_and_statsd_flow_through_normalizer() {
        let mut cfg = TelemetryConfig::disabled();
        cfg.otlp_http.enabled = true;
        cfg.otlp_http.bind = "127.0.0.1:0".parse().unwrap();
        cfg.prometheus.remote_write_enabled = true;
        cfg.statsd.enabled = true;
        cfg.statsd.bind = "127.0.0.1:0".parse().unwrap();
        cfg.statsd.flush_secs = 1;
        cfg.chunk_ms = 50;

        let out = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let rt = TelemetryRuntime::start(
            &cfg,
            NormalizerConfig {
                agent_id: 1,
                default_project: Some("demo".into()),
                ..NormalizerConfig::default()
            },
            Sanitizer::new(
                &microscope_data::sanitize::Builtin::DEFAULT,
                Vec::new(),
                microscope_data::sanitize::HashKey::new(b"test-key"),
            ),
            None,
            false,
            Box::new(VecSink(Arc::clone(&out))),
        )
        .unwrap();

        let http_addr = rt.bound.otlp_http.unwrap();
        let udp_addr = rt.bound.statsd_udp.unwrap();

        // 1. Send OTLP JSON log
        let log_body = r#"{"resourceLogs":[{"resource":{"attributes":[{"key":"service.name","value":{"stringValue":"web"}}]},"scopeLogs":[{"logRecords":[{"severityNumber":17,"body":{"stringValue":"hello otlp"}}]}]}]}"#;
        let r1 = ureq::post(&format!("http://{http_addr}/v1/logs"))
            .header("Content-Type", "application/json")
            .send(log_body)
            .unwrap();
        assert_eq!(r1.status().as_u16(), 200);

        // 2. Send StatsD counter over UDP
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        udp.send_to(b"hits:5|c|#service:web", udp_addr).unwrap();

        let deadline = Instant::now() + Duration::from_secs(5);
        let (lock, cv) = &*out;
        let mut guard = lock.lock().unwrap();
        loop {
            let has_log = guard
                .iter()
                .filter_map(|b| b.logs.as_ref())
                .flat_map(|c| &c.records)
                .any(|r| r.body == "hello otlp" && r.service == "web");
            let has_metric = guard
                .iter()
                .filter_map(|b| b.metrics.as_ref())
                .flat_map(|c| &c.points)
                .any(|p| p.metric == "hits" && (p.increase - 5.0).abs() < 1e-6);
            if has_log && has_metric {
                break;
            }
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for OTLP log and StatsD metric"
            );
            guard = cv.wait_timeout(guard, rem).unwrap().0;
        }
        drop(guard);
        rt.stop();
    }

    #[test]
    fn dropping_runtime_inside_tokio_async_context_does_not_panic() {
        let mut cfg = TelemetryConfig::disabled();
        cfg.otlp_http.enabled = true;
        cfg.otlp_http.bind = SocketAddr::from(([127, 0, 0, 1], 0));
        cfg.statsd.enabled = true;
        cfg.statsd.bind = SocketAddr::from(([127, 0, 0, 1], 0));
        cfg.statsd.flush_secs = 1;
        cfg.chunk_ms = 50;

        for flavor in ["current_thread", "multi_thread"] {
            let outer = if flavor == "current_thread" {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
            } else {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap()
            };

            let cfg_clone = cfg.clone();
            outer.block_on(async move {
                let out = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
                let rt = tokio::task::spawn_blocking(move || {
                    TelemetryRuntime::start(
                        &cfg_clone,
                        NormalizerConfig::default(),
                        Sanitizer::new(
                            &microscope_data::sanitize::Builtin::DEFAULT,
                            Vec::new(),
                            microscope_data::sanitize::HashKey::new(b"test-key"),
                        ),
                        None,
                        false,
                        Box::new(VecSink(out)),
                    )
                    .unwrap()
                })
                .await
                .unwrap();

                // Drop directly inside an async Tokio runtime context; must not panic.
                drop(rt);
            });
        }
    }

    #[test]
    fn failed_sink_emit_records_actual_lost_item_counts_on_periodic_and_shutdown_flush() {
        struct FailingSink(Arc<std::sync::atomic::AtomicUsize>);
        impl TelemetrySink for FailingSink {
            fn emit(&mut self, _batch: normalizer::NormalizedBatch) -> anyhow::Result<()> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                anyhow::bail!("simulated disk full")
            }
        }

        // Shutdown flush path (long chunk_ms so nothing cuts before stop).
        {
            let mut cfg = TelemetryConfig::disabled();
            cfg.chunk_ms = 60_000;
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let rt = TelemetryRuntime::start(
                &cfg,
                NormalizerConfig {
                    agent_id: 1,
                    default_project: Some("demo".into()),
                    ..NormalizerConfig::default()
                },
                Sanitizer::new(
                    &microscope_data::sanitize::Builtin::DEFAULT,
                    Vec::new(),
                    microscope_data::sanitize::HashKey::new(b"test-key"),
                ),
                None,
                false,
                Box::new(FailingSink(Arc::clone(&calls))),
            )
            .unwrap();
            let stats = Arc::clone(&rt.stats);
            let tx = rt.sender();
            for i in 0..7_u64 {
                tx.blocking_send(TelemetryEvent::Span(normalizer::RawSpan {
                    ts_ns: 1_700_000_000_000_000_000 + i64::try_from(i).unwrap(),
                    span_id: i + 1,
                    name: format!("span-{i}"),
                    ..normalizer::RawSpan::default()
                }))
                .unwrap();
            }
            rt.stop();
            assert!(calls.load(std::sync::atomic::Ordering::Relaxed) >= 1);
            assert_eq!(stats.drops_for("normalizer", "sink_error"), 7);
        }

        // Periodic flush path (50ms chunk_ms).
        {
            let mut cfg = TelemetryConfig::disabled();
            cfg.chunk_ms = 50;
            let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let rt = TelemetryRuntime::start(
                &cfg,
                NormalizerConfig {
                    agent_id: 1,
                    default_project: Some("demo".into()),
                    ..NormalizerConfig::default()
                },
                Sanitizer::new(
                    &microscope_data::sanitize::Builtin::DEFAULT,
                    Vec::new(),
                    microscope_data::sanitize::HashKey::new(b"test-key"),
                ),
                None,
                false,
                Box::new(FailingSink(Arc::clone(&calls))),
            )
            .unwrap();
            let stats = Arc::clone(&rt.stats);
            let tx = rt.sender();
            for i in 0..5_u64 {
                tx.blocking_send(TelemetryEvent::Span(normalizer::RawSpan {
                    ts_ns: 1_700_000_000_000_000_000 + i64::try_from(i).unwrap(),
                    span_id: i + 1,
                    name: format!("periodic-{i}"),
                    ..normalizer::RawSpan::default()
                }))
                .unwrap();
            }
            let deadline = Instant::now() + Duration::from_secs(3);
            while stats.drops_for("normalizer", "sink_error") < 5 {
                assert!(
                    Instant::now() < deadline,
                    "timed out waiting for periodic sink_error drop count"
                );
                std::thread::yield_now();
            }
            assert_eq!(stats.drops_for("normalizer", "sink_error"), 5);
            rt.stop();
        }
    }
}
