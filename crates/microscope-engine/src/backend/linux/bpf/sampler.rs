//! `eBPF` `perf_event` sampler that walks `CPython` and `V8` stacks in-kernel and optionally
//! thins samples using an epoch-guarded probability threshold.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;

use aya::maps::{Array, HashMap, Map, MapData, PerCpuArray};
use aya::programs::{BtfTracePoint, PerfEvent};
use aya::{Btf, Ebpf, EbpfLoader};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use super::super::perf;
use crate::process_atlas::sampler_wire::RawMomentRecord;
#[cfg(test)]
use crate::process_atlas::sampler_wire::{
    ABSENT, RECORD_GO_STACK, RECORD_MOMENT, RECORD_PY_STACK, RECORD_V8_STACK, RawGoStackRecord,
    RawPyStackRecord, RawRecord, RawV8StackRecord, V8_ISOLATE_OFFSET, V8_ISOLATE_SLOT,
};
pub use crate::process_atlas::sampler_wire::{
    Gil, GoStack, Malformed, Moment, NO_OFFSET, PyStack, RawGoLayout, RawPyFrame, RawPyLayout,
    RawV8Frame, RawV8Layout, StackEnd, V8End, V8Isolate, V8Stack, decode, decode_go, decode_moment,
    decode_v8, go_layout, is_go, is_v8, layout, process_layout, v8_layout,
};

static OBJECT: &[u8] = aya::include_bytes_aligned!(concat!(env!("OUT_DIR"), "/sampler.bpf.o"));

#[repr(C)]
#[derive(Debug, Clone, Copy, FromBytes, IntoBytes, Immutable, KnownLayout)]
struct RawPyThread {
    state: u64,
    native: u64,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, FromBytes, IntoBytes, Immutable, KnownLayout,
)]
struct RawShareConfig {
    threshold: u64,
    boundary: u64,
    guard: u64,
    enabled: u32,
    pad: u32,
}

type Bytes<const N: usize> = [u8; N];
const LAYOUT_BYTES: usize = size_of::<RawPyLayout>();
const V8_LAYOUT_BYTES: usize = size_of::<RawV8Layout>();
const GO_LAYOUT_BYTES: usize = size_of::<RawGoLayout>();
const THREAD_BYTES: usize = size_of::<RawPyThread>();
const SHARE_BYTES: usize = size_of::<RawShareConfig>();

#[derive(Debug, thiserror::Error)]
pub enum SamplerError {
    #[error("{0}")]
    Unavailable(String),

    #[error("loading the BPF sampling program failed: {0}")]
    Load(String),

    #[error(transparent)]
    Events(#[from] perf::OpenError),

    #[error("attaching the BPF sampling program to the perf events failed: {0}")]
    Attach(#[source] std::io::Error),
}

fn load_error(error: impl std::fmt::Display) -> SamplerError {
    SamplerError::Load(error.to_string())
}

/// Linux `PROC_PID_INIT_INO`: the fixed inode number of the initial PID namespace in `nsfs`.
const INITIAL_PID_NAMESPACE: u64 = 0xefff_fffc;

fn initial_pid_namespace(namespace: &std::fs::File) -> std::io::Result<bool> {
    let filesystem = nix::sys::statfs::fstatfs(namespace).map_err(std::io::Error::from)?;
    Ok(filesystem.filesystem_type() == nix::sys::statfs::NSFS_MAGIC
        && namespace.metadata()?.ino() == INITIAL_PID_NAMESPACE)
}

/// Verifies the recorder runs in the initial PID namespace so `bpf_get_current_pid_tgid` IDs
/// match the PIDs/TIDs userspace writes into BPF maps.
pub fn check_namespace() -> Result<(), SamplerError> {
    let observed = std::fs::File::open("/proc/self/ns/pid")
        .and_then(|namespace| initial_pid_namespace(&namespace));
    match observed {
        Ok(true) => Ok(()),
        Ok(false) => Err(SamplerError::Unavailable("walking Python and JavaScript frames with BPF requires the recorder in the initial PID namespace; run it on the host".into())),
        Err(error) => Err(SamplerError::Unavailable(format!("cannot prove the recorder uses the initial PID namespace, which walking Python and JavaScript frames with BPF requires: {error}"))),
    }
}

#[must_use]
pub fn unwalkable() -> Option<String> {
    if let Err(error) = check_namespace() {
        return Some(error.to_string());
    }

    super::super::syscalls::bpf::Probe::read()
        .lacks_privileges()
        .map(|missing| {
            let setcap = super::super::syscalls::bpf::setcap_command();
            format!("this process {missing}, which naming them needs; run `{setcap}`")
        })
}

pub struct PythonLayouts(HashMap<MapData, u32, Bytes<LAYOUT_BYTES>>);

impl PythonLayouts {
    pub fn take(ebpf: &mut Ebpf) -> Result<Self, SamplerError> {
        let map = ebpf
            .take_map("LAYOUTS")
            .ok_or_else(|| load_error("the program has no LAYOUTS map"))?;
        Ok(Self(HashMap::try_from(map).map_err(load_error)?))
    }

    pub fn set(&mut self, tgid: u32, layout: &RawPyLayout) -> Result<(), SamplerError> {
        let mut value = [0; LAYOUT_BYTES];
        value.copy_from_slice(layout.as_bytes());
        self.0.insert(tgid, value, 0).map_err(load_error)
    }

    pub fn forget(&mut self, tgid: u32) {
        let _ = self.0.remove(&tgid);
    }
}

pub struct V8Layouts(HashMap<MapData, u32, Bytes<V8_LAYOUT_BYTES>>);

impl V8Layouts {
    pub fn take(ebpf: &mut Ebpf) -> Result<Self, SamplerError> {
        let map = ebpf
            .take_map("V8_LAYOUTS")
            .ok_or_else(|| load_error("the program has no V8_LAYOUTS map"))?;
        Ok(Self(HashMap::try_from(map).map_err(load_error)?))
    }

    pub fn set(&mut self, tgid: u32, layout: &RawV8Layout) -> Result<(), SamplerError> {
        let mut value = [0; V8_LAYOUT_BYTES];
        value.copy_from_slice(layout.as_bytes());
        self.0.insert(tgid, value, 0).map_err(load_error)
    }

    pub fn forget(&mut self, tgid: u32) {
        let _ = self.0.remove(&tgid);
    }
}

pub struct GoLayouts(HashMap<MapData, u32, Bytes<GO_LAYOUT_BYTES>>);

impl GoLayouts {
    pub fn take(ebpf: &mut Ebpf) -> Result<Self, SamplerError> {
        let map = ebpf
            .take_map("GO_LAYOUTS")
            .ok_or_else(|| load_error("the program has no GO_LAYOUTS map"))?;
        Ok(Self(HashMap::try_from(map).map_err(load_error)?))
    }

    pub fn set(&mut self, tgid: u32, layout: &RawGoLayout) -> Result<(), SamplerError> {
        let mut value = [0; GO_LAYOUT_BYTES];
        value.copy_from_slice(layout.as_bytes());
        self.0.insert(tgid, value, 0).map_err(load_error)
    }

    pub fn forget(&mut self, tgid: u32) {
        let _ = self.0.remove(&tgid);
    }
}

/// A record of perf's holds less than 64 KB, and a stack is not all of it.
const MOST_STACK_BYTES: u32 = 63 << 10;

/// What to record of each sample.
#[derive(Debug, Clone, Copy)]
pub struct Sampled {
    pub kernel: bool,
    pub stack_bytes: u32,
}

fn object(stack_bytes: u32) -> Result<Ebpf, SamplerError> {
    object_with_loop_helper(stack_bytes, super::loop_helper())
}

fn object_with_loop_helper(stack_bytes: u32, loop_helper: u32) -> Result<Ebpf, SamplerError> {
    let cpus = aya::util::nr_cpus().map_err(|(_, error)| load_error(error))?;
    let at_instruction = perf::registers_at() == perf::RegistersAt::Instruction;
    let cpus = u32::try_from(cpus).unwrap_or(u32::MAX);
    EbpfLoader::new()
        .override_global("STACK_LIMIT", &stack_bytes.min(MOST_STACK_BYTES), true)
        .override_global("SHORT_STACK", &perf::SHORT_STACK_BYTES, true)
        .override_global("REGISTERS_AT_INSTRUCTION", &u32::from(at_instruction), true)
        .map_max_entries("MOMENTS", cpus)
        .map_max_entries("GO_SCRATCH", cpus)
        .override_global("loop_helper", &loop_helper, true)
        .map_max_entries("OUTPUT", cpus)
        .load(OBJECT)
        .map_err(load_error)
}

fn sampler_program(ebpf: &mut Ebpf) -> Result<&mut PerfEvent, SamplerError> {
    ebpf.program_mut("python_sample")
        .ok_or_else(|| load_error("the object has no python_sample program"))?
        .try_into()
        .map_err(load_error)
}

fn loaded_program(ebpf: &mut Ebpf) -> Result<&mut PerfEvent, SamplerError> {
    let program = sampler_program(ebpf)?;
    super::uninterrupted(|| program.load()).map_err(load_error)?;
    Ok(program)
}

pub fn verified_instructions(stack_bytes: u32) -> Result<u64, SamplerError> {
    let mut ebpf = object(stack_bytes)?;
    let program = loaded_program(&mut ebpf)?;
    let fd = program.fd().map_err(load_error)?;
    super::super::syscalls::bpf::fdinfo(fd.as_fd(), "verified_insns:")
        .ok_or_else(|| load_error("the kernel reports no verified_insns"))
}

pub fn verified_thin_instructions() -> Result<u64, SamplerError> {
    let mut ebpf = object(0)?;
    let program: &mut PerfEvent = ebpf
        .program_mut("thin_sample")
        .ok_or_else(|| load_error("the object has no thin_sample program"))?
        .try_into()
        .map_err(load_error)?;
    super::uninterrupted(|| program.load()).map_err(load_error)?;
    let fd = program.fd().map_err(load_error)?;
    super::super::syscalls::bpf::fdinfo(fd.as_fd(), "verified_insns:")
        .ok_or_else(|| load_error("the kernel reports no verified_insns"))
}

/// Controls in-kernel probabilistic sample thinning across two alternating 1-bit epochs.
///
/// Rotating `boundary` ahead by a `guard` window lets userspace read exact per-epoch
/// `raised`/`kept` counts without racing against in-flight `perf_event` NMIs.
pub struct Thin {
    _ebpf: Option<Ebpf>,
    maps: ThinMaps,
    state: RawShareConfig,
}

struct ThinMaps {
    share: Array<MapData, Bytes<SHARE_BYTES>>,
    counts: PerCpuArray<MapData, u64>,
}

impl std::fmt::Debug for Thin {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Thin").finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Epoch(u32);

impl Epoch {
    #[must_use]
    pub const fn next(self) -> Self {
        Self(self.0 ^ 1)
    }

    #[must_use]
    pub const fn odd(self) -> bool {
        self.0 == 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Shared {
    pub raised: u64,
    pub kept: u64,
}

impl Thin {
    pub fn unavailable() -> Option<String> {
        super::super::syscalls::bpf::Probe::read()
            .lacks_privileges()
            .map(|missing| {
                let setcap = super::super::syscalls::bpf::setcap_command();
                format!(
                    "keeping a share of samples needs CAP_BPF and CAP_PERFMON, and this process \
                     {missing}.\n  \
                     Grant capabilities once:\n    \
                     {setcap}\n  \
                     Or run in a unit with AmbientCapabilities=CAP_BPF CAP_PERFMON."
                )
            })
    }

    pub fn load(events: &perf::Events) -> Result<Self, SamplerError> {
        if let Some(why) = Self::unavailable() {
            return Err(SamplerError::Unavailable(why));
        }

        let mut ebpf = object(0)?;
        let program: &mut PerfEvent = ebpf
            .program_mut("thin_sample")
            .ok_or_else(|| load_error("the object has no thin_sample program"))?
            .try_into()
            .map_err(load_error)?;
        super::uninterrupted(|| program.load()).map_err(load_error)?;
        events
            .run_program(program.fd().map_err(load_error)?.as_fd())
            .map_err(SamplerError::Attach)?;
        let maps = ThinMaps::take(&mut ebpf)?;

        Ok(Self {
            _ebpf: Some(ebpf),
            maps,
            state: RawShareConfig::default(),
        })
    }

    fn write_state(&mut self) -> Result<(), SamplerError> {
        let mut raw = [0; SHARE_BYTES];
        raw.copy_from_slice(self.state.as_bytes());
        self.maps.share.set(0, raw, 0).map_err(load_error)
    }

    pub fn keep(&mut self, share: f64) -> Result<(), SamplerError> {
        debug_assert!(share > 0.0 && share <= 1.0, "a share of {share}");
        self.state.threshold = u64::from(threshold(share));
        self.state.enabled = 1;
        self.write_state()
    }

    pub fn close(&mut self, epoch: Epoch, boundary: u64, guard: u64) -> Result<(), SamplerError> {
        let next = u64::from(epoch.next().0);
        self.state.guard = guard;
        self.state.boundary = (boundary & !1) | next;
        self.state.enabled = 1;
        self.write_state()
    }

    pub fn shared(&self, epoch: Epoch) -> Result<Shared, SamplerError> {
        let sum = |index: u32| {
            self.maps
                .counts
                .get(&(epoch.0 * 2 + index), 0)
                .map(|cpus| cpus.iter().copied().sum())
                .map_err(load_error)
        };
        Ok(Shared {
            raised: sum(0)?,
            kept: sum(1)?,
        })
    }
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "a share scaled to the range of a u32"
)]
fn threshold(share: f64) -> u32 {
    if share >= 1.0 {
        return 0;
    }

    ((share * 4_294_967_296.0).round() as u64).clamp(1, u64::from(u32::MAX)) as u32
}

impl ThinMaps {
    fn take(ebpf: &mut Ebpf) -> Result<Self, SamplerError> {
        let mut take = |name: &str| {
            ebpf.take_map(name)
                .ok_or_else(|| load_error(format!("the program has no {name} map")))
        };

        Ok(Self {
            share: Array::try_from(take("SHARE")?).map_err(load_error)?,
            counts: PerCpuArray::try_from(take("SHARED")?).map_err(load_error)?,
        })
    }
}

pub struct Sampler {
    _ebpf: Ebpf,
    thin: Option<ThinMaps>,
    layouts: PythonLayouts,
    v8_layouts: V8Layouts,
    go_layouts: GoLayouts,
    unexeced: Array<MapData, u32>,
    threads: HashMap<MapData, u32, Bytes<THREAD_BYTES>>,
    lost: PerCpuArray<MapData, u64>,

    _outputs: Vec<perf::Output>,

    known: BTreeMap<u32, BTreeSet<u32>>,
}

impl std::fmt::Debug for Sampler {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Sampler")
            .field("known", &self.known)
            .finish_non_exhaustive()
    }
}

/// Writes a moment that asked for more than `keep` bytes of stack as if it had asked for
/// that. Returns whether `bytes` is one.
pub fn shorten_moment(bytes: &[u8], keep: usize, out: &mut Vec<u8>) -> bool {
    let Ok((mut record, _)) = RawMomentRecord::read_from_prefix(bytes) else {
        return false;
    };
    let (Ok(moment), Ok(asked)) = (decode_moment(bytes), u32::try_from(keep)) else {
        return false;
    };
    if record.asked <= asked {
        return false;
    }

    let stack = moment.stack.get(..keep).unwrap_or(moment.stack);
    record.asked = asked;
    record.header.size -= record.copied;
    record.copied = record.copied.min(asked);
    record.header.size += record.copied;
    out.extend_from_slice(record.as_bytes());
    out.extend_from_slice(stack);
    true
}

/// What had no room in the ring.
pub struct Unsent(PerCpuArray<MapData, u64>);

impl std::fmt::Debug for Unsent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_tuple("Unsent")
            .field(&self.counts())
            .finish()
    }
}

impl Unsent {
    /// How many samples lost most of their stack, and how many were lost whole.
    #[must_use]
    pub fn counts(&self) -> (u64, u64) {
        let sum = |which| {
            let counts = self.0.get(&which, 0);
            counts.map_or(0, |counts| counts.iter().copied().sum())
        };
        (sum(0), sum(1))
    }
}

/// A sampler the kernel has accepted, to run on events not opened yet.
pub struct Loaded(Ebpf);

impl Loaded {
    /// Whether perf need not copy the stacks as well.
    #[must_use]
    pub const fn copies_stacks(&self) -> bool {
        true
    }

    /// Returns the loaded `python_sample` BPF program descriptor so `perf` can
    /// attach it to each opened event immediately (before any `fork()` can
    /// inherit an event without the BPF program attached).
    #[must_use]
    pub fn program_fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        let program: &PerfEvent = self.0.program("python_sample")?.try_into().ok()?;
        let fd = program.fd().ok()?;
        Some(fd.as_fd())
    }
}

impl std::fmt::Debug for Loaded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Loaded").finish_non_exhaustive()
    }
}

impl Sampler {
    pub fn load(sampled: Sampled) -> Result<Loaded, SamplerError> {
        check_namespace()?;
        let probe = super::super::syscalls::bpf::Probe::read();
        if let Some(missing) = probe.lacks_privileges() {
            let setcap = super::super::syscalls::bpf::setcap_command();
            if sampled.kernel {
                return Err(SamplerError::Unavailable(format!(
                    "--kernel-stacks needs CAP_BPF and CAP_PERFMON, and this process {missing}.\n  \
                     Grant capabilities once:\n    \
                     {setcap}\n  \
                     Or run in a unit with AmbientCapabilities=CAP_BPF CAP_PERFMON."
                )));
            }
            return Err(SamplerError::Unavailable(format!(
                "walking Python and JavaScript frames with BPF needs CAP_BPF and CAP_PERFMON, \
                 and this process {missing}.\n  \
                 Grant capabilities once:\n    \
                 {setcap}\n  \
                 Or run in a unit with AmbientCapabilities=CAP_BPF CAP_PERFMON."
            )));
        }

        let mut ebpf = object(sampled.stack_bytes)?;
        loaded_program(&mut ebpf)?;
        Ok(Loaded(ebpf))
    }

    pub fn attach(
        Loaded(mut ebpf): Loaded,
        events: &perf::Events,
    ) -> Result<(Self, Vec<u64>), SamplerError> {
        let outputs = events.outputs()?;

        {
            let Some(Map::PerfEventArray(array)) = ebpf.map("OUTPUT") else {
                return Err(load_error("the program has no OUTPUT array"));
            };

            for output in &outputs {
                perf::sys::set_output_slot(array.fd().as_fd(), output.cpu, &output.fd)
                    .map_err(SamplerError::Attach)?;
            }
        }

        let program = sampler_program(&mut ebpf)?;
        events
            .run_program(program.fd().map_err(load_error)?.as_fd())
            .map_err(SamplerError::Attach)?;

        // Inherit layouts across fork and reclaim them on exec/exit in-kernel so
        // short-lived forked children never lose their initial interpreted frames.
        if let Ok(btf) = Btf::from_sys_fs() {
            for (name, tracepoint) in [
                ("sampler_fork", "sched_process_fork"),
                ("sampler_exec", "sched_process_exec"),
                ("sampler_exit", "sched_process_exit"),
            ] {
                match ebpf
                    .program_mut(name)
                    .ok_or_else(|| load_error(format!("the object has no {name} program")))
                    .and_then(|program| {
                        TryInto::<&mut BtfTracePoint>::try_into(program).map_err(load_error)
                    })
                    .and_then(|program| {
                        super::uninterrupted(|| program.load(tracepoint, &btf))
                            .map_err(load_error)?;
                        program.attach().map_err(load_error)
                    }) {
                    Ok(_) => {}
                    Err(error) => {
                        record!("python sampler: skipping {name} ({tracepoint}): {error}");
                        drop(error);
                    }
                }
            }
        }

        let mut take = |name: &str| {
            ebpf.take_map(name)
                .ok_or_else(|| load_error(format!("the program has no {name} map")))
        };

        let layouts = PythonLayouts(HashMap::try_from(take("LAYOUTS")?).map_err(load_error)?);
        let v8_layouts = V8Layouts(HashMap::try_from(take("V8_LAYOUTS")?).map_err(load_error)?);
        let go_layouts = GoLayouts(HashMap::try_from(take("GO_LAYOUTS")?).map_err(load_error)?);
        let unexeced = Array::try_from(take("UNEXECED")?).map_err(load_error)?;
        let threads = HashMap::try_from(take("THREADS")?).map_err(load_error)?;
        let lost = PerCpuArray::try_from(take("LOST")?).map_err(load_error)?;
        let unsent = PerCpuArray::try_from(take("UNSENT")?).map_err(load_error)?;
        let thin = Some(ThinMaps::take(&mut ebpf)?);
        events.count_unsent(Unsent(unsent));
        let ids = outputs.iter().map(|output| output.id).collect();
        record!("python sampler: attached, {} outputs", outputs.len());

        Ok((
            Self {
                _ebpf: ebpf,
                thin,
                layouts,
                v8_layouts,
                go_layouts,
                unexeced,
                threads,
                lost,
                _outputs: outputs,
                known: BTreeMap::new(),
            },
            ids,
        ))
    }

    pub fn thin(&mut self) -> Option<Thin> {
        self.thin.take().map(|maps| Thin {
            _ebpf: None,
            maps,
            state: RawShareConfig::default(),
        })
    }

    pub fn set_layout(&mut self, tgid: u32, layout: &RawPyLayout) -> Result<(), SamplerError> {
        self.layouts.set(tgid, layout)
    }

    pub fn set_v8_layout(&mut self, tgid: u32, layout: &RawV8Layout) -> Result<(), SamplerError> {
        self.v8_layouts.set(tgid, layout)
    }

    pub fn set_go_layout(&mut self, tgid: u32, layout: &RawGoLayout) -> Result<(), SamplerError> {
        self.go_layouts.set(tgid, layout)
    }

    /// Marks `tgid` as having a pre-exec layout loaded so `sampler_exec` keeps
    /// it across the launched process's initial `execve`.
    pub fn preserve_first_exec(&mut self, tgid: u32) {
        let _ = self.unexeced.set(0, tgid, 0);
    }

    pub fn set_threads(
        &mut self,
        tgid: u32,
        threads: &[(u32, u64, u64)],
    ) -> Result<(), SamplerError> {
        let now: BTreeSet<u32> = threads.iter().map(|&(tid, _, _)| tid).collect();
        let before = self.known.insert(tgid, now.clone()).unwrap_or_default();
        for gone in before.difference(&now) {
            let _ = self.threads.remove(gone);
        }

        for &(tid, state, native) in threads {
            let mut value = [0; THREAD_BYTES];
            value.copy_from_slice(RawPyThread { state, native }.as_bytes());
            self.threads.insert(tid, value, 0).map_err(load_error)?;
        }

        Ok(())
    }

    pub fn forget(&mut self, tgid: u32) {
        for tid in self.known.remove(&tgid).unwrap_or_default() {
            let _ = self.threads.remove(&tid);
        }

        self.layouts.forget(tgid);
        self.v8_layouts.forget(tgid);
        self.go_layouts.forget(tgid);
    }

    pub fn lost(&self) -> Result<u64, SamplerError> {
        self.lost
            .get(&0, 0)
            .map(|counts| counts.iter().copied().sum())
            .map_err(load_error)
    }
}

#[cfg(test)]
#[path = "sampler_tests.rs"]
mod tests;
