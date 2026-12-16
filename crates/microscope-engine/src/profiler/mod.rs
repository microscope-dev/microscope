//! Sampling profiler frontend: records CPU, off-CPU, probe, interpreted-frame,
//! and syscall data into a `Capture`, and exposes query helpers on `Profile`.

mod annotate;
pub mod budget;
mod calls;
mod collector;
mod frame_pointers;
mod interpreted;
mod jit;
pub mod ladder;
mod probes;
mod record;
pub(crate) use record::{hex, line_input, symbolize as symbolize_lines};
pub(crate) use symbols::locate;

mod inspect;
mod segments;
mod session;
mod syscall_trace;
pub use inspect::{InspectedCommand, InspectedModule, InspectedProcess, Inspection, TIME_BINS};
mod symbols;
mod syscalls;
pub use syscalls::{RecordedEvent, RecordedSyscalls, SyscallFrame, SyscallPlace};
mod tasks;
pub(crate) use interpreted::{Sampled, positions, read_record};
pub(crate) use tasks::{InterpretedWait, LiveStop};
mod zones;

pub use crate::backend::perf::{CpuList, PreciseLevel, SamplingPrecision};
pub use crate::capture::records::GapReason;

/// Shared `Capture::settings` keys for opportunistic PMU and `TopDown` counters,
/// used by both the recorder (`session.rs`) and report renderers (`text` & `json`).
pub mod pmu_keys {
    pub const CYCLES: &str = "pmu cycles";
    pub const INSTRUCTIONS: &str = "pmu instructions";
    pub const BRANCHES: &str = "pmu branches";
    pub const BRANCH_MISSES: &str = "pmu branch misses";
    pub const CACHE_REFERENCES: &str = "pmu cache references";
    pub const CACHE_MISSES: &str = "pmu cache misses";
    pub const TOPDOWN_RETIRING: &str = "topdown retiring";
    pub const TOPDOWN_BAD_SPECULATION: &str = "topdown bad speculation";
    pub const TOPDOWN_FRONTEND_BOUND: &str = "topdown frontend bound";
    pub const TOPDOWN_BACKEND_BOUND: &str = "topdown backend bound";
    pub const TOPDOWN_BACKEND_MEMORY_BOUND: &str = "topdown backend memory bound";
    pub const TOPDOWN_BACKEND_CPU_BOUND: &str = "topdown backend cpu bound";
    pub const TOPDOWN_SMT_CONTENTION: &str = "topdown smt contention";
    pub const TOPDOWN_NOTE: &str = "topdown note";
    pub const CYCLES_FALLBACK: &str = "cycles fallback";
}

pub const NO_TASK: u32 = NONE;

pub const NO_KEY: u32 = NONE;

/// Derived event name for AMD IBS per-sample tag-to-complete stall latency
/// (`IbsTagToRetCtr - IbsCompToRetCtr`).
pub const IBS_STALLS_EVENT: &str = "ibs-stalls";

/// Display unit for [`IBS_STALLS_EVENT`].
pub const IBS_STALLS_UNIT: &str = "stall cycles";
pub use crate::capture::records::MarkerKind;
pub use crate::unwind::sample::CHAIN_LIMIT;
pub use annotate::{CodeBlock, CodeLine, Disassembly, InstructionCost, LineCost, LineCosts};
pub use collector::ProbeSelection;
pub use session::{
    Attachment, RecordNote, Recording, Save, Watch, affordable_rate, record, record_attached,
    record_attached_many, record_attached_many_exact, record_watched,
};
pub use symbols::ModuleSymbols;
pub use syscall_trace::{BLOCKED_AT, Printer, SharedBpfEngine, SyscallLevel, SyscallOptions};
pub use tasks::THREAD;
pub use zones::{
    PlotValue, ProbeCounts, ProfileZone, ProgramMarker, ZONE_BEGAN_UNSEEN, ZONE_ENDED_UNSEEN,
    ZONE_LOST_WITHIN, ZONE_MISMATCHED, ZoneSite,
};

pub use crate::analysis::{
    CallTree, Cost, Costs, DiffCost, DiffTree, Granularity, KeyKind, Keys, Lanes, Look, OffCpuLane,
    PlotBin, PlotSeries, Query, Side, Source, Transform, ZoneAt, ZoneBlock, ZoneScope, ZoneStats,
    diff_costs, diff_trees,
};

use std::path::{Path, PathBuf};

use crate::backend::perf;
use crate::capture::records::{AccountKind, FrameKind, NONE, Truncation};
use crate::capture::{Capture, file};

/// Clock rates (49, 999, 9999 Hz) are intentionally off-multiple to avoid
/// lockstep beating with periodic OS and application timers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Preset {
    Production,

    #[default]
    Development,

    Maximum,
}

impl Preset {
    #[must_use]
    pub const fn rate(self) -> u32 {
        match self {
            Self::Production => 49,
            Self::Development => 999,
            Self::Maximum => 9999,
        }
    }

    #[must_use]
    pub const fn off_cpu(self) -> bool {
        !matches!(self, Self::Production)
    }

    #[must_use]
    pub const fn budget(self) -> Option<budget::Budget> {
        match self {
            Self::Production => Some(budget::Budget::PRODUCTION),
            Self::Development | Self::Maximum => None,
        }
    }

    #[must_use]
    pub const fn stack_copy(self) -> StackCopy {
        match self {
            Self::Production => StackCopy::Auto,
            Self::Development => StackCopy::Bytes(DEEP_STACK_COPY),
            Self::Maximum => StackCopy::Bytes(MAX_RATE_STACK_COPY),
        }
    }

    #[must_use]
    pub const fn ring_pages(self) -> usize {
        match self {
            Self::Production => 32,
            Self::Development => 128,
            Self::Maximum => 1024,
        }
    }
}

pub const SMALL_STACK_COPY: u32 = 512;

pub const DEEP_STACK_COPY: u32 = 32 * 1024;

pub const MAX_RATE_STACK_COPY: u32 = 16 * 1024;

/// Maximum 8-byte-aligned `u16` user-stack copy size accepted by `perf_event_open`.
pub const MOST_STACK_COPY: u32 = 65528;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackCopy {
    Auto,

    Bytes(u32),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileEvent {
    CpuClock,
    Cycles,
    Instructions,
    BranchMisses,
    CacheMisses,
    PageFaults,
    MinorFaults,
    MajorFaults,
}

impl ProfileEvent {
    #[must_use]
    pub const fn unit(self) -> &'static str {
        match self {
            Self::CpuClock => "nanoseconds",
            Self::Cycles => "cycles",
            Self::Instructions => "instructions",
            Self::BranchMisses => "branch misses",
            Self::CacheMisses => "cache misses",
            Self::PageFaults => "page faults",
            Self::MinorFaults => "minor faults",
            Self::MajorFaults => "major faults",
        }
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::CpuClock => "cpu-clock",
            Self::Cycles => "cycles",
            Self::Instructions => "instructions",
            Self::BranchMisses => "branch-misses",
            Self::CacheMisses => "cache-misses",
            Self::PageFaults => "page-faults",
            Self::MinorFaults => "minor-faults",
            Self::MajorFaults => "major-faults",
        }
    }

    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "cpu-clock" => Some(Self::CpuClock),
            "cycles" => Some(Self::Cycles),
            "instructions" => Some(Self::Instructions),
            "branch-misses" => Some(Self::BranchMisses),
            "cache-misses" => Some(Self::CacheMisses),
            "page-faults" => Some(Self::PageFaults),
            "minor-faults" => Some(Self::MinorFaults),
            "major-faults" => Some(Self::MajorFaults),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_fault(self) -> bool {
        matches!(
            self,
            Self::PageFaults | Self::MinorFaults | Self::MajorFaults
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SampleSource {
    Clock {
        rate: u32,
    },

    Event {
        event: ProfileEvent,
        period: Option<u64>,
        rate: u32,
    },

    Function {
        symbol: String,
    },
}

impl SampleSource {
    #[must_use]
    pub const fn unit(&self) -> &'static str {
        match self {
            Self::Clock { .. } => "nanoseconds",
            Self::Event { event, .. } => event.unit(),
            Self::Function { .. } => "executions",
        }
    }
}

impl std::fmt::Display for SampleSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Clock { rate } => write!(f, "CPU time at {rate} Hz"),
            Self::Event {
                event,
                period: Some(period),
                ..
            } => write!(f, "{} every {period}", event.name()),
            Self::Event {
                event,
                period: None,
                rate,
            } if event.is_fault() => {
                let _ = rate;
                write!(f, "{} (every fault)", event.name())
            }
            Self::Event {
                event,
                period: None,
                rate,
            } => write!(f, "{} at {rate} Hz", event.name()),
            Self::Function { symbol } => write!(f, "each call of {symbol}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Walk {
    IfAble,

    Always,

    Never,

    Unable(String),
}

impl Walk {
    #[must_use]
    pub const fn tried(&self) -> bool {
        matches!(self, Self::IfAble | Self::Always)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopping {
    Never,

    Allowed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cuts {
    Whole,

    Window(std::time::Duration),

    Segments(std::time::Duration),
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent recording feature toggles (kernel_stacks, off_cpu, symbols_later, topdown)"
)]
#[derive(Debug, Clone, PartialEq)]
pub struct RecordOptions {
    pub source: SampleSource,
    pub stack: StackCopy,

    pub function_period: u64,

    pub kernel_stacks: bool,

    pub max_frames: usize,

    pub ring_pages: usize,

    pub max_queue_bytes: Option<usize>,

    pub max_events: usize,

    pub off_cpu: bool,

    pub budget: Option<budget::Budget>,

    pub cuts: Cuts,

    pub snapshots: Option<std::time::Duration>,

    pub walk: Walk,

    pub stopping: Stopping,

    pub probes: ProbeSelection,

    pub probe_timeout: std::time::Duration,

    pub debug_directories: Vec<PathBuf>,

    pub symbols_later: bool,

    pub syscalls: SyscallOptions,

    pub cpus: Option<CpuList>,

    /// Additional sampling events recorded alongside the primary `source`
    /// (indexed 1, 2, ... in `Capture::sample_events`).
    pub extra_events: Vec<ProfileEvent>,

    /// Collect `TopDown` L1 pipeline counters (Retiring, Bad Speculation,
    /// Frontend Bound, Backend Bound) on AMD Zen 4/5 and Intel ICL+ CPUs.
    pub topdown: bool,

    /// When true and `source` is `ProfileEvent::Cycles`, fall back cleanly to
    /// `SampleSource::Clock` if hardware `cycles` cannot be opened.
    pub fallback_to_clock: bool,

    /// Recorded reason when opportunistic hardware `cycles` fell back to
    /// software `cpu-clock`.
    pub cycles_fallback_reason: Option<String>,
}

impl RecordOptions {
    #[must_use]
    pub const fn preset(preset: Preset) -> Self {
        Self {
            source: SampleSource::Clock {
                rate: preset.rate(),
            },
            stack: preset.stack_copy(),
            function_period: 1024,
            kernel_stacks: false,
            max_frames: 512,
            ring_pages: preset.ring_pages(),
            max_queue_bytes: None,
            max_events: 65_536,
            off_cpu: preset.off_cpu(),
            budget: preset.budget(),
            cuts: Cuts::Whole,
            snapshots: None,
            walk: Walk::IfAble,
            stopping: Stopping::Never,
            probes: ProbeSelection::All,
            probe_timeout: std::time::Duration::from_secs(10),
            debug_directories: Vec::new(),
            symbols_later: false,
            syscalls: SyscallOptions::preset(preset),
            cpus: None,
            extra_events: Vec::new(),
            topdown: false,
            fallback_to_clock: false,
            cycles_fallback_reason: None,
        }
    }
}

impl Default for RecordOptions {
    fn default() -> Self {
        Self::preset(Preset::default())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RecordError {
    #[error(transparent)]
    Launch(#[from] perf::LaunchError),

    #[error(transparent)]
    Attach(#[from] perf::OpenError),

    #[error("starting the program failed: {0}")]
    Start(std::io::Error),

    #[error("tracing system calls failed: {0}")]
    Syscalls(String),

    #[error("the program has no function named '{0}'")]
    NoSuchFunction(String),

    #[error("{count} functions are named '{name}'; pick one by its symbol name")]
    AmbiguousFunction { name: String, count: usize },

    #[error("the calls of '{name}' cannot be counted exactly: {why}")]
    Uncountable { name: String, why: String },

    #[error(
        "'{name}' has no code of its own: every call of it was inlined, {copies} {}, into {}; count the calls of one of those instead",
        if *copies == 1 { "copy" } else { "copies" },
        into.join(", ")
    )]
    Inlined {
        name: String,
        copies: usize,
        into: Vec<String>,
    },

    #[error("reading the program failed: {0}")]
    Program(String),

    #[error("{0}")]
    Python(String),

    #[error(
        "the program was not loaded where the breakpoint assumed (bias {expected:#x}, not {actual:#x}): its samples would be of another instruction"
    )]
    Misplaced { expected: u64, actual: u64 },
}

pub type SourceFrame<'a> = (&'a str, &'a str, u32);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    capture: std::sync::Arc<Capture>,
}

impl Profile {
    #[must_use]
    pub(crate) fn from_capture(capture: Capture) -> Self {
        Self {
            capture: std::sync::Arc::new(capture),
        }
    }

    #[must_use]
    pub fn capture(&self) -> &Capture {
        &self.capture
    }

    #[must_use]
    pub fn shared_capture(&self) -> std::sync::Arc<Capture> {
        std::sync::Arc::clone(&self.capture)
    }

    #[must_use]
    pub fn into_capture(self) -> Capture {
        std::sync::Arc::unwrap_or_clone(self.capture)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommandIdentity<'a> {
    Argv(&'a str),

    Comm(&'a str),
}

impl<'a> CommandIdentity<'a> {
    #[must_use]
    pub const fn text(self) -> &'a str {
        match self {
            Self::Argv(text) | Self::Comm(text) => text,
        }
    }
}

fn query(view: StackView) -> Query {
    Query {
        look: match view {
            StackView::Tasks => Look::Tasks,
            StackView::Native => Look::Native,
            StackView::Code => Look::Code,
        },
        ..Query::default()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum StackEnding {
    Complete,

    Truncated(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampledStack {
    pub pid: u32,
    pub tid: u32,
    pub time: i64,
    pub weight: u64,

    pub functions: Vec<String>,
    pub ending: StackEnding,

    pub task: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileTask {
    pub row: u32,

    pub noun: String,
    pub number: u64,

    pub labels: Vec<(String, String)>,

    pub weight: u64,
    pub waited: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskWaitStack {
    pub noun: String,
    pub task: u64,
    pub time: i64,

    pub weight: u64,

    pub state: String,

    pub functions: Vec<String>,
    pub ending: StackEnding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OffCpuInterval {
    pub pid: u32,
    pub tid: u32,

    pub time: i64,

    pub duration: u64,

    pub preempted: bool,

    pub began_unseen: bool,

    pub ended_unseen: bool,
}

/// Regex-based symbol rename rule (`FROM=TO`) for `report --rewrite-symbol`.
#[derive(Debug, Clone)]
pub struct SymbolRewrite {
    pattern: regex::Regex,
    replacement: String,
}

impl SymbolRewrite {
    /// Parses a `FROM=TO` rule where `FROM` is a regular expression (plain
    /// literal substrings work directly; escape a literal `=` in `FROM` as `\=`)
    /// and `TO` is the replacement text (`$1` / `${name}` expand captures, `$$`
    /// produces a literal `$`).
    pub fn parse(spec: &str) -> Result<Self, String> {
        let mut from = String::new();
        let mut chars = spec.char_indices().peekable();
        let mut split_at = None;
        while let Some((idx, ch)) = chars.next() {
            if ch == '\\'
                && let Some(&(_, '=')) = chars.peek()
            {
                let _ = chars.next();
                from.push('=');
            } else if ch == '=' {
                split_at = Some(idx);
                break;
            } else {
                from.push(ch);
            }
        }
        let Some(eq) = split_at else {
            return Err(format!(
                "invalid --rewrite-symbol {spec:?}: expected FROM=TO"
            ));
        };
        let to = spec.get(eq + 1..).unwrap_or_default();
        if from.is_empty() {
            return Err(format!(
                "invalid --rewrite-symbol {spec:?}: pattern before '=' must not be empty"
            ));
        }
        let pattern = regex::Regex::new(&from)
            .map_err(|error| format!("invalid --rewrite-symbol regex {from:?}: {error}"))?;
        Ok(Self {
            pattern,
            replacement: to.to_owned(),
        })
    }

    #[must_use]
    pub fn apply<'a>(&self, name: &'a str) -> std::borrow::Cow<'a, str> {
        self.pattern.replace_all(name, self.replacement.as_str())
    }
}

/// Metadata for one recorded sampling event in a multi-event profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedEventInfo {
    pub index: u32,
    pub name: String,
    pub unit: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FunctionCost {
    pub name: String,

    pub own: u64,

    pub total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StackView {
    #[default]
    Code,

    Tasks,

    Native,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileThread {
    pub row: u32,

    pub process: u32,
    pub pid: u32,
    pub tid: u32,

    pub name: Option<String>,
    pub samples: u64,
    pub weight: u64,

    pub zones: u64,

    pub blocked: u64,
    pub preempted: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallNode {
    pub parent: Option<usize>,
    pub name: String,
    pub own: u64,
    pub total: u64,
}

#[derive(Debug)]
pub struct ReadProfile {
    pub profile: Profile,

    pub truncated: bool,

    pub chunks: usize,
}

impl Profile {
    pub fn read(path: &Path) -> Result<ReadProfile, ProfileFileError> {
        if path.is_dir() {
            return Self::read_segments(path);
        }

        Self::from_bytes(&std::fs::read(path)?)
    }

    #[must_use]
    pub fn with_rewritten_symbols(&self, rules: &[SymbolRewrite]) -> Self {
        if rules.is_empty() {
            return Self::from_capture((*self.capture).clone());
        }
        let mut capture = (*self.capture).clone();
        // Pre-seed with existing function name offsets so rewriting function A
        // to match existing function B reuses B's exact StrId and merges them
        // in `canonical_functions`.
        let mut interned: std::collections::BTreeMap<String, u32> =
            std::collections::BTreeMap::new();
        for func in &capture.functions {
            let id = func.name.get();
            if id != NONE {
                let text = capture.string(id);
                if !text.is_empty() {
                    interned.entry(text.to_owned()).or_insert(id);
                }
            }
        }
        for index in 0..capture.functions.len() {
            let Some(func) = capture.functions.get(index) else {
                continue;
            };
            let orig = capture.string(func.name.get());
            if orig.is_empty() {
                continue;
            }
            let mut current = std::borrow::Cow::Borrowed(orig);
            for rule in rules {
                let next = rule.apply(&current);
                if matches!(next, std::borrow::Cow::Owned(_)) {
                    current = std::borrow::Cow::Owned(next.into_owned());
                }
            }
            if let std::borrow::Cow::Owned(rewritten) = current {
                if rewritten.as_bytes().contains(&0) {
                    continue;
                }
                let id = if let Some(&existing) = interned.get(&rewritten) {
                    existing
                } else {
                    if capture.strings.is_empty() {
                        capture.strings.push(0);
                    }
                    let end = capture
                        .strings
                        .len()
                        .saturating_add(rewritten.len())
                        .saturating_add(1);
                    let Ok(offset) = u32::try_from(capture.strings.len()) else {
                        continue;
                    };
                    if end >= NONE as usize {
                        continue;
                    }
                    capture.strings.extend_from_slice(rewritten.as_bytes());
                    capture.strings.push(0);
                    interned.insert(rewritten, offset);
                    offset
                };
                if let Some(func_mut) = capture.functions.get_mut(index) {
                    func_mut.name = id.into();
                }
            }
        }
        Self::from_capture(capture)
    }

    #[must_use]
    pub fn recorded_events(&self) -> Vec<RecordedEventInfo> {
        let Some(raw) = self.setting("events") else {
            return Vec::new();
        };
        raw.split(',')
            .filter(|name| !name.is_empty())
            .enumerate()
            .map(|(idx, name)| {
                let unit = if name == IBS_STALLS_EVENT {
                    IBS_STALLS_UNIT.to_owned()
                } else {
                    ProfileEvent::from_name(name).map_or_else(
                        || {
                            if idx == 0 {
                                self.setting("weight").unwrap_or("nanoseconds").to_owned()
                            } else {
                                name.to_owned()
                            }
                        },
                        |event| event.unit().to_owned(),
                    )
                };
                RecordedEventInfo {
                    index: u32::try_from(idx).unwrap_or(u32::MAX),
                    name: name.to_owned(),
                    unit,
                }
            })
            .collect()
    }

    #[must_use]
    pub fn event_totals(&self, event: u32) -> (u64, u64) {
        if self.capture.sample_events.is_empty() {
            return if event == 0 {
                (
                    u64::try_from(self.samples()).unwrap_or(u64::MAX),
                    self.total_weight(),
                )
            } else {
                (0, 0)
            };
        }
        let mut count = 0_u64;
        let mut weight = 0_u64;
        for (idx, sample) in self.capture.samples.iter().enumerate() {
            if self.capture.sample_events.get(idx).copied().unwrap_or(0) == event {
                count = count.saturating_add(1);
                weight = weight.saturating_add(sample.weight.get());
            }
        }
        (count, weight)
    }

    /// Total weight of samples taken strictly before `cutoff_ns` (monotonic ns),
    /// optionally restricted to one recorded event index.
    #[must_use]
    pub fn weight_before(&self, cutoff_ns: i64, event: Option<u32>) -> u64 {
        let mut weight = 0_u64;
        for (idx, sample) in self.capture.samples.iter().enumerate() {
            if let Some(ev) = event
                && self.capture.sample_events.get(idx).copied().unwrap_or(0) != ev
            {
                continue;
            }
            if sample.time.get() < cutoff_ns {
                weight = weight.saturating_add(sample.weight.get());
            }
        }
        weight
    }

    #[doc(hidden)]
    #[must_use]
    pub fn with_settings(&self, settings: &[(&str, &str)]) -> Self {
        let mut builder = crate::capture::builder::CaptureBuilder::new();
        builder.absorb(&self.capture);
        for &(key, value) in settings {
            builder.setting(key, value);
        }
        Self::from_capture(builder.finish())
    }

    #[doc(hidden)]
    #[must_use]
    pub fn of_stacks(unit: &str, stacks: &[(&[SourceFrame<'_>], u64)]) -> Self {
        use crate::capture::builder::{CaptureBuilder, LineInput};

        let mut builder = CaptureBuilder::new();
        builder.setting("weight", unit);
        let thread = builder.thread(crate::model::Pid::new(1), crate::model::Tid::new(1), 0);
        let mut frames = std::collections::BTreeMap::new();
        for (path, weight) in stacks {
            let stack: Vec<u32> = path
                .iter()
                .rev()
                .map(|&(function, file, line)| {
                    let next = frames.len() as u64;
                    *frames.entry((function, file, line)).or_insert_with(|| {
                        let frame = builder.frame(FrameKind::Native, NONE, next, 0);
                        let has_file = !file.is_empty();
                        let line = LineInput {
                            function,
                            file: has_file.then_some(file),
                            line,
                            column: 0,
                            declared: has_file.then_some((file, 1)),
                            role: 0,
                        };
                        builder.symbolize(frame, NONE, &[line]);
                        frame
                    })
                })
                .collect();
            let stack = builder.stack(&stack);
            builder.sample(thread, 0, *weight, stack, NONE);
        }

        Self::from_capture(builder.finish())
    }

    #[must_use]
    pub fn is_profile(bytes: &[u8]) -> bool {
        bytes.starts_with(&file::FILE_MAGIC)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<ReadProfile, ProfileFileError> {
        let read =
            file::read(bytes).map_err(|error| ProfileFileError::Invalid(error.to_string()))?;
        Ok(ReadProfile {
            profile: Self::from_capture(read.capture),
            truncated: read.truncated,
            chunks: read.chunks,
        })
    }

    pub fn to_bytes(&self) -> std::io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        file::write(&self.capture, &mut bytes)?;
        Ok(bytes)
    }

    pub fn write(&self, path: &Path) -> std::io::Result<()> {
        let out = std::io::BufWriter::new(std::fs::File::create(path)?);
        file::write(&self.capture, out)
    }

    #[must_use]
    pub fn samples(&self) -> usize {
        if self.capture.sample_events.is_empty() {
            return self.capture.samples.len();
        }
        usize::try_from(self.event_totals(0).0).unwrap_or(usize::MAX)
    }

    #[must_use]
    pub fn setting(&self, key: &str) -> Option<&str> {
        self.capture.setting(key)
    }

    #[must_use]
    pub fn settings(&self) -> Vec<(&str, &str)> {
        let capture = &self.capture;
        capture
            .settings
            .iter()
            .map(|setting| {
                (
                    capture.string(setting.key.get()),
                    capture.string(setting.value.get()),
                )
            })
            .collect()
    }

    #[must_use]
    pub fn span(&self) -> (i64, i64) {
        self.capture.span()
    }

    #[must_use]
    pub fn total_weight(&self) -> u64 {
        if self.capture.sample_events.is_empty() {
            return self
                .capture
                .samples
                .iter()
                .map(|sample| sample.weight.get())
                .sum();
        }
        self.event_totals(0).1
    }

    #[must_use]
    pub fn keys(&self, granularity: Granularity) -> Keys<'_> {
        Keys::new(&self.capture, granularity)
    }

    #[must_use]
    pub fn threads(&self) -> Vec<ProfileThread> {
        let capture = &self.capture;
        let mut threads = std::collections::BTreeMap::<u32, ProfileThread>::new();
        let new = |row: u32| {
            let thread = capture.thread(row);
            ProfileThread {
                row,
                process: thread.process.get(),
                pid: capture.process(thread.process.get()).pid.get(),
                tid: thread.tid.get(),
                name: Some(capture.string(thread.name.get()))
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned),
                samples: 0,
                weight: 0,
                zones: 0,
                blocked: 0,
                preempted: 0,
            }
        };

        for range in &capture.sample_ranges {
            let samples = capture.thread_samples(range);
            let events = capture.thread_sample_events(range);
            let row = range.thread.get();
            let thread = threads.entry(row).or_insert_with(|| new(row));
            for (idx, sample) in samples.iter().enumerate() {
                if events.get(idx).copied().unwrap_or(0) == 0 {
                    thread.samples += 1;
                    thread.weight += sample.weight.get();
                }
            }
        }

        for range in &capture.zone_ranges {
            let row = range.thread.get();
            threads.entry(row).or_insert_with(|| new(row)).zones += u64::from(range.count.get());
        }

        for range in &capture.off_cpu_ranges {
            let row = range.thread.get();
            let thread = threads.entry(row).or_insert_with(|| new(row));
            for interval in capture.thread_off_cpu(range) {
                let total = if interval.preempted == 0 {
                    &mut thread.blocked
                } else {
                    &mut thread.preempted
                };
                *total += interval.duration.get();
            }
        }

        threads.into_values().collect()
    }

    #[must_use]
    pub fn command(&self, process: u32) -> Option<&str> {
        self.capture
            .setting(&command_setting(process))
            .filter(|command| !command.is_empty())
    }

    #[must_use]
    pub fn command_identity(&self, process: u32) -> Option<CommandIdentity<'_>> {
        if let Some(command) = self.command(process) {
            return Some(CommandIdentity::Argv(command));
        }

        let record = self.capture.processes.get(process as usize)?;
        let name = self.capture.string(record.name.get());
        if !name.is_empty() {
            return Some(CommandIdentity::Comm(name));
        }

        self.capture
            .threads
            .iter()
            .find(|thread| thread.process.get() == process && thread.tid.get() == record.pid.get())
            .map(|thread| self.capture.string(thread.name.get()))
            .filter(|name| !name.is_empty())
            .map(CommandIdentity::Comm)
    }

    #[must_use]
    pub fn throttles(&self) -> u64 {
        self.capture
            .account(crate::capture::records::AccountKind::Throttles as u32)
    }

    #[must_use]
    pub fn top(&self, view: StackView) -> Vec<FunctionCost> {
        self.top_of(view, Source::Samples, Granularity::Function)
    }

    #[must_use]
    pub fn top_of(
        &self,
        view: StackView,
        source: Source,
        granularity: Granularity,
    ) -> Vec<FunctionCost> {
        let keys = self.keys(granularity);
        keys.functions(&Query {
            source,
            ..query(view)
        })
        .rows
        .into_iter()
        .map(|cost| FunctionCost {
            name: keys.name(cost.key),
            own: cost.own,
            total: cost.total,
        })
        .collect()
    }

    #[must_use]
    pub fn call_tree(&self, view: StackView) -> Vec<CallNode> {
        self.call_tree_of(view, Source::Samples, Granularity::Function, false)
    }

    #[must_use]
    pub fn call_tree_of(
        &self,
        view: StackView,
        source: Source,
        granularity: Granularity,
        invert: bool,
    ) -> Vec<CallNode> {
        let keys = self.keys(granularity);
        let tree = keys.aggregate(&Query {
            source,
            invert,
            ..query(view)
        });

        tree.parent
            .iter()
            .zip(&tree.key)
            .zip(tree.own.iter().zip(&tree.total))
            .map(|((&parent, &key), (&own, &total))| CallNode {
                parent: (parent != NONE).then_some(parent as usize),
                name: keys.name(key),
                own,
                total,
            })
            .collect()
    }

    #[must_use]
    pub fn lost_samples(&self) -> u64 {
        self.capture
            .account(crate::capture::records::AccountKind::LostSamples as u32)
    }

    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "a percentage needs no more precision than f64's"
    )]
    pub fn dropped_samples(&self) -> Option<String> {
        let lost = self.lost_samples();
        if lost == 0 {
            return None;
        }

        let total = (self.samples() as u64).saturating_add(lost);
        let unit = if self.setting("weight") == Some("executions") {
            "calls"
        } else {
            "samples"
        };
        Some(format!(
            "the kernel dropped {lost} of {total} {unit} ({:.1}%)",
            lost as f64 * 100.0 / total as f64
        ))
    }

    #[must_use]
    pub fn shortened_stacks(&self) -> u64 {
        self.capture
            .account(crate::capture::records::AccountKind::ShortenedStacks as u32)
    }

    #[must_use]
    pub fn off_cpu_lost(&self) -> u64 {
        self.capture
            .account(crate::capture::records::AccountKind::OffCpuLost as u32)
    }

    #[must_use]
    pub fn lost_records(&self) -> u64 {
        self.capture
            .account(crate::capture::records::AccountKind::LostRecords as u32)
    }

    #[must_use]
    pub fn unsymbolized_frames(&self) -> u64 {
        let count = self
            .capture
            .frames
            .iter()
            .enumerate()
            .filter(|&(index, frame)| {
                frame.kind == crate::capture::records::FrameKind::Native as u8
                    && u32::try_from(index)
                        .is_ok_and(|index| self.capture.frame_lines(index).is_empty())
            })
            .count();
        u64::try_from(count).unwrap_or(u64::MAX)
    }

    #[must_use]
    pub fn kept_share(&self) -> Option<(u64, u64)> {
        use crate::capture::records::AccountKind;
        let raised = self.capture.account(AccountKind::RaisedSamples as u32);
        let kept = self.capture.account(AccountKind::KeptSamples as u32);
        (kept < raised).then_some((raised, kept))
    }

    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "a margin needs no more precision than f64's"
    )]
    pub fn share_margin(&self) -> f64 {
        let (sum, squares) = self
            .capture
            .samples
            .iter()
            .map(|sample| sample.weight.get() as f64)
            .fold((0.0, 0.0), |(sum, squares), weight| {
                (sum + weight, weight.mul_add(weight, squares))
            });
        if sum <= 0.0 {
            return 1.0;
        }

        let effective = sum * sum / squares;
        (1.96 * 0.5 / effective.sqrt()).min(1.0)
    }

    #[must_use]
    pub fn sampled_cpu(&self) -> u64 {
        match self
            .capture
            .account(crate::capture::records::AccountKind::SampledCpu as u32)
        {
            0 => self.total_weight(),
            sampled => sampled,
        }
    }

    #[must_use]
    pub fn counted(&self) -> u64 {
        self.capture
            .account(crate::capture::records::AccountKind::Counted as u32)
    }

    #[must_use]
    pub fn repeats(&self) -> u64 {
        self.capture
            .account(crate::capture::records::AccountKind::Repeats as u32)
    }

    #[must_use]
    pub fn truncations(&self) -> Vec<(String, u64)> {
        record::truncation_counts(&self.capture)
            .into_iter()
            .map(|(reason, count)| (reason.describe().to_owned(), count))
            .collect()
    }

    #[must_use]
    pub fn stack_copy_exhausted(&self) -> u64 {
        self.capture
            .account(AccountKind::Truncated as u32 + Truncation::StackCopyExhausted as u32)
    }

    #[must_use]
    pub fn off_cpu_lanes(&self, query: &Query, buckets: usize) -> Vec<OffCpuLane> {
        crate::analysis::off_cpu(&self.capture, query, buckets)
    }

    #[must_use]
    pub fn kernel_lanes(
        &self,
        keys: &Keys<'_>,
        query: &Query,
        buckets: usize,
    ) -> Vec<crate::analysis::KernelLane> {
        crate::analysis::kernel_lanes(&self.capture, keys, query, buckets)
    }

    #[must_use]
    pub fn gaps(&self) -> Vec<(i64, i64)> {
        self.capture
            .gaps
            .iter()
            .map(|gap| (gap.start.get(), gap.end.get()))
            .collect()
    }

    #[must_use]
    pub fn paused(&self, reason: GapReason) -> Vec<(i64, i64)> {
        self.capture
            .gaps
            .iter()
            .filter(|gap| gap.reason == reason as u8)
            .map(|gap| (gap.start.get(), gap.end.get()))
            .collect()
    }

    #[must_use]
    pub fn budget_changes(&self) -> Vec<(i64, String)> {
        self.markers(MarkerKind::Budget)
    }

    #[must_use]
    pub fn task_snapshot_problems(&self) -> Vec<(i64, String)> {
        self.markers(MarkerKind::TaskSnapshot)
    }

    fn markers(&self, kind: MarkerKind) -> Vec<(i64, String)> {
        let capture = &self.capture;
        capture
            .markers
            .iter()
            .filter(|marker| marker.kind == kind as u8)
            .map(|marker| {
                (
                    marker.time.get(),
                    capture.string(marker.text.get()).to_owned(),
                )
            })
            .collect()
    }

    #[must_use]
    pub fn recorder_cpu(&self) -> (u64, u64) {
        (
            self.capture.account(AccountKind::RecorderCpu as u32),
            self.capture.account(AccountKind::RecorderLoading as u32),
        )
    }

    #[must_use]
    pub fn recorder_setup(&self) -> u64 {
        self.capture.account(AccountKind::RecorderSetup as u32)
    }

    #[must_use]
    pub fn off_cpu(&self) -> Vec<OffCpuInterval> {
        let capture = &self.capture;
        let mut intervals = Vec::with_capacity(capture.off_cpu.len());

        for range in &capture.off_cpu_ranges {
            let (pid, tid) = ids_of(capture, range.thread.get());
            intervals.extend(
                capture
                    .thread_off_cpu(range)
                    .iter()
                    .map(|interval| OffCpuInterval {
                        pid,
                        tid,
                        time: interval.time.get(),
                        duration: interval.duration.get(),
                        preempted: interval.preempted != 0,
                        began_unseen: interval.flags
                            & crate::capture::records::OFF_CPU_BEGAN_UNSEEN
                            != 0,
                        ended_unseen: interval.flags
                            & crate::capture::records::OFF_CPU_ENDED_UNSEEN
                            != 0,
                    }),
            );
        }

        intervals
    }

    #[must_use]
    pub fn stacks(&self) -> Vec<SampledStack> {
        let capture = &self.capture;
        let mut stacks = Vec::with_capacity(capture.samples.len());

        for range in &capture.sample_ranges {
            let (pid, tid) = ids_of(capture, range.thread.get());
            for sample in capture.thread_samples(range) {
                let (functions, ending) = self.names(sample.stack.get());
                let task = capture
                    .tasks
                    .get(sample.task.get() as usize)
                    .map(|task| task.number.get());
                stacks.push(SampledStack {
                    task,
                    pid,
                    tid,
                    time: sample.time.get(),
                    weight: sample.weight.get(),
                    functions,
                    ending,
                });
            }
        }

        stacks
    }

    #[must_use]
    pub fn task_waits(&self) -> Vec<TaskWaitStack> {
        let capture = &self.capture;
        capture
            .task_waits
            .iter()
            .map(|wait| {
                let task = capture.task(wait.task.get());
                let (functions, ending) = self.names(wait.stack.get());
                TaskWaitStack {
                    noun: capture.string(task.runtime.get()).to_owned(),
                    task: task.number.get(),
                    time: wait.time.get(),
                    weight: wait.weight.get(),
                    state: capture.string(wait.state.get()).to_owned(),
                    functions,
                    ending,
                }
            })
            .collect()
    }

    #[must_use]
    pub fn tasks(&self) -> Vec<ProfileTask> {
        let capture = &self.capture;
        let mut weights = vec![(0_u64, 0_u64); capture.tasks.len()];

        for sample in &capture.samples {
            if let Some(weight) = weights.get_mut(sample.task.get() as usize) {
                weight.0 += sample.weight.get();
            }
        }

        for wait in &capture.task_waits {
            if let Some(weight) = weights.get_mut(wait.task.get() as usize) {
                weight.1 += wait.weight.get();
            }
        }

        capture
            .tasks
            .iter()
            .zip(weights)
            .zip(0_u32..)
            .map(|((task, (weight, waited)), row)| {
                let labels = match task.labels.get() {
                    NONE => Vec::new(),
                    labels => capture
                        .string(labels)
                        .lines()
                        .filter_map(|line| line.split_once('='))
                        .map(|(key, value)| (key.to_owned(), value.to_owned()))
                        .collect(),
                };

                ProfileTask {
                    row,
                    noun: capture.string(task.runtime.get()).to_owned(),
                    number: task.number.get(),
                    labels,
                    weight,
                    waited,
                }
            })
            .collect()
    }

    #[must_use]
    pub fn task_samples(&self) -> u64 {
        self.capture.account(AccountKind::TaskSamples as u32)
    }

    #[must_use]
    pub fn task_snapshots(&self) -> (u64, u64, u64) {
        let account = |kind: AccountKind| self.capture.account(kind as u32);
        (
            account(AccountKind::Snapshots),
            account(AccountKind::SnapshotPause),
            account(AccountKind::SnapshotFailures),
        )
    }

    #[must_use]
    pub fn interpreted(&self) -> bool {
        self.capture
            .frames
            .iter()
            .any(|frame| frame.kind == FrameKind::Interpreted as u8)
    }

    #[must_use]
    pub fn live_snapshots(&self) -> (u64, u64, u64) {
        let account = |kind: AccountKind| self.capture.account(kind as u32);
        (
            account(AccountKind::LiveSnapshots),
            account(AccountKind::LiveRead),
            account(AccountKind::SnapshotChanged),
        )
    }

    fn names(&self, stack: u32) -> (Vec<String>, StackEnding) {
        let capture = &self.capture;
        let mut functions = Vec::new();
        let mut ending = StackEnding::Complete;
        for frame in capture.stack_frames(stack) {
            let record = capture.frame(frame);
            if record.kind == FrameKind::Truncated as u8 {
                let reason = Truncation::from_number(record.address.get())
                    .map_or("unknown", Truncation::describe);
                ending = StackEnding::Truncated(reason.to_owned());
                continue;
            }

            let lines = capture.frame_lines(frame);
            if lines.is_empty() {
                functions.push(self.address_name(frame));
            }

            for line in lines {
                functions.push(function_name(capture, line.function.get()).to_owned());
            }
        }

        (functions, ending)
    }

    fn address_name(&self, frame: u32) -> String {
        let record = self.capture.frame(frame);
        let module = record.module.get();
        if module == NONE {
            return format!("{:#x}", record.address.get());
        }

        let path = self.capture.string(self.capture.module(module).path.get());
        let name = Path::new(path)
            .file_name()
            .map_or_else(|| path.into(), |name| name.to_string_lossy());
        format!("{name}+{:#x}", record.address.get())
    }

    fn check_bias(&self, program: &Path, expected: crate::LoadBias) -> Result<(), RecordError> {
        let program =
            session::which(program).and_then(|program| std::fs::canonicalize(program).ok());
        let capture = &self.capture;

        for mapping in &capture.mappings {
            let Some(module) = capture.modules.get(mapping.module.get() as usize) else {
                continue;
            };
            let path = capture.string(module.path.get());
            if program.as_deref() == Some(Path::new(path)) && mapping.bias.get() != expected.get() {
                return Err(RecordError::Misplaced {
                    expected: expected.get(),
                    actual: mapping.bias.get(),
                });
            }
        }

        Ok(())
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "Capture::validate checks every line's function, and line keys come from lines"
)]
fn function_name(capture: &Capture, function: u32) -> &str {
    debug_assert!(
        (function as usize) < capture.functions.len(),
        "function {function} of {}",
        capture.functions.len(),
    );
    capture.string(capture.functions[function as usize].name.get())
}

fn ids_of(capture: &Capture, thread: u32) -> (u32, u32) {
    let row = capture.thread(thread);
    (capture.process(row.process.get()).pid.get(), row.tid.get())
}

#[must_use]
pub fn command_setting(process: u32) -> String {
    format!("command {process}")
}

pub const ARGUMENTS: &str = "arguments";

#[must_use]
pub fn arguments_setting(process: u32) -> String {
    format!("arguments {process}")
}

#[must_use]
pub fn encode_arguments<A: AsRef<std::ffi::OsStr>>(
    arguments: impl IntoIterator<Item = A>,
) -> String {
    let arguments: Vec<_> = arguments
        .into_iter()
        .map(|argument| argument.as_ref().to_string_lossy().into_owned())
        .collect();
    serde_json::to_string(&arguments).unwrap_or_default()
}

#[must_use]
pub fn encode_cmdline(cmdline: &[u8]) -> String {
    use std::os::unix::ffi::OsStrExt as _;

    let Some(last) = cmdline.iter().rposition(|byte| *byte != 0) else {
        return "[]".to_owned();
    };
    encode_arguments(
        cmdline
            .get(..=last)
            .unwrap_or_default()
            .split(|byte| *byte == 0)
            .map(std::ffi::OsStr::from_bytes),
    )
}

#[derive(Debug, thiserror::Error)]
pub enum ProfileFileError {
    #[error(transparent)]
    Io(#[from] std::io::Error),

    #[error("{0}")]
    Invalid(String),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::builder::CaptureBuilder;
    use crate::capture::records::{AccountKind, FrameKind, NONE};
    use crate::model::{Pid, Tid};

    fn lossy(weight: &str, kept: u64, lost: u64) -> Profile {
        let mut builder = CaptureBuilder::new();
        builder.setting("weight", weight);
        let frame = builder.frame(FrameKind::Native, NONE, 0x1000, 0);
        let stack = builder.stack(&[frame]);
        let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
        for time in 0..kept {
            builder.sample(thread, time.cast_signed(), 1, stack, NONE);
        }
        builder.count(AccountKind::LostSamples as u32, lost);
        Profile::from_capture(builder.finish())
    }

    #[test]
    fn dropped_samples_are_said_in_the_recordings_unit() {
        assert_eq!(
            lossy("executions", 4, 2).dropped_samples().as_deref(),
            Some("the kernel dropped 2 of 6 calls (33.3%)")
        );
        assert_eq!(
            lossy("nanoseconds", 9, 1).dropped_samples().as_deref(),
            Some("the kernel dropped 1 of 10 samples (10.0%)")
        );
        assert_eq!(lossy("executions", 6, 0).dropped_samples(), None);
    }
}
