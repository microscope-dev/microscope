//! Native macOS arm64 sampling profiler backend powered by [`SamplerSession`]
//! (`task_suspend2`/`task_resume2`), shared [`MacosTask`] preload handoffs,
//! `dyld_all_image_infos`, and `proc_pid_rusage(RUSAGE_INFO_V4)`.

#![allow(clippy::missing_const_for_fn, clippy::unused_self)]

use std::collections::BTreeSet;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

pub use crate::target::perf_decode as decode;
pub use crate::target::perf_types::{
    Blocks, Counts, CpuList, MapError, Mapped, PmuCounts, PreciseLevel, ProcessIdentity,
    SamplingPrecision, TopDown, is_anonymous, is_vdso,
};

use super::debug_modules;
use super::dyld::read_dyld_snapshot;
use super::posix;
use super::sampler::{CLOCK_EVENT_ID, SamplerConfig, SamplerSession, SamplerShared};
use super::sys::{self as mac_sys, ReceiveRight, RusageCounters};
use super::task::{MacosTask, PreloadSpawn, lookup_live_task, register_live_task};
use super::tid_map::{DarwinTidMap, register_tid_map};

pub mod sys {
    use std::os::fd::BorrowedFd;
    use std::time::Duration;

    pub const TYPE_HARDWARE: u32 = 0;
    pub const TYPE_SOFTWARE: u32 = 1;
    pub const COUNT_HW_CPU_CYCLES: u64 = 0;
    pub const COUNT_HW_INSTRUCTIONS: u64 = 1;
    pub const COUNT_HW_CACHE_REFERENCES: u64 = 2;
    pub const COUNT_HW_CACHE_MISSES: u64 = 3;
    pub const COUNT_HW_BRANCH_INSTRUCTIONS: u64 = 4;
    pub const COUNT_HW_BRANCH_MISSES: u64 = 5;
    pub const COUNT_SW_CPU_CLOCK: u64 = 0;
    pub const COUNT_SW_TASK_CLOCK: u64 = 1;
    pub const COUNT_SW_PAGE_FAULTS: u64 = 2;
    pub const COUNT_SW_CONTEXT_SWITCHES: u64 = 3;
    pub const COUNT_SW_CPU_MIGRATIONS: u64 = 4;
    pub const COUNT_SW_PAGE_FAULTS_MIN: u64 = 5;
    pub const COUNT_SW_PAGE_FAULTS_MAJ: u64 = 6;

    #[must_use]
    pub fn page_size() -> usize {
        super::super::sys::page_size()
    }

    #[must_use]
    pub fn process_cpu() -> Duration {
        super::super::sys::process_cpu()
    }

    #[must_use]
    pub fn thread_cpu() -> Duration {
        super::super::sys::thread_cpu()
    }

    #[must_use]
    pub fn readable(fd: BorrowedFd<'_>, timeout: Duration) -> bool {
        super::super::posix::poll_single(fd, true, false, timeout).unwrap_or(false)
    }
}

pub mod jit {
    use std::io::{Read as _, Seek as _};
    use std::os::unix::fs::OpenOptionsExt as _;
    use std::path::Path;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    pub use crate::target::perf_types::{MapError, ProcessIdentity, is_anonymous_code};

    const BEGAN_SLACK: Duration = Duration::from_millis(100);

    #[must_use]
    pub fn identify(pid: u32) -> Option<ProcessIdentity> {
        let raw_pid = i32::try_from(pid).ok()?;
        let start_us = super::super::sys::process_start_time(raw_pid)?;
        let began = UNIX_EPOCH.checked_add(Duration::from_micros(start_us))?;
        Some(ProcessIdentity {
            own_pid: pid,
            began,
            same_mnt_ns: true,
        })
    }

    fn same_process_start(a: SystemTime, b: SystemTime) -> bool {
        a.duration_since(b)
            .or_else(|_| b.duration_since(a))
            .is_ok_and(|delta| delta <= BEGAN_SLACK)
    }

    fn open_regular_file(path: &Path) -> Result<std::fs::File, MapError> {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(super::super::sys::O_NONBLOCK | super::super::sys::O_NOFOLLOW)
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

    pub fn read_map_with_identity(
        pid: u32,
        cached: Option<ProcessIdentity>,
        recorded_since: Option<SystemTime>,
        from: u64,
        limit: u64,
    ) -> Result<(String, Vec<u8>), MapError> {
        let live = identify(pid)
            .filter(|live| cached.is_none_or(|prev| same_process_start(live.began, prev.began)));
        let (own, started) = if let Some(id) = live {
            (id.own_pid, id.began)
        } else if let Some(id) = cached {
            (id.own_pid, id.began)
        } else if let Some(since) = recorded_since {
            (pid, since)
        } else {
            return Err(MapError::Absent);
        };
        let named = format!("/tmp/perf-{own}.map");
        let mut file = open_regular_file(Path::new(&named))?;
        check_fresh(&file, started)?;
        let mut bytes = Vec::new();
        file.seek(std::io::SeekFrom::Start(from))
            .and_then(|_| file.take(limit).read_to_end(&mut bytes))
            .map_err(MapError::Unreadable)?;
        Ok((named, bytes))
    }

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
        let started = live.or(cached).map(|id| id.began).or(recorded_since);
        let mut file = open_regular_file(Path::new(path))?;
        if let Some(started) = started {
            check_fresh(&file, started)?;
        }
        let mut bytes = Vec::new();
        file.seek(std::io::SeekFrom::Start(from))
            .and_then(|_| file.take(limit).read_to_end(&mut bytes))
            .map_err(MapError::Unreadable)?;
        Ok(bytes)
    }

    #[must_use]
    pub fn fallback_jitdump_paths(pid: u32, cached: Option<ProcessIdentity>) -> Vec<String> {
        let own = identify(pid).or(cached).map_or(pid, |id| id.own_pid);
        let exact = format!("jit-{own}.dump");
        let suffix = format!("-{own}.dump");
        let mut paths = Vec::new();
        let Ok(entries) = std::fs::read_dir("/tmp") else {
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Clock {
        period: Duration,
    },
    Event {
        kind: u32,
        config: u64,
        period: u64,
        freq: bool,
    },
    Breakpoint {
        address: u64,
        period: u64,
    },
    Mappings,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventOptions {
    pub source: Source,
    pub extra_sources: Vec<Source>,
    pub stack_bytes: u32,
    pub kernel: bool,
    pub ring_pages: usize,
    pub switches: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchOptions {
    pub no_address_randomization: bool,
    pub filter: Option<Vec<super::syscalls::seccomp::Instruction>>,
    pub cpus: Option<CpuList>,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("the process cannot be read: {0}")]
    NoProcess(io::Error),
    #[error("{0}")]
    Unsupported(&'static str),
    #[error("{0}")]
    Denied(String),
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("starting the program failed: {0}")]
    Spawn(#[from] io::Error),
    #[error(transparent)]
    Events(OpenError),
    #[error("{0}")]
    Held(String),
}

/// Opportunistic retired instruction & cycle counts from Darwin's unprivileged
/// `proc_pid_rusage(RUSAGE_INFO_V4)`.
#[derive(Debug, Default)]
pub struct PmuCounters {
    pid: u32,
    baseline: Option<RusageCounters>,
    frozen: std::sync::Mutex<Option<RusageCounters>>,
}

impl PmuCounters {
    #[must_use]
    pub fn open_opportunistic(
        pid: u32,
        _enable_on_exec: bool,
        _exclude_kernel: bool,
        _topdown: bool,
    ) -> Self {
        Self {
            pid,
            baseline: mac_sys::proc_rusage(pid),
            frozen: std::sync::Mutex::new(None),
        }
    }

    #[must_use]
    pub fn open_for_process(pid: u32, _exclude_kernel: bool, _topdown: bool) -> Self {
        Self {
            pid,
            baseline: mac_sys::proc_rusage(pid),
            frozen: std::sync::Mutex::new(None),
        }
    }

    pub fn disable(&self) {
        if self.pid != 0
            && let Ok(mut guard) = self.frozen.lock()
            && guard.is_none()
        {
            *guard = mac_sys::proc_rusage(self.pid);
        }
    }

    #[must_use]
    pub fn read(&self) -> PmuCounts {
        if self.pid == 0 {
            return PmuCounts::default();
        }
        let frozen = self.frozen.lock().ok().and_then(|g| *g);
        let Some(end) = frozen.or_else(|| mac_sys::proc_rusage(self.pid)) else {
            return PmuCounts::default();
        };
        let base = self.baseline.unwrap_or_default();
        let instructions = end.instructions.saturating_sub(base.instructions);
        let cycles = end.cycles.saturating_sub(base.cycles);
        PmuCounts {
            cycles: (cycles > 0).then_some(cycles),
            instructions: (instructions > 0).then_some(instructions),
            ..PmuCounts::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Snapshot,
    Behind,
    Ended,
    Budget,
}

impl Hold {
    const fn bit(self) -> u32 {
        match self {
            Self::Snapshot => 1 << 0,
            Self::Behind => 1 << 1,
            Self::Ended => 1 << 2,
            Self::Budget => 1 << 3,
        }
    }
}

#[derive(Debug)]
pub struct Events {
    event_ids: Vec<(u64, u32)>,
    raw_ids: Vec<u64>,
    precisions: Vec<SamplingPrecision>,
    ring_pages: usize,
    shared: Arc<SamplerShared>,
    session: Option<SamplerSession>,
    tasks: Vec<Arc<MacosTask>>,
}

fn sampler_config(options: &EventOptions, follow_children: bool) -> SamplerConfig {
    let period = match options.source {
        Source::Clock { period } => period,
        Source::Event { period, freq, .. } => {
            if freq && period > 0 {
                Duration::from_nanos(1_000_000_000 / period.max(1))
            } else {
                Duration::from_millis(1)
            }
        }
        Source::Breakpoint { .. } | Source::Mappings => Duration::from_millis(10),
    };
    SamplerConfig {
        period,
        stack_bytes: usize::try_from(options.stack_bytes)
            .unwrap_or(16 * 1024)
            .clamp(512, 65_120),
        switches: options.switches,
        follow_children,
    }
}

impl Events {
    fn from_tasks(
        tasks: Vec<Arc<MacosTask>>,
        handoff_port: Option<Arc<ReceiveRight>>,
        options: &EventOptions,
        follow_children: bool,
        start_immediately: bool,
    ) -> Result<Self, OpenError> {
        if matches!(options.source, Source::Breakpoint { .. })
            && let Some(reason) =
                crate::target::capability::PlatformCapabilities::for_os(crate::TargetOs::Macos)
                    .function_entry_sampling
                    .unsupported_reason()
        {
            return Err(OpenError::Unsupported(reason));
        }
        let tid_map = Arc::new(DarwinTidMap::new());
        for task in &tasks {
            register_tid_map(task.pid(), &tid_map);
        }
        let shared = SamplerShared::new(tid_map).map_err(OpenError::NoProcess)?;
        shared.set_running(start_immediately);
        let config = sampler_config(options, follow_children);
        let session =
            SamplerSession::spawn(Arc::clone(&shared), tasks.clone(), handoff_port, config)
                .map_err(OpenError::NoProcess)?;
        Ok(Self {
            event_ids: vec![(CLOCK_EVENT_ID, 0)],
            raw_ids: Vec::new(),
            precisions: vec![SamplingPrecision::SoftwareClock],
            ring_pages: options.ring_pages.next_power_of_two().max(1),
            shared,
            session: Some(session),
            tasks,
        })
    }

    pub fn open(pid: u32, options: &EventOptions) -> Result<Self, OpenError> {
        let task =
            Arc::new(MacosTask::attach_pid(pid).map_err(|e| OpenError::Denied(e.to_string()))?);
        Self::from_tasks(vec![task], None, options, true, false)
    }

    pub fn attach(pid: u32, options: &EventOptions, _budget: usize) -> Result<Self, OpenError> {
        let task =
            Arc::new(MacosTask::attach_pid(pid).map_err(|e| OpenError::Denied(e.to_string()))?);
        Self::from_tasks(vec![task], None, options, true, true)
    }

    pub fn attach_many(
        pids: &[u32],
        inherit: bool,
        options: &EventOptions,
        _budget: usize,
    ) -> Result<Self, OpenError> {
        let mut tasks = Vec::with_capacity(pids.len());
        for &pid in pids {
            let task =
                Arc::new(MacosTask::attach_pid(pid).map_err(|e| OpenError::Denied(e.to_string()))?);
            tasks.push(task);
        }
        Self::from_tasks(tasks, None, options, inherit, true)
    }

    pub fn attach_on(
        pid: u32,
        options: &EventOptions,
        budget: usize,
        _cpus: &[u32],
    ) -> Result<Self, OpenError> {
        Self::attach(pid, options, budget)
    }

    #[must_use]
    pub(super) fn shared(&self) -> Arc<SamplerShared> {
        Arc::clone(&self.shared)
    }

    #[must_use]
    pub fn event_ids(&self) -> &[(u64, u32)] {
        &self.event_ids
    }

    #[must_use]
    pub fn raw_ids(&self) -> &[u64] {
        &self.raw_ids
    }

    #[must_use]
    pub fn precisions(&self) -> &[SamplingPrecision] {
        &self.precisions
    }

    #[must_use]
    pub const fn pages(&self) -> usize {
        self.ring_pages
    }

    #[cfg(test)]
    #[must_use]
    pub const fn ring_count(&self) -> usize {
        1
    }

    #[cfg(test)]
    #[must_use]
    pub fn suspend_durations_ns(&self) -> Vec<u64> {
        self.shared.suspend_durations_ns()
    }

    pub fn drain(&self, out: &mut Vec<u8>) -> usize {
        let mut blocks = Blocks::default();
        let n = self.shared.drain_blocks(&mut blocks);
        for block in blocks.filled {
            out.extend_from_slice(&block);
        }
        n
    }

    pub fn drain_blocks(&self, blocks: &mut Blocks) -> usize {
        self.shared.drain_blocks(blocks)
    }

    pub fn read_while<R>(&self, work: impl FnOnce() -> R) -> R {
        self.shared.set_running(true);
        let result = work();
        self.shared.stop();
        result
    }

    #[must_use]
    pub fn behind(&self, _until: Option<u64>) -> Vec<(u64, u64)> {
        Vec::new()
    }

    #[allow(clippy::needless_pass_by_ref_mut)]
    pub(crate) fn set_queue_bytes(&mut self, bytes: usize) {
        self.shared.set_max_queue_bytes(bytes);
    }

    #[must_use]
    pub fn reader_cpu(&self) -> Duration {
        self.shared.reader_cpu()
    }

    #[must_use]
    pub const fn untrusted(&self) -> u64 {
        0
    }

    pub fn wait(&self, timeout: Duration, exit: BorrowedFd<'_>) {
        self.shared.wait(timeout, exit);
    }

    #[must_use]
    pub fn counts(&self) -> Counts {
        self.shared.counts()
    }

    pub fn start(&self) {
        self.shared.set_running(true);
    }

    pub fn stop(&self) {
        self.shared.set_running(false);
    }

    pub fn hold(&self, who: Hold, held: bool) {
        self.shared.set_hold_bit(who.bit(), held);
    }

    #[cfg(test)]
    #[must_use]
    pub fn suspend_p99_ns(&self) -> u64 {
        self.shared.suspend_p99_ns()
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        if let Some(mut session) = self.session.take() {
            session.stop_and_join();
        }
        self.tasks.clear();
    }
}

#[derive(Debug)]
pub struct LaunchGate {
    task: Arc<MacosTask>,
    shared: Arc<SamplerShared>,
    executed: std::sync::mpsc::Sender<()>,
}

impl LaunchGate {
    pub fn open(self) -> io::Result<()> {
        self.shared.set_running(true);
        self.task
            .release_preload()
            .map_err(|e| io::Error::other(e.to_string()))?;
        let _ = self.executed.send(());
        Ok(())
    }
}

#[derive(Debug)]
pub struct Killer {
    pid: u32,
    exit_read: OwnedFd,
}

impl Killer {
    pub fn kill(&self) {
        if let Ok(raw) = i32::try_from(self.pid) {
            let _ = mac_sys::kill_process(raw, 9);
        }
    }
}

impl AsFd for Killer {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.exit_read.as_fd()
    }
}

#[derive(Debug)]
pub struct Launched {
    pub pid: u32,
    pub events: Events,
    pub exit: JoinHandle<io::Result<ExitStatus>>,
    pub killer: Killer,
    pub executed: std::sync::mpsc::Receiver<()>,
    pub gate: LaunchGate,
}

#[derive(Debug)]
pub struct ProcessWatch {
    exit_read: OwnedFd,
    stop: Arc<std::sync::atomic::AtomicBool>,
    watcher: Option<JoinHandle<()>>,
}

impl AsFd for ProcessWatch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.exit_read.as_fd()
    }
}

impl Drop for ProcessWatch {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.watcher.take() {
            let _ = handle.join();
        }
    }
}

fn watch_pids(pids: Vec<u32>) -> io::Result<ProcessWatch> {
    let (exit_read, exit_write) = posix::create_pipe()?;
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_bg = Arc::clone(&stop);
    let watcher = thread::Builder::new()
        .name("microscope-pid-watch".into())
        .spawn(move || {
            let kq = mac_sys::kqueue_create().ok();
            let mut remaining: BTreeSet<u32> = pids.into_iter().collect();
            if let Some(ref kq) = kq {
                for &pid in &remaining {
                    let _ = mac_sys::kqueue_watch_exit(kq, pid);
                }
            }
            while !stop_bg.load(std::sync::atomic::Ordering::Acquire) {
                if let Some(ref kq) = kq
                    && let Ok(Some((exited, _))) =
                        mac_sys::kqueue_poll_exit(kq, Duration::from_millis(20))
                {
                    remaining.remove(&exited);
                } else {
                    thread::sleep(Duration::from_millis(20));
                }
                remaining.retain(|&p| !mac_sys::process_exited(p));
                if remaining.is_empty() {
                    posix::signal_pipe(exit_write.as_fd());
                    break;
                }
            }
        })?;
    Ok(ProcessWatch {
        exit_read,
        stop,
        watcher: Some(watcher),
    })
}

#[derive(Debug)]
pub struct Attached {
    pub events: Events,
    pub process: ProcessWatch,
}

#[derive(Debug)]
pub struct AttachedMany {
    pub events: Events,
    pub wake: ProcessWatch,
}

pub fn launch(
    command: Command,
    options: &EventOptions,
    launch: &LaunchOptions,
    held: impl FnOnce(u32, &Events) -> Result<(), String>,
) -> Result<Launched, LaunchError> {
    if launch.no_address_randomization
        && let Some(reason) =
            crate::target::capability::PlatformCapabilities::for_os(crate::TargetOs::Macos)
                .disable_aslr
                .unsupported_reason()
    {
        return Err(LaunchError::Events(OpenError::Unsupported(reason)));
    }
    let program = PathBuf::from(command.get_program());
    let resolved_prog = resolve_program_path(&program).unwrap_or(program);

    let handoff_port = Arc::new(
        ReceiveRight::allocate()
            .map_err(|e| LaunchError::Spawn(io::Error::other(format!("handoff port: {e}"))))?,
    );
    let tracer_ppid = std::process::id().to_string();
    let trace_env: &[(&str, &str)] = if launch.filter.is_some() {
        &[("MICROSCOPE_PRELOAD_TRACE_PPID", &tracer_ppid)]
    } else {
        &[]
    };
    let PreloadSpawn {
        mut child,
        task,
        other_handoffs,
    } = MacosTask::spawn_command_with_preload(
        command,
        &resolved_prog,
        &handoff_port,
        trace_env,
        false,
    )
    .map_err(|e| LaunchError::Events(OpenError::Denied(e.to_string())))?;

    let pid = task.pid();
    let task = Arc::new(task);
    register_live_task(&task);

    let mut initial_tasks = vec![Arc::clone(&task)];
    for (handoff, tp, rp) in other_handoffs {
        let child_task = Arc::new(MacosTask::from_handoff(handoff.pid, tp, rp, None));
        register_live_task(&child_task);
        let _ = child_task.release_preload();
        initial_tasks.push(child_task);
    }

    let events = Events::from_tasks(initial_tasks, Some(handoff_port), options, true, false)
        .map_err(LaunchError::Events)?;

    if let Err(why) = held(pid, &events) {
        if let Ok(raw) = i32::try_from(pid) {
            let _ = mac_sys::kill_process(raw, 9);
        }
        let _ = child.wait();
        return Err(LaunchError::Held(why));
    }

    let (exit_read, exit_write) = posix::create_pipe().map_err(LaunchError::Spawn)?;
    let exit = thread::Builder::new()
        .name(format!("microscope-wait-{pid}"))
        .spawn(move || {
            let status = child.wait();
            posix::signal_pipe(exit_write.as_fd());
            status
        })
        .map_err(LaunchError::Spawn)?;

    let (executed_tx, executed_rx) = std::sync::mpsc::channel();
    let gate = LaunchGate {
        task: Arc::clone(&task),
        shared: Arc::clone(&events.shared),
        executed: executed_tx,
    };

    Ok(Launched {
        pid,
        events,
        exit,
        killer: Killer { pid, exit_read },
        executed: executed_rx,
        gate,
    })
}

fn resolve_program_path(program: &Path) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return Some(program.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    std::env::split_paths(&path_var)
        .map(|dir| dir.join(program))
        .find(|cand| cand.is_file())
}

pub fn attach(
    pid: u32,
    options: &EventOptions,
    budget: usize,
    held: bool,
) -> Result<Attached, OpenError> {
    let events = Events::attach(pid, options, budget)?;
    if held {
        events.stop();
    }
    let process = watch_pids(vec![pid]).map_err(OpenError::NoProcess)?;
    Ok(Attached { events, process })
}

pub fn attach_many(
    pids: &[u32],
    inherit: bool,
    options: &EventOptions,
    budget: usize,
    held: bool,
) -> Result<AttachedMany, OpenError> {
    let events = Events::attach_many(pids, inherit, options, budget)?;
    if held {
        events.stop();
    }
    let wake = watch_pids(pids.to_vec()).map_err(OpenError::NoProcess)?;
    Ok(AttachedMany { events, wake })
}

pub fn online_cpus() -> io::Result<Vec<u32>> {
    let count = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    Ok((0..u32::try_from(count).unwrap_or(1)).collect())
}

pub fn affinity_cpus(_pid: u32) -> io::Result<Vec<u32>> {
    online_cpus()
}

#[must_use]
pub fn descendants(pid: u32) -> Vec<u32> {
    descendants_except(pid, &BTreeSet::new())
}

#[must_use]
pub fn descendants_except(root: u32, skip: &BTreeSet<u32>) -> Vec<u32> {
    let mut children_of: std::collections::BTreeMap<u32, Vec<u32>> =
        std::collections::BTreeMap::new();
    for pid in mac_sys::list_all_pids() {
        if let Some(summary) = mac_sys::proc_bsd_summary(pid) {
            children_of.entry(summary.ppid).or_default().push(pid);
        }
    }
    let mut out = Vec::new();
    let mut stack = vec![root];
    let mut seen = BTreeSet::from([root]);
    while let Some(cur) = stack.pop() {
        if let Some(kids) = children_of.get(&cur) {
            for &kid in kids {
                if !skip.contains(&kid) && seen.insert(kid) {
                    out.push(kid);
                    stack.push(kid);
                }
            }
        }
    }
    out
}

#[must_use]
pub fn program_bias(pid: u32) -> Option<crate::LoadBias> {
    let task = lookup_live_task(pid)?;
    let path = mac_sys::process_path(pid)?;
    let base = debug_modules::static_text_vmaddr(&path)?;
    debug_modules::main_executable_load_bias(&task, &path, base).ok()
}

#[must_use]
pub fn own_vdso() -> Option<(Vec<u8>, u64)> {
    None
}

pub fn probe_hardware_cycles(_kernel: bool, _cpu: Option<u32>) -> io::Result<SamplingPrecision> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "hardware PMU cycle sampling is not supported on macOS",
    ))
}

#[must_use]
pub const fn is_hardware_fallback_error(_error: &io::Error) -> bool {
    false
}

pub fn read_memory(pid: u32, address: u64, buffer: &mut [u8]) -> io::Result<usize> {
    if pid == std::process::id() {
        return mac_sys::mach_vm_read(&mac_sys::self_task_send_right(), address, buffer)
            .map_err(|_| io::Error::from_raw_os_error(14));
    }
    if let Some(task) = lookup_live_task(pid) {
        return task.read_memory(address, buffer);
    }
    if mac_sys::process_exited(pid) {
        return Err(io::Error::from_raw_os_error(mac_sys::ESRCH));
    }
    let task = MacosTask::attach_pid(pid).map_err(|e| io::Error::other(e.to_string()))?;
    task.read_memory(address, buffer)
}

pub fn read_memory_each(pid: u32, reads: &mut [(crate::VirtualAddress, &mut [u8])]) -> Vec<bool> {
    if pid == std::process::id() {
        let port = mac_sys::self_task_send_right();
        return reads
            .iter_mut()
            .map(|(addr, buf)| mac_sys::mach_vm_read(&port, addr.get(), buf).is_ok())
            .collect();
    }
    let task = lookup_live_task(pid).or_else(|| MacosTask::attach_pid(pid).ok().map(Arc::new));
    let Some(task) = task else {
        return vec![false; reads.len()];
    };
    reads
        .iter_mut()
        .map(|(addr, buf)| task.read_memory_exact(addr.get(), buf).is_ok())
        .collect()
}

pub fn write_memory(pid: u32, address: u64, bytes: &[u8]) -> io::Result<()> {
    if pid == std::process::id() {
        return mac_sys::mach_vm_write(&mac_sys::self_task_send_right(), address, bytes)
            .map_err(|_| io::Error::from_raw_os_error(14));
    }
    if let Some(task) = lookup_live_task(pid) {
        return task.write_memory(address, bytes);
    }
    if mac_sys::process_exited(pid) {
        return Err(io::Error::from_raw_os_error(mac_sys::ESRCH));
    }
    let task = MacosTask::attach_pid(pid).map_err(|e| io::Error::other(e.to_string()))?;
    task.write_memory(address, bytes)
}

pub fn mappings(pid: u32) -> io::Result<Vec<Mapped>> {
    let Some(task) = lookup_live_task(pid) else {
        return Ok(Vec::new());
    };
    let snap = read_dyld_snapshot(&task, false).map_err(|e| io::Error::other(e.to_string()))?;
    let mut out = Vec::with_capacity(snap.images.len());
    let mut dyld_ranges = Vec::with_capacity(snap.images.len());
    for img in snap.images {
        let inode = std::fs::metadata(&img.path).map_or(0, |m| m.ino());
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

pub fn mapping_at(pid: u32, address: u64) -> io::Result<Option<Mapped>> {
    let all = mappings(pid)?;
    Ok(all
        .into_iter()
        .find(|m| m.start <= address && address < m.end))
}

pub fn mappings_at(pid: u32, addresses: &[u64]) -> io::Result<Vec<Mapped>> {
    let all = mappings(pid)?;
    Ok(all
        .into_iter()
        .filter(|m| addresses.iter().any(|&a| m.start <= a && a < m.end))
        .collect())
}

#[must_use]
pub fn identify(mmap: &decode::Mmap<'_>) -> Option<(PathBuf, crate::LoadBias)> {
    if mmap.path.is_empty() || crate::target::perf_types::is_anonymous_code(mmap) {
        return None;
    }
    let path = PathBuf::from(std::ffi::OsStr::from_bytes(mmap.path));
    if path.is_file() {
        let base = debug_modules::static_text_vmaddr(&path).unwrap_or(0);
        return Some((path, crate::LoadBias::new(mmap.start.wrapping_sub(base))));
    }
    // Shared-cache system dylib: compute slide against the host shared cache image base.
    if let Some(cache) = debug_modules::system_shared_cache()
        && let Some(path_str) = path.to_str()
        && let Some(base) = cache.image_text_address(path_str)
    {
        return Some((path, crate::LoadBias::new(mmap.start.wrapping_sub(base))));
    }
    Some((path, crate::LoadBias::default()))
}

pub fn copy_of<K: Copy>(
    pid: u32,
    range: &std::ops::Range<u64>,
    sources: &[crate::unwind::code_copies::Source<'_, K>],
) -> Option<crate::unwind::code_copies::Proven<K, ()>> {
    use crate::unwind::code_copies::{PROBE, compare_bytes, prove};
    const CHUNK: usize = 64 * 1024;

    let access = crate::process_atlas::ProcessAccess::from_pid(pid);
    let mut read = |address, len| {
        let mut bytes = vec![0; len];
        let n = access.read_memory(address, &mut bytes).ok()?;
        bytes.truncate(n);
        Some(bytes)
    };
    let mut probe = |address| {
        let mut bytes = [0; PROBE];
        (access.read_memory(address, &mut bytes).ok()? == PROBE).then_some(bytes)
    };
    let mut compare =
        |source, copy, limit| (compare_bytes(&mut read, source, copy, limit, CHUNK), ());
    prove(range, sources, &mut probe, &mut compare)
}

pub fn code_keepers(
    info: &crate::debug_info::DebugInfo,
) -> Vec<Arc<dyn crate::runtime_model::RuntimeModel>> {
    use crate::runtime_model::RuntimeImage;

    let image: Arc<dyn RuntimeImage + Send + Sync> = Arc::clone(&info.image) as _;
    if microscope_lang_node::runtime_from_runtime_image(image.as_ref()).is_none() {
        return Vec::new();
    }
    crate::runtime_extensions::detect_runtimes(&image)
        .into_iter()
        .flatten()
        .collect()
}

pub fn stored_code(
    pid: u32,
    info: &crate::debug_info::DebugInfo,
    loaded: crate::LoadedModule,
    mapped: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    stored_code_of(&code_keepers(info), pid, loaded, mapped)
}

pub fn stored_code_of(
    keepers: &[Arc<dyn crate::runtime_model::RuntimeModel>],
    pid: u32,
    loaded: crate::LoadedModule,
    mapped: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    if keepers.is_empty() {
        return Vec::new();
    }
    let stop = crate::process_atlas::LiveProcessMemory::memory(pid, loaded.load_bias);
    keepers
        .iter()
        .filter_map(|model| model.jit_code())
        .flat_map(|jit| jit.process_code(&stop))
        .filter(|range| mapped.start <= range.start.get() && range.end.get() <= mapped.end)
        .map(|range| {
            (
                loaded.load_bias.wrapping_unload(range.start),
                loaded.load_bias.wrapping_unload(range.end),
            )
        })
        .collect()
}

#[must_use]
pub fn tsc_anchor() -> (u64, u64) {
    (0, super::sys::monotonic_ns())
}

#[must_use]
pub const fn tsc_is_the_clock() -> bool {
    false
}
