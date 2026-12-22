//! `eBPF` `perf_event` sampler that walks `CPython` and `V8` stacks in-kernel and optionally
//! thins samples using an epoch-guarded probability threshold.

use std::collections::{BTreeMap, BTreeSet};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;

use aya::maps::{Array, HashMap, Map, MapData, PerCpuArray};
use aya::programs::PerfEvent;
use aya::{Ebpf, EbpfLoader};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

use super::super::perf;
#[cfg(test)]
use crate::process_atlas::sampler_wire::{
    ABSENT, RECORD_GO_STACK, RECORD_PY_STACK, RECORD_V8_STACK, RawGoStackRecord, RawKernelSample,
    RawPyStackRecord, RawRecord, RawV8StackRecord, V8_ISOLATE_OFFSET, V8_ISOLATE_SLOT,
};
pub use crate::process_atlas::sampler_wire::{
    Gil, GoEnd, GoStack, Malformed, NO_OFFSET, PyStack, RawGoLayout, RawPyFrame, RawPyLayout,
    RawV8Frame, RawV8Layout, StackEnd, V8End, V8Isolate, V8Stack, decode, decode_go, decode_v8,
    go_layout, is_go, is_v8, kernel_syscall, layout, process_layout, v8_layout,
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

    #[error("loading the BPF program for Python stacks failed: {0}")]
    Load(String),

    #[error(transparent)]
    Events(#[from] perf::OpenError),

    #[error("attaching the BPF program for Python stacks to the perf events failed: {0}")]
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
        Ok(false) => Err(SamplerError::Unavailable("walking Python and JavaScript frames with BPF requires the recorder in the initial PID namespace; run it on the host, or record with --snapshots 10ms".into())),
        Err(error) => Err(SamplerError::Unavailable(format!("cannot prove the recorder uses the initial PID namespace, which walking Python and JavaScript frames with BPF requires: {error}; record with --snapshots 10ms"))),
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
            format!(
                "this process {missing}, which naming them needs; run `{setcap}` or record with \
                 --snapshots 10ms to read them as the program runs"
            )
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

fn object(kernel: bool) -> Result<Ebpf, SamplerError> {
    let cpus = aya::util::nr_cpus().map_err(|(_, error)| load_error(error))?;
    EbpfLoader::new()
        .override_global("KERNEL_SAMPLES", &u32::from(kernel), true)
        .override_global("loop_helper", &super::loop_helper(), true)
        .map_max_entries("OUTPUT", u32::try_from(cpus).unwrap_or(u32::MAX))
        .load(OBJECT)
        .map_err(load_error)
}

fn loaded_program(ebpf: &mut Ebpf) -> Result<&mut PerfEvent, SamplerError> {
    let program: &mut PerfEvent = ebpf
        .program_mut("python_sample")
        .ok_or_else(|| load_error("the object has no python_sample program"))?
        .try_into()
        .map_err(load_error)?;
    super::uninterrupted(|| program.load()).map_err(load_error)?;
    Ok(program)
}

pub fn verified_instructions(kernel: bool) -> Result<u64, SamplerError> {
    let mut ebpf = object(kernel)?;
    let program = loaded_program(&mut ebpf)?;
    let fd = program.fd().map_err(load_error)?;
    super::super::syscalls::bpf::fdinfo(fd.as_fd(), "verified_insns:")
        .ok_or_else(|| load_error("the kernel reports no verified_insns"))
}

pub fn verified_thin_instructions() -> Result<u64, SamplerError> {
    let mut ebpf = object(false)?;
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

        let mut ebpf = object(false)?;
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

impl Sampler {
    pub fn load(events: &perf::Events, kernel: bool) -> Result<(Self, Vec<u64>), SamplerError> {
        check_namespace()?;
        let probe = super::super::syscalls::bpf::Probe::read();
        if let Some(missing) = probe.lacks_privileges() {
            let setcap = super::super::syscalls::bpf::setcap_command();
            if kernel {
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
                 Or run in a unit with AmbientCapabilities=CAP_BPF CAP_PERFMON, or pass \
                 --snapshots 10ms to read frames without privilege."
            )));
        }

        let mut ebpf = object(kernel)?;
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

        let program = loaded_program(&mut ebpf)?;
        events
            .run_program(program.fd().map_err(load_error)?.as_fd())
            .map_err(SamplerError::Attach)?;

        let mut take = |name: &str| {
            ebpf.take_map(name)
                .ok_or_else(|| load_error(format!("the program has no {name} map")))
        };

        let layouts = PythonLayouts(HashMap::try_from(take("LAYOUTS")?).map_err(load_error)?);
        let v8_layouts = V8Layouts(HashMap::try_from(take("V8_LAYOUTS")?).map_err(load_error)?);
        let go_layouts = GoLayouts(HashMap::try_from(take("GO_LAYOUTS")?).map_err(load_error)?);
        let threads = HashMap::try_from(take("THREADS")?).map_err(load_error)?;
        let lost = PerCpuArray::try_from(take("LOST")?).map_err(load_error)?;
        let thin = Some(ThinMaps::take(&mut ebpf)?);
        let ids = outputs.iter().map(|output| output.id).collect();
        record!("python sampler: attached, {} outputs", outputs.len());

        Ok((
            Self {
                _ebpf: ebpf,
                thin,
                layouts,
                v8_layouts,
                go_layouts,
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
