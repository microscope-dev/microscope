use std::os::fd::BorrowedFd;
use std::sync::atomic::Ordering;
use std::time::Duration;

use super::super::budget::{Budget, Model, Observation, WARM_UP};
use super::super::collector::{Collector, ProbeSelection};
use super::super::ladder::{HOLD, Ladder, Move, Period};
use super::super::record::{self};
use super::super::tasks::{self, Live, Reads, Snapshot, Snapshotter};
use super::super::{Cuts, Profile, RecordError, RecordOptions, SampleSource};

use super::super::syscall_trace::SyscallTrace;
use crate::backend::bpf::sampler::{Epoch, Shared, Thin};
use crate::backend::perf;
use crate::capture::records::{GapReason, MarkerKind};
use crate::model::Pid;

use super::{EARLY_DRAINS, Save, WALK_REFRESH, WATERMARK_DELAY, Walker, Watch, monotonic};

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "the recording loop keeps collection, processing, and publication in order"
)]
pub(super) fn drive(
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
    let ended = || crate::backend::readable_fd(exit, Duration::ZERO);
    processor.set_up();
    let any_started = !started.is_empty();
    let mut pacer = options
        .budget
        .filter(|_| any_started)
        .map(|budget| Pacer::new(budget, monotonic(), processor, syscalls, thin, options));
    let access_table = events.access_table();
    let mut snapshots: Vec<Snapshots> = started
        .iter()
        .filter_map(|&pid| snapshotters(access_table.access(pid), options))
        .collect();
    let mut probes = started
        .first()
        .copied()
        .filter(|_| options.probes != ProbeSelection::Off)
        .map(|pid| {
            Collector::with_access(
                access_table.access(pid),
                options.probes.clone(),
                options.probe_timeout,
            )
        });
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
            let mut wait = drain_wait(
                walker.is_some() || processor.has_live_jsc(),
                watched,
                options.budget.is_some(),
                begun.elapsed(),
            )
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
                false,
                &mut pending_save,
                &mut pending_cut,
                &mut segments,
            );
        }

        if started && published.elapsed() >= publish {
            if !segmented && pending_save.is_none() {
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
            true,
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
    flush: bool,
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
        .is_some_and(|at| flush || processor.observed(at));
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

fn snapshotters(
    access: crate::process_atlas::ProcessAccess,
    options: &RecordOptions,
) -> Option<Snapshots> {
    let reads = Reads {
        tasks: true,
        threads: true,
    };
    options
        .snapshots
        .map(|every| Snapshots::new(access, every, !options.snapshots_stop(), reads, options))
}

pub(super) fn fell_behind(late: Duration, took: Duration, every: Duration) -> Option<String> {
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
    fn new(
        access: crate::process_atlas::ProcessAccess,
        every: Duration,
        live: bool,
        reads: Reads,
        options: &RecordOptions,
    ) -> Self {
        let pid = access.pid();
        let debug_files = crate::DebugFileOptions {
            directories: options.debug_directories.clone(),
            ..crate::DebugFileOptions::default()
        };

        let program = crate::backend::process_path(pid)
            .unwrap_or_else(|| crate::backend::process_executable_path(pid));
        let loading = std::thread::Builder::new()
            .name("microscope-snapshot-load".into())
            .spawn(move || Snapshotter::with_access(access, &program, &debug_files));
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

pub(super) fn nanoseconds(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos())
        .unwrap_or(u64::MAX)
        .max(1)
}

pub(super) struct Pacer<'a> {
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
            cpu: crate::backend::process_cpu(),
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
            ((kept as f64) / self.share.max(super::super::budget::FEWEST_SHARE))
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
        let cpu = crate::backend::process_cpu();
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
            if let Some(warning) = self.model.take_over_budget_warning() {
                let text = warning.to_string();
                record!("record: budget: {text}");
                processor
                    .builder()
                    .marker(now.cast_signed(), MarkerKind::Budget, &text);
            }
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

pub(super) fn percent(share: f64) -> String {
    let percent = share * 100.0;
    if percent >= 10.0 {
        format!("{percent:.0}%")
    } else if percent >= 0.1 {
        format!("{percent:.1}%")
    } else {
        format!("{percent:.4}%")
    }
}

fn drain_wait(eager: bool, watched: bool, has_budget: bool, since_start: Duration) -> Duration {
    if eager {
        if since_start < EARLY_DRAINS {
            Duration::from_millis(1)
        } else {
            WALK_REFRESH
        }
    } else if !watched && has_budget {
        Duration::from_millis(250)
    } else {
        Duration::from_millis(100)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn eager_drains_wake_early_for_live_runtimes() {
        assert_eq!(
            drain_wait(true, false, false, Duration::ZERO),
            Duration::from_millis(1)
        );
        assert_eq!(drain_wait(true, false, false, EARLY_DRAINS), WALK_REFRESH);
        assert_eq!(
            drain_wait(false, false, false, Duration::ZERO),
            Duration::from_millis(100)
        );
        assert_eq!(
            drain_wait(false, false, true, Duration::ZERO),
            Duration::from_millis(250)
        );
    }
}
