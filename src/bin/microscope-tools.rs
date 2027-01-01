#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
#[cfg(target_os = "linux")]
use std::time::Duration;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use microscope::timings::Report;
use microscope::tools::Measured;
use microscope::tools::dump::{Options as DumpOptions, Section};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum DumpSection {
    Image,
    Symbols,
    Lines,
    Functions,
    Globals,
    Types,
    Addresses,
    Breakpoints,
    Names,
    Variables,
    Unwind,
}

impl From<DumpSection> for Section {
    fn from(section: DumpSection) -> Self {
        match section {
            DumpSection::Image => Self::Image,
            DumpSection::Symbols => Self::Symbols,
            DumpSection::Lines => Self::Lines,
            DumpSection::Functions => Self::Functions,
            DumpSection::Globals => Self::Globals,
            DumpSection::Types => Self::Types,
            DumpSection::Addresses => Self::Addresses,
            DumpSection::Breakpoints => Self::Breakpoints,
            DumpSection::Names => Self::Names,
            DumpSection::Variables => Self::Variables,
            DumpSection::Unwind => Self::Unwind,
        }
    }
}

#[path = "microscope-tools/report.rs"]
mod report;
#[path = "microscope-tools/smoke.rs"]
mod smoke;

#[global_allocator]
static ALLOCATOR: microscope::timings::alloc::Counting<microscope::timings::alloc::Selected> =
    microscope::timings::alloc::selected();

#[derive(Parser)]
#[command(about = "microscope's developer tools")]
struct Args {
    /// How many threads load debug information; otherwise `MICROSCOPE_JOBS`,
    /// or one per CPU up to 16.
    #[arg(long, global = true)]
    jobs: Option<std::num::NonZeroUsize>,

    /// Load through the image cache in DIR; loads are uncached otherwise,
    /// so that measurements ingest debug information.
    #[arg(long, global = true, value_name = "DIR")]
    cache: Option<PathBuf>,

    #[command(subcommand)]
    command: Tool,
}

#[derive(Subcommand)]
enum Tool {
    /// Print every answer PROGRAM's debug information gives, in a canonical
    /// form two loaders' dumps can be compared in.
    Dump {
        program: PathBuf,

        /// Dump only these sections; every one by default.
        #[arg(long, value_enum, value_delimiter = ',')]
        sections: Vec<DumpSection>,

        /// How many statement addresses of each code instance to inspect
        /// variables at, besides its entry and last instruction.
        #[arg(long, default_value_t = 3)]
        variable_addresses: usize,

        /// Write the dump to FILE instead of stdout.
        #[arg(long, short)]
        output: Option<PathBuf>,
    },

    /// Load PROGRAM once and print what it cost, as JSON.
    Load {
        program: PathBuf,

        /// Count retired instructions with a hardware counter.
        #[arg(long)]
        instructions: bool,
    },

    /// Load every program and shared library under PATHS through the image
    /// cache `--cache` names, so that later loads read it.
    Warm {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },

    /// Summarize a `MICROSCOPE_TIMINGS` report, or the differences between two.
    Timings {
        /// The report; with a second, the base it is compared to.
        file: PathBuf,

        /// The newer report, compared with the first.
        new: Option<PathBuf>,

        /// Also show each thread's busy time and the work each span spread
        /// across threads.
        #[arg(long)]
        threads: bool,

        /// Show every phase, not only the first forty.
        #[arg(long)]
        all: bool,
    },

    /// Load each program of a pinned corpus in processes of their own, and
    /// report what loading costs.
    Bench(BenchArgs),

    /// Check cold, single-worker loads of an immutable corpus against resource budgets.
    BenchSmoke(smoke::Args),

    /// Run reference workloads bare and under each preset, and report what
    /// recording cost them.
    Overhead(OverheadArgs),

    /// Time a getppid loop bare and under each syscall-tracing engine, and
    /// report what tracing cost each call.
    SyscallOverhead(SyscallOverheadArgs),

    /// Load the BPF programs that trace the calls FILTER selects, and the
    /// sampler's, and print how many instructions the verifier walked in
    /// each as JSON. Needs `CAP_BPF` and `CAP_PERFMON`.
    BpfVerified {
        #[arg(long, default_value = "trace=all")]
        syscall_filter: String,
    },

    /// Record each Python interpreter under the snapshot engine, without
    /// the image cache and then with it warm, and report how long each
    /// snapshot held the program paused.
    SnapshotPause(SnapshotPauseArgs),

    /// Time a Node program that loads many files, alone and in the debugger
    /// with a breakpoint, on a line or in a function, that waits for its code.
    /// Fails if the breakpoint makes it far slower.
    NodeLoad(NodeLoadArgs),

    /// Encode each table of each capture in sections, compress them with
    /// zstd, decode them back, and report sizes and speeds for each layout,
    /// level, and section size.
    ChunkBench {
        #[arg(required = true)]
        captures: Vec<PathBuf>,

        #[arg(
            long,
            value_enum,
            value_delimiter = ',',
            default_value = "rows,columns"
        )]
        layouts: Vec<microscope::tools::chunk_bench::Layout>,

        #[arg(long, value_delimiter = ',', default_value = "1,3,9,19")]
        levels: Vec<i32>,

        /// Bytes of raw rows in each section.
        #[arg(long, value_delimiter = ',', default_value = "65536,1048576,4194304")]
        sections: Vec<usize>,

        /// Print the rows as JSON.
        #[arg(long)]
        json: bool,
    },

    /// Single-step PROGRAM to its end and check the stack unwound at each
    /// instruction against the calls it made.
    UnwindOracle {
        program: PathBuf,

        /// The program's arguments.
        args: Vec<String>,

        /// The bytes of stack each profiler path copies.
        #[arg(long, value_delimiter = ',', default_value = "512,16384")]
        copies: Vec<usize>,

        /// Keep every Nth step's sample and time unwinding them again; none
        /// when 0.
        #[arg(long, default_value_t = 0)]
        keep_every: u64,

        /// How many times the kept samples are unwound.
        #[arg(long, default_value_t = 20)]
        rounds: usize,

        /// Examples to print of each kind of stack that is not exact.
        #[arg(long, default_value_t = 2)]
        examples: usize,

        /// Only keep samples and time them, without checking each step.
        #[arg(long)]
        replay_only: bool,
    },

    /// Group the blocks a DHAT profile records by the first microscope function
    /// that allocated them.
    Heap {
        /// The `dhat.out` file DHAT wrote.
        profile: PathBuf,

        /// How many sites to list in each ranking.
        #[arg(long, default_value_t = 25)]
        rows: usize,
    },

    /// Probe live terminal Kitty graphics capabilities, round-trip timing,
    /// sRGB/Display-P3 swatches, 4-corner mouse accuracy, and 2160x950 latency.
    TermProbe {
        /// Emit machine-readable JSON.
        #[arg(long)]
        json: bool,

        /// Render an inline sRGB/Display-P3 swatch and measure transmit + ACK latency.
        #[arg(long)]
        swatch: bool,

        /// Enter alt-screen to verify 4-corner SGR/SGR-Pixel mouse coordinate calibration.
        #[arg(long)]
        corners: bool,

        /// Run cold open + warm highlight/zoom latency benchmarks on `terrain` and `dense`.
        #[arg(long)]
        bench: bool,

        /// Warm iterations per fixture when `--bench` is set.
        #[arg(long, default_value_t = 50)]
        bench_runs: usize,

        /// Timeout in milliseconds for interactive 4-corner verification.
        #[arg(long, default_value_t = 2_000)]
        timeout_ms: u64,

        /// Optional path to `profile-cases.json` for loading `terrain`.
        #[arg(long)]
        fixture: Option<PathBuf>,
    },
}

#[derive(clap::Args)]
struct OverheadArgs {
    /// Where the built fixtures are.
    #[arg(long, default_value = "build/test-programs")]
    programs: PathBuf,

    /// Runs of each workload under each setup.
    #[arg(long, default_value_t = 5)]
    runs: usize,

    /// Seconds a program runs, once recording is on, before its rate is
    /// counted.
    #[arg(long, default_value_t = 1.0)]
    warmup: f64,

    /// Seconds its rate is counted.
    #[arg(long, default_value_t = 3.0)]
    window: f64,

    /// Only these workloads: c, go, tokio, probes, or python.
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,

    /// Write every run as JSON to FILE.
    #[arg(long, value_name = "FILE")]
    out: Option<PathBuf>,

    /// Compare with the runs a saved report holds.
    #[arg(long, value_name = "BASE")]
    compare: Option<PathBuf>,

    /// Fail unless the prod preset costs every workload less than PERCENT.
    #[arg(long, value_name = "PERCENT")]
    check: Option<f64>,
}

#[derive(clap::Args)]
struct SnapshotPauseArgs {
    /// Snapshots of each interpreter.
    #[arg(long, default_value_t = 30)]
    snapshots: u64,

    /// Only these interpreters: 3.12, 3.14, 3.14t, 3.15, or standalone-3.14.
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,

    /// Write every run as JSON to FILE.
    #[arg(long, value_name = "FILE")]
    out: Option<PathBuf>,

    /// Compare with the runs a saved report holds.
    #[arg(long, value_name = "BASE")]
    compare: Option<PathBuf>,

    /// Measure in this process, with the image cache `--cache` names, and
    /// print the runs as JSON.
    #[arg(long, hide = true)]
    child: bool,
}

#[derive(clap::Args)]
struct NodeLoadArgs {
    /// The microscope executable to debug with.
    #[arg(long, default_value = "target/release/microscope")]
    microscope: PathBuf,

    /// Files the program loads.
    #[arg(long, default_value_t = 1000)]
    files: usize,

    /// Runs of each program.
    #[arg(long, default_value_t = 5)]
    runs: usize,

    /// Write every run as JSON to FILE.
    #[arg(long, value_name = "FILE")]
    out: Option<PathBuf>,

    /// Compare with the runs a saved report holds.
    #[arg(long, value_name = "BASE")]
    compare: Option<PathBuf>,
}

#[derive(clap::Args)]
struct SyscallOverheadArgs {
    /// Where the built fixtures are.
    #[arg(long, default_value = "build/test-programs")]
    programs: PathBuf,

    /// The microscope executable to trace with.
    #[arg(long, default_value = "target/release/microscope")]
    microscope: PathBuf,

    /// Starts microscope with `CAP_BPF` and `CAP_PERFMON`, given its path and
    /// arguments.
    #[arg(long, default_value = "/run/wrappers/bin/microscope-bpf")]
    launcher: PathBuf,

    /// Runs of each setup.
    #[arg(long, default_value_t = 5)]
    runs: usize,

    /// Calls each run of the loop makes.
    #[arg(long, default_value_t = 3_000_000)]
    calls: u64,

    /// Write every run as JSON to FILE.
    #[arg(long, value_name = "FILE")]
    out: Option<PathBuf>,

    /// Compare with the runs a saved report holds.
    #[arg(long, value_name = "BASE")]
    compare: Option<PathBuf>,
}

#[derive(clap::Args)]
struct BenchArgs {
    /// Loads per program, in processes of their own.
    #[arg(long, default_value_t = 5)]
    repeat: usize,

    /// Write the report as JSON to FILE.
    #[arg(long)]
    out: Option<PathBuf>,

    /// Compare with a saved report whose provenance matches.
    #[arg(long, value_name = "BASE")]
    compare: Option<PathBuf>,

    /// Also count each load's instructions under Callgrind.
    #[arg(long)]
    callgrind: bool,

    /// Only the programs whose names contain one of these.
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
}

fn main() -> ExitCode {
    // SAFETY: the process has no other thread yet.
    #[allow(unsafe_code, reason = "mimalloc's options are set unsynchronized")]
    unsafe {
        microscope::timings::alloc::return_freed_memory_promptly();
    }

    match run(Args::parse()) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}

#[expect(clippy::too_many_lines, reason = "developer command dispatch")]
fn run(args: Args) -> Result<bool> {
    let jobs = if matches!(&args.command, Tool::BenchSmoke(_)) {
        if args.cache.is_some() || args.jobs.is_some_and(|jobs| jobs.get() != 1) {
            bail!("input/configuration mismatch: bench-smoke requires --jobs=1 and no image cache");
        }
        microscope::pool::configure(Some(std::num::NonZeroUsize::MIN), None)?
    } else {
        microscope::pool::configure(args.jobs, None)?
    };
    microscope::cache::configure(Some(args.cache.clone().map_or(
        microscope::cache::Setting::Off,
        microscope::cache::Setting::Directory,
    )))?;

    match args.command {
        Tool::Dump {
            program,
            sections,
            variable_addresses,
            output,
        } => {
            let mut options = DumpOptions {
                variable_addresses,
                ..DumpOptions::default()
            };

            if !sections.is_empty() {
                options.sections = sections.into_iter().map(Section::from).collect();
            }

            let mut out: Box<dyn std::io::Write> = match &output {
                Some(path) => Box::new(std::io::BufWriter::new(
                    std::fs::File::create(path)
                        .with_context(|| format!("cannot create {}", path.display()))?,
                )),
                None => Box::new(std::io::BufWriter::new(std::io::stdout().lock())),
            };

            microscope::tools::dump::dump(&program, &options, &mut out)?;
            out.flush()?;
            Ok(true)
        }

        Tool::Load {
            program,
            instructions,
        } => {
            let measured = microscope::tools::measure_load(&program, instructions)?;
            println!("{}", serde_json::to_string(&measured)?);
            if let Err(error) = &measured.outcome {
                eprintln!("{}: {error}", program.display());
            }
            if let Some(why) = &measured.unkept_in_cache {
                eprintln!(
                    "{}: image not kept in the image cache {why}",
                    program.display()
                );
            }
            Ok(measured.outcome.is_ok() && measured.unkept_in_cache.is_none())
        }
        Tool::Warm { paths } => {
            let Some(cache_dir) = args.cache.as_deref() else {
                bail!("warm needs --cache DIR");
            };

            let cutoff = microscope::tools::cache_cutoff(cache_dir)?;
            let warmed = microscope::tools::warm(&paths)?;

            for (path, error) in &warmed.failed {
                println!("{}: {error}", path.display());
            }

            for (path, why) in &warmed.unkept {
                println!(
                    "{}: image not kept in the image cache {why}",
                    path.display()
                );
            }

            let pruned = if warmed.failed.is_empty() && warmed.loaded > 0 {
                microscope::tools::prune_stale_cache_entries(cache_dir, cutoff)?
            } else {
                0
            };

            if pruned > 0 {
                println!(
                    "{} modules in the image cache, {} that do not load, {pruned} stale entries pruned",
                    warmed.loaded,
                    warmed.failed.len()
                );
            } else {
                println!(
                    "{} modules in the image cache, {} that do not load",
                    warmed.loaded,
                    warmed.failed.len()
                );
            }
            Ok(warmed.unkept.is_empty())
        }

        Tool::Timings {
            file,
            new,
            threads,
            all,
        } => {
            let first = read_report(&file)?;

            match new {
                None => {
                    print!("{}", first.text(all));

                    if threads {
                        print!("\n{}", first.threads_text());
                    }
                }
                Some(new) => {
                    let new = read_report(&new)?;
                    print!("{}", new.diff_text(&first, all));

                    if threads {
                        print!(
                            "\nbase:\n{}\nnew:\n{}",
                            first.threads_text(),
                            new.threads_text()
                        );
                    }
                }
            }

            Ok(true)
        }

        Tool::Bench(bench) => run_bench(
            &bench,
            &match args.jobs {
                Some(jobs) => vec![jobs.get()],
                None if jobs == 1 => vec![1],
                None => vec![1, jobs],
            },
        ),
        Tool::BenchSmoke(args) => smoke::run(&args),
        Tool::Overhead(overhead) => run_overhead(&overhead),
        Tool::SyscallOverhead(args) => run_syscall_overhead(&args),
        Tool::BpfVerified { syscall_filter } => {
            #[cfg(target_os = "linux")]
            {
                let verified = microscope::tools::bpf_verified::measure(&syscall_filter)?;
                println!("{}", serde_json::to_string_pretty(&verified)?);
                Ok(true)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = syscall_filter;
                bail!("bpf-verified is only supported on Linux");
            }
        }
        Tool::ChunkBench {
            captures,
            layouts,
            levels,
            sections,
            json,
        } => {
            report::chunk_bench(&captures, &layouts, &levels, &sections, json)?;
            Ok(true)
        }
        Tool::NodeLoad(args) => run_node_load(&args),
        Tool::SnapshotPause(pause) => run_snapshot_pause(&pause, args.cache.as_deref()),
        Tool::UnwindOracle {
            program,
            args,
            copies,
            keep_every,
            rounds,
            examples,
            replay_only,
        } => {
            #[cfg(target_os = "linux")]
            {
                print!(
                    "{}",
                    microscope::tools::unwind_oracle::run(
                        &microscope::tools::unwind_oracle::Options {
                            program,
                            args,
                            copies,
                            keep_every,
                            rounds,
                            examples,
                            replay_only,
                        }
                    )?
                );
                Ok(true)
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = (
                    program,
                    args,
                    copies,
                    keep_every,
                    rounds,
                    examples,
                    replay_only,
                );
                bail!("unwind-oracle is only supported on Linux");
            }
        }
        Tool::Heap { profile, rows } => {
            print!("{}", heap_text(&profile, rows)?);
            Ok(true)
        }
        Tool::TermProbe {
            json,
            swatch,
            corners,
            bench,
            bench_runs,
            timeout_ms,
            fixture,
        } => {
            let _report = microscope_cli::kitty_protocol::run_term_probe(
                &microscope_cli::kitty_protocol::TermProbeOptions {
                    json,
                    swatch,
                    corners,
                    bench,
                    bench_runs,
                    timeout_ms,
                    fixture,
                },
            )?;
            Ok(true)
        }
    }
}

#[cfg(target_os = "linux")]
fn run_overhead(args: &OverheadArgs) -> Result<bool> {
    use microscope::tools::overhead;
    let options = overhead::Options {
        programs: args.programs.clone(),
        runs: args.runs,
        warmup: Duration::try_from_secs_f64(args.warmup)?,
        window: Duration::try_from_secs_f64(args.window)?,
        only: args.only.clone(),
    };

    let runs = overhead::measure(&options, |run| {
        eprintln!("{} {}: {:.1}/s", run.workload, run.setup, run.rate);
    })?;

    if let Some(out) = &args.out {
        std::fs::write(out, serde_json::to_string_pretty(&runs)?)?;
    }

    let summaries = overhead::summarize(&runs);
    let base = match &args.compare {
        Some(path) => Some(overhead::summarize(&serde_json::from_slice::<
            Vec<overhead::Run>,
        >(&std::fs::read(path)?)?)),
        None => None,
    };

    print!("{}", overhead_table(&summaries, base.as_deref()));
    let Some(limit) = args.check else {
        return Ok(true);
    };

    let over: Vec<_> = summaries
        .iter()
        .filter(|summary| summary.setup == "prod" && summary.cost_percent >= limit)
        .collect();

    for summary in &over {
        eprintln!(
            "error: prod costs {} {:.2}%, not less than {limit}%",
            summary.workload, summary.cost_percent
        );
    }

    Ok(over.is_empty())
}

#[derive(Serialize, Deserialize)]
struct SnapshotPauses {
    uncached: Vec<microscope::tools::snapshot_pause::Run>,
    cached: Vec<microscope::tools::snapshot_pause::Run>,
}

fn run_snapshot_pause(args: &SnapshotPauseArgs, cache: Option<&Path>) -> Result<bool> {
    use microscope::tools::snapshot_pause;
    if args.child {
        let options = snapshot_pause::Options {
            snapshots: args.snapshots,
            only: args.only.clone(),
        };
        let runs = snapshot_pause::measure(&options, |run| {
            eprintln!(
                "{} {}: {} snapshots",
                if cache.is_some() {
                    "cached"
                } else {
                    "uncached"
                },
                run.interpreter,
                run.pauses_us.len()
            );
        })?;
        println!("{}", serde_json::to_string(&runs)?);
        return Ok(true);
    }

    let directory = std::env::temp_dir().join(format!("snapshot-pause-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    let child = |cache: Option<&Path>, snapshots: u64| -> Result<Vec<snapshot_pause::Run>> {
        let output = Command::new(std::env::current_exe()?)
            .args(cache.map(|cache| format!("--cache={}", cache.display())))
            .arg("snapshot-pause")
            .arg("--child")
            .arg(format!("--snapshots={snapshots}"))
            .args((!args.only.is_empty()).then(|| format!("--only={}", args.only.join(","))))
            .stderr(std::process::Stdio::inherit())
            .output()?;
        if !output.status.success() {
            bail!("a snapshot pause run failed");
        }
        Ok(serde_json::from_slice(&output.stdout)?)
    };
    let uncached = child(None, args.snapshots)?;
    child(Some(&directory), 1)?;
    let cached = child(Some(&directory), args.snapshots);
    let _ = std::fs::remove_dir_all(&directory);
    let pauses = SnapshotPauses {
        uncached,
        cached: cached?,
    };

    if let Some(out) = &args.out {
        std::fs::write(out, serde_json::to_string_pretty(&pauses)?)?;
    }
    let base = match &args.compare {
        Some(path) => Some(serde_json::from_slice::<SnapshotPauses>(&std::fs::read(
            path,
        )?)?),
        None => None,
    };

    let ms = |us: u64| format!("{}.{}", us / 1000, us % 1000 / 100);
    let mut table =
        String::from("cache     interpreter      snapshots   median ms      p90 ms      max ms\n");
    for (mode, runs, was) in [
        (
            "none",
            &pauses.uncached,
            base.as_ref().map(|base| &base.uncached),
        ),
        (
            "warm",
            &pauses.cached,
            base.as_ref().map(|base| &base.cached),
        ),
    ] {
        let was = was.map(|was| snapshot_pause::summarize(was));
        for summary in snapshot_pause::summarize(runs) {
            let before = was
                .iter()
                .flatten()
                .find(|old| old.interpreter == summary.interpreter);
            let _ = write!(
                table,
                "{mode:<9} {:<16} {:>9} {:>11} {:>11} {:>11}",
                summary.interpreter,
                summary.snapshots,
                ms(summary.median_us),
                ms(summary.p90_us),
                ms(summary.max_us)
            );
            if let Some(before) = before {
                let _ = write!(
                    table,
                    "   (was {} / {} / {})",
                    ms(before.median_us),
                    ms(before.p90_us),
                    ms(before.max_us)
                );
            }
            table.push('\n');
        }
    }

    print!("{table}");
    Ok(true)
}

#[cfg(not(target_os = "linux"))]
fn run_overhead(_args: &OverheadArgs) -> Result<bool> {
    bail!("overhead benchmark is only supported on Linux")
}

fn run_node_load(args: &NodeLoadArgs) -> Result<bool> {
    use microscope::tools::node_load::{Options, Run, measure, median};
    let base = match &args.compare {
        Some(path) => serde_json::from_slice::<Vec<Run>>(&std::fs::read(path)?)?,
        None => Vec::new(),
    };
    let options = Options {
        microscope: args.microscope.clone(),
        files: args.files,
        runs: args.runs,
    };

    println!("node     files          alone       line   function");
    let runs = measure(&options, |run| {
        let was = (base.iter())
            .find(|was| was.node == run.node && was.kind == run.kind)
            .map_or_else(String::new, |was| {
                let (line, function) = (median(&was.line_ms), median(&was.function_ms));
                format!(" (was {line:.0} and {function:.0} ms)")
            });
        println!(
            "{:<8} {:<10} {:>6.0} ms {:>7.0} ms {:>7.0} ms{was}",
            run.node,
            run.kind,
            median(&run.alone_ms),
            median(&run.line_ms),
            median(&run.function_ms)
        );
    })?;

    if let Some(out) = &args.out {
        std::fs::write(out, serde_json::to_string_pretty(&runs)?)?;
    }

    let slow = runs.iter().flat_map(Run::too_slow).collect::<Vec<_>>();
    for slow in &slow {
        eprintln!("too slow: {slow}");
    }
    Ok(slow.is_empty())
}

#[cfg(target_os = "linux")]
fn run_syscall_overhead(args: &SyscallOverheadArgs) -> Result<bool> {
    use microscope::tools::syscall_overhead;
    use std::fmt::Write as _;
    let options = syscall_overhead::Options {
        programs: args.programs.clone(),
        microscope: args.microscope.clone(),
        launcher: args.launcher.clone(),
        runs: args.runs,
        calls: args.calls,
    };

    let runs = syscall_overhead::measure(&options, |run| {
        eprintln!("{}: {:.1} ns a call", run.setup, run.ns_per_call);
    })?;

    if let Some(out) = &args.out {
        std::fs::write(out, serde_json::to_string_pretty(&runs)?)?;
    }

    let base = match &args.compare {
        Some(path) => Some(syscall_overhead::summarize(&serde_json::from_slice::<
            Vec<syscall_overhead::Run>,
        >(&std::fs::read(
            path,
        )?)?)),
        None => None,
    };

    let mut table = String::from("setup         ns/call     added   noise\n");

    for summary in syscall_overhead::summarize(&runs) {
        let was = base
            .as_deref()
            .and_then(|base| base.iter().find(|old| old.setup == summary.setup))
            .map_or_else(String::new, |was| format!(" (was {:+.1})", was.added_ns));
        writeln!(
            table,
            "{:<12} {:>8.1} {:>+9.1}{was} {:>7.1}",
            summary.setup, summary.ns_per_call, summary.added_ns, summary.noise_ns
        )?;
    }

    print!("{table}");
    Ok(true)
}

#[cfg(not(target_os = "linux"))]
fn run_syscall_overhead(_args: &SyscallOverheadArgs) -> Result<bool> {
    bail!("syscall-overhead benchmark is only supported on Linux")
}

#[cfg(target_os = "linux")]
fn overhead_table(
    summaries: &[microscope::tools::overhead::Summary],
    base: Option<&[microscope::tools::overhead::Summary]>,
) -> String {
    use std::fmt::Write as _;
    let mut table = String::from(
        "workload  setup                rate/s     cost   noise      p99 microscope cpu     memory\n",
    );

    for summary in summaries {
        let was = base.and_then(|base| {
            base.iter()
                .find(|old| old.workload == summary.workload && old.setup == summary.setup)
        });
        let cost = was.map_or_else(
            || format!("{:+6.2}%", summary.cost_percent),
            |was| {
                format!(
                    "{:+6.2}% (was {:+.2}%)",
                    summary.cost_percent, was.cost_percent
                )
            },
        );
        let p99 = summary.p99_ns.map_or_else(
            || "-".to_owned(),
            |p99| format!("{}.{} us", p99 / 1000, p99 % 1000 / 100),
        );
        let cpu = summary
            .recorder_cpu
            .map_or_else(|| "-".to_owned(), |cpu| format!("{:.2}%", cpu * 100.0));
        let rss = summary
            .recording_bytes
            .map_or_else(|| "-".to_owned(), |rss| format!("{} MiB", rss >> 20));
        let _ = writeln!(
            table,
            "{:<9} {:<14} {:>12.1} {cost} {:>6.2}% {p99:>8} {cpu:>14} {rss:>10}",
            summary.workload, summary.setup, summary.rate, summary.noise_percent
        );
    }

    table
}

#[derive(Deserialize)]
struct Dhat {
    pps: Vec<DhatSite>,
    ftbl: Vec<String>,
}

#[derive(Deserialize)]
struct DhatSite {
    tb: u64,
    tbk: u64,

    #[serde(default)]
    gb: u64,

    #[serde(default)]
    gbk: u64,
    fs: Vec<usize>,
}

fn allocation_site(frames: &[usize], table: &[String]) -> String {
    const PLUMBING: [&str; 22] = [
        "alloc::",
        "core::",
        "__rust",
        "RawVec",
        "raw_vec",
        "from_iter",
        "collect",
        "Spec",
        "to_vec",
        "<std::",
        "hashbrown",
        "clone",
        "::fmt",
        "format",
        "to_string",
        "to_owned",
        "From<",
        "FromIterator",
        "Extend",
        "btree",
        "extend",
        "push",
    ];

    for &frame in frames {
        let Some(name) = table.get(frame) else {
            continue;
        };

        let function = name.split(" (").next().unwrap_or(name);
        let function = function.split_once(": ").map_or(function, |(_, rest)| rest);
        if !function.contains("microscope") || PLUMBING.iter().any(|skip| function.contains(skip)) {
            continue;
        }

        let place = name
            .rsplit_once('(')
            .and_then(|(_, place)| place.strip_suffix(')'))
            .and_then(|place| place.split_once("src/").map(|(_, place)| place));
        let short = function.get(..110).unwrap_or(function);

        return place.map_or_else(|| short.to_owned(), |place| format!("{short}  @{place}"));
    }

    frames
        .first()
        .and_then(|frame| table.get(*frame))
        .map_or_else(
            || "??".to_owned(),
            |name| format!("?? {}", name.get(..100).unwrap_or(name)),
        )
}

#[expect(clippy::cast_precision_loss, reason = "reported approximately")]
fn heap_text(path: &Path, rows: usize) -> Result<String> {
    let profile: Dhat = serde_json::from_str(
        &std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?,
    )?;
    let mut sites = BTreeMap::<String, [u64; 4]>::new();

    for site in &profile.pps {
        let totals = sites
            .entry(allocation_site(&site.fs, &profile.ftbl))
            .or_default();
        totals[0] += site.tb;
        totals[1] += site.tbk;
        totals[2] += site.gb;
        totals[3] += site.gbk;
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "callers name one of the four totals"
    )]
    let sum = |index: usize| sites.values().map(|totals| totals[index]).sum::<u64>();
    let mut text = format!(
        "total {:.0} MB in {:.2} M blocks; at peak {:.0} MB in {:.2} M blocks\n",
        sum(0) as f64 / 1e6,
        sum(1) as f64 / 1e6,
        sum(2) as f64 / 1e6,
        sum(3) as f64 / 1e6
    );
    let mut ranked = sites.iter().collect::<Vec<_>>();
    ranked.sort_by_key(|(site, totals)| (std::cmp::Reverse(totals[2]), (*site).clone()));
    text.push_str("\nby bytes live at peak\n");

    for (site, totals) in ranked.iter().take(rows) {
        let _ = writeln!(
            text,
            "{:8.1} MB {:9} blocks  {site}",
            totals[2] as f64 / 1e6,
            totals[3]
        );
    }

    ranked.sort_by_key(|(site, totals)| (std::cmp::Reverse(totals[1]), (*site).clone()));
    text.push_str("\nby blocks allocated\n");

    for (site, totals) in ranked.iter().take(rows) {
        let _ = writeln!(
            text,
            "{:9} blocks {:8.1} MB  {site}",
            totals[1],
            totals[0] as f64 / 1e6
        );
    }

    Ok(text)
}

fn read_report(path: &Path) -> Result<Report> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("cannot read {}", path.display()))?;
    Report::from_json(&text).map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))
}

const BENCH_SCHEMA: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct Provenance {
    commit: String,
    dirty: bool,
    cpu: String,
    cpus: usize,
    kernel: String,
    flake_lock: String,
    cargo_lock: String,
    debug_assertions: bool,
    system_alloc: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BenchReport {
    schema: u32,
    provenance: Provenance,
    programs: Vec<ProgramResult>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct ProgramResult {
    name: String,

    #[serde(default = "one")]
    jobs: usize,
    path: PathBuf,
    digest: String,
    bytes: u64,
    outcome: Result<(), String>,
    wall_ms: Vec<f64>,
    ready_ms_median: f64,
    cpu_ms_median: f64,
    peak_rss_bytes_median: Option<u64>,
    allocations: Option<u64>,
    allocated_bytes: Option<u64>,
    peak_heap_growth_bytes: Option<i64>,
    retained_heap_bytes: Option<i64>,
    instructions: Option<u64>,
    callgrind_instructions: Option<u64>,
}

const fn one() -> usize {
    1
}

impl ProgramResult {
    fn label(&self) -> String {
        if self.jobs == 1 {
            self.name.clone()
        } else {
            format!("{} x{}", self.name, self.jobs)
        }
    }
}

struct Program {
    name: String,
    path: PathBuf,
}

fn corpus() -> Vec<Program> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut programs = Vec::new();

    let fixtures = [
        "containers-cpp-gcc-o2",
        "containers-zig-self-hosted",
        "containers-rust-o0",
        "server-go-o0",
        "tokio-server-o0",
        "tokio-values-o0",
    ];

    for name in fixtures {
        programs.push(Program {
            name: name.to_owned(),
            path: root.join("build/test-programs").join(name),
        });
    }

    let go = Command::new("go")
        .args(["env", "GOROOT"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()).join("bin/go"));

    if let Some(go) = go {
        programs.push(Program {
            name: "go-command".to_owned(),
            path: go,
        });
    }

    programs.push(Program {
        name: "microscope-large".to_owned(),
        path: root.join("target/bench/large/microscope"),
    });

    programs
}

fn digest(path: &Path) -> Result<(String, u64)> {
    let bytes = std::fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok((
        format!("{:032x}", twox_hash::XxHash3_128::oneshot(&bytes)),
        bytes.len() as u64,
    ))
}

fn file_digest(path: &Path) -> String {
    std::fs::read(path).map_or_else(
        |_| "missing".to_owned(),
        |bytes| format!("{:016x}", twox_hash::XxHash3_64::oneshot(&bytes)),
    )
}

fn provenance() -> Provenance {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(root)
            .output()
            .ok()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .unwrap_or_default()
    };

    Provenance {
        commit: git(&["rev-parse", "HEAD"]),
        dirty: !git(&["status", "--porcelain", "--untracked-files=no"]).is_empty(),
        cpu: microscope::backend::host_cpu_model(),
        cpus: std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get),
        kernel: microscope::backend::host_kernel_release(),
        flake_lock: file_digest(&root.join("flake.lock")),
        cargo_lock: file_digest(&root.join("Cargo.lock")),
        debug_assertions: cfg!(debug_assertions),
        system_alloc: cfg!(feature = "system-alloc"),
    }
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied().unwrap_or(0.0)
}

fn load_once(program: &Path, jobs: usize, instructions: bool) -> Result<Measured> {
    let output = Command::new(std::env::current_exe()?)
        .arg(format!("--jobs={jobs}"))
        .arg("load")
        .args(instructions.then_some("--instructions"))
        .arg(program)
        .output()?;

    if !output.status.success() {
        bail!(
            "loading {} failed: {}",
            program.display(),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    Ok(serde_json::from_slice(&output.stdout)?)
}

fn callgrind(program: &Path) -> Result<u64> {
    let out = std::env::temp_dir().join(format!("microscope-callgrind-{}.out", std::process::id()));

    let status = Command::new("valgrind")
        .arg("--tool=callgrind")
        .arg(format!("--callgrind-out-file={}", out.display()))
        .arg(std::env::current_exe()?)
        .arg("--jobs=1")
        .arg("load")
        .arg(program)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .context("run valgrind, which the dev shell provides")?;
    let text = std::fs::read_to_string(&out);
    let _ = std::fs::remove_file(&out);

    if !status.success() {
        bail!("callgrind failed on {}", program.display());
    }

    text?
        .lines()
        .find_map(|line| {
            line.strip_prefix("summary: ")
                .or_else(|| line.strip_prefix("totals: "))
        })
        .and_then(|count| count.split_whitespace().next()?.parse().ok())
        .context("callgrind wrote no instruction total")
}

fn run_bench(args: &BenchArgs, sweep: &[usize]) -> Result<bool> {
    let mut programs = corpus();

    if !args.only.is_empty() {
        programs.retain(|program| args.only.iter().any(|only| program.name.contains(only)));
    }

    let mut results = Vec::new();

    for (program, &jobs) in programs
        .iter()
        .flat_map(|program| sweep.iter().map(move |jobs| (program, jobs)))
    {
        let Ok((digest, bytes)) = digest(&program.path) else {
            eprintln!(
                "skipping {}: {} is missing",
                program.name,
                program.path.display()
            );
            continue;
        };

        eprint!("{} x{jobs} ", program.name);
        let mut measured = Vec::new();

        for _ in 0..args.repeat.max(1) {
            measured.push(load_once(&program.path, jobs, true)?);
            eprint!(".");
        }

        let callgrind_instructions = if args.callgrind && jobs == 1 {
            let count = callgrind(&program.path)?;
            eprint!(" callgrind");
            Some(count)
        } else {
            None
        };

        eprintln!();
        let first = measured
            .first()
            .context("each program is measured at least once")?;
        let mut wall = measured
            .iter()
            .map(|load| load.report.summary.wall_ms)
            .collect::<Vec<_>>();
        let mut ready = wall.clone();
        let mut cpu = measured
            .iter()
            .map(|load| load.report.summary.cpu_ms)
            .collect::<Vec<_>>();
        #[expect(
            clippy::cast_precision_loss,
            reason = "sizes are compared approximately"
        )]
        let mut rss = measured
            .iter()
            .filter_map(|load| load.report.summary.peak_rss_bytes)
            .map(|bytes| bytes as f64)
            .collect::<Vec<_>>();
        let instructions = first
            .report
            .phases
            .iter()
            .find(|phase| phase.name == "load")
            .and_then(|phase| phase.instructions);
        wall.sort_by(f64::total_cmp);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "a median of byte counts"
        )]
        results.push(ProgramResult {
            name: program.name.clone(),
            jobs,
            path: program.path.clone(),
            digest,
            bytes,
            outcome: first.outcome.clone(),
            ready_ms_median: median(&mut ready),
            cpu_ms_median: median(&mut cpu),
            peak_rss_bytes_median: (!rss.is_empty()).then(|| median(&mut rss) as u64),
            allocations: first.report.summary.allocations,
            allocated_bytes: first.report.summary.allocated_bytes,
            peak_heap_growth_bytes: first.report.summary.peak_heap_growth_bytes,
            retained_heap_bytes: first.retained_heap_bytes,
            instructions,
            callgrind_instructions,
            wall_ms: wall,
        });
    }

    let report = BenchReport {
        schema: BENCH_SCHEMA,
        provenance: provenance(),
        programs: results,
    };

    print!("{}", report::bench_text(&report));

    if let Some(out) = &args.out {
        std::fs::write(out, serde_json::to_string_pretty(&report)?)?;
    }

    if let Some(base) = &args.compare {
        let base: BenchReport = serde_json::from_str(&std::fs::read_to_string(base)?)?;
        print!("\n{}", report::compare_text(&base, &report));
    }

    Ok(true)
}
