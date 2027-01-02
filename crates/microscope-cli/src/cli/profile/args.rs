use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Duration;

use super::record::{duration, positive_duration};
use super::report;
use microscope_engine::profiler::{CpuList, Granularity, Profile, StackView, SyscallLevel};

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum PresetArg {
    /// 49 samples a second, auto stack copy, off-CPU off, syscall counts, 1% CPU budget:
    /// safe in production.
    Prod,

    /// 999 samples a second with a deep stack copy, off-CPU on, and syscall counts.
    Dev,

    /// 9999 samples a second, off-CPU on, and full syscall capture.
    Max,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum SymbolsArg {
    /// From the debug information on this host, as the recording ends.
    Now,

    /// Wherever the profile is opened, from the modules' build ids: this
    /// host keeps only build ids and addresses.
    Later,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, clap::ValueEnum)]
pub enum StacksArg {
    /// Each stack as its code sees it: Python and JavaScript functions
    /// without the interpreter's own frames, and each async task's own
    /// stack.
    #[default]
    Code,

    /// Each async task's own stack, with the interpreter's frames.
    Tasks,

    /// The native frames each thread ran.
    Native,
}

impl StacksArg {
    /// Maps this CLI view to the profiler query's [`Look`].
    #[must_use]
    pub const fn look(self) -> microscope_engine::profiler::Look {
        match self {
            Self::Code => microscope_engine::profiler::Look::Code,
            Self::Tasks => microscope_engine::profiler::Look::Tasks,
            Self::Native => microscope_engine::profiler::Look::Native,
        }
    }

    /// Short human-readable label for status strips.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Code => "code",
            Self::Tasks => "tasks",
            Self::Native => "native",
        }
    }

    /// Toggles between `code` (hiding interpreter/runtime frames) and `native`.
    #[must_use]
    pub const fn toggle_code_native(self) -> Self {
        match self {
            Self::Native => Self::Code,
            Self::Code | Self::Tasks => Self::Native,
        }
    }
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum HwCountersArg {
    Off,
    Basic,
    All,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum OnOff {
    On,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EventArg {
    Sampled(microscope_engine::profiler::ProfileEvent),
    Topdown,
}

/// Reads an event by its name, or in perf's `rNNNN` form.
fn event(text: &str) -> Result<EventArg, String> {
    if text == "topdown" {
        return Ok(EventArg::Topdown);
    }
    microscope_engine::profiler::ProfileEvent::from_name(text)
        .map(EventArg::Sampled)
        .ok_or_else(|| {
            "expected cpu-clock, cycles, instructions, branch-misses, cache-misses, \
             page-faults, minor-faults, major-faults, topdown, or rNNNN"
                .to_owned()
        })
}

impl EventArg {
    /// The event sampled, or none for `topdown`, which is only counted.
    const fn sampled(self) -> Option<microscope_engine::profiler::ProfileEvent> {
        match self {
            Self::Sampled(event) => Some(event),
            Self::Topdown => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EnvVar {
    pub(super) key: OsString,
    pub(super) value: OsString,
}

impl std::str::FromStr for EnvVar {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let (key, value) = crate::args::parse_environment_variable(raw)?;
        Ok(Self { key, value })
    }
}

const RECORD_EXAMPLES: &str = "\
Examples:
  microscope record -- ./program arg1
  microscope record --web --duration 30s -- ./program
  microscope record -o out.usprof --report -- ./program
  microscope record --attach 1234 --duration 30s
  microscope record --syscalls calls --print-syscalls -- ./program
  microscope record --preset prod --continuous profiles/ --attach server
  microscope record --set record.stack-bytes=32768 -- ./program
  microscope record --symbolize later -o base.usprof -- ./program

`microscope profile microscope.usprof` reads what this writes, and
`microscope profile --base base.usprof new.usprof` compares two recordings.

The rarer knobs are [record] settings, set in the settings file or as
--set record.NAME=VALUE: stack-bytes, budget, syscall-cap, probe-timeout,
segment, and keep.";

const PROFILE_EXAMPLES: &str = "\
Examples:
  microscope profile
  microscope profile out.usprof
  microscope profile out.usprof --tree --focus parse_request
  microscope profile out.usprof --json --limit 50
  microscope profile --base before.usprof after.usprof
  microscope profile out.usprof --syscalls --syscall-filter 'trace=openat status=failed'
  microscope profile out.usprof --disassemble hot_loop --set disassembly.syntax=att
  microscope profile symbolize out.usprof
  microscope profile flame --project checkout --since 15m
  microscope profile over-time --by service.version --compare previous-period

With no file or subcommand, summarizes the profile of the latest local
`microscope run`. `--base` compares functions and hardware counters, and
reads profiles recorded with `--symbolize later` too.";

/// How often a launched program is run again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Repeat {
    Times(u32),
    For(Duration),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
enum RepeatParseError {
    #[error("a program runs at least once")]
    ZeroTimes,
    #[error(transparent)]
    Duration(#[from] super::record::DurationParseError),
}

fn repeat(text: &str) -> Result<Repeat, RepeatParseError> {
    if let Ok(times) = text.parse::<u32>() {
        return if times == 0 {
            Err(RepeatParseError::ZeroTimes)
        } else {
            Ok(Repeat::Times(times))
        };
    }

    Ok(Repeat::For(positive_duration(text)?))
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI boolean flags parsed directly by clap"
)]
#[derive(Debug, clap::Args)]
#[command(after_help = RECORD_EXAMPLES)]
pub struct RecordArgs {
    /// The program to record and its arguments.
    #[arg(
        last = true,
        required_unless_present = "attach",
        value_name = "PROGRAM",
        help_heading = "Target"
    )]
    pub(super) command: Vec<OsString>,

    /// Record a running process, by its id or its name, without stopping
    /// it, until it exits or Ctrl-C.
    #[arg(
        short = 'p',
        long,
        value_name = "PID|NAME",
        conflicts_with = "command",
        help_heading = "Target"
    )]
    pub(super) attach: Option<String>,

    /// Run the launched program in DIR instead of the current directory.
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with = "attach",
        help_heading = "Target"
    )]
    pub(super) cwd: Option<PathBuf>,

    /// Set NAME to VALUE in the launched program's environment. May be repeated.
    #[arg(
        long = "env",
        value_name = "NAME=VALUE",
        conflicts_with = "attach",
        help_heading = "Target"
    )]
    pub(super) env: Vec<EnvVar>,

    /// Pin the launched program to these CPUs, such as `2` or `0,2-3`,
    /// leaving microscope every core for its own work.
    #[arg(
        long,
        value_name = "LIST",
        conflicts_with = "attach",
        help_heading = "Target"
    )]
    pub(super) cpu: Option<CpuList>,

    /// Stop recording after DURATION, such as 30s or 5m; a started program
    /// is then killed.
    #[arg(long, value_name = "DURATION", value_parser = duration, help_heading = "Target")]
    pub(super) duration: Option<Duration>,

    /// Run the launched program N times, or again and again for a DURATION
    /// such as 2s, and merge the runs into one profile.
    #[arg(
        long,
        value_name = "N|DURATION",
        value_parser = repeat,
        conflicts_with_all = ["attach", "continuous", "window"],
        help_heading = "Target"
    )]
    pub(super) repeat: Option<Repeat>,

    /// Write the profile to FILE.
    #[arg(
        short,
        long,
        value_name = "FILE",
        default_value = "microscope.usprof",
        help_heading = "Output"
    )]
    pub(super) output: PathBuf,

    /// Keep only the last DURATION of the recording, such as 30s. SIGUSR2
    /// saves the window as it is to FILE-1.usprof, FILE-2.usprof, and so
    /// on, as the recording goes on; FILE gets the last window.
    #[arg(long, value_name = "DURATION", value_parser = positive_duration, help_heading = "Output")]
    pub(super) window: Option<Duration>,

    /// Record without end into DIR, as a segment file every [record]
    /// segment, each a complete profile of its span, deleting segments
    /// older than [record] keep. SIGUSR2 ends a segment early. `microscope
    /// profile DIR` reads them as one profile.
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with_all = ["window", "output"],
        help_heading = "Output"
    )]
    pub(super) continuous: Option<PathBuf>,

    /// When frames get their source lines.
    #[arg(
        long,
        value_enum,
        default_value = "now",
        value_name = "WHEN",
        help_heading = "Output"
    )]
    pub(super) symbolize: SymbolsArg,

    /// Print the summary report to standard output once the recording ends.
    #[arg(long, conflicts_with = "continuous", help_heading = "Output")]
    pub(super) report: bool,

    /// Render the recorded profile graphically in a Kitty-capable terminal
    /// once the `.usprof` write completes (`inline` or `interactive`).
    #[arg(
        long,
        value_enum,
        value_name = "MODE",
        conflicts_with_all = ["continuous", "web", "report"],
        help_heading = "Output"
    )]
    pub(super) visual: Option<VisualArg>,

    /// How much to record, and what it may cost the program.
    #[arg(long, value_enum, default_value = "dev", help_heading = "Sampling")]
    pub(super) preset: PresetArg,

    /// Samples a second of each thread's CPU time, over the preset's.
    #[arg(long, value_name = "HZ", help_heading = "Sampling")]
    pub(super) rate: Option<u32>,

    /// Sample these events: cpu-clock, cycles, instructions, branch-misses,
    /// cache-misses, page-faults, minor-faults, major-faults, topdown (counts
    /// top-down L1/L2 pipeline slots on AMD Zen 4/5 and Intel ICL+ alongside
    /// the default), or rNNNN, the processor's own number for an event in
    /// hexadecimal, as in perf. By default, CPU recordings sample hardware cycles
    /// on Intel (using PEBS when available), and cpu-clock on AMD or when
    /// hardware counters are unavailable. May be repeated or separated by
    /// commas.
    #[arg(
        long,
        value_parser = event,
        value_name = "EVENT",
        value_delimiter = ',',
        conflicts_with = "function",
        help_heading = "Sampling"
    )]
    pub(super) event: Vec<EventArg>,

    /// Count calls of SYMBOL and sample their stacks, instead of CPU time.
    #[arg(
        long,
        value_name = "SYMBOL",
        conflicts_with = "rate",
        help_heading = "Sampling"
    )]
    pub(super) function: Option<String>,

    /// Sample every N occurrences of --event, or capture a stack every N
    /// calls of --function, still counting every call.
    #[arg(
        long,
        value_name = "N",
        conflicts_with = "rate",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "Sampling"
    )]
    pub(super) period: Option<u64>,

    /// Include kernel CPU time in samples, naming the system call on its
    /// calling user stack. On by default on Linux when BPF capabilities are
    /// available; pass explicitly to require it, or `--no-kernel-stacks` to
    /// sample user space only.
    #[arg(
        long,
        conflicts_with_all = ["function", "no_kernel_stacks"],
        help_heading = "Sampling"
    )]
    pub(super) kernel_stacks: bool,

    /// Sample user space only, excluding kernel CPU time (the default when BPF
    /// capabilities are unavailable).
    #[arg(long, conflicts_with = "kernel_stacks", help_heading = "Sampling")]
    pub(super) no_kernel_stacks: bool,

    /// Record each interval a thread spends off its CPU, blocked or
    /// preempted, over the preset's choice: on except in production.
    #[arg(long, value_enum, help_heading = "Sampling")]
    pub(super) off_cpu: Option<OnOff>,

    /// Hardware PMU counters to open alongside a recording over the preset's
    /// choice: `off` in prod, `basic` (cycles and instructions) in dev, `all`
    /// (cycles, instructions, branches, and cache) in max.
    #[arg(long, value_enum, help_heading = "Sampling")]
    pub(super) hw_counters: Option<HwCountersArg>,

    /// Read where the program's tasks wait, such as goroutines and tokio
    /// tasks, and where its threads are, Python and JavaScript functions
    /// included, every DURATION, such as 100ms.
    /// Each snapshot reads the program's memory as it runs, leaving out each
    /// task or thread that changes while read, and the report counts those.
    #[arg(long, value_name = "DURATION", value_parser = positive_duration, help_heading = "Sampling")]
    pub(super) snapshots: Option<Duration>,

    /// Let microscope stop the program where that records more: each
    /// snapshot stops it to read a complete one, and without the BPF
    /// privileges ptrace traces system calls, stopping it at each call.
    /// Never in production: --preset prod refuses it.
    #[arg(long, help_heading = "Sampling")]
    pub(super) allow_stopping: bool,

    /// The instrumentation sites to switch on in a program built with
    /// microscope's probes SDK: all, off, or names separated by commas, where a
    /// name that ends in `*` is a prefix.
    #[arg(
        long,
        value_name = "SITES",
        default_value = "all",
        help_heading = "Sampling"
    )]
    pub(super) probes: String,

    /// How much of each system call to record, over the preset's: off;
    /// sampled, zero-privilege periodic sampling of blocking syscalls via
    /// /proc without stopping the program; counts, every call counted in the
    /// kernel, with the failed and slow ones kept (prod, dev); calls, every
    /// call with its arguments and stack; or full, also whole strings and the
    /// bytes behind pointers (max). Kernel tracing needs `CAP_BPF` and
    /// `CAP_PERFMON`; without them the preset's level records no calls and
    /// says why, unless --allow-stopping traces them with ptrace or
    /// --syscalls sampled samples them via /proc.
    #[arg(long, value_name = "LEVEL", help_heading = "System calls")]
    pub(super) syscalls: Option<SyscallLevel>,

    /// Keep only the system calls FILTER selects, expressions separated by
    /// spaces: `trace=%net,openat status=failed fd=3 signal=SIGTERM`.
    #[arg(long, value_name = "FILTER", help_heading = "System calls")]
    pub(super) syscall_filter: Option<String>,

    /// Also print each system call to standard error as it returns, in
    /// the layout of `profile --syscalls`. Needs --syscalls calls or full.
    #[arg(long, help_heading = "System calls")]
    pub(super) print_syscalls: bool,

    /// Save the window, or end the segment, when a system call takes at
    /// least DURATION, such as 100ms, as SIGUSR2 does.
    #[arg(long, value_name = "DURATION", value_parser = positive_duration, help_heading = "System calls")]
    pub(super) save_on_slow: Option<Duration>,

    /// Save the window, or end the segment, when a system call fails with
    /// one of ERRNOS, such as EIO,ENOSPC, as SIGUSR2 does.
    #[arg(long, value_name = "ERRNOS", help_heading = "System calls")]
    pub(super) save_on_errno: Option<String>,

    /// Bundle machine code and line annotations for sampled functions inside
    /// the `.usprof` file so annotated disassembly works offline after this
    /// machine or temporary build disappears. Source file text is omitted unless
    /// `--include-source` is also passed.
    #[arg(long = "self-contained", help_heading = "Output")]
    pub(super) self_contained: bool,

    /// Requires `--self-contained`. Also embed referenced source file text
    /// alongside bundled disassembly metadata.
    #[arg(
        long = "include-source",
        requires = "self_contained",
        help_heading = "Output"
    )]
    pub(super) include_source: bool,

    #[command(flatten)]
    pub web: crate::web::WebOptArgs,

    #[command(flatten)]
    pub(super) debug_files: crate::args::DebugFileArgs,

    #[command(flatten)]
    pub settings: crate::args::SettingsArgs,

    #[command(flatten)]
    pub cache: crate::args::CacheArgs,
}

impl RecordArgs {
    /// The events to sample: explicit events from `--event`, or hardware
    /// `cycles` when `--event topdown` is given without a sampled event.
    pub(super) fn sampled_events(&self) -> Vec<microscope_engine::profiler::ProfileEvent> {
        let mut unique = Vec::new();
        for event in self.event.iter().filter_map(|event| event.sampled()) {
            if !unique.contains(&event) {
                unique.push(event);
            }
        }
        if unique.is_empty() && self.event.contains(&EventArg::Topdown) {
            unique.push(microscope_engine::profiler::ProfileEvent::Cycles);
        }

        unique
    }

    pub(super) fn has_explicit_sampled_event(&self) -> bool {
        self.event.iter().any(|event| event.sampled().is_some())
    }
}

/// Inspect a local profile, symbolize a deferred profile, or query fleet profiles.
#[derive(clap::Args)]
#[command(after_help = PROFILE_EXAMPLES, args_conflicts_with_subcommands = true)]
pub struct ProfileArgs {
    #[command(subcommand)]
    pub command: Option<ProfileCommand>,

    /// Summarize the profile of a local `microscope run` (defaults to the
    /// latest run when no ID or directory is given).
    #[arg(
        long,
        value_name = "ID|DIR",
        num_args = 0..=1,
        default_missing_value = "",
        conflicts_with = "file",
        help_heading = "Target"
    )]
    pub run: Option<String>,

    #[command(flatten)]
    pub report: ReportArgs,
}

#[derive(clap::Subcommand)]
pub enum ProfileCommand {
    /// Give a profile recorded with `--symbolize later` its source lines.
    Symbolize(SymbolizeArgs),

    /// Query the fleet's recorded profiles on a Microscope server.
    #[command(flatten)]
    Fleet(crate::cli::query::ProfilesCommand),
}

#[derive(Debug, clap::Args)]
#[expect(clippy::struct_excessive_bools, reason = "one per flag")]
pub struct ReportArgs {
    /// The profile to inspect, or a directory of --continuous segments.
    /// Defaults to the latest local `microscope run`'s profile when omitted.
    #[arg(help_heading = "Target")]
    pub(super) file: Option<PathBuf>,

    /// Compare absolute costs against this profile.
    #[arg(long, value_name = "FILE", help_heading = "View")]
    pub(super) base: Option<PathBuf>,

    /// Relocated executable or directory to match by digest or build ID when
    /// disassembling a profile whose recorded binary path is gone (repeatable).
    #[arg(long = "binary", value_name = "PATH", help_heading = "Target")]
    pub(super) binaries: Vec<PathBuf>,

    /// Work count completed by this recording (for example items or requests);
    /// divides reported costs to compare cost per unit of work.
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "View"
    )]
    pub(super) work: Option<u64>,

    /// Requires --base. Work count completed by the --base recording for
    /// per-unit-of-work comparisons.
    #[arg(
        long = "base-work",
        value_name = "N",
        requires = "base",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "View"
    )]
    pub(super) base_work: Option<u64>,

    /// Show the call tree instead of the most expensive functions.
    #[arg(long, help_heading = "View")]
    pub(super) tree: bool,

    /// Show this function's callers and callees; --tree shows its
    /// subtree. With --syscalls, only the calls whose stack passes through it.
    #[arg(long, value_name = "SYMBOL", help_heading = "View")]
    pub(super) focus: Option<String>,

    /// Show profile-annotated disassembly for SYMBOL, in the syntax of
    /// [disassembly] syntax.
    ///
    /// Where the processor tags the instructions it samples, they divide SYMBOL's time by
    /// how long each stalled (AMD IBS), or with `--event cycles` by how often each was tagged.
    #[arg(
        long,
        value_name = "SYMBOL",
        conflicts_with_all = ["syscalls", "syscall_filter", "focus", "tree"],
        help_heading = "View"
    )]
    pub(super) disassemble: Option<String>,

    /// Requires --disassemble and --base. Symbol name to disassemble in the
    /// --base profile when a function was renamed or changed template/namespace
    /// between before and after.
    #[arg(
        long = "base-symbol",
        value_name = "SYMBOL",
        requires = "disassemble",
        requires = "base",
        help_heading = "View"
    )]
    pub(super) base_symbol: Option<String>,

    /// Show where snapshots found tasks and threads, each weighted by the
    /// time it stands for, rather than the CPU samples.
    #[arg(long, help_heading = "View")]
    pub(super) waits: bool,

    /// Print the system calls the recording kept, in the order they
    /// returned.
    #[arg(long, help_heading = "View")]
    pub(super) syscalls: bool,

    /// Print only the system calls FILTER keeps: `trace=openat
    /// status=failed`, with expressions separated by spaces. Implies --syscalls.
    #[arg(long, value_name = "FILTER", help_heading = "View")]
    pub(super) syscall_filter: Option<String>,

    /// Requires --syscalls (or --syscall-filter). Print a table of system calls
    /// and their sites instead of the call log.
    #[arg(long, help_heading = "View")]
    pub(super) summary: bool,

    /// List each repetition recorded with `--repeat` (duration, CPU time,
    /// samples, coverage, exit status, and counters) plus summary spread.
    #[arg(
        long,
        conflicts_with_all = ["base", "syscalls", "syscall_filter", "disassemble", "tree", "focus", "pprof"],
        help_heading = "View"
    )]
    pub(super) runs: bool,

    /// Select 1-indexed repetition N from a `--repeat` recording.
    #[arg(
        long,
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(1..),
        help_heading = "Filter"
    )]
    pub(super) iteration: Option<u32>,

    /// Select 1-indexed repetition N as the baseline (from `--base`, or from
    /// this file when `--base` is omitted and `--iteration` is given).
    #[arg(
        long = "base-iteration",
        value_name = "N",
        value_parser = clap::value_parser!(u32).range(1..),
        help_heading = "Filter"
    )]
    pub(super) base_iteration: Option<u32>,

    /// Report only the samples of process PID; repeatable.
    #[arg(
        long,
        value_name = "PID",
        conflicts_with = "base",
        help_heading = "Filter"
    )]
    pub(super) pid: Vec<u32>,

    /// Report only the samples of thread TID; repeatable.
    #[arg(
        long,
        value_name = "TID",
        conflicts_with = "base",
        help_heading = "Filter"
    )]
    pub(super) tid: Vec<u32>,

    /// Report only processes whose command line or recorded comm holds TEXT,
    /// in the --base profile too, as `--command type=renderer`.
    #[arg(long, value_name = "TEXT", help_heading = "Filter")]
    pub(super) command: Option<String>,

    /// Select which recorded event to report in a multi-event profile
    /// (e.g. `--event branch-misses`).
    #[arg(
        long,
        value_name = "EVENT",
        conflicts_with_all = ["waits", "syscalls", "syscall_filter"],
        help_heading = "Filter"
    )]
    pub(super) event: Option<String>,

    /// Metric unit for function weights and --base diffs (scales sample shares
    /// against recorded PMU hardware counters when the recording used cpu-clock).
    #[arg(
        long,
        value_enum,
        conflicts_with_all = ["syscalls", "syscall_filter"],
        help_heading = "Filter"
    )]
    pub(super) metric: Option<MetricArg>,

    #[command(flatten)]
    pub(super) look: LookArgs,

    /// Tell frames apart by their lines, not only their functions.
    #[arg(long, help_heading = "Stack shaping")]
    pub(super) lines: bool,

    /// Count each inlined function as part of the function it was inlined into.
    /// On by default for code with line tables only, unless --focus is given.
    #[arg(long, conflicts_with = "lines", help_heading = "Stack shaping")]
    pub(super) fold_inlines: bool,

    /// Requires --tree. Nest each function's callers under it, out to the
    /// outermost frame: with --focus, the callers of that function only.
    #[arg(
        long,
        requires = "tree",
        conflicts_with = "base",
        help_heading = "Stack shaping"
    )]
    pub(super) invert: bool,

    /// Rewrite symbol names with FROM=TO regex substitution before aggregating,
    /// focusing, disassembling, or diffing (repeatable; escape `=` in FROM as
    /// `\=`; `$1`/`${name}` expand captures, `$$` is a literal `$`), e.g.
    /// `--rewrite-symbol 'N_AVX2::=N_AVX3_DL::'`.
    #[arg(
        long = "rewrite-symbol",
        value_name = "FROM=TO",
        help_heading = "Stack shaping"
    )]
    pub(super) rewrite_symbol: Vec<String>,

    /// Disable automatic pairing of compiler-generated anonymous symbol
    /// suffixes (Zig `__anon_*`/`__struct_*`, Rust `::h*`, LLVM `.llvm.*`)
    /// in `--base` diffs.
    #[arg(
        long = "exact-symbols",
        alias = "no-normalize-symbols",
        help_heading = "Stack shaping"
    )]
    pub(super) exact_symbols: bool,

    #[command(flatten)]
    pub(super) reshapes: Reshapes,

    /// Show this many functions, call sites of system calls, messages, and
    /// threads that ran zones.
    #[arg(long, value_name = "N", default_value_t = 20, help_heading = "Output")]
    pub(super) limit: usize,

    /// Hide call-tree nodes (or --disassemble blocks) below this percentage of
    /// the total (or of the focused/disassembled symbol's total). Pass `0` with
    /// `--disassemble` to show every block and disable collapsing cold stretches.
    #[arg(
        long,
        value_name = "PERCENT",
        default_value_t = 1.0,
        help_heading = "Output"
    )]
    pub(super) min_percent: f64,

    /// Requires --tree. Limit call-tree output to at most N levels below each root (`0` shows only roots).
    #[arg(long, value_name = "N", requires = "tree", help_heading = "Output")]
    pub(super) max_depth: Option<usize>,

    /// Print the report as JSON.
    #[arg(
        long,
        conflicts_with_all = ["syscalls", "syscall_filter", "disassemble", "tree", "focus", "pprof"],
        help_heading = "Output"
    )]
    pub(super) json: bool,

    /// Export the profile as a gzipped pprof protobuf (use `-` for stdout).
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["syscalls", "syscall_filter", "disassemble", "tree", "focus", "base", "json"],
        help_heading = "Output"
    )]
    pub(super) pprof: Option<PathBuf>,

    /// Render the profile graphically in a Kitty-capable terminal (`inline`
    /// scrollback flamegraph or `interactive` viewer). Falls back to text on
    /// unsupported terminals, pipes, or `TERM=dumb`.
    #[arg(
        long,
        value_enum,
        value_name = "MODE",
        conflicts_with_all = ["json", "pprof", "runs", "syscalls", "syscall_filter", "summary", "disassemble", "selection_json"],
        help_heading = "Output"
    )]
    pub(super) visual: Option<VisualArg>,

    /// Emit the active profile `Selection` as typed JSON to stdout without
    /// requiring a TTY (leaves `--json` report schemas unchanged).
    #[arg(
        long = "selection-json",
        conflicts_with_all = ["json", "pprof", "visual", "runs", "syscalls", "syscall_filter", "summary", "disassemble"],
        help_heading = "Output"
    )]
    pub(super) selection_json: bool,

    /// Target a specific frame key or symbol name for `--selection-json`.
    #[arg(long, value_name = "KEY", help_heading = "Output")]
    pub(super) select: Option<String>,

    #[command(flatten)]
    pub settings: crate::args::SettingsArgs,

    #[command(flatten)]
    pub cache: crate::args::CacheArgs,
}

impl ReportArgs {
    pub(super) const fn has_process_filter(&self) -> bool {
        !self.pid.is_empty() || !self.tid.is_empty() || self.command.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum VisualArg {
    /// Emit a crisp flamegraph inline in terminal scrollback and exit.
    Inline,
    /// Open an interactive alt-screen terminal viewer.
    Interactive,
}

impl VisualArg {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Inline => "inline",
            Self::Interactive => "interactive",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub(super) enum MetricArg {
    Time,
    Cycles,
    Instructions,
}

impl From<MetricArg> for report::Metric {
    fn from(arg: MetricArg) -> Self {
        match arg {
            MetricArg::Time => Self::Time,
            MetricArg::Cycles => Self::Cycles,
            MetricArg::Instructions => Self::Instructions,
        }
    }
}

#[derive(Debug, Default)]
pub struct Reshapes(pub(super) Vec<report::Reshape>);

const RESHAPES: [(&str, &str, bool); 4] = [
    (
        "merge",
        "Remove this function from every stack and add its time to its caller",
        true,
    ),
    (
        "drop",
        "Remove every sample whose stack contains this function",
        true,
    ),
    (
        "collapse",
        "Merge each run of this function calling itself into its first call",
        true,
    ),
    (
        "collapse-recursion",
        "Cut every cycle out of each stack, direct or through other functions: a \
         function called again cuts the stack back to its first call",
        false,
    ),
];

impl clap::FromArgMatches for Reshapes {
    fn from_arg_matches(matches: &clap::ArgMatches) -> Result<Self, clap::Error> {
        let mut given: Vec<(usize, report::Reshape)> = Vec::new();
        for (name, _, named) in RESHAPES {
            let given_here =
                matches.value_source(name) == Some(clap::parser::ValueSource::CommandLine);
            let (indices, values): (Vec<usize>, Vec<Option<String>>) = if !given_here {
                continue;
            } else if named {
                (
                    matches.indices_of(name).into_iter().flatten().collect(),
                    matches
                        .get_many::<String>(name)
                        .into_iter()
                        .flatten()
                        .cloned()
                        .map(Some)
                        .collect(),
                )
            } else {
                (matches.index_of(name).into_iter().collect(), vec![None])
            };
            for (index, value) in indices.into_iter().zip(values) {
                let reshape = match (name, value) {
                    ("merge", Some(symbol)) => report::Reshape::Merge(symbol),
                    ("drop", Some(symbol)) => report::Reshape::Drop(symbol),
                    ("collapse", Some(symbol)) => report::Reshape::Collapse(symbol),
                    _ => report::Reshape::Cycles,
                };
                given.push((index, reshape));
            }
        }

        given.sort_by_key(|(index, _)| *index);
        Ok(Self(
            given.into_iter().map(|(_, reshape)| reshape).collect(),
        ))
    }

    fn update_from_arg_matches(&mut self, matches: &clap::ArgMatches) -> Result<(), clap::Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

impl clap::Args for Reshapes {
    fn augment_args(mut command: clap::Command) -> clap::Command {
        for (name, help, named) in RESHAPES {
            let arg = clap::Arg::new(name)
                .long(name)
                .help(help)
                .help_heading("Stack shaping");
            command = command.arg(if named {
                arg.value_name("SYMBOL").action(clap::ArgAction::Append)
            } else {
                arg.action(clap::ArgAction::SetTrue)
            });
        }
        command
    }

    fn augment_args_for_update(command: clap::Command) -> clap::Command {
        Self::augment_args(command)
    }
}

const SYMBOLIZE_EXAMPLES: &str = "\
Examples:
  microscope profile symbolize out.usprof
  microscope profile symbolize out.usprof -o symbolized.usprof --debuginfod";

#[derive(Debug, clap::Args)]
#[command(after_help = SYMBOLIZE_EXAMPLES)]
pub struct SymbolizeArgs {
    /// The profile to give source lines.
    pub(super) file: PathBuf,

    /// Write the profile to FILE rather than over the one read.
    #[arg(short, long, value_name = "FILE")]
    pub(super) output: Option<PathBuf>,

    #[command(flatten)]
    pub(super) debug_files: crate::args::DebugFileArgs,

    #[command(flatten)]
    pub cache: crate::args::CacheArgs,
}

/// How a report sees each stack's frames.
#[derive(Debug, clap::Args)]
pub struct LookArgs {
    /// Which frames each stack shows.
    #[arg(
        long,
        value_enum,
        default_value = "code",
        help_heading = "Stack shaping"
    )]
    pub(super) stacks: StacksArg,
}

impl ReportArgs {
    pub(super) fn default_for(file: PathBuf) -> Self {
        Self {
            file: Some(file),
            base: None,
            binaries: Vec::new(),
            work: None,
            base_work: None,
            tree: false,
            focus: None,
            disassemble: None,
            base_symbol: None,
            waits: false,
            syscalls: false,
            syscall_filter: None,
            summary: false,
            runs: false,
            iteration: None,
            base_iteration: None,
            pid: Vec::new(),
            tid: Vec::new(),
            command: None,
            event: None,
            metric: None,
            look: LookArgs {
                stacks: StacksArg::Code,
            },
            lines: false,
            fold_inlines: false,
            invert: false,
            rewrite_symbol: Vec::new(),
            exact_symbols: false,
            reshapes: Reshapes::default(),
            limit: 20,
            min_percent: 1.0,
            max_depth: None,
            json: false,
            pprof: None,
            visual: None,
            selection_json: false,
            select: None,
            settings: crate::args::SettingsArgs::default(),
            cache: crate::args::CacheArgs::default(),
        }
    }

    /// The filter of the system calls to print: empty for every call, and
    /// none when the report is not of system calls.
    pub(super) fn syscall_log(&self) -> Option<&str> {
        self.syscall_filter
            .as_deref()
            .or_else(|| self.syscalls.then_some(""))
    }

    pub(super) fn granularity(&self, profile: &Profile) -> Granularity {
        if self.lines {
            Granularity::Line
        } else if self.fold_inlines || self.focus.is_none() && profile.has_line_tables_only() {
            Granularity::PhysicalFunction
        } else {
            Granularity::Function
        }
    }
}

impl LookArgs {
    pub(super) const fn view(&self) -> StackView {
        match self.stacks {
            StacksArg::Code => StackView::Code,
            StacksArg::Tasks => StackView::Tasks,
            StacksArg::Native => StackView::Native,
        }
    }
}
