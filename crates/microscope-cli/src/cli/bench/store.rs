//! Local run directory storage for `microscope bench` reports and follow-up profiles.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context as _, Result, bail};

use crate::cli::config::state_directory;

static RUN_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

/// Root directory storing local benchmark runs: `$XDG_STATE_HOME/microscope/bench`.
#[must_use]
pub fn bench_runs_root() -> Option<PathBuf> {
    if cfg!(test) || std::env::var_os("MICROSCOPE_BENCH_NO_STORE").is_some() {
        return None;
    }
    state_directory().map(|dir| dir.join("bench"))
}

/// Allocates a fresh local benchmark run directory under `root/<id>/`.
pub fn create_run_dir_in(root: &Path) -> Result<PathBuf> {
    let stamp = utc_timestamp_compact();
    let seq = RUN_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let id = format!("{stamp}-{}-{seq}", std::process::id());
    let dir = root.join(id);
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating benchmark run directory {}", dir.display()))?;
    Ok(dir)
}

fn utc_timestamp_compact() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let days = secs / 86_400;
    let sod = secs % 86_400;
    let hour = sod / 3_600;
    let min = (sod % 3_600) / 60;
    let sec = sod % 60;
    // Howard Hinnant's civil-from-days algorithm (UTC, valid for all 64-bit timestamps).
    let z = days.cast_signed() + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097).cast_unsigned();
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    format!("{year:04}{m:02}{d:02}-{hour:02}{min:02}{sec:02}")
}

/// Writes `bench.json` into `run_dir` and returns its path.
pub fn write_run_json<T: serde::Serialize>(run_dir: &Path, report: &T) -> Result<PathBuf> {
    let path = run_dir.join("bench.json");
    let json = serde_json::to_string_pretty(report)?;
    std::fs::write(&path, format!("{json}\n"))
        .with_context(|| format!("writing benchmark report {}", path.display()))?;
    Ok(path)
}

/// Finds the newest local benchmark run directory containing `bench.json` inside `root`.
#[must_use]
pub fn find_latest_bench_json_in(root: &Path) -> Option<PathBuf> {
    let entries = std::fs::read_dir(root).ok()?;
    let mut best: Option<(std::time::SystemTime, String, PathBuf)> = None;
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let report = dir.join("bench.json");
        if !report.is_file() {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let name = entry.file_name().to_string_lossy().into_owned();
        let better = match &best {
            None => true,
            Some((bm, bn, _)) => (mtime, &name) > (*bm, bn),
        };
        if better {
            best = Some((mtime, name, report));
        }
    }
    best.map(|(_, _, p)| p)
}

/// Resolves a benchmark report reference using an explicit runs root (for testing
/// or default `$XDG_STATE_HOME/microscope/bench`).
pub fn resolve_bench_report_in(spec: &str, root: Option<&Path>) -> Result<PathBuf> {
    if spec == "latest" {
        return root.and_then(find_latest_bench_json_in).ok_or_else(|| {
            anyhow::anyhow!("no saved benchmark runs found; run `microscope bench` first")
        });
    }
    let path = PathBuf::from(spec);
    if path.is_file() {
        return Ok(path);
    }
    if path.is_dir() {
        let inside = path.join("bench.json");
        if inside.is_file() {
            return Ok(inside);
        }
        bail!(
            "directory {} does not contain a bench.json report",
            path.display()
        );
    }
    if !spec.contains('/')
        && let Some(root_dir) = root
    {
        let by_id = root_dir.join(spec).join("bench.json");
        if by_id.is_file() {
            return Ok(by_id);
        }
    }
    bail!("benchmark report {spec:?} not found")
}

/// Reads the recorded AB/BA pair order from a prior `microscope bench --json` file.
pub fn load_replay_order(path: &Path) -> Result<Vec<super::stats::PairOrder>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("reading --replay-order {}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("parsing --replay-order {}", path.display()))?;
    let pairs = value
        .get("candidates")
        .and_then(serde_json::Value::as_array)
        .and_then(|c| c.first())
        .and_then(|c| c.get("pairs"))
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{} does not contain a `candidates[0].pairs` array from `microscope bench --json`",
                path.display()
            )
        })?;
    let mut order = Vec::with_capacity(pairs.len());
    for pair in pairs {
        let token = pair
            .get("order")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| anyhow::anyhow!("pair entry missing `order` field"))?;
        order.push(super::stats::PairOrder::parse(token).map_err(anyhow::Error::msg)?);
    }
    if order.is_empty() {
        bail!("--replay-order file contained zero pairs");
    }
    Ok(order)
}
