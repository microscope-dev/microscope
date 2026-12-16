//! Orchestrates live recording sessions (launched, single-PID, and multi-PID),
//! wiring together `perf`, optional BPF interpreter walkers, in-process probe
//! collection, and syscall tracing.

use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use super::budget::{Budget, Model, Observation, WARM_UP};
use super::calls::{self, Calls};
use super::collector::{Collector, ProbeSelection};
use super::interpreted::{Layout, Walked};
use super::ladder::{HOLD, Ladder, Move, Period};
use super::record::{self, Sites};
use super::tasks::{self, Live, Reads, Snapshot, Snapshotter};
use super::{
    Cuts, DEEP_STACK_COPY, Profile, RecordError, RecordOptions, SMALL_STACK_COPY, SampleSource,
    StackCopy, Stopping, Walk,
};

use super::syscall_trace::{SyscallEngine, SyscallLevel, SyscallTrace, Traced};
use crate::backend::bpf::sampler::{Epoch, Sampler, SamplerError, Shared, Thin};
use crate::backend::perf;
use crate::capture::records::{AccountKind, GapReason, MarkerKind};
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
    let extra_sources = extra_perf_sources(&options);
    let events = perf::EventOptions {
        source,
        extra_sources,
        stack_bytes,
        kernel: options.kernel_stacks,
        ring_pages: options.ring_pages,
        switches: options.off_cpu,
    };

    if let perf::Source::Breakpoint { period, .. } = source
        && period > 1
    {
        processor.fixed_period(period);
    }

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
    let mut capture = processor.finish();

    if let Some(syscalls) = syscalls {
        capture = syscalls.merge(&capture).map_err(RecordError::Syscalls)?;
    }

    let profile = Profile::from_capture(capture);
    if let Some(calls) = breakpoint {
        profile.check_bias(&program, calls.bias)?;
    }

    Ok(Recording { profile, status })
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
    let mut options = resolved(options)?;
    let (program, source, breakpoint) = attached_perf_source(pid, &options)?;
    let watched = watch.every != Duration::MAX;
    let mut processor = processor(&options, breakpoint, !watched);
    let (stack_bytes, stack_copy) = stack_copy(&mut processor, &program, Some(pid), options.stack);
    let extra_sources = extra_perf_sources(&options);
    let events = perf::EventOptions {
        source,
        extra_sources,
        stack_bytes,
        kernel: options.kernel_stacks,
        ring_pages: options.ring_pages,
        switches: options.off_cpu,
    };

    if let perf::Source::Breakpoint { period, .. } = source
        && period > 1
    {
        processor.fixed_period(period);
    }

    let held = options.kernel_stacks || options.walk.tried();
    let perf::Attached {
        mut events,
        process,
    } = perf::attach(pid, &events, options.max_events, held)?;
    register_perf_events(&mut processor, &events, &options);
    apply_queue_limit(&mut events, &options);
    let pmu = perf::PmuCounters::open_for_process(pid, !options.kernel_stacks, options.topdown);
    let mut unwalked = None;
    let mut walker = Walker::beside(&events, &mut processor, &options, &mut unwalked)?;
    if let Some(why) = unwalked {
        options.walk = Walk::Unable(why);
    }
    let options = &options;
    let mut thin = thinned(walker.as_mut(), &events, options);

    let syscalls = SyscallTrace::beside(Traced::Running(pid), options, stack_bytes, watched, None)
        .map_err(RecordError::Syscalls)?;
    let now = monotonic();
    for process in std::iter::once(pid).chain(perf::descendants(pid)) {
        processor.attached(Pid::new(process), now);
    }
    let name = std::fs::read_link(&program).unwrap_or(program);
    let pages = events.pages();
    settings(
        &mut processor,
        options,
        &name,
        pid,
        pages,
        stack_bytes,
        stack_copy,
    );
    if let Some(walker) = &mut walker {
        walker.refresh(&mut processor);
    }
    if held {
        events.start();
    }

    let mut stopped = false;
    events.read_while(|| {
        drive(
            &mut processor,
            &events,
            watch,
            options,
            &[pid],
            syscalls.as_ref(),
            walker.as_mut(),
            thin.take(),
            process.as_fd(),
            || {
                record!("record: stopping, detaching from {pid}");
                stopped = true;
                true
            },
        );
    });
    processor.collection_cpu(events.reader_cpu());
    pmu.disable();

    record!("record: detached from {pid}, stopped {stopped}");
    if !stopped {
        processor.exited(Pid::new(pid));
    }
    record_pmu_counts(processor.builder(), &pmu.read());

    let mut capture = processor.finish();
    if let Some(syscalls) = syscalls {
        capture = syscalls.merge(&capture).map_err(RecordError::Syscalls)?;
    }

    Ok(Attachment {
        profile: Profile::from_capture(capture),
        exited: !stopped,
    })
}

pub fn record_attached_many(
    pids: &[u32],
    options: &RecordOptions,
    watch: &mut Watch<'_>,
) -> Result<Attachment, RecordError> {
    record_attached_many_mode(pids, true, options, watch)
}

pub fn record_attached_many_exact(
    pids: &[u32],
    options: &RecordOptions,
    watch: &mut Watch<'_>,
) -> Result<Attachment, RecordError> {
    record_attached_many_mode(pids, false, options, watch)
}

#[expect(
    clippy::too_many_lines,
    reason = "attaches perf, optional BPF walker, and shared syscall trace to multiple PIDs under one CPU budget"
)]
fn record_attached_many_mode(
    pids: &[u32],
    follow_descendants: bool,
    options: &RecordOptions,
    watch: &mut Watch<'_>,
) -> Result<Attachment, RecordError> {
    let _span = crate::span!("record attached many");
    let Some(&lead_pid) = pids.first() else {
        return Err(
            perf::OpenError::NoProcess(std::io::Error::from_raw_os_error(nix::libc::ESRCH)).into(),
        );
    };
    let mut options = resolved(options)?;
    let (program, source, breakpoint) = attached_perf_source(lead_pid, &options)?;
    let watched = watch.every != Duration::MAX;
    let mut processor = processor(&options, breakpoint, !watched);
    if !follow_descendants {
        processor.restrict_pids(pids.iter().copied().map(Pid::new).collect());
    }
    let mut stack_bytes = SMALL_STACK_COPY;
    let mut stack_copy_desc = String::new();
    for &pid in pids {
        let exe = PathBuf::from(format!("/proc/{pid}/exe"));
        let (bytes, desc) = stack_copy(&mut processor, &exe, Some(pid), options.stack);
        if bytes >= stack_bytes {
            stack_bytes = bytes;
            stack_copy_desc = desc;
        }
    }
    let extra_sources = extra_perf_sources(&options);
    let events = perf::EventOptions {
        source,
        extra_sources,
        stack_bytes,
        kernel: options.kernel_stacks,
        ring_pages: options.ring_pages,
        switches: options.off_cpu,
    };

    if let perf::Source::Breakpoint { period, .. } = source
        && period > 1
    {
        processor.fixed_period(period);
    }

    let held = options.kernel_stacks || options.walk.tried();
    let perf::AttachedMany { mut events, wake } =
        perf::attach_many(pids, follow_descendants, &events, options.max_events, held)?;
    register_perf_events(&mut processor, &events, &options);
    apply_queue_limit(&mut events, &options);
    let mut unwalked = None;
    let mut walker = Walker::beside(&events, &mut processor, &options, &mut unwalked)?;
    if let Some(why) = unwalked {
        options.walk = Walk::Unable(why);
    }
    let options = &options;
    let mut thin = thinned(walker.as_mut(), &events, options);

    let syscalls = SyscallTrace::beside(
        Traced::RunningMany {
            pids: pids.to_vec(),
            follow: follow_descendants,
        },
        options,
        stack_bytes,
        watched,
        None,
    )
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
    let pages = events.pages();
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
        events.start();
    }

    let mut stopped = false;
    events.read_while(|| {
        drive(
            &mut processor,
            &events,
            watch,
            options,
            pids,
            syscalls.as_ref(),
            walker.as_mut(),
            thin.take(),
            wake.as_fd(),
            || {
                record!("record: stopping, detaching from {:?}", pids);
                stopped = true;
                true
            },
        );
    });
    processor.collection_cpu(events.reader_cpu());
    if !stopped {
        for &pid in pids {
            processor.exited(Pid::new(pid));
        }
    }

    let mut capture = processor.finish();
    if let Some(syscalls) = syscalls {
        capture = syscalls.merge(&capture).map_err(RecordError::Syscalls)?;
    }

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

const EARLY_DRAINS: Duration = Duration::from_millis(50);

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
        let result = if let Some(path) =
            which(program).and_then(|path| std::fs::canonicalize(path).ok())
            && let Some(layout) = processor.program_v8_layout(&path)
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

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "the recording loop keeps collection, processing, and publication in order"
)]
fn drive(
    processor: &mut record::Processor,
    events: &perf::Events,
    watch: &mut Watch<'_>,
    options: &RecordOptions,
    started: &[u32],
    syscalls: Option<&SyscallTrace>,
    mut walker: Option<&mut Walker>,
    thin: Option<Thin>,
    exit: BorrowedFd<'_>,
    mut stop: impl FnMut() -> bool,
) {
    let ended = || perf::sys::readable(exit, Duration::ZERO);
    processor.set_up();
    let any_started = !started.is_empty();
    let mut pacer = options
        .budget
        .filter(|_| any_started)
        .map(|budget| Pacer::new(budget, monotonic(), processor, syscalls, thin, options));
    let mut snapshots: Vec<Snapshots> = started
        .iter()
        .filter_map(|&pid| snapshotters(pid, options, walker.is_some()))
        .collect();
    let mut probes = started
        .first()
        .copied()
        .filter(|_| options.probes != ProbeSelection::Off)
        .map(|pid| Collector::new(pid, options.probes.clone(), options.probe_timeout));
    let started = any_started;

    let segmented = !matches!(options.cuts, Cuts::Whole);
    let observing = match options.cuts {
        Cuts::Window(span) => Some(
            (span / 8)
                .min(watch.every)
                .min(Duration::from_millis(250))
                .max(Duration::from_millis(10)),
        ),
        Cuts::Segments(_) if watch.every != Duration::MAX => Some(
            watch
                .every
                .min(Duration::from_millis(250))
                .max(Duration::from_millis(10)),
        ),
        Cuts::Whole | Cuts::Segments(_) => None,
    };
    if segmented {
        processor.observe(monotonic(), events.counts());
    }
    let mut observed = std::time::Instant::now();
    let mut segments = match options.cuts {
        Cuts::Segments(every) => Some((every, std::time::Instant::now())),
        Cuts::Whole | Cuts::Window(_) => None,
    };
    let mut pending_save = None;
    let mut pending_cut = None;
    let watched = watch.every != Duration::MAX;
    let live = |processor: &mut record::Processor| {
        let capture = processor.snapshot();
        Profile::from_capture(match syscalls {
            Some(trace) if watched => trace.live(&capture),
            _ => capture,
        })
    };
    if started {
        (watch.publish)(live(processor));
    }

    let mut published = std::time::Instant::now();
    let begun = std::time::Instant::now();
    let mut drained_at = begun;
    let mut publish = watch.every.min(Duration::from_millis(250));
    let mut stopping = false;
    let mut now = false;
    let end = loop {
        if !stopping && watch.stop.load(Ordering::Relaxed) {
            stopping = true;
            now = stop();
        }

        let finished = now || ended();
        let disabled_at = finished.then(|| {
            events.stop();
            monotonic()
        });

        if !finished && observing.is_some_and(|every| observed.elapsed() >= every) {
            processor.observe(monotonic(), events.counts());
            observed = std::time::Instant::now();
        }

        let watermark = monotonic().saturating_sub(WATERMARK_DELAY);
        if !finished {
            let mut wait = if walker.is_some() {
                if begun.elapsed() < EARLY_DRAINS {
                    Duration::from_millis(1)
                } else {
                    WALK_REFRESH
                }
            } else if !watched && options.budget.is_some() {
                Duration::from_millis(250)
            } else {
                Duration::from_millis(100)
            }
            .saturating_sub(drained_at.elapsed());
            if let Some(pacer) = &mut pacer {
                wait = wait.min(pacer.pace(monotonic(), processor, events));
            }
            if let Some(every) = observing {
                wait = wait.min(every.saturating_sub(observed.elapsed()));
            }
            if let Some((every, cut)) = segments {
                wait = wait.min(every.saturating_sub(cut.elapsed()));
            }
            if pending_save.is_some() || pending_cut.is_some() {
                wait = wait.min(Duration::from_nanos(WATERMARK_DELAY));
            }
            if started {
                wait = wait.min(publish.saturating_sub(published.elapsed()));
            }
            let due = snapshots.iter().map(Snapshots::due_in).min();
            let wait = if processor.stopped_at_load() {
                Duration::ZERO
            } else {
                due.map_or(wait, |due| wait.min(due))
            };
            events.wait(wait, exit);
        }

        let mut drained = 0;
        drained_at = std::time::Instant::now();
        {
            let _span = crate::span!("record drain");
            if walker.is_some() && !finished {
                // Push newly mapped Python/V8 BPF layouts and resolve live heap frames
                // before `find_probes_ahead` streams multi-megabyte ELF digests.
                processor.drain_while_loading(|blocks| drained = events.drain_blocks(blocks));
                if let Some(walker) = &mut walker {
                    walker.refresh_early(processor);
                }
                if probes.is_some() {
                    processor.ingest_drained_after_probes(|_| {}, watermark);
                } else {
                    processor.ingest_drained(|_| {}, Some(watermark));
                }
            } else {
                let drain = |blocks: &mut perf::Blocks| drained = events.drain_blocks(blocks);
                if probes.is_some() && !finished {
                    processor.ingest_drained_after_probes(drain, watermark);
                } else {
                    processor.ingest_drained(drain, (!finished).then_some(watermark));
                }
            }
        }
        record!("record: drained {drained} bytes, finished {finished}");
        for (start, end) in events.behind(None) {
            processor.gap(start, end, GapReason::Behind);
        }
        processor.collection_cpu(events.reader_cpu());
        if let Some(walker) = &mut walker {
            walker.refresh(processor);
        }

        if let Some(probes) = &mut probes {
            if finished {
                probes.finish(processor, !ended());
            } else {
                probes.drain(processor);
            }
        }
        if !finished && walker.is_some() {
            processor.load_stopped_while(|processor| {
                processor.drain_while_loading(|blocks| {
                    let _ = events.drain_blocks(blocks);
                });
                for (start, end) in events.behind(None) {
                    processor.gap(start, end, GapReason::Behind);
                }
                if let Some(walker) = &mut walker {
                    walker.refresh_early(processor);
                }
            });
        } else {
            processor.load_stopped();
        }

        if let Some(end) = disabled_at {
            break end;
        }

        if !processor.stopped_at_load() {
            for snapshots in &mut snapshots {
                snapshots.when_due(processor, events);
            }
        }

        let triggered = processor.take_triggered();
        let called = syscalls.is_some_and(SyscallTrace::take_trigger);
        if let Some(save) = &mut watch.save {
            save_when_due(
                save,
                processor,
                events,
                syscalls,
                triggered || called,
                &mut pending_save,
                &mut pending_cut,
                &mut segments,
            );
        }

        if started && published.elapsed() >= publish {
            if !segmented {
                processor.observe(monotonic(), events.counts());
            }
            (watch.publish)(live(processor));
            published = std::time::Instant::now();
            publish = (publish * 2).min(watch.every);
        }
    };

    for (start, end) in events.behind(Some(end)) {
        processor.gap(start, end, GapReason::Behind);
    }
    if let Some(pacer) = pacer {
        pacer.finish(processor, events);
    }

    if let Some(walker) = walker {
        walker.finish(processor);
    }

    for snapshots in &mut snapshots {
        snapshots.finish(processor);
    }
    processor.observe(end, events.counts());
    if segmented {
        processor.ingest(&[], None);
    }
    if let Some(syscalls) = syscalls {
        syscalls.settle();
    }
    // A call that triggers only now saves the window that ends with the
    // recording: nothing later can be observed.
    if syscalls.is_some_and(SyscallTrace::take_trigger) && pending_save.is_none() {
        pending_save = Some(end);
    }
    if pending_save.is_some()
        && let Some(save) = &mut watch.save
    {
        let mut no_cut = None;
        save_when_due(
            save,
            processor,
            events,
            syscalls,
            false,
            &mut pending_save,
            &mut no_cut,
            &mut segments,
        );
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "coordinates trigger saves, periodic segment cuts, and syscall cuts"
)]
fn save_when_due(
    save: &mut Save<'_>,
    processor: &mut record::Processor,
    events: &perf::Events,
    syscalls: Option<&SyscallTrace>,
    triggered: bool,
    pending: &mut Option<u64>,
    pending_cut: &mut Option<u64>,
    segments: &mut Option<(Duration, std::time::Instant)>,
) {
    let requested = save.trigger.swap(false, Ordering::Relaxed) || triggered;
    if requested && pending.is_none() {
        if let Some(at) = pending_cut.take() {
            *pending = Some(at);
        } else {
            let at = monotonic();
            processor.observe(at, events.counts());
            *pending = Some(at);
        }
    }

    let due = segments
        .as_ref()
        .is_some_and(|(every, cut)| cut.elapsed() >= *every);
    if due && pending.is_none() && pending_cut.is_none() {
        let at = monotonic();
        processor.observe(at, events.counts());
        *pending_cut = Some(at);
    }

    let ready = pending
        .or(*pending_cut)
        .is_some_and(|at| processor.observed(at));
    if !ready {
        return;
    }

    let _span = crate::span!("record save");
    let Some(capture) = processor.save() else {
        return;
    };
    *pending = None;
    *pending_cut = None;
    record!("record: saved, segment due {due}");
    if let Some((_, cut)) = segments {
        *cut = std::time::Instant::now();
    }

    let capture = syscalls.map_or_else(|| capture.clone(), |trace| trace.cut(&capture));
    (save.to)(Profile::from_capture(capture));
}

fn snapshotters(pid: u32, options: &RecordOptions, walking: bool) -> Option<Snapshots> {
    let reads = Reads {
        tasks: true,
        threads: !walking,
    };
    options
        .snapshots
        .map(|every| Snapshots::new(pid, every, !options.snapshots_stop(), reads, options))
}

fn fell_behind(late: Duration, took: Duration, every: Duration) -> Option<String> {
    (late + took > every).then(|| {
        format!(
            "a live read took {:.1} ms and began {:.1} ms after it was due, longer than the \
             {:.1} ms asked between reads, so reads ran less often than asked",
            took.as_secs_f64() * 1e3,
            late.as_secs_f64() * 1e3,
            every.as_secs_f64() * 1e3
        )
    })
}

struct Snapshots {
    pid: u32,
    every: Duration,
    live: bool,
    reads: Reads,
    loading: Option<std::thread::JoinHandle<Result<Snapshotter, RecordError>>>,
    load_error: Option<String>,
    snapshotter: Option<Snapshotter>,
    next: std::time::Instant,
    observed: bool,

    previous: u64,
}

impl Snapshots {
    fn new(pid: u32, every: Duration, live: bool, reads: Reads, options: &RecordOptions) -> Self {
        let debug_files = crate::DebugFileOptions {
            directories: options.debug_directories.clone(),
            ..crate::DebugFileOptions::default()
        };

        let program = PathBuf::from(format!("/proc/{pid}/exe"));
        let loading = std::thread::Builder::new()
            .name("microscope-snapshot-load".into())
            .spawn(move || Snapshotter::new(pid, &program, &debug_files));
        let (loading, load_error) = match loading {
            Ok(loading) => (Some(loading), None),
            Err(error) => (
                None,
                Some(format!("cannot start task snapshot loader: {error}")),
            ),
        };

        Self {
            pid,
            every,
            live,
            reads,
            loading,
            load_error,
            snapshotter: None,
            next: std::time::Instant::now() + every,
            observed: false,
            previous: monotonic(),
        }
    }

    fn due_in(&self) -> Duration {
        if self.snapshotter.is_none() {
            return Duration::MAX;
        }
        self.next
            .saturating_duration_since(std::time::Instant::now())
    }

    fn loaded(&mut self, processor: &mut record::Processor) {
        if let Some(error) = self.load_error.take() {
            processor.snapshot_failed(monotonic(), &error);
            self.observed = true;
        }
        if let Some(loading) = self.loading.take_if(|loading| loading.is_finished()) {
            match loading.join() {
                Ok(Ok(snapshotter)) => {
                    self.snapshotter = Some(snapshotter);
                    self.next = std::time::Instant::now();
                }

                Ok(Err(error)) => {
                    self.observed = true;
                    processor.snapshot_failed(
                        monotonic(),
                        &format!("task snapshots cannot read the program: {error}"),
                    );
                }
                Err(_) => {
                    self.observed = true;
                    processor.snapshot_failed(
                        monotonic(),
                        "task snapshots cannot read the program: reading it panicked",
                    );
                }
            }
        }
    }

    fn finish(&mut self, processor: &mut record::Processor) {
        self.loaded(processor);
        if !self.observed {
            let why = if self.loading.is_some() {
                "debug information was still loading"
            } else {
                "startup or the requested interval outlasted the recording"
            };
            processor.snapshot_noted(
                monotonic(),
                &format!("no task snapshot was taken before recording ended: {why}; record a longer interval"),
            );
        }
    }

    fn when_due(&mut self, processor: &mut record::Processor, events: &perf::Events) {
        if std::time::Instant::now() < self.next {
            return;
        }
        self.loaded(processor);

        let Some(snapshotter) = &mut self.snapshotter else {
            return;
        };

        if self.live {
            let code = processor.code_for_read(
                Pid::new(self.pid),
                || monotonic().saturating_sub(WATERMARK_DELAY),
                |blocks| {
                    events.drain_blocks(blocks);
                },
            );
            let start = monotonic();
            let late = std::time::Instant::now().saturating_duration_since(self.next);
            let modules = processor.modules_of(Pid::new(self.pid));
            let taken = snapshotter.take_live(self.reads, &modules, &code);
            let now = std::time::Instant::now();
            self.next += self.every;
            if self.next <= now {
                self.next = now + self.every;
            }

            if let Live::Taken(snapshot) = taken {
                self.observed = true;
                let end = monotonic();
                let weight = start.saturating_sub(self.previous);
                processor.live_task_snapshot(Pid::new(self.pid), (start, end), weight, &snapshot);
                processor.map_live_code(Pid::new(self.pid), end, &snapshot.unmapped_code);
                self.previous = start;
                let took = Duration::from_nanos(end.saturating_sub(start));
                if let Some(note) = fell_behind(late, took, self.every) {
                    processor.snapshot_noted(start, &note);
                }
            }

            return;
        }

        events.hold(perf::Hold::Snapshot, true);

        let modules = processor.modules_of(Pid::new(self.pid));
        let start = monotonic();
        let taken = snapshotter.take(self.reads, &modules);
        let end = monotonic();

        processor.ingest_drained(
            |blocks| {
                events.drain_blocks(blocks);
            },
            Some(start),
        );
        events.hold(perf::Hold::Snapshot, false);

        self.next = std::time::Instant::now() + self.every;

        match taken {
            Ok(snapshot) => {
                self.observed = true;
                let weight = start.saturating_sub(self.previous);
                processor.task_snapshot(Pid::new(self.pid), (start, end), weight, &snapshot);
                self.previous = start;
            }

            Err(_) if tasks::exited(self.pid) => {}
            Err(error) => {
                self.observed = true;
                processor.task_snapshot(Pid::new(self.pid), (start, end), 0, &Snapshot::default());
                processor.snapshot_failed(start, &format!("a task snapshot failed: {error}"));
            }
        }
    }
}

const GUARD: u64 = 1_000_000;

fn nanoseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos())
        .unwrap_or(u64::MAX)
        .max(1)
}

struct Pacer<'a> {
    budget: Budget,
    model: Model,
    warm: bool,

    ladder: Ladder,
    syscalls: Option<&'a SyscallTrace>,

    period: u64,
    length: u64,

    cpu: Duration,
    loading: Duration,
    processing: Duration,
    kernel: Duration,
    calls: u64,

    thin: Option<Thin>,
    epoch: Epoch,
    seen: [Shared; 2],
    from: u64,
    closing: Option<u64>,
    share: f64,
    samples: u64,
    duty_held: bool,
    duty_resume_at: Option<u64>,
}

const MIN_DUTY_ACTIVE: u64 = 10_000_000;

impl<'a> Pacer<'a> {
    fn new(
        budget: Budget,
        now: u64,
        processor: &record::Processor,
        syscalls: Option<&'a SyscallTrace>,
        mut thin: Option<Thin>,
        options: &RecordOptions,
    ) -> Self {
        let rate = match options.source {
            SampleSource::Clock { rate } if thin.is_some() => Some(rate),
            SampleSource::Clock { .. }
            | SampleSource::Event { .. }
            | SampleSource::Function { .. } => None,
        };
        let cpus = perf::online_cpus().map_or(1, |cpus| cpus.len());
        let model = Model::new(budget, rate, cpus);
        let share = if thin
            .as_mut()
            .is_some_and(|thin| thin.keep(model.share()).is_ok())
        {
            model.share()
        } else {
            1.0
        };
        Self {
            budget,
            model,
            warm: false,
            ladder: Ladder::new(syscalls.map_or_else(Vec::new, SyscallTrace::rungs)),
            syscalls,
            period: now,
            length: nanoseconds(budget.period) / u64::from(WARM_UP),
            cpu: perf::sys::process_cpu(),
            loading: processor.loading(),
            processing: processor.processing(),
            kernel: Duration::ZERO,
            calls: 0,
            thin,
            epoch: Epoch::default(),
            seen: [Shared::default(); 2],
            from: now,
            closing: None,
            share,
            samples: processor.samples_recorded(),
            duty_held: false,
            duty_resume_at: None,
        }
    }

    fn pace(
        &mut self,
        now: u64,
        processor: &mut record::Processor,
        events: &perf::Events,
    ) -> Duration {
        if let Some(resume_at) = self.duty_resume_at
            && now >= resume_at
        {
            self.duty_resume_at = None;
            if self.duty_held {
                events.hold(perf::Hold::Budget, false);
                self.duty_held = false;
            }
        }

        if let Some(boundary) = self.closing {
            let settled = boundary.saturating_add(GUARD);
            if now < settled {
                return Duration::from_nanos(settled - now);
            }

            self.closing = None;
            let shared = self.close(boundary, processor);
            self.next_period(now, shared, processor, events);
            return self.next_wake(now);
        }

        let end = self.period.saturating_add(self.length);
        if now < end {
            return self.next_wake(now);
        }

        let boundary = now.saturating_add(GUARD);
        if let Some(thin) = &mut self.thin
            && thin.close(self.epoch, boundary, GUARD).is_ok()
        {
            self.epoch = self.epoch.next();
            self.closing = Some(boundary);
            return Duration::from_nanos(2 * GUARD);
        }

        let shared = self.record_duty_period(now, processor);
        self.next_period(now, shared, processor, events);
        self.next_wake(now)
    }

    fn next_wake(&self, now: u64) -> Duration {
        let end = self.period.saturating_add(self.length);
        let until_end = end.saturating_sub(now);
        let until_resume = self
            .duty_resume_at
            .map_or(u64::MAX, |at| at.saturating_sub(now));
        Duration::from_nanos(until_end.min(until_resume))
    }

    fn record_duty_period(&mut self, now: u64, processor: &mut record::Processor) -> Shared {
        let total = processor.samples_recorded();
        let kept = total.saturating_sub(self.samples);
        self.samples = total;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            clippy::cast_precision_loss,
            reason = "sample counts scaled by share are bounded positive counts"
        )]
        let raised = if self.share < 1.0 && kept > 0 {
            ((kept as f64) / self.share.max(super::budget::FEWEST_SHARE))
                .round()
                .max(kept as f64) as u64
        } else {
            kept
        };
        if self.share < 1.0 && kept > 0 {
            processor.shared(self.from, now, raised, kept);
        }
        self.from = now;
        Shared { raised, kept }
    }

    fn next_period(
        &mut self,
        now: u64,
        shared: Shared,
        processor: &mut record::Processor,
        events: &perf::Events,
    ) {
        let cpu = perf::sys::process_cpu();
        let loading = processor.loading();
        let processing = processor.processing();
        let (calls, kernel) = self
            .syscalls
            .map_or((0, Duration::ZERO), SyscallTrace::cost);
        let kernel_cost = kernel.saturating_sub(self.kernel);
        let spent = cpu
            .saturating_sub(self.cpu)
            .saturating_sub(loading.saturating_sub(self.loading))
            + kernel_cost;
        let observed = Observation {
            period: Duration::from_nanos(now.saturating_sub(self.period)),
            cpu: spent,
            processing: processing.saturating_sub(self.processing).min(spent),
            raised: shared.raised,
            kept: shared.kept,
        };

        let traced = calls.saturating_sub(self.calls);
        (self.cpu, self.loading, self.processing) = (cpu, loading, processing);
        (self.kernel, self.calls, self.period) = (kernel, calls, now);
        self.length = nanoseconds(self.budget.period);
        let warm = std::mem::replace(&mut self.warm, true);
        let share = if warm {
            self.model.step(self.budget, observed)
        } else {
            self.model.share()
        };
        if warm {
            self.climb(now, observed, traced, processor);
        }
        self.keep(now, share, observed, processor, events);
    }

    fn close(&mut self, boundary: u64, processor: &mut record::Processor) -> Shared {
        let shared = self.count(self.epoch.next(), boundary, processor);
        self.from = boundary;
        shared
    }

    fn count(&mut self, epoch: Epoch, until: u64, processor: &mut record::Processor) -> Shared {
        let Some(total) = self.thin.as_ref().and_then(|thin| thin.shared(epoch).ok()) else {
            return Shared::default();
        };

        let [even, odd] = &mut self.seen;
        let seen = std::mem::replace(if epoch.odd() { odd } else { even }, total);
        let shared = Shared {
            raised: total.raised - seen.raised,
            kept: total.kept - seen.kept,
        };
        processor.shared(self.from, until, shared.raised, shared.kept);
        shared
    }

    fn keep(
        &mut self,
        now: u64,
        share: f64,
        observed: Observation,
        processor: &mut record::Processor,
        events: &perf::Events,
    ) {
        if let Some(thin) = &mut self.thin {
            if thin.keep(share).is_err() {
                return;
            }
        } else if share < 1.0 {
            #[expect(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                clippy::cast_precision_loss,
                reason = "pause duration is bounded by the 1 s budget period"
            )]
            let pause_ns = ((1.0 - share) * self.length as f64)
                .round()
                .min(self.length.saturating_sub(MIN_DUTY_ACTIVE) as f64)
                .max(0.0) as u64;
            if pause_ns > 0 {
                if !self.duty_held {
                    events.hold(perf::Hold::Budget, true);
                    self.duty_held = true;
                }
                self.duty_resume_at = Some(now.saturating_add(pause_ns));
            }
        } else {
            self.duty_resume_at = None;
            if self.duty_held {
                events.hold(perf::Hold::Budget, false);
                self.duty_held = false;
            }
        }

        let moved =
            (share / self.share).log2().abs() >= 0.5 || (share >= 1.0) != (self.share >= 1.0);
        if !moved {
            return;
        }

        self.share = share;
        let text = format!(
            "keeping {} of samples: recording used {:.2}% of a CPU, against a budget of {:.2}%",
            percent(share),
            observed.cpu.as_secs_f64() / observed.period.as_secs_f64().max(f64::EPSILON) * 100.0,
            self.budget.cpu * 100.0
        );
        record!("record: budget: {text}");
        processor
            .builder()
            .marker(now.cast_signed(), MarkerKind::Budget, &text);
    }

    fn climb(
        &mut self,
        now: u64,
        observed: Observation,
        traced: u64,
        processor: &mut record::Processor,
    ) {
        let seconds = observed.period.as_secs_f64().max(f64::EPSILON);
        let used = observed.cpu.as_secs_f64() / seconds;
        let period = Period {
            over: used > self.budget.cpu || self.model.share() < 1.0,
            used: used / self.budget.cpu,
            #[expect(clippy::cast_precision_loss, reason = "a rate needs no precision")]
            calls: traced as f64 / seconds,
        };
        let Some(moved) = self.ladder.judge(period, now) else {
            return;
        };

        if let Move::Down(_) = moved {
            self.model.forgive();
        }

        let text = match moved {
            Move::Down(rung) => format!(
                "gave up {}: recording used {:.2}% of a CPU, against a budget of {:.2}%",
                rung.text(),
                used * 100.0,
                self.budget.cpu * 100.0
            ),
            Move::Up(rung) => format!(
                "took back {}: recording stayed under its budget for {} s",
                rung.text(),
                HOLD.as_secs()
            ),
        };

        record!("record: budget: {text}");
        processor
            .builder()
            .marker(now.cast_signed(), MarkerKind::Budget, &text);
        if let Some(syscalls) = self.syscalls {
            syscalls.shed(self.ladder.shed());
        }
    }

    fn finish(mut self, processor: &mut record::Processor, events: &perf::Events) {
        if self.duty_held {
            events.hold(perf::Hold::Budget, false);
            self.duty_held = false;
        }
        if self.thin.is_none() {
            let _ = self.record_duty_period(monotonic(), processor);
            return;
        }
        if let Some(boundary) = self.closing {
            self.close(boundary, processor);
        }
        self.count(self.epoch, monotonic(), processor);
    }
}

fn percent(share: f64) -> String {
    let percent = share * 100.0;
    if percent >= 10.0 {
        format!("{percent:.0}%")
    } else if percent >= 0.1 {
        format!("{percent:.1}%")
    } else {
        format!("{percent:.4}%")
    }
}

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
mod tests {
    use std::time::Duration;

    #[test]
    fn a_program_ending_before_its_first_task_snapshot_explains_the_empty_result() {
        let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/profile-kernel");
        let mut command = std::process::Command::new(program);
        command.arg("2000000");
        let recording = crate::profiler::record(
            command,
            &super::RecordOptions {
                snapshots: Some(Duration::from_secs(60)),
                stopping: super::Stopping::Allowed,
                ..super::RecordOptions::default()
            },
        )
        .expect("record short target");
        assert!(recording.status.success());
        let (taken, _, failed) = recording.profile.task_snapshots();
        assert_eq!((taken, failed), (0, 0));
        let notes = recording.profile.task_snapshot_problems();
        assert!(
            notes
                .iter()
                .any(|(_, note)| note.contains("no task snapshot was taken before recording ended")),
            "{notes:?}"
        );
    }

    struct Caller {
        asking: std::io::PipeWriter,
        answers: std::io::BufReader<std::io::PipeReader>,
    }

    impl Caller {
        fn launch(ring_pages: usize) -> (super::perf::Launched, Self, super::perf::EventOptions) {
            use nix::sched::{CpuSet, sched_getaffinity, sched_setaffinity};
            use nix::unistd::Pid;

            let allowed = sched_getaffinity(Pid::from_raw(0)).expect("read allowed CPUs");
            let cpu = (0..CpuSet::count())
                .find(|&cpu| allowed.is_set(cpu).unwrap_or(false))
                .expect("an allowed CPU");
            let mut affinity = CpuSet::new();
            affinity.set(cpu).expect("select one CPU");
            let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join("build/test-programs/profile-calls");
            let (source, _) = super::perf_source(
                &program,
                &super::SampleSource::Function {
                    symbol: "hot".into(),
                },
                None,
                1,
            )
            .expect("find hot");
            let options = super::perf::EventOptions {
                source,
                extra_sources: Vec::new(),
                stack_bytes: 32768,
                kernel: false,
                ring_pages,
                switches: false,
            };
            let (asked, asking) = std::io::pipe().expect("a pipe");
            let (answers, answering) = std::io::pipe().expect("a pipe");
            let mut command = std::process::Command::new(program);
            command.arg("-").stdin(asked).stdout(answering);
            let launched = super::perf::launch(
                command,
                &options,
                &super::perf::LaunchOptions {
                    no_address_randomization: true,
                    filter: None,
                    cpus: None,
                },
                |pid, _| {
                    sched_setaffinity(Pid::from_raw(pid.cast_signed()), &affinity)
                        .map_err(|error| error.to_string())
                },
            )
            .expect("launch the program");
            let caller = Self {
                asking,
                answers: std::io::BufReader::new(answers),
            };

            (launched, caller, options)
        }

        fn call(&mut self, events: &super::perf::Events, calls: u64) {
            use std::io::{BufRead as _, Write as _};

            events.holding_the_reader(|| {
                writeln!(self.asking, "{calls}").expect("ask for calls");
                let mut answer = String::new();
                self.answers
                    .read_line(&mut answer)
                    .expect("hear the calls end");
                assert_eq!(answer, "called\n", "{calls} calls");
            });
        }
    }

    fn read_everything(events: &super::perf::Events) {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !events.rings_read() {
            assert!(
                std::time::Instant::now() < deadline,
                "the reader left records in the rings: {} bytes queued, {:?}",
                events.queued(),
                events.counts()
            );
            std::thread::sleep(Duration::from_micros(100)); // sleep-ok: poll
        }
    }

    #[test]
    fn breakpoint_samples_are_read_while_processing_is_busy() {
        let (
            super::perf::Launched {
                events, exit, gate, ..
            },
            mut caller,
            _,
        ) = Caller::launch(32);
        let status = events
            .read_while(|| {
                gate.open().expect("open the gate");
                for _ in 0..6 {
                    caller.call(&events, 1);
                    read_everything(&events);
                }
                drop(caller);
                exit.join()
            })
            .expect("the waiter ends")
            .expect("the program exits");
        assert!(status.success(), "{status}");
        let counts = events.counts();
        assert_eq!(counts.counted, 6, "every call is counted: {counts:?}");
        assert_eq!(counts.lost_samples, 0, "{counts:?}");
        assert_eq!(events.behind(Some(super::monotonic())), []);

        let mut records = Vec::new();
        events.drain(&mut records);
        let mut remaining = records.as_slice();
        let mut samples = 0;
        while let Some(record) = super::perf::decode::next(remaining) {
            let (record, bytes) = record.expect("a whole perf record");
            if matches!(record, super::perf::decode::Record::Sample(_)) {
                samples += 1;
            }
            remaining = &remaining[bytes..];
        }
        assert!(remaining.is_empty(), "no partial record remains");
        assert_eq!(samples, 6, "every counted call has its sample");
    }

    #[test]
    fn collection_at_a_low_rate_stops_at_once() {
        let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/profile-calls");
        let options = super::perf::EventOptions {
            source: super::perf::Source::Clock {
                period: Duration::from_millis(20),
            },
            extra_sources: Vec::new(),
            stack_bytes: 1024,
            kernel: false,
            ring_pages: 8,
            switches: false,
        };
        let mut command = std::process::Command::new(program);
        command.arg("1000000000");
        let super::perf::Launched {
            events,
            exit,
            killer,
            gate,
            ..
        } = super::perf::launch(
            command,
            &options,
            &super::perf::LaunchOptions {
                no_address_randomization: true,
                filter: None,
                cpus: None,
            },
            |_, _| Ok(()),
        )
        .expect("launch the program");
        let stopping = events.read_while(|| {
            gate.open().expect("open the gate");
            std::thread::sleep(Duration::from_millis(30)); // sleep-ok: workload
            std::time::Instant::now()
        });
        let stopped = stopping.elapsed();
        killer.kill();
        let _ = exit.join();
        assert!(stopped < Duration::from_millis(20), "took {stopped:?}");
    }

    #[test]
    fn a_full_breakpoint_queue_keeps_counting_calls() {
        let (
            super::perf::Launched {
                mut events,
                exit,
                gate,
                ..
            },
            mut caller,
            options,
        ) = Caller::launch(128);
        let queue = 256 * 1024;
        events.set_queue_bytes(queue);
        let status = events
            .read_while(|| {
                gate.open().expect("open the gate");
                let mut calls = 0;
                while events.queued() < queue {
                    caller.call(&events, 1);
                    calls += 1;
                    read_everything(&events);
                }
                caller.call(&events, 20000 - calls);
                drop(caller);
                exit.join()
            })
            .expect("the waiter ends")
            .expect("the program exits");
        assert!(status.success(), "{status}");
        let counts = events.counts();
        assert_eq!(counts.counted, 20000, "{counts:?}");
        assert!(counts.lost_samples > 0, "the queue overflows: {counts:?}");
        assert_eq!(events.behind(Some(super::monotonic())), []);
        let mut records = Vec::new();
        events.drain(&mut records);
        assert!(
            records.len() >= queue,
            "the queue filled: {} bytes, {counts:?}",
            records.len()
        );
        let ring = options.ring_pages * 4096;
        assert!(
            records.len() <= queue + 2 * ring,
            "collection is bounded: {}",
            records.len()
        );
    }

    #[test]
    fn jsc_command_detection_and_jitdump_dir_cleanup() {
        use std::process::Command;

        assert!(super::is_jsc_command(&Command::new("/usr/local/bin/bun")));
        assert!(super::is_jsc_command(&Command::new("bun-profile")));
        assert!(super::is_jsc_command(&Command::new("jsc")));
        let mut wrapped = Command::new("taskset");
        wrapped.args(["-c", "2", "/opt/bun/bun-profile", "run", "bench.js"]);
        assert!(super::is_jsc_command(&wrapped));
        assert!(!super::is_jsc_command(&Command::new("python3")));
        let mut non_jsc_wrapped = Command::new("taskset");
        non_jsc_wrapped.args(["-c", "2", "/bin/true"]);
        assert!(!super::is_jsc_command(&non_jsc_wrapped));

        let dir = super::JitDumpDir::create().expect("create temp jitdump dir");
        let path = dir.path.clone();
        assert!(path.is_dir());
        drop(dir);
        assert!(!path.exists(), "JitDumpDir must clean up on drop");
    }

    #[test]
    fn a_live_read_that_ends_after_the_next_was_due_says_so() {
        let ms = Duration::from_millis;
        let every = ms(1);
        assert!(super::fell_behind(ms(0), Duration::from_micros(300), every).is_none());
        assert!(
            super::fell_behind(ms(0), ms(3), every).is_some(),
            "took long"
        );
        let late = super::fell_behind(ms(3), Duration::from_micros(200), every);
        assert!(
            late.is_some_and(|note| note.starts_with("a live read took")),
            "began late"
        );
    }

    #[test]
    fn opportunistic_cycles_falls_back_to_cpu_clock_on_permission_or_missing_pmu() {
        use super::super::{ProfileEvent, RecordNote, RecordOptions, SampleSource};
        use super::perf::SamplingPrecision;

        for errno in [
            nix::libc::EACCES,
            nix::libc::EPERM,
            nix::libc::ENOENT,
            nix::libc::EOPNOTSUPP,
        ] {
            let mut opts = RecordOptions {
                source: SampleSource::Event {
                    event: ProfileEvent::Cycles,
                    period: None,
                    rate: 999,
                },
                fallback_to_clock: true,
                ..RecordOptions::default()
            };
            let note = opts
                .resolve_cycles_fallback_with(|_| Err(std::io::Error::from_raw_os_error(errno)))
                .expect("fallback note");
            assert_eq!(opts.source, SampleSource::Clock { rate: 999 });
            assert!(!opts.fallback_to_clock);
            let reason = opts
                .cycles_fallback_reason
                .as_deref()
                .expect("recorded fallback reason");
            assert!(reason.contains("fell back to cpu-clock"), "{reason}");
            assert_eq!(
                note,
                RecordNote::CyclesFallback {
                    why: reason.to_owned()
                }
            );
        }

        // Succeeding probe keeps hardware cycles with no fallback reason.
        let mut ok_opts = RecordOptions {
            source: SampleSource::Event {
                event: ProfileEvent::Cycles,
                period: None,
                rate: 999,
            },
            fallback_to_clock: true,
            ..RecordOptions::default()
        };
        assert!(
            ok_opts
                .resolve_cycles_fallback_with(|_| Ok(SamplingPrecision::AmdIbs))
                .is_none()
        );
        assert_eq!(
            ok_opts.source,
            SampleSource::Event {
                event: ProfileEvent::Cycles,
                period: None,
                rate: 999,
            }
        );
        assert!(ok_opts.cycles_fallback_reason.is_none());

        // Explicit cycles (fallback_to_clock = false) does not fall back.
        let mut explicit = RecordOptions {
            source: SampleSource::Event {
                event: ProfileEvent::Cycles,
                period: None,
                rate: 999,
            },
            fallback_to_clock: false,
            ..RecordOptions::default()
        };
        assert!(
            explicit
                .resolve_cycles_fallback_with(|_| {
                    Err(std::io::Error::from_raw_os_error(nix::libc::ENOENT))
                })
                .is_none()
        );
        assert_eq!(
            explicit.source,
            SampleSource::Event {
                event: ProfileEvent::Cycles,
                period: None,
                rate: 999,
            }
        );
    }

    #[test]
    fn syscalls_unavailable_note_prints_setcap_only_when_privileges_missing() {
        let missing_caps = super::RecordNote::SyscallsUnavailable {
            why: "this process has neither CAP_BPF nor CAP_PERFMON".into(),
            needs_capabilities: true,
        }
        .to_string();
        assert!(
            missing_caps.contains(&crate::backend::syscall_engines::bpf::setcap_command()),
            "{missing_caps}"
        );

        let missing_btf = super::RecordNote::SyscallsUnavailable {
            why: "the kernel's BTF, /sys/kernel/btf/vmlinux, is missing".into(),
            needs_capabilities: false,
        }
        .to_string();
        assert!(!missing_btf.contains("setcap"), "{missing_btf}");
    }

    #[test]
    fn attached_perf_source_applies_live_program_bias_for_function_breakpoints() {
        use super::super::{RecordOptions, SampleSource};

        let pid = std::process::id();
        let Some(live_bias) = super::perf::program_bias(pid) else {
            return;
        };
        let options = RecordOptions {
            source: SampleSource::Function {
                symbol: "main".into(),
            },
            ..RecordOptions::default()
        };
        let (_program, source, calls) = super::attached_perf_source(pid, &options)
            .expect("resolve main in current test binary");
        let calls = calls.expect("breakpoint plan");
        assert_eq!(calls.bias, live_bias);
        assert!(matches!(
            source,
            super::perf::Source::Breakpoint { address, .. } if address == calls.loaded().get()
        ));
    }
}
