use std::sync::Arc;

use super::super::interpreted::{self, Sampled};
use super::super::tasks::InterpretedWait;
use super::modules::ModuleIndex;
use crate::capture::builder::LineInput;
use crate::capture::records::{AccountKind, FrameKind, NONE, Truncation, role_number};
use crate::profiler::perf_decode as decode;

use crate::CodeRole;
use crate::capture::CaptureBuilder;
use crate::model::Pid;
use crate::unwind::sample::{FrameRules, SampledFrame, SampledState, StackEnd, unwind_sample_into};

use super::state::{Mapped, PreUnwound, Share, classify_stack_end};
use super::{NamedFrame, Processor, code_at, find_interpreter, image_of};

fn is_v8_builtin(name: &str) -> bool {
    name.starts_with("Builtins_")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AddressMeta {
    module: Option<usize>,
    symbol: Option<crate::SymbolId>,
    name: Option<std::sync::Arc<str>>,
    role: crate::CodeRole,
}

fn address_meta(modules: &ModuleIndex, address: u64) -> AddressMeta {
    use crate::unwind::Modules as _;
    let Some((module_index, image_address)) =
        modules.module_at(crate::VirtualAddress::new(address))
    else {
        return AddressMeta {
            module: None,
            symbol: None,
            name: None,
            role: crate::CodeRole::Ordinary,
        };
    };
    let um = modules.module(module_index);
    let role = um.image.code_role(image_address);
    let (symbol, name) = match um.image.symbolize(image_address) {
        Some(loc) => (Some(loc.symbol), Some(loc.name)),
        None => (None, None),
    };
    AddressMeta {
        module: Some(module_index),
        symbol,
        name,
        role,
    }
}

fn same_activation(precise: &AddressMeta, frame_index: usize, frame: &AddressMeta) -> bool {
    if precise.module.is_some()
        && precise.module == frame.module
        && precise.symbol.is_some()
        && precise.symbol == frame.symbol
    {
        return true;
    }
    if precise.role == crate::CodeRole::Interpreter
        && frame.role == crate::CodeRole::Interpreter
        && precise.module == frame.module
    {
        return true;
    }
    if frame_index != 0 {
        return false;
    }
    // At the leaf frame, V8 builtins tail-jump to each other within one JS
    // frame, and anonymous JIT pages carry no ELF symbols.
    match (precise.module, frame.module) {
        (Some(mod_a), Some(mod_b)) if mod_a == mod_b => {
            match (precise.name.as_deref(), frame.name.as_deref()) {
                (Some(a), Some(b)) => is_v8_builtin(a) && is_v8_builtin(b),
                (None, None) => true,
                _ => false,
            }
        }
        (None, None) => true,
        _ => false,
    }
}

fn reconcile_precise_leaf(
    frames: &mut Vec<SampledFrame>,
    limit: usize,
    precise_va: crate::VirtualAddress,
    mut describe: impl FnMut(u64) -> AddressMeta,
) -> Option<crate::VirtualAddress> {
    let precise = describe(precise_va.get());

    // If `precise_va` belongs to the leaf or one of its callers in the unwound
    // stack — or to a sibling tail-calling interpreter / V8 builtin at the
    // leaf — trim any post-tag callees instead of prepending a duplicate frame.
    let caller_idx = frames.iter().enumerate().position(|(idx, frame)| {
        let frame_meta = describe(frame.address.get());
        same_activation(&precise, idx, &frame_meta)
    });

    if let Some(caller_idx) = caller_idx {
        if caller_idx > 0 {
            frames.drain(..caller_idx);
        }
        if let Some(leaf) = frames.first_mut() {
            let unwind_addr = leaf.address;
            leaf.address = precise_va;
            leaf.module = precise.module;
            leaf.role = precise.role;
            return Some(unwind_addr);
        }
        return None;
    }

    if limit == 0 {
        return None;
    }

    // Do not synthesize a `frame_pointer: None` leaf across a V8 builtin or
    // anonymous JIT transition: BPF V8 frame placement matches `frames` by
    // `(address, frame_pointer)` against the interrupt-time stack.
    let leaf_is_jit_or_builtin = frames.first().is_some_and(|leaf| {
        let leaf_meta = describe(leaf.address.get());
        leaf_meta.module.is_none() || leaf_meta.name.as_deref().is_some_and(is_v8_builtin)
    });
    let precise_is_jit_or_builtin =
        precise.module.is_none() || precise.name.as_deref().is_some_and(is_v8_builtin);
    if leaf_is_jit_or_builtin || precise_is_jit_or_builtin {
        return frames.first().map(|_| precise_va);
    }

    frames.insert(
        0,
        SampledFrame {
            address: precise_va,
            module: precise.module,
            role: precise.role,
            frame_pointer: None,
            cfa: None,
        },
    );
    frames.truncate(limit);
    None
}

/// Where a thread made the system call whose first or last kernel instructions
/// a precise sample interrupted, still on the user's stack.
///
/// AMD IBS tags a user instruction, but can interrupt the thread after it entered
/// the kernel, which the disabled interrupts show: user code cannot disable them.
/// `syscall` leaves `RSP` alone, `RIP` in `RCX`, and the flags in `R11`. The kernel
/// has yet to save them, so the call chain is from an earlier entry.
fn syscall_address(registers: &[(crate::unwind::DwarfRegister, u64)]) -> Option<u64> {
    const INTERRUPTS: u64 = 1 << 9;
    const KERNEL: u64 = 1 << 63;
    const R11: crate::unwind::DwarfRegister = crate::unwind::DwarfRegister::new(11);

    let register = |number| {
        registers
            .iter()
            .find_map(|&(register, value)| (register == number).then_some(value))
    };
    let entered = register(decode::DWARF_FLAGS)? & INTERRUPTS == 0
        && register(R11)? & INTERRUPTS != 0
        && register(crate::unwind::STACK_POINTER)? & KERNEL == 0;
    register(crate::unwind::x86_64::RCX).filter(|address| entered && address & KERNEL == 0)
}

pub(super) fn unwind_with_modules(
    modules: &Arc<ModuleIndex>,
    rules: &mut FrameRules,
    registers: &mut [(crate::unwind::DwarfRegister, u64)],
    chain: &[u64],
    sample: &decode::Sample<'_>,
    (limit, stack_bytes): (usize, u64),
    frames: &mut Vec<SampledFrame>,
) -> (StackEnd, Option<crate::VirtualAddress>) {
    let target = modules.target_for_sample(registers, chain);
    let pc_reg = crate::unwind::program_counter(target.architecture);

    let syscall = sample
        .exact_ip
        .then(|| syscall_address(registers))
        .flatten();
    let chain = if syscall.is_some() { &[] } else { chain };

    // For precise samples (PEBS / AMD IBS / Arm SPE), the kernel writes the precise IP
    // into `REGS_USER` while `SP`/`FP`/stack copy and `PERF_SAMPLE_CALLCHAIN`
    // reflect the interrupt state. When they differ, unwind CFI from the
    // consistent interrupt IP (`chain[0]`) and attribute the leaf to the
    // precise IP so prologue/epilogue/ret skew cannot corrupt caller stacks.
    let pc_entry = sample
        .exact_ip
        .then(|| {
            let pc_idx = registers.iter().position(|&(reg, _)| reg == pc_reg)?;
            let precise_ip = registers.get(pc_idx)?.1;
            let intr_ip = syscall.or_else(|| chain.first().copied())?;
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
    let end = unwind_sample_into(&**modules, target, rules, state, limit, frames);
    let leaf_unwind_address = if let Some((pc_idx, precise_ip, _intr_ip)) = pc_entry {
        if let Some(slot) = registers.get_mut(pc_idx) {
            slot.1 = precise_ip;
        }
        reconcile_precise_leaf(
            frames,
            limit,
            crate::VirtualAddress::new(precise_ip),
            |addr| address_meta(modules, addr),
        )
    } else {
        None
    };

    (
        classify_stack_end(end, sample, stack_bytes),
        leaf_unwind_address,
    )
}

impl Processor {
    pub(super) fn unwind(
        &mut self,
        sample: &decode::Sample<'_>,
        frames: &mut Vec<SampledFrame>,
    ) -> (StackEnd, Option<crate::VirtualAddress>, Arc<ModuleIndex>) {
        let modules = self
            .modules
            .processes
            .entry(sample.pid)
            .or_default()
            .mapped
            .index(&self.modules.images);
        let (end, leaf_unwind_address) = unwind_with_modules(
            &modules,
            &mut self.unwind.rules,
            &mut self.unwind.registers,
            &self.unwind.chain,
            sample,
            (self.unwind.limit, self.unwind.stack_bytes),
            frames,
        );
        (end, leaf_unwind_address, modules)
    }

    pub(super) fn kernel_leaf(&mut self, sample: &decode::Sample<'_>) -> Option<u32> {
        (self.unwind.kernel_stacks && sample.kernel).then(|| {
            let call =
                self.probes.paired.as_ref().and_then(|(_, bytes)| {
                    crate::process_atlas::sampler_wire::kernel_syscall(bytes)
                });
            let function = self.unwind.kernel_leaves.entry(call).or_insert_with(|| {
                call.map_or_else(
                    || "[kernel: unknown]".to_owned(),
                    |call| format!("[kernel: {}]", call.display_name()),
                )
            });
            let function = function.as_str();
            let name = self.sink.builder.string(function);
            let leaf = self
                .sink
                .builder
                .frame(FrameKind::Kernel, NONE, u64::from(name), 0);
            if !self.sink.builder.symbolized(leaf) {
                self.sink.builder.symbolize(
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

    pub(super) fn sample(&mut self, sample: &decode::Sample<'_>) {
        self.sample_inner(sample, None);
    }

    #[allow(clippy::too_many_lines)]
    pub(super) fn sample_inner(
        &mut self,
        sample: &decode::Sample<'_>,
        preunwound: Option<PreUnwound>,
    ) {
        self.stats.samples_recorded = self.stats.samples_recorded.saturating_add(1);
        if sample.exact_ip {
            self.stats.exact_ip_samples = self.stats.exact_ip_samples.saturating_add(1);
        }
        let kernel = self.kernel_leaf(sample);
        let time = sample.time.cast_signed();
        let thread = self.thread(sample.pid, sample.tid, time);
        let state = self.modules.processes.entry(sample.pid).or_default();
        if !std::mem::replace(&mut state.command_read, true) {
            self.read_command(sample.pid, time);
        }
        self.unwind.registers.clear();
        let dwarf_regs: &[crate::unwind::DwarfRegister] =
            if sample.registers.len() == decode::AARCH64_DWARF_REGISTERS.len() {
                decode::AARCH64_DWARF_REGISTERS.as_slice()
            } else {
                decode::DWARF_REGISTERS.as_slice()
            };
        self.unwind
            .registers
            .extend(dwarf_regs.iter().copied().zip(sample.registers.iter()));

        if let Some((address, branch)) = self.sink.repeats {
            let register = |number| {
                self.unwind
                    .registers
                    .iter()
                    .find_map(|(register, value)| (*register == number).then_some(*value))
            };

            let at = register(crate::unwind::PROGRAM_COUNTER) == Some(address);
            if at && register(decode::DWARF_FLAGS).is_some_and(|flags| branch.taken(flags)) {
                self.sink.builder.count(AccountKind::Repeats as u32, 1);
                return;
            }
        }

        self.unwind.chain.clear();
        self.unwind.chain.extend(sample.user_chain());
        self.sink
            .builder
            .count(AccountKind::StackBytes as u32, sample.stack.len() as u64);

        let mut scratch = std::mem::take(&mut self.unwind.scratch);
        let (mut end, mut leaf_unwind_address, mut modules) = match preunwound {
            Some(pre) => {
                let current = self
                    .modules
                    .processes
                    .entry(sample.pid)
                    .or_default()
                    .mapped
                    .index(&self.modules.images);
                if Arc::ptr_eq(&current, &pre.modules) {
                    scratch.frames = pre.frames;
                    (pre.end, pre.leaf_unwind_address, pre.modules)
                } else {
                    self.unwind(sample, &mut scratch.frames)
                }
            }
            None => self.unwind(sample, &mut scratch.frames),
        };
        if self.refresh_perf_map(sample, &scratch.frames, &mut scratch.addresses) {
            (end, leaf_unwind_address, modules) = self.unwind(sample, &mut scratch.frames);
        }
        if let Some((_, bytes)) = &self.probes.paired {
            end = crate::process_atlas::sampler_wire::stitch_go_stack(
                modules.as_ref(),
                &mut scratch.frames,
                end,
                bytes,
                self.unwind.limit,
            );
        }
        let (frames, owners) = (&scratch.frames, modules.owners());

        if let Some(leaf) = frames.first() {
            self.note_task(sample.pid, thread, time, leaf, owners);
        }

        self.native_frames(frames, owners, (&mut scratch.named, &mut scratch.keys));
        let (interpreted, running) = self.sampled_interpreted(sample, thread, frames);
        self.activations(sample.pid, &scratch.named, &mut scratch.native);
        let native = &scratch.native;

        if let Some(task) = running
            && self.tasks.tasks_of == Some(sample.pid)
        {
            self.tasks.unclaimed.push((thread, time, task));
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
            && self.probes.interpreted.as_ref().is_some_and(|found| {
                let (processes, images) = (&self.modules.processes, &self.modules.images);
                let code = |address| code_at(processes, images, sample.pid, address);
                frames
                    .iter()
                    .any(|frame| found.runs_v8(sample.pid, &code, frame.address))
            });
        let cut = interpreted::v8_cut(&interpreted, runs_v8);
        let marker = if let Sampled::Placed { frames: placed, .. } = interpreted {
            self.splice_placed(
                native,
                (frames, &scratch.keys),
                leaf_unwind_address,
                &placed,
            );
            cut
        } else {
            self.splice_interpreted(native, interpreted).or(cut)
        };

        let truncation = match end {
            StackEnd::Truncated(reason, module) => Some((
                reason,
                module
                    .and_then(|module| owners.get(module))
                    .map_or(NONE, |owner| {
                        image_of(&self.modules.images, owner.image).module
                    }),
            )),
            StackEnd::Complete => marker.map(|marker| (marker, NONE)),
        };
        self.unwind.scratch = scratch;

        if let Some((reason, module)) = truncation {
            let frame = self.sink.builder.truncation(reason, module);
            self.unwind.frames.push(frame);
            self.sink
                .builder
                .count(AccountKind::Truncated as u32 + reason as u32, 1);
        }

        if let Some(leaf) = kernel {
            self.unwind.frames.insert(0, leaf);
        }

        let stack = self.sink.builder.stack(&self.unwind.frames);
        let event = self
            .sink
            .event_by_id
            .get(&sample.identifier)
            .copied()
            .unwrap_or(0);
        self.sink
            .builder
            .sample_with_event(thread, time, sample.period, stack, NONE, event);
        if let (Some(stall_event), Some(stalls)) =
            (self.sink.ibs_stalls_event, sample.ibs_stall_cycles)
            && stalls > 0
        {
            self.sink
                .builder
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
        if let Some(unkept) = self.sink.unkept.take() {
            share.from = unkept.from;
            share.raised += unkept.raised;
        }

        match self.sink.shares.last_mut() {
            Some(last) if kept == 0 && last.until == share.from => {
                last.until = share.until;
                last.raised += share.raised;
            }
            _ if kept == 0 => self.sink.unkept = Some(share),
            last => {
                debug_assert!(
                    last.is_none_or(|last| last.until <= share.from),
                    "periods overlap at {from}"
                );
                self.sink.shares.push(share);
            }
        }
    }

    pub(super) fn scale(&self, builder: &mut CaptureBuilder) {
        let shares = &self.sink.shares;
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

    pub(super) fn sampled_interpreted(
        &mut self,
        sample: &decode::Sample<'_>,
        thread: u32,
        frames: &[crate::unwind::sample::SampledFrame],
    ) -> (Sampled, Option<u64>) {
        let paired = self.probes.paired.take();
        let Some(interpreted) = &mut self.probes.interpreted else {
            return (Sampled::None, None);
        };

        if let Some(process) = self.modules.processes.get(&sample.pid) {
            find_interpreter(interpreted, sample.pid, process, &self.modules.images);
        }

        let stack = paired
            .as_ref()
            .filter(|(_, bytes)| !crate::process_atlas::sampler_wire::is_v8(bytes))
            .and_then(|(_, bytes)| crate::process_atlas::sampler_wire::decode(bytes).ok());
        let time = sample.time.cast_signed();
        let label_period = self.probes.label_period_ns.unwrap_or(sample.period);
        if let Some(stack) = &stack {
            interpreted.label(
                &mut self.sink.builder,
                thread,
                (time, label_period),
                stack.gil,
            );
        }
        let javascript = paired
            .as_ref()
            .filter(|(_, bytes)| crate::process_atlas::sampler_wire::is_v8(bytes))
            .and_then(|(_, bytes)| crate::process_atlas::sampler_wire::decode_v8(bytes).ok());
        if let Some(javascript) = javascript {
            interpreted.isolate(
                &mut self.sink.builder,
                (sample.pid, sample.tid, thread),
                (time, label_period),
                javascript.isolate,
            );
        }

        let (processes, images) = (&self.modules.processes, &self.modules.images);
        let code = |address| code_at(processes, images, sample.pid, address);
        let sampled = interpreted.paired(
            sample.pid,
            paired.as_ref().map(|(key, bytes)| (*key, bytes.as_slice())),
            &code,
            frames,
        );
        let running = stack.and_then(|stack| stack.running_task);
        self.probes.paired = paired;
        self.recycle_paired();
        (sampled, running)
    }

    pub(super) fn recycle_paired(&mut self) {
        if let Some((_, bytes)) = self.probes.paired.take() {
            self.probes.paired_bytes = bytes;
        }
    }

    pub(super) fn activations(
        &self,
        pid: Pid,
        named: &[NamedFrame],
        native: &mut Vec<(u32, bool)>,
    ) {
        native.clear();
        let inners = std::iter::once(None).chain(named.iter().map(|(_, name)| name.as_deref()));
        native.extend(named.iter().zip(inners).map(|((frame, name), inner)| {
            let activation = name.as_deref().is_some_and(|name| {
                self.probes
                    .interpreted
                    .as_ref()
                    .is_some_and(|found| found.activation(pid, name, inner))
            });
            (*frame, activation)
        }));
    }

    pub(super) fn native_frames(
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
                        image_of(&self.modules.images, owner.image).module,
                        owner.loaded.load_bias.wrapping_unload(frame.address).get(),
                    )
                },
            );
            let generated = frame
                .module
                .and_then(|module| owners.get(module))
                .is_some_and(|owner| image_of(&self.modules.images, owner.image).generated);
            let role = if generated {
                role_number(CodeRole::Interpreter)
            } else if owner.is_some() {
                role_number(frame.role)
            } else {
                0
            };
            let id = self
                .sink
                .builder
                .frame(FrameKind::Native, key.0, key.1, role);
            keys.push(key);

            let name = owner
                .filter(|_| frame.role == CodeRole::Interpreter)
                .and_then(|owner| {
                    let info = image_of(&self.modules.images, owner.image).info.as_ref()?;
                    let address = owner.loaded.load_bias.wrapping_unload(frame.address);
                    Some(info.image.symbolize(address)?.name)
                });
            native.push((id, name));
        }
    }

    pub(super) fn splice_interpreted(
        &mut self,
        native: &[(u32, bool)],
        interpreted: Sampled,
    ) -> Option<Truncation> {
        self.unwind.frames.clear();
        let natives = native.iter().map(|&(frame, _)| frame);
        let (frames, ended) = match interpreted {
            Sampled::None | Sampled::Placed { .. } => {
                self.unwind.frames.extend(natives);
                return None;
            }
            Sampled::Unknown => {
                self.unwind.frames.extend(natives);
                return interpreted::unknown_cuts(native).then_some(Truncation::InterpretedUnknown);
            }
            Sampled::Frames { frames, ended } => (frames, ended),
        };

        let mut segments = vec![Vec::new()];

        for frame in &frames {
            let wait = InterpretedWait::of_frame(frame);
            let id = self.sink.builder.interpreted(&wait.place());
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
            self.unwind.frames = spliced;
            return ended.then_some(Truncation::InterpretedEnded);
        }

        self.unwind.frames.extend(natives);
        self.unwind.frames.extend(segments.into_iter().flatten());
        Some(Truncation::InterpretedUnplaced)
    }

    pub(super) fn splice_placed(
        &mut self,
        native: &[(u32, bool)],
        (frames, keys): (&[crate::unwind::sample::SampledFrame], &[(u32, u64)]),
        leaf_unwind_address: Option<crate::VirtualAddress>,
        placed: &[interpreted::PlacedFrame],
    ) {
        self.unwind.frames.clear();
        let natives: Vec<_> = frames
            .iter()
            .enumerate()
            .map(|(index, frame)| {
                let alt = (index == 0).then_some(leaf_unwind_address).flatten();
                let address = if let Some(alt) = alt
                    && placed.first().is_some_and(|first| {
                        first.address == alt
                            && frame
                                .frame_pointer
                                .is_none_or(|fp| fp == first.frame_pointer)
                    }) {
                    alt
                } else {
                    frame.address
                };
                (address, frame.frame_pointer)
            })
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
                let id = self.sink.builder.interpreted(&wait.place());
                if let Some(slot) = before.get_mut(index) {
                    slot.push(id);
                }
            }
        }
        let interpreter = role_number(CodeRole::Interpreter);
        for (index, &(id, _)) in native.iter().enumerate() {
            let functions = before.get(index).map_or(&[][..], Vec::as_slice);
            let own = self
                .sink
                .builder
                .frames()
                .get(id as usize)
                .map(|frame| frame.role);
            if !functions.is_empty() && own != Some(interpreter) {
                self.unwind.frames.push(id);
                self.unwind.frames.extend_from_slice(functions);
                continue;
            }
            self.unwind.frames.extend_from_slice(functions);
            let id = match (functions.is_empty(), keys.get(index)) {
                (false, Some(&(module, address))) => {
                    self.sink
                        .builder
                        .frame(FrameKind::Native, module, address, interpreter)
                }
                _ => id,
            };
            self.unwind.frames.push(id);
        }
        if let Some(outer) = before.last() {
            self.unwind.frames.extend_from_slice(outer);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SymbolId, VirtualAddress};

    fn frame(address: u64, module: Option<usize>, role: CodeRole, fp: Option<u64>) -> SampledFrame {
        SampledFrame {
            address: VirtualAddress::new(address),
            module,
            role,
            frame_pointer: fp,
            cfa: None,
        }
    }

    fn meta(
        module: Option<usize>,
        sym: Option<u32>,
        name: Option<&str>,
        role: CodeRole,
    ) -> AddressMeta {
        AddressMeta {
            module,
            symbol: sym.map(SymbolId::new),
            name: name.map(Into::into),
            role,
        }
    }

    #[test]
    fn reconcile_precise_leaf_trims_post_tag_callees_on_call_skid() {
        let mut frames = vec![
            frame(0x2004, Some(0), CodeRole::Ordinary, Some(0x7000)),
            frame(0x1010, Some(0), CodeRole::Interpreter, Some(0x7020)),
            frame(0x3008, Some(0), CodeRole::Ordinary, Some(0x7040)),
        ];
        let alt =
            reconcile_precise_leaf(
                &mut frames,
                16,
                VirtualAddress::new(0x1008),
                |addr| match addr {
                    0x1000..=0x1fff => meta(
                        Some(0),
                        Some(1),
                        Some("_PyEval_EvalFrameDefault"),
                        CodeRole::Interpreter,
                    ),
                    0x2000..=0x2fff => meta(
                        Some(0),
                        Some(2),
                        Some("_PyLong_FromMedium"),
                        CodeRole::Ordinary,
                    ),
                    _ => meta(Some(0), Some(3), Some("thread_run"), CodeRole::Ordinary),
                },
            );
        assert_eq!(alt, Some(VirtualAddress::new(0x1010)));
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].address, VirtualAddress::new(0x1008));
        assert_eq!(frames[0].role, CodeRole::Interpreter);
        assert_eq!(frames[1].address, VirtualAddress::new(0x3008));
    }

    #[test]
    fn reconcile_precise_leaf_merges_tail_calling_interpreter_handlers() {
        let mut frames = vec![
            frame(0x2004, Some(0), CodeRole::Interpreter, Some(0x7000)),
            frame(0x3008, Some(0), CodeRole::Ordinary, Some(0x7020)),
        ];
        let alt =
            reconcile_precise_leaf(
                &mut frames,
                16,
                VirtualAddress::new(0x1008),
                |addr| match addr {
                    0x1000..=0x1fff => meta(
                        Some(0),
                        Some(1),
                        Some("_TAIL_CALL_LOAD_FAST"),
                        CodeRole::Interpreter,
                    ),
                    0x2000..=0x2fff => meta(
                        Some(0),
                        Some(2),
                        Some("_TAIL_CALL_BINARY_OP"),
                        CodeRole::Interpreter,
                    ),
                    _ => meta(Some(0), Some(3), Some("main"), CodeRole::Ordinary),
                },
            );
        assert_eq!(alt, Some(VirtualAddress::new(0x2004)));
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].address, VirtualAddress::new(0x1008));
        assert_eq!(frames[0].role, CodeRole::Interpreter);
    }

    #[test]
    fn reconcile_precise_leaf_handles_v8_builtins_and_jit_without_synthetic_frames() {
        // Sibling V8 builtins at leaf update in place and keep frame_pointer + precise role.
        let mut frames = vec![
            frame(0x2004, Some(0), CodeRole::Interpreter, Some(0x7000)),
            frame(0x3008, Some(0), CodeRole::Interpreter, Some(0x7020)),
        ];
        let alt =
            reconcile_precise_leaf(
                &mut frames,
                16,
                VirtualAddress::new(0x1008),
                |addr| match addr {
                    0x1000..=0x1fff => meta(
                        Some(0),
                        Some(1),
                        Some("Builtins_IncHandler"),
                        CodeRole::Ordinary,
                    ),
                    0x2000..=0x2fff => meta(
                        Some(0),
                        Some(2),
                        Some("Builtins_InterpreterEntryTrampoline"),
                        CodeRole::Interpreter,
                    ),
                    _ => meta(
                        Some(0),
                        Some(3),
                        Some("Builtins_JSEntry"),
                        CodeRole::Ordinary,
                    ),
                },
            );
        assert_eq!(alt, Some(VirtualAddress::new(0x2004)));
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].address, VirtualAddress::new(0x1008));
        assert_eq!(frames[0].role, CodeRole::Ordinary);
        assert_eq!(frames[0].frame_pointer, Some(0x7000));

        // Transition between V8 builtin and anonymous JIT preserves interrupt-time leaf and
        // returns precise_va as the alternate leaf IP for V8 frame placement.
        let mut jit_frames = vec![
            frame(0x2004, Some(0), CodeRole::Ordinary, Some(0x7000)),
            frame(0x3008, Some(0), CodeRole::Interpreter, Some(0x7020)),
        ];
        let jit_alt =
            reconcile_precise_leaf(&mut jit_frames, 16, VirtualAddress::new(0x9000), |addr| {
                match addr {
                    0x2000..=0x2fff => meta(
                        Some(0),
                        Some(2),
                        Some("Builtins_Multiply_Baseline"),
                        CodeRole::Ordinary,
                    ),
                    0x3000..=0x3fff => meta(
                        Some(0),
                        Some(3),
                        Some("Builtins_InterpreterEntryTrampoline"),
                        CodeRole::Interpreter,
                    ),
                    _ => meta(None, None, None, CodeRole::Ordinary),
                }
            });
        assert_eq!(jit_alt, Some(VirtualAddress::new(0x9000)));
        assert_eq!(jit_frames.len(), 2);
        assert_eq!(jit_frames[0].address, VirtualAddress::new(0x2004));

        // Ordinary native return-skid still prepends the returned callee leaf.
        let mut native = vec![frame(0x2004, Some(0), CodeRole::Ordinary, Some(0x7000))];
        let native_alt = reconcile_precise_leaf(
            &mut native,
            16,
            VirtualAddress::new(0x1008),
            |addr| match addr {
                0x1000..=0x1fff => meta(Some(0), Some(1), Some("leaf_helper"), CodeRole::Ordinary),
                _ => meta(Some(0), Some(2), Some("caller_fn"), CodeRole::Ordinary),
            },
        );
        assert_eq!(native_alt, None);
        assert_eq!(native.len(), 2);
        assert_eq!(native[0].address, VirtualAddress::new(0x1008));
        assert_eq!(native[1].address, VirtualAddress::new(0x2004));
    }
}
