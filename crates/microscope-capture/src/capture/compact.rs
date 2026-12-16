//! Mark-and-sweep projection and compaction of a `Capture`, pruning unreferenced
//! processes, threads, stacks, frames, symbols, modules, and strings while
//! remapping row IDs.

use std::collections::BTreeSet;

use super::records::{FrameKind, NONE};
use super::{
    Capture, Frame, Function, Line, Mapping, Marker, Module, Plot, Process, Range, Sample, Setting,
    Site, Stack, Syscall, SyscallNote, SyscallStat, Task, TaskWait, Thread, ThreadRange, Zone,
    ZoneRange,
};
use crate::image::StringsBuilder;

/// Policy controlling which processes, threads, and events are retained by
/// [`Capture::project`].
#[derive(Debug, Clone, Copy)]
pub enum ProjectionPolicy<'a> {
    /// Compact a capture for a time window `[start, end]`, retaining all events
    /// unconditionally and preserving idle processes/threads overlapping the
    /// window.
    Window(i64, i64),
    /// Strictly isolate a multi-process capture down to `allowed_pids`:
    /// drops excluded processes/threads/events/blobs/errnos, drops unowned
    /// global markers and unindexed process settings, remaps indexed process
    /// settings, and prefix-sum remaps `SyscallNote.calls`.
    OnlyPids(&'a BTreeSet<u32>),
}

struct Kept(Vec<bool>);

impl Kept {
    fn new(len: usize) -> Self {
        Self(vec![false; len])
    }

    fn keep(&mut self, row: u32) {
        if let Some(kept) = self.0.get_mut(row as usize) {
            *kept = true;
        }
    }

    fn has(&self, row: u32) -> bool {
        self.0.get(row as usize).copied().unwrap_or(false)
    }

    fn any(&self) -> bool {
        self.0.iter().any(|&kept| kept)
    }

    fn rows(&self) -> impl Iterator<Item = u32> + '_ {
        (0..)
            .zip(&self.0)
            .filter(|(_, kept)| **kept)
            .map(|(row, _)| row)
    }

    fn map(&self) -> Vec<u32> {
        let mut next = 0_u32;
        self.0
            .iter()
            .map(|&kept| {
                if kept {
                    let out = next;
                    next = next.saturating_add(1);
                    out
                } else {
                    NONE
                }
            })
            .collect()
    }
}

fn kept<T: Copy>(rows: &[T], kept: &Kept) -> impl Iterator<Item = T> {
    rows.iter()
        .zip(&kept.0)
        .filter(|(_, kept)| **kept)
        .map(|(row, _)| *row)
}

const fn overlaps(start: i64, end: i64, (lo, hi): (i64, i64)) -> bool {
    if start == end {
        lo <= start && start < hi
    } else {
        start < hi && end > lo
    }
}

struct Marks {
    threads: Kept,
    processes: Kept,
    stacks: Kept,
    tasks: Kept,
    sites: Kept,
    frames: Kept,
    functions: Kept,
    modules: Kept,
}

impl Marks {
    fn new(capture: &Capture) -> Self {
        Self {
            threads: Kept::new(capture.threads.len()),
            processes: Kept::new(capture.processes.len()),
            stacks: Kept::new(capture.stacks.len()),
            tasks: Kept::new(capture.tasks.len()),
            sites: Kept::new(capture.sites.len()),
            frames: Kept::new(capture.frames.len()),
            functions: Kept::new(capture.functions.len()),
            modules: Kept::new(capture.modules.len()),
        }
    }

    fn keep_note(&self, note: &SyscallNote) -> bool {
        let proc_id = note.process.get();
        let thread_id = note.thread.get();
        let keep_proc = proc_id == NONE || self.processes.has(proc_id);
        let keep_thread = thread_id == NONE || self.threads.has(thread_id);
        keep_proc && keep_thread && (proc_id != NONE || thread_id != NONE)
    }
}

struct Maps {
    threads: Vec<u32>,
    processes: Vec<u32>,
    stacks: Vec<u32>,
    tasks: Vec<u32>,
    sites: Vec<u32>,
    frames: Vec<u32>,
    functions: Vec<u32>,
    modules: Vec<u32>,
}

impl Maps {
    fn from_marks(marks: &Marks) -> Self {
        Self {
            threads: marks.threads.map(),
            processes: marks.processes.map(),
            stacks: marks.stacks.map(),
            tasks: marks.tasks.map(),
            sites: marks.sites.map(),
            frames: marks.frames.map(),
            functions: marks.functions.map(),
            modules: marks.modules.map(),
        }
    }

    fn get(map: &[u32], row: u32) -> u32 {
        if row == NONE {
            NONE
        } else {
            map.get(row as usize).copied().unwrap_or(NONE)
        }
    }
}

struct Pool<'a> {
    from: &'a Capture,
    strings: StringsBuilder,
}

impl Pool<'_> {
    fn copy(&mut self, id: u32) -> u32 {
        if id == NONE {
            return NONE;
        }
        self.strings
            .push(self.from.string(id))
            .map_or(NONE, |id| id.0)
    }

    fn put(&mut self, text: &str) -> u32 {
        self.strings.push(text).map_or(NONE, |id| id.0)
    }
}

struct Projector<'a> {
    from: &'a Capture,
    marks: Marks,
    maps: Maps,
    strings: Pool<'a>,
    filter_events: bool,
}

impl Capture {
    #[must_use]
    pub fn compact(&self, window: (i64, i64)) -> Self {
        self.project(ProjectionPolicy::Window(window.0, window.1))
    }

    #[must_use]
    pub fn project(&self, policy: ProjectionPolicy<'_>) -> Self {
        let _span = crate::span!("capture project");
        let (marks, filter_events) = match policy {
            ProjectionPolicy::Window(lo, hi) => (self.marks_for_window((lo, hi)), false),
            ProjectionPolicy::OnlyPids(allowed) => {
                let Some(marks) = self.marks_for_pids(allowed) else {
                    return Self::default();
                };
                (marks, true)
            }
        };
        let maps = Maps::from_marks(&marks);
        let mut projector = Projector {
            from: self,
            marks,
            maps,
            strings: Pool {
                from: self,
                strings: StringsBuilder::default(),
            },
            filter_events,
        };

        let mut to = Self::default();
        projector.identities(&mut to);
        projector.code(&mut to);
        if filter_events {
            projector.filtered_ranges(&mut to);
            projector.filtered_events(&mut to);
            projector.filtered_syscalls(&mut to);
        } else {
            projector.all_rows(&mut to);
            projector.all_syscalls(&mut to);
        }
        to.strings = projector.strings.strings.into_bytes();
        to
    }

    fn marks_for_window(&self, window: (i64, i64)) -> Marks {
        let mut marks = Marks::new(self);
        self.mark_all_rows(&mut marks);
        self.mark_lives(&mut marks, window);
        self.mark_code(&mut marks);
        marks
    }

    fn marks_for_pids(&self, allowed_pids: &BTreeSet<u32>) -> Option<Marks> {
        if allowed_pids.is_empty() {
            return None;
        }
        let mut marks = Marks::new(self);
        for (idx, proc_row) in self.processes.iter().enumerate() {
            if allowed_pids.contains(&proc_row.pid.get()) {
                marks.processes.keep(u32::try_from(idx).unwrap_or(NONE));
            }
        }
        if !marks.processes.any() {
            return None;
        }
        for (idx, thread) in self.threads.iter().enumerate() {
            if marks.processes.has(thread.process.get()) {
                marks.threads.keep(u32::try_from(idx).unwrap_or(NONE));
            }
        }

        for range in &self.sample_ranges {
            if range.count.get() > 0 && marks.threads.has(range.thread.get()) {
                for sample in self.thread_samples(range) {
                    marks.stacks.keep(sample.stack.get());
                    marks.tasks.keep(sample.task.get());
                }
            }
        }
        for range in &self.zone_ranges {
            if range.count.get() > 0 && marks.threads.has(range.thread.get()) {
                for zone in self.range_zones(range) {
                    marks.sites.keep(zone.site.get());
                }
            }
        }
        for plot in &self.plots {
            if marks.threads.has(plot.thread.get()) {
                marks.sites.keep(plot.site.get());
            }
        }
        for marker in &self.markers {
            let tid = marker.thread.get();
            if tid != NONE && marks.threads.has(tid) {
                marks.sites.keep(marker.site.get());
            }
        }
        for wait in &self.task_waits {
            if marks.tasks.has(wait.task.get()) {
                marks.stacks.keep(wait.stack.get());
            }
        }
        for call in &self.syscalls {
            if marks.threads.has(call.thread.get()) {
                marks.stacks.keep(call.stack.get());
            }
        }
        for note in &self.syscall_notes {
            if marks.keep_note(note) {
                marks.stacks.keep(note.stack.get());
            }
        }

        self.mark_code(&mut marks);
        Some(marks)
    }

    fn mark_all_rows(&self, marks: &mut Marks) {
        let ranges = (self.sample_ranges.iter())
            .chain(&self.off_cpu_ranges)
            .filter(|range| range.count.get() > 0)
            .map(|range| range.thread.get());
        let zones = (self.zone_ranges.iter())
            .filter(|range| range.count.get() > 0)
            .map(|range| range.thread.get());
        for thread in ranges.chain(zones) {
            marks.threads.keep(thread);
        }

        for sample in &self.samples {
            marks.stacks.keep(sample.stack.get());
            marks.tasks.keep(sample.task.get());
        }
        for zone in &self.zones {
            marks.sites.keep(zone.site.get());
        }
        for plot in &self.plots {
            marks.threads.keep(plot.thread.get());
            marks.sites.keep(plot.site.get());
        }
        for marker in &self.markers {
            marks.threads.keep(marker.thread.get());
            marks.sites.keep(marker.site.get());
        }
        for wait in &self.task_waits {
            marks.tasks.keep(wait.task.get());
            marks.stacks.keep(wait.stack.get());
        }
        for call in &self.syscalls {
            marks.threads.keep(call.thread.get());
            marks.stacks.keep(call.stack.get());
        }
        for note in &self.syscall_notes {
            marks.threads.keep(note.thread.get());
            marks.processes.keep(note.process.get());
            marks.stacks.keep(note.stack.get());
        }
        for stat in &self.syscall_stats {
            marks.threads.keep(stat.thread.get());
            marks.processes.keep(stat.process.get());
        }
    }

    fn mark_lives(&self, marks: &mut Marks, window: (i64, i64)) {
        for (row, thread) in (0..).zip(&self.threads) {
            if overlaps(thread.start.get(), thread.end.get(), window) {
                marks.threads.keep(row);
            }
            if marks.threads.has(row) {
                marks.processes.keep(thread.process.get());
            }
        }
        for (row, process) in (0..).zip(&self.processes) {
            if overlaps(process.start.get(), process.end.get(), window) {
                marks.processes.keep(row);
            }
        }
    }

    fn mark_code(&self, marks: &mut Marks) {
        // Stack parents always precede their children, so a single reverse pass
        // marks all reachable ancestors.
        for (row, stack) in self.stacks.iter().enumerate().rev() {
            let row = u32::try_from(row).unwrap_or(NONE);
            if marks.stacks.has(row) {
                marks.stacks.keep(stack.parent.get());
                marks.frames.keep(stack.frame.get());
            }
        }
        for row in marks.tasks.rows() {
            if let Some(task) = self.tasks.get(row as usize) {
                marks.frames.keep(task.root.get());
            }
        }
        for row in marks.frames.rows() {
            for line in self.frame_lines(row) {
                marks.functions.keep(line.function.get());
            }
        }

        let modules = (self.mappings.iter())
            .filter(|mapping| marks.processes.has(mapping.process.get()))
            .map(|mapping| mapping.module.get())
            .chain(kept(&self.frames, &marks.frames).map(|frame| frame.module.get()))
            .chain(kept(&self.functions, &marks.functions).map(|function| function.module.get()))
            .chain(kept(&self.sites, &marks.sites).map(|site| site.module.get()))
            .collect::<Vec<_>>();
        for module in modules {
            marks.modules.keep(module);
        }
    }
}

impl Projector<'_> {
    fn identities(&mut self, to: &mut Capture) {
        let from = self.from;
        for setting in &from.settings {
            let raw_key = from.string(setting.key.get());
            let key = match super::remap_process_setting_key(
                raw_key,
                &self.maps.processes,
                self.filter_events,
            ) {
                super::SettingKeyAction::Keep => self.strings.copy(setting.key.get()),
                super::SettingKeyAction::Rename(renamed) => self.strings.put(&renamed),
                super::SettingKeyAction::Drop => continue,
            }
            .into();
            let value = self.strings.copy(setting.value.get()).into();
            to.settings.push(Setting { key, value });
        }
        for module in kept(&from.modules, &self.marks.modules) {
            let path = self.strings.copy(module.path.get()).into();
            let build_id = self.strings.copy(module.build_id.get()).into();
            to.modules.push(Module {
                path,
                build_id,
                ..module
            });
        }
        for process in kept(&from.processes, &self.marks.processes) {
            let name = self.strings.copy(process.name.get()).into();
            to.processes.push(Process { name, ..process });
        }
        for thread in kept(&from.threads, &self.marks.threads) {
            let name = self.strings.copy(thread.name.get()).into();
            to.threads.push(Thread {
                process: Maps::get(&self.maps.processes, thread.process.get()).into(),
                name,
                ..thread
            });
        }
        to.mappings = (from.mappings.iter())
            .filter(|mapping| self.marks.processes.has(mapping.process.get()))
            .map(|mapping| Mapping {
                process: Maps::get(&self.maps.processes, mapping.process.get()).into(),
                module: Maps::get(&self.maps.modules, mapping.module.get()).into(),
                ..*mapping
            })
            .collect();
    }

    fn code(&mut self, to: &mut Capture) {
        let from = self.from;
        for frame in kept(&from.frames, &self.marks.frames) {
            let named = FrameKind::from_number(frame.kind).is_some_and(FrameKind::named);
            let address = match u32::try_from(frame.address.get()) {
                Ok(name) if named => u64::from(self.strings.copy(name)),
                _ => frame.address.get(),
            };
            to.frames.push(Frame {
                address: address.into(),
                module: Maps::get(&self.maps.modules, frame.module.get()).into(),
                ..frame
            });
        }
        to.stacks = kept(&from.stacks, &self.marks.stacks)
            .map(|stack| Stack {
                parent: Maps::get(&self.maps.stacks, stack.parent.get()).into(),
                frame: Maps::get(&self.maps.frames, stack.frame.get()).into(),
            })
            .collect();

        if !from.frame_symbols.is_empty() {
            let frames: Vec<u32> = self.marks.frames.rows().collect();
            for frame in frames {
                let lines = from.frame_lines(frame);
                to.frame_symbols.push(Range {
                    start: u32::try_from(to.lines.len()).unwrap_or(NONE).into(),
                    count: u32::try_from(lines.len()).unwrap_or(0).into(),
                });
                for line in lines {
                    let file = self.strings.copy(line.file.get()).into();
                    to.lines.push(Line {
                        function: Maps::get(&self.maps.functions, line.function.get()).into(),
                        file,
                        ..*line
                    });
                }
            }
        }

        for function in kept(&from.functions, &self.marks.functions) {
            let name = self.strings.copy(function.name.get()).into();
            let file = self.strings.copy(function.file.get()).into();
            to.functions.push(Function {
                name,
                module: Maps::get(&self.maps.modules, function.module.get()).into(),
                file,
                ..function
            });
        }
        for site in kept(&from.sites, &self.marks.sites) {
            let name = self.strings.copy(site.name.get()).into();
            let file = self.strings.copy(site.file.get()).into();
            to.sites.push(Site {
                name,
                file,
                module: Maps::get(&self.maps.modules, site.module.get()).into(),
                ..site
            });
        }
        for task in kept(&from.tasks, &self.marks.tasks) {
            let runtime = self.strings.copy(task.runtime.get()).into();
            let labels = self.strings.copy(task.labels.get()).into();
            to.tasks.push(Task {
                runtime,
                root: Maps::get(&self.maps.frames, task.root.get()).into(),
                labels,
                ..task
            });
        }
    }

    fn all_rows(&mut self, to: &mut Capture) {
        let from = self.from;
        let maps = &self.maps;
        let ranges = |ranges: &[ThreadRange]| {
            (ranges.iter())
                .filter(|range| range.count.get() > 0)
                .map(|range| ThreadRange {
                    thread: Maps::get(&maps.threads, range.thread.get()).into(),
                    ..*range
                })
                .collect()
        };
        to.samples = (from.samples.iter())
            .map(|sample| Sample {
                stack: Maps::get(&maps.stacks, sample.stack.get()).into(),
                task: Maps::get(&maps.tasks, sample.task.get()).into(),
                ..*sample
            })
            .collect();
        to.sample_events.clone_from(&from.sample_events);
        to.sample_ranges = ranges(&from.sample_ranges);
        to.off_cpu.clone_from(&from.off_cpu);
        to.off_cpu_ranges = ranges(&from.off_cpu_ranges);
        to.zone_ranges = (from.zone_ranges.iter())
            .filter(|range| range.count.get() > 0)
            .map(|range| ZoneRange {
                thread: Maps::get(&maps.threads, range.thread.get()).into(),
                ..*range
            })
            .collect();
        to.plots = (from.plots.iter())
            .map(|plot| Plot {
                site: Maps::get(&maps.sites, plot.site.get()).into(),
                thread: Maps::get(&maps.threads, plot.thread.get()).into(),
                ..*plot
            })
            .collect();
        to.accounting.clone_from(&from.accounting);
        to.gaps.clone_from(&from.gaps);

        for zone in &from.zones {
            let value = self.strings.copy(zone.value.get()).into();
            to.zones.push(Zone {
                site: Maps::get(&self.maps.sites, zone.site.get()).into(),
                value,
                ..*zone
            });
        }
        for marker in &from.markers {
            let text = self.strings.copy(marker.text.get()).into();
            to.markers.push(Marker {
                thread: Maps::get(&self.maps.threads, marker.thread.get()).into(),
                site: Maps::get(&self.maps.sites, marker.site.get()).into(),
                text,
                ..*marker
            });
        }
        for wait in &from.task_waits {
            let state = self.strings.copy(wait.state.get()).into();
            to.task_waits.push(TaskWait {
                task: Maps::get(&self.maps.tasks, wait.task.get()).into(),
                stack: Maps::get(&self.maps.stacks, wait.stack.get()).into(),
                state,
                ..*wait
            });
        }
    }

    fn filtered_ranges(&mut self, to: &mut Capture) {
        let from = self.from;
        let has_events = !from.sample_events.is_empty();
        for range in &from.sample_ranges {
            if range.count.get() == 0 || !self.marks.threads.has(range.thread.get()) {
                continue;
            }
            let start = u32::try_from(to.samples.len()).unwrap_or(NONE);
            let rows = from.thread_samples(range);
            let events = from.thread_sample_events(range);
            for (idx, sample) in rows.iter().enumerate() {
                to.samples.push(Sample {
                    stack: Maps::get(&self.maps.stacks, sample.stack.get()).into(),
                    task: Maps::get(&self.maps.tasks, sample.task.get()).into(),
                    ..*sample
                });
                if has_events {
                    to.sample_events.push(events.get(idx).copied().unwrap_or(0));
                }
            }
            let count = u32::try_from(rows.len()).unwrap_or(0);
            if count > 0 {
                to.sample_ranges.push(ThreadRange {
                    thread: Maps::get(&self.maps.threads, range.thread.get()).into(),
                    start: start.into(),
                    count: count.into(),
                });
            }
        }

        for range in &from.off_cpu_ranges {
            if range.count.get() == 0 || !self.marks.threads.has(range.thread.get()) {
                continue;
            }
            let start = u32::try_from(to.off_cpu.len()).unwrap_or(NONE);
            let rows = from.thread_off_cpu(range);
            to.off_cpu.extend_from_slice(rows);
            let count = u32::try_from(rows.len()).unwrap_or(0);
            if count > 0 {
                to.off_cpu_ranges.push(ThreadRange {
                    thread: Maps::get(&self.maps.threads, range.thread.get()).into(),
                    start: start.into(),
                    count: count.into(),
                });
            }
        }

        for range in &from.zone_ranges {
            if range.count.get() == 0 || !self.marks.threads.has(range.thread.get()) {
                continue;
            }
            let start = u32::try_from(to.zones.len()).unwrap_or(NONE);
            let rows = from.range_zones(range);
            for zone in rows {
                let value = self.strings.copy(zone.value.get()).into();
                to.zones.push(Zone {
                    site: Maps::get(&self.maps.sites, zone.site.get()).into(),
                    value,
                    ..*zone
                });
            }
            let count = u32::try_from(rows.len()).unwrap_or(0);
            if count > 0 {
                to.zone_ranges.push(ZoneRange {
                    thread: Maps::get(&self.maps.threads, range.thread.get()).into(),
                    depth: range.depth,
                    start: start.into(),
                    count: count.into(),
                });
            }
        }
    }

    fn filtered_events(&mut self, to: &mut Capture) {
        let from = self.from;
        for plot in &from.plots {
            if self.marks.threads.has(plot.thread.get()) {
                to.plots.push(Plot {
                    site: Maps::get(&self.maps.sites, plot.site.get()).into(),
                    thread: Maps::get(&self.maps.threads, plot.thread.get()).into(),
                    ..*plot
                });
            }
        }

        for marker in &from.markers {
            let tid = marker.thread.get();
            if tid != NONE && self.marks.threads.has(tid) {
                let text = self.strings.copy(marker.text.get()).into();
                to.markers.push(Marker {
                    thread: Maps::get(&self.maps.threads, tid).into(),
                    site: Maps::get(&self.maps.sites, marker.site.get()).into(),
                    text,
                    ..*marker
                });
            }
        }

        for wait in &from.task_waits {
            if self.marks.tasks.has(wait.task.get()) {
                let state = self.strings.copy(wait.state.get()).into();
                to.task_waits.push(TaskWait {
                    task: Maps::get(&self.maps.tasks, wait.task.get()).into(),
                    stack: Maps::get(&self.maps.stacks, wait.stack.get()).into(),
                    state,
                    ..*wait
                });
            }
        }

        to.accounting.clone_from(&from.accounting);
        to.gaps.clone_from(&from.gaps);
    }

    fn all_syscalls(&mut self, to: &mut Capture) {
        let from = self.from;
        to.syscalls = (from.syscalls.iter())
            .map(|call| Syscall {
                thread: Maps::get(&self.maps.threads, call.thread.get()).into(),
                stack: Maps::get(&self.maps.stacks, call.stack.get()).into(),
                ..*call
            })
            .collect();
        to.syscall_blobs.clone_from(&from.syscall_blobs);
        to.syscall_stats = (from.syscall_stats.iter())
            .map(|stat| SyscallStat {
                process: Maps::get(&self.maps.processes, stat.process.get()).into(),
                thread: Maps::get(&self.maps.threads, stat.thread.get()).into(),
                ..*stat
            })
            .collect();
        to.syscall_errnos.clone_from(&from.syscall_errnos);

        for note in &from.syscall_notes {
            let text = self.strings.copy(note.text.get()).into();
            to.syscall_notes.push(SyscallNote {
                thread: Maps::get(&self.maps.threads, note.thread.get()).into(),
                process: Maps::get(&self.maps.processes, note.process.get()).into(),
                stack: Maps::get(&self.maps.stacks, note.stack.get()).into(),
                text,
                ..*note
            });
        }
    }

    fn filtered_syscalls(&mut self, to: &mut Capture) {
        let from = self.from;
        let mut kept_calls_before = Vec::with_capacity(from.syscalls.len() + 1);
        kept_calls_before.push(0_u32);
        for call in &from.syscalls {
            if self.marks.threads.has(call.thread.get()) {
                let blob = from.blob(call.captures.get(), call.captures_len.get());
                let (captures, captures_len) = if blob.is_empty() {
                    (NONE, 0)
                } else {
                    let start = u32::try_from(to.syscall_blobs.len()).unwrap_or(NONE);
                    let len = u32::try_from(blob.len()).unwrap_or(0);
                    to.syscall_blobs.extend_from_slice(blob);
                    (start, len)
                };
                to.syscalls.push(Syscall {
                    thread: Maps::get(&self.maps.threads, call.thread.get()).into(),
                    stack: Maps::get(&self.maps.stacks, call.stack.get()).into(),
                    captures: captures.into(),
                    captures_len: captures_len.into(),
                    ..*call
                });
            }
            kept_calls_before.push(u32::try_from(to.syscalls.len()).unwrap_or(u32::MAX));
        }

        for note in &from.syscall_notes {
            if !self.marks.keep_note(note) {
                continue;
            }
            let text = self.strings.copy(note.text.get()).into();
            let blob = from.blob(note.blob.get(), note.blob_len.get());
            let (blob_off, blob_len) = if blob.is_empty() {
                (NONE, 0)
            } else {
                let start = u32::try_from(to.syscall_blobs.len()).unwrap_or(NONE);
                let len = u32::try_from(blob.len()).unwrap_or(0);
                to.syscall_blobs.extend_from_slice(blob);
                (start, len)
            };
            let mapped_calls = kept_calls_before
                .get(note.calls.get() as usize)
                .copied()
                .unwrap_or_else(|| u32::try_from(to.syscalls.len()).unwrap_or(u32::MAX));
            to.syscall_notes.push(SyscallNote {
                thread: Maps::get(&self.maps.threads, note.thread.get()).into(),
                process: Maps::get(&self.maps.processes, note.process.get()).into(),
                stack: Maps::get(&self.maps.stacks, note.stack.get()).into(),
                text,
                blob: blob_off.into(),
                blob_len: blob_len.into(),
                calls: mapped_calls.into(),
                ..*note
            });
        }

        for stat in &from.syscall_stats {
            let proc_ok =
                stat.process.get() != NONE && self.marks.processes.has(stat.process.get());
            let thread_ok = stat.thread.get() == NONE || self.marks.threads.has(stat.thread.get());
            if !(proc_ok && thread_ok) {
                continue;
            }
            let errnos_slice = from.stat_errnos(stat);
            let (errnos, errno_count) = if errnos_slice.is_empty() {
                (0, 0)
            } else {
                let start = u32::try_from(to.syscall_errnos.len()).unwrap_or(NONE);
                let count = u32::try_from(errnos_slice.len()).unwrap_or(0);
                to.syscall_errnos.extend_from_slice(errnos_slice);
                (start, count)
            };
            to.syscall_stats.push(SyscallStat {
                process: Maps::get(&self.maps.processes, stat.process.get()).into(),
                thread: Maps::get(&self.maps.threads, stat.thread.get()).into(),
                errnos: errnos.into(),
                errno_count: errno_count.into(),
                ..*stat
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::CodeRole;
    use crate::capture::builder::{CaptureBuilder, LineInput};
    use crate::capture::records::{CallOutcome, MarkerKind, NoteKind, SyscallErrno};
    use crate::model::{Pid, Tid};

    #[test]
    fn project_by_pids_leaks_zero_strings_or_frames() {
        let mut b = CaptureBuilder::new();
        b.setting("weight", "nanoseconds");
        b.setting("program", "/usr/bin/prog-c");
        let _p_a = b.process(Pid::new(10), 100);
        let t_a = b.thread(Pid::new(10), Tid::new(10), 100);
        let m_a = b.module("/usr/bin/prog-a", Some("aaa"), [1; 16], 4096);
        let f_a = b.frame(FrameKind::Native, m_a, 0x1000, CodeRole::Ordinary as u8);
        b.symbolize(
            f_a,
            m_a,
            &[LineInput {
                function: "alpha_work",
                file: Some("alpha.rs"),
                line: 10,
                column: 0,
                declared: None,
                role: CodeRole::Ordinary as u8,
            }],
        );
        let s_a = b.stack(&[f_a]);
        b.sample(t_a, 150, 10_000, s_a, NONE);

        let _p_b = b.process(Pid::new(20), 100);
        let t_b = b.thread(Pid::new(20), Tid::new(20), 100);
        let m_b = b.module("/usr/bin/prog-b", Some("bbb"), [2; 16], 4096);
        let f_b = b.frame(FrameKind::Native, m_b, 0x2000, CodeRole::Ordinary as u8);
        b.symbolize(
            f_b,
            m_b,
            &[LineInput {
                function: "beta_work",
                file: Some("beta.rs"),
                line: 20,
                column: 0,
                declared: None,
                role: CodeRole::Ordinary as u8,
            }],
        );
        let s_b = b.stack(&[f_b]);
        b.sample(t_b, 160, 20_000, s_b, NONE);

        let _p_c = b.process(Pid::new(30), 100);
        let t_c = b.thread(Pid::new(30), Tid::new(30), 100);
        let m_c = b.module("/usr/bin/prog-c-secret", Some("ccc"), [3; 16], 4096);
        let f_c = b.frame(FrameKind::Native, m_c, 0x3000, CodeRole::Ordinary as u8);
        b.symbolize(
            f_c,
            m_c,
            &[LineInput {
                function: "gamma_secret_fn",
                file: Some("gamma.rs"),
                line: 30,
                column: 0,
                declared: None,
                role: CodeRole::Ordinary as u8,
            }],
        );
        let s_c = b.stack(&[f_c]);
        b.sample(t_c, 170, 30_000, s_c, NONE);

        let full = b.finish();
        let only_a = full.project(ProjectionPolicy::OnlyPids(&BTreeSet::from([10])));
        assert!(only_a.validate().is_ok(), "{:?}", only_a.validate());
        assert_eq!(only_a.processes.len(), 1);
        assert_eq!(only_a.processes[0].pid.get(), 10);
        assert_eq!(only_a.samples.len(), 1);
        let strings_a = String::from_utf8_lossy(&only_a.strings);
        assert!(strings_a.contains("alpha_work"));
        assert!(!strings_a.contains("beta_work"));
        assert!(!strings_a.contains("prog-b"));
        assert!(!strings_a.contains("prog-c"));
        assert!(!strings_a.contains("gamma_secret_fn"));

        let only_b = full.project(ProjectionPolicy::OnlyPids(&BTreeSet::from([20])));
        assert!(only_b.validate().is_ok(), "{:?}", only_b.validate());
        assert_eq!(only_b.processes.len(), 1);
        assert_eq!(only_b.processes[0].pid.get(), 20);
        let strings_b = String::from_utf8_lossy(&only_b.strings);
        assert!(strings_b.contains("beta_work"));
        assert!(!strings_b.contains("alpha_work"));
        assert!(!strings_b.contains("prog-a"));
        assert!(!strings_b.contains("prog-c"));

        let empty = full.project(ProjectionPolicy::OnlyPids(&BTreeSet::from([999])));
        assert_eq!(empty.processes.len(), 0);
        assert!(empty.strings.is_empty());
    }

    #[test]
    fn project_remaps_per_process_settings_and_drops_unowned_markers() {
        let mut b = CaptureBuilder::new();
        b.setting("weight", "nanoseconds");
        let p0 = b.process(Pid::new(100), 1_000);
        let p1 = b.process(Pid::new(200), 1_000);
        b.setting(&format!("command {p0}"), "/bin/alpha --a");
        b.setting(&format!("arguments {p0}"), r#"["/bin/alpha","--a"]"#);
        b.setting(&format!("command {p1}"), "/bin/beta --b");
        b.setting(&format!("arguments {p1}"), r#"["/bin/beta","--b"]"#);
        let t0 = b.thread(Pid::new(100), Tid::new(100), 1_000);
        let t1 = b.thread(Pid::new(200), Tid::new(200), 1_000);
        let f = b.frame(FrameKind::Native, NONE, 0x1000, CodeRole::Ordinary as u8);
        let s = b.stack(&[f]);
        b.sample(t0, 1_100, 10, s, NONE);
        b.sample(t1, 1_200, 20, s, NONE);
        b.marker(1_150, MarkerKind::Message, "global-secret");
        let site = b.site("ev", "a.rs", 1, NONE, 0);
        b.thread_marker((t1, site), 1_250, MarkerKind::Message, Some("beta-marker"));

        let full = b.finish();
        let only_b = full.project(ProjectionPolicy::OnlyPids(&BTreeSet::from([200])));
        assert!(only_b.validate().is_ok(), "{:?}", only_b.validate());
        assert_eq!(only_b.processes.len(), 1);
        assert_eq!(only_b.setting("command 0"), Some("/bin/beta --b"));
        assert_eq!(
            only_b.setting("arguments 0"),
            Some(r#"["/bin/beta","--b"]"#)
        );
        assert!(only_b.setting("command 1").is_none());
        let strings = String::from_utf8_lossy(&only_b.strings);
        assert!(strings.contains("beta-marker"));
        assert!(!strings.contains("global-secret"));
        assert!(!strings.contains("/bin/alpha"));
    }

    #[test]
    fn project_by_pids_isolates_syscall_blobs_errnos_and_remaps_note_calls() {
        let mut b = CaptureBuilder::new();
        let p0 = b.process(Pid::new(10), 1_000);
        let p1 = b.process(Pid::new(20), 1_000);
        let t0 = b.thread(Pid::new(10), Tid::new(10), 1_000);
        let t1 = b.thread(Pid::new(20), Tid::new(20), 1_000);

        let mk_call = |thread: u32, time: i64| Syscall {
            entered: time.into(),
            exited: (time + 10).into(),
            ret: 8.into(),
            args: [0.into(); 6],
            thread: thread.into(),
            number: 1.into(),
            stack: NONE.into(),
            captures: NONE.into(),
            captures_len: 0.into(),
            abi: 0,
            outcome: CallOutcome::Returned as u8,
            flags: 0,
            reserved: 0,
        };
        let mk_blob = |payload: &[u8]| {
            let mut blob = Vec::new();
            blob.extend_from_slice(&[1_u8, 0, 0, 0]);
            blob.extend_from_slice(&0_u32.to_le_bytes());
            blob.extend_from_slice(&u32::try_from(payload.len()).unwrap().to_le_bytes());
            blob.extend_from_slice(payload);
            blob
        };
        b.syscall(mk_call(t0, 1_100), &mk_blob(b"alpha-secret-payload"));
        b.syscall(mk_call(t0, 1_200), &mk_blob(b"alpha-secret-second"));
        b.syscall(mk_call(t1, 1_300), &mk_blob(b"beta-kept-payload"));

        let note_text = b.string("/beta/path");
        b.syscall_note(
            SyscallNote {
                time: 1_350.into(),
                value: 3.into(),
                extra: 0.into(),
                thread: t1.into(),
                process: p1.into(),
                text: note_text.into(),
                stack: NONE.into(),
                blob: NONE.into(),
                blob_len: 0.into(),
                calls: 3.into(),
                kind: NoteKind::Descriptor as u8,
                flags: 0,
                reserved: [0; 10],
            },
            b"beta-note-blob",
        );

        let mk_stat = |proc_id: u32, thread: u32| SyscallStat {
            calls: 1.into(),
            errors: 1.into(),
            timed: 1.into(),
            total_ns: 100.into(),
            min_ns: 100.into(),
            max_ns: 100.into(),
            bytes: 8.into(),
            log2_ns: [0.into(); crate::syscalls::stats::BUCKETS],
            process: proc_id.into(),
            thread: thread.into(),
            number: 1.into(),
            errnos: 0.into(),
            errno_count: 0.into(),
            abi: 0,
            reserved: [0; 3],
        };
        b.syscall_stat(
            mk_stat(p0, t0),
            &[SyscallErrno {
                count: 1.into(),
                errno: 13.into(),
                reserved: [0; 6],
            }],
        );
        b.syscall_stat(
            mk_stat(p1, t1),
            &[SyscallErrno {
                count: 2.into(),
                errno: 11.into(),
                reserved: [0; 6],
            }],
        );

        let full = b.finish();
        let only_b = full.project(ProjectionPolicy::OnlyPids(&BTreeSet::from([20])));
        assert!(only_b.validate().is_ok(), "{:?}", only_b.validate());
        assert_eq!(only_b.syscalls.len(), 1);
        assert_eq!(only_b.syscall_notes.len(), 1);
        assert_eq!(only_b.syscall_notes[0].calls.get(), 1);
        assert_eq!(only_b.syscall_errnos.len(), 1);
        assert_eq!(only_b.syscall_errnos[0].errno.get(), 11);
        let blobs = String::from_utf8_lossy(&only_b.syscall_blobs);
        assert!(blobs.contains("beta-kept-payload"));
        assert!(blobs.contains("beta-note-blob"));
        assert!(!blobs.contains("alpha-secret"));
    }

    proptest::proptest! {
        #[test]
        fn project_by_pids_partitions_samples_and_always_validates(
            proc_count in 1_usize..6,
            keep_mask in 1_u8..64,
        ) {
            let mut b = CaptureBuilder::new();
            b.setting("weight", "nanoseconds");
            let mut expected_kept_samples = 0_usize;
            let mut keep_pids = BTreeSet::new();
            for i in 0..proc_count {
                let pid = (u32::try_from(i).unwrap() + 1) * 10;
                let p = b.process(Pid::new(pid), 1000);
                b.setting(&format!("command {p}"), &format!("/bin/p{pid}"));
                let t = b.thread(Pid::new(pid), Tid::new(pid), 1000);
                let m = b.module(
                    &format!("/bin/p{pid}"),
                    None,
                    [u8::try_from(i).unwrap(); 16],
                    4096,
                );
                let f = b.frame(FrameKind::Native, m, 0x1000 + i as u64, CodeRole::Ordinary as u8);
                let s = b.stack(&[f]);
                for k in 0..=(i % 3) {
                    b.sample(
                        t,
                        2000 + i64::try_from(k).unwrap() * 100,
                        50,
                        s,
                        NONE,
                    );
                    if (keep_mask & (1_u8 << i)) != 0 {
                        expected_kept_samples += 1;
                    }
                }
                if (keep_mask & (1_u8 << i)) != 0 {
                    keep_pids.insert(pid);
                }
            }
            let full = b.finish();
            let filtered = full.project(ProjectionPolicy::OnlyPids(&keep_pids));
            proptest::prop_assert!(filtered.validate().is_ok());
            proptest::prop_assert_eq!(filtered.samples.len(), expected_kept_samples);
            for (new_idx, proc_row) in filtered.processes.iter().enumerate() {
                let pid = proc_row.pid.get();
                proptest::prop_assert!(keep_pids.contains(&pid));
                let expected_cmd = format!("/bin/p{pid}");
                proptest::prop_assert_eq!(
                    filtered.setting(&format!("command {new_idx}")),
                    Some(expected_cmd.as_str())
                );
            }
        }
    }
}
