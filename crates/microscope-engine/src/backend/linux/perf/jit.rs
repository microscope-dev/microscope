//! Incremental reader for `/tmp/perf-<pid>.map` and `jit-*.dump` JIT symbol maps.
//!
//! Resolves the target's inner-namespace PID via `/proc/<pid>/status` (`NSpid`),
//! caches identity for post-exit reads after short-lived targets terminate, and
//! rejects stale map files whose creation time predates the target process's start time.

use std::io::{Read as _, Seek as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use nix::libc;

use super::decode;

/// Tolerance for `/proc/<pid>/stat` `CLK_TCK` (10 ms) start-time rounding.
const BEGAN_SLACK: Duration = Duration::from_millis(100);

/// Cached namespace identity and start time of a profiled process, used to keep
/// reading `/tmp/perf-<pid>.map` and `jit-*.dump` cleanly after the target exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProcessIdentity {
    pub own_pid: u32,
    pub began: SystemTime,
    pub same_mnt_ns: bool,
}

fn same_mount_namespace(pid: u32) -> bool {
    let Ok(mine) = std::fs::read_link("/proc/self/ns/mnt") else {
        return false;
    };
    let Ok(theirs) = std::fs::read_link(format!("/proc/{pid}/ns/mnt")) else {
        return false;
    };
    mine == theirs
}

#[must_use]
pub fn identify(pid: u32) -> Option<ProcessIdentity> {
    Some(ProcessIdentity {
        own_pid: own_pid(pid)?,
        began: began(pid)?,
        same_mnt_ns: same_mount_namespace(pid),
    })
}

fn same_process_start(a: SystemTime, b: SystemTime) -> bool {
    a.duration_since(b)
        .or_else(|_| b.duration_since(a))
        .is_ok_and(|delta| delta <= BEGAN_SLACK)
}

/// Opens a regular file without blocking on FIFOs or following final symlinks.
fn open_regular_file(path: &Path) -> Result<std::fs::File, MapError> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|error| {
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

pub fn is_anonymous_code(mmap: &decode::Mmap<'_>) -> bool {
    mmap.executable
        && (mmap.path.is_empty()
            || mmap.path == b"//anon"
            || mmap.path.starts_with(b"[anon:")
            || mmap.path.starts_with(b"/memfd:")
            || mmap.path.starts_with(b"memfd:"))
}

#[derive(Debug)]
pub enum MapError {
    Absent,

    Stale,
    Unreadable(std::io::Error),
}

impl std::fmt::Display for MapError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent => formatter.write_str("the process wrote none"),
            Self::Stale => formatter.write_str(
                "it was made before the process began, by an earlier process with its pid",
            ),
            Self::Unreadable(error) => write!(formatter, "it cannot be read: {error}"),
        }
    }
}

#[cfg(test)]
pub fn read_map(pid: u32, from: u64, limit: u64) -> Result<(String, Vec<u8>), MapError> {
    read_map_with_identity(pid, None, None, from, limit)
}

pub fn read_map_with_identity(
    pid: u32,
    cached: Option<ProcessIdentity>,
    recorded_since: Option<SystemTime>,
    from: u64,
    limit: u64,
) -> Result<(String, Vec<u8>), MapError> {
    // Guard against PID reuse: only treat `/proc/<pid>` as the same process if
    // its start time matches our cached identity.
    let live = identify(pid)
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
    let primary_path = if use_proc {
        PathBuf::from(format!("/proc/{pid}/root{named}"))
    } else {
        PathBuf::from(&named)
    };
    let mut file = match open_regular_file(&primary_path) {
        Ok(file) => file,
        Err(MapError::Absent)
            if use_proc && same_mnt_ns && !Path::new(&format!("/proc/{pid}")).exists() =>
        {
            open_regular_file(Path::new(&named))?
        }
        Err(error) => return Err(error),
    };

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
pub fn read_jitdump(
    pid: u32,
    cached: Option<ProcessIdentity>,
    recorded_since: Option<SystemTime>,
    path: &str,
    from: u64,
    limit: u64,
) -> Result<Vec<u8>, MapError> {
    let live = identify(pid)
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

    let primary = if use_proc && path.starts_with('/') {
        PathBuf::from(format!("/proc/{pid}/root{path}"))
    } else {
        PathBuf::from(path)
    };
    let mut file = match open_regular_file(&primary) {
        Ok(file) => file,
        Err(MapError::Absent)
            if use_proc && same_mnt_ns && !Path::new(&format!("/proc/{pid}")).exists() =>
        {
            open_regular_file(Path::new(path))?
        }
        Err(error) => return Err(error),
    };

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
/// `mmap` its jitdump file (or before attach started). Only inspects the
/// process's own `/tmp` namespace (or host `/tmp` when in the same mount
/// namespace).
#[must_use]
pub fn fallback_jitdump_paths(pid: u32, cached: Option<ProcessIdentity>) -> Vec<String> {
    let live = identify(pid)
        .filter(|live| cached.is_none_or(|prev| same_process_start(live.began, prev.began)));
    let (own, dir_prefix, same_mnt_ns) = if let Some(id) = live {
        (id.own_pid, format!("/proc/{pid}/root/tmp"), id.same_mnt_ns)
    } else if let Some(id) = cached {
        if !id.same_mnt_ns {
            return Vec::new();
        }
        (id.own_pid, "/tmp".to_owned(), true)
    } else {
        (pid, "/tmp".to_owned(), true)
    };

    let exact = format!("jit-{own}.dump");
    let suffix = format!("-{own}.dump");
    let mut paths = Vec::new();
    let dir = if Path::new(&dir_prefix).is_dir() {
        dir_prefix
    } else if same_mnt_ns {
        "/tmp".to_owned()
    } else {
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

fn own_pid(pid: u32) -> Option<u32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("NSpid:"))?
        .split_whitespace()
        .last()?
        .parse()
        .ok()
}

fn began(pid: u32) -> Option<std::time::SystemTime> {
    use nix::time::{ClockId, clock_gettime};

    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;

    let ticks: u64 = stat
        .get(stat.rfind(')')? + 1..)?
        .split_whitespace()
        .nth(19)?
        .parse()
        .ok()?;
    let per_second = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .and_then(|ticks| u64::try_from(ticks).ok())
        .filter(|ticks| *ticks > 0)?;
    let since_boot = std::time::Duration::from_secs(ticks / per_second)
        + std::time::Duration::from_nanos((ticks % per_second) * 1_000_000_000 / per_second);

    let duration = |clock| {
        let time = clock_gettime(clock).ok()?;
        Some(
            std::time::Duration::from_secs(u64::try_from(time.tv_sec()).ok()?)
                + std::time::Duration::from_nanos(u64::try_from(time.tv_nsec()).ok()?),
        )
    };
    let now = duration(ClockId::CLOCK_REALTIME)?;
    let boot = now.checked_sub(duration(ClockId::CLOCK_BOOTTIME)?)?;

    std::time::UNIX_EPOCH.checked_add(boot + since_boot)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mmap(path: &[u8], executable: bool) -> decode::Mmap<'_> {
        decode::Mmap {
            pid: crate::model::Pid::new(1),
            start: 0x1000,
            length: 0x1000,
            file_offset: 0,
            inode: None,
            executable,
            path,
            time: 0,
        }
    }

    #[test]
    fn anonymous_code_is_executable_memory_no_file_holds() {
        assert!(is_anonymous_code(&mmap(b"//anon", true)));
        assert!(is_anonymous_code(&mmap(b"", true)));
        assert!(is_anonymous_code(&mmap(b"[anon:jit]", true)));
        assert!(is_anonymous_code(&mmap(b"/memfd:jit-code (deleted)", true)));
        assert!(is_anonymous_code(&mmap(b"memfd:jsc", true)));
        assert!(!is_anonymous_code(&mmap(b"/memfd:data", false)));
        assert!(!is_anonymous_code(&mmap(b"//anon", false)));
        assert!(!is_anonymous_code(&mmap(b"/usr/lib/libc.so.6", true)));
        assert!(!is_anonymous_code(&mmap(b"[vdso]", true)));
    }

    #[test]
    fn a_process_began_when_it_was_spawned() {
        let slack = std::time::Duration::from_millis(50);
        let before = std::time::SystemTime::now();
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .expect("spawn sleep");
        let after = std::time::SystemTime::now();
        let began = began(child.id());
        child.kill().expect("kill sleep");
        child.wait().expect("reap sleep");

        let began = began.expect("its start");
        assert!(
            before - slack <= began && began <= after + slack,
            "{began:?} not within {before:?}..{after:?}"
        );
    }

    #[test]
    fn a_map_made_after_its_process_began_is_read_past_where_asked() {
        let pid = std::process::id();
        let own = own_pid(pid).expect("its own pid");
        let path = format!("/tmp/perf-{own}.map");
        if std::path::Path::new(&path).exists() {
            assert!(matches!(read_map(pid, 0, u64::MAX), Err(MapError::Stale)));
            std::fs::remove_file(&path).expect("remove a stale map");
        }

        std::fs::write(&path, b"1000 10 first\n2000 1").expect("write the map");

        let read = read_map(pid, 5, u64::MAX);
        std::fs::remove_file(&path).expect("remove the map");
        let (named, bytes) = read.expect("a map made after the process began");
        assert_eq!(named, path);
        assert_eq!(bytes, b"10 first\n2000 1");
        assert!(matches!(read_map(pid, 0, u64::MAX), Err(MapError::Absent)));
    }
}
