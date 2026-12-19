//! Local collection mode (`microscope run`).
//!
//! Runs telemetry collectors inside the CLI process, writes directly into
//! `<run_dir>/telemetry.duckdb`, serves live queries over `<run_dir>/query.sock`,
//! and auto-wires OTLP/`StatsD`/Prometheus for a launched command (or
//! machine-wide when no command is given).

use std::{
    collections::BTreeSet,
    ffi::OsString,
    io::{BufRead as _, BufReader, BufWriter, Write as _},
    net::SocketAddr,
    os::unix::fs::OpenOptionsExt as _,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use anyhow::{Context as _, Result, bail};
use clap::Args;
use microscope_data::sanitize::{Builtin, HashKey, Sanitizer};
use microscope_engine::profiler::{
    Preset, ProbeSelection, RecordOptions, SyscallLevel, Watch, record_attached,
};
use microscope_telemetry::{
    TelemetryConfig, TelemetryRuntime,
    logs_tail::line_to_raw_log,
    normalizer::{
        NormalizedBatch, NormalizerConfig, RawSenderContext, TelemetryEvent, TelemetrySink,
        unix_now_ns,
    },
    prometheus::{DynamicScrapeTargets, ScrapeTarget, parse_prometheus_text},
};
use nix::sys::time::TimeValLike as _;
use nix::time::{ClockId, clock_gettime};
use serde::Serialize;
use tokio::sync::broadcast;

use crate::local_store::{LocalStore, prune_old_runs};

use super::{
    EXIT_ERR, EXIT_OK, EXIT_USAGE, format_rfc3339_ns, parse_byte_size, runs_root_dir,
    uds_server::UdsServerHandle,
};

const RUN_EXAMPLES: &str = "\
Examples:
  microscope run -- ./server --port 8080
  microscope run --collect logs,metrics,traces,output -- ./app
  microscope run --scrape http://127.0.0.1:9090/metrics --retain 1GB -- ./worker
  microscope run

The program gets the OTLP and StatsD addresses in its environment, so it
reports here with no setup. With no program, collects what this machine
sends until Ctrl-C. `microscope logs`, `traces`, `metrics`, and `sql` then
read the run, while it runs and after.";

const DEFAULT_RETAIN_BYTES: u64 = 2 * 1_000_000_000;

/// Run a program (or collect from this machine) into a local `DuckDB` run directory.
#[derive(Args, Clone, Debug)]
#[command(after_help = RUN_EXAMPLES)]
pub struct RunArgs {
    /// What to collect, separated by commas: logs, metrics, traces, profile,
    /// output (the program's stdout and stderr), or all.
    #[arg(
        long,
        value_name = "SIGNALS",
        hide_default_value = true,
        value_delimiter = ',',
        default_values_t = [
            "logs".to_owned(),
            "metrics".to_owned(),
            "traces".to_owned(),
            "profile".to_owned(),
            "output".to_owned(),
        ]
    )]
    pub collect: Vec<String>,

    /// Also scrape this Prometheus `/metrics` URL. May be repeated.
    #[arg(long = "scrape", value_name = "URL")]
    pub scrape: Vec<String>,

    /// Write the run to DIR instead of `$XDG_STATE_HOME/microscope/runs/ID`.
    #[arg(short = 'o', long = "output", value_name = "DIR")]
    pub output: Option<PathBuf>,

    /// Keep at most SIZE of telemetry on disk, deleting the oldest finished
    /// runs first.
    #[arg(long, value_name = "SIZE", default_value = "2GB")]
    pub retain: String,

    /// The program to run and its arguments.
    #[arg(last = true, value_name = "PROGRAM")]
    pub command: Vec<OsString>,
}

/// Parsed `--collect` set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct CollectSet {
    pub logs: bool,
    pub metrics: bool,
    pub traces: bool,
    pub profile: bool,
    pub output: bool,
}

impl CollectSet {
    pub fn parse(items: &[String]) -> Result<Self> {
        let mut set = Self {
            logs: false,
            metrics: false,
            traces: false,
            profile: false,
            output: false,
        };
        for raw in items {
            for part in raw.split(',') {
                let p = part.trim().to_ascii_lowercase();
                if p.is_empty() {
                    continue;
                }
                match p.as_str() {
                    "all" => {
                        set.logs = true;
                        set.metrics = true;
                        set.traces = true;
                        set.profile = true;
                        set.output = true;
                    }
                    "logs" => set.logs = true,
                    "metrics" => set.metrics = true,
                    "traces" => set.traces = true,
                    "profile" => set.profile = true,
                    "output" => set.output = true,
                    other => bail!(
                        "unknown --collect value '{other}'; expected logs, metrics, traces, profile, output"
                    ),
                }
            }
        }
        Ok(set)
    }
}

#[derive(Debug, Serialize)]
struct RunMeta {
    schema_version: u32,
    run_id: String,
    started_at: String,
    started_at_ns: i64,
    ended_at: Option<String>,
    ended_at_ns: Option<i64>,
    exit_code: Option<i32>,
    command: Vec<String>,
    host: String,
    otlp_http: Option<String>,
    otlp_grpc: Option<String>,
    statsd_udp: Option<String>,
    statsd_uds: Option<String>,
}

struct LocalDuckDbSink {
    store: Arc<Mutex<LocalStore>>,
    db_path: PathBuf,
    host: String,
    retain_bytes: u64,
    updates: broadcast::Sender<()>,
    collect: CollectSet,
    batches_written: u64,
}

impl TelemetrySink for LocalDuckDbSink {
    fn emit(&mut self, mut batch: NormalizedBatch) -> Result<()> {
        if !self.collect.logs && !self.collect.output {
            batch.logs = None;
        }
        if !self.collect.traces {
            batch.traces = None;
        }
        if !self.collect.metrics {
            batch.metrics = None;
        }
        if batch.is_empty() {
            return Ok(());
        }
        let guard = self
            .store
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.ingest_batch(&batch, &self.host)?;
        self.batches_written = self.batches_written.saturating_add(1);
        if self.batches_written.is_multiple_of(8) {
            let _ = guard.enforce_retention(&self.db_path, self.retain_bytes);
        }
        drop(guard);
        let _ = self.updates.send(());
        Ok(())
    }
}

/// Entrypoint for `microscope run`.
pub async fn run_local(args: &RunArgs) -> ExitCode {
    let collect = match CollectSet::parse(&args.collect) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e:#}");
            return ExitCode::from(EXIT_USAGE);
        }
    };
    let retain_bytes = match parse_byte_size(&args.retain) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("error: invalid --retain '{}': {e:#}", args.retain);
            return ExitCode::from(EXIT_USAGE);
        }
    };

    match run_local_inner(args, collect, retain_bytes).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::from(EXIT_ERR)
        }
    }
}

fn generate_run_id(now_ns: i64) -> String {
    let secs = now_ns / 1_000_000_000;
    let ms = (now_ns.rem_euclid(1_000_000_000)) / 1_000_000;
    let pid = std::process::id();
    let mut rand_bytes = [0u8; 3];
    let _ = getrandom::fill(&mut rand_bytes);
    format!(
        "{secs}-{ms:03}-{pid}-{:02x}{:02x}{:02x}",
        rand_bytes[0], rand_bytes[1], rand_bytes[2]
    )
}

fn local_hostname() -> String {
    microscope_engine::backend::hostname().unwrap_or_else(|| "localhost".to_owned())
}

fn build_telemetry_config(
    args: &RunArgs,
    collect: CollectSet,
    run_dir: &Path,
    machine_wide: bool,
) -> TelemetryConfig {
    let mut cfg = TelemetryConfig::disabled();
    cfg.chunk_ms = 250; // Snappy local mode chunk cuts.

    let need_otlp = collect.logs || collect.metrics || collect.traces;
    cfg.otlp_http.enabled = need_otlp;
    cfg.otlp_http.bind = SocketAddr::from(([127, 0, 0, 1], 0));
    cfg.otlp_grpc.enabled = need_otlp;
    cfg.otlp_grpc.bind = SocketAddr::from(([127, 0, 0, 1], 0));

    cfg.statsd.enabled = collect.metrics;
    cfg.statsd.bind = SocketAddr::from(([127, 0, 0, 1], 0));
    cfg.statsd.unix_socket = Some(run_dir.join("dogstatsd.sock"));
    cfg.statsd.flush_secs = 1;

    cfg.prometheus.remote_write_enabled = collect.metrics;
    cfg.prometheus.scrape_enabled = collect.metrics;
    cfg.prometheus.interval_secs = 2;
    cfg.prometheus.targets = args
        .scrape
        .iter()
        .enumerate()
        .map(|(i, url)| ScrapeTarget {
            url: url.clone(),
            job: format!("scrape-{i}"),
            project: None,
            service: None,
            namespace: String::new(),
            pod: String::new(),
            container: String::new(),
        })
        .collect();

    if machine_wide {
        let is_linux = cfg!(target_os = "linux");
        cfg.host_metrics.enabled = is_linux && collect.metrics;
        cfg.host_metrics.interval_secs = 5;
        cfg.host_metrics.lifecycle_bpf = false;
        cfg.journald.enabled = is_linux && collect.logs;
        cfg.kmsg.enabled = is_linux && collect.logs;
    }

    cfg
}

fn record_child(pid: u32, path: &Path) -> Result<()> {
    let mut options = RecordOptions::preset(Preset::Production);
    // Buffer startup samples while the recorder loads the child's debug info.
    options.ring_pages = Preset::Development.ring_pages();
    options.syscalls.level = SyscallLevel::Off;
    options.probes = ProbeSelection::Off;
    let mut watch = Watch {
        every: Duration::MAX,
        publish: &mut |_| {},
        stop: &AtomicBool::new(false),
        save: None,
    };

    // Perf timestamps are monotonic; trace spans use Unix nanoseconds.
    let mono_ns = clock_gettime(ClockId::CLOCK_MONOTONIC)?.num_nanoseconds();
    let offset_ns = unix_now_ns().saturating_sub(mono_ns);
    let mut capture = record_attached(pid, &options, &mut watch)?
        .profile
        .into_capture();
    microscope_data::object::shift_capture_times(&mut capture, offset_ns);

    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    microscope_data::capture::file::write(&capture, BufWriter::new(file))?;
    Ok(())
}

#[allow(clippy::too_many_lines)]
async fn run_local_inner(
    args: &RunArgs,
    collect: CollectSet,
    retain_bytes: u64,
) -> Result<ExitCode> {
    let started_ns = unix_now_ns();
    let run_id = generate_run_id(started_ns);
    let runs_root = runs_root_dir().ok();
    let run_dir = match &args.output {
        Some(dir) => dir.clone(),
        None => runs_root
            .as_ref()
            .context("cannot determine local runs directory; pass -o DIR")?
            .join(&run_id),
    };
    std::fs::create_dir_all(&run_dir)
        .with_context(|| format!("failed to create run directory {}", run_dir.display()))?;

    let db_path = run_dir.join("telemetry.duckdb");
    let sock_path = run_dir.join("query.sock");
    let host = local_hostname();
    let machine_wide = args.command.is_empty();

    let store = Arc::new(Mutex::new(LocalStore::open(&db_path)?));
    let (updates_tx, _) = broadcast::channel::<()>(64);

    let uds_server = UdsServerHandle::spawn(&sock_path, Arc::clone(&store), updates_tx.clone())?;

    let cfg = build_telemetry_config(args, collect, &run_dir, machine_wide);
    let mut hash_key = [0u8; 32];
    let _ = getrandom::fill(&mut hash_key);
    let sanitizer = Sanitizer::new(&Builtin::DEFAULT, Vec::new(), HashKey::new(&hash_key));

    let sink = LocalDuckDbSink {
        store: Arc::clone(&store),
        db_path: db_path.clone(),
        host: host.clone(),
        retain_bytes: if retain_bytes == 0 {
            DEFAULT_RETAIN_BYTES
        } else {
            retain_bytes
        },
        updates: updates_tx.clone(),
        collect,
        batches_written: 0,
    };

    let norm_cfg = NormalizerConfig {
        agent_id: u64::from(std::process::id()),
        default_project: Some("local".to_owned()),
        host_name: host.clone(),
        checkpoint_path: Some(run_dir.join("counters.bin")),
        ..NormalizerConfig::default()
    };
    let state_dir = run_dir.clone();
    let node = host.clone();
    let rt = tokio::task::spawn_blocking(move || {
        let runtime =
            TelemetryRuntime::start(&cfg, norm_cfg, sanitizer, None, false, Box::new(sink))?;
        if machine_wide {
            runtime.start_sources(&cfg, &state_dir, &node, None, false);
        }
        Ok::<_, anyhow::Error>(runtime)
    })
    .await
    .context("telemetry runtime startup task panicked")??;

    let cmd_strings: Vec<String> = args
        .command
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    let mut meta = RunMeta {
        schema_version: 1,
        run_id: run_id.clone(),
        started_at: format_rfc3339_ns(started_ns),
        started_at_ns: started_ns,
        ended_at: None,
        ended_at_ns: None,
        exit_code: None,
        command: cmd_strings,
        host: host.clone(),
        otlp_http: rt.bound.otlp_http.map(|a| format!("http://{a}")),
        otlp_grpc: rt.bound.otlp_grpc.map(|a| format!("http://{a}")),
        statsd_udp: rt.bound.statsd_udp.map(|a| a.to_string()),
        statsd_uds: rt
            .bound
            .statsd_uds
            .as_ref()
            .map(|p| p.display().to_string()),
    };
    let meta_path = run_dir.join("meta.json");
    let _ = std::fs::write(&meta_path, serde_json::to_vec_pretty(&meta)?);

    // A run outside the runs directory is found by its path, not its id.
    let query = args.output.as_ref().map_or_else(
        || "microscope logs".to_owned(),
        |directory| format!("microscope logs --run {}", directory.display()),
    );
    eprintln!(
        "microscope run {run_id} -> {} (query it with `{query}`)",
        run_dir.display()
    );

    let stop_bg = Arc::new(AtomicBool::new(false));

    let child_exit: Option<i32> = if let Some(program) = args.command.first() {
        let service_name = Path::new(program)
            .file_name()
            .map_or_else(|| "app".to_owned(), |n| n.to_string_lossy().into_owned());
        let mut cmd = Command::new(program);
        if let Some(rest) = args.command.get(1..) {
            cmd.args(rest);
        }
        cmd.stdout(Stdio::piped()).stderr(Stdio::piped());

        // Automatic OTel / StatsD / DogStatsD env wiring (only if not already set).
        let mut auto_env: Vec<(&str, String)> = Vec::new();
        if let Some(addr) = rt.bound.otlp_http {
            auto_env.push(("OTEL_EXPORTER_OTLP_ENDPOINT", format!("http://{addr}")));
            auto_env.push(("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf".to_owned()));
        }
        auto_env.push(("OTEL_SERVICE_NAME", service_name.clone()));
        auto_env.push(("OTEL_METRIC_EXPORT_INTERVAL", "2000".to_owned()));
        auto_env.push(("OTEL_BSP_SCHEDULE_DELAY", "1000".to_owned()));
        auto_env.push(("OTEL_BLRP_SCHEDULE_DELAY", "1000".to_owned()));
        auto_env.push(("OTEL_TRACES_SAMPLER", "always_on".to_owned()));
        if let Some(addr) = rt.bound.statsd_udp {
            auto_env.push(("STATSD_HOST", "127.0.0.1".to_owned()));
            auto_env.push(("STATSD_PORT", addr.port().to_string()));
            auto_env.push(("DD_AGENT_HOST", "127.0.0.1".to_owned()));
            auto_env.push(("DD_DOGSTATSD_PORT", addr.port().to_string()));
        }
        if let Some(sock) = &rt.bound.statsd_uds {
            auto_env.push(("DD_DOGSTATSD_SOCKET", sock.display().to_string()));
        }
        for (k, v) in auto_env {
            if std::env::var_os(k).is_none() {
                cmd.env(k, v);
            }
        }

        let mut child = cmd
            .spawn()
            .with_context(|| format!("failed to launch '{}'", program.to_string_lossy()))?;
        let child_pid = child.id();

        let base_sender = RawSenderContext {
            project: Some("local".to_owned()),
            service: service_name.clone(),
            process: service_name.clone(),
            pid: Some(child_pid),
            kernel_verified_pid: true,
            ..RawSenderContext::default()
        };

        let out_handle = child.stdout.take().map(|stdout| {
            let tx = rt.sender();
            let sender = base_sender.clone();
            let capture = collect.output;
            thread::Builder::new()
                .name("microscope-child-stdout".to_owned())
                .spawn(move || {
                    let mut reader = BufReader::new(stdout);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let mut out = std::io::stdout().lock();
                                let _ = out.write_all(line.as_bytes());
                                let _ = out.flush();
                                drop(out);
                                if capture {
                                    let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
                                    if !trimmed.is_empty() {
                                        let log = line_to_raw_log(
                                            unix_now_ns(),
                                            "stdout",
                                            trimmed,
                                            &sender,
                                        );
                                        let _ = tx.blocking_send(TelemetryEvent::Log(log));
                                    }
                                }
                            }
                        }
                    }
                })
        });

        let err_handle = child.stderr.take().map(|stderr| {
            let tx = rt.sender();
            let sender = base_sender.clone();
            let capture = collect.output;
            thread::Builder::new()
                .name("microscope-child-stderr".to_owned())
                .spawn(move || {
                    let mut reader = BufReader::new(stderr);
                    let mut line = String::new();
                    loop {
                        line.clear();
                        match reader.read_line(&mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                let mut err = std::io::stderr().lock();
                                let _ = err.write_all(line.as_bytes());
                                let _ = err.flush();
                                drop(err);
                                if capture {
                                    let trimmed = line.trim_end_matches(['\r', '\n']).to_owned();
                                    if !trimmed.is_empty() {
                                        let log = line_to_raw_log(
                                            unix_now_ns(),
                                            "stderr",
                                            trimmed,
                                            &sender,
                                        );
                                        let _ = tx.blocking_send(TelemetryEvent::Log(log));
                                    }
                                }
                            }
                        }
                    }
                })
        });

        // Background /proc LISTEN port auto-discovery for Prometheus /metrics.
        let stop_disc = Arc::clone(&stop_bg);
        let disc_thread = if collect.metrics {
            let dyn_targets = Arc::clone(&rt.dynamic_scrapes);
            let svc_c = service_name.clone();
            Some(
                thread::Builder::new()
                    .name("microscope-prom-discover".to_owned())
                    .spawn(move || {
                        discover_and_probe_loop(child_pid, &svc_c, &dyn_targets, &stop_disc);
                    })?,
            )
        } else {
            None
        };

        // Wait for child exit OR Ctrl-C / SIGTERM (forwarding signal to child).
        let profile_path = run_dir.join("profile.usprof");
        let mut wait_task = tokio::task::spawn_blocking(move || {
            // The recorder watches a pidfd. Reap only afterwards so the PID cannot be reused.
            if collect.profile
                && let Err(e) = record_child(child_pid, &profile_path)
            {
                eprintln!(
                    "warning: could not record {}: {e:#}",
                    profile_path.display()
                );
            }
            child.wait()
        });
        let status = tokio::select! {
            res = &mut wait_task => {
                res.context("child wait task panicked")??
            }
            () = wait_termination_signal() => {
                if let Ok(pid_i32) = i32::try_from(child_pid) {
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(pid_i32),
                        nix::sys::signal::Signal::SIGTERM,
                    );
                }
                wait_task
                    .await
                    .context("child wait task panicked")??
            }
        };

        stop_bg.store(true, Ordering::Relaxed);
        if let Some(Ok(h)) = out_handle {
            let _ = h.join();
        }
        if let Some(Ok(h)) = err_handle {
            let _ = h.join();
        }
        if let Some(h) = disc_thread {
            let _ = h.join();
        }

        // Wait briefly for any trailing OTLP/StatsD packets flushed on child exit.
        tokio::time::sleep(Duration::from_millis(150)).await;
        status.code()
    } else {
        wait_termination_signal().await;
        stop_bg.store(true, Ordering::Relaxed);
        None
    };

    // Stop runtime first so final chunks flush to DuckDB, then stop UDS server.
    tokio::task::spawn_blocking(move || rt.stop()).await?;
    uds_server.stop().await;

    let ended_ns = unix_now_ns();
    meta.ended_at = Some(format_rfc3339_ns(ended_ns));
    meta.ended_at_ns = Some(ended_ns);
    meta.exit_code = child_exit;
    let _ = std::fs::write(&meta_path, serde_json::to_vec_pretty(&meta)?);

    if let Some(root) = runs_root {
        let _ = prune_old_runs(&root, retain_bytes, Some(&run_dir));
    }

    let code = child_exit.map_or(EXIT_OK, |c| u8::try_from(c.clamp(0, 255)).unwrap_or(1));
    Ok(ExitCode::from(code))
}

async fn wait_termination_signal() {
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
    match (&mut sigterm, &mut sigint) {
        (Some(term), Some(int)) => {
            tokio::select! {
                _ = term.recv() => {}
                _ = int.recv() => {}
            }
        }
        (Some(term), None) => {
            let _ = term.recv().await;
        }
        (None, Some(int)) => {
            let _ = int.recv().await;
        }
        (None, None) => {
            std::future::pending::<()>().await;
        }
    }
}

/// Collects `root_pid` and all recursive descendant PIDs.
#[must_use]
pub fn collect_descendant_pids(root_pid: u32) -> Vec<u32> {
    #[cfg(target_os = "linux")]
    {
        let mut visited = BTreeSet::new();
        let mut stack = vec![root_pid];
        while let Some(pid) = stack.pop() {
            if !visited.insert(pid) {
                continue;
            }
            let task_dir = format!("/proc/{pid}/task");
            let Ok(entries) = std::fs::read_dir(task_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let children_path = entry.path().join("children");
                if let Ok(text) = std::fs::read_to_string(children_path) {
                    for tok in text.split_whitespace() {
                        if let Ok(child) = tok.parse::<u32>() {
                            stack.push(child);
                        }
                    }
                }
            }
        }
        visited.into_iter().collect()
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut by_parent: std::collections::BTreeMap<u32, Vec<u32>> =
            std::collections::BTreeMap::new();
        for proc in microscope_engine::backend::list_user_processes() {
            by_parent.entry(proc.ppid).or_default().push(proc.pid);
        }
        let mut visited = BTreeSet::new();
        let mut stack = vec![root_pid];
        while let Some(pid) = stack.pop() {
            if !visited.insert(pid) {
                continue;
            }
            if let Some(children) = by_parent.get(&pid) {
                stack.extend(children.iter().copied());
            }
        }
        visited.into_iter().collect()
    }
}

/// Returns all local TCP listening ports owned by `pids`.
#[must_use]
pub fn find_listening_tcp_ports(pids: &[u32]) -> BTreeSet<u16> {
    #[cfg(target_os = "linux")]
    {
        let mut socket_inodes = BTreeSet::new();
        for &pid in pids {
            let fd_dir = format!("/proc/{pid}/fd");
            let Ok(entries) = std::fs::read_dir(fd_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(target) = std::fs::read_link(entry.path()) else {
                    continue;
                };
                let s = target.to_string_lossy();
                if let Some(rest) = s.strip_prefix("socket:[")
                    && let Some(ino_str) = rest.strip_suffix(']')
                    && let Ok(ino) = ino_str.parse::<u64>()
                {
                    socket_inodes.insert(ino);
                }
            }
        }
        if socket_inodes.is_empty() {
            return BTreeSet::new();
        }

        let mut ports = BTreeSet::new();
        if let Some(&first_pid) = pids.first() {
            for table in ["tcp", "tcp6"] {
                let path = format!("/proc/{first_pid}/net/{table}");
                if let Ok(text) = std::fs::read_to_string(path) {
                    parse_proc_net_tcp_listen(&text, &socket_inodes, &mut ports);
                }
            }
        }
        ports
    }
    #[cfg(target_os = "macos")]
    {
        let mut ports = BTreeSet::new();
        for &pid in pids {
            ports.extend(microscope_engine::backend::list_listening_tcp_ports(pid));
        }
        ports
    }
}

/// Parses `/proc/<pid>/net/tcp{,6}` lines for `state == 0A` (`TCP_LISTEN`) matching `inodes`.
pub fn parse_proc_net_tcp_listen(
    content: &str,
    inodes: &BTreeSet<u64>,
    out_ports: &mut BTreeSet<u16>,
) {
    for line in content.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (Some(local_addr), Some(state), Some(ino_str)) =
            (fields.get(1), fields.get(3), fields.get(9))
        else {
            continue;
        };
        if !state.eq_ignore_ascii_case("0A") {
            continue;
        }
        let Ok(ino) = ino_str.parse::<u64>() else {
            continue;
        };
        if !inodes.contains(&ino) {
            continue;
        }
        if let Some((_, hex_port)) = local_addr.rsplit_once(':')
            && let Ok(port) = u16::from_str_radix(hex_port, 16)
            && port > 0
        {
            out_ports.insert(port);
        }
    }
}

fn probe_prometheus_metrics(port: u16) -> bool {
    let agent = ureq::Agent::config_builder()
        .timeout_global(Some(Duration::from_millis(200)))
        .http_status_as_error(false)
        .max_redirects(0)
        .build()
        .new_agent();
    let url = format!("http://127.0.0.1:{port}/metrics");
    let Ok(resp) = agent.get(&url).call() else {
        return false;
    };
    if resp.status().as_u16() != 200 {
        return false;
    }
    let Ok(body) = resp.into_body().read_to_string() else {
        return false;
    };
    if body.is_empty() {
        return false;
    }
    let parsed =
        parse_prometheus_text(body.as_bytes(), unix_now_ns(), &RawSenderContext::default());
    !parsed.events.is_empty()
}

fn discover_and_probe_loop(
    child_pid: u32,
    service: &str,
    dynamic_scrapes: &DynamicScrapeTargets,
    stop: &AtomicBool,
) {
    let mut probed_ports: BTreeSet<u16> = BTreeSet::new();
    while !stop.load(Ordering::Relaxed) {
        let pids = collect_descendant_pids(child_pid);
        let ports = find_listening_tcp_ports(&pids);
        for port in ports {
            if !probed_ports.insert(port) {
                continue;
            }
            if probe_prometheus_metrics(port) {
                let target = ScrapeTarget {
                    url: format!("http://127.0.0.1:{port}/metrics"),
                    job: format!("local-{service}-{port}"),
                    project: Some("local".to_owned()),
                    service: Some(service.to_owned()),
                    namespace: String::new(),
                    pod: String::new(),
                    container: String::new(),
                };
                let mut guard = dynamic_scrapes
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !guard.iter().any(|t| t.url == target.url) {
                    guard.push(target);
                }
            }
        }
        for _ in 0..5 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machine_wide_config_only_enables_linux_kernel_log_sources_on_linux() {
        let args = RunArgs {
            collect: Vec::new(),
            scrape: Vec::new(),
            output: None,
            retain: "128MB".to_owned(),
            command: Vec::new(),
        };
        let collect = CollectSet {
            logs: true,
            metrics: true,
            traces: true,
            profile: false,
            output: false,
        };
        let cfg = build_telemetry_config(&args, collect, Path::new("/tmp/uscope-test"), true);
        assert_eq!(cfg.journald.enabled, cfg!(target_os = "linux"));
        assert_eq!(cfg.kmsg.enabled, cfg!(target_os = "linux"));
        assert_eq!(cfg.host_metrics.enabled, cfg!(target_os = "linux"));
    }
}
