mod finish;
mod merge;

pub use merge::{CaptureMerger, Remap};

use std::collections::BTreeMap;

use foldhash::HashMap;

use super::Capture;
use super::records::{
    Frame, FrameKind, Function, Gap, GapReason, Line, Mapping, Marker, MarkerKind, Module, NONE,
    OFF_CPU_BEGAN_UNSEEN, OFF_CPU_ENDED_UNSEEN, OffCpu, Plot, Process, Range, Sample, Site, Stack,
    Syscall, SyscallErrno, SyscallNote, SyscallStat, Task, TaskWait, Thread, Truncation, UNSEEN,
    ZONE_BEGAN_UNSEEN, ZONE_ENDED_UNSEEN, Zone,
};

use crate::image::{StrId, StringsBuilder};
use crate::model::{Pid, Tid};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineInput<'a> {
    pub function: &'a str,
    pub file: Option<&'a str>,
    pub line: u32,
    pub column: u32,

    pub declared: Option<(&'a str, u32)>,

    pub role: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterpretedPlace<'a> {
    pub function: &'a str,
    pub file: Option<&'a str>,
    pub line: u32,
    pub declared: Option<(&'a str, u32)>,
}

/// Accumulates and deduplicates capture rows before assembling a `Capture`
/// (`finish` validates in debug builds; `finish_read` validates unconditionally).
///
/// Tracks live vs. ended `Pid` and `Tid` lifetimes separately so OS ID reuse
/// across time resolves to distinct rows, and deduplicates modules, frames,
/// stacks, functions, and tasks on insertion.
#[derive(Debug, Default, Clone)]
pub struct CaptureRecorder {
    pub(super) strings: StringsBuilder,
    pub(super) settings: BTreeMap<String, String>,
    pub(super) modules: Vec<Module>,
    pub(super) module_index: HashMap<(u32, u32, [u8; 16]), u32>,
    pub(super) processes: Vec<Process>,
    pub(super) live_processes: HashMap<Pid, u32>,

    pub(super) ended_processes: HashMap<Pid, Vec<u32>>,
    pub(super) threads: Vec<Thread>,
    pub(super) live_threads: BTreeMap<Tid, u32>,
    pub(super) ended_threads: HashMap<Tid, Vec<u32>>,
    pub(super) mappings: Vec<Mapping>,
    pub(super) frames: Vec<Frame>,
    pub(super) frame_index: HashMap<(u64, u32, u8), u32>,
    pub(super) stacks: Vec<Stack>,
    pub(super) stack_index: HashMap<(u32, u32), u32>,
    pub(super) samples: Vec<Vec<(Sample, u32)>>,
    pub(super) off_cpu: Vec<Vec<OffCpu>>,
    pub(super) accounts: BTreeMap<u32, u64>,
    pub(super) symbols: HashMap<u32, Range>,
    pub(super) lines: Vec<Line>,
    pub(super) functions: Vec<Function>,
    pub(super) function_index: HashMap<(u32, u32, u32, u32), u32>,
    pub(super) sites: Vec<Site>,

    pub(super) zones: BTreeMap<u32, Vec<Zone>>,
    pub(super) plots: Vec<Plot>,
    pub(super) markers: Vec<Marker>,
    pub(super) tasks: Vec<Task>,
    pub(super) task_index: HashMap<(u32, u64), u32>,
    pub(super) task_waits: Vec<TaskWait>,
    pub(super) gaps: Vec<Gap>,
    pub(super) syscalls: Vec<Syscall>,
    pub(super) syscall_blobs: Vec<u8>,
    pub(super) syscall_notes: Vec<SyscallNote>,
    pub(super) syscall_stats: Vec<SyscallStat>,
    pub(super) syscall_errnos: Vec<SyscallErrno>,
}

const fn covers(process: &Process, time: i64) -> bool {
    process.start <= time && time <= process.end
}

pub(super) const fn overlap(a: (i64, i64), b: (i64, i64)) -> bool {
    a.0 <= b.1 && b.0 <= a.1
}

const fn call_time(call: &Syscall) -> i64 {
    if call.exited == UNSEEN {
        call.entered
    } else {
        call.exited
    }
}

fn interpreted_key(place: &InterpretedPlace<'_>) -> String {
    let file = place.file.unwrap_or_default();
    let elsewhere = place
        .declared
        .map(|(declared, _)| declared)
        .filter(|declared| place.file != Some(*declared));
    format!(
        "{}\t{}\t{}\t{}{file}{}{}",
        place.line,
        place.declared.map_or(-1, |(_, line)| i64::from(line)),
        file.len(),
        match (place.file, elsewhere) {
            (_, Some(_)) => 2,
            (Some(_), None) => 1,
            (None, None) => 0,
        },
        elsewhere.map_or_else(String::new, |declared| format!(
            "{}\t{declared}",
            declared.len()
        )),
        place.function
    )
}

pub type CaptureBuilder = CaptureRecorder;

impl CaptureRecorder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn string(&mut self, text: &str) -> u32 {
        let text = text.split('\0').next().unwrap_or_default();
        self.strings.push(text).map_or(NONE, |StrId(id)| id)
    }

    fn optional(&mut self, text: Option<&str>) -> u32 {
        text.map_or(NONE, |text| self.string(text))
    }

    pub fn setting(&mut self, key: &str, value: &str) {
        self.settings.insert(key.to_owned(), value.to_owned());
    }

    #[must_use]
    pub fn setting_value(&self, key: &str) -> Option<&str> {
        self.settings.get(key).map(String::as_str)
    }

    #[must_use]
    pub fn module_build_id(&self, module: u32) -> Option<&str> {
        let row = self.modules.get(module as usize)?;
        (row.build_id != NONE).then(|| self.strings.get(StrId(row.build_id)))
    }

    pub fn module(
        &mut self,
        path: &str,
        build_id: Option<&str>,
        digest: [u8; 16],
        size: u64,
    ) -> u32 {
        let path = self.string(path);
        let build_id = self.optional(build_id);
        if let Some(&module) = self.module_index.get(&(path, build_id, digest)) {
            return module;
        }

        let module = index(self.modules.len());
        self.modules.push(Module {
            path,
            build_id,
            digest,
            size,
        });
        self.module_index.insert((path, build_id, digest), module);
        module
    }

    pub fn process(&mut self, pid: Pid, time: i64) -> u32 {
        if let Some(&process) = self.live_processes.get(&pid) {
            return process;
        }

        let ended = self.ended_processes.get(&pid).into_iter().flatten();
        if let Some(&process) = ended
            .rev()
            .find(|&&row| covers(own(&self.processes, row), time))
        {
            return process;
        }

        let process = index(self.processes.len());
        self.processes.push(Process {
            pid: pid.get(),
            name: NONE,
            start: time,
            end: time,
        });
        self.live_processes.insert(pid, process);
        process
    }

    #[must_use]
    pub fn process_end(&self, pid: Pid) -> Option<i64> {
        let process = *self.ended_processes.get(&pid)?.last()?;
        Some(own(&self.processes, process).end)
    }

    pub fn process_name(&mut self, process: u32, name: &str) {
        let name = self.string(name);
        own_mut(&mut self.processes, process).name = name;
    }

    pub fn process_exit(&mut self, pid: Pid, time: i64) {
        if let Some(process) = self.live_processes.remove(&pid) {
            own_mut(&mut self.processes, process).end = time;
            self.ended_processes.entry(pid).or_default().push(process);
            let ended: Vec<Tid> = self
                .live_threads
                .iter()
                .filter(|(_, thread)| own(&self.threads, **thread).process == process)
                .map(|(tid, _)| *tid)
                .collect();

            for tid in ended {
                self.thread_exit(tid, time);
            }
        }
    }

    pub fn thread(&mut self, pid: Pid, tid: Tid, time: i64) -> u32 {
        if let Some(&thread) = self.live_threads.get(&tid) {
            let thread_record = own_mut(&mut self.threads, thread);
            if own(&self.processes, thread_record.process).pid == pid.get() {
                if thread_record.end < time {
                    thread_record.end = time;
                }

                return thread;
            }

            self.live_threads.remove(&tid);
        }

        let ended = self.ended_threads.get(&tid).into_iter().flatten();
        if let Some(&thread) = ended.rev().find(|&&row| {
            let thread = own(&self.threads, row);
            thread.start <= time
                && time <= thread.end
                && own(&self.processes, thread.process).pid == pid.get()
        }) {
            return thread;
        }

        let process = self.process(pid, time);
        let record = own_mut(&mut self.processes, process);
        if record.end < time {
            record.end = time;
        }

        let thread = index(self.threads.len());
        self.threads.push(Thread {
            process,
            tid: tid.get(),
            name: NONE,
            start: time,
            end: time,
        });
        self.samples.push(Vec::new());
        self.off_cpu.push(Vec::new());
        self.live_threads.insert(tid, thread);
        thread
    }

    pub fn thread_name(&mut self, thread: u32, name: &str) {
        let name = self.string(name);
        own_mut(&mut self.threads, thread).name = name;
    }

    pub fn inherit_name(&mut self, thread: u32, from: Tid) {
        let Some(&maker) = self.live_threads.get(&from) else {
            return;
        };
        let name = own(&self.threads, maker).name;
        let thread = own_mut(&mut self.threads, thread);
        if thread.name == NONE {
            thread.name = name;
        }
    }

    pub fn thread_exit(&mut self, tid: Tid, time: i64) {
        if let Some(thread) = self.live_threads.remove(&tid) {
            self.ended_threads.entry(tid).or_default().push(thread);
            let thread = own_mut(&mut self.threads, thread);
            if thread.end < time {
                thread.end = time;
            }
        }
    }

    pub fn mapping(&mut self, mapping: Mapping) {
        self.mappings.push(mapping);
    }

    pub fn frame(&mut self, kind: FrameKind, module: u32, address: u64, role: u8) -> u32 {
        let key = (address, module, kind as u8);
        if let Some(&frame) = self.frame_index.get(&key) {
            return frame;
        }

        let frame = index(self.frames.len());
        self.frames.push(Frame {
            address,
            module,
            kind: kind as u8,
            role,
        });
        self.frame_index.insert(key, frame);
        frame
    }

    #[must_use]
    pub fn frames(&self) -> &[Frame] {
        &self.frames
    }

    pub fn set_frame_role(&mut self, frame: u32, role: u8) {
        if let Some(entry) = self.frames.get_mut(frame as usize) {
            entry.role = role;
        }
    }

    /// Rewrites an existing native frame in place as an interpreted frame
    /// (for example late-symbolized JSC jitdump or Bun AOT JavaScript code)
    /// and attaches its symbolized line entry.
    pub fn promote_to_interpreted(&mut self, frame: u32, place: &InterpretedPlace<'_>) {
        let key = interpreted_key(place);
        let name = self.string(&key);
        if let Some(entry) = self.frames.get_mut(frame as usize) {
            entry.kind = FrameKind::Interpreted as u8;
            entry.module = NONE;
            entry.address = u64::from(name);
            entry.role = 0;
        }
        let line = LineInput {
            function: place.function,
            file: place.file,
            line: place.line,
            column: 0,
            declared: place.declared,
            role: 0,
        };
        self.symbolize(frame, NONE, &[line]);
    }

    pub fn truncation(&mut self, reason: Truncation, module: u32) -> u32 {
        self.frame(FrameKind::Truncated, module, reason as u64, 0)
    }

    pub fn awaited(&mut self, text: &str) -> u32 {
        let name = self.string(text);
        let frame = self.frame(FrameKind::Awaited, NONE, u64::from(name), 0);
        if !self.symbolized(frame) {
            let line = LineInput {
                function: text,
                file: None,
                line: 0,
                column: 0,
                declared: None,
                role: 0,
            };

            self.symbolize(frame, NONE, &[line]);
        }

        frame
    }

    pub fn interpreted(&mut self, place: &InterpretedPlace<'_>) -> u32 {
        let key = interpreted_key(place);
        let name = self.string(&key);
        let frame = self.frame(FrameKind::Interpreted, NONE, u64::from(name), 0);
        if !self.symbolized(frame) {
            let line = LineInput {
                function: place.function,
                file: place.file,
                line: place.line,
                column: 0,
                declared: place.declared,
                role: 0,
            };

            self.symbolize(frame, NONE, &[line]);
        }

        frame
    }

    pub fn child(&mut self, parent: u32, frame: u32) -> u32 {
        debug_assert!(
            parent == NONE || (parent as usize) < self.stacks.len(),
            "stack parent {parent} is not among the {} stacks",
            self.stacks.len()
        );
        debug_assert!(
            (frame as usize) < self.frames.len(),
            "stack frame {frame} is not among the {} frames",
            self.frames.len()
        );
        if let Some(&stack) = self.stack_index.get(&(parent, frame)) {
            return stack;
        }

        let stack = index(self.stacks.len());
        self.stacks.push(Stack { parent, frame });
        self.stack_index.insert((parent, frame), stack);
        stack
    }

    pub fn stack(&mut self, frames: &[u32]) -> u32 {
        frames
            .iter()
            .rev()
            .fold(NONE, |parent, frame| self.child(parent, *frame))
    }

    pub fn sample(&mut self, thread: u32, time: i64, weight: u64, stack: u32, task: u32) {
        self.sample_with_event(thread, time, weight, stack, task, 0);
    }

    pub fn sample_with_event(
        &mut self,
        thread: u32,
        time: i64,
        weight: u64,
        stack: u32,
        task: u32,
        event: u32,
    ) {
        debug_assert!(
            stack == NONE || (stack as usize) < self.stacks.len(),
            "a sample of thread {thread} at {time} has stack {stack}, not among the {} stacks",
            self.stacks.len()
        );
        debug_assert!(
            task == NONE || (task as usize) < self.tasks.len(),
            "a sample of thread {thread} at {time} has task {task}, not among the {} tasks",
            self.tasks.len()
        );
        own_mut(&mut self.samples, thread).push((
            Sample {
                time,
                weight,
                stack,
                task,
            },
            event,
        ));
    }

    #[must_use]
    pub fn sample_weight(&self) -> u64 {
        self.samples
            .iter()
            .flatten()
            .filter(|(_, event)| *event == 0)
            .fold(0, |total, (sample, _)| total.saturating_add(sample.weight))
    }

    #[must_use]
    pub fn primary_sample_count(&self) -> u64 {
        u64::try_from(
            self.samples
                .iter()
                .flatten()
                .filter(|(_, event)| *event == 0)
                .count(),
        )
        .unwrap_or(u64::MAX)
    }

    pub fn scale_samples(&mut self, scale: impl Fn(i64) -> Option<(u64, u64)>) {
        for (sample, _) in self.samples.iter_mut().flatten() {
            if let Some((of, kept)) = scale(sample.time) {
                let weight = u128::from(sample.weight) * u128::from(of) / u128::from(kept);
                sample.weight = u64::try_from(weight).unwrap_or(u64::MAX);
            }
        }
    }

    /// Multiplies the weight of `event`'s samples by `of / kept`.
    pub fn scale_event(&mut self, event: u32, (of, kept): (u64, u64)) {
        for (sample, _) in self
            .samples
            .iter_mut()
            .flatten()
            .filter(|(_, own)| *own == event)
        {
            let weight = u128::from(sample.weight) * u128::from(of) / u128::from(kept);
            sample.weight = u64::try_from(weight).unwrap_or(u64::MAX);
        }
    }

    pub fn fit_samples(&mut self, total: u64) -> Option<u64> {
        let weighted = self
            .settings
            .get("weight")
            .is_none_or(|unit| matches!(unit.as_str(), "nanoseconds" | "cycles"));
        let sampled = self.sample_weight();
        if !weighted || sampled == 0 || total == 0 {
            return None;
        }

        for (sample, event) in self.samples.iter_mut().flatten() {
            if *event != 0 {
                continue;
            }
            let weight = u128::from(sample.weight) * u128::from(total) / u128::from(sampled);
            sample.weight = u64::try_from(weight).unwrap_or(u64::MAX);
        }
        Some(sampled)
    }

    /// Attributes unsampled CPU time (`total - sampled`) to a synthetic kernel
    /// frame (`label`) instead of scaling user samples up over missing kernel time.
    ///
    /// Returns the original sampled CPU weight when CPU-weighted (`nanoseconds`
    /// or `cycles`) samples exist; adds the synthetic sample whenever the gap
    /// exceeds 0.5% of `total`.
    pub fn attribute_unsampled(&mut self, total: u64, label: &str) -> Option<u64> {
        let weighted = self
            .settings
            .get("weight")
            .is_none_or(|unit| matches!(unit.as_str(), "nanoseconds" | "cycles"));
        let sampled = self.sample_weight();
        if !weighted || sampled == 0 || total == 0 {
            return None;
        }
        if sampled > total {
            return self.fit_samples(total);
        }

        let missing = total.saturating_sub(sampled);
        if missing > 0 && u128::from(sampled) * 1000 < u128::from(total) * 995 {
            let target = self
                .samples
                .iter()
                .enumerate()
                .find_map(|(thread, samples)| {
                    samples
                        .iter()
                        .rev()
                        .find(|(_, event)| *event == 0)
                        .map(|(sample, _)| (thread, sample.time))
                });
            if let Some((thread, time)) = target {
                let name = self.string(label);
                let frame = self.frame(FrameKind::Kernel, NONE, u64::from(name), 0);
                if !self.symbolized(frame) {
                    self.symbolize(
                        frame,
                        NONE,
                        &[LineInput {
                            function: label,
                            file: None,
                            line: 0,
                            column: 0,
                            declared: None,
                            role: 0,
                        }],
                    );
                }
                let stack = self.stack(&[frame]);
                let thread = u32::try_from(thread).unwrap_or(0);
                self.sample_with_event(thread, time, missing, stack, NONE, 0);
            }
        }
        Some(sampled)
    }

    pub fn claim(&mut self, thread: u32, time: i64, task: u32) -> u64 {
        let mut claimed = 0;

        for (sample, _) in own_mut(&mut self.samples, thread).iter_mut().rev() {
            let at = sample.time;
            if at < time {
                break;
            }

            if at == time && sample.task == NONE {
                sample.task = task;
                claimed += 1;
            }
        }

        claimed
    }

    pub fn off_cpu(&mut self, thread: u32, time: i64, duration: u64, preempted: bool, flags: u8) {
        own_mut(&mut self.off_cpu, thread).push(OffCpu {
            time,
            duration,
            preempted: u8::from(preempted),
            flags,
        });
    }

    pub fn count(&mut self, kind: u32, value: u64) {
        if value > 0 {
            *self.accounts.entry(kind).or_default() += value;
        }
    }

    #[must_use]
    pub fn account(&self, kind: u32) -> u64 {
        self.accounts.get(&kind).copied().unwrap_or(0)
    }

    #[must_use]
    pub fn symbolized(&self, frame: u32) -> bool {
        self.symbols.contains_key(&frame)
    }

    pub fn symbolize(&mut self, frame: u32, module: u32, lines: &[LineInput<'_>]) {
        debug_assert!(
            (frame as usize) < self.frames.len(),
            "symbolizing frame {frame}, not among the {} frames",
            self.frames.len()
        );
        let start = index(self.lines.len());

        for line in lines {
            let name = self.string(line.function);
            let (declared, declared_line) = line
                .declared
                .map_or((NONE, 0), |(file, line)| (self.string(file), line));
            let function = self.function(name, module, (declared, declared_line), line.role);
            let file = self.optional(line.file);
            self.lines.push(Line {
                function,
                file,
                number: line.line,
                column: line.column,
            });
        }

        self.symbols.insert(frame, range(start, lines.len()));
    }

    pub(super) fn function(
        &mut self,
        name: u32,
        module: u32,
        (file, line): (u32, u32),
        role: u8,
    ) -> u32 {
        let key = (name, module, file, line);
        if let Some(&function) = self.function_index.get(&key) {
            return function;
        }

        let function = index(self.functions.len());
        self.functions.push(Function {
            name,
            module,
            file,
            line,
            role,
        });
        self.function_index.insert(key, function);
        function
    }

    pub fn site(&mut self, name: &str, file: &str, line: u32, module: u32, kind: u8) -> u32 {
        let name = self.string(name);
        let file = self.string(file);

        if let Some(position) = self.sites.iter().position(|site| {
            site.name == name
                && site.file == file
                && site.line == line
                && site.module == module
                && site.kind == kind
        }) {
            return index(position);
        }

        let site = index(self.sites.len());
        self.sites.push(Site {
            name,
            file,
            line,
            module,
            kind,
        });
        site
    }

    pub fn zone(&mut self, thread: u32, zone: Zone) {
        self.zones.entry(thread).or_default().push(zone);
    }

    pub fn plot(&mut self, thread: u32, site: u32, time: i64, value: f64) {
        self.plots.push(Plot {
            time,
            value: value.to_bits(),
            site,
            thread,
        });
    }

    pub fn thread_marker(
        &mut self,
        (thread, site): (u32, u32),
        time: i64,
        kind: MarkerKind,
        text: Option<&str>,
    ) {
        let text = self.optional(text);
        self.markers.push(Marker {
            time,
            thread,
            site,
            text,
            kind: kind as u8,
        });
    }

    pub fn task(&mut self, runtime: &str, number: u64, time: i64) -> u32 {
        let runtime = self.string(runtime);
        if let Some(&task) = self.task_index.get(&(runtime, number)) {
            let record = own_mut(&mut self.tasks, task);
            if record.last_seen < time {
                record.last_seen = time;
            }

            return task;
        }

        let task = index(self.tasks.len());
        self.tasks.push(Task {
            runtime,
            number,
            root: NONE,
            labels: NONE,
            first_seen: time,
            last_seen: time,
        });
        self.task_index.insert((runtime, number), task);
        task
    }

    pub fn describe_task(&mut self, task: u32, root: u32, labels: Option<&str>) {
        let labels = self.optional(labels);
        let record = own_mut(&mut self.tasks, task);
        if root != NONE {
            record.root = root;
        }

        if labels != NONE {
            record.labels = labels;
        }
    }

    pub fn marker(&mut self, time: i64, kind: MarkerKind, text: &str) {
        let text = self.string(text);
        self.markers.push(Marker {
            time,
            thread: NONE,
            site: NONE,
            text,
            kind: kind as u8,
        });
    }

    pub fn gap(&mut self, start: i64, end: i64, reason: GapReason) {
        self.gaps.push(Gap {
            start,
            end,
            reason: reason as u8,
        });
    }

    /// Drops events before `time`, clamping spanning `OffCpu`, `Zone`, and
    /// `Gap` intervals to `time` and marking clipped `OffCpu` and `Zone` rows
    /// with `*_BEGAN_UNSEEN`.
    pub fn forget_before(&mut self, time: i64) {
        for samples in &mut self.samples {
            samples.retain(|(sample, _)| sample.time >= time);
        }

        for intervals in &mut self.off_cpu {
            intervals.retain_mut(|interval| {
                let start = interval.time;
                let end = start.saturating_add_unsigned(interval.duration);
                if start < time && end > time {
                    interval.time = time;
                    interval.duration = end.abs_diff(time);
                    interval.flags |= OFF_CPU_BEGAN_UNSEEN;
                }

                end > time || start >= time
            });
        }

        self.gaps.retain_mut(|gap| {
            let (start, end) = (gap.start, gap.end);
            if start < time {
                gap.start = time.min(end);
            }

            end > time || start >= time
        });

        for zones in self.zones.values_mut() {
            zones.retain_mut(|zone| {
                let (start, end) = (zone.start, zone.end);
                if start < time && end > time {
                    zone.start = time;
                    zone.flags |= ZONE_BEGAN_UNSEEN;
                }

                end > time || start >= time
            });
        }

        self.plots.retain(|plot| plot.time >= time);
        self.markers.retain(|marker| marker.time >= time);
        self.task_waits.retain(|wait| wait.time >= time);
        self.forget_syscalls(|at| at >= time);
    }

    /// Drops events at or after `time`, clamping spanning `OffCpu`, `Zone`, and
    /// `Gap` intervals to `time` and marking clipped `OffCpu` and `Zone` rows
    /// with `*_ENDED_UNSEEN`.
    pub fn forget_from(&mut self, time: i64) {
        for samples in &mut self.samples {
            samples.retain(|(sample, _)| sample.time < time);
        }

        for intervals in &mut self.off_cpu {
            intervals.retain_mut(|interval| {
                let start = interval.time;
                let length = time.saturating_sub(start).max(0).unsigned_abs();
                if interval.duration > length {
                    interval.duration = length;
                    interval.flags |= OFF_CPU_ENDED_UNSEEN;
                }
                start < time
            });
        }

        self.gaps.retain_mut(|gap| {
            gap.end = gap.end.min(time);
            gap.start < time
        });

        for zones in self.zones.values_mut() {
            zones.retain_mut(|zone| {
                if zone.end > time {
                    zone.end = time;
                    zone.flags |= ZONE_ENDED_UNSEEN;
                }

                zone.start < time
            });
        }

        self.plots.retain(|plot| plot.time < time);
        self.markers.retain(|marker| marker.time < time);
        self.task_waits.retain(|wait| wait.time < time);
        self.forget_syscalls(|at| at < time);
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "a note counts at most the calls, which `kept_before` has one more entry \
                  than, and the builder's own calls and notes keep bytes in its blobs"
    )]
    fn forget_syscalls(&mut self, keep: impl Fn(i64) -> bool) {
        let mut kept_before = Vec::with_capacity(self.syscalls.len() + 1);
        kept_before.push(0);
        let mut kept = 0;

        for call in &self.syscalls {
            kept += u32::from(keep(call_time(call)));
            kept_before.push(kept);
        }

        let blobs = std::mem::take(&mut self.syscall_blobs);
        let bytes = |start: u32, len: u32| {
            if start == NONE {
                &[][..]
            } else {
                &blobs[start as usize..(start + len) as usize]
            }
        };

        let calls = std::mem::take(&mut self.syscalls);

        for call in calls.into_iter().filter(|call| keep(call_time(call))) {
            self.syscall(call, bytes(call.captures, call.captures_len));
        }

        let notes = std::mem::take(&mut self.syscall_notes);

        for mut note in notes.into_iter().filter(|note| keep(note.time)) {
            note.calls = kept_before[note.calls as usize];
            self.push_note(note, bytes(note.blob, note.blob_len));
        }
    }

    #[must_use]
    pub const fn accounts(&self) -> &BTreeMap<u32, u64> {
        &self.accounts
    }

    pub fn restore_accounts(&mut self, accounts: &BTreeMap<u32, u64>) {
        self.accounts.clone_from(accounts);
    }

    pub fn discount(&mut self, base: &BTreeMap<u32, u64>) {
        for (kind, value) in &mut self.accounts {
            *value = value.saturating_sub(base.get(kind).copied().unwrap_or(0));
        }

        self.accounts.retain(|_, value| *value > 0);
    }

    fn blob(&mut self, bytes: &[u8]) -> (u32, u32) {
        if bytes.is_empty() {
            return (NONE, 0);
        }

        let start = index(self.syscall_blobs.len());
        self.syscall_blobs.extend_from_slice(bytes);
        (start, index(bytes.len()))
    }

    pub fn syscall(&mut self, mut call: Syscall, captures: &[u8]) {
        let (start, len) = self.blob(captures);
        call.captures = start;
        call.captures_len = len;
        self.syscalls.push(call);
    }

    pub fn syscall_note(&mut self, mut note: SyscallNote, bytes: &[u8]) {
        note.calls = index(self.syscalls.len());
        self.push_note(note, bytes);
    }

    pub(super) fn push_note(&mut self, mut note: SyscallNote, bytes: &[u8]) {
        let (start, len) = self.blob(bytes);
        note.blob = start;
        note.blob_len = len;
        self.syscall_notes.push(note);
    }

    pub fn syscall_stat(&mut self, mut stat: SyscallStat, errnos: &[SyscallErrno]) {
        stat.errnos = index(self.syscall_errnos.len());
        stat.errno_count = index(errnos.len());
        self.syscall_errnos.extend_from_slice(errnos);
        self.syscall_stats.push(stat);
    }

    pub fn task_wait(&mut self, task: u32, time: i64, weight: u64, stack: u32, state: &str) {
        let state = self.string(state);
        self.task_waits.push(TaskWait {
            time,
            weight,
            task,
            stack,
            state,
        });
    }

    pub fn syscall_stat_iter(
        &mut self,
        mut stat: SyscallStat,
        errnos: impl IntoIterator<Item = SyscallErrno>,
    ) {
        stat.errnos = index(self.syscall_errnos.len());
        let offset = self.syscall_errnos.len();
        self.syscall_errnos.extend(errnos);
        stat.errno_count = index(self.syscall_errnos.len() - offset);
        self.syscall_stats.push(stat);
    }

    pub fn absorb(&mut self, capture: &Capture) -> Remap {
        CaptureMerger::absorb(self, capture)
    }

    pub fn absorb_run(&mut self, capture: &Capture) -> Remap {
        CaptureMerger::absorb_run(self, capture)
    }
}

pub(super) fn index(position: usize) -> u32 {
    let index = u32::try_from(position);
    debug_assert!(
        index.is_ok(),
        "a capture holds fewer than 2^32 rows, not {position}"
    );

    index.unwrap_or(u32::MAX)
}

#[expect(
    clippy::indexing_slicing,
    reason = "the builder hands out ids only of rows it pushed, and never removes \
              a process, thread, or task, or a thread's sample and interval lists"
)]
pub(super) const fn own<T>(rows: &[T], id: u32) -> &T {
    &rows[id as usize]
}

#[expect(
    clippy::indexing_slicing,
    reason = "the builder hands out ids only of rows it pushed, and never removes \
              a process, thread, or task, or a thread's sample and interval lists"
)]
pub(super) const fn own_mut<T>(rows: &mut [T], id: u32) -> &mut T {
    &mut rows[id as usize]
}

pub(super) fn range(start: u32, count: usize) -> Range {
    Range {
        start,
        count: index(count),
    }
}
