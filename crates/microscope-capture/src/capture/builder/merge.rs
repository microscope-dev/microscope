//! Stateless [`CaptureMerger`] for combining multiple [`Capture`]s into a
//! [`CaptureRecorder`] with full cross-table index remapping.

use super::{CaptureRecorder, index, overlap, own_mut, range};
use crate::capture::records::{
    FrameKind, Line, Mapping, Marker, NONE, Plot, Process, Sample, Syscall, SyscallNote,
    SyscallStat, Thread, Zone,
};
use crate::capture::{Capture, SettingKeyAction, remap_process_setting_key};

#[derive(Debug, Default)]
pub struct Remap {
    modules: Vec<u32>,
    processes: Vec<u32>,
    threads: Vec<u32>,
    frames: Vec<u32>,
    stacks: Vec<u32>,
    sites: Vec<u32>,
    tasks: Vec<u32>,
}

impl Remap {
    #[expect(
        clippy::indexing_slicing,
        reason = "each table has an entry per row of the capture it remaps, and `validate` \
                  checks every id but `NONE` that the absorb passes"
    )]
    const fn get(table: &[u32], id: u32) -> u32 {
        if id == NONE { NONE } else { table[id as usize] }
    }

    #[must_use]
    pub fn module(&self, id: u32) -> u32 {
        Self::get(&self.modules, id)
    }

    #[must_use]
    pub fn frame(&self, id: u32) -> u32 {
        Self::get(&self.frames, id)
    }

    #[must_use]
    pub fn process(&self, id: u32) -> u32 {
        Self::get(&self.processes, id)
    }

    #[must_use]
    pub fn processes(&self) -> &[u32] {
        &self.processes
    }

    #[must_use]
    pub fn threads(&self) -> &[u32] {
        &self.threads
    }
}

/// Stateless merger that absorbs validated [`Capture`] recordings into a
/// [`CaptureRecorder`], deduplicating shared symbol/identity tables and
/// remapping every cross-table index.
#[derive(Debug, Clone, Copy, Default)]
pub struct CaptureMerger;

impl CaptureMerger {
    pub fn absorb(recorder: &mut CaptureRecorder, capture: &Capture) -> Remap {
        Self::absorb_with_policy(recorder, capture, true)
    }

    /// Like [`Self::absorb`], but keeps processes and threads distinct from
    /// earlier absorbed captures so independent `--repeat` runs never coalesce
    /// even if PIDs or synthetic timestamps match.
    pub fn absorb_run(recorder: &mut CaptureRecorder, capture: &Capture) -> Remap {
        Self::absorb_with_policy(recorder, capture, false)
    }

    fn absorb_with_policy(
        recorder: &mut CaptureRecorder,
        capture: &Capture,
        coalesce_processes: bool,
    ) -> Remap {
        let mut map = Remap::default();
        absorb_identities(recorder, capture, &mut map, coalesce_processes);
        absorb_settings(recorder, capture, &map);
        absorb_code(recorder, capture, &mut map);
        absorb_rows(recorder, capture, &map);
        map
    }

    pub fn merge<'a>(captures: impl IntoIterator<Item = &'a Capture>) -> Result<Capture, String> {
        let mut recorder = CaptureRecorder::new();
        for capture in captures {
            let _ = Self::absorb(&mut recorder, capture);
        }
        recorder.finish_read()
    }
}

fn copy_string(recorder: &mut CaptureRecorder, capture: &Capture, id: u32) -> u32 {
    if id == NONE {
        NONE
    } else {
        recorder.string(capture.string(id))
    }
}

fn absorb_settings(recorder: &mut CaptureRecorder, capture: &Capture, map: &Remap) {
    for setting in &capture.settings {
        let key = capture.string(setting.key);
        let value = capture.string(setting.value);
        let target_key = match remap_process_setting_key(key, &map.processes, false) {
            SettingKeyAction::Keep => std::borrow::Cow::Borrowed(key),
            SettingKeyAction::Rename(renamed) => std::borrow::Cow::Owned(renamed),
            SettingKeyAction::Drop => continue,
        };

        if target_key.as_ref() == crate::analysis::SYMBOL_ALIASES_SETTING {
            let extra = crate::analysis::parse_symbol_aliases_str(value);
            if let Some(merged) = crate::analysis::merge_symbol_aliases(
                recorder
                    .settings
                    .get(target_key.as_ref())
                    .map(String::as_str),
                &extra,
            ) {
                recorder.setting(target_key.as_ref(), &merged);
            }
            continue;
        }
        let keep_existing = match (
            target_key.as_ref(),
            recorder.settings.get(target_key.as_ref()),
        ) {
            ("start", Some(existing)) => existing.parse::<i64>().ok() <= value.parse().ok(),
            ("end", Some(existing)) => existing.parse::<i64>().ok() >= value.parse().ok(),
            ("program" | "pid" | "command" | "arguments" | "argv", Some(_)) => true,
            _ => false,
        };

        if !keep_existing {
            recorder.setting(&target_key, value);
        }
    }
}

fn absorb_identities(
    recorder: &mut CaptureRecorder,
    capture: &Capture,
    map: &mut Remap,
    coalesce_processes: bool,
) {
    for module in &capture.modules {
        let path = capture.string(module.path);
        let build_id = (module.build_id != NONE).then(|| capture.string(module.build_id));
        map.modules
            .push(recorder.module(path, build_id, module.digest, module.size));
    }

    for process in &capture.processes {
        let found = coalesce_processes.then(|| {
            recorder.processes.iter().position(|existing| {
                existing.pid == process.pid
                    && overlap((existing.start, existing.end), (process.start, process.end))
            })
        });
        let row = if let Some(Some(found)) = found {
            index(found)
        } else {
            let name = copy_string(recorder, capture, process.name);
            recorder.processes.push(Process { name, ..process });
            index(recorder.processes.len() - 1)
        };

        let existing = own_mut(&mut recorder.processes, row);
        existing.end = existing.end.max(process.end);
        map.processes.push(row);
    }

    for thread in &capture.threads {
        let process = Remap::get(&map.processes, thread.process);
        let found = coalesce_processes.then(|| {
            recorder.threads.iter().position(|existing| {
                existing.process == process
                    && existing.tid == thread.tid
                    && overlap((existing.start, existing.end), (thread.start, thread.end))
            })
        });
        let name = copy_string(recorder, capture, thread.name);
        let row = if let Some(Some(found)) = found {
            index(found)
        } else {
            recorder.threads.push(Thread {
                process,
                name: NONE,
                ..thread
            });
            recorder.samples.push(Vec::new());
            recorder.off_cpu.push(Vec::new());
            index(recorder.threads.len() - 1)
        };

        let existing = own_mut(&mut recorder.threads, row);
        existing.end = existing.end.max(thread.end);
        if existing.name == NONE {
            existing.name = name;
        }

        map.threads.push(row);
    }

    for mapping in &capture.mappings {
        recorder.mappings.push(Mapping {
            process: Remap::get(&map.processes, mapping.process),
            module: map.module(mapping.module),
            ..mapping
        });
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "remaps frames, symbols, stacks, sites, and tasks with per-capture memoization"
)]
fn absorb_code(recorder: &mut CaptureRecorder, capture: &Capture, map: &mut Remap) {
    if recorder.frames.is_empty() && !capture.frames.is_empty() {
        recorder.strings.reserve(
            capture.strings.len(),
            capture.frames.len() + capture.functions.len(),
        );
    }
    map.frames.reserve(capture.frames.len());
    if recorder.frames.len() < capture.frames.len() {
        let need = capture.frames.len() - recorder.frames.len();
        recorder.frames.reserve(need);
        recorder.frame_index.reserve(need);
    }

    for frame in &capture.frames {
        let kind = FrameKind::from_number(frame.kind).unwrap_or(FrameKind::Native);
        let module = map.module(frame.module);

        let address = match u32::try_from(frame.address) {
            Ok(name) if kind.named() => u64::from(copy_string(recorder, capture, name)),
            _ => frame.address,
        };

        map.frames
            .push(recorder.frame(kind, module, address, frame.role));
    }

    if !capture.frame_symbols.is_empty() {
        if recorder.functions.len() < capture.functions.len() {
            let need = capture.functions.len() - recorder.functions.len();
            recorder.functions.reserve(need);
            recorder.function_index.reserve(need);
        }
        if recorder.lines.len() < capture.lines.len() {
            recorder
                .lines
                .reserve(capture.lines.len() - recorder.lines.len());
        }
        if recorder.symbols.len() < capture.frame_symbols.len() {
            recorder
                .symbols
                .reserve(capture.frame_symbols.len() - recorder.symbols.len());
        }

        // Memoize function and file string remapping within a single capture so shared
        // functions and source file paths do not re-hash on every frame line.
        let mut func_cache: Vec<(u32, u32)> = vec![(NONE, NONE); capture.functions.len()];
        let mut last_file: (u32, u32) = (NONE, NONE);

        for ((frame, &new), record) in map.frames.iter().enumerate().zip(capture.frames.iter()) {
            let symbolized = capture
                .frame_symbols
                .get(frame)
                .is_some_and(|range| range.count > 0);
            if !symbolized || recorder.symbolized(new) {
                continue;
            }

            let module = map.module(record.module);
            let start = index(recorder.lines.len());
            let lines = capture.frame_lines(index(frame));

            for line in lines {
                let old_fn = line.function;
                let new_fn = if let Some(&(cached_mod, cached_fn)) = func_cache.get(old_fn as usize)
                    && cached_fn != NONE
                    && cached_mod == module
                {
                    cached_fn
                } else {
                    let function = capture.function(old_fn);
                    let name = copy_string(recorder, capture, function.name);
                    let decl_old = function.file;
                    let declared = if decl_old == NONE {
                        NONE
                    } else if decl_old == last_file.0 {
                        last_file.1
                    } else {
                        let id = copy_string(recorder, capture, decl_old);
                        last_file = (decl_old, id);
                        id
                    };
                    let id =
                        recorder.function(name, module, (declared, function.line), function.role);
                    if let Some(slot) = func_cache.get_mut(old_fn as usize) {
                        *slot = (module, id);
                    }
                    id
                };
                let file_old = line.file;
                let file = if file_old == NONE {
                    NONE
                } else if file_old == last_file.0 {
                    last_file.1
                } else {
                    let id = copy_string(recorder, capture, file_old);
                    last_file = (file_old, id);
                    id
                };
                recorder.lines.push(Line {
                    function: new_fn,
                    file,
                    ..line
                });
            }

            recorder.symbols.insert(new, range(start, lines.len()));
        }
    }

    map.stacks.reserve(capture.stacks.len());
    if recorder.stacks.len() < capture.stacks.len() {
        let need = capture.stacks.len() - recorder.stacks.len();
        recorder.stacks.reserve(need);
        recorder.stack_index.reserve(need);
    }
    for stack in &capture.stacks {
        let parent = Remap::get(&map.stacks, stack.parent);
        let frame = Remap::get(&map.frames, stack.frame);
        let stack = recorder.child(parent, frame);
        map.stacks.push(stack);
    }

    for site in &capture.sites {
        let name = capture.string(site.name);
        let file = capture.string(site.file);
        let module = map.module(site.module);
        map.sites
            .push(recorder.site(name, file, site.line, module, site.kind));
    }

    for task in &capture.tasks {
        let runtime = capture.string(task.runtime);
        let new = recorder.task(runtime, task.number, task.first_seen);
        recorder.task(runtime, task.number, task.last_seen);

        let root = match task.root {
            NONE => NONE,
            root => Remap::get(&map.frames, root),
        };

        let labels = (task.labels != NONE).then(|| capture.string(task.labels));
        recorder.describe_task(new, root, labels);
        map.tasks.push(new);
    }
}

fn absorb_rows(recorder: &mut CaptureRecorder, capture: &Capture, map: &Remap) {
    let remap_sample = |sample: Sample| Sample {
        stack: Remap::get(&map.stacks, sample.stack),
        task: Remap::get(&map.tasks, sample.task),
        ..sample
    };

    for range in &capture.sample_ranges {
        let thread = Remap::get(&map.threads, range.thread);
        let events = capture.thread_sample_events(range);
        own_mut(&mut recorder.samples, thread).extend(
            capture
                .thread_samples(range)
                .iter()
                .enumerate()
                .map(|(idx, row)| (remap_sample(row), events.get(idx).copied().unwrap_or(0))),
        );
    }

    for range in &capture.off_cpu_ranges {
        let thread = Remap::get(&map.threads, range.thread);
        own_mut(&mut recorder.off_cpu, thread).extend(capture.thread_off_cpu(range).iter());
    }

    for account in &capture.accounting {
        recorder.count(account.kind, account.value);
    }

    // Feed zones in reverse depth and order so `depths`'s `Reverse(order)`
    // tie-breaker preserves original nesting for identical-bound zones.
    for range in capture.zone_ranges.iter().rev() {
        let thread = Remap::get(&map.threads, range.thread);
        for zone in capture.range_zones(range).iter().rev() {
            let value = copy_string(recorder, capture, zone.value);
            let zone = Zone {
                site: Remap::get(&map.sites, zone.site),
                value,
                ..zone
            };

            recorder.zone(thread, zone);
        }
    }

    for plot in &capture.plots {
        recorder.plots.push(Plot {
            site: Remap::get(&map.sites, plot.site),
            thread: Remap::get(&map.threads, plot.thread),
            ..plot
        });
    }

    for marker in &capture.markers {
        let text = copy_string(recorder, capture, marker.text);
        recorder.markers.push(Marker {
            thread: Remap::get(&map.threads, marker.thread),
            site: Remap::get(&map.sites, marker.site),
            text,
            ..marker
        });
    }

    for wait in &capture.task_waits {
        let state = capture.string(wait.state);
        let task = Remap::get(&map.tasks, wait.task);
        let stack = Remap::get(&map.stacks, wait.stack);
        recorder.task_wait(task, wait.time, wait.weight, stack, state);
    }

    recorder.gaps.extend(capture.gaps.iter());
    absorb_syscalls(recorder, capture, map);
}

fn absorb_syscalls(recorder: &mut CaptureRecorder, capture: &Capture, map: &Remap) {
    let calls = index(recorder.syscalls.len());
    let bytes = |start: u32, len: u32| capture.blob(start, len);

    for call in &capture.syscalls {
        let row = Syscall {
            thread: Remap::get(&map.threads, call.thread),
            stack: Remap::get(&map.stacks, call.stack),
            ..call
        };

        recorder.syscall(row, bytes(call.captures, call.captures_len));
    }

    for note in &capture.syscall_notes {
        let text = copy_string(recorder, capture, note.text);
        let row = SyscallNote {
            thread: Remap::get(&map.threads, note.thread),
            process: Remap::get(&map.processes, note.process),
            stack: Remap::get(&map.stacks, note.stack),
            text,
            calls: calls + note.calls,
            ..note
        };

        recorder.push_note(row, bytes(note.blob, note.blob_len));
    }

    for stat in &capture.syscall_stats {
        let errnos = capture.stat_errnos(stat);
        let row = SyscallStat {
            process: Remap::get(&map.processes, stat.process),
            thread: Remap::get(&map.threads, stat.thread),
            ..stat
        };

        recorder.syscall_stat_iter(row, errnos.iter());
    }
}
