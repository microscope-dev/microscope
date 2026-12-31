//! macOS-specific host queries (`libproc`, `dyld`, Mach `clock_gettime_nsec_np`,
//! sysroot confinement) matching the symmetric `backend` host contract.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io;
use std::net::SocketAddr;
use std::os::fd::{BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::model::Tid;
use crate::target::perf_types::{Mapped, ProcessIdentity};
use crate::{LoadBias, ProcessId, ThreadId, VirtualAddress};

use super::{debug_modules, dyld, process_path, process_start_time, sys, task, threads, tid_map};

#[derive(Debug)]
struct ProcessTableInner {
    tasks: RwLock<BTreeMap<u32, Arc<task::MacosTask>>>,
    tid_map: Arc<tid_map::DarwinTidMap>,
}

/// Session-scoped table of live [`task::MacosTask`] handles and
/// [`tid_map::DarwinTidMap`] identities on macOS.
///
/// Replaces process-global mutable task/TID statics so concurrent profiler and
/// syscall-tracing sessions remain isolated and Mach send rights drop
/// deterministically when a session finishes.
#[derive(Clone, Debug, Default)]
pub struct ProcessAccessTable {
    inner: Option<Arc<ProcessTableInner>>,
}

impl ProcessAccessTable {
    #[must_use]
    pub fn new_session() -> Self {
        Self {
            inner: Some(Arc::new(ProcessTableInner {
                tasks: RwLock::new(BTreeMap::new()),
                tid_map: Arc::new(tid_map::DarwinTidMap::new()),
            })),
        }
    }

    #[must_use]
    pub fn handle(&self, pid: u32) -> ProcessHandle {
        let cached = OnceLock::new();
        if let Some(live) = self.lookup_task(pid) {
            let _ = cached.set(live);
        }
        ProcessHandle {
            pid,
            table: self.clone(),
            cached: Arc::new(cached),
        }
    }

    pub(crate) fn register_task(&self, task: &Arc<task::MacosTask>) {
        if let Some(inner) = &self.inner
            && let Ok(mut guard) = inner.tasks.write()
        {
            guard.insert(task.pid(), Arc::clone(task));
        }
    }

    #[must_use]
    pub(crate) fn lookup_task(&self, pid: u32) -> Option<Arc<task::MacosTask>> {
        self.inner
            .as_ref()?
            .tasks
            .read()
            .ok()
            .and_then(|guard| guard.get(&pid).cloned())
    }

    #[must_use]
    pub(crate) fn tid_map(&self) -> Arc<tid_map::DarwinTidMap> {
        self.inner.as_ref().map_or_else(
            || Arc::new(tid_map::DarwinTidMap::new()),
            |i| Arc::clone(&i.tid_map),
        )
    }
}

/// Concrete macOS live-process handle owning a session-scoped or lazily
/// attached [`task::MacosTask`].
#[derive(Clone, Debug)]
pub struct ProcessHandle {
    pid: u32,
    table: ProcessAccessTable,
    cached: Arc<OnceLock<Arc<task::MacosTask>>>,
}

impl ProcessHandle {
    #[must_use]
    pub fn from_pid(pid: u32) -> Self {
        Self {
            pid,
            table: ProcessAccessTable::default(),
            cached: Arc::new(OnceLock::new()),
        }
    }

    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    fn resolve_task(&self) -> io::Result<Arc<task::MacosTask>> {
        if let Some(live) = self.table.lookup_task(self.pid) {
            return Ok(live);
        }
        if let Some(cached) = self.cached.get() {
            return Ok(Arc::clone(cached));
        }
        if self.pid == std::process::id() {
            let own = Arc::new(task::MacosTask::from_handoff(
                self.pid,
                sys::self_task_send_right().map_err(|e| io::Error::other(e.to_string()))?,
                None,
                None,
            ));
            let _ = self.cached.set(Arc::clone(&own));
            return Ok(own);
        }
        if sys::process_exited(self.pid) {
            return Err(io::Error::from_raw_os_error(sys::ESRCH));
        }
        let attached = Arc::new(
            task::MacosTask::attach_pid(self.pid).map_err(|e| io::Error::other(e.to_string()))?,
        );
        self.table.register_task(&attached);
        let _ = self.cached.set(Arc::clone(&attached));
        Ok(attached)
    }

    pub fn read_memory(&self, address: u64, buffer: &mut [u8]) -> io::Result<usize> {
        self.resolve_task()?.read_memory(address, buffer)
    }

    #[must_use]
    pub fn read_memory_each(&self, reads: &mut [(VirtualAddress, &mut [u8])]) -> Vec<bool> {
        let Ok(task) = self.resolve_task() else {
            return vec![false; reads.len()];
        };
        reads
            .iter_mut()
            .map(|(addr, buf)| task.read_memory_exact(addr.get(), buf).is_ok())
            .collect()
    }

    pub fn write_memory(&self, address: u64, bytes: &[u8]) -> io::Result<()> {
        self.resolve_task()?.write_memory(address, bytes)
    }

    #[must_use]
    pub fn threads(&self) -> Vec<ThreadId> {
        let mut tids = super::live_process_threads(self.pid);
        if tids.is_empty()
            && let Some(task) = self.table.lookup_task(self.pid)
            && let Ok(listed) = threads::list_threads(&task)
        {
            tids = listed
                .into_iter()
                .map(|t| ThreadId::new(t.thread_id))
                .collect();
        }
        tids.sort_unstable();
        tids
    }

    pub fn running_thread_pointers(&self) -> std::result::Result<Vec<(u64, u64)>, String> {
        let task = self
            .resolve_task()
            .map_err(|_| task::classify_pid_refusal(self.pid))?;
        let listed = threads::list_threads(&task).map_err(|e| e.to_string())?;
        Ok(listed
            .into_iter()
            .map(|t| (t.thread_id, t.tsd_base))
            .collect())
    }

    #[must_use]
    pub fn capture_thread_id(&self, thread: ThreadId) -> Option<u32> {
        if let Some(inner) = &self.table.inner
            && let Some(tid) = inner.tid_map.get(thread.get())
        {
            return Some(tid.get());
        }
        u32::try_from(thread.get()).ok().filter(|&id| id > 0)
    }

    pub fn mapped_thread_id(&self, host: ThreadId) -> std::result::Result<u32, String> {
        self.capture_thread_id(host).ok_or_else(|| {
            format!("debugger thread {host} is outside Darwin's 32-bit capture TID range")
        })
    }

    pub fn mappings(&self) -> io::Result<Vec<Mapped>> {
        let Ok(task) = self.resolve_task() else {
            return Ok(Vec::new());
        };
        let snap =
            dyld::read_dyld_snapshot(&task, false).map_err(|e| io::Error::other(e.to_string()))?;
        let mut out = Vec::with_capacity(snap.images.len());
        let mut dyld_ranges = Vec::with_capacity(snap.images.len());
        for img in snap.images {
            let inode = fs::metadata(&img.path).map_or(0, |m| m.ino());
            let len = super::sampler::macho_image_span(&img.path).unwrap_or(0x1000);
            let end = img.load_address.saturating_add(len);
            dyld_ranges.push((img.load_address, end));
            out.push(Mapped {
                start: img.load_address,
                end,
                file_offset: 0,
                inode,
                executable: true,
                writable: false,
                path: img.path.as_os_str().as_bytes().to_vec(),
            });
        }
        if let Ok(regions) = task.vm_regions() {
            for r in regions {
                if r.size == 0 || (r.protection & super::types::VM_PROT_EXECUTE) == 0 {
                    continue;
                }
                let r_end = r.address.saturating_add(r.size);
                if dyld_ranges.iter().any(|&(s, e)| r.address < e && s < r_end) {
                    continue;
                }
                out.push(Mapped {
                    start: r.address,
                    end: r_end,
                    file_offset: 0,
                    inode: 0,
                    executable: true,
                    writable: (r.protection & super::types::VM_PROT_WRITE) != 0,
                    path: b"//anon".to_vec(),
                });
            }
        }
        Ok(out)
    }

    pub fn mapping_at(&self, address: u64) -> io::Result<Option<Mapped>> {
        let all = self.mappings()?;
        Ok(all
            .into_iter()
            .find(|m| m.start <= address && address < m.end))
    }

    pub fn mappings_at(&self, addresses: &[u64]) -> io::Result<Vec<Mapped>> {
        let all = self.mappings()?;
        Ok(all
            .into_iter()
            .filter(|m| addresses.iter().any(|&a| m.start <= a && a < m.end))
            .collect())
    }

    #[must_use]
    pub fn attached_threads(&self) -> (Option<String>, Vec<(Tid, Option<String>)>) {
        let proc_name = sys::proc_bsd_summary(self.pid)
            .map(|s| s.name)
            .filter(|n| !n.is_empty())
            .or_else(|| {
                process_path(self.pid)
                    .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
                    .filter(|n| !n.is_empty())
            });

        let ports = self.resolve_task().ok().and_then(|t| {
            t.with_port(sys::task_threads)
                .ok()
                .and_then(std::result::Result::ok)
        });

        let tid_map = self.table.tid_map();
        let mut threads = Vec::new();
        if let Some(ports) = ports {
            for (idx, port) in ports.iter().enumerate() {
                let Ok((darwin_tid, _)) = sys::thread_identifier_info(port) else {
                    continue;
                };
                let tid = tid_map.map(self.pid, darwin_tid, idx == 0);
                let name = sys::thread_extended_name(port).filter(|n| !n.is_empty());
                threads.push((tid, name));
            }
        }
        (proc_name, threads)
    }

    #[must_use]
    pub fn mapped_executable_paths(&self) -> Vec<PathBuf> {
        let mut seen = BTreeSet::new();
        if let Some(main) = process_path(self.pid).and_then(|p| fs::canonicalize(p).ok()) {
            seen.insert(main);
        }
        if let Ok(live_task) = self.resolve_task()
            && let Ok(snap) = dyld::read_dyld_snapshot(&live_task, false)
        {
            for img in snap.images {
                if img.path.is_file()
                    && let Ok(canon) = fs::canonicalize(&img.path)
                {
                    seen.insert(canon);
                }
            }
        }
        seen.into_iter().collect()
    }

    #[must_use]
    pub fn program_bias(&self) -> Option<LoadBias> {
        let task = self.resolve_task().ok()?;
        let path = process_path(self.pid)?;
        let base = debug_modules::static_text_vmaddr(&path)?;
        debug_modules::main_executable_load_bias(&task, &path, base).ok()
    }
}

#[must_use]
pub fn load_system_cached_module(
    path: &Path,
    id: crate::ModuleImageId,
) -> Option<crate::debug_info::DebugInfo> {
    let cache = debug_modules::system_shared_cache()?;
    let path_str = path.to_str()?;
    cache.load_image(path_str, id).ok()
}

pub fn process_exe_link(process: i32) -> io::Result<(PathBuf, PathBuf)> {
    let pid = u32::try_from(process)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
    let path = process_path(pid).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "could not resolve executable path for process",
        )
    })?;
    Ok((path.clone(), path))
}

#[must_use]
pub fn mapped_executable_paths(pid: u32) -> Vec<PathBuf> {
    ProcessHandle::from_pid(pid).mapped_executable_paths()
}

pub const fn pid_namespace_id(_pid: u32) -> std::result::Result<(u64, u64), String> {
    Ok((0, 0))
}

#[must_use]
pub const fn own_vdso() -> Option<(Vec<u8>, u64)> {
    None
}

#[must_use]
pub fn monotonic_ns() -> u64 {
    sys::monotonic_ns()
}

#[must_use]
pub fn hardware_cycles_error_detail(error: &io::Error) -> String {
    error.to_string()
}

#[must_use]
pub fn process_began_by(pid: u32, time: i64) -> bool {
    let Ok(raw_pid) = i32::try_from(pid) else {
        return false;
    };
    let Some(began_us) = process_start_time(raw_pid) else {
        return false;
    };
    let Ok(now_epoch) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return false;
    };
    let now_epoch_ns = i128::try_from(now_epoch.as_nanos()).unwrap_or(i128::MAX);
    let began_epoch_ns = i128::from(began_us).saturating_mul(1_000);
    let age_ns = now_epoch_ns.saturating_sub(began_epoch_ns);
    let now_mono_ns = i128::from(sys::monotonic_ns());
    let began_mono_ns = now_mono_ns.saturating_sub(age_ns);
    began_mono_ns <= i128::from(time)
}

#[must_use]
pub fn process_executable_path(pid: u32) -> PathBuf {
    process_path(pid).unwrap_or_else(|| PathBuf::from(format!("pid-{pid}")))
}

#[must_use]
pub fn current_thread_id() -> u32 {
    sys::current_thread_id()
}

#[must_use]
pub fn jit_identify(pid: u32) -> Option<ProcessIdentity> {
    let raw_pid = i32::try_from(pid).ok()?;
    let start_us = sys::process_start_time(raw_pid)?;
    let began = std::time::UNIX_EPOCH.checked_add(Duration::from_micros(start_us))?;
    Some(ProcessIdentity {
        own_pid: pid,
        began,
        same_mnt_ns: true,
    })
}

pub fn open_sysroot(path: &Path) -> io::Result<OwnedFd> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(sys::O_DIRECTORY | sys::O_CLOEXEC)
        .open(path)
        .map(Into::into)
}

/// Safely resolves `recorded` confined within `sysroot_path` on Darwin.
///
/// Interprets symlinks (including absolute symlinks like `/lib/foo.dylib`)
/// relative to `sysroot_path` and clamps `..` at the sysroot boundary so no
/// component can escape to the host filesystem.
pub fn open_in_sysroot(
    _sysroot_dir: &OwnedFd,
    sysroot_path: &Path,
    recorded: &Path,
) -> io::Result<(fs::File, PathBuf, PathBuf)> {
    let root = fs::canonicalize(sysroot_path)?;
    let mut current = root.clone();
    let mut queue: VecDeque<PathBuf> = VecDeque::from([recorded.to_path_buf()]);
    let mut symlink_hops = 0_usize;

    while let Some(segment_path) = queue.pop_front() {
        let mut comps = segment_path.components();
        while let Some(comp) = comps.next() {
            match comp {
                Component::RootDir | Component::Prefix(_) => {
                    current.clone_from(&root);
                }
                Component::CurDir => {}
                Component::ParentDir => {
                    if current != root && current.starts_with(&root) {
                        let _ = current.pop();
                        if !current.starts_with(&root) {
                            current.clone_from(&root);
                        }
                    }
                }
                Component::Normal(name) => {
                    let next = current.join(name);
                    let meta = fs::symlink_metadata(&next)?;
                    if meta.file_type().is_symlink() {
                        symlink_hops += 1;
                        if symlink_hops > 40 {
                            return Err(io::Error::from_raw_os_error(62)); // ELOOP
                        }
                        let target = fs::read_link(&next)?;
                        let rest: PathBuf = comps.collect();
                        if !rest.as_os_str().is_empty() {
                            queue.push_front(rest);
                        }
                        queue.push_front(target);
                        break;
                    }
                    current = next;
                }
            }
        }
    }

    if !current.starts_with(&root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "path escapes sysroot",
        ));
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(sys::O_NOFOLLOW | sys::O_NONBLOCK | sys::O_CLOEXEC)
        .open(&current)?;
    Ok((file, current.clone(), current))
}

pub fn open_regular_path(path: &Path) -> io::Result<(fs::File, PathBuf, PathBuf)> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(sys::O_NONBLOCK | sys::O_CLOEXEC)
        .open(path)?;
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    Ok((file, canonical.clone(), canonical))
}

pub fn process_environ(pid: ProcessId) -> io::Result<Vec<u8>> {
    let raw = u32::try_from(pid.get())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
    sys::process_args_and_env(raw).map(|(_, env)| env)
}

pub fn process_cmdline(pid: ProcessId) -> io::Result<Vec<u8>> {
    let raw = u32::try_from(pid.get())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"))?;
    sys::process_args_and_env(raw).map(|(cmd, _)| cmd)
}

pub fn loopback_listeners(pid: ProcessId) -> std::result::Result<Vec<SocketAddr>, Arc<str>> {
    let raw = u32::try_from(pid.get())
        .map_err(|_| Arc::<str>::from("cannot read the process's sockets: invalid pid"))?;
    Ok(sys::list_listening_loopback_sockets(raw))
}

pub const fn set_tcp_quickack(_fd: BorrowedFd<'_>) -> io::Result<()> {
    Ok(())
}

#[must_use]
pub fn host_cpu_model() -> String {
    sys::cpu_brand_string().unwrap_or_default()
}

pub struct BenchAffinityGuard;

pub fn apply_bench_cpu_affinity(
    requested: Option<&crate::target::perf_types::CpuList>,
) -> std::result::Result<(Option<String>, BenchAffinityGuard), String> {
    if let Some(cpus) = requested {
        return Err(format!(
            "CPU pinning (--cpu {cpus}) is not supported on macOS; omit --cpu"
        ));
    }
    Ok((None, BenchAffinityGuard))
}

pub struct BenchPmuGuard;

impl BenchPmuGuard {
    #[must_use]
    pub fn read(&self) -> (Option<u64>, Option<u64>, Option<String>) {
        (
            None,
            None,
            Some(
                "hardware PMU counters for unprofiled children are unavailable on macOS".to_owned(),
            ),
        )
    }
}

#[must_use]
pub fn open_bench_pmu(_pid: u32) -> (Option<BenchPmuGuard>, Option<String>) {
    (
        None,
        Some("hardware PMU counters for unprofiled children are unavailable on macOS".to_owned()),
    )
}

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

/// Lists this user's attachable processes other than `microscope` itself, busiest first.
#[expect(
    clippy::cast_precision_loss,
    reason = "f64 lifetime CPU percentage display precision"
)]
pub fn list_attachable_processes() -> io::Result<Vec<crate::backend::AttachableProcess>> {
    let microscope_pid = std::process::id();
    let now_us = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_micros()),
    )
    .unwrap_or(0);
    let mut found = Vec::new();
    for proc in super::list_user_processes() {
        if proc.pid == microscope_pid {
            continue;
        }
        let raw_cmdline = process_cmdline(ProcessId::new(u64::from(proc.pid)));
        let argv0_name = raw_cmdline.as_deref().ok().and_then(|bytes| {
            let first = bytes.split(|&b| b == 0).next()?;
            let text = std::str::from_utf8(first).ok()?;
            Path::new(text)
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty())
                .map(str::to_owned)
        });
        let command = raw_cmdline
            .as_deref()
            .ok()
            .map(crate::backend::executable::command_line_from_nul_bytes)
            .unwrap_or_default();
        let command = if command.is_empty() {
            proc.path
                .as_ref()
                .map_or_else(|| proc.name.clone(), |p| p.display().to_string())
        } else {
            command
        };
        if command.is_empty() {
            continue;
        }
        let stats = sys::process_task_stats(proc.pid);
        let threads = stats.map_or_else(
            || {
                u32::try_from(super::live_process_threads(proc.pid).len())
                    .unwrap_or(1)
                    .max(1)
            },
            |s| s.threads,
        );
        let rss_bytes = stats.map_or(0, |s| s.rss_bytes);
        let alive_ns = now_us
            .saturating_sub(proc.start_time_us)
            .saturating_mul(1_000);
        let cpu_percent = match stats {
            Some(s) if alive_ns > 0 => {
                (s.total_cpu_ns as f64 / alive_ns as f64 * 100.0 * 10.0).round() / 10.0
            }
            _ => 0.0,
        };
        found.push(crate::backend::AttachableProcess {
            pid: proc.pid,
            name: argv0_name.unwrap_or(proc.name),
            command,
            threads,
            rss_bytes,
            cpu_percent,
        });
    }
    found.sort_by(|a, b| {
        b.cpu_percent
            .total_cmp(&a.cpu_percent)
            .then(a.pid.cmp(&b.pid))
    });
    Ok(found)
}

/// Returns `root_pid` and all currently alive descendant PIDs in sorted order.
#[must_use]
pub fn descendant_pids(root_pid: u32) -> Vec<u32> {
    let mut by_parent: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for proc in super::list_user_processes() {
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

/// Returns all local TCP listening ports owned by `pids`.
#[must_use]
pub fn listening_tcp_ports(pids: &[u32]) -> BTreeSet<u16> {
    let mut ports = BTreeSet::new();
    for &pid in pids {
        ports.extend(sys::list_listening_tcp_ports(pid));
    }
    ports
}

#[cfg(test)]
pub fn bind_unlistening_tcp_socket() -> io::Result<(OwnedFd, SocketAddr)> {
    // On Darwin XNU, connecting to a bound-but-unlistening TCP socket drops
    // SYN silently instead of sending RST. Accepting a local connection and
    // closing the listener + peer leaves the accepted fd in `CLOSE_WAIT`,
    // holding the port against re-binding (`EADDRINUSE`) while immediately
    // refusing new connections (`ECONNREFUSED`).
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let peer = std::net::TcpStream::connect(address)?;
    let (accepted, _) = listener.accept()?;
    drop(listener);
    drop(peer);
    Ok((OwnedFd::from(accepted), address))
}
