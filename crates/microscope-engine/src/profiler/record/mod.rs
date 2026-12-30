//! Converts raw per-CPU `perf` record streams into a time-ordered `Capture`,
//! resolving mappings, JIT code, stack unwinds, BPF interpreter outputs,
//! off-CPU intervals, and in-process probe events.

mod cuts;
mod enrich;
mod held;
mod image_store;
mod modules;
mod moment;
mod off_cpu;
mod reorder;
mod sample;
mod state;

use std::collections::{BTreeMap, BTreeSet};

use std::sync::Arc;

use foldhash::HashMap;

use super::Cuts;
use super::calls::Branch;
use super::collector::FoundProbes;
use super::interpreted::{self, Interpreted, Walked};
use super::probes::{Event, SiteRecord, Stacks};
use crate::capture::records::{AccountKind, GapReason, MarkerKind, Truncation};
use crate::profiler::perf_decode as decode;
use crate::profiler::perf_types as perf;
use cuts::{Cut, End};
use held::Batches;

use crate::capture::{Capture, CaptureBuilder};
use crate::debug_info::{DebugFileSearch, DebugInfo};
use crate::model::{Pid, Tid};
use crate::unwind::sample::FrameRules;
use crate::{ImageAddress, LoadedModule, ModuleImageId};

use sample::unwind_with_modules;
pub use state::Sites;
use state::{
    CaptureSink, DebugLoading, Image, InstructionStreams, Loads, Mapped, Pair, PendingSource,
    ProbeTracker, ProcessState, ProfilerModules, ProfilerStats, ReorderBuffer, SampleScratch,
    TaskCorrelator, UnwindEngine, image_of, image_of_mut, is_dynamic_linker, is_jsc_binary,
    record_at,
};

fn modules_in(process: &ProcessState, images: &[Image]) -> Vec<(LoadedModule, DebugInfo)> {
    let mut seen = BTreeSet::new();
    process
        .mapped
        .iter()
        .filter(|mapped| {
            let window = mapped
                .loaded
                .window
                .map(|window| (window.start.get(), window.end.get()));
            seen.insert((mapped.image, window))
        })
        .filter_map(|mapped| {
            let info = images.get(mapped.image)?.info.clone()?;
            Some((mapped.loaded, info))
        })
        .collect()
}

fn find_interpreter(
    interpreted: &mut Interpreted,
    pid: Pid,
    process: &ProcessState,
    images: &[Image],
) {
    if interpreted.stale(pid, process.mappings) {
        interpreted.find(pid, process.mappings, &modules_in(process, images));
    }
}

const READ_SLACK: u64 = 2_000_000;

const READ_DRAINS: u32 = 4;

fn code_at(
    processes: &BTreeMap<Pid, ProcessState>,
    images: &[Image],
    pid: Pid,
    address: u64,
) -> Option<interpreted::CodeAt> {
    let mapped = processes
        .get(&pid)?
        .mapped
        .iter()
        .find(|mapped| mapped.start <= address && address < mapped.end)?;
    let image = images.get(mapped.image)?;
    if image.generated {
        return Some(interpreted::CodeAt::Generated);
    }
    image.v8.then(|| {
        interpreted::CodeAt::Runtime(
            mapped
                .loaded
                .load_bias
                .wrapping_unload(crate::VirtualAddress::new(address)),
        )
    })
}

fn span_with(
    prev: Option<std::ops::Range<u64>>,
    added: &std::ops::Range<u64>,
) -> std::ops::Range<u64> {
    prev.map_or_else(|| added.clone(), |prev| prev.start..added.end)
}

type LoadedImageSource = (
    Option<(DebugInfo, bool)>,
    Option<(std::fs::File, u64)>,
    std::time::Duration,
);

fn load_pending_source(
    source: Option<PendingSource>,
    load_path: &std::path::Path,
    digest: [u8; 16],
    id: ModuleImageId,
    after_collection: bool,
    search: &DebugFileSearch,
) -> LoadedImageSource {
    let cpu_began = thread_cpu();
    let mut pinned_file: Option<(std::fs::File, u64)> = None;
    let loaded = source
        .and_then(|source| match source {
            PendingSource::Bytes(data) => {
                if after_collection && load_path.is_absolute() {
                    crate::debug_info::load_profile_module_bytes(load_path, &data, id, search).ok()
                } else {
                    crate::debug_info::load_module_bytes(load_path, &data, id, search)
                        .ok()
                        .map(|info| (info, false))
                }
            }
            PendingSource::File(opened, len) => {
                if after_collection && load_path.is_absolute() {
                    let res = crate::debug_info::load_profile_module_file(
                        load_path, &opened, len, digest, id, search,
                    )
                    .ok();
                    if res.as_ref().is_some_and(|(_, deferred)| *deferred) {
                        pinned_file = Some((opened, len));
                    }
                    res
                } else {
                    let data = crate::debug_info::elf_file::read_all(&opened, len).ok()?;
                    crate::debug_info::load_module_bytes(load_path, &data, id, search)
                        .ok()
                        .map(|info| (info, false))
                }
            }
        })
        .or_else(|| {
            crate::backend::load_system_cached_module(load_path, id).map(|info| (info, false))
        });
    (loaded, pinned_file, thread_cpu().saturating_sub(cpu_began))
}

fn match_exited_v8_builtin_copy(
    access: &crate::process_atlas::ProcessAccess,
    code: &std::ops::Range<u64>,
    live_mapping: &std::io::Result<Option<perf::Mapped>>,
    v8: &[(usize, &Mapped, &Image, &DebugInfo)],
) -> Option<(Mapped, ImageAddress, u64)> {
    // When a V8 process exits (or enters zombie state after `exit_mm` clears
    // `/proc/<pid>/maps`) before deferred `Mmap` records are replayed, match
    // each isolate's page-aligned builtin remap against a copy range already
    // proven on this `Image` (or its static `Builtins_*` span).
    let mapping_gone = live_mapping.as_ref().map_or(true, Option::is_none)
        || access
            .mapping_at(code.start)
            .map_or(true, |mapping| mapping.is_none());
    if !mapping_gone {
        return None;
    }
    let page = crate::unwind::code_copies::PAGE;
    let mapped_len = code.end.checked_sub(code.start)?;
    v8.iter().find_map(|&(_, mapped, image, info)| {
        let (start, end) = image.copied.or_else(|| {
            *image
                .v8_builtins_span
                .get_or_init(|| v8_builtins_span(&info.image))
        })?;
        let length = end.get().checked_sub(start.get())?;
        let aligned = (length.checked_add(page - 1)?) & !(page - 1);
        (length > 0 && mapped_len == aligned).then_some((*mapped, start, length))
    })
}

fn v8_builtins_span(image: &crate::ModuleImage) -> Option<(ImageAddress, ImageAddress)> {
    use crate::runtime_model::RuntimeImage as _;
    let symbols = image.functions_starting("Builtins_");
    let start = symbols.iter().map(|symbol| symbol.address).min()?;
    let end = symbols
        .iter()
        .filter_map(|symbol| symbol.address.checked_add(symbol.size?))
        .max()?;
    (start <= end).then_some((start, end))
}

/// Records of BPF's whose samples have not been read yet.
type Unpaired = Vec<Waiting>;

#[derive(Debug, Clone, Copy)]
struct Waiting {
    of: (Tid, u32),
    time: u64,
    index: usize,
    moment: bool,
}

type NamedFrame = (u32, Option<Arc<str>>);

/// Time-orders per-CPU `perf` records up to a watermark and builds a `Capture`.
///
/// Records past the watermark (or after a probe/mapping sync stop) stay in
/// `reorder.held` across drains until all CPUs have caught up, preserving causal
/// ordering for mappings, context switches, and BPF `Output`/`Sample` pairing.
pub struct Processor {
    sink: CaptureSink,
    modules: ProfilerModules,
    reorder: ReorderBuffer,
    unwind: UnwindEngine,
    tasks: TaskCorrelator,
    probes: ProbeTracker,
    stats: ProfilerStats,
}

impl Processor {
    pub fn new(search: DebugFileSearch, limit: usize) -> Self {
        let search = crate::runtime_extensions::with_default_extensions(search);
        let pool_began = crate::pool::cpu();
        Self {
            sink: CaptureSink {
                builder: CaptureBuilder::new(),
                cut: Cut::new(Cuts::Whole),
                off_cpu: off_cpu::OffCpu::default(),
                repeats: None,
                fixed_period: None,
                fixed_event_periods: HashMap::default(),
                fixed_period_ids: Vec::new(),
                gaps: Vec::new(),
                gaps_end: 0,
                shares: Vec::new(),
                unkept: None,
                exact_pids: None,
                root_pid: None,
                root_exec_awaiting_mmap: false,
                event_by_id: HashMap::default(),
                program_ran: 0,
                events_ran: Vec::new(),
                unsampled_kernel_cap: None,
                raw_ids: Vec::new(),
                instructions: InstructionStreams::default(),
            },
            modules: ProfilerModules {
                access_table: crate::process_atlas::ProcessAccessTable::default(),
                search,
                images: Vec::new(),
                image_index: HashMap::default(),
                vdso: crate::process_atlas::VdsoCache::Unread,
                processes: BTreeMap::new(),
                exited_jit: Vec::new(),
                recorded_since: std::time::SystemTime::now(),
                next_module: 0,
                symbols_later: false,
                debug_loading: DebugLoading::Full,
                lost_mappings: std::collections::VecDeque::new(),
                live_unmapped: std::collections::VecDeque::new(),
            },
            reorder: ReorderBuffer {
                batches: Batches::default(),
                loading_blocks: None,
                held: Vec::new(),
                loads: Loads::AsMapped,
                stopped: None,
                records: Vec::new(),
                order: Vec::new(),
                processed_to: 0,
                untrusted: 0,
                latest: 0,
                first: None,
            },
            unwind: UnwindEngine {
                rules: FrameRules::default(),
                limit: limit.max(1),
                registers: Vec::with_capacity(decode::DWARF_REGISTERS.len()),
                scratch: SampleScratch::default(),
                kernel_leaves: HashMap::default(),
                kernel_stacks: false,
                chain: Vec::new(),
                frames: Vec::new(),
                stacks: Stacks::default(),
                parallel_modules: Vec::new(),
                parallel_results: Vec::new(),
                stack_bytes: 0,
                registers_at: perf::RegistersAt::default(),
            },
            tasks: TaskCorrelator {
                tasks_of: None,
                located: std::collections::VecDeque::new(),
                unclaimed: Vec::new(),
            },
            probes: ProbeTracker {
                probes_mapped: BTreeSet::new(),
                probes_found: Vec::new(),
                probes_executed: BTreeMap::new(),
                triggered: false,
                interpreted: None,
                label_period_ns: None,
                paired: Pair::default(),
                spare_bytes: Vec::new(),
            },
            stats: ProfilerStats {
                ingesting: std::time::Duration::ZERO,
                began: process_cpu(),
                setup: None,
                loading: std::time::Duration::ZERO,
                collection: std::time::Duration::ZERO,
                pool_began,
                thread_changes: 0,
                samples_recorded: 0,
                exact_ips: BTreeMap::new(),
                processed: 0,
            },
        }
    }

    pub fn register_event_ids(&mut self, ids: &[(u64, u32)]) {
        for &(id, event) in ids {
            self.sink.event_by_id.insert(id, event);
            let period = self.sink.fixed_event_periods.get(&event).copied();
            self.sink.fixed_period_ids.push((id, period));
        }
    }

    pub fn register_raw_ids(&mut self, ids: &[u64]) {
        self.sink.raw_ids.extend_from_slice(ids);
    }

    /// Keeps the instructions `event` tags as the samples of `stream`.
    pub fn set_tagged_stream(&mut self, event: u32, stream: u32) {
        self.sink.instructions.tagged.insert(event, stream);
    }

    pub const fn set_ibs_stalls_stream(&mut self, stream: u32) {
        self.sink.instructions.stalls = Some(stream);
    }

    pub const fn set_registers_at(&mut self, at: perf::RegistersAt) {
        self.unwind.registers_at = at;
    }

    pub const fn copies_stacks_of(&mut self, bytes: u32) {
        self.unwind.stack_bytes = bytes as u64;
    }

    pub const fn set_kernel_stacks(&mut self, enabled: bool) {
        self.unwind.kernel_stacks = enabled;
    }

    /// Sets the nanosecond span attributed to each sample for GIL / V8 isolate
    /// label zones when `sample.period` is in non-nanosecond hardware units.
    pub const fn set_label_period_ns(&mut self, period_ns: Option<u64>) {
        self.probes.label_period_ns = period_ns;
    }

    pub(super) fn restrict_pids(&mut self, pids: BTreeSet<Pid>) {
        self.sink.exact_pids = Some(pids);
    }

    pub(super) const fn root_pid(&mut self, pid: Pid) {
        self.sink.root_pid = Some(pid);
    }

    pub fn set_access_table(&mut self, table: crate::process_atlas::ProcessAccessTable) {
        if let Some(interpreted) = &mut self.probes.interpreted {
            interpreted.set_access_table(table.clone());
        }
        self.modules.access_table = table;
    }

    pub fn interpret(&mut self, outputs: Vec<u64>) {
        self.probes.interpreted = Some(Interpreted::with_access_table(
            outputs,
            self.modules.access_table.clone(),
        ));
    }

    /// Returns `true` when any loaded image or tracked process is Bun/JSC, which
    /// resolves `LLInt` and JIT frames by reading live process memory.
    #[must_use]
    pub fn has_live_jsc(&self) -> bool {
        self.modules.images.iter().any(|img| img.bun)
            || self
                .modules
                .processes
                .values()
                .any(|process| process.is_jsc)
    }

    pub fn walked_early(&mut self) -> Vec<Walked> {
        self.probes
            .interpreted
            .as_mut()
            .map_or_else(Vec::new, Interpreted::take_early)
    }

    fn mapped_early(&mut self, mmap: &decode::Mmap<'_>) {
        if let Some(interpreted) = &mut self.probes.interpreted {
            let program = self
                .modules
                .processes
                .get(&mmap.pid)
                .map_or(0, |process| process.execs);
            interpreted.mapped_early(mmap, program);
        }
    }

    /// Updates early runtime layout state from `Mmap` and `Comm { exec: true }`
    /// records before the full reorder pass finishes.
    pub(super) fn observe_early(&mut self, record: &decode::Record<'_>) {
        match record {
            decode::Record::Mmap(mmap) => self.mapped_early(mmap),
            decode::Record::Comm {
                pid,
                exec: true,
                time,
                ..
            } => self.executed_early(*pid, *time),
            _ => {}
        }
    }

    /// An `exec` replaces the runtime, so the early layout from before it must
    /// not hide the new image's layout.
    fn executed_early(&mut self, pid: Pid, time: u64) {
        if let Some(interpreted) = &mut self.probes.interpreted {
            interpreted.forget_early(pid, time);
        }
    }

    pub fn walked(&mut self) -> Vec<Walked> {
        let Some(interpreted) = &mut self.probes.interpreted else {
            return Vec::new();
        };

        let mut walked: Vec<Walked> = self
            .modules
            .processes
            .iter()
            .filter_map(|(&pid, process)| {
                find_interpreter(interpreted, pid, process, &self.modules.images);
                interpreted.walked(pid, process.execs)
            })
            .collect();

        walked.extend(interpreted.early_unknown(|pid| self.modules.processes.contains_key(&pid)));
        walked
    }

    pub const fn thread_changes(&self) -> u64 {
        self.stats.thread_changes
    }

    pub const fn builder(&mut self) -> &mut CaptureBuilder {
        &mut self.sink.builder
    }

    pub const fn fixed_period(&mut self, period: u64) {
        self.sink.fixed_period = Some(period);
    }

    pub fn fixed_period_for_event(&mut self, event: u32, period: u64) {
        if event == 0 {
            self.sink.fixed_period = Some(period);
        } else {
            self.sink.fixed_event_periods.insert(event, period);
        }
    }

    pub const fn repeats_when(&mut self, address: u64, branch: Branch) {
        self.sink.repeats = Some((address, branch));
    }

    pub fn attached(&mut self, pid: Pid, time: u64) {
        let at = time.cast_signed();
        self.reorder.first.get_or_insert(time);
        self.reorder.latest = self.reorder.latest.max(time);

        let access = self.modules.access_table.access(pid.get());
        let (proc_name, threads) = access.attached_threads();
        let process = self.sink.builder.process(pid, at);
        if let Some(name) = proc_name {
            self.sink.builder.process_name(process, &name);
        }

        self.read_command(pid, at);

        for (tid, thread_name) in threads {
            let thread = self.thread(pid, tid, at);
            if let Some(name) = thread_name {
                self.sink.builder.thread_name(thread, &name);
            }
        }

        match access.mappings() {
            Ok(mappings) => {
                for mapped in mappings {
                    self.mmap(&decode::Mmap {
                        pid,
                        start: mapped.start,
                        length: mapped.end - mapped.start,
                        file_offset: mapped.file_offset,
                        inode: Some(mapped.inode),
                        executable: mapped.executable,
                        path: &mapped.path,
                        time,
                    });
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                self.sink.builder.setting(
                    &format!("process {} mappings", pid.get()),
                    &format!(
                        "not read: permission denied reading /proc/{}/maps (container or user/group isolation)",
                        pid.get()
                    ),
                );
            }
            Err(_) => {}
        }
    }

    fn counts(&mut self, counts: perf::Counts) {
        let perf::Counts {
            counted,
            lost_samples,
            lost_records,
            untrusted,
            shortened,
            program_ran,
            events_ran,
            unsampled_kernel_cap,
        } = counts;
        self.sink.program_ran = program_ran;
        self.sink.events_ran = events_ran;
        self.sink.unsampled_kernel_cap = unsampled_kernel_cap;
        for (kind, total) in [
            (AccountKind::Counted, counted),
            (AccountKind::LostSamples, lost_samples),
            (AccountKind::LostRecords, lost_records),
            (AccountKind::ShortenedStacks, shortened),
        ] {
            let had = self.sink.builder.account(kind as u32);
            self.sink
                .builder
                .count(kind as u32, total.saturating_sub(had));
        }

        let skipped = untrusted.saturating_sub(self.reorder.untrusted);
        if skipped > 0 {
            self.sink
                .builder
                .count(AccountKind::Malformed as u32, skipped);
        }

        self.reorder.untrusted = untrusted;
    }

    pub fn cuts(&mut self, cuts: Cuts) {
        debug_assert!(
            self.reorder.first.is_none(),
            "cut once a record was processed"
        );
        self.sink.cut = Cut::new(cuts);
    }

    pub fn observe(&mut self, time: u64, counts: perf::Counts) {
        if let Some(counts) = self.sink.cut.observe(time, counts) {
            self.counts(counts);
        }
    }

    pub fn observed(&self, at: u64) -> bool {
        self.sink.cut.observed(at, self.reorder.processed_to)
    }

    fn account_before(&mut self, time: u64) {
        while let Some((at, counts)) = self.sink.cut.ripe(time) {
            self.counts(counts);
            if let Some(start) = self.sink.cut.mark(at, self.sink.builder.accounts()) {
                self.sink.builder.forget_before(start.cast_signed());
            }
        }
    }

    const fn record_pid(record: &decode::Record<'_>) -> Option<Pid> {
        match record {
            decode::Record::Sample(sample) => Some(sample.pid),
            decode::Record::Mmap(mmap) => Some(mmap.pid),
            decode::Record::Output { pid, .. }
            | decode::Record::Comm { pid, .. }
            | decode::Record::Fork { pid, .. }
            | decode::Record::Exit { pid, .. }
            | decode::Record::Switch { pid, .. } => Some(*pid),
            decode::Record::Lost { .. }
            | decode::Record::Throttle { .. }
            | decode::Record::Other { .. } => None,
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "dispatches every perf record variant in one match"
    )]
    pub(super) fn process(&mut self, record: decode::Record<'_>) {
        if let Some(allowed) = &self.sink.exact_pids
            && let Some(pid) = Self::record_pid(&record)
            && !allowed.contains(&pid)
        {
            return;
        }
        let time = record.time().unwrap_or(self.reorder.latest);
        self.account_before(time);
        self.map_lost_before(time);
        if time < self.reorder.latest.max(self.reorder.processed_to) {
            self.sink.builder.count(AccountKind::LateRecords as u32, 1);
        }

        self.reorder.latest = self.reorder.latest.max(time);
        self.reorder.first = Some(self.reorder.first.map_or(time, |first| first.min(time)));
        let at = time.cast_signed();

        match record {
            decode::Record::Sample(sample) => self.sample(&sample),
            decode::Record::Mmap(mmap) => self.mmap(&mmap),
            decode::Record::Comm {
                pid,
                tid,
                name,
                exec,
                ..
            } => {
                let name = String::from_utf8_lossy(name);
                let thread = self.thread(pid, tid, at);
                self.sink.builder.thread_name(thread, &name);
                if exec {
                    let state = self.modules.processes.entry(pid).or_default();
                    state.execs += 1;
                    self.stats.thread_changes += 1;
                    state.command_read = false;
                    state.is_jsc = false;
                    state.mapped.edit().clear();
                    state.before_v8.clear();
                    state.before_jsc.clear();
                    state.stored_code.clear();
                    state.bun_reader = None;
                    state.bun_path = None;
                    state.bun_missing_pc_map_noted = false;
                    state.bun_fallback_noted = false;
                    state.jit.set_recorded_since(self.modules.recorded_since);
                    state.jit.identify_if_needed(pid.get());
                    state.jit.exec();
                    if let Some(interpreted) = &mut self.probes.interpreted {
                        interpreted.forget(pid);
                        interpreted.forget_early(pid, time);
                    }

                    self.probes_executed_by(pid);
                    let process = self.sink.builder.process(pid, at);
                    self.sink.builder.process_name(process, &name);
                    self.sink
                        .builder
                        .setting(&super::command_setting(process), "");
                    self.sink
                        .builder
                        .setting(&super::arguments_setting(process), "[]");
                    if self.sink.root_pid == Some(pid) {
                        self.sink.root_exec_awaiting_mmap = true;
                        if !name.is_empty() {
                            self.sink.builder.setting("executed", &name);
                        }
                        self.sink.builder.setting("executed at", &at.to_string());
                    }
                } else if tid == pid.leader() {
                    let process = self.sink.builder.process(pid, at);
                    self.sink.builder.process_name(process, &name);
                }

                if exec || tid == pid.leader() {
                    self.read_command(pid, at);
                }
            }
            decode::Record::Fork {
                pid,
                ppid,
                tid,
                ptid,
                ..
            } => self.fork((pid, tid), (ppid, ptid), at),

            decode::Record::Switch {
                pid,
                tid,
                out,
                preempted,
                ..
            } => {
                let thread = self.thread(pid, tid, at);

                if out {
                    self.sink
                        .off_cpu
                        .left(&mut self.sink.builder, tid, (thread, time, preempted));
                } else {
                    self.sink.off_cpu.back(&mut self.sink.builder, tid, time);
                }
            }
            decode::Record::Exit { pid, tid, .. } => {
                self.stats.thread_changes += 1;
                self.sink.off_cpu.exited(&mut self.sink.builder, tid);
                self.sink.builder.thread_exit(tid, at);
                if let Some(interpreted) = &mut self.probes.interpreted {
                    interpreted.thread_exited(pid, tid);
                }

                let ended = self.modules.processes.get_mut(&pid).is_some_and(|process| {
                    process.threads.remove(&tid);
                    process.threads.is_empty()
                });
                if ended {
                    if let Some(process) = self.modules.processes.remove(&pid)
                        && process.jit.has_state()
                    {
                        const MAX_EXITED_JIT: usize = 64;
                        if self.modules.exited_jit.len() >= MAX_EXITED_JIT {
                            self.modules.exited_jit.remove(0);
                        }
                        self.modules.exited_jit.push((pid, process.jit));
                    }
                    self.sink.builder.process_exit(pid, at);
                }
            }

            decode::Record::Throttle { .. } => {
                self.sink.builder.count(AccountKind::Throttles as u32, 1);
            }
            decode::Record::Lost { time, .. } => self.lost(time),
            decode::Record::Output { .. } | decode::Record::Other { .. } => {}
        }
    }

    fn read_command(&mut self, pid: Pid, time: i64) {
        if !began_by(pid.get(), time) {
            return;
        }

        let Ok(bytes) =
            crate::backend::process_cmdline(crate::ProcessId::new(u64::from(pid.get())))
        else {
            return;
        };
        let command = bytes
            .split(|byte| *byte == 0)
            .filter(|argument| !argument.is_empty())
            .map(String::from_utf8_lossy)
            .collect::<Vec<_>>()
            .join(" ");
        if !command.is_empty() {
            let process = self.sink.builder.process(pid, time);
            self.sink
                .builder
                .setting(&super::command_setting(process), &command);
            self.sink.builder.setting(
                &super::arguments_setting(process),
                &super::encode_cmdline(&bytes),
            );
        }
    }

    fn fork(&mut self, (pid, tid): (Pid, Tid), (parent, maker): (Pid, Tid), at: i64) {
        self.stats.thread_changes += 1;
        if tid == pid.leader() && pid != parent {
            let (mapped, before_v8, is_jsc, before_jsc) = self
                .modules
                .processes
                .get(&parent)
                .map(|parent| {
                    (
                        parent.mapped.clone(),
                        parent.before_v8.clone(),
                        parent.is_jsc,
                        parent.before_jsc.clone(),
                    )
                })
                .unwrap_or_default();
            let child = self.modules.processes.entry(pid).or_default();
            child.mapped = mapped;
            child.before_v8 = before_v8;
            child.is_jsc = is_jsc;
            child.before_jsc = before_jsc;
            child.jit.set_recorded_since(self.modules.recorded_since);
            child.jit.identify_if_needed(pid.get());
            if let Some(interpreted) = &mut self.probes.interpreted {
                interpreted.forked(parent, pid);
            }
        }

        let thread = self.thread(pid, tid, at);
        self.sink.builder.inherit_name(thread, maker);
        if tid == pid.leader() && pid != parent {
            self.read_command(pid, at);
        }
    }

    fn thread(&mut self, pid: Pid, tid: Tid, time: i64) -> u32 {
        self.modules
            .processes
            .entry(pid)
            .or_default()
            .threads
            .insert(tid);
        self.sink.builder.thread(pid, tid, time)
    }

    pub fn snapshot(&mut self) -> Capture {
        let _span = crate::span!("record snapshot");
        self.symbolize_jit_late();
        self.symbolize_new();
        let mut builder = self.sink.builder.clone();
        if self
            .modules
            .images
            .iter()
            .any(|image| image.deferred.is_some())
        {
            builder.setting("symbols", "later");
        }
        let end = self.end(&mut builder, self.reorder.latest);
        self.close(&mut builder, end);
        self.start(&mut builder);
        self.scale(&mut builder);
        self.exact_ips(&mut builder);
        self.trimmed(builder.finish(), end)
    }

    pub fn finish(mut self) -> Capture {
        let _span = crate::span!("record finish");
        self.ingest(&[], None);
        self.symbolize_jit_late();
        if !self.modules.symbols_later {
            self.enrich();
        }
        self.symbolize_new();
        let mut builder = std::mem::take(&mut self.sink.builder);
        let end = self.end(&mut builder, self.reorder.latest);
        self.close(&mut builder, end);
        self.start(&mut builder);
        self.scale(&mut builder);
        self.exact_ips(&mut builder);
        self.trimmed(builder.finish(), end)
    }

    /// Counts only the events that can be exact: a clock beside them never is.
    fn exact_ips(&self, builder: &mut CaptureBuilder) {
        let precise = self
            .stats
            .exact_ips
            .values()
            .filter(|(exact, _)| *exact > 0);
        let (exact, all) = precise.fold((0, 0), |sum, of| (sum.0 + of.0, sum.1 + of.1));
        if exact > 0 {
            builder.setting("exact ip samples", &format!("{exact}/{all}"));
        }
    }

    fn trimmed(&self, capture: Capture, end: u64) -> Capture {
        if matches!(self.sink.cut, Cut::Whole) {
            return capture;
        }
        let start = self.start_time().unwrap_or(end);
        capture.compact((start.cast_signed(), end.cast_signed()))
    }

    pub fn save(&mut self) -> Option<Capture> {
        if !matches!(self.sink.cut, Cut::Segments { .. }) {
            return Some(self.snapshot());
        }

        let End::At(mark) = self.sink.cut.end() else {
            return None;
        };
        if self.start_time().is_none_or(|start| mark.time <= start) {
            return None;
        }

        self.symbolize_new();
        let mut builder = self.sink.builder.clone();
        let end = self.end(&mut builder, self.stats.processed);
        self.close(&mut builder, end);
        let accounts = builder.accounts().clone();
        self.start(&mut builder);
        self.scale(&mut builder);
        builder.forget_from(end.cast_signed());
        builder.setting("end", &end.to_string());

        self.sink.builder.forget_before(end.cast_signed());
        self.sink.shares.retain(|share| share.until > end);
        let capture = self.trimmed(builder.finish(), end);
        if let Cut::Segments { start: from, .. } = &mut self.sink.cut {
            *from = Some(cuts::Mark {
                time: end,
                accounts,
            });
        }
        Some(capture)
    }

    fn start_time(&self) -> Option<u64> {
        self.sink
            .cut
            .start()
            .map(|mark| mark.time)
            .or(self.reorder.first)
    }

    fn end(&self, builder: &mut CaptureBuilder, fallback: u64) -> u64 {
        match self.sink.cut.end() {
            End::Records => fallback,
            End::Unobserved => {
                let end = self.start_time().unwrap_or(fallback);
                builder.restore_accounts(&BTreeMap::new());
                builder.setting("start", &end.to_string());
                builder.setting("end", &end.to_string());
                end
            }
            End::At(mark) => {
                builder.restore_accounts(&mark.accounts);
                builder.setting("end", &mark.time.to_string());
                mark.time
            }
        }
    }

    fn close(&self, builder: &mut CaptureBuilder, end: u64) {
        self.unwind.stacks.close(builder, end.cast_signed());
        if let Some(interpreted) = &self.probes.interpreted {
            interpreted.close(builder);
        }

        self.sink.off_cpu.close(builder, end);

        let nanoseconds = |time: std::time::Duration| u64::try_from(time.as_nanos()).unwrap_or(0);
        for (kind, total) in [
            (
                AccountKind::RecorderCpu,
                process_cpu().saturating_sub(self.stats.began),
            ),
            (AccountKind::RecorderLoading, self.stats.loading),
            (
                AccountKind::RecorderSetup,
                self.stats.setup.unwrap_or_default(),
            ),
        ] {
            let charged = builder.account(kind as u32);
            builder.count(kind as u32, nanoseconds(total).saturating_sub(charged));
        }

        if !matches!(self.sink.cut, Cut::Whole) {
            builder.forget_from(end.cast_signed());
        }
    }

    fn start(&self, builder: &mut CaptureBuilder) {
        if let Some(start) = self.sink.cut.start() {
            builder.forget_before(start.time.cast_signed());
            builder.discount(&start.accounts);
            builder.setting("start", &start.time.to_string());
        }
    }

    fn probes_executed_by(&mut self, pid: Pid) {
        self.probes
            .probes_mapped
            .retain(|(process, _)| *process != pid);
        let (gone, kept) = std::mem::take(&mut self.probes.probes_found)
            .into_iter()
            .partition(|(process, _)| *process == pid);
        self.probes.probes_found = kept;
        self.probes
            .probes_executed
            .entry(pid)
            .or_default()
            .extend(gone.into_iter().map(|(_, found)| found));
    }

    pub fn found_probes(&mut self, pid: Pid) -> FoundProbes {
        let skipped = self.probes.probes_executed.remove(&pid);
        let (found, others) = std::mem::take(&mut self.probes.probes_found)
            .into_iter()
            .partition(|(process, _)| *process == pid);
        self.probes.probes_found = others;

        FoundProbes {
            executed: skipped.is_some(),
            skipped: skipped.unwrap_or_default(),
            found: found.into_iter().map(|(_, found)| found).collect(),
        }
    }

    pub fn exited_at(&self, pid: Pid) -> Option<u64> {
        self.sink
            .builder
            .process_end(pid)
            .and_then(|end| u64::try_from(end).ok())
    }

    pub fn probes_unread(&mut self, text: &str) {
        self.sink.builder.count(AccountKind::ProbesUnread as u32, 1);
        self.probe_problem(text);
    }

    pub fn probe_site(&mut self, module: u32, site: &SiteRecord) -> u32 {
        self.sink
            .builder
            .site(&site.name, &site.file, site.line, module, site.kind)
    }

    pub fn probe_problem(&mut self, text: &str) {
        self.sink
            .builder
            .marker(self.reorder.latest.cast_signed(), MarkerKind::Probes, text);
    }

    pub fn probe_thread(&mut self, pid: Pid, tid: Tid, time: i64) -> u32 {
        self.thread(pid, tid, time)
    }

    pub fn probe_lost(&mut self, thread: u32) {
        self.unwind.stacks.lost(thread);
    }

    pub fn probe_event(&mut self, thread: u32, event: &Event<'_>) {
        self.probes.triggered |= event.kind == microscope_probes::abi::TRIGGER;
        self.unwind
            .stacks
            .apply(&mut self.sink.builder, thread, event);
    }

    pub fn probe_thread_ended(&mut self, thread: u32) {
        self.unwind.stacks.ended(&mut self.sink.builder, thread);
    }

    pub const fn take_triggered(&mut self) -> bool {
        std::mem::replace(&mut self.probes.triggered, false)
    }

    pub fn exited(&mut self, pid: Pid) {
        if let Some(interpreted) = &mut self.probes.interpreted {
            interpreted.forget(pid);
            interpreted.forget_early(pid, u64::MAX);
        }

        if let Some(process) = self.modules.processes.get_mut(&pid) {
            process.jit.note_exited();
            for tid in &process.threads {
                self.sink.off_cpu.exited(&mut self.sink.builder, *tid);
            }
        }
    }

    pub fn gap(&mut self, start: u64, end: u64, reason: GapReason) {
        if end <= start {
            return;
        }

        let first = self
            .sink
            .gaps
            .partition_point(|&(_, earlier)| earlier <= start);
        let last = self.sink.gaps.partition_point(|&(later, _)| later < end);
        let mut from = start;
        let mut pieces = Vec::new();

        debug_assert!(first <= last, "gaps {first}..{last} for {start}..{end}");
        #[expect(
            clippy::indexing_slicing,
            reason = "the gaps are sorted and apart, so first <= last <= len"
        )]
        let covering = &self.sink.gaps[first..last];
        for &(covered, until) in covering {
            if from < covered {
                pieces.push((from, covered));
            }

            from = from.max(until);
        }

        if from < end {
            pieces.push((from, end));
        }

        for &(start, end) in &pieces {
            self.sink
                .builder
                .gap(start.cast_signed(), end.cast_signed(), reason);
        }

        let mut merged = covering.to_vec();
        merged.extend_from_slice(&pieces);
        merged.sort_unstable();
        self.sink.gaps.splice(first..last, merged);
        self.sink.gaps_end = self.sink.gaps_end.max(end);
        debug_assert!(
            self.sink
                .gaps
                .windows(2)
                .all(|pair| matches!(pair, [a, b] if a.1 <= b.0)),
            "the gaps overlap after adding {start}..{end}"
        );
    }

    pub fn set_up(&mut self) {
        let spent = process_cpu().saturating_sub(self.stats.began);
        self.stats.setup.get_or_insert(spent);
    }

    pub const fn loading(&self) -> std::time::Duration {
        self.stats.loading
    }

    pub const fn processing(&self) -> std::time::Duration {
        self.stats.ingesting.saturating_add(self.stats.collection)
    }

    pub const fn samples_recorded(&self) -> u64 {
        self.stats.samples_recorded
    }

    pub const fn collection_cpu(&mut self, total: std::time::Duration) {
        self.stats.collection = total;
    }

    fn own_cpu(&self) -> std::time::Duration {
        thread_cpu() + crate::pool::cpu().saturating_sub(self.stats.pool_began)
    }

    pub fn symbols_later(&mut self) {
        self.modules.symbols_later = true;
        self.sink.builder.setting("symbols", "later");
    }

    pub const fn defer_debug_information(&mut self) {
        self.modules.debug_loading = DebugLoading::AfterCollection;
    }
}

fn began_by(pid: u32, time: i64) -> bool {
    crate::backend::process_began_by(pid, time)
}

#[cfg(test)]
pub use crate::process_atlas::OwnedLine;
pub use crate::process_atlas::{hex, line_input, symbolize_lines as symbolize};
#[cfg(test)]
use microscope_debuginfo::symbolize_line::{is_anonymous_callable, qualify_anonymous_callable};

pub fn truncation_counts(capture: &Capture) -> Vec<(Truncation, u64)> {
    Truncation::ALL
        .into_iter()
        .map(|reason| {
            (
                reason,
                capture.account(AccountKind::Truncated as u32 + reason as u32),
            )
        })
        .filter(|(_, count)| *count > 0)
        .collect()
}

pub use crate::backend::{process_cpu, thread_cpu};

#[cfg(debug_assertions)]
const HOLD_LOADS: &str = "MICROSCOPE_TEST_HOLD_LOADS";

/// Waits while a test's `{name}{step}.hold` file exists, after writing `{name}{step}.held`.
#[cfg(debug_assertions)]
pub(super) fn test_hold(path: &std::path::Path, step: &str) {
    let (Some(directory), Some(name)) = (std::env::var_os(HOLD_LOADS), path.file_name()) else {
        return;
    };

    let directory = std::path::Path::new(&directory);
    let name = name.to_string_lossy();
    let hold = directory.join(format!("{name}{step}.hold"));
    if !hold.exists() {
        return;
    }

    record!("record: the test holds {}{step}", path.display());
    let _ = std::fs::write(directory.join(format!("{name}{step}.held")), b"");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
    while hold.exists() && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

#[cfg(test)]
mod tests;
