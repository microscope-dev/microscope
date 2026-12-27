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
