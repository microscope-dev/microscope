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

use super::super::bpf::sampler::{PythonLayouts, V8Layouts};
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
pub use probe::{Attachment, BpfError, Missing, Probe, fdinfo};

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
    let roots: Vec<u32> = match &start {
        Start::Attach(pids) => pids.clone(),
        Start::Held(pid) => vec![*pid],
    };
    let mut targeted = BTreeSet::new();
    let Begun {
        first,
        live,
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
    let initial_lost = loaded.lost();
    let mut reader = Reader {
        sink,
        follow: options.follow,
        live,
        traced,
        mapping_pids,
        first,
        end: None,
        entries: BTreeMap::new(),
        stacks: options.stacks.clone(),
        pairs: Pairs::default(),
        layouts: None,
        v8_layouts: None,
        laid_out: BTreeSet::new(),
        checked_layout: BTreeSet::new(),
        mappings,
        batch: Vec::new(),
        perf: Vec::new(),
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

    let result = reader.run(loaded, stop);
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
            sink.attached(pid);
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
                sink.attached(process);
                if let Some(stacks) = &options.stacks {
                    stacks
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .read_maps(Pid::new(process));
                }
            }

            Pid::new(first_pid)
        }
    };

    Ok(Begun {
        first,
        live,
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
    traced: BTreeSet<u32>,
    mapping_pids: BTreeSet<Pid>,
    first: Pid,
    end: Option<ProcessEnd>,

    entries: BTreeMap<Tid, SyscallEvent>,

    stacks: Option<super::stacks::SharedStacks>,

    pairs: Pairs,

    layouts: Option<PythonLayouts>,
    v8_layouts: Option<V8Layouts>,
    laid_out: BTreeSet<Pid>,
    checked_layout: BTreeSet<Pid>,

    mappings: Vec<perf::Events>,
    batch: Vec<Record>,
    perf: Vec<u8>,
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
    fn run(&mut self, loaded: &mut Loaded, stop: &AtomicBool) -> Result<(), BpfError> {
        let mut rings = std::mem::take(&mut loaded.rings);
        self.merge = Merge::new(rings.len());

        if self.stacks.is_some() {
            self.layouts = loaded.layouts.take();
            self.v8_layouts = loaded.v8_layouts.take();
        }
        let outcome = self.run_loop(loaded, &mut rings, stop);
        loaded.rings = rings;
        if let Some(layouts) = self.layouts.take() {
            loaded.layouts = Some(layouts);
        }
        if let Some(v8_layouts) = self.v8_layouts.take() {
            loaded.v8_layouts = Some(v8_layouts);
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
            self.drain(rings, false);
            self.release(Until::Waiting);
            for pid in gone {
                self.live.remove(&pid);
                self.forget_process(pid);
            }

            if self.live.is_empty() {
                self.drain(rings, true);
                self.release(Until::None);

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
        for (call, _) in unfinished {
            let taken = self.pairs.waiting(call.thread, call.entered);
            let unwound = self.unwind(taken, None);
            self.emit_unwound(TraceEvent::Call(call), unwound);
        }
        self.release(Until::None);

        for (_, entry) in std::mem::take(&mut self.entries) {
            self.sink.event(TraceEvent::Call(entry));
        }

        Ok(())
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
        let cut = (!every).then(|| monotonic().saturating_sub(SETTLED_NS));
        for (index, ring) in rings.iter_mut().enumerate() {
            let mut taken = 0;
            while taken < MOST_DRAINED
                && let Some(item) = ring.next()
            {
                taken += 1;
                match decode(&item) {
                    Ok(record) => self.merge.push(index, record),
                    #[cfg_attr(not(debug_assertions), expect(unused_variables))]
                    Err(error) => {
                        record!("syscalls bpf: undecodable record: {error}");
                        self.emit(TraceEvent::Lost {
                            time: monotonic(),
                            count: 1,
                            why: Loss::Dropped,
                        });
                    }
                }
            }
        }

        let mut batch = std::mem::take(&mut self.batch);
        self.merge.release(cut, Record::time, &mut batch);
        self.map();
        self.lay_out();
        for record in std::mem::take(&mut batch) {
            self.handle(record);
            if self.pending.len() >= MOST_PENDING {
                self.release(Until::Fewer(MOST_PENDING / 2));
            }
        }

        self.batch = batch;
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

    fn map(&mut self) {
        let Some(stacks) = self.stacks.clone() else {
            return;
        };

        self.perf.clear();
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
        while let Some(Ok((record, length))) = self.perf.get(offset..).and_then(perf::decode::next)
        {
            let changes = match record {
                perf::decode::Record::Mmap(mmap) => {
                    mmap.executable && self.mapping_pids.contains(&mmap.pid)
                }
                perf::decode::Record::Comm { pid, exec, .. } => {
                    exec && self.mapping_pids.contains(&pid)
                }
                perf::decode::Record::Fork { pid, ppid, .. } => {
                    pid != ppid && self.follow && self.mapping_pids.contains(&ppid)
                }
                perf::decode::Record::Exit { pid, tid, .. } => {
                    pid.get() == tid.get() && self.mapping_pids.contains(&pid)
                }
                _ => false,
            };
            if changes {
                records.push((record.time().unwrap_or(0), offset));
            }
            offset += length;
        }

        if records.is_empty() {
            return;
        }

        records.sort_unstable();
        self.release(Until::None);
        let mut stacks = stacks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut fresh = Vec::new();
        let mut mapped = Vec::new();
        let mut exited = Vec::new();
        for (_, offset) in records {
            match self.perf.get(offset..).and_then(perf::decode::next) {
                Some(Ok((perf::decode::Record::Mmap(mmap), _))) if mmap.executable => {
                    stacks.mapped(&mmap);
                    mapped.push(mmap.pid);
                }

                Some(Ok((
                    perf::decode::Record::Comm {
                        pid, exec: true, ..
                    },
                    _,
                ))) => {
                    stacks.forget(pid);
                    fresh.push(pid);
                }
                Some(Ok((perf::decode::Record::Fork { pid, ppid, .. }, _))) if pid != ppid => {
                    stacks.forked(ppid, pid);
                    fresh.push(pid);
                }
                Some(Ok((perf::decode::Record::Exit { pid, tid, .. }, _)))
                    if pid.get() == tid.get() =>
                {
                    stacks.forget(pid);
                    exited.push(pid);
                }
                _ => {}
            }
        }

        drop(stacks);
        for process in mapped {
            self.checked_layout.remove(&process);
        }
        for process in fresh {
            self.forget_layout(process);
            self.laid_out.remove(&process);
            self.checked_layout.remove(&process);
        }
        for process in exited {
            self.mapping_pids.remove(&process);
            self.forget_layout(process);
            self.laid_out.remove(&process);
            self.checked_layout.remove(&process);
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

    fn forget_process(&mut self, process: Pid) {
        self.mapping_pids.remove(&process);
        self.forget_layout(process);
        self.laid_out.remove(&process);
        self.checked_layout.remove(&process);
        if let Some(stacks) = &self.stacks {
            stacks
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .forget(process);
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
                        self.traced.insert(process.get());
                        self.mapping_pids.insert(process);
                        self.checked_layout.remove(&process);
                        self.live.insert(process, exits(process.get()));
                    }

                    TraceEvent::Exit { process, end, .. } => {
                        if *process == self.first {
                            self.end = Some(*end);
                        }

                        self.live.remove(process);
                        self.forget_process(*process);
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
                    entered, args, nr, tgid, exec_tid, abi, flags, stacked, known, capped, pad,
                    session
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
}
