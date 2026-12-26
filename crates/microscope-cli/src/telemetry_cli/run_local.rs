//! Local collection mode (`microscope run`).
//!
//! Runs telemetry collectors inside the CLI process, writes directly into
//! `<run_dir>/telemetry.duckdb`, serves live queries over `<run_dir>/query.sock`,
//! and auto-wires OTLP/`StatsD`/Prometheus for a launched command (or
//! machine-wide when no command is given).

use std::{
    collections::BTreeSet,
    ffi::OsString,
    io::{BufRead as _, BufReader, BufWriter, Read, Write},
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
use microscope_engine::backend::perf::LaunchError;
use microscope_engine::profiler::{
    Preset, ProbeSelection, RecordError, RecordOptions, SyscallLevel, Watch,
    record_watched_with_pid,
};
use microscope_telemetry::{
    BoundReceivers, TelemetryConfig, TelemetryRuntime,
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

use crate::local_store::{IngestCounts, LocalStore, prune_old_runs};

use super::{
    EXIT_ERR, EXIT_NOT_FOUND, EXIT_OK, EXIT_USAGE, format_rfc3339_ns, parse_byte_size,
    runs_root_dir, uds_server::UdsServerHandle,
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
    totals: Arc<Mutex<IngestCounts>>,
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
        let c = guard.ingest_batch(&batch, &self.host)?;
        self.batches_written = self.batches_written.saturating_add(1);
        if self.batches_written.is_multiple_of(8) {
            let _ = guard.enforce_retention(&self.db_path, self.retain_bytes);
        }
        drop(guard);
        {
            let mut t = self
                .totals
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            t.logs = t.logs.saturating_add(c.logs);
            t.spans = t.spans.saturating_add(c.spans);
            t.metric_points = t.metric_points.saturating_add(c.metric_points);
            t.histograms = t.histograms.saturating_add(c.histograms);
            t.series = t.series.saturating_add(c.series);
        }
        let _ = self.updates.send(());
        Ok(())
    }
}

fn format_run_summary(
    totals: IngestCounts,
    refused: u64,
    lost: u64,
    output_dir: Option<&Path>,
) -> String {
    let metrics = totals.metric_points.saturating_add(totals.histograms);
    let mut parts = vec![
        format!("{} logs", totals.logs),
        format!("{} spans", totals.spans),
        format!("{metrics} metrics"),
    ];
    if refused > 0 {
        parts.push(format!("{refused} refused (503/retryable)"));
    }
    if lost > 0 {
        parts.push(format!("{lost} lost"));
    }
    let next_subcmd = if totals.spans > 0 {
        "traces"
    } else if totals.logs > 0 {
        "logs"
    } else if metrics > 0 {
        "metrics"
    } else {
        "logs"
    };
    let next_cmd = output_dir.map_or_else(
        || format!("microscope {next_subcmd}"),
        |dir| format!("microscope {next_subcmd} --run {}", dir.display()),
    );
    format!(
        "microscope run summary: {} (try: `{next_cmd}`)",
        parts.join(", ")
    )
}

#[derive(Debug)]
enum RunLocalError {
    Launch {
        program: String,
        source: std::io::Error,
    },
    Other(anyhow::Error),
}

impl From<anyhow::Error> for RunLocalError {
    fn from(err: anyhow::Error) -> Self {
        Self::Other(err)
    }
}

impl From<std::io::Error> for RunLocalError {
    fn from(err: std::io::Error) -> Self {
        Self::Other(err.into())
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

    let runs_root = runs_root_dir().ok();
    match run_local_inner(args, collect, retain_bytes, runs_root).await {
        Ok(code) => code,
        Err(RunLocalError::Launch { program, source }) => {
            eprintln!("error: failed to launch '{program}': {source}");
            ExitCode::from(EXIT_NOT_FOUND)
        }
        Err(RunLocalError::Other(e)) => {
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
    cfg.normalizer_budget_mib = microscope_telemetry::DEFAULT_NORMALIZER_BUDGET_MIB;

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
        let is_linux = microscope_telemetry::sys::SUPPORTS_LINUX_KERNEL_TELEMETRY;
        cfg.host_metrics.enabled = is_linux && collect.metrics;
        cfg.host_metrics.interval_secs = 5;
        cfg.host_metrics.lifecycle_bpf = false;
        cfg.journald.enabled = is_linux && collect.logs;
        cfg.kmsg.enabled = is_linux && collect.logs;
    }

    cfg
}

#[derive(Debug)]
enum RecordChildError {
    Launch(std::io::Error),
    Other(anyhow::Error),
}

fn run_and_record_child(
    cmd: Command,
    path: &Path,
    on_launched: impl FnOnce(u32),
) -> std::result::Result<std::process::ExitStatus, RecordChildError> {
    let mut options = RecordOptions::preset(Preset::Development);
    options.off_cpu = false;
    options.syscalls.level = SyscallLevel::Off;
    options.probes = ProbeSelection::Off;
    let mut watch = Watch {
        every: Duration::MAX,
        publish: &mut |_| {},
        stop: &AtomicBool::new(false),
        save: None,
    };

    // Perf timestamps are monotonic; trace spans use Unix nanoseconds.
    let mono_ns = clock_gettime(ClockId::CLOCK_MONOTONIC)
        .map_err(|err| RecordChildError::Other(err.into()))?
        .num_nanoseconds();
    let offset_ns = unix_now_ns().saturating_sub(mono_ns);
    let recording = match record_watched_with_pid(cmd, &options, &mut watch, on_launched) {
        Ok(recording) => recording,
        Err(RecordError::Launch(LaunchError::Spawn(source)) | RecordError::Start(source)) => {
            return Err(RecordChildError::Launch(source));
        }
        Err(err) => return Err(RecordChildError::Other(err.into())),
    };
    let mut capture = recording.profile.into_capture();
    microscope_data::object::shift_capture_times(&mut capture, offset_ns);

    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|err| RecordChildError::Other(err.into()))?;
    microscope_data::capture::file::write(&capture, BufWriter::new(file))
        .map_err(|err| RecordChildError::Other(err.into()))?;
    Ok(recording.status)
}

/// Copies everything it reads to the writer at once, so a prompt shows before its line ends.
struct Tee<R, W>(R, W);

impl<R: Read, W: Write> Read for Tee<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.read(buf)?;
        let _ = self.1.write_all(buf.get(..n).unwrap_or_default());
        let _ = self.1.flush();
        Ok(n)
    }
}

#[allow(clippy::too_many_lines)]
async fn run_local_inner(
    args: &RunArgs,
    collect: CollectSet,
    retain_bytes: u64,
    runs_root: Option<PathBuf>,
) -> std::result::Result<ExitCode, RunLocalError> {
    let started_ns = unix_now_ns();
    let run_id = generate_run_id(started_ns);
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

    let totals = Arc::new(Mutex::new(IngestCounts::default()));
    let sink = LocalDuckDbSink {
        store: Arc::clone(&store),
        totals: Arc::clone(&totals),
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
    if let Ok(bytes) = serde_json::to_vec_pretty(&meta) {
        let _ = std::fs::write(&meta_path, bytes);
    }

    // A run outside the runs directory is found by its path, not its id.
    let query = args.output.as_ref().map_or_else(
        || "microscope logs".to_owned(),
        |directory| format!("microscope logs --run {}", directory.display()),
    );
    eprintln!(
        "microscope run {run_id} -> {} (query it with `{query}`)",
        run_dir.display()
    );

    let child_result = run_target_or_wait(args, collect, &run_dir, &rt).await;

    // Always stop runtime on a blocking thread first so final chunks flush to
    // DuckDB and never drop the nested Tokio runtime inside async context,
    // then stop the UDS server so `query.sock` is removed cleanly.
    let stats = Arc::clone(&rt.stats);
    let stop_result = tokio::task::spawn_blocking(move || rt.stop()).await;
    uds_server.stop().await;
    drop(store);

    let child_exit = match child_result {
        Ok(exit) => exit,
        Err(err @ RunLocalError::Launch { .. }) => {
            if args.output.is_none() {
                let _ = std::fs::remove_dir_all(&run_dir);
            }
            return Err(err);
        }
        Err(err) => return Err(err),
    };
    stop_result.map_err(anyhow::Error::from)?;

    let ended_ns = unix_now_ns();
    meta.ended_at = Some(format_rfc3339_ns(ended_ns));
    meta.ended_at_ns = Some(ended_ns);
    meta.exit_code = child_exit;
    let _ = std::fs::write(
        &meta_path,
        serde_json::to_vec_pretty(&meta).map_err(anyhow::Error::from)?,
    );

    if let Some(root) = runs_root {
        let _ = prune_old_runs(&root, retain_bytes, Some(&run_dir));
    }

    let final_totals = *totals
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    eprintln!(
        "{}",
        format_run_summary(
            final_totals,
            stats.total_refused(),
            stats.total_drops(),
            args.output.as_deref(),
        )
    );

    let code = child_exit.map_or(EXIT_OK, |c| u8::try_from(c.clamp(0, 255)).unwrap_or(1));
    Ok(ExitCode::from(code))
}

fn is_node_runtime(program: &Path) -> bool {
    let Some(name) = program.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "node" | "nodejs" | "bun" | "deno" | "tsx" | "ts-node"
    )
}

fn node_script_dir(args: &[OsString], cwd: &Path) -> PathBuf {
    let mut skip_next = false;
    let mut after_double_dash = false;
    for arg in args {
        if skip_next {
            skip_next = false;
            continue;
        }
        let s = arg.to_string_lossy();
        if !after_double_dash {
            if s == "--" {
                after_double_dash = true;
                continue;
            }
            if s.starts_with('-') {
                if !s.contains('=')
                    && matches!(
                        s.as_ref(),
                        "-e" | "--eval"
                            | "-p"
                            | "--print"
                            | "-r"
                            | "--require"
                            | "--import"
                            | "--loader"
                            | "--env-file"
                            | "-C"
                            | "--conditions"
                            | "--title"
                    )
                {
                    skip_next = true;
                }
                continue;
            }
        }
        let candidate = Path::new(arg);
        let full = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            cwd.join(candidate)
        };
        if full.is_dir() {
            return full;
        }
        if let Some(parent) = full.parent()
            && parent.is_dir()
        {
            return parent.to_path_buf();
        }
        break;
    }
    cwd.to_path_buf()
}

fn nearest_package_json_name(start_dir: &Path) -> Option<String> {
    for dir in start_dir.ancestors() {
        let pkg_path = dir.join("package.json");
        let Ok(bytes) = std::fs::read(&pkg_path) else {
            continue;
        };
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return None;
        };
        return val
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
    }
    None
}

fn is_js_package_runner(program: &Path) -> bool {
    let Some(name) = program.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    matches!(
        name.to_ascii_lowercase().as_str(),
        "npm" | "pnpm" | "yarn" | "npx"
    )
}

fn package_runner_dir(args: &[OsString], cwd: &Path) -> PathBuf {
    let mut take_next = false;
    for arg in args {
        let s = arg.to_string_lossy();
        if take_next {
            let candidate = Path::new(arg);
            let full = if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                cwd.join(candidate)
            };
            return if full.is_dir() {
                full
            } else {
                cwd.to_path_buf()
            };
        }
        if matches!(s.as_ref(), "--prefix" | "--dir" | "--cwd" | "-C") {
            take_next = true;
            continue;
        }
        for flag in ["--prefix=", "--dir=", "--cwd="] {
            if let Some(rest) = s.strip_prefix(flag)
                && !rest.is_empty()
            {
                let candidate = Path::new(rest);
                let full = if candidate.is_absolute() {
                    candidate.to_path_buf()
                } else {
                    cwd.join(candidate)
                };
                if full.is_dir() {
                    return full;
                }
            }
        }
    }
    cwd.to_path_buf()
}

fn otel_resource_service_name(resource_attrs: &str) -> Option<String> {
    for pair in resource_attrs.split(',') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if k.trim() == "service.name" {
            let val = v.trim();
            if !val.is_empty() {
                return Some(val.to_owned());
            }
        }
    }
    None
}

fn build_auto_env(
    command: &[OsString],
    cwd: &Path,
    bound: &BoundReceivers,
    existing_otel_service_name: Option<&str>,
    existing_otel_resource_attributes: Option<&str>,
) -> (String, Vec<(&'static str, String)>) {
    let program = command.first().map_or_else(|| Path::new("app"), Path::new);
    let exe_name = program
        .file_name()
        .map_or_else(|| "app".to_owned(), |n| n.to_string_lossy().into_owned());

    let user_service = existing_otel_service_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| existing_otel_resource_attributes.and_then(otel_resource_service_name));

    let (service_name, otel_service_env) = user_service.map_or_else(
        || {
            let rest = command.get(1..).unwrap_or_default();
            if is_node_runtime(program) || is_js_package_runner(program) {
                let search_dir = if is_js_package_runner(program) {
                    package_runner_dir(rest, cwd)
                } else {
                    node_script_dir(rest, cwd)
                };
                // Leave OTEL_SERVICE_NAME unset when no package.json name is found so
                // the Node app's own configured service.name wins.
                nearest_package_json_name(&search_dir)
                    .map_or((exe_name, None), |pkg| (pkg.clone(), Some(pkg)))
            } else {
                (exe_name.clone(), Some(exe_name))
            }
        },
        |svc| (svc, None),
    );

    // Automatic OTel / StatsD / DogStatsD env wiring (only if not already set).
    let mut auto_env: Vec<(&'static str, String)> = Vec::new();
    if let Some(addr) = bound.otlp_http {
        auto_env.push(("OTEL_EXPORTER_OTLP_ENDPOINT", format!("http://{addr}")));
        auto_env.push(("OTEL_EXPORTER_OTLP_PROTOCOL", "http/protobuf".to_owned()));
    }
    if let Some(otel_svc) = otel_service_env {
        auto_env.push(("OTEL_SERVICE_NAME", otel_svc));
    }
    auto_env.push(("OTEL_METRIC_EXPORT_INTERVAL", "2000".to_owned()));
    auto_env.push(("OTEL_BSP_SCHEDULE_DELAY", "1000".to_owned()));
    auto_env.push(("OTEL_BSP_MAX_QUEUE_SIZE", "32768".to_owned()));
    auto_env.push(("OTEL_BLRP_SCHEDULE_DELAY", "1000".to_owned()));
    auto_env.push(("OTEL_BLRP_MAX_QUEUE_SIZE", "32768".to_owned()));
    auto_env.push(("OTEL_TRACES_SAMPLER", "always_on".to_owned()));
    if let Some(addr) = bound.statsd_udp {
        auto_env.push(("STATSD_HOST", "127.0.0.1".to_owned()));
        auto_env.push(("STATSD_PORT", addr.port().to_string()));
        auto_env.push(("DD_AGENT_HOST", "127.0.0.1".to_owned()));
        auto_env.push(("DD_DOGSTATSD_PORT", addr.port().to_string()));
    }
    if let Some(sock) = &bound.statsd_uds {
        auto_env.push(("DD_DOGSTATSD_SOCKET", sock.display().to_string()));
    }
    (service_name, auto_env)
}

#[allow(clippy::too_many_lines)]
async fn run_target_or_wait(
    args: &RunArgs,
    collect: CollectSet,
    run_dir: &Path,
    rt: &TelemetryRuntime,
) -> std::result::Result<Option<i32>, RunLocalError> {
    let stop_bg = Arc::new(AtomicBool::new(false));

    let Some(program) = args.command.first() else {
        wait_termination_signal().await;
        stop_bg.store(true, Ordering::Relaxed);
        return Ok(None);
    };

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let existing_svc = std::env::var("OTEL_SERVICE_NAME").ok();
    let existing_res_attrs = std::env::var("OTEL_RESOURCE_ATTRIBUTES").ok();
    let (service_name, auto_env) = build_auto_env(
        &args.command,
        &cwd,
        &rt.bound,
        existing_svc.as_deref(),
        existing_res_attrs.as_deref(),
    );

    let build_cmd = |out_tx: std::io::PipeWriter, err_tx: std::io::PipeWriter| {
        let mut cmd = Command::new(program);
        if let Some(rest) = args.command.get(1..) {
            cmd.args(rest);
        }
        cmd.stdout(Stdio::from(out_tx)).stderr(Stdio::from(err_tx));
        for (k, v) in &auto_env {
            if std::env::var_os(k).is_none() {
                cmd.env(k, v);
            }
        }
        microscope_engine::backend::clear_ambient_caps_on_exec(&mut cmd);
        cmd
    };

    let launch_err = |source: std::io::Error| RunLocalError::Launch {
        program: program.to_string_lossy().into_owned(),
        source,
    };

    let (mut out_rx, out_tx) = std::io::pipe()?;
    let (mut err_rx, err_tx) = std::io::pipe()?;
    let profile_path = run_dir.join("profile.usprof");

    let (child_pid, mut wait_task): (
        u32,
        tokio::task::JoinHandle<std::result::Result<std::process::ExitStatus, RunLocalError>>,
    ) = if collect.profile {
        enum RecordLaunchError {
            Launch(std::io::Error),
            Profiler(String),
        }

        let cmd = build_cmd(out_tx, err_tx);
        let (pid_tx, pid_rx) =
            std::sync::mpsc::sync_channel::<std::result::Result<u32, RecordLaunchError>>(1);
        let profile_out = profile_path.clone();
        let program_name = program.to_string_lossy().into_owned();
        let handle = tokio::task::spawn_blocking(move || {
            let mut sent = false;
            match run_and_record_child(cmd, &profile_out, |pid| {
                sent = true;
                let _ = pid_tx.send(Ok(pid));
            }) {
                Ok(status) => Ok(status),
                Err(RecordChildError::Launch(source)) => {
                    if !sent {
                        let _ = pid_tx.send(Err(RecordLaunchError::Launch(source)));
                        return Err(RunLocalError::Other(anyhow::anyhow!(
                            "program launch failed"
                        )));
                    }
                    Err(RunLocalError::Launch {
                        program: program_name,
                        source,
                    })
                }
                Err(RecordChildError::Other(err)) => {
                    if sent {
                        eprintln!(
                            "warning: could not record {}: {err:#}",
                            profile_out.display()
                        );
                    } else {
                        let _ = pid_tx.send(Err(RecordLaunchError::Profiler(format!("{err:#}"))));
                    }
                    Err(RunLocalError::Other(err))
                }
            }
        });
        match pid_rx.recv() {
            Ok(Ok(pid)) => (pid, handle),
            Ok(Err(RecordLaunchError::Launch(source))) => {
                let _ = handle.await;
                return Err(launch_err(source));
            }
            Ok(Err(RecordLaunchError::Profiler(err_msg))) => {
                let _ = handle.await;
                let (next_out_rx, next_out_tx) = std::io::pipe()?;
                let (next_err_rx, next_err_tx) = std::io::pipe()?;
                out_rx = next_out_rx;
                err_rx = next_err_rx;
                let mut fallback = build_cmd(next_out_tx, next_err_tx)
                    .spawn()
                    .map_err(launch_err)?;
                eprintln!(
                    "warning: could not record {}: {err_msg}",
                    profile_path.display()
                );
                let pid = fallback.id();
                let fb_handle =
                    tokio::task::spawn_blocking(move || fallback.wait().map_err(Into::into));
                (pid, fb_handle)
            }
            Err(_) => {
                return Err(RunLocalError::Other(anyhow::anyhow!(
                    "profiler launch channel closed unexpectedly"
                )));
            }
        }
    } else {
        let mut child = build_cmd(out_tx, err_tx).spawn().map_err(launch_err)?;
        let pid = child.id();
        let handle = tokio::task::spawn_blocking(move || child.wait().map_err(Into::into));
        (pid, handle)
    };

    let base_sender = RawSenderContext {
        project: Some("local".to_owned()),
        service: service_name.clone(),
        process: service_name.clone(),
        pid: Some(child_pid),
        kernel_verified_pid: true,
        ..RawSenderContext::default()
    };

    let out_handle = {
        let tx = rt.sender();
        let sender = base_sender.clone();
        let capture = collect.output;
        Some(
            thread::Builder::new()
                .name("microscope-child-stdout".to_owned())
                .spawn(move || {
                    let mut reader = BufReader::new(Tee(out_rx, std::io::stdout()));
                    let mut line = Vec::new();
                    loop {
                        line.clear();
                        match reader.read_until(b'\n', &mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                if capture {
                                    let trimmed = String::from_utf8_lossy(&line)
                                        .trim_end_matches(['\r', '\n'])
                                        .to_owned();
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
                }),
        )
    };

    let err_handle = {
        let tx = rt.sender();
        let sender = base_sender.clone();
        let capture = collect.output;
        Some(
            thread::Builder::new()
                .name("microscope-child-stderr".to_owned())
                .spawn(move || {
                    let mut reader = BufReader::new(Tee(err_rx, std::io::stderr()));
                    let mut line = Vec::new();
                    loop {
                        line.clear();
                        match reader.read_until(b'\n', &mut line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {
                                if capture {
                                    let trimmed = String::from_utf8_lossy(&line)
                                        .trim_end_matches(['\r', '\n'])
                                        .to_owned();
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
                }),
        )
    };

    // Background LISTEN port auto-discovery for Prometheus /metrics.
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
    let wait_result = tokio::select! {
        res = &mut wait_task => {
            res.context("child wait task panicked")?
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
                .context("child wait task panicked")?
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

    let status = wait_result?;

    // Wait briefly for any trailing OTLP/StatsD packets flushed on child exit.
    tokio::time::sleep(Duration::from_millis(150)).await;
    Ok(status.code())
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
    microscope_engine::backend::descendant_pids(root_pid)
}

/// Returns all local TCP listening ports owned by `pids`.
#[must_use]
pub fn find_listening_tcp_ports(pids: &[u32]) -> BTreeSet<u16> {
    microscope_engine::backend::listening_tcp_ports(pids)
}

pub use microscope_engine::backend::parse_proc_net_tcp_listen;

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
    fn node_auto_env_uses_package_json_or_leaves_otel_service_name_unset() {
        fn find_env<'a>(env: &'a [(&str, String)], key: &str) -> Option<&'a str> {
            env.iter().find(|(k, _)| *k == key).map(|(_, v)| v.as_str())
        }

        let root =
            std::env::temp_dir().join(format!("microscope-node-env-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let with_pkg = root.join("with_pkg");
        let nested_src = with_pkg.join("src");
        let without_pkg = root.join("without_pkg");
        std::fs::create_dir_all(&nested_src).unwrap();
        std::fs::create_dir_all(&without_pkg).unwrap();
        std::fs::write(
            with_pkg.join("package.json"),
            r#"{"name":"orders-api","version":"1.0.0"}"#,
        )
        .unwrap();
        std::fs::write(nested_src.join("server.cjs"), "console.log('ok')").unwrap();
        std::fs::write(without_pkg.join("app.cjs"), "console.log('ok')").unwrap();

        let bound = BoundReceivers::default();

        // 1. Node with nearest package.json -> uses package name instead of "node".
        let cmd_pkg = vec![
            OsString::from("node"),
            OsString::from("--require"),
            OsString::from("./otel.cjs"),
            OsString::from("src/server.cjs"),
        ];
        let (svc, env) = build_auto_env(&cmd_pkg, &with_pkg, &bound, None, None);
        assert_eq!(svc, "orders-api");
        assert_eq!(find_env(&env, "OTEL_SERVICE_NAME"), Some("orders-api"));
        assert_eq!(find_env(&env, "OTEL_BSP_MAX_QUEUE_SIZE"), Some("32768"));

        // 2. Node without package.json -> leaves OTEL_SERVICE_NAME unset so app's own name wins.
        let cmd_no_pkg = vec![OsString::from("node"), OsString::from("app.cjs")];
        let (svc2, env2) = build_auto_env(&cmd_no_pkg, &without_pkg, &bound, None, None);
        assert_eq!(svc2, "node");
        assert_eq!(find_env(&env2, "OTEL_SERVICE_NAME"), None);
        assert_eq!(find_env(&env2, "OTEL_BSP_MAX_QUEUE_SIZE"), Some("32768"));

        // 3. Explicit user OTEL_SERVICE_NAME is preserved and not overridden.
        let (svc3, env3) = build_auto_env(&cmd_pkg, &with_pkg, &bound, Some("custom-svc"), None);
        assert_eq!(svc3, "custom-svc");
        assert_eq!(find_env(&env3, "OTEL_SERVICE_NAME"), None);

        // 4. Explicit user service.name in OTEL_RESOURCE_ATTRIBUTES is preserved and not overridden.
        let (svc_ra, env_ra) = build_auto_env(
            &cmd_pkg,
            &with_pkg,
            &bound,
            None,
            Some("deployment.environment=prod,service.name=mine"),
        );
        assert_eq!(svc_ra, "mine");
        assert_eq!(find_env(&env_ra, "OTEL_SERVICE_NAME"), None);

        // 5. npm/pnpm/yarn/npx use nearest package.json name (from cwd or --prefix).
        for runner in ["npm", "pnpm", "yarn", "npx"] {
            let cmd_runner = vec![OsString::from(runner), OsString::from("start")];
            let (r_svc, r_env) = build_auto_env(&cmd_runner, &with_pkg, &bound, None, None);
            assert_eq!(r_svc, "orders-api", "runner={runner}");
            assert_eq!(
                find_env(&r_env, "OTEL_SERVICE_NAME"),
                Some("orders-api"),
                "runner={runner}"
            );

            // Without package.json, do not force OTEL_SERVICE_NAME=npm/npx.
            let (r_svc2, r_env2) = build_auto_env(&cmd_runner, &without_pkg, &bound, None, None);
            assert_eq!(r_svc2, runner, "runner={runner}");
            assert_eq!(
                find_env(&r_env2, "OTEL_SERVICE_NAME"),
                None,
                "runner={runner}"
            );
        }

        // 6. Non-Node binary still gets its executable basename as default OTEL_SERVICE_NAME
        //    unless OTEL_RESOURCE_ATTRIBUTES sets service.name.
        let cmd_bin = vec![OsString::from("./checkout-worker")];
        let (svc4, env4) = build_auto_env(&cmd_bin, &without_pkg, &bound, None, None);
        assert_eq!(svc4, "checkout-worker");
        assert_eq!(
            find_env(&env4, "OTEL_SERVICE_NAME"),
            Some("checkout-worker")
        );
        let (svc5, env5) = build_auto_env(
            &cmd_bin,
            &without_pkg,
            &bound,
            None,
            Some("service.name=custom-bin"),
        );
        assert_eq!(svc5, "custom-bin");
        assert_eq!(find_env(&env5, "OTEL_SERVICE_NAME"), None);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_summary_reports_counts_refused_lost_and_next_command() {
        let counts = IngestCounts {
            logs: 12,
            spans: 45,
            metric_points: 6,
            histograms: 2,
            series: 3,
        };
        assert_eq!(
            format_run_summary(counts, 0, 0, None),
            "microscope run summary: 12 logs, 45 spans, 8 metrics (try: `microscope traces`)"
        );
        assert_eq!(
            format_run_summary(counts, 500, 10, Some(Path::new("/tmp/out"))),
            "microscope run summary: 12 logs, 45 spans, 8 metrics, 500 refused (503/retryable), 10 lost (try: `microscope traces --run /tmp/out`)"
        );
        let logs_only = IngestCounts {
            logs: 3,
            ..IngestCounts::default()
        };
        assert_eq!(
            format_run_summary(logs_only, 0, 2, None),
            "microscope run summary: 3 logs, 0 spans, 0 metrics, 2 lost (try: `microscope logs`)"
        );
        let metrics_only = IngestCounts {
            histograms: 4,
            ..IngestCounts::default()
        };
        assert_eq!(
            format_run_summary(metrics_only, 7, 0, None),
            "microscope run summary: 0 logs, 0 spans, 4 metrics, 7 refused (503/retryable) (try: `microscope metrics`)"
        );
    }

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
        let expected = microscope_telemetry::sys::SUPPORTS_LINUX_KERNEL_TELEMETRY;
        assert_eq!(cfg.journald.enabled, expected);
        assert_eq!(cfg.kmsg.enabled, expected);
        assert_eq!(cfg.host_metrics.enabled, expected);
    }

    #[test]
    fn profiled_child_launch_records_usprof_without_pid_attach_entitlement() {
        use std::io::Read as _;

        let dir = std::env::temp_dir().join(format!(
            "microscope-run-profile-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let profile_path = dir.join("profile.usprof");

        let (mut out_rx, out_tx) = std::io::pipe().expect("stdout pipe");
        let mut cmd = Command::new("python3");
        cmd.args(["-c", "print('hello-run-local')"])
            .stdout(Stdio::from(out_tx))
            .stderr(Stdio::null());

        let mut launched_pid = 0_u32;
        let status = run_and_record_child(cmd, &profile_path, |pid| {
            launched_pid = pid;
        })
        .expect("record launched python3 child");
        assert!(status.success());
        assert!(launched_pid > 0);
        assert!(profile_path.is_file(), "expected profile.usprof");

        let mut stdout_text = String::new();
        out_rx
            .read_to_string(&mut stdout_text)
            .expect("read stdout");
        assert_eq!(stdout_text.trim(), "hello-run-local");

        let raw = std::fs::read(&profile_path).expect("read profile.usprof");
        let decoded = microscope_data::capture::file::read(&raw).expect("decode USCOPEOB");
        assert!(!decoded.truncated);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failed_launch_removes_empty_run_dir_and_preserves_previous_latest_run() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let runs_root = std::env::temp_dir().join(format!(
            "microscope-run-failed-launch-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&runs_root);
        std::fs::create_dir_all(&runs_root).unwrap();

        let collect = CollectSet {
            logs: false,
            metrics: false,
            traces: false,
            profile: false,
            output: true,
        };
        let good_args = RunArgs {
            collect: vec!["output".to_owned()],
            scrape: Vec::new(),
            output: None,
            retain: "128MB".to_owned(),
            command: vec![
                OsString::from("python3"),
                OsString::from("-c"),
                OsString::from("print('good run')"),
            ],
        };
        let good_exit = rt
            .block_on(run_local_inner(
                &good_args,
                collect,
                128 * 1024 * 1024,
                Some(runs_root.clone()),
            ))
            .expect("good run succeeds");
        assert_eq!(good_exit, ExitCode::SUCCESS);
        let first_latest = super::super::find_latest_run(&runs_root).expect("first run exists");

        let bad_args = RunArgs {
            collect: vec!["output".to_owned()],
            scrape: Vec::new(),
            output: None,
            retain: "128MB".to_owned(),
            command: vec![OsString::from(
                "microscope-definitely-nonexistent-program-xyz",
            )],
        };
        let bad_res = rt.block_on(run_local_inner(
            &bad_args,
            collect,
            128 * 1024 * 1024,
            Some(runs_root.clone()),
        ));
        assert!(matches!(bad_res, Err(RunLocalError::Launch { .. })));

        let entries: Vec<_> = std::fs::read_dir(&runs_root)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .collect();
        assert_eq!(entries, vec![first_latest.clone()]);
        assert_eq!(
            super::super::find_latest_run(&runs_root),
            Some(first_latest)
        );
        let _ = std::fs::remove_dir_all(&runs_root);
    }
}
