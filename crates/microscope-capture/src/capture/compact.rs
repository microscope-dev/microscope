//! Mark-and-sweep projection and compaction of a `Capture`, pruning unreferenced
//! processes, threads, stacks, frames, symbols, modules, and strings while
//! remapping row IDs.

use std::collections::BTreeSet;

use super::records::{FrameKind, NONE};
use super::{
    Capture, Frame, Function, Line, Mapping, Marker, Module, Plot, Process, Range, Sample, Setting,
    Site, Stack, Syscall, SyscallNote, SyscallStat, Task, TaskWait, Thread, ThreadRange,
    ThreadRangesTable, Zone, ZoneRange,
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

fn kept<'a, I: IntoIterator>(rows: I, kept: &'a Kept) -> impl Iterator<Item = I::Item> + 'a
where
    I::IntoIter: 'a,
{
    rows.into_iter()
        .zip(&kept.0)
        .filter(|(_, kept)| **kept)
        .map(|(row, _)| row)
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

    fn keep_note(&self, note: SyscallNote) -> bool {
        let proc_id = note.process;
        let thread_id = note.thread;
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
            if allowed_pids.contains(&proc_row.pid) {
                marks.processes.keep(u32::try_from(idx).unwrap_or(NONE));
            }
        }
        if !marks.processes.any() {
            return None;
        }
        for (idx, thread) in self.threads.iter().enumerate() {
            if marks.processes.has(thread.process) {
                marks.threads.keep(u32::try_from(idx).unwrap_or(NONE));
            }
        }

        for range in &self.sample_ranges {
            if range.count > 0 && marks.threads.has(range.thread) {
                for sample in self.thread_samples(range) {
                    marks.stacks.keep(sample.stack);
                    marks.tasks.keep(sample.task);
                }
            }
        }
        for range in &self.zone_ranges {
            if range.count > 0 && marks.threads.has(range.thread) {
                for zone in self.range_zones(range) {
                    marks.sites.keep(zone.site);
                }
            }
        }
        for plot in &self.plots {
            if marks.threads.has(plot.thread) {
                marks.sites.keep(plot.site);
            }
        }
        for marker in &self.markers {
            let tid = marker.thread;
            if tid != NONE && marks.threads.has(tid) {
                marks.sites.keep(marker.site);
            }
        }
        for wait in &self.task_waits {
            if marks.tasks.has(wait.task) {
                marks.stacks.keep(wait.stack);
            }
        }
        for call in &self.syscalls {
            if marks.threads.has(call.thread) {
                marks.stacks.keep(call.stack);
            }
        }
        for note in &self.syscall_notes {
            if marks.keep_note(note) {
                marks.stacks.keep(note.stack);
            }
        }

        self.mark_code(&mut marks);
        Some(marks)
    }

    fn mark_all_rows(&self, marks: &mut Marks) {
        let ranges = (self.sample_ranges.iter())
            .chain(&self.off_cpu_ranges)
            .filter(|range| range.count > 0)
            .map(|range| range.thread);
        let zones = (self.zone_ranges.iter())
            .filter(|range| range.count > 0)
            .map(|range| range.thread);
        for thread in ranges.chain(zones) {
            marks.threads.keep(thread);
        }

        for sample in &self.samples {
            marks.stacks.keep(sample.stack);
            marks.tasks.keep(sample.task);
        }
        for zone in &self.zones {
            marks.sites.keep(zone.site);
        }
        for plot in &self.plots {
            marks.threads.keep(plot.thread);
            marks.sites.keep(plot.site);
        }
        for marker in &self.markers {
            marks.threads.keep(marker.thread);
            marks.sites.keep(marker.site);
        }
        for wait in &self.task_waits {
            marks.tasks.keep(wait.task);
            marks.stacks.keep(wait.stack);
        }
        for call in &self.syscalls {
            marks.threads.keep(call.thread);
            marks.stacks.keep(call.stack);
        }
        for note in &self.syscall_notes {
            marks.threads.keep(note.thread);
            marks.processes.keep(note.process);
            marks.stacks.keep(note.stack);
        }
        for stat in &self.syscall_stats {
            marks.threads.keep(stat.thread);
            marks.processes.keep(stat.process);
        }
    }

    fn mark_lives(&self, marks: &mut Marks, window: (i64, i64)) {
        for (row, thread) in (0..).zip(&self.threads) {
            if overlaps(thread.start, thread.end, window) {
                marks.threads.keep(row);
            }
            if marks.threads.has(row) {
                marks.processes.keep(thread.process);
            }
        }
        for (row, process) in (0..).zip(&self.processes) {
            if overlaps(process.start, process.end, window) {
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
                marks.stacks.keep(stack.parent);
                marks.frames.keep(stack.frame);
            }
        }
        for row in marks.tasks.rows() {
            if let Some(task) = self.tasks.get(row as usize) {
                marks.frames.keep(task.root);
            }
        }
        for row in marks.frames.rows() {
            for line in self.frame_lines(row) {
                marks.functions.keep(line.function);
            }
        }

        let modules = (self.mappings.iter())
            .filter(|mapping| marks.processes.has(mapping.process))
            .map(|mapping| mapping.module)
            .chain(kept(&self.frames, &marks.frames).map(|frame| frame.module))
            .chain(kept(&self.functions, &marks.functions).map(|function| function.module))
            .chain(kept(&self.sites, &marks.sites).map(|site| site.module))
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
            let raw_key = from.string(setting.key);
            let key = match super::remap_process_setting_key(
                raw_key,
                &self.maps.processes,
                self.filter_events,
            ) {
                super::SettingKeyAction::Keep => self.strings.copy(setting.key),
                super::SettingKeyAction::Rename(renamed) => self.strings.put(&renamed),
                super::SettingKeyAction::Drop => continue,
            };
            let value = self.strings.copy(setting.value);
            to.settings.push(Setting { key, value });
        }
        for module in kept(&from.modules, &self.marks.modules) {
            let path = self.strings.copy(module.path);
            let build_id = self.strings.copy(module.build_id);
            to.modules.push(Module {
                path,
                build_id,
                ..module
            });
        }
        for process in kept(&from.processes, &self.marks.processes) {
            let name = self.strings.copy(process.name);
            to.processes.push(Process { name, ..process });
        }
        for thread in kept(&from.threads, &self.marks.threads) {
            let name = self.strings.copy(thread.name);
            to.threads.push(Thread {
                process: Maps::get(&self.maps.processes, thread.process),
                name,
                ..thread
            });
        }
        to.mappings = (from.mappings.iter())
            .filter(|mapping| self.marks.processes.has(mapping.process))
            .map(|mapping| Mapping {
                process: Maps::get(&self.maps.processes, mapping.process),
                module: Maps::get(&self.maps.modules, mapping.module),
                ..mapping
            })
            .collect();
    }

    fn code(&mut self, to: &mut Capture) {
        let from = self.from;
        for frame in kept(&from.frames, &self.marks.frames) {
            let named = FrameKind::from_number(frame.kind).is_some_and(FrameKind::named);
            let address = match u32::try_from(frame.address) {
                Ok(name) if named => u64::from(self.strings.copy(name)),
                _ => frame.address,
            };
            to.frames.push(Frame {
                address,
                module: Maps::get(&self.maps.modules, frame.module),
                ..frame
            });
        }
        to.stacks = kept(&from.stacks, &self.marks.stacks)
            .map(|stack| Stack {
                parent: Maps::get(&self.maps.stacks, stack.parent),
                frame: Maps::get(&self.maps.frames, stack.frame),
            })
            .collect();

        if !from.frame_symbols.is_empty() {
            let frames: Vec<u32> = self.marks.frames.rows().collect();
            for frame in frames {
                let lines = from.frame_lines(frame);
                to.frame_symbols.push(Range {
                    start: u32::try_from(to.lines.len()).unwrap_or(NONE),
                    count: u32::try_from(lines.len()).unwrap_or(0),
                });
                for line in lines {
                    let file = self.strings.copy(line.file);
                    to.lines.push(Line {
                        function: Maps::get(&self.maps.functions, line.function),
                        file,
                        ..line
                    });
                }
            }
        }

        for function in kept(&from.functions, &self.marks.functions) {
            let name = self.strings.copy(function.name);
            let file = self.strings.copy(function.file);
            to.functions.push(Function {
                name,
                module: Maps::get(&self.maps.modules, function.module),
                file,
                ..function
            });
        }
        for site in kept(&from.sites, &self.marks.sites) {
            let name = self.strings.copy(site.name);
            let file = self.strings.copy(site.file);
            to.sites.push(Site {
                name,
                file,
                module: Maps::get(&self.maps.modules, site.module),
                ..site
            });
        }
        for task in kept(&from.tasks, &self.marks.tasks) {
            let runtime = self.strings.copy(task.runtime);
            let labels = self.strings.copy(task.labels);
            to.tasks.push(Task {
                runtime,
                root: Maps::get(&self.maps.frames, task.root),
                labels,
                ..task
            });
        }
    }

    fn all_rows(&mut self, to: &mut Capture) {
        let from = self.from;
        let maps = &self.maps;
        let ranges = |ranges: &ThreadRangesTable| -> ThreadRangesTable {
            (ranges.iter())
                .filter(|range| range.count > 0)
                .map(|range| ThreadRange {
                    thread: Maps::get(&maps.threads, range.thread),
                    ..range
                })
                .collect()
        };
        to.samples = (from.samples.iter())
            .map(|sample| Sample {
                stack: Maps::get(&maps.stacks, sample.stack),
                task: Maps::get(&maps.tasks, sample.task),
                ..sample
            })
            .collect();
        to.sample_events.clone_from(&from.sample_events);
        to.sample_ranges = ranges(&from.sample_ranges);
        to.off_cpu.clone_from(&from.off_cpu);
        to.off_cpu_ranges = ranges(&from.off_cpu_ranges);
        to.zone_ranges = (from.zone_ranges.iter())
            .filter(|range| range.count > 0)
            .map(|range| ZoneRange {
                thread: Maps::get(&maps.threads, range.thread),
                ..range
            })
            .collect();
        to.plots = (from.plots.iter())
            .map(|plot| Plot {
                site: Maps::get(&maps.sites, plot.site),
                thread: Maps::get(&maps.threads, plot.thread),
                ..plot
            })
            .collect();
        to.accounting.clone_from(&from.accounting);
        to.gaps.clone_from(&from.gaps);

        for zone in &from.zones {
            let value = self.strings.copy(zone.value);
            to.zones.push(Zone {
                site: Maps::get(&self.maps.sites, zone.site),
                value,
                ..zone
            });
        }
        for marker in &from.markers {
            let text = self.strings.copy(marker.text);
            to.markers.push(Marker {
                thread: Maps::get(&self.maps.threads, marker.thread),
                site: Maps::get(&self.maps.sites, marker.site),
                text,
                ..marker
            });
        }
        for wait in &from.task_waits {
            let state = self.strings.copy(wait.state);
            to.task_waits.push(TaskWait {
                task: Maps::get(&self.maps.tasks, wait.task),
                stack: Maps::get(&self.maps.stacks, wait.stack),
                state,
                ..wait
            });
        }
    }

    fn filtered_ranges(&mut self, to: &mut Capture) {
        let from = self.from;
        let has_events = !from.sample_events.is_empty();
        for range in &from.sample_ranges {
            if range.count == 0 || !self.marks.threads.has(range.thread) {
                continue;
            }
            let start = u32::try_from(to.samples.len()).unwrap_or(NONE);
            let rows = from.thread_samples(range);
            let events = from.thread_sample_events(range);
            for (idx, sample) in rows.iter().enumerate() {
                to.samples.push(Sample {
                    stack: Maps::get(&self.maps.stacks, sample.stack),
                    task: Maps::get(&self.maps.tasks, sample.task),
                    ..sample
                });
                if has_events {
                    to.sample_events.push(events.get(idx).copied().unwrap_or(0));
                }
            }
            let count = u32::try_from(rows.len()).unwrap_or(0);
            if count > 0 {
                to.sample_ranges.push(ThreadRange {
                    thread: Maps::get(&self.maps.threads, range.thread),
                    start,
                    count,
                });
            }
        }

        for range in &from.off_cpu_ranges {
            if range.count == 0 || !self.marks.threads.has(range.thread) {
                continue;
            }
            let start = u32::try_from(to.off_cpu.len()).unwrap_or(NONE);
            let rows = from.thread_off_cpu(range);
            to.off_cpu.extend_from_view(rows);
            let count = u32::try_from(rows.len()).unwrap_or(0);
            if count > 0 {
                to.off_cpu_ranges.push(ThreadRange {
                    thread: Maps::get(&self.maps.threads, range.thread),
                    start,
                    count,
                });
            }
        }

        for range in &from.zone_ranges {
            if range.count == 0 || !self.marks.threads.has(range.thread) {
                continue;
            }
            let start = u32::try_from(to.zones.len()).unwrap_or(NONE);
            let rows = from.range_zones(range);
            for zone in rows {
                let value = self.strings.copy(zone.value);
                to.zones.push(Zone {
                    site: Maps::get(&self.maps.sites, zone.site),
                    value,
                    ..zone
                });
            }
            let count = u32::try_from(rows.len()).unwrap_or(0);
            if count > 0 {
                to.zone_ranges.push(ZoneRange {
                    thread: Maps::get(&self.maps.threads, range.thread),
                    depth: range.depth,
                    start,
                    count,
                });
            }
        }
    }

    fn filtered_events(&mut self, to: &mut Capture) {
        let from = self.from;
        for plot in &from.plots {
            if self.marks.threads.has(plot.thread) {
                to.plots.push(Plot {
                    site: Maps::get(&self.maps.sites, plot.site),
                    thread: Maps::get(&self.maps.threads, plot.thread),
                    ..plot
                });
            }
        }

        for marker in &from.markers {
            let tid = marker.thread;
            if tid != NONE && self.marks.threads.has(tid) {
                let text = self.strings.copy(marker.text);
                to.markers.push(Marker {
                    thread: Maps::get(&self.maps.threads, tid),
                    site: Maps::get(&self.maps.sites, marker.site),
                    text,
                    ..marker
                });
            }
        }

        for wait in &from.task_waits {
            if self.marks.tasks.has(wait.task) {
                let state = self.strings.copy(wait.state);
                to.task_waits.push(TaskWait {
                    task: Maps::get(&self.maps.tasks, wait.task),
                    stack: Maps::get(&self.maps.stacks, wait.stack),
                    state,
                    ..wait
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
                thread: Maps::get(&self.maps.threads, call.thread),
                stack: Maps::get(&self.maps.stacks, call.stack),
                ..call
            })
            .collect();
        to.syscall_blobs.clone_from(&from.syscall_blobs);
        to.syscall_stats = (from.syscall_stats.iter())
            .map(|stat| SyscallStat {
                process: Maps::get(&self.maps.processes, stat.process),
                thread: Maps::get(&self.maps.threads, stat.thread),
                ..stat
            })
            .collect();
        to.syscall_errnos.clone_from(&from.syscall_errnos);

        for note in &from.syscall_notes {
            let text = self.strings.copy(note.text);
            to.syscall_notes.push(SyscallNote {
                thread: Maps::get(&self.maps.threads, note.thread),
                process: Maps::get(&self.maps.processes, note.process),
                stack: Maps::get(&self.maps.stacks, note.stack),
                text,
                ..note
            });
        }
    }

    fn filtered_syscalls(&mut self, to: &mut Capture) {
        let from = self.from;
        let mut kept_calls_before = Vec::with_capacity(from.syscalls.len() + 1);
        kept_calls_before.push(0_u32);
        for call in &from.syscalls {
            if self.marks.threads.has(call.thread) {
                let blob = from.blob(call.captures, call.captures_len);
                let (captures, captures_len) = if blob.is_empty() {
                    (NONE, 0)
                } else {
                    let start = u32::try_from(to.syscall_blobs.len()).unwrap_or(NONE);
                    let len = u32::try_from(blob.len()).unwrap_or(0);
                    to.syscall_blobs.extend_from_slice(blob);
                    (start, len)
                };
                to.syscalls.push(Syscall {
                    thread: Maps::get(&self.maps.threads, call.thread),
                    stack: Maps::get(&self.maps.stacks, call.stack),
                    captures,
                    captures_len,
                    ..call
                });
            }
            kept_calls_before.push(u32::try_from(to.syscalls.len()).unwrap_or(u32::MAX));
        }

        for note in &from.syscall_notes {
            if !self.marks.keep_note(note) {
                continue;
            }
            let text = self.strings.copy(note.text);
            let blob = from.blob(note.blob, note.blob_len);
            let (blob_off, blob_len) = if blob.is_empty() {
                (NONE, 0)
            } else {
                let start = u32::try_from(to.syscall_blobs.len()).unwrap_or(NONE);
                let len = u32::try_from(blob.len()).unwrap_or(0);
                to.syscall_blobs.extend_from_slice(blob);
                (start, len)
            };
            let mapped_calls = kept_calls_before
                .get(note.calls as usize)
                .copied()
                .unwrap_or_else(|| u32::try_from(to.syscalls.len()).unwrap_or(u32::MAX));
            to.syscall_notes.push(SyscallNote {
                thread: Maps::get(&self.maps.threads, note.thread),
                process: Maps::get(&self.maps.processes, note.process),
                stack: Maps::get(&self.maps.stacks, note.stack),
                text,
                blob: blob_off,
                blob_len,
                calls: mapped_calls,
                ..note
            });
        }

        for stat in &from.syscall_stats {
            let proc_ok = stat.process != NONE && self.marks.processes.has(stat.process);
            let thread_ok = stat.thread == NONE || self.marks.threads.has(stat.thread);
            if !(proc_ok && thread_ok) {
                continue;
            }
            let errnos_slice = from.stat_errnos(stat);
            let (errnos, errno_count) = if errnos_slice.is_empty() {
                (0, 0)
            } else {
                let start = u32::try_from(to.syscall_errnos.len()).unwrap_or(NONE);
                let count = u32::try_from(errnos_slice.len()).unwrap_or(0);
                to.syscall_errnos.extend_from_view(errnos_slice);
                (start, count)
            };
            to.syscall_stats.push(SyscallStat {
                process: Maps::get(&self.maps.processes, stat.process),
                thread: Maps::get(&self.maps.threads, stat.thread),
                errnos,
                errno_count,
                ..stat
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;
    use crate::CodeRole;
    use crate::capture::fixture::CaptureFixture;
    use crate::capture::records::{CallOutcome, MarkerKind, NoteKind, SyscallErrno};

    #[test]
    fn project_by_pids_leaks_zero_strings_or_frames() {
        let mut f = CaptureFixture::empty();
        f.setting("weight", "nanoseconds")
            .setting("program", "/usr/bin/prog-c");
        for (pid, prog, build_id, digest, func, file, line, time, weight) in [
            (
                10,
                "/usr/bin/prog-a",
                "aaa",
                1_u8,
                "alpha_work",
                "alpha.rs",
                10,
                150,
                10_000,
            ),
            (
                20,
                "/usr/bin/prog-b",
                "bbb",
                2,
                "beta_work",
                "beta.rs",
                20,
                160,
                20_000,
            ),
            (
                30,
                "/usr/bin/prog-c-secret",
                "ccc",
                3,
                "gamma_secret_fn",
                "gamma.rs",
                30,
                170,
                30_000,
            ),
        ] {
            f.process(pid, None, 100);
            let t = f.thread(pid, pid, None, 100);
            let m = f.module(prog, Some(build_id), [digest; 16], 4096);
            let frame =
                f.frame_with_role(m, func, Some(file), line, None, CodeRole::Ordinary as u8);
            let s = f.stack(&[frame]);
            f.sample(t, time, weight, s);
        }

        let full = f.finish();
        let only_a = full.project(ProjectionPolicy::OnlyPids(&BTreeSet::from([10])));
        assert!(only_a.validate().is_ok(), "{:?}", only_a.validate());
        assert_eq!(only_a.processes.len(), 1);
        assert_eq!(only_a.processes.pid[0], 10);
        assert_eq!(only_a.samples.len(), 1);
        let strings_a = String::from_utf8_lossy(&only_a.strings);
        assert!(strings_a.contains("alpha_work"));
        for leaked in ["beta_work", "prog-b", "prog-c", "gamma_secret_fn"] {
            assert!(!strings_a.contains(leaked), "leaked {leaked}");
        }

        let only_b = full.project(ProjectionPolicy::OnlyPids(&BTreeSet::from([20])));
        assert!(only_b.validate().is_ok(), "{:?}", only_b.validate());
        assert_eq!(only_b.processes.len(), 1);
        assert_eq!(only_b.processes.pid[0], 20);
        let strings_b = String::from_utf8_lossy(&only_b.strings);
        assert!(strings_b.contains("beta_work"));
        for leaked in ["alpha_work", "prog-a", "prog-c"] {
            assert!(!strings_b.contains(leaked), "leaked {leaked}");
        }

        let empty = full.project(ProjectionPolicy::OnlyPids(&BTreeSet::from([999])));
        assert_eq!(empty.processes.len(), 0);
        assert!(empty.strings.is_empty());
    }

    #[test]
    fn project_remaps_per_process_settings_and_drops_unowned_markers() {
        let mut f = CaptureFixture::empty();
        f.setting("weight", "nanoseconds");
        let p0 = f.process(100, None, 1_000);
        let p1 = f.process(200, None, 1_000);
        f.setting(&format!("command {p0}"), "/bin/alpha --a")
            .setting(&format!("arguments {p0}"), r#"["/bin/alpha","--a"]"#)
            .setting(&format!("command {p1}"), "/bin/beta --b")
            .setting(&format!("arguments {p1}"), r#"["/bin/beta","--b"]"#);
        let t0 = f.thread(100, 100, None, 1_000);
        let t1 = f.thread(200, 200, None, 1_000);
        let frame =
            f.builder_mut()
                .frame(FrameKind::Native, NONE, 0x1000, CodeRole::Ordinary as u8);
        let s = f.stack(&[frame]);
        f.sample(t0, 1_100, 10, s).sample(t1, 1_200, 20, s);
        let b = f.builder_mut();
        b.marker(1_150, MarkerKind::Message, "global-secret");
        let site = b.site("ev", "a.rs", 1, NONE, 0);
        b.thread_marker((t1, site), 1_250, MarkerKind::Message, Some("beta-marker"));

        let full = f.finish();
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
        let mut f = CaptureFixture::empty();
        let p0 = f.process(10, None, 1_000);
        let p1 = f.process(20, None, 1_000);
        let t0 = f.thread(10, 10, None, 1_000);
        let t1 = f.thread(20, 20, None, 1_000);

        let mk_call = |thread: u32, time: i64| Syscall {
            entered: time,
            exited: time + 10,
            ret: 8,
            args: [0; 6],
            thread,
            number: 1,
            stack: NONE,
            captures: NONE,
            captures_len: 0,
            abi: 0,
            outcome: CallOutcome::Returned as u8,
            flags: 0,
        };
        let b = f.builder_mut();
        b.syscall(
            mk_call(t0, 1_100),
            &CaptureFixture::syscall_blob(1, 0, b"alpha-secret-payload"),
        );
        b.syscall(
            mk_call(t0, 1_200),
            &CaptureFixture::syscall_blob(1, 0, b"alpha-secret-second"),
        );
        b.syscall(
            mk_call(t1, 1_300),
            &CaptureFixture::syscall_blob(1, 0, b"beta-kept-payload"),
        );

        let note_text = b.string("/beta/path");
        b.syscall_note(
            SyscallNote {
                time: 1_350,
                value: 3,
                extra: 0,
                thread: t1,
                process: p1,
                text: note_text,
                stack: NONE,
                blob: NONE,
                blob_len: 0,
                calls: 3,
                kind: NoteKind::Descriptor as u8,
                flags: 0,
            },
            b"beta-note-blob",
        );

        let mk_stat = |proc_id: u32, thread: u32| SyscallStat {
            calls: 1,
            errors: 1,
            timed: 1,
            total_ns: 100,
            min_ns: 100,
            max_ns: 100,
            bytes: 8,
            log2_ns: [0; crate::syscalls::stats::BUCKETS],
            process: proc_id,
            thread,
            number: 1,
            errnos: 0,
            errno_count: 0,
            abi: 0,
        };
        b.syscall_stat(
            mk_stat(p0, t0),
            &[SyscallErrno {
                count: 1,
                errno: 13,
            }],
        );
        b.syscall_stat(
            mk_stat(p1, t1),
            &[SyscallErrno {
                count: 2,
                errno: 11,
            }],
        );

        let full = f.finish();
        let only_b = full.project(ProjectionPolicy::OnlyPids(&BTreeSet::from([20])));
        assert!(only_b.validate().is_ok(), "{:?}", only_b.validate());
        assert_eq!(only_b.syscalls.len(), 1);
        assert_eq!(only_b.syscall_notes.len(), 1);
        assert_eq!(only_b.syscall_notes.calls[0], 1);
        assert_eq!(only_b.syscall_errnos.len(), 1);
        assert_eq!(only_b.syscall_errnos.errno[0], 11);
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
            let mut f = CaptureFixture::empty();
            f.setting("weight", "nanoseconds");
            let mut expected_kept_samples = 0_usize;
            let mut keep_pids = BTreeSet::new();
            for i in 0..proc_count {
                let pid = (u32::try_from(i).unwrap() + 1) * 10;
                let p = f.process(pid, None, 1000);
                f.setting(&format!("command {p}"), &format!("/bin/p{pid}"));
                let t = f.thread(pid, pid, None, 1000);
                let m = f.module(&format!("/bin/p{pid}"), None, [u8::try_from(i).unwrap(); 16], 4096);
                let frame = f.builder_mut().frame(FrameKind::Native, m, 0x1000 + i as u64, CodeRole::Ordinary as u8);
                let s = f.stack(&[frame]);
                for k in 0..=(i % 3) {
                    f.sample(t, 2000 + i64::try_from(k).unwrap() * 100, 50, s);
                    if (keep_mask & (1_u8 << i)) != 0 {
                        expected_kept_samples += 1;
                    }
                }
                if (keep_mask & (1_u8 << i)) != 0 {
                    keep_pids.insert(pid);
                }
            }
            let full = f.finish();
            let filtered = full.project(ProjectionPolicy::OnlyPids(&keep_pids));
            proptest::prop_assert!(filtered.validate().is_ok());
            proptest::prop_assert_eq!(filtered.samples.len(), expected_kept_samples);
            // Projection is strictly idempotent.
            proptest::prop_assert_eq!(
                &filtered.project(ProjectionPolicy::OnlyPids(&keep_pids)),
                &filtered
            );
            let all_pids: BTreeSet<u32> = (0..proc_count)
                .map(|i| (u32::try_from(i).unwrap() + 1) * 10)
                .collect();
            let kept_all = full.project(ProjectionPolicy::OnlyPids(&all_pids));
            proptest::prop_assert_eq!(kept_all.samples.len(), full.samples.len());
            let filtered_strings = String::from_utf8_lossy(&filtered.strings);
            for pid in &all_pids {
                let tag = format!("/bin/p{pid}");
                if !keep_pids.contains(pid) {
                    proptest::prop_assert!(!filtered_strings.contains(&tag), "leaked {tag}");
                }
            }
            for (new_idx, proc_row) in filtered.processes.iter().enumerate() {
                let pid = proc_row.pid;
                proptest::prop_assert!(keep_pids.contains(&pid));
                let expected_cmd = format!("/bin/p{pid}");
                proptest::prop_assert_eq!(
                    filtered.setting(&format!("command {new_idx}")),
                    Some(expected_cmd.as_str())
                );
            }
        }

        #[test]
        fn compact_window_is_idempotent_monotonic_and_prunes_idle_processes(
            proc_lifetimes in proptest::collection::vec((100_i64..4_000, 10_i64..1_000, proptest::prelude::any::<bool>()), 1..6),
            win_lo in 0_i64..4_500,
            win_len in 1_i64..2_000,
        ) {
            let window = (win_lo, win_lo + win_len);
            let mut f = CaptureFixture::empty();
            f.setting("weight", "nanoseconds");
            // Add an unused module and string to guarantee compaction can reclaim dead symbols.
            let _dead_mod = f.module("/bin/unused-dead-module", None, [9; 16], 4096);
            f.builder_mut().string("unreferenced-dead-string");

            for (i, &(start, dur, active)) in proc_lifetimes.iter().enumerate() {
                let pid = (u32::try_from(i).unwrap() + 1) * 10;
                let p = f.process(pid, Some(&format!("p{pid}")), start);
                f.builder_mut().process_exit(crate::model::Pid::new(pid), start + dur);
                f.setting(&format!("command {p}"), &format!("/bin/p{pid}"));
                let t = f.thread(pid, pid, Some("main"), start);
                f.builder_mut().thread_exit(crate::model::Tid::new(pid), start + dur);
                if active {
                    let m = f.module(&format!("/bin/p{pid}"), None, [u8::try_from(i).unwrap(); 16], 4096);
                    let fr = f.frame_in(m, &format!("fn_{pid}"), Some("a.rs"), 1, None);
                    let s = f.stack(&[fr]);
                    f.sample(t, start + dur / 2, 100, s);
                }
            }

            let full = f.finish();
            let compacted = full.compact(window);
            proptest::prop_assert_eq!(compacted.validate(), Ok(()));
            proptest::prop_assert_eq!(&compacted.compact(window), &compacted);
            proptest::prop_assert!(compacted.strings.len() <= full.strings.len());
            proptest::prop_assert!(compacted.processes.len() <= full.processes.len());
            proptest::prop_assert_eq!(compacted.samples.len(), full.samples.len());
            let strings = String::from_utf8_lossy(&compacted.strings);
            proptest::prop_assert!(!strings.contains("unused-dead-module"));
            proptest::prop_assert!(!strings.contains("unreferenced-dead-string"));
        }
    }
}
