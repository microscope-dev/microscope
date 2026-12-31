//! Telemetry runtime lifecycle: async OTLP/StatsD/Prometheus receivers,
//! local collector threads, and the decoupled normalizer/chunk-cutter loop.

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
use tokio::sync::{mpsc, watch};

use crate::{
    Result, TelemetryConfig, host_metrics, journald, kmsg, logs_tail,
    normalizer::{
        Normalizer, NormalizerConfig, PidIdentityResolver, TelemetryEvent, TelemetrySink,
        TelemetryStats, unix_now_ns,
    },
    otlp,
    prometheus::{self, DynamicScrapeTargets},
    statsd::{self, PodIpMap},
};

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
    pub fn start(
        cfg: &TelemetryConfig,
        norm_cfg: NormalizerConfig,
        sanitizer: Sanitizer,
        pid_resolver: Option<Arc<dyn PidIdentityResolver>>,
        prior_run_existed: bool,
        sink: Box<dyn TelemetrySink>,
    ) -> Result<Self> {
        let stats = Arc::new(TelemetryStats::default());
        let pod_ips: PodIpMap = Arc::new(RwLock::new(std::collections::BTreeMap::new()));
        let dynamic_scrapes: DynamicScrapeTargets = Arc::new(RwLock::new(Vec::new()));
        let channel_cap = cfg.channel_capacity();
        stats.update_queue_occupancy(0, channel_cap);
        let (tx, rx) = mpsc::channel::<TelemetryEvent>(channel_cap);
        let requests: otlp::RequestSender = Arc::new(Mutex::new(tx.clone()));
        let (stop_tx, stop_rx) = watch::channel(false);
        let stop_flag = Arc::new(AtomicBool::new(false));

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("microscope-telemetry")
            .enable_all()
            .build()?;

        let mut bound = BoundReceivers::default();
        start_otlp_receivers(
            cfg,
            &rt,
            &requests,
            &stats,
            pid_resolver.as_ref(),
            &stop_rx,
            &mut bound,
        );
        let (udp_task, uds_thread) = start_statsd_receivers(
            cfg, &rt, &tx, &pod_ips, &stats, &stop_rx, &stop_flag, &mut bound,
        );
        start_prometheus_scraper(cfg, &rt, &tx, &dynamic_scrapes, &stats, stop_rx);

        let chunk_interval = Duration::from_millis(cfg.chunk_ms.max(50));
        let stop_normalizer = Arc::new(AtomicBool::new(false));
        let normalizer_project = norm_cfg.default_project.clone();
        let resolver = pid_resolver.clone();
        let normalizer_thread = spawn_normalizer(
            norm_cfg,
            sanitizer,
            pid_resolver,
            prior_run_existed,
            sink,
            rx,
            requests,
            Arc::clone(&stats),
            Arc::clone(&stop_normalizer),
            chunk_interval,
        )?;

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
            shutdown_async_runtime(rt, udp_task, &self.stats);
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

fn start_otlp_receivers(
    cfg: &TelemetryConfig,
    rt: &tokio::runtime::Runtime,
    requests: &otlp::RequestSender,
    stats: &Arc<TelemetryStats>,
    pid_resolver: Option<&Arc<dyn PidIdentityResolver>>,
    stop_rx: &watch::Receiver<bool>,
    bound: &mut BoundReceivers,
) {
    if cfg.otlp_grpc.enabled {
        match rt.block_on(otlp::spawn_otlp_grpc(
            cfg.otlp_grpc.bind,
            Arc::clone(requests),
            Arc::clone(stats),
            pid_resolver.cloned(),
            stop_rx.clone(),
        )) {
            Ok(addr) => {
                stats.set_receiver_status("otlp_grpc", format!("listening {addr}"));
                bound.otlp_grpc = Some(addr);
            }
            Err(e) => stats.set_receiver_status("otlp_grpc", format!("error: {e}")),
        }
    } else {
        stats.set_receiver_status("otlp_grpc", "disabled");
    }

    if cfg.otlp_http.enabled || cfg.prometheus.remote_write_enabled {
        match rt.block_on(otlp::spawn_otlp_http(
            cfg.otlp_http.bind,
            cfg.prometheus.remote_write_enabled,
            Arc::clone(requests),
            Arc::clone(stats),
            pid_resolver.cloned(),
            stop_rx.clone(),
        )) {
            Ok(addr) => {
                stats.set_receiver_status("otlp_http", format!("listening {addr}"));
                bound.otlp_http = Some(addr);
            }
            Err(e) => stats.set_receiver_status("otlp_http", format!("error: {e}")),
        }
    } else {
        stats.set_receiver_status("otlp_http", "disabled");
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "StatsD UDP + UDS receiver startup takes shared runtime channels and bound-address out-param"
)]
fn start_statsd_receivers(
    cfg: &TelemetryConfig,
    rt: &tokio::runtime::Runtime,
    tx: &mpsc::Sender<TelemetryEvent>,
    pod_ips: &PodIpMap,
    stats: &Arc<TelemetryStats>,
    stop_rx: &watch::Receiver<bool>,
    stop_flag: &Arc<AtomicBool>,
    bound: &mut BoundReceivers,
) -> (
    Option<tokio::task::JoinHandle<()>>,
    Option<thread::JoinHandle<()>>,
) {
    let mut udp_task = None;
    if cfg.statsd.enabled {
        let flush = Duration::from_secs(cfg.statsd.flush_secs.max(1));
        match rt.block_on(statsd::run_udp_listener(
            cfg.statsd.bind,
            flush,
            Arc::clone(pod_ips),
            tx.clone(),
            Arc::clone(stats),
            stop_rx.clone(),
        )) {
            Ok((addr, task)) => {
                udp_task = Some(task);
                stats.set_receiver_status("statsd_udp", format!("listening {addr}"));
                bound.statsd_udp = Some(addr);
            }
            Err(e) => stats.set_receiver_status("statsd_udp", format!("error: {e}")),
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
            Arc::clone(stats),
            Arc::clone(stop_flag),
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

    (udp_task, uds_thread)
}

fn start_prometheus_scraper(
    cfg: &TelemetryConfig,
    rt: &tokio::runtime::Runtime,
    tx: &mpsc::Sender<TelemetryEvent>,
    dynamic_scrapes: &DynamicScrapeTargets,
    stats: &Arc<TelemetryStats>,
    stop_rx: watch::Receiver<bool>,
) {
    if cfg.prometheus.scrape_enabled {
        let interval = Duration::from_secs(cfg.prometheus.interval_secs.max(1));
        let static_targets = cfg.prometheus.targets.clone();
        let dyn_targets = Arc::clone(dynamic_scrapes);
        let tx_c = tx.clone();
        let stats_c = Arc::clone(stats);
        rt.block_on(async move {
            prometheus::spawn_scraper(
                static_targets,
                dyn_targets,
                interval,
                tx_c,
                stats_c,
                stop_rx,
            );
        });
        stats.set_receiver_status("prometheus_scrape", "active");
    } else {
        stats.set_receiver_status("prometheus_scrape", "disabled");
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "normalizer thread receives owned pipeline state from TelemetryRuntime::start"
)]
fn spawn_normalizer(
    norm_cfg: NormalizerConfig,
    sanitizer: Sanitizer,
    pid_resolver: Option<Arc<dyn PidIdentityResolver>>,
    prior_run_existed: bool,
    mut sink: Box<dyn TelemetrySink>,
    mut rx: mpsc::Receiver<TelemetryEvent>,
    requests: otlp::RequestSender,
    stats_norm: Arc<TelemetryStats>,
    stop_norm: Arc<AtomicBool>,
    chunk_interval: Duration,
) -> Result<thread::JoinHandle<()>> {
    let handle = thread::Builder::new()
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
                stats_norm.update_queue_occupancy(rx.len(), rx.max_capacity());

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

                    flush_batches(&mut normalizer, &mut *sink, &stats_norm);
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
                    flush_batches(&mut normalizer, &mut *sink, &stats_norm);
                    let _ = normalizer.save_checkpoint(true);
                    break;
                }

                if !drained_any {
                    thread::sleep(Duration::from_millis(10));
                }
            }
        })?;
    Ok(handle)
}

fn flush_batches(
    normalizer: &mut Normalizer,
    sink: &mut dyn TelemetrySink,
    stats: &TelemetryStats,
) {
    for batch in normalizer.cut_batches(unix_now_ns()) {
        let items = batch.item_count();
        if sink.emit(batch).is_err() {
            stats.record_drop("normalizer", "sink_error", items);
        }
    }
}

fn shutdown_async_runtime(
    rt: tokio::runtime::Runtime,
    udp_task: Option<tokio::task::JoinHandle<()>>,
    stats: &Arc<TelemetryStats>,
) {
    if tokio::runtime::Handle::try_current().is_ok() {
        // Blocking on or dropping a Tokio runtime from inside another
        // Tokio runtime panics. Tear it down on a plain OS thread so
        // pending StatsD flushes still complete; if thread creation
        // fails, `shutdown_background` avoids panicking in async context.
        let (tx, rx) = std::sync::mpsc::sync_channel::<(
            tokio::runtime::Runtime,
            Option<tokio::task::JoinHandle<()>>,
        )>(1);
        let stats = Arc::clone(stats);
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
            stats.record_drop("statsd", "listener_failed", 1);
        }
        rt.shutdown_timeout(Duration::from_secs(2));
    }
}

#[derive(Clone)]
pub struct Source {
    pub resolver: Option<Arc<dyn PidIdentityResolver>>,
    pub tx: mpsc::Sender<TelemetryEvent>,
    pub stats: Arc<TelemetryStats>,
    pub stop: Arc<AtomicBool>,
    pub project: Option<String>,
}

impl Source {
    pub fn tracked_pids(&self) -> Vec<u32> {
        self.resolver
            .as_ref()
            .map_or_else(Vec::new, |r| r.tracked_pids())
    }

    pub fn running(&self) -> bool {
        !self.stop.load(Ordering::Relaxed) && !self.tx.is_closed()
    }

    pub fn send(&self, name: &str, ev: TelemetryEvent) {
        if self.tx.try_send(ev).is_err() {
            self.stats.record_drop(name, "queue_full", 1);
        }
    }

    fn spawn(
        &self,
        handles: &mut Vec<thread::JoinHandle<()>>,
        name: &'static str,
        run: impl FnOnce(&Self) -> Result<()> + Send + 'static,
    ) {
        let source = self.clone();
        match thread::Builder::new()
            .name(format!("microscope-{name}"))
            .spawn(move || {
                source.stats.set_receiver_status(name, "active");
                if let Err(e) = run(&source) {
                    source
                        .stats
                        .set_receiver_status(name, format!("error: {e}"));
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
