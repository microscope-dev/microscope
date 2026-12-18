//! Phase 2 placeholder for live profiling events on macOS (replaced by the
//! Mach `task_suspend2` / `task_resume2` sampler in Phase 5).

#![allow(
    clippy::missing_const_for_fn,
    clippy::needless_pass_by_ref_mut,
    clippy::unused_self
)]

use std::collections::BTreeSet;
use std::io;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use super::LIVE_PROFILE_UNAVAILABLE;
pub use crate::target::perf_decode as decode;
pub use crate::target::perf_types::{
    Blocks, Counts, CpuList, MapError, Mapped, PmuCounts, PreciseLevel, ProcessIdentity,
    SamplingPrecision, TopDown, is_anonymous, is_vdso,
};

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
    pub fn readable(_fd: BorrowedFd<'_>, _timeout: Duration) -> bool {
        true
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

#[derive(Debug, Default)]
pub struct PmuCounters {
    _private: (),
}

impl PmuCounters {
    #[must_use]
    pub fn open_opportunistic(
        _pid: u32,
        _enable_on_exec: bool,
        _exclude_kernel: bool,
        _topdown: bool,
    ) -> Self {
        Self::default()
    }

    #[must_use]
    pub fn open_for_process(_pid: u32, _exclude_kernel: bool, _topdown: bool) -> Self {
        Self::default()
    }

    pub fn disable(&self) {}

    #[must_use]
    pub fn read(&self) -> PmuCounts {
        PmuCounts::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Snapshot,
    Behind,
    Ended,
    Budget,
}

#[derive(Debug)]
pub struct Events {
    event_ids: Vec<(u64, u32)>,
    raw_ids: Vec<u64>,
    precisions: Vec<SamplingPrecision>,
}

impl Events {
    pub fn open(_pid: u32, _options: &EventOptions) -> Result<Self, OpenError> {
        Err(OpenError::Unsupported(LIVE_PROFILE_UNAVAILABLE))
    }

    pub fn attach(_pid: u32, _options: &EventOptions, _budget: usize) -> Result<Self, OpenError> {
        Err(OpenError::Unsupported(LIVE_PROFILE_UNAVAILABLE))
    }

    pub fn attach_many(
        _pids: &[u32],
        _inherit: bool,
        _options: &EventOptions,
        _budget: usize,
    ) -> Result<Self, OpenError> {
        Err(OpenError::Unsupported(LIVE_PROFILE_UNAVAILABLE))
    }

    pub fn attach_on(
        _pid: u32,
        _options: &EventOptions,
        _budget: usize,
        _cpus: &[u32],
    ) -> Result<Self, OpenError> {
        Err(OpenError::Unsupported(LIVE_PROFILE_UNAVAILABLE))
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
        0
    }

    #[cfg(test)]
    #[must_use]
    pub const fn ring_count(&self) -> usize {
        0
    }

    pub fn drain(&self, _out: &mut Vec<u8>) -> usize {
        0
    }

    pub fn drain_blocks(&self, _blocks: &mut Blocks) -> usize {
        0
    }

    pub fn read_while<R>(&self, work: impl FnOnce() -> R) -> R {
        work()
    }

    #[must_use]
    pub fn behind(&self, _until: Option<u64>) -> Vec<(u64, u64)> {
        Vec::new()
    }

    pub(crate) const fn set_queue_bytes(&mut self, _bytes: usize) {}

    #[must_use]
    pub const fn reader_cpu(&self) -> Duration {
        Duration::ZERO
    }

    #[must_use]
    pub const fn untrusted(&self) -> u64 {
        0
    }

    pub fn wait(&self, _timeout: Duration, _exit: BorrowedFd<'_>) {}

    #[must_use]
    pub fn counts(&self) -> Counts {
        Counts::default()
    }

    pub fn start(&self) {}

    pub fn stop(&self) {}

    pub fn hold(&self, _who: Hold, _held: bool) {}
}

#[derive(Debug)]
pub struct LaunchGate;

impl LaunchGate {
    pub fn open(self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
pub struct Killer(OwnedFd);

impl Killer {
    pub fn kill(&self) {}
}

impl AsFd for Killer {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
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
pub struct ProcessWatch(OwnedFd);

impl AsFd for ProcessWatch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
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
    _command: Command,
    _options: &EventOptions,
    _launch: &LaunchOptions,
    _held: impl FnOnce(u32, &Events) -> Result<(), String>,
) -> Result<Launched, LaunchError> {
    Err(LaunchError::Events(OpenError::Unsupported(
        LIVE_PROFILE_UNAVAILABLE,
    )))
}

pub fn attach(
    _pid: u32,
    _options: &EventOptions,
    _budget: usize,
    _held: bool,
) -> Result<Attached, OpenError> {
    Err(OpenError::Unsupported(LIVE_PROFILE_UNAVAILABLE))
}

pub fn attach_many(
    _pids: &[u32],
    _inherit: bool,
    _options: &EventOptions,
    _budget: usize,
    _held: bool,
) -> Result<AttachedMany, OpenError> {
    Err(OpenError::Unsupported(LIVE_PROFILE_UNAVAILABLE))
}

pub fn online_cpus() -> io::Result<Vec<u32>> {
    let count = std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get);
    Ok((0..u32::try_from(count).unwrap_or(1)).collect())
}

pub fn affinity_cpus(_pid: u32) -> io::Result<Vec<u32>> {
    online_cpus()
}

#[must_use]
pub fn descendants(_pid: u32) -> Vec<u32> {
    Vec::new()
}

#[must_use]
pub fn descendants_except(_pid: u32, _skip: &BTreeSet<u32>) -> Vec<u32> {
    Vec::new()
}

#[must_use]
pub fn program_bias(_pid: u32) -> Option<crate::LoadBias> {
    None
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
        return super::sys::mach_vm_read(&super::sys::self_task_send_right(), address, buffer)
            .map_err(|_| std::io::Error::from_raw_os_error(14));
    }
    if super::sys::process_exited(pid) {
        return Err(std::io::Error::from_raw_os_error(super::sys::ESRCH));
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        super::LIVE_PROFILE_UNAVAILABLE,
    ))
}

pub fn read_memory_each(_pid: u32, reads: &mut [(crate::VirtualAddress, &mut [u8])]) -> Vec<bool> {
    vec![false; reads.len()]
}

pub fn write_memory(_pid: u32, _address: u64, _bytes: &[u8]) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        LIVE_PROFILE_UNAVAILABLE,
    ))
}

pub fn mappings(_pid: u32) -> io::Result<Vec<Mapped>> {
    Ok(Vec::new())
}

pub fn mapping_at(_pid: u32, _address: u64) -> io::Result<Option<Mapped>> {
    Ok(None)
}

pub fn mappings_at(_pid: u32, _addresses: &[u64]) -> io::Result<Vec<Mapped>> {
    Ok(Vec::new())
}

#[must_use]
pub fn identify(_mmap: &decode::Mmap<'_>) -> Option<(PathBuf, crate::LoadBias)> {
    None
}

pub fn copy_of<K: Copy>(
    _pid: u32,
    _range: &std::ops::Range<u64>,
    _sources: &[crate::unwind::code_copies::Source<'_, K>],
) -> Option<crate::unwind::code_copies::Proven<K, ()>> {
    None
}

pub fn code_keepers(
    _info: &crate::debug_info::DebugInfo,
) -> Vec<Arc<dyn crate::runtime_model::RuntimeModel>> {
    Vec::new()
}

pub fn stored_code(
    _pid: u32,
    _info: &crate::debug_info::DebugInfo,
    _loaded: crate::LoadedModule,
    _mapped: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    Vec::new()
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
