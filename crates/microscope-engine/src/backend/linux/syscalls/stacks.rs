use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use foldhash::HashMap;

use super::super::perf::{self, decode};
use crate::backend::bpf::sampler::{self, RawPyLayout};
use crate::capture::builder::{CaptureBuilder, InterpretedPlace, LineInput};
use crate::capture::records::{FrameKind, NONE, Truncation};
use crate::debug_info::{DebugFileSearch, DebugInfo};
use crate::model::Pid;
use crate::profiler::{
    InterpretedWait, LiveStop, OwnedLine, Sampled, hex, read_record, symbolize_lines,
};
use crate::runtime_model::{
    self, InterpretedStacks, InterpretedThread, RuntimeImage, RuntimeModel,
};
use crate::syscalls::{CallStack, InterpretedCall};
use crate::unwind::sample::{
    FrameRules, SampledFrame, SampledState, StackEnd, unwind_memory, unwind_sample,
};

use crate::unwind::{FramePointerRule, MemoryReader, UnwindModule};
use crate::{
    CodeRole, DebugFileOptions, ImageAddress, LoadBias, LoadedModule, ModuleId, ModuleImageId,
    VirtualAddress,
};

pub const MOST_FRAMES: usize = 256;

#[derive(Clone)]
struct Mapped {
    start: u64,
    end: u64,
    path: Arc<str>,
    loaded: LoadedModule,
    image: Image,

    generated: bool,

    anonymous: bool,
}

#[derive(Clone, Default)]
struct Image {
    info: Option<Arc<DebugInfo>>,
    identity: Option<Arc<Identity>>,

    deferred: Option<Arc<Deferred>>,
}

struct Deferred {
    path: PathBuf,
    full: std::sync::OnceLock<Option<DebugInfo>>,
}

impl Image {
    fn lines(&self, search: &DebugFileSearch) -> Option<&DebugInfo> {
        let info = self.info.as_deref()?;
        let (Some(deferred), Some(identity)) = (&self.deferred, &self.identity) else {
            return Some(info);
        };

        let full = deferred.full.get_or_init(|| {
            crate::profiler::locate(
                &deferred.path.to_string_lossy(),
                identity.build_id.as_deref(),
                identity.digest,
                info.image.id(),
                search,
            )
            .ok()
            .map(|(_, full)| full)
        });
        Some(full.as_ref().unwrap_or(info))
    }
}

#[derive(Debug)]
struct Identity {
    build_id: Option<String>,
    digest: [u8; 16],
    size: u64,
}

impl Identity {
    fn of(data: &[u8]) -> Self {
        let build_id = object::File::parse(data)
            .ok()
            .and_then(|file| object::Object::build_id(&file).ok().flatten().map(hex));
        Self {
            build_id,
            digest: twox_hash::XxHash3_128::oneshot(data).to_le_bytes(),
            size: data.len() as u64,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    pub address: VirtualAddress,

    pub module: Option<(Arc<str>, ImageAddress)>,

    pub symbol: Option<(Arc<str>, u64)>,

    pub source: Option<(String, u64)>,
}

type Names = (Option<(Arc<str>, u64)>, Option<(String, u64)>);
type ProcessInterpreter = Option<(Arc<dyn RuntimeModel>, LoadedModule)>;

pub struct Stacks {
    search: DebugFileSearch,
    images: HashMap<(PathBuf, u64), Image>,

    processes: BTreeMap<Pid, Arc<Vec<Mapped>>>,
    retired: HashMap<Pid, Vec<Mapped>>,
    exited: std::collections::BTreeSet<Pid>,
    rules: FrameRules,

    names: HashMap<(ModuleImageId, u64), Names>,
    next_module: u32,

    next_image: u32,

    vdso: Vdso,

    runtimes: HashMap<(Pid, ModuleId), Option<Arc<dyn RuntimeModel>>>,

    process_interpreters: HashMap<Pid, ProcessInterpreter>,

    uncovered: HashMap<Pid, std::collections::BTreeSet<u64>>,

    anonymous: std::collections::BTreeSet<Pid>,
}

impl std::fmt::Debug for Stacks {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Stacks")
            .field("processes", &self.processes.len())
            .field("images", &self.images.len())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
enum Vdso {
    Unread,
    Read((Image, u64)),
    Unreadable,
}

pub struct Unwinding {
    mapped: Arc<Vec<Mapped>>,
}

impl Unwinding {
    pub fn unwind(
        &self,
        rules: &mut FrameRules,
        sample: SampledState<'_>,
    ) -> (Vec<SampledFrame>, StackEnd) {
        let modules: Vec<UnwindModule<'_>> = self
            .mapped
            .iter()
            .filter_map(|mapped| {
                let info = mapped.image.info.as_deref()?;
                Some(UnwindModule {
                    loaded: mapped.loaded,
                    image: &info.image,
                    unwind: info.unwind.as_ref(),
                })
            })
            .collect();
        let (frames, mut end) = unwind_sample(modules.as_slice(), rules, sample, MOST_FRAMES);
        if sample.stack.is_empty()
            && matches!(end, StackEnd::Truncated(Truncation::StackCopyExhausted, _))
            && let Some(frame) = frames.last()
            && let Some(module) = frame.module.and_then(|index| modules.get(index))
            && let Ok(address) = module.loaded.image_address(frame.address)
        {
            let index = frame.module;
            end = match module.unwind.frame_pointer_rule(address) {
                FramePointerRule::NotKept => {
                    StackEnd::Truncated(Truncation::FramePointerNotKept, index)
                }
                FramePointerRule::Kept => StackEnd::Truncated(Truncation::ChainEnded, index),
                FramePointerRule::NoUnwindInfo => {
                    StackEnd::Truncated(Truncation::NoUnwindInfo, index)
                }
                FramePointerRule::Outermost => StackEnd::Complete,
            };
        }
        (frames, end)
    }
}

pub type SharedStacks = Arc<std::sync::Mutex<Stacks>>;

impl Default for Stacks {
    fn default() -> Self {
        Self::new(&DebugFileOptions::default())
    }
}

struct Live(u32);

impl MemoryReader for Live {
    fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
        let mut word = [0; 8];
        (perf::read_memory(self.0, address.get(), &mut word).ok()? == 8)
            .then(|| u64::from_le_bytes(word))
    }
}

impl Stacks {
    #[must_use]
    pub fn new(options: &DebugFileOptions) -> Self {
        Self {
            search: DebugFileSearch::new(options),
            images: HashMap::default(),
            processes: BTreeMap::new(),
            retired: HashMap::default(),
            exited: std::collections::BTreeSet::new(),
            rules: FrameRules::default(),
            names: HashMap::default(),
            next_module: 0,
            next_image: 0,
            vdso: Vdso::Unread,
            runtimes: HashMap::default(),
            process_interpreters: HashMap::default(),
            uncovered: HashMap::default(),
            anonymous: std::collections::BTreeSet::new(),
        }
    }

    pub fn mapped(&mut self, mmap: &decode::Mmap<'_>) {
        let end = mmap.start.saturating_add(mmap.length);
        self.exited.remove(&mmap.pid);
        self.uncovered.remove(&mmap.pid);
        self.process_interpreters.remove(&mmap.pid);
        if perf::jit::is_anonymous_code(mmap) {
            self.anonymous.insert(mmap.pid);
        }
        let process = Arc::make_mut(self.processes.entry(mmap.pid).or_default());
        process.retain(|mapped| mapped.end <= mmap.start || mapped.start >= end);
        if let Some(mapped) = self.module(mmap) {
            Arc::make_mut(self.processes.entry(mmap.pid).or_default()).push(mapped);
        }
        if perf::jit::is_anonymous_code(mmap) && self.carries_v8(mmap.pid) {
            let id = ModuleId::new(self.next_module);
            self.next_module += 1;
            if let Some(generated) = self.generated(id, mmap.start..end) {
                Arc::make_mut(self.processes.entry(mmap.pid).or_default()).push(generated);
            }
            self.cover(mmap.pid, None);
        }
    }

    fn carries_v8(&self, process: Pid) -> bool {
        self.processes
            .get(&process)
            .into_iter()
            .flat_map(|mapped| mapped.iter())
            .any(|mapped| {
                mapped
                    .image
                    .info
                    .as_ref()
                    .is_some_and(|info| crate::debug_info::v8::is_v8(&info.image))
            })
    }

    fn module(&mut self, mmap: &decode::Mmap<'_>) -> Option<Mapped> {
        let (image, bias) = if perf::is_vdso(mmap) {
            let (image, link) = self.vdso()?;
            let start = VirtualAddress::new(mmap.start);
            (image, LoadBias::between(ImageAddress::new(link), start))
        } else {
            let (file, bias) = perf::identify(mmap)?;
            (self.image(&file, mmap.inode.unwrap_or(0)), bias)
        };

        let id = image
            .info
            .as_ref()
            .map_or(ModuleImageId::new(u32::MAX), |info| info.image.id());
        let loaded = LoadedModule {
            id: ModuleId::new(self.next_module),
            image: id,
            load_bias: bias,
            window: None,
        };

        self.next_module += 1;
        Some(Mapped {
            start: mmap.start,
            end: mmap.start.saturating_add(mmap.length),
            path: String::from_utf8_lossy(mmap.path).into(),
            loaded,
            image,
            generated: false,
            anonymous: false,
        })
    }

    fn vdso(&mut self) -> Option<(Image, u64)> {
        match &self.vdso {
            Vdso::Read(vdso) => return Some(vdso.clone()),
            Vdso::Unreadable => return None,
            Vdso::Unread => {}
        }

        let id = self.next_image_id();
        let vdso = perf::own_vdso().and_then(|(data, link)| {
            let path = std::path::Path::new(super::super::vdso::VDSO_NAME);
            let info = crate::debug_info::load_module_bytes(path, &data, id, &self.search).ok()?;
            let image = Image {
                info: Some(Arc::new(info)),
                identity: Some(Arc::new(Identity::of(&data))),
                deferred: None,
            };

            Some((image, link))
        });
        self.vdso = vdso.clone().map_or(Vdso::Unreadable, Vdso::Read);

        vdso
    }

    #[must_use]
    pub fn processes(&self) -> Vec<Pid> {
        self.processes
            .keys()
            .copied()
            .filter(|pid| !self.exited.contains(pid))
            .collect()
    }

    pub fn revive(&mut self, process: Pid) {
        self.exited.remove(&process);
    }

    pub fn execed(&mut self, process: Pid) {
        self.exited.remove(&process);
        if let Some(previous) = self.processes.remove(&process) {
            self.retired
                .entry(process)
                .or_default()
                .extend(Arc::unwrap_or_clone(previous));
        }
        self.uncovered.remove(&process);
        self.anonymous.remove(&process);
        self.runtimes.retain(|&(of, _), _| of != process);
        self.process_interpreters.remove(&process);
    }

    pub fn mark_exited(&mut self, process: Pid) {
        self.exited.insert(process);
    }

    #[must_use]
    pub fn has_exited(&self) -> bool {
        !self.exited.is_empty()
    }

    /// Drops mappings for exited processes once no buffered trace events still reference them.
    pub fn reap_exited(&mut self, retained: &std::collections::BTreeSet<Pid>) {
        let exited = std::mem::take(&mut self.exited);
        for process in exited {
            if retained.contains(&process) {
                self.exited.insert(process);
            } else {
                self.forget(process);
            }
        }
    }

    pub fn forget(&mut self, process: Pid) {
        self.processes.remove(&process);
        self.retired.remove(&process);
        self.exited.remove(&process);
        self.uncovered.remove(&process);
        self.anonymous.remove(&process);
        self.runtimes.retain(|&(of, _), _| of != process);
        self.process_interpreters.remove(&process);
    }

    pub fn unwind_live(
        &mut self,
        process: Pid,
        thread: u32,
        registers: &[(crate::unwind::DwarfRegister, u64)],
        thread_pointer: Option<u64>,
    ) -> CallStack {
        let instruction = registers.iter().find_map(|&(register, value)| {
            (register == crate::unwind::PROGRAM_COUNTER).then_some(value)
        });
        self.cover(process, instruction);
        let (mut frames, mut end) = unwind_memory(
            self.modules(process).as_slice(),
            registers,
            &mut Live(thread),
            MOST_FRAMES,
        );
        if self.uncover(process, &frames, end, &[]) {
            (frames, end) = unwind_memory(
                self.modules(process).as_slice(),
                registers,
                &mut Live(thread),
                MOST_FRAMES,
            );
        }
        let runtime = self.interpreter(process);
        let mut stack = stack(&frames, end);
        if let Some((model, loaded)) = &runtime
            && model.owns_generated_code()
        {
            let pointers: BTreeMap<u32, u64> = thread_pointer
                .map(|pointer| (thread, pointer))
                .into_iter()
                .collect();
            let stop =
                LiveStop::for_stopped_thread(process.get(), thread, &pointers, loaded.load_bias);
            stack.interpreted = self
                .code_frames(process, model.as_ref(), loaded, &stop, thread, &frames)
                .into();
            return stack;
        }

        let modules = self.modules(process);
        if let Some((model, loaded)) = runtime
            && let Some(read) = model.interpreted(&LiveStop::for_thread(
                process.get(),
                thread,
                loaded.load_bias,
            ))
        {
            let activations = activations(model.as_ref(), &modules, &frames);
            let thread = crate::ThreadId::new(u64::from(thread));
            let (interpreted, truncation) =
                place(&read.value, thread, &activations, stack.addresses.len());
            stack.interpreted = interpreted.into();
            stack.truncated = stack
                .truncated
                .or_else(|| truncation.map(|reason| reason as u8));
        }

        stack
    }

    fn interpreter(&mut self, process: Pid) -> Option<(Arc<dyn RuntimeModel>, LoadedModule)> {
        if let Some(cached) = self.process_interpreters.get(&process) {
            return cached.clone();
        }
        let mut found = None;
        for mapped in self.processes.get(&process)?.iter() {
            if mapped.loaded.window.is_some() {
                continue;
            }
            let model = self
                .runtimes
                .entry((process, mapped.loaded.id))
                .or_insert_with(|| {
                    let info = mapped.image.info.as_ref()?;
                    let image: Arc<dyn RuntimeImage + Send + Sync> = Arc::clone(&info.image) as _;
                    if image.python().is_none() && image.v8().is_none() {
                        return None;
                    }
                    let stop = LiveStop::memory(process.get(), mapped.loaded.load_bias);
                    runtime_model::detect(&image)
                        .into_iter()
                        .flatten()
                        .find(|model| {
                            model.owns_generated_code() || model.walked_threads(&stop).is_some()
                        })
                });
            if let Some(model) = model {
                found = Some((Arc::clone(model), mapped.loaded));
                break;
            }
        }
        self.process_interpreters.insert(process, found.clone());
        found
    }

    fn code_frames(
        &self,
        process: Pid,
        model: &dyn RuntimeModel,
        runtime: &LoadedModule,
        stop: &LiveStop<'_>,
        thread: u32,
        frames: &[SampledFrame],
    ) -> Vec<InterpretedCall> {
        let stored = model.process_code(stop);
        let mut calls = Vec::new();
        for (index, frame) in frames.iter().enumerate() {
            let Some((generated, registers)) = self.owned(process, model, runtime, &stored, frame)
            else {
                continue;
            };
            let after_call = index
                .checked_sub(1)
                .and_then(|inner| frames.get(inner))
                .is_some_and(|inner| inner.role != CodeRole::SignalTrampoline);
            let instruction = if after_call {
                VirtualAddress::new(frame.address.get().wrapping_add(1))
            } else {
                frame.address
            };
            let entered = after_call
                || frame
                    .frame_pointer
                    .and_then(|rbp| rbp.checked_add(16))
                    .zip(frame.cfa)
                    .is_some_and(|(frame, cfa)| frame == cfa);
            let image_instruction = if generated {
                None
            } else {
                self.mapping_at(process, instruction.get())
                    .filter(|mapped| mapped.loaded.image == runtime.image)
                    .map(|mapped| mapped.loaded.load_bias.wrapping_unload(instruction))
            };
            let code = runtime_model::CodeFrame {
                thread: crate::ThreadId::new(u64::from(thread)),
                instruction,
                after_call,
                generated,
                image_instruction,
                entered,
                registers: &registers,
            };
            let Some(described) = model.code_frame(stop, &code) else {
                continue;
            };
            let before = u32::try_from(index).unwrap_or(u32::MAX);
            calls.extend(described.functions.iter().map(|function| InterpretedCall {
                before,
                function: Arc::clone(&function.function),
                file: function.place.as_ref().map(|place| Arc::clone(&place.path)),
                line: function.place.as_ref().map_or(0, |place| place.line),
                first_line: function.first_line,
            }));
        }
        calls
    }

    fn owned(
        &self,
        process: Pid,
        model: &dyn RuntimeModel,
        runtime: &LoadedModule,
        stored: &[crate::AddressRange<VirtualAddress>],
        frame: &SampledFrame,
    ) -> Option<(bool, crate::unwind::RegisterFile)> {
        let frame_pointer = frame.frame_pointer?;
        let generated = self.owned_at(process, model, runtime, stored, frame.address)?;
        let registers =
            crate::unwind::RegisterFile::new([(crate::unwind::FRAME_POINTER, frame_pointer)]);
        Some((generated, registers))
    }

    fn owned_at(
        &self,
        process: Pid,
        model: &dyn RuntimeModel,
        runtime: &LoadedModule,
        stored: &[crate::AddressRange<VirtualAddress>],
        address: VirtualAddress,
    ) -> Option<bool> {
        let mapped = self.mapping_at(process, address.get())?;
        let generated = mapped.generated;
        let owned = generated
            || (mapped.loaded.image == runtime.image
                && model.owns_code(mapped.loaded.load_bias.wrapping_unload(address)))
            || stored
                .iter()
                .any(|range| range.start <= address && address < range.end);
        owned.then_some(generated)
    }

    fn sampled_code_frames(
        &self,
        process: Pid,
        (model, runtime, stored): (
            &dyn RuntimeModel,
            &LoadedModule,
            &[crate::AddressRange<VirtualAddress>],
        ),
        stop: &LiveStop<'_>,
        frames: &[SampledFrame],
        record: &sampler::V8Stack<'_>,
    ) -> Vec<InterpretedCall> {
        let natives: Vec<_> = frames
            .iter()
            .map(|frame| (frame.address, frame.frame_pointer))
            .collect();
        let walked: Vec<_> = record
            .frames
            .iter()
            .map(|sampled| (sampled.fp, native_address(sampled)))
            .collect();
        let positions = crate::profiler::positions(&natives, &walked);
        let mut calls = Vec::new();
        for (sampled, before) in record.frames.iter().zip(positions) {
            let pc = VirtualAddress::new(sampled.pc);
            let after_call = sampled.at_instruction == 0;
            let address = native_address(sampled);
            let Some(generated) = self.owned_at(process, model, runtime, stored, address) else {
                continue;
            };
            let frame = runtime_model::SampledCodeFrame {
                frame_pointer: sampled.fp,
                instruction: pc,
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
            let Some(functions) = model.sampled_code_frame(stop, &frame) else {
                continue;
            };
            let before = u32::try_from(before).unwrap_or(u32::MAX);
            calls.extend(functions.iter().map(|function| InterpretedCall {
                before,
                function: Arc::clone(&function.function),
                file: function.place.as_ref().map(|place| Arc::clone(&place.path)),
                line: function.place.as_ref().map_or(0, |place| place.line),
                first_line: function.first_line,
            }));
        }
        calls
    }

    pub fn v8_layout(&mut self, process: Pid) -> Option<Result<sampler::RawV8Layout, String>> {
        let (model, _) = self.interpreter(process)?;
        if !model.owns_generated_code() {
            return None;
        }
        let runtime = self.processes.get(&process)?.iter().find_map(|mapped| {
            if mapped.loaded.window.is_some() {
                return None;
            }
            mapped.image.info.as_ref()?.image.v8_runtime()
        })?;
        Some(match runtime.layout {
            Ok(layout) => sampler::v8_layout(&layout)
                .map_err(|missing| format!("V8's layout has no {missing}")),
            Err(why) => Err(why.to_string()),
        })
    }

    pub fn go_layout(&mut self, process: Pid) -> Option<Result<sampler::RawGoLayout, String>> {
        self.processes.get(&process)?.iter().find_map(|mapped| {
            if mapped.loaded.window.is_some() {
                return None;
            }
            let image = &mapped.image.info.as_ref()?.image;
            let layout = crate::runtime_model::go_stack_layout(image.as_ref())?.ok()?;
            Some(sampler::go_layout(&layout, Some(mapped.loaded.load_bias)).map_err(str::to_owned))
        })
    }

    pub fn python_layout(&mut self, process: Pid) -> Option<Result<RawPyLayout, String>> {
        self.interpreter(process)?;
        let (python, bias) = self.processes.get(&process)?.iter().find_map(|mapped| {
            self.runtimes.get(&(process, mapped.loaded.id))?.as_ref()?;
            let python = mapped.image.info.as_ref()?.image.python_runtime()?;
            Some((python, mapped.loaded.load_bias))
        })?;

        Some(sampler::process_layout(
            python.layout.as_ref().map_err(AsRef::as_ref),
            bias.load(python.runtime.start),
            process.get(),
        ))
    }

    pub fn unwind_sampled(
        &mut self,
        process: Pid,
        sample: SampledState<'_>,
        python: Option<&[u8]>,
    ) -> CallStack {
        let unwinding = self.unwinding(process, sample.chain.first().copied());
        let mut rules = std::mem::take(&mut self.rules);
        let unwound = unwinding.unwind(&mut rules, sample);
        self.rules = rules;
        self.finish_sampled(process, sample, (&unwinding, unwound), python)
    }

    pub fn unwinding(&mut self, process: Pid, first: Option<u64>) -> Unwinding {
        if !self.exited.contains(&process) {
            self.cover(process, first);
        }
        Unwinding {
            mapped: self.processes.get(&process).cloned().unwrap_or_default(),
        }
    }

    pub fn finish_sampled(
        &mut self,
        process: Pid,
        sample: SampledState<'_>,
        (unwinding, (mut frames, mut end)): (&Unwinding, (Vec<SampledFrame>, StackEnd)),
        python: Option<&[u8]>,
    ) -> CallStack {
        let changed = self
            .processes
            .get(&process)
            .is_some_and(|now| !Arc::ptr_eq(now, &unwinding.mapped));
        if changed && ends_outside(&frames, end) {
            (frames, end) = self.unwind_copy(process, sample);
        }
        if self.uncover(process, &frames, end, sample.chain) {
            (frames, end) = self.unwind_copy(process, sample);
        }
        if let Some(bytes) = python
            && sampler::is_go(bytes)
            && let Some(mapped) = self.processes.get(&process)
        {
            let modules: Vec<UnwindModule<'_>> = mapped
                .iter()
                .filter_map(|mapped| {
                    let info = mapped.image.info.as_deref()?;
                    Some(UnwindModule {
                        loaded: mapped.loaded,
                        image: &info.image,
                        unwind: info.unwind.as_ref(),
                    })
                })
                .collect();
            end =
                sampler::stitch_go_stack(modules.as_slice(), &mut frames, end, bytes, MOST_FRAMES);
        }
        let runtime = self.interpreter(process);
        let mut stack = stack(&frames, end);
        if let Some((model, loaded)) = runtime.clone()
            && !model.owns_generated_code()
        {
            let modules = self.modules(process);
            let activations = activations(model.as_ref(), &modules, &frames);
            let stop = LiveStop::memory(process.get(), loaded.load_bias);
            let thread = crate::ThreadId::new(0);
            let read = match read_record(model.as_ref(), &stop, python) {
                Sampled::Frames { frames, ended } => InterpretedStacks {
                    threads: vec![InterpretedThread {
                        thread,
                        interpreter: 0,
                        frames: 0..frames.len(),
                        end: ended.then(|| "the walker stopped before the outermost frame".into()),
                    }],
                    frames,
                },
                Sampled::None | Sampled::Unknown | Sampled::Placed { .. } => {
                    InterpretedStacks::default()
                }
            };
            let (interpreted, truncation) =
                place(&read, thread, &activations, stack.addresses.len());
            stack.interpreted = interpreted.into();
            stack.truncated = stack
                .truncated
                .or_else(|| truncation.map(|reason| reason as u8));
        } else if let Some((model, loaded)) = runtime {
            let stop = LiveStop::memory(process.get(), loaded.load_bias);
            let stored = model.process_code(&stop);
            let runs_v8 = frames.iter().any(|frame| {
                self.owned_at(process, model.as_ref(), &loaded, &stored, frame.address)
                    .is_some()
            });
            let record = python
                .filter(|bytes| sampler::is_v8(bytes))
                .and_then(|bytes| sampler::decode_v8(bytes).ok());
            let truncation = match record {
                Some(record) => {
                    stack.interpreted = self
                        .sampled_code_frames(
                            process,
                            (model.as_ref(), &loaded, &stored),
                            &stop,
                            &frames,
                            &record,
                        )
                        .into();
                    match record.end {
                        sampler::V8End::Complete => None,
                        sampler::V8End::Bounded => Some(Truncation::InterpretedEnded),
                        sampler::V8End::Unreadable => {
                            runs_v8.then_some(Truncation::InterpretedEnded)
                        }
                        sampler::V8End::NoLayout => {
                            runs_v8.then_some(Truncation::InterpretedUnknown)
                        }
                    }
                }
                None => runs_v8.then_some(Truncation::InterpretedUnknown),
            };
            stack.truncated = stack
                .truncated
                .or_else(|| truncation.map(|reason| reason as u8));
        }

        stack
    }

    fn unwind_copy(
        &mut self,
        process: Pid,
        sample: SampledState<'_>,
    ) -> (Vec<SampledFrame>, StackEnd) {
        let unwinding = Unwinding {
            mapped: self.processes.get(&process).cloned().unwrap_or_default(),
        };
        unwinding.unwind(&mut self.rules, sample)
    }

    fn uncover(
        &mut self,
        process: Pid,
        frames: &[SampledFrame],
        end: StackEnd,
        chain: &[u64],
    ) -> bool {
        if self.exited.contains(&process) {
            return false;
        }
        let Some(last) = frames.last() else {
            return false;
        };
        if !ends_outside(frames, end) {
            return false;
        }
        let address = if last.module.is_some() {
            chain
                .iter()
                .copied()
                .find(|&address| self.mapping_at(process, address).is_none())
                .unwrap_or_else(|| last.address.get())
        } else {
            last.address.get()
        };
        if self
            .uncovered
            .get(&process)
            .is_some_and(|addresses| addresses.contains(&address))
        {
            return false;
        }
        self.uncovered.entry(process).or_default().insert(address);
        self.anonymous.insert(process);
        self.cover(process, None);
        !self.anonymous.contains(&process)
    }

    pub fn frames(&mut self, process: Pid, stack: &[u64]) -> Vec<Frame> {
        if !self.exited.contains(&process)
            && let Some(&first) = stack.first()
        {
            self.cover(process, Some(first));
        }

        stack
            .iter()
            .enumerate()
            .map(|(index, &address)| self.frame(process, address, index == 0))
            .collect()
    }

    fn frame(&mut self, process: Pid, address: u64, innermost: bool) -> Frame {
        let code = if innermost {
            address
        } else {
            address.wrapping_sub(1)
        };

        let mapped = self.mapping_at(process, code);
        let Some(mapped) = mapped else {
            return Frame {
                address: VirtualAddress::new(code),
                module: None,
                symbol: None,
                source: None,
            };
        };

        let code_address = mapped
            .loaded
            .load_bias
            .wrapping_unload(VirtualAddress::new(code));
        let named = |info: &DebugInfo| {
            let image = &info.image;
            let symbol = image.symbolize(code_address).map(|found| {
                let name = image
                    .symbol(found.symbol)
                    .and_then(crate::Symbol::demangled_name)
                    .map_or(found.name, Arc::from);
                (name, found.offset)
            });
            let source = image.source_location(code_address).and_then(|location| {
                let file = image.source_file(location.file)?;
                Some((file.path.display().to_string(), location.line.get()))
            });
            (symbol, source)
        };
        let (symbol, source) = match mapped.image.info.as_deref() {
            Some(info) => self
                .names
                .entry((info.image.id(), code_address.get()))
                .or_insert_with(|| named(info))
                .clone(),
            None => (None, None),
        };

        Frame {
            address: VirtualAddress::new(code),
            module: Some((Arc::clone(&mapped.path), code_address)),
            symbol,
            source,
        }
    }

    fn mapping_at(&self, process: Pid, address: u64) -> Option<Mapped> {
        self.processes
            .get(&process)?
            .iter()
            .find(|mapped| mapped.start <= address && address < mapped.end)
            .cloned()
    }

    fn retired_mapping_at(&self, process: Pid, address: u64) -> Option<Mapped> {
        self.retired
            .get(&process)?
            .iter()
            .rev()
            .find(|mapped| mapped.start <= address && address < mapped.end)
            .cloned()
    }

    pub(crate) fn capture(
        &mut self,
        process: Pid,
        stack: &CallStack,
        builder: &mut CaptureBuilder,
    ) -> u32 {
        if !self.exited.contains(&process)
            && let Some(&first) = stack.addresses.first()
        {
            self.cover(process, Some(first));
        }

        let mut frames = Vec::with_capacity(stack.addresses.len() + stack.interpreted.len() + 1);
        for frame in stack.frames() {
            let index = match frame {
                Ok(index) => index,
                Err(call) => {
                    frames.push(builder.interpreted(&InterpretedPlace {
                        function: &call.function,
                        file: call.file.as_deref(),
                        line: call.line,
                        declared: call.file.as_deref().zip(call.first_line),
                    }));
                    continue;
                }
            };

            #[expect(
                clippy::indexing_slicing,
                reason = "CallStack::frames yields only indices below addresses.len()"
            )]
            let address = stack.addresses[index];
            let code = if index == 0 {
                address
            } else {
                address.wrapping_sub(1)
            };

            let Some(mapped) = self
                .mapping_at(process, code)
                .or_else(|| self.retired_mapping_at(process, code))
            else {
                frames.push(builder.frame(FrameKind::Native, NONE, code, 0));
                continue;
            };

            let image_address = mapped
                .loaded
                .load_bias
                .wrapping_unload(VirtualAddress::new(code))
                .get();
            let module = mapped.image.identity.as_ref().map_or(NONE, |identity| {
                builder.module(
                    &mapped.path,
                    identity.build_id.as_deref(),
                    identity.digest,
                    identity.size,
                )
            });
            let frame = builder.frame(FrameKind::Native, module, image_address, 0);
            if module != NONE
                && !builder.symbolized(frame)
                && let Some(info) = mapped.image.lines(&self.search)
            {
                let lines = symbolize_lines(&info.image, ImageAddress::new(image_address));
                let inputs: Vec<LineInput<'_>> = lines.iter().map(OwnedLine::input).collect();
                builder.symbolize(frame, module, &inputs);
            }

            frames.push(frame);
        }

        if let Some(reason) = stack.truncation() {
            frames.push(builder.truncation(reason, NONE));
        }

        builder.stack(&frames)
    }

    fn modules(&self, process: Pid) -> Vec<UnwindModule<'_>> {
        self.processes
            .get(&process)
            .into_iter()
            .flat_map(|mapped| mapped.iter())
            .filter_map(|mapped| {
                let info = mapped.image.info.as_deref()?;
                Some(UnwindModule {
                    loaded: mapped.loaded,
                    image: &info.image,
                    unwind: info.unwind.as_ref(),
                })
            })
            .collect()
    }

    pub fn forked(&mut self, parent: Pid, child: Pid) {
        self.exited.remove(&child);
        self.process_interpreters.remove(&child);
        if let Some(mapped) = self.processes.get(&parent).cloned() {
            self.processes.insert(child, mapped);
        }
    }

    pub fn read_maps(&mut self, process: Pid) {
        self.forget(process);
        self.cover(process, None);
    }

    fn cover(&mut self, process: Pid, address: Option<u64>) {
        self.exited.remove(&process);
        let known = self.processes.get(&process).is_some_and(|mapped| {
            address.is_none_or(|address| {
                mapped
                    .iter()
                    .any(|mapped| mapped.start <= address && address < mapped.end)
            })
        });
        if known && !self.anonymous.contains(&process) {
            return;
        }

        let Ok(mappings) = perf::mappings(process.get()) else {
            return;
        };
        self.anonymous.remove(&process);

        let mut modules = Vec::new();
        let mut unplaced = Vec::new();
        for mapping in &mappings {
            let mmap = decode::Mmap {
                pid: process,
                start: mapping.start,
                length: mapping.end - mapping.start,
                file_offset: mapping.file_offset,
                inode: Some(mapping.inode),
                executable: mapping.executable,
                path: &mapping.path,
                time: 0,
            };

            match self.module(&mmap) {
                Some(mapped) => modules.push(mapped),
                // A file's code that no segment places, such as V8's builtins
                // remapped from the binary beside its code range.
                None if mapping.executable && mapping.path.starts_with(b"/") => {
                    unplaced.push(mapping);
                }
                None => {}
            }
        }

        let anonymous: Vec<&perf::Mapped> = mappings
            .iter()
            .filter(|mapping| perf::is_anonymous(mapping))
            .collect();
        self.runtime_code(process, &mut modules, &anonymous, &unplaced);
        let previous = self.processes.remove(&process).unwrap_or_default();
        modules.extend(Arc::unwrap_or_clone(previous).into_iter().filter(|mapped| {
            mapped.anonymous
                && mappings
                    .iter()
                    .all(|mapping| mapping.end <= mapped.start || mapping.start >= mapped.end)
        }));
        self.runtimes.retain(|&(of, _), _| of != process);
        self.process_interpreters.remove(&process);
        self.processes.insert(process, Arc::new(modules));
    }

    fn runtime_code(
        &mut self,
        process: Pid,
        modules: &mut Vec<Mapped>,
        anonymous: &[&perf::Mapped],
        unplaced: &[&perf::Mapped],
    ) {
        let v8 = modules.iter().any(|mapped| {
            mapped
                .image
                .info
                .as_ref()
                .is_some_and(|info| crate::debug_info::v8::is_v8(&info.image))
        });
        if !v8 || (anonymous.is_empty() && unplaced.is_empty()) {
            return;
        }

        let sources: Vec<crate::unwind::code_copies::Source<'_, usize>> = modules
            .iter()
            .enumerate()
            .filter_map(|(index, mapped)| {
                let info = mapped.image.info.as_ref()?;
                Some(crate::unwind::code_copies::Source {
                    key: index,
                    image: &info.image,
                    loaded: mapped.loaded,
                    stored: perf::stored_code(
                        process.get(),
                        info,
                        mapped.loaded,
                        mapped.start..mapped.end,
                    ),
                })
            })
            .collect();
        let found: Vec<_> = anonymous
            .iter()
            .map(|mapping| (mapping, true))
            .chain(unplaced.iter().map(|mapping| (mapping, false)))
            .map(|(mapping, anonymous)| {
                let range = mapping.start..mapping.end;
                let copy = (!mapping.writable)
                    .then(|| perf::copy_of(process.get(), &range, &sources))
                    .flatten()
                    .map(|proven| (proven.source, proven.image_start, proven.length));
                (range, copy, anonymous)
            })
            .collect();
        drop(sources);

        for (range, copy, anonymous) in found {
            // Only anonymous memory can hold V8's generated code.
            if copy.is_none() && !anonymous {
                continue;
            }
            let id = ModuleId::new(self.next_module);
            self.next_module += 1;
            let mapped = if let Some((source, image_start, length)) = copy {
                #[expect(
                    clippy::indexing_slicing,
                    reason = "a source's key is its module's index, and modules only grow"
                )]
                let source = &modules[source];
                let image_end = ImageAddress::new(image_start.get().saturating_add(length));
                Mapped {
                    start: range.start,
                    end: range.start.saturating_add(length),
                    path: Arc::clone(&source.path),
                    loaded: LoadedModule {
                        id,
                        image: source.loaded.image,
                        load_bias: LoadBias::between(image_start, VirtualAddress::new(range.start)),
                        window: Some(crate::AddressRange {
                            start: image_start,
                            end: image_end,
                        }),
                    },
                    image: source.image.clone(),
                    generated: false,
                    anonymous: true,
                }
            } else {
                let Some(mapped) = self.generated(id, range) else {
                    continue;
                };
                mapped
            };
            modules.push(mapped);
        }
    }

    fn generated(&mut self, id: ModuleId, range: std::ops::Range<u64>) -> Option<Mapped> {
        let path = format!("[V8 code {:#x}]", range.start);
        let image_id = self.next_image_id();
        let bounds = crate::AddressRange {
            start: ImageAddress::new(range.start),
            end: ImageAddress::new(range.end),
        };
        let info =
            crate::debug_info::runtime_code::load(std::path::Path::new(&path), image_id, bounds)
                .ok()?;
        Some(Mapped {
            start: range.start,
            end: range.end,
            path: path.into(),
            loaded: LoadedModule {
                id,
                image: image_id,
                load_bias: LoadBias::new(0),
                window: None,
            },
            image: Image {
                info: Some(Arc::new(info)),
                identity: None,
                deferred: None,
            },
            generated: true,
            anonymous: true,
        })
    }

    const fn next_image_id(&mut self) -> ModuleImageId {
        let id = ModuleImageId::new(self.next_image);
        self.next_image += 1;
        id
    }

    fn image(&mut self, file: &std::path::Path, inode: u64) -> Image {
        let key = (file.to_path_buf(), inode);
        if let Some(image) = self.images.get(&key) {
            return image.clone();
        }

        let id = self.next_image_id();
        let image = crate::image::backing::read_input(file)
            .ok()
            .map(|(data, _)| {
                let loaded =
                    crate::debug_info::load_profile_module_bytes(file, &data, id, &self.search)
                        .ok();
                Image {
                    deferred: loaded
                        .as_ref()
                        .is_some_and(|(_, deferred)| *deferred)
                        .then(|| {
                            Arc::new(Deferred {
                                path: file.to_path_buf(),
                                full: std::sync::OnceLock::new(),
                            })
                        }),
                    info: loaded.map(|(info, _)| Arc::new(info)),
                    identity: Some(Arc::new(Identity::of(&data))),
                }
            })
            .unwrap_or_default();
        self.images.insert(key, image.clone());
        image
    }
}

const fn native_address(sampled: &sampler::RawV8Frame) -> VirtualAddress {
    if sampled.at_instruction == 0 {
        VirtualAddress::new(sampled.pc.wrapping_sub(1))
    } else {
        VirtualAddress::new(sampled.pc)
    }
}

fn ends_outside(frames: &[SampledFrame], end: StackEnd) -> bool {
    frames.last().is_some_and(|last| {
        last.module.is_none() || matches!(end, StackEnd::Truncated(Truncation::UnmappedAddress, _))
    })
}

fn stack(frames: &[SampledFrame], end: StackEnd) -> CallStack {
    let addresses = frames
        .iter()
        .enumerate()
        .map(|(index, frame)| {
            let interrupted = index == 0
                || frame.role == CodeRole::SignalTrampoline
                || index
                    .checked_sub(1)
                    .and_then(|inner| frames.get(inner))
                    .is_some_and(|inner| inner.role == CodeRole::SignalTrampoline);
            if interrupted {
                frame.address.get()
            } else {
                frame.address.get().wrapping_add(1)
            }
        })
        .collect();
    CallStack {
        addresses,
        truncated: match end {
            StackEnd::Complete => None,
            StackEnd::Truncated(reason, _) => Some(reason as u8),
        },
        interpreted: Arc::default(),
    }
}

fn activations(
    model: &dyn RuntimeModel,
    modules: &[UnwindModule<'_>],
    frames: &[SampledFrame],
) -> Vec<usize> {
    let names: Vec<Option<Arc<str>>> = frames
        .iter()
        .map(|frame| {
            let module = modules.get(frame.module?)?;
            (frame.role == CodeRole::Interpreter).then_some(())?;
            let address = module.loaded.load_bias.wrapping_unload(frame.address);
            Some(module.image.symbolize(address)?.name)
        })
        .collect();

    (0..frames.len())
        .filter(|&index| {
            let inner = index
                .checked_sub(1)
                .and_then(|inner| names.get(inner))
                .and_then(Option::as_deref);
            names
                .get(index)
                .and_then(Option::as_deref)
                .is_some_and(|name| model.activation(name, inner))
        })
        .collect()
}

fn place(
    stacks: &InterpretedStacks,
    thread: crate::ThreadId,
    activations: &[usize],
    natives: usize,
) -> (Vec<InterpretedCall>, Option<Truncation>) {
    let call = |frame, before: usize| {
        let wait = InterpretedWait::of_frame(frame);
        InterpretedCall {
            before: u32::try_from(before).unwrap_or(u32::MAX),
            function: wait.function,
            file: wait.file,
            line: wait.line,
            first_line: wait.first_line,
        }
    };

    let threads: Vec<_> = stacks
        .threads
        .iter()
        .filter(|interpreted| interpreted.thread == thread)
        .collect();
    let [interpreted] = threads.as_slice() else {
        let frames = threads
            .iter()
            .flat_map(|interpreted| stacks.frames_of(interpreted))
            .map(|frame| call(frame, natives))
            .collect::<Vec<_>>();
        let truncation = if frames.is_empty() {
            (!activations.is_empty()).then_some(Truncation::InterpretedUnknown)
        } else {
            Some(Truncation::InterpretedUnplaced)
        };

        return (frames, truncation);
    };

    let frames = stacks.frames_of(interpreted);
    let segments: Vec<_> = frames.split_inclusive(|frame| frame.outermost).collect();
    if segments.len() != activations.len() {
        let frames = frames.iter().map(|frame| call(frame, natives)).collect();
        return (frames, Some(Truncation::InterpretedUnplaced));
    }

    let placed = activations
        .iter()
        .zip(segments)
        .flat_map(|(&activation, segment)| segment.iter().map(move |frame| call(frame, activation)))
        .collect();

    (
        placed,
        interpreted
            .end
            .is_some()
            .then_some(Truncation::InterpretedEnded),
    )
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    fn interpreted(thread: u64, frames: &[(&str, bool)]) -> InterpretedStacks {
        InterpretedStacks {
            threads: vec![runtime_model::InterpretedThread {
                thread: crate::ThreadId::new(thread),
                interpreter: 0,
                frames: 0..frames.len(),
                end: None,
            }],
            frames: frames
                .iter()
                .map(|&(function, outermost)| runtime_model::InterpretedFrame {
                    frame: VirtualAddress::new(0x1000),
                    language: crate::SourceLanguage::Python,
                    function: Some(function.into()),
                    place: Some(crate::RecordedPlace {
                        path: "main.py".into(),
                        line: 3,
                        column: 0,
                    }),
                    problem: None,
                    first_line: Some(1),
                    outermost,
                    role: CodeRole::Ordinary,
                })
                .collect(),
        }
    }

    fn placed(placed: &(Vec<InterpretedCall>, Option<Truncation>)) -> Vec<(&str, u32)> {
        placed
            .0
            .iter()
            .map(|call| (call.function.as_ref(), call.before))
            .collect()
    }

    #[test]
    fn interpreted_frames_go_before_their_activations_or_say_why_not() {
        let thread = crate::ThreadId::new(5);
        let stacks = interpreted(5, &[("inner", false), ("middle", true), ("outer", true)]);
        let found = place(&stacks, thread, &[2, 6], 9);
        assert_eq!(placed(&found), [("inner", 2), ("middle", 2), ("outer", 6)]);
        assert_eq!(found.1, None);

        let found = place(&stacks, thread, &[2], 9);
        assert_eq!(placed(&found), [("inner", 9), ("middle", 9), ("outer", 9)]);
        assert_eq!(found.1, Some(Truncation::InterpretedUnplaced));

        let mut ended = stacks.clone();
        ended.threads[0].end = Some("unreadable".into());
        assert_eq!(
            place(&ended, thread, &[2, 6], 9).1,
            Some(Truncation::InterpretedEnded)
        );

        let mut doubled = stacks.clone();
        doubled.threads.push(doubled.threads[0].clone());
        let found = place(&doubled, thread, &[2, 6], 9);
        assert_eq!(found.0.len(), 6);
        assert_eq!(found.1, Some(Truncation::InterpretedUnplaced));

        let other = crate::ThreadId::new(6);
        assert_eq!(
            place(&stacks, other, &[2], 9),
            (Vec::new(), Some(Truncation::InterpretedUnknown))
        );
        assert_eq!(place(&stacks, other, &[], 9), (Vec::new(), None));
    }

    #[test]
    fn stacks_unwound_through_modules_since_read_again_are_unwound_again() {
        let own = std::process::id();
        let process = Pid::new(own);
        let mut stacks = Stacks::default();
        let executable = std::fs::read_link("/proc/self/exe").expect("this process's file");
        let mapped = perf::mappings(own)
            .expect("this process's mappings")
            .into_iter()
            .find(|mapped| {
                mapped.executable && mapped.path == executable.as_os_str().as_encoded_bytes()
            })
            .expect("this process maps its file's code");
        stacks.mapped(&decode::Mmap {
            pid: process,
            start: mapped.start,
            length: mapped.end - mapped.start,
            file_offset: mapped.file_offset,
            inode: Some(mapped.inode),
            executable: true,
            path: &mapped.path,
            time: 0,
        });

        let registers = [(
            crate::unwind::PROGRAM_COUNTER,
            nix::libc::getpid as *const () as usize as u64,
        )];
        let sample = SampledState {
            registers: &registers,
            stack: &[],
            chain: &[],
        };
        let mut rules = FrameRules::default();
        let first = stacks.unwinding(process, None);
        let second = stacks.unwinding(process, None);
        let (first, second) = (
            (first.unwind(&mut rules, sample), first),
            (second.unwind(&mut rules, sample), second),
        );
        assert!(
            first.0.0.last().is_some_and(|frame| frame.module.is_none()),
            "the C library's code was in a module: {:?}",
            first.0
        );

        let first = stacks.finish_sampled(process, sample, (&first.1, first.0), None);
        let second = stacks.finish_sampled(process, sample, (&second.1, second.0), None);
        assert_ne!(
            first.truncated,
            Some(Truncation::UnmappedAddress as u8),
            "the modules were not read again"
        );
        assert_eq!(second, first);
    }

    #[test]
    fn the_vdso_and_a_file_read_after_it_have_their_own_images() {
        let mut stacks = Stacks::default();
        let (vdso, _) = stacks.vdso().expect("microscope's own vDSO is readable");
        let file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/basic");
        let file = stacks.image(&file, 0);
        let id = |image: &Image| image.info.as_ref().map(|info| info.image.id());
        assert!(id(&vdso).is_some() && id(&file).is_some());
        assert_ne!(id(&vdso), id(&file));
    }

    #[test]
    fn exited_and_execed_processes_symbolize_until_their_buffered_events_are_reaped() {
        let own = std::process::id();
        let process = Pid::new(own);
        let mut stacks = Stacks::default();
        let executable = std::fs::read_link("/proc/self/exe").expect("this process's file");
        let mapped = perf::mappings(own)
            .expect("this process's mappings")
            .into_iter()
            .find(|mapped| {
                mapped.executable && mapped.path == executable.as_os_str().as_encoded_bytes()
            })
            .expect("this process maps its file's code");
        stacks.mapped(&decode::Mmap {
            pid: process,
            start: mapped.start,
            length: mapped.end - mapped.start,
            file_offset: mapped.file_offset,
            inode: Some(mapped.inode),
            executable: true,
            path: &mapped.path,
            time: 0,
        });

        let pc = mapped.start + 16;
        let call_stack = CallStack {
            addresses: vec![pc].into(),
            interpreted: Vec::new().into(),
            truncated: None,
        };

        // Pre-exec mappings remain available to capture() after execed(), while active unwinding
        // sees a clean slate until post-exec mappings arrive.
        stacks.execed(process);
        assert!(stacks.mapping_at(process, pc).is_none());
        let mut builder = CaptureBuilder::new();
        stacks.capture(process, &call_stack, &mut builder);
        assert_ne!(builder.frames()[0].module.get(), NONE);

        // Post-exit mappings survive mark_exited() and are freed only once reap_exited() observes
        // no retained events for the process.
        stacks.mapped(&decode::Mmap {
            pid: process,
            start: mapped.start,
            length: mapped.end - mapped.start,
            file_offset: mapped.file_offset,
            inode: Some(mapped.inode),
            executable: true,
            path: &mapped.path,
            time: 1,
        });
        stacks.mark_exited(process);
        stacks.reap_exited(&std::collections::BTreeSet::from([process]));
        assert!(stacks.mapping_at(process, pc).is_some());

        let mut after_exit = CaptureBuilder::new();
        stacks.capture(process, &call_stack, &mut after_exit);
        assert_ne!(after_exit.frames()[0].module.get(), NONE);

        stacks.reap_exited(&std::collections::BTreeSet::new());
        assert!(stacks.mapping_at(process, pc).is_none());
        assert!(stacks.retired_mapping_at(process, pc).is_none());
    }
}
