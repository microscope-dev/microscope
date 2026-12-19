//! Linux-specific host queries (`/proc`, `openat2`, `eventfd`, `CLOCK_BOOTTIME`,
//! `TCP_QUICKACK`) matching the symmetric `backend` host contract.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, OwnedFd};
use std::os::unix::fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use nix::errno::Errno;
use nix::fcntl::{OFlag, OpenHow, ResolveFlag, openat2};
use nix::time::{ClockId, clock_gettime};

use crate::model::Tid;
use crate::target::perf_types::{MapError, Mapped, ProcessIdentity};
use crate::{LoadBias, ProcessId, ThreadId, VirtualAddress};

/// Zero-overhead session table handle on Linux (Linux `/proc` and
/// `process_vm_readv` operate directly on kernel `pid: u32` without stateful
/// Mach port rights).
#[derive(Clone, Copy, Debug, Default)]
pub struct ProcessAccessTable;

impl ProcessAccessTable {
    #[must_use]
    pub const fn new_session() -> Self {
        Self
    }

    #[must_use]
    pub const fn handle(self, pid: u32) -> ProcessHandle {
        ProcessHandle::from_pid(pid)
    }
}

/// Concrete Linux live-process handle (`pid: u32`).
#[derive(Clone, Copy, Debug)]
pub struct ProcessHandle {
    pid: u32,
}

impl ProcessHandle {
    #[must_use]
    pub const fn from_pid(pid: u32) -> Self {
        Self { pid }
    }

    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    pub fn read_memory(&self, address: u64, buffer: &mut [u8]) -> io::Result<usize> {
        super::perf::read_memory(self.pid, address, buffer)
    }

    #[must_use]
    pub fn read_memory_each(&self, reads: &mut [(VirtualAddress, &mut [u8])]) -> Vec<bool> {
        super::perf::read_memory_each(self.pid, reads)
    }

    pub fn write_memory(&self, address: u64, bytes: &[u8]) -> io::Result<()> {
        super::perf::write_memory(self.pid, address, bytes)
    }

    #[must_use]
    pub fn threads(&self) -> Vec<ThreadId> {
        live_process_threads(self.pid)
    }

    pub fn running_thread_pointers(&self) -> std::result::Result<Vec<(u64, u64)>, String> {
        super::running_thread_pointers(self.pid)
    }

    #[must_use]
    pub fn capture_thread_id(&self, thread: ThreadId) -> Option<u32> {
        super::capture_thread_id(self.pid, thread)
    }

    pub fn mapped_thread_id(&self, host: ThreadId) -> std::result::Result<u32, String> {
        super::mapped_kernel_thread_id(host)
    }

    pub fn mappings(&self) -> io::Result<Vec<Mapped>> {
        super::perf::mappings(self.pid)
    }

    pub fn mapping_at(&self, address: u64) -> io::Result<Option<Mapped>> {
        super::perf::mapping_at(self.pid, address)
    }

    pub fn mappings_at(&self, addresses: &[u64]) -> io::Result<Vec<Mapped>> {
        super::perf::mappings_at(self.pid, addresses)
    }

    #[must_use]
    pub fn attached_threads(&self) -> (Option<String>, Vec<(Tid, Option<String>)>) {
        super::attached_process_threads(self.pid)
    }

    #[must_use]
    pub fn mapped_executable_paths(&self) -> Vec<PathBuf> {
        super::mapped_executable_paths(self.pid)
    }

    #[must_use]
    pub fn program_bias(&self) -> Option<LoadBias> {
        super::perf::program_bias(self.pid)
    }
}

#[must_use]
pub const fn os_product_version() -> Option<String> {
    None
}

#[must_use]
pub const fn debugger_entitlement_remediation() -> Option<String> {
    None
}

#[must_use]
pub const fn load_system_cached_module(
    _path: &Path,
    _id: crate::ModuleImageId,
) -> Option<crate::debug_info::DebugInfo> {
    None
}

pub(crate) fn process_exe_link(process: i32) -> io::Result<(PathBuf, PathBuf)> {
    let leader = PathBuf::from(format!("/proc/{process}/exe"));
    let error = match fs::read_link(&leader) {
        Ok(display) => return Ok((leader, display)),
        Err(error) => error,
    };

    let Ok(mut threads) = fs::read_dir(format!("/proc/{process}/task")) else {
        return Err(error);
    };

    threads
        .find_map(|thread| {
            let link = thread.ok()?.path().join("exe");
            let display = fs::read_link(&link).ok()?;
            Some((link, display))
        })
        .ok_or(error)
}

#[must_use]
pub fn live_process_threads(pid: u32) -> Vec<crate::ThreadId> {
    let mut threads: Vec<crate::ThreadId> = fs::read_dir(format!("/proc/{pid}/task"))
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .map(crate::ThreadId::new)
        .collect();
    threads.sort_unstable();
    threads
}

pub fn pid_namespace_id(pid: u32) -> std::result::Result<(u64, u64), String> {
    let namespace = fs::metadata(format!("/proc/{pid}/ns/pid"))
        .map_err(|error| format!("its pid namespace cannot be read: {error}"))?;
    Ok((namespace.dev(), namespace.ino()))
}

#[must_use]
pub fn own_vdso() -> Option<(Vec<u8>, u64)> {
    let maps = fs::read_to_string("/proc/self/maps").ok()?;
    let range = crate::process_atlas::maps::vdso_mapping(&maps)?;
    let memory = fs::File::open("/proc/self/mem").ok()?;
    let image =
        crate::core_file::vdso::read_memory_image(range.start, range.end, |address, buffer| {
            memory.read_exact_at(buffer, address).is_ok()
        })
        .ok()?;
    let link = image
        .load_bias
        .wrapping_unload(crate::VirtualAddress::new(range.start));
    Some((image.data, link.get()))
}

#[must_use]
pub fn monotonic_ns() -> u64 {
    clock_gettime(ClockId::CLOCK_MONOTONIC).map_or(0, |time| {
        u64::try_from(time.tv_sec()).unwrap_or(0) * 1_000_000_000
            + u64::try_from(time.tv_nsec()).unwrap_or(0)
    })
}

#[must_use]
pub fn hardware_cycles_error_detail(error: &io::Error) -> String {
    match error.raw_os_error() {
        Some(nix::libc::EACCES | nix::libc::EPERM) => {
            let paranoid = fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
                .map_or_else(|_| "unknown".to_owned(), |t| t.trim().to_owned());
            format!("{error}; perf_event_paranoid is {paranoid}")
        }
        _ => error.to_string(),
    }
}

#[must_use]
pub fn process_began_by(pid: u32, time: i64) -> bool {
    let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let ticks = stat
        .rfind(')')
        .and_then(|end| stat.get(end + 1..))
        .and_then(|rest| rest.split_whitespace().nth(19))
        .and_then(|ticks| ticks.parse::<i128>().ok());
    let per_second = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .map(i128::from)
        .filter(|ticks| *ticks > 0);
    let nanoseconds = |clock| {
        clock_gettime(clock)
            .ok()
            .map(|time| i128::from(time.tv_sec()) * 1_000_000_000 + i128::from(time.tv_nsec()))
    };
    let (Some(ticks), Some(per_second), Some(boot), Some(monotonic)) = (
        ticks,
        per_second,
        nanoseconds(ClockId::CLOCK_BOOTTIME),
        nanoseconds(ClockId::CLOCK_MONOTONIC),
    ) else {
        return false;
    };

    let began = ticks * 1_000_000_000 / per_second - (boot - monotonic);
    began <= i128::from(time)
}

#[must_use]
pub fn process_path(pid: u32) -> Option<PathBuf> {
    fs::read_link(format!("/proc/{pid}/exe")).ok()
}

/// Returns an openable path to `pid`'s main executable image (`/proc/{pid}/exe`
/// so deleted binaries and binaries in another mount namespace remain openable).
#[must_use]
pub fn process_executable_path(pid: u32) -> PathBuf {
    PathBuf::from(format!("/proc/{pid}/exe"))
}

#[must_use]
pub fn process_cpu() -> Duration {
    super::perf::sys::process_cpu()
}

#[must_use]
pub fn thread_cpu() -> Duration {
    super::perf::sys::thread_cpu()
}

#[must_use]
pub fn current_thread_id() -> u32 {
    rustix::thread::gettid()
        .as_raw_nonzero()
        .get()
        .unsigned_abs()
}

#[must_use]
pub fn jit_identify(pid: u32) -> Option<ProcessIdentity> {
    super::perf::jit::identify(pid)
}

#[must_use]
pub fn jit_fallback_jitdump_paths(pid: u32, cached: Option<ProcessIdentity>) -> Vec<String> {
    super::perf::jit::fallback_jitdump_paths(pid, cached)
}

pub fn jit_read_jitdump(
    pid: u32,
    cached: Option<ProcessIdentity>,
    recorded_since: Option<SystemTime>,
    path: &str,
    from: u64,
    limit: u64,
) -> std::result::Result<Vec<u8>, MapError> {
    super::perf::jit::read_jitdump(pid, cached, recorded_since, path, from, limit)
}

pub fn jit_read_map_with_identity(
    pid: u32,
    cached: Option<ProcessIdentity>,
    recorded_since: Option<SystemTime>,
    from: u64,
    limit: u64,
) -> std::result::Result<(String, Vec<u8>), MapError> {
    super::perf::jit::read_map_with_identity(pid, cached, recorded_since, from, limit)
}

/// Opens a sysroot directory handle for safe confined lookups (`O_PATH | O_DIRECTORY`).
pub fn open_sysroot(path: &Path) -> io::Result<OwnedFd> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_PATH | nix::libc::O_DIRECTORY)
        .open(path)
        .map(Into::into)
}

/// Safely opens `recorded` inside `sysroot_dir` via `openat2(RESOLVE_IN_ROOT | RESOLVE_NO_MAGICLINKS)`.
pub fn open_in_sysroot(
    sysroot_dir: &OwnedFd,
    _sysroot_path: &Path,
    recorded: &Path,
) -> io::Result<(fs::File, PathBuf, PathBuf)> {
    const RESOLVE_ATTEMPTS: usize = 16;

    let how = OpenHow::new()
        .flags(OFlag::O_PATH | OFlag::O_CLOEXEC)
        .resolve(ResolveFlag::RESOLVE_IN_ROOT | ResolveFlag::RESOLVE_NO_MAGICLINKS);
    let mut attempts = 0;
    let file = loop {
        attempts += 1;
        match openat2(sysroot_dir, recorded, how) {
            Err(Errno::EAGAIN) if attempts < RESOLVE_ATTEMPTS => {}
            result => {
                break result.map(fs::File::from).map_err(io::Error::from)?;
            }
        }
    };
    let read_path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
    let canonical = fs::read_link(&read_path)?;
    Ok((file, canonical, read_path))
}

/// Opens a path via `O_PATH` without blocking on FIFOs.
pub fn open_regular_path(path: &Path) -> io::Result<(fs::File, PathBuf, PathBuf)> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_PATH)
        .open(path)?;
    let read_path = PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()));
    let canonical = fs::read_link(&read_path)?;
    Ok((file, canonical, read_path))
}

pub fn process_environ(pid: ProcessId) -> io::Result<Vec<u8>> {
    fs::read(format!("/proc/{}/environ", pid.get()))
}

pub fn process_cmdline(pid: ProcessId) -> io::Result<Vec<u8>> {
    fs::read(format!("/proc/{}/cmdline", pid.get()))
}

pub fn loopback_listeners(pid: ProcessId) -> std::result::Result<Vec<SocketAddr>, Arc<str>> {
    let problem = |error: io::Error| -> Arc<str> {
        format!("cannot read the process's sockets: {error}").into()
    };
    let mut inodes = BTreeSet::new();
    for entry in fs::read_dir(format!("/proc/{}/fd", pid.get())).map_err(problem)? {
        let Ok(target) = fs::read_link(entry.map_err(problem)?.path()) else {
            continue;
        };
        if let Some(inode) = target
            .to_str()
            .and_then(|target| target.strip_prefix("socket:["))
            .and_then(|target| target.strip_suffix(']'))
            .and_then(|inode| inode.parse::<u64>().ok())
        {
            inodes.insert(inode);
        }
    }

    let table = fs::read_to_string(format!("/proc/{}/net/tcp", pid.get())).map_err(problem)?;
    Ok(crate::control::inspector::protocol::listeners(
        &table, &inodes,
    ))
}

pub struct WakeSignal(OwnedFd);

impl WakeSignal {
    pub fn new() -> io::Result<Self> {
        use rustix::event::EventfdFlags;
        Ok(Self(rustix::event::eventfd(
            0,
            EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK,
        )?))
    }

    pub fn signal(&self) {
        let _ = rustix::io::write(&self.0, &1_u64.to_ne_bytes());
    }

    pub fn drain(&self) {
        let mut count = [0; 8];
        let _ = rustix::io::read(&self.0, &mut count);
    }
}

pub fn set_tcp_quickack(stream: &std::net::TcpStream) -> io::Result<()> {
    rustix::net::sockopt::set_tcp_quickack(stream, true)?;
    Ok(())
}

pub fn poll_socket_and_wake(
    socket: BorrowedFd<'_>,
    readable: bool,
    writable: bool,
    wake: &WakeSignal,
) -> io::Result<(bool, bool)> {
    super::super::unix::poll_two(socket, readable, writable, wake.0.as_fd())
}

#[cfg(test)]
pub fn bind_unlistening_tcp_socket() -> io::Result<(OwnedFd, SocketAddr)> {
    use rustix::net::{AddressFamily, SocketType};

    let socket = rustix::net::socket(AddressFamily::INET, SocketType::STREAM, None)?;
    rustix::net::bind(&socket, &SocketAddr::from(([127, 0, 0, 1], 0)))?;
    let address = rustix::net::getsockname(&socket)?
        .try_into()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-IPv4"))?;
    Ok((socket, address))
}

#[cfg(test)]
#[must_use]
pub fn has_thread_named(name: &str) -> bool {
    fs::read_dir("/proc/self/task")
        .expect("tasks")
        .filter_map(|task| fs::read_to_string(task.ok()?.path().join("comm")).ok())
        .any(|comm| comm.trim() == name)
}
