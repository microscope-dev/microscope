use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use nix::libc;

use super::super::modules::{ModuleMapping, identify_mapped_module};

use super::{
    EventOptions, Events, OpenError, Queue, SamplingPrecision, Source, decode, jit, lease,
    min_pages, precision, sys,
};

pub(super) struct StopReader<'a>(
    pub(super) &'a AtomicBool,
    pub(super) Option<&'a sys::Poller>,
);

impl Drop for StopReader<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
        if let Some(poller) = self.1 {
            poller.wake();
        }
    }
}

pub(super) fn collection_buffer(options: &EventOptions) -> Option<Mutex<Queue>> {
    (!matches!(options.source, Source::Mappings)).then(Mutex::default)
}

pub(super) const READER_TICK: Duration = Duration::from_millis(100);

pub(super) fn reader_wait(options: &EventOptions) -> Duration {
    match options.source {
        Source::Clock { period } if period > Duration::from_millis(2) => Duration::from_millis(100),
        _ => Duration::from_micros(100),
    }
}

const fn sideband_flags(switches: bool) -> u64 {
    use sys::flag;
    flag::MMAP
        | flag::MMAP2
        | flag::COMM
        | flag::COMM_EXEC
        | flag::TASK
        | if switches { flag::CONTEXT_SWITCH } else { 0 }
}

const fn inherit_flags(follow_descendants: bool) -> u64 {
    use sys::flag;
    if follow_descendants {
        flag::INHERIT
    } else {
        flag::INHERIT | flag::INHERIT_THREAD
    }
}

const fn linux_event_selector(event: crate::target::perf_types::SampleEventKind) -> (u32, u64) {
    use crate::target::perf_types::SampleEventKind;
    match event {
        SampleEventKind::Cycles => (sys::TYPE_HARDWARE, sys::COUNT_HW_CPU_CYCLES),
        SampleEventKind::Instructions => (sys::TYPE_HARDWARE, sys::COUNT_HW_INSTRUCTIONS),
        SampleEventKind::BranchMisses => (sys::TYPE_HARDWARE, sys::COUNT_HW_BRANCH_MISSES),
        SampleEventKind::CacheMisses => (sys::TYPE_HARDWARE, sys::COUNT_HW_CACHE_MISSES),
        SampleEventKind::PageFaults => (sys::TYPE_SOFTWARE, sys::COUNT_SW_PAGE_FAULTS),
        SampleEventKind::MinorFaults => (sys::TYPE_SOFTWARE, sys::COUNT_SW_PAGE_FAULTS_MIN),
        SampleEventKind::MajorFaults => (sys::TYPE_SOFTWARE, sys::COUNT_SW_PAGE_FAULTS_MAJ),
        SampleEventKind::Raw(config) => (sys::TYPE_RAW, config),
    }
}

/// The main sampler's attributes. A hardware event keeps its counter: with more events than
/// counters the kernel takes turns, and a short program could end before the sampler's.
pub(super) fn attr(options: &EventOptions, start: u64, follow_descendants: bool) -> sys::Attr {
    let mut attr = source_attr(options.source, options, start, follow_descendants);
    if matches!(options.source, Source::Event { event, .. } if !event.is_software()) {
        attr.flags |= sys::flag::PINNED;
    }
    attr
}

pub(super) fn source_attr(
    source: Source,
    options: &EventOptions,
    start: u64,
    follow_descendants: bool,
) -> sys::Attr {
    use sys::flag;
    let mut attr = sys::Attr {
        size: sys::ATTR_SIZE,
        sample_type: decode::SAMPLE_TYPE,
        flags: start
            | inherit_flags(follow_descendants)
            | if options.kernel {
                0
            } else {
                flag::EXCLUDE_KERNEL
            }
            | flag::EXCLUDE_HV
            | flag::SAMPLE_ID_ALL
            | flag::EXCLUDE_CALLCHAIN_KERNEL
            | flag::USE_CLOCKID
            | flag::WATERMARK,
        read_format: sys::COUNTS_FORMAT,
        sample_regs_user: decode::REGISTERS,
        sample_stack_user: if options.bpf_stacks {
            0
        } else {
            options.stack_bytes
        },
        clockid: libc::CLOCK_MONOTONIC,
        sample_max_stack: crate::unwind::sample::CHAIN_LIMIT,
        ..sys::Attr::default()
    };

    if source == Source::Mappings {
        attr.flags |= sideband_flags(options.switches);
    }

    match source {
        Source::Clock { period } => {
            attr.kind = sys::TYPE_SOFTWARE;
            attr.config = sys::COUNT_SW_CPU_CLOCK;
            attr.sample_period = u64::try_from(period.as_nanos()).unwrap_or(u64::MAX).max(1);
        }
        Source::Event {
            event,
            period,
            freq,
        } => {
            let (kind, config) = linux_event_selector(event);
            attr.kind = kind;
            attr.config = config;
            attr.sample_period = period.max(1);
            if freq {
                attr.flags |= flag::FREQ;
            } else if event.is_software() && period > 1 {
                // Linux software events ignore `sample_period` and emit a
                // sample on every event if `PERF_SAMPLE_PERIOD` is set.
                attr.sample_type &= !sys::sample::PERIOD;
            }
        }
        Source::Breakpoint { address, period } => {
            attr.kind = sys::TYPE_BREAKPOINT;
            if period > 1 {
                attr.sample_type &= !sys::sample::PERIOD;
            }
            attr.bp_type = sys::BREAKPOINT_EXECUTE;
            attr.bp_addr = address;
            attr.bp_len = 8;
            attr.sample_period = period.max(1);
        }
        Source::Mappings => {
            attr.kind = sys::TYPE_SOFTWARE;
            attr.config = sys::COUNT_SW_DUMMY;
        }
    }

    attr
}

pub(super) fn sideband_attr(
    options: &EventOptions,
    start: u64,
    follow_descendants: bool,
) -> Option<sys::Attr> {
    use sys::flag;
    (options.source != Source::Mappings).then(|| sys::Attr {
        size: sys::ATTR_SIZE,
        kind: sys::TYPE_SOFTWARE,
        config: sys::COUNT_SW_DUMMY,
        sample_type: decode::SAMPLE_ID_TYPE,
        flags: start
            | inherit_flags(follow_descendants)
            | if options.kernel {
                0
            } else {
                flag::EXCLUDE_KERNEL
            }
            | flag::EXCLUDE_HV
            | flag::SAMPLE_ID_ALL
            | flag::USE_CLOCKID
            | sideband_flags(options.switches),
        read_format: sys::COUNTS_FORMAT,
        clockid: libc::CLOCK_MONOTONIC,
        ..sys::Attr::default()
    })
}

pub(super) fn into_rings(
    attr: &sys::Attr,
    pid: i32,
    cpus: &[u32],
    rings: &[sys::Ring],
) -> Result<Vec<OwnedFd>, OpenError> {
    into_rings_with_bpf(attr, pid, cpus, rings, None)
}

pub(super) fn into_rings_with_bpf(
    attr: &sys::Attr,
    pid: i32,
    cpus: &[u32],
    rings: &[sys::Ring],
    bpf: Option<BorrowedFd<'_>>,
) -> Result<Vec<OwnedFd>, OpenError> {
    let events = open_each_bpf(attr, pid, cpus, bpf)?;
    for ((fd, ring), &cpu) in events.iter().zip(rings).zip(cpus) {
        sys::set_output(fd, ring.fd()).map_err(|error| OpenError::Event { cpu, error })?;
    }

    Ok(events)
}

pub(super) fn has_cap_ipc_lock() -> bool {
    const CAP_IPC_LOCK_BIT: u32 = 14;
    std::fs::read("/proc/self/status")
        .ok()
        .and_then(|status| super::super::proc_status::hex_field(&status, b"CapEff:"))
        .is_some_and(|eff| eff & (1_u64 << CAP_IPC_LOCK_BIT) != 0)
}

/// Largest power-of-two per-CPU ring page count expected to fit within the
/// unprivileged `perf_event_mlock_kb` + `RLIMIT_MEMLOCK` budget, avoiding
/// repeated `EPERM` open/mmap retry loops on high-core-count machines.
pub(super) fn mlock_budget_pages(cpus: usize) -> Option<usize> {
    if cpus == 0 || nix::unistd::geteuid().is_root() || has_cap_ipc_lock() {
        return None;
    }
    let (soft, _) =
        nix::sys::resource::getrlimit(nix::sys::resource::Resource::RLIMIT_MEMLOCK).ok()?;
    if soft == nix::sys::resource::RLIM_INFINITY {
        return None;
    }
    let kib: usize = std::fs::read_to_string("/proc/sys/kernel/perf_event_mlock_kb")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let online = online_cpus().ok()?.len().max(cpus);
    let page = sys::page_size();
    let total_bytes = kib
        .saturating_mul(1024)
        .saturating_mul(online)
        .saturating_add(usize::try_from(soft).unwrap_or(usize::MAX));
    let per_cpu_pages = total_bytes / page / cpus;
    let data_pages = per_cpu_pages.saturating_sub(1);
    if data_pages == 0 {
        return Some(1);
    }
    Some(1_usize << (usize::BITS - 1 - data_pages.leading_zeros()))
}

pub(super) struct Leased {
    pages: usize,
    lease: lease::Lease,
}

impl Leased {
    /// Leases `pages` per CPU for `cpus` CPUs, and the fewest pages for `spare` more.
    pub(super) fn take(options: &EventOptions, cpus: usize, spare: usize) -> Self {
        let fewest = min_pages(options.stack_bytes);
        let requested = options.ring_pages.next_power_of_two().max(fewest);
        let mut pages =
            mlock_budget_pages(cpus).map_or(requested, |cap| requested.min(cap).max(fewest));
        let floor = match options.source {
            Source::Mappings => fewest,
            _ => (64 / cpus.max(1)).max(fewest).min(pages),
        };

        loop {
            let bytes = ((pages + 1) * cpus + (fewest + 1) * spare) * sys::page_size();
            if let Some(lease) = lease::own(bytes) {
                return Self { pages, lease };
            }

            let wanted = match options.source {
                _ if pages > floor => lease::Wanted::Try,
                Source::Mappings => lease::Wanted::Beside,
                _ => lease::Wanted::Wait,
            };
            match lease::take(bytes, wanted) {
                Some(lease) => return Self { pages, lease },
                None => pages = (pages / 2).max(floor),
            }
        }
    }
}

pub(super) struct OpenedRings {
    pub(super) attr: sys::Attr,
    pub(super) precision: SamplingPrecision,
    pub(super) rings: Vec<sys::Ring>,
    pub(super) pages: usize,
    pub(super) watermark: u32,
    pub(super) lease: lease::Lease,
}

pub(super) fn open_rings_with_precision(
    base_attr: sys::Attr,
    pid: i32,
    cpus: &[u32],
    full: usize,
    options: &EventOptions,
    leased: Leased,
) -> Result<OpenedRings, OpenError> {
    open_rings_with_precision_bpf(base_attr, pid, cpus, full, options, leased, None)
}

pub(super) fn open_rings_with_precision_bpf(
    base_attr: sys::Attr,
    pid: i32,
    cpus: &[u32],
    full: usize,
    options: &EventOptions,
    leased: Leased,
    bpf: Option<BorrowedFd<'_>>,
) -> Result<OpenedRings, OpenError> {
    assert!(
        full >= 1 && full <= cpus.len(),
        "{full} of {} CPUs",
        cpus.len()
    );
    let candidates = precision::probe_candidates(base_attr, pid, cpus.first().copied());
    let mut leased = Some(leased);
    let last_index = candidates.len().saturating_sub(1);
    for (idx, (candidate, prec)) in candidates.into_iter().enumerate() {
        let Some(current_lease) = leased.take() else {
            break;
        };
        let Leased { mut pages, lease } = current_lease;
        let fewest = min_pages(options.stack_bytes);
        let mut attr = candidate;
        attr.wakeup_watermark = watermark(pages);
        let fds = match open_tiered(&attr, pid, cpus, full, fewest, bpf) {
            Ok(fds) => fds,
            Err(OpenError::Event { error, .. })
                if idx < last_index && precision::is_fallback_error(&error) =>
            {
                leased = Some(Leased { pages, lease });
                continue;
            }
            Err(error) => return Err(error),
        };
        let mut current_fds = Some(fds);
        loop {
            attr.wakeup_watermark = watermark(pages);
            let fds = match current_fds.take() {
                Some(fds) => fds,
                None => open_tiered(&attr, pid, cpus, full, fewest, bpf)?,
            };
            let mapped: std::io::Result<Vec<sys::Ring>> = fds
                .into_iter()
                .enumerate()
                .map(|(at, fd)| sys::Ring::map(fd, if at < full { pages } else { fewest }))
                .collect();
            match mapped {
                Ok(rings) => {
                    return Ok(OpenedRings {
                        attr,
                        precision: prec,
                        rings,
                        pages,
                        watermark: attr.wakeup_watermark,
                        lease,
                    });
                }
                Err(error) if error.raw_os_error() == Some(libc::EPERM) => {
                    if pages == fewest {
                        return Err(OpenError::RingBudget { pages });
                    }
                    pages /= 2;
                }
                Err(error) => return Err(OpenError::Ring(error)),
            }
        }
    }
    Err(OpenError::Event {
        cpu: cpus.first().copied().unwrap_or(0),
        error: std::io::Error::from_raw_os_error(libc::EOPNOTSUPP),
    })
}

pub(super) fn into_rings_with_precision(
    base_attr: sys::Attr,
    pid: i32,
    cpus: &[u32],
    rings: &[sys::Ring],
) -> Result<(sys::Attr, SamplingPrecision, Vec<OwnedFd>), OpenError> {
    into_rings_with_precision_bpf(base_attr, pid, cpus, rings, None)
}

pub(super) fn into_rings_with_precision_bpf(
    base_attr: sys::Attr,
    pid: i32,
    cpus: &[u32],
    rings: &[sys::Ring],
    bpf: Option<BorrowedFd<'_>>,
) -> Result<(sys::Attr, SamplingPrecision, Vec<OwnedFd>), OpenError> {
    let candidates = precision::probe_candidates(base_attr, pid, cpus.first().copied());
    let last_index = candidates.len().saturating_sub(1);
    for (idx, (candidate, prec)) in candidates.into_iter().enumerate() {
        match into_rings_with_bpf(&candidate, pid, cpus, rings, bpf) {
            Ok(fds) => return Ok((candidate, prec, fds)),
            Err(OpenError::Event { error, .. })
                if idx < last_index && precision::is_fallback_error(&error) => {}
            Err(error) => return Err(error),
        }
    }
    Err(OpenError::Event {
        cpu: cpus.first().copied().unwrap_or(0),
        error: std::io::Error::from_raw_os_error(libc::EOPNOTSUPP),
    })
}

/// Returns whether this process may open a `perf_event` covering kernel CPU time.
///
/// `exclude_kernel == 0` succeeds under `CAP_PERFMON`/`CAP_SYS_ADMIN` even when
/// `kernel.perf_event_paranoid > 1`.
#[must_use]
pub fn can_sample_kernel() -> bool {
    let attr = sys::Attr {
        size: sys::ATTR_SIZE,
        kind: sys::TYPE_SOFTWARE,
        config: sys::COUNT_SW_CPU_CLOCK,
        sample_period: 1_000_000_000,
        flags: sys::flag::DISABLED | sys::flag::EXCLUDE_HV,
        ..sys::Attr::default()
    };
    sys::open(&attr, 0, -1).is_ok()
}

pub fn probe_hardware_cycles(
    kernel: bool,
    first_cpu: Option<u32>,
) -> std::io::Result<SamplingPrecision> {
    let cpu = first_cpu
        .or_else(|| {
            affinity_cpus(std::process::id())
                .ok()
                .and_then(|cpus| cpus.first().copied())
        })
        .and_then(|c| i32::try_from(c).ok())
        .unwrap_or(-1);
    let probe_options = EventOptions {
        source: Source::Event {
            event: crate::target::perf_types::SampleEventKind::Cycles,
            period: 999,
            freq: true,
        },
        extra_sources: Vec::new(),
        stack_bytes: 512,
        bpf_stacks: false,
        kernel,
        ring_pages: 4,
        switches: false,
    };
    let base_attr = attr(&probe_options, sys::flag::DISABLED, false);
    precision::probe_hardware_cycles_with(base_attr, precision::detect_ibs_op(), |candidate| {
        sys::open(candidate, 0, cpu).map(|_| ())
    })
}

pub(super) fn threads(pid: u32) -> std::io::Result<Vec<u32>> {
    let mut threads = Vec::new();
    for entry in std::fs::read_dir(format!("/proc/{pid}/task"))? {
        if let Some(tid) = entry?
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        {
            threads.push(tid);
        }
    }

    threads.sort_unstable();
    Ok(threads)
}

#[must_use]
pub fn descendants(pid: u32) -> Vec<u32> {
    descendants_except(pid, &std::collections::BTreeSet::new())
}

#[must_use]
pub fn descendants_except(pid: u32, skip: &std::collections::BTreeSet<u32>) -> Vec<u32> {
    let mut children: std::collections::BTreeMap<u32, Vec<u32>> = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(process) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{process}/stat")) else {
            continue;
        };
        let parent = stat
            .rfind(')')
            .and_then(|end| stat[end + 1..].split_whitespace().nth(1)?.parse().ok());
        if let Some(parent) = parent {
            children.entry(parent).or_default().push(process);
        }
    }

    let mut tree = vec![pid];
    let mut next = 0;
    while let Some(&process) = tree.get(next) {
        for child in children.remove(&process).unwrap_or_default() {
            if !skip.contains(&child) {
                tree.push(child);
            }
        }
        next += 1;
    }
    tree.remove(0);
    tree
}

pub(super) fn raise_descriptor_limit() {
    use nix::sys::resource::{Resource, getrlimit, setrlimit};
    if let Ok((_, hard)) = getrlimit(Resource::RLIMIT_NOFILE) {
        let _ = setrlimit(Resource::RLIMIT_NOFILE, hard, hard);
    }
}

pub(super) fn watermark(pages: usize) -> u32 {
    u32::try_from(pages * sys::page_size() / 4).unwrap_or(u32::MAX)
}

/// Opens the first `full` of `cpus` with `attr`, and the rest to wake at `fewest` pages' watermark.
pub(super) fn open_tiered(
    attr: &sys::Attr,
    pid: i32,
    cpus: &[u32],
    full: usize,
    fewest: usize,
    bpf: Option<BorrowedFd<'_>>,
) -> Result<Vec<OwnedFd>, OpenError> {
    let (wide, spare) = cpus.split_at(full);
    let mut fds = open_each_bpf(attr, pid, wide, bpf)?;
    if !spare.is_empty() {
        let mut small = *attr;
        small.wakeup_watermark = watermark(fewest);
        fds.extend(open_each_bpf(&small, pid, spare, bpf)?);
    }
    Ok(fds)
}

pub(super) fn open_each_bpf(
    attr: &sys::Attr,
    pid: i32,
    cpus: &[u32],
    bpf: Option<BorrowedFd<'_>>,
) -> Result<Vec<OwnedFd>, OpenError> {
    cpus.iter()
        .map(|&cpu| {
            let fd =
                sys::open(attr, pid, i32::try_from(cpu).unwrap_or(i32::MAX)).map_err(|error| {
                    match error.raw_os_error() {
                        Some(libc::EACCES | libc::EPERM) => OpenError::Denied {
                            paranoid: std::fs::read_to_string(
                                "/proc/sys/kernel/perf_event_paranoid",
                            )
                            .map_or_else(|_| "unknown".into(), |text| text.trim().to_owned()),
                            error,
                        },
                        Some(libc::ENOENT | libc::EOPNOTSUPP | libc::ENODEV)
                            if attr.kind == sys::TYPE_HARDWARE =>
                        {
                            OpenError::HardwareUnavailable { error }
                        }
                        _ => OpenError::Event { cpu, error },
                    }
                })?;
            if let Some(prog) = bpf {
                sys::set_bpf(&fd, prog).map_err(|error| OpenError::Event { cpu, error })?;
            }
            Ok(fd)
        })
        .collect()
}

pub(super) use crate::target::perf_types::{CpuList, format_cpu_slice};

pub(super) fn validate_cpus(requested: &CpuList) -> Result<(), OpenError> {
    let online = online_cpus().map_err(OpenError::Cpus)?;
    for &cpu in requested.as_slice() {
        if !online.contains(&cpu) {
            return Err(OpenError::CpuRequest(format!(
                "CPU {cpu} is not online (online: {})",
                format_cpu_slice(&online)
            )));
        }
    }
    Ok(())
}

pub(super) fn pin_pid_to_cpus(pid: u32, cpus: &CpuList) -> Result<(), OpenError> {
    let mut set = nix::sched::CpuSet::new();
    for &cpu in cpus.as_slice() {
        let index = usize::try_from(cpu)
            .map_err(|_| OpenError::CpuRequest(format!("CPU {cpu} out of range")))?;
        set.set(index).map_err(|err| OpenError::Pin {
            cpus: cpus.to_string(),
            error: std::io::Error::from(err),
        })?;
    }
    let raw = i32::try_from(pid).map_err(|_| OpenError::Pin {
        cpus: cpus.to_string(),
        error: std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("invalid pid {pid}"),
        ),
    })?;
    let target = nix::unistd::Pid::from_raw(raw);
    nix::sched::sched_setaffinity(target, &set).map_err(|err| {
        let error = if err == nix::errno::Errno::EINVAL {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid CPU mask (check cgroup cpuset restrictions)",
            )
        } else {
            std::io::Error::from(err)
        };
        OpenError::Pin {
            cpus: cpus.to_string(),
            error,
        }
    })?;

    // Verify the kernel did not silently narrow the mask (e.g. via cgroup cpuset).
    if let Ok(actual) = nix::sched::sched_getaffinity(target) {
        let missing: Vec<u32> = cpus
            .as_slice()
            .iter()
            .copied()
            .filter(|&cpu| !usize::try_from(cpu).is_ok_and(|i| actual.is_set(i).unwrap_or(false)))
            .collect();
        if !missing.is_empty() {
            return Err(OpenError::Pin {
                cpus: cpus.to_string(),
                error: std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "kernel narrowed affinity (CPUs {} excluded, likely by cgroup cpuset)",
                        format_cpu_slice(&missing)
                    ),
                ),
            });
        }
    }

    Ok(())
}

pub fn online_cpus() -> std::io::Result<Vec<u32>> {
    let text = std::fs::read_to_string("/sys/devices/system/cpu/online")?;
    let mut cpus = Vec::new();

    for part in text.trim().split(',').filter(|part| !part.is_empty()) {
        let (first, last) = part.split_once('-').unwrap_or((part, part));
        let parse = |text: &str| {
            text.parse::<u32>()
                .map_err(|_| std::io::Error::other(format!("CPU list '{}'", text.trim())))
        };

        cpus.extend(parse(first)?..=parse(last)?);
    }

    Ok(cpus)
}

/// Online CPUs allowed by `pid`'s CPU affinity mask (`pid == 0` queries the current thread).
pub fn affinity_cpus(pid: u32) -> std::io::Result<Vec<u32>> {
    let online = online_cpus()?;
    let target = nix::unistd::Pid::from_raw(i32::try_from(pid).unwrap_or(0));
    let Ok(allowed) = nix::sched::sched_getaffinity(target) else {
        return Ok(online);
    };
    let filtered: Vec<u32> = online
        .iter()
        .copied()
        .filter(|&cpu| usize::try_from(cpu).is_ok_and(|cpu| allowed.is_set(cpu).unwrap_or(false)))
        .collect();
    if filtered.is_empty() {
        Ok(online)
    } else {
        Ok(filtered)
    }
}

pub(super) fn affinity_cpus_many(pids: &[u32]) -> std::io::Result<Vec<u32>> {
    let online = online_cpus()?;
    let mut union = std::collections::BTreeSet::new();
    for &pid in pids {
        let target = nix::unistd::Pid::from_raw(i32::try_from(pid).unwrap_or(0));
        let Ok(allowed) = nix::sched::sched_getaffinity(target) else {
            return Ok(online);
        };
        for &cpu in &online {
            if usize::try_from(cpu).is_ok_and(|cpu| allowed.is_set(cpu).unwrap_or(false)) {
                union.insert(cpu);
            }
        }
    }
    if union.is_empty() {
        Ok(online)
    } else {
        Ok(union.into_iter().collect())
    }
}

#[derive(Debug)]
pub struct Attached {
    pub events: Events,
    pub process: ProcessWatch,
}

#[derive(Debug)]
pub struct ProcessWatch(OwnedFd);

impl AsFd for ProcessWatch {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

pub fn attach(
    pid: u32,
    options: &EventOptions,
    budget: usize,
    held: bool,
) -> Result<Attached, OpenError> {
    attach_with_bpf(pid, options, budget, held, None)
}

pub fn attach_with_bpf(
    pid: u32,
    options: &EventOptions,
    budget: usize,
    held: bool,
    bpf: Option<BorrowedFd<'_>>,
) -> Result<Attached, OpenError> {
    let process = super::super::native::pidfd_open(nix::unistd::Pid::from_raw(
        i32::try_from(pid).unwrap_or(i32::MAX),
    ))
    .map_err(|error| OpenError::NoProcess(error.into()))?;
    let events = if held {
        Events::attach_held_bpf(pid, options, budget, bpf)?
    } else {
        Events::attach(pid, options, budget)?
    };

    Ok(Attached {
        events,
        process: ProcessWatch(process),
    })
}

#[derive(Debug)]
pub struct AttachedMany {
    pub events: Events,
    pub wake: ProcessWatch,
}

pub fn attach_many(
    pids: &[u32],
    inherit: bool,
    options: &EventOptions,
    budget: usize,
    held: bool,
) -> Result<AttachedMany, OpenError> {
    attach_many_with_bpf(pids, inherit, options, budget, held, None)
}

pub fn attach_many_with_bpf(
    pids: &[u32],
    inherit: bool,
    options: &EventOptions,
    budget: usize,
    held: bool,
    bpf: Option<BorrowedFd<'_>>,
) -> Result<AttachedMany, OpenError> {
    if pids.is_empty() {
        return Err(OpenError::NoProcess(std::io::Error::from_raw_os_error(
            libc::ESRCH,
        )));
    }
    let wake = sys::handoff().map_err(OpenError::Handoff)?;
    let events = if held {
        Events::attach_many_held_bpf(pids, inherit, options, budget, bpf)?
    } else {
        Events::attach_many(pids, inherit, options, budget)?
    };
    Ok(AttachedMany {
        events,
        wake: ProcessWatch(wake),
    })
}

/// Where a launched program that has yet to run is loaded: nowhere, as it is held before
/// its `execve`.
pub const fn held_program_bias(_pid: u32, _events: &Events) -> Option<crate::LoadBias> {
    None
}

#[must_use]
pub fn program_bias(pid: u32) -> Option<crate::LoadBias> {
    use std::os::unix::fs::MetadataExt;
    let inode = std::fs::metadata(format!("/proc/{pid}/exe")).ok()?.ino();
    let mapped = mappings(pid)
        .ok()?
        .into_iter()
        .find(|mapped| mapped.inode == inode)?;

    identify(&decode::Mmap {
        pid: crate::model::Pid::new(pid),
        start: mapped.start,
        length: mapped.end - mapped.start,
        file_offset: mapped.file_offset,
        inode: Some(mapped.inode),
        executable: true,
        path: &mapped.path,
        time: 0,
    })
    .map(|(_, bias)| bias)
}

/// Where the kernel loads `program` without address randomization.
///
/// A PIE's address depends on its alignment and, without an interpreter, on its
/// size and the stack limit, so this starts the program, reads the address
/// while it is stopped at its `execve`, and kills it before it runs.
pub fn unrandomized_bias(program: &std::path::Path) -> std::io::Result<crate::LoadBias> {
    use super::super::native::wait_for;
    use crate::target::events::WaitEvent;

    let mut command = Command::new(program);
    super::super::sys::before_exec(
        &mut command,
        super::super::sys::BeforeExec {
            dies_with_parent: true,
            fixed_addresses: true,
            traced: true,
            ..Default::default()
        },
    );
    let mut child = command.spawn()?;
    let pid = nix::unistd::Pid::from_raw(child.id().cast_signed());

    let stopped = loop {
        match wait_for(pid, 0) {
            Err(nix::errno::Errno::EINTR) => {}
            stopped => break stopped,
        }
    };
    let bias = match stopped {
        Ok(Some(WaitEvent::Stopped(..))) => program_bias(child.id())
            .ok_or_else(|| std::io::Error::other("its mappings could not be read")),
        Ok(_) => Err(std::io::Error::other("it did not stop at its execve")),
        Err(error) => Err(error.into()),
    };

    let _ = child.kill();
    let _ = child.wait();
    bias
}

#[derive(Debug)]
pub struct Launched {
    pub pid: u32,
    pub events: Events,

    pub exit: JoinHandle<std::io::Result<ExitStatus>>,

    pub killer: Killer,

    pub executed: std::sync::mpsc::Receiver<()>,

    pub gate: LaunchGate,
}

#[derive(Debug)]
pub struct LaunchGate {
    #[cfg_attr(
        not(debug_assertions),
        expect(dead_code, reason = "pid is only logged via debug-only record! macro")
    )]
    pid: u32,
    go: OwnedFd,
}

impl LaunchGate {
    pub fn open(self) -> std::io::Result<()> {
        let opened = write_all(&self.go, &[1]);
        match &opened {
            Ok(()) => record!("perf launch: {} opened its gate", self.pid),
            #[cfg_attr(
                not(debug_assertions),
                expect(
                    unused_variables,
                    reason = "error is only logged via debug-only record! macro"
                )
            )]
            Err(error) => record!("perf launch: {}'s gate did not open: {error}", self.pid),
        }

        opened
    }
}

const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub struct Killer(OwnedFd);

impl Killer {
    /// Requests graceful termination with `SIGTERM`, waits up to 3 seconds for
    /// the child to exit via its `pidfd`, and falls back to `SIGKILL` if it is
    /// still running.
    pub fn kill(&self) {
        self.kill_with_timeout(GRACEFUL_SHUTDOWN_TIMEOUT);
    }

    pub(super) fn kill_with_timeout(&self, timeout: Duration) {
        let termed = super::super::native::pidfd_send_signal(
            &self.0,
            super::super::signals::Signal::SIGTERM,
        );
        if termed.is_ok() && sys::wait_readable_timeout(&self.0, timeout) {
            return;
        }
        let _ = super::super::native::pidfd_send_signal(
            &self.0,
            super::super::signals::Signal::SIGKILL,
        );
    }
}

impl AsFd for Killer {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchOptions {
    pub no_address_randomization: bool,

    pub syscall_filter: Option<crate::target::syscall_types::SyscallLaunchFilter>,

    pub cpus: Option<CpuList>,
}

pub fn launch(
    mut command: Command,
    options: &EventOptions,
    launch: &LaunchOptions,
    held: impl FnOnce(u32, &Events) -> Result<(), String>,
) -> Result<Launched, LaunchError> {
    if let Some(requested) = &launch.cpus {
        validate_cpus(requested).map_err(LaunchError::Events)?;
    }
    // Keep rings across all CPUs available to microscope so a target that widens
    // its own affinity later (e.g. a runtime or nested taskset) never silently
    // loses samples. Only the CPUs it is pinned to get full rings: the rest
    // fit in the mlock budget, and what they drop is counted.
    let mut cpus = affinity_cpus(0).map_err(|error| LaunchError::Events(OpenError::Cpus(error)))?;
    let pinned = launch.cpus.as_ref().map_or(0, |pinned| {
        cpus.sort_by_key(|cpu| !pinned.as_slice().contains(cpu));
        cpus.iter()
            .take_while(|cpu| pinned.as_slice().contains(cpu))
            .count()
    });
    let full = if pinned == 0 { cpus.len() } else { pinned };
    let leased = Leased::take(options, full, cpus.len() - full);
    let (pid_read, pid_write) = pipe()?;
    let (go_read, go_write) = pipe()?;
    gate(&mut command, [&pid_write, &go_read, &go_write], launch);
    let (executing, executed) = std::sync::mpsc::channel();
    let spawner = std::thread::Builder::new()
        .name("microscope-record-child".into())
        .spawn(move || {
            let spawned = command.spawn();

            drop((pid_write, go_read));
            let child = spawned?;
            let _ = executing.send(());

            let exit = super::super::native::pidfd_open(nix::unistd::Pid::from_raw(
                i32::try_from(child.id()).unwrap_or(i32::MAX),
            ));
            if let Ok(exit) = &exit {
                sys::wait_readable(exit);
            }

            super::super::reaped::REAPED.wait_unheld(child.id());
            reap(child)
        })
        .map_err(LaunchError::Spawn)?;

    let mut pid = [0_u8; 4];
    if read_exact(&pid_read, &mut pid).is_err() {
        let error = match spawner.join() {
            Ok(Err(error)) => error,
            _ => std::io::Error::other("the program did not start"),
        };

        return Err(LaunchError::Spawn(error));
    }

    let pid = u32::from_le_bytes(pid);
    record!("perf launch: {pid} waits at its gate");

    super::super::reaped::REAPED.watch(pid);

    if let Some(requested) = &launch.cpus
        && let Err(error) = pin_pid_to_cpus(pid, requested)
    {
        record!("perf launch: pinning {pid} failed: {error}");
        drop(go_write);
        let _ = spawner.join();
        return Err(LaunchError::Events(error));
    }

    let killer = match super::super::native::pidfd_open(nix::unistd::Pid::from_raw(
        i32::try_from(pid).unwrap_or(i32::MAX),
    )) {
        Ok(descriptor) => Killer(descriptor),
        Err(error) => {
            drop(go_write);
            let _ = spawner.join();
            return Err(LaunchError::Spawn(error.into()));
        }
    };

    let events = match Events::open_leased(pid, options, leased, cpus, full) {
        Ok(events) => events,
        Err(error) => {
            record!("perf launch: closing {pid}'s gate unopened: {error}");

            drop(go_write);
            let _ = spawner.join();
            return Err(LaunchError::Events(error));
        }
    };

    if let Err(why) = held(pid, &events) {
        record!("perf launch: closing {pid}'s gate unopened: {why}");
        drop(go_write);
        let _ = spawner.join();
        return Err(LaunchError::Held(why));
    }

    Ok(Launched {
        pid,
        events,
        exit: spawner,
        killer,
        executed,
        gate: LaunchGate { pid, go: go_write },
    })
}

const REAPED_PATIENCE: Duration = Duration::from_secs(5);

fn reap(mut child: std::process::Child) -> std::io::Result<std::process::ExitStatus> {
    use std::os::unix::process::ExitStatusExt as _;
    let pid = child.id();
    match child.wait() {
        Err(error) if error.raw_os_error() == Some(libc::ECHILD) => super::super::reaped::REAPED
            .take(pid, REAPED_PATIENCE)
            .map(std::process::ExitStatus::from_raw)
            .ok_or_else(|| {
                std::io::Error::other(format!(
                    "program {pid} was reaped by a wait that left no status: {error}"
                ))
            }),
        waited => {
            super::super::reaped::REAPED.forget(pid);
            waited
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    #[error("starting the program failed: {0}")]
    Spawn(#[from] std::io::Error),

    #[error(transparent)]
    Events(OpenError),

    #[error("{0}")]
    Held(String),
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    nix::unistd::pipe2(nix::fcntl::OFlag::O_CLOEXEC).map_err(std::io::Error::from)
}

fn read_exact(fd: &OwnedFd, buffer: &mut [u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::from(fd.try_clone()?);
    std::io::Read::read_exact(&mut file, buffer)
}

fn write_all(fd: &OwnedFd, buffer: &[u8]) -> std::io::Result<()> {
    let mut file = std::fs::File::from(fd.try_clone()?);
    std::io::Write::write_all(&mut file, buffer)
}

fn gate(
    command: &mut Command,
    [pid_write, go_read, go_write]: [&OwnedFd; 3],
    launch: &LaunchOptions,
) {
    let filter = launch.syscall_filter.as_ref().map(|spec| {
        super::super::syscalls::seccomp::filter_with_fd(&spec.calls, spec.single_fd)
            .into_iter()
            .map(Into::into)
            .collect()
    });
    super::super::sys::before_exec(
        command,
        super::super::sys::BeforeExec {
            dies_with_parent: true,
            fixed_addresses: launch.no_address_randomization,
            gate: Some(super::super::sys::Gate {
                pid: pid_write.as_raw_fd(),
                go_read: go_read.as_raw_fd(),
                go_write: go_write.as_raw_fd(),
            }),
            filter,
            ..Default::default()
        },
    );
}

#[must_use]
pub fn own_vdso() -> Option<(Vec<u8>, u64)> {
    crate::backend::own_vdso()
}

pub(super) use crate::target::perf_types::Mapped;

#[must_use]
pub fn identify(mmap: &decode::Mmap<'_>) -> Option<(PathBuf, crate::LoadBias)> {
    use std::os::unix::ffi::OsStrExt;
    if !mmap.executable || !mmap.path.starts_with(b"/") || jit::is_anonymous_code(mmap) {
        return None;
    }

    let deleted = mmap.path.strip_suffix(b" (deleted)");
    let path = std::path::Path::new(std::ffi::OsStr::from_bytes(deleted.unwrap_or(mmap.path)));
    let pid = mmap.pid;
    let mut candidates = Vec::with_capacity(4);
    if deleted.is_none() {
        candidates.push(path.to_owned());
        let relative = path.strip_prefix("/").unwrap_or(path);
        candidates.push(PathBuf::from(format!("/proc/{pid}/root")).join(relative));
    }

    let end = mmap.start.saturating_add(mmap.length);
    candidates.push(PathBuf::from(format!(
        "/proc/{pid}/map_files/{:x}-{end:x}",
        mmap.start
    )));
    candidates.push(PathBuf::from(format!("/proc/{pid}/exe")));
    let inode = mmap.inode?;

    candidates.into_iter().find_map(|candidate| {
        identify_mapped_module(&ModuleMapping {
            path: candidate,
            inode,
            start: mmap.start,
            file_offset: mmap.file_offset,
            deleted: false,
            executable: true,
        })
    })
}

pub(super) fn read_maps_bytes_in(proc_pid: &std::path::Path) -> std::io::Result<Vec<u8>> {
    crate::backend::linux::modules::read_proc_maps_bytes_in(proc_pid)
}

pub fn mappings(pid: u32) -> std::io::Result<Vec<Mapped>> {
    let maps = read_maps_bytes_in(std::path::Path::new(&format!("/proc/{pid}")))?;
    Ok(crate::process_atlas::maps::parse_maps_lines(&maps)
        .filter_map(Result::ok)
        .filter(|entry| entry.executable)
        .map(|entry| Mapped {
            start: entry.start,
            end: entry.end,
            file_offset: entry.file_offset,
            inode: entry.inode,
            executable: entry.executable,
            writable: entry.writable,
            path: if entry.path.is_empty() {
                b"//anon".to_vec()
            } else {
                entry.path.to_vec()
            },
        })
        .collect())
}

pub fn mapping_at(pid: u32, address: u64) -> std::io::Result<Option<Mapped>> {
    Ok(mappings_at(pid, &[address])?.pop())
}

/// The executable mappings that hold any of `addresses`, each once. Kernels
/// before 6.11 lack `PROCMAP_QUERY`, so there it reads the maps once for all.
pub fn mappings_at(pid: u32, addresses: &[u64]) -> std::io::Result<Vec<Mapped>> {
    let maps = std::fs::File::open(format!("/proc/{pid}/maps"))?;
    let mut listed: Option<Vec<Mapped>> = None;
    let mut found: Vec<Mapped> = Vec::new();

    for &address in addresses {
        let holds = |mapped: &Mapped| (mapped.start..mapped.end).contains(&address);
        if found.iter().any(holds) {
            continue;
        }

        if listed.is_none() {
            match sys::executable_vma(&maps, address) {
                Ok(vma) => {
                    found.extend(vma.map(|vma| Mapped {
                        start: vma.start,
                        end: vma.end,
                        file_offset: vma.offset,
                        inode: vma.inode,
                        executable: true,
                        writable: vma.writable,
                        path: if vma.name.is_empty() {
                            b"//anon".to_vec()
                        } else {
                            vma.name
                        },
                    }));
                    continue;
                }
                Err(error) if error.raw_os_error() == Some(nix::libc::ENOTTY) => {
                    listed = Some(mappings(pid)?);
                }
                Err(error) => return Err(error),
            }
        }

        let all = listed.as_deref().unwrap_or_default();
        let after = all.partition_point(|mapped| mapped.start <= address);
        found.extend(
            after
                .checked_sub(1)
                .and_then(|index| all.get(index))
                .filter(|mapped| holds(mapped))
                .cloned(),
        );
    }

    Ok(found)
}

pub fn copy_of<K: Copy>(
    pid: u32,
    range: &std::ops::Range<u64>,
    sources: &[crate::unwind::code_copies::Source<'_, K>],
) -> Option<crate::unwind::code_copies::Proven<K, ()>> {
    use crate::unwind::code_copies::{PROBE, compare_bytes, prove};

    const CHUNK: usize = 256 * 1024;

    let mut read = |address: u64, length: usize| {
        let mut bytes = vec![0; length];
        let read = read_memory(pid, address, &mut bytes).ok()?;
        bytes.truncate(read);
        Some(bytes)
    };
    let mut probe = |address| {
        let mut bytes = [0; PROBE];
        (read_memory(pid, address, &mut bytes).ok()? == PROBE).then_some(bytes)
    };
    let mut compare =
        |source, copy, limit| (compare_bytes(&mut read, source, copy, limit, CHUNK), ());
    prove(range, sources, &mut probe, &mut compare)
}

#[must_use]
pub fn stored_code(
    pid: u32,
    info: &crate::debug_info::DebugInfo,
    loaded: crate::LoadedModule,
    mapped: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    stored_code_of(&code_keepers(info), pid, loaded, mapped)
}

#[must_use]
pub fn code_keepers(
    info: &crate::debug_info::DebugInfo,
) -> Vec<std::sync::Arc<dyn crate::runtime_model::RuntimeModel>> {
    use crate::runtime_model::RuntimeImage;

    let image: std::sync::Arc<dyn RuntimeImage + Send + Sync> =
        std::sync::Arc::clone(&info.image) as _;
    if microscope_lang_node::runtime_from_runtime_image(image.as_ref()).is_none() {
        return Vec::new();
    }
    crate::runtime_extensions::detect_runtimes(&image)
        .into_iter()
        .flatten()
        .collect()
}

pub fn stored_code_of(
    keepers: &[std::sync::Arc<dyn crate::runtime_model::RuntimeModel>],
    pid: u32,
    loaded: crate::LoadedModule,
    mapped: std::ops::Range<u64>,
) -> Vec<(crate::ImageAddress, crate::ImageAddress)> {
    crate::process_atlas::ProcessAccess::from_pid(pid).stored_code_of(keepers, loaded, mapped)
}

pub fn read_memory(pid: u32, address: u64, buffer: &mut [u8]) -> std::io::Result<usize> {
    let remote = [nix::sys::uio::RemoteIoVec {
        base: usize::try_from(address).map_err(std::io::Error::other)?,
        len: buffer.len(),
    }];
    let mut local = [std::io::IoSliceMut::new(buffer)];
    nix::sys::uio::process_vm_readv(
        nix::unistd::Pid::from_raw(pid.cast_signed()),
        &mut local,
        &remote,
    )
    .map_err(std::io::Error::from)
}

pub fn read_memory_each(pid: u32, reads: &mut [(crate::VirtualAddress, &mut [u8])]) -> Vec<bool> {
    const MOST: usize = 1024;
    let mut filled = vec![false; reads.len()];
    let mut next = 0;
    while next < reads.len() {
        let end = reads.len().min(next + MOST);
        #[expect(clippy::indexing_slicing, reason = "next < end <= reads.len()")]
        let batch = &mut reads[next..end];
        let remote: Option<Vec<nix::sys::uio::RemoteIoVec>> = batch
            .iter()
            .map(|(address, bytes)| {
                Some(nix::sys::uio::RemoteIoVec {
                    base: usize::try_from(address.get()).ok()?,
                    len: bytes.len(),
                })
            })
            .collect();
        let Some(remote) = remote else {
            break;
        };
        let mut local: Vec<std::io::IoSliceMut<'_>> = batch
            .iter_mut()
            .map(|(_, bytes)| std::io::IoSliceMut::new(bytes))
            .collect();
        let mut left = match nix::sys::uio::process_vm_readv(
            nix::unistd::Pid::from_raw(pid.cast_signed()),
            &mut local,
            &remote,
        ) {
            Ok(read) => read,
            Err(nix::errno::Errno::EFAULT) => 0,
            Err(_) => break,
        };
        drop(local);
        let mut whole = 0;
        for (_, bytes) in batch.iter() {
            if left < bytes.len() {
                break;
            }
            left -= bytes.len();
            whole += 1;
        }
        for slot in filled.iter_mut().skip(next).take(whole) {
            *slot = true;
        }
        next += whole;
        if next < end {
            next += 1;
        }
    }
    filled
}

pub fn write_memory(pid: u32, address: u64, bytes: &[u8]) -> std::io::Result<()> {
    let remote = [nix::sys::uio::RemoteIoVec {
        base: usize::try_from(address).map_err(std::io::Error::other)?,
        len: bytes.len(),
    }];
    let written = nix::sys::uio::process_vm_writev(
        nix::unistd::Pid::from_raw(pid.cast_signed()),
        &[std::io::IoSlice::new(bytes)],
        &remote,
    )?;
    if written == bytes.len() {
        Ok(())
    } else {
        Err(std::io::Error::from(std::io::ErrorKind::WriteZero))
    }
}

#[must_use]
pub fn tsc_is_the_clock() -> bool {
    std::fs::read_to_string("/sys/devices/system/clocksource/clocksource0/current_clocksource")
        .is_ok_and(|source| source.trim() == "tsc")
}

#[must_use]
pub fn tsc_anchor() -> (u64, u64) {
    let monotonic = || {
        nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).map_or(0, |time| {
            u64::try_from(time.tv_sec()).unwrap_or(0) * 1_000_000_000
                + u64::try_from(time.tv_nsec()).unwrap_or(0)
        })
    };

    let mut best = (u64::MAX, 0, 0);

    for _ in 0..4 {
        let before = monotonic();
        let tsc = sys::tsc();
        let after = monotonic();
        let width = after.saturating_sub(before);
        if width < best.0 {
            best = (width, tsc, before + width / 2);
        }
    }

    (best.1, best.2)
}
