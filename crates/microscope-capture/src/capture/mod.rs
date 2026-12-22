pub mod builder;
mod compact;
pub mod file;
#[cfg(not(target_arch = "wasm32"))]
pub mod pprof;
#[cfg(test)]
mod properties;
pub mod records;
mod table;
#[cfg(test)]
mod tests;

use crate::image::{StrId, Strings};
use crate::object::SharedSymbols;

pub use builder::{CaptureBuilder, CaptureMerger, CaptureRecorder};
pub use compact::ProjectionPolicy;
pub use records::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SettingKeyAction {
    Keep,
    Drop,
    Rename(String),
}

pub(crate) fn remap_process_setting_key(
    key: &str,
    proc_map: &[u32],
    drop_unindexed: bool,
) -> SettingKeyAction {
    if drop_unindexed && matches!(key, "program" | "pid" | "arguments" | "argv" | "command") {
        return SettingKeyAction::Drop;
    }
    for prefix in ["arguments ", "argv ", "command "] {
        if let Some(rest) = key.strip_prefix(prefix) {
            if let Ok(old_idx) = rest.parse::<u32>() {
                let mapped = proc_map.get(old_idx as usize).copied().unwrap_or(NONE);
                if mapped != NONE {
                    return SettingKeyAction::Rename(format!("{prefix}{mapped}"));
                }
            }
            return SettingKeyAction::Drop;
        }
    }
    SettingKeyAction::Keep
}

/// Normalized, columnar (`SoA`) recording of samples, off-CPU intervals, zones,
/// tasks, and syscalls.
///
/// Cross-table references use `u32` row indices (`NONE` when absent) and are
/// verified once by `Capture::validate` so hot accessors can index directly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capture {
    pub strings: Vec<u8>,
    pub settings: SettingsTable,
    pub modules: ModulesTable,
    pub processes: ProcessesTable,
    pub threads: ThreadsTable,
    pub mappings: MappingsTable,
    pub frames: FramesTable,
    pub stacks: StacksTable,
    pub samples: SamplesTable,
    pub sample_events: Vec<u32>,
    pub sample_ranges: ThreadRangesTable,
    pub frame_symbols: RangesTable,
    pub lines: LinesTable,
    pub functions: FunctionsTable,
    pub accounting: AccountingTable,
    pub off_cpu: OffCpuTable,
    pub off_cpu_ranges: ThreadRangesTable,
    pub sites: SitesTable,
    pub zones: ZonesTable,
    pub zone_ranges: ZoneRangesTable,
    pub plots: PlotsTable,
    pub markers: MarkersTable,
    pub tasks: TasksTable,
    pub task_waits: TaskWaitsTable,
    pub gaps: GapsTable,
    pub syscalls: SyscallsTable,
    pub syscall_blobs: Vec<u8>,
    pub syscall_notes: SyscallNotesTable,
    pub syscall_stats: SyscallStatsTable,
    pub syscall_errnos: SyscallErrnosTable,
}

impl Capture {
    #[must_use]
    pub fn string(&self, id: u32) -> &str {
        if id == NONE {
            return "";
        }

        Strings(&self.strings).get(StrId(id))
    }

    #[must_use]
    pub fn setting(&self, key: &str) -> Option<&str> {
        self.settings
            .iter()
            .find(|setting| self.string(setting.key) == key)
            .map(|setting| self.string(setting.value))
    }

    #[must_use]
    pub fn account(&self, kind: u32) -> u64 {
        self.accounting
            .kind
            .iter()
            .zip(&self.accounting.value)
            .filter(|&(&k, _)| k == kind)
            .map(|(_, &v)| v)
            .sum()
    }

    #[must_use]
    pub fn thread_samples(&self, range: ThreadRange) -> SamplesView<'_> {
        self.samples.slice(span_range(range.start, range.count))
    }

    /// The samples of the event the recording is of, without those of others beside it.
    pub fn main_samples(&self) -> impl Iterator<Item = Sample> + '_ {
        self.samples
            .iter()
            .enumerate()
            .filter(|&(index, _)| {
                self.sample_events
                    .get(index)
                    .is_none_or(|&event| event == 0)
            })
            .map(|(_, sample)| sample)
    }

    #[must_use]
    pub fn thread_sample_events(&self, range: ThreadRange) -> &[u32] {
        if self.sample_events.is_empty() {
            return &[];
        }
        rows(&self.sample_events, range.start, range.count)
    }

    #[must_use]
    pub fn thread_off_cpu(&self, range: ThreadRange) -> OffCpuView<'_> {
        self.off_cpu.slice(span_range(range.start, range.count))
    }

    #[must_use]
    pub fn frame_lines(&self, frame: u32) -> LinesView<'_> {
        self.frame_symbols
            .get(frame as usize)
            .map_or_else(LinesView::default, |range| {
                self.lines.slice(span_range(range.start, range.count))
            })
    }

    #[must_use]
    pub fn range_zones(&self, range: ZoneRange) -> ZonesView<'_> {
        self.zones.slice(span_range(range.start, range.count))
    }

    #[must_use]
    pub fn blob(&self, start: u32, len: u32) -> &[u8] {
        if start == NONE {
            return &[];
        }

        rows(&self.syscall_blobs, start, len)
    }

    #[must_use]
    pub fn stat_errnos(&self, stat: SyscallStat) -> SyscallErrnosView<'_> {
        self.syscall_errnos
            .slice(span_range(stat.errnos, stat.errno_count))
    }

    #[must_use]
    pub fn frame(&self, frame: u32) -> Frame {
        self.frames.row(frame as usize)
    }

    #[must_use]
    pub fn function(&self, function: u32) -> Function {
        self.functions.row(function as usize)
    }

    #[must_use]
    pub fn module(&self, module: u32) -> Module {
        self.modules.row(module as usize)
    }

    #[must_use]
    pub fn site(&self, site: u32) -> Site {
        self.sites.row(site as usize)
    }

    #[must_use]
    pub fn thread(&self, thread: u32) -> Thread {
        self.threads.row(thread as usize)
    }

    #[must_use]
    pub fn process(&self, process: u32) -> Process {
        self.processes.row(process as usize)
    }

    #[must_use]
    pub fn task(&self, task: u32) -> Task {
        self.tasks.row(task as usize)
    }

    pub fn stack_frames(&self, mut stack: u32) -> impl Iterator<Item = u32> + '_ {
        std::iter::from_fn(move || {
            let node = self.stacks.get(stack as usize)?;
            stack = node.parent;
            Some(node.frame)
        })
    }

    #[must_use]
    pub fn span(&self) -> (i64, i64) {
        let time = |key| {
            self.setting(key)
                .and_then(|value| value.parse().ok())
                .unwrap_or(0)
        };

        (time("start"), time("end"))
    }

    pub fn table_sizes(&self) -> impl Iterator<Item = (CaptureTable, u64)> + '_ {
        [
            (CaptureTable::Strings, self.strings.len() as u64),
            (CaptureTable::Settings, self.settings.byte_size() as u64),
            (CaptureTable::Modules, self.modules.byte_size() as u64),
            (CaptureTable::Processes, self.processes.byte_size() as u64),
            (CaptureTable::Threads, self.threads.byte_size() as u64),
            (CaptureTable::Mappings, self.mappings.byte_size() as u64),
            (CaptureTable::Frames, self.frames.byte_size() as u64),
            (CaptureTable::Stacks, self.stacks.byte_size() as u64),
            (CaptureTable::Samples, self.samples.byte_size() as u64),
            (
                CaptureTable::SampleRanges,
                self.sample_ranges.byte_size() as u64,
            ),
            (
                CaptureTable::FrameSymbols,
                self.frame_symbols.byte_size() as u64,
            ),
            (CaptureTable::Lines, self.lines.byte_size() as u64),
            (CaptureTable::Functions, self.functions.byte_size() as u64),
            (CaptureTable::Accounting, self.accounting.byte_size() as u64),
            (CaptureTable::OffCpu, self.off_cpu.byte_size() as u64),
            (
                CaptureTable::OffCpuRanges,
                self.off_cpu_ranges.byte_size() as u64,
            ),
            (CaptureTable::Sites, self.sites.byte_size() as u64),
            (CaptureTable::Zones, self.zones.byte_size() as u64),
            (
                CaptureTable::ZoneRanges,
                self.zone_ranges.byte_size() as u64,
            ),
            (CaptureTable::Plots, self.plots.byte_size() as u64),
            (CaptureTable::Markers, self.markers.byte_size() as u64),
            (CaptureTable::Tasks, self.tasks.byte_size() as u64),
            (CaptureTable::TaskWaits, self.task_waits.byte_size() as u64),
            (CaptureTable::Gaps, self.gaps.byte_size() as u64),
            (CaptureTable::Syscalls, self.syscalls.byte_size() as u64),
            (CaptureTable::SyscallBlobs, self.syscall_blobs.len() as u64),
            (
                CaptureTable::SyscallNotes,
                self.syscall_notes.byte_size() as u64,
            ),
            (
                CaptureTable::SyscallStats,
                self.syscall_stats.byte_size() as u64,
            ),
            (
                CaptureTable::SyscallErrnos,
                self.syscall_errnos.byte_size() as u64,
            ),
        ]
        .into_iter()
    }

    /// Returns `(element_stride, raw_bytes)` for every non-empty native column
    /// across all capture tables (used by compression benchmarks).
    #[must_use]
    pub fn raw_columns(&self) -> Vec<(usize, &[u8])> {
        let mut out: Vec<(usize, &[u8])> = Vec::new();
        if !self.strings.is_empty() {
            out.push((1, &self.strings));
        }
        self.settings.push_column_bytes(&mut out);
        self.modules.push_column_bytes(&mut out);
        self.processes.push_column_bytes(&mut out);
        self.threads.push_column_bytes(&mut out);
        self.mappings.push_column_bytes(&mut out);
        self.frames.push_column_bytes(&mut out);
        self.stacks.push_column_bytes(&mut out);
        self.samples.push_column_bytes(&mut out);
        self.sample_ranges.push_column_bytes(&mut out);
        self.frame_symbols.push_column_bytes(&mut out);
        self.lines.push_column_bytes(&mut out);
        self.functions.push_column_bytes(&mut out);
        self.accounting.push_column_bytes(&mut out);
        self.off_cpu.push_column_bytes(&mut out);
        self.off_cpu_ranges.push_column_bytes(&mut out);
        self.sites.push_column_bytes(&mut out);
        self.zones.push_column_bytes(&mut out);
        self.zone_ranges.push_column_bytes(&mut out);
        self.plots.push_column_bytes(&mut out);
        self.markers.push_column_bytes(&mut out);
        self.tasks.push_column_bytes(&mut out);
        self.task_waits.push_column_bytes(&mut out);
        self.gaps.push_column_bytes(&mut out);
        self.syscalls.push_column_bytes(&mut out);
        if !self.syscall_blobs.is_empty() {
            out.push((1, &self.syscall_blobs));
        }
        self.syscall_notes.push_column_bytes(&mut out);
        self.syscall_stats.push_column_bytes(&mut out);
        self.syscall_errnos.push_column_bytes(&mut out);
        out
    }

    /// Verifies all column alignments, cross-table indices, DAG/ordering
    /// invariants, and string/blob bounds.
    ///
    /// Enforces that stack parents precede children, per-thread sample and
    /// off-CPU ranges tile their tables in time order, zones at one depth do
    /// not overlap, and gaps are disjoint.
    pub fn validate(&self) -> Result<(), String> {
        let _span = crate::span!("capture validate");
        let symbols = self.symbols();
        validate_symbols(&symbols)?;
        self.validate_references(&symbols)
    }

    /// This capture's symbol tables, the ones a detail part shares among its chunks.
    #[must_use]
    pub fn symbols(&self) -> SharedSymbols<'_> {
        SharedSymbols {
            strings: &self.strings,
            modules: self.modules.as_view(),
            processes: self.processes.as_view(),
            frames: self.frames.as_view(),
            frame_symbols: self.frame_symbols.as_view(),
            lines: self.lines.as_view(),
            functions: self.functions.as_view(),
            stacks: self.stacks.as_view(),
            sites: self.sites.as_view(),
        }
    }

    fn validate_alignment(&self) -> Result<(), String> {
        let aligned = self.settings.columns_aligned()
            && self.processes.columns_aligned()
            && self.threads.columns_aligned()
            && self.mappings.columns_aligned()
            && self.samples.columns_aligned()
            && self.sample_ranges.columns_aligned()
            && self.accounting.columns_aligned()
            && self.off_cpu.columns_aligned()
            && self.off_cpu_ranges.columns_aligned()
            && self.zones.columns_aligned()
            && self.zone_ranges.columns_aligned()
            && self.plots.columns_aligned()
            && self.markers.columns_aligned()
            && self.tasks.columns_aligned()
            && self.task_waits.columns_aligned()
            && self.gaps.columns_aligned()
            && self.syscalls.columns_aligned()
            && self.syscall_notes.columns_aligned()
            && self.syscall_stats.columns_aligned()
            && self.syscall_errnos.columns_aligned();
        if aligned {
            Ok(())
        } else {
            Err("capture table columns have mismatched lengths".into())
        }
    }

    /// Checks every table but the shared symbols: that its references land in `symbols` and its
    /// rows keep their order. `symbols` must already have passed [`validate_symbols`].
    #[expect(
        clippy::too_many_lines,
        reason = "one check per table keeps every promise the tables make in one place"
    )]
    pub(crate) fn validate_references(&self, symbols: &SharedSymbols<'_>) -> Result<(), String> {
        self.validate_alignment()?;

        let string = |id: u32, what: &str| {
            if id == NONE || crate::image::valid_reference(symbols.strings, id, true) {
                Ok(())
            } else {
                Err(format!("{what} refers to a missing string"))
            }
        };

        let index = |id: u32, len: usize, what: &str| {
            if id == NONE || (id as usize) < len {
                Ok(())
            } else {
                Err(format!("{what} {id} is out of bounds"))
            }
        };

        let required = |id: u32, len: usize, what: &str| {
            if (id as usize) < len {
                Ok(())
            } else {
                Err(format!("{what} {id} is out of bounds"))
            }
        };

        for setting in &self.settings {
            string(setting.key, "a setting")?;
            string(setting.value, "a setting's value")?;
        }

        for &name in &self.processes.name {
            string(name, "a process")?;
        }

        for thread in &self.threads {
            string(thread.name, "a thread")?;
            required(thread.process, self.processes.len(), "a thread's process")?;
        }

        for mapping in &self.mappings {
            required(mapping.process, self.processes.len(), "a mapping's process")?;
            index(mapping.module, symbols.modules.len(), "a mapping's module")?;
        }

        grouped_times(
            self.sample_ranges.as_view(),
            &self.samples.time,
            self.threads.len(),
            "samples",
        )?;

        if !self.sample_events.is_empty() && self.sample_events.len() != self.samples.len() {
            return Err(format!(
                "sample_events has {} rows for {} samples",
                self.sample_events.len(),
                self.samples.len()
            ));
        }

        for &stack in &self.samples.stack {
            index(stack, symbols.stacks.len(), "samples")?;
        }
        for &task in &self.samples.task {
            index(task, self.tasks.len(), "samples")?;
        }

        let samples = self
            .samples
            .weight
            .iter()
            .try_fold(0_u64, |total, &weight| total.checked_add(weight));
        let waits = self
            .task_waits
            .weight
            .iter()
            .try_fold(0_u64, |total, &weight| total.checked_add(weight));
        if samples.is_none() || waits.is_none() {
            return Err(format!(
                "samples or waits weigh more than {} in all",
                u64::MAX
            ));
        }

        grouped_times(
            self.off_cpu_ranges.as_view(),
            &self.off_cpu.time,
            self.threads.len(),
            "off-CPU intervals",
        )?;

        if self.off_cpu.preempted.iter().any(|&p| p > 1) {
            return Err("an off-CPU interval has an unknown cause".into());
        }
        let known = records::OFF_CPU_BEGAN_UNSEEN | records::OFF_CPU_ENDED_UNSEEN;
        if self.off_cpu.flags.iter().any(|&f| f & !known != 0) {
            return Err("an off-CPU interval has unknown flags".into());
        }

        let mut next = 0;

        for range in &self.zone_ranges {
            required(range.thread, self.threads.len(), "a zone range's thread")?;
            if range.start != next {
                return Err("zone ranges do not tile their table".into());
            }

            next = range
                .start
                .checked_add(range.count)
                .ok_or("a zone range overflows")?;
            let starts = self
                .zones
                .start
                .get(range.start as usize..next as usize)
                .ok_or("a zone range is out of bounds")?;
            let ends = self
                .zones
                .end
                .get(range.start as usize..next as usize)
                .ok_or("a zone range is out of bounds")?;
            if ends
                .iter()
                .zip(starts.iter().skip(1))
                .any(|(&a_end, &b_start)| a_end > b_start)
            {
                return Err("zones of one depth overlap or are out of order".into());
            }
        }

        if next as usize != self.zones.len() {
            return Err("zone ranges do not cover their table".into());
        }

        for zone in &self.zones {
            if zone.site as usize >= symbols.sites.len() {
                return Err("a zone names no site".into());
            }

            if zone.end < zone.start {
                return Err("a zone ends before it begins".into());
            }

            if zone.flags & !ZONE_FLAGS != 0 {
                return Err("a zone has unknown flags".into());
            }

            string(zone.value, "a label's value")?;
        }

        for plot in &self.plots {
            index(plot.site, symbols.sites.len(), "a plot's site")?;
            index(plot.thread, self.threads.len(), "a plot's thread")?;
        }

        for marker in &self.markers {
            if MarkerKind::from_number(marker.kind).is_none() {
                return Err(format!("a marker has unknown kind {}", marker.kind));
            }

            index(marker.thread, self.threads.len(), "a marker's thread")?;
            index(marker.site, symbols.sites.len(), "a marker's site")?;
            string(marker.text, "a marker's text")?;
        }

        for task in &self.tasks {
            string(task.runtime, "a task's runtime")?;
            string(task.labels, "a task's labels")?;
            index(task.root, symbols.frames.len(), "a task's root")?;
        }

        for wait in &self.task_waits {
            required(wait.task, self.tasks.len(), "a wait's task")?;
            index(wait.stack, symbols.stacks.len(), "a wait's stack")?;
            string(wait.state, "a wait's state")?;
        }

        for gap in &self.gaps {
            if GapReason::from_number(gap.reason).is_none() {
                return Err(format!("a gap has unknown reason {}", gap.reason));
            }

            if gap.end < gap.start {
                return Err("a gap ends before it begins".into());
            }
        }

        if self
            .gaps
            .end
            .iter()
            .zip(self.gaps.start.iter().skip(1))
            .any(|(&a_end, &b_start)| b_start < a_end)
        {
            return Err("gaps overlap or are out of time order".into());
        }

        self.validate_syscalls(symbols)
    }

    fn validate_syscalls(&self, symbols: &SharedSymbols<'_>) -> Result<(), String> {
        let index = |id: u32, len: usize, what: &str| {
            if id == NONE || (id as usize) < len {
                Ok(())
            } else {
                Err(format!("{what} {id} is out of bounds"))
            }
        };

        let blob = |start: u32, len: u32, what: &str| {
            let fits = start == NONE && len == 0
                || u64::from(start) + u64::from(len) <= self.syscall_blobs.len() as u64;
            if fits {
                Ok(())
            } else {
                Err(format!("{what} bytes are out of bounds"))
            }
        };

        for call in &self.syscalls {
            index(call.thread, self.threads.len(), "a call's thread")?;
            index(call.stack, symbols.stacks.len(), "a call's stack")?;
            blob(call.captures, call.captures_len, "a call's")?;
            let start = call.captures as usize;
            if start != NONE as usize {
                let bytes = self
                    .syscall_blobs
                    .get(start..start + call.captures_len as usize)
                    .ok_or("a call's bytes are out of bounds")?;
                if records::captures_iter(bytes).any(|item| item.is_none()) {
                    return Err("a call's captured bytes are malformed".into());
                }
            }

            if microscope_syscalls::Abi::from_code(call.abi).is_none()
                || CallOutcome::from_number(call.outcome).is_none()
            {
                return Err("a call has an unknown ABI or outcome".into());
            }
        }

        let mut calls = 0;

        for note in &self.syscall_notes {
            if note.calls < calls || note.calls as usize > self.syscalls.len() {
                return Err("a note is out of order among the calls".into());
            }

            calls = note.calls;

            if NoteKind::from_number(note.kind).is_none() {
                return Err(format!("a note has unknown kind {}", note.kind));
            }

            index(note.thread, self.threads.len(), "a note's thread")?;
            index(note.process, self.processes.len(), "a note's process")?;
            index(note.stack, symbols.stacks.len(), "a note's stack")?;

            if note.text != NONE && !crate::image::valid_reference(symbols.strings, note.text, true)
            {
                return Err("a note's text refers to a missing string".into());
            }

            blob(note.blob, note.blob_len, "a note's")?;
        }

        for stat in &self.syscall_stats {
            index(stat.process, self.processes.len(), "statistics' process")?;
            index(stat.thread, self.threads.len(), "statistics' thread")?;
            let end = u64::from(stat.errnos) + u64::from(stat.errno_count);
            if end > self.syscall_errnos.len() as u64
                || microscope_syscalls::Abi::from_code(stat.abi).is_none()
            {
                return Err("statistics refer to missing errnos or an unknown ABI".into());
            }
        }

        Ok(())
    }
}

/// Checks the symbol tables a detail part shares among its chunks against each other: the string
/// pool, modules, frames, stacks, and the lines, functions and sites symbolization adds.
pub fn validate_symbols(symbols: &SharedSymbols<'_>) -> Result<(), String> {
    if !(symbols.modules.columns_aligned()
        && symbols.processes.columns_aligned()
        && symbols.frames.columns_aligned()
        && symbols.frame_symbols.columns_aligned()
        && symbols.lines.columns_aligned()
        && symbols.functions.columns_aligned()
        && symbols.stacks.columns_aligned()
        && symbols.sites.columns_aligned())
    {
        return Err("shared symbol table columns have mismatched lengths".into());
    }

    if !crate::image::valid_pool(symbols.strings, true) {
        return Err("the string pool is not NUL-terminated UTF-8".into());
    }

    let string = |id: u32, what: &str| {
        if id == NONE || crate::image::valid_reference(symbols.strings, id, true) {
            Ok(())
        } else {
            Err(format!("{what} refers to a missing string"))
        }
    };

    let index = |id: u32, len: usize, what: &str| {
        if id == NONE || (id as usize) < len {
            Ok(())
        } else {
            Err(format!("{what} {id} is out of bounds"))
        }
    };

    for module in symbols.modules {
        string(module.path, "a module")?;
        string(module.build_id, "a build id")?;
    }

    for frame in symbols.frames {
        index(frame.module, symbols.modules.len(), "a frame's module")?;
        let Some(kind) = FrameKind::from_number(frame.kind) else {
            return Err(format!("a frame has unknown kind {}", frame.kind));
        };

        if kind.named() {
            let name = u32::try_from(frame.address)
                .map_err(|_| "a named frame's key refers to a missing string".to_owned())?;
            string(name, "a named frame's key")?;
        }

        if role_of(frame.role).is_none() {
            return Err(format!("a frame has unknown role {}", frame.role));
        }
    }

    for (position, stack) in symbols.stacks.iter().enumerate() {
        let parent = stack.parent;
        if parent != NONE && parent as usize >= position {
            return Err("a stack's parent does not precede it".into());
        }

        if stack.frame as usize >= symbols.frames.len() {
            return Err("a stack names no frame".into());
        }
    }

    if !symbols.frame_symbols.is_empty() && symbols.frame_symbols.len() != symbols.frames.len() {
        return Err("symbols do not describe every frame".into());
    }

    for range in symbols.frame_symbols {
        let end = u64::from(range.start) + u64::from(range.count);
        if end > symbols.lines.len() as u64 {
            return Err("a frame's lines are out of bounds".into());
        }
    }

    for line in symbols.lines {
        if line.function as usize >= symbols.functions.len() {
            return Err("a line names no function".into());
        }

        string(line.file, "a line's file")?;
    }

    for function in symbols.functions {
        if role_of(function.role).is_none() {
            return Err("a function has an unknown role".into());
        }

        string(function.name, "a function")?;
        string(function.file, "a function's file")?;
        index(
            function.module,
            symbols.modules.len(),
            "a function's module",
        )?;
    }

    for site in symbols.sites {
        string(site.name, "a site")?;
        string(site.file, "a site's file")?;
        index(site.module, symbols.modules.len(), "a site's module")?;
    }

    Ok(())
}

fn grouped_times(
    ranges: ThreadRangesView<'_>,
    times: &[i64],
    threads: usize,
    what: &str,
) -> Result<(), String> {
    let mut next = 0;
    for range in ranges {
        let thread = range.thread;
        if thread != NONE && thread as usize >= threads {
            return Err(format!("{what} {thread} is out of bounds"));
        }

        if thread == NONE || range.start != next {
            return Err(format!("{what} ranges do not tile their table"));
        }

        next = range
            .start
            .checked_add(range.count)
            .ok_or_else(|| format!("{what} range overflows"))?;
        let group = times
            .get(range.start as usize..next as usize)
            .ok_or_else(|| format!("{what} range is out of bounds"))?;
        if group.windows(2).any(|pair| matches!(pair, [a, b] if a > b)) {
            return Err(format!("{what} are out of time order"));
        }
    }

    if next as usize != times.len() {
        return Err(format!("{what} ranges do not cover their table"));
    }

    Ok(())
}

const fn span_range(start: u32, count: u32) -> std::ops::Range<usize> {
    let start = start as usize;
    start..start + count as usize
}

#[expect(
    clippy::indexing_slicing,
    reason = "`validate` checks every range the accessors pass against its table"
)]
fn rows<T>(rows: &[T], start: u32, count: u32) -> &[T] {
    &rows[span_range(start, count)]
}
