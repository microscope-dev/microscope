use std::path::Path;

use crate::analysis::{Granularity, Keys, OffCpuLane, Query, Source};
use crate::capture::{
    Capture, file,
    records::{AccountKind, FrameKind, GapReason, MarkerKind, NONE, Truncation},
};

use super::record::{self};
use super::session;
use super::{
    CallNode, CommandIdentity, FunctionCost, IBS_STALLS_EVENT, IBS_STALLS_UNIT, OffCpuInterval,
    ProfileEvent, ProfileFileError, ProfileTask, ProfileThread, ReadProfile, RecordError,
    RecordedEventInfo, SampledStack, SourceFrame, StackEnding, StackView, SymbolRewrite,
    TaskWaitStack, command_setting, query,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub(super) capture: std::sync::Arc<Capture>,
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

    #[must_use]
    pub fn portable_manifest(&self) -> Option<serde_json::Value> {
        super::portable::portable_manifest(self)
    }

    pub fn bundle_portable_code(&mut self, include_source: bool) -> super::PortableManifest {
        super::portable::bundle_portable_code(self, include_source)
    }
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
        for &id in &capture.functions.name {
            if id != NONE {
                let text = capture.string(id);
                if !text.is_empty() {
                    interned.entry(text.to_owned()).or_insert(id);
                }
            }
        }
        for index in 0..capture.functions.len() {
            let Some(&name_id) = capture.functions.name.get(index) else {
                continue;
            };
            let orig = capture.string(name_id);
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
                if let Some(slot) = capture.functions.name.get_mut(index) {
                    *slot = id;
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
                    let name = name.strip_prefix(super::TAGGED_EVENT).unwrap_or(name);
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
                    helper: name == IBS_STALLS_EVENT || name.starts_with(super::TAGGED_EVENT),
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
        for (idx, &w) in self.capture.samples.weight.iter().enumerate() {
            if self.capture.sample_events.get(idx).copied().unwrap_or(0) == event {
                count = count.saturating_add(1);
                weight = weight.saturating_add(w);
            }
        }
        (count, weight)
    }

    /// Total weight of samples taken strictly before `cutoff_ns` (monotonic ns),
    /// optionally restricted to one recorded event index.
    #[must_use]
    pub fn weight_before(&self, cutoff_ns: i64, event: Option<u32>) -> u64 {
        let mut weight = 0_u64;
        for (idx, (&time, &w)) in self
            .capture
            .samples
            .time
            .iter()
            .zip(&self.capture.samples.weight)
            .enumerate()
        {
            if let Some(ev) = event
                && self.capture.sample_events.get(idx).copied().unwrap_or(0) != ev
            {
                continue;
            }
            if time < cutoff_ns {
                weight = weight.saturating_add(w);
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

    /// The percentage of the run `event` was sampled for, if the CPU had too few counters.
    #[must_use]
    pub fn sampled_share(&self, event: u32) -> Option<&str> {
        self.setting(&super::sampled_share(event))
    }

    #[must_use]
    pub fn settings(&self) -> Vec<(&str, &str)> {
        let capture = &self.capture;
        capture
            .settings
            .iter()
            .map(|setting| (capture.string(setting.key), capture.string(setting.value)))
            .collect()
    }

    #[must_use]
    pub fn span(&self) -> (i64, i64) {
        self.capture.span()
    }

    #[must_use]
    pub fn total_weight(&self) -> u64 {
        if self.capture.sample_events.is_empty() {
            return self.capture.samples.weight.iter().copied().sum();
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
                process: thread.process,
                pid: capture.process(thread.process).pid,
                tid: thread.tid,
                name: Some(capture.string(thread.name))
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
            let row = range.thread;
            let thread = threads.entry(row).or_insert_with(|| new(row));
            for (idx, &w) in samples.weight.iter().enumerate() {
                if events.get(idx).copied().unwrap_or(0) == 0 {
                    thread.samples += 1;
                    thread.weight += w;
                }
            }
        }

        for range in &capture.zone_ranges {
            let row = range.thread;
            threads.entry(row).or_insert_with(|| new(row)).zones += u64::from(range.count);
        }

        for range in &capture.off_cpu_ranges {
            let row = range.thread;
            let thread = threads.entry(row).or_insert_with(|| new(row));
            for interval in capture.thread_off_cpu(range) {
                let total = if interval.preempted == 0 {
                    &mut thread.blocked
                } else {
                    &mut thread.preempted
                };
                *total += interval.duration;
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
        let name = self.capture.string(record.name);
        if !name.is_empty() {
            return Some(CommandIdentity::Comm(name));
        }

        self.capture
            .threads
            .iter()
            .find(|thread| thread.process == process && thread.tid == record.pid)
            .map(|thread| self.capture.string(thread.name))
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

    /// How many samples lack what BPF read of their Python, JavaScript or Go stacks.
    #[must_use]
    pub fn runtime_stacks_lost(&self) -> u64 {
        self.capture
            .account(crate::capture::records::AccountKind::InterpretedLost as u32)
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

    /// Whether some code was compiled with line tables and no more. An inlined
    /// function then has neither a path in its name nor a declaration.
    #[must_use]
    pub fn has_line_tables_only(&self) -> bool {
        let capture = &self.capture;
        let bare = |function: u32| {
            capture
                .functions
                .get(function as usize)
                .is_some_and(|function| {
                    let name = capture.string(function.name);
                    let path = name.split('<').next().unwrap_or_default();
                    function.file == NONE
                        && !path.is_empty()
                        && !path.contains("::")
                        && !path.contains('.')
                })
        };

        (0..capture.frames.len())
            .filter_map(|frame| u32::try_from(frame).ok())
            .map(|frame| capture.frame_lines(frame))
            .any(|lines| {
                let inlined = lines.len().saturating_sub(1);
                lines.iter().take(inlined).any(|line| bare(line.function))
            })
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
            .weight
            .iter()
            .map(|&weight| weight as f64)
            .fold((0.0_f64, 0.0_f64), |(sum, squares), weight| {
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
            .map(|gap| (gap.start, gap.end))
            .collect()
    }

    #[must_use]
    pub fn paused(&self, reason: GapReason) -> Vec<(i64, i64)> {
        self.capture
            .gaps
            .iter()
            .filter(|gap| gap.reason == reason as u8)
            .map(|gap| (gap.start, gap.end))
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

    pub(super) fn markers(&self, kind: MarkerKind) -> Vec<(i64, String)> {
        let capture = &self.capture;
        capture
            .markers
            .iter()
            .filter(|marker| marker.kind == kind as u8)
            .map(|marker| (marker.time, capture.string(marker.text).to_owned()))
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
            let (pid, tid) = ids_of(capture, range.thread);
            intervals.extend(
                capture
                    .thread_off_cpu(range)
                    .iter()
                    .map(|interval| OffCpuInterval {
                        pid,
                        tid,
                        time: interval.time,
                        duration: interval.duration,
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

    /// The stack of each sample of the event the recording is of.
    #[must_use]
    pub fn stacks(&self) -> Vec<SampledStack> {
        let capture = &self.capture;
        let mut stacks = Vec::with_capacity(capture.samples.len());

        for range in &capture.sample_ranges {
            let (pid, tid) = ids_of(capture, range.thread);
            let events = capture.thread_sample_events(range);
            for (index, sample) in capture.thread_samples(range).iter().enumerate() {
                if events.get(index).is_some_and(|&event| event != 0) {
                    continue;
                }
                let (functions, ending) = self.names(sample.stack);
                let task = capture.tasks.number.get(sample.task as usize).copied();
                stacks.push(SampledStack {
                    task,
                    pid,
                    tid,
                    time: sample.time,
                    weight: sample.weight,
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
                let task = capture.task(wait.task);
                let (functions, ending) = self.names(wait.stack);
                TaskWaitStack {
                    noun: capture.string(task.runtime).to_owned(),
                    task: task.number,
                    time: wait.time,
                    weight: wait.weight,
                    state: capture.string(wait.state).to_owned(),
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

        for sample in capture.main_samples() {
            if let Some(weight) = weights.get_mut(sample.task as usize) {
                weight.0 += sample.weight;
            }
        }

        for wait in &capture.task_waits {
            if let Some(weight) = weights.get_mut(wait.task as usize) {
                weight.1 += wait.weight;
            }
        }

        capture
            .tasks
            .iter()
            .zip(weights)
            .zip(0_u32..)
            .map(|((task, (weight, waited)), row)| {
                let labels = match task.labels {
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
                    noun: capture.string(task.runtime).to_owned(),
                    number: task.number,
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

    pub(super) fn names(&self, stack: u32) -> (Vec<String>, StackEnding) {
        let capture = &self.capture;
        let mut functions = Vec::new();
        let mut ending = StackEnding::Complete;
        for frame in capture.stack_frames(stack) {
            let record = capture.frame(frame);
            if record.kind == FrameKind::Truncated as u8 {
                let reason =
                    Truncation::from_number(record.address).map_or("unknown", Truncation::describe);
                ending = StackEnding::Truncated(reason.to_owned());
                continue;
            }

            let lines = capture.frame_lines(frame);
            if lines.is_empty() {
                functions.push(self.address_name(frame));
            }

            for line in lines {
                functions.push(function_name(capture, line.function).to_owned());
            }
        }

        (functions, ending)
    }

    fn address_name(&self, frame: u32) -> String {
        crate::analysis::address_name(&self.capture, frame)
    }

    /// Whether each process last mapped the counted code of `program` where the breakpoint
    /// assumed. The kernel may map a static PIE somewhere else first, to find an aligned
    /// address, and V8 copies its builtins, but not the rest of the program.
    pub(super) fn check_bias(
        &self,
        program: &Path,
        calls: super::calls::Calls,
    ) -> Result<(), RecordError> {
        let expected = calls.bias.get();
        let program =
            session::which(program).and_then(|program| std::fs::canonicalize(program).ok());
        let capture = &self.capture;
        let mut latest = std::collections::BTreeMap::new();

        for mapping in &capture.mappings {
            let Some(module) = capture.modules.get(mapping.module as usize) else {
                continue;
            };
            let path = capture.string(module.path);
            let loaded = crate::LoadBias::new(mapping.bias).wrapping_load(calls.address);
            if program.as_deref() == Some(Path::new(path))
                && (mapping.start..mapping.end).contains(&loaded.get())
            {
                let last = latest
                    .entry(mapping.process)
                    .or_insert((mapping.time, mapping.bias));
                if mapping.time >= last.0 {
                    *last = (mapping.time, mapping.bias);
                }
            }
        }

        match latest.values().find(|(_, bias)| *bias != expected) {
            Some(&(_, actual)) => Err(RecordError::Misplaced { expected, actual }),
            None => Ok(()),
        }
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "Capture::validate checks every line's function, and line keys come from lines"
)]
pub(super) fn function_name(capture: &Capture, function: u32) -> &str {
    debug_assert!(
        (function as usize) < capture.functions.len(),
        "function {function} of {}",
        capture.functions.len(),
    );
    capture.string(capture.functions.name[function as usize])
}

fn ids_of(capture: &Capture, thread: u32) -> (u32, u32) {
    let row = capture.thread(thread);
    (capture.process(row.process).pid, row.tid)
}

impl Profile {
    #[must_use]
    pub fn inspect(&self) -> crate::analysis::inspect::Inspection {
        crate::analysis::inspect::inspect(&self.capture)
    }

    #[must_use]
    pub fn recorded_command(&self) -> Option<crate::analysis::inspect::InspectedCommand> {
        crate::analysis::inspect::recorded_command(&self.capture)
    }
}

#[cfg(test)]
mod inspect_tests {
    use super::Profile;
    use crate::analysis::inspect::{ARGUMENTS, arguments_setting};
    use crate::analysis::inspect::{InspectedCommand, TIME_BINS};
    use crate::capture::builder::CaptureBuilder;
    use crate::capture::records::{FrameKind, NONE, Truncation};
    use crate::model::{Pid, Tid};
    use crate::profiler::{command_setting, encode_cmdline};

    #[test]
    fn arguments_keep_their_boundaries() {
        let cases: [(&[u8], &str); 5] = [
            (b"", "[]"),
            (b"\0\0", "[]"),
            (b"rg\0-e\0a b\0", r#"["rg","-e","a b"]"#),
            (b"cmd\0\0last\0\0\0", r#"["cmd","","last"]"#),
            (b"no-terminator", r#"["no-terminator"]"#),
        ];
        for (cmdline, expected) in cases {
            assert_eq!(encode_cmdline(cmdline), expected, "{cmdline:?}");
        }
    }

    #[test]
    fn command_prefers_arguments_and_falls_back_to_text() {
        let mut builder = CaptureBuilder::new();
        builder.process(Pid::new(1), 0);
        builder.process(Pid::new(2), 0);
        builder.setting(&command_setting(0), "rg -e a b");
        builder.setting(&arguments_setting(0), &encode_cmdline(b"rg\0-e\0a b\0"));
        builder.setting(&command_setting(1), "old style");
        builder.setting(&arguments_setting(1), "not json");
        let inspection = Profile::from_capture(builder.finish()).inspect();

        let first = InspectedCommand {
            arguments: Some(vec!["rg".into(), "-e".into(), "a b".into()]),
            text: "rg -e a b".into(),
        };
        assert_eq!(inspection.command, Some(first.clone()));
        assert_eq!(inspection.processes[0].command, Some(first));
        assert_eq!(
            inspection.processes[1].command,
            Some(InspectedCommand {
                arguments: None,
                text: "old style".into()
            })
        );
    }

    #[test]
    fn a_trace_without_processes_uses_the_program_it_ran() {
        let mut builder = CaptureBuilder::new();
        builder.setting(ARGUMENTS, r#"["/bin/true","x y"]"#);
        let inspection = Profile::from_capture(builder.finish()).inspect();

        assert_eq!(
            inspection.command,
            Some(InspectedCommand {
                arguments: Some(vec!["/bin/true".into(), "x y".into()]),
                text: "/bin/true x y".into(),
            })
        );
    }

    #[test]
    fn depths_count_frames_but_not_truncation_markers() {
        let mut builder = CaptureBuilder::new();
        let thread = builder.thread(Pid::new(1), Tid::new(1), 0);
        let module = builder.module("/bin/app", Some("abcd"), [1; 16], 4096);
        let other = builder.module("/lib/other.so", None, [2; 16], 10);
        let a = builder.frame(FrameKind::Native, module, 0x10, 0);
        let b = builder.frame(FrameKind::Native, module, 0x20, 0);
        let c = builder.frame(FrameKind::Native, other, 0x30, 0);
        let cut = builder.truncation(Truncation::StackCopyExhausted, module);

        let deep = builder.stack(&[c, b, a]);
        let shallow = builder.stack(&[a]);
        let cut_short = builder.stack(&[cut, b, a]);
        for (time, stack) in [
            (0, deep),
            (1, deep),
            (2, shallow),
            (3, cut_short),
            (4, NONE),
        ] {
            builder.sample(thread, time, 1, stack, NONE);
        }
        let inspection = Profile::from_capture(builder.finish()).inspect();

        assert_eq!(inspection.depths, vec![1, 1, 1, 2]);
        assert_eq!(inspection.distinct_stacks, 4);
        assert_eq!(inspection.frames, 4);

        let modules: Vec<_> = inspection
            .modules
            .iter()
            .map(|module| {
                (
                    module.path.as_str(),
                    module.build_id.as_deref(),
                    module.size,
                    module.frames,
                )
            })
            .collect();
        assert_eq!(
            modules,
            vec![
                ("/bin/app", Some("abcd"), 4096, 3),
                ("/lib/other.so", None, 10, 1)
            ]
        );
    }

    #[test]
    fn samples_fall_in_equal_slices_of_the_span() {
        let mut builder = CaptureBuilder::new();
        let thread = builder.thread(Pid::new(1), Tid::new(1), 0);

        builder.setting("start", "1000");
        builder.setting("end", "1599");
        for time in [1000, 1009, 1010, 1300, 1589, 1590, 1599] {
            builder.sample(thread, time, 1, NONE, NONE);
        }
        let inspection = Profile::from_capture(builder.finish()).inspect();

        let mut expected = vec![0; TIME_BINS];
        expected[0] = 2;
        expected[1] = 1;
        expected[30] = 1;
        expected[58] = 1;
        expected[59] = 2;
        assert_eq!(inspection.over_time, expected);
        assert_eq!(inspection.depths, vec![7]);
    }

    #[test]
    fn empty_profiles_have_no_time_slices() {
        let empty = Profile::from_capture(CaptureBuilder::new().finish()).inspect();
        assert!(empty.over_time.is_empty());
        assert!(empty.depths.is_empty());
        assert_eq!(empty.command, None);
    }
}
