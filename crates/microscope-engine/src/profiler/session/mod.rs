//! Orchestrates live recording sessions (launched, single-PID, and multi-PID),
//! wiring together `perf`, optional BPF interpreter walkers, in-process probe
//! collection, and syscall tracing.

use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::budget::Budget;
use super::calls::{self, Calls};
use super::collector::ProbeSelection;
use super::interpreted::{Layout, Walked};
use super::record::{self, Sites};
use super::{
    Cuts, DEEP_STACK_COPY, Profile, RecordError, RecordOptions, SMALL_STACK_COPY, SampleSource,
    StackCopy, Stopping, Walk,
};

use super::syscall_trace::{SyscallEngine, SyscallLevel, SyscallTrace, Traced};
use crate::backend::bpf::sampler::{Sampler, SamplerError, Thin};
use crate::backend::perf;
use crate::capture::records::AccountKind;
use crate::model::Pid;

#[derive(Debug)]
pub struct Recording {
    pub profile: Profile,
    pub status: ExitStatus,
}

#[derive(Debug)]
pub struct Attachment {
    pub profile: Profile,

    pub exited: bool,
}

pub fn record(command: Command, options: &RecordOptions) -> Result<Recording, RecordError> {
    let stop = AtomicBool::new(false);
    record_watched(
        command,
        options,
        &mut Watch {
            every: Duration::MAX,
            publish: &mut |_| {},
            stop: &stop,
            save: None,
        },
    )
}

pub struct Watch<'a> {
    pub every: Duration,

    pub publish: &'a mut dyn FnMut(Profile),

    pub stop: &'a AtomicBool,

    pub save: Option<Save<'a>>,
}

pub struct Save<'a> {
    pub trigger: &'a AtomicBool,
    pub to: &'a mut dyn FnMut(Profile),
}

fn register_perf_events(
    processor: &mut record::Processor,
    events: &perf::Events,
    options: &RecordOptions,
) {
    processor.register_event_ids(events.event_ids());
    processor.register_raw_ids(events.raw_ids());
    record_precisions(processor.builder(), events.precisions());
    if !events.raw_ids().is_empty() {
        let stall_index = u32::try_from(1 + options.extra_events.len()).unwrap_or(u32::MAX);
        processor.set_ibs_stalls_event(stall_index);
        processor.builder().setting(
            &format!("precision {stall_index}"),
            perf::SamplingPrecision::AmdIbs.as_setting(),
        );
    }
}

fn record_precisions(
    builder: &mut crate::capture::CaptureBuilder,
    precisions: &[perf::SamplingPrecision],
) {
    for (index, precision) in precisions.iter().enumerate() {
        if index == 0 {
            builder.setting("precision", precision.as_setting());
        } else {
            builder.setting(&format!("precision {index}"), precision.as_setting());
        }
    }
}

struct JitDumpDir {
    path: PathBuf,
}

impl JitDumpDir {
    fn create() -> Option<Self> {
        use std::os::unix::fs::DirBuilderExt as _;
        use std::sync::atomic::{AtomicU64, Ordering};

        static NEXT_ID: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        let seq = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("microscope-jitdump-{pid}-{seq}"));
        std::fs::DirBuilder::new().mode(0o700).create(&path).ok()?;
        Some(Self { path })
    }
}

impl Drop for JitDumpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn is_jsc_program_name(program: &std::ffi::OsStr) -> bool {
    let Some(name) = Path::new(program).file_name().and_then(|s| s.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower == "bun"
        || lower == "bunx"
        || lower == "jsc"
        || lower.starts_with("bun-")
        || lower.starts_with("jsc-")
}

fn is_jsc_command(command: &Command) -> bool {
    if is_jsc_program_name(command.get_program()) {
        return true;
    }
    let Some(wrapper) = Path::new(command.get_program())
        .file_name()
        .and_then(|s| s.to_str())
    else {
        return false;
    };
    if !matches!(
        wrapper,
        "taskset" | "env" | "nice" | "ionice" | "numactl" | "timeout" | "stdbuf" | "chrt"
    ) {
        return false;
    }
    command.get_args().any(is_jsc_program_name)
}

fn command_or_env_has(command: &Command, key: &str) -> bool {
    let key_os = std::ffi::OsStr::new(key);
    for (k, v) in command.get_envs() {
        if k == key_os {
            return v.is_some();
        }
    }
    std::env::var_os(key_os).is_some()
}

fn ready(
    command: &mut Command,
    options: &RecordOptions,
    processor: &mut record::Processor,
) -> Option<JitDumpDir> {
    if options.probes == ProbeSelection::All {
        command.env(
            microscope_probes::abi::RECORDER,
            std::process::id().to_string(),
        );
    }

    let arguments = std::iter::once(command.get_program()).chain(command.get_args());
    processor
        .builder()
        .setting(super::ARGUMENTS, &super::encode_arguments(arguments));

    let jsc_env_keys = [
        "BUN_JSC_useJITDump",
        "JSC_useJITDump",
        "BUN_JSC_jitDumpDirectory",
        "JSC_jitDumpDirectory",
    ];
    if is_jsc_command(command)
        && !jsc_env_keys
            .iter()
            .any(|key| command_or_env_has(command, key))
        && let Some(dir) = JitDumpDir::create()
    {
        command
            .env("BUN_JSC_useJITDump", "1")
            .env("BUN_JSC_jitDumpDirectory", &dir.path)
            .env("JSC_useJITDump", "1")
            .env("JSC_jitDumpDirectory", &dir.path);
        return Some(dir);
    }

    None
}

#[expect(
    clippy::too_many_lines,
    reason = "launching, attaching the samplers, and recording happen in order"
)]
pub fn record_watched(
    mut command: Command,
    options: &RecordOptions,
    watch: &mut Watch<'_>,
) -> Result<Recording, RecordError> {
    let _span = crate::span!("record");
    let mut options = resolved(options)?;
    let program = PathBuf::from(command.get_program());
    let (source, breakpoint) =
        perf_source(&program, &options.source, None, options.function_period)?;

    let watched = watch.every != Duration::MAX;
    let mut processor = processor(&options, breakpoint, !watched);
    let _jitdump_dir = ready(&mut command, &options, &mut processor);
    let (stack_bytes, stack_copy) = stack_copy(&mut processor, &program, None, options.stack);
    let events = build_event_options(source, &options, stack_bytes, &mut processor);
    let launch = launch_options(&options, breakpoint.is_some());

    let mut syscalls = None;
    let mut walker = None;
    let mut unwalked = None;
    let mut thin = None;
    let mut refused = None;
    let mut pmu = perf::PmuCounters::default();
    let exclude_kernel = !options.kernel_stacks;
    let topdown = options.topdown;
    let launched = perf::launch(command, &events, &launch, |pid, events| {
        register_perf_events(&mut processor, events, &options);
        pmu = perf::PmuCounters::open_opportunistic(pid, true, exclude_kernel, topdown);
        let initial_go_layout = which(&program)
            .and_then(|path| std::fs::canonicalize(path).ok())
            .and_then(|path| processor.program_go_layout(&path));
        match Walker::beside(events, &mut processor, &options, &mut unwalked) {
            Ok(attached) => {
                walker = attached.map(|mut attached| {
                    attached.lay_out_before(&mut processor, pid, &program, initial_go_layout);
                    attached
                });
            }
            Err(error) => {
                let why = error.to_string();
                refused = Some(error);
                return Err(why);
            }
        }

        thin = thinned(walker.as_mut(), events, &options);
        // `--syscalls sampled` reads `/proc/<pid>/task/<tid>/syscall` live without a pre-exec
        // hook; starting it while the child is still held in `in_child` would sample and unwind
        // `microscope` itself before `execve`. Start it right after `executed.recv()` instead.
        if options.syscalls.engine != SyscallEngine::Proc {
            syscalls = SyscallTrace::beside(
                Traced::Held(pid),
                &options,
                stack_bytes,
                watched,
                initial_go_layout,
            )?;
        }

        Ok(())
    });

    if let Some(error) = refused {
        return Err(error.into());
    }

    let perf::Launched {
        pid,
        mut events,
        exit,
        killer,
        executed,
        gate,
    } = launched?;
    apply_queue_limit(&mut events, &options);
    if let Some(why) = unwalked {
        options.walk = Walk::Unable(why);
    }
    let options = &options;
    processor.root_pid(Pid::new(pid));

    settings(
        &mut processor,
        options,
        &program,
        pid,
        events.pages(),
        stack_bytes,
        stack_copy,
    );

    let mut proc_syscalls_err = None;
    events.read_while(|| {
        let Ok(()) = gate.open() else { return };
        let started: Vec<u32> = executed.recv().is_ok().then_some(pid).into_iter().collect();
        if options.syscalls.engine == SyscallEngine::Proc && !started.is_empty() {
            match SyscallTrace::beside(Traced::Running(pid), options, stack_bytes, watched, None) {
                Ok(started_trace) => syscalls = started_trace,
                Err(error) => {
                    proc_syscalls_err = Some(error);
                    killer.kill();
                    return;
                }
            }
        }
        drive(
            &mut processor,
            &events,
            watch,
            options,
            &started,
            syscalls.as_ref(),
            walker.as_mut(),
            thin.take(),
            killer.as_fd(),
            || {
                record!("record: stopping, killing {pid}");
                killer.kill();
                false
            },
        );
    });
    processor.collection_cpu(events.reader_cpu());

    let status = exit
        .join()
        .unwrap_or_else(|_| Err(std::io::Error::other("the program's waiter panicked")))
        .map_err(RecordError::Start)?;
    if let Some(error) = proc_syscalls_err {
        return Err(RecordError::Syscalls(error));
    }
    record!("record: the program ended: {status}");
    processor.exited(Pid::new(pid));
    record_pmu_counts(processor.builder(), &pmu.read());
    let capture = finalize_capture(processor, syscalls)?;

    let profile = Profile::from_capture(capture);
    if let Some(calls) = breakpoint {
        profile.check_bias(&program, calls.bias)?;
    }

    Ok(Recording { profile, status })
}

fn build_event_options(
    source: perf::Source,
    options: &RecordOptions,
    stack_bytes: u32,
    processor: &mut record::Processor,
) -> perf::EventOptions {
    if let perf::Source::Breakpoint { period, .. } = source
        && period > 1
    {
        processor.fixed_period(period);
    }
    perf::EventOptions {
        source,
        extra_sources: extra_perf_sources(options),
        stack_bytes,
        kernel: options.kernel_stacks,
        ring_pages: options.ring_pages,
        switches: options.off_cpu,
    }
}

fn finalize_capture(
    processor: record::Processor,
    syscalls: Option<SyscallTrace>,
) -> Result<crate::capture::Capture, RecordError> {
    let mut capture = processor.finish();
    if let Some(syscalls) = syscalls {
        capture = syscalls.merge(&capture).map_err(RecordError::Syscalls)?;
    }
    Ok(capture)
}

fn launch_options(options: &RecordOptions, fixed: bool) -> perf::LaunchOptions {
    let ptraced = options.syscalls.engine == SyscallEngine::Ptrace
        && options.syscalls.level != SyscallLevel::Off;
    perf::LaunchOptions {
        no_address_randomization: fixed,
        filter: ptraced.then(|| {
            crate::backend::syscall_engines::seccomp::filter_with_fd(
                &options.syscalls.traced(),
                options.syscalls.single_fd(),
            )
        }),
        cpus: options.cpus.clone(),
    }
}

pub fn record_attached(
    pid: u32,
    options: &RecordOptions,
    watch: &mut Watch<'_>,
) -> Result<Attachment, RecordError> {
    let _span = crate::span!("record attached");
    run_attached(&[pid], AttachMode::Single, options, watch)
}

pub fn record_attached_many(
    pids: &[u32],
    options: &RecordOptions,
    watch: &mut Watch<'_>,
) -> Result<Attachment, RecordError> {
    let _span = crate::span!("record attached many");
    run_attached(
        pids,
        AttachMode::Many {
            follow_descendants: true,
        },
        options,
        watch,
    )
}

pub fn record_attached_many_exact(
    pids: &[u32],
    options: &RecordOptions,
    watch: &mut Watch<'_>,
) -> Result<Attachment, RecordError> {
    let _span = crate::span!("record attached many");
    run_attached(
        pids,
        AttachMode::Many {
            follow_descendants: false,
        },
        options,
        watch,
    )
}

#[derive(Clone, Copy)]
enum AttachMode {
    Single,
    Many { follow_descendants: bool },
}

impl AttachMode {
    const fn follow_descendants(self) -> bool {
        match self {
            Self::Single => true,
            Self::Many { follow_descendants } => follow_descendants,
        }
    }
}

enum AttachedSource {
    Single(perf::Attached),
    Many(perf::AttachedMany),
}

impl AttachedSource {
    const fn events(&self) -> &perf::Events {
        match self {
            Self::Single(attached) => &attached.events,
            Self::Many(attached) => &attached.events,
        }
    }

    const fn events_mut(&mut self) -> &mut perf::Events {
        match self {
            Self::Single(attached) => &mut attached.events,
            Self::Many(attached) => &mut attached.events,
        }
    }

    fn wake_fd(&self) -> BorrowedFd<'_> {
        match self {
            Self::Single(attached) => attached.process.as_fd(),
            Self::Many(attached) => attached.wake.as_fd(),
        }
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "shared attach driver for single-PID and multi-PID recording under one CPU budget"
)]
fn run_attached(
    pids: &[u32],
    mode: AttachMode,
    options: &RecordOptions,
    watch: &mut Watch<'_>,
) -> Result<Attachment, RecordError> {
    let Some(&lead_pid) = pids.first() else {
        return Err(
            perf::OpenError::NoProcess(std::io::Error::from_raw_os_error(nix::libc::ESRCH)).into(),
        );
    };
    let follow_descendants = mode.follow_descendants();
    let mut options = resolved(options)?;
    let (program, source, breakpoint) = attached_perf_source(lead_pid, &options)?;
    let watched = watch.every != Duration::MAX;
    let mut processor = processor(&options, breakpoint, !watched);
    if !follow_descendants {
        processor.restrict_pids(pids.iter().copied().map(Pid::new).collect());
    }

    let (stack_bytes, stack_copy_desc) = match mode {
        AttachMode::Single => stack_copy(&mut processor, &program, Some(lead_pid), options.stack),
        AttachMode::Many { .. } => {
            let mut stack_bytes = SMALL_STACK_COPY;
            let mut desc = String::new();
            for &pid in pids {
                let exe = PathBuf::from(format!("/proc/{pid}/exe"));
                let (bytes, this_desc) = stack_copy(&mut processor, &exe, Some(pid), options.stack);
                if bytes >= stack_bytes {
                    stack_bytes = bytes;
                    desc = this_desc;
                }
            }
            (stack_bytes, desc)
        }
    };
    let events_cfg = build_event_options(source, &options, stack_bytes, &mut processor);
    let held = options.kernel_stacks || options.walk.tried();

    let mut attached = match mode {
        AttachMode::Single => AttachedSource::Single(perf::attach(
            lead_pid,
            &events_cfg,
            options.max_events,
            held,
        )?),
        AttachMode::Many { follow_descendants } => AttachedSource::Many(perf::attach_many(
            pids,
            follow_descendants,
            &events_cfg,
            options.max_events,
            held,
        )?),
    };
    register_perf_events(&mut processor, attached.events(), &options);
    apply_queue_limit(attached.events_mut(), &options);

    let pmu = matches!(mode, AttachMode::Single).then(|| {
        perf::PmuCounters::open_for_process(lead_pid, !options.kernel_stacks, options.topdown)
    });
    let mut unwalked = None;
    let mut walker = Walker::beside(attached.events(), &mut processor, &options, &mut unwalked)?;
    if let Some(why) = unwalked {
        options.walk = Walk::Unable(why);
    }
    let options = &options;
    let mut thin = thinned(walker.as_mut(), attached.events(), options);

    let traced = match mode {
        AttachMode::Single => Traced::Running(lead_pid),
        AttachMode::Many { follow_descendants } => Traced::RunningMany {
            pids: pids.to_vec(),
            follow: follow_descendants,
        },
    };
    let syscalls = SyscallTrace::beside(traced, options, stack_bytes, watched, None)
        .map_err(RecordError::Syscalls)?;

    let now = monotonic();
    let mut attached_pids = std::collections::BTreeSet::new();
    for &pid in pids {
        if attached_pids.insert(pid) {
            processor.attached(Pid::new(pid), now);
        }
        if follow_descendants {
            for desc in perf::descendants(pid) {
                if attached_pids.insert(desc) {
                    processor.attached(Pid::new(desc), now);
                }
            }
        }
    }
    let name = std::fs::read_link(&program).unwrap_or(program);
    let pages = attached.events().pages();
    settings(
        &mut processor,
        options,
        &name,
        lead_pid,
        pages,
        stack_bytes,
        stack_copy_desc,
    );
    if let Some(walker) = &mut walker {
        walker.refresh(&mut processor);
    }
    if held {
        attached.events().start();
    }

    let mut stopped = false;
    let wake_fd = attached.wake_fd();
    let events = attached.events();
    events.read_while(|| {
        drive(
            &mut processor,
            events,
            watch,
            options,
            pids,
            syscalls.as_ref(),
            walker.as_mut(),
            thin.take(),
            wake_fd,
            || {
                record!("record: stopping, detaching from {pids:?}");
                stopped = true;
                true
            },
        );
    });
    processor.collection_cpu(events.reader_cpu());
    if let Some(pmu) = &pmu {
        pmu.disable();
    }

    record!("record: detached from {pids:?}, stopped {stopped}");
    if !stopped {
        for &pid in pids {
            processor.exited(Pid::new(pid));
        }
    }
    if let Some(pmu) = &pmu {
        record_pmu_counts(processor.builder(), &pmu.read());
    }

    let capture = finalize_capture(processor, syscalls)?;
    Ok(Attachment {
        profile: Profile::from_capture(capture),
        exited: !stopped,
    })
}

/// Shares the walker's BPF thinning filter when present (`perf` allows only one
/// BPF program per event fd), or attaches a standalone `Thin` program.
fn thinned(
    walker: Option<&mut Walker>,
    events: &perf::Events,
    options: &RecordOptions,
) -> Option<Thin> {
    if let Some(walker) = walker {
        return walker.sampler.thin();
    }

    options.budget?;
    match Thin::load(events) {
        Ok(thin) => Some(thin),
        Err(error) => {
            record!("record: budget: sampling pauses instead of keeping a share: {error}");
            drop(error);
            None
        }
    }
}

const EARLY_DRAINS: Duration = Duration::from_millis(250);

const WALK_REFRESH: Duration = Duration::from_millis(20);

const WALK_RECHECK: Duration = Duration::from_secs(1);

/// Manages the BPF interpreter stack walker (Python and V8). Binary layouts are
/// pushed once; per-thread TLS and isolate pointers refresh with exponential
/// backoff (`WALK_REFRESH`..`WALK_RECHECK`) while the thread set is quiet.
struct Walker {
    sampler: Sampler,
    next: std::time::Instant,

    every: Duration,
    changes: u64,
    #[expect(
        clippy::type_complexity,
        reason = "each process's pid, program, and threads"
    )]
    told: Vec<(u32, u64, Vec<(u32, u64, u64)>)>,

    laid_out: std::collections::BTreeMap<u32, u64>,
    refused: std::collections::BTreeSet<u32>,

    troubled: std::collections::BTreeSet<u32>,
}

impl From<SamplerError> for RecordError {
    fn from(error: SamplerError) -> Self {
        Self::Python(error.to_string())
    }
}

impl Walker {
    fn beside(
        events: &perf::Events,
        processor: &mut record::Processor,
        options: &RecordOptions,
        unwalked: &mut Option<String>,
    ) -> Result<Option<Self>, SamplerError> {
        if !options.kernel_stacks && !options.walk.tried() {
            return Ok(None);
        }

        match Self::attach(events, processor, options.kernel_stacks) {
            Ok(walker) => Ok(Some(walker)),
            Err(error) if !options.kernel_stacks && options.walk == Walk::IfAble => {
                *unwalked = Some(error.to_string());
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn attach(
        events: &perf::Events,
        processor: &mut record::Processor,
        kernel: bool,
    ) -> Result<Self, SamplerError> {
        let _span = crate::span!("record bpf load");
        let (sampler, outputs) = Sampler::load(events, kernel)?;
        processor.interpret(outputs);
        Ok(Self {
            sampler,
            next: std::time::Instant::now(),
            every: WALK_REFRESH,
            changes: 0,
            told: Vec::new(),
            laid_out: std::collections::BTreeMap::new(),
            refused: std::collections::BTreeSet::new(),
            troubled: std::collections::BTreeSet::new(),
        })
    }

    fn refresh_early(&mut self, processor: &mut record::Processor) {
        for walked in processor.walked_early() {
            if !self.laid_out.contains_key(&walked.pid) {
                self.lay_out(processor, &walked);
            }
        }
    }

    fn refresh(&mut self, processor: &mut record::Processor) {
        self.refresh_early(processor);

        let now = std::time::Instant::now();
        let changes = processor.thread_changes();
        if changes != self.changes {
            self.changes = changes;
            self.every = WALK_REFRESH;
            self.next = self.next.min(now + WALK_REFRESH);
        }
        if now < self.next {
            return;
        }

        let walked = processor.walked();
        let told: Vec<_> = walked
            .iter()
            .map(|walked| (walked.pid, walked.program, walked.threads.clone()))
            .collect();
        self.every = if told == self.told {
            (self.every * 2).min(WALK_RECHECK)
        } else {
            WALK_REFRESH
        };
        self.told = told;
        self.next = now + self.every;
        let sampler = &mut self.sampler;
        self.laid_out.retain(|pid, program| {
            let fits = walked
                .iter()
                .any(|walked| walked.pid == *pid && walked.program == *program);
            if !fits {
                sampler.forget(*pid);
            }

            fits
        });

        for walked in walked {
            if !self.laid_out.contains_key(&walked.pid) && !self.lay_out(processor, &walked) {
                continue;
            }

            let failed = self
                .sampler
                .set_threads(walked.pid, &walked.threads)
                .err()
                .map(|error| error.to_string());
            if let Some(problem) = failed.or_else(|| walked.gaps.first().map(ToString::to_string))
                && self.troubled.insert(walked.pid)
            {
                let what = match walked.layout {
                    Ok(Layout::V8(_)) => format!("node {} isolates", walked.pid),
                    _ => format!("python {} threads", walked.pid),
                };
                processor.builder().setting(&what, &problem);
            }
        }
    }

    /// Pushes the `V8` or `Go` struct layout to BPF before the launched process
    /// runs so samples taken before the first `mmap` drain can still be walked.
    fn lay_out_before(
        &mut self,
        processor: &mut record::Processor,
        pid: u32,
        program: &Path,
        go_layout: Option<crate::backend::bpf::sampler::RawGoLayout>,
    ) {
        let canonical = which(program).and_then(|path| std::fs::canonicalize(path).ok());
        if let Some(path) = &canonical {
            processor.warm_early_runtime(path);
        }
        let result = if let Some(path) = &canonical
            && let Some(layout) = processor.program_v8_layout(path)
        {
            self.sampler.set_v8_layout(pid, &layout)
        } else if let Some(layout) = go_layout {
            self.sampler.set_go_layout(pid, &layout)
        } else {
            return;
        };
        match result {
            Ok(()) => {}
            #[cfg_attr(
                not(debug_assertions),
                expect(unused_variables, reason = "only recorded")
            )]
            Err(error) => record!("walker: {pid}'s layout before it runs was refused: {error}"),
        }
    }

    fn lay_out(&mut self, processor: &mut record::Processor, walked: &Walked) -> bool {
        let set = walked.layout.clone().and_then(|layout| {
            match layout {
                Layout::Python(layout) => self.sampler.set_layout(walked.pid, &layout),
                Layout::V8(layout) => self.sampler.set_v8_layout(walked.pid, &layout),
                Layout::Go(layout) => self.sampler.set_go_layout(walked.pid, &layout),
            }
            .map_err(|error| error.to_string())
        });
        match set {
            Ok(()) => {
                self.laid_out.insert(walked.pid, walked.program);
                true
            }
            Err(why) => {
                if self.refused.insert(walked.pid) {
                    processor.builder().setting(
                        &format!("python {}", walked.pid),
                        &format!("not read: {why}"),
                    );
                }

                false
            }
        }
    }

    fn finish(&self, processor: &mut record::Processor) {
        let builder = processor.builder();
        match self.sampler.lost() {
            Ok(lost) => {
                let had = builder.account(AccountKind::InterpretedLost as u32);
                builder.count(
                    AccountKind::InterpretedLost as u32,
                    lost.saturating_sub(had),
                );
            }
            Err(error) => builder.setting("python lost records", &format!("not counted: {error}")),
        }
    }
}

fn processor(
    options: &RecordOptions,
    breakpoint: Option<Calls>,
    defer_debug: bool,
) -> record::Processor {
    let search = crate::debug_info::DebugFileSearch::new(&crate::DebugFileOptions {
        directories: options.debug_directories.clone(),
        ..crate::DebugFileOptions::default()
    });
    let mut processor = record::Processor::new(search, options.max_frames);
    processor.set_kernel_stacks(options.kernel_stacks);
    if let SampleSource::Event { event, rate, .. } = &options.source
        && event.unit() != "nanoseconds"
    {
        let hz = u64::from((*rate).max(1));
        processor.set_label_period_ns(Some(1_000_000_000 / hz));
    }
    processor.cuts(options.cuts);
    if defer_debug
        && options.snapshots.is_none()
        && !options.walk.tried()
        && options.cuts == Cuts::Whole
    {
        processor.defer_debug_information();
    }
    if options.symbols_later {
        processor.symbols_later();
    }

    if let Some(calls) = breakpoint
        && let Some(branch) = calls.repeats_when
    {
        processor.repeats_when(calls.loaded().get(), branch);
        processor
            .builder()
            .setting("function retries", "Go stack checks");
    }

    processor
}

fn record_event_names(
    builder: &mut crate::capture::CaptureBuilder,
    options: &RecordOptions,
    has_ibs_stalls: bool,
) {
    if options.extra_events.is_empty() && !has_ibs_stalls {
        return;
    }
    let primary = match &options.source {
        SampleSource::Clock { .. } => "cpu-clock",
        SampleSource::Event { event, .. } => event.name(),
        SampleSource::Function { .. } => "function",
    };
    let mut names = vec![primary];
    names.extend(options.extra_events.iter().map(|ev| ev.name()));
    if has_ibs_stalls {
        names.push(super::IBS_STALLS_EVENT);
    }
    builder.setting("events", &names.join(","));
}

fn settings(
    processor: &mut record::Processor,
    options: &RecordOptions,
    program: &Path,
    pid: u32,
    ring_pages: usize,
    stack_bytes: u32,
    stack_copy: String,
) {
    processor.copies_stacks_of(stack_bytes);
    let has_ibs_stalls = processor.has_ibs_stalls_event();
    let builder = processor.builder();
    if let SampleSource::Function { .. } = options.source {
        builder.setting("function stacks", "sampled");
    }

    for (key, value) in options.syscalls.settings() {
        builder.setting(key, &value);
    }
    record_event_names(builder, options, has_ibs_stalls);
    if let (Some(budget), SampleSource::Clock { .. }) = (options.budget, &options.source)
        && let Some(why) = Thin::unavailable()
    {
        builder.setting(
            "budget warning",
            &format!(
                "{why}, so the {:.2}% CPU budget is enforced dynamically via sampling duty-cycling at {}",
                budget.cpu * 100.0,
                options.source
            ),
        );
    }
    if ring_pages < options.ring_pages.next_power_of_two() {
        builder.setting(
            "ring warning",
            &format!(
                "perf rings shrank from {} to {ring_pages} pages per CPU ({} KiB); raise ulimit -l or kernel.perf_event_mlock_kb, or pin single-threaded targets with --cpu",
                options.ring_pages.next_power_of_two(),
                ring_pages * perf::sys::page_size() / 1024,
            ),
        );
    }

    if let Some(cpus) = &options.cpus {
        builder.setting("cpus", &cpus.to_string());
    }
    if let Some(reason) = &options.cycles_fallback_reason {
        builder.setting(super::pmu_keys::CYCLES_FALLBACK, reason);
    }

    for (key, value) in [
        ("program", program.to_string_lossy().into_owned()),
        ("pid", pid.to_string()),
        ("ring pages", ring_pages.to_string()),
        ("requested ring pages", options.ring_pages.to_string()),
        (
            "kernel stacks",
            if options.kernel_stacks { "on" } else { "off" }.into(),
        ),
        ("source", options.source.to_string()),
        ("recorder", microscope_debuginfo::SOURCES_DIGEST.to_owned()),
        ("weight", options.source.unit().to_owned()),
        ("stack bytes", stack_bytes.to_string()),
        ("stack copy", stack_copy),
        ("off-CPU", if options.off_cpu { "on" } else { "off" }.into()),
        (
            "window",
            match options.cuts {
                Cuts::Window(window) => format!("the last {:.3} s", window.as_secs_f64()),
                Cuts::Whole | Cuts::Segments(_) => "all".into(),
            },
        ),
        (
            "segments",
            match options.cuts {
                Cuts::Segments(every) => format!("every {:.3} s", every.as_secs_f64()),
                Cuts::Whole | Cuts::Window(_) => "off".into(),
            },
        ),
        (
            "snapshots",
            options.snapshots.map_or_else(
                || "off".into(),
                |every| {
                    let how = if options.snapshots_stop() {
                        "stopping the program"
                    } else {
                        "as the program runs"
                    };

                    format!("every {:.3} s, {how}", every.as_secs_f64())
                },
            ),
        ),
        ("interpreted frames", interpreted_frames(options, program)),
        ("probes", options.probes.to_string()),
        (
            "budget",
            options.budget.map_or_else(
                || "none".into(),
                |budget| format!("{}% of a CPU", budget.cpu * 100.0),
            ),
        ),
    ] {
        builder.setting(key, &value);
    }
}

#[must_use]
pub fn affordable_rate(budget: Budget) -> Option<u32> {
    Thin::unavailable()?;
    let cpus = perf::online_cpus().map_or(1, |cpus| cpus.len());
    Some(super::budget::unfiltered_rate(budget, cpus))
}

fn interpreted_frames(options: &RecordOptions, program: &Path) -> String {
    match &options.walk {
        Walk::IfAble | Walk::Always => "walked with BPF at each sample".into(),
        Walk::Never => "off".into(),
        Walk::Unable(why) => {
            let runtime = which(program).and_then(|path| crate::backend::program_runtime(&path));
            if matches!(runtime, Some("python" | "node")) {
                format!("not walked: {why}")
            } else {
                "off".into()
            }
        }
    }
}

/// Advisory note emitted while resolving recording options.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecordNote {
    /// Default unprivileged recording turned syscalls off without BPF privileges.
    SyscallsUnavailable {
        why: String,
        needs_capabilities: bool,
    },
    /// Syscalls could not run alongside stopping snapshots without BPF privileges.
    SyscallsBesideSnapshots { why: String },
    /// Syscalls fell back to ptrace because `--allow-stopping` was enabled.
    SyscallsPtrace { why: String },
    /// Opportunistic hardware `cycles` fell back to software `cpu-clock`.
    CyclesFallback { why: String },
}

impl RecordNote {
    #[must_use]
    pub const fn is_unprivileged_default_fallback(&self) -> bool {
        matches!(self, Self::SyscallsUnavailable { .. })
    }
}

impl std::fmt::Display for RecordNote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SyscallsUnavailable {
                why,
                needs_capabilities: true,
            } => write!(
                f,
                "system calls not recorded ({why}); run `{}` or use --allow-stopping or --syscalls off",
                crate::backend::syscall_engines::bpf::setcap_command()
            ),
            Self::SyscallsUnavailable {
                why,
                needs_capabilities: false,
            } => write!(
                f,
                "system calls not recorded ({why}); use --allow-stopping or --syscalls off"
            ),
            Self::SyscallsBesideSnapshots { why } => write!(
                f,
                "system calls not recorded ({why}); use --syscalls off to silence"
            ),
            Self::SyscallsPtrace { why } => write!(
                f,
                "system calls are traced with ptrace, which stops the program at each call: {why}"
            ),
            Self::CyclesFallback { why } => f.write_str(why),
        }
    }
}

impl RecordOptions {
    pub fn resolve(&mut self) -> Result<Vec<RecordNote>, RecordError> {
        let mut notes = Vec::new();
        let untraceable = self.snapshots_stop()
            && !matches!(
                self.syscalls.level,
                SyscallLevel::Off | SyscallLevel::Sampled
            )
            && crate::backend::syscall_engines::bpf::Probe::read()
                .missing()
                .is_some();
        if untraceable {
            let why = BESIDE_SNAPSHOTS;
            if self.syscalls.asked {
                return Err(RecordError::Syscalls(format!(
                    "system calls need the BPF engine here: {why}; drop --snapshots or --syscalls"
                )));
            }
            self.syscalls.level = SyscallLevel::Off;
            self.syscalls.unavailable = Some(why.to_owned());
            notes.push(RecordNote::SyscallsBesideSnapshots {
                why: why.to_owned(),
            });
        } else if let Some(note) = self
            .syscalls
            .resolve(self.stopping)
            .map_err(RecordError::Syscalls)?
        {
            notes.push(note);
        }

        if self.walk == Walk::IfAble
            && !self.kernel_stacks
            && let Some(why) = crate::backend::bpf::sampler::unwalkable()
        {
            self.walk = Walk::Unable(why);
        }

        let first_cpu = self
            .cpus
            .as_ref()
            .and_then(|cpus| cpus.as_slice().first().copied());
        if let Some(note) = self
            .resolve_cycles_fallback_with(|kernel| perf::probe_hardware_cycles(kernel, first_cpu))
        {
            notes.push(note);
        }

        Ok(notes)
    }

    pub(crate) fn resolve_cycles_fallback_with<F>(&mut self, probe: F) -> Option<RecordNote>
    where
        F: FnOnce(bool) -> std::io::Result<perf::SamplingPrecision>,
    {
        if !self.fallback_to_clock {
            return None;
        }
        let SampleSource::Event {
            event: super::ProfileEvent::Cycles,
            rate,
            ..
        } = self.source
        else {
            return None;
        };
        match probe(self.kernel_stacks) {
            Err(error) if perf::is_hardware_fallback_error(&error) => {
                let detail = match error.raw_os_error() {
                    Some(nix::libc::EACCES | nix::libc::EPERM) => {
                        let paranoid =
                            std::fs::read_to_string("/proc/sys/kernel/perf_event_paranoid")
                                .map_or_else(|_| "unknown".to_owned(), |t| t.trim().to_owned());
                        format!("{error}; perf_event_paranoid is {paranoid}")
                    }
                    _ => error.to_string(),
                };
                let why = format!(
                    "hardware cycles unavailable ({detail}); fell back to cpu-clock (software-clock)"
                );
                self.source = SampleSource::Clock { rate };
                self.fallback_to_clock = false;
                self.cycles_fallback_reason = Some(why.clone());
                Some(RecordNote::CyclesFallback { why })
            }
            Ok(_) | Err(_) => {
                self.fallback_to_clock = false;
                None
            }
        }
    }

    #[must_use]
    pub fn snapshots_stop(&self) -> bool {
        self.snapshots.is_some() && self.stopping == Stopping::Allowed
    }
}

const BESIDE_SNAPSHOTS: &str = "without the BPF privileges only ptrace could trace them, and ptrace \
     cannot share the program with snapshots that stop it";

fn resolved(options: &RecordOptions) -> Result<RecordOptions, RecordError> {
    let mut options = options.clone();
    options.resolve()?;
    if options.walk == Walk::Always || options.kernel_stacks {
        crate::backend::bpf::sampler::check_namespace()?;
    }

    Ok(options)
}

mod driver;
use driver::drive;
#[cfg(test)]
use driver::fell_behind;

fn record_pmu_counts(builder: &mut crate::capture::CaptureBuilder, counts: &perf::PmuCounts) {
    use super::pmu_keys;

    if let Some(cycles) = counts.cycles {
        builder.setting(pmu_keys::CYCLES, &cycles.to_string());
    }
    if let Some(instructions) = counts.instructions {
        builder.setting(pmu_keys::INSTRUCTIONS, &instructions.to_string());
    }
    if let Some(branches) = counts.branches {
        builder.setting(pmu_keys::BRANCHES, &branches.to_string());
    }
    if let Some(branch_misses) = counts.branch_misses {
        builder.setting(pmu_keys::BRANCH_MISSES, &branch_misses.to_string());
    }
    if let Some(cache_references) = counts.cache_references {
        builder.setting(pmu_keys::CACHE_REFERENCES, &cache_references.to_string());
    }
    if let Some(cache_misses) = counts.cache_misses {
        builder.setting(pmu_keys::CACHE_MISSES, &cache_misses.to_string());
    }
    if let Some(td) = counts.topdown {
        builder.setting(pmu_keys::TOPDOWN_RETIRING, &format!("{:.2}", td.retiring));
        builder.setting(
            pmu_keys::TOPDOWN_BAD_SPECULATION,
            &format!("{:.2}", td.bad_speculation),
        );
        builder.setting(
            pmu_keys::TOPDOWN_FRONTEND_BOUND,
            &format!("{:.2}", td.frontend_bound),
        );
        builder.setting(
            pmu_keys::TOPDOWN_BACKEND_BOUND,
            &format!("{:.2}", td.backend_bound),
        );
        if let Some(mem) = td.backend_memory_bound {
            builder.setting(pmu_keys::TOPDOWN_BACKEND_MEMORY_BOUND, &format!("{mem:.2}"));
        }
        if let Some(cpu) = td.backend_cpu_bound {
            builder.setting(pmu_keys::TOPDOWN_BACKEND_CPU_BOUND, &format!("{cpu:.2}"));
        }
        if let Some(smt) = td.smt_contention {
            builder.setting(pmu_keys::TOPDOWN_SMT_CONTENTION, &format!("{smt:.2}"));
        }
    }
    if let Some(note) = &counts.topdown_note {
        builder.setting(pmu_keys::TOPDOWN_NOTE, note);
    }
}

fn extra_perf_sources(options: &RecordOptions) -> Vec<perf::Source> {
    let rate = match &options.source {
        SampleSource::Clock { rate } | SampleSource::Event { rate, .. } => *rate,
        SampleSource::Function { .. } => 999,
    };
    options
        .extra_events
        .iter()
        .map(|&event| perf_event_source(event, None, rate))
        .collect()
}

fn perf_event_source(
    event: super::ProfileEvent,
    event_period: Option<u64>,
    rate: u32,
) -> perf::Source {
    use super::ProfileEvent;
    let (kind, config) = match event {
        ProfileEvent::CpuClock => {
            return perf::Source::Clock {
                period: Duration::from_nanos(1_000_000_000 / u64::from(rate.max(1))),
            };
        }
        ProfileEvent::Cycles => (perf::sys::TYPE_HARDWARE, perf::sys::COUNT_HW_CPU_CYCLES),
        ProfileEvent::Instructions => (perf::sys::TYPE_HARDWARE, perf::sys::COUNT_HW_INSTRUCTIONS),
        ProfileEvent::BranchMisses => (perf::sys::TYPE_HARDWARE, perf::sys::COUNT_HW_BRANCH_MISSES),
        ProfileEvent::CacheMisses => (perf::sys::TYPE_HARDWARE, perf::sys::COUNT_HW_CACHE_MISSES),
        ProfileEvent::PageFaults => (perf::sys::TYPE_SOFTWARE, perf::sys::COUNT_SW_PAGE_FAULTS),
        ProfileEvent::MinorFaults => (
            perf::sys::TYPE_SOFTWARE,
            perf::sys::COUNT_SW_PAGE_FAULTS_MIN,
        ),
        ProfileEvent::MajorFaults => (
            perf::sys::TYPE_SOFTWARE,
            perf::sys::COUNT_SW_PAGE_FAULTS_MAJ,
        ),
    };
    let (sample_period, freq) = match event_period {
        Some(p) => (p.max(1), false),
        None if event.is_fault() => (1, false),
        None => (u64::from(rate.max(1)), true),
    };
    perf::Source::Event {
        kind,
        config,
        period: sample_period,
        freq,
    }
}

const fn apply_queue_limit(events: &mut perf::Events, options: &RecordOptions) {
    if let Some(limit) = options.max_queue_bytes {
        events.set_queue_bytes(limit);
    }
}

fn attached_perf_source(
    pid: u32,
    options: &RecordOptions,
) -> Result<(PathBuf, perf::Source, Option<Calls>), RecordError> {
    let program = PathBuf::from(format!("/proc/{pid}/exe"));
    let bias = perf::program_bias(pid);
    let (source, breakpoint) =
        perf_source(&program, &options.source, bias, options.function_period)?;
    Ok((program, source, breakpoint))
}

fn perf_source(
    program: &Path,
    source: &SampleSource,
    bias: Option<crate::LoadBias>,
    period: u64,
) -> Result<(perf::Source, Option<Calls>), RecordError> {
    Ok(match source {
        SampleSource::Clock { rate } => (
            perf::Source::Clock {
                period: Duration::from_nanos(1_000_000_000 / u64::from((*rate).max(1))),
            },
            None,
        ),
        SampleSource::Event {
            event,
            period: event_period,
            rate,
        } => (perf_event_source(*event, *event_period, *rate), None),
        SampleSource::Function { symbol } => {
            let calls = calls::plan(program, symbol, bias)?;
            (
                perf::Source::Breakpoint {
                    address: calls.loaded().get(),
                    period: if calls.repeats_when.is_some() {
                        1
                    } else {
                        period.max(1)
                    },
                },
                Some(calls),
            )
        }
    })
}

fn stack_copy(
    processor: &mut record::Processor,
    program: &Path,
    pid: Option<u32>,
    stack: StackCopy,
) -> (u32, String) {
    let bytes = match stack {
        StackCopy::Bytes(bytes) => return (bytes.next_multiple_of(8), "as asked".into()),
        StackCopy::Auto => DEEP_STACK_COPY,
    };

    let Some(path) = which(program).and_then(|path| std::fs::canonicalize(path).ok()) else {
        return (bytes, "auto: the program was not found".into());
    };

    match processor.call_sites_for_process(&path, pid) {
        None => (bytes, "auto: the program's code could not be read".into()),
        Some(Sites::Dynamic) => (
            bytes,
            "auto: the program loads libraries, which are known only once it runs".into(),
        ),
        Some(Sites::Static(sites, _)) if sites.keep_the_chain() => (
            SMALL_STACK_COPY,
            "auto: the program keeps the frame-pointer chain where it calls".into(),
        ),
        Some(Sites::Static(_, function)) => (
            bytes,
            format!(
                "auto: {} calls without keeping the frame-pointer chain",
                function.as_deref().unwrap_or("a function")
            ),
        ),
    }
}

const WATERMARK_DELAY: u64 = 20_000_000;

pub(super) fn monotonic() -> u64 {
    nix::time::clock_gettime(nix::time::ClockId::CLOCK_MONOTONIC).map_or(0, |time| {
        u64::try_from(time.tv_sec()).unwrap_or(0) * 1_000_000_000
            + u64::try_from(time.tv_nsec()).unwrap_or(0)
    })
}

pub(super) fn which(program: &Path) -> Option<PathBuf> {
    if program.components().count() > 1 {
        return Some(program.to_owned());
    }

    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|directory| directory.join(program))
            .find(|candidate| candidate.is_file())
    })
}

#[cfg(test)]
mod tests;
