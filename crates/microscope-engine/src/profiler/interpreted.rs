//! Pairs BPF-collected Python and V8 stack walks with `perf` samples, resolves
//! frame metadata from live target memory, and synthesizes GIL and V8 isolate
//! label spans.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use foldhash::HashMap;

use crate::capture::CaptureBuilder;
use crate::capture::records::{NONE, Zone};
use crate::debug_info::DebugInfo;
use crate::model::{Pid, Tid};
use crate::process_atlas::sampler_wire::{self as sampler, Gil, V8End, V8Isolate};
pub(super) use crate::process_atlas::{
    LiveStop, PlacedFrame, Sampled, positions, read_record_with,
};
use crate::profiler::perf_decode as decode;
use crate::runtime_model::thread_ids::ThreadIds;
use crate::runtime_model::{self, RuntimeImage, RuntimeModel, SampledCodeFrame};
use crate::{LoadBias, LoadedModule, VirtualAddress};
use microscope_lang_python::PythonLayout;

pub(super) const PAIRING_SLACK: u64 = 10_000_000;

const GIL: &str = "gil";

const ISOLATE: &str = "isolate";

#[derive(Clone)]
struct Runtime {
    bias: LoadBias,
    kind: Kind,
}

#[derive(Clone)]
enum Kind {
    Python {
        model: Arc<dyn RuntimeModel>,
        layout: Result<Box<PythonLayout>, Arc<str>>,
        state: Option<VirtualAddress>,
    },

    V8 {
        model: Arc<dyn RuntimeModel>,
        layout: Result<sampler::RawV8Layout, String>,
        unplaced: Option<Arc<str>>,
    },

    Go {
        layout: sampler::RawGoLayout,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeAt {
    Generated,

    Runtime(crate::ImageAddress),
}

struct Found {
    mappings: u64,
    runtime: Option<Runtime>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Span {
    value: Box<str>,
    start: i64,
    end: i64,
}

/// Assigns stable sequential IDs to V8 isolate pointers while distinguishing
/// address reuse after all threads holding a prior isolate have exited.
#[derive(Debug, Default)]
struct IsolateNumbers {
    last: u64,

    numbers: BTreeMap<u64, (u64, BTreeSet<Tid>)>,

    held: BTreeMap<Tid, u64>,
}

impl IsolateNumbers {
    fn number(&mut self, tid: Tid, address: u64) -> Option<u64> {
        if address == 0 {
            self.held.remove(&tid);
            return None;
        }
        let held = &self.held;
        let known = self.numbers.get_mut(&address).filter(|(_, holders)| {
            holders.contains(&tid)
                || holders
                    .iter()
                    .any(|holder| held.get(holder) == Some(&address))
        });
        let number = if let Some((number, holders)) = known {
            holders.insert(tid);
            *number
        } else {
            let number = self.last.checked_add(1)?;
            self.last = number;
            self.numbers
                .insert(address, (number, BTreeSet::from([tid])));
            number
        };
        self.held.insert(tid, address);
        Some(number)
    }

    fn exited(&mut self, tid: Tid) {
        self.held.remove(&tid);
        self.numbers.retain(|_, (_, holders)| {
            holders.remove(&tid);
            !holders.is_empty()
        });
    }
}

pub(super) type RecordKey = (Tid, u32, u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkedRuntime {
    Python,
    V8,
    Go,
}

#[derive(Debug, Clone)]
pub enum Layout {
    Python(sampler::RawPyLayout),
    V8(sampler::RawV8Layout),
    Go(sampler::RawGoLayout),
}

#[derive(Debug, Clone)]
pub struct Walked {
    pub pid: u32,
    pub runtime: WalkedRuntime,
    pub program: u64,
    pub layout: Result<Layout, String>,
    pub threads: Vec<(u32, u64, u64)>,
    pub gaps: Vec<Arc<str>>,
}

const NAMING_BLOCK: usize = 4096;

pub(super) struct Interpreted {
    pub(super) outputs: Vec<u64>,
    access_table: crate::process_atlas::ProcessAccessTable,
    found: BTreeMap<Pid, Found>,

    spans: BTreeMap<(u32, &'static str), Span>,
    isolates: BTreeMap<Pid, IsolateNumbers>,

    drained: BTreeMap<RecordKey, Drained>,

    named: HashMap<(Pid, NamedFrame), Option<Vec<crate::RecordedFrame>>>,

    memory: HashMap<Pid, crate::runtime_model::StopMemory>,
    early: BTreeMap<Pid, (u64, Walked)>,
    early_python: BTreeMap<Pid, (LoadBias, Arc<microscope_lang_python::EarlyPythonNaming>)>,
    early_v8: BTreeMap<Pid, (LoadBias, Arc<microscope_lang_node::EarlyV8Naming>)>,
    fork_parent: BTreeMap<Pid, Pid>,
    fresh: Vec<Walked>,
    runtimes: HashMap<(std::path::PathBuf, u64), EarlyRuntime>,
}

#[derive(Clone)]
enum EarlyRuntime {
    None,
    Python(Arc<microscope_lang_python::PythonEarlyRuntime>),
    V8(Arc<microscope_lang_node::V8EarlyRuntime>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct NamedFrame {
    after_call: bool,
    generated: bool,
    function: u64,
    shared: u64,
    script: u64,
    script_id: u64,
    literal_id: i32,
    bytecode: u64,
    bytecode_offset: u64,
}

impl NamedFrame {
    const fn of(frame: &SampledCodeFrame) -> Self {
        Self {
            after_call: frame.after_call,
            generated: frame.generated,
            function: frame.function,
            shared: frame.shared,
            script: frame.script,
            script_id: frame.script_id,
            literal_id: frame.literal_id,
            bytecode: frame.bytecode,
            bytecode_offset: frame.bytecode_offset,
        }
    }
}

enum V8CodeOwner {
    Model(Arc<dyn RuntimeModel>),
    Early(Arc<microscope_lang_node::EarlyV8Naming>),
}

impl V8CodeOwner {
    fn owns_code(&self, address: crate::ImageAddress) -> bool {
        match self {
            Self::Model(model) => model.jit_code().is_some_and(|jit| jit.owns_code(address)),
            Self::Early(early) => early.owns_code(address),
        }
    }
}

enum Drained {
    Read(Sampled),

    V8(DrainedV8, V8CodeOwner),
}

fn cache_named(
    cache: &mut HashMap<(Pid, NamedFrame), Option<Vec<crate::RecordedFrame>>>,
    pid: Pid,
    frame: &SampledCodeFrame,
    describe: impl FnOnce() -> Option<Vec<crate::RecordedFrame>>,
) -> Option<Vec<crate::RecordedFrame>> {
    let key = (pid, NamedFrame::of(frame));
    if let Some(cached) = cache.get(&key) {
        return cached.clone();
    }
    let resolved = describe();
    let transient = resolved
        .as_ref()
        .is_some_and(|frames| frames.iter().any(|frame| frame.problem.is_some()));
    if !transient {
        cache.insert(key, resolved.clone());
    }
    resolved
}

impl Interpreted {
    #[cfg(test)]
    pub(super) fn new(outputs: Vec<u64>) -> Self {
        Self::with_access_table(outputs, crate::process_atlas::ProcessAccessTable::default())
    }

    pub(super) fn with_access_table(
        outputs: Vec<u64>,
        access_table: crate::process_atlas::ProcessAccessTable,
    ) -> Self {
        Self {
            outputs,
            access_table,
            found: BTreeMap::new(),
            spans: BTreeMap::new(),
            isolates: BTreeMap::new(),
            drained: BTreeMap::new(),
            named: HashMap::default(),
            memory: HashMap::default(),
            early: BTreeMap::new(),
            early_python: BTreeMap::new(),
            early_v8: BTreeMap::new(),
            fork_parent: BTreeMap::new(),
            fresh: Vec::new(),
            runtimes: HashMap::default(),
        }
    }

    #[allow(
        clippy::missing_const_for_fn,
        reason = "non-const on macOS where replacing ProcessAccessTable drops an Arc"
    )]
    pub(super) fn set_access_table(
        &mut self,
        access_table: crate::process_atlas::ProcessAccessTable,
    ) {
        self.access_table = access_table;
    }

    fn early_runtime_for(&mut self, file: std::path::PathBuf, inode: u64) -> EarlyRuntime {
        self.runtimes
            .entry((file, inode))
            .or_insert_with_key(|(file, _)| {
                microscope_lang_python::python_early_runtime(file).map_or_else(
                    || {
                        microscope_lang_node::v8_early_runtime(file)
                            .map_or(EarlyRuntime::None, |v8| EarlyRuntime::V8(Arc::new(v8)))
                    },
                    |python| EarlyRuntime::Python(Arc::new(python)),
                )
            })
            .clone()
    }

    pub(super) fn warm_early(&mut self, path: &std::path::Path, inode: u64) {
        let _ = self.early_runtime_for(path.to_path_buf(), inode);
    }

    pub(super) fn mapped_early(&mut self, mmap: &decode::Mmap<'_>, program: u64) {
        if self.early.contains_key(&mmap.pid) {
            return;
        }

        let Some((file, bias)) = crate::backend::identify_mmap(mmap) else {
            return;
        };
        let walked = match self.early_runtime_for(file, mmap.inode.unwrap_or(0)) {
            EarlyRuntime::None => return,
            EarlyRuntime::Python(early) => {
                let (runtime, code_type) = early.as_ref();
                if let Some(naming) =
                    microscope_lang_python::EarlyPythonNaming::new(runtime, *code_type)
                {
                    self.early_python.insert(mmap.pid, (bias, Arc::new(naming)));
                }
                let layout = sampler::process_layout(
                    runtime.layout.as_ref().map_err(AsRef::as_ref),
                    bias.load(runtime.runtime.start),
                    mmap.pid.get(),
                )
                .map(Layout::Python);
                Walked {
                    pid: mmap.pid.get(),
                    runtime: WalkedRuntime::Python,
                    program,
                    layout,
                    threads: Vec::new(),
                    gaps: Vec::new(),
                }
            }
            EarlyRuntime::V8(early) => {
                let (v8, isolate, builtins) = early.as_ref();
                if let Some(naming) = microscope_lang_node::EarlyV8Naming::new(v8, *builtins) {
                    self.early_v8.insert(mmap.pid, (bias, Arc::new(naming)));
                }
                let (layout, unplaced) = bind_v8_layout(&v8.layout, isolate.as_ref(), Some(bias));
                Walked {
                    pid: mmap.pid.get(),
                    runtime: WalkedRuntime::V8,
                    program,
                    layout: layout.map(Layout::V8),
                    threads: Vec::new(),
                    gaps: unplaced.into_iter().collect(),
                }
            }
        };
        self.fresh.push(walked.clone());
        self.early.insert(mmap.pid, (mmap.time, walked));
    }

    pub(super) fn take_early(&mut self) -> Vec<Walked> {
        std::mem::take(&mut self.fresh)
    }

    pub(super) fn early_unknown(&self, known: impl Fn(Pid) -> bool) -> Vec<Walked> {
        self.early
            .iter()
            .filter(|&(&pid, _)| !known(pid))
            .map(|(_, (_, walked))| walked.clone())
            .collect()
    }

    pub(super) fn forget_early(&mut self, pid: Pid, time: u64) {
        if self
            .early
            .get(&pid)
            .is_some_and(|&(mapped, _)| mapped < time)
        {
            self.early.remove(&pid);
            self.early_python.remove(&pid);
            self.early_v8.remove(&pid);
            self.fork_parent.remove(&pid);
        }
    }

    /// Inherits runtime discovery and shared code-object caches across `fork()`.
    ///
    /// A forked child starts with its parent's exact memory layout, so sharing
    /// `EarlyPythonNaming` / `RuntimeModel` and remembering `fork_parent` lets
    /// userspace resolve BPF-walked frames immediately—even for short-lived
    /// children that exit before userspace drains their samples.
    pub(super) fn forked(&mut self, parent: Pid, child: Pid) {
        if child == parent {
            return;
        }
        self.fork_parent.insert(child, parent);
        if let Some(early) = self.early_python.get(&parent).cloned() {
            self.early_python.entry(child).or_insert(early);
        }
        if let Some(early) = self.early_v8.get(&parent).cloned() {
            self.early_v8.entry(child).or_insert(early);
        }
        if let Some(found) = self.found.get(&parent) {
            let inherited = Found {
                mappings: found.mappings,
                runtime: found.runtime.clone(),
            };
            self.found.entry(child).or_insert(inherited);
        }
    }

    pub(super) fn batch(&mut self) {
        self.named.clear();
        self.memory.clear();
    }

    pub(super) fn stale(&self, pid: Pid, mappings: u64) -> bool {
        self.found
            .get(&pid)
            .is_none_or(|found| found.mappings != mappings)
    }

    pub(super) fn find(&mut self, pid: Pid, mappings: u64, modules: &[(LoadedModule, DebugInfo)]) {
        let runtime = modules.iter().find_map(|(loaded, info)| {
            if loaded.window.is_some() {
                return None;
            }
            let image: Arc<dyn RuntimeImage + Send + Sync> = Arc::clone(&info.image) as _;
            if let Some(kind) = v8_runtime(&image, Some(loaded.load_bias)) {
                return Some(Runtime {
                    bias: loaded.load_bias,
                    kind,
                });
            }
            if let Some(python) = microscope_lang_python::runtime_from_runtime_image(image.as_ref())
            {
                let state = loaded.load_bias.load(python.runtime.start);
                if let Some(existing) = self
                    .found
                    .get(&pid)
                    .and_then(|found| found.runtime.as_ref())
                    .filter(|rt| {
                        rt.bias == loaded.load_bias
                            && matches!(rt.kind, Kind::Python { state: s, .. } if s == state)
                    })
                {
                    return Some(existing.clone());
                }
                let stop =
                    LiveStop::with_access(self.access_table.access(pid.get()), loaded.load_bias);
                let model = crate::runtime_extensions::detect_runtimes(&image)
                    .into_iter()
                    .flatten()
                    .find(|model| {
                        model
                            .interpreted_runtime()
                            .and_then(|interp| interp.walked_threads(&stop))
                            .is_some()
                    })?;
                return Some(Runtime {
                    bias: loaded.load_bias,
                    kind: Kind::Python {
                        model,
                        layout: python.layout.map(Box::new),
                        state,
                    },
                });
            }
            let go = runtime_model::go_stack_layout(image.as_ref())?.ok()?;
            let layout = sampler::go_layout(&go, Some(loaded.load_bias)).ok()?;
            Some(Runtime {
                bias: loaded.load_bias,
                kind: Kind::Go { layout },
            })
        });

        if let Some(found) = &runtime {
            if !matches!(found.kind, Kind::Python { .. }) {
                self.early_python.remove(&pid);
            }
            self.early_v8.remove(&pid);
        }
        self.found.insert(pid, Found { mappings, runtime });
    }

    pub(super) fn has_runtime(&self, pid: Pid) -> bool {
        self.found
            .get(&pid)
            .is_some_and(|found| found.runtime.is_some())
            || self.early_python.contains_key(&pid)
            || self.early_v8.contains_key(&pid)
    }

    pub(super) fn activation(&self, pid: Pid, name: &str, inner: Option<&str>) -> bool {
        self.found
            .get(&pid)
            .and_then(|found| found.runtime.as_ref())
            .is_some_and(|runtime| match &runtime.kind {
                Kind::Python { model, .. } | Kind::V8 { model, .. } => model
                    .interpreted_runtime()
                    .is_some_and(|interp| interp.activation(name, inner)),
                Kind::Go { .. } => false,
            })
    }

    pub(super) fn forget(&mut self, pid: Pid) {
        self.found.remove(&pid);
        self.isolates.remove(&pid);
        self.fork_parent.remove(&pid);
    }

    pub(super) fn thread_exited(&mut self, pid: Pid, tid: Tid) {
        if let Some(numbers) = self.isolates.get_mut(&pid) {
            numbers.exited(tid);
        }
    }

    pub(super) fn drained(
        &mut self,
        pid: Pid,
        key: RecordKey,
        record: &[u8],
        code: &dyn Fn(u64) -> Option<CodeAt>,
    ) {
        if self.drained.contains_key(&key) {
            return;
        }

        let aligned = record.to_vec();
        let proc_access = self.access_table.access(pid.get());
        let drained = if let Some((bias, early)) = self.early_python.get(&pid).cloned() {
            Drained::Read(self.read_python_with_fork_fallback(
                pid,
                bias,
                Some(&aligned),
                |stop, frames| early.sampled_frames(stop, frames),
            ))
        } else if let Some(runtime) = self
            .found
            .get(&pid)
            .and_then(|found| found.runtime.as_ref())
        {
            let stop = LiveStop::with_access(proc_access, runtime.bias);
            match &runtime.kind {
                Kind::Python { model, .. } => Drained::Read(self.read_python_with_fork_fallback(
                    pid,
                    runtime.bias,
                    Some(&aligned),
                    |stop, frames| {
                        model
                            .interpreted_runtime()
                            .map(|interp| interp.sampled_frames(stop, frames))
                            .unwrap_or_default()
                    },
                )),
                Kind::V8 { model, .. } => {
                    let blocks = self.memory.entry(pid).or_insert_with(|| {
                        crate::runtime_model::StopMemory::with_block(NAMING_BLOCK)
                    });
                    let stop = stop.through(blocks);
                    let named = &mut self.named;
                    let mut name = |frame: &SampledCodeFrame| {
                        cache_named(named, pid, frame, || {
                            model
                                .jit_code()
                                .and_then(|jit| jit.sampled_code_frame(&stop, frame))
                        })
                    };
                    v8_record(Some(&aligned))
                        .and_then(|stack| {
                            drain_v8(
                                &stack,
                                &|address| owner(model.as_ref(), code, address),
                                &mut name,
                            )
                        })
                        .map_or(Drained::Read(Sampled::Unknown), |drained| {
                            Drained::V8(drained, V8CodeOwner::Model(Arc::clone(model)))
                        })
                }
                Kind::Go { .. } => return,
            }
        } else if let Some((bias, early)) = self.early_v8.get(&pid).cloned() {
            let stop = LiveStop::with_access(proc_access, bias);
            let blocks = self
                .memory
                .entry(pid)
                .or_insert_with(|| crate::runtime_model::StopMemory::with_block(NAMING_BLOCK));
            let stop = stop.through(blocks);
            let named = &mut self.named;
            let mut name = |frame: &SampledCodeFrame| {
                cache_named(named, pid, frame, || early.sampled_code_frame(&stop, frame))
            };
            v8_record(Some(&aligned))
                .and_then(|stack| {
                    drain_v8(
                        &stack,
                        &|address| owner_with(|img| early.owns_code(img), code, address),
                        &mut name,
                    )
                })
                .map_or(Drained::Read(Sampled::Unknown), |drained| {
                    Drained::V8(drained, V8CodeOwner::Early(early))
                })
        } else {
            return;
        };
        self.drained.insert(key, drained);
    }

    pub(super) fn dropped(&mut self, key: RecordKey) {
        self.drained.remove(&key);
    }

    pub(super) fn paired(
        &mut self,
        pid: Pid,
        record: Option<(RecordKey, &[u8])>,
        code: &dyn Fn(u64) -> Option<CodeAt>,
        natives: &[crate::unwind::sample::SampledFrame],
    ) -> Sampled {
        match record.and_then(|(key, _)| self.drained.remove(&key)) {
            Some(Drained::Read(sampled)) => sampled,
            Some(Drained::V8(drained, model)) => drained.settle(
                &|address| owner_with(|img| model.owns_code(img), code, address),
                natives,
            ),
            None => self.sampled(pid, record.map(|(_, bytes)| bytes), code, natives),
        }
    }

    pub(super) fn native_v8(
        &self,
        pid: Pid,
        code: &dyn Fn(u64) -> Option<CodeAt>,
        symbol: &dyn Fn(u64) -> Option<Arc<str>>,
        address: VirtualAddress,
    ) -> crate::process_atlas::NativeV8 {
        let Some(model) = self
            .found
            .get(&pid)
            .and_then(|found| found.runtime.as_ref())
            .and_then(|runtime| match &runtime.kind {
                Kind::V8 { model, .. } => Some(model.as_ref()),
                Kind::Python { .. } | Kind::Go { .. } => None,
            })
        else {
            return crate::process_atlas::NativeV8::None;
        };
        match owner(model, code, address.get()) {
            Some(Owner::Generated) => crate::process_atlas::NativeV8::Active,
            Some(Owner::Builtins) => {
                if symbol(address.get())
                    .as_deref()
                    .is_some_and(crate::process_atlas::is_v8_entry_builtin)
                {
                    crate::process_atlas::NativeV8::Entry
                } else {
                    crate::process_atlas::NativeV8::Active
                }
            }
            Some(Owner::Unknown) | None => crate::process_atlas::NativeV8::None,
        }
    }

    fn sampled(
        &self,
        pid: Pid,
        record: Option<&[u8]>,
        code: &dyn Fn(u64) -> Option<CodeAt>,
        natives: &[crate::unwind::sample::SampledFrame],
    ) -> Sampled {
        let Some(runtime) = self
            .found
            .get(&pid)
            .and_then(|found| found.runtime.as_ref())
        else {
            return Sampled::None;
        };

        let stop = LiveStop::with_access(self.access_table.access(pid.get()), runtime.bias);
        match &runtime.kind {
            Kind::Python { model, .. } => match self.early_python.get(&pid) {
                Some((bias, early)) if *bias == runtime.bias => self
                    .read_python_with_fork_fallback(pid, *bias, record, |s, f| {
                        early.sampled_frames(s, f)
                    }),
                _ => self.read_python_with_fork_fallback(pid, runtime.bias, record, |s, f| {
                    model
                        .interpreted_runtime()
                        .map(|interp| interp.sampled_frames(s, f))
                        .unwrap_or_default()
                }),
            },
            Kind::V8 { model, .. } => read_v8_record(model.as_ref(), &stop, record, code, natives),
            Kind::Go { .. } => Sampled::None,
        }
    }

    /// Reads a BPF-walked Python stack from `pid`, falling back up the un-exec'd
    /// `fork_parent` chain if `pid` already exited before userspace drained the
    /// sample. Safe because every code-object lookup checks the BPF-captured
    /// `(qualname, linetable, first_line)` proof against the target memory.
    fn read_python_with_fork_fallback(
        &self,
        pid: Pid,
        bias: LoadBias,
        record: Option<&[u8]>,
        read_frames: impl Fn(
            &LiveStop<'_>,
            &[runtime_model::SampledFrame],
        ) -> (Vec<runtime_model::InterpretedFrame>, Option<Arc<str>>),
    ) -> Sampled {
        let stop = LiveStop::with_access(self.access_table.access(pid.get()), bias);
        let first = read_record_with(&read_frames, &stop, record);
        let has_problem = matches!(
            &first,
            Sampled::Frames { frames, .. } if frames.iter().any(|f| f.problem.is_some())
        );
        if !has_problem {
            return first;
        }
        let mut cur = pid;
        for _ in 0..8 {
            let Some(&parent) = self.fork_parent.get(&cur) else {
                break;
            };
            let parent_stop = LiveStop::with_access(self.access_table.access(parent.get()), bias);
            let retry = read_record_with(&read_frames, &parent_stop, record);
            if matches!(
                &retry,
                Sampled::Frames { frames, .. } if frames.iter().all(|f| f.problem.is_none())
            ) {
                return retry;
            }
            cur = parent;
        }
        first
    }

    /// When the in-kernel `%rbp` walker stopped immediately (`frames.is_empty()`,
    /// `unreadable == true`) because a no-frame-pointer leaf (e.g. Debian/Alpine
    /// `libc.so.6` `malloc`/`vsnprintf`) clobbered `%rbp`, re-walk the V8 frames
    /// from the innermost DWARF-unwound V8 frame pointer using the sample's
    /// captured stack copy plus live heap reads.
    pub(super) fn recover_v8_from_stack(
        &self,
        pid: Pid,
        tid: crate::model::Tid,
        code: &dyn Fn(u64) -> Option<CodeAt>,
        natives: &[crate::unwind::sample::SampledFrame],
        stack_copy: Option<(u64, &[u8])>,
    ) -> Option<Sampled> {
        let (sp, bytes) = stack_copy.filter(|(_, bytes)| !bytes.is_empty())?;
        let runtime = self.found.get(&pid)?.runtime.as_ref()?;
        let Kind::V8 { model, layout, .. } = &runtime.kind else {
            return None;
        };
        let Ok(raw_layout) = layout else {
            return None;
        };
        let stack_end = sp.saturating_add(bytes.len() as u64);
        let seed = natives.iter().find_map(|frame| {
            let fp = frame.frame_pointer?;
            if fp < sp || fp >= stack_end {
                return None;
            }
            matches!(
                owner(model.as_ref(), code, frame.address.get()),
                Some(Owner::Generated | Owner::Builtins)
            )
            .then_some((fp, frame.address.get()))
        })?;

        let access = self.access_table.access(pid.get());
        let read = |address: u64, dst: &mut [u8]| -> bool {
            if let Some(off) = address.checked_sub(sp)
                && let Ok(off) = usize::try_from(off)
                && let Some(slice) = bytes.get(off..off.saturating_add(dst.len()))
            {
                dst.copy_from_slice(slice);
                return true;
            }
            access
                .read_memory(address, dst)
                .is_ok_and(|n| n == dst.len())
        };
        let mut raw = Vec::new();
        crate::process_atlas::interpreted_walk::walk_v8(
            raw_layout,
            crate::process_atlas::interpreted_walk::V8WalkThread {
                capture_tid: tid.get(),
                pid: pid.get(),
                fp: seed.0,
                pc: seed.1,
                tsd_base: 0,
            },
            &read,
            &mut raw,
        );
        let stop = LiveStop::with_access(access, runtime.bias);
        let recovered = read_v8_record(model.as_ref(), &stop, Some(&raw), code, natives);
        match &recovered {
            Sampled::Placed { frames, .. } if !frames.is_empty() => Some(recovered),
            _ => None,
        }
    }

    pub(super) fn walked(&self, pid: Pid, program: u64) -> Option<Walked> {
        let Some(runtime) = self
            .found
            .get(&pid)
            .and_then(|found| found.runtime.as_ref())
        else {
            return self.early.get(&pid).map(|(_, walked)| walked.clone());
        };
        let (model, layout, state) = match &runtime.kind {
            Kind::V8 {
                layout, unplaced, ..
            } => {
                return Some(Walked {
                    pid: pid.get(),
                    runtime: WalkedRuntime::V8,
                    program,
                    layout: layout.clone().map(Layout::V8),
                    threads: Vec::new(),
                    gaps: unplaced.iter().cloned().collect(),
                });
            }
            Kind::Go { layout } => {
                return Some(Walked {
                    pid: pid.get(),
                    runtime: WalkedRuntime::Go,
                    program,
                    layout: Ok(Layout::Go(*layout)),
                    threads: Vec::new(),
                    gaps: Vec::new(),
                });
            }
            Kind::Python {
                model,
                layout,
                state,
            } => (model, layout, *state),
        };
        let layout = sampler::process_layout(
            layout.as_ref().map(AsRef::as_ref).map_err(AsRef::as_ref),
            state,
            pid.get(),
        )
        .map(Layout::Python);
        let access = self.access_table.access(pid.get());
        let stop = LiveStop::for_access_threads(access.clone(), runtime.bias);
        let hosts = match ThreadIds::new(&stop) {
            Ok(hosts) => hosts,
            Err(problem) => {
                return Some(Walked {
                    pid: pid.get(),
                    runtime: WalkedRuntime::Python,
                    program,
                    layout,
                    threads: Vec::new(),
                    gaps: vec![problem],
                });
            }
        };

        let mut walked = model.interpreted_runtime()?.walked_threads(&stop)?;
        let threads =
            mapped_threads_with(&mut walked, &hosts, |host| access.mapped_thread_id(host));

        Some(Walked {
            pid: pid.get(),
            runtime: WalkedRuntime::Python,
            program,
            layout,
            threads,
            gaps: walked.gaps,
        })
    }

    pub(super) fn label(
        &mut self,
        builder: &mut CaptureBuilder,
        thread: u32,
        sample: (i64, u64),
        gil: Gil,
    ) {
        let value = match gil {
            Gil::Held => Some("held"),
            Gil::Waiting => Some("waiting"),
            Gil::Unknown | Gil::Released | Gil::Off => None,
        };
        self.extend(builder, (thread, GIL), value, sample);
    }

    pub(super) fn isolate(
        &mut self,
        builder: &mut CaptureBuilder,
        (pid, tid, thread): (Pid, Tid, u32),
        sample: (i64, u64),
        isolate: V8Isolate,
    ) {
        let number = match isolate {
            V8Isolate::Read(address) => self.isolates.entry(pid).or_default().number(tid, address),
            V8Isolate::NotRead | V8Isolate::Unreadable => None,
        };
        let value = number.map(|number| number.to_string());
        self.extend(builder, (thread, ISOLATE), value.as_deref(), sample);
    }

    fn extend(
        &mut self,
        builder: &mut CaptureBuilder,
        (thread, key): (u32, &'static str),
        value: Option<&str>,
        (time, period): (i64, u64),
    ) {
        let start = time.saturating_sub(period.cast_signed());
        let span = self.spans.get_mut(&(thread, key));

        match (span, value) {
            (Some(span), Some(value)) if *span.value == *value && span.end >= start => {
                span.end = time;
            }
            (_, value) => {
                if let Some(span) = self.spans.remove(&(thread, key)) {
                    record_span(builder, (thread, key), &span);
                }

                if let Some(value) = value {
                    self.spans.insert(
                        (thread, key),
                        Span {
                            value: value.into(),
                            start,
                            end: time,
                        },
                    );
                }
            }
        }
    }

    pub(super) fn close(&self, builder: &mut CaptureBuilder) {
        for (&key, span) in &self.spans {
            record_span(builder, key, span);
        }
    }
}

fn record_span(builder: &mut CaptureBuilder, (thread, key): (u32, &'static str), span: &Span) {
    let site = builder.site(key, "", 0, NONE, microscope_probes::abi::SITE_LABEL);
    let value = builder.string(&span.value);
    builder.zone(
        thread,
        Zone {
            start: span.start,
            end: span.end,
            site,
            flags: 0,
            value,
        },
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Owner {
    Generated,

    Builtins,

    Unknown,
}

fn bind_v8_layout(
    v8_layout: &Result<microscope_lang_node::V8Layout, Arc<str>>,
    isolate: Option<&Result<crate::ThreadLocal, Arc<str>>>,
    bias: Option<LoadBias>,
) -> (Result<sampler::RawV8Layout, String>, Option<Arc<str>>) {
    let mut layout = match v8_layout {
        Ok(layout) => {
            sampler::v8_layout(layout).map_err(|missing| format!("V8's layout has no {missing}"))
        }
        Err(why) => Err(why.to_string()),
    };
    let placed: Result<(), Arc<str>> = match isolate {
        Some(Ok(crate::ThreadLocal::Slot(_) | crate::ThreadLocal::MachOTlv(_)))
            if bias.is_none() =>
        {
            Err("its slot of the current isolate is not yet mapped".into())
        }
        Some(Ok(place)) => layout.as_mut().map_or(Ok(()), |layout| {
            layout
                .place_isolate(*place, bias.unwrap_or_default())
                .map_err(Arc::from)
        }),
        Some(Err(why)) => {
            Err(format!("its variable of the current isolate is not found: {why}").into())
        }
        None => Err("its image names no variable of the current isolate".into()),
    };
    let unplaced = placed
        .err()
        .map(|why| format!("samples have no isolate labels: {why}").into());
    (layout, unplaced)
}

fn v8_runtime(image: &Arc<dyn RuntimeImage + Send + Sync>, bias: Option<LoadBias>) -> Option<Kind> {
    let v8 = microscope_lang_node::runtime_from_runtime_image(image.as_ref())?;
    let model = crate::runtime_extensions::detect_runtimes(image)
        .into_iter()
        .flatten()
        .find(|model| {
            model
                .jit_code()
                .is_some_and(crate::runtime_model::JitCodeRuntime::owns_generated_code)
        })?;
    let isolate = image.thread_local(microscope_lang_node::CURRENT_ISOLATE);
    let (layout, unplaced) = bind_v8_layout(&v8.layout, isolate.as_ref(), bias);
    Some(Kind::V8 {
        model,
        layout,
        unplaced,
    })
}

pub(super) fn v8_layout_before(info: &DebugInfo) -> Option<sampler::RawV8Layout> {
    let image: Arc<dyn RuntimeImage + Send + Sync> = Arc::clone(&info.image) as _;
    match v8_runtime(&image, None)? {
        Kind::V8 { layout, .. } => layout.ok(),
        Kind::Python { .. } | Kind::Go { .. } => None,
    }
}

pub(super) fn go_layout_before(
    info: &DebugInfo,
    bias: Option<LoadBias>,
) -> Option<sampler::RawGoLayout> {
    let layout = runtime_model::go_stack_layout(info.image.as_ref())?.ok()?;
    sampler::go_layout(&layout, bias).ok()
}

fn owner_with(
    owns_code: impl Fn(crate::ImageAddress) -> bool,
    code: &dyn Fn(u64) -> Option<CodeAt>,
    address: u64,
) -> Option<Owner> {
    match code(address) {
        Some(CodeAt::Generated) => Some(Owner::Generated),
        Some(CodeAt::Runtime(image)) if owns_code(image) => Some(Owner::Builtins),
        Some(CodeAt::Runtime(_)) => None,
        None => Some(Owner::Unknown),
    }
}

fn owner(
    model: &dyn RuntimeModel,
    code: &dyn Fn(u64) -> Option<CodeAt>,
    address: u64,
) -> Option<Owner> {
    owner_with(
        |image| model.jit_code().is_some_and(|jit| jit.owns_code(image)),
        code,
        address,
    )
}

#[derive(Debug)]
struct DrainedFrame {
    frame_pointer: u64,
    address: VirtualAddress,

    after_call: bool,
    owner: Owner,

    compiled: Option<Vec<crate::RecordedFrame>>,
    innermost: Option<Vec<crate::RecordedFrame>>,
    called: Option<Vec<crate::RecordedFrame>>,
}

#[derive(Debug)]
pub(super) struct DrainedV8 {
    frames: Vec<DrainedFrame>,
    ended: bool,
    unreadable: bool,
}

/// Eagerly resolves V8 frame names at drain time while target heap objects are
/// still live, deferring final code-ownership selection to `DrainedV8::settle`
/// once subsequent `mmap` records have been processed.
fn drain_v8(
    stack: &sampler::V8Stack<'_>,
    owner: &dyn Fn(u64) -> Option<Owner>,
    name: &mut dyn FnMut(&SampledCodeFrame) -> Option<Vec<crate::RecordedFrame>>,
) -> Option<DrainedV8> {
    let (ended, unreadable) = match stack.end {
        V8End::NoLayout => return None,
        V8End::Complete => (false, false),
        V8End::Unreadable => (false, true),
        V8End::Bounded => (true, false),
    };
    let mut called = Some(false);
    let mut frames = Vec::with_capacity(stack.frames.len());
    for sampled in stack.frames {
        let after_call = sampled.at_instruction == 0;
        let address = if after_call {
            sampled.pc.wrapping_sub(1)
        } else {
            sampled.pc
        };
        let owner = match owner(address) {
            Some(known) => known,
            // A `-fomit-frame-pointer` native leaf can leave `%rbp` pointing at a V8
            // caller frame while `pc` is in unowned runtime C/C++ code. Defer it so
            // `settle` keeps it only when the unwound native stack proves a V8-owned
            // caller frame owns `sampled.fp`.
            None if !after_call => Owner::Unknown,
            None => continue,
        };
        let frame = |generated, after_call| SampledCodeFrame {
            frame_pointer: sampled.fp,
            instruction: VirtualAddress::new(sampled.pc),
            after_call,
            generated,
            function: sampled.function,
            shared: sampled.shared,
            script: sampled.script,
            script_id: sampled.script_id,
            literal_id: sampled.literal_id,
            bytecode: sampled.bytecode,
            bytecode_offset: sampled.bytecode_offset,
        };
        let interpreted = owner != Owner::Generated;
        let mut read = |wanted: bool, generated, after_call| {
            wanted
                .then(|| name(&frame(generated, after_call)))
                .flatten()
        };
        let innermost = read(
            interpreted && !(after_call && called == Some(true)),
            false,
            false,
        );
        // A leaf builtin prologue/epilogue (e.g. `Builtins_CEntry_*`) can still
        // hold the caller's compiled JS frame pointer in `%rbp`. When `innermost`
        // finds no bytecode array on `sampled.fp`, also read the compiled frame
        // name so `settle` can resolve it if `natives` proves `sampled.fp` belongs
        // to a `Generated` JS caller frame.
        let compiled = read(
            owner != Owner::Builtins || (!after_call && innermost.is_none()),
            true,
            false,
        );
        let under_call = read(
            interpreted && after_call && called != Some(false),
            false,
            true,
        );
        if compiled.is_none() && innermost.is_none() && under_call.is_none() {
            continue;
        }
        called = match (owner, called) {
            (Owner::Unknown, Some(false)) => None,
            (Owner::Unknown, called) => called,
            (Owner::Generated | Owner::Builtins, _) => Some(true),
        };
        frames.push(DrainedFrame {
            frame_pointer: sampled.fp,
            address: VirtualAddress::new(address),
            after_call,
            owner,
            compiled,
            innermost,
            called: under_call,
        });
    }
    Some(DrainedV8 {
        frames,
        ended,
        unreadable,
    })
}

impl DrainedV8 {
    fn settle(
        self,
        owner: &dyn Fn(u64) -> Option<Owner>,
        natives: &[crate::unwind::sample::SampledFrame],
    ) -> Sampled {
        let mut called = false;
        let mut frames = Vec::with_capacity(self.frames.len());
        for frame in self.frames {
            let (resolved_owner, address) = match frame.owner {
                Owner::Unknown => match owner(frame.address.get()) {
                    Some(known @ (Owner::Generated | Owner::Builtins)) => {
                        (Some(known), frame.address)
                    }
                    // Only treat an unowned leaf as a borrowed V8 caller when the unwound
                    // native stack has a V8-owned frame at the same frame pointer; otherwise
                    // a C++ frame with a spilled `JSFunction` at `[rbp - offset]` would emit
                    // a phantom JS frame and misclassify the real frame below it as `called`.
                    None | Some(Owner::Unknown)
                        if !frame.after_call && frame.frame_pointer != 0 =>
                    {
                        let borrowed = natives.iter().find_map(|native| {
                            if native.frame_pointer != Some(frame.frame_pointer) {
                                return None;
                            }
                            match owner(native.address.get()) {
                                Some(known @ (Owner::Generated | Owner::Builtins)) => {
                                    Some((known, native.address))
                                }
                                _ => None,
                            }
                        });
                        match borrowed {
                            Some((known, address)) => (Some(known), address),
                            None => (None, frame.address),
                        }
                    }
                    other => (other, frame.address),
                },
                Owner::Builtins
                    if !frame.after_call
                        && frame.innermost.is_none()
                        && frame.compiled.is_some()
                        && frame.frame_pointer != 0 =>
                {
                    let borrowed = natives.iter().find_map(|native| {
                        if native.frame_pointer != Some(frame.frame_pointer) {
                            return None;
                        }
                        match owner(native.address.get()) {
                            Some(Owner::Generated) => Some((Owner::Generated, native.address)),
                            _ => None,
                        }
                    });
                    match borrowed {
                        Some((known, address)) => (Some(known), address),
                        None => (None, frame.address),
                    }
                }
                known => (Some(known), frame.address),
            };
            let functions = match resolved_owner {
                None | Some(Owner::Unknown) => continue,
                Some(Owner::Generated) => frame.compiled,
                Some(Owner::Builtins) if frame.after_call && called => frame.called,
                Some(Owner::Builtins) => frame.innermost,
            };
            debug_assert!(functions.is_some(), "a frame not read as it settled");
            let Some(functions) = functions else {
                continue;
            };
            called = true;
            frames.push(PlacedFrame {
                frame_pointer: frame.frame_pointer,
                address,
                functions,
            });
        }
        Sampled::Placed {
            frames,
            ended: self.ended,
            unreadable: self.unreadable,
        }
    }
}

fn drain_v8_record(
    model: &dyn RuntimeModel,
    stop: &LiveStop<'_>,
    record: Option<&[u8]>,
    code: &dyn Fn(u64) -> Option<CodeAt>,
) -> Option<DrainedV8> {
    let stack = v8_record(record)?;
    drain_v8(
        &stack,
        &|address| owner(model, code, address),
        &mut |frame| {
            model
                .jit_code()
                .and_then(|jit| jit.sampled_code_frame(stop, frame))
        },
    )
}

fn v8_record(record: Option<&[u8]>) -> Option<sampler::V8Stack<'_>> {
    record
        .filter(|bytes| sampler::is_v8(bytes))
        .and_then(|bytes| sampler::decode_v8(bytes).ok())
}

pub fn read_v8_record(
    model: &dyn RuntimeModel,
    stop: &LiveStop<'_>,
    record: Option<&[u8]>,
    code: &dyn Fn(u64) -> Option<CodeAt>,
    natives: &[crate::unwind::sample::SampledFrame],
) -> Sampled {
    drain_v8_record(model, stop, record, code).map_or(Sampled::Unknown, |drained| {
        drained.settle(&|address| owner(model, code, address), natives)
    })
}

pub(super) fn v8_cut(
    sampled: &Sampled,
    native_complete: bool,
    natives: &[(VirtualAddress, Option<u64>, crate::process_atlas::NativeV8)],
) -> Option<crate::capture::records::Truncation> {
    use crate::capture::records::Truncation;
    let runs_v8 = natives
        .iter()
        .any(|(_, _, kind)| *kind != crate::process_atlas::NativeV8::None);
    match sampled {
        Sampled::Unknown => runs_v8.then_some(Truncation::InterpretedUnknown),
        Sampled::Placed {
            frames,
            ended,
            unreadable,
        } => {
            if *ended {
                return Some(Truncation::InterpretedEnded);
            }
            if !*unreadable {
                return None;
            }
            let walked: Vec<_> = frames
                .iter()
                .map(|frame| (frame.frame_pointer, frame.address))
                .collect();
            crate::process_atlas::v8_unreadable_truncated(native_complete, natives, &walked)
                .then_some(Truncation::InterpretedEnded)
        }
        Sampled::None | Sampled::Frames { .. } => None,
    }
}

struct MappingGaps<'a> {
    gaps: &'a mut Vec<Arc<str>>,
    failed: usize,
}

impl MappingGaps<'_> {
    const EXAMPLES: usize = 8;

    fn push(&mut self, why: impl FnOnce() -> Arc<str>) {
        self.failed += 1;
        if self.failed <= Self::EXAMPLES {
            self.gaps.push(why());
        }
    }

    fn finish(self) {
        if self.failed > Self::EXAMPLES {
            self.gaps.push(
                format!(
                    "{} Python thread mapping problems; {} additional details omitted",
                    self.failed,
                    self.failed - Self::EXAMPLES
                )
                .into(),
            );
        }
    }
}

#[cfg(test)]
fn mapped_threads(
    walked: &mut runtime_model::Partial<Vec<runtime_model::WalkedThread>>,
    hosts: &ThreadIds,
) -> Vec<(u32, u64, u64)> {
    mapped_threads_with(walked, hosts, crate::backend::mapped_kernel_thread_id)
}

fn mapped_threads_with(
    walked: &mut runtime_model::Partial<Vec<runtime_model::WalkedThread>>,
    hosts: &ThreadIds,
    map_tid: impl Fn(crate::ThreadId) -> Result<u32, String>,
) -> Vec<(u32, u64, u64)> {
    let mut gaps = MappingGaps {
        gaps: &mut walked.gaps,
        failed: 0,
    };
    let mut mapped = BTreeMap::<u32, Option<(u64, u64)>>::new();

    for thread in &walked.value {
        let host = match hosts.lookup(thread.native) {
            Ok(host) => host,
            Err(problem) => {
                gaps.push(|| problem.to_string().into());
                continue;
            }
        };
        let host = match map_tid(host) {
            Ok(host) => host,
            Err(why) => {
                gaps.push(|| why.into());
                continue;
            }
        };
        match mapped.entry(host) {
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(Some((thread.state.get(), thread.native)));
            }
            std::collections::btree_map::Entry::Occupied(mut slot) => {
                if slot.get().is_some() {
                    gaps.push(|| format!("debugger thread {host} has multiple Python thread states; the BPF engine cannot select one").into());
                }
                slot.insert(None);
            }
        }
    }
    gaps.finish();
    mapped
        .into_iter()
        .filter_map(|(host, state)| state.map(|(state, native)| (host, state, native)))
        .collect()
}

/// Splices interpreted `segments` (innermost-first) into `native` frames
/// (innermost-first, flagged where an interpreter activation sits).
///
/// Returns `(frames, exact)`. When activation count matches `segments.len()`,
/// each segment goes before its matching activation (`exact == true`).
/// Otherwise (`exact == false`), both stacks share the same innermost moment:
/// - More activations than segments (e.g. a greenlet hiding parent frames):
///   pair from the innermost end so outer activations stay bare.
/// - More segments than activations on a truncated native stack (e.g. deep
///   recursion through C): pair from the innermost end and append remaining
///   outer segments past the truncated native stack.
/// - More segments than activations on a complete native stack (e.g. a sample
///   in an entry/exit wrapper after pushing or before popping a frame): place
///   the extra innermost segments before the native frames and pair the outer
///   segments with the activations so Python never appears above `_start`.
pub(super) fn splice(
    native: &[(u32, bool)],
    segments: &[Vec<u32>],
    native_complete: bool,
) -> (Vec<u32>, bool) {
    let activations = native.iter().filter(|(_, activation)| *activation).count();
    let total = native.len() + segments.iter().map(Vec::len).sum::<usize>();
    let mut spliced = Vec::with_capacity(total);
    let exact = activations == segments.len();

    let (leading, paired) = if segments.len() > activations && native_complete {
        segments.split_at(segments.len() - activations)
    } else {
        (&[][..], segments)
    };
    spliced.extend(leading.iter().flatten().copied());

    let mut paired = paired.iter();
    for &(frame, activation) in native {
        if activation {
            spliced.extend(paired.next().into_iter().flatten().copied());
        }

        spliced.push(frame);
    }
    spliced.extend(paired.flatten().copied());

    (spliced, exact)
}

pub(super) fn unknown_cuts(native: &[(u32, bool)]) -> bool {
    native.iter().any(|&(_, activation)| activation)
}

#[cfg(test)]
#[path = "interpreted_tests.rs"]
mod tests;
