//! Lifecycle hook execution (`--setup`, `--prepare`, `--cleanup`) and
//! `[bench]` config merging for `microscope bench`.

use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use microscope_engine::profiler::CpuList;

use crate::cli::config::{BenchConfig, Files as ConfigFiles};

use super::args::{BenchArgs, BenchEnvVar, ShellSpec};
use super::report::PhaseFailure;
use super::runner::MAX_DIAGNOSTIC_STDERR_BYTES;

/// Effective benchmark execution settings resolved from CLI flags, `[bench]`
/// config files (`~/.config/microscope/config.toml`, `.microscope/config.toml`,
/// `.microscope/config.local.toml`), `--set`, and built-in defaults.
#[derive(Debug, Clone)]
pub struct EffectiveBenchSettings {
    pub warmup: u32,
    pub repeat: u32,
    pub threshold: f64,
    pub cpu: Option<CpuList>,
    pub min_duration: Option<Duration>,
    pub timeout: Option<Duration>,
    pub shell: ShellSpec,
    pub check_output: bool,
}

impl EffectiveBenchSettings {
    pub fn resolve(args: &BenchArgs) -> Result<Self> {
        let start = args
            .cwd
            .clone()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let cfg = load_bench_config(&start, args)?;

        let cpu = match &args.cpu {
            Some(c) => Some(c.clone()),
            None => match &cfg.cpu {
                Some(raw) => Some(
                    raw.parse::<CpuList>()
                        .map_err(|e| anyhow::anyhow!("invalid [bench].cpu {raw:?}: {e}"))?,
                ),
                None => None,
            },
        };
        let shell = match &args.shell {
            Some(s) => s.clone(),
            None => match &cfg.shell {
                Some(raw) => raw
                    .parse::<ShellSpec>()
                    .map_err(|e| anyhow::anyhow!("invalid [bench].shell {raw:?}: {e}"))?,
                None => ShellSpec::None,
            },
        };

        Ok(Self {
            warmup: args.warmup.unwrap_or(cfg.warmup),
            repeat: args.repeat.unwrap_or_else(|| cfg.repeat.get()),
            threshold: args.threshold.unwrap_or_else(|| cfg.threshold.get()),
            cpu,
            min_duration: args.min_duration.or_else(|| cfg.min_duration.map(|s| s.0)),
            timeout: args.timeout.or_else(|| cfg.timeout.map(|s| s.0)),
            shell,
            check_output: args.check_output || cfg.check_output,
        })
    }
}

fn load_bench_config(start: &Path, args: &BenchArgs) -> Result<BenchConfig> {
    let settings = ConfigFiles::read(start, &args.settings.user_file())
        .and_then(|files| files.with_overrides(&args.settings.set).settings(false))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(settings.config.bench)
}

pub(super) struct ChildOutput {
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub timed_out: bool,
    pub wall_ns: u64,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Drains `child`'s stdout/stderr pipes on helper threads while waiting up to
/// `timeout` (killing the child on timeout), returning exit status, wall time,
/// and captured output without pipe deadlock.
pub(super) fn wait_child_with_pipes(
    mut child: std::process::Child,
    started: Instant,
    timeout: Option<Duration>,
    label: &str,
) -> Result<ChildOutput> {
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let stdout_thread = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stdout_pipe {
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
        }
        buf
    });
    let stderr_thread = std::thread::spawn(move || -> Vec<u8> {
        let mut buf = Vec::new();
        if let Some(mut pipe) = stderr_pipe {
            let _ = std::io::Read::read_to_end(&mut pipe, &mut buf);
        }
        buf
    });

    let mut timed_out = false;
    let status = if let Some(limit) = timeout {
        loop {
            if let Some(status) = child
                .try_wait()
                .with_context(|| format!("waiting for {label}"))?
            {
                break status;
            }
            if started.elapsed() >= limit {
                timed_out = true;
                // Kill the child's entire process group so grandchildren (e.g.
                // subshells or child workers spawned by a shell script or hook)
                // do not linger and hold stdout/stderr pipes open.
                #[cfg(unix)]
                if let Ok(id) = i32::try_from(child.id()) {
                    let _ = nix::sys::signal::killpg(
                        nix::unistd::Pid::from_raw(id),
                        nix::sys::signal::Signal::SIGKILL,
                    );
                }
                let _ = child.kill();
                break child
                    .wait()
                    .with_context(|| format!("reaping timed-out {label}"))?;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    } else {
        child
            .wait()
            .with_context(|| format!("waiting for {label}"))?
    };

    let wall_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();

    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&status);
    #[cfg(not(unix))]
    let signal = None;

    Ok(ChildOutput {
        exit_code: status.code(),
        signal,
        timed_out,
        wall_ns,
        stdout,
        stderr,
    })
}

/// Runs a lifecycle hook (`--setup`, `--prepare`, or `--cleanup`) via `sh -c`.
/// Returns `Ok(None)` when the hook succeeds (exit 0), or `Ok(Some(PhaseFailure))`
/// when it exits non-zero, terminates by signal, or times out.
#[expect(clippy::too_many_arguments, reason = "explicit hook execution inputs")]
pub fn run_hook(
    phase: &'static str,
    build: &str,
    command: &str,
    round: Option<u32>,
    invocation: Option<u64>,
    cwd: Option<&Path>,
    shared_env: &[BenchEnvVar],
    role_env: &[BenchEnvVar],
    timeout: Option<Duration>,
) -> Result<Option<PhaseFailure>> {
    let mut cmd = Command::new("sh");
    cmd.arg("-c").arg(command);
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    for var in shared_env.iter().chain(role_env) {
        cmd.env(&var.key, &var.value);
    }
    cmd.env("MICROSCOPE_BENCH_PHASE", phase);
    cmd.env("MICROSCOPE_BENCH_ROLE", build);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt as _;
        cmd.process_group(0);
    }

    let started = Instant::now();
    let child = cmd
        .spawn()
        .with_context(|| format!("spawning {phase} hook {command:?}"))?;
    let outcome = wait_child_with_pipes(child, started, timeout, "hook process")?;

    if !outcome.timed_out && outcome.exit_code == Some(0) && outcome.signal.is_none() {
        return Ok(None);
    }

    let stderr_preview: String = String::from_utf8_lossy(&outcome.stderr)
        .trim()
        .chars()
        .take(MAX_DIAGNOSTIC_STDERR_BYTES)
        .collect();
    let base_detail = if outcome.timed_out {
        format!("{phase} hook timed out")
    } else if let Some(sig) = outcome.signal {
        format!("{phase} hook terminated by signal {sig}")
    } else if let Some(code) = outcome.exit_code {
        format!("{phase} hook exited with status {code}")
    } else {
        format!("{phase} hook failed")
    };
    let detail = if stderr_preview.is_empty() {
        base_detail
    } else {
        format!("{base_detail} (stderr: {stderr_preview})")
    };

    Ok(Some(PhaseFailure {
        phase: phase.to_owned(),
        build: build.to_owned(),
        command: command.to_owned(),
        round,
        invocation,
        exit_code: outcome.exit_code,
        signal: outcome.signal,
        timed_out: outcome.timed_out,
        detail,
    }))
}
