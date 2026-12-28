mod image;
mod live;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use foldhash::HashMap;

use self::image::{Deferred, Identity, Image, LoadedImage};
use crate::capture::builder::{CaptureBuilder, InterpretedPlace, LineInput};
use crate::capture::records::{FrameKind, NONE, Truncation};
use crate::debug_info::{DebugFileSearch, DebugInfo};
use crate::model::Pid;
use crate::process_atlas::sampler_wire::{self as sampler, RawPyLayout};
use crate::process_atlas::{
    InterpretedWait, LiveStop, NativeV8, Sampled, is_v8_entry_builtin, line_input, positions,
    read_record, v8_unreadable_truncated,
};
use crate::runtime_model::{
    self, InterpretedStacks, InterpretedThread, RuntimeImage, RuntimeModel,
};
use crate::syscalls::{CallStack, InterpretedCall};
use crate::target::perf_decode as decode;
use crate::target::perf_types;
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
pub(super) struct Mapped {
    pub(super) start: u64,
    pub(super) end: u64,
    pub(super) path: Arc<str>,
    pub(super) loaded: LoadedModule,
    image: Image,

    pub(super) generated: bool,

    pub(super) anonymous: bool,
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
pub(super) type StoredCodeKey = (Pid, ModuleImageId, u64, u64, u64);
pub(super) type StoredCodeRanges = Vec<(ImageAddress, ImageAddress)>;

pub struct Stacks {
    pub(super) access_table: super::ProcessAccessTable,
    pub(super) search: DebugFileSearch,
    images: HashMap<(PathBuf, u64), Image>,

    pub(super) processes: BTreeMap<Pid, Arc<Vec<Mapped>>>,
    retired: HashMap<Pid, Vec<Mapped>>,
    pub(super) exited: std::collections::BTreeSet<Pid>,
    rules: FrameRules,

    names: HashMap<(ModuleImageId, u64), Names>,
    pub(super) next_module: u32,

    pub(super) next_image: u32,

    vdso: Vdso,

    pub(super) runtimes: HashMap<(Pid, ModuleId), Option<Arc<dyn RuntimeModel>>>,

    pub(super) process_interpreters: HashMap<Pid, ProcessInterpreter>,

    /// Per-process cached image-relative `stored_builtins` ranges keyed by
    /// `(pid, image_id, load_bias, mapped_start, mapped_end)`. Cleared on
    /// `execed` and `forget`; never shared across processes.
    pub(super) stored_code: HashMap<StoredCodeKey, StoredCodeRanges>,

    uncovered: HashMap<Pid, std::collections::BTreeSet<u64>>,

    pub(super) anonymous: std::collections::BTreeSet<Pid>,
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

const fn host_target() -> crate::TargetDescription {
    match crate::backend::HOST_OS {
        crate::TargetOs::Macos => crate::TargetDescription::AARCH64_MACOS,
        crate::TargetOs::Linux => crate::TargetDescription::X86_64,
    }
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
        let is_aarch64 = sample
            .registers
            .iter()
            .any(|&(r, _)| r == crate::unwind::aarch64::PC);
        let pc_reg = if is_aarch64 {
            crate::unwind::aarch64::PC
        } else {
            crate::unwind::program_counter(host_target().architecture)
        };
        if let Some(&(_, pc)) = sample.registers.iter().find(|&&(r, _)| r == pc_reg) {
            live::ensure_loaded_at(&self.mapped, pc);
        }
        for &addr in sample.chain {
            live::ensure_loaded_at(&self.mapped, addr);
            live::ensure_loaded_at(&self.mapped, addr.wrapping_sub(1));
        }

        let max_passes = self.mapped.len().min(64) + 1;
        let mut last_result = (Vec::new(), StackEnd::Complete);
        for _ in 0..max_passes {
            let modules: Vec<UnwindModule<'_>> = self
                .mapped
                .iter()
                .filter_map(|mapped| {
                    let info = mapped.image.info_if_loaded()?.as_ref();
                    Some(UnwindModule {
                        loaded: mapped.loaded,
                        image: &info.image,
                        unwind: info.unwind.as_ref(),
                    })
                })
                .collect();
            let target = is_aarch64
                .then_some(host_target())
                .or_else(|| modules.first().map(|m| m.image.target()))
                .unwrap_or_else(host_target);
            let (frames, mut end) =
                unwind_sample(modules.as_slice(), target, rules, sample, MOST_FRAMES);
            if let Some(last) = frames.last()
                && last.module.is_none()
                && (live::ensure_loaded_at(&self.mapped, last.address.get())
                    || live::ensure_loaded_at(&self.mapped, last.address.get().wrapping_sub(1)))
            {
                continue;
            }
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
            last_result = (frames, end);
            break;
        }
        last_result
    }
}

pub type SharedStacks = Arc<std::sync::Mutex<Stacks>>;

impl Default for Stacks {
    fn default() -> Self {
        Self::new(&DebugFileOptions::default())
    }
}

struct Live(super::ProcessAccess);

impl MemoryReader for Live {
    fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
        let mut word = [0; 8];
        (self.0.read_memory(address.get(), &mut word).ok()? == 8).then(|| u64::from_le_bytes(word))
    }
}

impl Stacks {
    #[must_use]
    pub fn new(options: &DebugFileOptions) -> Self {
        Self {
            access_table: super::ProcessAccessTable::default(),
            search: crate::runtime_extensions::with_default_extensions(DebugFileSearch::new(
                options,
            )),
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
            stored_code: HashMap::default(),
            uncovered: HashMap::default(),
            anonymous: std::collections::BTreeSet::new(),
        }
    }

    #[allow(
        clippy::missing_const_for_fn,
        reason = "non-const on macOS where replacing ProcessAccessTable drops an Arc"
    )]
    pub fn set_access_table(&mut self, table: super::ProcessAccessTable) {
        self.access_table = table;
    }

    pub fn mapped(&mut self, mmap: &decode::Mmap<'_>) {
        let end = mmap.start.saturating_add(mmap.length);
        self.exited.remove(&mmap.pid);
        self.uncovered.remove(&mmap.pid);
        self.process_interpreters.remove(&mmap.pid);
        if perf_types::is_anonymous_code(mmap) {
            self.anonymous.insert(mmap.pid);
        }
        let process = Arc::make_mut(self.processes.entry(mmap.pid).or_default());
        process.retain(|mapped| mapped.end <= mmap.start || mapped.start >= end);
        if let Some(mapped) = self.module(mmap) {
            Arc::make_mut(self.processes.entry(mmap.pid).or_default()).push(mapped);
        }
        if perf_types::is_anonymous_code(mmap) && self.carries_v8(mmap.pid) {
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
            .flat_map(|mapped| mapped.iter().enumerate())
            .any(|(index, mapped)| {
                mapped.image.is_v8_if_loaded()
                    || (live::is_v8_candidate(&mapped.path, index == 0) && mapped.image.is_v8())
            })
    }

    pub(super) fn module(&mut self, mmap: &decode::Mmap<'_>) -> Option<Mapped> {
        let (image, bias) = if perf_types::is_vdso(mmap) {
            let (image, link) = self.vdso()?;
            let start = VirtualAddress::new(mmap.start);
            (image, LoadBias::between(ImageAddress::new(link), start))
        } else {
            let (file, bias) = crate::backend::identify_mmap(mmap)?;
            (self.image(&file, mmap.inode.unwrap_or(0)), bias)
        };

        let id = image.id();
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
        let vdso = crate::backend::own_vdso().and_then(|(data, link)| {
            let path = std::path::Path::new("[vdso]");
            let info = crate::debug_info::load_module_bytes(path, &data, id, &self.search).ok()?;
            let image = Image::new(
                Some(Arc::new(info)),
                Some(Arc::new(Identity::of(&data))),
                None,
            );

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
        self.stored_code.retain(|&(of, ..), _| of != process);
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
        self.stored_code.retain(|&(of, ..), _| of != process);
    }

    fn process_target(
        &self,
        process: Pid,
        registers: &[(crate::unwind::DwarfRegister, u64)],
    ) -> crate::TargetDescription {
        if registers
            .iter()
            .any(|&(r, _)| r == crate::unwind::aarch64::PC)
        {
            return host_target();
        }
        self.processes
            .get(&process)
            .and_then(|m| m.iter().find_map(|e| e.image.info_if_loaded()))
            .map_or_else(host_target, |info| info.image.target())
    }

    pub fn unwind_live(
        &mut self,
        process: Pid,
        thread: u64,
        registers: &[(crate::unwind::DwarfRegister, u64)],
        thread_pointer: Option<u64>,
    ) -> CallStack {
        let target = self.process_target(process, registers);
        let pc_reg = crate::unwind::program_counter(target.architecture);
        let instruction = registers
            .iter()
            .find_map(|&(register, value)| (register == pc_reg).then_some(value));
        let read_pid = crate::backend::live_memory_pid(process.get(), thread);
        let read_access = self.access_table.access(read_pid);
        self.cover(process, instruction);
        if let Some(pc) = instruction
            && let Some(mapped) = self.processes.get(&process)
        {
            live::ensure_loaded_at(mapped, pc);
        }
        let (mut frames, mut end) = self.unwind_live_lazy(process, target, registers, &read_access);
        if self.uncover(process, &frames, end, &[]) {
            (frames, end) = self.unwind_live_lazy(process, target, registers, &read_access);
        }
        let runtime = self.interpreter(process);
        let mut stack = stack(&frames, end);
        let proc_access = self.access_table.access(process.get());
        if let Some((model, loaded)) = &runtime
            && model
                .jit_code()
                .is_some_and(crate::runtime_model::JitCodeRuntime::owns_generated_code)
        {
            let pointers: BTreeMap<u64, u64> = thread_pointer
                .map(|pointer| (thread, pointer))
                .into_iter()
                .collect();
            let stop = LiveStop::for_stopped_access_thread(
                proc_access,
                thread,
                &pointers,
                loaded.load_bias,
            );
            stack.interpreted = self
                .code_frames(process, model.as_ref(), loaded, &stop, thread, &frames)
                .into();
            return stack;
        }

        let modules = self.modules(process);
        if let Some((model, loaded)) = runtime
            && let Some(read) = model.interpreted_runtime().and_then(|interp| {
                interp.interpreted(&LiveStop::for_access_thread(
                    proc_access,
                    thread,
                    loaded.load_bias,
                ))
            })
        {
            let activations = activations(model.as_ref(), &modules, &frames);
            let thread = crate::ThreadId::new(thread);
            let (interpreted, truncation) = place(
                &read.value,
                thread,
                &activations,
                stack.addresses.len(),
                stack.truncated.is_none(),
            );
            stack.interpreted = interpreted.into();
            stack.truncated = stack
                .truncated
                .or_else(|| truncation.map(|reason| reason as u8));
        }

        stack
    }

    fn unwind_live_lazy(
        &self,
        process: Pid,
        target: crate::TargetDescription,
        registers: &[(crate::unwind::DwarfRegister, u64)],
        read_access: &crate::process_atlas::ProcessAccess,
    ) -> (Vec<SampledFrame>, StackEnd) {
        let Some(mapped) = self.processes.get(&process) else {
            let empty: &[UnwindModule<'_>] = &[];
            return unwind_memory(
                empty,
                target,
                registers,
                &mut Live(read_access.clone()),
                MOST_FRAMES,
            );
        };
        let max_passes = mapped.len().min(64) + 1;
        for _ in 0..max_passes {
            let (frames, end) = unwind_memory(
                self.modules(process).as_slice(),
                target,
                registers,
                &mut Live(read_access.clone()),
                MOST_FRAMES,
            );
            if let Some(last) = frames.last()
                && last.module.is_none()
                && (live::ensure_loaded_at(mapped, last.address.get())
                    || live::ensure_loaded_at(mapped, last.address.get().wrapping_sub(1)))
            {
                continue;
            }
            return (frames, end);
        }
        (Vec::new(), StackEnd::Complete)
    }

    fn interpreter(&mut self, process: Pid) -> Option<(Arc<dyn RuntimeModel>, LoadedModule)> {
        if let Some(cached) = self.process_interpreters.get(&process) {
            return cached.clone();
        }
        let mut found = None;
        let proc_access = self.access_table.access(process.get());
        for (index, mapped) in self.processes.get(&process)?.iter().enumerate() {
            if mapped.loaded.window.is_some() || !live::is_runtime_candidate(mapped, index == 0) {
                continue;
            }
            let model = self
                .runtimes
                .entry((process, mapped.loaded.id))
                .or_insert_with(|| {
                    let info = mapped.image.info()?;
                    let image: Arc<dyn RuntimeImage + Send + Sync> = Arc::clone(&info.image) as _;
                    if microscope_lang_python::runtime_from_runtime_image(image.as_ref()).is_none()
                        && microscope_lang_node::runtime_from_runtime_image(image.as_ref())
                            .is_none()
                    {
                        return None;
                    }
                    let stop = LiveStop::with_access(proc_access.clone(), mapped.loaded.load_bias);
                    crate::runtime_extensions::detect_runtimes(&image)
                        .into_iter()
                        .flatten()
                        .find(|model| {
                            model.jit_code().is_some_and(
                                crate::runtime_model::JitCodeRuntime::owns_generated_code,
                            ) || model
                                .interpreted_runtime()
                                .and_then(|interp| interp.walked_threads(&stop))
                                .is_some()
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
        thread: u64,
        frames: &[SampledFrame],
    ) -> Vec<InterpretedCall> {
        let stored = model
            .jit_code()
            .map_or_else(Vec::new, |jit| jit.process_code(stop));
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
                thread: crate::ThreadId::new(thread),
                instruction,
                after_call,
                generated,
                image_instruction,
                entered,
                registers: &registers,
            };
            let Some(described) = model.jit_code().and_then(|jit| jit.code_frame(stop, &code))
            else {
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
                && model.jit_code().is_some_and(|jit| {
                    jit.owns_code(mapped.loaded.load_bias.wrapping_unload(address))
                }))
            || stored
                .iter()
                .any(|range| range.start <= address && address < range.end);
        owned.then_some(generated)
    }

    fn native_v8_kind(
        &self,
        process: Pid,
        (model, runtime, stored): (
            &dyn RuntimeModel,
            &LoadedModule,
            &[crate::AddressRange<VirtualAddress>],
        ),
        address: VirtualAddress,
    ) -> NativeV8 {
        let Some(generated) = self.owned_at(process, model, runtime, stored, address) else {
            return NativeV8::None;
        };
        if generated {
            return NativeV8::Active;
        }
        let is_entry = self
            .mapping_at(process, address.get())
            .and_then(|mapped| {
                let info = mapped.image.info()?;
                let image_addr = mapped.loaded.load_bias.wrapping_unload(address);
                Some(is_v8_entry_builtin(&info.image.symbolize(image_addr)?.name))
            })
            .unwrap_or(false);
        if is_entry {
            NativeV8::Entry
        } else {
            NativeV8::Active
        }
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
        let positions = positions(&natives, &walked);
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
            let Some(functions) = model
                .jit_code()
                .and_then(|jit| jit.sampled_code_frame(stop, &frame))
            else {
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
        if !model
            .jit_code()
            .is_some_and(crate::runtime_model::JitCodeRuntime::owns_generated_code)
        {
            return None;
        }
        let runtime = self.processes.get(&process)?.iter().find_map(|mapped| {
            if mapped.loaded.window.is_some() {
                return None;
            }
            microscope_lang_node::runtime_from_image(&mapped.image.info_if_loaded()?.image)
        })?;
        Some(match runtime.layout {
            Ok(layout) => sampler::v8_layout(&layout)
                .map_err(|missing| format!("V8's layout has no {missing}")),
            Err(why) => Err(why.to_string()),
        })
    }

    pub fn go_layout(&mut self, process: Pid) -> Option<Result<sampler::RawGoLayout, String>> {
        self.processes
            .get(&process)?
            .iter()
            .enumerate()
            .find_map(|(index, mapped)| {
                if mapped.loaded.window.is_some() || !live::is_go_candidate(mapped, index == 0) {
                    return None;
                }
                let image = &mapped.image.info()?.image;
                let layout = crate::runtime_model::go_stack_layout(image.as_ref())?.ok()?;
                Some(
                    sampler::go_layout(&layout, Some(mapped.loaded.load_bias))
                        .map_err(str::to_owned),
                )
            })
    }

    pub fn python_layout(&mut self, process: Pid) -> Option<Result<RawPyLayout, String>> {
        self.interpreter(process)?;
        let (python, bias) = self.processes.get(&process)?.iter().find_map(|mapped| {
            self.runtimes.get(&(process, mapped.loaded.id))?.as_ref()?;
            let python =
                microscope_lang_python::runtime_from_image(&mapped.image.info_if_loaded()?.image)?;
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
        let runtime = self.interpreter(process);
        let mut stack = stack(&frames, end);
        if let Some((model, loaded)) = runtime.clone()
            && !model
                .jit_code()
                .is_some_and(crate::runtime_model::JitCodeRuntime::owns_generated_code)
        {
            let modules = self.modules(process);
            let activations = activations(model.as_ref(), &modules, &frames);
            let stop =
                LiveStop::with_access(self.access_table.access(process.get()), loaded.load_bias);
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
            let (interpreted, truncation) = place(
                &read,
                thread,
                &activations,
                stack.addresses.len(),
                stack.truncated.is_none(),
            );
            stack.interpreted = interpreted.into();
            stack.truncated = stack
                .truncated
                .or_else(|| truncation.map(|reason| reason as u8));
        } else if let Some((model, loaded)) = runtime {
            self.finish_v8_sampled(
                process,
                (model.as_ref(), &loaded),
                &frames,
                end,
                python,
                &mut stack,
            );
        }

        stack
    }

    fn finish_v8_sampled(
        &self,
        process: Pid,
        (model, loaded): (&dyn RuntimeModel, &LoadedModule),
        frames: &[SampledFrame],
        end: StackEnd,
        python: Option<&[u8]>,
        stack: &mut CallStack,
    ) {
        let stop = LiveStop::with_access(self.access_table.access(process.get()), loaded.load_bias);
        let stored = model
            .jit_code()
            .map_or_else(Vec::new, |jit| jit.process_code(&stop));
        let native_v8: Vec<_> = frames
            .iter()
            .map(|frame| {
                (
                    frame.address,
                    frame.frame_pointer,
                    self.native_v8_kind(process, (model, loaded, &stored), frame.address),
                )
            })
            .collect();
        let runs_v8 = native_v8.iter().any(|(_, _, kind)| *kind != NativeV8::None);
        let record = python
            .filter(|bytes| sampler::is_v8(bytes))
            .and_then(|bytes| sampler::decode_v8(bytes).ok());
        let truncation = match record {
            Some(record) => {
                stack.interpreted = self
                    .sampled_code_frames(process, (model, loaded, &stored), &stop, frames, &record)
                    .into();
                match record.end {
                    sampler::V8End::Complete => None,
                    sampler::V8End::Bounded => Some(Truncation::InterpretedEnded),
                    sampler::V8End::Unreadable => {
                        let walked: Vec<_> = record
                            .frames
                            .iter()
                            .map(|sampled| (sampled.fp, native_address(sampled)))
                            .collect();
                        v8_unreadable_truncated(
                            matches!(end, StackEnd::Complete),
                            &native_v8,
                            &walked,
                        )
                        .then_some(Truncation::InterpretedEnded)
                    }
                    sampler::V8End::NoLayout => runs_v8.then_some(Truncation::InterpretedUnknown),
                }
            }
            None => runs_v8.then_some(Truncation::InterpretedUnknown),
        };
        stack.truncated = stack
            .truncated
            .or_else(|| truncation.map(|reason| reason as u8));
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

    fn code_mapping(
        &self,
        process: Pid,
        address: u64,
        innermost: bool,
        allow_retired: bool,
    ) -> (u64, Option<Mapped>) {
        let lookup = |addr: u64| {
            let mapped = self.mapping_at(process, addr);
            if allow_retired {
                mapped.or_else(|| self.retired_mapping_at(process, addr))
            } else {
                mapped
            }
        };
        if innermost {
            return (address, lookup(address));
        }

        let prev = address.wrapping_sub(1);
        let prev_mapped = lookup(prev);
        let needs_fallback = prev_mapped.as_ref().is_none_or(|mapped| {
            mapped.image.info().is_some_and(|info| {
                let image_addr = mapped
                    .loaded
                    .load_bias
                    .wrapping_unload(VirtualAddress::new(prev));
                info.unwind.frame_pointer_rule(image_addr)
                    == crate::unwind::FramePointerRule::NoUnwindInfo
            })
        });
        if needs_fallback && let Some(exact_mapped) = lookup(address) {
            // Only fall back from `pc - 1` to `pc` when `pc - 1` is unmapped or lacks
            // unwind info, preserving `pc - 1` for normal and `noreturn` calls.
            let exact_usable = prev_mapped.is_none()
                || exact_mapped.image.info().is_some_and(|info| {
                    let image_addr = exact_mapped
                        .loaded
                        .load_bias
                        .wrapping_unload(VirtualAddress::new(address));
                    info.unwind.frame_pointer_rule(image_addr)
                        != crate::unwind::FramePointerRule::NoUnwindInfo
                });
            if exact_usable {
                return (address, Some(exact_mapped));
            }
        }
        (prev, prev_mapped)
    }

    fn frame(&mut self, process: Pid, address: u64, innermost: bool) -> Frame {
        let (code, mapped) = self.code_mapping(process, address, innermost, false);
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
        let (symbol, source) = match mapped.image.info() {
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
            let (code, mapped) = self.code_mapping(process, address, index == 0, true);
            let Some(mapped) = mapped else {
                frames.push(builder.frame(FrameKind::Native, NONE, code, 0));
                continue;
            };

            let image_address = mapped
                .loaded
                .load_bias
                .wrapping_unload(VirtualAddress::new(code))
                .get();
            let module = mapped.image.identity().map_or(NONE, |identity| {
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
                && let Some(lines) = mapped
                    .image
                    .symbolize_address(ImageAddress::new(image_address), &self.search)
            {
                let inputs: Vec<LineInput<'_>> = lines.iter().map(line_input).collect();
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
                let info = mapped.image.info_if_loaded()?.as_ref();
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
                .is_some_and(|name| {
                    model
                        .interpreted_runtime()
                        .is_some_and(|interp| interp.activation(name, inner))
                })
        })
        .collect()
}

fn place(
    stacks: &InterpretedStacks,
    thread: crate::ThreadId,
    activations: &[usize],
    natives: usize,
    native_complete: bool,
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
    let exact = segments.len() == activations.len();
    let (leading, paired) = if segments.len() > activations.len() && native_complete {
        segments.split_at(segments.len() - activations.len())
    } else {
        (&[][..], segments.as_slice())
    };

    let mut placed = Vec::with_capacity(frames.len());
    for segment in leading {
        placed.extend(segment.iter().map(|frame| call(frame, 0)));
    }
    let mut paired = paired.iter();
    for &activation in activations {
        if let Some(segment) = paired.next() {
            placed.extend(segment.iter().map(|frame| call(frame, activation)));
        }
    }
    for segment in paired {
        placed.extend(segment.iter().map(|frame| call(frame, natives)));
    }

    let truncation = if exact {
        interpreted
            .end
            .is_some()
            .then_some(Truncation::InterpretedEnded)
    } else {
        Some(Truncation::InterpretedUnplaced)
    };
    (placed, truncation)
}

#[cfg(test)]
mod tests;
