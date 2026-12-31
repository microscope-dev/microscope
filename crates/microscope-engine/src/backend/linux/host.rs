//! Linux-specific host queries (`/proc`, `openat2`, `CLOCK_BOOTTIME`,
//! `TCP_QUICKACK`) matching the symmetric `backend` host contract.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::os::fd::{AsRawFd as _, BorrowedFd, OwnedFd};
use std::os::unix::fs::{FileExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use nix::errno::Errno;
use nix::fcntl::{OFlag, OpenHow, ResolveFlag, openat2};
use nix::time::{ClockId, clock_gettime};

use crate::model::Tid;
use crate::target::perf_types::{Mapped, ProcessIdentity};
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
pub const fn in_system_cache(_path: &Path) -> bool {
    false
}

#[must_use]
pub const fn load_system_cached_module(
    _path: &Path,
    _id: crate::ModuleImageId,
) -> Option<crate::debug_info::DebugInfo> {
    None
}

pub fn process_exe_link(process: i32) -> io::Result<(PathBuf, PathBuf)> {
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
    super::proc_status::read_process_threads(pid)
        .unwrap_or_default()
        .into_iter()
        .map(|tid| crate::ThreadId::new(u64::from(tid)))
        .collect()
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
    let ticks = i32::try_from(pid)
        .ok()
        .and_then(super::proc_status::process_start_time)
        .map(i128::from);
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

fn socket_inodes(pid: ProcessId) -> io::Result<BTreeSet<u64>> {
    let mut inodes = BTreeSet::new();
    for entry in fs::read_dir(format!("/proc/{}/fd", pid.get()))? {
        let Ok(target) = fs::read_link(entry?.path()) else {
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
    Ok(inodes)
}

pub fn loopback_listeners(pid: ProcessId) -> std::result::Result<Vec<SocketAddr>, Arc<str>> {
    let problem = |error: io::Error| -> Arc<str> {
        format!("cannot read the process's sockets: {error}").into()
    };
    let inodes = socket_inodes(pid).map_err(problem)?;
    let table = fs::read_to_string(format!("/proc/{}/net/tcp", pid.get())).map_err(problem)?;
    Ok(proc_net_tcp_listeners(&table, &inodes))
}

/// Returns `true` when `/proc/<pid>/net/tcp{,6}` proves that a different process in `pid`'s
/// network namespace is already listening on loopback (or wildcard) `port`.
#[must_use]
pub fn loopback_port_occupied_by_other(pid: ProcessId, port: u16) -> bool {
    if port == 0 {
        return false;
    }
    let Ok(own_inodes) = socket_inodes(pid) else {
        return false;
    };
    if let Ok(v4) = fs::read_to_string(format!("/proc/{}/net/tcp", pid.get()))
        && port_occupied_by_other_v4(&v4, &own_inodes, port)
    {
        return true;
    }
    if let Ok(v6) = fs::read_to_string(format!("/proc/{}/net/tcp6", pid.get()))
        && port_occupied_by_other_v6(&v6, &own_inodes, port)
    {
        return true;
    }
    false
}

fn proc_net_tcp_listeners(table: &str, inodes: &BTreeSet<u64>) -> Vec<SocketAddr> {
    use std::net::{Ipv4Addr, SocketAddrV4};
    const LISTEN: &str = "0A";

    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            let (local, state, inode) = (fields.get(1)?, fields.get(3)?, fields.get(9)?);
            if *state != LISTEN || !inodes.contains(&inode.parse().ok()?) {
                return None;
            }
            let (address, port) = local.split_once(':')?;
            let address = Ipv4Addr::from(u32::from_str_radix(address, 16).ok()?.swap_bytes());
            let port = u16::from_str_radix(port, 16).ok()?;
            address
                .is_loopback()
                .then(|| SocketAddr::V4(SocketAddrV4::new(address, port)))
        })
        .collect()
}

fn port_occupied_by_other_v4(table: &str, own_inodes: &BTreeSet<u64>, port: u16) -> bool {
    use std::net::Ipv4Addr;
    const LISTEN: &str = "0A";

    table.lines().skip(1).any(|line| {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        let (Some(&local), Some(&state), Some(&inode)) =
            (fields.get(1), fields.get(3), fields.get(9))
        else {
            return false;
        };
        if state != LISTEN {
            return false;
        }
        let Ok(inode) = inode.parse::<u64>() else {
            return false;
        };
        if own_inodes.contains(&inode) {
            return false;
        }
        let Some((addr_hex, port_hex)) = local.split_once(':') else {
            return false;
        };
        let (Ok(addr_raw), Ok(local_port)) = (
            u32::from_str_radix(addr_hex, 16),
            u16::from_str_radix(port_hex, 16),
        ) else {
            return false;
        };
        if local_port != port {
            return false;
        }
        let address = Ipv4Addr::from(addr_raw.swap_bytes());
        address.is_loopback() || address.is_unspecified()
    })
}

fn port_occupied_by_other_v6(table: &str, own_inodes: &BTreeSet<u64>, port: u16) -> bool {
    const LISTEN: &str = "0A";

    table.lines().skip(1).any(|line| {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        let (Some(&local), Some(&state), Some(&inode)) =
            (fields.get(1), fields.get(3), fields.get(9))
        else {
            return false;
        };
        if state != LISTEN {
            return false;
        }
        let Ok(inode) = inode.parse::<u64>() else {
            return false;
        };
        if own_inodes.contains(&inode) {
            return false;
        }
        let Some((addr_hex, port_hex)) = local.split_once(':') else {
            return false;
        };
        let Ok(local_port) = u16::from_str_radix(port_hex, 16) else {
            return false;
        };
        if local_port != port || addr_hex.len() != 32 {
            return false;
        }
        let Some(address) = parse_proc_ipv6(addr_hex) else {
            return false;
        };
        address.is_loopback()
            || address.is_unspecified()
            || address
                .to_ipv4_mapped()
                .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
    })
}

fn parse_proc_ipv6(hex: &str) -> Option<std::net::Ipv6Addr> {
    let mut octets = [0_u8; 16];
    let (chunks, remainder) = hex.as_bytes().as_chunks::<8>();
    if !remainder.is_empty() || chunks.len() != 4 {
        return None;
    }
    for (idx, chunk) in chunks.iter().enumerate() {
        let text = std::str::from_utf8(chunk).ok()?;
        let word = u32::from_str_radix(text, 16).ok()?;
        let slot = octets.get_mut(idx * 4..idx * 4 + 4)?;
        slot.copy_from_slice(&word.to_ne_bytes());
    }
    Some(std::net::Ipv6Addr::from(octets))
}

pub fn set_tcp_quickack(fd: BorrowedFd<'_>) -> io::Result<()> {
    rustix::net::sockopt::set_tcp_quickack(fd, true)?;
    Ok(())
}

#[must_use]
pub fn host_cpu_model() -> String {
    fs::read_to_string("/proc/cpuinfo")
        .ok()
        .and_then(|info| {
            info.lines()
                .find_map(|line| line.strip_prefix("model name"))
                .map(|line| line.trim_start_matches([' ', '\t', ':']).to_owned())
        })
        .unwrap_or_default()
}

/// Restores the calling process's original CPU affinity when dropped.
pub struct BenchAffinityGuard {
    previous: Option<nix::sched::CpuSet>,
}

impl Drop for BenchAffinityGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.previous {
            let _ = nix::sched::sched_setaffinity(nix::unistd::Pid::from_raw(0), &prev);
        }
    }
}

fn format_cpuset(set: &nix::sched::CpuSet) -> Option<String> {
    let cpus: Vec<u32> = (0..nix::sched::CpuSet::count())
        .filter(|&i| set.is_set(i).unwrap_or(false))
        .filter_map(|i| u32::try_from(i).ok())
        .collect();
    (!cpus.is_empty()).then(|| super::perf::format_cpu_slice(&cpus))
}

/// Validates and applies optional CPU affinity pinning for benchmarked child
/// processes, verifying the effective mask via `sched_getaffinity`.
pub fn apply_bench_cpu_affinity(
    requested: Option<&crate::target::perf_types::CpuList>,
) -> std::result::Result<(Option<String>, BenchAffinityGuard), String> {
    let previous = nix::sched::sched_getaffinity(nix::unistd::Pid::from_raw(0)).ok();
    if let Some(cpus) = requested {
        super::perf::validate_cpus(cpus).map_err(|err| err.to_string())?;
        super::perf::pin_pid_to_cpus(0, cpus).map_err(|err| err.to_string())?;
    }
    let effective = nix::sched::sched_getaffinity(nix::unistd::Pid::from_raw(0))
        .ok()
        .and_then(|set| format_cpuset(&set));
    Ok((
        effective,
        BenchAffinityGuard {
            previous: requested.and(previous),
        },
    ))
}

/// Hardware PMU counters attached to a benchmarked child process.
pub struct BenchPmuGuard {
    cycles: Option<std::os::fd::OwnedFd>,
    instructions: Option<std::os::fd::OwnedFd>,
    reason: Option<String>,
}

impl BenchPmuGuard {
    #[must_use]
    pub fn read(&self) -> (Option<u64>, Option<u64>, Option<String>) {
        let cycles = self
            .cycles
            .as_ref()
            .and_then(|fd| super::perf::sys::read_counter(fd).ok());
        let instructions = self
            .instructions
            .as_ref()
            .and_then(|fd| super::perf::sys::read_counter(fd).ok());
        (cycles, instructions, self.reason.clone())
    }
}

/// Opportunistically opens Linux hardware `cycles` and `instructions` counters
/// for `pid` (including descendants via `INHERIT`).
///
/// Never fabricates zeros when counters are unavailable; returns a concrete
/// unavailability reason instead.
#[must_use]
pub fn open_bench_pmu(pid: u32) -> (Option<BenchPmuGuard>, Option<String>) {
    use super::perf::sys;
    let try_open = |config: u64| -> std::io::Result<std::os::fd::OwnedFd> {
        sys::open_counter(pid, sys::TYPE_HARDWARE, config, false, false)
            .or_else(|_| sys::open_counter(pid, sys::TYPE_HARDWARE, config, false, true))
    };
    let cycles = try_open(sys::COUNT_HW_CPU_CYCLES);
    let instructions = try_open(sys::COUNT_HW_INSTRUCTIONS);
    match (cycles, instructions) {
        (Ok(c), Ok(i)) => (
            Some(BenchPmuGuard {
                cycles: Some(c),
                instructions: Some(i),
                reason: None,
            }),
            None,
        ),
        (Ok(c), Err(err)) => {
            let reason = format!(
                "instructions counter unavailable: {}",
                hardware_cycles_error_detail(&err)
            );
            (
                Some(BenchPmuGuard {
                    cycles: Some(c),
                    instructions: None,
                    reason: Some(reason.clone()),
                }),
                Some(reason),
            )
        }
        (Err(err), Ok(i)) => {
            let reason = format!(
                "cycles counter unavailable: {}",
                hardware_cycles_error_detail(&err)
            );
            (
                Some(BenchPmuGuard {
                    cycles: None,
                    instructions: Some(i),
                    reason: Some(reason.clone()),
                }),
                Some(reason),
            )
        }
        (Err(err), Err(_)) => (
            None,
            Some(format!(
                "hardware PMU counters unavailable: {}",
                hardware_cycles_error_detail(&err)
            )),
        ),
    }
}

/// Cumulative CPU time (user + system, in nanoseconds) consumed by all waited
/// child processes of the current process.
#[must_use]
pub fn children_cpu_time_ns() -> Option<u64> {
    let usage =
        nix::sys::resource::getrusage(nix::sys::resource::UsageWho::RUSAGE_CHILDREN).ok()?;
    let tv_ns = |tv: nix::sys::time::TimeVal| -> u64 {
        let secs = u64::try_from(tv.tv_sec()).unwrap_or(0);
        let usecs = u64::try_from(tv.tv_usec()).unwrap_or(0);
        secs.saturating_mul(1_000_000_000)
            .saturating_add(usecs.saturating_mul(1_000))
    };
    Some(tv_ns(usage.user_time()).saturating_add(tv_ns(usage.system_time())))
}

#[derive(Debug, PartialEq, Eq)]
struct ProcStat {
    cpu_ticks: u64,
    threads: u32,
    start_ticks: u64,
    rss_pages: u64,
}

fn parse_proc_stat(text: &str) -> Option<ProcStat> {
    let rest = text.get(text.rfind(')')? + 1..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let field = |number: usize| fields.get(number.checked_sub(3)?)?.parse::<u64>().ok();
    Some(ProcStat {
        cpu_ticks: field(14)?.checked_add(field(15)?)?,
        threads: u32::try_from(field(20)?).ok()?,
        start_ticks: field(22)?,
        rss_pages: field(24)?,
    })
}

fn status_real_uid(status: &str) -> Option<u32> {
    let line = status.lines().find(|line| line.starts_with("Uid:"))?;
    line.split_whitespace().nth(1)?.parse().ok()
}

#[expect(
    clippy::cast_precision_loss,
    reason = "tick counts fit an f64 well enough for a percentage"
)]
fn read_attachable_proc(
    dir: &Path,
    pid: u32,
    user: u32,
    ticks: u64,
    page: u64,
    uptime: f64,
) -> Option<crate::backend::AttachableProcess> {
    if status_real_uid(&fs::read_to_string(dir.join("status")).ok()?)? != user {
        return None;
    }
    let stat = parse_proc_stat(&fs::read_to_string(dir.join("stat")).ok()?)?;
    let name = fs::read_to_string(dir.join("comm")).ok()?;
    let command = crate::backend::executable::command_line_from_nul_bytes(
        &fs::read(dir.join("cmdline")).ok()?,
    );
    if command.is_empty() {
        return None;
    }
    let alive = uptime - stat.start_ticks as f64 / ticks as f64;
    let cpu_percent = if alive > 0.0 {
        (stat.cpu_ticks as f64 / ticks as f64 / alive * 100.0 * 10.0).round() / 10.0
    } else {
        0.0
    };
    Some(crate::backend::AttachableProcess {
        pid,
        name: name.trim_end().to_owned(),
        command,
        threads: stat.threads,
        rss_bytes: stat.rss_pages.saturating_mul(page),
        cpu_percent,
    })
}

/// Lists this user's attachable processes other than `microscope` itself, busiest first.
pub fn list_attachable_processes() -> io::Result<Vec<crate::backend::AttachableProcess>> {
    let microscope_pid = std::process::id();
    let user = rustix::process::getuid().as_raw();
    let ticks = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .and_then(|ticks| u64::try_from(ticks).ok())
        .filter(|ticks| *ticks > 0)
        .unwrap_or(100);
    let page = nix::unistd::sysconf(nix::unistd::SysconfVar::PAGE_SIZE)
        .ok()
        .flatten()
        .and_then(|bytes| u64::try_from(bytes).ok())
        .unwrap_or(4096);
    let uptime = fs::read_to_string("/proc/uptime")?
        .split_whitespace()
        .next()
        .and_then(|seconds| seconds.parse::<f64>().ok())
        .unwrap_or(0.0);

    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")?.filter_map(Result::ok) {
        let Some(pid) = entry.file_name().to_str().and_then(|pid| pid.parse().ok()) else {
            continue;
        };
        if pid == microscope_pid {
            continue;
        }
        if let Some(process) = read_attachable_proc(&entry.path(), pid, user, ticks, page, uptime) {
            found.push(process);
        }
    }
    found.sort_by(|a, b| {
        b.cpu_percent
            .total_cmp(&a.cpu_percent)
            .then(a.pid.cmp(&b.pid))
    });
    Ok(found)
}

/// Returns `root_pid` and all currently alive descendant PIDs in topological/sorted order.
#[must_use]
pub fn descendant_pids(root_pid: u32) -> Vec<u32> {
    let mut visited = BTreeSet::new();
    let mut stack = vec![root_pid];
    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) {
            continue;
        }
        let Ok(entries) = fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for entry in entries.flatten() {
            if let Ok(text) = fs::read_to_string(entry.path().join("children")) {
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

/// Returns all local TCP listening ports owned by `pids`.
#[must_use]
pub fn listening_tcp_ports(pids: &[u32]) -> BTreeSet<u16> {
    let mut socket_inodes = BTreeSet::new();
    for &pid in pids {
        let Ok(entries) = fs::read_dir(format!("/proc/{pid}/fd")) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(target) = fs::read_link(entry.path()) else {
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
            if let Ok(text) = fs::read_to_string(format!("/proc/{first_pid}/net/{table}")) {
                crate::backend::executable::parse_proc_net_tcp_listen(
                    &text,
                    &socket_inodes,
                    &mut ports,
                );
            }
        }
    }
    ports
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
mod proc_stat_tests {
    use super::*;

    #[test]
    fn stat_fields_are_read_after_a_name_with_spaces_and_parentheses() {
        let text = "4182 (a) (b c)) S 1 4182 4182 0 -1 4194560 300 0 0 0 \
                    150 25 0 0 20 0 7 0 98765 123456789 2048 18446744073709551615";
        assert_eq!(
            parse_proc_stat(text),
            Some(ProcStat {
                cpu_ticks: 175,
                threads: 7,
                start_ticks: 98765,
                rss_pages: 2048,
            })
        );
        assert_eq!(parse_proc_stat("4182 (no close paren S 1"), None);
        assert_eq!(parse_proc_stat("4182 (short) S 1 2"), None);
        assert_eq!(
            status_real_uid("Name:\tx\nUid:\t1000\t0\t0\t0\n"),
            Some(1000)
        );
        assert_eq!(status_real_uid("Name:\tx\n"), None);
    }

    #[test]
    fn listeners_are_the_processs_loopback_sockets_that_listen() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:A1B2 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 41 1 0 100 0 0 10 0
   1: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00:00000000  1000        0 42 1 0 100 0 0 10 0
   2: 0100007F:1F91 0100007F:D431 01 00000000:00000000 00:00000000 00:00000000  1000        0 43 1 0 100 0 0 10 0
   3: 0100007F:1F92 00000000:0000 0A 00000000:00000000 00:00000000 00:00000000  1000        0 44 1 0 100 0 0 10 0
";
        assert_eq!(
            proc_net_tcp_listeners(table, &BTreeSet::from([41, 42, 43])),
            vec!["127.0.0.1:41394".parse::<SocketAddr>().expect("an address")],
            "a socket of another process, one on every address, and a connection are not listeners"
        );
    }

    #[test]
    fn port_occupied_by_other_detects_v4_and_v6_listeners_excluding_self() {
        // 0x240D == 9229
        let v4 = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:240D 00000000:0000 0A 00000000:00000000 00:00000000 00:00000000  1000        0 100 1 0 100 0 0 10 0
   1: 00000000:240E 00000000:0000 0A 00000000:00000000 00:00000000 00:00000000  1000        0 101 1 0 100 0 0 10 0
   2: 0100007F:240F 0100007F:D431 01 00000000:00000000 00:00000000 00:00000000  1000        0 102 1 0 100 0 0 10 0
";
        assert!(port_occupied_by_other_v4(v4, &BTreeSet::new(), 9229));
        assert!(!port_occupied_by_other_v4(v4, &BTreeSet::from([100]), 9229));
        assert!(port_occupied_by_other_v4(v4, &BTreeSet::new(), 9230));
        assert!(!port_occupied_by_other_v4(v4, &BTreeSet::new(), 9231));
        assert!(!port_occupied_by_other_v4(v4, &BTreeSet::new(), 9232));

        let v6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:240D 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00:00000000  1000        0 200 1 0 100 0 0 10 0
   1: 00000000000000000000000000000000:240E 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00:00000000  1000        0 201 1 0 100 0 0 10 0
   2: 0000000000000000FFFF00000100007F:240F 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00:00000000  1000        0 202 1 0 100 0 0 10 0
";
        assert!(port_occupied_by_other_v6(v6, &BTreeSet::new(), 9229));
        assert!(!port_occupied_by_other_v6(v6, &BTreeSet::from([200]), 9229));
        assert!(port_occupied_by_other_v6(v6, &BTreeSet::new(), 9230));
        assert!(port_occupied_by_other_v6(v6, &BTreeSet::new(), 9231));
        assert!(!port_occupied_by_other_v6(v6, &BTreeSet::new(), 9232));
    }
}
