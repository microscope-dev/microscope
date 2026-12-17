//! Low-overhead internal profiler for `MICROSCOPE_TIMINGS` and benchmark tools.
//!
//! Captures nested thread-local spans with wall time, thread CPU time,
//! optional hardware retired-instruction counts, and heap allocations.

pub mod alloc;
mod report;

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

pub use report::{Phase, Report, Summary, ThreadBusy, TraceEvent};

const MAX_EVENTS: usize = 1 << 18;

const MAX_LABEL: usize = 96;

static ENABLED: AtomicBool = AtomicBool::new(false);

static GENERATION: AtomicU64 = AtomicU64::new(0);

static NEXT_THREAD: AtomicU32 = AtomicU32::new(0);

static NEXT_SPAN: AtomicU64 = AtomicU64::new(1);

static COLLECTED: Mutex<Option<Collected>> = Mutex::new(None);

struct Collected {
    generation: u64,
    epoch: Instant,
    events: Vec<Event>,
    marks: Vec<(&'static str, u64)>,

    loose: Vec<(&'static str, u64)>,
    dropped: u64,
    instructions: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Event {
    pub name: &'static str,
    pub label: Option<Box<str>>,
    pub id: u64,

    pub parent: Option<u64>,
    pub thread: u32,
    pub depth: u32,
    pub start_ns: u64,
    pub wall_ns: u64,
    pub cpu_ns: u64,
    pub instructions: Option<u64>,
    pub allocations: alloc::Allocated,
    pub counters: Vec<(&'static str, u64)>,
}

struct Open {
    name: &'static str,
    label: Option<Box<str>>,
    id: u64,
    parent: Option<u64>,
    started: Instant,
    cpu: u64,
    instructions: Option<u64>,
    allocations: alloc::Allocated,
    counters: Vec<(&'static str, u64)>,
}

struct ThreadState {
    number: u32,
    generation: u64,

    epoch: Instant,
    instructions_wanted: bool,
    open: Vec<Open>,
    finished: Vec<Event>,
    instructions: Option<Instructions>,
}

thread_local! {
    static THREAD: RefCell<Option<ThreadState>> = const { RefCell::new(None) };
}

#[cfg(target_os = "linux")]
struct Instructions {
    counter: Option<perf_event::Counter>,
}

#[cfg(target_os = "linux")]
impl Instructions {
    fn open() -> Self {
        let counter = perf_event::Builder::new()
            .kind(perf_event::events::Hardware::INSTRUCTIONS)
            .build()
            .and_then(|mut counter| counter.enable().map(|()| counter))
            .inspect_err(|error| note_instructions_unavailable(&error.to_string()))
            .ok();
        Self { counter }
    }

    fn read(&mut self) -> Option<u64> {
        let counter = self.counter.as_mut()?;

        match counter.read_count_and_time() {
            Ok(read) => {
                if read.time_running < read.time_enabled {
                    MULTIPLEXED.store(true, Ordering::Relaxed);
                }

                Some(read.count)
            }
            Err(error) => {
                note_instructions_unavailable(&error.to_string());
                self.counter = None;
                None
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
struct Instructions;

#[cfg(not(target_os = "linux"))]
impl Instructions {
    fn open() -> Self {
        note_instructions_unavailable("hardware instruction counters are only supported on Linux");
        Self
    }

    #[expect(
        clippy::unused_self,
        reason = "matches the Linux perf_event counter interface"
    )]
    const fn read(&mut self) -> Option<u64> {
        None
    }
}

static MULTIPLEXED: AtomicBool = AtomicBool::new(false);
static INSTRUCTIONS_UNAVAILABLE: Mutex<Option<String>> = Mutex::new(None);

fn note_instructions_unavailable(reason: &str) {
    let mut unavailable = INSTRUCTIONS_UNAVAILABLE
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    unavailable.get_or_insert_with(|| reason.to_owned());
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    pub instructions: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a profile recording is already running")]
pub struct AlreadyRecording;

#[must_use = "a recording collects nothing once dropped"]
pub struct Recording {
    generation: u64,
    started: Instant,
    cpu: u64,
    allocations: alloc::Totals,
}

impl Recording {
    pub fn start(options: Options) -> Result<Self, AlreadyRecording> {
        let mut collected = COLLECTED.lock().unwrap_or_else(PoisonError::into_inner);
        if collected.is_some() {
            drop(collected);
            return Err(AlreadyRecording);
        }

        microscope_primitives::spans::time_with(microscope_primitives::spans::Timer {
            open: |name| enabled() && open_span(name, None, None),
            close: close_span,
            count: |name, value| count(name, value),
        });
        let generation = GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
        MULTIPLEXED.store(false, Ordering::Relaxed);
        *INSTRUCTIONS_UNAVAILABLE
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        let started = Instant::now();

        *collected = Some(Collected {
            generation,
            epoch: started,
            events: Vec::new(),
            marks: Vec::new(),
            loose: Vec::new(),
            dropped: 0,
            instructions: options.instructions,
        });
        drop(collected);
        alloc::start_totals();
        ENABLED.store(true, Ordering::Release);
        Ok(Self {
            generation,
            started,
            cpu: process_cpu_ns(),
            allocations: alloc::totals(),
        })
    }

    pub fn finish(self) -> microscope_core::Result<Report> {
        ENABLED.store(false, Ordering::Release);
        let wall_ns = elapsed_ns(self.started);
        let cpu_ns = process_cpu_ns().saturating_sub(self.cpu);
        let allocations = alloc::totals().since(&self.allocations);
        alloc::stop_totals();

        flush_thread();
        let collected = COLLECTED
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
            .filter(|collected| collected.generation == self.generation)
            .ok_or_else(|| {
                microscope_core::Error::internal("the recording's collection is another's")
            })?;
        let unavailable = INSTRUCTIONS_UNAVAILABLE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        let instructions = if !collected.instructions {
            report::CounterStatus::Off
        } else if let Some(reason) = unavailable {
            report::CounterStatus::Unavailable(reason)
        } else if MULTIPLEXED.load(Ordering::Relaxed) {
            report::CounterStatus::Multiplexed
        } else {
            report::CounterStatus::Counted
        };

        Ok(Report::new(report::Raw {
            wall_ns,
            cpu_ns,
            peak_rss_bytes: peak_rss_bytes(),
            allocations,
            events: collected.events,
            marks: collected.marks,
            loose: collected.loose,
            dropped: collected.dropped,
            instructions,
        }))
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let mut collected = COLLECTED.lock().unwrap_or_else(PoisonError::into_inner);
        if collected
            .as_ref()
            .is_some_and(|collected| collected.generation == self.generation)
        {
            ENABLED.store(false, Ordering::Release);
            alloc::stop_totals();
            *collected = None;
        }
    }
}

#[inline]
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

pub fn mark(name: &'static str) {
    if !enabled() {
        return;
    }

    let mut collected = COLLECTED.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(collected) = collected.as_mut() {
        let at = elapsed_ns(collected.epoch);
        collected.marks.push((name, at));
    }
}

#[must_use = "a span measures until it is dropped"]
pub struct Span {
    open: bool,

    _zone: Zone,
}

#[cfg(feature = "self-probes")]
type Zone = microscope_probes::Zone;

#[cfg(not(feature = "self-probes"))]
type Zone = microscope_probes::Off;

impl Span {
    #[must_use]
    pub fn id(&self) -> Option<u64> {
        if !self.open {
            return None;
        }

        THREAD.with(|thread| {
            thread
                .borrow()
                .as_ref()
                .and_then(|state| state.open.last().map(|open| open.id))
        })
    }
}

#[inline]
pub fn span(
    name: &'static str,
    parent: Option<u64>,
    label: Option<&dyn Fn() -> String>,
    zone: Zone,
) -> Span {
    Span {
        open: enabled() && open_span(name, parent, label),
        _zone: zone,
    }
}

#[cold]
fn open_span(name: &'static str, parent: Option<u64>, label: Option<&dyn Fn() -> String>) -> bool {
    let label = label.map(|label| {
        let mut text = label();
        if text.len() > MAX_LABEL {
            let mut end = MAX_LABEL;
            while !text.is_char_boundary(end) {
                end -= 1;
            }

            text.truncate(end);
        }

        text.into_boxed_str()
    });
    THREAD.with(|thread| {
        let mut thread = thread.borrow_mut();
        let generation = GENERATION.load(Ordering::Relaxed);

        let state = match thread.as_mut() {
            Some(state) if state.generation == generation => state,
            _ => {
                let Some((current, epoch, instructions_wanted)) = COLLECTED
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                    .map(|collected| {
                        (
                            collected.generation,
                            collected.epoch,
                            collected.instructions,
                        )
                    })
                else {
                    return false;
                };

                let number = thread.as_ref().map_or_else(
                    || NEXT_THREAD.fetch_add(1, Ordering::Relaxed),
                    |state| state.number,
                );
                let instructions = thread.take().and_then(|state| state.instructions);
                thread.insert(ThreadState {
                    number,
                    generation: current,
                    epoch,
                    instructions_wanted,
                    open: Vec::new(),
                    finished: Vec::new(),
                    instructions,
                })
            }
        };

        if state.instructions_wanted && state.instructions.is_none() {
            state.instructions = Some(Instructions::open());
        }

        let instructions = if state.instructions_wanted {
            state.instructions.as_mut().and_then(Instructions::read)
        } else {
            None
        };

        state.open.push(Open {
            name,
            label,
            id: NEXT_SPAN.fetch_add(1, Ordering::Relaxed),
            parent,
            started: Instant::now(),
            cpu: thread_cpu_ns(),
            instructions,
            allocations: alloc::thread_allocated(),
            counters: Vec::new(),
        });
        true
    })
}

impl Drop for Span {
    #[inline]
    fn drop(&mut self) {
        if self.open {
            close_span();
        }
    }
}

#[cold]
fn close_span() {
    let generation = GENERATION.load(Ordering::Relaxed);
    let outermost = THREAD.with(|thread| {
        let mut thread = thread.borrow_mut();
        let Some(state) = thread.as_mut() else {
            return false;
        };

        let Some(open) = state.open.pop() else {
            return false;
        };

        if state.generation != generation || !enabled() {
            return state.open.is_empty();
        }

        let wall_ns = elapsed_ns(open.started);
        let cpu_ns = thread_cpu_ns().saturating_sub(open.cpu);
        let instructions = match (open.instructions, state.instructions.as_mut()) {
            (Some(before), Some(counter)) => counter.read().map(|now| now.saturating_sub(before)),
            _ => None,
        };

        let allocations = alloc::thread_allocated().since(&open.allocations);
        let epoch_offset = u64::try_from(
            open.started
                .saturating_duration_since(state.epoch)
                .as_nanos(),
        )
        .unwrap_or(u64::MAX);

        state.finished.push(Event {
            name: open.name,
            label: open.label,
            id: open.id,
            parent: open.parent,
            thread: state.number,
            depth: u32::try_from(state.open.len()).unwrap_or(u32::MAX),
            start_ns: epoch_offset,
            wall_ns,
            cpu_ns,
            instructions,
            allocations,
            counters: open.counters,
        });

        state.open.is_empty()
    });
    if outermost {
        flush_thread();
    }
}

fn flush_thread() {
    let Some((generation, finished)) = THREAD.with(|thread| {
        thread
            .borrow_mut()
            .as_mut()
            .map(|state| (state.generation, std::mem::take(&mut state.finished)))
    }) else {
        return;
    };

    if finished.is_empty() {
        return;
    }

    if let Some(collected) = COLLECTED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_mut()
        .filter(|collected| collected.generation == generation)
    {
        for event in finished {
            if collected.events.len() < MAX_EVENTS {
                collected.events.push(event);
            } else {
                collected.dropped += 1;
            }
        }
    }
}

#[inline]
pub fn count(name: &'static str, amount: u64) {
    if enabled() {
        add_count(name, amount);
    }
}

#[cold]
fn add_count(name: &'static str, amount: u64) {
    let counted = THREAD.with(|thread| {
        let mut thread = thread.borrow_mut();
        let Some(open) = thread.as_mut().and_then(|state| state.open.last_mut()) else {
            return false;
        };

        add_to(&mut open.counters, name, amount);
        true
    });
    if !counted {
        let mut collected = COLLECTED.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(collected) = collected.as_mut() {
            add_to(&mut collected.loose, name, amount);
        }
    }
}

fn add_to(counters: &mut Vec<(&'static str, u64)>, name: &'static str, amount: u64) {
    match counters.iter_mut().find(|(counter, _)| *counter == name) {
        Some((_, total)) => *total = total.saturating_add(amount),
        None => counters.push((name, amount)),
    }
}

#[macro_export]
#[doc(hidden)]
macro_rules! span {
    (parent = $parent:expr, $name:literal) => {
        $crate::timings::span($name, $parent, None, $crate::microscope_probes::zone!($name))
    };
    (parent = $parent:expr, $name:literal, $($label:tt)+) => {
        $crate::timings::span(
            $name,
            $parent,
            Some(&|| ::std::format!($($label)+)),
            $crate::microscope_probes::zone!($name),
        )
    };
    ($name:literal) => {
        $crate::timings::span($name, None, None, $crate::microscope_probes::zone!($name))
    };
    ($name:literal, $($label:tt)+) => {
        $crate::timings::span(
            $name,
            None,
            Some(&|| ::std::format!($($label)+)),
            $crate::microscope_probes::zone!($name),
        )
    };
}

#[macro_export]
#[doc(hidden)]
macro_rules! count {
    ($name:literal, $amount:expr) => {
        $crate::timings::count(
            $name,
            ::core::convert::TryInto::try_into($amount).unwrap_or(u64::MAX),
        )
    };
}

fn elapsed_ns(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_nanos()).unwrap_or(u64::MAX)
}

fn clock_ns(clock: nix::time::ClockId) -> u64 {
    nix::time::clock_gettime(clock).map_or(0, |time| {
        u64::try_from(time.tv_sec())
            .unwrap_or(0)
            .saturating_mul(1_000_000_000)
            .saturating_add(u64::try_from(time.tv_nsec()).unwrap_or(0))
    })
}

fn thread_cpu_ns() -> u64 {
    clock_ns(nix::time::ClockId::CLOCK_THREAD_CPUTIME_ID)
}

fn process_cpu_ns() -> u64 {
    clock_ns(nix::time::ClockId::CLOCK_PROCESS_CPUTIME_ID)
}

fn max_rss_to_bytes(raw: i64, macos_bytes: bool) -> Option<u64> {
    let value = u64::try_from(raw).ok()?;
    Some(if macos_bytes {
        value
    } else {
        value.saturating_mul(1024)
    })
}

fn peak_rss_bytes() -> Option<u64> {
    let usage = nix::sys::resource::getrusage(nix::sys::resource::UsageWho::RUSAGE_SELF).ok()?;
    // `ru_maxrss` is bytes on macOS and kibibytes on Linux.
    max_rss_to_bytes(usage.max_rss(), cfg!(target_os = "macos"))
}

#[cfg(test)]
mod tests;
