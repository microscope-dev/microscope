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
mod portable;
pub use crate::target::{perf_decode, perf_types};
pub use portable::{PortableManifest, PortableModuleSummary, PortableOmittedModule};
pub(crate) mod probes;
mod record;

mod segments;
pub use segments::{RunMeta, RunRecord};
mod session;
mod syscall_trace;
pub use crate::analysis::inspect::{
    InspectedCommand, InspectedModule, InspectedProcess, Inspection, TIME_BINS,
};
mod symbols;
mod syscalls;
pub use syscalls::{RecordedEvent, RecordedSyscalls, SyscallFrame, SyscallPlace};
mod tasks;
mod zones;

pub use crate::analysis::{
    Metric, MetricScale, SYMBOL_ALIASES_SETTING, SymbolAliasGroup, merge_symbol_aliases,
    parse_symbol_aliases, symbol_norm,
};
pub use crate::capture::records::GapReason;
pub use crate::target::perf_types::{CpuList, HwCounters, PreciseLevel, SamplingPrecision};

/// Shared `Capture::settings` keys for opportunistic PMU and `TopDown` counters,
/// used by both the recorder (`session.rs`) and report renderers (`text` & `json`).
pub mod pmu_keys {
    pub const CYCLES: &str = "pmu cycles";
    pub const INSTRUCTIONS: &str = "pmu instructions";
    pub const BRANCHES: &str = "pmu branches";
    pub const BRANCH_MISSES: &str = "pmu branch misses";
    pub const CACHE_REFERENCES: &str = "pmu cache references";
    pub const CACHE_MISSES: &str = "pmu cache misses";
    pub const TASK_CLOCK_NS: &str = "target cpu ns";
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

/// Begins the name of the event that holds the instructions a precise event tagged.
/// The event's own samples are of where the thread was when it was interrupted.
pub const TAGGED_EVENT: &str = "tagged-";

/// The setting with the percentage of the run an event was sampled for, where the CPU
/// had too few counters for all of it.
pub(crate) fn sampled_share(event: u32) -> String {
    match event {
        0 => "sampled share".to_owned(),
        event => format!("sampled share {event}"),
    }
}

/// Display unit for [`IBS_STALLS_EVENT`].
pub const IBS_STALLS_UNIT: &str = "stall cycles";
pub use crate::capture::records::MarkerKind;
pub use crate::unwind::sample::CHAIN_LIMIT;
pub use annotate::{
    CodeBlock, CodeLine, Disassembly, InstructionCost, InstructionWeights, LineCost, LineCosts,
};
pub use collector::ProbeSelection;
pub use session::{
    Attachment, RecordNote, Recording, Save, Watch, affordable_rate, record, record_attached,
    record_attached_many, record_attached_many_exact, record_watched, record_watched_with_pid,
};
pub use symbols::ModuleSymbols;
pub use syscall_trace::capture::SyscallCapture;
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

use std::path::PathBuf;

use crate::capture::records::NONE;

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
        self.rate_for(crate::backend::HOST_OS)
    }

    #[must_use]
    pub const fn rate_for(self, os: crate::TargetOs) -> u32 {
        match (os, self) {
            (crate::TargetOs::Macos, Self::Production) => 99,
            (crate::TargetOs::Linux, Self::Production) => 49,
            (_, Self::Development) => 999,
            (_, Self::Maximum) => 9999,
        }
    }

    #[must_use]
    pub const fn off_cpu(self) -> bool {
        !matches!(self, Self::Production)
    }

    #[must_use]
    pub const fn hw_counters(self) -> HwCounters {
        match self {
            Self::Production => HwCounters::Off,
            Self::Development => HwCounters::Basic,
            Self::Maximum => HwCounters::All,
        }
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
        self.stack_copy_for(crate::backend::HOST_OS)
    }

    #[must_use]
    pub const fn stack_copy_for(self, os: crate::TargetOs) -> StackCopy {
        match (os, self) {
            (_, Self::Production) => StackCopy::Auto,
            (crate::TargetOs::Macos, Self::Development) => StackCopy::Bytes(DEEP_STACK_COPY),
            (_, Self::Maximum) => StackCopy::Bytes(MAX_RATE_STACK_COPY),
            (_, Self::Development) => StackCopy::Bytes(DEV_STACK_COPY),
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

/// Two samples with this much stack still fit a 128 KiB ring. Copying more needs a larger
/// one, which a second recording at the same time cannot get on a machine with 32 CPUs.
pub const DEV_STACK_COPY: u32 = 62 * 1024;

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

    /// The processor's own number for an event, written `rNNNN` as in perf.
    Raw(u64),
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
            Self::Raw(_) => "events",
        }
    }

    #[must_use]
    pub fn name(self) -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed(match self {
            Self::CpuClock => "cpu-clock",
            Self::Cycles => "cycles",
            Self::Instructions => "instructions",
            Self::BranchMisses => "branch-misses",
            Self::CacheMisses => "cache-misses",
            Self::PageFaults => "page-faults",
            Self::MinorFaults => "minor-faults",
            Self::MajorFaults => "major-faults",
            Self::Raw(config) => return format!("r{config:04x}").into(),
        })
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
            _ => name
                .strip_prefix('r')
                .filter(|hex| hex.len() <= 16 && hex.bytes().all(|digit| digit.is_ascii_hexdigit()))
                .and_then(|hex| u64::from_str_radix(hex, 16).ok())
                .map(Self::Raw),
        }
    }

    #[must_use]
    pub const fn is_fault(self) -> bool {
        matches!(
            self,
            Self::PageFaults | Self::MinorFaults | Self::MajorFaults
        )
    }

    /// Default sample period for fault events when `--period` is not given.
    /// Page and minor faults fire tens of thousands of times per second during
    /// allocations, so sampling every 100th fault avoids ring overflow while
    /// major faults are rare enough to capture every single one.
    #[must_use]
    pub const fn default_fault_period(self) -> Option<u64> {
        match self {
            Self::PageFaults | Self::MinorFaults => Some(100),
            Self::MajorFaults => Some(1),
            _ => None,
        }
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
                period: Some(1),
                ..
            } if event.is_fault() => write!(f, "{} (every fault)", event.name()),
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
                match event.default_fault_period() {
                    Some(1) | None => write!(f, "{} (every fault)", event.name()),
                    Some(period) => write!(f, "{} every {period}", event.name()),
                }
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

/// Whether to include kernel CPU time in samples, attributing it to the calling user stack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum KernelStacks {
    /// Sample user space only (`EXCLUDE_KERNEL`).
    Off,

    /// Sample kernel CPU time when BPF and perf privileges allow it; otherwise
    /// fall back quietly to user-only sampling.
    #[default]
    IfAble,

    /// Resolved from [`Self::IfAble`] when initial probes succeeded; still falls
    /// back quietly to [`Self::Off`] if BPF loading fails (for example inside an
    /// unprivileged user namespace with fake capabilities).
    Auto,

    /// Require kernel stack sampling (fail if unavailable or unsupported).
    Always,
}

impl KernelStacks {
    #[must_use]
    pub const fn enabled(self) -> bool {
        matches!(self, Self::Auto | Self::Always)
    }

    #[must_use]
    pub const fn required(self) -> bool {
        matches!(self, Self::Always)
    }

    #[must_use]
    pub const fn tried(self) -> bool {
        matches!(self, Self::IfAble | Self::Auto | Self::Always)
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
    reason = "independent recording feature toggles (off_cpu, symbols_later, topdown, fallback_to_clock)"
)]
#[derive(Debug, Clone, PartialEq)]
pub struct RecordOptions {
    pub source: SampleSource,
    pub stack: StackCopy,

    pub function_period: u64,

    pub kernel_stacks: KernelStacks,

    pub max_frames: usize,

    pub ring_pages: usize,

    pub max_queue_bytes: Option<usize>,

    pub max_events: usize,

    pub off_cpu: bool,

    pub hw_counters: HwCounters,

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

    /// When true and `source` is `ProfileEvent::Cycles`, sample
    /// `SampleSource::Clock` instead if hardware `cycles` cannot be opened, or
    /// if AMD IBS samples them: it interrupts long after a slow instruction.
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
            kernel_stacks: KernelStacks::IfAble,
            max_frames: 512,
            ring_pages: preset.ring_pages(),
            max_queue_bytes: None,
            max_events: 65_536,
            off_cpu: preset.off_cpu(),
            hw_counters: preset.hw_counters(),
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
    Launch(#[from] crate::backend::perf::LaunchError),

    #[error(transparent)]
    Attach(#[from] crate::backend::perf::OpenError),

    #[error("{0}")]
    Unsupported(String),

    #[error("starting the program failed: {0}")]
    Start(std::io::Error),

    #[error("tracing system calls failed: {0}")]
    Syscalls(String),

    #[error("the program has no function named '{0}'")]
    NoSuchFunction(String),

    #[error(
        "the program has no native function named '{0}'; --function only counts native \
         C/C++/Rust/Go functions, not Python or JavaScript functions"
    )]
    NoSuchNativeFunction(String),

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

mod profile;
pub use profile::Profile;
use profile::function_name;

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

    /// Whether this only places another event's weight within functions, so
    /// reports leave it out unless asked.
    pub helper: bool,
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
