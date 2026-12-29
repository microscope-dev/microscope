pub use crate::target::perf_decode as decode;
pub mod jit;
mod lease;
mod precision;
pub mod sys;

pub use crate::target::perf_types::{
    Blocks, Counts, CpuList, Mapped, PmuCounts, PreciseLevel, RegistersAt, SHORT_STACK_BYTES,
    SamplingPrecision, TopDown, is_anonymous, is_vdso,
};
pub use precision::{is_hardware_fallback_error, registers_at};
pub use sys::max_sample_rate;

use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use nix::libc;

mod pmu;
mod target;
pub use pmu::{PmuCounters, Source};
#[cfg(test)]
use pmu::{compute_amd_backend_l2, compute_intel_backend_l2};
#[cfg(test)]
use target::read_maps_bytes_in;
pub use target::{
    Attached, AttachedMany, Killer, LaunchError, LaunchGate, LaunchOptions, Launched, ProcessWatch,
    affinity_cpus, attach, attach_many, attach_many_with_bpf, attach_with_bpf, can_sample_kernel,
    code_keepers, copy_of, descendants, descendants_except, held_program_bias, identify, launch,
    mapping_at, mappings, mappings_at, online_cpus, own_vdso, probe_hardware_cycles, program_bias,
    read_memory, read_memory_each, stored_code, stored_code_of, tsc_anchor, tsc_is_the_clock,
    unrandomized_bias, write_memory,
};
use target::{
    Leased, OpenedRings, READER_TICK, StopReader, affinity_cpus_many, attr, collection_buffer,
    into_rings, into_rings_with_precision, into_rings_with_precision_bpf,
    open_rings_with_precision, open_rings_with_precision_bpf, raise_descriptor_limit, reader_wait,
    sideband_attr, source_attr, threads,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventOptions {
    pub source: Source,

    /// Optional additional sampling sources multiplexed into the same per-CPU
    /// rings (indexed 1, 2, ... in recorded `sample_events`).
    pub extra_sources: Vec<Source>,

    pub stack_bytes: u32,

    /// Whether a BPF program copies the stacks, so that perf need not.
    pub bpf_stacks: bool,

    pub kernel: bool,

    pub ring_pages: usize,

    pub switches: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(
        "the kernel does not let this user sample the program (perf_event_paranoid is {paranoid}): {error}\n  \
         Grant profiling capabilities once:\n    \
         {}\n  \
         Add cap_sys_ptrace if attaching to another user's process or using --snapshots.\n  \
         Or lower kernel.perf_event_paranoid, or run in a unit with AmbientCapabilities=CAP_BPF CAP_PERFMON.",
        super::syscalls::bpf::setcap_command()
    )]
    Denied {
        paranoid: String,
        error: std::io::Error,
    },

    #[error("opening a perf event on CPU {cpu} failed: {error}")]
    Event { cpu: u32, error: std::io::Error },

    #[error(
        "hardware PMU counter is unavailable on this host/VM (try --event cpu-clock or --event page-faults): {error}"
    )]
    HardwareUnavailable { error: std::io::Error },

    #[error("mapping a perf ring failed: {0}")]
    Ring(std::io::Error),

    #[error(
        "this user's memory for perf rings is in use: {pages} pages per CPU, the fewest that hold two samples, do not fit"
    )]
    RingBudget { pages: usize },

    #[error("creating the perf reader's wakeup failed: {0}")]
    Handoff(std::io::Error),

    #[error("reading the online CPUs failed: {0}")]
    Cpus(std::io::Error),

    #[error("invalid --cpu selection: {0}")]
    CpuRequest(String),

    #[error("pinning the target to CPUs {cpus} failed: {error}")]
    Pin { cpus: String, error: std::io::Error },

    #[error("the process cannot be read: {0}")]
    NoProcess(std::io::Error),

    #[error(
        "sampling {threads} threads on {cpus} CPUs takes {events} events, more than the budget of {budget}"
    )]
    TooManyEvents {
        threads: usize,
        cpus: usize,
        events: usize,
        budget: usize,
    },
}

#[derive(Debug)]
pub struct Events {
    rings: Vec<sys::Ring>,
    pages: usize,

    buffered: Option<Mutex<Queue>>,

    pause_on_full: bool,

    queue_bytes: usize,

    shortened: AtomicU64,

    reader_wait: Duration,
    reader_cpu: AtomicU64,
    handed: OwnedFd,

    cpus: Vec<u32>,

    followers: Vec<OwnedFd>,

    extra_samplers: Vec<OwnedFd>,

    first_stacks: Vec<OwnedFd>,

    first_stacks_armed: AtomicBool,

    total_cycles: Vec<OwnedFd>,

    stat_cpu: Option<(StatCpuRole, Mutex<pmu::ProcCpuTracker>)>,

    event_ids: Vec<(u64, u32)>,

    raw_ids: Vec<u64>,

    no_period_ids: Vec<u64>,

    /// The events that carry what BPF writes.
    output_ids: std::sync::OnceLock<Vec<u64>>,

    unsent: std::sync::OnceLock<super::bpf::sampler::Unsent>,

    precisions: Vec<SamplingPrecision>,

    sideband: Vec<OwnedFd>,

    gate: Mutex<Gate>,

    /// How long the program ran before sampling started, in nanoseconds.
    ran_before: AtomicU64,

    /// Whether `PERF_EVENT_IOC_SET_BPF` was already attached as each fd opened.
    bpf_attached: bool,

    _lease: lease::Lease,
}

/// Number of initial breakpoint hits sampled with period 1 via `PERF_EVENT_IOC_REFRESH`
/// so `--function` always captures caller stacks even when a function is called fewer
/// times than `function_period` (e.g. 500 calls with default period 1024).
const FIRST_BREAKPOINT_STACKS: i32 = 32;

const QUEUE_BYTES: usize = 64 * 1024 * 1024;

const BLOCK_BYTES: usize = 4 * 1024 * 1024;

const FREE_BLOCKS: usize = QUEUE_BYTES / BLOCK_BYTES;

#[derive(Debug, Default)]
struct Queue {
    blocks: Vec<Vec<u8>>,

    bytes: usize,

    free: Vec<Vec<u8>>,
}

impl Queue {
    #[expect(
        clippy::indexing_slicing,
        reason = "a block is pushed when there is none, so the last exists"
    )]
    fn room(&mut self, room: usize, block: usize) -> &mut Vec<u8> {
        debug_assert!(room <= block, "{room} bytes do not fit a block of {block}");
        if self
            .blocks
            .last()
            .is_none_or(|last| last.capacity() - last.len() < room)
        {
            let mut next = self.free.pop().unwrap_or_default();
            next.clear();
            next.reserve(block);
            self.blocks.push(next);
        }

        let last = self.blocks.len() - 1;
        &mut self.blocks[last]
    }

    fn drain_ring(&mut self, ring: &sys::Ring, room: usize, block: usize) {
        let into = self.room(room, block);
        let (at, capacity) = (into.as_ptr(), into.capacity());
        let drained = ring.drain(into);
        debug_assert!(
            into.as_ptr() == at && into.capacity() == capacity,
            "a block grew, so its records were copied again"
        );
        self.bytes += drained;
    }

    fn take_back(&mut self, emptied: &mut Vec<crate::target::sample_event::SampleBlock>) {
        for block in emptied.drain(..) {
            if let crate::target::sample_event::SampleBlock::PerfBytes(mut bytes) = block
                && self.free.len() < FREE_BLOCKS
            {
                bytes.clear();
                self.free.push(bytes);
            }
        }
    }

    fn hand_on(&mut self, filled: &mut Vec<crate::target::sample_event::SampleBlock>) -> usize {
        for block in self.blocks.drain(..) {
            if block.is_empty() {
                self.free.push(block);
            } else {
                filled.push(crate::target::sample_event::SampleBlock::PerfBytes(block));
            }
        }
        std::mem::take(&mut self.bytes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    Snapshot,

    Behind,

    Ended,

    Budget,
}

/// Bitmask of active pause reasons (`Hold`); sampling stays disabled until all holders release.
///
/// Tracks `[start, end]` intervals while `Hold::Behind` is set so profile analysis can account
/// for backpressure pauses.
#[derive(Debug, Default)]
struct Gate {
    held: u8,

    behind: Option<u64>,
    spans: Vec<(u64, u64)>,

    /// Whether sampling was ever off before it ended.
    paused: bool,
}

impl Gate {
    fn hold(&mut self, who: Hold, held: bool, now: u64) -> Option<bool> {
        debug_assert_ne!(self.holds(who), held, "{who:?} held or let go twice");
        debug_assert!(
            held || who != Hold::Ended,
            "sampling resumed after it ended"
        );

        let was = self.held == 0;
        self.held ^= 1 << who as u8;
        self.paused |= was && who != Hold::Ended;
        if who == Hold::Behind {
            if held {
                self.behind = Some(now);
            } else if let Some(since) = self.behind.take() {
                self.spans.push((since, now));
            }
        }

        let on = self.held == 0;
        (on != was).then_some(on)
    }

    const fn holds(&self, who: Hold) -> bool {
        self.held & 1 << who as u8 != 0
    }

    fn take_spans(&mut self, until: Option<u64>) -> Vec<(u64, u64)> {
        if let Some(until) = until
            && let Some(since) = self.behind.take()
        {
            self.spans.push((since, until.max(since)));
        }

        std::mem::take(&mut self.spans)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pass {
    Wait,

    Drain { behind: bool, shorten: bool },
}

impl Pass {
    const fn of(queued: usize, limit: usize, pause_on_full: bool, shortens: bool) -> Self {
        let full = queued >= limit;
        if full && !pause_on_full {
            return Self::Wait;
        }

        Self::Drain {
            behind: full,
            shorten: shortens && queued >= limit / 4 * 3,
        }
    }
}

pub const OUTPUT_SAMPLE_TYPE: u64 = sys::sample::IDENTIFIER
    | sys::sample::TID
    | sys::sample::TIME
    | sys::sample::CPU
    | sys::sample::RAW;

#[derive(Debug)]
pub struct Output {
    pub cpu: u32,
    pub fd: OwnedFd,
    pub id: u64,
}

const fn max_sample_bytes(stack_bytes: u32) -> usize {
    const FIXED: usize = 8 * 8;
    const CHAIN: usize = 8 * (1 + 127 + 8);
    const RAW_IBS: usize = 4 + 76;
    const REGISTERS: usize = 8 * (1 + decode::REGISTERS.count_ones() as usize);
    FIXED + CHAIN + RAW_IBS + REGISTERS + 16 + stack_bytes as usize
}

fn min_pages(stack_bytes: u32) -> usize {
    (2 * max_sample_bytes(stack_bytes))
        .div_ceil(sys::page_size())
        .next_power_of_two()
}

impl Events {
    pub fn open(pid: u32, options: &EventOptions) -> Result<Self, OpenError> {
        let cpus = affinity_cpus(pid).map_err(OpenError::Cpus)?;
        let leased = Leased::take(options, cpus.len(), 0);
        let full = cpus.len();
        Self::open_leased(pid, options, leased, cpus, full)
    }

    /// Opens a ring on each of `cpus`; only the first `full` get the leased pages.
    fn open_leased(
        pid: u32,
        options: &EventOptions,
        leased: Leased,
        cpus: Vec<u32>,
        full: usize,
    ) -> Result<Self, OpenError> {
        let start = sys::flag::DISABLED | sys::flag::ENABLE_ON_EXEC;
        let pid = i32::try_from(pid).map_err(|_| OpenError::Cpus(std::io::Error::other("pid")))?;
        let base_attr = attr(options, start, true);
        let OpenedRings {
            precision: primary_precision,
            rings,
            pages,
            lease,
            ..
        } = open_rings_with_precision(base_attr, pid, &cpus, full, options, leased)?;
        let sideband = match sideband_attr(options, start, true) {
            Some(attr) => into_rings(&attr, pid, &cpus, &rings)?,
            None => Vec::new(),
        };
        let mut precisions = Vec::with_capacity(1 + options.extra_sources.len());
        precisions.push(primary_precision);
        let mut raw_ids = Vec::new();
        if primary_precision == SamplingPrecision::AmdIbs {
            for ring in &rings {
                if let Ok(id) = sys::id(ring.fd()) {
                    raw_ids.push(id);
                }
            }
        }
        let mut extra_samplers = Vec::new();
        let mut event_ids = Vec::new();
        let mut no_period_ids = Vec::new();
        for (idx, &extra) in options.extra_sources.iter().enumerate() {
            let extra_base = source_attr(extra, options, start, true);
            let omits_period = (extra_base.sample_type & sys::sample::PERIOD) == 0;
            let (_, extra_precision, fds) =
                into_rings_with_precision(extra_base, pid, &cpus, &rings)?;
            precisions.push(extra_precision);
            let event_index = u32::try_from(idx + 1).unwrap_or(u32::MAX);
            for fd in &fds {
                if let Ok(id) = sys::id(fd) {
                    event_ids.push((id, event_index));
                    if extra_precision == SamplingPrecision::AmdIbs {
                        raw_ids.push(id);
                    }
                    if omits_period {
                        no_period_ids.push(id);
                    }
                }
            }
            extra_samplers.extend(fds);
        }
        let first_stacks = open_first_stacks(pid, options, &cpus, &rings, &mut event_ids);
        let (total_cycles, stat_cpu) = open_user_accounting(pid, options, start);
        record!(
            "perf events for {pid}: {} CPUs, {pages} pages each",
            rings.len()
        );

        Ok(Self {
            rings,
            pages,
            buffered: collection_buffer(options),
            pause_on_full: matches!(options.source, Source::Clock { .. }),
            queue_bytes: QUEUE_BYTES,
            shortened: AtomicU64::new(0),
            reader_wait: reader_wait(options),
            reader_cpu: AtomicU64::new(0),
            handed: sys::handoff().map_err(OpenError::Handoff)?,
            cpus,
            followers: Vec::new(),
            extra_samplers,
            first_stacks,
            first_stacks_armed: AtomicBool::new(true),
            total_cycles,
            stat_cpu,
            event_ids,
            raw_ids,
            no_period_ids,
            output_ids: std::sync::OnceLock::new(),
            unsent: std::sync::OnceLock::new(),
            precisions,
            sideband,
            gate: Mutex::default(),
            ran_before: AtomicU64::new(0),
            bpf_attached: false,
            _lease: lease,
        })
    }

    pub fn attach(pid: u32, options: &EventOptions, budget: usize) -> Result<Self, OpenError> {
        let cpus = affinity_cpus(pid).map_err(OpenError::Cpus)?;
        Self::attach_on(pid, options, budget, &cpus)
    }

    pub fn attach_many(
        pids: &[u32],
        inherit: bool,
        options: &EventOptions,
        budget: usize,
    ) -> Result<Self, OpenError> {
        let cpus = affinity_cpus_many(pids).map_err(OpenError::Cpus)?;
        Self::attach_starting(pids, inherit, options, budget, &cpus, 0, None)
    }

    fn attach_held_bpf(
        pid: u32,
        options: &EventOptions,
        budget: usize,
        bpf: Option<BorrowedFd<'_>>,
    ) -> Result<Self, OpenError> {
        let cpus = affinity_cpus(pid).map_err(OpenError::Cpus)?;
        Self::attach_starting(
            &[pid],
            true,
            options,
            budget,
            &cpus,
            sys::flag::DISABLED,
            bpf,
        )
    }

    fn attach_many_held_bpf(
        pids: &[u32],
        inherit: bool,
        options: &EventOptions,
        budget: usize,
        bpf: Option<BorrowedFd<'_>>,
    ) -> Result<Self, OpenError> {
        let cpus = affinity_cpus_many(pids).map_err(OpenError::Cpus)?;
        Self::attach_starting(
            pids,
            inherit,
            options,
            budget,
            &cpus,
            sys::flag::DISABLED,
            bpf,
        )
    }

    pub fn attach_on(
        pid: u32,
        options: &EventOptions,
        budget: usize,
        cpus: &[u32],
    ) -> Result<Self, OpenError> {
        Self::attach_starting(&[pid], true, options, budget, cpus, 0, None)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "loops over /proc thread discovery to attach primary, sideband, and extra sampling events"
    )]
    fn attach_starting(
        pids: &[u32],
        follow_descendants: bool,
        options: &EventOptions,
        budget: usize,
        cpus: &[u32],
        start: u64,
        bpf: Option<BorrowedFd<'_>>,
    ) -> Result<Self, OpenError> {
        raise_descriptor_limit();
        let base_attr = attr(options, start, follow_descendants);
        let mut attr = base_attr;
        let sideband = sideband_attr(options, 0, follow_descendants);
        let mut extra_attrs: Vec<(u32, sys::Attr)> = options
            .extra_sources
            .iter()
            .enumerate()
            .map(|(idx, &extra)| {
                (
                    u32::try_from(idx + 1).unwrap_or(u32::MAX),
                    source_attr(extra, options, start, follow_descendants),
                )
            })
            .collect();
        let per_thread = cpus.len() * (1 + usize::from(sideband.is_some()) + extra_attrs.len());
        let mut opened = std::collections::BTreeSet::new();
        let mut owner = None;

        // Re-scan `/proc` until a full pass finds no new threads or descendants, since new tasks
        // can spawn before `INHERIT` takes effect on already-attached threads.
        loop {
            let mut all_threads = Vec::new();
            let mut last_err = None;
            let mut any_ok = false;
            for &pid in pids {
                match threads(pid) {
                    Ok(ts) => {
                        any_ok = true;
                        all_threads.extend(ts);
                    }
                    Err(error) => last_err = Some(error),
                }
                if follow_descendants {
                    for child in descendants(pid) {
                        all_threads.extend(self::threads(child).unwrap_or_default());
                    }
                }
            }
            if !any_ok && opened.is_empty() {
                return Err(OpenError::NoProcess(
                    last_err.unwrap_or_else(|| std::io::Error::from_raw_os_error(libc::ESRCH)),
                ));
            }
            let new: Vec<u32> = all_threads
                .into_iter()
                .filter(|tid| !opened.contains(tid))
                .collect();
            if new.is_empty() {
                break;
            }

            let threads = opened.len() + new.len();
            if threads * per_thread > budget {
                return Err(OpenError::TooManyEvents {
                    threads,
                    cpus: cpus.len(),
                    events: threads * per_thread,
                    budget,
                });
            }

            for tid in new {
                opened.insert(tid);
                let thread = i32::try_from(tid).unwrap_or(i32::MAX);

                let Some(events) = owner.as_mut() else {
                    let leased = Leased::take(options, cpus.len(), 0);
                    match open_rings_with_precision_bpf(
                        base_attr,
                        thread,
                        cpus,
                        cpus.len(),
                        options,
                        leased,
                        bpf,
                    ) {
                        Ok(OpenedRings {
                            attr: negotiated,
                            precision: primary_precision,
                            rings,
                            pages,
                            watermark,
                            lease,
                        }) => {
                            attr = negotiated;
                            attr.wakeup_watermark = watermark;
                            let sideband = match &sideband {
                                Some(sideband) => into_rings(sideband, thread, cpus, &rings)?,
                                None => Vec::new(),
                            };
                            let mut precisions = Vec::with_capacity(1 + extra_attrs.len());
                            precisions.push(primary_precision);
                            let mut raw_ids = Vec::new();
                            if primary_precision == SamplingPrecision::AmdIbs {
                                for ring in &rings {
                                    if let Ok(id) = sys::id(ring.fd()) {
                                        raw_ids.push(id);
                                    }
                                }
                            }
                            let mut extra_samplers = Vec::new();
                            let mut event_ids = Vec::new();
                            let mut no_period_ids = Vec::new();
                            for (event_index, extra_attr) in &mut extra_attrs {
                                let (negotiated_extra, extra_precision, fds) =
                                    into_rings_with_precision_bpf(
                                        *extra_attr,
                                        thread,
                                        cpus,
                                        &rings,
                                        bpf,
                                    )?;
                                *extra_attr = negotiated_extra;
                                let omits_period =
                                    (extra_attr.sample_type & sys::sample::PERIOD) == 0;
                                precisions.push(extra_precision);
                                for fd in &fds {
                                    if let Ok(id) = sys::id(fd) {
                                        event_ids.push((id, *event_index));
                                        if extra_precision == SamplingPrecision::AmdIbs {
                                            raw_ids.push(id);
                                        }
                                        if omits_period {
                                            no_period_ids.push(id);
                                        }
                                    }
                                }
                                extra_samplers.extend(fds);
                            }
                            let mut first_stacks = Vec::new();
                            let armed_now = (start & sys::flag::DISABLED) == 0;
                            if let Source::Breakpoint { address, period } = options.source
                                && period > 1
                            {
                                let mut first_attr = source_attr(
                                    Source::Breakpoint { address, period: 1 },
                                    options,
                                    sys::flag::DISABLED,
                                    false,
                                );
                                first_attr.flags &=
                                    !(sys::flag::INHERIT | sys::flag::INHERIT_THREAD);
                                if let Ok(fds) = target::into_rings_with_bpf(
                                    &first_attr,
                                    thread,
                                    cpus,
                                    &rings,
                                    bpf,
                                ) {
                                    for fd in &fds {
                                        if let Ok(id) = sys::id(fd) {
                                            event_ids.push((id, 0));
                                        }
                                        if armed_now {
                                            let _ = sys::refresh(fd, FIRST_BREAKPOINT_STACKS);
                                        }
                                    }
                                    first_stacks = fds;
                                }
                            }
                            let mut total_cycles = Vec::new();
                            if is_user_cycles(options)
                                && let Some(fd) = pmu::open_total_cycles_counter(tid, start)
                            {
                                total_cycles.push(fd);
                            }
                            owner = Some(Self {
                                rings,
                                pages,
                                buffered: collection_buffer(options),
                                pause_on_full: matches!(options.source, Source::Clock { .. }),
                                queue_bytes: QUEUE_BYTES,
                                shortened: AtomicU64::new(0),
                                reader_wait: reader_wait(options),
                                reader_cpu: AtomicU64::new(0),
                                handed: sys::handoff().map_err(OpenError::Handoff)?,
                                cpus: cpus.to_vec(),
                                followers: Vec::new(),
                                extra_samplers,
                                first_stacks,
                                first_stacks_armed: AtomicBool::new(armed_now),
                                total_cycles,
                                stat_cpu: None,
                                event_ids,
                                raw_ids,
                                no_period_ids,
                                output_ids: std::sync::OnceLock::new(),
                                unsent: std::sync::OnceLock::new(),
                                precisions,
                                sideband,
                                gate: Mutex::default(),
                                ran_before: AtomicU64::new(0),
                                bpf_attached: bpf.is_some(),
                                _lease: lease,
                            });
                        }

                        Err(OpenError::Event { error, .. })
                            if error.raw_os_error() == Some(libc::ESRCH) => {}
                        Err(error) => return Err(error),
                    }

                    continue;
                };

                events.follow(&attr, sideband.as_ref(), &extra_attrs, thread, cpus, bpf)?;
                if is_user_cycles(options)
                    && let Some(fd) = pmu::open_total_cycles_counter(tid, start)
                {
                    events.total_cycles.push(fd);
                }
            }
        }

        let mut events = owner
            .ok_or_else(|| OpenError::NoProcess(std::io::Error::from_raw_os_error(libc::ESRCH)))?;
        if is_user_cycles(options) && events.total_cycles.is_empty() {
            events.stat_cpu = Some((
                StatCpuRole::CyclesTotal,
                Mutex::new(pmu::ProcCpuTracker::attach(pids)),
            ));
        } else if is_user_clock(options) {
            events.stat_cpu = Some((
                StatCpuRole::ClockKernelCap,
                Mutex::new(pmu::ProcCpuTracker::attach(pids)),
            ));
        }
        record!(
            "perf attach to {:?}: {} threads, {} CPUs, {} pages each",
            pids,
            opened.len(),
            cpus.len(),
            events.pages
        );

        Ok(events)
    }

    fn follow(
        &mut self,
        attr: &sys::Attr,
        sideband: Option<&sys::Attr>,
        extra_attrs: &[(u32, sys::Attr)],
        thread: i32,
        cpus: &[u32],
        bpf: Option<BorrowedFd<'_>>,
    ) -> Result<(), OpenError> {
        for (ring, &cpu) in self.rings.iter().zip(cpus) {
            for (attr, fds, attach_bpf) in [
                (Some(attr), &mut self.followers, true),
                (sideband, &mut self.sideband, false),
            ] {
                let Some(attr) = attr else {
                    continue;
                };
                let fd = match sys::open(attr, thread, i32::try_from(cpu).unwrap_or(i32::MAX)) {
                    Ok(fd) => fd,
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(()),
                    Err(error) => return Err(OpenError::Event { cpu, error }),
                };
                if attach_bpf && let Some(prog) = bpf {
                    sys::set_bpf(&fd, prog).map_err(|error| OpenError::Event { cpu, error })?;
                }

                sys::set_output(&fd, ring.fd()).map_err(|error| OpenError::Event { cpu, error })?;
                if (attr.sample_type & sys::sample::RAW) != 0
                    && let Ok(id) = sys::id(&fd)
                {
                    self.raw_ids.push(id);
                }
                fds.push(fd);
            }
            for &(event_index, ref extra_attr) in extra_attrs {
                let fd = match sys::open(extra_attr, thread, i32::try_from(cpu).unwrap_or(i32::MAX))
                {
                    Ok(fd) => fd,
                    Err(error) if error.raw_os_error() == Some(libc::ESRCH) => return Ok(()),
                    Err(error) => return Err(OpenError::Event { cpu, error }),
                };
                if let Some(prog) = bpf {
                    sys::set_bpf(&fd, prog).map_err(|error| OpenError::Event { cpu, error })?;
                }
                sys::set_output(&fd, ring.fd()).map_err(|error| OpenError::Event { cpu, error })?;
                if let Ok(id) = sys::id(&fd) {
                    self.event_ids.push((id, event_index));
                    if (extra_attr.sample_type & sys::sample::RAW) != 0 {
                        self.raw_ids.push(id);
                    }
                    if (extra_attr.sample_type & sys::sample::PERIOD) == 0 {
                        self.no_period_ids.push(id);
                    }
                }
                self.extra_samplers.push(fd);
            }
        }

        Ok(())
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

    pub const fn pages(&self) -> usize {
        self.pages
    }

    #[cfg(test)]
    pub const fn ring_count(&self) -> usize {
        self.rings.len()
    }

    pub fn run_program(&self, program: std::os::fd::BorrowedFd<'_>) -> std::io::Result<()> {
        if self.bpf_attached {
            return Ok(());
        }
        for fd in self
            .rings
            .iter()
            .map(sys::Ring::fd)
            .chain(&self.followers)
            .chain(&self.extra_samplers)
            .chain(&self.first_stacks)
        {
            sys::set_bpf(fd, program)?;
        }

        Ok(())
    }

    pub fn outputs(&self) -> Result<Vec<Output>, OpenError> {
        let attr = sys::Attr {
            size: sys::ATTR_SIZE,
            kind: sys::TYPE_SOFTWARE,
            config: sys::COUNT_SW_BPF_OUTPUT,
            sample_period: 1,
            sample_type: OUTPUT_SAMPLE_TYPE,
            flags: sys::flag::USE_CLOCKID,
            clockid: libc::CLOCK_MONOTONIC,
            ..sys::Attr::default()
        };

        let outputs: Vec<Output> = self
            .rings
            .iter()
            .zip(&self.cpus)
            .map(|(ring, &cpu)| {
                let failed = |error| OpenError::Event { cpu, error };
                let fd =
                    sys::open(&attr, -1, i32::try_from(cpu).unwrap_or(i32::MAX)).map_err(failed)?;
                sys::set_output(&fd, ring.fd()).map_err(failed)?;
                let id = sys::id(&fd).map_err(failed)?;

                Ok(Output { cpu, fd, id })
            })
            .collect::<Result<_, OpenError>>()?;
        let ids = outputs.iter().map(|output| output.id).collect();
        debug_assert!(
            self.output_ids.get().is_none(),
            "one program writes to a ring"
        );
        self.output_ids.get_or_init(|| ids);
        Ok(outputs)
    }

    /// Counts what BPF had no room to write as lost or shortened.
    pub fn count_unsent(&self, unsent: super::bpf::sampler::Unsent) {
        self.unsent.get_or_init(|| unsent);
    }

    #[must_use]
    pub fn access_table(&self) -> crate::process_atlas::ProcessAccessTable {
        crate::process_atlas::ProcessAccessTable::default()
    }

    pub fn drain(&self, out: &mut Vec<u8>) -> usize {
        if self.buffered.is_none() {
            let before = out.len();
            for ring in &self.rings {
                ring.drain(out);
            }
            return out.len() - before;
        }

        let mut blocks = Blocks::default();
        let drained = self.drain_blocks(&mut blocks);
        for block in &blocks.filled {
            if let crate::target::sample_event::SampleBlock::PerfBytes(bytes) = block {
                out.extend_from_slice(bytes);
            }
        }
        blocks.emptied.append(&mut blocks.filled);
        if let Some(queue) = &self.buffered {
            queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take_back(&mut blocks.emptied);
        }
        drained
    }

    pub fn drain_blocks(&self, blocks: &mut Blocks) -> usize {
        let (block, ring_bytes) = (self.block_bytes(), self.pages * sys::page_size());
        let Some(queue) = &self.buffered else {
            let mut queue = Queue::default();
            queue.take_back(&mut blocks.emptied);
            for ring in &self.rings {
                queue.drain_ring(ring, ring_bytes, block);
            }
            let drained = queue.hand_on(&mut blocks.filled);
            blocks.emptied.extend(
                queue
                    .free
                    .drain(..)
                    .map(crate::target::sample_event::SampleBlock::PerfBytes),
            );
            return drained;
        };

        let mut queue = queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        queue.take_back(&mut blocks.emptied);
        for ring in &self.rings {
            queue.drain_ring(ring, ring_bytes, block);
        }
        queue.hand_on(&mut blocks.filled)
    }

    fn block_bytes(&self) -> usize {
        (4 * self.pages * sys::page_size()).max(BLOCK_BYTES)
    }

    pub fn read_while<R>(&self, work: impl FnOnce() -> R) -> R {
        let Some(queue) = &self.buffered else {
            return work();
        };
        let (block, ring_bytes) = (self.block_bytes(), self.pages * sys::page_size());
        let stop = AtomicBool::new(false);
        let poller = sys::Poller::new(&self.rings).ok();
        let reading = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                reading.wait();
                let began = sys::thread_cpu();
                let sampling: Vec<u64> = if self.pause_on_full {
                    self.rings
                        .iter()
                        .map(sys::Ring::fd)
                        .chain(&self.followers)
                        .chain(&self.extra_samplers)
                        .filter_map(|fd| sys::id(fd).ok())
                        .filter(|id| !self.no_period_ids.contains(id))
                        .collect()
                } else {
                    Vec::new()
                };
                let mut drained = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let mut queue = queue
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let pass = Pass::of(
                        queue.bytes,
                        self.queue_bytes,
                        self.pause_on_full,
                        !sampling.is_empty(),
                    );
                    let Pass::Drain {
                        behind: now_behind,
                        shorten,
                    } = pass
                    else {
                        drop(queue);
                        std::thread::sleep(self.reader_wait);
                        continue;
                    };
                    self.fall_behind(now_behind);
                    let before = queue.bytes;
                    if shorten {
                        for ring in &self.rings {
                            drained.clear();
                            ring.drain(&mut drained);
                            let into = queue.room(drained.len(), block);
                            let before = into.len();
                            let shorten = decode::Shorten {
                                sampling: &sampling,
                                raw_ids: &self.raw_ids,
                                outputs: self.output_ids.get().map_or(&[], Vec::as_slice),
                                output: super::bpf::sampler::shorten_moment,
                                keep: SHORT_STACK_BYTES as usize,
                            };
                            let shortened = decode::shorten_stacks(&drained, &shorten, into);
                            queue.bytes += into.len() - before;
                            self.shortened.fetch_add(shortened, Ordering::Relaxed);
                        }
                    } else {
                        for ring in &self.rings {
                            queue.drain_ring(ring, ring_bytes, block);
                        }
                    }
                    let grew = queue.bytes > before;
                    drop(queue);
                    if grew {
                        sys::signal(&self.handed);
                    }
                    let elapsed = sys::thread_cpu().saturating_sub(began);
                    self.reader_cpu.store(
                        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX),
                        Ordering::Relaxed,
                    );
                    match &poller {
                        Some(poller) => poller.wait(&self.rings, READER_TICK),
                        None => {
                            sys::poll(self.rings.iter().map(|ring| ring.fd().as_fd()), READER_TICK);
                        }
                    }
                }
            });
            reading.wait();
            let guard = StopReader(&stop, poller.as_ref());
            let result = work();
            drop(guard);
            let _ = reader.join();
            result
        })
    }

    fn fall_behind(&self, behind: bool) {
        let mut gate = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if gate.holds(Hold::Behind) == behind {
            return;
        }
        if let Some(on) = gate.hold(Hold::Behind, behind, sys::monotonic()) {
            self.enable_sampling(on);
        }
        drop(gate);
        if behind {
            record!("perf: the reader is behind, sampling is off");
        } else {
            record!("perf: the reader caught up");
        }
    }

    pub fn behind(&self, until: Option<u64>) -> Vec<(u64, u64)> {
        self.gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_spans(until)
    }

    pub(crate) const fn set_queue_bytes(&mut self, bytes: usize) {
        self.queue_bytes = if bytes > QUEUE_BYTES {
            QUEUE_BYTES
        } else {
            bytes
        };
    }

    #[cfg(test)]
    pub(crate) fn queued(&self) -> usize {
        self.buffered.as_ref().map_or(0, |queue| {
            queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .bytes
        })
    }

    #[cfg(test)]
    fn is_behind(&self) -> bool {
        self.gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .holds(Hold::Behind)
    }

    #[cfg(test)]
    pub(crate) fn rings_read(&self) -> bool {
        self.rings.iter().all(|ring| ring.unread() == 0)
    }

    #[cfg(test)]
    pub(crate) fn holding_the_reader<R>(&self, work: impl FnOnce() -> R) -> R {
        let held = self.buffered.as_ref().map(|queue| {
            queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        let result = work();
        drop(held);
        result
    }

    pub fn reader_cpu(&self) -> Duration {
        Duration::from_nanos(self.reader_cpu.load(Ordering::Relaxed))
    }

    pub fn untrusted(&self) -> u64 {
        self.rings.iter().map(sys::Ring::untrusted).sum()
    }

    pub fn wait(&self, timeout: Duration, exit: BorrowedFd<'_>) {
        if let Some((_, stat)) = &self.stat_cpu {
            stat.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .sample();
        }
        if self.buffered.is_some() {
            sys::poll([self.handed.as_fd(), exit], timeout);
            sys::clear(&self.handed);
        } else {
            sys::poll(
                self.rings
                    .iter()
                    .map(|ring| ring.fd().as_fd())
                    .chain([exit]),
                timeout,
            );
        }
    }

    pub fn counts(&self) -> Counts {
        let mut events_ran = vec![0; self.precisions.len()];
        let mut sum = |fds: &mut dyn Iterator<Item = (&OwnedFd, u32)>| {
            let (mut counted, mut lost) = (0, 0);
            for (fd, event) in fds {
                if let Ok(read) = sys::counts(fd) {
                    counted += read.count;
                    lost += read.lost;
                    if let Some(ran) = events_ran.get_mut(event as usize) {
                        *ran += read.ran;
                    }
                }
            }
            (counted, lost)
        };
        let own = self.rings.iter().map(sys::Ring::fd).chain(&self.followers);
        let (mut counted, lost) = sum(&mut own.map(|fd| (fd, 0)));
        let mut unsampled_kernel_cap = None;
        if !self.total_cycles.is_empty() {
            let total_all: u64 = self
                .total_cycles
                .iter()
                .filter_map(|fd| sys::read_counter(fd).ok())
                .sum();
            counted = counted.max(total_all);
        } else if let Some((role, stat)) = &self.stat_cpu {
            let mut tracker = stat
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            tracker.sample();
            match role {
                StatCpuRole::CyclesTotal => {
                    if let Some((user, kernel)) = tracker.delta()
                        && kernel > 0
                        && counted > 0
                    {
                        let total = u128::from(counted) * u128::from(user.saturating_add(kernel))
                            / u128::from(user.max(1));
                        counted = counted.max(u64::try_from(total).unwrap_or(u64::MAX));
                    }
                }
                StatCpuRole::ClockKernelCap => {
                    if let (Some((user, kernel)), Some(tick_ns)) =
                        (tracker.delta(), pmu::tick_nanos())
                    {
                        unsampled_kernel_cap =
                            pmu::clock_kernel_cap(counted, user, kernel, tick_ns);
                    }
                }
            }
        }
        let extra = self.extra_samplers.iter().zip(&self.event_ids);
        let (_, extra_lost) = sum(&mut extra.map(|(fd, &(_, event))| (fd, event)));
        let (sideband, ran) = self.sideband_counts();
        let paused = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .paused;
        let program_ran = if paused {
            0
        } else {
            ran.saturating_sub(self.ran_before.load(Ordering::Relaxed))
        };
        let (lost_samples, lost_records) = if self.sideband.is_empty() {
            (extra_lost, lost)
        } else {
            (lost + extra_lost, sideband)
        };

        let unsent = self.unsent.get().map(super::bpf::sampler::Unsent::counts);
        let (unsent_stacks, unsent_samples) = unsent.unwrap_or_default();

        Counts {
            counted,
            lost_samples: lost_samples + unsent_samples,
            lost_records,
            untrusted: self.untrusted(),
            shortened: self.shortened.load(Ordering::Relaxed) + unsent_stacks,
            program_ran,
            events_ran,
            unsampled_kernel_cap,
        }
    }

    /// The records lost, and how long the program ran: these events need no counter of the CPU.
    fn sideband_counts(&self) -> (u64, u64) {
        self.sideband
            .iter()
            .filter_map(|fd| sys::counts(fd).ok())
            .fold((0, 0), |(lost, ran), read| {
                (lost + read.lost, ran + read.ran)
            })
    }

    pub fn start(&self) {
        let gate = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        debug_assert!(
            !gate.holds(Hold::Ended),
            "events started after they stopped"
        );
        self.ran_before
            .store(self.sideband_counts().1, Ordering::Relaxed);
        self.enable_sampling(gate.held == 0);
        if gate.held == 0 && !self.first_stacks_armed.swap(true, Ordering::AcqRel) {
            for fd in &self.first_stacks {
                let _ = sys::refresh(fd, FIRST_BREAKPOINT_STACKS);
            }
        }
        drop(gate);
        for fd in &self.sideband {
            let _ = sys::enable(fd, true);
        }
    }

    pub fn stop(&self) {
        let mut gate = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(on) = gate.hold(Hold::Ended, true, sys::monotonic()) {
            self.enable_sampling(on);
        }
        drop(gate);
        for fd in &self.sideband {
            let _ = sys::enable(fd, false);
        }
        for fd in &self.first_stacks {
            let _ = sys::enable(fd, false);
        }
    }

    pub fn hold(&self, who: Hold, held: bool) {
        debug_assert!(
            matches!(who, Hold::Snapshot | Hold::Budget),
            "{who:?} is held by the events themselves"
        );
        let mut gate = self
            .gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(on) = gate.hold(who, held, sys::monotonic()) {
            self.enable_sampling(on);
        }
    }

    fn enable_sampling(&self, on: bool) {
        for fd in self
            .rings
            .iter()
            .map(sys::Ring::fd)
            .chain(&self.followers)
            .chain(&self.extra_samplers)
            .chain(&self.total_cycles)
        {
            let _ = sys::enable(fd, on);
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum StatCpuRole {
    /// Scales user-only hardware `cycles` up to total user+kernel cycles.
    CyclesTotal,
    /// Caps unsampled `[kernel, not sampled]` time for `cpu-clock` so hrtimer
    /// slip is not billed as kernel time.
    ClockKernelCap,
}

const fn is_user_cycles(options: &EventOptions) -> bool {
    !options.kernel
        && matches!(
            options.source,
            Source::Event {
                event: crate::target::perf_types::SampleEventKind::Cycles,
                ..
            }
        )
}

const fn is_user_clock(options: &EventOptions) -> bool {
    !options.kernel && matches!(options.source, Source::Clock { .. })
}

fn open_first_stacks(
    pid: i32,
    options: &EventOptions,
    cpus: &[u32],
    rings: &[sys::Ring],
    event_ids: &mut Vec<(u64, u32)>,
) -> Vec<OwnedFd> {
    let Source::Breakpoint { address, period } = options.source else {
        return Vec::new();
    };
    if period <= 1 {
        return Vec::new();
    }
    let mut first_attr = source_attr(
        Source::Breakpoint { address, period: 1 },
        options,
        sys::flag::DISABLED,
        false,
    );
    // `PERF_EVENT_IOC_REFRESH` rejects inherited events (`EINVAL`).
    first_attr.flags &= !(sys::flag::INHERIT | sys::flag::INHERIT_THREAD);
    let Ok(fds) = into_rings(&first_attr, pid, cpus, rings) else {
        return Vec::new();
    };
    for fd in &fds {
        if let Ok(id) = sys::id(fd) {
            event_ids.push((id, 0));
        }
        let _ = sys::refresh(fd, FIRST_BREAKPOINT_STACKS);
    }
    fds
}

fn open_user_accounting(
    pid: i32,
    options: &EventOptions,
    start: u64,
) -> (
    Vec<OwnedFd>,
    Option<(StatCpuRole, Mutex<pmu::ProcCpuTracker>)>,
) {
    let pid_u32 = u32::try_from(pid).unwrap_or(0);
    if is_user_cycles(options) {
        return pmu::open_total_cycles_counter(pid_u32, start).map_or_else(
            || {
                if pid_u32 > 0 {
                    (
                        Vec::new(),
                        Some((
                            StatCpuRole::CyclesTotal,
                            Mutex::new(pmu::ProcCpuTracker::launch(pid_u32)),
                        )),
                    )
                } else {
                    (Vec::new(), None)
                }
            },
            |fd| (vec![fd], None),
        );
    }
    if is_user_clock(options) && pid_u32 > 0 {
        return (
            Vec::new(),
            Some((
                StatCpuRole::ClockKernelCap,
                Mutex::new(pmu::ProcCpuTracker::launch(pid_u32)),
            )),
        );
    }
    (Vec::new(), None)
}

#[cfg(test)]
mod tests;
