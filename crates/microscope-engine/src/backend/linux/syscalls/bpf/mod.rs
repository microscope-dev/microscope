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
use crate::process_atlas::sampler_wire::go_stacks;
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
    bpf_stacks: false,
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

    waiting: Option<u64>,
}

#[derive(Clone, Copy)]
enum Until {
    Waiting,

    Fewer(usize),

    None,
}

enum Unwound {
    Now(Option<CallStack>),
    Later(u64),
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
                #[cfg_attr(
                    not(debug_assertions),
                    expect(
                        unused_variables,
                        reason = "why is only logged via debug-only record! macro"
                    )
                )]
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
        let runtime = python;
        let Some(unwinder) = &self.unwinder else {
            let go = go_stacks(runtime.as_deref());
            return Unwound::Now(Some(stacks.unwind_sampled(
                sampled.process,
                SampledState {
                    registers: &sampled.registers,
                    stack: &sampled.copy,
                    chain: &sampled.chain,
                    others: go.as_ref().map(|go| go as _),
                },
                runtime.as_deref(),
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
            runtime,
        };
        if unwinder.send(job) {
            Unwound::Later(id)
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
            Unwound::Later(id) => self.pending.push_back(Pending {
                event,
                waiting: Some(id),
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
            if let Some(id) = waiting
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
                let go = go_stacks(done.runtime.as_deref());
                let stack = stacks.finish_sampled(
                    done.sampled.process,
                    SampledState {
                        registers: &done.sampled.registers,
                        stack: &done.sampled.copy,
                        chain: &done.sampled.chain,
                        others: go.as_ref().map(|go| go as _),
                    },
                    (&done.unwinding, unwound),
                    done.runtime.as_deref(),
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
mod tests;
