use std::ffi::OsString;
use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::config::RecordConfig;
use super::format::plural;
use super::terminal::ColorChoice;
use anyhow::{Context, Result};
use microscope_engine::profiler::budget::Budget;
use microscope_engine::profiler::{
    CommandIdentity, CpuList, Cuts, GapReason, Granularity, MOST_STACK_COPY, MarkerKind, Preset,
    ProbeSelection, Profile, RecordOptions, SampleSource, Save, Source, StackCopy, StackView,
    Stopping, SyscallLevel, SyscallOptions, Watch,
};

mod calls;
pub(super) mod json;
pub(super) mod report;
pub(super) mod symbol_norm;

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

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum StacksArg {
    /// Each stack as its code sees it: Python and JavaScript functions
    /// without the interpreter's own frames, and each async task's own
    /// stack.
    Code,

    /// Each async task's own stack, with the interpreter's frames.
    Tasks,

    /// The native frames each thread ran.
    Native,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum OnOff {
    On,
    Off,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum EventArg {
    CpuClock,
    Cycles,
    Instructions,
    BranchMisses,
    CacheMisses,
    PageFaults,
    MinorFaults,
    MajorFaults,
    Topdown,
}

impl EventArg {
    /// The event sampled, or none for `topdown`, which is only counted.
    const fn sampled(self) -> Option<microscope_engine::profiler::ProfileEvent> {
        use microscope_engine::profiler::ProfileEvent;
        Some(match self {
            Self::CpuClock => ProfileEvent::CpuClock,
            Self::Cycles => ProfileEvent::Cycles,
            Self::Instructions => ProfileEvent::Instructions,
            Self::BranchMisses => ProfileEvent::BranchMisses,
            Self::CacheMisses => ProfileEvent::CacheMisses,
            Self::PageFaults => ProfileEvent::PageFaults,
            Self::MinorFaults => ProfileEvent::MinorFaults,
            Self::MajorFaults => ProfileEvent::MajorFaults,
            Self::Topdown => return None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct EnvVar {
    key: OsString,
    value: OsString,
}

impl std::str::FromStr for EnvVar {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let Some((key, value)) = raw.split_once('=') else {
            return Err(format!("expected NAME=VALUE, found '{raw}'"));
        };
        if key.is_empty() {
            return Err("environment variable name before '=' must not be empty".to_owned());
        }
        if key.contains('\0') || value.contains('\0') {
            return Err("environment variable must not contain NUL bytes".to_owned());
        }
        Ok(Self {
            key: OsString::from(key),
            value: OsString::from(value),
        })
    }
}

const RECORD_EXAMPLES: &str = "\
Examples:
  microscope record -- ./program arg1
  microscope record -o out.usprof --report -- ./program
  microscope record --attach 1234 --duration 30s
  microscope record --syscalls calls --print-syscalls -- ./program
  microscope record --preset prod --continuous profiles/ --attach server
  microscope record --set record.stack-bytes=32768 -- ./program
  microscope record --symbolize later -o base.usprof -- ./program

`microscope report microscope.usprof` reads what this writes, and
`microscope report --base base.usprof new.usprof` compares two recordings.

The rarer knobs are [record] settings, set in the settings file or as
--set record.NAME=VALUE: stack-bytes, budget, syscall-cap, probe-timeout,
segment, and keep.";

const REPORT_EXAMPLES: &str = "\
Examples:
  microscope report out.usprof
  microscope report out.usprof --tree --focus parse_request
  microscope report out.usprof --json --limit 50
  microscope report --base before.usprof after.usprof
  microscope report out.usprof --syscalls --syscall-filter 'trace=openat status=failed'
  microscope report out.usprof --disassemble hot_loop --set disassembly.syntax=att

`microscope report --base` compares functions and hardware counters, and reads
profiles recorded with `--symbolize later` too.";

/// How often a launched program is run again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Repeat {
    Times(u32),
    For(Duration),
}

fn repeat(text: &str) -> Result<Repeat, String> {
    if let Ok(times) = text.parse::<u32>() {
        return if times == 0 {
            Err("a program runs at least once".to_owned())
        } else {
            Ok(Repeat::Times(times))
        };
    }

    positive_duration(text).map(Repeat::For)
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
    command: Vec<OsString>,

    /// Record a running process, by its id or its name, without stopping
    /// it, until it exits or Ctrl-C.
    #[arg(
        short = 'p',
        long,
        value_name = "PID|NAME",
        conflicts_with = "command",
        help_heading = "Target"
    )]
    attach: Option<String>,

    /// Set NAME to VALUE in the launched program's environment. May be repeated.
    #[arg(
        long = "env",
        value_name = "NAME=VALUE",
        conflicts_with = "attach",
        help_heading = "Target"
    )]
    env: Vec<EnvVar>,

    /// Pin the launched program to these CPUs, such as `2` or `0,2-3`,
    /// leaving microscope every core for its own work.
    #[arg(
        long,
        value_name = "LIST",
        conflicts_with = "attach",
        help_heading = "Target"
    )]
    cpu: Option<CpuList>,

    /// Stop recording after DURATION, such as 30s or 5m; a started program
    /// is then killed.
    #[arg(long, value_name = "DURATION", value_parser = duration, help_heading = "Target")]
    duration: Option<Duration>,

    /// Run the launched program N times, or again and again for a DURATION
    /// such as 2s, and merge the runs into one profile.
    #[arg(
        long,
        value_name = "N|DURATION",
        value_parser = repeat,
        conflicts_with_all = ["attach", "continuous", "window"],
        help_heading = "Target"
    )]
    repeat: Option<Repeat>,

    /// Write the profile to FILE.
    #[arg(
        short,
        long,
        value_name = "FILE",
        default_value = "microscope.usprof",
        help_heading = "Output"
    )]
    output: PathBuf,

    /// Keep only the last DURATION of the recording, such as 30s. SIGUSR2
    /// saves the window as it is to FILE-1.usprof, FILE-2.usprof, and so
    /// on, as the recording goes on; FILE gets the last window.
    #[arg(long, value_name = "DURATION", value_parser = positive_duration, help_heading = "Output")]
    window: Option<Duration>,

    /// Record without end into DIR, as a segment file every [record]
    /// segment, each a complete profile of its span, deleting segments
    /// older than [record] keep. SIGUSR2 ends a segment early. `microscope
    /// report DIR` reads them as one profile.
    #[arg(
        long,
        value_name = "DIR",
        conflicts_with_all = ["window", "output"],
        help_heading = "Output"
    )]
    continuous: Option<PathBuf>,

    /// When frames get their source lines.
    #[arg(
        long,
        value_enum,
        default_value = "now",
        value_name = "WHEN",
        help_heading = "Output"
    )]
    symbolize: SymbolsArg,

    /// Print the summary report to standard output once the recording ends.
    #[arg(long, conflicts_with = "continuous", help_heading = "Output")]
    report: bool,

    /// How much to record, and what it may cost the program.
    #[arg(long, value_enum, default_value = "dev", help_heading = "Sampling")]
    preset: PresetArg,

    /// Samples a second of each thread's CPU time, over the preset's.
    #[arg(long, value_name = "HZ", help_heading = "Sampling")]
    rate: Option<u32>,

    /// Sample these events: cpu-clock, cycles, instructions, branch-misses,
    /// cache-misses, page-faults, minor-faults, major-faults, or topdown
    /// (counts top-down L1/L2 pipeline slots on AMD Zen 4/5 and Intel ICL+
    /// alongside hardware cycles). By default, CPU recordings sample hardware
    /// cycles (using AMD IBS / Intel PEBS when available) and fall back to
    /// cpu-clock when hardware counters are unavailable; pass --event
    /// cpu-clock for explicit software-timer sampling. May be repeated or
    /// separated by commas.
    #[arg(
        long,
        value_enum,
        hide_possible_values = true,
        value_name = "EVENT",
        value_delimiter = ',',
        conflicts_with = "function",
        help_heading = "Sampling"
    )]
    event: Vec<EventArg>,

    /// Count calls of SYMBOL and sample their stacks, instead of CPU time.
    #[arg(
        long,
        value_name = "SYMBOL",
        conflicts_with = "rate",
        help_heading = "Sampling"
    )]
    function: Option<String>,

    /// Sample every N occurrences of --event, or capture a stack every N
    /// calls of --function, still counting every call.
    #[arg(
        long,
        value_name = "N",
        conflicts_with = "rate",
        value_parser = clap::value_parser!(u64).range(1..),
        help_heading = "Sampling"
    )]
    period: Option<u64>,

    /// Include kernel CPU time in samples, naming the system call on its
    /// calling user stack. Requires `CAP_PERFMON` and `CAP_BPF` (or
    /// `CAP_SYS_ADMIN`).
    #[arg(long, conflicts_with = "function", help_heading = "Sampling")]
    kernel_stacks: bool,

    /// Record each interval a thread spends off its CPU, blocked or
    /// preempted, over the preset's choice: on except in production.
    #[arg(long, value_enum, help_heading = "Sampling")]
    off_cpu: Option<OnOff>,

    /// Read where the program's tasks wait, such as goroutines and tokio
    /// tasks, and where its threads are, Python and JavaScript functions
    /// included, every DURATION, such as 100ms.
    /// Each snapshot reads the program's memory as it runs, leaving out each
    /// task or thread that changes while read, and the report counts those.
    #[arg(long, value_name = "DURATION", value_parser = positive_duration, help_heading = "Sampling")]
    snapshots: Option<Duration>,

    /// Let microscope stop the program where that records more: each
    /// snapshot stops it to read a complete one, and without the BPF
    /// privileges ptrace traces system calls, stopping it at each call.
    /// Never in production: --preset prod refuses it.
    #[arg(long, help_heading = "Sampling")]
    allow_stopping: bool,

    /// The instrumentation sites to switch on in a program built with
    /// microscope's probes SDK: all, off, or names separated by commas, where a
    /// name that ends in `*` is a prefix.
    #[arg(
        long,
        value_name = "SITES",
        default_value = "all",
        help_heading = "Sampling"
    )]
    probes: String,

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
    syscalls: Option<SyscallLevel>,

    /// Keep only the system calls FILTER selects, expressions separated by
    /// spaces: `trace=%net,openat status=failed fd=3 signal=SIGTERM`.
    #[arg(long, value_name = "FILTER", help_heading = "System calls")]
    syscall_filter: Option<String>,

    /// Also print each system call to standard error as it returns, in
    /// the layout of `report --syscalls`. Needs --syscalls calls or full.
    #[arg(long, help_heading = "System calls")]
    print_syscalls: bool,

    /// Save the window, or end the segment, when a system call takes at
    /// least DURATION, such as 100ms, as SIGUSR2 does.
    #[arg(long, value_name = "DURATION", value_parser = positive_duration, help_heading = "System calls")]
    save_on_slow: Option<Duration>,

    /// Save the window, or end the segment, when a system call fails with
    /// one of ERRNOS, such as EIO,ENOSPC, as SIGUSR2 does.
    #[arg(long, value_name = "ERRNOS", help_heading = "System calls")]
    save_on_errno: Option<String>,

    #[command(flatten)]
    pub settings: crate::args::SettingsArgs,

    #[command(flatten)]
    pub cache: crate::args::CacheArgs,
}

impl RecordArgs {
    /// The events to sample: explicit events from `--event`, or hardware
    /// `cycles` when `--event topdown` is given without a sampled event.
    fn sampled_events(&self) -> Vec<microscope_engine::profiler::ProfileEvent> {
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

    fn has_explicit_sampled_event(&self) -> bool {
        self.event.iter().any(|event| event.sampled().is_some())
    }
}

#[derive(Debug, clap::Args)]
#[command(after_help = REPORT_EXAMPLES)]
#[expect(clippy::struct_excessive_bools, reason = "one per flag")]
pub struct ReportArgs {
    /// The profile to report, or a directory of --continuous segments.
    file: PathBuf,

    /// Compare absolute costs against this profile.
    #[arg(long, value_name = "FILE", help_heading = "View")]
    base: Option<PathBuf>,

    /// Show the call tree instead of the most expensive functions.
    #[arg(long, help_heading = "View")]
    tree: bool,

    /// Show this exact function's callers and callees; --tree shows its
    /// subtree. With --syscalls, only the calls whose stack passes through it.
    #[arg(long, value_name = "SYMBOL", help_heading = "View")]
    focus: Option<String>,

    /// Show profile-annotated disassembly for SYMBOL, in the syntax of
    /// [disassembly] syntax.
    #[arg(
        long,
        value_name = "SYMBOL",
        conflicts_with_all = ["syscalls", "syscall_filter", "focus", "tree"],
        help_heading = "View"
    )]
    disassemble: Option<String>,

    /// Symbol name to disassemble in the --base profile when a function was
    /// renamed or changed template/namespace between before and after.
    #[arg(
        long = "base-symbol",
        value_name = "SYMBOL",
        requires = "disassemble",
        requires = "base",
        help_heading = "View"
    )]
    base_symbol: Option<String>,

    /// Show where snapshots found tasks and threads, each weighted by the
    /// time it stands for, rather than the CPU samples.
    #[arg(long, help_heading = "View")]
    waits: bool,

    /// Print the system calls the recording kept, in the order they
    /// returned.
    #[arg(long, help_heading = "View")]
    syscalls: bool,

    /// Print only the system calls FILTER keeps: `trace=openat
    /// status=failed`, with expressions separated by spaces. Implies --syscalls.
    #[arg(long, value_name = "FILTER", help_heading = "View")]
    syscall_filter: Option<String>,

    /// With --syscalls, a table of the calls and their sites instead.
    #[arg(long, help_heading = "View")]
    summary: bool,

    /// Report only the samples of process PID; repeatable.
    #[arg(
        long,
        value_name = "PID",
        conflicts_with = "base",
        help_heading = "Filter"
    )]
    pid: Vec<u32>,

    /// Report only the samples of thread TID; repeatable.
    #[arg(
        long,
        value_name = "TID",
        conflicts_with = "base",
        help_heading = "Filter"
    )]
    tid: Vec<u32>,

    /// Report only processes whose command line or recorded comm holds TEXT,
    /// in the --base profile too, as `--command type=renderer`.
    #[arg(long, value_name = "TEXT", help_heading = "Filter")]
    command: Option<String>,

    /// Select which recorded event to report in a multi-event profile
    /// (e.g. `--event branch-misses`).
    #[arg(
        long,
        value_name = "EVENT",
        conflicts_with_all = ["waits", "syscalls", "syscall_filter"],
        help_heading = "Filter"
    )]
    event: Option<String>,

    /// Metric unit for function weights and --base diffs (scales sample shares
    /// against recorded PMU hardware counters when the recording used cpu-clock).
    #[arg(
        long,
        value_enum,
        conflicts_with_all = ["syscalls", "syscall_filter"],
        help_heading = "Filter"
    )]
    metric: Option<MetricArg>,

    #[command(flatten)]
    look: LookArgs,

    /// Tell frames apart by their lines, not only their functions.
    #[arg(long, help_heading = "Stack shaping")]
    lines: bool,

    /// Count each inlined function as part of the function it was inlined into.
    #[arg(long, conflicts_with = "lines", help_heading = "Stack shaping")]
    fold_inlines: bool,

    /// With --tree, nest each function's callers under it, out to the
    /// outermost frame: with --focus, the callers of that function only.
    #[arg(
        long,
        requires = "tree",
        conflicts_with = "base",
        help_heading = "Stack shaping"
    )]
    invert: bool,

    /// Rewrite symbol names with FROM=TO regex substitution before aggregating,
    /// focusing, disassembling, or diffing (repeatable; escape `=` in FROM as
    /// `\=`; `$1`/`${name}` expand captures, `$$` is a literal `$`), e.g.
    /// `--rewrite-symbol 'N_AVX2::=N_AVX3_DL::'`.
    #[arg(
        long = "rewrite-symbol",
        value_name = "FROM=TO",
        help_heading = "Stack shaping"
    )]
    rewrite_symbol: Vec<String>,

    /// Disable automatic pairing of compiler-generated anonymous symbol
    /// suffixes (Zig `__anon_*`/`__struct_*`, Rust `::h*`, LLVM `.llvm.*`)
    /// in `--base` diffs.
    #[arg(
        long = "exact-symbols",
        alias = "no-normalize-symbols",
        help_heading = "Stack shaping"
    )]
    exact_symbols: bool,

    #[command(flatten)]
    reshapes: Reshapes,

    /// Show this many functions, call sites of system calls, messages, and
    /// threads that ran zones.
    #[arg(long, value_name = "N", default_value_t = 20, help_heading = "Output")]
    limit: usize,

    /// Hide call-tree nodes (or --disassemble blocks) below this percentage of
    /// the total (or of the focused/disassembled symbol's total). Pass `0` with
    /// `--disassemble` to show every block and disable collapsing cold stretches.
    #[arg(
        long,
        value_name = "PERCENT",
        default_value_t = 1.0,
        help_heading = "Output"
    )]
    min_percent: f64,

    /// Limit call-tree output to at most N levels below each root (`0` shows only roots).
    #[arg(long, value_name = "N", requires = "tree", help_heading = "Output")]
    max_depth: Option<usize>,

    /// Print the report as JSON.
    #[arg(
        long,
        conflicts_with_all = ["syscalls", "syscall_filter", "disassemble", "tree", "focus", "pprof"],
        help_heading = "Output"
    )]
    json: bool,

    /// Export the profile as a gzipped pprof protobuf (use `-` for stdout).
    #[arg(
        long,
        value_name = "FILE",
        conflicts_with_all = ["syscalls", "syscall_filter", "disassemble", "tree", "focus", "base", "json"],
        help_heading = "Output"
    )]
    pprof: Option<PathBuf>,

    #[command(flatten)]
    pub settings: crate::args::SettingsArgs,

    #[command(flatten)]
    pub cache: crate::args::CacheArgs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum MetricArg {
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
pub struct Reshapes(Vec<report::Reshape>);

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
  microscope symbolize out.usprof
  microscope symbolize out.usprof -o symbolized.usprof --debuginfod";

#[derive(Debug, clap::Args)]
#[command(after_help = SYMBOLIZE_EXAMPLES)]
pub struct SymbolizeArgs {
    /// The profile to give source lines.
    file: PathBuf,

    /// Write the profile to FILE rather than over the one read.
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,

    #[command(flatten)]
    debug_files: crate::args::DebugFileArgs,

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
    stacks: StacksArg,
}

impl ReportArgs {
    fn default_for(file: PathBuf) -> Self {
        Self {
            file,
            base: None,
            tree: false,
            focus: None,
            disassemble: None,
            base_symbol: None,
            waits: false,
            syscalls: false,
            syscall_filter: None,
            summary: false,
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
            settings: crate::args::SettingsArgs::default(),
            cache: crate::args::CacheArgs::default(),
        }
    }

    /// The filter of the system calls to print: empty for every call, and
    /// none when the report is not of system calls.
    fn syscall_log(&self) -> Option<&str> {
        self.syscall_filter
            .as_deref()
            .or_else(|| self.syscalls.then_some(""))
    }

    const fn granularity(&self) -> Granularity {
        if self.lines {
            Granularity::Line
        } else if self.fold_inlines {
            Granularity::PhysicalFunction
        } else {
            Granularity::Function
        }
    }
}

impl LookArgs {
    const fn view(&self) -> StackView {
        match self.stacks {
            StacksArg::Code => StackView::Code,
            StacksArg::Tasks => StackView::Tasks,
            StacksArg::Native => StackView::Native,
        }
    }
}

pub fn run_symbolize(args: &SymbolizeArgs) -> std::process::ExitCode {
    match symbolize(args) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn symbolize(args: &SymbolizeArgs) -> Result<()> {
    let output = args.output.as_ref().unwrap_or(&args.file);
    let read =
        Profile::read(&args.file).with_context(|| format!("reading {}", args.file.display()))?;
    anyhow::ensure!(
        !read.truncated,
        "{} was cut short; symbolizing would keep only its complete part",
        args.file.display()
    );
    let mut profile = read.profile;
    let found = profile.symbolize(&microscope_engine::DebugFileOptions {
        directories: args.debug_files.debug_directories.clone(),
        debuginfod: args.debug_files.debuginfod,
        ..microscope_engine::DebugFileOptions::default()
    });
    if found.is_empty() {
        eprintln!("note: every frame of {} has its lines", args.file.display());
    }

    for module in &found {
        match &module.source {
            Ok(source) => eprintln!(
                "{}: {} from {}",
                module.module,
                plural(module.frames, "frame"),
                source.display()
            ),
            Err(why) => eprintln!(
                "{}: could not be symbolized, so its addresses stay: {why}",
                module.module
            ),
        }
    }

    profile
        .write(output)
        .with_context(|| format!("writing {}", output.display()))
}

pub fn symbolize_here(profile: &mut Profile, out: &mut impl std::io::Write) -> Result<()> {
    let _span = microscope_engine::span!("report symbolize");
    for module in profile.symbolize(&microscope_engine::DebugFileOptions::default()) {
        if let Err(why) = &module.source {
            writeln!(
                out,
                "note: {} could not be symbolized, so its addresses stay: {why}",
                module.module
            )?;
        }
    }

    Ok(())
}

pub fn run_record(args: &RecordArgs, color: Option<ColorChoice>) -> std::process::ExitCode {
    match record(args, color.unwrap_or_default()) {
        Ok(code) => std::process::ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => super::failed(&error),
    }
}

pub fn run_report(args: &ReportArgs, color: Option<ColorChoice>) -> std::process::ExitCode {
    match report(
        args,
        color.unwrap_or_default(),
        &mut std::io::stdout().lock(),
    ) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => super::failed(&error),
    }
}

/// The user's [record] settings, with what `--set` sets over them.
fn record_config(args: &RecordArgs) -> Result<RecordConfig> {
    let config =
        super::config::Files::read_user_config(&args.settings.user_file(), &args.settings.set)
            .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(config.record)
}

#[expect(
    clippy::too_many_lines,
    reason = "maps all RecordArgs CLI flags into RecordOptions"
)]
fn options(args: &RecordArgs, config: &RecordConfig, color: ColorChoice) -> Result<RecordOptions> {
    let mut options = RecordOptions::preset(match args.preset {
        PresetArg::Prod => Preset::Production,
        PresetArg::Dev => Preset::Development,
        PresetArg::Max => Preset::Maximum,
    });
    options.kernel_stacks = args.kernel_stacks;
    options.topdown = args.event.contains(&EventArg::Topdown);

    let sampled = args.sampled_events();
    let explicit_sampled = args.has_explicit_sampled_event();
    anyhow::ensure!(
        args.period.is_none() || args.function.is_some() || !sampled.is_empty(),
        "--period counts occurrences of an --event or calls of a --function: give one"
    );

    if let Some(percent) = config.budget.map(super::config::Percent::get) {
        options.budget = (percent > 0.0).then_some(Budget {
            cpu: percent / 100.0,
            ..Budget::PRODUCTION
        });
    }

    let rate = args.rate.unwrap_or_else(|| match args.preset {
        PresetArg::Prod => Preset::Production.rate(),
        PresetArg::Dev => Preset::Development.rate(),
        PresetArg::Max => Preset::Maximum.rate(),
    });

    if let Some(symbol) = &args.function {
        options.source = SampleSource::Function {
            symbol: symbol.clone(),
        };
    } else if let Some((&primary, rest)) = sampled.split_first() {
        options.source = if primary == microscope_engine::profiler::ProfileEvent::CpuClock
            && args.period.is_none()
        {
            SampleSource::Clock { rate }
        } else {
            SampleSource::Event {
                event: primary,
                period: args.period,
                rate,
            }
        };
        options.extra_events = rest.to_vec();
        options.fallback_to_clock =
            !explicit_sampled && primary == microscope_engine::profiler::ProfileEvent::Cycles;
    } else if options.budget.is_none() && !options.kernel_stacks {
        // Default CPU profiling opportunistically uses hardware `cycles`
        // (enabling AMD IBS / Intel PEBS) and falls back cleanly to
        // `cpu-clock` when hardware PMU access is unavailable.
        options.source = SampleSource::Event {
            event: microscope_engine::profiler::ProfileEvent::Cycles,
            period: None,
            rate,
        };
        options.fallback_to_clock = true;
    } else {
        options.source = SampleSource::Clock { rate };
    }

    if let (Some(period), Some(_)) = (args.period, &args.function) {
        options.function_period = period;
    }

    if let Some(bytes) = config.stack_bytes {
        options.stack = StackCopy::Bytes(bytes.get());
    }

    if let Some(off_cpu) = args.off_cpu {
        options.off_cpu = matches!(off_cpu, OnOff::On);
    }

    // Dynamic CPU budgeting (`Pacer`) starts at the preset's nominal rate and
    // adapts to observed recorder CPU, so we do not statically clamp the rate
    // down by total host CPU count upfront.

    options.snapshots = args.snapshots;
    if args.allow_stopping {
        anyhow::ensure!(
            !matches!(args.preset, PresetArg::Prod),
            "--allow-stopping lets microscope stop the program, which --preset prod never does"
        );
        options.stopping = Stopping::Allowed;
    }

    if let Some(window) = args.window {
        options.cuts = Cuts::Window(window);
    }

    options.cpus.clone_from(&args.cpu);
    syscall_options(args, config, color, &mut options.syscalls)?;
    let notes = options.resolve()?;
    let hide_unprivileged_syscalls = !std::io::stderr().is_terminal();
    for note in notes {
        if hide_unprivileged_syscalls && note.is_unprivileged_default_fallback() {
            continue;
        }
        eprintln!("microscope: {note}");
    }

    if args.continuous.is_some() {
        anyhow::ensure!(
            !config.segment.0.is_zero(),
            "[record] segment is no time: give a duration longer than 0"
        );
        options.cuts = Cuts::Segments(config.segment.0);
    }

    if options.syscalls.save_on.any() {
        anyhow::ensure!(
            options.cuts != Cuts::Whole,
            "--save-on-slow and --save-on-errno save a window or end a segment: give --window or --continuous"
        );
        anyhow::ensure!(
            options.syscalls.level != SyscallLevel::Off,
            "--save-on-slow and --save-on-errno need system calls, which this recording does not keep"
        );
    }

    options.probes = match args.probes.as_str() {
        "all" => ProbeSelection::All,
        "off" => ProbeSelection::Off,
        names => ProbeSelection::Named(names.split(',').map(str::to_owned).collect()),
    };

    options.probe_timeout = config.probe_timeout.0;
    options.symbols_later = matches!(args.symbolize, SymbolsArg::Later);
    Ok(options)
}

fn syscall_options(
    args: &RecordArgs,
    config: &RecordConfig,
    color: ColorChoice,
    syscalls: &mut SyscallOptions,
) -> Result<()> {
    let explicit_syscall_flag = args.syscalls.is_some()
        || args.syscall_filter.is_some()
        || args.save_on_slow.is_some()
        || args.save_on_errno.is_some()
        || args.print_syscalls;

    if let Some(level) = args.syscalls {
        syscalls.level = level;
        syscalls.asked = true;
    } else if !args.event.is_empty() && !explicit_syscall_flag {
        // Explicit `--event` recordings focus on hardware/fault counters rather
        // than syscall tracing; keep syscalls off unless explicitly requested.
        syscalls.level = SyscallLevel::Off;
    } else if let Some(level) = config.syscalls.level() {
        syscalls.level = if matches!(args.preset, PresetArg::Prod) && level > SyscallLevel::Counts {
            SyscallLevel::Counts
        } else {
            level
        };
    }

    if let Some(text) = &args.syscall_filter {
        let expressions: Vec<String> = text.split_whitespace().map(str::to_owned).collect();
        let filter = microscope_engine::syscalls::Filter::parse(
            &expressions,
            &crate::present::syscalls::signal_named,
        )
        .map_err(|error| anyhow::anyhow!("--syscall-filter: {error}"))?;
        syscalls.filter = Some((text.clone(), filter));
        if args.syscalls.is_none()
            && !matches!(args.preset, PresetArg::Prod)
            && syscalls.level == SyscallLevel::Counts
        {
            syscalls.level = SyscallLevel::Calls;
        }
    }

    syscalls.kept_per_second = config.syscall_cap.map(std::num::NonZeroU32::get);
    syscalls.save_on.slow = args.save_on_slow;
    if let Some(names) = &args.save_on_errno {
        for name in names.split(',') {
            let errno = crate::present::syscalls::errno_named(name)
                .ok_or_else(|| anyhow::anyhow!("--save-on-errno: {name} is not an errno"))?;
            syscalls.save_on.errnos.push(errno);
        }
    }

    if args.print_syscalls {
        anyhow::ensure!(
            syscalls.level >= SyscallLevel::Calls,
            "--print-syscalls shows each call, which --syscalls {} does not keep: give --syscalls calls",
            syscalls.level
        );
        let renderer = super::terminal::Renderer::new(
            super::Renderers::detect(color, false).stderr().is_colored(),
        );
        let lines = std::sync::Mutex::new(calls::Lines::new(None, None, renderer));
        syscalls.print = Some(microscope_engine::profiler::Printer(Arc::new(
            move |event| {
                let mut lines = lines
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(line) = lines.line(event, true) {
                    eprintln!("{line}");
                }
            },
        )));
    }

    syscalls
        .check()
        .map_err(|error| anyhow::anyhow!("--syscalls: {error}"))
}

fn record(args: &RecordArgs, color: ColorChoice) -> Result<i32> {
    let config = record_config(args)?;
    let options = options(args, &config, color)?;
    let attached = args
        .attach
        .as_deref()
        .map(|target| {
            let process = super::session::attached(target)?;
            u32::try_from(process.get())
                .map_err(|_| anyhow::anyhow!("process {process} is not a Linux process id"))
        })
        .transpose()?;
    let stop = Arc::new(AtomicBool::new(false));
    let trigger = Arc::new(AtomicBool::new(false));
    let repeated = args.repeat.is_some_and(|repeat| repeat != Repeat::Times(1));

    handle_signals(
        (attached.is_some() || repeated).then(|| Arc::clone(&stop)),
        Arc::clone(&trigger),
    )?;

    let continuous = match &args.continuous {
        Some(directory) => {
            std::fs::create_dir_all(directory)
                .with_context(|| format!("creating {}", directory.display()))?;
            eprintln!(
                "microscope: writing a segment every {} s to {}, keeping {} s",
                config.segment.0.as_secs_f64(),
                directory.display(),
                config.keep.0.as_secs_f64()
            );
            Some((directory.as_path(), config.keep.0))
        }
        None => None,
    };

    let mut saves = 0;

    let mut save = |profile: Profile| save_cut(&profile, continuous, &args.output, &mut saves);

    if let Cuts::Window(window) = options.cuts {
        status_line(format_args!(
            "microscope: keeping the last {:.3} s; `kill -USR2 {}` saves it",
            window.as_secs_f64(),
            std::process::id()
        ));
    }

    let mut announce = attached;
    let mut duration = args.duration;
    let mut watch = Watch {
        every: Duration::MAX,
        publish: &mut |_| {
            if let Some(pid) = announce.take() {
                status_line(format_args!(
                    "microscope: recording process {pid}; Ctrl-C ends the recording and leaves it running"
                ));
            }
            if let Some(duration) = duration.take() {
                let stop = Arc::clone(&stop);
                std::thread::spawn(move || {
                    std::thread::sleep(duration);
                    stop.store(true, Ordering::Relaxed);
                });
            }
        },
        stop: &stop,
        save: (options.cuts != Cuts::Whole).then_some(Save {
            trigger: &trigger,
            to: &mut save,
        }),
    };

    let (profile, code, run_count) = if let Some(pid) = attached {
        let attachment = microscope_engine::profiler::record_attached(pid, &options, &mut watch)?;
        (attachment.profile, 0, 1)
    } else {
        record_launched(args, &options, &mut watch, &stop, repeated)?
    };

    write_record_output(args, &profile, continuous, run_count)?;
    Ok(code)
}

fn write_record_output(
    args: &RecordArgs,
    profile: &Profile,
    continuous: Option<(&std::path::Path, Duration)>,
    run_count: u32,
) -> Result<()> {
    if let Some((directory, keep)) = continuous {
        let path = profile
            .write_segment(directory, keep)
            .with_context(|| format!("writing a segment to {}", directory.display()))?;
        eprintln!(
            "microscope: recorded the last segment to {}",
            path.display()
        );
    } else {
        let _span = microscope_engine::span!("record write");
        profile
            .write(&args.output)
            .with_context(|| format!("writing {}", args.output.display()))?;
        let precision_suffix = profile
            .setting("precision")
            .filter(|&p| p != "exact")
            .map(|p| format!(" ({p})"))
            .unwrap_or_default();
        if run_count > 1 {
            eprintln!(
                "microscope: recorded {} samples{precision_suffix} across {run_count} runs to {}",
                profile.samples(),
                args.output.display()
            );
        } else {
            eprintln!(
                "microscope: recorded {} samples{precision_suffix} to {}",
                profile.samples(),
                args.output.display()
            );
        }
    }

    report_losses(profile);
    calls::brief(profile, &mut std::io::stderr().lock())?;

    if args.report {
        let mut out = std::io::stdout().lock();
        let default_args = ReportArgs::default_for(args.output.clone());
        if profile.symbols_later() {
            let mut view = profile.clone();
            symbolize_here(&mut view, &mut out)?;
            ordinary_report(&view, &default_args, &mut out)?;
        } else {
            ordinary_report(profile, &default_args, &mut out)?;
        }
    }

    Ok(())
}

fn record_launched(
    args: &RecordArgs,
    options: &RecordOptions,
    watch: &mut Watch<'_>,
    stop: &AtomicBool,
    repeated: bool,
) -> Result<(Profile, i32, u32)> {
    let (program, arguments) = (args.command.split_first())
        .ok_or_else(|| anyhow::anyhow!("profile needs a program to record, or --attach"))?;
    let build_command = || {
        let mut command = Command::new(program);
        command.args(arguments);
        for var in &args.env {
            command.env(&var.key, &var.value);
        }
        command
    };

    if !repeated {
        let recording =
            microscope_engine::profiler::record_watched(build_command(), options, watch)?;
        return Ok((recording.profile, recording.status.code().unwrap_or(1), 1));
    }

    // Defer symbolization until after all iterations are merged so DWARF debug
    // information is loaded once instead of N times.
    let mut run_options = options.clone();
    let defer_symbols = !options.symbols_later;
    if defer_symbols {
        run_options.symbols_later = true;
    }

    let started = std::time::Instant::now();
    let mut runs = Vec::new();
    let code = loop {
        let recording =
            microscope_engine::profiler::record_watched(build_command(), &run_options, watch)?;
        let code = recording.status.code().unwrap_or(1);
        runs.push(recording.profile);
        if code != 0 || stop.load(Ordering::Relaxed) {
            break code;
        }
        let enough = match args.repeat {
            Some(Repeat::Times(times)) => runs.len() >= times as usize,
            Some(Repeat::For(duration)) => started.elapsed() >= duration,
            None => true,
        };
        if enough {
            break code;
        }
    };

    let run_count = u32::try_from(runs.len()).unwrap_or(u32::MAX);
    let mut profile = Profile::merge_runs(&runs).context("merging repeated runs")?;
    if defer_symbols {
        profile.symbolize(&microscope_engine::DebugFileOptions::default());
    }
    Ok((profile, code, run_count))
}

fn status_line(args: std::fmt::Arguments<'_>) {
    let line = format!("{args}\n");
    let _ = std::io::Write::write_all(&mut std::io::stderr().lock(), line.as_bytes());
}

fn save_cut(
    profile: &Profile,
    continuous: Option<(&std::path::Path, Duration)>,
    output: &std::path::Path,
    saves: &mut u32,
) {
    let why = profile
        .setting("trigger")
        .map(|reason| format!("{reason}: "))
        .unwrap_or_default();
    if let Some((directory, keep)) = continuous {
        match profile.write_segment(directory, keep) {
            Ok(path) if !why.is_empty() => {
                eprintln!("microscope: {why}ended the segment {}", path.display());
            }
            Ok(_) => {}
            Err(error) => status_line(format_args!(
                "microscope: writing a segment to {} failed: {error}",
                directory.display()
            )),
        }

        return;
    }

    *saves += 1;
    let path = numbered(output, *saves);
    match profile.write(&path) {
        Ok(()) => status_line(format_args!(
            "microscope: {why}saved {} samples of the window to {}",
            profile.samples(),
            path.display()
        )),
        Err(error) => status_line(format_args!(
            "microscope: writing {} failed: {error}",
            path.display()
        )),
    }
}

/// Show ring-shrink warnings only when records were actually lost or when
/// rings shrank below 64 pages (256 KiB/CPU). Standard unprivileged Linux
/// hosts cap rings at 128 pages (512 KiB/CPU) under default
/// `perf_event_mlock_kb`, which is ample when nothing was dropped.
fn should_show_ring_warning(profile: &Profile) -> bool {
    if profile.lost_samples() > 0 || profile.lost_records() > 0 {
        return true;
    }
    profile
        .setting("ring pages")
        .and_then(|pages| pages.parse::<usize>().ok())
        .is_none_or(|pages| pages < 64)
}

fn report_losses(profile: &Profile) {
    if should_show_ring_warning(profile)
        && let Some(warning) = profile.setting("ring warning")
    {
        eprintln!("microscope: {warning}");
    }
    if let Some(dropped) = profile.dropped_samples() {
        eprintln!("microscope: {dropped}");
    }
    let records = profile.lost_records();
    if records > 0 {
        eprintln!("microscope: {}", lost_records_note(profile, records));
    }
    if let Some(behind) = behind(profile) {
        eprintln!("microscope: {behind}");
    }
    for (_, problem) in profile.probe_problems() {
        eprintln!("microscope: {problem}");
    }
    for note in recording_notes(profile) {
        eprintln!("microscope: {note}");
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
)]
fn behind(profile: &Profile) -> Option<String> {
    let shortened = profile.shortened_stacks();
    let short = (shortened > 0).then(|| {
        format!(
            "{} kept only the top of their stack copy while microscope caught up on the \
             samples it had read, so where the program kept no frame pointers they end sooner",
            plural(shortened, "sample")
        )
    });
    let gaps = profile.paused(GapReason::Behind);
    if gaps.is_empty() {
        return short;
    }

    let (start, end) = profile.span();
    let span = u64::try_from(end - start).unwrap_or(0).max(1);
    let off: u64 = gaps
        .iter()
        .map(|(start, end)| u64::try_from(end - start).unwrap_or(0))
        .sum();
    let off = format!(
        "sampling was off for {:.3} s of the {:.3} s recorded ({:.0}%), {}, while microscope \
         caught up on the samples it had read; a lower --rate or [record] stack-bytes keeps more",
        off as f64 / 1e9,
        span as f64 / 1e9,
        off as f64 * 100.0 / span as f64,
        match gaps.len() {
            1 => "once".to_owned(),
            times => format!("{times} times"),
        }
    );
    Some(match short {
        Some(short) => format!("{short}; {off}"),
        None => off,
    })
}

pub(super) fn duration(text: &str) -> Result<Duration, String> {
    let split = text
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let scale = match unit {
        "ns" => 1e-9,
        "us" => 1e-6,
        "ms" => 1e-3,
        "" | "s" => 1.0,
        "m" => 60.0,
        "h" => 3600.0,
        "d" => 86400.0,
        _ => {
            return Err(format!(
                "{text} is not a duration, such as 250ms, 30s, 5m, or 24h"
            ));
        }
    };

    let number: f64 = number
        .parse()
        .map_err(|_| format!("{text} is not a duration, such as 250ms, 30s, 5m, or 24h"))?;
    Duration::try_from_secs_f64(number * scale).map_err(|error| format!("{text}: {error}"))
}

fn positive_duration(text: &str) -> Result<Duration, String> {
    let duration = duration(text)?;
    if duration.is_zero() {
        return Err(format!("{text} is no time: give a duration longer than 0"));
    }

    Ok(duration)
}

fn numbered(path: &std::path::Path, number: u32) -> PathBuf {
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    let name = path.extension().map_or_else(
        || format!("{stem}-{number}"),
        |extension| format!("{stem}-{number}.{}", extension.to_string_lossy()),
    );
    path.with_file_name(name)
}

pub(super) fn handle_signals(
    stop: Option<Arc<AtomicBool>>,
    trigger: Arc<AtomicBool>,
) -> Result<()> {
    use tokio::signal::unix::{SignalKind, signal};
    let (installed, ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let handled = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .and_then(|runtime| {
                let signals = runtime.block_on(async {
                    Ok::<_, std::io::Error>((
                        signal(SignalKind::interrupt())?,
                        signal(SignalKind::user_defined2())?,
                    ))
                })?;
                Ok((runtime, signals))
            });

        let (runtime, (mut interrupts, mut triggers)) = match handled {
            Ok(handled) => handled,
            Err(error) => {
                let _ = installed.send(Err(error));
                return;
            }
        };

        let _ = installed.send(Ok(()));

        runtime.block_on(async {
            loop {
                tokio::select! {
                    Some(()) = interrupts.recv() => {
                        if let Some(stop) = &stop {
                            stop.store(true, Ordering::Relaxed);
                        }
                    }
                    Some(()) = triggers.recv() => trigger.store(true, Ordering::Relaxed),
                    else => break,
                }
            }
        });
    });

    ready
        .recv()
        .context("starting a signal handler")?
        .context("handling signals")
}

fn report(args: &ReportArgs, color: ColorChoice, out: &mut impl std::io::Write) -> Result<()> {
    let is_json = args.json;
    let quiet_stdout = is_json || args.pprof.is_some();
    anyhow::ensure!(
        !args.summary || args.syscall_log().is_some(),
        "--summary is a table of system calls: give --syscalls"
    );

    // A mistyped --set or --config fails here, whatever the report reads.
    if !args.settings.set.is_empty() || args.settings.config.is_some() {
        configured_syntax(args)?;
    }

    let read = {
        let _span = microscope_engine::span!("report read");
        Profile::read(&args.file).with_context(|| format!("reading {}", args.file.display()))?
    };
    let mut profile = read.profile;
    let mut notes = Vec::new();

    if read.truncated {
        let msg = "The file was cut short; this is the part that was complete.";
        if quiet_stdout {
            notes.push(msg.to_owned());
        } else {
            writeln!(out, "{msg}")?;
        }
    }

    let symbolized = if quiet_stdout {
        symbolize_collecting_notes(&mut profile, &mut notes)
    } else {
        symbolize_here(&mut profile, out)?;
        true
    };

    let rewrites: Vec<microscope_engine::profiler::SymbolRewrite> = args
        .rewrite_symbol
        .iter()
        .map(|spec| microscope_engine::profiler::SymbolRewrite::parse(spec))
        .collect::<std::result::Result<_, _>>()
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    if !rewrites.is_empty() {
        profile = profile.with_rewritten_symbols(&rewrites);
    }

    if let Some(dest) = &args.pprof {
        return pprof_report(&profile, args, dest, out);
    }

    if is_json {
        return json_report(
            &profile,
            args,
            &rewrites,
            (read.truncated, symbolized),
            notes,
            out,
        );
    }

    if let Some(text) = args.syscall_log() {
        return calls_report(&profile, args, text, color, out);
    }

    if let Some(symbol) = &args.disassemble {
        return disassemble_report(&profile, args, &rewrites, symbol, out);
    }

    if args.base.is_some() || args.focus.is_some() {
        return selected_report(&profile, args, &rewrites, out);
    }
    let _span = microscope_engine::span!("report tables");
    ordinary_report(&profile, args, out)
}

fn pprof_report(
    profile: &Profile,
    args: &ReportArgs,
    dest: &std::path::Path,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let threads = selected_threads(profile, args, false)?;
    let event = resolve_report_event(profile, args.event.as_deref(), false)?;
    let (value_type, value_unit) = event
        .and_then(|idx| {
            profile
                .recorded_events()
                .into_iter()
                .find(|ev| ev.index == idx)
        })
        .map_or((None, None), |ev| {
            let value_type = if ev.unit == "nanoseconds" {
                "cpu".to_owned()
            } else {
                ev.name
            };
            (Some(value_type), Some(ev.unit))
        });

    let options = microscope_data::capture::pprof::Options {
        threads,
        event,
        value_type,
        value_unit,
    };

    if dest.as_os_str() == "-" {
        microscope_data::capture::pprof::write_gz(profile.capture(), &options, out)
            .context("writing pprof to stdout")?;
        return Ok(());
    }

    let file =
        std::fs::File::create(dest).with_context(|| format!("creating {}", dest.display()))?;
    let writer = std::io::BufWriter::new(file);
    microscope_data::capture::pprof::write_gz(profile.capture(), &options, writer)
        .with_context(|| format!("writing pprof to {}", dest.display()))?;
    eprintln!("microscope: wrote pprof profile to {}", dest.display());
    Ok(())
}

fn symbolize_collecting_notes(profile: &mut Profile, notes: &mut Vec<String>) -> bool {
    let _span = microscope_engine::span!("report symbolize");
    let mut all_ok = true;
    for module in profile.symbolize(&microscope_engine::DebugFileOptions::default()) {
        if let Err(why) = &module.source {
            all_ok = false;
            notes.push(format!(
                "{} could not be symbolized, so its addresses stay: {why}",
                module.module
            ));
        }
    }
    all_ok
}

struct BaseJsonProfile {
    profile: Profile,
    truncated: bool,
    symbolized: bool,
    notes: Vec<String>,
}

fn read_base_for_json(
    profile: &Profile,
    args: &ReportArgs,
    rewrites: &[microscope_engine::profiler::SymbolRewrite],
    notes: &mut Vec<String>,
) -> Result<Option<BaseJsonProfile>> {
    args.base
        .as_ref()
        .map(|file| -> Result<BaseJsonProfile> {
            let read = {
                let _span = microscope_engine::span!("report read base");
                Profile::read(file).with_context(|| format!("reading {}", file.display()))?
            };
            let mut base_notes = Vec::new();
            if read.truncated {
                base_notes.push(
                    "The base file was cut short; this is the part that was complete.".to_owned(),
                );
            }
            let mut base = read.profile;
            let base_symbolized = symbolize_collecting_notes(&mut base, &mut base_notes);
            if !rewrites.is_empty() {
                base = base.with_rewritten_symbols(rewrites);
            }
            if base.setting("recorder") != profile.setting("recorder") {
                notes.push(
                    "The two profiles were not recorded by the same build of microscope."
                        .to_owned(),
                );
            }
            Ok(BaseJsonProfile {
                profile: base,
                truncated: read.truncated,
                symbolized: base_symbolized,
                notes: base_notes,
            })
        })
        .transpose()
}

fn json_report(
    profile: &Profile,
    args: &ReportArgs,
    rewrites: &[microscope_engine::profiler::SymbolRewrite],
    (truncated, symbolized): (bool, bool),
    mut notes: Vec<String>,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let base_loaded = read_base_for_json(profile, args, rewrites, &mut notes)?;
    let base_truncated = base_loaded.as_ref().is_some_and(|b| b.truncated);
    let base_symbolized = base_loaded.as_ref().is_none_or(|b| b.symbolized);
    let base_notes: Vec<String> = base_loaded
        .as_ref()
        .map(|b| b.notes.clone())
        .unwrap_or_default();
    let base = base_loaded.map(|b| b.profile);

    let source = if args.waits {
        Source::Waits
    } else {
        Source::Samples
    };
    let event = resolve_report_event(profile, args.event.as_deref(), false)?;
    let base_event = base
        .as_ref()
        .map(|base| resolve_report_event(base, args.event.as_deref(), true))
        .transpose()?
        .flatten();
    let granularity = args.granularity();
    let view = look(args.look.view());
    let keys = profile.keys(granularity);
    let mut query = microscope_engine::profiler::Query {
        source,
        look: view,
        threads: selected_threads(profile, args, false)?,
        event,
        ..microscope_engine::profiler::Query::default()
    };
    let costs_cell = std::cell::OnceCell::new();
    query.transforms = report::transforms(
        &keys,
        Some(&costs_cell),
        || keys.functions(&query),
        &args.reshapes.0,
        false,
        args.limit,
    )?;

    let base_keys = base.as_ref().map(|base| base.keys(granularity));
    let base_query = match (&base, &base_keys) {
        (Some(base), Some(base_keys)) => {
            let mut bq = microscope_engine::profiler::Query {
                source,
                look: view,
                threads: selected_threads(base, args, true)?,
                event: base_event,
                ..microscope_engine::profiler::Query::default()
            };
            let base_cell = std::cell::OnceCell::new();
            bq.transforms = report::transforms(
                base_keys,
                Some(&base_cell),
                || base_keys.functions(&bq),
                &args.reshapes.0,
                true,
                args.limit,
            )?;
            Some(bq)
        }
        _ => None,
    };
    let base_arg = match (&base, &base_keys, &base_query) {
        (Some(b), Some(bk), Some(bq)) => Some((b, display_program(b), bk, bq)),
        _ => None,
    };

    json::write_report(
        profile,
        display_program(profile),
        &keys,
        &query,
        base_arg,
        json::JsonOptions {
            limit: args.limit,
            metric: args.metric.map(Into::into),
            event,
            base_event,
            exact_symbols: args.exact_symbols,
            current: json::JsonSideMeta {
                truncated,
                symbolized,
                notes: &notes,
            },
            base: json::JsonSideMeta {
                truncated: base_truncated,
                symbolized: base_symbolized,
                notes: &base_notes,
            },
        },
        out,
    )
}

fn calls_report(
    profile: &Profile,
    args: &ReportArgs,
    filter: &str,
    color: ColorChoice,
    out: &mut impl std::io::Write,
) -> Result<()> {
    if args.summary {
        anyhow::ensure!(
            filter.is_empty() && args.focus.is_none(),
            "--summary counts every call: a filter or --focus picks calls for the log"
        );
        return calls::summary(profile, args.limit, out);
    }

    let expressions: Vec<String> = filter.split_whitespace().map(str::to_owned).collect();
    let filter = (!expressions.is_empty())
        .then(|| {
            microscope_engine::syscalls::Filter::parse(
                &expressions,
                &crate::present::syscalls::signal_named,
            )
        })
        .transpose()
        .map_err(|error| anyhow::anyhow!("--syscall-filter: {error}"))?;
    let renderers = super::Renderers::detect(color, false);
    calls::log(
        profile,
        filter,
        args.focus.as_deref(),
        renderers.stdout(),
        out,
    )
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
)]
#[expect(
    clippy::too_many_lines,
    reason = "the tree and the flat report, one after the other"
)]
fn ordinary_report(
    profile: &Profile,
    args: &ReportArgs,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let view = args.look.view();
    let recorded_events = profile.recorded_events();
    let selected_event = resolve_report_event(profile, args.event.as_deref(), false)?;

    summary(profile, selected_event, args.limit, out)?;

    if profile.has_syscalls() {
        writeln!(out)?;
        calls::summary(profile, args.limit, out)?;
    }

    let (source, total) = if args.waits {
        let waited = profile.task_waits().iter().map(|wait| wait.weight).sum();
        (Source::Waits, waited)
    } else if let Some(ev) = selected_event {
        (Source::Samples, profile.event_totals(ev).1)
    } else {
        (Source::Samples, profile.total_weight())
    };
    let scale = report::MetricScale::resolve_for_event(
        profile,
        source,
        args.metric.map(Into::into),
        selected_event,
    )?;

    let visible_events: Vec<&microscope_engine::profiler::RecordedEventInfo> = recorded_events
        .iter()
        .filter(|ev| ev.name != microscope_engine::profiler::IBS_STALLS_EVENT)
        .collect();
    if visible_events.len() > 1 {
        let listed: Vec<String> = visible_events
            .iter()
            .map(|ev| {
                let (count, _) = profile.event_totals(ev.index);
                format!("{} ({count} samples)", ev.name)
            })
            .collect();
        let active_name = selected_event
            .and_then(|idx| recorded_events.iter().find(|e| e.index == idx))
            .map_or("primary", |e| e.name.as_str());
        writeln!(
            out,
            "Recorded events: {} — showing {active_name} (use --event <NAME> to select another).",
            listed.join(", ")
        )?;
    }

    processes(profile, args.limit, out)?;

    let granularity = args.granularity();
    let keys = profile.keys(granularity);
    let threads = selected_threads(profile, args, false)?;
    let base_query = microscope_engine::profiler::Query {
        source,
        look: look(view),
        threads,
        event: selected_event,
        ..microscope_engine::profiler::Query::default()
    };
    let sample_costs = std::cell::OnceCell::new();
    let query = microscope_engine::profiler::Query {
        transforms: report::transforms(
            &keys,
            Some(&sample_costs),
            || keys.functions(&base_query),
            &args.reshapes.0,
            false,
            args.limit,
        )?,
        ..base_query
    };
    let total = selected_total(
        profile,
        &keys,
        &query,
        total,
        selected_event
            .and_then(|idx| recorded_events.iter().find(|e| e.index == idx))
            .map(|e| e.unit.as_str()),
        out,
    )?;
    if args.metric.is_some() {
        let qualifier = if scale.is_identity() {
            ""
        } else {
            ", scaled from time share × PMU total"
        };
        writeln!(
            out,
            "Metric: {} ({}{qualifier})",
            scale.unit,
            report::format_weight(scale.scale(total).into(), &scale.unit, false)
        )?;
    }

    let percent = |value: u64| {
        if total == 0 {
            0.0
        } else {
            value as f64 * 100.0 / total as f64
        }
    };

    writeln!(out)?;
    if args.tree {
        anyhow::ensure!(
            args.min_percent.is_finite() && (0.0..=100.0).contains(&args.min_percent),
            "--min-percent must be between 0 and 100"
        );
        let tree = keys.aggregate(&microscope_engine::profiler::Query {
            invert: args.invert,
            ..query.clone()
        });
        #[expect(
            clippy::indexing_slicing,
            reason = "a tree has one entry per node in each column"
        )]
        let tree: Vec<microscope_engine::profiler::CallNode> = (0..tree.len())
            .map(|node| microscope_engine::profiler::CallNode {
                parent: (tree.parent[node] != microscope_engine::profiler::NO_KEY)
                    .then_some(tree.parent[node] as usize),
                name: keys.exact_name(tree.key[node]),
                own: tree.own[node],
                total: tree.total[node],
            })
            .collect();

        let mut children: Vec<Vec<usize>> = vec![Vec::new(); tree.len()];
        let mut roots = Vec::new();
        for (index, node) in tree.iter().enumerate() {
            match node.parent.and_then(|parent| children.get_mut(parent)) {
                Some(siblings) => siblings.push(index),
                None => roots.push(index),
            }
        }

        let by_total = |nodes: &mut Vec<usize>| {
            nodes.sort_by_key(|&node| {
                (
                    std::cmp::Reverse(tree.get(node).map(|node| node.total)),
                    node,
                )
            });
        };

        for list in &mut children {
            by_total(list);
        }

        by_total(&mut roots);

        let mut pending: Vec<(usize, usize)> =
            roots.into_iter().rev().map(|root| (root, 0)).collect();

        while let Some((index, depth)) = pending.pop() {
            let Some(node) = tree.get(index) else {
                continue;
            };
            if percent(node.total) < args.min_percent {
                continue;
            }

            if args.metric.is_some() {
                if args.invert {
                    write!(
                        out,
                        "{:6.2}% {:>18}",
                        percent(node.total),
                        report::format_weight(scale.scale(node.total).into(), &scale.unit, false)
                    )?;
                } else {
                    write!(
                        out,
                        "{:6.2}% {:6.2}% {:>18} {:>18}",
                        percent(node.total),
                        percent(node.own),
                        report::format_weight(scale.scale(node.total).into(), &scale.unit, false),
                        report::format_weight(scale.scale(node.own).into(), &scale.unit, false),
                    )?;
                }
            } else if args.invert {
                write!(out, "{:6.2}%", percent(node.total))?;
            } else {
                write!(
                    out,
                    "{:6.2}% {:6.2}%",
                    percent(node.total),
                    percent(node.own)
                )?;
            }
            writeln!(out, "  {}{}", "  ".repeat(depth), node.name)?;
            if args.max_depth.is_none_or(|max| depth < max)
                && let Some(children) = children.get(index)
            {
                pending.extend(children.iter().rev().map(|&child| (child, depth + 1)));
            }
        }
    } else if args.metric.is_some() {
        writeln!(
            out,
            "{:>7} {:>7} {:>18} {:>18}  function",
            "own%", "total%", "own", "total"
        )?;

        for cost in keys.functions(&query).rows.iter().take(args.limit) {
            writeln!(
                out,
                "{:6.2}% {:6.2}% {:>18} {:>18}  {}",
                percent(cost.own),
                percent(cost.total),
                report::format_weight(scale.scale(cost.own).into(), &scale.unit, false),
                report::format_weight(scale.scale(cost.total).into(), &scale.unit, false),
                keys.exact_name(cost.key)
            )?;
        }
    } else {
        writeln!(out, "{:>7} {:>7}  function", "own", "total")?;

        for cost in keys.functions(&query).rows.iter().take(args.limit) {
            writeln!(
                out,
                "{:6.2}% {:6.2}%  {}",
                percent(cost.own),
                percent(cost.total),
                keys.exact_name(cost.key)
            )?;
        }
    }

    // When a multi-event recording is viewed without `--event`, also print a
    // compact per-event breakdown for every secondary event so one `report`
    // invocation surfaces all recorded hotspots immediately.
    if args.event.is_none() && !args.waits && visible_events.len() > 1 {
        let sub_limit = args.limit.min(10);
        for ev in visible_events.iter().skip(1) {
            let (ev_samples, ev_weight) = profile.event_totals(ev.index);
            writeln!(out)?;
            writeln!(
                out,
                "Event: {} ({ev_samples} samples, {})",
                ev.name,
                report::format_weight(ev_weight.into(), &ev.unit, false)
            )?;
            if ev_samples == 0 || ev_weight == 0 {
                continue;
            }
            let ev_query = microscope_engine::profiler::Query {
                event: Some(ev.index),
                ..query.clone()
            };
            let ev_costs = keys.functions(&ev_query);
            let ev_total = ev_costs.weight.max(1);
            writeln!(out, "{:>7} {:>7}  function", "own", "total")?;
            for cost in ev_costs.rows.iter().take(sub_limit) {
                writeln!(
                    out,
                    "{:6.2}% {:6.2}%  {}",
                    cost.own as f64 * 100.0 / ev_total as f64,
                    cost.total as f64 * 100.0 / ev_total as f64,
                    keys.exact_name(cost.key)
                )?;
            }
        }
    }

    truncations(profile, out)
}

const fn look(view: StackView) -> microscope_engine::profiler::Look {
    match view {
        StackView::Tasks => microscope_engine::profiler::Look::Tasks,
        StackView::Native => microscope_engine::profiler::Look::Native,
        StackView::Code => microscope_engine::profiler::Look::Code,
    }
}

fn truncations(profile: &Profile, out: &mut impl std::io::Write) -> Result<()> {
    let truncations = profile.truncations();
    let mut limited = 0;
    if !truncations.is_empty() {
        writeln!(out)?;
        writeln!(out, "Stacks that end short of their outermost frame:")?;
        for (reason, count) in truncations {
            writeln!(out, "  {count:>8}  {reason}")?;
            if reason == "kernel call chain limit" {
                limited = count;
            }
        }
    }

    if limited > 0 {
        writeln!(
            out,
            "{} went past the {} addresses the kernel's call chain holds; a larger \
             [record] stack-bytes unwinds them further.",
            plural(limited, "stack"),
            microscope_engine::profiler::CHAIN_LIMIT
        )?;
    }

    let exhausted = profile.stack_copy_exhausted();
    let copied = profile
        .setting("stack bytes")
        .and_then(|bytes| bytes.parse::<u32>().ok());
    if let Some(copied) = copied
        && let Some(hint) = stack_copy_hint(exhausted, copied)
    {
        writeln!(out, "{hint}")?;
    }

    Ok(())
}

/// What to do about stacks the copy cut short: copy more while perf allows it,
/// otherwise only frame pointers reach deeper.
fn stack_copy_hint(exhausted: u64, copied: u32) -> Option<String> {
    if exhausted == 0 {
        return None;
    }
    let ran_out = format!(
        "{} ran out of copied stack ({copied} bytes)",
        plural(exhausted, "stack")
    );
    Some(if copied < MOST_STACK_COPY {
        format!(
            "{ran_out}; record with --set record.stack-bytes={} (or build with frame pointers, e.g. -C force-frame-pointers=yes / -fno-omit-frame-pointer) to see their outermost frames.",
            copied.saturating_mul(2).min(MOST_STACK_COPY)
        )
    } else {
        format!(
            "{ran_out}, the most perf copies; build with frame pointers (e.g. -C force-frame-pointers=yes / -fno-omit-frame-pointer) to unwind deeper stacks."
        )
    })
}

fn selected_threads(profile: &Profile, args: &ReportArgs, base: bool) -> Result<Option<Vec<u32>>> {
    let by_id = !base && (!args.pid.is_empty() || !args.tid.is_empty());
    if !by_id && args.command.is_none() {
        return Ok(None);
    }

    let threads = profile.threads();
    let commanded = |thread: &microscope_engine::profiler::ProfileThread| {
        args.command.as_deref().is_none_or(|text| {
            profile
                .command_identity(thread.process)
                .is_some_and(|command| command.text().contains(text))
        })
    };
    if let Some(text) = &args.command
        && !threads.iter().any(commanded)
    {
        anyhow::bail!(
            "no process's command line or recorded name contains {text:?}{}",
            if base { " in the --base profile" } else { "" }
        );
    }

    let rows: Vec<u32> = threads
        .iter()
        .filter(|thread| base || args.pid.is_empty() || args.pid.contains(&thread.pid))
        .filter(|thread| base || args.tid.is_empty() || args.tid.contains(&thread.tid))
        .filter(|thread| commanded(thread))
        .map(|thread| thread.row)
        .collect();
    anyhow::ensure!(
        !rows.is_empty(),
        "no thread of the profile is of the processes and threads selected"
    );
    Ok(Some(rows))
}

fn selected_total(
    profile: &Profile,
    keys: &microscope_engine::profiler::Keys<'_>,
    query: &microscope_engine::profiler::Query,
    total: u64,
    event_unit: Option<&str>,
    out: &mut impl std::io::Write,
) -> Result<u64> {
    if query.threads.is_none() {
        return Ok(total);
    }

    let selected = keys.functions(query).weight;
    let unit = event_unit.unwrap_or_else(|| profile.setting("weight").unwrap_or("nanoseconds"));
    writeln!(out)?;
    writeln!(
        out,
        "Selected: {} of {}.",
        weight_text(unit, selected),
        weight_text(unit, total)
    )?;
    Ok(selected)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds need no more precision than f64's"
)]
fn weight_text(unit: &str, value: u64) -> String {
    match unit {
        "nanoseconds" => format!("{:.3} s", value as f64 / 1e9),
        unit => {
            let noun = unit.strip_suffix('s').unwrap_or(unit);
            if value == 1 {
                format!("1 {noun}")
            } else {
                format!("{} {noun}s", report::grouped(u128::from(value)))
            }
        }
    }
}

#[expect(
    clippy::cast_precision_loss,
    reason = "percentages need no more precision than f64's"
)]
fn processes(profile: &Profile, limit: usize, out: &mut impl std::io::Write) -> Result<()> {
    const WIDEST_COMMAND: usize = 100;
    let mut processes =
        std::collections::BTreeMap::<u32, (u32, u64, std::collections::BTreeSet<u32>)>::new();
    for thread in profile
        .threads()
        .into_iter()
        .filter(|thread| thread.samples > 0)
    {
        let process = processes
            .entry(thread.process)
            .or_insert_with(|| (thread.pid, 0, std::collections::BTreeSet::new()));
        process.1 += thread.weight;
        process.2.insert(thread.tid);
    }
    if processes.len() < 2 {
        return Ok(());
    }
    if profile
        .setting("runs")
        .and_then(|r| r.parse::<u32>().ok())
        .is_some_and(|r| r > 1)
    {
        let distinct_commands: std::collections::BTreeSet<_> = processes
            .keys()
            .map(|row| profile.command_identity(*row).map(CommandIdentity::text))
            .collect();
        if distinct_commands.len() <= 1 {
            return Ok(());
        }
    }

    let total: u64 = processes.values().map(|process| process.1).sum();
    let mut rows: Vec<_> = processes.into_iter().collect();
    rows.sort_by_key(|(row, (_, weight, _))| (std::cmp::Reverse(*weight), *row));

    writeln!(out)?;
    writeln!(out, "Processes:")?;
    writeln!(out, "{:>8} {:>7} {:>7}  command", "pid", "threads", "share")?;
    for (row, (pid, weight, threads)) in rows.iter().take(limit) {
        let command = match profile.command_identity(*row) {
            Some(CommandIdentity::Argv(command)) => command.to_owned(),
            Some(CommandIdentity::Comm(name)) => format!("[comm: {name}; argv not read]"),
            None => "[command line not read]".to_owned(),
        };
        let command = shortened(command, WIDEST_COMMAND);
        writeln!(
            out,
            "{pid:>8} {:>7} {:>6.2}%  {command}",
            threads.len(),
            *weight as f64 * 100.0 / total.max(1) as f64
        )?;
    }
    if rows.len() > limit {
        writeln!(
            out,
            "  and {} more",
            match rows.len() - limit {
                1 => "1 process".to_owned(),
                more => format!("{more} processes"),
            }
        )?;
    }
    Ok(())
}

fn shortened(command: String, widest: usize) -> String {
    if command.chars().count() <= widest {
        return command;
    }

    let program = command.split(' ').next().unwrap_or_default();
    let command = match program.rfind('/') {
        Some(slash) if slash > 0 => format!("…{}", &command[slash..]),
        _ => command,
    };
    match command.char_indices().nth(widest) {
        Some((end, _)) => format!("{}…", &command[..end]),
        None => command,
    }
}

fn read_base_profile(
    profile: &Profile,
    args: &ReportArgs,
    rewrites: &[microscope_engine::profiler::SymbolRewrite],
    out: &mut impl std::io::Write,
) -> Result<Option<Profile>> {
    args.base
        .as_ref()
        .map(|file| -> Result<Profile> {
            let read = {
                let _span = microscope_engine::span!("report read base");
                Profile::read(file).with_context(|| format!("reading {}", file.display()))?
            };
            if read.truncated {
                writeln!(
                    out,
                    "The base file was cut short; this is the part that was complete."
                )?;
            }
            let mut base = read.profile;
            symbolize_here(&mut base, out)?;
            if !rewrites.is_empty() {
                base = base.with_rewritten_symbols(rewrites);
            }
            if base.setting("recorder") != profile.setting("recorder") {
                writeln!(
                    out,
                    "The two profiles were not recorded by the same build of microscope, which may name some functions differently. Such a function shows as new in one profile and gone in the other."
                )?;
            }
            Ok(base)
        })
        .transpose()
}

fn precision_for_event(
    profile: &Profile,
    source: Source,
    event: Option<u32>,
) -> Option<microscope_engine::profiler::SamplingPrecision> {
    if source == Source::Waits {
        return Some(microscope_engine::profiler::SamplingPrecision::Exact);
    }
    let key = match event {
        Some(index) if index > 0 => format!("precision {index}"),
        _ => "precision".to_owned(),
    };
    profile
        .setting(&key)
        .and_then(microscope_engine::profiler::SamplingPrecision::parse_setting)
}

fn ibs_stall_event_for(
    profile: &Profile,
    args: &ReportArgs,
    source: Source,
    precision: Option<microscope_engine::profiler::SamplingPrecision>,
) -> Option<u32> {
    if args.event.is_some()
        || source != Source::Samples
        || precision != Some(microscope_engine::profiler::SamplingPrecision::AmdIbs)
    {
        return None;
    }
    profile
        .recorded_events()
        .into_iter()
        .find(|ev| ev.name == microscope_engine::profiler::IBS_STALLS_EVENT)
        .map(|ev| ev.index)
        .filter(|&idx| profile.event_totals(idx).1 > 0)
}

/// The syntax [disassembly] syntax names, over the settings files a
/// session here reads.
fn configured_syntax(args: &ReportArgs) -> Result<microscope_engine::AssemblySyntax> {
    let start = std::env::current_dir().context("cannot read the working directory")?;
    let settings = super::config::Files::read(&start, &args.settings.user_file())
        .and_then(|files| files.with_overrides(&args.settings.set).settings(false))
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    Ok(settings.config.disassembly.syntax.into())
}

fn disassemble_report(
    profile: &Profile,
    args: &ReportArgs,
    rewrites: &[microscope_engine::profiler::SymbolRewrite],
    symbol: &str,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let base = read_base_profile(profile, args, rewrites, out)?;
    let source = if args.waits {
        Source::Waits
    } else {
        Source::Samples
    };
    let metric = args.metric.map(Into::into);
    let event = resolve_report_event(profile, args.event.as_deref(), false)?;
    let base_event = base
        .as_ref()
        .map(|base| resolve_report_event(base, args.event.as_deref(), true))
        .transpose()?
        .flatten();
    let scale = report::MetricScale::resolve_for_event(profile, source, metric, event)?;
    let base_scale = base
        .as_ref()
        .map(|base| {
            report::MetricScale::resolve_for_event(base, source, metric, base_event)
                .context("resolving --metric for --base profile")
        })
        .transpose()?;
    if let Some(base_scale) = &base_scale {
        anyhow::ensure!(
            scale.unit == base_scale.unit,
            "cannot compare profiles with different units: after is {}, before is {}",
            scale.unit,
            base_scale.unit
        );
    }
    let precision = precision_for_event(profile, source, event);
    let base_precision = base
        .as_ref()
        .and_then(|b| precision_for_event(b, source, base_event));
    let current_stall_event = ibs_stall_event_for(profile, args, source, precision);
    let base_stall_event = base
        .as_ref()
        .and_then(|b| ibs_stall_event_for(b, args, source, base_precision));
    let syntax = configured_syntax(args)?;
    let query = microscope_engine::profiler::Query {
        source,
        look: look(args.look.view()),
        threads: selected_threads(profile, args, false)?,
        event,
        ..microscope_engine::profiler::Query::default()
    };
    let mut current = profile
        .disassemble_with_stalls(&query, symbol, syntax, current_stall_event)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    scale.scale_disassembly(&mut current);
    let base_sym = args.base_symbol.as_deref().unwrap_or(symbol);
    let mut base_code = base
        .as_ref()
        .map(|base| -> Result<microscope_engine::profiler::Disassembly> {
            let base_query = microscope_engine::profiler::Query {
                threads: selected_threads(base, args, true)?,
                event: base_event,
                ..query.clone()
            };
            base.disassemble_with_stalls(&base_query, base_sym, syntax, base_stall_event)
                .map_err(|error| anyhow::anyhow!("disassembling --base profile: {error}"))
        })
        .transpose()?;
    if let (Some(base_code), Some(base_scale)) = (base_code.as_mut(), base_scale.as_ref()) {
        base_scale.scale_disassembly(base_code);
    }
    if let Some(base) = base.as_ref() {
        pmu_diff_summary(base, profile, args.metric, out)?;
        if !args.waits {
            other_shared_events_hint(profile, base, event, out)?;
        }
    }
    report::write_disassembly(
        symbol,
        &current,
        base_code.as_ref(),
        &scale.unit,
        report::DisassemblyOptions {
            base_symbol: args.base_symbol.as_deref(),
            precision,
            base_precision,
            exact_ip_samples: profile.setting("exact ip samples"),
            stall_weighted: current.stall_weighted
                || scale.unit == microscope_engine::profiler::IBS_STALLS_UNIT,
            base_stall_weighted: base_code.as_ref().is_some_and(|code| {
                code.stall_weighted
                    || base_scale
                        .as_ref()
                        .is_some_and(|s| s.unit == microscope_engine::profiler::IBS_STALLS_UNIT)
            }),
            limit: Some(args.limit),
            min_percent: args.min_percent,
        },
        out,
    )
}

fn selected_report(
    profile: &Profile,
    args: &ReportArgs,
    rewrites: &[microscope_engine::profiler::SymbolRewrite],
    out: &mut impl std::io::Write,
) -> Result<()> {
    let base = read_base_profile(profile, args, rewrites, out)?;
    let event = resolve_report_event(profile, args.event.as_deref(), false)?;
    let base_event = base
        .as_ref()
        .map(|base| resolve_report_event(base, args.event.as_deref(), true))
        .transpose()?
        .flatten();
    if let Some(base) = base.as_ref() {
        pmu_diff_summary(base, profile, args.metric, out)?;
        if !args.waits {
            other_shared_events_hint(profile, base, event, out)?;
        }
    }
    report::write(
        profile,
        base.as_ref(),
        &report::Options {
            tree: args.tree,
            limit: args.limit,
            min_percent: args.min_percent,
            max_depth: args.max_depth,
            granularity: args.granularity(),
            source: if args.waits {
                Source::Waits
            } else {
                Source::Samples
            },
            look: look(args.look.view()),
            focus: args.focus.as_deref(),
            invert: args.invert,
            reshapes: &args.reshapes.0,
            threads: selected_threads(profile, args, false)?.as_deref(),
            base_threads: match &base {
                Some(base) => selected_threads(base, args, true)?,
                None => None,
            }
            .as_deref(),
            metric: args.metric.map(Into::into),
            event,
            base_event,
            normalize_symbols: !args.exact_symbols,
        },
        out,
    )
}

fn other_shared_events_hint(
    profile: &Profile,
    base: &Profile,
    selected_event: Option<u32>,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let current_events = profile.recorded_events();
    let base_events = base.recorded_events();
    let active_name = selected_event
        .and_then(|idx| current_events.iter().find(|e| e.index == idx))
        .map(|e| e.name.as_str());
    let other_shared: Vec<&str> = current_events
        .iter()
        .filter(|ev| ev.name != microscope_engine::profiler::IBS_STALLS_EVENT)
        .filter(|ev| Some(ev.name.as_str()) != active_name)
        .filter(|ev| base_events.iter().any(|b| b.name == ev.name))
        .map(|ev| ev.name.as_str())
        .collect();
    if !other_shared.is_empty() {
        writeln!(
            out,
            "Other recorded events in both profiles: {} (pass --event <NAME> to diff).",
            other_shared.join(", ")
        )?;
    }
    Ok(())
}

const FEWEST_JUDGED_SAMPLES: u64 = 50;
const LEAST_JUDGED_CPU: u64 = 50_000_000;

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
)]
fn coverage(
    profile: &Profile,
    sample_count: u64,
    unit: &str,
    lost: u64,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let paused = !profile.gaps().is_empty();
    let total = profile.sampled_cpu();
    let seconds = |value: u64| format!("{:.3} s", value as f64 / 1e9);
    let counted = profile.counted();
    let is_exact_source = unit == "executions"
        || (matches!(unit, "page faults" | "minor faults" | "major faults")
            && profile
                .setting("source")
                .is_some_and(|src| src.contains("(every fault)")));
    if is_exact_source {
        return Ok(());
    }
    let judged = sample_count >= FEWEST_JUDGED_SAMPLES
        && (unit != "nanoseconds" || counted == 0 || counted >= LEAST_JUDGED_CPU);
    if !judged {
        if unit == "nanoseconds" && counted > 0 && counted < LEAST_JUDGED_CPU {
            writeln!(
                out,
                "The program ran {} of CPU time ({}); function percentages have high variance. \
                 Record with --preset max, --repeat N, or --repeat 1s for tighter estimates.",
                seconds(counted),
                plural(sample_count, "sample")
            )?;
        } else if unit == "nanoseconds" {
            writeln!(
                out,
                "Only {} collected; function percentages have high variance. Record with \
                 --preset max, a higher --rate, --repeat N, or --repeat 1s \
                 (or --function SYMBOL --period 1 for exact calls).",
                plural(sample_count, "sample")
            )?;
        } else {
            writeln!(
                out,
                "Only {} collected; function percentages have high variance. Record with \
                 --preset max, a smaller --period, --repeat N, or --repeat 1s.",
                plural(sample_count, "sample")
            )?;
        }
    } else if unit == "nanoseconds" && counted > total {
        writeln!(
            out,
            "The samples reached {:.0}% of the {} of CPU time the program ran{}; totals are \
             scaled to it, and each function's share comes from the samples.",
            total as f64 * 100.0 / counted as f64,
            seconds(counted),
            if paused { " while sampling was on" } else { "" }
        )?;
        if profile.setting("kernel stacks") != Some("on")
            && total < counted / 2
            && !paused
            && lost == 0
        {
            writeln!(
                out,
                "A thread is sampled each time it runs a full period on one CPU, so threads \
                 that move between CPUs, exit early, or run in the kernel are sampled less; \
                 raise --rate, or record with --kernel-stacks."
            )?;
        }
    }

    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
)]
fn cost(profile: &Profile, out: &mut impl std::io::Write) -> Result<()> {
    let seconds = |nanoseconds: u64| nanoseconds as f64 / 1e9;
    let (used, loading) = profile.recorder_cpu();
    let setup = profile.recorder_setup().min(used);

    if used > 0 && setup > 0 {
        writeln!(
            out,
            "Recording took {:.3} s of microscope's CPU time, {:.3} s of it reading debug \
             information: {:.3} s starting up, and {:.3} s after setup, including processing after exit.",
            seconds(used),
            seconds(loading),
            seconds(setup),
            seconds(used - setup)
        )?;
    } else if used > 0 {
        writeln!(
            out,
            "Recording took {:.3} s of microscope's CPU time including processing after exit, {:.3} s of it reading debug \
             information.",
            seconds(used),
            seconds(loading)
        )?;
    }

    if let Some(enrichment) = profile
        .setting("final debug enrichment cpu ns")
        .and_then(|text| text.parse::<u64>().ok())
    {
        writeln!(
            out,
            "Of that, {:.3} s read full debug metadata after collection ended; \
             that work did not pause sampling.",
            seconds(enrichment)
        )?;
    }

    if let Some((raised, kept)) = profile.kept_share() {
        writeln!(
            out,
            "To stay within a budget of {}, microscope kept {:.1}% of the samples, chosen at \
             random, and weighted each by the ones dropped beside it: totals are exact, and a \
             function's share is within {:.1} points 95% of the time.",
            profile.setting("budget").unwrap_or("its budget"),
            kept as f64 * 100.0 / raised.max(1) as f64,
            profile.share_margin() * 100.0
        )?;
    }
    if let Some(warning) = profile.setting("budget warning") {
        writeln!(out, "{warning}.")?;
    }

    if let Some(mut behind) = behind(profile) {
        behind[..1].make_ascii_uppercase();
        writeln!(out, "{behind}.")?;
    }

    for note in recording_notes(profile) {
        writeln!(out, "{note}")?;
    }

    Ok(())
}

const HEAVY_SYSCALL_TRACE: u64 = 100_000;

fn lost_records_note(profile: &Profile, records: u64) -> String {
    let unsymbolized = profile.unsymbolized_frames();
    let symbols = if unsymbolized == 0 {
        "all frames were symbolized".to_owned()
    } else {
        format!("{} left unsymbolized", plural(unsymbolized, "frame"))
    };
    let detail = if profile.setting("off-CPU") == Some("on") {
        format!("{symbols}; off-CPU totals may be low")
    } else {
        symbols
    };
    format!(
        "the kernel dropped {} of mappings, thread names, and context switches ({detail})",
        plural(records, "record")
    )
}

fn syscall_overhead_note(profile: &Profile, out: &mut impl std::io::Write) -> Result<()> {
    let streamed = matches!(profile.setting("syscalls"), Some("calls" | "full"));
    let lost = profile.syscalls_lost();
    let count = profile.syscall_count();
    let overflowed = lost.overflowed > 0 || lost.dropped > 0;
    if !(overflowed || (streamed && count >= HEAVY_SYSCALL_TRACE)) {
        return Ok(());
    }

    if lost.overflowed > 0 {
        writeln!(
            out,
            "Traced {} system calls ({} arrived while the ring was full); expect lower throughput \
             and higher latency while recording. Use --syscalls counts or --syscalls off when \
             measuring throughput.",
            report::grouped(u128::from(count)),
            report::grouped(u128::from(lost.overflowed)),
        )?;
    } else {
        writeln!(
            out,
            "Traced {} system calls; expect lower throughput and higher latency while recording. \
             Use --syscalls counts or --syscalls off when measuring throughput.",
            report::grouped(u128::from(count)),
        )?;
    }
    Ok(())
}

fn recording_notes(profile: &Profile) -> Vec<String> {
    let settings = profile.settings();
    let unwalked = profile
        .setting("interpreted frames")
        .and_then(|value| value.strip_prefix("not walked: "))
        .map(|why| format!("Python and JavaScript functions are unnamed: {why}."));
    let mut notes = unwalked.into_iter().collect::<Vec<_>>();
    notes.extend(settings.iter().filter_map(|(key, value)| {
        let module = key.strip_prefix("debug information ")?;
        let reason = value.strip_prefix("incomplete: ")?;
        Some(format!(
            "{module}'s debug information is incomplete: {reason}."
        ))
    }));

    let unkept = settings.iter().filter_map(|(key, value)| {
        let module = key.strip_prefix("image cache ")?;
        let (location, error) = value.split_once(": ").unwrap_or((value, "unknown"));
        Some((module, location, error))
    });
    notes.extend(
        crate::present::debug_information::unkept_notes(unkept, "recording")
            .into_iter()
            .map(|note| format!("{note}.")),
    );

    notes
}

#[expect(
    clippy::cast_precision_loss,
    reason = "milliseconds need no more precision than f64's"
)]
fn snapshots(profile: &Profile, out: &mut impl std::io::Write) -> Result<()> {
    let seconds = |nanoseconds: u64| nanoseconds as f64 / 1e9;
    let (snapshots, held, failures) = profile.task_snapshots();
    let (live, read, changed) = profile.live_snapshots();

    let left_out = if read >= changed && read > 0 {
        format!(
            "{changed} of the {read} tasks and threads they read ({:.1}%)",
            changed as f64 * 100.0 / read as f64
        )
    } else {
        format!("{changed} tasks and threads")
    };
    if live > 0 {
        writeln!(
            out,
            "{} read where its tasks wait and its threads are as it ran, leaving out {left_out} \
             because they changed while read.",
            plural(live, "snapshot"),
        )?;
    }

    let stopped = snapshots - live;
    if stopped > 0 {
        writeln!(
            out,
            "{} held the program stopped for {:.3} s, {:.1} ms each, to read where its tasks \
             wait or its threads are.",
            plural(stopped, "snapshot"),
            seconds(held),
            held as f64 / 1e6 / stopped as f64,
        )?;
    }

    let tasks = profile
        .tasks()
        .iter()
        .any(|task| task.noun != microscope_engine::profiler::THREAD);
    if snapshots > 0 && tasks {
        writeln!(
            out,
            "{} of the {} samples ran a task the snapshots either side of them agree on.",
            profile.task_samples(),
            profile.samples()
        )?;
    }

    if failures > 0 {
        writeln!(out, "Task snapshot failures or missed reads: {failures}.")?;
    }
    let problems = profile.task_snapshot_problems();
    if let Some((_, first)) = problems.first() {
        writeln!(
            out,
            "Task snapshot diagnostics: {}; first: {first}.",
            plural(problems.len() as u64, "note"),
        )?;
    }

    Ok(())
}

const EXEC_WRAPPERS: &[&str] = &[
    "taskset", "env", "numactl", "nice", "ionice", "chrt", "setsid", "nohup", "timeout", "stdbuf",
];

#[expect(
    clippy::cast_precision_loss,
    reason = "percentage display needs no more precision than f64's"
)]
fn wrapper_exec_hint(
    profile: &Profile,
    selected_event: Option<u32>,
    total: u64,
    unit: &str,
    out: &mut impl std::io::Write,
) -> Result<()> {
    if total == 0 || profile.setting("runs").is_some() {
        return Ok(());
    }
    let Some(program) = profile.setting("program") else {
        return Ok(());
    };
    let wrapper = std::path::Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(program);
    if !EXEC_WRAPPERS.contains(&wrapper) {
        return Ok(());
    }
    let Some(executed) = profile
        .setting("executed")
        .filter(|name| !name.is_empty() && *name != wrapper)
    else {
        return Ok(());
    };
    let Some(exec_at) = profile
        .setting("executed at")
        .and_then(|value| value.parse::<i64>().ok())
    else {
        return Ok(());
    };
    let pre_exec = profile.weight_before(exec_at, selected_event);
    if pre_exec.saturating_mul(2) <= total {
        return Ok(());
    }
    let pct = pre_exec as f64 * 100.0 / total as f64;
    let advice = match wrapper {
        "env" => "; pass environment variables with --env KEY=VALUE instead",
        "taskset" => "; pin CPUs with --cpu instead",
        _ => "",
    };
    writeln!(
        out,
        "Note: {pct:.0}% of recorded {unit} came from the '{wrapper}' wrapper before executing \
         '{executed}'{advice}."
    )?;
    Ok(())
}

pub(super) fn display_program(profile: &Profile) -> &str {
    let program = profile.setting("program").unwrap_or("the program");
    let base = std::path::Path::new(program)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or(program);
    if EXEC_WRAPPERS.contains(&base)
        && let Some(executed) = profile.setting("executed")
        && !executed.is_empty()
        && executed != base
    {
        return executed;
    }
    base
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
)]
fn write_summary_header(
    profile: &Profile,
    sample_count: u64,
    total: u64,
    selected_event: Option<u32>,
    unit: &str,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let program = display_program(profile);
    let weight = |value: u64| match unit {
        "nanoseconds" => format!("{:.3} s", value as f64 / 1e9),
        unit => format!("{} {unit}", report::grouped(u128::from(value))),
    };
    let runs_suffix = profile
        .setting("runs")
        .and_then(|r| r.parse::<u32>().ok())
        .filter(|&r| r > 1)
        .map(|r| format!(" ({r} runs)"))
        .unwrap_or_default();

    if unit == "executions"
        && (profile.counted() > 0 || profile.setting("function stacks").is_some())
    {
        let calls = profile.counted().saturating_sub(profile.repeats());
        let bound = if profile.setting("function retries").is_some() && profile.lost_samples() > 0 {
            "at most "
        } else {
            ""
        };
        let share = if calls == 0 {
            0.0
        } else {
            sample_count as f64 * 100.0 / calls as f64
        };
        writeln!(
            out,
            "{program}: {bound}{calls} executions, {sample_count} with stacks ({share:.1}%){runs_suffix}"
        )?;
        writeln!(
            out,
            "Stacks are sampled; function costs are estimates, not exact call counts."
        )?;
    } else if selected_event.is_none()
        && let Some((raised, kept)) = profile.kept_share()
    {
        writeln!(
            out,
            "{program}: {kept} of {raised} samples kept, {}{runs_suffix}",
            weight(total)
        )?;
    } else {
        writeln!(
            out,
            "{program}: {sample_count} samples, {}{runs_suffix}",
            weight(total)
        )?;
    }

    Ok(())
}

fn summary(
    profile: &Profile,
    selected_event: Option<u32>,
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let _span = microscope_engine::span!("report summary");
    let (sample_count, total, unit_owned) = selected_event.map_or_else(
        || {
            (
                u64::try_from(profile.samples()).unwrap_or(u64::MAX),
                profile.total_weight(),
                profile
                    .setting("weight")
                    .unwrap_or("nanoseconds")
                    .to_owned(),
            )
        },
        |ev| {
            let (count, weight) = profile.event_totals(ev);
            let unit = profile
                .recorded_events()
                .into_iter()
                .find(|info| info.index == ev)
                .map_or_else(
                    || {
                        profile
                            .setting("weight")
                            .unwrap_or("nanoseconds")
                            .to_owned()
                    },
                    |info| info.unit,
                );
            (count, weight, unit)
        },
    );
    let unit = unit_owned.as_str();
    write_summary_header(profile, sample_count, total, selected_event, unit, out)?;

    let lost = profile.lost_samples();
    if let Some(dropped) = profile.dropped_samples() {
        writeln!(out, "T{}.", &dropped[1..])?;
    }
    let records = profile.lost_records();
    if records > 0 {
        let note = lost_records_note(profile, records);
        writeln!(out, "T{}.", &note[1..])?;
    }
    if should_show_ring_warning(profile)
        && let Some(warning) = profile.setting("ring warning")
    {
        writeln!(out, "{warning}.")?;
    }

    if let Some(window) = profile.setting("window").filter(|window| *window != "all") {
        writeln!(out, "The recording kept {window} it reached.")?;
    }

    wrapper_exec_hint(profile, selected_event, total, unit, out)?;
    coverage(profile, sample_count, unit, lost, out)?;
    if let Some(fallback) = profile.setting(microscope_engine::profiler::pmu_keys::CYCLES_FALLBACK)
    {
        writeln!(out, "Note: {fallback}.")?;
    }
    pmu_summary(profile, unit, out)?;
    cost(profile, out)?;
    syscall_overhead_note(profile, out)?;
    snapshots(profile, out)?;

    off_cpu(profile, out)?;
    instrumentation(profile, limit, out)
}

fn resolve_report_event(
    profile: &Profile,
    requested: Option<&str>,
    base: bool,
) -> Result<Option<u32>> {
    let recorded = profile.recorded_events();
    let side = if base { " in the --base profile" } else { "" };
    if let Some(name) = requested {
        if !recorded.is_empty() {
            if let Some(found) = recorded.iter().find(|ev| ev.name == name) {
                return Ok(Some(found.index));
            }
            let available: Vec<&str> = recorded.iter().map(|ev| ev.name.as_str()).collect();
            anyhow::bail!(
                "no recorded event named {name:?}{side}; available events: {}",
                available.join(", ")
            );
        }
        let native = profile.setting("weight").unwrap_or("nanoseconds");
        let matches_single = microscope_engine::profiler::ProfileEvent::from_name(name)
            .is_some_and(|ev| ev.unit() == native)
            || name == native;
        anyhow::ensure!(
            matches_single,
            "no recorded event named {name:?}{side} (this single-event profile was recorded in {native})"
        );
        return Ok(None);
    }
    Ok((recorded.len() > 1).then_some(0))
}

#[expect(
    clippy::cast_precision_loss,
    reason = "GHz, IPC, miss rates, and TopDown percentages need no more precision than f64's"
)]
fn pmu_summary(profile: &Profile, unit: &str, out: &mut impl std::io::Write) -> Result<()> {
    use microscope_engine::profiler::pmu_keys;

    let count_of = |key: &str| profile.setting(key).and_then(|v| v.parse::<u64>().ok());
    let pct_of = |key: &str| profile.setting(key).and_then(|v| v.parse::<f64>().ok());
    if let Some(cycles) = count_of(pmu_keys::CYCLES).filter(|&c| c > 0) {
        let instructions = count_of(pmu_keys::INSTRUCTIONS);
        let mut parts = Vec::new();
        if unit == "nanoseconds" {
            let cpu_ns = profile.counted().max(profile.sampled_cpu());
            if cpu_ns > 0 {
                let ghz = cycles as f64 / cpu_ns as f64;
                parts.push(format!("Effective clock: {ghz:.2} GHz"));
            }
        }
        if let Some(insns) = instructions {
            let ipc = insns as f64 / cycles as f64;
            parts.push(format!("IPC: {ipc:.2}"));
            writeln!(
                out,
                "{} ({} cycles, {} instructions)",
                parts.join(", "),
                report::grouped(u128::from(cycles)),
                report::grouped(u128::from(insns)),
            )?;
        } else if !parts.is_empty() {
            writeln!(
                out,
                "{} ({} cycles)",
                parts.join(", "),
                report::grouped(u128::from(cycles)),
            )?;
        }
    }

    let mut detail = Vec::new();
    if let Some(bm) = count_of(pmu_keys::BRANCH_MISSES) {
        let bm_s = report::grouped(u128::from(bm));
        if let Some(br) = count_of(pmu_keys::BRANCHES).filter(|&b| b > 0) {
            let rate = bm as f64 * 100.0 / br as f64;
            detail.push(format!(
                "branch-misses: {bm_s} ({rate:.2}% of {} branches)",
                report::grouped(u128::from(br)),
            ));
        } else {
            detail.push(format!("branch-misses: {bm_s}"));
        }
    }
    if let Some(cm) = count_of(pmu_keys::CACHE_MISSES) {
        let cm_s = report::grouped(u128::from(cm));
        if let Some(cr) = count_of(pmu_keys::CACHE_REFERENCES).filter(|&c| c > 0) {
            let rate = cm as f64 * 100.0 / cr as f64;
            detail.push(format!(
                "cache-misses: {cm_s} ({rate:.2}% of {} refs)",
                report::grouped(u128::from(cr)),
            ));
        } else {
            detail.push(format!("cache-misses: {cm_s}"));
        }
    }
    if !detail.is_empty() {
        writeln!(out, "Hardware events: {}", detail.join(", "))?;
    }

    if let (Some(ret), Some(bad), Some(fe), Some(be)) = (
        pct_of(pmu_keys::TOPDOWN_RETIRING),
        pct_of(pmu_keys::TOPDOWN_BAD_SPECULATION),
        pct_of(pmu_keys::TOPDOWN_FRONTEND_BOUND),
        pct_of(pmu_keys::TOPDOWN_BACKEND_BOUND),
    ) {
        let l2 = match (
            pct_of(pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND),
            pct_of(pmu_keys::TOPDOWN_BACKEND_CPU_BOUND),
        ) {
            (Some(mem), Some(core)) => format!(" (Memory {mem:.1}%, Core {core:.1}%)"),
            _ => String::new(),
        };
        if let Some(smt) = pct_of(pmu_keys::TOPDOWN_SMT_CONTENTION).filter(|&s| s >= 0.05) {
            writeln!(
                out,
                "TopDown L1: Retiring {ret:.1}%, Bad Speculation {bad:.1}%, Frontend Bound {fe:.1}%, Backend Bound {be:.1}%{l2}, SMT Contention {smt:.1}%"
            )?;
        } else {
            writeln!(
                out,
                "TopDown L1: Retiring {ret:.1}%, Bad Speculation {bad:.1}%, Frontend Bound {fe:.1}%, Backend Bound {be:.1}%{l2}"
            )?;
        }
    } else if let Some(note) = profile.setting(pmu_keys::TOPDOWN_NOTE) {
        writeln!(out, "Note: {note}.")?;
    }
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "percentage, IPC, miss-rate, and TopDown deltas need no more precision than f64's"
)]
#[expect(
    clippy::too_many_lines,
    reason = "renders cycles/instructions, branch/cache misses, TopDown L1, and clock shift notice together"
)]
fn pmu_diff_summary(
    base: &Profile,
    current: &Profile,
    metric: Option<MetricArg>,
    out: &mut impl std::io::Write,
) -> Result<()> {
    use microscope_engine::profiler::pmu_keys;

    let parse = |p: &Profile, key: &str| p.setting(key).and_then(|v| v.parse::<u64>().ok());
    let parse_f64 = |p: &Profile, key: &str| p.setting(key).and_then(|v| v.parse::<f64>().ok());
    let pct_delta = |before: u64, after: u64| -> String {
        if before > 0 {
            format!(
                "{:+.1}%",
                (after as f64 - before as f64) * 100.0 / before as f64
            )
        } else {
            "n/a".to_owned()
        }
    };

    if let (Some(c0), Some(c1)) = (
        parse(base, pmu_keys::CYCLES),
        parse(current, pmu_keys::CYCLES),
    ) && c0 > 0
        && c1 > 0
    {
        let c_pct = (c1 as f64 - c0 as f64) * 100.0 / c0 as f64;
        let c0_s = report::grouped(u128::from(c0));
        let c1_s = report::grouped(u128::from(c1));
        if let (Some(i0), Some(i1)) = (
            parse(base, pmu_keys::INSTRUCTIONS),
            parse(current, pmu_keys::INSTRUCTIONS),
        ) {
            let i_delta = pct_delta(i0, i1);
            let ipc0 = i0 as f64 / c0 as f64;
            let ipc1 = i1 as f64 / c1 as f64;
            writeln!(
                out,
                "Hardware counters: {c0_s} \u{2192} {c1_s} cycles ({c_pct:+.1}%), {} \u{2192} {} instructions ({i_delta}), IPC {ipc0:.2} \u{2192} {ipc1:.2}",
                report::grouped(u128::from(i0)),
                report::grouped(u128::from(i1)),
            )?;
        } else {
            writeln!(
                out,
                "Hardware counters: {c0_s} \u{2192} {c1_s} cycles ({c_pct:+.1}%)"
            )?;
        }
    }

    let mut detail = Vec::new();
    if let (Some(bm0), Some(bm1)) = (
        parse(base, pmu_keys::BRANCH_MISSES),
        parse(current, pmu_keys::BRANCH_MISSES),
    ) {
        let delta = pct_delta(bm0, bm1);
        let bm0_s = report::grouped(u128::from(bm0));
        let bm1_s = report::grouped(u128::from(bm1));
        if let (Some(br0), Some(br1)) = (
            parse(base, pmu_keys::BRANCHES).filter(|&b| b > 0),
            parse(current, pmu_keys::BRANCHES).filter(|&b| b > 0),
        ) {
            let r0 = bm0 as f64 * 100.0 / br0 as f64;
            let r1 = bm1 as f64 * 100.0 / br1 as f64;
            detail.push(format!(
                "branch-misses: {r0:.2}% \u{2192} {r1:.2}% ({bm0_s} \u{2192} {bm1_s}, {delta})"
            ));
        } else {
            detail.push(format!("branch-misses: {bm0_s} \u{2192} {bm1_s} ({delta})"));
        }
    }
    if let (Some(cm0), Some(cm1)) = (
        parse(base, pmu_keys::CACHE_MISSES),
        parse(current, pmu_keys::CACHE_MISSES),
    ) {
        let delta = pct_delta(cm0, cm1);
        let cm0_s = report::grouped(u128::from(cm0));
        let cm1_s = report::grouped(u128::from(cm1));
        if let (Some(cr0), Some(cr1)) = (
            parse(base, pmu_keys::CACHE_REFERENCES).filter(|&c| c > 0),
            parse(current, pmu_keys::CACHE_REFERENCES).filter(|&c| c > 0),
        ) {
            let r0 = cm0 as f64 * 100.0 / cr0 as f64;
            let r1 = cm1 as f64 * 100.0 / cr1 as f64;
            detail.push(format!(
                "cache-misses: {r0:.2}% \u{2192} {r1:.2}% ({cm0_s} \u{2192} {cm1_s}, {delta})"
            ));
        } else {
            detail.push(format!("cache-misses: {cm0_s} \u{2192} {cm1_s} ({delta})"));
        }
    }
    if !detail.is_empty() {
        writeln!(out, "Hardware events: {}", detail.join(", "))?;
    }

    if let (Some(r0), Some(r1), Some(b0), Some(b1), Some(f0), Some(f1), Some(e0), Some(e1)) = (
        parse_f64(base, pmu_keys::TOPDOWN_RETIRING),
        parse_f64(current, pmu_keys::TOPDOWN_RETIRING),
        parse_f64(base, pmu_keys::TOPDOWN_BAD_SPECULATION),
        parse_f64(current, pmu_keys::TOPDOWN_BAD_SPECULATION),
        parse_f64(base, pmu_keys::TOPDOWN_FRONTEND_BOUND),
        parse_f64(current, pmu_keys::TOPDOWN_FRONTEND_BOUND),
        parse_f64(base, pmu_keys::TOPDOWN_BACKEND_BOUND),
        parse_f64(current, pmu_keys::TOPDOWN_BACKEND_BOUND),
    ) {
        let l2 = match (
            parse_f64(base, pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND),
            parse_f64(current, pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND),
            parse_f64(base, pmu_keys::TOPDOWN_BACKEND_CPU_BOUND),
            parse_f64(current, pmu_keys::TOPDOWN_BACKEND_CPU_BOUND),
        ) {
            (Some(m0), Some(m1), Some(c0), Some(c1)) => {
                format!(" (Memory {m0:.1}% \u{2192} {m1:.1}%, Core {c0:.1}% \u{2192} {c1:.1}%)")
            }
            _ => String::new(),
        };
        writeln!(
            out,
            "TopDown L1: Retiring {r0:.1}% \u{2192} {r1:.1}%, Bad Spec {b0:.1}% \u{2192} {b1:.1}%, Frontend {f0:.1}% \u{2192} {f1:.1}%, Backend {e0:.1}% \u{2192} {e1:.1}%{l2}"
        )?;
    }

    if let (Some(ghz0), Some(ghz1)) = (
        report::effective_clock_ghz(base),
        report::effective_clock_ghz(current),
    ) && ghz0 > 0.0
    {
        let shift_pct = (ghz1 - ghz0) * 100.0 / ghz0;
        if shift_pct.abs() > 3.0 && matches!(metric, None | Some(MetricArg::Time)) {
            writeln!(
                out,
                "Note: effective clock shifted {ghz0:.2} GHz \u{2192} {ghz1:.2} GHz ({shift_pct:+.1}%); use --metric cycles for frequency-independent per-function deltas."
            )?;
        }
    }
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds need no more precision than f64's"
)]
fn off_cpu(profile: &Profile, out: &mut impl std::io::Write) -> Result<()> {
    if profile.setting("off-CPU") != Some("on") {
        return Ok(());
    }

    let (sdk, threads): (Vec<_>, Vec<_>) = profile
        .threads()
        .into_iter()
        .partition(|thread| thread.name.as_deref() == Some(SDK_THREAD));
    let off =
        |thread: &microscope_engine::profiler::ProfileThread| thread.blocked + thread.preempted;
    let blocked = threads.iter().map(|thread| thread.blocked).sum::<u64>();
    let preempted = threads.iter().map(|thread| thread.preempted).sum::<u64>();
    let seconds = |value: u64| format!("{:.3} s", value as f64 / 1e9);
    let counted = threads.iter().filter(|thread| off(thread) > 0).count() as u64;
    let longest = threads
        .iter()
        .max_by_key(|thread| off(thread))
        .filter(|thread| off(thread) > 0)
        .map(|thread| {
            format!(
                "; longest: {} {}, {}",
                thread.name.as_deref().unwrap_or("thread"),
                thread.tid,
                seconds(off(thread))
            )
        })
        .unwrap_or_default();

    writeln!(
        out,
        "{} {} for {}{}: {} blocked, {} preempted{longest}.",
        plural(counted, "thread"),
        if counted == 1 {
            "was off its CPU"
        } else {
            "were off their CPUs"
        },
        seconds(blocked + preempted),
        if counted == 1 { "" } else { " between them" },
        seconds(blocked),
        seconds(preempted)
    )?;
    let lost = profile.off_cpu_lost();
    if lost > 0 {
        writeln!(
            out,
            "{} off a CPU ended in records the kernel dropped, and {} not counted.",
            plural(lost, "interval"),
            if lost == 1 { "is" } else { "are" }
        )?;
    }
    let waited = sdk.iter().map(off).sum::<u64>();
    if waited > 0 {
        writeln!(
            out,
            "microscope's SDK thread was off its CPU for {} more, waiting to restart traced calls.",
            seconds(waited)
        )?;
    }

    Ok(())
}

const SDK_THREAD: &str = "microscope-sdk";

fn instrumentation(profile: &Profile, limit: usize, out: &mut impl std::io::Write) -> Result<()> {
    for (_, problem) in profile.probe_problems() {
        writeln!(out, "{problem}.")?;
    }

    let (labels, zones): (Vec<_>, Vec<_>) =
        profile.zones().into_iter().partition(|zone| zone.runtime);
    let names = ThreadNames::of(profile);

    let counts = profile.probe_counts();
    if counts.events > 0 || counts.lost() {
        program_instrumentation(profile, &names, &zones, counts, limit, out)?;
    }

    runtime_labels(&names, &labels, limit, out)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "times need no more precision than f64's"
)]
fn program_instrumentation(
    profile: &Profile,
    names: &ThreadNames,
    zones: &[microscope_engine::profiler::ProfileZone],
    counts: microscope_engine::profiler::ProbeCounts,
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let mut sites: std::collections::BTreeMap<&str, (u64, u64, u64, u64)> =
        std::collections::BTreeMap::new();

    for zone in zones {
        let site = sites.entry(zone.name.as_str()).or_default();
        let length = u64::try_from(zone.end - zone.start).unwrap_or(0);
        site.0 += 1;
        site.1 += length;
        site.2 = site.2.max(length);
        site.3 += u64::from(zone.flags != 0);
    }

    writeln!(
        out,
        "Instrumentation: {}, in {} from {}.",
        plural(counts.events, "event"),
        plural(zones.len() as u64, "zone"),
        plural(sites.len() as u64, "site")
    )?;

    let lost = [
        (
            counts.overwritten,
            "overwritten before microscope read them",
        ),
        (counts.no_ring, "events had no ring buffer to go to"),
        (
            counts.interrupted,
            "events were dropped by a signal handler that interrupted a write",
        ),
        (counts.malformed, "records broke the probes ABI"),
    ];

    for (count, what) in lost.into_iter().filter(|(count, _)| *count > 0) {
        let what = if what.starts_with("overwritten") {
            format!("{} {what}", plural(count, "record"))
        } else {
            format!("{count} {what}")
        };

        writeln!(out, "  {what}; zones they cut short are flagged.")?;
    }

    let mut by_total: Vec<_> = sites.into_iter().collect();
    by_total.sort_by(|a, b| b.1.1.cmp(&a.1.1).then(a.0.cmp(b.0)));
    writeln!(
        out,
        "  {:>8} {:>12} {:>12} {:>12} {:>7}  zone",
        "count", "total ms", "mean us", "max us", "flagged"
    )?;

    for (name, (count, total, longest, flagged)) in by_total.iter().take(20) {
        writeln!(
            out,
            "  {count:>8} {:>12.3} {:>12.3} {:>12.3} {flagged:>7}  {name}",
            *total as f64 / 1e6,
            *total as f64 / 1e3 / *count as f64,
            *longest as f64 / 1e3,
        )?;
    }

    messages(profile, names, limit, out)?;
    thread_zones(names, zones, limit, out)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "times need no more precision than f64's"
)]
fn runtime_labels(
    names: &ThreadNames,
    labels: &[microscope_engine::profiler::ProfileZone],
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let mut rows: std::collections::BTreeMap<(u32, u32, String), (u64, u64)> =
        std::collections::BTreeMap::new();
    for label in labels {
        let text = format!("{}={}", label.name, label.value.as_deref().unwrap_or(""));
        let row = rows.entry((label.pid, label.tid, text)).or_default();
        row.0 += u64::try_from(label.end - label.start).unwrap_or(0);
        row.1 += 1;
    }
    if rows.is_empty() {
        return Ok(());
    }

    let mut rows: Vec<_> = rows.into_iter().collect();
    rows.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
    let shown = rows.get(..limit).unwrap_or(&rows);
    let width = shown
        .iter()
        .map(|((_, _, text), _)| text.len())
        .max()
        .unwrap_or(0)
        .max("label".len());
    writeln!(out, "\nRuntime labels by thread: {}", rows.len())?;
    writeln!(
        out,
        "  {:>12} {:>8}  {:<width$}  thread",
        "total ms", "spans", "label"
    )?;
    for ((pid, tid, text), (total, spans)) in shown {
        writeln!(
            out,
            "  {:>12.3} {spans:>8}  {text:<width$}  {}",
            *total as f64 / 1e6,
            names.thread(*pid, *tid),
        )?;
    }
    if rows.len() > limit {
        writeln!(out, "  and {} more; --limit shows more", rows.len() - limit)?;
    }

    Ok(())
}

struct ThreadNames {
    names: std::collections::HashMap<(u32, u32), String>,
    start: i64,
}

impl ThreadNames {
    fn of(profile: &Profile) -> Self {
        let names = profile
            .threads()
            .into_iter()
            .map(|thread| {
                let name = thread.name.unwrap_or_default();
                ((thread.pid, thread.tid), format!("{name} {}", thread.tid))
            })
            .collect();
        Self {
            names,
            start: profile.span().0,
        }
    }

    fn thread(&self, pid: u32, tid: u32) -> String {
        self.names
            .get(&(pid, tid))
            .cloned()
            .unwrap_or_else(|| tid.to_string())
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "times need no more precision than f64's"
    )]
    fn seconds(&self, time: i64) -> f64 {
        (time - self.start) as f64 / 1e9
    }
}

fn messages(
    profile: &Profile,
    names: &ThreadNames,
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let mut said = profile.program_markers();
    said.sort_by_key(|marker| marker.time);
    if !said.is_empty() {
        let shown = said.get(..limit).unwrap_or(&said);
        let rows: Vec<(String, &str)> = shown
            .iter()
            .map(|marker| (names.thread(marker.pid, marker.tid), marker.name.as_str()))
            .collect();
        let width = |column: &mut dyn Iterator<Item = usize>, heading: &str| {
            column.max().unwrap_or(0).max(heading.len())
        };
        let threads = width(&mut rows.iter().map(|row| row.0.len()), "thread");
        let sites = width(&mut rows.iter().map(|row| row.1.len()), "site");
        writeln!(out, "\nMessages: {}", said.len())?;
        writeln!(
            out,
            "  {:>10}  {:<threads$}  {:<7}  {:<sites$}  text",
            "time", "thread", "kind", "site"
        )?;
        for (marker, (thread, site)) in shown.iter().zip(&rows) {
            let kind = match marker.kind {
                MarkerKind::Frame => "frame",
                MarkerKind::Trigger => "trigger",
                _ => "message",
            };
            let line = format!(
                "  {:>8.3} s  {thread:<threads$}  {kind:<7}  {site:<sites$}  {}",
                names.seconds(marker.time),
                marker.text.as_deref().unwrap_or(""),
            );
            writeln!(out, "{}", line.trim_end())?;
        }
        if said.len() > limit {
            writeln!(out, "  and {} more; --limit shows more", said.len() - limit)?;
        }
    }

    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "times need no more precision than f64's"
)]
fn thread_zones(
    names: &ThreadNames,
    zones: &[microscope_engine::profiler::ProfileZone],
    limit: usize,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let mut sorted: Vec<_> = zones.iter().collect();
    sorted.sort_by_key(|zone| (zone.pid, zone.tid, zone.start, std::cmp::Reverse(zone.end)));
    let mut reached: Option<((u32, u32), i64)> = None;
    let outermost = sorted.into_iter().filter(|zone| {
        let thread = (zone.pid, zone.tid);
        let outer = !matches!(reached, Some((at, end)) if at == thread && zone.start < end);
        let end = match reached {
            Some((at, end)) if at == thread => end.max(zone.end),
            _ => zone.end,
        };
        reached = Some((thread, end));
        outer
    });

    let mut threads: std::collections::BTreeMap<(u32, u32), (i64, i64, u64, u64)> =
        std::collections::BTreeMap::new();
    for zone in outermost {
        let entry = threads
            .entry((zone.pid, zone.tid))
            .or_insert((i64::MAX, i64::MIN, 0, 0));
        entry.0 = entry.0.min(zone.start);
        entry.1 = entry.1.max(zone.end);
        entry.2 += u64::try_from(zone.end - zone.start).unwrap_or(0);
        entry.3 += 1;
    }
    if !threads.is_empty() {
        let mut threads: Vec<_> = threads.into_iter().collect();
        threads.sort_by_key(|&(at, (first, ..))| (first, at));
        writeln!(out, "\nZones by thread: {}", threads.len())?;
        writeln!(
            out,
            "  {:>10}  {:>10}  {:>10}  {:>6}  thread",
            "first", "last", "in zones", "zones"
        )?;
        for &((pid, tid), (first, last, inside, count)) in threads.iter().take(limit) {
            writeln!(
                out,
                "  {:>8.3} s  {:>8.3} s  {:>8.3} s  {count:>6}  {}",
                names.seconds(first),
                names.seconds(last),
                inside as f64 / 1e9,
                names.thread(pid, tid),
            )?;
        }
        if threads.len() > limit {
            writeln!(
                out,
                "  and {} more; --limit shows more",
                threads.len() - limit
            )?;
        }
    }

    Ok(())
}

#[derive(Default)]
pub struct Profiling {
    recording: Option<SessionRecording>,
    recorded: Option<Profile>,
}

struct SessionRecording {
    stop: Arc<AtomicBool>,
    trigger: Arc<AtomicBool>,
    saved: std::sync::mpsc::Receiver<Profile>,
    thread: std::thread::JoinHandle<Result<Profile, String>>,
}

impl SessionRecording {
    fn so_far(&self) -> Option<Profile> {
        self.trigger.store(true, Ordering::Relaxed);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);

        while std::time::Instant::now() < deadline && !self.thread.is_finished() {
            if let Ok(profile) = self.saved.recv_timeout(Duration::from_millis(10)) {
                return Some(profile);
            }
        }

        None
    }
}

impl Profiling {
    fn settle(&mut self) -> Result<()> {
        if self
            .recording
            .as_ref()
            .is_some_and(|recording| recording.thread.is_finished())
        {
            self.end()?;
        }

        Ok(())
    }

    fn end(&mut self) -> Result<()> {
        if let Some(recording) = self.recording.take() {
            recording.stop.store(true, Ordering::Relaxed);
            let profile = recording
                .thread
                .join()
                .map_err(|_| anyhow::anyhow!("the profiler panicked"))?
                .map_err(|error| anyhow::anyhow!("profiling failed: {error}"))?;
            self.recorded = Some(profile);
        }

        Ok(())
    }
}

impl super::Cli {
    pub(super) async fn profile(&self, arguments: &[&str]) -> Result<String> {
        let live = if arguments.first() == Some(&"start") {
            self.live_process().await
        } else {
            None
        };

        self.profiling
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .command(arguments, live)
    }
}

impl Profiling {
    fn command(
        &mut self,
        arguments: &[&str],
        live: Option<microscope_engine::ProcessId>,
    ) -> Result<String> {
        self.settle()?;

        match arguments {
            ["start", window @ ..] if window.len() <= 1 => {
                anyhow::ensure!(
                    self.recording.is_none(),
                    "already profiling; `profile stop` ends it"
                );

                let Some(pid) = live else {
                    anyhow::bail!("no program is running to profile");
                };

                let pid = u32::try_from(pid.get()).context("the program's process id")?;

                let mut options = RecordOptions::default();
                let note: String = options
                    .resolve()?
                    .into_iter()
                    .flat_map(|note| [note.to_string(), "\n".to_owned()])
                    .collect();
                if let [seconds] = window {
                    let seconds: f64 = seconds.parse().context("a window in seconds")?;
                    options.cuts = Cuts::Window(
                        Duration::try_from_secs_f64(seconds).context("a window in seconds")?,
                    );
                }

                self.recording = Some(start_recording(pid, options)?);
                self.recorded = None;

                Ok(format!(
                    "{note}Profiling process {pid}{}.\n",
                    window
                        .first()
                        .map(|seconds| format!(", keeping the last {seconds} s"))
                        .unwrap_or_default()
                ))
            }
            ["stop"] => {
                anyhow::ensure!(
                    self.recording.is_some() || self.recorded.is_some(),
                    "not profiling; `profile start` begins"
                );

                self.end()?;
                let samples = self.recorded.as_ref().map_or(0, Profile::samples);
                Ok(format!("Profiled {samples} samples.\n"))
            }
            ["save", file] => {
                let profile = self.recording.as_ref().and_then(SessionRecording::so_far);
                self.settle()?;
                let Some(profile) = profile.or_else(|| self.recorded.clone()) else {
                    anyhow::bail!("nothing has been profiled; `profile start` begins");
                };

                profile
                    .write(std::path::Path::new(file))
                    .with_context(|| format!("writing {file}"))?;

                Ok(format!("Saved {} samples to {file}.\n", profile.samples()))
            }
            _ => anyhow::bail!("usage: profile start|stop|save [window-seconds|file]"),
        }
    }
}

fn start_recording(pid: u32, options: RecordOptions) -> Result<SessionRecording> {
    let stop = Arc::new(AtomicBool::new(false));
    let trigger = Arc::new(AtomicBool::new(false));
    let (send, saved) = std::sync::mpsc::channel();
    let (started, begun) = std::sync::mpsc::channel();

    let thread = std::thread::spawn({
        let (stop, trigger) = (Arc::clone(&stop), Arc::clone(&trigger));
        move || {
            let mut save = |profile| {
                let _ = send.send(profile);
            };

            microscope_engine::profiler::record_attached(
                pid,
                &options,
                &mut Watch {
                    every: Duration::MAX,
                    publish: &mut |_| {
                        let _ = started.send(());
                    },
                    stop: &stop,
                    save: Some(Save {
                        trigger: &trigger,
                        to: &mut save,
                    }),
                },
            )
            .map(|attachment| attachment.profile)
            .map_err(|error| error.to_string())
        }
    });

    if begun.recv().is_err() {
        let error = match thread.join() {
            Ok(Err(error)) => error,
            _ => "the profiler ended before it began".to_owned(),
        };
        anyhow::bail!("profiling failed: {error}");
    }

    Ok(SessionRecording {
        stop,
        trigger,
        saved,
        thread,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[test]
    fn durations_read_in_each_unit_and_bare_numbers_are_seconds() {
        for (text, seconds) in [
            ("250ms", 0.25),
            ("1.5", 1.5),
            ("2m", 120.0),
            ("7d", 604_800.0),
            ("10us", 0.000_01),
            ("40ns", 0.000_000_04),
        ] {
            assert_eq!(
                super::duration(text),
                Ok(Duration::from_secs_f64(seconds)),
                "{text}"
            );
        }

        for wrong in ["soon", "5x", "", "ms", "-1s"] {
            assert!(super::duration(wrong).is_err(), "{wrong}");
        }

        assert!(super::positive_duration("0s").is_err());
        assert!(super::positive_duration("1ms").is_ok());
    }

    #[test]
    fn exhausted_stack_copies_suggest_copying_more_until_perf_cannot() {
        use microscope_engine::profiler::MOST_STACK_COPY;
        let frame_pointers = "-C force-frame-pointers=yes / -fno-omit-frame-pointer";

        assert_eq!(super::stack_copy_hint(0, 512), None);

        let small = super::stack_copy_hint(1, 4096).unwrap();
        assert!(
            small.starts_with(
                "1 stack ran out of copied stack (4096 bytes); record with --set record.stack-bytes=8192 "
            ),
            "{small}"
        );
        assert!(small.contains(frame_pointers), "{small}");

        let capped = super::stack_copy_hint(3, MOST_STACK_COPY - 1).unwrap();
        assert!(
            capped.contains(&format!("record.stack-bytes={MOST_STACK_COPY} ")),
            "{capped}"
        );

        let most = super::stack_copy_hint(2, MOST_STACK_COPY).unwrap();
        assert!(
            most.starts_with(&format!(
                "2 stacks ran out of copied stack ({MOST_STACK_COPY} bytes), the most perf copies; "
            )),
            "{most}"
        );
        assert!(
            !most.contains("stack-bytes"),
            "nothing larger to suggest: {most}"
        );
        assert!(most.contains(frame_pointers), "{most}");
    }

    #[test]
    fn env_var_parser_validates_key_value_pairs() {
        let simple: super::EnvVar = "FOO=bar".parse().unwrap();
        assert_eq!(simple.key, "FOO");
        assert_eq!(simple.value, "bar");

        let with_equals: super::EnvVar = "FLAGS=a=1,b=2".parse().unwrap();
        assert_eq!(with_equals.key, "FLAGS");
        assert_eq!(with_equals.value, "a=1,b=2");

        let empty_val: super::EnvVar = "EMPTY=".parse().unwrap();
        assert_eq!(empty_val.key, "EMPTY");
        assert_eq!(empty_val.value, "");

        for bad in ["NOEQUALS", "=missing_key", "", "BAD\0=1", "OK=bad\0"] {
            assert!(bad.parse::<super::EnvVar>().is_err(), "{bad:?}");
        }
    }

    #[test]
    fn display_program_uses_basename_and_unwraps_exec_wrappers() {
        use microscope_engine::profiler::Profile;

        let base = Profile::of_stacks("nanoseconds", &[]);
        assert_eq!(super::display_program(&base), "the program");

        let long_path = base.with_settings(&[(
            "program",
            "target/x86_64-unknown-linux-gnu/profiling/build/rcore-ops/abc/out/ops_bench-123",
        )]);
        assert_eq!(super::display_program(&long_path), "ops_bench-123");

        let wrapped = base.with_settings(&[("program", "/usr/bin/env"), ("executed", "ops_bench")]);
        assert_eq!(super::display_program(&wrapped), "ops_bench");
    }

    #[test]
    fn ring_warning_shown_only_when_dropped_or_below_threshold() {
        use microscope_engine::profiler::Profile;

        let base = Profile::of_stacks("nanoseconds", &[]);
        let ample = base.with_settings(&[("ring pages", "128"), ("ring warning", "shrank")]);
        assert!(!super::should_show_ring_warning(&ample));

        let tight = base.with_settings(&[("ring pages", "32"), ("ring warning", "shrank")]);
        assert!(super::should_show_ring_warning(&tight));
    }

    #[test]
    fn syscall_overhead_note_warns_on_overflow_or_heavy_stream() {
        use microscope_data::capture::CaptureBuilder;
        use microscope_data::capture::records::AccountKind;
        use microscope_engine::profiler::Profile;

        let quiet = Profile::of_stacks("nanoseconds", &[]).with_settings(&[("syscalls", "counts")]);
        let mut out = Vec::new();
        super::syscall_overhead_note(&quiet, &mut out).unwrap();
        assert!(out.is_empty(), "quiet profile should not warn: {out:?}");

        let mut builder = CaptureBuilder::new();
        builder.setting("syscalls", "calls");
        builder.count(AccountKind::SyscallsOverflowed as u32, 13_900_000);
        let mut bytes = Vec::new();
        microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
        let overflowed = Profile::from_bytes(&bytes).unwrap().profile;
        super::syscall_overhead_note(&overflowed, &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(
            text.contains("13,900,000 arrived while the ring was full"),
            "{text}"
        );
        assert!(text.contains("--syscalls counts"), "{text}");
    }

    #[test]
    fn lost_records_note_reports_unsymbolized_frames_and_off_cpu_impact() {
        use microscope_data::capture::CaptureBuilder;
        use microscope_data::capture::builder::LineInput;
        use microscope_data::capture::records::{FrameKind, NONE};
        use microscope_engine::profiler::Profile;

        let build = |unsymbolized: usize, off_cpu: bool| {
            let mut builder = CaptureBuilder::new();
            if off_cpu {
                builder.setting("off-CPU", "on");
            }
            let module = builder.module("/bin/app", None, [0; 16], 0);
            let sym = builder.frame(FrameKind::Native, module, 0x100, 0);
            builder.symbolize(
                sym,
                module,
                &[LineInput {
                    function: "main",
                    file: Some("main.go"),
                    line: 1,
                    column: 0,
                    declared: None,
                    role: 0,
                }],
            );
            let _truncated = builder.frame(FrameKind::Truncated, NONE, 0, 0);
            for index in 0..unsymbolized {
                builder.frame(FrameKind::Native, NONE, 0x2000 + index as u64, 0);
            }
            let mut bytes = Vec::new();
            microscope_data::capture::file::write(&builder.finish(), &mut bytes).unwrap();
            Profile::from_bytes(&bytes).unwrap().profile
        };

        assert_eq!(
            super::lost_records_note(&build(0, false), 42),
            "the kernel dropped 42 records of mappings, thread names, and context switches (all frames were symbolized)"
        );
        assert_eq!(
            super::lost_records_note(&build(0, true), 1),
            "the kernel dropped 1 record of mappings, thread names, and context switches (all frames were symbolized; off-CPU totals may be low)"
        );
        assert_eq!(
            super::lost_records_note(&build(2, false), 100),
            "the kernel dropped 100 records of mappings, thread names, and context switches (2 frames left unsymbolized)"
        );
        assert_eq!(
            super::lost_records_note(&build(1, true), 5),
            "the kernel dropped 5 records of mappings, thread names, and context switches (1 frame left unsymbolized; off-CPU totals may be low)"
        );
    }

    #[test]
    fn report_pprof_writes_decodable_gzip_protobuf() {
        use clap::Parser as _;
        use microscope_data::capture::CaptureBuilder;
        use microscope_data::capture::builder::LineInput;
        use microscope_data::capture::records::{FrameKind, NONE};
        use microscope_data::model::{Pid, Tid};

        let mut builder = CaptureBuilder::new();
        builder.setting("weight", "nanoseconds");
        let module = builder.module("/bin/app", None, [0; 16], 0x1000);
        let pid = Pid::new(42);
        let proc_row = builder.process(pid, 0);
        builder.process_name(proc_row, "app");
        let thread = builder.thread(pid, Tid::new(43), 0);
        builder.thread_name(thread, "main");
        let frame = builder.frame(FrameKind::Native, module, 0x100, 0);
        builder.symbolize(
            frame,
            module,
            &[LineInput {
                function: "work",
                file: Some("app.go"),
                line: 7,
                column: 0,
                declared: None,
                role: 0,
            }],
        );
        let stack = builder.stack(&[frame]);
        builder.sample(thread, 100, 1_000_000, stack, NONE);

        let dir =
            std::env::temp_dir().join(format!("microscope-pprof-cli-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input = dir.join("in.usprof");
        let output = dir.join("out.pb.gz");
        let mut raw = Vec::new();
        microscope_data::capture::file::write(&builder.finish(), &mut raw).unwrap();
        std::fs::write(&input, raw).unwrap();

        let parsed = crate::args::Args::try_parse_from([
            "microscope",
            "report",
            "--pprof",
            output.to_str().unwrap(),
            input.to_str().unwrap(),
        ])
        .expect("parse report --pprof");
        let crate::args::Tool::Report(report_args) = parsed.tool else {
            panic!("expected report subcommand");
        };
        let mut stdout = Vec::new();
        super::report(
            &report_args,
            crate::cli::terminal::ColorChoice::Never,
            &mut stdout,
        )
        .expect("export pprof");
        assert!(stdout.is_empty(), "file export should not write to stdout");

        let gz = std::fs::read(&output).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let pprof = microscope_data::capture::pprof::decode_gz(&gz).unwrap();
        assert_eq!(pprof.sample.len(), 1);
        assert_eq!(pprof.sample[0].value, vec![1, 1_000_000]);
        assert!(pprof.string_table.iter().any(|s| s == "work"));
    }

    #[test]
    fn record_args_sampled_events_selects_cycles_for_topdown_and_preserves_explicit_cpu_clock() {
        use clap::Parser as _;
        use microscope_engine::profiler::ProfileEvent;

        #[derive(clap::Parser)]
        struct Wrapper {
            #[command(flatten)]
            args: super::RecordArgs,
        }

        #[derive(clap::Parser)]
        struct ReportWrapper {
            #[command(flatten)]
            args: super::ReportArgs,
        }

        let parse = |argv: &[&str]| {
            Wrapper::try_parse_from(argv)
                .expect("valid record args")
                .args
        };

        let topdown = parse(&["microscope", "--event", "topdown", "--", "true"]);
        assert_eq!(topdown.sampled_events(), vec![ProfileEvent::Cycles]);
        assert!(!topdown.has_explicit_sampled_event());

        let clock_topdown = parse(&["microscope", "--event", "cpu-clock,topdown", "--", "true"]);
        assert_eq!(clock_topdown.sampled_events(), vec![ProfileEvent::CpuClock]);
        assert!(clock_topdown.has_explicit_sampled_event());

        let cycles_topdown = parse(&["microscope", "--event", "cycles,topdown", "--", "true"]);
        assert_eq!(cycles_topdown.sampled_events(), vec![ProfileEvent::Cycles]);
        assert!(cycles_topdown.has_explicit_sampled_event());

        let plain = parse(&["microscope", "--", "true"]);
        assert!(plain.sampled_events().is_empty());
        assert!(!plain.has_explicit_sampled_event());

        let exact = ReportWrapper::try_parse_from(["microscope", "a.usprof", "--exact-symbols"])
            .expect("parse --exact-symbols");
        assert!(exact.args.exact_symbols);
        let alias =
            ReportWrapper::try_parse_from(["microscope", "a.usprof", "--no-normalize-symbols"])
                .expect("parse --no-normalize-symbols");
        assert!(alias.args.exact_symbols);
    }

    #[test]
    fn pmu_summary_and_diff_render_topdown_l2_and_omit_when_absent() {
        use microscope_engine::profiler::{Profile, pmu_keys};

        let base = Profile::of_stacks("cycles", &[]).with_settings(&[
            (pmu_keys::TOPDOWN_RETIRING, "29.10"),
            (pmu_keys::TOPDOWN_BAD_SPECULATION, "2.50"),
            (pmu_keys::TOPDOWN_FRONTEND_BOUND, "4.60"),
            (pmu_keys::TOPDOWN_BACKEND_BOUND, "63.80"),
            (pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND, "49.20"),
            (pmu_keys::TOPDOWN_BACKEND_CPU_BOUND, "14.60"),
        ]);
        let after = Profile::of_stacks("cycles", &[]).with_settings(&[
            (pmu_keys::TOPDOWN_RETIRING, "40.00"),
            (pmu_keys::TOPDOWN_BAD_SPECULATION, "2.00"),
            (pmu_keys::TOPDOWN_FRONTEND_BOUND, "5.00"),
            (pmu_keys::TOPDOWN_BACKEND_BOUND, "53.00"),
            (pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND, "35.00"),
            (pmu_keys::TOPDOWN_BACKEND_CPU_BOUND, "18.00"),
        ]);

        let mut single = Vec::new();
        super::pmu_summary(&base, "cycles", &mut single).expect("summary");
        let single_text = String::from_utf8(single).expect("utf8");
        assert!(
            single_text.contains(
                "TopDown L1: Retiring 29.1%, Bad Speculation 2.5%, Frontend Bound 4.6%, Backend Bound 63.8% (Memory 49.2%, Core 14.6%)"
            ),
            "{single_text}"
        );

        let mut diff = Vec::new();
        super::pmu_diff_summary(&base, &after, None, &mut diff).expect("diff summary");
        let diff_text = String::from_utf8(diff).expect("utf8");
        assert!(
            diff_text.contains("Backend 63.8% → 53.0% (Memory 49.2% → 35.0%, Core 14.6% → 18.0%)"),
            "{diff_text}"
        );

        // Graceful omission when L2 counters are absent.
        let l1_only = Profile::of_stacks("cycles", &[]).with_settings(&[
            (pmu_keys::TOPDOWN_RETIRING, "40.00"),
            (pmu_keys::TOPDOWN_BAD_SPECULATION, "2.00"),
            (pmu_keys::TOPDOWN_FRONTEND_BOUND, "5.00"),
            (pmu_keys::TOPDOWN_BACKEND_BOUND, "53.00"),
        ]);
        let mut l1_out = Vec::new();
        super::pmu_summary(&l1_only, "cycles", &mut l1_out).expect("l1 summary");
        let l1_text = String::from_utf8(l1_out).expect("utf8");
        assert!(!l1_text.contains("Memory"), "{l1_text}");
    }
}
