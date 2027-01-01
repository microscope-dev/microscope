use std::io::IsTerminal as _;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use microscope_engine::profiler::budget::Budget;
use microscope_engine::profiler::{
    Cuts, GapReason, Preset, ProbeSelection, Profile, RecordOptions, SampleSource, Save, StackCopy,
    Stopping, SyscallLevel, SyscallOptions, Watch,
};

use super::super::config::{Config, DebugInfo, Files as ConfigFiles, Percent, RecordConfig};
use super::super::format::plural;
use super::super::terminal::ColorChoice;
use super::args::{
    EventArg, HwCountersArg, OnOff, PresetArg, RecordArgs, Repeat, ReportArgs, SymbolizeArgs,
    SymbolsArg, VisualArg,
};
use super::calls;
use super::load::{LoadOptions, PreparedProfile, symbolize_here_with};
use super::render::ordinary_report_prepared;
use super::summary::{
    interpreted_truncation_count, interpreted_truncation_warning, lost_records_note,
    recording_notes, throttle_warning,
};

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

pub(super) fn debug_file_options(
    args: &crate::args::DebugFileArgs,
    config: &DebugInfo,
) -> microscope_engine::DebugFileOptions {
    let mut directories = args.debug_directories.clone();
    directories.extend(config.directories.iter().cloned());
    microscope_engine::DebugFileOptions {
        directories,
        debuginfod: args.debuginfod || config.debuginfod,
        ..microscope_engine::DebugFileOptions::default()
    }
}

pub fn run_record(args: &RecordArgs, color: Option<ColorChoice>) -> std::process::ExitCode {
    match record(args, color.unwrap_or_default()) {
        Ok(code) => std::process::ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1)),
        Err(error) => super::super::failed(&error),
    }
}

fn exit_status_code(status: std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&status) {
        return 128_i32.saturating_add(sig);
    }
    1
}

pub fn record_capture_path(args: &RecordArgs) -> PathBuf {
    args.output.clone()
}

fn record_config(args: &RecordArgs) -> Result<Config> {
    ConfigFiles::read_user_config(&args.settings.user_file(), &args.settings.set)
        .map_err(|error| anyhow::anyhow!("{error}"))
}

#[expect(
    clippy::too_many_lines,
    reason = "maps all RecordArgs CLI flags into RecordOptions"
)]
fn options(
    args: &RecordArgs,
    config: &RecordConfig,
    debug_files: &microscope_engine::DebugFileOptions,
    color: ColorChoice,
) -> Result<RecordOptions> {
    let mut options = RecordOptions::preset(match args.preset {
        PresetArg::Prod => Preset::Production,
        PresetArg::Dev => Preset::Development,
        PresetArg::Max => Preset::Maximum,
    });
    options.kernel_stacks = if args.kernel_stacks {
        microscope_engine::profiler::KernelStacks::Always
    } else if args.no_kernel_stacks {
        microscope_engine::profiler::KernelStacks::Off
    } else {
        microscope_engine::profiler::KernelStacks::IfAble
    };
    options.topdown = args.event.contains(&EventArg::Topdown);

    let sampled = args.sampled_events();
    let explicit_sampled = args.has_explicit_sampled_event();
    anyhow::ensure!(
        args.period.is_none() || args.function.is_some() || !sampled.is_empty(),
        "--period counts occurrences of an --event or calls of a --function: give one"
    );

    if let Some(percent) = config.budget.map(Percent::get) {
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
    } else if options.budget.is_none() && !options.kernel_stacks.enabled() {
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

    if let Some(hw_counters) = args.hw_counters {
        options.hw_counters = match hw_counters {
            HwCountersArg::Off => microscope_engine::profiler::HwCounters::Off,
            HwCountersArg::Basic => microscope_engine::profiler::HwCounters::Basic,
            HwCountersArg::All => microscope_engine::profiler::HwCounters::All,
        };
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
    options
        .debug_directories
        .clone_from(&debug_files.directories);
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
        let renderer = super::super::terminal::Renderer::new(
            super::super::Renderers::detect(color, false)
                .stderr()
                .is_colored(),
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

#[expect(
    clippy::too_many_lines,
    reason = "sets up config, signal handling, launch/attach, optional self-contained bundling, and output"
)]
fn record(args: &RecordArgs, color: ColorChoice) -> Result<i32> {
    anyhow::ensure!(
        !args.web.web || args.continuous.is_none(),
        "--web opens a single .usprof capture, not a --continuous directory"
    );
    if let Some(visual_mode) = args.visual {
        crate::present::kitty::require_visual_terminal(visual_mode.as_str())?;
    }
    let config = record_config(args)?;
    let debug_files = debug_file_options(&args.debug_files, &config.debug_info);
    let options = options(args, &config.record, &debug_files, color)?;
    let attached = args
        .attach
        .as_deref()
        .map(|target| {
            let process = super::super::session::attached(target)?;
            u32::try_from(process.get())
                .map_err(|_| anyhow::anyhow!("process {process} is not a valid process id"))
        })
        .transpose()?;
    let stop = Arc::new(AtomicBool::new(false));
    let trigger = Arc::new(AtomicBool::new(false));
    let repeated = args.repeat.is_some_and(|repeat| repeat != Repeat::Times(1));

    let signals = handle_signals(
        (attached.is_some() || repeated).then(|| Arc::clone(&stop)),
        Arc::clone(&stop),
        Arc::clone(&trigger),
    )?;

    let continuous = match &args.continuous {
        Some(directory) => {
            std::fs::create_dir_all(directory)
                .with_context(|| format!("creating {}", directory.display()))?;
            eprintln!(
                "microscope: writing a segment every {} s to {}, keeping {} s",
                config.record.segment.0.as_secs_f64(),
                directory.display(),
                config.record.keep.0.as_secs_f64()
            );
            Some((directory.as_path(), config.record.keep.0))
        }
        None => None,
    };

    let cut_writer = (options.cuts != Cuts::Whole).then(|| {
        CutWriter::spawn(
            continuous.map(|(dir, keep)| (dir.to_path_buf(), keep)),
            args.output.clone(),
        )
    });

    let mut save = |profile: Profile| {
        if let Some(writer) = &cut_writer {
            writer.send(profile);
        }
    };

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

    let (mut profile, code, run_count) = if let Some(pid) = attached {
        let attachment = microscope_engine::profiler::record_attached(pid, &options, &mut watch)?;
        (attachment.profile, 0, 1)
    } else {
        record_launched(args, &options, &debug_files, &mut watch, &stop, repeated)?
    };

    drop(cut_writer);
    if args.self_contained {
        let manifest = profile.bundle_portable_code(args.include_source);
        eprintln!(
            "microscope: bundled portable disassembly for {} module(s) ({} bytes; {} omitted; source text: {})",
            manifest.included.len(),
            manifest.total_code_bytes,
            manifest.omitted.len(),
            if manifest.source_text_included {
                format!(
                    "{} file(s), {} bytes",
                    manifest.source_files_included, manifest.total_source_bytes
                )
            } else {
                "omitted (pass --include-source to embed)".to_owned()
            }
        );
    }
    // Release recording signal handlers before opening an interactive terminal viewer.
    drop(signals);
    write_record_output(args, profile, &debug_files, continuous, run_count)?;
    Ok(code)
}

fn write_record_output(
    args: &RecordArgs,
    mut profile: Profile,
    debug_files: &microscope_engine::DebugFileOptions,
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

    report_losses(&profile);
    calls::brief(&profile, &mut std::io::stderr().lock())?;

    if args.report {
        let mut out = std::io::stdout().lock();
        let default_args = ReportArgs::default_for(args.output.clone());
        if profile.symbols_later() {
            symbolize_here_with(&mut profile, debug_files, &mut out)?;
        }
        let prepared =
            PreparedProfile::from_loaded(profile, None, &default_args, LoadOptions::ordinary())?;
        ordinary_report_prepared(&prepared, &default_args, &mut out)?;
    } else if let Some(visual_mode) = args.visual {
        let mut default_args = ReportArgs::default_for(args.output.clone());
        default_args.visual = Some(visual_mode);
        if profile.symbols_later() {
            let mut out = std::io::stdout().lock();
            symbolize_here_with(&mut profile, debug_files, &mut out)?;
        }
        let prepared =
            PreparedProfile::from_loaded(profile, None, &default_args, LoadOptions::full())?;
        let rendered = match visual_mode {
            VisualArg::Inline => super::visual::try_render_inline(&prepared, &default_args)?,
            VisualArg::Interactive => {
                super::visual::try_render_interactive(&prepared, &default_args)?
            }
        };
        if !rendered {
            let mut out = std::io::stdout().lock();
            ordinary_report_prepared(&prepared, &default_args, &mut out)?;
        }
    }

    Ok(())
}

fn format_exit_reason(status: std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("program exited with code {code}");
    }
    #[cfg(unix)]
    if let Some(sig) = std::os::unix::process::ExitStatusExt::signal(&status) {
        if let Some(name) = u64::try_from(sig)
            .ok()
            .and_then(microscope_engine::signal_name)
        {
            return format!("program killed by signal {sig} ({name})");
        }
        return format!("program killed by signal {sig}");
    }
    "program terminated abnormally".to_owned()
}

pub(super) fn repeat_early_stop_note(
    repeat: Option<Repeat>,
    run_count: u32,
    elapsed: Duration,
    status: std::process::ExitStatus,
) -> Option<String> {
    if status.success() {
        return None;
    }
    let reason = format_exit_reason(status);
    match repeat? {
        Repeat::Times(times) if run_count < times => Some(format!(
            "stopped after {run_count} of {times} runs: {reason}"
        )),
        Repeat::For(duration) if elapsed < duration => Some(format!(
            "stopped after {} ({:.3} s of {:.3} s): {reason}",
            plural(u64::from(run_count), "run"),
            elapsed.as_secs_f64(),
            duration.as_secs_f64(),
        )),
        Repeat::Times(_) | Repeat::For(_) => None,
    }
}

fn record_launched(
    args: &RecordArgs,
    options: &RecordOptions,
    debug_files: &microscope_engine::DebugFileOptions,
    watch: &mut Watch<'_>,
    stop: &AtomicBool,
    repeated: bool,
) -> Result<(Profile, i32, u32)> {
    let (program, arguments) = (args.command.split_first())
        .ok_or_else(|| anyhow::anyhow!("profile needs a program to record, or --attach"))?;
    let build_command = || {
        let mut command = Command::new(program);
        command.args(arguments);
        if let Some(cwd) = &args.cwd {
            command.current_dir(cwd);
        }
        for var in &args.env {
            command.env(&var.key, &var.value);
        }
        command
    };

    if !repeated {
        let recording =
            microscope_engine::profiler::record_watched(build_command(), options, watch)?;
        return Ok((recording.profile, exit_status_code(recording.status), 1));
    }

    // Defer symbolization until after all iterations are merged so DWARF debug
    // information is loaded once instead of N times.
    let mut run_options = options.clone();
    let defer_symbols = !options.symbols_later;
    if defer_symbols {
        run_options.symbols_later = true;
    }

    let started = std::time::Instant::now();
    let mut runs: Vec<(Profile, microscope_engine::profiler::RunMeta)> = Vec::new();
    let status = loop {
        let iter_started = std::time::Instant::now();
        let recording =
            microscope_engine::profiler::record_watched(build_command(), &run_options, watch)?;
        let wall_ns = u64::try_from(iter_started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let status = recording.status;
        let interrupted = stop.load(Ordering::Relaxed);
        #[cfg(unix)]
        let signal = std::os::unix::process::ExitStatusExt::signal(&status);
        #[cfg(not(unix))]
        let signal = None;
        runs.push((
            recording.profile,
            microscope_engine::profiler::RunMeta {
                wall_ns: Some(wall_ns),
                exit_code: status.code(),
                signal,
                interrupted,
            },
        ));
        if !status.success() || interrupted {
            break status;
        }
        let enough = match args.repeat {
            Some(Repeat::Times(times)) => runs.len() >= times as usize,
            Some(Repeat::For(duration)) => started.elapsed() >= duration,
            None => true,
        };
        if enough {
            break status;
        }
    };

    let run_count = u32::try_from(runs.len()).unwrap_or(u32::MAX);
    if !stop.load(Ordering::Relaxed)
        && let Some(note) =
            repeat_early_stop_note(args.repeat, run_count, started.elapsed(), status)
    {
        eprintln!("microscope: {note}");
    }
    let code = exit_status_code(status);
    let refs: Vec<(&Profile, microscope_engine::profiler::RunMeta)> =
        runs.iter().map(|(p, meta)| (p, *meta)).collect();
    let mut profile = Profile::merge_runs_with_meta(&refs).context("merging repeated runs")?;
    if defer_symbols {
        profile.symbolize(debug_files);
    }
    Ok((profile, code, run_count))
}

/// Writes `--window` (`SIGUSR2`) and `--continuous` segment snapshots on an
/// ordered background thread so zstd compression and disk I/O never stall the
/// profiler's perf/BPF ring-draining loop.
struct CutWriter {
    tx: Option<std::sync::mpsc::SyncSender<Profile>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl CutWriter {
    fn spawn(continuous: Option<(PathBuf, Duration)>, output: PathBuf) -> Self {
        let (tx, rx) = std::sync::mpsc::sync_channel::<Profile>(4);
        let worker = std::thread::Builder::new()
            .name("microscope-cut-writer".into())
            .spawn(move || {
                let mut saves = 0;
                while let Ok(profile) = rx.recv() {
                    let cont = continuous
                        .as_ref()
                        .map(|(dir, keep)| (dir.as_path(), *keep));
                    save_cut(&profile, cont, &output, &mut saves);
                }
            })
            .ok();
        Self {
            tx: worker.is_some().then_some(tx),
            worker,
        }
    }

    fn send(&self, profile: Profile) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(profile);
        }
    }
}

impl Drop for CutWriter {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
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
pub(super) fn should_show_ring_warning(profile: &Profile) -> bool {
    if profile.lost_samples() > 0 || profile.lost_records() > 0 {
        return true;
    }
    profile
        .setting("ring pages")
        .and_then(|pages| pages.parse::<usize>().ok())
        .is_none_or(|pages| pages < 64)
}

pub(super) fn report_losses(profile: &Profile) {
    if should_show_ring_warning(profile)
        && let Some(warning) = profile.setting("ring warning")
    {
        eprintln!("microscope: {warning}");
    }
    if let Some(dropped) = profile.dropped_samples() {
        eprintln!("microscope: {dropped}");
    }
    if let Some(warning) = throttle_warning(profile) {
        eprintln!("microscope: {warning}");
    }
    if let Some(warning) = interpreted_truncation_warning(interpreted_truncation_count(profile)) {
        eprintln!("microscope: {warning}");
    }
    if let Some(starved) = without_a_counter(profile, 0) {
        eprintln!("microscope: {starved}");
    } else if let Some(warning) = zero_samples_warning(profile) {
        eprintln!("microscope: {warning}");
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

pub(super) fn without_a_counter(profile: &Profile, event: u32) -> Option<&'static str> {
    (profile.sampled_share(event) == Some("0")).then_some(
        "the CPU had no counter free to sample with, so samples are missing; stop other \
         profilers or use --event cpu-clock",
    )
}

pub(super) fn zero_samples_warning(profile: &Profile) -> Option<&'static str> {
    if profile.samples() > 0 || without_a_counter(profile, 0).is_some() {
        return None;
    }
    if matches!(
        profile.setting("weight"),
        Some("executions" | "page faults" | "minor faults" | "major faults")
    ) {
        return None;
    }
    let used_cpu = profile.counted() > 0
        || [
            microscope_engine::profiler::pmu_keys::CYCLES,
            microscope_engine::profiler::pmu_keys::INSTRUCTIONS,
            microscope_engine::profiler::pmu_keys::TASK_CLOCK_NS,
        ]
        .into_iter()
        .any(|key| {
            profile
                .setting(key)
                .and_then(|value| value.parse::<u64>().ok())
                .is_some_and(|count| count > 0)
        });
    used_cpu.then_some(
        "warning: captured 0 samples even though the target used CPU; the program may have \
         run on CPUs outside microscope's CPU affinity (avoid wrapping with taskset, use \
         --cpu, or check counter contention / try --event cpu-clock)",
    )
}

#[expect(
    clippy::cast_precision_loss,
    reason = "seconds and percentages need no more precision than f64's"
)]
pub(super) fn behind(profile: &Profile) -> Option<String> {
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

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DurationParseError {
    #[error("{0} is not a duration, such as 250ms, 30s, 5m, or 24h")]
    InvalidFormat(String),
    #[error("{text}: {detail}")]
    OutOfRange { text: String, detail: String },
    #[error("{0} is no time: give a duration longer than 0")]
    Zero(String),
}

#[expect(
    clippy::cast_precision_loss,
    reason = "converting duration unit nanoseconds into floating-point seconds"
)]
pub fn duration(text: &str) -> Result<Duration, DurationParseError> {
    let split = text
        .find(|c: char| c.is_ascii_alphabetic())
        .unwrap_or(text.len());
    let (number, unit) = text.split_at(split);
    let scale = if unit.is_empty() {
        1.0
    } else if unit == "w" {
        return Err(DurationParseError::InvalidFormat(text.to_owned()));
    } else {
        let Some(ns) = crate::present::units::duration_unit_ns(unit) else {
            return Err(DurationParseError::InvalidFormat(text.to_owned()));
        };
        ns as f64 / 1e9
    };

    let number: f64 = number
        .parse()
        .map_err(|_| DurationParseError::InvalidFormat(text.to_owned()))?;
    Duration::try_from_secs_f64(number * scale).map_err(|error| DurationParseError::OutOfRange {
        text: text.to_owned(),
        detail: error.to_string(),
    })
}

pub(super) fn positive_duration(text: &str) -> Result<Duration, DurationParseError> {
    let duration = duration(text)?;
    if duration.is_zero() {
        return Err(DurationParseError::Zero(text.to_owned()));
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

/// RAII guard for the recording signal-listener thread; signals shutdown and
/// joins the thread when dropped so neither the thread nor its Tokio runtime
/// outlives the recording session.
pub(super) struct SignalGuard {
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

pub(super) fn handle_signals(
    interrupt_stop: Option<Arc<AtomicBool>>,
    terminate_stop: Arc<AtomicBool>,
    trigger: Arc<AtomicBool>,
) -> Result<SignalGuard> {
    use tokio::signal::unix::{SignalKind, signal};
    let (installed, ready) = std::sync::mpsc::channel();
    let (shutdown_tx, mut shutdown_rx) = tokio::sync::oneshot::channel();
    let handle = std::thread::Builder::new()
        .name("microscope-record-signals".to_owned())
        .spawn(move || {
            let handled = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()
                .and_then(|runtime| {
                    let signals = runtime.block_on(async {
                        Ok::<_, std::io::Error>((
                            signal(SignalKind::interrupt())?,
                            signal(SignalKind::terminate())?,
                            signal(SignalKind::user_defined2())?,
                        ))
                    })?;
                    Ok((runtime, signals))
                });

            let (runtime, (mut interrupts, mut terminates, mut triggers)) = match handled {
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
                        _ = &mut shutdown_rx => break,
                        Some(()) = interrupts.recv() => {
                            if let Some(stop) = &interrupt_stop {
                                stop.store(true, Ordering::Relaxed);
                            }
                        }
                        Some(()) = terminates.recv() => {
                            terminate_stop.store(true, Ordering::Relaxed);
                        }
                        Some(()) = triggers.recv() => trigger.store(true, Ordering::Relaxed),
                        else => break,
                    }
                }
            });
        })
        .context("spawning signal handler thread")?;

    let guard = SignalGuard {
        shutdown: Some(shutdown_tx),
        handle: Some(handle),
    };
    ready
        .recv()
        .context("starting a signal handler")?
        .context("handling signals")?;
    Ok(guard)
}

#[cfg(test)]
mod signal_tests {
    use super::*;

    #[test]
    fn handle_signals_shuts_down_and_joins_cleanly_on_drop() {
        let stop = Arc::new(AtomicBool::new(false));
        let trigger = Arc::new(AtomicBool::new(false));
        let mut guard = handle_signals(Some(Arc::clone(&stop)), Arc::clone(&stop), trigger)
            .expect("signal handler starts");
        let handle = guard.handle.take().expect("thread handle present");
        let tx = guard.shutdown.take().expect("shutdown sender present");
        tx.send(()).expect("shutdown receiver alive");
        handle.join().expect("signal thread exits cleanly");
    }
}
