use std::collections::{BTreeMap, BTreeSet};

use std::path::PathBuf;
use std::sync::Arc;

use foldhash::HashMap;

use super::super::calls::Branch;
use super::super::collector::Found;
use super::super::frame_pointers::CallSites;
use super::super::interpreted::{self, Interpreted};
use super::super::jit::Jit;
use super::super::probes::{self, Stacks};
use super::cuts::Cut;
use super::held::{Batches, RecordAt};
use super::modules::{Mappings, ModuleIndex};
use super::moment::Stack;
use crate::capture::records::Truncation;
use crate::profiler::perf_types as perf;

use crate::capture::CaptureBuilder;
use crate::debug_info::{DebugFileSearch, DebugInfo};
use crate::model::{Pid, Tid};
use crate::unwind::sample::{FrameRules, SampledFrame, StackEnd};
use crate::{ImageAddress, LoadedModule, ModuleImageId};

use super::NamedFrame;

#[derive(Debug, Default)]
pub(super) struct SampleScratch {
    pub(super) frames: Vec<SampledFrame>,

    pub(super) named: Vec<NamedFrame>,

    pub(super) keys: Vec<(u32, u64)>,

    pub(super) native: Vec<(u32, bool)>,

    pub(super) addresses: Vec<u64>,
}

pub enum Sites {
    Dynamic,

    Static(CallSites, Option<String>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum DebugLoading {
    Full,
    AfterCollection,
}

#[expect(
    clippy::indexing_slicing,
    reason = "images are only pushed, and every index kept is one pushed"
)]
pub(super) fn image_of(images: &[Image], index: usize) -> &Image {
    debug_assert!(index < images.len(), "image {index} of {}", images.len());
    &images[index]
}

#[expect(
    clippy::indexing_slicing,
    reason = "images are only pushed, and every index kept is one pushed"
)]
pub(super) fn image_of_mut(images: &mut [Image], index: usize) -> &mut Image {
    debug_assert!(index < images.len(), "image {index} of {}", images.len());
    &mut images[index]
}

#[expect(
    clippy::indexing_slicing,
    reason = "a drain keeps only indexes of records it already pushed"
)]
pub(super) fn record_at(records: &[RecordAt], index: usize) -> RecordAt {
    debug_assert!(index < records.len(), "record {index} of {}", records.len());
    records[index]
}

pub(super) struct DeferredImage {
    pub(super) digest: [u8; 16],
    pub(super) build_id: Option<String>,
    pub(super) file: Option<(std::fs::File, u64)>,
}

#[allow(
    clippy::struct_excessive_bools,
    reason = "tracks independent per-image classification flags (anonymous, generated, V8, Bun)"
)]
pub(super) struct Image {
    pub(super) info: Option<DebugInfo>,
    pub(super) id: ModuleImageId,

    pub(super) module: u32,

    pub(super) probes: Option<Arc<probes::Table>>,

    pub(super) anonymous: bool,

    pub(super) deferred: Option<DeferredImage>,

    pub(super) generated: bool,

    pub(super) v8: bool,

    pub(super) bun: bool,

    pub(super) code_keepers: std::sync::OnceLock<Vec<Arc<dyn crate::runtime_model::RuntimeModel>>>,

    pub(super) v8_builtins_span: std::sync::OnceLock<Option<(ImageAddress, ImageAddress)>>,

    pub(super) copied: Option<(ImageAddress, ImageAddress)>,

    pub(super) pending: Option<Pending>,
}

pub(super) enum PendingSource {
    Bytes(Vec<u8>),
    File(std::fs::File, u64),
}

pub(super) struct Pending {
    pub(super) path: PathBuf,
    pub(super) source: Option<PendingSource>,
    pub(super) digest: [u8; 16],
    pub(super) build_id: Option<String>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Mapped {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) image: usize,
    pub(super) loaded: LoadedModule,
}

impl crate::process_atlas::IntervalMapped for Mapped {
    fn start(&self) -> u64 {
        self.start
    }
    fn end(&self) -> u64 {
        self.end
    }
    fn set_start(&mut self, start: u64) {
        self.start = start;
    }
    fn set_end(&mut self, end: u64) {
        self.end = end;
    }
}

pub(super) fn is_dynamic_linker(name: &str) -> bool {
    name.starts_with("ld-linux")
        || name.starts_with("ld-musl")
        || name.starts_with("ld.so")
        || name == "dyld"
}

pub(super) type StoredCodeKey = (usize, u64, u64, u64);
pub(super) type StoredCodeRanges = Vec<(ImageAddress, ImageAddress)>;

#[allow(
    clippy::struct_excessive_bools,
    reason = "tracks independent per-process recording state flags"
)]
#[derive(Debug, Default)]
pub(super) struct ProcessState {
    pub(super) mapped: Mappings,

    pub(super) mappings: u64,

    pub(super) execs: u64,

    pub(super) command_read: bool,
    pub(super) is_jsc: bool,
    pub(super) threads: BTreeSet<Tid>,
    pub(super) jit: Jit,

    pub(super) before_v8: Vec<std::ops::Range<u64>>,
    pub(super) before_jsc: Vec<std::ops::Range<u64>>,

    /// Per-process cached image-relative `stored_builtins` ranges keyed by
    /// `(image_index, load_bias, mapped_start, mapped_end)`. Cleared on `exec`
    /// and dropped on process exit; never shared across processes.
    pub(super) stored_code: HashMap<StoredCodeKey, StoredCodeRanges>,

    /// Live Bun / `JavaScriptCore` frame reader for this process, if it mapped a Bun binary.
    pub(super) bun_reader: Option<microscope_lang_bun::BunFrameReader>,
    pub(super) bun_path: Option<String>,
    pub(super) bun_missing_pc_map_noted: bool,
    pub(super) bun_fallback_noted: bool,
}

pub(super) fn is_jsc_binary(path: &[u8]) -> bool {
    let base = path.rsplit(|&byte| byte == b'/').next().unwrap_or(path);
    let Ok(name) = std::str::from_utf8(base) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower == "jsc" || lower.starts_with("jsc-") || lower.starts_with("libjavascriptcore")
}

pub(super) struct Located {
    pub(super) start: i64,
    pub(super) end: i64,
    pub(super) tasks: HashMap<u64, u32>,
}

pub(super) const LOCATED_KEPT: usize = 4;

pub(super) struct PreUnwound {
    pub(super) frames: Vec<SampledFrame>,
    pub(super) end: StackEnd,
    pub(super) modules: Arc<ModuleIndex>,
}

pub(super) const PARALLEL_UNWIND_THRESHOLD: usize = 16;

pub(super) const fn classify_stack_end(
    end: StackEnd,
    stack: Stack<'_>,
    stack_bytes: u64,
) -> StackEnd {
    match end {
        StackEnd::Truncated(Truncation::StackCopyExhausted, module) => {
            // The kernel copies nothing where the registers are not the thread's own: a
            // precise sample tags a user instruction, but can interrupt the kernel after it.
            let reason = if stack.asked == 0 && stack_bytes > 0 {
                Truncation::NoStack
            } else if stack.asked == perf::SHORT_STACK_BYTES as u64 && stack.asked < stack_bytes {
                Truncation::StackShortened
            } else if (stack.bytes.len() as u64) < stack.asked {
                Truncation::Unreadable
            } else {
                Truncation::StackCopyExhausted
            };
            StackEnd::Truncated(reason, module)
        }
        end => end,
    }
}

/// Controls whether probe control blocks are discovered ahead of record ingestion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Loads {
    AsMapped,

    /// Pre-scans `mmap` records, defers heavy DWARF loading, and pauses record
    /// processing at pending images until probe rings are enabled.
    AfterProbes,
}

/// What BPF recorded for one sample.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Pair<At> {
    /// The runtime's own stacks.
    pub(super) runtime: Option<(interpreted::RecordKey, At)>,

    /// The thread's registers and stack, where the sample found it.
    pub(super) moment: Option<At>,
}

impl<At> Pair<At> {
    pub(super) fn map<To>(self, to: impl Fn(At) -> To) -> Pair<To> {
        Pair {
            runtime: self.runtime.map(|(key, at)| (key, to(at))),
            moment: self.moment.map(to),
        }
    }

    pub(super) fn records(self) -> impl Iterator<Item = At> {
        let runtime = self.runtime.map(|(_, at)| at);
        runtime.into_iter().chain(self.moment)
    }
}

pub(super) type Pairs = HashMap<usize, Pair<usize>>;

pub(super) type Ordered<'a> = (&'a [(u64, usize)], &'a [RecordAt], &'a Pairs);

pub(super) type ProcessMappings = (Pid, Vec<perf::Mapped>);

pub(super) struct Share {
    pub(super) from: u64,
    pub(super) until: u64,
    pub(super) raised: u64,
    pub(super) kept: u64,
}

/// The events that hold the instructions precise events tagged, apart from where the
/// thread was when each interrupted it.
#[derive(Debug, Default)]
pub(super) struct InstructionStreams {
    /// By the event that tagged them.
    pub(super) tagged: HashMap<u32, u32>,
    pub(super) stalls: Option<u32>,
}

/// Capture builder, sliding window cuts, off-CPU tracking, PMU event map, and PID filters.
pub(super) struct CaptureSink {
    pub(super) builder: CaptureBuilder,
    pub(super) cut: Cut,
    pub(super) off_cpu: super::off_cpu::OffCpu,
    pub(super) repeats: Option<(u64, Branch)>,
    pub(super) fixed_period: Option<u64>,
    pub(super) fixed_event_periods: HashMap<u32, u64>,
    pub(super) fixed_period_ids: Vec<(u64, Option<u64>)>,
    pub(super) gaps: Vec<(u64, u64)>,
    pub(super) gaps_end: u64,
    pub(super) shares: Vec<Share>,
    pub(super) unkept: Option<Share>,
    pub(super) exact_pids: Option<BTreeSet<Pid>>,
    pub(super) root_pid: Option<Pid>,
    pub(super) root_exec_awaiting_mmap: bool,
    pub(super) event_by_id: HashMap<u64, u32>,
    pub(super) program_ran: u64,
    pub(super) events_ran: Vec<u64>,
    pub(super) unsampled_kernel_cap: Option<u64>,
    pub(super) raw_ids: Vec<u64>,
    pub(super) instructions: InstructionStreams,
}

impl CaptureSink {
    pub(super) fn fixed_periods(&self) -> crate::target::perf_decode::FixedPeriods<'_> {
        crate::target::perf_decode::FixedPeriods {
            primary: self.fixed_period,
            by_id: &self.fixed_period_ids,
        }
    }
}

/// Per-process mappings, deduplicated ELF/JIT/vDSO images, and deferred debug loading.
pub(super) struct ProfilerModules {
    pub(super) access_table: crate::process_atlas::ProcessAccessTable,
    pub(super) search: DebugFileSearch,
    pub(super) images: Vec<Image>,
    pub(super) image_index: HashMap<(PathBuf, u64), usize>,
    pub(super) vdso_read: bool,
    pub(super) vdso: Option<(usize, u64)>,
    pub(super) processes: BTreeMap<Pid, ProcessState>,
    pub(super) exited_jit: Vec<(Pid, Jit)>,
    pub(super) recorded_since: std::time::SystemTime,
    pub(super) next_module: u32,
    pub(super) symbols_later: bool,
    pub(super) debug_loading: DebugLoading,
    pub(super) lost_mappings: std::collections::VecDeque<(u64, Vec<ProcessMappings>)>,
    pub(super) live_unmapped: std::collections::VecDeque<(u64, Pid, Vec<u64>)>,
}

/// Watermark-ordered per-CPU `perf` record buffer with `Loads::AfterProbes` pause/drain state.
pub(super) struct ReorderBuffer {
    pub(super) batches: Batches,
    pub(super) loading_blocks: Option<std::ops::Range<u64>>,
    pub(super) held: Vec<RecordAt>,
    pub(super) loads: Loads,
    pub(super) stopped: Option<usize>,
    pub(super) records: Vec<RecordAt>,
    pub(super) order: Vec<(u64, usize)>,
    pub(super) processed_to: u64,
    pub(super) untrusted: u64,
    pub(super) latest: u64,
    pub(super) first: Option<u64>,
}

/// Reusable unwinding scratch buffers, CFI rules, and rayon batching state.
pub(super) struct UnwindEngine {
    pub(super) rules: FrameRules,
    pub(super) limit: usize,
    pub(super) registers: Vec<(crate::unwind::DwarfRegister, u64)>,
    pub(super) scratch: SampleScratch,
    pub(super) kernel_leaves: HashMap<Option<crate::syscalls::SyscallId>, String>,
    pub(super) kernel_stacks: bool,
    pub(super) chain: Vec<u64>,
    pub(super) frames: Vec<u32>,
    pub(super) stacks: Stacks,
    pub(super) parallel_modules: Vec<(Pid, Arc<ModuleIndex>)>,
    pub(super) parallel_results: Vec<Option<PreUnwound>>,
    pub(super) stack_bytes: u64,
    pub(super) registers_at: perf::RegistersAt,
}

/// Async task snapshot correlation state.
pub(super) struct TaskCorrelator {
    pub(super) tasks_of: Option<Pid>,
    pub(super) located: std::collections::VecDeque<Located>,
    pub(super) unclaimed: Vec<(u32, i64, u64)>,
}

/// User-space probe discovery and BPF interpreted-stack pairing state.
pub(super) struct ProbeTracker {
    pub(super) probes_mapped: BTreeSet<(Pid, usize)>,
    pub(super) probes_found: Vec<(Pid, Found)>,
    pub(super) probes_executed: BTreeMap<Pid, Vec<Found>>,
    pub(super) triggered: bool,
    pub(super) interpreted: Option<Interpreted>,
    pub(super) label_period_ns: Option<u64>,
    pub(super) paired: Pair<Vec<u8>>,

    /// Buffers of earlier pairs, to use again.
    pub(super) spare_bytes: Vec<Vec<u8>>,
}

/// CPU time accounting and record counters for profiler self-diagnostics.
pub(super) struct ProfilerStats {
    pub(super) ingesting: std::time::Duration,
    pub(super) began: std::time::Duration,
    pub(super) setup: Option<std::time::Duration>,
    pub(super) loading: std::time::Duration,
    pub(super) collection: std::time::Duration,
    pub(super) pool_began: std::time::Duration,
    pub(super) thread_changes: u64,
    pub(super) samples_recorded: u64,
    /// By event, how many samples have their exact instruction, and of how many.
    pub(super) exact_ips: BTreeMap<u32, (u64, u64)>,
    pub(super) processed: u64,
}
