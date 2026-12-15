//! Runs BPF or `ptrace` syscall tracing alongside `perf` profiling, bridging
//! live budget shedding, windowed retention, and final capture merging.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::ladder::Rung;
use super::{Cuts, Preset, RecordOptions, Stopping};
use crate::backend::syscall_engines::bpf::{self, BpfOptions, Exceptions, Shed};
use crate::backend::syscall_engines::capture::SyscallCapture;
use crate::backend::syscall_engines::stacks::SharedStacks;
use crate::backend::syscall_engines::{Sink, Target, TraceOptions, proc as proc_syscalls, ptrace};
use crate::capture::Capture;
use crate::capture::builder::CaptureBuilder;
use crate::syscalls::captures::Limits;
use crate::syscalls::fds::{self, FdTable};
use crate::syscalls::filter::{self, Filter};
use crate::syscalls::specs::{self, Class, Ret};
use crate::syscalls::stats::Folded;
use crate::syscalls::{
    CallSet, Errno, InFlight, Loss, Outcome, SyscallEvent, SyscallId, TraceEvent,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum SyscallLevel {
    Off,

    Sampled,

    Counts,

    Calls,

    Full,
}

impl SyscallLevel {
    pub const ALL: [Self; 5] = [
        Self::Off,
        Self::Sampled,
        Self::Counts,
        Self::Calls,
        Self::Full,
    ];

    #[must_use]
    pub const fn of(preset: Preset) -> Self {
        match preset {
            Preset::Production | Preset::Development => Self::Counts,
            Preset::Maximum => Self::Full,
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Sampled => "sampled",
            Self::Counts => "counts",
            Self::Calls => "calls",
            Self::Full => "full",
        }
    }
}

impl std::fmt::Display for SyscallLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

impl std::str::FromStr for SyscallLevel {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|level| level.name() == name)
            .ok_or_else(|| {
                format!("no level {name:?}: choose off, sampled, counts, calls, or full")
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyscallEngine {
    #[default]
    Bpf,

    Ptrace,

    Proc,
}

impl SyscallEngine {
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Bpf => "bpf",
            Self::Ptrace => "ptrace",
            Self::Proc => "proc",
        }
    }
}

impl std::str::FromStr for SyscallEngine {
    type Err = String;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        match name {
            "bpf" => Ok(Self::Bpf),
            "ptrace" => Ok(Self::Ptrace),
            "proc" => Ok(Self::Proc),
            _ => Err(format!("no engine {name:?}: choose bpf, ptrace, or proc")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyscallOptions {
    pub level: SyscallLevel,

    pub asked: bool,
    pub(super) engine: SyscallEngine,

    pub filter: Option<(String, Filter)>,

    pub slow: Duration,

    pub kept_per_second: Option<u32>,

    pub save_on: SaveOn,

    pub print: Option<Printer>,

    pub shared_bpf: Option<SharedBpfEngine>,

    pub max_ring_bytes: Option<u32>,

    pub unavailable: Option<String>,
}

impl SyscallOptions {
    #[must_use]
    pub const fn preset(preset: Preset) -> Self {
        Self {
            level: SyscallLevel::of(preset),
            asked: false,
            engine: SyscallEngine::Bpf,
            filter: None,
            slow: Duration::from_millis(10),
            kept_per_second: None,
            save_on: SaveOn {
                slow: None,
                errnos: Vec::new(),
            },
            print: None,
            shared_bpf: None,
            max_ring_bytes: None,
            unavailable: None,
        }
    }

    pub fn check(&self) -> Result<(), String> {
        if self.engine == SyscallEngine::Ptrace && self.level == SyscallLevel::Counts {
            return Err(
                "without BPF, system calls are traced with ptrace, which cannot count calls \
                 without stopping each one; record --syscalls calls"
                    .to_owned(),
            );
        }

        if self.kept_per_second.is_some() && self.level < SyscallLevel::Calls {
            return Err(format!(
                "[record] syscall-cap caps --syscalls calls or full: --syscalls {} keeps \
                 only failed and slow calls, already capped at {KEPT_PER_SECOND} a second",
                self.level
            ));
        }

        Ok(())
    }

    pub fn resolve(&mut self, stopping: Stopping) -> Result<Option<super::RecordNote>, String> {
        if self.level == SyscallLevel::Sampled {
            self.engine = SyscallEngine::Proc;
            self.check()?;
            return Ok(None);
        }

        self.engine = SyscallEngine::Bpf;
        self.check()?;
        if self.level == SyscallLevel::Off {
            return Ok(None);
        }

        let probe = bpf::Probe::read();
        let Some(missing) = probe.missing() else {
            return Ok(None);
        };

        if stopping == Stopping::Allowed {
            self.engine = SyscallEngine::Ptrace;
            if !self.asked && self.level == SyscallLevel::Counts {
                self.level = SyscallLevel::Calls;
            }
            self.check()?;
            return Ok(Some(super::RecordNote::SyscallsPtrace {
                why: format!("{missing}"),
            }));
        }

        if self.asked {
            return Err(probe
                .check()
                .err()
                .map_or_else(|| missing.to_string(), |error| error.to_string()));
        }

        let why = format!("{missing}");
        let needs_capabilities = matches!(missing, bpf::Missing::Privileges(_));
        self.level = SyscallLevel::Off;
        self.unavailable = Some(why.clone());
        Ok(Some(super::RecordNote::SyscallsUnavailable {
            why,
            needs_capabilities,
        }))
    }

    /// Returns the syscall set to intercept, adding `fds::followed` whenever a
    /// path/fd filter is active or any selected call names files, so `FdTable`
    /// stays accurate.
    pub(super) fn traced(&self) -> CallSet {
        let Some((_, filter)) = &self.filter else {
            return CallSet::all();
        };

        let mut calls = filter.calls.clone();
        if !filter.paths.is_empty() || filter.fds.is_some() || calls.iter().any(names_files) {
            for call in fds::followed() {
                calls.insert(call);
            }
        }

        calls
    }

    pub(super) fn single_fd(&self) -> Option<u32> {
        let (_, filter) = self.filter.as_ref()?;
        if !filter.paths.is_empty() {
            return None;
        }
        let fds = filter.fds.as_ref()?;
        if fds.len() != 1 {
            return None;
        }
        fds.iter()
            .next()
            .copied()
            .and_then(|fd| u32::try_from(fd).ok())
    }

    pub(super) fn settings(&self) -> Vec<(&'static str, String)> {
        let mut settings = vec![("syscalls", self.level.name().to_owned())];
        if let Some(why) = &self.unavailable {
            settings.push(("syscalls not recorded", why.clone()));
        }

        if self.level != SyscallLevel::Off {
            settings.push(("syscall engine", self.engine.name().to_owned()));
            if let Some((text, _)) = &self.filter {
                settings.push(("syscall filter", text.clone()));
            }

            if self.level == SyscallLevel::Counts {
                settings.push(("syscall slow", format!("{:?}", self.slow)));
                settings.push(("syscall cap", format!("{KEPT_PER_SECOND}/s")));
                settings.push(("syscall examples", format!("{EXAMPLES_PER_MINUTE}/min")));
            } else if let Some(most) = self.kept_per_second {
                settings.push(("syscall cap", format!("{most}/s")));
            }
        }

        settings
    }
}

pub(super) struct SyscallTrace {
    stop: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<Result<(), String>>>,
    ended: Mutex<std::sync::mpsc::Receiver<()>>,
    shared: Arc<Mutex<Shared>>,
    stacks: Option<SharedStacks>,
    level: SyscallLevel,
    engine: SyscallEngine,
    budget: Arc<Budgeted>,
}

impl Drop for SyscallTrace {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

#[derive(Default)]
struct Budgeted {
    shed: AtomicU8,
    calls: AtomicU64,
    kernel: AtomicU64,
}

struct Shared {
    events: VecDeque<TraceEvent>,

    counted: VecDeque<(u64, Folded)>,

    settings: Vec<(String, String)>,

    window: Option<u64>,
    held_for: Option<u64>,
    dropped: u64,

    flushing: bool,
    flush_every: u64,
    last_flush: u64,

    trigger: Option<String>,
    saving: Option<String>,
    quiet_until: u64,

    blocked: Vec<InFlight>,
    blocked_at: u64,
}

#[derive(Clone)]
pub struct Printer(pub Arc<dyn Fn(&TraceEvent) + Send + Sync>);

impl std::fmt::Debug for Printer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Printer")
    }
}

impl PartialEq for Printer {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Printer {}

#[derive(Clone, Default)]
pub struct SharedBpfEngine {
    engine: Arc<Mutex<Option<bpf::Engine>>>,
    load_failed: Arc<AtomicBool>,
}

impl SharedBpfEngine {
    #[must_use]
    pub fn empty() -> Self {
        Self {
            engine: Arc::new(Mutex::new(None)),
            load_failed: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn available() -> Result<Self, bpf::BpfError> {
        bpf::Probe::read().check()?;
        Ok(Self::empty())
    }

    #[must_use]
    pub fn load_failed(&self) -> bool {
        self.load_failed.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn session(&self) -> Option<u32> {
        self.engine
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(bpf::Engine::session)
    }

    pub fn load(stack_copy: bool) -> Result<Self, bpf::BpfError> {
        let trace = TraceOptions {
            calls: CallSet::all(),
            limits: Limits::default(),
            verbose: false,
            follow: true,
            stacks: Some(SharedStacks::default()),
            kept_per_second: None,
        };
        let engine = BpfOptions {
            count_only: true,
            thread_stats: false,
            stack_copy,
            exceptions: None,
            streamed_per_second: None,
            max_ring_bytes: None,
            initial_go_layout: None,
        };
        Ok(Self {
            engine: Arc::new(Mutex::new(Some(bpf::Engine::load(&trace, engine)?))),
            load_failed: Arc::new(AtomicBool::new(false)),
        })
    }
}

impl std::fmt::Debug for SharedBpfEngine {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SharedBpfEngine")
    }
}

impl PartialEq for SharedBpfEngine {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.engine, &other.engine)
    }
}

impl Eq for SharedBpfEngine {}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SaveOn {
    pub slow: Option<Duration>,

    pub errnos: Vec<Errno>,
}

impl SaveOn {
    #[must_use]
    pub const fn any(&self) -> bool {
        self.slow.is_some() || !self.errnos.is_empty()
    }

    fn reason(&self, call: &SyscallEvent) -> Option<String> {
        let name = call.call.display_name();
        if let (Some(slow), Some(took)) = (self.slow, call.duration())
            && Duration::from_nanos(took) >= slow
        {
            #[expect(clippy::cast_precision_loss, reason = "milliseconds to show")]
            return Some(format!("{name} took {:.1} ms", took as f64 / 1e6));
        }

        match call.outcome {
            Outcome::Failed(errno) if self.errnos.contains(&errno) => {
                Some(format!("{name} failed with errno {}", errno.0))
            }
            _ => None,
        }
    }
}

struct Held {
    shared: Arc<Mutex<Shared>>,
    stacks: Option<SharedStacks>,
    budget: Arc<Budgeted>,
    ready: Option<std::sync::mpsc::Sender<()>>,
    filter: Option<Filter>,
    fds: FdTable,
    launching: Option<crate::model::Pid>,

    save_on: SaveOn,
    quiet: u64,
    print: Option<Printer>,

    watched: bool,
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Held {
    fn keeps(&mut self, event: &TraceEvent) -> bool {
        let fds = &self.fds;
        let kept = self.filter.as_ref().is_none_or(|filter| match event {
            TraceEvent::Call(call) => {
                let paths = filter::paths(call);
                let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
                filter.shows(call, &paths, &|fd| {
                    fds.describe(call.process, fd)
                        .map(|description| description.text.to_string())
                })
            }
            TraceEvent::Signal { signal, .. } => filter.signals.contains(signal),
            _ => true,
        });

        self.fds.apply(event);
        kept
    }
}

const KEPT_PER_SECOND: u32 = 2000;

const EXAMPLES_PER_MINUTE: u32 = 10;

const BLOCKED_AFTER: u64 = 1_000_000;

pub const BLOCKED_AT: &str = "syscalls blocked at";

const FLUSH_EVERY: u64 = 1_000_000_000;

const HELD_SEGMENTS: u32 = 8;

// Hands each call that would trigger a save over late, as a reader behind on a
// loaded machine does, so tests can make the trigger arrive after the program.
#[cfg(debug_assertions)]
const TRIGGER_DELAY_MS: &str = "MICROSCOPE_TEST_TRIGGER_DELAY_MS";

impl Sink for Held {
    fn event(&mut self, event: TraceEvent) {
        if !self.keeps(&event) {
            return;
        }

        if let Some(print) = &self.print {
            (print.0)(&event);
        }

        let is_launch_exec = match &event {
            TraceEvent::Call(call) => {
                self.launching == Some(call.process)
                    && matches!(call.call.name(), Some("execve" | "execveat"))
            }
            _ => false,
        };
        if is_launch_exec {
            self.launching = None;
        }

        let reason = match &event {
            TraceEvent::Call(call) if !is_launch_exec => self.save_on.reason(call),
            _ => None,
        };
        #[cfg(debug_assertions)]
        if reason.is_some()
            && let Some(ms) = std::env::var(TRIGGER_DELAY_MS)
                .ok()
                .and_then(|ms| ms.parse().ok())
        {
            std::thread::sleep(Duration::from_millis(ms));
        }
        let mut shared = lock(&self.shared);
        let time = event.time();
        if let Some(reason) = reason
            && shared.trigger.is_none()
            && time >= shared.quiet_until
        {
            shared.trigger = Some(reason);
            shared.quiet_until = time.saturating_add(self.quiet);
        }

        shared.events.push_back(event);
        let mut evicted_any = false;
        if let Some(held_for) = shared.held_for {
            let oldest = time.saturating_sub(held_for);
            while let Some(stale) = shared.events.pop_front_if(|event| event.time() < oldest) {
                evicted_any = true;
                shared.dropped += match stale {
                    TraceEvent::Lost { count, .. } => count,
                    _ => 1,
                };
            }
        }
        if evicted_any {
            reap_exited_stacks(&shared, self.stacks.as_ref());
        }
        drop(shared);
    }

    fn attached_by(&mut self, attachment: &bpf::Attachment) {
        let mut shared = lock(&self.shared);
        shared
            .settings
            .push(("syscall hook".into(), attachment.name().into()));
        shared
            .settings
            .push(("syscall hook reason".into(), attachment.reason.clone()));
    }

    fn attached(&mut self, _process: u32) {
        if let Some(ready) = self.ready.take() {
            let _ = ready.send(());
        }
    }

    fn in_flight(&mut self, calls: &[InFlight]) {
        let kept = calls.iter().filter(|call| {
            self.filter
                .as_ref()
                .is_none_or(|filter| filter.calls.contains(call.call))
        });
        let mut shared = lock(&self.shared);
        shared.blocked.clear();
        shared.blocked.extend(kept.copied());
        shared.blocked_at = super::session::monotonic();
    }

    fn in_flight_after(&self) -> Option<u64> {
        self.watched.then_some(BLOCKED_AFTER)
    }

    fn segment_due(&mut self, time: u64) -> bool {
        let mut shared = lock(&self.shared);
        let due = shared.flushing && time.saturating_sub(shared.last_flush) >= shared.flush_every;
        if due {
            shared.last_flush = time;
        }

        due
    }

    fn counted(&mut self, stats: Folded) {
        let time = super::session::monotonic();
        lock(&self.shared).counted.push_back((time, stats));
    }

    fn shed(&self) -> Shed {
        Shed(self.budget.shed.load(Ordering::Relaxed))
    }

    fn cost(&mut self, calls: u64, nanoseconds: u64) {
        self.budget.calls.store(calls, Ordering::Relaxed);
        self.budget.kernel.store(nanoseconds, Ordering::Relaxed);
    }
}

#[derive(Debug, Clone)]
pub(super) enum Traced {
    Held(u32),

    Running(u32),

    RunningMany { pids: Vec<u32>, follow: bool },
}

impl SyscallTrace {
    #[expect(
        clippy::too_many_lines,
        reason = "configures BPF/ptrace options, shared state, and spawns the syscall trace thread"
    )]
    pub(super) fn beside(
        traced: Traced,
        recording: &RecordOptions,
        stack_bytes: u32,
        watched: bool,
        initial_go_layout: Option<crate::backend::bpf::sampler::RawGoLayout>,
    ) -> Result<Option<Self>, String> {
        let _span = crate::span!("record syscalls start");
        let options = &recording.syscalls;
        let level = options.level;
        if level == SyscallLevel::Off {
            return Ok(None);
        }

        let stack_copy = stack_bytes > super::SMALL_STACK_COPY;
        let limits = match level {
            SyscallLevel::Full => Limits {
                string: 4096,
                dump: 4096,
                elements: 64,
            },
            SyscallLevel::Off
            | SyscallLevel::Sampled
            | SyscallLevel::Counts
            | SyscallLevel::Calls => Limits::default(),
        };

        let streams = level >= SyscallLevel::Calls;
        let follow = match &traced {
            Traced::RunningMany { follow, .. } => *follow,
            Traced::Held(_) | Traced::Running(_) => true,
        };
        let trace = TraceOptions {
            calls: options.traced(),
            limits,
            verbose: level == SyscallLevel::Full,
            follow,
            stacks: Some(SharedStacks::default()),
            kept_per_second: options.kept_per_second,
        };
        let engine = BpfOptions {
            count_only: !streams,
            thread_stats: streams,
            stack_copy,
            exceptions: Some(Exceptions {
                slow: options
                    .save_on
                    .slow
                    .map_or(options.slow, |slow| slow.min(options.slow)),
                per_second: KEPT_PER_SECOND,
                examples_per_minute: (!streams).then_some(EXAMPLES_PER_MINUTE),
            }),
            streamed_per_second: options.kept_per_second,
            max_ring_bytes: options.max_ring_bytes,
            initial_go_layout,
        };

        let stacks = trace.stacks.clone();
        let shared = Arc::new(Mutex::new(Shared {
            events: VecDeque::new(),
            counted: VecDeque::new(),
            settings: Vec::new(),
            window: match recording.cuts {
                Cuts::Window(span) => Some(u64::try_from(span.as_nanos()).unwrap_or(u64::MAX)),
                Cuts::Whole | Cuts::Segments(_) => None,
            },
            held_for: match recording.cuts {
                Cuts::Segments(span) => {
                    Some(u64::try_from((span * HELD_SEGMENTS).as_nanos()).unwrap_or(u64::MAX))
                }
                Cuts::Whole | Cuts::Window(_) => None,
            },
            dropped: 0,
            flushing: recording.cuts != Cuts::Whole,
            flush_every: match recording.cuts {
                Cuts::Whole => 0,
                Cuts::Window(_) => FLUSH_EVERY,
                Cuts::Segments(span) => u64::try_from(
                    (span / 2)
                        .clamp(Duration::from_secs(1), Duration::from_secs(10))
                        .as_nanos(),
                )
                .unwrap_or(FLUSH_EVERY),
            },
            last_flush: 0,
            trigger: None,
            saving: None,
            quiet_until: 0,
            blocked: Vec::new(),
            blocked_at: 0,
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let budget = Arc::new(Budgeted::default());
        let (ready, seen) = std::sync::mpsc::channel();
        let (ending, ended) = std::sync::mpsc::channel::<()>();
        let stopped = Arc::clone(&stop);
        let launching = match &traced {
            Traced::Held(pid) => Some(crate::model::Pid::new(*pid)),
            Traced::Running(_) | Traced::RunningMany { .. } => None,
        };
        let mut sink = Held {
            shared: Arc::clone(&shared),
            stacks: stacks.clone(),
            budget: Arc::clone(&budget),
            ready: Some(ready),
            filter: options.filter.as_ref().map(|(_, filter)| filter.clone()),
            fds: FdTable::default(),
            launching,
            save_on: options.save_on.clone(),
            print: options.print.clone(),
            quiet: match recording.cuts {
                Cuts::Window(span) | Cuts::Segments(span) => {
                    u64::try_from(span.as_nanos()).unwrap_or(u64::MAX)
                }
                Cuts::Whole => 0,
            },
            watched,
        };

        let engine = match options.engine {
            SyscallEngine::Bpf => RunEngine::Bpf(engine),
            SyscallEngine::Ptrace => RunEngine::Ptrace,
            SyscallEngine::Proc => RunEngine::Proc {
                interval: recording
                    .snapshots
                    .unwrap_or(proc_syscalls::DEFAULT_INTERVAL),
            },
        };
        let shared_bpf = options.shared_bpf.clone();
        let thread = std::thread::Builder::new()
            .name("microscope-record-syscalls".into())
            .spawn(move || {
                let _ending = ending;
                run(traced, engine, shared_bpf, &trace, &stopped, &mut sink)
            })
            .map_err(|error| error.to_string())?;
        if seen.recv().is_ok() {
            return Ok(Some(Self {
                stop,
                thread: Some(thread),
                ended: Mutex::new(ended),
                shared,
                stacks,
                level,
                engine: options.engine,
                budget,
            }));
        }

        Err(match thread.join() {
            Ok(Err(why)) => why,
            _ => "the trace ended before it began".to_owned(),
        })
    }

    pub(super) fn rungs(&self) -> Vec<Rung> {
        let mut rungs = Vec::new();
        if self.engine != SyscallEngine::Bpf {
            return rungs;
        }

        if self.level >= SyscallLevel::Calls {
            rungs.extend([Rung::Stacks, Rung::Sampled, Rung::ExceptionsOnly]);
        }

        if self.level == SyscallLevel::Full {
            rungs.push(Rung::Strings);
        }

        rungs
    }

    pub(super) fn shed(&self, shed: &[Rung]) {
        let bits = shed
            .iter()
            .map(|rung| match rung {
                Rung::Stacks => Shed::STACKS.0,
                Rung::Strings => Shed::STRINGS.0,
                Rung::Sampled => Shed::SAMPLED.0,
                Rung::ExceptionsOnly => Shed::STREAM.0,
            })
            .fold(0, |bits, bit| bits | bit);
        self.budget.shed.store(bits, Ordering::Relaxed);
    }

    pub(super) fn cost(&self) -> (u64, Duration) {
        (
            self.budget.calls.load(Ordering::Relaxed),
            Duration::from_nanos(self.budget.kernel.load(Ordering::Relaxed)),
        )
    }

    // Ends the trace and waits until its reader has handed over every call,
    // so a trigger the last calls set is seen before the recording's last save.
    pub(super) fn settle(&self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self
            .ended
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .recv();
    }

    pub(super) fn take_trigger(&self) -> bool {
        let mut shared = lock(&self.shared);
        let Some(reason) = shared.trigger.take() else {
            return false;
        };

        shared.saving = Some(reason);
        true
    }

    pub(super) fn cut(&self, samples: &Capture) -> Capture {
        cut(
            &self.shared,
            self.stacks.as_ref(),
            samples,
            Taken::Span,
            self.level == SyscallLevel::Counts,
        )
    }

    pub(super) fn live(&self, samples: &Capture) -> Capture {
        cut(
            &self.shared,
            self.stacks.as_ref(),
            samples,
            Taken::Live,
            self.level == SyscallLevel::Counts,
        )
    }

    pub(super) fn merge(mut self, samples: &Capture) -> Result<Capture, String> {
        let _span = crate::span!("record syscalls merge");
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| "the system call trace panicked".to_owned())??;
        }
        Ok(cut(
            &self.shared,
            self.stacks.as_ref(),
            samples,
            Taken::Rest,
            self.level == SyscallLevel::Counts,
        ))
    }
}

fn names_files(call: SyscallId) -> bool {
    specs::spec(call).is_some_and(|spec| {
        spec.ret == Ret::Fd
            || spec.classes.contains(Class::Net)
            || spec.classes.contains(Class::Desc)
            || spec.classes.contains(Class::File)
    })
}

enum RunEngine {
    Bpf(BpfOptions),
    Ptrace,
    Proc { interval: Duration },
}

#[expect(
    clippy::too_many_lines,
    reason = "dispatches held, single-PID, and multi-PID traces across BPF, ptrace, and proc engines"
)]
fn run(
    traced: Traced,
    engine: RunEngine,
    shared_bpf: Option<SharedBpfEngine>,
    trace: &TraceOptions,
    stop: &AtomicBool,
    sink: &mut Held,
) -> Result<(), String> {
    let ended = match (traced, engine) {
        (Traced::Held(pid), RunEngine::Bpf(engine)) => {
            if let Some(shared) = shared_bpf {
                let mut guard = shared.engine.lock().unwrap_or_else(PoisonError::into_inner);
                if guard
                    .as_ref()
                    .is_none_or(|loaded| !loaded.compatible(trace, engine))
                {
                    *guard = None;
                    match bpf::Engine::load(trace, engine) {
                        Ok(loaded) => *guard = Some(loaded),
                        Err(error) => {
                            shared.load_failed.store(true, Ordering::Relaxed);
                            return Err(error.to_string());
                        }
                    }
                }
                guard.as_mut().map_or_else(
                    || Err("the shared BPF engine failed to initialize".to_owned()),
                    |loaded| {
                        loaded
                            .trace_held(pid, trace, engine, stop, sink)
                            .map_err(|error| error.to_string())
                    },
                )
            } else {
                bpf::trace_held(pid, trace, engine, stop, sink).map_err(|error| error.to_string())
            }
        }
        (Traced::Running(pid), RunEngine::Bpf(engine)) => {
            if let Some(shared) = shared_bpf {
                let mut guard = shared.engine.lock().unwrap_or_else(PoisonError::into_inner);
                if guard
                    .as_ref()
                    .is_none_or(|loaded| !loaded.compatible(trace, engine))
                {
                    *guard = None;
                    match bpf::Engine::load(trace, engine) {
                        Ok(loaded) => *guard = Some(loaded),
                        Err(error) => {
                            shared.load_failed.store(true, Ordering::Relaxed);
                            return Err(error.to_string());
                        }
                    }
                }
                guard.as_mut().map_or_else(
                    || Err("the shared BPF engine failed to initialize".to_owned()),
                    |loaded| {
                        loaded
                            .trace_running(pid, trace, engine, stop, sink)
                            .map_err(|error| error.to_string())
                    },
                )
            } else {
                bpf::trace_running(pid, trace, engine, stop, sink)
                    .map_err(|error| error.to_string())
            }
        }
        (Traced::RunningMany { pids, .. }, RunEngine::Bpf(engine)) => {
            if let Some(shared) = shared_bpf {
                let mut guard = shared.engine.lock().unwrap_or_else(PoisonError::into_inner);
                if guard
                    .as_ref()
                    .is_none_or(|loaded| !loaded.compatible(trace, engine))
                {
                    *guard = None;
                    match bpf::Engine::load(trace, engine) {
                        Ok(loaded) => *guard = Some(loaded),
                        Err(error) => {
                            shared.load_failed.store(true, Ordering::Relaxed);
                            return Err(error.to_string());
                        }
                    }
                }
                guard.as_mut().map_or_else(
                    || Err("the shared BPF engine failed to initialize".to_owned()),
                    |loaded| {
                        loaded
                            .trace_running_many(&pids, trace, engine, stop, sink)
                            .map_err(|error| error.to_string())
                    },
                )
            } else {
                bpf::trace_running_many(&pids, trace, engine, stop, sink)
                    .map_err(|error| error.to_string())
            }
        }
        (Traced::Held(pid), RunEngine::Ptrace) => {
            ptrace::trace_held(pid, trace, stop, sink).map_err(|error| error.to_string())
        }
        (Traced::Running(pid), RunEngine::Ptrace) => {
            let tree = std::iter::once(pid)
                .chain(crate::backend::perf::descendants(pid))
                .collect();
            ptrace::trace(Target::Attach(tree), trace, stop, sink)
                .map_err(|error| error.to_string())
        }
        (Traced::RunningMany { pids, follow }, RunEngine::Ptrace) => {
            let mut tree = Vec::new();
            for pid in pids {
                tree.push(pid);
                if follow {
                    tree.extend(crate::backend::perf::descendants(pid));
                }
            }
            ptrace::trace(Target::Attach(tree), trace, stop, sink)
                .map_err(|error| error.to_string())
        }
        (Traced::Held(pid) | Traced::Running(pid), RunEngine::Proc { interval }) => {
            return proc_syscalls::sample_running(&[pid], interval, trace, stop, sink);
        }
        (Traced::RunningMany { pids, .. }, RunEngine::Proc { interval }) => {
            return proc_syscalls::sample_running(&pids, interval, trace, stop, sink);
        }
    };

    ended.map(|_| ())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Taken {
    Span,

    Live,

    Rest,
}

fn cut(
    shared: &Mutex<Shared>,
    stacks: Option<&SharedStacks>,
    samples: &Capture,
    taken: Taken,
    per_process: bool,
) -> Capture {
    let (start, stop) = samples.span();
    let (start, stop) = (start.cast_unsigned(), stop.cast_unsigned());
    let mut capture = SyscallCapture::new(stacks.cloned());
    {
        let mut shared = lock(shared);
        for (key, value) in &shared.settings {
            capture.setting(key, value);
        }

        if taken != Taken::Live
            && let Some(reason) = shared.saving.take()
        {
            capture.setting("trigger", &reason);
        }

        if taken != Taken::Live && shared.dropped > 0 {
            capture.event(&TraceEvent::Lost {
                time: start,
                count: std::mem::take(&mut shared.dropped),
                why: Loss::Dropped,
            });
        }

        if let Some(length) = shared.window {
            let passed = start.min(stop.saturating_sub(length));
            while shared
                .events
                .front()
                .is_some_and(|event| event.time() < passed)
            {
                shared.events.pop_front();
            }

            while shared
                .counted
                .front()
                .is_some_and(|(time, _)| *time <= passed)
            {
                shared.counted.pop_front();
            }
        }

        let all = taken != Taken::Span;
        let mut counted = Folded::default();
        if shared.window.is_some() || taken == Taken::Live {
            for event in shared
                .events
                .iter()
                .filter(|event| all || event.time() < stop)
            {
                capture.event(event);
            }

            for (_, stats) in shared
                .counted
                .iter()
                .filter(|(time, _)| all || *time <= stop)
            {
                counted.merge(stats);
            }
        } else {
            while let Some(event) = shared
                .events
                .pop_front_if(|event| all || event.time() < stop)
            {
                capture.event(&event);
            }

            while let Some((_, stats)) = shared
                .counted
                .pop_front_if(|(time, _)| all || *time <= stop)
            {
                counted.merge(&stats);
            }
        }

        if !counted.by_call.is_empty() {
            if per_process {
                let collapsed = counted.collapse_to_process();
                capture.counted(&collapsed);
            } else {
                capture.counted(&counted);
            }
        }

        if taken == Taken::Live {
            capture.setting(BLOCKED_AT, &shared.blocked_at.to_string());
            for call in &shared.blocked {
                capture.event(&TraceEvent::Call(call.unfinished()));
            }
        }

        if taken != Taken::Rest {
            reap_exited_stacks(&shared, stacks);
        }
    }

    let mut builder = CaptureBuilder::new();
    builder.absorb(samples);
    builder.absorb(&capture.finish().capture);
    builder.finish()
}

const fn event_process(event: &TraceEvent) -> Option<crate::model::Pid> {
    match event {
        TraceEvent::Call(call) => Some(call.process),
        TraceEvent::Spawn { parent, .. } => Some(*parent),
        TraceEvent::Exec { process, .. }
        | TraceEvent::Exit { process, .. }
        | TraceEvent::ThreadExit { process, .. }
        | TraceEvent::Signal { process, .. }
        | TraceEvent::Descriptor { process, .. } => Some(*process),
        TraceEvent::Lost { .. } => None,
    }
}

fn reap_exited_stacks(shared: &Shared, stacks: Option<&SharedStacks>) {
    let Some(stacks) = stacks else {
        return;
    };
    let mut stacks = stacks.lock().unwrap_or_else(PoisonError::into_inner);
    if !stacks.has_exited() {
        return;
    }
    let mut retained: std::collections::BTreeSet<crate::model::Pid> =
        shared.events.iter().filter_map(event_process).collect();
    for call in &shared.blocked {
        retained.insert(call.process);
    }
    stacks.reap_exited(&retained);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_preset_records_its_level_and_ptrace_cannot_count() {
        let levels: Vec<SyscallLevel> = [Preset::Production, Preset::Development, Preset::Maximum]
            .into_iter()
            .map(|preset| SyscallOptions::preset(preset).level)
            .collect();
        assert_eq!(
            levels,
            [
                SyscallLevel::Counts,
                SyscallLevel::Counts,
                SyscallLevel::Full
            ]
        );

        let counting = SyscallOptions {
            engine: SyscallEngine::Ptrace,
            ..SyscallOptions::preset(Preset::Production)
        };
        assert!(counting.check().is_err());
        assert!(
            SyscallOptions {
                level: SyscallLevel::Calls,
                ..counting
            }
            .check()
            .is_ok()
        );
    }

    #[test]
    fn a_trace_that_kept_no_calls_leaves_the_samples_span() {
        let shared = Mutex::new(Shared {
            events: VecDeque::new(),
            counted: VecDeque::new(),
            settings: Vec::new(),
            window: None,
            held_for: None,
            dropped: 0,
            flushing: false,
            flush_every: FLUSH_EVERY,
            last_flush: 0,
            trigger: None,
            saving: None,
            quiet_until: 0,
            blocked: Vec::new(),
            blocked_at: 0,
        });
        let mut samples = CaptureBuilder::new();
        samples.setting("start", "5000000000");
        samples.setting("end", "9000000000");

        let capture = cut(&shared, None, &samples.finish(), Taken::Rest, false);
        assert_eq!(capture.span(), (5_000_000_000, 9_000_000_000));
    }

    #[test]
    fn a_session_that_stops_cutting_drops_its_oldest_calls_as_lost() {
        use crate::capture::records::{AccountKind, NoteKind};

        let shared = Arc::new(Mutex::new(Shared {
            events: VecDeque::new(),
            counted: VecDeque::new(),
            settings: Vec::new(),
            window: None,
            held_for: Some(1000),
            dropped: 0,
            flushing: true,
            flush_every: FLUSH_EVERY,
            last_flush: 0,
            trigger: None,
            saving: None,
            quiet_until: 0,
            blocked: Vec::new(),
            blocked_at: 0,
        }));
        let mut sink = Held {
            shared: Arc::clone(&shared),
            stacks: None,
            budget: Arc::default(),
            ready: None,
            filter: None,
            fds: FdTable::default(),
            launching: None,
            save_on: SaveOn::default(),
            quiet: 0,
            print: None,
            watched: false,
        };
        let signal = |time| TraceEvent::Signal {
            thread: crate::model::Tid::new(7),
            process: crate::model::Pid::new(7),
            time,
            signal: 10,
            code: None,
            sender: None,
            info: None,
            stack: None,
        };
        sink.event(signal(0));
        sink.event(TraceEvent::Lost {
            time: 500,
            count: 5,
            why: crate::syscalls::Loss::Capped,
        });
        sink.event(signal(1000));
        sink.event(signal(1600));
        sink.event(signal(2600));

        let mut samples = CaptureBuilder::new();
        samples.setting("start", "0");
        samples.setting("end", "3000");
        let capture = cut(&shared, None, &samples.finish(), Taken::Span, false);

        assert_eq!(capture.account(AccountKind::SyscallsLost as u32), 7);
        let signals: Vec<i64> = capture
            .syscall_notes
            .iter()
            .filter(|note| note.kind == NoteKind::Signal as u8)
            .map(|note| note.time.get())
            .collect();
        assert_eq!(signals, [1600, 2600]);
    }

    #[test]
    fn prod_counts_collapse_threads_to_per_process_rows() {
        let mut folded = Folded::default();
        let call = SyscallId::new(crate::syscalls::Abi::X86_64, 0);
        let pid = crate::model::Pid::new(42);
        let mut s1 = crate::syscalls::stats::SyscallStats::default();
        s1.add(Outcome::Returned(10), Some(100), 10);
        let mut s2 = crate::syscalls::stats::SyscallStats::default();
        s2.add(Outcome::Returned(20), Some(300), 20);
        folded
            .by_call
            .insert((pid, crate::model::Tid::new(42), call), s1);
        folded
            .by_call
            .insert((pid, crate::model::Tid::new(43), call), s2);

        let shared = Mutex::new(Shared {
            events: VecDeque::new(),
            counted: VecDeque::from([(100, folded)]),
            settings: Vec::new(),
            window: None,
            held_for: None,
            dropped: 0,
            flushing: false,
            flush_every: FLUSH_EVERY,
            last_flush: 0,
            trigger: None,
            saving: None,
            quiet_until: 0,
            blocked: Vec::new(),
            blocked_at: 0,
        });
        let samples = CaptureBuilder::new().finish();

        let prod = cut(&shared, None, &samples, Taken::Live, true);
        assert_eq!(prod.syscall_stats.len(), 1);
        assert_eq!(
            prod.syscall_stats[0].thread.get(),
            crate::capture::records::NONE
        );
        assert_eq!(prod.syscall_stats[0].calls.get(), 2);
        assert_eq!(prod.syscall_stats[0].bytes.get(), 30);

        let dev = cut(&shared, None, &samples, Taken::Live, false);
        assert_eq!(dev.syscall_stats.len(), 2);
        assert!(
            dev.syscall_stats
                .iter()
                .all(|s| s.thread.get() != crate::capture::records::NONE)
        );
    }

    #[test]
    fn only_calls_that_name_files_follow_descriptors() {
        let traced = |expression: &str| {
            let filter = Filter::parse(&[expression.to_owned()], &|_| None).expect("a filter");
            SyscallOptions {
                filter: Some((expression.to_owned(), filter)),
                ..SyscallOptions::preset(Preset::Development)
            }
            .traced()
        };
        let named = |name| SyscallId::named(crate::syscalls::Abi::X86_64, name).expect("a call");

        let exits = traced("trace=rt_sigprocmask,clone,clone3,wait4,exit,exit_group,kill");
        assert!(exits.contains(named("kill")));
        assert!(!exits.contains(named("openat")));

        for expression in ["trace=read", "trace=connect", "trace=unlink", "trace=pipe2"] {
            assert!(traced(expression).contains(named("dup2")), "{expression}");
        }
    }

    #[test]
    fn levels_read_back_by_name() {
        for level in SyscallLevel::ALL {
            assert_eq!(level.name().parse::<SyscallLevel>(), Ok(level));
        }

        assert!("all".parse::<SyscallLevel>().is_err());
    }

    #[test]
    fn launcher_exec_does_not_trigger_save_on_slow() {
        let pid = crate::model::Pid::new(42);
        let tid = crate::model::Tid::new(42);
        let shared = Arc::new(Mutex::new(Shared {
            events: VecDeque::new(),
            counted: VecDeque::new(),
            settings: Vec::new(),
            window: Some(10_000_000_000),
            held_for: None,
            dropped: 0,
            flushing: false,
            flush_every: FLUSH_EVERY,
            last_flush: 0,
            trigger: None,
            saving: None,
            quiet_until: 0,
            blocked: Vec::new(),
            blocked_at: 0,
        }));
        let mut sink = Held {
            shared: Arc::clone(&shared),
            stacks: None,
            budget: Arc::default(),
            ready: None,
            filter: None,
            fds: FdTable::default(),
            launching: Some(pid),
            save_on: SaveOn {
                slow: Some(Duration::from_millis(25)),
                errnos: Vec::new(),
            },
            quiet: 10_000_000_000,
            print: None,
            watched: false,
        };
        let slow_call = |name: &str, entered_ms: u64, exited_ms: u64| {
            TraceEvent::Call(SyscallEvent {
                thread: tid,
                process: pid,
                call: SyscallId::named(crate::syscalls::Abi::X86_64, name).expect("syscall"),
                args: [0; 6],
                captured: Vec::new(),
                outcome: Outcome::Returned(0),
                entered: Some(entered_ms * 1_000_000),
                exited: Some(exited_ms * 1_000_000),
                stack: None,
                flags: crate::syscalls::EventFlags::default(),
            })
        };

        sink.event(slow_call("execve", 0, 200));
        assert_eq!(lock(&shared).trigger, None);

        sink.event(slow_call("clock_nanosleep", 210, 245));
        assert_eq!(
            lock(&shared).trigger.as_deref(),
            Some("clock_nanosleep took 35.0 ms")
        );
    }

    #[test]
    fn dropping_a_trace_joins_its_reader_thread_before_returning() {
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let exited = Arc::new(AtomicBool::new(false));
        let done = Arc::clone(&exited);
        let (stop_seen_tx, stop_seen_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let helper = std::thread::spawn(move || {
            stop_seen_rx.recv().expect("stop observed");
            release_tx.send(()).expect("release reader");
        });
        let (_, ended) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            stop_seen_tx.send(()).expect("announce stop");
            release_rx.recv().expect("wait for helper");
            done.store(true, Ordering::SeqCst);
            Ok(())
        });

        let trace = SyscallTrace {
            stop,
            thread: Some(thread),
            ended: Mutex::new(ended),
            shared: Arc::new(Mutex::new(Shared {
                events: VecDeque::new(),
                counted: VecDeque::new(),
                settings: Vec::new(),
                window: None,
                held_for: None,
                dropped: 0,
                flushing: false,
                flush_every: FLUSH_EVERY,
                last_flush: 0,
                trigger: None,
                saving: None,
                quiet_until: 0,
                blocked: Vec::new(),
                blocked_at: 0,
            })),
            stacks: None,
            level: SyscallLevel::Calls,
            engine: SyscallEngine::Bpf,
            budget: Arc::default(),
        };

        drop(trace);
        assert!(exited.load(Ordering::SeqCst));
        helper.join().expect("helper finishes");
    }
}
