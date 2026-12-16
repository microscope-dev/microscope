//! Converts raw per-CPU `perf` record streams into a time-ordered `Capture`,
//! resolving mappings, JIT code, stack unwinds, BPF interpreter outputs,
//! off-CPU intervals, and in-process probe events.

mod cuts;
mod held;
mod modules;
mod off_cpu;

use std::collections::{BTreeMap, BTreeSet};

use rayon::prelude::*;
use std::path::PathBuf;
use std::sync::Arc;

use foldhash::HashMap;

use super::Cuts;
use super::calls::Branch;
use super::collector::{Found, FoundProbes};
use super::frame_pointers::{CallSites, call_sites};
use super::interpreted::{self, Interpreted, Sampled, Walked};
use super::jit::{Jit, JitCode, Stale};
use super::probes::{self, Event, SiteRecord, Stacks};
use super::tasks::{InterpretedWait, Snapshot, WaitFrame};
use crate::backend::perf::{self, decode};
use crate::capture::builder::LineInput;
use crate::capture::records::{
    AccountKind, FrameKind, GapReason, Mapping, MarkerKind, NONE, Truncation, Zone, role_number,
};
use cuts::{Cut, End};
use held::{Batches, RecordAt};
use modules::{Mappings, ModuleIndex};

use crate::capture::{Capture, CaptureBuilder};
use crate::debug_info::{DebugFileSearch, DebugInfo, gdb_jit};
use crate::model::{Pid, Tid};
use crate::unwind::sample::{FrameRules, SampledFrame, SampledState, StackEnd, unwind_sample_into};
use crate::{CodeRole, ImageAddress, LoadBias, LoadedModule, ModuleId, ModuleImageId};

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
    let loaded = source.and_then(|source| match source {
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
    });
    (loaded, pinned_file, thread_cpu().saturating_sub(cpu_began))
}

fn match_exited_v8_builtin_copy(
    pid: Pid,
    code: &std::ops::Range<u64>,
    live_mapping: &std::io::Result<Option<perf::Mapped>>,
    v8: &[(usize, &Mapped, &Image, &DebugInfo)],
) -> Option<(Mapped, ImageAddress, u64)> {
    // When a V8 process exits (or enters zombie state after `exit_mm` clears
    // `/proc/<pid>/maps`) before deferred `Mmap` records are replayed, match
    // each isolate's page-aligned builtin remap against a copy range already
    // proven on this `Image` (or its static `Builtins_*` span).
    let mapping_gone = live_mapping.as_ref().map_or(true, Option::is_none)
        || perf::mapping_at(pid.get(), code.start).map_or(true, |mapping| mapping.is_none());
    if !mapping_gone {
        return None;
    }
    let page = crate::unwind::code_copies::PAGE;
    let mapped_len = code.end.checked_sub(code.start)?;
    v8.iter().find_map(|&(_, mapped, image, info)| {
        let (start, end) = image.copied.or_else(|| v8_builtins_span(&info.image))?;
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

type Unpaired = Vec<((Tid, u32), u64, usize)>;

type NamedFrame = (u32, Option<Arc<str>>);

#[derive(Debug, Default)]
struct SampleScratch {
    frames: Vec<SampledFrame>,

    named: Vec<NamedFrame>,

    keys: Vec<(u32, u64)>,

    native: Vec<(u32, bool)>,

    addresses: Vec<u64>,
}

pub enum Sites {
    Dynamic,

    Static(CallSites, Option<String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DebugLoading {
    Full,
    AfterCollection,
}

#[expect(
    clippy::indexing_slicing,
    reason = "images are only pushed, and every index kept is one pushed"
)]
fn image_of(images: &[Image], index: usize) -> &Image {
    debug_assert!(index < images.len(), "image {index} of {}", images.len());
    &images[index]
}

#[expect(
    clippy::indexing_slicing,
    reason = "images are only pushed, and every index kept is one pushed"
)]
fn image_of_mut(images: &mut [Image], index: usize) -> &mut Image {
    debug_assert!(index < images.len(), "image {index} of {}", images.len());
    &mut images[index]
}

#[expect(
    clippy::indexing_slicing,
    reason = "a drain keeps only indexes of records it already pushed"
)]
fn record_at(records: &[RecordAt], index: usize) -> RecordAt {
    debug_assert!(index < records.len(), "record {index} of {}", records.len());
    records[index]
}

struct DeferredImage {
    digest: [u8; 16],
    build_id: Option<String>,
    file: Option<(std::fs::File, u64)>,
}

struct Image {
    info: Option<DebugInfo>,
    id: ModuleImageId,

    module: u32,

    probes: Option<Arc<probes::Table>>,

    anonymous: bool,

    deferred: Option<DeferredImage>,

    generated: bool,

    v8: bool,

    code_keepers: std::sync::OnceLock<Vec<Arc<dyn crate::runtime_model::RuntimeModel>>>,

    copied: Option<(ImageAddress, ImageAddress)>,

    pending: Option<Pending>,
}

enum PendingSource {
    Bytes(Vec<u8>),
    File(std::fs::File, u64),
}

struct Pending {
    path: PathBuf,
    source: Option<PendingSource>,
    digest: [u8; 16],
    build_id: Option<String>,
}

#[derive(Debug, Clone, Copy)]
struct Mapped {
    start: u64,
    end: u64,
    image: usize,
    loaded: LoadedModule,
}

fn is_dynamic_linker(name: &str) -> bool {
    name.starts_with("ld-linux") || name.starts_with("ld-musl") || name.starts_with("ld.so")
}

fn uncover(mapped: &mut Vec<Mapped>, start: u64, end: u64) {
    let mut kept = Vec::with_capacity(mapped.len() + 1);

    for piece in mapped.drain(..) {
        if piece.end <= start || piece.start >= end {
            kept.push(piece);
            continue;
        }

        if piece.start < start {
            kept.push(Mapped {
                end: start,
                ..piece
            });
        }

        if piece.end > end {
            kept.push(Mapped {
                start: end,
                ..piece
            });
        }
    }

    *mapped = kept;
}

#[derive(Debug, Default)]
struct ProcessState {
    mapped: Mappings,

    mappings: u64,

    execs: u64,

    command_read: bool,
    is_jsc: bool,
    threads: BTreeSet<Tid>,
    jit: Jit,

    before_v8: Vec<std::ops::Range<u64>>,
    before_jsc: Vec<std::ops::Range<u64>>,
}

fn is_jsc_binary(path: &[u8]) -> bool {
    let base = path.rsplit(|&byte| byte == b'/').next().unwrap_or(path);
    let Ok(name) = std::str::from_utf8(base) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower == "bun"
        || lower == "bunx"
        || lower == "jsc"
        || lower.starts_with("bun-")
        || lower.starts_with("jsc-")
        || lower.starts_with("libjavascriptcore")
}

struct Located {
    start: i64,
    end: i64,
    tasks: HashMap<u64, u32>,
}

const LOCATED_KEPT: usize = 4;

struct PreUnwound {
    frames: Vec<SampledFrame>,
    end: StackEnd,
    modules: Arc<ModuleIndex>,
}

const PARALLEL_UNWIND_THRESHOLD: usize = 16;

const fn classify_stack_end(
    end: StackEnd,
    sample: &decode::Sample<'_>,
    stack_bytes: u64,
) -> StackEnd {
    match end {
        StackEnd::Truncated(Truncation::StackCopyExhausted, module) => {
            let reason = if sample.stack_asked < stack_bytes {
                Truncation::StackShortened
            } else if (sample.stack.len() as u64) < sample.stack_asked {
                Truncation::Unreadable
            } else {
                Truncation::StackCopyExhausted
            };
            StackEnd::Truncated(reason, module)
        }
        end => end,
    }
}

fn same_symbol_in_modules(modules: &ModuleIndex, a: u64, b: u64) -> bool {
    use crate::unwind::Modules as _;

    let (Some((mod_a, img_a)), Some((mod_b, img_b))) = (
        modules.module_at(crate::VirtualAddress::new(a)),
        modules.module_at(crate::VirtualAddress::new(b)),
    ) else {
        return false;
    };
    if mod_a != mod_b {
        return false;
    }
    let um = modules.module(mod_a);
    let sym_a = um.image.symbolize(img_a).map(|s| s.symbol);
    let sym_b = um.image.symbolize(img_b).map(|s| s.symbol);
    sym_a.is_some() && sym_a == sym_b
}

fn unwind_with_modules(
    modules: &Arc<ModuleIndex>,
    rules: &mut FrameRules,
    registers: &mut [(crate::unwind::DwarfRegister, u64)],
    chain: &[u64],
    sample: &decode::Sample<'_>,
    (limit, stack_bytes): (usize, u64),
    frames: &mut Vec<SampledFrame>,
) -> StackEnd {
    use crate::unwind::{Modules as _, PROGRAM_COUNTER};

    // For precise samples (PEBS / AMD IBS), the kernel writes the precise IP
    // into `REGS_USER` while `RSP`/`RBP`/stack copy and `PERF_SAMPLE_CALLCHAIN`
    // reflect the interrupt state. When they differ, unwind CFI from the
    // consistent interrupt IP (`chain[0]`) and attribute the leaf to the
    // precise IP so prologue/epilogue/ret skew cannot corrupt caller stacks.
    let pc_entry = sample
        .exact_ip
        .then(|| {
            let pc_idx = registers
                .iter()
                .position(|&(reg, _)| reg == PROGRAM_COUNTER)?;
            let precise_ip = registers.get(pc_idx)?.1;
            let intr_ip = *chain.first()?;
            (precise_ip != intr_ip).then_some((pc_idx, precise_ip, intr_ip))
        })
        .flatten();

    if let Some((pc_idx, _, intr_ip)) = pc_entry
        && let Some(slot) = registers.get_mut(pc_idx)
    {
        slot.1 = intr_ip;
    }

    let state = SampledState {
        registers,
        stack: sample.stack,
        chain,
    };
    let end = unwind_sample_into(&**modules, rules, state, limit, frames);

    if let Some((pc_idx, precise_ip, intr_ip)) = pc_entry {
        if let Some(slot) = registers.get_mut(pc_idx) {
            slot.1 = precise_ip;
        }
        let precise_va = crate::VirtualAddress::new(precise_ip);
        if same_symbol_in_modules(modules, precise_ip, intr_ip) {
            if let Some(leaf) = frames.first_mut() {
                leaf.address = precise_va;
            }
        } else if limit > 0 {
            let (module, role) = match modules.module_at(precise_va) {
                Some((index, image_address)) => {
                    let role = modules.module(index).image.code_role(image_address);
                    (Some(index), role)
                }
                None => (None, crate::CodeRole::Ordinary),
            };
            frames.insert(
                0,
                SampledFrame {
                    address: precise_va,
                    module,
                    role,
                    frame_pointer: None,
                    cfa: None,
                },
            );
            frames.truncate(limit);
        }
    }

    classify_stack_end(end, sample, stack_bytes)
}

/// Controls whether probe control blocks are discovered ahead of record ingestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Loads {
    AsMapped,

    /// Pre-scans `mmap` records, defers heavy DWARF loading, and pauses record
    /// processing at pending images until probe rings are enabled.
    AfterProbes,
}

type Pairs = HashMap<usize, (interpreted::RecordKey, usize)>;

type Ordered<'a> = (&'a [(u64, usize)], &'a [RecordAt], &'a Pairs);

type ProcessMappings = (Pid, Vec<perf::Mapped>);

struct Share {
    from: u64,
    until: u64,
    raised: u64,
    kept: u64,
}

/// Time-orders per-CPU `perf` records up to a watermark and builds a `Capture`.
///
/// Records past the watermark (or after a probe/mapping sync stop) stay in `held`
/// across drains until all CPUs have caught up, preserving causal ordering for
/// mappings, context switches, and BPF `Output`/`Sample` pairing.
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent lifecycle flags tracked on the single recording processor"
)]
pub struct Processor {
    builder: CaptureBuilder,
    rules: FrameRules,
    search: DebugFileSearch,
    images: Vec<Image>,
    image_index: HashMap<(PathBuf, u64), usize>,

    vdso_read: bool,
    vdso: Option<(usize, u64)>,
    processes: BTreeMap<Pid, ProcessState>,
    exited_jit: Vec<(Pid, Jit)>,
    recorded_since: std::time::SystemTime,
    next_module: u32,
    limit: usize,

    batches: Batches,
    loading_blocks: Option<std::ops::Range<u64>>,

    held: Vec<RecordAt>,

    loads: Loads,
    stopped: Option<usize>,

    records: Vec<RecordAt>,
    order: Vec<(u64, usize)>,

    processed_to: u64,

    untrusted: u64,

    latest: u64,

    first: Option<u64>,
    registers: Vec<(crate::unwind::DwarfRegister, u64)>,
    scratch: SampleScratch,

    kernel_leaves: HashMap<Option<crate::syscalls::SyscallId>, String>,

    repeats: Option<(u64, Branch)>,
    fixed_period: Option<u64>,
    chain: Vec<u64>,
    frames: Vec<u32>,

    off_cpu: off_cpu::OffCpu,

    gaps: Vec<(u64, u64)>,
    gaps_end: u64,

    shares: Vec<Share>,
    unkept: Option<Share>,
    ingesting: std::time::Duration,

    began: std::time::Duration,
    setup: Option<std::time::Duration>,
    loading: std::time::Duration,
    collection: std::time::Duration,

    pool_began: std::time::Duration,

    thread_changes: u64,
    samples_recorded: u64,
    exact_ip_samples: u64,

    processed: u64,
    cut: Cut,

    tasks_of: Option<Pid>,
    located: std::collections::VecDeque<Located>,
    unclaimed: Vec<(u32, i64, u64)>,

    probes_mapped: BTreeSet<(Pid, usize)>,
    probes_found: Vec<(Pid, Found)>,
    probes_executed: BTreeMap<Pid, Vec<Found>>,

    lost_mappings: std::collections::VecDeque<(u64, Vec<ProcessMappings>)>,

    live_unmapped: std::collections::VecDeque<(u64, Pid, Vec<u64>)>,
    stacks: Stacks,
    triggered: bool,

    symbols_later: bool,

    debug_loading: DebugLoading,

    interpreted: Option<Interpreted>,
    paired: Option<(interpreted::RecordKey, Vec<u8>)>,

    paired_bytes: Vec<u8>,
    exact_pids: Option<BTreeSet<Pid>>,
    root_pid: Option<Pid>,
    root_exec_awaiting_mmap: bool,

    stack_bytes: u64,
    event_by_id: HashMap<u64, u32>,
    raw_ids: Vec<u64>,
    ibs_stalls_event: Option<u32>,
    parallel_modules: Vec<(Pid, Arc<ModuleIndex>)>,
    parallel_results: Vec<Option<PreUnwound>>,
}

impl Processor {
    pub fn new(search: DebugFileSearch, limit: usize) -> Self {
        Self {
            builder: CaptureBuilder::new(),
            rules: FrameRules::default(),
            search,
            images: Vec::new(),
            image_index: HashMap::default(),
            loads: Loads::AsMapped,
            stopped: None,
            vdso_read: false,
            vdso: None,
            processes: BTreeMap::new(),
            exited_jit: Vec::new(),
            recorded_since: std::time::SystemTime::now(),
            next_module: 0,
            limit: limit.max(1),
            batches: Batches::default(),
            loading_blocks: None,
            held: Vec::new(),
            records: Vec::new(),
            processed_to: 0,
            untrusted: 0,
            latest: 0,
            first: None,
            order: Vec::new(),
            scratch: SampleScratch::default(),
            kernel_leaves: HashMap::default(),
            registers: Vec::with_capacity(decode::DWARF_REGISTERS.len()),
            repeats: None,
            fixed_period: None,
            shares: Vec::new(),
            unkept: None,
            ingesting: std::time::Duration::ZERO,
            chain: Vec::new(),
            frames: Vec::new(),
            off_cpu: off_cpu::OffCpu::default(),
            gaps: Vec::new(),
            gaps_end: 0,
            began: process_cpu(),
            setup: None,
            loading: std::time::Duration::ZERO,
            collection: std::time::Duration::ZERO,
            pool_began: crate::pool::cpu(),
            thread_changes: 0,
            samples_recorded: 0,
            exact_ip_samples: 0,
            processed: 0,
            cut: Cut::Whole,
            tasks_of: None,
            located: std::collections::VecDeque::new(),
            unclaimed: Vec::new(),
            probes_mapped: BTreeSet::new(),
            probes_found: Vec::new(),
            lost_mappings: std::collections::VecDeque::new(),
            live_unmapped: std::collections::VecDeque::new(),
            probes_executed: BTreeMap::new(),
            stacks: Stacks::default(),
            triggered: false,
            symbols_later: false,
            debug_loading: DebugLoading::Full,
            interpreted: None,
            paired: None,
            paired_bytes: Vec::new(),
            exact_pids: None,
            root_pid: None,
            root_exec_awaiting_mmap: false,
            stack_bytes: 0,
            event_by_id: HashMap::default(),
            raw_ids: Vec::new(),
            ibs_stalls_event: None,
            parallel_modules: Vec::new(),
            parallel_results: Vec::new(),
        }
    }

    pub fn register_event_ids(&mut self, ids: &[(u64, u32)]) {
        for &(id, event) in ids {
            self.event_by_id.insert(id, event);
        }
    }

    pub fn register_raw_ids(&mut self, ids: &[u64]) {
        self.raw_ids.extend_from_slice(ids);
    }

    pub const fn set_ibs_stalls_event(&mut self, event: u32) {
        self.ibs_stalls_event = Some(event);
    }

    pub const fn has_ibs_stalls_event(&self) -> bool {
        self.ibs_stalls_event.is_some()
    }

    pub const fn copies_stacks_of(&mut self, bytes: u32) {
        self.stack_bytes = bytes as u64;
    }

    pub(super) fn restrict_pids(&mut self, pids: BTreeSet<Pid>) {
        self.exact_pids = Some(pids);
    }

    pub(super) const fn root_pid(&mut self, pid: Pid) {
        self.root_pid = Some(pid);
    }

    pub fn interpret(&mut self, outputs: Vec<u64>) {
        self.interpreted = Some(Interpreted::new(outputs));
    }

    pub fn walked_early(&mut self) -> Vec<Walked> {
        self.interpreted
            .as_mut()
            .map_or_else(Vec::new, Interpreted::take_early)
    }

    fn mapped_early(&mut self, mmap: &decode::Mmap<'_>) {
        if let Some(interpreted) = &mut self.interpreted {
            let program = self
                .processes
                .get(&mmap.pid)
                .map_or(0, |process| process.execs);
            interpreted.mapped_early(mmap, program);
        }
    }

    pub fn walked(&mut self) -> Vec<Walked> {
        let Some(interpreted) = &mut self.interpreted else {
            return Vec::new();
        };

        let mut walked: Vec<Walked> = self
            .processes
            .iter()
            .filter_map(|(&pid, process)| {
                find_interpreter(interpreted, pid, process, &self.images);
                interpreted.walked(pid, process.execs)
            })
            .collect();

        walked.extend(interpreted.early_unknown(|pid| self.processes.contains_key(&pid)));
        walked
    }

    pub const fn thread_changes(&self) -> u64 {
        self.thread_changes
    }

    pub const fn builder(&mut self) -> &mut CaptureBuilder {
        &mut self.builder
    }

    pub const fn fixed_period(&mut self, period: u64) {
        self.fixed_period = Some(period);
    }

    pub fn call_sites_for_process(
        &mut self,
        path: &std::path::Path,
        pid: Option<u32>,
    ) -> Option<Sites> {
        let _span = crate::span!("record call sites");
        if pid.is_none() {
            let data = object::ReadCache::new(std::fs::File::open(path).ok()?);
            let file = object::File::parse(&data).ok()?;
            if object::Object::section_by_name(&file, ".interp").is_some() {
                return Some(Sites::Dynamic);
            }
        }

        let (mut combined, dynamic, first_missing) = self.scan_object_call_sites(path)?;
        if !combined.keep_the_chain() {
            return Some(Sites::Static(combined, first_missing));
        }
        if !dynamic {
            return Some(Sites::Static(combined, None));
        }

        let pid = pid?;

        let canonical_main = std::fs::canonicalize(path).ok();
        let libs = mapped_executable_paths(pid);
        if libs.is_empty() {
            return Some(Sites::Dynamic);
        }

        for lib in libs {
            if canonical_main.as_ref().is_some_and(|main| main == &lib) {
                continue;
            }
            let Some((sites, _, missing)) = self.scan_object_call_sites(&lib) else {
                return Some(Sites::Dynamic);
            };
            combined.kept = combined.kept.saturating_add(sites.kept);
            combined.not_kept = combined.not_kept.saturating_add(sites.not_kept);
            if !sites.keep_the_chain() {
                return Some(Sites::Static(combined, missing));
            }
        }

        Some(Sites::Static(combined, None))
    }

    fn scan_object_call_sites(
        &mut self,
        path: &std::path::Path,
    ) -> Option<(super::frame_pointers::CallSites, bool, Option<String>)> {
        use std::os::unix::fs::MetadataExt;
        let data = object::ReadCache::new(std::fs::File::open(path).ok()?);
        let file = object::File::parse(&data).ok()?;
        let dynamic = object::Object::section_by_name(&file, ".interp").is_some();

        let inode = std::fs::metadata(path).ok()?.ino();
        let image = self.image(path.to_owned(), path, Some(inode), false);
        let info = image_of(&self.images, image).info.as_ref()?;
        let sites = call_sites(&file, &info.image, info.unwind.as_ref());
        let function = sites.first_not_kept.and_then(|address| {
            info.image
                .symbols()
                .take_while(|symbol| symbol.address().get() <= address)
                .last()
                .map(|symbol| {
                    crate::demangle::qualified_name(symbol.name())
                        .unwrap_or_else(|| symbol.name().to_owned())
                })
        });
        Some((sites, dynamic, function))
    }
}

fn mapped_executable_paths(pid: u32) -> Vec<PathBuf> {
    let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/maps")) else {
        return Vec::new();
    };
    let mut seen = BTreeSet::new();
    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(_range) = fields.next() else {
            continue;
        };
        let Some(perms) = fields.next() else {
            continue;
        };
        if perms.as_bytes().get(2).is_none_or(|&b| b != b'x') {
            continue;
        }
        let Some(_offset) = fields.next() else {
            continue;
        };
        let Some(_dev) = fields.next() else {
            continue;
        };
        let Some(_inode) = fields.next() else {
            continue;
        };
        let Some(path) = fields.next() else {
            continue;
        };
        if path.starts_with('/')
            && !path.ends_with(" (deleted)")
            && let Ok(canonical) = std::fs::canonicalize(path)
        {
            seen.insert(canonical);
        }
    }
    seen.into_iter().collect()
}

impl Processor {
    pub fn program_v8_layout(
        &mut self,
        path: &std::path::Path,
    ) -> Option<crate::backend::bpf::sampler::RawV8Layout> {
        use std::os::unix::fs::MetadataExt;
        let inode = std::fs::metadata(path).ok()?.ino();
        let image = self.image(path.to_owned(), path, Some(inode), false);
        interpreted::v8_layout_before(image_of(&self.images, image).info.as_ref()?)
    }

    pub fn program_go_layout(
        &mut self,
        path: &std::path::Path,
    ) -> Option<crate::backend::bpf::sampler::RawGoLayout> {
        use std::os::unix::fs::MetadataExt;
        let inode = std::fs::metadata(path).ok()?.ino();
        let image = self.image(path.to_owned(), path, Some(inode), false);
        interpreted::go_layout_before(image_of(&self.images, image).info.as_ref()?)
    }

    pub const fn repeats_when(&mut self, address: u64, branch: Branch) {
        self.repeats = Some((address, branch));
    }

    pub fn attached(&mut self, pid: Pid, time: u64) {
        let at = time.cast_signed();
        self.first.get_or_insert(time);
        self.latest = self.latest.max(time);
        let name = |path: String| {
            std::fs::read_to_string(path)
                .ok()
                .map(|name| name.trim_end().to_owned())
        };

        let process = self.builder.process(pid, at);
        if let Some(name) = name(format!("/proc/{pid}/comm")) {
            self.builder.process_name(process, &name);
        }

        self.read_command(pid, at);

        if let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) {
            let mut tids: Vec<Tid> = tasks
                .filter_map(|task| task.ok()?.file_name().to_str()?.parse().ok())
                .map(Tid::new)
                .collect();
            tids.sort_unstable();

            for tid in tids {
                let thread = self.thread(pid, tid, at);
                if let Some(name) = name(format!("/proc/{pid}/task/{tid}/comm")) {
                    self.builder.thread_name(thread, &name);
                }
            }
        }

        for mapped in perf::mappings(pid.get()).unwrap_or_default() {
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

    fn counts(&mut self, counts: perf::Counts) {
        let perf::Counts {
            counted,
            lost_samples,
            lost_records,
            untrusted,
            shortened,
        } = counts;
        for (kind, total) in [
            (AccountKind::Counted, counted),
            (AccountKind::LostSamples, lost_samples),
            (AccountKind::LostRecords, lost_records),
            (AccountKind::ShortenedStacks, shortened),
        ] {
            let had = self.builder.account(kind as u32);
            self.builder.count(kind as u32, total.saturating_sub(had));
        }

        let skipped = untrusted.saturating_sub(self.untrusted);
        if skipped > 0 {
            self.builder.count(AccountKind::Malformed as u32, skipped);
        }

        self.untrusted = untrusted;
    }

    pub fn cuts(&mut self, cuts: Cuts) {
        debug_assert!(self.first.is_none(), "cut once a record was processed");
        self.cut = Cut::new(cuts);
    }

    pub fn observe(&mut self, time: u64, counts: perf::Counts) {
        if let Some(counts) = self.cut.observe(time, counts) {
            self.counts(counts);
        }
    }

    pub fn observed(&self, at: u64) -> bool {
        self.cut.observed(at)
    }

    fn account_before(&mut self, time: u64) {
        while let Some((at, counts)) = self.cut.ripe(time) {
            self.counts(counts);
            if let Some(start) = self.cut.mark(at, self.builder.accounts()) {
                self.builder.forget_before(start.cast_signed());
            }
        }
    }

    pub fn ingest(&mut self, batch: &[u8], watermark: Option<u64>) {
        let mut batches = std::mem::take(&mut self.batches);
        let added = batches.copy(batch);
        let blocks = span_with(self.loading_blocks.take(), &added);
        self.ingest_blocks(batches, blocks, watermark);
    }

    pub fn ingest_drained(
        &mut self,
        drain: impl FnOnce(&mut perf::Blocks),
        watermark: Option<u64>,
    ) {
        let mut batches = std::mem::take(&mut self.batches);
        let added = batches.fill(drain);
        let blocks = span_with(self.loading_blocks.take(), &added);
        self.ingest_blocks(batches, blocks, watermark);
    }

    /// Drains perf ring blocks incrementally while a stopped image parses DWARF.
    ///
    /// Resolves new `Mmap` layouts and live Python/V8 heap frames in `O(new)` time
    /// without re-scanning `self.held`.
    pub fn drain_while_loading(&mut self, drain: impl FnOnce(&mut perf::Blocks)) {
        let mut batches = std::mem::take(&mut self.batches);
        let blocks = batches.fill(drain);
        if blocks.is_empty() {
            self.batches = batches;
            return;
        }
        self.loading_blocks = Some(span_with(self.loading_blocks.take(), &blocks));
        let Some(outputs) = self.interpreted.as_ref().map(|i| i.outputs.clone()) else {
            self.batches = batches;
            return;
        };
        for block in blocks.clone() {
            let mut offset = 0;
            while let Some(bytes) = batches.bytes(block).get(offset..)
                && !bytes.is_empty()
            {
                let Some(Ok((record, length))) =
                    decode::next_with_options(bytes, &outputs, &self.raw_ids, self.fixed_period)
                else {
                    break;
                };
                offset += length;
                if let decode::Record::Mmap(mmap) = record {
                    self.mapped_early(&mmap);
                }
            }
        }
        for block in blocks {
            let mut offset = 0;
            while let Some(bytes) = batches.bytes(block).get(offset..)
                && !bytes.is_empty()
            {
                let Some(Ok((record, length))) =
                    decode::next_with_options(bytes, &outputs, &self.raw_ids, self.fixed_period)
                else {
                    break;
                };
                offset += length;
                let time = record.time().unwrap_or(self.latest);
                if let decode::Record::Output {
                    pid,
                    tid,
                    cpu,
                    data,
                    ..
                } = record
                {
                    let (processes, images) = (&self.processes, &self.images);
                    if let Some(interpreted) = self.interpreted.as_mut() {
                        let code = |address| code_at(processes, images, pid, address);
                        interpreted.drained(pid, (tid, cpu, time), data, &code);
                    }
                }
            }
        }
        self.batches = batches;
    }

    pub fn ingest_drained_after_probes(
        &mut self,
        drain: impl FnOnce(&mut perf::Blocks),
        watermark: u64,
    ) {
        self.loads = Loads::AfterProbes;
        self.ingest_drained(drain, Some(watermark));
        self.loads = Loads::AsMapped;
    }

    fn ingest_blocks(
        &mut self,
        batches: Batches,
        blocks: std::ops::Range<u64>,
        watermark: Option<u64>,
    ) {
        let began = self.own_cpu();
        self.process_blocks(batches, blocks, watermark);
        self.ingesting += self.own_cpu().saturating_sub(began);
    }

    fn process_blocks(
        &mut self,
        batches: Batches,
        blocks: std::ops::Range<u64>,
        watermark: Option<u64>,
    ) {
        self.stopped = None;
        let outputs = self.begin_batch_outputs();

        let mut records = std::mem::take(&mut self.records);
        records.clear();
        records.append(&mut self.held);
        let held = records.len();
        let mut order = std::mem::take(&mut self.order);
        order.clear();

        let mut unpaired: Unpaired = Vec::new();
        let mut pairs: Pairs = HashMap::default();
        let mut paired_outputs = std::collections::BTreeSet::new();
        let mut mappings = Vec::new();
        let mut deferred_outputs: Vec<(Pid, interpreted::RecordKey, usize)> = Vec::new();
        let (mut next_held, mut block, mut offset) = (0, blocks.start, 0);

        loop {
            let bytes = match records.get(next_held).filter(|_| next_held < held) {
                Some(&at) => batches.record(at),
                None if block < blocks.end => {
                    batches.bytes(block).get(offset..).unwrap_or_default()
                }
                None => break,
            };
            let next = decode::next_with_options(bytes, &outputs, &self.raw_ids, self.fixed_period);
            let Some(Ok((record, length))) = next else {
                if next.is_some() {
                    self.builder.count(AccountKind::Malformed as u32, 1);
                }
                if next_held < held {
                    next_held += 1;
                } else {
                    (block, offset) = (block + 1, 0);
                }
                continue;
            };
            let index = if next_held < held {
                next_held += 1;
                next_held - 1
            } else {
                records.push(RecordAt::new(block, offset, length));
                offset += length;
                records.len() - 1
            };

            let time = record.time().unwrap_or(self.latest);
            match record {
                decode::Record::Output {
                    pid,
                    tid,
                    cpu,
                    data,
                    ..
                } => {
                    let had_runtime = self
                        .interpreted
                        .as_ref()
                        .is_some_and(|interpreted| interpreted.has_runtime(pid));
                    self.output_drained(&mut unpaired, pid, (tid, cpu, time), data);
                    if !had_runtime {
                        deferred_outputs.push((pid, (tid, cpu, time), index));
                    }
                    unpaired.push(((tid, cpu), time, index));
                    continue;
                }
                decode::Record::Sample(sample) => {
                    let key = (sample.tid, sample.cpu);
                    if let Some(at) = unpaired.iter().position(|(of, ..)| *of == key) {
                        let (_, time, pair) = unpaired.swap_remove(at);
                        paired_outputs.insert(pair);
                        pairs.insert(index, ((key.0, key.1, time), pair));
                    }
                }
                decode::Record::Mmap(mmap) => {
                    self.mapped_early(&mmap);
                    mappings.push((time, index));
                }
                decode::Record::Comm { exec: true, .. } => mappings.push((time, index)),
                _ => {}
            }

            order.push((time, index));
        }

        self.replay_deferred_outputs(
            &deferred_outputs,
            &paired_outputs,
            &unpaired,
            &records,
            &batches,
            &outputs,
        );

        order.sort_unstable();
        if self.loads == Loads::AfterProbes {
            mappings.sort_unstable();
            self.find_probes_ahead(&mappings, &records, &batches, watermark);
        }
        let ordered = (order.as_slice(), records.as_slice(), &pairs);
        let watermark = self.process_ordered(ordered, &batches, &outputs, watermark);
        self.finish_processed_blocks(batches, records, order, unpaired, watermark);
    }

    fn begin_batch_outputs(&mut self) -> Vec<u64> {
        self.interpreted
            .as_mut()
            .map(|interpreted| {
                interpreted.batch();
                interpreted.outputs.clone()
            })
            .unwrap_or_default()
    }

    fn finish_processed_blocks(
        &mut self,
        mut batches: Batches,
        records: Vec<RecordAt>,
        order: Vec<(u64, usize)>,
        unpaired: Unpaired,
        watermark: Option<u64>,
    ) {
        self.processed_to = self.processed_to.max(watermark.unwrap_or(0));
        self.hold_unpaired(unpaired, &records, watermark);
        self.recycle_paired();
        batches.release(&mut self.held);
        self.batches = batches;
        self.records = records;
        self.order = order;
        self.account_before(watermark.unwrap_or(u64::MAX));
        self.processed = watermark.unwrap_or(self.latest).max(self.processed);
        self.map_lost_before(watermark.unwrap_or(u64::MAX));
    }

    fn replay_deferred_outputs(
        &mut self,
        deferred_outputs: &[(Pid, interpreted::RecordKey, usize)],
        paired_outputs: &std::collections::BTreeSet<usize>,
        unpaired: &Unpaired,
        records: &[RecordAt],
        batches: &Batches,
        outputs: &[u64],
    ) {
        // Cross-CPU first batch: an `Output` on CPU 0 can precede the executable's `Mmap`
        // on CPU > 0 within the same drain; retry once all `mapped_early` records have run.
        for &(pid, key, index) in deferred_outputs {
            let still_live =
                paired_outputs.contains(&index) || unpaired.iter().any(|&(_, _, at)| at == index);
            if !still_live {
                continue;
            }
            let at = record_at(records, index);
            if let Some(Ok((decode::Record::Output { data, .. }, _))) =
                decode::next_of(batches.record(at), outputs)
            {
                let (processes, images) = (&self.processes, &self.images);
                if let Some(interpreted) = self.interpreted.as_mut() {
                    let code = |address| code_at(processes, images, pid, address);
                    interpreted.drained(pid, key, data, &code);
                }
            }
        }
    }

    fn process_ordered(
        &mut self,
        (order, records, pairs): Ordered<'_>,
        batches: &Batches,
        outputs: &[u64],
        watermark: Option<u64>,
    ) -> Option<u64> {
        let record = |index| record_at(records, index);
        let mut stopped = None;
        let mut pos = 0;
        while let Some(&(time, index)) = order.get(pos) {
            let at = record(index);
            let pair = pairs.get(&index).map(|&(key, pair)| (key, record(pair)));
            if stopped.is_some() || watermark.is_some_and(|watermark| time > watermark) {
                self.held.extend(pair.map(|(_, pair)| pair));
                self.held.push(at);
                pos += 1;
                continue;
            }

            // Detect a contiguous run of `Sample` records up to `watermark`
            // so their DWARF stack unwinds can run in parallel across the
            // worker pool while module mappings stay immutable.
            if self.repeats.is_none()
                && let Some(run_end) =
                    self.sample_run_end(order, pos, records, batches, outputs, watermark)
                && run_end - pos >= PARALLEL_UNWIND_THRESHOLD
                && let Some(run) = order.get(pos..run_end)
            {
                let mut preunwound = std::mem::take(&mut self.parallel_results);
                self.unwind_sample_run(run, records, batches, outputs, &mut preunwound);
                for (&(sample_time, sample_index), pre) in run.iter().zip(preunwound.iter_mut()) {
                    let pre = pre.take();
                    let sample_at = record(sample_index);
                    let sample_pair = pairs
                        .get(&sample_index)
                        .map(|&(key, pair)| (key, record(pair)));
                    if stopped.is_some() {
                        self.held.extend(sample_pair.map(|(_, pair)| pair));
                        self.held.push(sample_at);
                        continue;
                    }
                    self.paired = sample_pair.and_then(|(key, pair)| {
                        let data = self.output_data(batches.record(pair), outputs)?;
                        Some((key, data))
                    });
                    if let Some(Ok((decode::Record::Sample(sample), _))) = decode::next_with_options(
                        batches.record(sample_at),
                        outputs,
                        &self.raw_ids,
                        self.fixed_period,
                    ) {
                        self.process_sample_record(sample, pre);
                    }
                    if self.stopped.is_some() {
                        self.held.extend(sample_pair.map(|(_, pair)| pair));
                        self.held.push(sample_at);
                        stopped = Some(sample_time);
                    }
                }
                self.parallel_results = preunwound;
                pos = run_end;
                continue;
            }

            self.paired = pair.and_then(|(key, pair)| {
                let data = self.output_data(batches.record(pair), outputs)?;
                Some((key, data))
            });

            if let Some(Ok((record, _))) = decode::next_with_options(
                batches.record(at),
                outputs,
                &self.raw_ids,
                self.fixed_period,
            ) {
                self.process(record);
            }

            if self.stopped.is_some() {
                self.held.extend(pair.map(|(_, pair)| pair));
                self.held.push(at);
                stopped = Some(time);
            }
            pos += 1;
        }

        let Some(time) = stopped else {
            return watermark;
        };
        let before = time.saturating_sub(1);
        Some(watermark.map_or(before, |watermark| watermark.min(before)))
    }

    fn sample_run_end(
        &self,
        order: &[(u64, usize)],
        start: usize,
        records: &[RecordAt],
        batches: &Batches,
        outputs: &[u64],
        watermark: Option<u64>,
    ) -> Option<usize> {
        let mut end = start;
        while let Some(&(time, index)) = order.get(end) {
            if watermark.is_some_and(|wm| time > wm) {
                break;
            }
            let at = record_at(records, index);
            match decode::next_with_options(
                batches.record(at),
                outputs,
                &self.raw_ids,
                self.fixed_period,
            ) {
                Some(Ok((decode::Record::Sample(_), _))) => end += 1,
                _ => break,
            }
        }
        (end > start).then_some(end)
    }

    #[allow(clippy::too_many_lines)]
    fn unwind_sample_run(
        &mut self,
        run: &[(u64, usize)],
        records: &[RecordAt],
        batches: &Batches,
        outputs: &[u64],
        out: &mut Vec<Option<PreUnwound>>,
    ) {
        self.parallel_modules.clear();
        for &(_, index) in run {
            let at = record_at(records, index);
            if let Some(Ok((decode::Record::Sample(sample), _))) = decode::next_with_options(
                batches.record(at),
                outputs,
                &self.raw_ids,
                self.fixed_period,
            ) {
                if let Some(allowed) = &self.exact_pids
                    && !allowed.contains(&sample.pid)
                {
                    continue;
                }
                if !self
                    .parallel_modules
                    .iter()
                    .any(|(pid, _)| *pid == sample.pid)
                {
                    let index = self
                        .processes
                        .entry(sample.pid)
                        .or_default()
                        .mapped
                        .index(&self.images);
                    self.parallel_modules.push((sample.pid, index));
                }
            }
        }

        let pid_modules = &self.parallel_modules;
        let raw_ids = self.raw_ids.as_slice();
        let fixed_period = self.fixed_period;
        let limit = self.limit;
        let stack_bytes = self.stack_bytes;
        let exact_pids = self.exact_pids.as_ref();

        let unwind_one = |scratch: &mut (
            Vec<(crate::unwind::DwarfRegister, u64)>,
            Vec<u64>,
            FrameRules,
        ),
                          &(_, index): &(u64, usize)|
         -> Option<PreUnwound> {
            let at = record_at(records, index);
            let Some(Ok((decode::Record::Sample(sample), _))) =
                decode::next_with_options(batches.record(at), outputs, raw_ids, fixed_period)
            else {
                return None;
            };
            if let Some(allowed) = exact_pids
                && !allowed.contains(&sample.pid)
            {
                return None;
            }
            let modules = Arc::clone(&pid_modules.iter().find(|(pid, _)| *pid == sample.pid)?.1);
            let (registers, chain, rules) = scratch;
            registers.clear();
            registers.extend(
                decode::DWARF_REGISTERS
                    .iter()
                    .copied()
                    .zip(sample.registers.iter()),
            );
            chain.clear();
            chain.extend(sample.user_chain());
            let mut frames = Vec::new();
            let end = unwind_with_modules(
                &modules,
                rules,
                registers,
                chain,
                &sample,
                (limit, stack_bytes),
                &mut frames,
            );
            Some(PreUnwound {
                frames,
                end,
                modules,
            })
        };

        out.clear();
        let installed = crate::pool::install(|| {
            run.par_iter()
                .map_init(
                    || {
                        (
                            Vec::with_capacity(decode::DWARF_REGISTERS.len()),
                            Vec::new(),
                            FrameRules::default(),
                        )
                    },
                    unwind_one,
                )
                .collect_into_vec(out);
        });
        if installed.is_err() {
            let mut scratch = (
                Vec::with_capacity(decode::DWARF_REGISTERS.len()),
                Vec::new(),
                FrameRules::default(),
            );
            out.extend(run.iter().map(|item| unwind_one(&mut scratch, item)));
        }
    }

    fn process_sample_record(
        &mut self,
        sample: decode::Sample<'_>,
        preunwound: Option<PreUnwound>,
    ) {
        if let Some(allowed) = &self.exact_pids
            && !allowed.contains(&sample.pid)
        {
            return;
        }
        let time = sample.time;
        self.account_before(time);
        self.map_lost_before(time);
        if time < self.latest.max(self.processed_to) {
            self.builder.count(AccountKind::LateRecords as u32, 1);
        }
        self.latest = self.latest.max(time);
        self.first = Some(self.first.map_or(time, |first| first.min(time)));
        self.sample_inner(&sample, preunwound);
    }

    fn output_drained(
        &mut self,
        unpaired: &mut Unpaired,
        pid: Pid,
        (tid, cpu, time): (Tid, u32, u64),
        data: &[u8],
    ) {
        let (processes, images) = (&self.processes, &self.images);
        let Some(interpreted) = self.interpreted.as_mut() else {
            return;
        };
        if let Some(index) = unpaired.iter().position(|(of, ..)| *of == (tid, cpu)) {
            let (_, superseded, _) = unpaired.remove(index);
            interpreted.dropped((tid, cpu, superseded));
        }

        let code = |address| code_at(processes, images, pid, address);
        interpreted.drained(pid, (tid, cpu, time), data, &code);
    }

    fn output_data(&mut self, bytes: &[u8], outputs: &[u64]) -> Option<Vec<u8>> {
        let Some(Ok((decode::Record::Output { data, .. }, _))) = decode::next_of(bytes, outputs)
        else {
            return None;
        };
        let mut kept = std::mem::take(&mut self.paired_bytes);
        kept.clear();
        kept.extend_from_slice(data);
        Some(kept)
    }

    fn hold_unpaired(&mut self, unpaired: Unpaired, records: &[RecordAt], watermark: Option<u64>) {
        for ((tid, cpu), time, index) in unpaired {
            if watermark.is_some_and(|watermark| {
                time.saturating_add(interpreted::PAIRING_SLACK) > watermark
            }) {
                self.held.push(record_at(records, index));
            } else if let Some(interpreted) = &mut self.interpreted {
                interpreted.dropped((tid, cpu, time));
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
        if let Some(allowed) = &self.exact_pids
            && let Some(pid) = Self::record_pid(&record)
            && !allowed.contains(&pid)
        {
            return;
        }
        let time = record.time().unwrap_or(self.latest);
        self.account_before(time);
        self.map_lost_before(time);
        if time < self.latest.max(self.processed_to) {
            self.builder.count(AccountKind::LateRecords as u32, 1);
        }

        self.latest = self.latest.max(time);
        self.first = Some(self.first.map_or(time, |first| first.min(time)));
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
                self.builder.thread_name(thread, &name);
                if exec {
                    let state = self.processes.entry(pid).or_default();
                    state.execs += 1;
                    self.thread_changes += 1;
                    state.command_read = false;
                    state.is_jsc = false;
                    state.mapped.edit().clear();
                    state.before_v8.clear();
                    state.before_jsc.clear();
                    state.jit.set_recorded_since(self.recorded_since);
                    state.jit.identify_if_needed(pid.get());
                    state.jit.exec();
                    if let Some(interpreted) = &mut self.interpreted {
                        interpreted.forget(pid);
                        interpreted.forget_early(pid, time);
                    }

                    self.probes_executed_by(pid);
                    let process = self.builder.process(pid, at);
                    self.builder.process_name(process, &name);
                    self.builder.setting(&super::command_setting(process), "");
                    self.builder
                        .setting(&super::arguments_setting(process), "[]");
                    if self.root_pid == Some(pid) {
                        self.root_exec_awaiting_mmap = true;
                        if !name.is_empty() {
                            self.builder.setting("executed", &name);
                        }
                        self.builder.setting("executed at", &at.to_string());
                    }
                } else if tid == pid.leader() {
                    let process = self.builder.process(pid, at);
                    self.builder.process_name(process, &name);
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
                    self.off_cpu
                        .left(&mut self.builder, tid, (thread, time, preempted));
                } else {
                    self.off_cpu.back(&mut self.builder, tid, time);
                }
            }
            decode::Record::Exit { pid, tid, .. } => {
                self.thread_changes += 1;
                self.off_cpu.exited(&mut self.builder, tid);
                self.builder.thread_exit(tid, at);
                if let Some(interpreted) = &mut self.interpreted {
                    interpreted.thread_exited(pid, tid);
                }

                let ended = self.processes.get_mut(&pid).is_some_and(|process| {
                    process.threads.remove(&tid);
                    process.threads.is_empty()
                });
                if ended {
                    if let Some(process) = self.processes.remove(&pid)
                        && process.jit.has_state()
                    {
                        const MAX_EXITED_JIT: usize = 64;
                        if self.exited_jit.len() >= MAX_EXITED_JIT {
                            self.exited_jit.remove(0);
                        }
                        self.exited_jit.push((pid, process.jit));
                    }
                    self.builder.process_exit(pid, at);
                }
            }

            decode::Record::Throttle { .. } => {
                self.builder.count(AccountKind::Throttles as u32, 1);
            }
            decode::Record::Lost { time, .. } => self.lost(time),
            decode::Record::Output { .. } | decode::Record::Other { .. } => {}
        }
    }

    fn read_command(&mut self, pid: Pid, time: i64) {
        if !began_by(pid.get(), time) {
            return;
        }

        let Ok(bytes) = std::fs::read(format!("/proc/{}/cmdline", pid.get())) else {
            return;
        };
        let command = bytes
            .split(|byte| *byte == 0)
            .filter(|argument| !argument.is_empty())
            .map(String::from_utf8_lossy)
            .collect::<Vec<_>>()
            .join(" ");
        if !command.is_empty() {
            let process = self.builder.process(pid, time);
            self.builder
                .setting(&super::command_setting(process), &command);
            self.builder.setting(
                &super::arguments_setting(process),
                &super::encode_cmdline(&bytes),
            );
        }
    }

    fn fork(&mut self, (pid, tid): (Pid, Tid), (parent, maker): (Pid, Tid), at: i64) {
        self.thread_changes += 1;
        if tid == pid.leader() && pid != parent {
            let (mapped, before_v8, is_jsc, before_jsc) = self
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
            let child = self.processes.entry(pid).or_default();
            child.mapped = mapped;
            child.before_v8 = before_v8;
            child.is_jsc = is_jsc;
            child.before_jsc = before_jsc;
            child.jit.set_recorded_since(self.recorded_since);
            child.jit.identify_if_needed(pid.get());
        }

        let thread = self.thread(pid, tid, at);
        self.builder.inherit_name(thread, maker);
        if tid == pid.leader() && pid != parent {
            self.read_command(pid, at);
        }
    }

    fn thread(&mut self, pid: Pid, tid: Tid, time: i64) -> u32 {
        self.processes.entry(pid).or_default().threads.insert(tid);
        self.builder.thread(pid, tid, time)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "handles ELF, JIT, probe, and post-exec mapping registration together"
    )]
    fn mmap(&mut self, mmap: &decode::Mmap<'_>) {
        if mmap.executable && crate::debug_info::jitdump::is_jitdump_path(mmap.path) {
            let path = String::from_utf8_lossy(mmap.path).into_owned();
            let state = self.processes.entry(mmap.pid).or_default();
            state.jit.set_recorded_since(self.recorded_since);
            state.jit.identify_if_needed(mmap.pid.get());
            state.jit.register_jitdump(path);
            return;
        }

        let end = mmap.start.saturating_add(mmap.length);
        let process = self.builder.process(mmap.pid, mmap.time.cast_signed());
        if self.root_exec_awaiting_mmap
            && self.root_pid == Some(mmap.pid)
            && mmap.executable
            && !mmap.path.is_empty()
            && !perf::is_vdso(mmap)
            && !perf::jit::is_anonymous_code(mmap)
        {
            let path = String::from_utf8_lossy(mmap.path);
            if let Some(name) = std::path::Path::new(path.as_ref())
                .file_name()
                .and_then(|file| file.to_str())
                .filter(|name| !name.is_empty() && !is_dynamic_linker(name))
            {
                self.builder.setting("executed", name);
                self.root_exec_awaiting_mmap = false;
            }
        }
        let image = if perf::is_vdso(mmap) {
            self.vdso().map(|(image, link)| {
                let start = crate::VirtualAddress::new(mmap.start);
                (image, LoadBias::between(ImageAddress::new(link), start))
            })
        } else {
            perf::identify(mmap).map(|(file, bias)| {
                let path = PathBuf::from(String::from_utf8_lossy(mmap.path).into_owned());
                let defer = self.loads == Loads::AfterProbes;
                (self.image(path, &file, mmap.inode, defer), bias)
            })
        };

        if let Some((image, bias)) = image {
            self.found_probes_in(mmap, image, bias);
            if image_of(&self.images, image).pending.is_some() {
                self.stopped = Some(image);
                return;
            }
        }

        let state = self.processes.entry(mmap.pid).or_default();
        let images = &self.images;
        let replaces_module = state.mapped.iter().any(|mapped| {
            let image = image_of(images, mapped.image);
            mapped.start < end && mmap.start < mapped.end && !image.anonymous && !image.generated
        });

        uncover(state.mapped.edit(), mmap.start, end);
        state.before_v8 = std::mem::take(&mut state.before_v8)
            .into_iter()
            .flat_map(|code| {
                [
                    code.start..code.end.min(mmap.start),
                    code.start.max(end)..code.end,
                ]
            })
            .filter(|piece| !piece.is_empty())
            .collect();
        state.before_jsc = std::mem::take(&mut state.before_jsc)
            .into_iter()
            .flat_map(|code| {
                [
                    code.start..code.end.min(mmap.start),
                    code.start.max(end)..code.end,
                ]
            })
            .filter(|piece| !piece.is_empty())
            .collect();
        if image.is_some() || replaces_module {
            state.mappings += 1;
            self.thread_changes += 1;
        }
        state.jit.set_recorded_since(self.recorded_since);
        state.jit.identify_if_needed(mmap.pid.get());
        state.jit.mapped(
            mmap.start,
            end,
            perf::jit::is_anonymous_code(mmap),
            mmap.time,
        );

        let Some((image, bias)) = image else {
            let carries_v8 = state
                .mapped
                .iter()
                .any(|mapped| image_of(&self.images, mapped.image).v8);
            let carries_jsc = state.is_jsc;
            if perf::jit::is_anonymous_code(mmap) {
                if carries_v8 {
                    self.v8_code(mmap.pid, mmap.time, mmap.start..end, true);
                } else if carries_jsc {
                    self.jsc_code(mmap.pid, mmap.time, mmap.start..end);
                } else {
                    state.before_v8.push(mmap.start..end);
                    state.before_jsc.push(mmap.start..end);
                }
            } else if mmap.executable && carries_v8 {
                // A file's code that no segment places, such as V8's builtins
                // remapped from the binary beside its code range.
                self.v8_code(mmap.pid, mmap.time, mmap.start..end, false);
            }
            return;
        };

        let loaded = LoadedModule {
            id: ModuleId::new(self.next_module),
            image: image_of(&self.images, image).id,
            load_bias: bias,
            window: None,
        };

        self.next_module += 1;

        state.mapped.edit().push(Mapped {
            start: mmap.start,
            end,
            image,
            loaded,
        });
        self.builder.mapping(Mapping {
            process: process.into(),
            module: image_of(&self.images, image).module.into(),
            start: mmap.start.into(),
            end: end.into(),
            file_offset: mmap.file_offset.into(),
            bias: bias.get().into(),
            time: mmap.time.cast_signed().into(),
        });

        let state = self.processes.entry(mmap.pid).or_default();
        let is_v8 = image_of(&self.images, image).v8;
        let is_jsc = !is_v8 && is_jsc_binary(mmap.path);
        state.is_jsc |= is_jsc;
        state.jit.names_only |= is_v8;
        let carries_v8 = !state.before_v8.is_empty() && is_v8;
        if carries_v8 {
            for code in std::mem::take(&mut state.before_v8) {
                self.v8_code(mmap.pid, mmap.time, code, true);
            }
        } else if is_jsc && !state.before_jsc.is_empty() {
            for code in std::mem::take(&mut state.before_jsc) {
                self.jsc_code(mmap.pid, mmap.time, code);
            }
        }
    }

    fn found_probes_in(&mut self, mmap: &decode::Mmap<'_>, image: usize, bias: LoadBias) {
        if let Some(table) = &image_of(&self.images, image).probes
            && self.probes_mapped.insert((mmap.pid, image))
        {
            let found = Found {
                module: image_of(&self.images, image).module,
                path: String::from_utf8_lossy(mmap.path).into(),
                bias,
                table: Arc::clone(table),
            };

            self.probes_found.push((mmap.pid, found));
        }
    }

    fn vdso(&mut self) -> Option<(usize, u64)> {
        if self.vdso_read {
            return self.vdso;
        }

        self.vdso_read = true;
        let vdso = perf::own_vdso().map(|(data, link)| {
            (
                self.add_image(std::path::Path::new("[vdso]"), Some(data)),
                link,
            )
        });
        self.vdso = vdso;
        vdso
    }

    fn image(
        &mut self,
        path: PathBuf,
        file: &std::path::Path,
        inode: Option<u64>,
        defer: bool,
    ) -> usize {
        let key = (path, inode.unwrap_or(0));
        let image = if let Some(&image) = self.image_index.get(&key) {
            image
        } else {
            let _span = crate::span!("record image", "{}", file.display());
            let source = crate::debug_info::elf_file::open_checked(file)
                .ok()
                .map(|(opened, len)| PendingSource::File(opened, len));
            let image = self.register_image(&key.0, source);
            self.image_index.insert(key, image);
            image
        };

        if !defer {
            self.complete_image(image);
        }
        image
    }

    fn add_image(&mut self, path: &std::path::Path, data: Option<Vec<u8>>) -> usize {
        let image = self.register_image(path, data.map(PendingSource::Bytes));
        self.complete_image(image);
        image
    }

    pub const fn stopped_at_load(&self) -> bool {
        self.stopped.is_some()
    }

    #[cfg(test)]
    fn images_pending(&self) -> bool {
        self.images.iter().any(|image| image.pending.is_some())
    }

    fn find_probes_ahead(
        &mut self,
        mappings: &[(u64, usize)],
        records: &[RecordAt],
        batches: &Batches,
        watermark: Option<u64>,
    ) {
        let mut executed = BTreeSet::new();
        for &(time, index) in mappings {
            if watermark.is_some_and(|watermark| time > watermark) {
                break;
            }

            match decode::next(batches.record(record_at(records, index))) {
                Some(Ok((
                    decode::Record::Comm {
                        pid, exec: true, ..
                    },
                    _,
                ))) => {
                    executed.insert(pid);
                }
                Some(Ok((decode::Record::Mmap(mmap), _)))
                    if !executed.contains(&mmap.pid) && !perf::is_vdso(&mmap) =>
                {
                    if let Some((file, bias)) = perf::identify(&mmap) {
                        let path = PathBuf::from(String::from_utf8_lossy(mmap.path).into_owned());
                        let image = self.image(path, &file, mmap.inode, true);
                        self.found_probes_in(&mmap, image, bias);
                    }
                }
                _ => {}
            }
        }
    }

    pub fn load_stopped(&mut self) {
        self.load_stopped_while(|_| {});
    }

    pub fn load_stopped_while(&mut self, mut tick: impl FnMut(&mut Self)) {
        if let Some(image) = self.stopped {
            self.complete_image_while(image, &mut tick);
        }
    }

    fn register_image(
        &mut self,
        path: &std::path::Path,
        mut source: Option<PendingSource>,
    ) -> usize {
        let began = self.own_cpu();
        let id = ModuleImageId::new(u32::try_from(self.images.len()).unwrap_or(u32::MAX));
        let (build_id, probes, digest, size, failed) = match &source {
            Some(PendingSource::Bytes(data)) => {
                let parsed = object::File::parse(data.as_slice()).ok();
                let build_id = parsed
                    .as_ref()
                    .and_then(|file| object::Object::build_id(file).ok().flatten().map(hex));
                let probes = parsed.as_ref().map(probes::table);
                let digest = twox_hash::XxHash3_128::oneshot(data).to_le_bytes();
                (build_id, probes, digest, data.len() as u64, false)
            }
            Some(PendingSource::File(opened, len)) => {
                crate::debug_info::elf_file::streaming_digest(opened, *len).map_or(
                    (None, None, [0; 16], 0, true),
                    |digest| {
                        let cache = crate::debug_info::elf_file::read_cache(opened, *len);
                        let parsed = object::File::parse(&cache).ok();
                        let build_id = parsed.as_ref().and_then(|file| {
                            object::Object::build_id(file).ok().flatten().map(hex)
                        });
                        let probes = parsed.as_ref().map(probes::table);
                        (build_id, probes, digest, *len, false)
                    },
                )
            }
            None => (None, None, [0; 16], 0, false),
        };
        if failed {
            source = None;
        }
        let module =
            self.builder
                .module(&path.to_string_lossy(), build_id.as_deref(), digest, size);

        let probes = match probes {
            Some(Ok(table)) => table.map(Arc::new),
            Some(Err(why)) => {
                let text = format!(
                    "{}: its instrumentation cannot be read: {why}",
                    path.display()
                );
                self.builder
                    .marker(self.latest.cast_signed(), MarkerKind::Probes, &text);
                None
            }
            None => None,
        };

        let image = self.images.len();
        self.images.push(Image {
            v8: false,
            info: None,
            id,
            module,
            probes,
            anonymous: false,
            deferred: None,
            generated: false,
            code_keepers: std::sync::OnceLock::new(),
            copied: None,
            pending: Some(Pending {
                path: path.to_owned(),
                source,
                digest,
                build_id,
            }),
        });
        self.loading += self.own_cpu().saturating_sub(began);
        image
    }

    fn complete_image(&mut self, image: usize) {
        self.complete_image_while(image, &mut |_| {});
    }

    fn complete_image_while(&mut self, image: usize, tick: &mut dyn FnMut(&mut Self)) {
        let Some((path, source, digest)) = image_of_mut(&mut self.images, image)
            .pending
            .as_mut()
            .map(|pending| (pending.path.clone(), pending.source.take(), pending.digest))
        else {
            return;
        };

        let began = self.own_cpu();
        let id = image_of(&self.images, image).id;
        #[cfg(debug_assertions)]
        test_hold(&path, "");
        let setup_cpu = self.own_cpu().saturating_sub(began);
        let pool_before = crate::pool::cpu();
        let after_collection = self.debug_loading == DebugLoading::AfterCollection;
        let search = self.search.clone();
        let spawn_background = match &source {
            Some(PendingSource::Bytes(data)) => data.len() > 4 * 1024 * 1024,
            Some(PendingSource::File(_, len)) => *len > 4 * 1024 * 1024,
            None => false,
        };
        // Keep `pending` present while large runtime DWARF (> 4 MiB) parses on a scoped
        // thread so periodic `tick` drains resolve transient Python/V8 heap frames without
        // paying thread-spawn overhead on small startup libraries (`ld-linux`, `libc`).
        let (loaded, pinned_file, worker_cpu) = if spawn_background {
            std::thread::scope(|scope| {
                let (tx, rx) = std::sync::mpsc::sync_channel(1);
                let load_path = &path;
                let search = &search;
                scope.spawn(move || {
                    let _ = tx.send(load_pending_source(
                        source,
                        load_path,
                        digest,
                        id,
                        after_collection,
                        search,
                    ));
                });
                loop {
                    match rx.recv_timeout(std::time::Duration::from_millis(5)) {
                        Ok(done) => break done,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => tick(self),
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                            break (None, None, std::time::Duration::ZERO);
                        }
                    }
                }
            })
        } else {
            load_pending_source(source, &path, digest, id, after_collection, &search)
        };
        let pool_spent = crate::pool::cpu().saturating_sub(pool_before);
        let post_began = self.own_cpu();
        let build_id = image_of_mut(&mut self.images, image)
            .pending
            .take()
            .and_then(|pending| pending.build_id);
        let deferred = loaded.as_ref().is_some_and(|(_, deferred)| *deferred);
        let info = loaded.map(|(info, _)| info);

        if let Some(unkept) = info.as_ref().and_then(|info| info.image.unkept_in_cache()) {
            self.builder.setting(
                &format!("image cache {}", path.display()),
                &unkept.to_string(),
            );
        }

        if let Some(info) = &info
            && !deferred
            && let crate::DebugInformation::Incomplete { reason } = info.image.debug_information()
            && info.image.locals_left_out().as_deref() != Some(&*reason)
        {
            self.builder.setting(
                &format!("debug information {}", path.display()),
                &format!("incomplete: {reason}"),
            );
        }

        let entry = image_of_mut(&mut self.images, image);
        entry.v8 = info
            .as_ref()
            .is_some_and(|info| crate::debug_info::v8::is_v8(&info.image));
        entry.info = info;
        entry.deferred = deferred.then_some(DeferredImage {
            digest,
            build_id,
            file: pinned_file,
        });
        let spent = setup_cpu + worker_cpu + pool_spent + self.own_cpu().saturating_sub(post_began);
        self.loading += spent;
        record!(
            "record: loaded {} in {} ms of CPU",
            path.display(),
            spent.as_millis()
        );
    }

    fn perf_map_module(&mut self, pid: Pid, time: u64, stale: &Stale) {
        let held: &[Mapped] = self
            .processes
            .get(&pid)
            .map_or(&[], |process| &process.mapped);
        let carries_v8 = held
            .iter()
            .any(|mapped| image_of(&self.images, mapped.image).v8);
        if carries_v8 {
            let generated: Vec<std::ops::Range<u64>> = held
                .iter()
                .filter(|mapped| {
                    image_of(&self.images, mapped.image).generated
                        && mapped.start < stale.end
                        && stale.start < mapped.end
                })
                .map(|mapped| mapped.start.max(stale.start)..mapped.end.min(stale.end))
                .collect();
            for code in generated {
                self.generated_module(pid, time, stale.range, code, &stale.functions);
                let held = self.processes.entry(pid).or_default().mapped.edit();
                if let Some(named) = held.pop() {
                    held.insert(0, named);
                }
            }
            return;
        }

        let began = self.own_cpu();
        let id = ModuleImageId::new(u32::try_from(self.images.len()).unwrap_or(u32::MAX));
        let range = crate::AddressRange {
            start: ImageAddress::new(stale.start),
            end: ImageAddress::new(stale.end),
        };
        let mut digest = twox_hash::XxHash3_128::new();
        digest.write(&stale.start.to_le_bytes());

        for function in &stale.functions {
            digest.write(&function.entry.start.to_le_bytes());
            digest.write(&function.entry.end.to_le_bytes());
            digest.write(function.entry.name.as_bytes());
        }

        let is_jsc = self
            .processes
            .get(&pid)
            .is_some_and(|process| process.is_jsc);
        let info = crate::debug_info::perf_map::load_with_options(
            std::path::Path::new(&stale.path),
            id,
            range,
            &stale.functions,
            &stale.lines,
            is_jsc || stale.from_jitdump,
        )
        .ok();
        let code = stale.start..stale.end;
        self.anonymous_module(
            pid,
            time,
            (id, &stale.path, digest.finish_128()),
            code,
            info,
        );
        self.loading += self.own_cpu().saturating_sub(began);
    }

    fn jit_object_module(&mut self, pid: Pid, time: u64, object: &JitCode) {
        let began = self.own_cpu();
        let id = ModuleImageId::new(u32::try_from(self.images.len()).unwrap_or(u32::MAX));
        let info = crate::debug_info::load_transient_bytes(
            std::path::Path::new(&object.path),
            &object.bytes,
            id,
        )
        .ok();
        let digest = twox_hash::XxHash3_128::oneshot(&object.bytes);
        let code = object.start..object.end;
        self.anonymous_module(pid, time, (id, &object.path, digest), code, info);
        self.loading += self.own_cpu().saturating_sub(began);
    }

    fn jsc_code(&mut self, pid: Pid, time: u64, code: std::ops::Range<u64>) {
        let began = self.own_cpu();
        let id = ModuleImageId::new(u32::try_from(self.images.len()).unwrap_or(u32::MAX));
        let path = format!("[JSC JIT {:#x}]", code.start);
        let bounds = crate::AddressRange {
            start: ImageAddress::new(code.start),
            end: ImageAddress::new(code.end),
        };
        let info =
            crate::debug_info::runtime_code::load(std::path::Path::new(&path), id, bounds).ok();
        let digest = twox_hash::XxHash3_128::oneshot(path.as_bytes());
        self.anonymous_module(pid, time, (id, &path, digest), code, info);
        if let Some(image) = self.images.last_mut() {
            image.generated = true;
        }
        self.loading += self.own_cpu().saturating_sub(began);
    }

    fn v8_code(&mut self, pid: Pid, time: u64, code: std::ops::Range<u64>, generated: bool) {
        let Some(process) = self.processes.get(&pid) else {
            return;
        };
        let v8: Vec<(usize, &Mapped, &Image, &DebugInfo)> = process
            .mapped
            .iter()
            .enumerate()
            .filter(|(_, mapped)| mapped.loaded.window.is_none())
            .filter_map(|(index, mapped)| {
                let image = image_of(&self.images, mapped.image);
                let info = image.info.as_ref().filter(|_| image.v8)?;
                Some((index, mapped, image, info))
            })
            .collect();
        if v8.is_empty() {
            return;
        }

        let live_mapping = perf::mapping_at(pid.get(), code.start);
        let read_only = live_mapping.as_ref().is_ok_and(|mapping| {
            mapping
                .as_ref()
                .is_some_and(|mapping| code.end <= mapping.end && !mapping.writable)
        });
        let copy = read_only
            .then(|| {
                let sources: Vec<crate::unwind::code_copies::Source<'_, usize>> = v8
                    .iter()
                    .map(
                        |&(index, mapped, image, info)| crate::unwind::code_copies::Source {
                            key: index,
                            image: &info.image,
                            loaded: mapped.loaded,
                            stored: image
                                .copied
                                .into_iter()
                                .chain(perf::stored_code_of(
                                    image.code_keepers.get_or_init(|| perf::code_keepers(info)),
                                    pid.get(),
                                    mapped.loaded,
                                    mapped.start..mapped.end,
                                ))
                                .collect(),
                        },
                    )
                    .collect();
                perf::copy_of(pid.get(), &code, &sources)
            })
            .flatten()
            .and_then(|proven| {
                let source = process.mapped.get(proven.source)?;
                Some((*source, proven.image_start, proven.length))
            })
            .or_else(|| match_exited_v8_builtin_copy(pid, &code, &live_mapping, &v8));
        drop(v8);

        let Some((source, image_start, length)) = copy else {
            // `generated` is false for file mappings, which cannot hold V8's
            // generated code.
            if generated {
                self.generated_module(pid, time, code.start, code, &[]);
            }
            return;
        };

        image_of_mut(&mut self.images, source.image).copied = Some((
            image_start,
            ImageAddress::new(image_start.get().saturating_add(length)),
        ));
        let end = code.start.saturating_add(length);
        let bias = LoadBias::between(image_start, crate::VirtualAddress::new(code.start));
        let loaded = LoadedModule {
            id: ModuleId::new(self.next_module),
            image: source.loaded.image,
            load_bias: bias,
            window: Some(crate::AddressRange {
                start: image_start,
                end: ImageAddress::new(image_start.get().saturating_add(length)),
            }),
        };
        self.next_module += 1;
        let module = image_of(&self.images, source.image).module;
        let process = self.builder.process(pid, time.cast_signed());
        let held = self.processes.entry(pid).or_default().mapped.edit();
        uncover(held, code.start, end);
        held.insert(
            0,
            Mapped {
                start: code.start,
                end,
                image: source.image,
                loaded,
            },
        );
        self.builder.mapping(Mapping {
            process: process.into(),
            module: module.into(),
            start: code.start.into(),
            end: end.into(),
            file_offset: 0.into(),
            bias: bias.get().into(),
            time: time.cast_signed().into(),
        });
    }

    fn generated_module(
        &mut self,
        pid: Pid,
        time: u64,
        mapped: u64,
        code: std::ops::Range<u64>,
        jitted: &[crate::debug_info::perf_map::Jitted],
    ) {
        let began = self.own_cpu();
        let id = ModuleImageId::new(u32::try_from(self.images.len()).unwrap_or(u32::MAX));
        let path = format!("[V8 code {mapped:#x}]");
        let bounds = crate::AddressRange {
            start: ImageAddress::new(code.start),
            end: ImageAddress::new(code.end),
        };
        let info = crate::debug_info::perf_map::load_runtime_code(
            std::path::Path::new(&path),
            id,
            bounds,
            jitted,
        )
        .ok();
        let mut digest = twox_hash::XxHash3_128::new();
        digest.write(path.as_bytes());

        for function in jitted {
            digest.write(&function.entry.start.to_le_bytes());
            digest.write(&function.entry.end.to_le_bytes());
            digest.write(function.entry.name.as_bytes());
        }

        self.anonymous_module(pid, time, (id, &path, digest.finish_128()), code, info);
        if let Some(image) = self.images.last_mut() {
            image.generated = true;
        }
        self.loading += self.own_cpu().saturating_sub(began);
    }

    fn anonymous_module(
        &mut self,
        pid: Pid,
        time: u64,
        (id, path, digest): (ModuleImageId, &str, u128),
        code: std::ops::Range<u64>,
        info: Option<DebugInfo>,
    ) {
        let module = self
            .builder
            .module(path, None, digest.to_le_bytes(), code.end - code.start);
        let image = self.images.len();
        self.images.push(Image {
            v8: info
                .as_ref()
                .is_some_and(|info| crate::debug_info::v8::is_v8(&info.image)),
            info,
            id,
            module,
            probes: None,
            anonymous: true,
            deferred: None,
            generated: false,
            code_keepers: std::sync::OnceLock::new(),
            copied: None,
            pending: None,
        });

        let loaded = LoadedModule {
            id: ModuleId::new(self.next_module),
            image: id,
            load_bias: LoadBias::new(0),
            window: None,
        };
        self.next_module += 1;
        let process = self.builder.process(pid, time.cast_signed());
        let held = self.processes.entry(pid).or_default().mapped.edit();
        uncover(held, code.start, code.end);
        held.push(Mapped {
            start: code.start,
            end: code.end,
            image,
            loaded,
        });
        self.builder.mapping(Mapping {
            process: process.into(),
            module: module.into(),
            start: code.start.into(),
            end: code.end.into(),
            file_offset: 0.into(),
            bias: 0.into(),
            time: time.cast_signed().into(),
        });
    }

    fn unwind(
        &mut self,
        sample: &decode::Sample<'_>,
        frames: &mut Vec<SampledFrame>,
    ) -> (StackEnd, Arc<ModuleIndex>) {
        let modules = self
            .processes
            .entry(sample.pid)
            .or_default()
            .mapped
            .index(&self.images);
        let end = unwind_with_modules(
            &modules,
            &mut self.rules,
            &mut self.registers,
            &self.chain,
            sample,
            (self.limit, self.stack_bytes),
            frames,
        );
        (end, modules)
    }

    fn refresh_perf_map(
        &mut self,
        sample: &decode::Sample<'_>,
        frames: &[SampledFrame],
        addresses: &mut Vec<u64>,
    ) -> bool {
        addresses.clear();
        addresses.extend(
            frames
                .iter()
                .map(|frame| frame.address.get())
                .chain(self.chain.first().copied())
                .chain(
                    self.chain
                        .iter()
                        .skip(1)
                        .map(|address| address.wrapping_sub(1)),
                ),
        );
        let addresses = addresses.as_slice();
        let recovered = self.map_unseen_code(sample, addresses);

        let Some(process) = self.processes.get_mut(&sample.pid) else {
            return recovered;
        };

        let images = &self.images;
        let mapped = &process.mapped;
        let descriptors = || {
            let descriptors: BTreeSet<u64> = mapped
                .iter()
                .filter_map(|mapped| Some((mapped, image_of(images, mapped.image).info.as_ref()?)))
                .flat_map(|(mapped, info)| {
                    info.image
                        .symbols_named(gdb_jit::DESCRIPTOR)
                        .filter_map(|symbol| mapped.loaded.virtual_address(symbol.address()).ok())
                        .map(crate::VirtualAddress::get)
                        .collect::<Vec<_>>()
                })
                .collect();
            descriptors.into_iter().collect()
        };

        let unnamed = addresses.iter().copied().filter(|&address| {
            mapped.piece_at(address).is_none_or(|mapped| {
                let image = image_of(images, mapped.image);
                (image.generated || image.anonymous)
                    && !image.info.as_ref().is_some_and(|info| {
                        info.image.symbolize(ImageAddress::new(address)).is_some()
                    })
            })
        });
        let refreshed = process
            .jit
            .refresh(sample.pid.get(), sample.time, unnamed, descriptors);
        if let Some(problem) = process.jit.take_problem() {
            self.builder.setting(
                &format!("perf map {}", sample.pid),
                &format!("not read: {problem}"),
            );
        }

        for stale in &refreshed.stale {
            self.perf_map_module(sample.pid, sample.time, stale);
        }

        for object in &refreshed.objects {
            self.jit_object_module(sample.pid, sample.time, object);
        }

        recovered || !refreshed.stale.is_empty() || !refreshed.objects.is_empty()
    }

    fn lost(&mut self, time: u64) {
        if self
            .lost_mappings
            .back()
            .is_some_and(|(read, _)| time < *read)
        {
            return;
        }

        let read = super::session::monotonic();
        let mappings = self
            .processes
            .keys()
            .filter_map(|&pid| Some((pid, perf::mappings(pid.get()).ok()?)))
            .collect();
        record!("record: a ring lost records at {time}, mappings read at {read}");
        self.lost_mappings.push_back((read, mappings));
    }

    fn map_lost_before(&mut self, time: u64) {
        while self
            .live_unmapped
            .front()
            .is_some_and(|(read, ..)| *read <= time)
        {
            if let Some((read, pid, addresses)) = self.live_unmapped.pop_front() {
                self.map_unseen_code_of(pid, read, &addresses);
            }
        }

        while let Some((read, _)) = self.lost_mappings.front()
            && *read <= time
        {
            let Some((read, processes)) = self.lost_mappings.pop_front() else {
                break;
            };

            for (pid, mappings) in processes {
                for mapping in &mappings {
                    let mmap = decode::Mmap {
                        pid,
                        start: mapping.start,
                        length: mapping.end - mapping.start,
                        file_offset: mapping.file_offset,
                        inode: Some(mapping.inode),
                        executable: mapping.executable,
                        path: &mapping.path,
                        time: read,
                    };

                    if !self.holds(&mmap) && perf::identify(&mmap).is_some() {
                        record!(
                            "record: mapped {} at {:#x} after a loss",
                            String::from_utf8_lossy(mmap.path),
                            mmap.start
                        );
                        self.mmap(&mmap);
                    }
                }
            }
        }
    }

    fn holds(&self, mmap: &decode::Mmap<'_>) -> bool {
        let key = (
            PathBuf::from(String::from_utf8_lossy(mmap.path).into_owned()),
            mmap.inode.unwrap_or(0),
        );
        let end = mmap.start.saturating_add(mmap.length);
        let (Some(&image), Some(process)) =
            (self.image_index.get(&key), self.processes.get(&mmap.pid))
        else {
            return false;
        };

        process
            .mapped
            .iter()
            .any(|mapped| mapped.image == image && mapped.start <= mmap.start && end <= mapped.end)
    }

    fn map_unseen_code(&mut self, sample: &decode::Sample<'_>, addresses: &[u64]) -> bool {
        self.map_unseen_code_of(sample.pid, sample.time, addresses)
    }

    pub fn map_live_code(&mut self, pid: Pid, time: u64, addresses: &[u64]) {
        if !addresses.is_empty() {
            self.live_unmapped
                .push_back((time, pid, addresses.to_vec()));
        }
    }

    fn map_unseen_code_of(&mut self, pid: Pid, time: u64, addresses: &[u64]) -> bool {
        let Some(process) = self.processes.get(&pid) else {
            return false;
        };

        let unseen: Vec<u64> = addresses
            .iter()
            .copied()
            .filter(|&address| {
                process.mapped.piece_at(address).is_none() && process.jit.unseen(address, time)
            })
            .collect();
        if unseen.is_empty() {
            return false;
        }

        let Ok(mut mappings) = perf::mappings_at(pid.get(), &unseen) else {
            return false;
        };
        mappings.sort_by_key(|mapping| mapping.start);

        let mut mapped = false;
        for mapping in &mappings {
            let mmap = decode::Mmap {
                pid,
                start: mapping.start,
                length: mapping.end - mapping.start,
                file_offset: mapping.file_offset,
                inode: Some(mapping.inode),
                executable: mapping.executable,
                path: &mapping.path,
                time,
            };
            if perf::jit::is_anonymous_code(&mmap) {
                self.mmap(&mmap);
                mapped = true;
            }
        }

        mapped
    }

    fn kernel_leaf(&mut self, sample: &decode::Sample<'_>) -> Option<u32> {
        sample.kernel.then(|| {
            let call = self
                .paired
                .as_ref()
                .and_then(|(_, bytes)| crate::backend::bpf::sampler::kernel_syscall(bytes));
            let function = self.kernel_leaves.entry(call).or_insert_with(|| {
                call.map_or_else(
                    || "[kernel: unknown]".to_owned(),
                    |call| format!("[kernel: {}]", call.display_name()),
                )
            });
            let function = function.as_str();
            let name = self.builder.string(function);
            let leaf = self
                .builder
                .frame(FrameKind::Kernel, NONE, u64::from(name), 0);
            if !self.builder.symbolized(leaf) {
                self.builder.symbolize(
                    leaf,
                    NONE,
                    &[LineInput {
                        function,
                        file: None,
                        line: 0,
                        column: 0,
                        declared: None,
                        role: 0,
                    }],
                );
            }
            leaf
        })
    }

    fn sample(&mut self, sample: &decode::Sample<'_>) {
        self.sample_inner(sample, None);
    }

    #[allow(clippy::too_many_lines)]
    fn sample_inner(&mut self, sample: &decode::Sample<'_>, preunwound: Option<PreUnwound>) {
        self.samples_recorded = self.samples_recorded.saturating_add(1);
        if sample.exact_ip {
            self.exact_ip_samples = self.exact_ip_samples.saturating_add(1);
        }
        let kernel = self.kernel_leaf(sample);
        let time = sample.time.cast_signed();
        let thread = self.thread(sample.pid, sample.tid, time);
        let state = self.processes.entry(sample.pid).or_default();
        if !std::mem::replace(&mut state.command_read, true) {
            self.read_command(sample.pid, time);
        }
        self.registers.clear();
        self.registers.extend(
            decode::DWARF_REGISTERS
                .iter()
                .copied()
                .zip(sample.registers.iter()),
        );

        if let Some((address, branch)) = self.repeats {
            let register = |number| {
                self.registers
                    .iter()
                    .find_map(|(register, value)| (*register == number).then_some(*value))
            };

            let at = register(crate::unwind::PROGRAM_COUNTER) == Some(address);
            if at && register(decode::DWARF_FLAGS).is_some_and(|flags| branch.taken(flags)) {
                self.builder.count(AccountKind::Repeats as u32, 1);
                return;
            }
        }

        self.chain.clear();
        self.chain.extend(sample.user_chain());
        self.builder
            .count(AccountKind::StackBytes as u32, sample.stack.len() as u64);

        let mut scratch = std::mem::take(&mut self.scratch);
        let (mut end, mut modules) = match preunwound {
            Some(pre) => {
                let current = self
                    .processes
                    .entry(sample.pid)
                    .or_default()
                    .mapped
                    .index(&self.images);
                if Arc::ptr_eq(&current, &pre.modules) {
                    scratch.frames = pre.frames;
                    (pre.end, pre.modules)
                } else {
                    self.unwind(sample, &mut scratch.frames)
                }
            }
            None => self.unwind(sample, &mut scratch.frames),
        };
        if self.refresh_perf_map(sample, &scratch.frames, &mut scratch.addresses) {
            (end, modules) = self.unwind(sample, &mut scratch.frames);
        }
        if let Some((_, bytes)) = &self.paired {
            end = crate::backend::bpf::sampler::stitch_go_stack(
                modules.as_ref(),
                &mut scratch.frames,
                end,
                bytes,
                self.limit,
            );
        }
        let (frames, owners) = (&scratch.frames, modules.owners());

        if let Some(leaf) = frames.first() {
            self.note_task(sample.pid, thread, time, leaf, owners);
        }

        self.native_frames(frames, owners, (&mut scratch.named, &mut scratch.keys));
        let (interpreted, running) = self.sampled_interpreted(sample, thread);
        self.activations(sample.pid, &scratch.named, &mut scratch.native);
        let native = &scratch.native;

        if let Some(task) = running
            && self.tasks_of == Some(sample.pid)
        {
            self.unclaimed.push((thread, time, task));
        }

        let missing = matches!(
            interpreted,
            Sampled::Unknown
                | Sampled::Placed {
                    unreadable: true,
                    ..
                }
        );
        let runs_v8 = missing
            && self.interpreted.as_ref().is_some_and(|found| {
                let (processes, images) = (&self.processes, &self.images);
                let code = |address| code_at(processes, images, sample.pid, address);
                frames
                    .iter()
                    .any(|frame| found.runs_v8(sample.pid, &code, frame.address))
            });
        let cut = interpreted::v8_cut(&interpreted, runs_v8);
        let marker = if let Sampled::Placed { frames: placed, .. } = interpreted {
            self.splice_placed(native, (frames, &scratch.keys), &placed);
            cut
        } else {
            self.splice_interpreted(native, interpreted).or(cut)
        };

        let truncation = match end {
            StackEnd::Truncated(reason, module) => Some((
                reason,
                module
                    .and_then(|module| owners.get(module))
                    .map_or(NONE, |owner| image_of(&self.images, owner.image).module),
            )),
            StackEnd::Complete => marker.map(|marker| (marker, NONE)),
        };
        self.scratch = scratch;

        if let Some((reason, module)) = truncation {
            let frame = self.builder.truncation(reason, module);
            self.frames.push(frame);
            self.builder
                .count(AccountKind::Truncated as u32 + reason as u32, 1);
        }

        if let Some(leaf) = kernel {
            self.frames.insert(0, leaf);
        }

        let stack = self.builder.stack(&self.frames);
        let event = self
            .event_by_id
            .get(&sample.identifier)
            .copied()
            .unwrap_or(0);
        self.builder
            .sample_with_event(thread, time, sample.period, stack, NONE, event);
        if let (Some(stall_event), Some(stalls)) = (self.ibs_stalls_event, sample.ibs_stall_cycles)
            && stalls > 0
        {
            self.builder
                .sample_with_event(thread, time, stalls, stack, NONE, stall_event);
        }
    }

    pub fn shared(&mut self, from: u64, until: u64, raised: u64, kept: u64) {
        debug_assert!(kept <= raised, "kept {kept} of {raised} samples");
        debug_assert!(until >= from, "a period from {from} to {until}");
        let builder = self.builder();
        builder.count(AccountKind::RaisedSamples as u32, raised);
        builder.count(AccountKind::KeptSamples as u32, kept);
        if raised == 0 {
            return;
        }

        let mut share = Share {
            from,
            until,
            raised,
            kept,
        };
        if let Some(unkept) = self.unkept.take() {
            share.from = unkept.from;
            share.raised += unkept.raised;
        }

        match self.shares.last_mut() {
            Some(last) if kept == 0 && last.until == share.from => {
                last.until = share.until;
                last.raised += share.raised;
            }
            _ if kept == 0 => self.unkept = Some(share),
            last => {
                debug_assert!(
                    last.is_none_or(|last| last.until <= share.from),
                    "periods overlap at {from}"
                );
                self.shares.push(share);
            }
        }
    }

    fn scale(&self, builder: &mut CaptureBuilder) {
        let shares = &self.shares;
        builder.scale_samples(|time| {
            let time = time.cast_unsigned();
            let index = shares.partition_point(|share| share.until <= time);
            shares
                .get(index)
                .filter(|share| share.from <= time)
                .map(|share| (share.raised, share.kept))
        });

        let counted = builder.account(AccountKind::Counted as u32);
        if let Some(sampled) = builder.fit_samples(counted) {
            builder.count(AccountKind::SampledCpu as u32, sampled);
        }
    }

    fn sampled_interpreted(
        &mut self,
        sample: &decode::Sample<'_>,
        thread: u32,
    ) -> (Sampled, Option<u64>) {
        let paired = self.paired.take();
        let Some(interpreted) = &mut self.interpreted else {
            return (Sampled::None, None);
        };

        if let Some(process) = self.processes.get(&sample.pid) {
            find_interpreter(interpreted, sample.pid, process, &self.images);
        }

        let stack = paired
            .as_ref()
            .filter(|(_, bytes)| !crate::backend::bpf::sampler::is_v8(bytes))
            .and_then(|(_, bytes)| crate::backend::bpf::sampler::decode(bytes).ok());
        let time = sample.time.cast_signed();
        if let Some(stack) = &stack {
            interpreted.label(&mut self.builder, thread, (time, sample.period), stack.gil);
        }
        let javascript = paired
            .as_ref()
            .filter(|(_, bytes)| crate::backend::bpf::sampler::is_v8(bytes))
            .and_then(|(_, bytes)| crate::backend::bpf::sampler::decode_v8(bytes).ok());
        if let Some(javascript) = javascript {
            interpreted.isolate(
                &mut self.builder,
                (sample.pid, sample.tid, thread),
                (time, sample.period),
                javascript.isolate,
            );
        }

        let (processes, images) = (&self.processes, &self.images);
        let code = |address| code_at(processes, images, sample.pid, address);
        let sampled = interpreted.paired(
            sample.pid,
            paired.as_ref().map(|(key, bytes)| (*key, bytes.as_slice())),
            &code,
        );
        let running = stack.and_then(|stack| stack.running_task);
        self.paired = paired;
        self.recycle_paired();
        (sampled, running)
    }

    fn recycle_paired(&mut self) {
        if let Some((_, bytes)) = self.paired.take() {
            self.paired_bytes = bytes;
        }
    }

    fn activations(&self, pid: Pid, named: &[NamedFrame], native: &mut Vec<(u32, bool)>) {
        native.clear();
        let inners = std::iter::once(None).chain(named.iter().map(|(_, name)| name.as_deref()));
        native.extend(named.iter().zip(inners).map(|((frame, name), inner)| {
            let activation = name.as_deref().is_some_and(|name| {
                self.interpreted
                    .as_ref()
                    .is_some_and(|found| found.activation(pid, name, inner))
            });
            (*frame, activation)
        }));
    }

    fn native_frames(
        &mut self,
        frames: &[SampledFrame],
        owners: &[Mapped],
        (native, keys): (&mut Vec<NamedFrame>, &mut Vec<(u32, u64)>),
    ) {
        native.clear();
        keys.clear();
        for frame in frames {
            let owner = frame
                .module
                .and_then(|module| owners.get(module).copied())
                .filter(|owner| self.names(owner, frame.address.get()));
            let key = owner.map_or_else(
                || (NONE, frame.address.get()),
                |owner| {
                    (
                        image_of(&self.images, owner.image).module,
                        owner.loaded.load_bias.wrapping_unload(frame.address).get(),
                    )
                },
            );
            let generated = frame
                .module
                .and_then(|module| owners.get(module))
                .is_some_and(|owner| image_of(&self.images, owner.image).generated);
            let role = if generated {
                role_number(CodeRole::Interpreter)
            } else if owner.is_some() {
                role_number(frame.role)
            } else {
                0
            };
            let id = self.builder.frame(FrameKind::Native, key.0, key.1, role);
            keys.push(key);

            let name = owner
                .filter(|_| frame.role == CodeRole::Interpreter)
                .and_then(|owner| {
                    let info = image_of(&self.images, owner.image).info.as_ref()?;
                    let address = owner.loaded.load_bias.wrapping_unload(frame.address);
                    Some(info.image.symbolize(address)?.name)
                });
            native.push((id, name));
        }
    }

    fn splice_interpreted(
        &mut self,
        native: &[(u32, bool)],
        interpreted: Sampled,
    ) -> Option<Truncation> {
        self.frames.clear();
        let natives = native.iter().map(|&(frame, _)| frame);
        let (frames, ended) = match interpreted {
            Sampled::None | Sampled::Placed { .. } => {
                self.frames.extend(natives);
                return None;
            }
            Sampled::Unknown => {
                self.frames.extend(natives);
                return interpreted::unknown_cuts(native).then_some(Truncation::InterpretedUnknown);
            }
            Sampled::Frames { frames, ended } => (frames, ended),
        };

        let mut segments = vec![Vec::new()];

        for frame in &frames {
            let wait = InterpretedWait::of_frame(frame);
            let id = self.builder.interpreted(&wait.place());
            if let Some(segment) = segments.last_mut() {
                segment.push(id);
            }

            if frame.outermost {
                segments.push(Vec::new());
            }
        }

        if segments.last().is_some_and(Vec::is_empty) {
            segments.pop();
        }

        if let Some(spliced) = interpreted::splice(native, &segments) {
            self.frames = spliced;
            return ended.then_some(Truncation::InterpretedEnded);
        }

        self.frames.extend(natives);
        self.frames.extend(segments.into_iter().flatten());
        Some(Truncation::InterpretedUnplaced)
    }

    fn splice_placed(
        &mut self,
        native: &[(u32, bool)],
        (frames, keys): (&[crate::unwind::sample::SampledFrame], &[(u32, u64)]),
        placed: &[interpreted::PlacedFrame],
    ) {
        self.frames.clear();
        let natives: Vec<_> = frames
            .iter()
            .map(|frame| (frame.address, frame.frame_pointer))
            .collect();
        let walked: Vec<_> = placed
            .iter()
            .map(|frame| (frame.frame_pointer, frame.address))
            .collect();
        let positions = interpreted::positions(&natives, &walked);
        let mut before: Vec<Vec<u32>> = vec![Vec::new(); native.len() + 1];
        for (frame, index) in placed.iter().zip(positions) {
            for function in &frame.functions {
                let wait = InterpretedWait::of(Some(function));
                let id = self.builder.interpreted(&wait.place());
                if let Some(slot) = before.get_mut(index) {
                    slot.push(id);
                }
            }
        }
        let interpreter = role_number(CodeRole::Interpreter);
        for (index, &(id, _)) in native.iter().enumerate() {
            let functions = before.get(index).map_or(&[][..], Vec::as_slice);
            let own = self
                .builder
                .frames()
                .get(id as usize)
                .map(|frame| frame.role);
            if !functions.is_empty() && own != Some(interpreter) {
                self.frames.push(id);
                self.frames.extend_from_slice(functions);
                continue;
            }
            self.frames.extend_from_slice(functions);
            let id = match (functions.is_empty(), keys.get(index)) {
                (false, Some(&(module, address))) => {
                    self.builder
                        .frame(FrameKind::Native, module, address, interpreter)
                }
                _ => id,
            };
            self.frames.push(id);
        }
        if let Some(outer) = before.last() {
            self.frames.extend_from_slice(outer);
        }
    }

    pub fn snapshot(&mut self) -> Capture {
        let _span = crate::span!("record snapshot");
        self.symbolize_jit_late();
        self.symbolize_new();
        let mut builder = self.builder.clone();
        if self.images.iter().any(|image| image.deferred.is_some()) {
            builder.setting("symbols", "later");
        }
        let end = self.end(&mut builder, self.latest);
        self.close(&mut builder, end);
        self.start(&mut builder);
        self.scale(&mut builder);
        if self.exact_ip_samples > 0 {
            builder.setting(
                "exact ip samples",
                &format!("{}/{}", self.exact_ip_samples, self.samples_recorded),
            );
        }
        self.trimmed(builder.finish(), end)
    }

    pub fn finish(mut self) -> Capture {
        let _span = crate::span!("record finish");
        self.ingest(&[], None);
        self.symbolize_jit_late();
        if !self.symbols_later {
            self.enrich();
        }
        self.symbolize_new();
        let mut builder = std::mem::take(&mut self.builder);
        let end = self.end(&mut builder, self.latest);
        self.close(&mut builder, end);
        self.start(&mut builder);
        self.scale(&mut builder);
        if self.exact_ip_samples > 0 {
            builder.setting(
                "exact ip samples",
                &format!("{}/{}", self.exact_ip_samples, self.samples_recorded),
            );
        }
        self.trimmed(builder.finish(), end)
    }

    fn trimmed(&self, capture: Capture, end: u64) -> Capture {
        if matches!(self.cut, Cut::Whole) {
            return capture;
        }
        let start = self.start_time().unwrap_or(end);
        capture.compact((start.cast_signed(), end.cast_signed()))
    }

    pub fn save(&mut self) -> Option<Capture> {
        if !matches!(self.cut, Cut::Segments { .. }) {
            return Some(self.snapshot());
        }

        let End::At(mark) = self.cut.end() else {
            return None;
        };
        if self.start_time().is_none_or(|start| mark.time <= start) {
            return None;
        }

        self.symbolize_new();
        let mut builder = self.builder.clone();
        let end = self.end(&mut builder, self.processed);
        self.close(&mut builder, end);
        let accounts = builder.accounts().clone();
        self.start(&mut builder);
        self.scale(&mut builder);
        builder.forget_from(end.cast_signed());
        builder.setting("end", &end.to_string());

        self.builder.forget_before(end.cast_signed());
        self.shares.retain(|share| share.until > end);
        let capture = self.trimmed(builder.finish(), end);
        if let Cut::Segments { start: from, .. } = &mut self.cut {
            *from = Some(cuts::Mark {
                time: end,
                accounts,
            });
        }
        Some(capture)
    }

    fn start_time(&self) -> Option<u64> {
        self.cut.start().map(|mark| mark.time).or(self.first)
    }

    fn end(&self, builder: &mut CaptureBuilder, fallback: u64) -> u64 {
        match self.cut.end() {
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
        self.stacks.close(builder, end.cast_signed());
        if let Some(interpreted) = &self.interpreted {
            interpreted.close(builder);
        }

        self.off_cpu.close(builder, end);

        let nanoseconds = |time: std::time::Duration| u64::try_from(time.as_nanos()).unwrap_or(0);
        for (kind, total) in [
            (
                AccountKind::RecorderCpu,
                process_cpu().saturating_sub(self.began),
            ),
            (AccountKind::RecorderLoading, self.loading),
            (AccountKind::RecorderSetup, self.setup.unwrap_or_default()),
        ] {
            let charged = builder.account(kind as u32);
            builder.count(kind as u32, nanoseconds(total).saturating_sub(charged));
        }

        if !matches!(self.cut, Cut::Whole) {
            builder.forget_from(end.cast_signed());
        }
    }

    fn start(&self, builder: &mut CaptureBuilder) {
        if let Some(start) = self.cut.start() {
            builder.forget_before(start.time.cast_signed());
            builder.discount(&start.accounts);
            builder.setting("start", &start.time.to_string());
        }
    }

    fn probes_executed_by(&mut self, pid: Pid) {
        self.probes_mapped.retain(|(process, _)| *process != pid);
        let (gone, kept) = std::mem::take(&mut self.probes_found)
            .into_iter()
            .partition(|(process, _)| *process == pid);
        self.probes_found = kept;
        self.probes_executed
            .entry(pid)
            .or_default()
            .extend(gone.into_iter().map(|(_, found)| found));
    }

    pub fn found_probes(&mut self, pid: Pid) -> FoundProbes {
        let skipped = self.probes_executed.remove(&pid);
        let (found, others) = std::mem::take(&mut self.probes_found)
            .into_iter()
            .partition(|(process, _)| *process == pid);
        self.probes_found = others;

        FoundProbes {
            executed: skipped.is_some(),
            skipped: skipped.unwrap_or_default(),
            found: found.into_iter().map(|(_, found)| found).collect(),
        }
    }

    pub fn exited_at(&self, pid: Pid) -> Option<u64> {
        self.builder
            .process_end(pid)
            .and_then(|end| u64::try_from(end).ok())
    }

    pub fn probes_unread(&mut self, text: &str) {
        self.builder.count(AccountKind::ProbesUnread as u32, 1);
        self.probe_problem(text);
    }

    pub fn probe_site(&mut self, module: u32, site: &SiteRecord) -> u32 {
        self.builder
            .site(&site.name, &site.file, site.line, module, site.kind)
    }

    pub fn probe_problem(&mut self, text: &str) {
        self.builder
            .marker(self.latest.cast_signed(), MarkerKind::Probes, text);
    }

    pub fn probe_thread(&mut self, pid: Pid, tid: Tid, time: i64) -> u32 {
        self.thread(pid, tid, time)
    }

    pub fn probe_lost(&mut self, thread: u32) {
        self.stacks.lost(thread);
    }

    pub fn probe_event(&mut self, thread: u32, event: &Event<'_>) {
        self.triggered |= event.kind == microscope_probes::abi::TRIGGER;
        self.stacks.apply(&mut self.builder, thread, event);
    }

    pub fn probe_thread_ended(&mut self, thread: u32) {
        self.stacks.ended(&mut self.builder, thread);
    }

    pub const fn take_triggered(&mut self) -> bool {
        std::mem::replace(&mut self.triggered, false)
    }

    pub fn exited(&mut self, pid: Pid) {
        if let Some(interpreted) = &mut self.interpreted {
            interpreted.forget(pid);
            interpreted.forget_early(pid, u64::MAX);
        }

        if let Some(process) = self.processes.get_mut(&pid) {
            process.jit.note_exited();
            for tid in &process.threads {
                self.off_cpu.exited(&mut self.builder, *tid);
            }
        }
    }

    pub fn gap(&mut self, start: u64, end: u64, reason: GapReason) {
        if end <= start {
            return;
        }

        let first = self.gaps.partition_point(|&(_, earlier)| earlier <= start);
        let last = self.gaps.partition_point(|&(later, _)| later < end);
        let mut from = start;
        let mut pieces = Vec::new();

        debug_assert!(first <= last, "gaps {first}..{last} for {start}..{end}");
        #[expect(
            clippy::indexing_slicing,
            reason = "the gaps are sorted and apart, so first <= last <= len"
        )]
        let covering = &self.gaps[first..last];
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
            self.builder
                .gap(start.cast_signed(), end.cast_signed(), reason);
        }

        let mut merged = covering.to_vec();
        merged.extend_from_slice(&pieces);
        merged.sort_unstable();
        self.gaps.splice(first..last, merged);
        self.gaps_end = self.gaps_end.max(end);
        debug_assert!(
            self.gaps
                .windows(2)
                .all(|pair| matches!(pair, [a, b] if a.1 <= b.0)),
            "the gaps overlap after adding {start}..{end}"
        );
    }

    fn note_task(
        &mut self,
        pid: Pid,
        thread: u32,
        time: i64,
        leaf: &crate::unwind::sample::SampledFrame,
        owners: &[Mapped],
    ) {
        if self.tasks_of != Some(pid) {
            return;
        }

        let Some(owner) = leaf.module.and_then(|module| owners.get(module)) else {
            return;
        };

        let address = owner.loaded.load_bias.wrapping_unload(leaf.address);
        let register = image_of(&self.images, owner.image)
            .info
            .as_ref()
            .and_then(|info| info.unwind.task_register(address));
        let value = register.and_then(|register| {
            self.registers
                .iter()
                .find_map(|(number, value)| (*number == register).then_some(*value))
        });
        if let Some(object) = value {
            self.unclaimed.push((thread, time, object));
        }
    }

    pub fn task_snapshot(
        &mut self,
        pid: Pid,
        (start, end): (u64, u64),
        weight: u64,
        snapshot: &Snapshot,
    ) {
        self.gap(start, end, GapReason::TaskSnapshot);
        self.builder
            .count(AccountKind::SnapshotPause as u32, end.saturating_sub(start));
        self.tasks(pid, (start, end), weight, snapshot);
    }

    pub fn live_task_snapshot(
        &mut self,
        pid: Pid,
        (start, end): (u64, u64),
        weight: u64,
        snapshot: &Snapshot,
    ) {
        self.builder.count(AccountKind::LiveSnapshots as u32, 1);
        self.builder
            .count(AccountKind::SnapshotChanged as u32, snapshot.changed);
        let read = u64::try_from(snapshot.waiting.len()).unwrap_or(u64::MAX);
        self.builder.count(
            AccountKind::LiveRead as u32,
            read.saturating_add(snapshot.changed),
        );
        if !snapshot.changed_threads.is_empty() {
            let threads = snapshot
                .changed_threads
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            self.snapshot_noted(start, &format!("threads changed while read: {threads}"));
        }
        self.tasks(pid, (start, end), weight, snapshot);
    }

    fn tasks(&mut self, pid: Pid, (start, end): (u64, u64), weight: u64, snapshot: &Snapshot) {
        self.builder.count(AccountKind::Snapshots as u32, 1);
        for note in &snapshot.notes {
            self.snapshot_noted(start, note);
        }

        if let Some(first) = snapshot.problems.first() {
            let more = snapshot.problems.len() - 1;
            let text = match more {
                0 => first.clone(),
                _ => format!("{first}, and {more} more"),
            };

            self.snapshot_failed(start, &text);
            let more = u64::try_from(more).unwrap_or(u64::MAX);
            self.builder
                .count(AccountKind::SnapshotFailures as u32, more);
        }

        let time = start.cast_signed();
        self.claim(pid, (time, end.cast_signed()), snapshot);

        let since = time.saturating_sub(weight.cast_signed());
        for (tid, labels) in &snapshot.thread_labels {
            let thread = self.thread(pid, Tid::new(*tid), time);
            for (key, value) in labels {
                let site = self
                    .builder
                    .site(key, "", 0, NONE, microscope_probes::abi::SITE_LABEL);
                let value = self.builder.string(value);
                self.builder.zone(
                    thread,
                    Zone {
                        start: since.into(),
                        end: time.into(),
                        site: site.into(),
                        flags: 0.into(),
                        value: value.into(),
                        reserved: 0.into(),
                    },
                );
            }
        }

        for task in &snapshot.waiting {
            self.frames.clear();

            for frame in &task.frames {
                let id = match frame {
                    WaitFrame::Code { address, role } => self.code_frame(pid, *address, *role),
                    WaitFrame::Awaited(text) => self.builder.awaited(text),
                    WaitFrame::Interpreted(frame) => self.builder.interpreted(&frame.place()),
                    WaitFrame::Truncated(reason) => self.builder.truncation(*reason, NONE),
                };

                self.frames.push(id);
            }

            let stack = self.builder.stack(&self.frames);
            let row = self.builder.task(task.noun, task.number, time);
            if task.labels.is_some() {
                self.builder
                    .describe_task(row, NONE, task.labels.as_deref());
            }

            self.builder
                .task_wait(row, time, weight, stack, &task.state);
        }
    }

    fn claim(&mut self, pid: Pid, (start, end): (i64, i64), snapshot: &Snapshot) {
        let mut tasks = HashMap::default();

        for task in &snapshot.located {
            let row = self.builder.task(task.noun, task.number, start);
            if task.labels.is_some() {
                self.builder
                    .describe_task(row, NONE, task.labels.as_deref());
            }

            tasks.insert(task.object, row);
        }

        if self.located.len() == LOCATED_KEPT {
            self.located.pop_front();
        }

        self.located.push_back(Located { start, end, tasks });
        self.tasks_of = Some(pid);
        let mut claimed = 0;
        let mut waiting = Vec::new();

        for (thread, at, object) in std::mem::take(&mut self.unclaimed) {
            if at >= start {
                waiting.push((thread, at, object));
                continue;
            }

            let before = self.located.iter().rev().find(|located| located.end <= at);
            let after = self.located.iter().find(|located| located.start > at);
            if let (Some(before), Some(after)) = (before, after)
                && let Some(&task) = before.tasks.get(&object)
                && after.tasks.get(&object) == Some(&task)
            {
                claimed += self.builder.claim(thread, at, task);
            }
        }

        self.unclaimed = waiting;
        self.builder.count(AccountKind::TaskSamples as u32, claimed);
    }

    pub fn code_for_read(
        &mut self,
        pid: Pid,
        watermark: impl Fn() -> u64,
        mut drain: impl FnMut(&mut perf::Blocks),
    ) -> Vec<super::tasks::MappedCode> {
        for _ in 0..READ_DRAINS {
            let watermark = watermark();
            if self.processed_to.saturating_add(READ_SLACK) >= watermark {
                break;
            }
            self.ingest_drained(&mut drain, Some(watermark));
        }
        self.mapped_code(pid)
    }

    pub fn mapped_code(&self, pid: Pid) -> Vec<super::tasks::MappedCode> {
        self.processes.get(&pid).map_or_else(Vec::new, |process| {
            process
                .mapped
                .iter()
                .map(|mapped| super::tasks::MappedCode {
                    start: mapped.start,
                    end: mapped.end,
                    image: mapped.loaded.image,
                    bias: mapped.loaded.load_bias,
                    generated: self
                        .images
                        .get(mapped.image)
                        .is_some_and(|image| image.generated),
                })
                .collect()
        })
    }

    pub fn modules_of(&self, pid: Pid) -> Vec<(LoadedModule, DebugInfo)> {
        self.processes
            .get(&pid)
            .map_or_else(Vec::new, |process| modules_in(process, &self.images))
    }

    pub fn snapshot_noted(&mut self, time: u64, why: &str) {
        record!("record: {why}");
        self.builder
            .marker(time.cast_signed(), MarkerKind::TaskSnapshot, why);
    }

    pub fn snapshot_failed(&mut self, time: u64, why: &str) {
        record!("record: {why}");
        self.builder.count(AccountKind::SnapshotFailures as u32, 1);
        self.builder
            .marker(time.cast_signed(), MarkerKind::TaskSnapshot, why);
    }

    fn code_frame(&mut self, pid: Pid, address: u64, role: u8) -> u32 {
        let owner = self.processes.get(&pid).and_then(|process| {
            process
                .mapped
                .iter()
                .find(|mapped| mapped.start <= address && address < mapped.end)
                .copied()
        });
        let owner = owner.filter(|owner| self.names(owner, address));
        let (module, address, role) = owner.map_or((NONE, address, role), |owner| {
            (
                image_of(&self.images, owner.image).module,
                owner
                    .loaded
                    .load_bias
                    .wrapping_unload(crate::VirtualAddress::new(address))
                    .get(),
                role,
            )
        });
        self.builder.frame(FrameKind::Native, module, address, role)
    }

    fn names(&self, owner: &Mapped, address: u64) -> bool {
        let image = image_of(&self.images, owner.image);
        !image.anonymous
            || image
                .info
                .as_ref()
                .is_some_and(|info| info.image.symbolize(ImageAddress::new(address)).is_some())
    }

    pub fn set_up(&mut self) {
        let spent = process_cpu().saturating_sub(self.began);
        self.setup.get_or_insert(spent);
    }

    pub const fn loading(&self) -> std::time::Duration {
        self.loading
    }

    pub const fn processing(&self) -> std::time::Duration {
        self.ingesting.saturating_add(self.collection)
    }

    pub const fn samples_recorded(&self) -> u64 {
        self.samples_recorded
    }

    pub const fn collection_cpu(&mut self, total: std::time::Duration) {
        self.collection = total;
    }

    fn own_cpu(&self) -> std::time::Duration {
        thread_cpu() + crate::pool::cpu().saturating_sub(self.pool_began)
    }

    pub fn symbols_later(&mut self) {
        self.symbols_later = true;
        self.builder.setting("symbols", "later");
    }

    pub const fn defer_debug_information(&mut self) {
        self.debug_loading = DebugLoading::AfterCollection;
    }

    fn enrich(&mut self) {
        if !self.images.iter().any(|image| image.deferred.is_some()) {
            return;
        }
        let _span = crate::span!("record enrich");
        let began = self.own_cpu();

        // Group unsymbolized native frames by module so each deferred module
        // parses only the DWARF CUs covering its sampled PCs.
        let mut module_frames: BTreeMap<u32, Vec<(u32, u64)>> = BTreeMap::new();
        for (index, frame) in self.builder.frames().iter().enumerate() {
            if frame.kind != FrameKind::Native as u8 || frame.module.get() == NONE {
                continue;
            }
            let Ok(frame_id) = u32::try_from(index) else {
                break;
            };
            if self.builder.symbolized(frame_id) {
                continue;
            }
            module_frames
                .entry(frame.module.get())
                .or_default()
                .push((frame_id, frame.address.get()));
        }

        for image in &mut self.images {
            let Some(DeferredImage {
                digest,
                build_id,
                file,
            }) = image.deferred.take()
            else {
                continue;
            };
            let Some(frames) = module_frames.get(&image.module) else {
                continue;
            };
            let Some(info) = &image.info else { continue };
            let path = info.image.path().to_string_lossy().into_owned();
            let pcs: Vec<ImageAddress> = frames
                .iter()
                .map(|&(_, addr)| ImageAddress::new(addr))
                .collect();
            let result = file.map_or_else(
                || {
                    super::symbols::symbolize_located(
                        &path,
                        build_id.as_deref(),
                        digest,
                        &pcs,
                        Some(&info.image),
                        &self.search,
                    )
                    .map(|(_, symbolized)| symbolized)
                },
                |(opened, len)| {
                    crate::debug_info::symbolize_module_file(
                        info.image.path(),
                        &opened,
                        len,
                        digest,
                        &pcs,
                        Some(&info.image),
                        &self.search,
                    )
                    .map_err(|error| error.to_string())
                },
            );
            match result {
                Ok(symbolized) => {
                    if let Some(reason) = symbolized.incomplete {
                        self.builder.setting(
                            &format!("debug information {path}"),
                            &format!("incomplete: {reason}"),
                        );
                    }
                    for &(frame_id, address) in frames {
                        let Some(lines) = symbolized.lines.get(&ImageAddress::new(address)) else {
                            continue;
                        };
                        if lines.is_empty() {
                            continue;
                        }
                        let inputs: Vec<LineInput<'_>> = lines.iter().map(line_input).collect();
                        self.builder.symbolize(frame_id, image.module, &inputs);
                    }
                }
                Err(why) => self.builder.setting(
                    &format!("debug information {path}"),
                    &format!("final metadata unavailable: {why}; keeping collection symbols"),
                ),
            }
        }
        let used = self.own_cpu().saturating_sub(began);
        self.loading += used;
        self.builder.setting(
            "final debug enrichment cpu ns",
            &used.as_nanos().to_string(),
        );
    }

    /// Drains any `jitdump` / `perf-<pid>.map` records flushed at process exit
    /// (for example buffered `FILE*` writes in JSC/Bun) and symbolizes any
    /// remaining unsymbolized native frames that fall inside JIT functions.
    fn symbolize_jit_late(&mut self) {
        for (&pid, process) in &mut self.processes {
            if process.jit.has_state() {
                process.jit.drain_after_exit(pid.get());
            }
        }
        for (pid, jit) in &mut self.exited_jit {
            jit.drain_after_exit(pid.get());
        }

        let frames: Vec<(u32, u64)> = self
            .builder
            .frames()
            .iter()
            .enumerate()
            .filter_map(|(index, frame)| {
                let idx = u32::try_from(index).ok()?;
                if frame.kind != FrameKind::Native as u8
                    || frame.module.get() != NONE
                    || self.builder.symbolized(idx)
                {
                    return None;
                }
                Some((idx, frame.address.get()))
            })
            .collect();
        if frames.is_empty() {
            return;
        }

        for (frame, address) in frames {
            let mut matched: Option<(&str, Option<(&str, u32)>)> = None;
            let mut ambiguous = false;
            for jit in self
                .processes
                .values()
                .map(|process| &process.jit)
                .chain(self.exited_jit.iter().map(|(_, jit)| jit))
            {
                if let Some(hit) = jit.lookup(address) {
                    if let Some((prev_name, _)) = matched {
                        if prev_name != hit.0 {
                            ambiguous = true;
                            break;
                        }
                    } else {
                        matched = Some(hit);
                    }
                }
            }
            if ambiguous {
                continue;
            }
            let Some((function, location)) = matched else {
                continue;
            };
            let (file, line) = match location {
                Some((file, line)) => (Some(file.to_owned()), line),
                None => (None, 0),
            };
            let function = function.to_owned();
            let role = role_number(crate::debug_info::perf_map::role(&function));
            self.builder.symbolize(
                frame,
                NONE,
                &[LineInput {
                    function: &function,
                    file: file.as_deref(),
                    line,
                    column: 0,
                    declared: None,
                    role,
                }],
            );
        }
    }

    fn symbolize_new(&mut self) {
        let start = self.start_time().unwrap_or(0);
        self.builder.setting("start", &start.to_string());

        let end = self.latest.max(self.gaps_end).max(start);
        self.builder.setting("end", &end.to_string());

        let images: BTreeMap<u32, usize> = self
            .images
            .iter()
            .enumerate()
            .filter(|(_, image)| {
                image.anonymous || (!self.symbols_later && image.deferred.is_none())
            })
            .map(|(index, image)| (image.module, index))
            .collect();
        if images.is_empty() {
            return;
        }

        let _span = crate::span!("record symbolize");
        let frames: Vec<(u32, u32, u64)> = self
            .builder
            .frames()
            .iter()
            .enumerate()
            .filter(|(index, frame)| {
                frame.kind == FrameKind::Native as u8
                    && frame.module.get() != NONE
                    && !self
                        .builder
                        .symbolized(u32::try_from(*index).unwrap_or(u32::MAX))
            })
            .map(|(index, frame)| {
                (
                    u32::try_from(index).unwrap_or(u32::MAX),
                    frame.module.get(),
                    frame.address.get(),
                )
            })
            .collect();

        for (frame, module, address) in frames {
            let Some(info) = images
                .get(&module)
                .and_then(|&image| image_of(&self.images, image).info.as_ref())
            else {
                continue;
            };

            let lines = symbolize(&info.image, ImageAddress::new(address));
            let inputs: Vec<LineInput<'_>> = lines.iter().map(line_input).collect();
            self.builder.symbolize(frame, module, &inputs);
        }
    }
}

fn began_by(pid: u32, time: i64) -> bool {
    use nix::time::{ClockId, clock_gettime};

    let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
        return false;
    };
    let ticks = stat
        .rfind(')')
        .and_then(|end| stat.get(end + 1..))
        .and_then(|rest| rest.split_whitespace().nth(19))
        .and_then(|ticks| ticks.parse::<i128>().ok());
    let per_second = nix::unistd::sysconf(nix::unistd::SysconfVar::CLK_TCK)
        .ok()
        .flatten()
        .map(i128::from)
        .filter(|ticks| *ticks > 0);
    let nanoseconds = |clock| {
        clock_gettime(clock)
            .ok()
            .map(|time| i128::from(time.tv_sec()) * 1_000_000_000 + i128::from(time.tv_nsec()))
    };
    let (Some(ticks), Some(per_second), Some(boot), Some(monotonic)) = (
        ticks,
        per_second,
        nanoseconds(ClockId::CLOCK_BOOTTIME),
        nanoseconds(ClockId::CLOCK_MONOTONIC),
    ) else {
        return false;
    };

    let began = ticks * 1_000_000_000 / per_second - (boot - monotonic);
    began <= i128::from(time)
}

pub use microscope_debuginfo::symbolize_line::{OwnedLine, symbolize_lines as symbolize};

pub fn line_input(line: &OwnedLine) -> LineInput<'_> {
    LineInput {
        function: line.function(),
        file: line.file(),
        line: line.line(),
        column: line.column(),
        declared: line.declared(),
        role: crate::capture::records::role_number(line.role()),
    }
}
#[cfg(test)]
use microscope_debuginfo::symbolize_line::{is_anonymous_callable, qualify_anonymous_callable};

pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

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

pub use crate::backend::perf::sys::{process_cpu, thread_cpu};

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
mod tests {
    use super::*;

    #[test]
    fn command_is_read_from_argv_at_a_comm_or_fork_before_any_sample() {
        let pid = Pid::new(std::process::id());
        let expected = std::fs::read(format!("/proc/{pid}/cmdline"))
            .unwrap()
            .split(|byte| *byte == 0)
            .filter(|argument| !argument.is_empty())
            .map(String::from_utf8_lossy)
            .collect::<Vec<_>>()
            .join(" ");
        let time = super::super::session::monotonic();
        let records = [
            decode::Record::Comm {
                pid,
                tid: pid.leader(),
                name: b"test runner",
                exec: true,
                time,
            },
            decode::Record::Fork {
                pid,
                ppid: Pid::new(1),
                tid: pid.leader(),
                ptid: Tid::new(1),
                time,
            },
        ];

        for record in records {
            let mut processor = Processor::new(DebugFileSearch::default(), 64);
            processor.process(record);
            let profile = super::super::Profile::from_capture(processor.finish());
            assert_eq!(profile.command(0), Some(expected.as_str()));
            assert_eq!(
                profile.command_identity(0),
                Some(super::super::CommandIdentity::Argv(&expected))
            );
        }
    }

    #[test]
    fn command_from_before_exec_is_not_kept_when_the_new_program_is_gone() {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let pid = Pid::new(u32::MAX);
        let process = processor.builder.process(pid, 1_000);
        processor
            .builder
            .setting(&super::super::command_setting(process), "old program --old");
        processor.builder.setting(
            &super::super::arguments_setting(process),
            r#"["old program","--old"]"#,
        );
        processor.process(decode::Record::Comm {
            pid,
            tid: pid.leader(),
            name: b"new program",
            exec: true,
            time: 2_000,
        });
        let profile = super::super::Profile::from_capture(processor.finish());
        assert_eq!(profile.command(process), None);
        assert_eq!(profile.inspect().processes[process as usize].command, None);
        let read = super::super::Profile::from_bytes(&profile.to_bytes().unwrap())
            .unwrap()
            .profile;
        assert_eq!(
            read.command_identity(process),
            Some(super::super::CommandIdentity::Comm("new program"))
        );
    }

    #[test]
    fn command_identity_uses_only_the_process_or_leader_comm() {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let pid = Pid::new(u32::MAX);
        processor.process(decode::Record::Comm {
            pid,
            tid: Tid::new(123),
            name: b"worker role",
            exec: false,
            time: 1_000,
        });
        let worker_only = super::super::Profile::from_capture(processor.snapshot());
        assert_eq!(worker_only.command_identity(0), None);

        processor.process(decode::Record::Comm {
            pid,
            tid: pid.leader(),
            name: b"truncated-comm-",
            exec: false,
            time: 2_000,
        });
        let profile = super::super::Profile::from_capture(processor.finish());
        let read = super::super::Profile::from_bytes(&profile.to_bytes().unwrap())
            .unwrap()
            .profile;
        assert_eq!(read.command(0), None);
        assert_eq!(
            read.command_identity(0),
            Some(super::super::CommandIdentity::Comm("truncated-comm-"))
        );
        assert_eq!(read.command_identity(1), None);
    }

    #[test]
    fn command_identity_of_a_fork_without_exec_uses_the_inherited_leader_comm() {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let parent = Pid::new(u32::MAX - 1);
        let child = Pid::new(u32::MAX);
        processor.process(decode::Record::Comm {
            pid: parent,
            tid: parent.leader(),
            name: b"parent name",
            exec: true,
            time: 1_000,
        });
        processor.process(decode::Record::Fork {
            pid: child,
            ppid: parent,
            tid: child.leader(),
            ptid: parent.leader(),
            time: 2_000,
        });
        let profile = super::super::Profile::from_capture(processor.finish());
        assert_eq!(profile.command(1), None);
        assert_eq!(
            profile.command_identity(1),
            Some(super::super::CommandIdentity::Comm("parent name"))
        );
    }

    #[test]
    fn command_is_refreshed_at_the_first_sample_only() {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let pid = Pid::new(std::process::id());
        let time = super::super::session::monotonic();
        processor.process(decode::Record::Comm {
            pid,
            tid: pid.leader(),
            name: b"test runner",
            exec: true,
            time,
        });
        processor.builder.setting("command 0", "earlier argv");

        let mut bytes = 9_u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&0_u16.to_le_bytes());
        bytes.extend_from_slice(&72_u16.to_le_bytes());
        for word in [0, u64::from(pid.get()) * 0x1_0000_0001, time, 0, 1, 0, 0, 0] {
            bytes.extend_from_slice(&word.to_le_bytes());
        }
        processor.process(decode::next(&bytes).unwrap().unwrap().0);
        let profile = super::super::Profile::from_capture(processor.snapshot());
        assert!(profile.command(0).is_some());
        assert_ne!(profile.command(0), Some("earlier argv"));

        processor.builder.setting("command 0", "later argv");
        processor.process(decode::next(&bytes).unwrap().unwrap().0);
        let profile = super::super::Profile::from_capture(processor.finish());
        assert_eq!(profile.command(0), Some("later argv"));
    }

    #[test]
    fn the_recorder_cpu_counts_the_loaders_and_every_other_thread() {
        let processor = Processor::new(DebugFileSearch::default(), 64);
        let burn = |_| {
            let began = thread_cpu();
            while thread_cpu().saturating_sub(began) < std::time::Duration::from_millis(30) {}
        };
        crate::pool::install(|| (0..4).into_par_iter().for_each(burn)).expect("the pool");
        std::thread::spawn(move || burn(0))
            .join()
            .expect("the thread");

        let profile = super::super::Profile::from_capture(processor.finish());
        let (used, _) = profile.recorder_cpu();
        assert!(used >= 140_000_000, "{used} ns");
    }

    fn mapping(step: u32, start: usize, pages: usize, image: u32) -> Mapped {
        Mapped {
            start: start as u64 * 4096,
            end: (start + pages) as u64 * 4096,
            image: image as usize,
            loaded: LoadedModule {
                id: ModuleId::new(step),
                image: ModuleImageId::new(image),
                load_bias: LoadBias::new(u64::from(step) * 0x1000),
                window: None,
            },
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

        /// After any mappings, each page is in the module of the last
        /// mapping that covered it, in a piece of the same image and bias;
        /// the pieces are apart, none empty; and a mapping keeps the order
        /// of the pieces it leaves, which a copy's place first relies on.
        #[test]
        fn a_mapping_leaves_each_page_to_the_last_that_covered_it(
            steps in proptest::collection::vec((0..48_usize, 1..20_usize, 0..3_u32), 1..16),
        ) {
            use proptest::prelude::*;
            let mut mapped: Vec<Mapped> = Vec::new();
            let mut last: Vec<Option<u32>> = vec![None; 48];

            for (step, &(start, pages, image)) in (0..).zip(&steps) {
                let end = (start + pages).min(48);
                let before: Vec<u32> = mapped.iter().map(|piece| piece.loaded.id.get()).collect();
                uncover(&mut mapped, start as u64 * 4096, end as u64 * 4096);

                let mut after: Vec<u32> = mapped.iter().map(|piece| piece.loaded.id.get()).collect();
                after.dedup();
                let mut order = before.iter();
                prop_assert!(after.iter().all(|id| order.any(|earlier| earlier == id)), "{:?} then {:?}", before, after);

                mapped.push(mapping(step, start, end - start, image));
                for page in &mut last[start..end] {
                    *page = Some(step);
                }
            }

            prop_assert!(mapped.iter().all(|piece| piece.start < piece.end));

            for (page, last) in last.iter().enumerate() {
                let address = page as u64 * 4096;
                let holding: Vec<&Mapped> = mapped
                    .iter()
                    .filter(|piece| piece.start <= address && address < piece.end)
                    .collect();
                let expected = last.map(|step| {
                    let piece = mapping(step, 0, 1, steps[step as usize].2);
                    (piece.image, piece.loaded)
                });
                prop_assert!(holding.len() <= 1, "page {} is in {:?}", page, holding);
                prop_assert_eq!(holding.first().map(|piece| (piece.image, piece.loaded)), expected, "page {}", page);
            }
        }
    }

    #[test]
    fn task_snapshot_notes_are_kept_without_counting_as_failures() {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let pid = Pid::new(7);
        processor.task_snapshot(
            pid,
            (1_000, 1_100),
            100,
            &Snapshot {
                notes: vec!["first note".to_owned(), "second note".to_owned()],
                ..Snapshot::default()
            },
        );
        processor.live_task_snapshot(
            pid,
            (2_000, 2_100),
            100,
            &Snapshot {
                notes: vec!["live note".to_owned()],
                problems: vec!["read failed".to_owned()],
                ..Snapshot::default()
            },
        );
        let profile = super::super::Profile::from_capture(processor.finish());
        let profile = super::super::Profile::from_bytes(&profile.to_bytes().unwrap())
            .unwrap()
            .profile;
        assert_eq!(profile.task_snapshots(), (2, 100, 1));
        assert_eq!(
            profile.task_snapshot_problems(),
            [
                (1_000, "first note".to_owned()),
                (1_000, "second note".to_owned()),
                (2_000, "live note".to_owned()),
                (2_000, "read failed".to_owned()),
            ]
        );
    }

    #[test]
    fn changed_threads_keep_their_time_and_ids_without_counting_as_failures() {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let pid = Pid::new(7);
        processor.live_task_snapshot(
            pid,
            (1_000, 1_100),
            100,
            &Snapshot {
                changed: 3,
                changed_threads: vec![12, 34],
                ..Snapshot::default()
            },
        );
        processor.live_task_snapshot(pid, (2_000, 2_100), 100, &Snapshot::default());
        processor.live_task_snapshot(
            pid,
            (3_000, 3_100),
            100,
            &Snapshot {
                changed: 1,
                changed_threads: vec![56],
                problems: vec!["first problem".to_owned(), "second problem".to_owned()],
                ..Snapshot::default()
            },
        );
        let profile = super::super::Profile::from_capture(processor.finish());
        let profile = super::super::Profile::from_bytes(&profile.to_bytes().unwrap())
            .unwrap()
            .profile;
        assert_eq!(profile.live_snapshots(), (3, 4, 4));
        assert_eq!(profile.task_snapshots(), (3, 0, 2));
        assert_eq!(
            profile.task_snapshot_problems(),
            [
                (1_000, "threads changed while read: 12, 34".to_owned()),
                (3_000, "threads changed while read: 56".to_owned()),
                (3_000, "first problem, and 1 more".to_owned()),
            ]
        );
    }

    #[test]
    fn a_thread_whose_return_was_dropped_has_no_interval() {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let (exited, napper, living, sleeper) =
            (Pid::new(100), Tid::new(101), Pid::new(200), Tid::new(201));
        for record in [
            decode::Record::Fork {
                pid: exited,
                ppid: Pid::new(1),
                tid: exited.leader(),
                ptid: Tid::new(1),
                time: 1_000,
            },
            decode::Record::Fork {
                pid: exited,
                ppid: exited,
                tid: napper,
                ptid: exited.leader(),
                time: 2_000,
            },
            decode::Record::Fork {
                pid: living,
                ppid: Pid::new(1),
                tid: living.leader(),
                ptid: Tid::new(1),
                time: 2_000,
            },
            decode::Record::Fork {
                pid: living,
                ppid: living,
                tid: sleeper,
                ptid: living.leader(),
                time: 2_000,
            },
            decode::Record::Switch {
                pid: exited,
                tid: napper,
                out: true,
                preempted: false,
                time: 3_000,
            },
            decode::Record::Switch {
                pid: living,
                tid: sleeper,
                out: true,
                preempted: false,
                time: 4_000,
            },
            decode::Record::Exit {
                pid: exited,
                tid: exited.leader(),
                time: 9_000,
            },
        ] {
            processor.process(record);
        }

        processor.exited(exited);
        let profile = super::super::Profile::from_capture(processor.finish());

        let intervals: Vec<_> = profile
            .off_cpu()
            .iter()
            .map(|interval| (interval.tid, interval.time, interval.duration))
            .collect();
        assert_eq!(intervals, [(sleeper.get(), 4_000, 5_000)]);
    }

    #[test]
    fn a_mapping_over_part_of_a_module_leaves_the_rest_of_it() {
        use object::{Object, ObjectSegment};
        use std::os::unix::fs::MetadataExt;

        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/libcrash.so")
            .canonicalize()
            .expect("run `just build-test-programs`");
        let data = std::fs::read(&path).expect("read the library");
        let file = object::File::parse(data.as_slice()).expect("an ELF file");
        let (offset, size) = file
            .segments()
            .find(|segment| {
                matches!(
                    segment.flags(),
                    object::SegmentFlags::Elf { p_flags } if p_flags & object::elf::PF_X != 0
                )
            })
            .map(|segment| segment.file_range())
            .expect("an executable segment");
        let (offset, length) = (offset & !0xfff, (size + 0x2fff) & !0xfff);
        let start = 0x7f00_0000_0000 + offset;
        let pid = Pid::new(7);
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let inode = std::fs::metadata(&path).expect("the library's inode").ino();
        let path = path.as_os_str().as_encoded_bytes().to_vec();

        processor.process(decode::Record::Mmap(decode::Mmap {
            pid,
            start,
            length,
            file_offset: offset,
            inode: Some(inode),
            executable: true,
            path: &path,
            time: 1_000,
        }));
        let module = processor.processes[&pid].mapped.clone();
        assert_eq!(module.len(), 1, "{module:?}");
        let modules = processor.processes[&pid].mappings;

        let jit = |time| decode::Mmap {
            pid,
            start: 0x7e00_0000_0000,
            length: 0x1000,
            file_offset: 0,
            inode: None,
            executable: true,
            path: b"//anon",
            time,
        };
        processor.process(decode::Record::Mmap(jit(1_100)));
        let object = crate::debug_info::gdb_jit::test_image(0x7e00_0000_0000, 64);
        processor.jit_object_module(
            pid,
            1_200,
            &JitCode {
                start: 0x7e00_0000_0000,
                end: 0x7e00_0000_0040,
                path: "[jit]".to_owned(),
                bytes: object.into(),
            },
        );
        processor.process(decode::Record::Mmap(jit(1_300)));
        assert_eq!(processor.processes[&pid].mappings, modules);

        processor.process(decode::Record::Mmap(decode::Mmap {
            pid,
            start: start + 0x1000,
            length: 0x1000,
            file_offset: 0,
            inode: None,
            executable: false,
            path: b"//anon",
            time: 2_000,
        }));
        assert_ne!(processor.processes[&pid].mappings, modules);
        let pieces = processor.processes[&pid]
            .mapped
            .iter()
            .filter(|mapped| mapped.start >= 0x7f00_0000_0000)
            .map(|mapped| (mapped.start, mapped.end, mapped.image, mapped.loaded))
            .collect::<Vec<_>>();
        let (image, loaded) = (module[0].image, module[0].loaded);
        assert_eq!(
            pieces,
            [
                (start, start + 0x1000, image, loaded),
                (start + 0x2000, start + length, image, loaded),
            ]
        );
    }

    #[test]
    fn code_a_live_read_found_in_no_mapping_is_mapped() {
        use std::io::BufRead as _;

        struct Killed(std::process::Child);
        impl Drop for Killed {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let node = std::path::Path::new(
            &std::env::var_os("MICROSCOPE_NODE").expect("MICROSCOPE_NODE; run in the dev shell"),
        )
        .join("26/node");
        let mut child = Killed(
            std::process::Command::new(node)
                .args([
                    "-e",
                    "process.stdout.write('ready\\n'); \
                     Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 60000)",
                ])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("run node"),
        );
        let stdout = child.0.stdout.take().expect("its output");
        let (sent, ready) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let line = std::io::BufReader::new(stdout).lines().next();
            let _ = sent.send(line);
        });
        let line = ready
            .recv_timeout(std::time::Duration::from_secs(30))
            .expect("node says it is ready");
        assert_eq!(line.map(Result::ok), Some(Some("ready".to_owned())));
        let pid = Pid::new(child.0.id());

        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let mappings = perf::mappings(pid.get()).expect("node's mappings");
        let mut anonymous = Vec::new();
        for mapping in &mappings {
            let mmap = decode::Mmap {
                pid,
                start: mapping.start,
                length: mapping.end - mapping.start,
                file_offset: mapping.file_offset,
                inode: Some(mapping.inode),
                executable: mapping.executable,
                path: &mapping.path,
                time: 1_000,
            };
            if perf::jit::is_anonymous_code(&mmap) {
                anonymous.push(mapping.start..mapping.end);
            } else {
                processor.mmap(&mmap);
            }
        }
        let code = anonymous
            .iter()
            .max_by_key(|range| range.end - range.start)
            .expect("V8 maps anonymous code")
            .start
            + 0x10;
        let covers = |processor: &Processor| {
            processor
                .mapped_code(pid)
                .iter()
                .any(|piece| piece.start <= code && code < piece.end)
        };
        assert!(!covers(&processor), "mapped before any read found it");

        processor.map_live_code(pid, 2_000, &[code]);
        processor.ingest(&[], Some(1_999));
        assert!(
            !covers(&processor),
            "mapped before every record before the read was processed"
        );
        processor.ingest(&[], Some(2_000));
        assert!(
            covers(&processor),
            "a live read's frame at {code:#x} is still in no mapping"
        );
    }

    #[test]
    fn a_module_whose_mapping_record_was_lost_is_found_in_the_process() {
        use std::io::{BufRead as _, Write as _};

        let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/probes")
            .canonicalize()
            .expect("run `just build-test-programs`");
        let mut child = std::process::Command::new(&program)
            .arg("defines")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("the program");
        let pid = Pid::new(child.id());

        let mut names = child.stdin.take().expect("its input");
        let mut lines = std::io::BufReader::new(child.stdout.take().expect("its output")).lines();
        writeln!(names, "ready").expect("name a site");
        lines.next().expect("a site").expect("its line");
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let comm = |time| decode::Record::Comm {
            pid,
            tid: Tid::new(pid.get()),
            name: b"probes",
            exec: false,
            time,
        };

        processor.process(comm(1_000));
        processor.process(decode::Record::Lost {
            count: 1,
            time: 2_000,
        });
        processor.process(comm(3_000));
        let early = processor.found_probes(pid).found.len();

        processor.ingest(&[], None);
        let found = processor.found_probes(pid).found;
        let mapped = processor.processes[&pid].mapped.len();

        processor.process(decode::Record::Lost {
            count: 1,
            time: super::super::session::monotonic(),
        });
        processor.ingest(&[], None);
        let again = (
            processor.found_probes(pid).found.len(),
            processor.processes[&pid].mapped.len(),
        );

        drop(names);
        child.wait().expect("its exit");
        assert_eq!(early, 0, "mapped before the records before the read");
        assert_eq!(
            found
                .iter()
                .map(|found| std::path::Path::new(&*found.path))
                .collect::<Vec<_>>(),
            [program.as_path()]
        );
        assert!(mapped > 0);
        assert_eq!(again, (0, mapped), "a known mapping was mapped again");
    }

    #[test]
    fn a_perf_maps_module_reads_the_map_again_for_code_it_does_not_name() {
        #[repr(align(64))]
        struct Code([u8; 64]);
        static CODE: Code = Code([0xcc; 64]);
        struct Removed(String);
        impl Drop for Removed {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let own = std::process::id();
        let (pid, tid) = (Pid::new(own), Tid::new(own));
        let start = CODE.0.as_ptr() as u64;
        let path = format!("/tmp/perf-{own}.map");
        std::fs::write(&path, format!("{start:x} 10 a\n")).expect("write the map");
        let _removed = Removed(path.clone());

        let sample = |address: u64, time: u64| sample_record(own, address, time);

        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let now = super::super::session::monotonic();
        processor.process(decode::Record::Fork {
            pid,
            ppid: Pid::new(1),
            tid,
            ptid: Tid::new(1),
            time: now,
        });
        let anonymous = perf::Mapped {
            start,
            end: start + 64,
            file_offset: 0,
            inode: 0,
            executable: true,
            writable: false,
            path: b"//anon".to_vec(),
        };
        let mut records = mmap_record(own, &anonymous, now + 1);
        records.extend(sample(start + 8, now + 2));
        processor.ingest(&records, None);

        let mut map = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open the map");
        std::io::Write::write_all(&mut map, format!("{:x} 10 b\n", start + 0x20).as_bytes())
            .expect("append to the map");
        let later = super::super::session::monotonic() + 1_000_000_000;
        processor.ingest(&sample(start + 0x28, later), None);

        let profile = super::super::Profile::from_capture(processor.finish());
        let leaves: Vec<Option<String>> = profile
            .stacks()
            .into_iter()
            .map(|stack| stack.functions.first().cloned())
            .collect();
        assert_eq!(leaves, [Some("a".to_owned()), Some("b".to_owned())]);
    }

    #[test]
    fn code_named_from_a_perf_map_after_the_run_keeps_its_role() {
        #[repr(align(64))]
        struct Code([u8; 128]);
        static CODE: Code = Code([0xcc; 128]);
        struct Removed(String);
        impl Drop for Removed {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }

        let own = std::process::id();
        let (pid, tid) = (Pid::new(own), Tid::new(own));
        let start = CODE.0.as_ptr() as u64;
        let path = format!("/tmp/perf-{own}.map");
        let map = format!("{start:x} 10 a\n{:x} 40 JS:^spin busy.js:1:1\n", start + 64);
        std::fs::write(&path, map).expect("write the map");
        let _removed = Removed(path);

        // Only the first half's mapping is recorded, as when V8 runs new code before its mmap
        // is read, so the second half is named from the map only once the run is over.
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let now = super::super::session::monotonic();
        processor.process(decode::Record::Fork {
            pid,
            ppid: Pid::new(1),
            tid,
            ptid: Tid::new(1),
            time: now,
        });
        let anonymous = perf::Mapped {
            start,
            end: start + 64,
            file_offset: 0,
            inode: 0,
            executable: true,
            writable: false,
            path: b"//anon".to_vec(),
        };
        let mut records = mmap_record(own, &anonymous, now + 1);
        records.extend(sample_record(own, start + 8, now + 2));
        records.extend(sample_record(own, start + 72, now + 3));
        processor.ingest(&records, None);

        let profile = super::super::Profile::from_capture(processor.finish());
        let keys = profile.keys(super::super::Granularity::Function);
        let roles: Vec<(String, CodeRole)> = (0..u32::try_from(keys.count()).expect("keys"))
            .filter(|&key| keys.name(key).starts_with("JS:"))
            .map(|key| (keys.name(key), keys.role(key)))
            .collect();
        assert_eq!(
            roles,
            [("JS:^spin busy.js:1:1".to_owned(), CodeRole::Interpreter)]
        );
    }

    /// A perf sample record of one frame at `address`.
    fn sample_record(pid: u32, address: u64, time: u64) -> Vec<u8> {
        let mut body = Vec::new();
        for word in [
            1,
            u64::from(pid) | (u64::from(pid) << 32),
            time,
            3,
            1_000,
            1,
        ] {
            body.extend_from_slice(&word.to_le_bytes());
        }
        for word in [address, 0, 0] {
            body.extend_from_slice(&word.to_le_bytes());
        }
        let mut record = 9_u32.to_le_bytes().to_vec();
        record.extend_from_slice(&0_u16.to_le_bytes());
        record.extend_from_slice(&u16::try_from(8 + body.len()).expect("small").to_le_bytes());
        record.extend_from_slice(&body);
        record
    }

    fn mmap_record(pid: u32, mapped: &perf::Mapped, time: u64) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend_from_slice(&pid.to_le_bytes());
        body.extend_from_slice(&pid.to_le_bytes());
        for word in [mapped.start, mapped.end - mapped.start, mapped.file_offset] {
            body.extend_from_slice(&word.to_le_bytes());
        }
        body.extend_from_slice(&[0; 8]);
        body.extend_from_slice(&mapped.inode.to_le_bytes());
        body.extend_from_slice(&[0; 8]);
        body.extend_from_slice(&5_u32.to_le_bytes());
        body.extend_from_slice(&2_u32.to_le_bytes());
        body.extend_from_slice(&mapped.path);
        body.resize(body.len().next_multiple_of(8) + 8, 0);
        for word in [u64::from(pid) | (u64::from(pid) << 32), time, 3, 1] {
            body.extend_from_slice(&word.to_le_bytes());
        }
        let mut record = 10_u32.to_le_bytes().to_vec();
        record.extend_from_slice(&0_u16.to_le_bytes());
        record.extend_from_slice(&u16::try_from(8 + body.len()).expect("small").to_le_bytes());
        record.extend_from_slice(&body);
        record
    }

    #[test]
    fn a_live_read_finds_code_mapped_before_it_whatever_the_drain_held_back() {
        const MS: u64 = 1_000_000;
        let own = std::process::id();
        let pid = Pid::new(own);
        let files: Vec<perf::Mapped> = perf::mappings(own)
            .expect("this process's mappings")
            .into_iter()
            .filter(|mapped| {
                mapped.executable
                    && mapped.path.starts_with(b"/")
                    && mapped.path.windows(3).any(|part| part == b".so")
            })
            .take(2)
            .collect();
        let [first, second] = files.as_slice() else {
            panic!("two executable file mappings: {files:?}");
        };
        let covers = |code: &[super::super::tasks::MappedCode], mapped: &perf::Mapped| {
            code.iter()
                .any(|piece| (piece.start..piece.end).contains(&mapped.start))
        };

        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.ingest(&mmap_record(own, first, 1_010 * MS), Some(1_000 * MS));
        assert!(
            !covers(&processor.mapped_code(pid), first),
            "the drain processed a record past its watermark"
        );

        let mut drained = 0;
        let code = processor.code_for_read(pid, || 1_001 * MS, |_| drained += 1);
        assert_eq!(drained, 0, "drained though nothing lagged");
        assert!(!covers(&code, first), "{code:?}");

        let code = processor.code_for_read(pid, || 1_050 * MS, |_| drained += 1);
        assert_eq!(drained, 1);
        assert!(covers(&code, first), "held back: {code:?}");

        let mut rings = mmap_record(own, second, 1_060 * MS);
        let code = processor.code_for_read(
            pid,
            || 1_100 * MS,
            |blocks| {
                blocks.filled.push(std::mem::take(&mut rings));
            },
        );
        assert!(covers(&code, second), "drained: {code:?}");

        let now = std::cell::Cell::new(2_000 * MS);
        let mut drained = 0;
        processor.code_for_read(
            pid,
            || {
                now.set(now.get() + 100 * MS);
                now.get()
            },
            |_| drained += 1,
        );
        assert_eq!(drained, READ_DRAINS);
    }

    impl Processor {
        fn ingest_after_probes(&mut self, batch: &[u8], watermark: u64) {
            let mut batch = batch.to_vec();
            self.ingest_drained_after_probes(
                |blocks| blocks.filled.push(std::mem::take(&mut batch)),
                watermark,
            );
        }
    }

    #[test]
    fn a_drain_finds_probes_then_stops_at_a_module_to_load() {
        use std::io::{BufRead as _, Write as _};
        const MS: u64 = 1_000_000;

        let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/probes")
            .canonicalize()
            .expect("run `just build-test-programs`");
        let mut child = std::process::Command::new(&program)
            .arg("defines")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("the program");
        let pid = Pid::new(child.id());
        let mut names = child.stdin.take().expect("its input");
        let mut lines = std::io::BufReader::new(child.stdout.take().expect("its output")).lines();
        writeln!(names, "ready").expect("name a site");
        lines.next().expect("a site").expect("its line");

        let code: Vec<perf::Mapped> = perf::mappings(pid.get())
            .expect("its mappings")
            .into_iter()
            .filter(|mapped| mapped.executable && mapped.path.starts_with(b"/"))
            .collect();
        let library = code
            .iter()
            .find(|mapped| mapped.path.windows(3).any(|part| part == b".so"))
            .expect("a library");
        let own = code
            .iter()
            .find(|mapped| mapped.path == program.as_os_str().as_encoded_bytes())
            .expect("the program's code");

        let mut batch = mmap_record(pid.get(), library, 1_000 * MS);
        batch.extend(mmap_record(pid.get(), own, 1_001 * MS));
        batch.extend(bare_sample(1_002 * MS));
        let mapped = |processor: &Processor| {
            let code = processor.mapped_code(pid);
            [library, own].map(|mapped| {
                code.iter()
                    .any(|piece| (piece.start..piece.end).contains(&mapped.start))
            })
        };

        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.ingest_after_probes(&batch, 2_000 * MS);
        let found = processor.found_probes(pid).found;
        assert_eq!(
            found
                .iter()
                .map(|found| std::path::Path::new(&*found.path))
                .collect::<Vec<_>>(),
            [program.as_path()]
        );
        assert_eq!(mapped(&processor), [false, false]);
        assert!(processor.images_pending() && processor.stopped_at_load());
        assert_eq!(processor.processed, 1_000 * MS - 1);
        assert_eq!(processor.processed_to, 1_000 * MS - 1);
        assert!(processor.snapshot().samples.is_empty());

        processor.load_stopped();
        assert!(processor.images_pending());
        processor.ingest_after_probes(&[], 2_000 * MS);
        assert_eq!(mapped(&processor), [true, false]);
        assert!(processor.stopped_at_load());
        assert_eq!(processor.processed, 1_001 * MS - 1);

        processor.load_stopped();
        assert!(!processor.images_pending());
        processor.ingest_after_probes(&[], 2_000 * MS);
        assert_eq!(mapped(&processor), [true, true]);
        assert!(!processor.stopped_at_load());
        assert_eq!(processor.processed, 2_000 * MS);
        assert_eq!(processor.snapshot().samples.len(), 1);
        assert!(processor.found_probes(pid).found.is_empty(), "found twice");

        let mut at_once = Processor::new(DebugFileSearch::default(), 64);
        at_once.ingest(&batch, Some(2_000 * MS));
        assert_eq!(mapped(&at_once), [true, true]);
        assert!(!at_once.images_pending() && !at_once.stopped_at_load());
        assert_eq!(at_once.found_probes(pid).found.len(), 1);
        assert_eq!(at_once.snapshot().samples.len(), 1);

        drop(names);
        child.wait().expect("its exit");
    }

    #[test]
    fn a_drain_finds_no_probes_ahead_of_an_exec() {
        const MS: u64 = 1_000_000;
        let program = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/probes")
            .canonicalize()
            .expect("run `just build-test-programs`");
        let mut child = std::process::Command::new(&program)
            .arg("defines")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("the program");
        let pid = Pid::new(child.id());
        let mut names = child.stdin.take().expect("its input");
        let mut lines = std::io::BufRead::lines(std::io::BufReader::new(
            child.stdout.take().expect("its output"),
        ));
        std::io::Write::write_all(&mut names, b"ready\n").expect("name a site");
        lines.next().expect("a site").expect("its line");
        let code: Vec<perf::Mapped> = perf::mappings(pid.get())
            .expect("its mappings")
            .into_iter()
            .filter(|mapped| mapped.executable && mapped.path.starts_with(b"/"))
            .collect();
        let library = code
            .iter()
            .find(|mapped| mapped.path.windows(3).any(|part| part == b".so"))
            .expect("a library");
        let own = code
            .iter()
            .find(|mapped| mapped.path == program.as_os_str().as_encoded_bytes())
            .expect("the program's code");

        let mut exec = vec![0; 64];
        exec[..4].copy_from_slice(&3_u32.to_le_bytes());
        exec[4..6].copy_from_slice(&0x2000_u16.to_le_bytes());
        exec[6..8].copy_from_slice(&64_u16.to_le_bytes());
        exec[8..12].copy_from_slice(&pid.get().to_le_bytes());
        exec[12..16].copy_from_slice(&pid.get().to_le_bytes());
        exec[16..23].copy_from_slice(b"probes\0");
        exec[40..48].copy_from_slice(&(1_001 * MS).to_le_bytes());

        let mut batch = mmap_record(pid.get(), library, 1_000 * MS);
        batch.extend(exec);
        batch.extend(mmap_record(pid.get(), own, 1_002 * MS));
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.ingest_after_probes(&batch, 2_000 * MS);
        let ahead = processor.found_probes(pid);

        while processor.stopped_at_load() {
            processor.load_stopped();
            processor.ingest_after_probes(&[], 2_000 * MS);
        }
        let after = processor.found_probes(pid);

        drop(names);
        child.wait().expect("its exit");
        assert!(ahead.found.is_empty() && !ahead.executed, "{ahead:?}");
        assert!(after.executed && after.skipped.is_empty(), "{after:?}");
        assert_eq!(after.found.len(), 1, "{after:?}");
    }

    fn recorded_stacks() -> Vec<u8> {
        let source = perf::Source::Clock {
            period: std::time::Duration::from_millis(1),
        };
        recorded("profile-stacks-gcc-o2-nofp", &["30000000"], source)
    }

    fn recorded(fixture: &str, arguments: &[&str], source: perf::Source) -> Vec<u8> {
        let options = perf::EventOptions {
            source,
            extra_sources: Vec::new(),
            stack_bytes: 16 * 1024,
            kernel: false,
            ring_pages: 256,
            switches: false,
        };
        let mut command = std::process::Command::new(test_program(fixture));
        command.args(arguments);
        let perf::Launched {
            events, exit, gate, ..
        } = perf::launch(
            command,
            &options,
            &perf::LaunchOptions::default(),
            |_, _| Ok(()),
        )
        .expect("launch the program");

        let status = events
            .read_while(|| {
                gate.open().expect("open the gate");
                exit.join()
            })
            .expect("the launch thread ends")
            .expect("the program exits");
        assert!(status.success(), "{status}");

        let mut records = Vec::new();
        events.drain(&mut records);
        records
    }

    fn test_program(fixture: &str) -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs")
            .join(fixture)
    }

    /// The fixture's unnamed leaf, found by decoding the call in
    /// `described_caller`, and the address of each of its instructions.
    fn undescribed_leaf(program: &std::path::Path) -> (u64, Vec<u64>) {
        use object::{Object as _, ObjectSection as _, ObjectSymbol as _};

        let data = std::fs::read(program).expect("read the fixture");
        let file = object::File::parse(data.as_slice()).expect("parse the fixture");
        let text = file.section_by_name(".text").expect("a .text section");
        let code = text.data().expect("the text's bytes");
        let decode = |address: u64| {
            let offset = usize::try_from(address - text.address()).expect("an offset");
            iced_x86::Decoder::with_ip(64, &code[offset..], address, iced_x86::DecoderOptions::NONE)
        };

        let caller = file
            .symbols()
            .find(|symbol| symbol.name() == Ok("described_caller"))
            .expect("described_caller");
        let leaf = decode(caller.address())
            .into_iter()
            .take_while(|instruction| instruction.ip() < caller.address() + caller.size())
            .find(|instruction| instruction.mnemonic() == iced_x86::Mnemonic::Call)
            .expect("described_caller calls the leaf")
            .near_branch_target();
        assert!(
            file.symbols().all(|symbol| symbol.address() != leaf),
            "the leaf has no symbol"
        );

        let mut instructions = Vec::new();
        for instruction in decode(leaf) {
            instructions.push(instruction.ip());
            if instruction.mnemonic() == iced_x86::Mnemonic::Ret {
                break;
            }
        }
        (leaf, instructions)
    }

    /// Samples undescribed code at every instruction, through a real perf
    /// breakpoint that takes one sample each time the instruction runs, so the
    /// test needs no clock and no particular vDSO.
    #[test]
    fn a_stack_in_code_with_no_symbol_or_unwind_information_goes_on_to_its_callers() {
        let program = test_program("profile-undescribed");
        let (leaf, instructions) = undescribed_leaf(&program);
        assert_eq!(instructions.len(), 6, "push, mov, lea, imul, pop, ret");
        let expected = format!("<unnamed profile-undescribed+{leaf:#x}>");

        for address in instructions {
            let source = perf::Source::Breakpoint { address, period: 1 };
            let mut processor = Processor::new(DebugFileSearch::default(), 64);
            processor.ingest(&recorded("profile-undescribed", &[], source), None);
            let stacks = super::super::Profile::from_capture(processor.finish()).stacks();

            let context = format!("at {address:#x}: {stacks:#?}");
            assert_eq!(stacks.len(), 1, "the leaf runs once; {context}");
            let stack = &stacks[0];
            assert_eq!(
                stack.ending,
                super::super::StackEnding::Complete,
                "{context}"
            );
            assert_eq!(
                stack.functions,
                [
                    expected.as_str(),
                    "described_caller",
                    "main",
                    "__libc_start_call_main",
                    "__libc_start_main",
                    "_start",
                ],
                "{context}"
            );
        }
    }

    #[test]
    fn a_stack_copied_short_by_the_kernel_or_the_reader_says_which_rather_than_exhausted() {
        let mut records = recorded_stacks();
        let mut at = 0;
        while let Some(Ok((record, length))) = decode::next(&records[at..]) {
            if let decode::Record::Sample(sample) = record
                && sample.stack.len() > 64
            {
                let used = sample.stack.as_ptr().addr() - records.as_ptr().addr()
                    + usize::try_from(sample.stack_asked).unwrap();
                records[used..used + 8].copy_from_slice(&64_u64.to_le_bytes());
            }
            at += length;
        }

        for (configured, cause) in [
            (16 * 1024, Truncation::Unreadable),
            (32 * 1024, Truncation::StackShortened),
        ] {
            let mut processor = Processor::new(DebugFileSearch::default(), 64);
            processor.copies_stacks_of(configured);
            processor.ingest(&records, None);
            let capture = processor.finish();
            let truncated =
                |why: Truncation| capture.account(AccountKind::Truncated as u32 + why as u32);
            assert!(truncated(cause) > 0, "{cause:?}");
            assert_eq!(truncated(Truncation::StackCopyExhausted), 0, "{cause:?}");
        }
    }

    #[test]
    fn a_sample_allocates_nothing_once_its_stack_was_seen() {
        const ROUNDS: usize = 4;
        let records = recorded_stacks();
        let (mut samples, mut times) = (Vec::new(), Vec::new());
        let mut rest = records.as_slice();
        while let Some(Ok((record, length))) = decode::next(rest) {
            if let decode::Record::Sample(sample) = record {
                samples.extend_from_slice(&rest[..length]);
                times.push(sample.time);
            }
            rest = &rest[length..];
        }
        assert!(times.len() > 50, "{} samples", times.len());

        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.ingest(&records, None);
        let middle = times[times.len() / 2];
        let replay = |processor: &mut Processor| {
            processor.ingest(&samples, Some(middle));
            processor.ingest(&[], None);
        };
        replay(&mut processor);

        let before = crate::timings::alloc::thread_allocated();
        for _ in 0..ROUNDS {
            replay(&mut processor);
        }
        let allocated = crate::timings::alloc::thread_allocated().since(&before);
        let capture = processor.finish();
        assert_eq!(capture.samples.len(), (ROUNDS + 2) * times.len());
        assert!(
            allocated.blocks <= 4,
            "{allocated:?} over {} samples",
            ROUNDS * times.len()
        );
    }

    fn perf_record(identifier: u64, time: u64, rest: &[u8]) -> Vec<u8> {
        let mut body = Vec::new();

        for word in [identifier, 7 | (8 << 32), time, 3] {
            body.extend_from_slice(&word.to_le_bytes());
        }

        body.extend_from_slice(rest);
        let mut record = 9_u32.to_le_bytes().to_vec();
        record.extend_from_slice(&0_u16.to_le_bytes());
        record.extend_from_slice(&u16::try_from(8 + body.len()).expect("small").to_le_bytes());
        record.extend_from_slice(&body);
        record
    }

    fn bare_sample(time: u64) -> Vec<u8> {
        let mut rest = Vec::new();

        for word in [1_000_u64, 0, 0, 0] {
            rest.extend_from_slice(&word.to_le_bytes());
        }

        perf_record(1, time, &rest)
    }

    fn frames_record(time: u64, holds: bool, task: u64) -> Vec<u8> {
        let mut stack = Vec::new();

        for word in [9_u32, 40, 8, 7] {
            stack.extend_from_slice(&word.to_le_bytes());
        }

        stack.extend_from_slice(&0_u64.to_le_bytes());
        stack.extend_from_slice(&task.to_le_bytes());
        stack.extend_from_slice(&0_u32.to_le_bytes());
        stack.extend_from_slice(&[4, if holds { 1 } else { 3 }, 0, 0]);

        let mut rest = u32::try_from(stack.len() + 4)
            .expect("small")
            .to_le_bytes()
            .to_vec();
        rest.extend_from_slice(&stack);
        rest.extend_from_slice(&[0; 4]);
        perf_record(42, time, &rest)
    }

    #[test]
    fn kernel_samples_keep_the_user_stack_and_a_sample_time_syscall_leaf() {
        for (kernel, metadata, expected) in [
            (true, Some((0, 0)), Some("[kernel: read]")),
            (true, Some((1, 0)), Some("[kernel: write]")),
            (true, Some((u64::MAX, 0)), Some("[kernel: unknown]")),
            (true, Some((0, 3)), Some("[kernel: unknown]")),
            (true, None, Some("[kernel: unknown]")),
            (false, Some((0, 0)), None),
        ] {
            check_kernel_sample(kernel, metadata, expected);
        }
    }

    fn check_kernel_sample(kernel: bool, metadata: Option<(u64, u32)>, expected: Option<&str>) {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.interpret(vec![42]);
        let mut output = frames_record(10_500, false, 0);
        if let Some((syscall, abi)) = metadata {
            let at = output.len() - 4;
            let mut trailer = syscall.to_le_bytes().to_vec();
            trailer.extend_from_slice(&abi.to_le_bytes());
            trailer.extend_from_slice(&0_u32.to_le_bytes());
            output.splice(at..at, trailer);
            let size = u16::try_from(output.len()).unwrap();
            output[6..8].copy_from_slice(&size.to_le_bytes());
            output[40..44].copy_from_slice(&60_u32.to_le_bytes());
        }

        let mut rest = Vec::new();
        for word in [
            1000_u64,
            2,
            (-128_i64).cast_unsigned(),
            0xffff_ffff_8100_0000,
            2,
        ] {
            rest.extend_from_slice(&word.to_le_bytes());
        }
        let mut registers = [0_u64; 18];
        registers[7] = 0x7000_0000;
        registers[8] = 0x0040_1000;
        for word in registers.into_iter().chain([0]) {
            rest.extend_from_slice(&word.to_le_bytes());
        }
        let mut sample = perf_record(1, 10_000, &rest);
        sample[4..6].copy_from_slice(&(if kernel { 1_u16 } else { 2 }).to_le_bytes());
        output.extend(sample);
        processor.ingest(&output, Some(9_000));
        processor.ingest(&[], None);
        let capture = processor.finish();
        let frames: Vec<_> = capture
            .stack_frames(capture.samples[0].stack.get())
            .collect();
        if let Some(expected) = expected {
            let leaf = capture.frame_lines(frames[0]);
            assert_eq!(
                capture.frames[frames[0] as usize].kind,
                FrameKind::Kernel as u8
            );
            assert_eq!(
                capture.string(
                    capture.functions[leaf[0].function.get() as usize]
                        .name
                        .get()
                ),
                expected
            );
        } else {
            assert!(
                frames
                    .iter()
                    .all(|frame| capture.frames[*frame as usize].kind != FrameKind::Kernel as u8)
            );
        }
        assert!(frames.iter().any(|frame| {
            let frame = &capture.frames[*frame as usize];
            frame.kind == FrameKind::Native as u8 && frame.address.get() == 0x0040_1000
        }));
        assert!(!frames.iter().any(|frame| capture.frames[*frame as usize].address.get() == 0xffff_ffff_8100_0000));
    }

    fn gil_spans(capture: &Capture) -> Vec<(i64, i64)> {
        let mut spans: Vec<(i64, i64)> = capture
            .zones
            .iter()
            .map(|zone| (zone.start.get(), zone.end.get()))
            .collect();
        spans.sort_unstable();
        spans
    }

    #[test]
    fn each_record_of_python_frames_goes_with_the_next_sample_of_its_thread() {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.interpret(vec![42]);

        let mut batch = frames_record(10_500, true, 0);
        batch.extend(bare_sample(10_000));
        processor.ingest(&batch, Some(50_000_000));

        processor.ingest(&frames_record(100_000_000, true, 0), Some(95_000_000));
        processor.ingest(&bare_sample(100_000_000), Some(150_000_000));

        let mut batch = frames_record(200_000_000, true, 0);
        batch.extend(bare_sample(200_000_000));
        processor.ingest(&batch, Some(199_000_000));
        processor.ingest(&[], Some(250_000_000));

        processor.ingest(&frames_record(300_000_000, true, 0), Some(301_000_000));
        processor.ingest(&[], Some(400_000_000));
        processor.ingest(&bare_sample(400_000_000), Some(450_000_000));

        let capture = processor.finish();
        assert_eq!(
            gil_spans(&capture),
            [
                (9_000, 10_000),
                (99_999_000, 100_000_000),
                (199_999_000, 200_000_000),
            ]
        );
    }

    #[test]
    fn a_sample_is_claimed_for_the_asyncio_task_its_record_names() {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.interpret(vec![42]);
        let located = |object| Snapshot {
            located: vec![crate::profiler::tasks::Located {
                object,
                noun: "task",
                number: object,
                labels: None,
            }],
            ..Snapshot::default()
        };

        let pid = Pid::new(7);
        processor.task_snapshot(pid, (1_000, 2_000), 0, &located(0x5000));
        let mut batch = frames_record(10_000, false, 0x5000);
        batch.extend(bare_sample(10_000));
        batch.extend(frames_record(11_000, false, 0x6000));
        batch.extend(bare_sample(11_000));
        processor.ingest(&batch, Some(50_000));
        processor.task_snapshot(pid, (60_000, 61_000), 0, &located(0x5000));
        let capture = processor.finish();
        assert_eq!(capture.account(AccountKind::TaskSamples as u32), 1);
    }

    #[test]
    fn samples_stand_for_the_samples_their_period_dropped_once_per_capture() {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        processor.shared(0, 1_000, 10, 0);
        processor.shared(1_000, 2_000, 400, 100);
        processor.shared(2_000, 3_000, 50, 50);
        processor.shared(3_000, 4_000, 30, 7);
        processor.shared(4_000, 5_000, 20, 0);

        let builder = processor.builder();
        let thread = builder.thread(Pid::new(7), Tid::new(7), 0);
        for time in [500, 1_500, 2_500, 3_500, 6_000] {
            builder.sample(thread, time, 70, NONE, NONE);
        }

        let weights = |capture: &crate::capture::Capture| {
            capture
                .samples
                .iter()
                .map(|sample| (sample.time.get(), sample.weight.get()))
                .collect::<Vec<_>>()
        };
        let expected = [
            (500, 287),
            (1_500, 287),
            (2_500, 70),
            (3_500, 500),
            (6_000, 70),
        ];
        assert_eq!(weights(&processor.snapshot()), expected);
        assert_eq!(weights(&processor.snapshot()), expected);
        let capture = processor.finish();
        assert_eq!(weights(&capture), expected);
        assert_eq!(capture.account(AccountKind::RaisedSamples as u32), 510);
        assert_eq!(capture.account(AccountKind::KeptSamples as u32), 157);
    }

    #[test]
    fn samples_add_up_to_the_cpu_time_the_events_counted() {
        let recorded = |weight: Option<&str>| {
            let mut processor = Processor::new(DebugFileSearch::default(), 64);
            let builder = processor.builder();
            if let Some(weight) = weight {
                builder.setting("weight", weight);
            }
            let (first, second) = (
                builder.thread(Pid::new(7), Tid::new(7), 0),
                builder.thread(Pid::new(7), Tid::new(8), 0),
            );
            builder.sample(first, 100, 30, NONE, NONE);
            builder.sample(first, 200, 70, NONE, NONE);
            builder.sample(second, 300, 100, NONE, NONE);
            processor.observe(
                1_000,
                perf::Counts {
                    counted: 500,
                    ..perf::Counts::default()
                },
            );
            processor
        };
        let weights = |capture: &crate::capture::Capture| {
            capture
                .samples
                .iter()
                .map(|sample| sample.weight.get())
                .collect::<Vec<_>>()
        };

        let mut processor = recorded(None);
        assert_eq!(weights(&processor.snapshot()), [75, 175, 250]);
        assert_eq!(weights(&processor.snapshot()), [75, 175, 250]);
        let capture = processor.finish();
        assert_eq!(weights(&capture), [75, 175, 250]);
        assert_eq!(capture.account(AccountKind::SampledCpu as u32), 200);

        let capture = recorded(Some("executions")).finish();
        assert_eq!(weights(&capture), [30, 70, 100]);
        assert_eq!(capture.account(AccountKind::SampledCpu as u32), 0);
    }

    #[test]
    fn parallel_sample_run_matches_sequential_ingestion() {
        const COUNT: u64 = 40;
        let mut batched = Processor::new(DebugFileSearch::default(), 64);
        let mut batch = Vec::new();
        for i in 0..COUNT {
            batch.extend(bare_sample(10_000 + i * 1_000));
        }
        batched.ingest(&batch, Some(100_000));
        assert_eq!(batched.samples_recorded(), COUNT);

        let mut sequential = Processor::new(DebugFileSearch::default(), 64);
        for i in 0..COUNT {
            let one = bare_sample(10_000 + i * 1_000);
            sequential.ingest(&one, Some(100_000));
        }
        assert_eq!(sequential.samples_recorded(), COUNT);

        let par = batched.finish();
        let seq = sequential.finish();
        assert_eq!(par.samples.len(), seq.samples.len());
        assert_eq!(par.samples.len(), usize::try_from(COUNT).unwrap());
        let par_pairs: Vec<_> = par
            .samples
            .iter()
            .map(|s| (s.time.get(), s.weight.get(), s.stack.get()))
            .collect();
        let seq_pairs: Vec<_> = seq
            .samples
            .iter()
            .map(|s| (s.time.get(), s.weight.get(), s.stack.get()))
            .collect();
        assert_eq!(par_pairs, seq_pairs);
    }

    #[test]
    fn mapped_executable_paths_discovers_shared_libraries_for_self() {
        let pid = std::process::id();
        let paths = mapped_executable_paths(pid);
        assert!(
            paths.iter().any(|path| path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.contains(".so"))),
            "expected at least one mapped shared library in /proc/{pid}/maps, got {paths:?}"
        );

        // Spawn a tiny dynamically linked child parked on stdin so we test
        // `call_sites_for_process(..., Some(child_pid))` without scanning the
        // multi-hundred-MB debug test binary.
        let probe_bin = std::path::Path::new("/bin/sh");
        if probe_bin.exists()
            && let Ok(mut child) = std::process::Command::new(probe_bin)
                .args(["-c", "read _"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
        {
            let child_pid = child.id();
            let mut processor = Processor::new(DebugFileSearch::default(), 64);
            let _ = processor.call_sites_for_process(probe_bin, None);
            let _ = processor.call_sites_for_process(probe_bin, Some(child_pid));
            drop(child.stdin.take());
            let _ = child.wait();
        }
    }

    #[test]
    fn nested_and_generic_lambdas_attach_to_named_enclosing_scope() {
        assert!(is_anonymous_callable("operator()"));
        assert!(is_anonymous_callable(
            "operator()<(lambda at highway_inflate.cpp:1104:36)>"
        ));
        assert!(is_anonymous_callable("{closure#0}"));
        assert!(!is_anonymous_callable("Write<true>"));
        assert!(!is_anonymous_callable("Write<true>::operator()"));

        assert_eq!(
            qualify_anonymous_callable(
                Arc::from("operator()<(lambda at highway_inflate.cpp:1104:36)>"),
                Some("Write<true>"),
                Some(("highway_inflate.cpp".to_owned(), 1104)),
            )
            .as_ref(),
            "Write<true>::operator()<(lambda at highway_inflate.cpp:1104:36)>"
        );

        assert_eq!(
            qualify_anonymous_callable(
                Arc::from("operator()"),
                Some(
                    "Write<true>::operator()<(lambda at highway_inflate.cpp:1104:36)>::operator()"
                ),
                None,
            )
            .as_ref(),
            "Write<true>::operator()"
        );

        assert_eq!(
            qualify_anonymous_callable(
                Arc::from("operator()"),
                Some("WTF::ScopedLambda::__invoke::operator()"),
                None,
            )
            .as_ref(),
            "WTF::ScopedLambda::__invoke::operator()"
        );

        assert_eq!(
            qualify_anonymous_callable(
                Arc::from("operator()"),
                Some("A::operator()<B>::C::foo<int>"),
                None,
            )
            .as_ref(),
            "A::operator()<B>::C::foo<int>::operator()"
        );

        assert_eq!(
            qualify_anonymous_callable(
                Arc::from("operator()"),
                Some("operator()"),
                Some(("src/inflate.cpp".to_owned(), 42)),
            )
            .as_ref(),
            "operator()@inflate.cpp:42"
        );
    }

    #[test]
    fn exited_v8_process_maps_its_builtin_copy_instead_of_generated_code() {
        let mut processor = Processor::new(DebugFileSearch::default(), 64);
        let id = ModuleImageId::new(0);
        let bounds = crate::AddressRange {
            start: ImageAddress::new(0),
            end: ImageAddress::new(0x40_0000),
        };
        let info =
            crate::debug_info::runtime_code::load(std::path::Path::new("/fake/node"), id, bounds)
                .expect("synthetic image");
        let module = processor
            .builder
            .module("/fake/node", None, [1; 16], 0x40_0000);
        processor.images.push(Image {
            v8: true,
            info: Some(info),
            id,
            module,
            probes: None,
            copied: Some((ImageAddress::new(0x10_0000), ImageAddress::new(0x30_4d78))),
            code_keepers: std::sync::OnceLock::new(),
            anonymous: false,
            deferred: None,
            generated: false,
            pending: None,
        });

        let pid = Pid::new(u32::MAX);
        processor
            .processes
            .entry(pid)
            .or_default()
            .mapped
            .edit()
            .push(Mapped {
                start: 0x5555_5555_4000,
                end: 0x5555_5595_4000,
                image: 0,
                loaded: LoadedModule {
                    id: ModuleId::new(1),
                    image: id,
                    load_bias: LoadBias::new(0x5555_5555_4000),
                    window: None,
                },
            });

        // Exact page-rounded length (`0x20_5000`) of `0x30_4d78 - 0x10_0000 == 0x20_4d78`
        // resolves to the V8 image's builtin window even after `/proc/<pid>` is gone.
        processor.v8_code(pid, 2_000, 0x7f00_0000_0000..0x7f00_0020_5000, true);
        assert_eq!(
            code_at(
                &processor.processes,
                &processor.images,
                pid,
                0x7f00_0000_1234
            ),
            Some(interpreted::CodeAt::Runtime(ImageAddress::new(0x10_1234)))
        );

        // Both the main isolate and a `worker_threads` worker isolate allocate their own
        // `0x20_5000` builtin remap; distinct JIT code pages (`0x4_0000`) stay generated.
        processor.v8_code(pid, 3_000, 0x7f00_1000_0000..0x7f00_1004_0000, true);
        assert_eq!(
            code_at(
                &processor.processes,
                &processor.images,
                pid,
                0x7f00_1000_0100
            ),
            Some(interpreted::CodeAt::Generated)
        );
        processor.v8_code(pid, 4_000, 0x7f00_2000_0000..0x7f00_2020_5000, true);
        assert_eq!(
            code_at(
                &processor.processes,
                &processor.images,
                pid,
                0x7f00_2000_1234
            ),
            Some(interpreted::CodeAt::Runtime(ImageAddress::new(0x10_1234)))
        );
    }
}
