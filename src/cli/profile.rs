use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::format::plural;
use anyhow::{Context, Result};
use microscope::profiler::budget::Budget;
use microscope::profiler::{
    CommandIdentity, Cuts, GapReason, Granularity, MOST_STACK_COPY, MarkerKind, Preset,
    ProbeSelection, Profile, RecordOptions, SampleSource, Save, Source, StackCopy, StackView,
    Stopping, SyscallLevel, SyscallOptions, Watch,
};

mod calls;
mod report;

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
pub enum PresetArg {
    /// 49 samples a second, copying as little stack as unwinds the program:
    /// safe in production.
    Prod,

    /// 999 samples a second with a deep stack copy.
    Dev,

    /// 9999 samples a second.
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

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum EventArg {
    CpuClock,
    Cycles,
    Instructions,
    BranchMisses,
    CacheMisses,
    PageFaults,
    MinorFaults,
    MajorFaults,
}

impl From<EventArg> for microscope::profiler::ProfileEvent {
    fn from(arg: EventArg) -> Self {
        match arg {
            EventArg::CpuClock => Self::CpuClock,
            EventArg::Cycles => Self::Cycles,
            EventArg::Instructions => Self::Instructions,
            EventArg::BranchMisses => Self::BranchMisses,
            EventArg::CacheMisses => Self::CacheMisses,
            EventArg::PageFaults => Self::PageFaults,
            EventArg::MinorFaults => Self::MinorFaults,
            EventArg::MajorFaults => Self::MajorFaults,
        }
    }
}

#[derive(Debug, clap::Args)]
pub struct RecordArgs {
    /// Write the profile to FILE.
    #[arg(short, long, value_name = "FILE", default_value = "microscope.usprof")]
    output: PathBuf,

    /// How much to record, and what it may cost the program.
    #[arg(long, value_enum, default_value = "dev")]
    preset: PresetArg,

    /// Samples a second of each thread's CPU time, over the preset's.
    #[arg(long, alias = "freq", value_name = "HZ")]
    rate: Option<u32>,

    /// Event to sample instead of CPU time (e.g. cycles, instructions,
    /// branch-misses, cache-misses, page-faults, minor-faults, major-faults).
    #[arg(long, value_enum, value_name = "EVENT", conflicts_with = "function")]
    event: Option<EventArg>,

    /// Sample every N occurrences of --event (default: 1 for page-faults,
    /// or frequency-based at --rate for hardware counters).
    #[arg(
        long,
        value_name = "N",
        requires = "event",
        conflicts_with = "rate",
        value_parser = clap::value_parser!(u64).range(1..)
    )]
    period: Option<u64>,

    /// Include kernel CPU time in samples, naming the system call on its
    /// calling user stack. Requires `CAP_PERFMON` and `CAP_BPF` (or
    /// `CAP_SYS_ADMIN`).
    #[arg(long, conflicts_with = "function")]
    kernel_stacks: bool,

    /// Bytes of stack each sample copies, over the preset's: 0 to 65528,
    /// rounded up to a multiple of 8.
    #[arg(long, value_name = "BYTES", value_parser = stack_bytes)]
    stack_bytes: Option<u32>,

    /// Record each interval a thread spends off its CPU, blocked or
    /// preempted, over the preset's choice: on except in production.
    #[arg(long, value_enum)]
    off_cpu: Option<OnOff>,

    /// Budget sampling at PERCENT of one CPU, over the preset's: 1 in
    /// production, otherwise none. Setup and processing after exit are
    /// not capped. 0 lifts it.
    #[arg(long, value_name = "PERCENT")]
    budget: Option<f64>,

    /// Count calls of SYMBOL and sample their stacks, instead of CPU time.
    #[arg(long, value_name = "SYMBOL", conflicts_with = "rate")]
    function: Option<String>,

    /// Capture a stack every N calls, still counting every call. Go stack
    /// checks require every hit. Use 1 for a stack at every call.
    #[arg(long, value_name = "N", requires = "function", value_parser = clap::value_parser!(u64).range(1..))]
    function_period: Option<u64>,

    /// Record a running process, by its id or its name, without stopping
    /// it, until it exits or Ctrl-C.
    #[arg(short = 'p', long, value_name = "PID|NAME", conflicts_with = "command")]
    attach: Option<String>,

    /// Stop recording after DURATION, such as 30s or 5m; a started program
    /// is then killed.
    #[arg(long, value_name = "DURATION", value_parser = duration)]
    duration: Option<Duration>,

    /// Read where the program's tasks wait, such as goroutines and tokio
    /// tasks, and where its threads are, Python and JavaScript functions
    /// included, every DURATION, such as 100ms.
    /// Each snapshot reads the program's memory as it runs, leaving out each
    /// task or thread that changes while read, and the report counts those.
    #[arg(long, value_name = "DURATION", value_parser = positive_duration)]
    snapshots: Option<Duration>,

    /// Let microscope stop the program where that records more: each
    /// snapshot stops it to read a complete one, and without the BPF
    /// privileges ptrace traces system calls, stopping it at each call.
    /// Never in production: --preset prod refuses it.
    #[arg(long)]
    allow_stopping: bool,

    /// Keep only the last DURATION of the recording, such as 30s. SIGUSR2
    /// saves the window as it is to FILE-1.usprof, FILE-2.usprof, and so
    /// on, as the recording goes on; FILE gets the last window.
    #[arg(long, value_name = "DURATION", value_parser = positive_duration)]
    window: Option<Duration>,

    /// Record without end into DIR, as a segment file every --segment,
    /// each a complete profile of its span, deleting segments older than
    /// --keep. SIGUSR2 ends a segment early. `microscope report DIR` reads
    /// them as one profile.
    #[arg(long, value_name = "DIR", conflicts_with_all = ["window", "output"])]
    continuous: Option<PathBuf>,

    /// How long each segment of --continuous lasts.
    #[arg(
        long,
        value_name = "DURATION",
        default_value = "1m",
        value_parser = positive_duration,
        requires = "continuous"
    )]
    segment: Duration,

    /// How long --continuous keeps segments, such as 30m, 24h, or 7d.
    #[arg(
        long,
        value_name = "DURATION",
        default_value = "24h",
        value_parser = duration,
        requires = "continuous"
    )]
    keep: Duration,

    /// The instrumentation sites to switch on in a program built with
    /// microscope's probes SDK: all, off, or names separated by commas, where a
    /// name that ends in `*` is a prefix.
    #[arg(long, value_name = "SITES", default_value = "all")]
    probes: String,

    /// How long the program goes on writing its instrumentation once microscope
    /// stops reading it, as when microscope is killed, before it switches it
    /// off.
    #[arg(long, value_name = "DURATION", default_value = "10s", value_parser = duration)]
    probe_timeout: Duration,

    /// When frames get their source lines.
    #[arg(long, value_enum, default_value = "now")]
    symbols: SymbolsArg,

    /// How much of each system call to record, over the preset's: off;
    /// sampled, zero-privilege periodic sampling of blocking syscalls via
    /// /proc without stopping the program; counts, every call counted in the
    /// kernel, with the failed and slow ones kept (prod); calls, every call
    /// with its arguments and stack (dev); or full, also whole strings and the
    /// bytes behind pointers (max). Kernel tracing needs `CAP_BPF` and
    /// `CAP_PERFMON`; without them the preset's level records no calls and
    /// says why, unless --allow-stopping traces them with ptrace or
    /// --syscalls sampled samples them via /proc.
    #[arg(long, value_name = "LEVEL")]
    syscalls: Option<SyscallLevel>,

    /// Keep only the system calls FILTER selects, expressions apart by
    /// spaces: `trace=%net,openat status=failed fd=3 signal=SIGTERM`.
    #[arg(long, value_name = "FILTER")]
    syscall_filter: Option<String>,

    /// Save the window, or end the segment, when a system call takes at
    /// least DURATION, such as 100ms, as SIGUSR2 does.
    #[arg(long, value_name = "DURATION", value_parser = positive_duration)]
    save_on_slow: Option<Duration>,

    /// Save the window, or end the segment, when a system call fails with
    /// one of ERRNOS, such as EIO,ENOSPC, as SIGUSR2 does.
    #[arg(long, value_name = "ERRNOS")]
    save_on_errno: Option<String>,

    /// Also print each system call to standard error as it returns, in
    /// the layout of `report --syscalls`. Needs --syscalls calls or full.
    #[arg(long)]
    print_syscalls: bool,

    /// Keep at most N system calls a second from each recorded process at
    /// --syscalls calls or full, counting the rest. Uncapped if not given.
    #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..))]
    syscall_cap: Option<u32>,

    /// The program to record and its arguments.
    #[arg(
        last = true,
        required_unless_present = "attach",
        value_name = "PROGRAM"
    )]
    command: Vec<OsString>,
}

#[derive(Debug, clap::Args)]
#[expect(clippy::struct_excessive_bools, reason = "one per flag")]
pub struct ReportArgs {
    /// The profile to report, or a directory of --continuous segments.
    file: PathBuf,

    /// Compare absolute costs against this profile.
    #[arg(long, value_name = "FILE")]
    base: Option<PathBuf>,

    /// Show this exact function's callers and callees; --tree shows its
    /// subtree. With --syscalls, only the calls whose stack passes through it.
    #[arg(long, value_name = "SYMBOL")]
    focus: Option<String>,

    /// Show profile-annotated disassembly for SYMBOL.
    #[arg(
        long,
        value_name = "SYMBOL",
        conflicts_with_all = ["syscalls", "focus", "tree"]
    )]
    disassemble: Option<String>,

    /// The assembly syntax `--disassemble` renders (`intel` or `att`).
    #[arg(
        long,
        value_enum,
        default_value_t = super::DisassemblySyntax::Intel,
        requires = "disassemble"
    )]
    disassembly_syntax: super::DisassemblySyntax,

    /// Print the system calls the recording kept, in the order they
    /// returned, or those FILTER keeps: `trace=openat status=failed`, with
    /// expressions apart by spaces.
    #[arg(long, value_name = "FILTER", num_args = 0..=1, default_missing_value = "")]
    syscalls: Option<String>,

    /// With --syscalls, a table of the calls and their sites instead.
    #[arg(long, requires = "syscalls")]
    summary: bool,

    /// Show the call tree instead of the most expensive functions.
    #[arg(long)]
    tree: bool,

    /// Show this many functions, call sites of system calls, messages, and
    /// threads that ran zones.
    #[arg(long, default_value_t = 20)]
    limit: usize,

    #[command(flatten)]
    look: LookArgs,

    /// Show where snapshots found tasks and threads, each weighted by the
    /// time it stands for, rather than the CPU samples.
    #[arg(long)]
    waits: bool,

    /// Tell frames apart by their lines, not only their functions.
    #[arg(long)]
    lines: bool,

    /// Count each inlined function as part of the function it was inlined into.
    #[arg(long, conflicts_with = "lines")]
    fold_inlines: bool,

    /// With --tree, nest each function's callers under it, out to the
    /// outermost frame: with --focus, the callers of that function only.
    #[arg(long, requires = "tree", conflicts_with = "base")]
    invert: bool,

    /// Hide call-tree nodes below this percentage of the total.
    #[arg(long, value_name = "PERCENT", default_value_t = 1.0)]
    min_percent: f64,

    /// Report only the samples of process PID; repeatable.
    #[arg(long, value_name = "PID", conflicts_with = "base")]
    pid: Vec<u32>,

    /// Report only the samples of thread TID; repeatable.
    #[arg(long, value_name = "TID", conflicts_with = "base")]
    tid: Vec<u32>,

    /// Report only processes whose command line or recorded comm holds TEXT,
    /// in the --base profile too, as `--command type=renderer`.
    #[arg(long, value_name = "TEXT")]
    command: Option<String>,

    #[command(flatten)]
    reshapes: Reshapes,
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
            let arg = clap::Arg::new(name).long(name).help(help);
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

#[derive(Debug, clap::Args)]
pub struct SymbolizeArgs {
    /// The profile to give source lines.
    file: PathBuf,

    /// Write the profile to FILE rather than over the one read.
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,

    /// A directory of separate debug files, searched by build id before
    /// the system's.
    #[arg(long = "debug-dir", value_name = "DIR")]
    debug_dirs: Vec<PathBuf>,

    /// Ask the debuginfod servers `DEBUGINFOD_URLS` lists for the debug
    /// files no directory holds, sending them the modules' build ids.
    #[arg(long)]
    debuginfod: bool,
}

/// How a report sees each stack's frames.
#[derive(Debug, clap::Args)]
pub struct LookArgs {
    /// Which frames each stack shows.
    #[arg(long, value_enum, default_value = "code")]
    stacks: StacksArg,
}

impl ReportArgs {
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

fn stack_bytes(text: &str) -> Result<u32, String> {
    let bytes: u64 = text.parse().map_err(|error| format!("{error}"))?;
    u32::try_from(bytes)
        .ok()
        .filter(|&bytes| bytes <= MOST_STACK_COPY)
        .ok_or_else(|| {
            format!(
                "--stack-bytes is at most {MOST_STACK_COPY}, the most stack perf copies per sample"
            )
        })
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
    let found = profile.symbolize(&microscope::DebugFileOptions {
        directories: args.debug_dirs.clone(),
        debuginfod: args.debuginfod,
        ..microscope::DebugFileOptions::default()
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
    let _span = microscope::span!("report symbolize");
    for module in profile.symbolize(&microscope::DebugFileOptions::default()) {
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

pub fn run_record(args: &RecordArgs) -> std::process::ExitCode {
    match record(args) {
        Ok(code) => std::process::ExitCode::from(u8::try_from(code).unwrap_or(1)),
        Err(error) => {
            eprintln!("error: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

pub fn run_report(args: &ReportArgs) -> std::process::ExitCode {
    match report(args, &mut std::io::stdout().lock()) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) if super::is_broken_pipe(&error) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

fn options(args: &RecordArgs) -> Result<RecordOptions> {
    let mut options = RecordOptions::preset(match args.preset {
        PresetArg::Prod => Preset::Production,
        PresetArg::Dev => Preset::Development,
        PresetArg::Max => Preset::Maximum,
    });
    options.kernel_stacks = args.kernel_stacks;

    if let Some(rate) = args.rate {
        options.source = SampleSource::Clock { rate };
    }

    if let Some(event) = args.event {
        let event = microscope::profiler::ProfileEvent::from(event);
        let rate = args.rate.unwrap_or_else(|| match args.preset {
            PresetArg::Prod => Preset::Production.rate(),
            PresetArg::Dev => Preset::Development.rate(),
            PresetArg::Max => Preset::Maximum.rate(),
        });
        options.source =
            if event == microscope::profiler::ProfileEvent::CpuClock && args.period.is_none() {
                SampleSource::Clock { rate }
            } else {
                SampleSource::Event {
                    event,
                    period: args.period,
                    rate,
                }
            };
    }

    if let Some(symbol) = &args.function {
        options.source = SampleSource::Function {
            symbol: symbol.clone(),
        };
    }

    if let Some(period) = args.function_period {
        options.function_period = period;
    }

    if let Some(bytes) = args.stack_bytes {
        options.stack = StackCopy::Bytes(bytes);
    }

    if let Some(off_cpu) = args.off_cpu {
        options.off_cpu = matches!(off_cpu, OnOff::On);
    }

    if let Some(percent) = args.budget {
        anyhow::ensure!(
            percent.is_finite() && percent >= 0.0,
            "--budget is a percentage of one CPU"
        );
        options.budget = (percent > 0.0).then_some(Budget {
            cpu: percent / 100.0,
            ..Budget::PRODUCTION
        });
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

    syscall_options(args, &mut options.syscalls)?;
    for note in options.resolve()? {
        eprintln!("microscope: {note}");
    }

    if args.continuous.is_some() {
        options.cuts = Cuts::Segments(args.segment);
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

    options.probe_timeout = args.probe_timeout;
    options.symbols_later = matches!(args.symbols, SymbolsArg::Later);
    Ok(options)
}

fn syscall_options(args: &RecordArgs, syscalls: &mut SyscallOptions) -> Result<()> {
    if let Some(level) = args.syscalls {
        syscalls.level = level;
        syscalls.asked = true;
    }

    if let Some(text) = &args.syscall_filter {
        let expressions: Vec<String> = text.split_whitespace().map(str::to_owned).collect();
        let filter = microscope::syscalls::Filter::parse(
            &expressions,
            &crate::present::syscalls::signal_named,
        )
        .map_err(|error| anyhow::anyhow!("--syscall-filter: {error}"))?;
        syscalls.filter = Some((text.clone(), filter));
    }

    syscalls.kept_per_second = args.syscall_cap;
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
        let renderer = super::Renderers::detect(super::terminal::ColorChoice::Auto, false).stderr;
        let lines = std::sync::Mutex::new(calls::Lines::new(None, None, renderer));
        syscalls.print = Some(microscope::profiler::Printer(Arc::new(move |event| {
            let mut lines = lines
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(line) = lines.line(event, true) {
                eprintln!("{line}");
            }
        })));
    }

    syscalls
        .check()
        .map_err(|error| anyhow::anyhow!("--syscalls: {error}"))
}

fn record(args: &RecordArgs) -> Result<i32> {
    let options = options(args)?;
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

    handle_signals(
        attached.is_some().then(|| Arc::clone(&stop)),
        Arc::clone(&trigger),
    )?;

    let continuous = match &args.continuous {
        Some(directory) => {
            std::fs::create_dir_all(directory)
                .with_context(|| format!("creating {}", directory.display()))?;
            eprintln!(
                "microscope: writing a segment every {} s to {}, keeping {} s",
                args.segment.as_secs_f64(),
                directory.display(),
                args.keep.as_secs_f64()
            );
            Some((directory.as_path(), args.keep))
        }
        None => None,
    };

    let mut saves = 0;

    let mut save = |profile: Profile| save_cut(&profile, continuous, &args.output, &mut saves);

    if let Cuts::Window(window) = options.cuts {
        eprintln!(
            "microscope: keeping the last {:.3} s; `kill -USR2 {}` saves it",
            window.as_secs_f64(),
            std::process::id()
        );
    }

    let mut announce = attached;
    let mut duration = args.duration;
    let mut watch = Watch {
        every: Duration::MAX,
        publish: &mut |_| {
            if let Some(pid) = announce.take() {
                eprintln!(
                    "microscope: recording process {pid}; Ctrl-C ends the recording and leaves it running"
                );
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

    let (profile, code) = if let Some(pid) = attached {
        let attachment = microscope::profiler::record_attached(pid, &options, &mut watch)?;
        (attachment.profile, 0)
    } else {
        let (program, arguments) = (args.command.split_first())
            .ok_or_else(|| anyhow::anyhow!("profile needs a program to record, or --attach"))?;
        let mut command = Command::new(program);
        command.args(arguments);
        let recording = microscope::profiler::record_watched(command, &options, &mut watch)?;
        (recording.profile, recording.status.code().unwrap_or(1))
    };

    if let Some((directory, keep)) = continuous {
        let path = profile
            .write_segment(directory, keep)
            .with_context(|| format!("writing a segment to {}", directory.display()))?;
        eprintln!(
            "microscope: recorded the last segment to {}",
            path.display()
        );
    } else {
        let _span = microscope::span!("record write");
        profile
            .write(&args.output)
            .with_context(|| format!("writing {}", args.output.display()))?;
        eprintln!(
            "microscope: recorded {} samples to {}",
            profile.samples(),
            args.output.display()
        );
    }

    report_losses(&profile);
    calls::brief(&profile, &mut std::io::stderr().lock())?;

    Ok(code)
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
            Err(error) => eprintln!(
                "microscope: writing a segment to {} failed: {error}",
                directory.display()
            ),
        }

        return;
    }

    *saves += 1;
    let path = numbered(output, *saves);
    match profile.write(&path) {
        Ok(()) => eprintln!(
            "microscope: {why}saved {} samples of the window to {}",
            profile.samples(),
            path.display()
        ),
        Err(error) => eprintln!("microscope: writing {} failed: {error}", path.display()),
    }
}

fn report_losses(profile: &Profile) {
    if let Some(warning) = profile.setting("ring warning") {
        eprintln!("microscope: {warning}");
    }
    if let Some(dropped) = profile.dropped_samples() {
        eprintln!("microscope: {dropped}");
    }
    let records = profile.lost_records();
    if records > 0 {
        eprintln!(
            "microscope: the kernel dropped {} of mappings, thread names, and context switches",
            plural(records, "record")
        );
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
         caught up on the samples it had read; a lower --rate or --stack-bytes keeps more",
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

fn report(args: &ReportArgs, out: &mut impl std::io::Write) -> Result<()> {
    let read = {
        let _span = microscope::span!("report read");
        Profile::read(&args.file).with_context(|| format!("reading {}", args.file.display()))?
    };
    let mut profile = read.profile;

    if read.truncated {
        writeln!(
            out,
            "The file was cut short; this is the part that was complete."
        )?;
    }

    symbolize_here(&mut profile, out)?;

    if let Some(text) = &args.syscalls {
        return calls_report(&profile, args, text, out);
    }

    if let Some(symbol) = &args.disassemble {
        return disassemble_report(&profile, args, symbol, out);
    }

    if args.base.is_some() || args.focus.is_some() {
        return selected_report(&profile, args, out);
    }
    let _span = microscope::span!("report tables");
    ordinary_report(&profile, args, out)
}

fn calls_report(
    profile: &Profile,
    args: &ReportArgs,
    filter: &str,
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
            microscope::syscalls::Filter::parse(
                &expressions,
                &crate::present::syscalls::signal_named,
            )
        })
        .transpose()
        .map_err(|error| anyhow::anyhow!("--syscalls: {error}"))?;
    let renderer = super::Renderers::detect(super::terminal::ColorChoice::Auto, false).stdout;
    calls::log(profile, filter, args.focus.as_deref(), renderer, out)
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

    summary(profile, args.limit, out)?;

    if profile.has_syscalls() {
        writeln!(out)?;
        calls::summary(profile, args.limit, out)?;
    }

    let (source, total) = if args.waits {
        let waited = profile.task_waits().iter().map(|wait| wait.weight).sum();
        (Source::Waits, waited)
    } else {
        (Source::Samples, profile.total_weight())
    };

    processes(profile, args.limit, out)?;

    let granularity = args.granularity();
    let keys = profile.keys(granularity);
    let threads = selected_threads(profile, args, false)?;
    let query = microscope::profiler::Query {
        source,
        look: look(view),
        transforms: report::transforms(&keys, &args.reshapes.0, false)?,
        threads,
        ..microscope::profiler::Query::default()
    };
    let total = selected_total(profile, &keys, &query, total, out)?;

    let percent = |value: u64| {
        if total == 0 {
            0.0
        } else {
            value as f64 * 100.0 / total as f64
        }
    };

    writeln!(out)?;
    if args.tree {
        let tree = keys.aggregate(&microscope::profiler::Query {
            invert: args.invert,
            ..query
        });
        #[expect(
            clippy::indexing_slicing,
            reason = "a tree has one entry per node in each column"
        )]
        let tree: Vec<microscope::profiler::CallNode> = (0..tree.len())
            .map(|node| microscope::profiler::CallNode {
                parent: (tree.parent[node] != microscope::profiler::NO_KEY)
                    .then_some(tree.parent[node] as usize),
                name: keys.name(tree.key[node]),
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

            if args.invert {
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
            if let Some(children) = children.get(index) {
                pending.extend(children.iter().rev().map(|&child| (child, depth + 1)));
            }
        }
    } else {
        writeln!(out, "{:>7} {:>7}  function", "own", "total")?;

        for cost in keys.functions(&query).rows.iter().take(args.limit) {
            writeln!(
                out,
                "{:6.2}% {:6.2}%  {}",
                percent(cost.own),
                percent(cost.total),
                keys.name(cost.key)
            )?;
        }
    }

    truncations(profile, out)
}

const fn look(view: StackView) -> microscope::profiler::Look {
    match view {
        StackView::Tasks => microscope::profiler::Look::Tasks,
        StackView::Native => microscope::profiler::Look::Native,
        StackView::Code => microscope::profiler::Look::Code,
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
             --stack-bytes unwinds them further.",
            plural(limited, "stack"),
            microscope::profiler::CHAIN_LIMIT
        )?;
    }

    let exhausted = profile.stack_copy_exhausted();
    let copied = profile
        .setting("stack bytes")
        .and_then(|bytes| bytes.parse::<u32>().ok());
    if exhausted > 0
        && let Some(copied) = copied
    {
        let ran_out = format!(
            "{} ran out of copied stack ({copied} bytes)",
            plural(exhausted, "stack")
        );
        if copied < MOST_STACK_COPY {
            writeln!(
                out,
                "{ran_out}; record with --stack-bytes {} (or build with frame pointers, e.g. -C force-frame-pointers=yes / -fno-omit-frame-pointer) to see their outermost frames.",
                copied.saturating_mul(2).min(MOST_STACK_COPY)
            )?;
        } else {
            writeln!(
                out,
                "{ran_out}, the most perf copies; build with frame pointers (e.g. -C force-frame-pointers=yes / -fno-omit-frame-pointer) to unwind deeper stacks."
            )?;
        }
    }

    Ok(())
}

fn selected_threads(profile: &Profile, args: &ReportArgs, base: bool) -> Result<Option<Vec<u32>>> {
    let by_id = !base && (!args.pid.is_empty() || !args.tid.is_empty());
    if !by_id && args.command.is_none() {
        return Ok(None);
    }

    let threads = profile.threads();
    let commanded = |thread: &microscope::profiler::ProfileThread| {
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
    keys: &microscope::profiler::Keys<'_>,
    query: &microscope::profiler::Query,
    total: u64,
    out: &mut impl std::io::Write,
) -> Result<u64> {
    if query.threads.is_none() {
        return Ok(total);
    }

    let selected = keys.functions(query).weight;
    writeln!(out)?;
    writeln!(
        out,
        "Selected: {} of {}.",
        weight_text(profile, selected),
        weight_text(profile, total)
    )?;
    Ok(selected)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds need no more precision than f64's"
)]
fn weight_text(profile: &Profile, value: u64) -> String {
    match profile.setting("weight").unwrap_or("nanoseconds") {
        "nanoseconds" => format!("{:.3} s", value as f64 / 1e9),
        unit => plural(value, unit.strip_suffix('s').unwrap_or(unit)),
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
    out: &mut impl std::io::Write,
) -> Result<Option<Profile>> {
    args.base
        .as_ref()
        .map(|file| -> Result<Profile> {
            let read = {
                let _span = microscope::span!("report read base");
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

fn disassemble_report(
    profile: &Profile,
    args: &ReportArgs,
    symbol: &str,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let base = read_base_profile(profile, args, out)?;
    let source = if args.waits {
        Source::Waits
    } else {
        Source::Samples
    };
    let syntax: microscope::AssemblySyntax = args.disassembly_syntax.into();
    let query = microscope::profiler::Query {
        source,
        look: look(args.look.view()),
        threads: selected_threads(profile, args, false)?,
        ..microscope::profiler::Query::default()
    };
    let current = profile
        .disassemble_with_syntax(&query, symbol, syntax)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let base_code = base
        .as_ref()
        .map(|base| -> Result<microscope::profiler::Disassembly> {
            let base_query = microscope::profiler::Query {
                threads: selected_threads(base, args, true)?,
                ..query.clone()
            };
            base.disassemble_with_syntax(&base_query, symbol, syntax)
                .map_err(|error| anyhow::anyhow!("disassembling --base profile: {error}"))
        })
        .transpose()?;
    let unit = match source {
        Source::Waits => "nanoseconds",
        Source::Samples => profile.setting("weight").unwrap_or("nanoseconds"),
    };
    report::write_disassembly(symbol, &current, base_code.as_ref(), unit, out)
}

fn selected_report(
    profile: &Profile,
    args: &ReportArgs,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let base = read_base_profile(profile, args, out)?;
    if let Some(base) = base.as_ref() {
        pmu_diff_summary(base, profile, out)?;
    }
    report::write(
        profile,
        base.as_ref(),
        &report::Options {
            tree: args.tree,
            limit: args.limit,
            min_percent: args.min_percent,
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
        },
        out,
    )
}

const FEWEST_JUDGED_SAMPLES: usize = 20;
const LEAST_JUDGED_CPU: u64 = 50_000_000;

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
)]
fn coverage(profile: &Profile, unit: &str, lost: u64, out: &mut impl std::io::Write) -> Result<()> {
    let paused = !profile.gaps().is_empty();
    let total = profile.sampled_cpu();
    let seconds = |value: u64| format!("{:.3} s", value as f64 / 1e9);
    let counted = profile.counted();
    let judged = profile.samples() >= FEWEST_JUDGED_SAMPLES
        && (unit != "nanoseconds" || counted == 0 || counted >= LEAST_JUDGED_CPU);
    if !judged {
        if unit == "nanoseconds" && counted > 0 && counted < LEAST_JUDGED_CPU {
            writeln!(
                out,
                "The program ran {} of CPU time, too little to judge the samples' coverage or \
                 what recording cost.",
                seconds(counted)
            )?;
        } else if unit == "nanoseconds" && counted > 0 {
            writeln!(
                out,
                "The run took {}, too few to judge coverage or what recording cost.",
                plural(profile.samples() as u64, "sample")
            )?;
            writeln!(
                out,
                "A thread is sampled each time it runs a full period on one CPU, so threads \
                 that move between CPUs or exit early can go unsampled. Try a higher --rate or \
                 --function SYMBOL --function-period 1."
            )?;
        } else {
            writeln!(
                out,
                "{} are too few to judge what recording cost.",
                plural(profile.samples() as u64, "sample")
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
        .any(|task| task.noun != microscope::profiler::THREAD);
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

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
)]
fn summary(profile: &Profile, limit: usize, out: &mut impl std::io::Write) -> Result<()> {
    let _span = microscope::span!("report summary");
    let total = profile.total_weight();
    let program = profile.setting("program").unwrap_or("the program");
    let unit = profile.setting("weight").unwrap_or("nanoseconds");
    let weight = |value: u64| match unit {
        "nanoseconds" => format!("{:.3} s", value as f64 / 1e9),
        unit => format!("{value} {unit}"),
    };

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
            profile.samples() as f64 * 100.0 / calls as f64
        };
        writeln!(
            out,
            "{program}: {bound}{calls} executions, {} with stacks ({share:.1}%)",
            profile.samples()
        )?;
        writeln!(
            out,
            "Stacks are sampled; function costs are estimates, not exact call counts."
        )?;
    } else if let Some((raised, kept)) = profile.kept_share() {
        writeln!(
            out,
            "{program}: {kept} of {raised} samples kept, {}",
            weight(total)
        )?;
    } else {
        writeln!(
            out,
            "{program}: {} samples, {}",
            profile.samples(),
            weight(total)
        )?;
    }

    let lost = profile.lost_samples();
    if let Some(dropped) = profile.dropped_samples() {
        writeln!(out, "T{}.", &dropped[1..])?;
    }
    let records = profile.lost_records();
    if records > 0 {
        writeln!(
            out,
            "The kernel dropped {} of mappings, thread names, and context switches.",
            plural(records, "record")
        )?;
    }
    if let Some(warning) = profile.setting("ring warning") {
        writeln!(out, "{warning}.")?;
    }

    if let Some(window) = profile.setting("window").filter(|window| *window != "all") {
        writeln!(out, "The recording kept {window} it reached.")?;
    }

    coverage(profile, unit, lost, out)?;
    pmu_summary(profile, unit, out)?;
    cost(profile, out)?;
    snapshots(profile, out)?;

    off_cpu(profile, out)?;
    instrumentation(profile, limit, out)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "GHz and IPC display need no more precision than f64's"
)]
fn pmu_summary(profile: &Profile, unit: &str, out: &mut impl std::io::Write) -> Result<()> {
    let cycles = profile
        .setting("pmu cycles")
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&c| c > 0);
    let instructions = profile
        .setting("pmu instructions")
        .and_then(|v| v.parse::<u64>().ok());
    let Some(cycles) = cycles else {
        return Ok(());
    };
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
            "{} ({cycles} cycles, {insns} instructions)",
            parts.join(", ")
        )?;
    } else if !parts.is_empty() {
        writeln!(out, "{} ({cycles} cycles)", parts.join(", "))?;
    }
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "percentage and IPC deltas need no more precision than f64's"
)]
fn pmu_diff_summary(
    base: &Profile,
    current: &Profile,
    out: &mut impl std::io::Write,
) -> Result<()> {
    let parse = |p: &Profile, key: &str| p.setting(key).and_then(|v| v.parse::<u64>().ok());
    let (Some(c0), Some(c1)) = (parse(base, "pmu cycles"), parse(current, "pmu cycles")) else {
        return Ok(());
    };
    if c0 == 0 || c1 == 0 {
        return Ok(());
    }
    let c_pct = (c1 as f64 - c0 as f64) * 100.0 / c0 as f64;
    if let (Some(i0), Some(i1)) = (
        parse(base, "pmu instructions"),
        parse(current, "pmu instructions"),
    ) {
        let i_pct = if i0 > 0 {
            (i1 as f64 - i0 as f64) * 100.0 / i0 as f64
        } else {
            0.0
        };
        let ipc0 = i0 as f64 / c0 as f64;
        let ipc1 = i1 as f64 / c1 as f64;
        writeln!(
            out,
            "Hardware counters: {c0} \u{2192} {c1} cycles ({c_pct:+.1}%), {i0} \u{2192} {i1} instructions ({i_pct:+.1}%), IPC {ipc0:.2} \u{2192} {ipc1:.2}"
        )?;
    } else {
        writeln!(
            out,
            "Hardware counters: {c0} \u{2192} {c1} cycles ({c_pct:+.1}%)"
        )?;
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
    let off = |thread: &microscope::profiler::ProfileThread| thread.blocked + thread.preempted;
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
    zones: &[microscope::profiler::ProfileZone],
    counts: microscope::profiler::ProbeCounts,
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
    labels: &[microscope::profiler::ProfileZone],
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
    zones: &[microscope::profiler::ProfileZone],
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
        live: Option<microscope::ProcessId>,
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
                    .flat_map(|note| [note, "\n".to_owned()])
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

            microscope::profiler::record_attached(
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
}
