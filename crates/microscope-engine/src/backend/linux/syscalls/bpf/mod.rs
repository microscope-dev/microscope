//! Userspace driver for `syscalls.bpf.c`.
//!
//! Loads the BPF tracing programs, drives progressive load shedding (`Shed`),
//! and decodes ring-buffer records into `TraceEvent`s.

mod abi;
mod decode;
mod loaded;
mod probe;

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};

use aya::maps::{MapData, RingBuf};

use super::super::bpf::sampler::{GoLayouts, PythonLayouts, V8Layouts};
use super::super::perf;
use super::Sink;
use super::pairs::{Pairs, Taken};
use super::ptrace::{Finished, TraceOptions, monotonic, seed_descriptors};
use super::rings::Merge;
use crate::syscalls::{CallStack, Loss, Pid, ProcessEnd, SyscallEvent, Tid, TraceEvent};
use crate::unwind::sample::SampledState;

pub use abi::{
    BpfOptions, CAPPED_BYTES, CAPPED_ELEMENTS, DEFAULT_RING, Exceptions, RawArgCopy, RawCallRecord,
    RawCallSpec, RawCaptureHeader, RawConfig, RawDirtyHalf, RawEntry, RawErrnoKey, RawExecRecord,
    RawExitRecord, RawFileRecord, RawHandoffRecord, RawInFlightRecord, RawRecord, RawSignalRecord,
    RawSpawnRecord, RawStackRecord, RawStatKey, RawStatValue, SAMPLED_EVERY, SMALLEST_RING,
    STACK_COPY_RING, Shed, call_spec, errno_slot,
};
pub use decode::{DecodeError, Record, SampledStack, decode, encode_call, fold, process_end};
pub use loaded::verified_instructions;
pub use probe::{Attachment, BpfError, Missing, Probe, fdinfo, setcap_command};

use abi::{CONFIG_STREAM, CONFIG_THREAD_STATS, COUNTED_NS};
use decode::lost_stack;
use loaded::{Loaded, desired_ring_bytes};

fn wait(
    rings: &[impl AsFd],
    live: &mut BTreeMap<Pid, Option<OwnedFd>>,
    tick: u16,
) -> Result<(), BpfError> {
    let waiting: Vec<Pid> = live
        .iter()
        .filter(|(_, exits)| exits.is_some())
        .map(|(&pid, _)| pid)
        .collect();
    let mut fds: Vec<_> = rings
        .iter()
        .map(AsFd::as_fd)
        .chain(live.values().flatten().map(AsFd::as_fd))
        .map(|fd| nix::poll::PollFd::new(fd, nix::poll::PollFlags::POLLIN))
        .collect();
    debug_assert_eq!(fds.len(), rings.len() + waiting.len());
    match nix::poll::poll(&mut fds, nix::poll::PollTimeout::from(tick)) {
        Ok(_) | Err(nix::errno::Errno::EINTR) => {}
        Err(error) => return Err(BpfError::System(error)),
    }

    let exited: Vec<Pid> = fds
        .iter()
        .skip(rings.len())
        .zip(waiting)
        .filter(|(fd, _)| fd.any().unwrap_or(true))
        .map(|(_, pid)| pid)
        .collect();
    drop(fds);
    for pid in exited {
        live.insert(pid, None);
    }
    Ok(())
}

fn exits(process: u32) -> Option<OwnedFd> {
    let pid = rustix::process::Pid::from_raw(i32::try_from(process).ok()?)?;
    rustix::process::pidfd_open(pid, rustix::process::PidfdFlags::empty()).ok()
}

fn ended(process: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{process}/stat")).map_or(true, |stat| {
        stat.rsplit_once(") ").is_some_and(|(_, rest)| {
            (rest.starts_with('Z') || rest.starts_with('X'))
                && rest.split_whitespace().nth(17) == Some("1")
        })
    })
}

pub struct Engine {
    loaded: Option<Loaded>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("Engine");
        if let Some(loaded) = &self.loaded {
            debug
                .field("attachment", &loaded.attachment)
                .field("session", &loaded.session);
        }
        debug.finish_non_exhaustive()
    }
}

impl Engine {
    pub fn load(options: &TraceOptions, engine: BpfOptions) -> Result<Self, BpfError> {
        Probe::read().check()?;
        let loaded = Loaded::load(options, engine, false)?;
        Ok(Self {
            loaded: Some(loaded),
        })
    }

    #[must_use]
    pub fn session(&self) -> Option<u32> {
        self.loaded.as_ref().map(|loaded| loaded.session)
    }

    #[must_use]
    pub fn compatible(&self, options: &TraceOptions, engine: BpfOptions) -> bool {
        let Some(loaded) = &self.loaded else {
            return false;
        };
        if !engine.count_only && loaded.stack_copy != engine.stack_copy {
            return false;
        }
        if loaded.requested_ring_bytes < desired_ring_bytes(engine) {
            return false;
        }
        if let Some(cap) = engine.max_ring_bytes
            && loaded.ring_bytes > cap.max(SMALLEST_RING)
        {
            return false;
        }
        loaded.traced_calls == options.calls
    }

    pub fn trace_running(
        &mut self,
        pid: u32,
        options: &TraceOptions,
        engine: BpfOptions,
        stop: &AtomicBool,
        sink: &mut dyn Sink,
    ) -> Result<Finished, BpfError> {
        self.trace_running_many(&[pid], options, engine, stop, sink)
    }

    pub fn trace_running_many(
        &mut self,
        pids: &[u32],
        options: &TraceOptions,
        engine: BpfOptions,
        stop: &AtomicBool,
        sink: &mut dyn Sink,
    ) -> Result<Finished, BpfError> {
        let Some(loaded) = self.loaded.as_mut() else {
            return Err(BpfError::Load(
                "the persistent BPF engine was invalidated after a failed reset".into(),
            ));
        };
        let (result, healthy) = run_with(
            loaded,
            Start::Attach(pids.to_vec()),
            options,
            engine,
            stop,
            sink,
            true,
        );
        if !healthy {
            self.loaded = None;
        }
        result
    }

    pub fn trace_held(
        &mut self,
        pid: u32,
        options: &TraceOptions,
        engine: BpfOptions,
        stop: &AtomicBool,
        sink: &mut dyn Sink,
    ) -> Result<Finished, BpfError> {
        let Some(loaded) = self.loaded.as_mut() else {
            return Err(BpfError::Load(
                "the persistent BPF engine was invalidated after a failed reset".into(),
            ));
        };
        let (result, healthy) =
            run_with(loaded, Start::Held(pid), options, engine, stop, sink, true);
        if !healthy {
            self.loaded = None;
        }
        result
    }
}

pub fn trace_running(
    pid: u32,
    options: &TraceOptions,
    engine: BpfOptions,
    stop: &AtomicBool,
    sink: &mut dyn Sink,
) -> Result<Finished, BpfError> {
    run(Start::Attach(vec![pid]), options, engine, stop, sink)
}

pub fn trace_running_many(
    pids: &[u32],
    options: &TraceOptions,
    engine: BpfOptions,
    stop: &AtomicBool,
    sink: &mut dyn Sink,
) -> Result<Finished, BpfError> {
    run(Start::Attach(pids.to_vec()), options, engine, stop, sink)
}

pub fn trace_held(
    pid: u32,
    options: &TraceOptions,
    engine: BpfOptions,
    stop: &AtomicBool,
    sink: &mut dyn Sink,
) -> Result<Finished, BpfError> {
    run(Start::Held(pid), options, engine, stop, sink)
}

#[derive(Clone)]
enum Start {
    Attach(Vec<u32>),
    Held(u32),
}

fn run(
    start: Start,
    options: &TraceOptions,
    engine: BpfOptions,
    stop: &AtomicBool,
    sink: &mut dyn Sink,
) -> Result<Finished, BpfError> {
    Probe::read().check()?;
    let mut loaded = Loaded::load(options, engine, matches!(start, Start::Held(_)))?;
    run_with(&mut loaded, start, options, engine, stop, sink, false).0
}

fn run_with(
    loaded: &mut Loaded,
    start: Start,
    options: &TraceOptions,
    engine: BpfOptions,
    stop: &AtomicBool,
    sink: &mut dyn Sink,
    persistent: bool,
) -> (Result<Finished, BpfError>, bool) {
    if persistent
        && let Err(error) = loaded.reconfigure(options, engine, matches!(start, Start::Held(_)))
    {
        return (Err(error), false);
    }
    sink.attached_by(&loaded.attachment);
    let initial_lost = loaded.lost();
    let roots: Vec<u32> = match &start {
        Start::Attach(pids) => pids.clone(),
        Start::Held(pid) => vec![*pid],
    };
    let mut targeted = BTreeSet::new();
    let Begun {
        first,
        live,
        attached,
        mappings,
    } = match begin(start, loaded, options, sink, &mut targeted) {
        Ok(begun) => begun,
        Err(error) => {
            let healthy = if persistent {
                loaded.reset(&targeted, &BTreeSet::new()).is_ok()
            } else {
                true
            };
            return (Err(error), healthy);
        }
    };
    let mut traced: BTreeSet<u32> = live.keys().map(|pid| pid.get()).collect();
    traced.extend(targeted);
    let mapping_pids: BTreeSet<Pid> = live.keys().copied().collect();
    let mut reader = Reader {
        sink,
        follow: options.follow,
        live,
        retiring: Vec::new(),
        traced,
        mapping_pids,
        first,
        end: None,
        entries: BTreeMap::new(),
        stacks: options.stacks.clone(),
        pairs: Pairs::default(),
        layouts: None,
        v8_layouts: None,
        go_layouts: None,
        laid_out: BTreeSet::new(),
        checked_layout: BTreeSet::new(),
        mappings,
        batch: Vec::new(),
        perf: Vec::new(),
        perf_deferred: Vec::new(),
        lost: initial_lost,
        untrusted: 0,
        unwinder: options
            .stacks
            .as_ref()
            .and_then(|_| super::unwinder::Unwinder::spawn().ok()),
        pending: std::collections::VecDeque::new(),
        merge: Merge::new(0),
        arrived: std::collections::VecDeque::new(),
        next_job: 0,
    };

    let result = reader.run(loaded, stop, &attached, engine.initial_go_layout);
    let end = reader.end;
    let mut traced = reader.traced;
    let laid_out = reader.laid_out;
    let Reader { sink, .. } = reader;
    sink.counted(loaded.counted(first));
    let healthy = if persistent {
        for root in roots {
            traced.insert(root);
            if options.follow {
                for child in perf::descendants(root) {
                    traced.insert(child);
                }
            }
        }
        loaded.reset(&traced, &laid_out).is_ok()
    } else {
        true
    };
    (result.map(|()| Finished { end }), healthy)
}

struct Begun {
    first: Pid,
    live: BTreeMap<Pid, Option<OwnedFd>>,
    attached: Vec<u32>,
    mappings: Vec<perf::Events>,
}

fn begin(
    start: Start,
    loaded: &mut Loaded,
    options: &TraceOptions,
    sink: &mut dyn Sink,
    targeted: &mut BTreeSet<u32>,
) -> Result<Begun, BpfError> {
    let mut live = BTreeMap::new();
    let mut attached = Vec::new();
    let mut mappings = Vec::new();
    let per_process = loaded.base.flags & CONFIG_THREAD_STATS == 0;
    let first = match start {
        Start::Held(pid) => {
            targeted.insert(pid);
            loaded.target_from_exec(pid)?;
            loaded.activate(if per_process { pid } else { 0 })?;
            if options.stacks.is_some() {
                mappings.push(perf::Events::open(pid, &MAPPINGS).map_err(BpfError::Mappings)?);
            }

            seed_descriptors(pid, sink);
            live.insert(Pid::new(pid), exits(pid));
            attached.push(pid);
            Pid::new(pid)
        }
        Start::Attach(pids) => {
            let live_roots: Vec<u32> = pids.iter().copied().filter(|&pid| !ended(pid)).collect();
            let Some(&first_pid) = live_roots.first() else {
                return Err(BpfError::NoProcess(pids.first().copied().unwrap_or(0)));
            };

            targeted.insert(first_pid);
            loaded.target(first_pid)?;
            for &pid in live_roots.iter().skip(1) {
                targeted.insert(pid);
                loaded.also_target(pid)?;
            }
            loaded.activate(if per_process { first_pid } else { 0 })?;
            if options.stacks.is_some() {
                mappings.push(
                    perf::Events::attach_many(
                        &live_roots,
                        options.follow,
                        &MAPPINGS,
                        MAPPING_EVENTS,
                    )
                    .map_err(BpfError::Mappings)?,
                );
            }

            let mut all_procs: BTreeSet<u32> = live_roots.iter().copied().collect();
            if options.follow {
                loop {
                    let mut found = Vec::new();
                    for &root in &live_roots {
                        for child in perf::descendants(root) {
                            if !all_procs.contains(&child) {
                                found.push(child);
                            }
                        }
                    }
                    if found.is_empty() {
                        break;
                    }
                    for child in found {
                        targeted.insert(child);
                        loaded.also_target(child)?;
                        all_procs.insert(child);
                    }
                }
            }

            for process in all_procs {
                live.insert(Pid::new(process), exits(process));
                if let Some(stacks) = &options.stacks {
                    stacks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .read_maps(Pid::new(process));
                }
                attached.push(process);
            }

            Pid::new(first_pid)
        }
    };

    Ok(Begun {
        first,
        live,
        attached,
        mappings,
    })
}

const MAPPINGS: perf::EventOptions = perf::EventOptions {
    source: perf::Source::Mappings,
    extra_sources: Vec::new(),
    kernel: false,
    stack_bytes: 0,
    ring_pages: 16,
    switches: false,
};

const MAPPING_EVENTS: usize = 65_536;

struct Reader<'a> {
    sink: &'a mut dyn Sink,
    follow: bool,

    live: BTreeMap<Pid, Option<OwnedFd>>,
    retiring: Vec<(Pid, u64)>,
    traced: BTreeSet<u32>,
    mapping_pids: BTreeSet<Pid>,
    first: Pid,
    end: Option<ProcessEnd>,

    entries: BTreeMap<Tid, SyscallEvent>,

    stacks: Option<super::stacks::SharedStacks>,

    pairs: Pairs,

    layouts: Option<PythonLayouts>,
    v8_layouts: Option<V8Layouts>,
    go_layouts: Option<GoLayouts>,
    laid_out: BTreeSet<Pid>,
    checked_layout: BTreeSet<Pid>,

    mappings: Vec<perf::Events>,
    batch: Vec<Record>,
    perf: Vec<u8>,
    perf_deferred: Vec<u8>,
    lost: [u64; 5],

    untrusted: u64,

    unwinder: Option<super::unwinder::Unwinder>,

    pending: std::collections::VecDeque<Pending>,

    merge: Merge<Record>,

    arrived: std::collections::VecDeque<super::unwinder::Done>,
    next_job: u64,
}

struct Pending {
    event: TraceEvent,

    waiting: Option<(u64, Option<Vec<u8>>)>,
}

#[derive(Clone, Copy)]
enum Until {
    Waiting,

    Fewer(usize),

    None,
}

enum Unwound {
    Now(Option<CallStack>),
    Later(u64, Option<Vec<u8>>),
}

const TICK_MS: u16 = 100;

const PROD_TICK_MS: u16 = 250;

const WAITING_TICK_MS: u16 = 10;

const STATS_NS: u64 = 1_000_000_000;

const MOST_DRAINED: usize = 4096;

const SETTLED_NS: u64 = 5_000_000;

const STACK_SETTLE_NS: u64 = 100_000_000;

const MOST_PENDING: usize = 2048;

impl Reader<'_> {
    fn run(
        &mut self,
        loaded: &mut Loaded,
        stop: &AtomicBool,
        attached: &[u32],
        initial_go_layout: Option<crate::backend::linux::bpf::sampler::RawGoLayout>,
    ) -> Result<(), BpfError> {
        let mut rings = std::mem::take(&mut loaded.rings);
        self.merge = Merge::new(rings.len());

        if self.stacks.is_some() {
            self.layouts = loaded.layouts.take();
            self.v8_layouts = loaded.v8_layouts.take();
            self.go_layouts = loaded.go_layouts.take();
            if let (Some(layouts), Some(layout)) = (&mut self.go_layouts, initial_go_layout)
                && layouts.set(self.first.get(), &layout).is_ok()
            {
                self.laid_out.insert(self.first);
            }
        }
        for &pid in attached {
            self.sink.attached(pid);
        }
        let outcome = self.run_loop(loaded, &mut rings, stop);
        loaded.rings = rings;
        if let Some(layouts) = self.layouts.take() {
            loaded.layouts = Some(layouts);
        }
        if let Some(v8_layouts) = self.v8_layouts.take() {
            loaded.v8_layouts = Some(v8_layouts);
        }
        if let Some(go_layouts) = self.go_layouts.take() {
            loaded.go_layouts = Some(go_layouts);
        }
        outcome
    }

    fn run_loop(
        &mut self,
        loaded: &mut Loaded,
        rings: &mut [RingBuf<MapData>],
        stop: &AtomicBool,
    ) -> Result<(), BpfError> {
        let mut stopping = false;
        let mut last_tick = monotonic();
        let mut last_stats = last_tick;
        loop {
            if stop.load(Ordering::Relaxed) && !stopping {
                stopping = true;
                record!("syscalls bpf: stop requested");
                self.live.clear();
            }

            let gone: Vec<Pid> = self
                .live
                .iter()
                .filter(|(_, exits)| exits.is_none())
                .map(|(&pid, _)| pid)
                .filter(|&pid| {
                    ended(pid.get())
                        && (!loaded.targets.holds(pid.get())
                            || !std::path::Path::new(&format!("/proc/{}", pid.get())).exists())
                })
                .collect();
            let seen_gone = monotonic();
            for pid in gone {
                self.live.remove(&pid);
                if !self.retiring.iter().any(|&(queued, _)| queued == pid) {
                    self.retiring.push((pid, seen_gone));
                }
            }
            self.drain(rings, false);
            self.release(Until::Waiting);
            let settled_cut = monotonic().saturating_sub(SETTLED_NS);
            if self.retiring.iter().any(|&(_, at)| at <= settled_cut) {
                self.release(Until::None);
                let mut ready = Vec::new();
                self.retiring.retain(|&(pid, at)| {
                    if at <= settled_cut {
                        ready.push(pid);
                        false
                    } else {
                        true
                    }
                });
                for pid in ready {
                    self.retire_process(pid);
                }
            }

            if self.live.is_empty() {
                self.drain(rings, true);
                self.release(Until::None);
                for (pid, _) in std::mem::take(&mut self.retiring) {
                    self.retire_process(pid);
                }

                self.report_lost(loaded, monotonic());
                break;
            }

            let idle_tick = if loaded.base.flags & CONFIG_STREAM == 0
                && self.sink.in_flight_after().is_none()
            {
                PROD_TICK_MS
            } else {
                TICK_MS
            };
            let now = monotonic();
            if now - last_tick >= u64::from(idle_tick) * 1_000_000 {
                last_tick = now;
                self.release(Until::None);
                if now - last_stats >= STATS_NS {
                    last_stats = now;
                    self.report_lost(loaded, now);
                }
                self.follow_budget(loaded)?;
                self.sink.tick(now);
                if self.sink.segment_due(now) {
                    let counted = loaded.take_counted(self.first)?;
                    self.sink.counted(counted);

                    self.sink.end_segment(now);
                }

                if let Some(after) = self.sink.in_flight_after() {
                    self.sink.in_flight(&loaded.in_flight(after));
                }
            }

            let tick = if self.pending.is_empty() && !self.merge.holds() {
                idle_tick
            } else {
                WAITING_TICK_MS
            };
            wait(rings, &mut self.live, tick)?;
        }

        self.drain_unfinished(loaded, rings);
        Ok(())
    }

    fn drain_unfinished(&mut self, loaded: &mut Loaded, rings: &mut [RingBuf<MapData>]) {
        self.release(Until::None);
        self.report_lost(loaded, monotonic());

        // on_enter keeps a call's entry before it sends the entry's stack, so a
        // call that began as the trace stopped can be in flight with its stack
        // still on the way. Drain until each such stack is read, or a while.
        let unfinished = loaded.unfinished();
        let until = monotonic().saturating_add(STACK_SETTLE_NS);
        loop {
            self.drain(rings, true);
            let arrived = unfinished.iter().all(|(call, stacked)| {
                !stacked || self.pairs.has_waiting(call.thread, call.entered)
            });
            if arrived || monotonic() >= until {
                break;
            }
            std::thread::yield_now();
        }
        for (mut call, _) in unfinished {
            let taken = self.pairs.waiting(call.thread, call.entered);
            let unwound = self.unwind(taken, call.stack.take());
            self.emit_unwound(TraceEvent::Call(call), unwound);
        }
        self.release(Until::None);
        self.report_lost(loaded, monotonic());

        for (_, entry) in std::mem::take(&mut self.entries) {
            self.sink.event(TraceEvent::Call(entry));
        }
    }

    fn follow_budget(&mut self, loaded: &mut Loaded) -> Result<(), BpfError> {
        let shed = self.sink.shed();
        if shed != loaded.shedding {
            loaded.shed(shed)?;
        }

        // Subtract unsheddable `COUNTED_NS` so `Pacer` paces only sheddable streaming work
        // and does not starve CPU sampling once all syscall rungs have been shed.
        let runs = loaded.runs();
        let counting = runs.saturating_mul(COUNTED_NS);
        self.sink
            .cost(runs, loaded.kernel_cost(runs).saturating_sub(counting));
        Ok(())
    }

    fn report_lost(&mut self, loaded: &Loaded, time: u64) {
        let lost = loaded.lost();
        for ((why, now), before) in Loss::ALL.into_iter().zip(lost).zip(self.lost) {
            if now > before {
                record!("syscalls bpf: {} {why:?}", now - before);
                self.emit(TraceEvent::Lost {
                    time,
                    count: now - before,
                    why,
                });
            }
        }
        self.lost = lost;
    }

    fn drain(&mut self, rings: &mut [RingBuf<MapData>], every: bool) {
        let live_cut = (!every).then(|| monotonic().saturating_sub(SETTLED_NS));
        loop {
            let mut step_cut = live_cut;
            let mut any_capped = false;
            let mut undecodable = 0_u64;
            for (index, ring) in rings.iter_mut().enumerate() {
                if let Some(bound) = pull_ring_chunk(
                    &mut self.merge,
                    index,
                    MOST_DRAINED,
                    || ring.next().map(|item| decode(&item)),
                    |error| {
                        let _ = error;
                        record!("syscalls bpf: undecodable record: {error}");
                        undecodable += 1;
                    },
                ) {
                    step_cut = Some(step_cut.map_or(bound, |cut| cut.min(bound)));
                    any_capped = true;
                }
            }
            if undecodable > 0 {
                self.emit(TraceEvent::Lost {
                    time: monotonic(),
                    count: undecodable,
                    why: Loss::Dropped,
                });
            }

            let mut batch = std::mem::take(&mut self.batch);
            self.merge.release(step_cut, Record::time, &mut batch);
            order_equal_timestamp_entries(&mut batch);
            if self.follow {
                for record in &batch {
                    if let Record::Event(TraceEvent::Spawn {
                        child,
                        thread: false,
                        ..
                    }) = record
                    {
                        self.mapping_pids.insert(Pid::led_by(*child));
                    }
                }
            }
            let perf_records = self.collect_perf_records();
            let mut perf_at = 0;
            if perf_records.is_empty() {
                self.lay_out();
            }
            for record in std::mem::take(&mut batch) {
                if let Some(record_time) = record.time() {
                    self.apply_perf_until(&perf_records, &mut perf_at, Some(record_time));
                }
                self.handle(record);
                if self.pending.len() >= MOST_PENDING {
                    self.release(Until::Fewer(MOST_PENDING / 2));
                }
            }
            self.apply_perf_until(&perf_records, &mut perf_at, step_cut);
            if let Some(rest) = perf_records.get(perf_at..)
                && !rest.is_empty()
            {
                let constructive_prefix = if any_capped {
                    0
                } else {
                    rest.iter()
                        .position(|change| change.destructive)
                        .unwrap_or(rest.len())
                };
                if constructive_prefix > 0 {
                    self.apply_perf_range(&perf_records, perf_at, perf_at + constructive_prefix);
                    perf_at += constructive_prefix;
                }
                for change in perf_records.get(perf_at..).unwrap_or_default() {
                    if let Some(raw) = self.perf.get(change.offset..change.offset + change.length) {
                        self.perf_deferred.extend_from_slice(raw);
                    }
                }
            }

            self.batch = batch;
            if !every || !any_capped {
                break;
            }
        }
    }

    fn propagate_mapping_forks(&mut self) {
        if !self.follow {
            return;
        }
        let mut forks = Vec::new();
        let mut offset = 0;
        while let Some(Ok((record, length))) = self.perf.get(offset..).and_then(perf::decode::next)
        {
            if let perf::decode::Record::Fork { pid, ppid, .. } = record
                && pid != ppid
            {
                forks.push((ppid, pid));
            }
            offset += length;
        }
        if forks.is_empty() {
            return;
        }
        loop {
            let mut added = false;
            for &(ppid, pid) in &forks {
                if self.mapping_pids.contains(&ppid) && self.mapping_pids.insert(pid) {
                    added = true;
                }
            }
            if !added {
                break;
            }
        }
    }

    fn collect_perf_records(&mut self) -> Vec<PerfChange> {
        if self.stacks.is_none() {
            return Vec::new();
        }

        self.perf.clear();
        self.perf.append(&mut self.perf_deferred);
        for events in &mut self.mappings {
            events.drain(&mut self.perf);
        }

        let untrusted = self.mappings.iter().map(perf::Events::untrusted).sum();
        if untrusted > self.untrusted {
            self.emit(TraceEvent::Lost {
                time: monotonic(),
                count: untrusted - self.untrusted,
                why: Loss::Dropped,
            });
            self.untrusted = untrusted;
        }

        self.propagate_mapping_forks();

        let mut records = Vec::new();
        let mut offset = 0;
        let mut seq = 0;
        while let Some(Ok((record, length))) = self.perf.get(offset..).and_then(perf::decode::next)
        {
            let (changes, destructive) = match record {
                perf::decode::Record::Mmap(mmap) => (
                    mmap.executable && self.mapping_pids.contains(&mmap.pid),
                    false,
                ),
                perf::decode::Record::Comm { pid, exec, .. } => {
                    (exec && self.mapping_pids.contains(&pid), true)
                }
                perf::decode::Record::Fork { pid, ppid, .. } => (
                    pid != ppid && self.follow && self.mapping_pids.contains(&ppid),
                    false,
                ),
                _ => (false, false),
            };
            if changes {
                records.push(PerfChange {
                    time: record.time().unwrap_or(0),
                    seq,
                    offset,
                    length,
                    destructive,
                });
                seq += 1;
            }
            offset += length;
        }

        records.sort_unstable();
        records
    }

    fn apply_perf_until(&mut self, records: &[PerfChange], at: &mut usize, up_to: Option<u64>) {
        if self.stacks.is_none() {
            *at = records.len();
            return;
        }
        let end = records
            .get(*at..)
            .unwrap_or_default()
            .partition_point(|change| up_to.is_none_or(|limit| change.time <= limit))
            + *at;
        if *at >= end {
            return;
        }
        self.apply_perf_range(records, *at, end);
        *at = end;
    }

    fn apply_perf_range(&mut self, records: &[PerfChange], start: usize, end: usize) {
        let Some(stacks) = self.stacks.clone() else {
            return;
        };
        let Some(slice) = records.get(start..end) else {
            return;
        };
        if slice.is_empty() {
            return;
        }

        self.release(Until::None);
        let mut stacks_guard = stacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut fresh = Vec::new();
        let mut mapped = Vec::new();
        for change in slice {
            match self.perf.get(change.offset..).and_then(perf::decode::next) {
                Some(Ok((perf::decode::Record::Mmap(mmap), _))) if mmap.executable => {
                    stacks_guard.mapped(&mmap);
                    mapped.push(mmap.pid);
                }
                Some(Ok((
                    perf::decode::Record::Comm {
                        pid, exec: true, ..
                    },
                    _,
                ))) => {
                    stacks_guard.execed(pid);
                    fresh.push(pid);
                }
                Some(Ok((perf::decode::Record::Fork { pid, ppid, .. }, _))) if pid != ppid => {
                    stacks_guard.forked(ppid, pid);
                    fresh.push(pid);
                }
                _ => {}
            }
        }
        drop(stacks_guard);

        let needs_layout = !mapped.is_empty() || !fresh.is_empty();
        for process in mapped {
            self.checked_layout.remove(&process);
        }
        let mut stale = Vec::new();
        for process in fresh {
            if self.laid_out.remove(&process) {
                stale.push(process);
            }
            self.checked_layout.remove(&process);
        }
        if needs_layout {
            self.lay_out();
        }
        for process in stale {
            if !self.laid_out.contains(&process) {
                if let Some(layouts) = &mut self.layouts {
                    layouts.forget(process.get());
                }
                if let Some(layouts) = &mut self.v8_layouts {
                    layouts.forget(process.get());
                }
                if let Some(layouts) = &mut self.go_layouts {
                    layouts.forget(process.get());
                }
            }
        }
    }

    fn lay_out(&mut self) {
        let Some(stacks) = &self.stacks else {
            return;
        };

        let mut stacks = stacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for process in stacks.processes() {
            if self.laid_out.contains(&process) || self.checked_layout.contains(&process) {
                continue;
            }

            let set = if let Some(layouts) = &mut self.layouts
                && let Some(layout) = stacks.python_layout(process)
            {
                layout.and_then(|layout| {
                    layouts
                        .set(process.get(), &layout)
                        .map_err(|error| error.to_string())
                })
            } else if let Some(layouts) = &mut self.v8_layouts
                && let Some(layout) = stacks.v8_layout(process)
            {
                layout.and_then(|layout| {
                    layouts
                        .set(process.get(), &layout)
                        .map_err(|error| error.to_string())
                })
            } else if let Some(layouts) = &mut self.go_layouts
                && let Some(layout) = stacks.go_layout(process)
            {
                layout.and_then(|layout| {
                    layouts
                        .set(process.get(), &layout)
                        .map_err(|error| error.to_string())
                })
            } else {
                self.checked_layout.insert(process);
                continue;
            };

            self.laid_out.insert(process);
            match set {
                Ok(()) => {}
                #[cfg_attr(not(debug_assertions), expect(unused_variables))]
                Err(why) => record!("syscalls bpf: runtime of {process}: {why}"),
            }
        }

        drop(stacks);
    }

    fn retire_process(&mut self, process: Pid) {
        self.forget_layout(process);
        self.laid_out.remove(&process);
        self.checked_layout.remove(&process);
        if let Some(stacks) = &self.stacks {
            stacks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .mark_exited(process);
        }
    }

    fn forget_layout(&mut self, process: Pid) {
        if self.laid_out.contains(&process) {
            if let Some(layouts) = &mut self.layouts {
                layouts.forget(process.get());
            }
            if let Some(layouts) = &mut self.v8_layouts {
                layouts.forget(process.get());
            }
            if let Some(layouts) = &mut self.go_layouts {
                layouts.forget(process.get());
            }
        }
    }

    fn unwind(&mut self, taken: Option<Taken>, lost: Option<CallStack>) -> Unwound {
        if lost.is_some() {
            return Unwound::Now(lost);
        }

        let (
            Some(Taken {
                stack: sampled,
                python,
            }),
            Some(stacks),
        ) = (taken, self.stacks.as_ref())
        else {
            return Unwound::Now(None);
        };
        let mut stacks = stacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(unwinder) = &self.unwinder else {
            return Unwound::Now(Some(stacks.unwind_sampled(
                sampled.process,
                SampledState {
                    registers: &sampled.registers,
                    stack: &sampled.copy,
                    chain: &sampled.chain,
                },
                python.as_deref(),
            )));
        };

        let unwinding = stacks.unwinding(sampled.process, sampled.chain.first().copied());
        drop(stacks);
        let id = self.next_job;
        self.next_job += 1;
        let job = super::unwinder::Job {
            id,
            unwinding,
            sampled,
        };
        if unwinder.send(job) {
            Unwound::Later(id, python)
        } else {
            self.unwinder = None;
            Unwound::Now(Some(lost_stack()))
        }
    }

    fn emit(&mut self, event: TraceEvent) {
        if self.pending.is_empty() {
            self.sink.event(event);
        } else {
            self.pending.push_back(Pending {
                event,
                waiting: None,
            });
        }
    }

    fn emit_unwound(&mut self, mut event: TraceEvent, unwound: Unwound) {
        match unwound {
            Unwound::Now(stack) => {
                set_stack(&mut event, stack);
                self.emit(event);
            }
            Unwound::Later(id, python) => self.pending.push_back(Pending {
                event,
                waiting: Some((id, python)),
            }),
        }
    }

    fn release(&mut self, until: Until) {
        loop {
            if let Some(unwinder) = &self.unwinder {
                while let Some(done) = unwinder.try_done() {
                    self.arrived.push_back(done);
                }
            }

            let Some(front) = self.pending.front() else {
                return;
            };
            if front.waiting.is_some() && self.arrived.is_empty() {
                let wait = match until {
                    Until::Waiting => false,
                    Until::Fewer(most) => self.pending.len() >= most,
                    Until::None => true,
                };
                if !wait {
                    return;
                }
                if let Some(done) = self
                    .unwinder
                    .as_ref()
                    .and_then(super::unwinder::Unwinder::wait_done)
                {
                    self.arrived.push_back(done);
                } else {
                    self.unwinder = None;
                    for pending in &mut self.pending {
                        if pending.waiting.take().is_some() {
                            set_stack(&mut pending.event, Some(lost_stack()));
                        }
                    }
                }
                continue;
            }

            let Some(Pending { mut event, waiting }) = self.pending.pop_front() else {
                return;
            };
            if let Some((id, python)) = waiting
                && let Some(done) = self.arrived.pop_front()
                && let Some(stacks) = &self.stacks
            {
                debug_assert_eq!(done.id, id, "a stack came back out of turn");
                let unwound = match done.unwound {
                    Ok(unwound) => unwound,
                    Err(panic) => std::panic::resume_unwind(panic),
                };
                let mut stacks = stacks
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let stack = stacks.finish_sampled(
                    done.sampled.process,
                    SampledState {
                        registers: &done.sampled.registers,
                        stack: &done.sampled.copy,
                        chain: &done.sampled.chain,
                    },
                    (&done.unwinding, unwound),
                    python.as_deref(),
                );
                drop(stacks);
                set_stack(&mut event, Some(stack));
            }
            self.sink.event(event);
        }
    }

    fn handle(&mut self, record: Record) {
        match record {
            Record::Stack(stack) => self.pairs.stack(stack),
            Record::Python { thread, record } => self.pairs.python(thread, record),
            Record::Entry(entry) => {
                self.entries.insert(entry.thread, entry);
            }
            Record::Handoff {
                former,
                thread,
                process,
                entered,
            } => {
                if former != thread
                    && self.entries.get(&former).is_some_and(|entry| {
                        entry.process == process && entry.entered == Some(entered)
                    })
                    && let Some(mut entry) = self.entries.remove(&former)
                {
                    entry.thread = thread;
                    if let Some(displaced) = self.entries.insert(thread, entry) {
                        self.emit(TraceEvent::Call(displaced));
                    }
                }
            }
            Record::Call(mut call) => {
                let taken = self.pairs.call(call.thread, call.entered);
                let unwound = self.unwind(taken, call.stack.take());
                if let Some(entry) = self.entries.remove(&call.thread) {
                    if Some(entry.entered.unwrap_or(0)) == call.entered.or(Some(0)) {
                        let mut captured = entry.captured;
                        captured.append(&mut call.captured);
                        captured.sort_by_key(|capture| capture.arg);
                        call.captured = captured;
                    } else {
                        self.emit(TraceEvent::Call(entry));
                    }
                }

                self.emit_unwound(TraceEvent::Call(call), unwound);
            }
            Record::Event(mut event) => {
                if let TraceEvent::Descriptor { time, .. } = &mut event {
                    *time = monotonic();
                }

                let unwound = match &mut event {
                    TraceEvent::Signal { thread, stack, .. } => {
                        let (taken, stack) = (self.pairs.signal(*thread), stack.take());
                        self.unwind(taken, stack)
                    }
                    _ => Unwound::Now(None),
                };

                match &event {
                    TraceEvent::Spawn { child, thread, .. } if !*thread && self.follow => {
                        let process = Pid::led_by(*child);
                        self.retiring.retain(|&(pid, _)| pid != process);
                        self.traced.insert(process.get());
                        self.mapping_pids.insert(process);
                        self.checked_layout.remove(&process);
                        if let Some(stacks) = &self.stacks {
                            stacks
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .revive(process);
                        }
                        self.live.insert(process, exits(process.get()));
                    }

                    TraceEvent::Exit { process, end, .. } => {
                        if *process == self.first {
                            self.end = Some(*end);
                        }

                        let exited = *process;
                        self.live.remove(&exited);
                        self.retiring.retain(|&(pid, _)| pid != exited);
                        self.release(Until::None);
                        self.emit(event);
                        self.retire_process(exited);
                        return;
                    }
                    _ => {}
                }

                match unwound {
                    Unwound::Now(None) => self.emit(event),
                    unwound => self.emit_unwound(event, unwound),
                }
            }
        }
    }
}

fn set_stack(event: &mut TraceEvent, unwound: Option<CallStack>) {
    match event {
        TraceEvent::Call(call) => call.stack = unwound,
        TraceEvent::Signal { stack, .. } => *stack = unwound,
        _ => {}
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct PerfChange {
    time: u64,
    seq: usize,
    offset: usize,
    length: usize,
    destructive: bool,
}

/// Pulls up to `cap` items from `next` into `merge` ring `index`.
///
/// When `next` hits `cap` without exhausting, keeps pulling until `merge` holds
/// at least two distinct timestamps for `index` (bounded at `2 * cap`) and returns
/// `Some(last.saturating_sub(1))` so `Merge::release` never lets a quieter CPU ring
/// overtake unread records in `next`.
fn pull_ring_chunk<E, I, F>(
    merge: &mut Merge<Record>,
    index: usize,
    cap: usize,
    mut next: I,
    mut on_error: F,
) -> Option<u64>
where
    I: FnMut() -> Option<Result<Record, E>>,
    F: FnMut(E),
{
    let mut taken = 0;
    loop {
        if taken >= cap {
            if let Some((first, last)) = merge.time_span(index, Record::time)
                && first < last
            {
                return Some(last.saturating_sub(1));
            }
            if taken >= cap.saturating_mul(2) {
                return Some(
                    merge
                        .time_span(index, Record::time)
                        .map_or(0, |(_, last)| last.saturating_sub(1)),
                );
            }
        }
        let item = next()?;
        taken += 1;
        match item {
            Ok(record) => merge.push(index, record),
            Err(error) => on_error(error),
        }
    }
}

/// Reorders unreturned `Record::Call` entries after equal-timestamp entry records.
///
/// `Merge` breaks ties on equal timestamp by CPU index, so a `Record::Call`
/// (`entered == Some(t)`, `time == t`) emitted after migrating to a lower-numbered
/// CPU can precede its entry-time `Record::Stack` or `Record::Entry` (`time == t`).
fn order_equal_timestamp_entries(batch: &mut [Record]) {
    let mut i = 0;
    while i < batch.len() {
        let Some((tid, pid, entered)) = (match batch.get(i) {
            Some(Record::Call(call)) if call.exited.is_none() => call
                .entered
                .filter(|&entered| call.time() == entered)
                .map(|entered| (call.thread, call.process, entered)),
            _ => None,
        }) else {
            i += 1;
            continue;
        };

        let mut group_start = i;
        while group_start > 0
            && batch
                .get(group_start - 1)
                .is_some_and(|prev| prev.time().is_none())
        {
            group_start -= 1;
        }
        let former = batch.get(group_start..i).and_then(|lead| {
            lead.iter().find_map(|record| match record {
                Record::Handoff {
                    former,
                    thread,
                    process,
                    entered: handoff_entered,
                } if *thread == tid && *process == pid && *handoff_entered == entered => {
                    Some(*former)
                }
                _ => None,
            })
        });

        let mut last = None;
        let mut j = i + 1;
        while let Some(record) = batch.get(j) {
            if record.time().is_some_and(|time| time > entered) {
                break;
            }
            let same_thread = |thread: Tid| thread == tid || Some(thread) == former;
            let matches_entry = match record {
                Record::Entry(entry) => same_thread(entry.thread) && entry.entered == Some(entered),
                Record::Stack(stack) => same_thread(stack.thread) && stack.entered == Some(entered),
                _ => false,
            };
            if matches_entry {
                last = Some(j);
            }
            j += 1;
        }

        if let Some(last) = last
            && let Some(slice) = batch.get_mut(group_start..=last)
        {
            slice.rotate_left(i + 1 - group_start);
            i = group_start;
        } else {
            i += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use zerocopy::IntoBytes as _;

    use super::abi::{
        CALL_EXIT_SKIPPED, CALL_PROCESS_EXITED, CALL_STACK_LOST, CONFIG_COUNT, CONFIG_STACK_COPY,
        CONFIG_STACKS, CONFIG_STREAM, COPIED_STACK_NS, COUNTED_NS, RECORD_CALL, RECORD_PY_STACK,
        RECORD_SIGNAL, RECORD_STACK, SIGNAL_INFO_LOST, STACK_NS, STREAMED_NS, per_call,
    };
    use super::loaded::{OBJECT, PID_LIMIT, Targets, desired_ring_bytes};
    use super::probe::{CAP_BPF, CAP_PERFMON, attachment, version};
    use super::*;
    use crate::capture::records::Truncation;
    use crate::syscalls::captures::{self, MOST_BYTES};
    use crate::syscalls::stats::BUCKETS;
    use crate::syscalls::{Abi, CaptureState, EventFlags, Outcome, SyscallId};

    #[test]
    fn syscalls_bpf_object_obeys_static_safety_invariants() {
        crate::backend::linux::bpf::assert_object_safe("syscalls.bpf.o", OBJECT);
    }

    #[test]
    fn targets_reject_invalid_pids_without_panicking() {
        assert!(!Targets::valid_pid(0));
        assert!(Targets::valid_pid(1));
        assert!(Targets::valid_pid(PID_LIMIT - 1));
        assert!(!Targets::valid_pid(PID_LIMIT));
        assert!(!Targets::valid_pid(u32::MAX));
    }

    #[test]
    fn count_only_rings_size_to_smallest_unless_streaming() {
        let count_only = BpfOptions {
            count_only: true,
            stack_copy: true,
            ..BpfOptions::default()
        };
        assert_eq!(desired_ring_bytes(count_only), SMALLEST_RING);

        let streamed = BpfOptions {
            count_only: false,
            stack_copy: true,
            ..BpfOptions::default()
        };
        assert_eq!(desired_ring_bytes(streamed), STACK_COPY_RING);
    }

    #[test]
    fn a_traced_process_that_exits_wakes_the_reader_to_check_its_end() {
        let mut running = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("start sleep");
        let mut done = std::process::Command::new("true")
            .spawn()
            .expect("start true");
        let (running_pid, done_pid) = (Pid::new(running.id()), Pid::new(done.id()));
        let mut live = BTreeMap::from([
            (running_pid, exits(running.id())),
            (done_pid, exits(done.id())),
        ]);
        assert!(live.values().all(Option::is_some));

        let began = std::time::Instant::now();
        wait(&[] as &[OwnedFd], &mut live, 10_000).expect("poll");
        let waited = began.elapsed();

        assert!(waited < std::time::Duration::from_secs(5), "{waited:?}");
        assert!(live[&done_pid].is_none() && ended(done.id()));
        assert!(live[&running_pid].is_some() && !ended(running.id()));
        let _ = running.kill();
        let _ = running.wait();
        let _ = done.wait();
    }

    #[test]
    fn short_lists_attach_to_their_functions_and_the_rest_say_why_not() {
        let has = |name: &str| !name.contains("getppid");
        let named = |abi, name| SyscallId::named(abi, name).expect(name);
        let open = [
            named(Abi::X86_64, "openat"),
            named(Abi::X32, "openat"),
            named(Abi::X86_32, "openat"),
        ];
        let chosen = attachment(false, &open, || true, &has);
        assert_eq!(
            chosen.functions,
            ["__x64_sys_openat", "__ia32_compat_sys_openat"]
        );
        assert_eq!(chosen.name(), "fentry");

        let without = [named(Abi::X86_64, "getppid")];
        let fallen = attachment(false, &without, || true, &has);
        assert_eq!(
            (fallen.name(), fallen.reason.as_str()),
            (
                "tp_btf",
                "getppid has no kernel function that BTF describes"
            )
        );
        let all = attachment(true, &[], || unreachable!("every call needs no x32"), &has);
        assert_eq!(all.reason, "every call is traced");

        let many: Vec<SyscallId> = (0..=40)
            .map(|number| SyscallId::new(Abi::X86_64, number))
            .filter(|call| call.name().is_some())
            .collect();
        let wide = attachment(false, &many, || true, &|_: &str| true);
        assert_eq!(wide.name(), "tp_btf", "{wide:?}");

        let no_x32 = |name: &str| !name.starts_with("__x64_compat_");
        let sigaction = [
            named(Abi::X86_64, "rt_sigaction"),
            named(Abi::X32, "rt_sigaction"),
        ];
        let chosen = attachment(false, &sigaction, || false, &no_x32);
        assert_eq!(chosen.functions, ["__x64_sys_rt_sigaction"]);
        let fallen = attachment(false, &sigaction, || true, &no_x32);
        assert_eq!(fallen.name(), "tp_btf");
    }

    #[test]
    fn records_h_and_the_decoders_agree_field_for_field() {
        crate::backend::linux::bpf::assert_mirrors!(
            OBJECT,
            (
                RawArgCopy,
                "arg_copy",
                [kind, when, writes, count, count_arg, pad, size, limit]
            ),
            (
                RawCallSpec,
                "call_spec",
                [
                    selected, moves, makes, makes_arg, forks, execs, stat, ends, waits, pad, args
                ]
            ),
            (
                RawFileRecord,
                "file_record",
                [header, fd, mode, ino, magic, rdev, len, cloexec, pad]
            ),
            (
                RawConfig,
                "config",
                [
                    slow_ns,
                    wake_mark,
                    flags,
                    elements,
                    sample,
                    rows,
                    cap,
                    examples,
                    session,
                    active,
                    single_tgid,
                    pad
                ]
            ),
            (
                RawEntry,
                "entry",
                [
                    entered, args, nr, tgid, exec_tid, abi, flags, stacked, known, capped,
                    launching, pad, session
                ]
            ),
            (RawRecord, "record", [kind, size, tid, tgid]),
            (RawInFlightRecord, "in_flight_record", [tid, pad, entry]),
            (
                RawCallRecord,
                "call_record",
                [header, entered, exited, ret, args, nr, abi, flags, captures]
            ),
            (
                RawCaptureHeader,
                "capture_header",
                [arg, when, state, pad, len, wanted, pad2]
            ),
            (
                RawSpawnRecord,
                "spawn_record",
                [header, time, child, child_tgid]
            ),
            (RawExecRecord, "exec_record", [header, time, pad, len]),
            (
                RawHandoffRecord,
                "handoff_record",
                [header, entered, former, pad]
            ),
            (RawExitRecord, "exit_record", [header, time, code, last]),
            (
                RawSignalRecord,
                "signal_record",
                [header, time, signal, flags, info]
            ),
            (
                RawStatValue,
                "stat_value",
                [
                    calls, errors, timed, total_ns, min_ns, max_ns, bytes, log2_ns
                ]
            ),
            (RawStatKey, "stat_key", [tid, tgid, row, reserved]),
            (RawErrnoKey, "errno_key", [tid, tgid, slot, err]),
            (RawDirtyHalf, "dirty_half", [words]),
            (
                RawStackRecord,
                "stack_record",
                [header, frames, copied, entered, interpreted, pad, regs]
            ),
        );
    }

    fn call_bytes(kind: u32, flags: u8, captures: &[(u8, u8, &[u8])]) -> Vec<u8> {
        let mut tail = Vec::new();
        for &(arg, state, data) in captures {
            let header = RawCaptureHeader {
                arg,
                when: 1,
                state,
                len: u32::try_from(data.len()).expect("small"),
                wanted: if state == 1 { u32::MAX } else { 0 },
                ..RawCaptureHeader::default()
            };

            tail.extend_from_slice(header.as_bytes());
            tail.extend_from_slice(data);
            tail.resize(tail.len().next_multiple_of(8), 0);
        }

        let record = RawCallRecord {
            header: RawRecord {
                kind,
                size: u32::try_from(size_of::<RawCallRecord>() + tail.len()).expect("small"),
                tid: 11,
                tgid: 10,
            },
            entered: 100,
            exited: 250,
            ret: -2,
            args: [1, 2, 3, 4, 5, 6],
            nr: 257,
            abi: 0,
            flags,
            captures: u16::try_from(captures.len()).expect("small"),
        };

        let mut bytes = record.as_bytes().to_vec();
        bytes.extend_from_slice(&tail);
        bytes
    }

    #[test]
    fn unreadable_signal_info_stays_unknown() {
        let raw = RawSignalRecord {
            header: RawRecord {
                kind: RECORD_SIGNAL,
                size: u32::try_from(size_of::<RawSignalRecord>()).expect("small"),
                tid: 11,
                tgid: 10,
            },
            time: 250,
            signal: 10,
            flags: SIGNAL_INFO_LOST | u32::from(CALL_STACK_LOST),
            info: [0; 48],
        };
        assert_eq!(
            decode(raw.as_bytes()),
            Ok(Record::Event(TraceEvent::Signal {
                thread: Tid::new(11),
                process: Pid::new(10),
                time: 250,
                signal: 10,
                code: None,
                sender: None,
                info: None,
                stack: Some(lost_stack()),
            }))
        );
    }

    #[test]
    fn a_record_of_python_frames_decodes_whole() {
        let header = RawRecord {
            kind: RECORD_PY_STACK,
            size: 24,
            tid: 7,
            tgid: 5,
        };
        let mut bytes = header.as_bytes().to_vec();
        bytes.extend([1; 8]);
        bytes.extend([2; 4]);
        assert_eq!(
            decode(&bytes),
            Ok(Record::Python {
                thread: Tid::new(7),
                record: bytes[..24].to_vec(),
            })
        );
        assert_eq!(decode(&bytes[..20]), Err(DecodeError::Short(20)));
    }

    #[test]
    fn a_stack_taken_as_its_call_began_is_merged_by_that_time() {
        for (entered, interpreted, time) in [(0, 1, None), (5_000, 0, Some(5_000))] {
            let raw = RawStackRecord {
                header: RawRecord {
                    kind: RECORD_STACK,
                    size: u32::try_from(size_of::<RawStackRecord>() + 8).expect("small"),
                    tid: 11,
                    tgid: 10,
                },
                frames: 1,
                copied: 0,
                entered,
                interpreted,
                pad: 0,
                regs: [0; 17],
            };
            let mut bytes = raw.as_bytes().to_vec();
            bytes.extend(0x40_1000_u64.to_le_bytes());
            let record = decode(&bytes).expect("a stack");
            let merged = record.time();
            let Record::Stack(stack) = record else {
                panic!("a stack: {record:?}");
            };
            assert_eq!(
                (stack.chain, stack.interpreted, merged),
                (vec![0x40_1000], interpreted == 1, time)
            );
        }
    }

    #[test]
    fn call_records_decode_with_their_captures_and_reject_overruns() {
        let bytes = call_bytes(RECORD_CALL, 0, &[(1, 0, b"/etc/hosts"), (2, 1, b"abc")]);
        let Ok(Record::Call(call)) = decode(&bytes) else {
            panic!("a call");
        };

        assert_eq!(
            (call.thread, call.process, call.call.name(), call.outcome),
            (
                Tid::new(11),
                Pid::new(10),
                Some("openat"),
                Outcome::Failed(crate::syscalls::Errno(2))
            )
        );
        assert_eq!(call.duration(), Some(150));
        assert_eq!(&*call.captured[0].bytes, b"/etc/hosts");
        assert_eq!(
            call.captured[1].state,
            CaptureState::Truncated { wanted: u32::MAX }
        );

        let mut bytes = call_bytes(RECORD_CALL, 2 | CALL_PROCESS_EXITED, &[]);
        bytes[std::mem::offset_of!(RawCallRecord, nr)..][..4]
            .copy_from_slice(&231_u32.to_ne_bytes());
        let Ok(Record::Call(call)) = decode(&bytes) else {
            panic!("a call");
        };

        assert_eq!(
            (call.outcome, call.entered, call.exited),
            (Outcome::ProcessExited, None, None)
        );
        assert!(call.flags.contains(EventFlags::ENTRY_UNSEEN));

        for flags in [CALL_PROCESS_EXITED, CALL_EXIT_SKIPPED] {
            let Ok(Record::Call(call)) = decode(&call_bytes(RECORD_CALL, flags, &[])) else {
                panic!("a call");
            };
            assert_eq!(
                (
                    call.outcome,
                    call.entered.is_some(),
                    call.exited,
                    call.flags
                ),
                (Outcome::Unavailable, true, None, EventFlags::default()),
                "{flags}"
            );
        }

        let Ok(Record::Call(call)) = decode(&call_bytes(RECORD_CALL, CALL_STACK_LOST, &[])) else {
            panic!("a call");
        };
        let stack = call.stack.expect("a stack that says it was lost");
        assert_eq!(
            (stack.addresses.len(), stack.truncation()),
            (0, Some(Truncation::NoStack))
        );

        let mut bytes = call_bytes(RECORD_CALL, 0, &[(1, 0, b"/etc/hosts")]);
        let header = size_of::<RawCallRecord>();
        bytes[header + 4] = 200;
        assert_eq!(decode(&bytes), Err(DecodeError::Capture(1)));
        assert!(decode(&bytes[..10]).is_err());

        let mut bytes = call_bytes(RECORD_CALL, 0, &[]);
        bytes[std::mem::offset_of!(RawCallRecord, nr)..][..4]
            .copy_from_slice(&0xbfff_ffff_u32.to_ne_bytes());
        assert_eq!(decode(&bytes), Err(DecodeError::Number(0xbfff_ffff)));
    }

    #[test]
    fn copy_rules_reach_the_kernel_as_the_ptrace_engine_follows_them() {
        let options = TraceOptions {
            calls: crate::syscalls::CallSet::none(),
            limits: captures::Limits::default(),
            verbose: false,
            follow: true,
            stacks: None,
            kept_per_second: None,
        };

        let execve = SyscallId::named(Abi::X86_64, "execve").expect("execve");
        let spec = call_spec(execve, &options);

        assert_eq!(
            spec.args[..3]
                .iter()
                .map(|arg| (arg.kind, arg.when))
                .collect::<Vec<_>>(),
            [(1, 0), (3, 0), (4, 0)]
        );
        let read = SyscallId::named(Abi::X86_64, "read").expect("read");
        let spec = call_spec(read, &options);
        assert_eq!(spec.moves, 1);
        assert_eq!(
            (spec.args[1].kind, spec.args[1].when, spec.args[1].count),
            (5, 1, 2)
        );
        assert!(spec.args.iter().all(|arg| arg.limit as usize <= MOST_BYTES));
    }

    #[test]
    fn statistics_fold_over_cpus_and_process_rows_with_their_errnos() {
        let openat = SyscallId::named(Abi::X86_64, "openat").expect("openat");
        let mut one = RawStatValue {
            calls: 3,
            errors: 1,
            timed: 3,
            total_ns: 300,
            min_ns: 50,
            max_ns: 200,
            bytes: 0,
            log2_ns: [0; BUCKETS],
        };

        one.log2_ns[7] = 3;
        let mut two = one;
        two.min_ns = 20;
        let errno = |tgid, tid| RawErrnoKey {
            tid,
            tgid,
            slot: openat.number,
            err: 2,
        };
        let folded = fold(
            Pid::new(7),
            [
                (0, 0, openat, one),
                (0, 0, openat, two),
                (8, 0, openat, one),
                (9, 10, openat, one),
            ],
            [(errno(0, 0), 2), (errno(8, 0), 1), (errno(9, 10), 1)],
        );

        let spilled = &folded.by_call[&(Pid::new(7), Tid::new(0), openat)];
        assert_eq!(
            (
                spilled.calls,
                spilled.min_ns,
                spilled.max_ns,
                spilled.log2_ns[7]
            ),
            (6, 20, 200, 6)
        );
        assert_eq!(spilled.errors_by_errno[&2], 2);

        let child_proc = &folded.by_call[&(Pid::new(8), Tid::new(0), openat)];
        assert_eq!((child_proc.calls, child_proc.errors_by_errno[&2]), (3, 1));

        let thread = &folded.by_call[&(Pid::new(9), Tid::new(10), openat)];
        assert_eq!((thread.calls, thread.errors_by_errno[&2]), (3, 1));
    }

    #[test]
    fn a_call_costs_what_the_programs_still_do_with_it() {
        let copied = CONFIG_STREAM | CONFIG_STACKS | CONFIG_STACK_COPY;
        let walked = CONFIG_STREAM | CONFIG_STACKS;
        let shed = |bits: &[Shed]| Shed(bits.iter().fold(0, |all, bit| all | bit.0));
        assert_eq!(per_call(copied, Shed::default()), COPIED_STACK_NS);
        assert_eq!(per_call(walked, Shed::default()), STACK_NS);
        assert_eq!(per_call(copied, Shed::STACKS), STREAMED_NS);
        assert_eq!(per_call(CONFIG_STREAM, Shed::default()), STREAMED_NS);
        assert_eq!(
            per_call(copied, shed(&[Shed::STACKS, Shed::SAMPLED])),
            COUNTED_NS + STREAMED_NS / 16
        );
        assert_eq!(
            per_call(copied, shed(&[Shed::STACKS, Shed::SAMPLED, Shed::STREAM])),
            COUNTED_NS
        );
        assert_eq!(
            per_call(CONFIG_COUNT | CONFIG_STACKS, Shed::default()),
            COUNTED_NS
        );

        let mut shedding = Shed::default();
        let mut cost = per_call(copied, shedding);
        for rung in [Shed::STACKS, Shed::STRINGS, Shed::SAMPLED, Shed::STREAM] {
            shedding.0 |= rung.0;
            let next = per_call(copied, shedding);
            assert!(next <= cost, "{shedding:?}");
            cost = next;
        }
    }

    #[test]
    fn the_probe_names_what_is_missing() {
        let probe = Probe {
            release: "6.8.0".into(),
            version: Some((6, 8)),
            btf: true,
            capabilities: 0,
            lockdown: None,
            token: None,
            user_namespace: false,
        };

        let message = probe.check().expect_err("unprivileged").to_string();
        assert!(message.contains("has neither"), "{message}");
        assert!(message.contains("--allow-stopping"), "{message}");
        assert!(message.contains(&setcap_command()), "{message}");
        assert!(!message.contains("microscope-bpf"), "{message}");

        let offered = Probe {
            token: Some("/sys/fs/bpf".into()),
            ..probe.clone()
        };

        let message = offered.check().expect_err("unprivileged").to_string();
        assert!(
            message.contains("/sys/fs/bpf offers a BPF token, which microscope cannot use"),
            "{message}"
        );
        let able = Probe {
            capabilities: (1 << CAP_BPF) | (1 << CAP_PERFMON),
            ..probe
        };

        assert!(able.check().is_ok());
        let contained = Probe {
            user_namespace: true,
            ..able.clone()
        };
        assert_eq!(contained.missing(), Some(Missing::UserNamespace));
        let old = Probe {
            version: version("5.10.0-23-amd64"),
            ..able
        };

        assert!(old.check().expect_err("old").to_string().contains("5.15"));
        assert_eq!(version("7.2.5-200.fc44.x86_64"), Some((7, 2)));
    }

    #[test]
    fn setcap_command_formats_and_quotes_binary_paths() {
        use std::path::Path;
        assert_eq!(
            probe::setcap_command_for(Some(Path::new("/usr/local/bin/microscope"))),
            "sudo setcap cap_bpf,cap_perfmon+ep /usr/local/bin/microscope"
        );
        assert_eq!(
            probe::setcap_command_for(Some(Path::new("/tmp/my tools/microscope"))),
            "sudo setcap cap_bpf,cap_perfmon+ep '/tmp/my tools/microscope'"
        );
        assert_eq!(
            probe::setcap_command_for(Some(Path::new("/tmp/a'b/microscope"))),
            "sudo setcap cap_bpf,cap_perfmon+ep '/tmp/a'\\''b/microscope'"
        );
        assert_eq!(
            probe::setcap_command_for(None),
            "sudo setcap cap_bpf,cap_perfmon+ep microscope"
        );
    }

    #[test]
    fn migrated_unreturned_call_pairs_with_entry_from_higher_cpu_ring() {
        use super::abi::RECORD_ENTRY;
        let call = decode(&call_bytes(RECORD_CALL, CALL_EXIT_SKIPPED, &[])).expect("call");
        let (tid, pid, entered) = match &call {
            Record::Call(call) => (call.thread, call.process, call.entered),
            other => panic!("expected call, got {other:?}"),
        };
        let python = Record::Python {
            thread: tid,
            record: vec![1, 2, 3],
        };
        let stack = Record::Stack(SampledStack {
            thread: tid,
            process: pid,
            entered,
            interpreted: true,
            registers: [(crate::unwind::DwarfRegister::new(0), 0); 17],
            chain: Vec::new(),
            copy: Vec::new(),
        });
        let entry = decode(&call_bytes(RECORD_ENTRY, 0, &[(1, 0, b"/etc/hosts")])).expect("entry");
        let mut batch = vec![call, python, stack, entry];
        order_equal_timestamp_entries(&mut batch);
        assert!(matches!(&batch[0], Record::Python { .. }));
        assert!(matches!(&batch[1], Record::Stack(_)));
        assert!(matches!(&batch[2], Record::Entry(_)));
        assert!(matches!(&batch[3], Record::Call(_)));
    }

    #[test]
    fn capped_cpu_ring_clamps_merge_cut_so_migrated_call_never_overtakes_entry_stack() {
        let tid = Tid::new(77);
        let pid = Pid::new(77);
        let call_at = |entered: u64, exited: u64| {
            Record::Call(SyscallEvent {
                thread: tid,
                process: pid,
                call: crate::syscalls::SyscallId::new(crate::syscalls::Abi::X86_64, 0),
                args: [0; 6],
                captured: Vec::new(),
                outcome: crate::syscalls::Outcome::Returned(1),
                entered: Some(entered),
                exited: Some(exited),
                stack: None,
                flags: crate::syscalls::EventFlags::default(),
            })
        };
        let mut ring0: std::collections::VecDeque<Result<Record, &'static str>> =
            (1..=10).map(|t| Ok(call_at(t * 10, t * 10 + 1))).collect();
        ring0.push_back(Ok(Record::Stack(SampledStack {
            thread: tid,
            process: pid,
            entered: Some(200),
            interpreted: false,
            registers: [(crate::unwind::DwarfRegister::new(0), 0); 17],
            chain: Vec::new(),
            copy: Vec::new(),
        })));
        let mut ring1: std::collections::VecDeque<Result<Record, &'static str>> =
            std::collections::VecDeque::from([Ok(call_at(200, 205))]);

        let mut merge = Merge::new(2);
        let mut released = Vec::new();

        // First chunk caps ring 0 at 4 items (`t <= 41`), while ring 1 already holds `t = 205`.
        let b0 = pull_ring_chunk(&mut merge, 0, 4, || ring0.pop_front(), |_| {});
        let b1 = pull_ring_chunk(&mut merge, 1, 4, || ring1.pop_front(), |_| {});
        assert_eq!(b0, Some(40));
        assert_eq!(b1, None);
        let step_cut = [b0, b1].into_iter().flatten().min().or(Some(1_000));
        merge.release(step_cut, Record::time, &mut released);
        assert!(
            released.iter().all(|r| r.time().unwrap_or(0) <= 40),
            "migrated call on ring 1 overtook capped ring 0: {released:?}"
        );

        // Final (`every = true`) drain loops until no ring is capped, releasing Stack(200) before Call(205).
        loop {
            let b0 = pull_ring_chunk(&mut merge, 0, 4, || ring0.pop_front(), |_| {});
            let b1 = pull_ring_chunk(&mut merge, 1, 4, || ring1.pop_front(), |_| {});
            let step_cut = [b0, b1].into_iter().flatten().min();
            merge.release(step_cut, Record::time, &mut released);
            if step_cut.is_none() {
                break;
            }
        }

        let stack_pos = released
            .iter()
            .position(|r| matches!(r, Record::Stack(s) if s.entered == Some(200)))
            .expect("entry stack");
        let call_pos = released
            .iter()
            .position(|r| matches!(r, Record::Call(c) if c.entered == Some(200)))
            .expect("migrated exit call");
        assert!(
            stack_pos < call_pos,
            "stack at {stack_pos}, call at {call_pos}"
        );
    }

    #[test]
    fn retiring_an_exited_process_preserves_its_deferred_perf_mappings() {
        struct NullSink;
        impl Sink for NullSink {
            fn event(&mut self, _: TraceEvent) {}
            fn in_flight(&mut self, _: &[crate::syscalls::InFlight]) {}
            fn counted(&mut self, _: crate::syscalls::stats::Folded) {}
        }

        let own = std::process::id();
        let pid = Pid::new(own);
        let exe = std::fs::read_link("/proc/self/exe").expect("this process's file");
        let mapped = perf::mappings(own)
            .expect("this process's mappings")
            .into_iter()
            .find(|m| m.executable && m.path == exe.as_os_str().as_encoded_bytes())
            .expect("executable mapping");

        let mut body = Vec::new();
        body.extend_from_slice(&own.to_le_bytes());
        body.extend_from_slice(&own.to_le_bytes());
        body.extend_from_slice(&mapped.start.to_le_bytes());
        body.extend_from_slice(&(mapped.end - mapped.start).to_le_bytes());
        body.extend_from_slice(&mapped.file_offset.to_le_bytes());
        let mut device = [0_u8; 24];
        device[8..16].copy_from_slice(&mapped.inode.to_le_bytes());
        body.extend_from_slice(&device);
        body.extend_from_slice(&4_u32.to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(&mapped.path);
        body.push(0);
        while body.len() % 8 != 0 {
            body.push(0);
        }
        let mut sample_id = [0_u8; 32];
        sample_id[8..16].copy_from_slice(&123_456_u64.to_le_bytes());
        body.extend_from_slice(&sample_id);

        let total_len = u16::try_from(8 + body.len()).expect("record length");
        let mut raw = Vec::with_capacity(usize::from(total_len));
        raw.extend_from_slice(&10_u32.to_le_bytes());
        raw.extend_from_slice(&0_u16.to_le_bytes());
        raw.extend_from_slice(&total_len.to_le_bytes());
        raw.extend_from_slice(&body);

        let stacks = super::super::stacks::SharedStacks::default();
        let mut sink = NullSink;
        let mut reader = Reader {
            sink: &mut sink,
            follow: true,
            live: BTreeMap::new(),
            retiring: Vec::new(),
            traced: BTreeSet::from([own]),
            mapping_pids: BTreeSet::from([pid]),
            first: pid,
            end: None,
            entries: BTreeMap::new(),
            stacks: Some(stacks.clone()),
            pairs: Pairs::default(),
            layouts: None,
            v8_layouts: None,
            go_layouts: None,
            laid_out: BTreeSet::new(),
            checked_layout: BTreeSet::new(),
            mappings: Vec::new(),
            batch: Vec::new(),
            perf: Vec::new(),
            perf_deferred: raw,
            lost: [0; 5],
            untrusted: 0,
            unwinder: None,
            pending: std::collections::VecDeque::new(),
            merge: Merge::new(0),
            arrived: std::collections::VecDeque::new(),
            next_job: 0,
        };

        reader.retire_process(pid);
        let perf_records = reader.collect_perf_records();
        assert_eq!(perf_records.len(), 1);
        reader.apply_perf_range(&perf_records, 0, perf_records.len());

        let tracked = stacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .processes()
            .contains(&pid);
        assert!(tracked);
    }
}
