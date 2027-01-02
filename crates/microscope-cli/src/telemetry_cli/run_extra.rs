//! Subcommands and helpers for `microscope run` (`run list` and `run --attach`).

use std::{
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use anyhow::{Context as _, Result};
use clap::Args;
use microscope_engine::profiler::{
    Preset, ProbeSelection, RecordOptions, SyscallLevel, Watch, record_attached,
};
use microscope_telemetry::normalizer::unix_now_ns;
use nix::sys::time::TimeValLike as _;
use nix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Serialize};

use super::{EXIT_ERR, EXIT_OK, runs_root_dir};

/// List local runs stored under `$XDG_STATE_HOME/microscope/runs`.
#[derive(Args, Clone, Debug, Default)]
pub struct RunListArgs {
    /// Print the run list as JSON.
    #[arg(long)]
    pub json: bool,

    /// Print at most N runs, newest first.
    #[arg(long, value_name = "N", default_value_t = 20)]
    pub limit: usize,
}

#[derive(Debug, Default, Deserialize)]
struct StoredRunMeta {
    run_id: Option<String>,
    started_at: Option<String>,
    ended_at: Option<String>,
    exit_code: Option<i32>,
    #[serde(default)]
    signal: Option<i32>,
    #[serde(default)]
    command: Vec<String>,
}

#[derive(Debug, Serialize)]
struct RunListEntry {
    id: String,
    path: String,
    started_at: Option<String>,
    status: String,
    command: String,
    has_profile: bool,
}

#[must_use]
pub fn run_list(args: &RunListArgs) -> ExitCode {
    match list_runs(args) {
        Ok(()) => ExitCode::from(EXIT_OK),
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(EXIT_ERR)
        }
    }
}

fn list_runs(args: &RunListArgs) -> Result<()> {
    let root = runs_root_dir()?;
    let mut entries = collect_run_entries(&root)?;
    entries.truncate(args.limit);

    if args.json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(());
    }

    if entries.is_empty() {
        println!(
            "No local runs in {}. Start one with `microscope run -- COMMAND`.",
            root.display()
        );
        return Ok(());
    }

    println!(
        "{:<32} {:<10} {:<20} COMMAND",
        "RUN ID", "STATUS", "STARTED"
    );
    for entry in &entries {
        let started = entry
            .started_at
            .as_deref()
            .and_then(|s| s.get(..19))
            .unwrap_or("-");
        println!(
            "{:<32} {:<10} {:<20} {}",
            entry.id, entry.status, started, entry.command
        );
    }
    Ok(())
}

fn collect_run_entries(root: &Path) -> Result<Vec<RunListEntry>> {
    if !root.is_dir() {
        return Ok(Vec::new());
    }
    let mut dirs: Vec<(String, PathBuf)> = std::fs::read_dir(root)
        .with_context(|| format!("reading {}", root.display()))?
        .filter_map(Result::ok)
        .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
        .map(|e| (e.file_name().to_string_lossy().into_owned(), e.path()))
        .collect();
    // Newest first (run IDs start with unix timestamp seconds).
    dirs.sort_by(|a, b| b.0.cmp(&a.0));

    let mut out = Vec::with_capacity(dirs.len());
    for (dir_name, path) in dirs {
        let meta: StoredRunMeta = std::fs::read(path.join("meta.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let id = meta.run_id.unwrap_or(dir_name);
        let live = path.join("query.sock").exists();
        let status = if live {
            "running".to_owned()
        } else if let Some(sig) = meta.signal {
            format!("signal {sig}")
        } else if let Some(code) = meta.exit_code {
            format!("exit {code}")
        } else if meta.ended_at.is_some() {
            "stopped".to_owned()
        } else {
            "unknown".to_owned()
        };
        let command = if meta.command.is_empty() {
            "(machine-wide)".to_owned()
        } else {
            meta.command.join(" ")
        };
        let has_profile = path.join("profile.usprof").is_file();
        out.push(RunListEntry {
            id,
            path: path.display().to_string(),
            started_at: meta.started_at,
            status,
            command,
            has_profile,
        });
    }
    Ok(out)
}

/// Attaches the profiler to an existing `pid` until `stop` is set or the
/// process exits, writing `<run_dir>/profile.usprof` with Unix timestamps.
pub(super) fn attach_and_record(pid: u32, path: &Path, stop: &Arc<AtomicBool>) -> Result<()> {
    let mut options = RecordOptions::preset(Preset::Development);
    options.off_cpu = false;
    options.syscalls.level = SyscallLevel::Off;
    options.probes = ProbeSelection::Off;
    let mono_ns = clock_gettime(ClockId::CLOCK_MONOTONIC)?.num_nanoseconds();
    let offset_ns = unix_now_ns().saturating_sub(mono_ns);
    let mut publish = |profile| {
        let _ = super::run_local::write_shifted_profile(profile, offset_ns, path);
    };
    let mut watch = Watch {
        every: Duration::from_secs(2),
        publish: &mut publish,
        stop,
        save: None,
    };

    let recording = record_attached(pid, &options, &mut watch)?;
    super::run_local::write_shifted_profile(recording.profile, offset_ns, path)?;
    Ok(())
}

fn is_foreground_terminal_group() -> bool {
    use std::io::IsTerminal as _;
    use std::os::fd::AsFd as _;

    let pgrp = nix::unistd::getpgrp();
    let check_fd = |fd: std::os::fd::BorrowedFd<'_>, is_tty: bool| -> bool {
        is_tty && nix::unistd::tcgetpgrp(fd).is_ok_and(|fg| fg == pgrp)
    };
    check_fd(std::io::stdin().as_fd(), std::io::stdin().is_terminal())
        || check_fd(std::io::stdout().as_fd(), std::io::stdout().is_terminal())
        || check_fd(std::io::stderr().as_fd(), std::io::stderr().is_terminal())
}

async fn recv_optional_signal(sig: Option<&mut tokio::signal::unix::Signal>) {
    match sig {
        Some(s) => {
            if s.recv().await.is_none() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

pub(super) async fn wait_for_child_with_signals(
    child_pid: u32,
    mut wait_task: tokio::task::JoinHandle<
        std::result::Result<std::process::ExitStatus, super::run_local::RunLocalError>,
    >,
) -> std::result::Result<
    (
        std::result::Result<std::process::ExitStatus, super::run_local::RunLocalError>,
        bool,
    ),
    super::run_local::RunLocalError,
> {
    use nix::sys::signal::Signal;

    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();
    let mut sigint_count: u32 = 0;
    let mut interrupted = false;

    loop {
        enum WaitEvent {
            Exited(std::result::Result<std::process::ExitStatus, super::run_local::RunLocalError>),
            SigInt,
            SigTerm,
            SigHup,
        }

        let event = tokio::select! {
            res = &mut wait_task => WaitEvent::Exited(res.context("child wait task panicked")?),
            () = recv_optional_signal(sigint.as_mut()) => WaitEvent::SigInt,
            () = recv_optional_signal(sigterm.as_mut()) => WaitEvent::SigTerm,
            () = recv_optional_signal(sighup.as_mut()) => WaitEvent::SigHup,
        };

        match event {
            WaitEvent::Exited(res) => return Ok((res, interrupted)),
            WaitEvent::SigInt => {
                interrupted = true;
                sigint_count = sigint_count.saturating_add(1);
                if let Ok(pid_i32) = i32::try_from(child_pid) {
                    let pid = nix::unistd::Pid::from_raw(pid_i32);
                    if sigint_count == 1 {
                        // On a controlling terminal, Ctrl-C already delivered SIGINT to
                        // the foreground process group; only forward SIGINT when not in it.
                        if !is_foreground_terminal_group() {
                            let _ = nix::sys::signal::kill(pid, Signal::SIGINT);
                        }
                    } else {
                        // A second Ctrl-C escalates to SIGTERM so a stuck child terminates.
                        let _ = nix::sys::signal::kill(pid, Signal::SIGTERM);
                    }
                }
            }
            WaitEvent::SigTerm => {
                interrupted = true;
                if let Ok(pid_i32) = i32::try_from(child_pid) {
                    let _ = nix::sys::signal::kill(
                        nix::unistd::Pid::from_raw(pid_i32),
                        Signal::SIGTERM,
                    );
                }
            }
            WaitEvent::SigHup => {
                interrupted = true;
                if let Ok(pid_i32) = i32::try_from(child_pid) {
                    let _ =
                        nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid_i32), Signal::SIGHUP);
                }
            }
        }
    }
}

pub(super) fn stream_child_pipe<W: std::io::Write>(
    mut rx: std::io::PipeReader,
    mut passthrough: W,
    stream: &'static str,
    capture: bool,
    tx: &tokio::sync::mpsc::Sender<microscope_telemetry::normalizer::TelemetryEvent>,
    sender: &microscope_telemetry::normalizer::RawSenderContext,
) {
    use std::io::Read as _;
    use std::os::fd::AsFd as _;

    use microscope_telemetry::{
        logs_tail::{MultilineJoiner, line_to_raw_log},
        normalizer::TelemetryEvent,
    };
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

    let emit = |ts_ns: i64, st: &'static str, body: String| {
        let log = line_to_raw_log(ts_ns, st, body, sender);
        let _ = tx.blocking_send(TelemetryEvent::Log(log));
    };

    let mut ml = MultilineJoiner::default();
    let mut line_buf: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; 4096];

    loop {
        let timeout = if capture && ml.has_pending() {
            PollTimeout::from(200_u16)
        } else {
            PollTimeout::NONE
        };
        let mut pfd = [PollFd::new(rx.as_fd(), PollFlags::POLLIN)];
        match poll(&mut pfd, timeout) {
            Ok(0) => {
                if let Some((ts_ns, st, body)) = ml.flush_idle(unix_now_ns(), true) {
                    emit(ts_ns, st, body);
                }
                continue;
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Err(_) => break,
            Ok(_) => {}
        }

        let n = match rx.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let Some(bytes) = chunk.get(..n) else {
            break;
        };
        let _ = passthrough.write_all(bytes);
        let _ = passthrough.flush();

        if !capture {
            continue;
        }
        line_buf.extend_from_slice(bytes);
        while let Some(nl) = line_buf.iter().position(|&b| b == b'\n') {
            let raw_line: Vec<u8> = line_buf.drain(..=nl).collect();
            let trimmed = String::from_utf8_lossy(&raw_line)
                .trim_end_matches(['\r', '\n'])
                .to_owned();
            if !trimmed.is_empty() {
                let now = unix_now_ns();
                if let Some((ts_ns, st, body)) = ml.push(now, stream, &trimmed, now) {
                    emit(ts_ns, st, body);
                }
            }
        }
    }

    if capture {
        if !line_buf.is_empty() {
            let trimmed = String::from_utf8_lossy(&line_buf)
                .trim_end_matches(['\r', '\n'])
                .to_owned();
            if !trimmed.is_empty() {
                let now = unix_now_ns();
                if let Some((ts_ns, st, body)) = ml.push(now, stream, &trimmed, now) {
                    emit(ts_ns, st, body);
                }
            }
        }
        if let Some((ts_ns, st, body)) = ml.flush_idle(unix_now_ns(), true) {
            emit(ts_ns, st, body);
        }
    }
}

pub(super) struct TerminationSignals {
    sigterm: Option<tokio::signal::unix::Signal>,
    sigint: Option<tokio::signal::unix::Signal>,
}

impl TerminationSignals {
    /// Registers `SIGTERM` and `SIGINT` receivers before any readiness banner
    /// is printed so a signal sent immediately after the banner is never lost.
    pub(super) fn register() -> Self {
        Self {
            sigterm: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok(),
            sigint: tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok(),
        }
    }

    pub(super) async fn wait(mut self) {
        match (&mut self.sigterm, &mut self.sigint) {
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
}

pub(super) fn probe_prometheus_metrics(port: u16) -> bool {
    use microscope_telemetry::normalizer::RawSenderContext;
    use microscope_telemetry::prometheus::parse_prometheus_text;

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

pub(super) async fn wait_termination_signal() {
    TerminationSignals::register().wait().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collect_run_entries_orders_newest_first_and_reads_metadata() {
        let root = std::env::temp_dir().join(format!("microscope-run-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let older = root.join("1700000001-000-1-aa0001");
        let newer = root.join("1700000002-000-2-bb0002");
        std::fs::create_dir_all(&older).unwrap();
        std::fs::create_dir_all(&newer).unwrap();
        std::fs::write(
            older.join("meta.json"),
            r#"{"run_id":"1700000001-000-1-aa0001","started_at":"2026-12-26T09:00:00Z","ended_at":"2026-12-26T09:01:00Z","exit_code":0,"command":["node","server.mjs"]}"#,
        )
        .unwrap();
        std::fs::write(
            newer.join("meta.json"),
            r#"{"run_id":"1700000002-000-2-bb0002","started_at":"2026-12-26T09:02:00Z","command":["./api"]}"#,
        )
        .unwrap();
        std::fs::write(newer.join("query.sock"), b"").unwrap();
        std::fs::write(newer.join("profile.usprof"), b"USCOPE").unwrap();

        let entries = collect_run_entries(&root).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].id, "1700000002-000-2-bb0002");
        assert_eq!(entries[0].status, "running");
        assert_eq!(entries[0].command, "./api");
        assert!(entries[0].has_profile);

        assert_eq!(entries[1].id, "1700000001-000-1-aa0001");
        assert_eq!(entries[1].status, "exit 0");
        assert_eq!(entries[1].command, "node server.mjs");
        assert!(!entries[1].has_profile);

        let _ = std::fs::remove_dir_all(&root);
    }
}
