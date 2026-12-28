//! OS-neutral incremental reader for `/tmp/perf-<pid>.map` and `jit-*.dump`
//! JIT symbol maps.
//!
//! Resolves per-OS process identity via `backend::os::jit_identify`, handles
//! Linux mount-namespace `/proc/<pid>/root` lookups when applicable, and
//! rejects stale files predating the target process's start time.

use std::io::{Read as _, Seek as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub use crate::target::perf_types::{MapError, ProcessIdentity};

/// Tolerance for process start-time rounding (e.g. `/proc/<pid>/stat` `CLK_TCK`).
const BEGAN_SLACK: Duration = Duration::from_millis(100);

#[must_use]
pub fn jit_identify(pid: u32) -> Option<ProcessIdentity> {
    super::os::jit_identify(pid)
}

fn same_process_start(a: SystemTime, b: SystemTime) -> bool {
    a.duration_since(b)
        .or_else(|_| b.duration_since(a))
        .is_ok_and(|delta| delta <= BEGAN_SLACK)
}

/// Opens a regular file without blocking on FIFOs or following final symlinks.
fn open_regular_file(path: &Path) -> Result<std::fs::File, MapError> {
    let file = super::unix::open_nonblock_no_follow(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            MapError::Absent
        } else {
            MapError::Unreadable(error)
        }
    })?;
    let meta = file.metadata().map_err(MapError::Unreadable)?;
    if !meta.file_type().is_file() {
        return Err(MapError::Unreadable(std::io::Error::other(
            "not a regular file",
        )));
    }
    Ok(file)
}

fn check_fresh(file: &std::fs::File, started: SystemTime) -> Result<(), MapError> {
    let made = file
        .metadata()
        .and_then(|metadata| metadata.created().or_else(|_| metadata.modified()))
        .map_err(MapError::Unreadable)?;
    if made.checked_add(BEGAN_SLACK).is_some_and(|t| t < started) {
        return Err(MapError::Stale);
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn open_in_process_ns(
    pid: u32,
    path: &str,
    use_proc: bool,
    same_mnt_ns: bool,
) -> Result<std::fs::File, MapError> {
    let primary = if use_proc && path.starts_with('/') {
        PathBuf::from(format!("/proc/{pid}/root{path}"))
    } else {
        PathBuf::from(path)
    };
    match open_regular_file(&primary) {
        Ok(file) => Ok(file),
        Err(MapError::Absent)
            if use_proc && same_mnt_ns && !Path::new(&format!("/proc/{pid}")).exists() =>
        {
            open_regular_file(Path::new(path))
        }
        Err(error) => Err(error),
    }
}

#[cfg(not(target_os = "linux"))]
fn open_in_process_ns(
    _pid: u32,
    path: &str,
    _use_proc: bool,
    _same_mnt_ns: bool,
) -> Result<std::fs::File, MapError> {
    open_regular_file(Path::new(path))
}

#[cfg(target_os = "linux")]
fn tmp_dir_for_process(pid: u32, use_proc: bool, same_mnt_ns: bool) -> Option<PathBuf> {
    if use_proc {
        let proc_tmp = PathBuf::from(format!("/proc/{pid}/root/tmp"));
        if proc_tmp.is_dir() {
            return Some(proc_tmp);
        }
        return same_mnt_ns.then(|| PathBuf::from("/tmp"));
    }
    same_mnt_ns.then(|| PathBuf::from("/tmp"))
}

#[cfg(not(target_os = "linux"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "matches the Linux tmp_dir_for_process signature, which returns None across mount namespaces"
)]
fn tmp_dir_for_process(_pid: u32, _use_proc: bool, _same_mnt_ns: bool) -> Option<PathBuf> {
    Some(PathBuf::from("/tmp"))
}

/// Reads bytes from `/tmp/perf-<own_pid>.map` starting at `from` (up to `limit` bytes),
/// validating process identity and creation-time freshness.
pub fn jit_read_map_with_identity(
    pid: u32,
    cached: Option<ProcessIdentity>,
    recorded_since: Option<SystemTime>,
    from: u64,
    limit: u64,
) -> Result<(String, Vec<u8>), MapError> {
    let live = jit_identify(pid)
        .filter(|live| cached.is_none_or(|prev| same_process_start(live.began, prev.began)));
    let (own, started, same_mnt_ns, use_proc) = if let Some(id) = live {
        (id.own_pid, id.began, id.same_mnt_ns, true)
    } else if let Some(id) = cached {
        if !id.same_mnt_ns {
            return Err(MapError::Absent);
        }
        (id.own_pid, id.began, true, false)
    } else if let Some(since) = recorded_since {
        (pid, since, true, false)
    } else {
        return Err(MapError::Absent);
    };

    let named = format!("/tmp/perf-{own}.map");
    let mut file = open_in_process_ns(pid, &named, use_proc, same_mnt_ns)?;
    check_fresh(&file, started)?;

    let mut bytes = Vec::new();
    file.seek(std::io::SeekFrom::Start(from))
        .and_then(|_| file.take(limit).read_to_end(&mut bytes))
        .map_err(MapError::Unreadable)?;
    Ok((named, bytes))
}

/// Reads bytes from a `jitdump` file starting at `from` (up to `limit` bytes),
/// respecting mount-namespace boundaries, regular-file / non-blocking opens,
/// PID-reuse checks, and staleness checks.
pub fn jit_read_jitdump(
    pid: u32,
    cached: Option<ProcessIdentity>,
    recorded_since: Option<SystemTime>,
    path: &str,
    from: u64,
    limit: u64,
) -> Result<Vec<u8>, MapError> {
    let live = jit_identify(pid)
        .filter(|live| cached.is_none_or(|prev| same_process_start(live.began, prev.began)));
    let (started, same_mnt_ns, use_proc) = if let Some(id) = live {
        (Some(id.began), id.same_mnt_ns, true)
    } else if let Some(id) = cached {
        if !id.same_mnt_ns {
            return Err(MapError::Absent);
        }
        (Some(id.began), true, false)
    } else {
        (recorded_since, true, false)
    };

    let mut file = open_in_process_ns(pid, path, use_proc, same_mnt_ns)?;
    if let Some(started) = started {
        check_fresh(&file, started)?;
    }

    let mut bytes = Vec::new();
    file.seek(std::io::SeekFrom::Start(from))
        .and_then(|_| file.take(limit).read_to_end(&mut bytes))
        .map_err(MapError::Unreadable)?;
    Ok(bytes)
}

/// Returns candidate `/tmp/jit-*.dump` paths for `pid` when a JIT did not
/// `mmap` its jitdump file (or before attach started).
#[must_use]
pub fn jit_fallback_jitdump_paths(pid: u32, cached: Option<ProcessIdentity>) -> Vec<String> {
    let live = jit_identify(pid)
        .filter(|live| cached.is_none_or(|prev| same_process_start(live.began, prev.began)));
    let (own, use_proc, same_mnt_ns) = if let Some(id) = live {
        (id.own_pid, true, id.same_mnt_ns)
    } else if let Some(id) = cached {
        if !id.same_mnt_ns {
            return Vec::new();
        }
        (id.own_pid, false, true)
    } else {
        (pid, false, true)
    };

    let exact = format!("jit-{own}.dump");
    let suffix = format!("-{own}.dump");
    let mut paths = Vec::new();
    let Some(dir) = tmp_dir_for_process(pid, use_proc, same_mnt_ns) else {
        return paths;
    };
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return paths;
    };
    for entry in entries.flatten().take(4096) {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if name == exact || (name.starts_with("jit-") && name.ends_with(&suffix)) {
            paths.push(format!("/tmp/{name}"));
            if paths.len() >= 16 {
                break;
            }
        }
    }
    paths
}
