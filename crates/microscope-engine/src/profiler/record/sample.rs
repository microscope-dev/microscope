use std::sync::Arc;

use super::super::interpreted::{self, Sampled};
use super::super::sampled_share;
use super::super::tasks::InterpretedWait;
use super::modules::ModuleIndex;
use crate::capture::builder::LineInput;
use crate::capture::records::{AccountKind, FrameKind, NONE, Truncation, role_number};
use crate::process_atlas::sampler_wire;
use crate::profiler::perf_decode as decode;

use crate::CodeRole;
use crate::capture::CaptureBuilder;
use crate::model::Pid;
use crate::unwind::Modules as _;
use crate::unwind::sample::{FrameRules, SampledFrame, SampledState, StackEnd, unwind_sample_into};

use super::moment;
use super::state::{Mapped, PreUnwound, Share, classify_stack_end};
use super::{NamedFrame, Processor, code_at, find_interpreter, image_of};

pub(super) fn unwind_with_modules(
    modules: &Arc<ModuleIndex>,
    rules: &mut FrameRules,
    sampled: SampledState<'_>,
    asked: u64,
    (limit, stack_bytes): (usize, u64),
    frames: &mut Vec<SampledFrame>,
) -> StackEnd {
    let target = modules.target_for_sample(sampled.registers, sampled.chain);
    let end = unwind_sample_into(&**modules, target, rules, sampled, limit, frames);
    let stack = moment::Stack {
        bytes: sampled.stack,
        asked,
    };
    classify_stack_end(end, stack, stack_bytes)
}

impl Processor {
    pub(super) fn unwind(
        &mut self,
        sample: &decode::Sample<'_>,
        (stack, go): (moment::Stack<'_>, Option<&sampler_wire::GoStack<'_>>),
        frames: &mut Vec<SampledFrame>,
    ) -> (StackEnd, Arc<ModuleIndex>) {
        let modules = self
            .modules
            .processes
            .entry(sample.pid)
            .or_default()
            .mapped
            .index(&self.modules.images);
        let end = unwind_with_modules(
            &modules,
            &mut self.unwind.rules,
            SampledState {
                registers: &self.unwind.registers,
                stack: stack.bytes,
                chain: &self.unwind.chain,
                others: go.map(|go| go as _),
            },
            stack.asked,
            (self.unwind.limit, self.unwind.stack_bytes),
            frames,
        );
        (end, modules)
    }

    pub(super) fn kernel_leaf(
        &mut self,
        sample: &decode::Sample<'_>,
        moment: Option<&sampler_wire::Moment<'_>>,
    ) -> Option<u32> {
        (self.unwind.kernel_stacks && sample.kernel).then(|| {
            let call = moment.and_then(|moment| moment.syscall);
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

    #[expect(
        clippy::too_many_lines,
        reason = "sample ingestion correlates native unwind, BPF/userspace runtime stacks, and capture builder state in one pass"
    )]
    pub(super) fn sample_inner(
        &mut self,
        sample: &decode::Sample<'_>,
        preunwound: Option<PreUnwound>,
    ) {
        self.stats.samples_recorded = self.stats.samples_recorded.saturating_add(1);
        let event = self
            .sink
            .event_by_id
            .get(&sample.identifier)
            .copied()
            .unwrap_or(0);
        let (exact, all) = self.stats.exact_ips.entry(event).or_default();
        *exact += u64::from(sample.exact_ip);
        *all += 1;
        let bpf = std::mem::take(&mut self.probes.paired);
        let moment = bpf
            .moment
            .as_deref()
            .and_then(|bytes| sampler_wire::decode_moment(bytes).ok());
        let go = sampler_wire::go_stacks(bpf.runtime.as_ref().map(|(_, bytes)| bytes.as_slice()));
        let kernel = self.kernel_leaf(sample, moment.as_ref());
        let time = sample.time.cast_signed();
        let thread = self.thread(sample.pid, sample.tid, time);
        let state = self.modules.processes.entry(sample.pid).or_default();
        if !std::mem::replace(&mut state.command_read, true) {
            self.read_command(sample.pid, time);
        }
        let stack = moment::read(
            sample,
            moment.as_ref(),
            self.unwind.registers_at,
            (&mut self.unwind.registers, &mut self.unwind.chain),
        );
        let stacks = (stack, go.as_ref());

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

        self.sink
            .builder
            .count(AccountKind::StackBytes as u32, stack.bytes.len() as u64);

        let mut scratch = std::mem::take(&mut self.unwind.scratch);
        let (mut end, mut modules) = match preunwound {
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
                    (pre.end, pre.modules)
                } else {
                    self.unwind(sample, stacks, &mut scratch.frames)
                }
            }
            None => self.unwind(sample, stacks, &mut scratch.frames),
        };
        if self.refresh_perf_map(sample, &scratch.frames, &mut scratch.addresses) {
            (end, modules) = self.unwind(sample, stacks, &mut scratch.frames);
        }
        let (frames, owners) = (&scratch.frames, modules.owners());

        if let Some(leaf) = frames.first() {
            self.note_task(sample.pid, thread, time, leaf, owners);
        }

        let target = modules.target_for_sample(&self.unwind.registers, &self.unwind.chain);
        let sp_reg = crate::unwind::stack_pointer(target.architecture);
        let stack_sp = self
            .unwind
            .registers
            .iter()
            .find_map(|(r, v)| (*r == sp_reg).then_some(*v));
        let stack_copy = stack_sp.map(|sp| (sp, stack.bytes));

        self.native_frames(frames, owners, (&mut scratch.named, &mut scratch.keys));
        let (mut interpreted, running) =
            self.sampled_interpreted(sample, bpf.runtime.as_ref(), thread, frames, stack_copy);
        let bun_placed = if matches!(interpreted, Sampled::None)
            && let Some(placed) = self.read_bun_sample(sample.pid, frames, owners, stack_copy)
        {
            interpreted = Sampled::Placed {
                frames: placed,
                ended: false,
                unreadable: false,
            };
            true
        } else {
            false
        };
        self.probes.paired = bpf;
        self.recycle_paired();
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
        let native_v8: Vec<_> = if missing {
            self.probes
                .interpreted
                .as_ref()
                .map_or_else(Vec::new, |found| {
                    let (processes, images) = (&self.modules.processes, &self.modules.images);
                    let code = |address| code_at(processes, images, sample.pid, address);
                    let symbol = |address: u64| {
                        let mapped = processes
                            .get(&sample.pid)?
                            .mapped
                            .iter()
                            .find(|mapped| mapped.start <= address && address < mapped.end)?;
                        let info = images.get(mapped.image)?.info.as_ref()?;
                        let image_addr = mapped
                            .loaded
                            .load_bias
                            .wrapping_unload(crate::VirtualAddress::new(address));
                        Some(info.image.symbolize(image_addr)?.name)
                    };
                    frames
                        .iter()
                        .map(|frame| {
                            (
                                frame.address,
                                frame.frame_pointer,
                                found.native_v8(sample.pid, &code, &symbol, frame.address),
                            )
                        })
                        .collect()
                })
        } else {
            Vec::new()
        };
        let native_complete = matches!(end, StackEnd::Complete);
        let cut = interpreted::v8_cut(&interpreted, native_complete, &native_v8);
        let marker = if let Sampled::Placed { frames: placed, .. } = interpreted {
            self.splice_placed(native, (frames, &scratch.keys), &placed, bun_placed);
            cut
        } else {
            self.splice_interpreted(native, interpreted, native_complete)
                .or(cut)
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
            if let Some(m) = marker
                && m == Truncation::InterpretedEnded
                && m != reason
            {
                self.sink
                    .builder
                    .count(AccountKind::Truncated as u32 + m as u32, 1);
            }
        }

        if let Some(leaf) = kernel {
            self.unwind.frames.insert(0, leaf);
        }

        let stack = self.sink.builder.stack(&self.unwind.frames);
        self.sink
            .builder
            .sample_with_event(thread, time, sample.period, stack, NONE, event);
        self.tagged(sample, (thread, time, event), &modules);
    }

    /// Records the instruction a precise event tagged, whose callers nothing recorded.
    fn tagged(
        &mut self,
        sample: &decode::Sample<'_>,
        (thread, time, event): (u32, i64, u32),
        modules: &ModuleIndex,
    ) {
        let Some(address) = sample.tagged() else {
            return;
        };
        let streams = &self.sink.instructions;
        let weights = [
            (streams.tagged.get(&event).copied(), Some(sample.period)),
            (
                streams.stalls,
                sample.ibs_stall_cycles.filter(|&stalls| stalls > 0),
            ),
        ];
        if !weights
            .iter()
            .any(|(stream, weight)| stream.is_some() && weight.is_some())
        {
            return;
        }

        let address = crate::VirtualAddress::new(address);
        let found = modules.module_at(address);
        let instruction = SampledFrame {
            address,
            module: found.map(|(module, _)| module),
            role: found.map_or(CodeRole::Ordinary, |(module, address)| {
                modules.module(module).image.code_role(address)
            }),
            frame_pointer: None,
            cfa: None,
        };
        let (frame, _) = self.native_frame(&instruction, modules.owners());
        let callers = self.sink.builder.truncation(Truncation::NoStack, NONE);
        let stack = self.sink.builder.stack(&[frame, callers]);

        for (stream, weight) in weights {
            if let (Some(stream), Some(weight)) = (stream, weight) {
                self.sink
                    .builder
                    .sample_with_event(thread, time, weight, stack, NONE, stream);
            }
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

        for (event, &ran) in (0..).zip(&self.sink.events_ran) {
            let program_ran = self.sink.program_ran;
            if ran >= program_ran / 100 * 95 {
                continue;
            }

            if ran > 0 {
                let tagged = self.sink.instructions.tagged.get(&event).copied();
                for stream in std::iter::once(event).chain(tagged) {
                    builder.scale_event(stream, (program_ran, ran));
                }
            }
            let percent = (ran * 100).div_ceil(program_ran);
            builder.setting(&sampled_share(event), &percent.to_string());
        }

        let counted = builder.account(AccountKind::Counted as u32);
        let sampled = if self.unwind.kernel_stacks {
            builder.fit_samples(counted)
        } else {
            let lost = builder.account(AccountKind::LostSamples as u32);
            let kept = builder.primary_sample_count();
            let raw = builder.sample_weight();
            let mut user_target = raw;
            if lost > 0 && kept > 0 && raw > 0 && counted > 0 {
                let recovered =
                    u128::from(raw) * u128::from(kept.saturating_add(lost)) / u128::from(kept);
                user_target =
                    user_target.max(u64::try_from(recovered).unwrap_or(u64::MAX).min(counted));
            }
            if self.sink.cut.is_whole()
                && let Some(cap) = self.sink.unsampled_kernel_cap
            {
                user_target = user_target.max(counted.saturating_sub(cap));
            }
            if user_target > raw {
                builder.fit_samples(user_target);
            }
            builder.attribute_unsampled(counted, "[kernel, not sampled]")
        };
        if let Some(sampled) = sampled {
            builder.count(AccountKind::SampledCpu as u32, sampled);
        }
    }

    pub(super) fn sampled_interpreted(
        &mut self,
        sample: &decode::Sample<'_>,
        paired: Option<&(interpreted::RecordKey, Vec<u8>)>,
        thread: u32,
        frames: &[crate::unwind::sample::SampledFrame],
        stack_copy: Option<(u64, &[u8])>,
    ) -> (Sampled, Option<u64>) {
        let Some(interpreted) = &mut self.probes.interpreted else {
            return (Sampled::None, None);
        };

        if let Some(process) = self.modules.processes.get(&sample.pid) {
            find_interpreter(interpreted, sample.pid, process, &self.modules.images);
        }

        let stack = paired
            .filter(|(_, bytes)| !sampler_wire::is_v8(bytes))
            .and_then(|(_, bytes)| sampler_wire::decode(bytes).ok());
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
            .filter(|(_, bytes)| sampler_wire::is_v8(bytes))
            .and_then(|(_, bytes)| sampler_wire::decode_v8(bytes).ok());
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
        let mut sampled = interpreted.paired(
            sample.pid,
            paired.map(|(key, bytes)| (*key, bytes.as_slice())),
            &code,
            frames,
        );
        if matches!(
            &sampled,
            Sampled::Placed {
                frames: walked,
                ended: false,
                unreadable: true,
            } if walked.is_empty()
        ) && let Some(recovered) =
            interpreted.recover_v8_from_stack(sample.pid, sample.tid, &code, frames, stack_copy)
        {
            sampled = recovered;
        }
        let running = stack.and_then(|stack| stack.running_task);
        (sampled, running)
    }

    pub(super) fn recycle_paired(&mut self) {
        let paired = std::mem::take(&mut self.probes.paired);
        self.probes.spare_bytes.extend(paired.records());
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
            let (id, key) = self.native_frame(frame, owners);
            keys.push(key);

            let name = frame
                .module
                .and_then(|module| owners.get(module))
                .filter(|_| frame.role == CodeRole::Interpreter)
                .filter(|owner| self.names(owner, frame.address.get()))
                .and_then(|owner| {
                    let info = image_of(&self.modules.images, owner.image).info.as_ref()?;
                    let address = owner.loaded.load_bias.wrapping_unload(frame.address);
                    Some(info.image.symbolize(address)?.name)
                });
            native.push((id, name));
        }
    }

    /// A native frame's number, with the module and address that identify it.
    fn native_frame(&mut self, frame: &SampledFrame, owners: &[Mapped]) -> (u32, (u32, u64)) {
        let owner = frame.module.and_then(|module| owners.get(module).copied());
        let generated =
            owner.is_some_and(|owner| image_of(&self.modules.images, owner.image).generated);
        let named = owner.filter(|owner| self.names(owner, frame.address.get()));
        let key = named.map_or_else(
            || (NONE, frame.address.get()),
            |owner| {
                (
                    image_of(&self.modules.images, owner.image).module,
                    owner.loaded.load_bias.wrapping_unload(frame.address).get(),
                )
            },
        );
        let role = if generated {
            role_number(CodeRole::Interpreter)
        } else if named.is_some() {
            role_number(frame.role)
        } else {
            0
        };
        let id = self
            .sink
            .builder
            .frame(FrameKind::Native, key.0, key.1, role);
        (id, key)
    }

    pub(super) fn splice_interpreted(
        &mut self,
        native: &[(u32, bool)],
        interpreted: Sampled,
        native_complete: bool,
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

        let (spliced, exact) = interpreted::splice(native, &segments, native_complete);
        self.unwind.frames = spliced;
        if exact {
            ended.then_some(Truncation::InterpretedEnded)
        } else {
            Some(Truncation::InterpretedUnplaced)
        }
    }

    pub(super) fn splice_placed(
        &mut self,
        native: &[(u32, bool)],
        (frames, keys): (&[crate::unwind::sample::SampledFrame], &[(u32, u64)]),
        placed: &[interpreted::PlacedFrame],
        replace_matched: bool,
    ) {
        self.unwind.frames.clear();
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
            if !functions.is_empty() && !replace_matched && own != Some(interpreter) {
                self.unwind.frames.push(id);
                self.unwind.frames.extend_from_slice(functions);
                continue;
            }
            self.unwind.frames.extend_from_slice(functions);
            let id = match (functions.is_empty(), keys.get(index)) {
                (false, Some(&(module, address))) => {
                    if replace_matched {
                        self.sink.builder.set_frame_role(id, interpreter);
                        id
                    } else {
                        self.sink
                            .builder
                            .frame(FrameKind::Native, module, address, interpreter)
                    }
                }
                _ => id,
            };
            self.unwind.frames.push(id);
        }
        if let Some(outer) = before.last() {
            self.unwind.frames.extend_from_slice(outer);
        }
    }

    #[allow(
        clippy::too_many_lines,
        reason = "lazy BunFrameReader setup, register extraction, live frame reading, and profile notes belong together"
    )]
    fn read_bun_sample(
        &mut self,
        pid: Pid,
        frames: &[SampledFrame],
        owners: &[Mapped],
        stack_copy: Option<(u64, &[u8])>,
    ) -> Option<Vec<interpreted::PlacedFrame>> {
        let state = self.modules.processes.get_mut(&pid)?;
        if !state.is_jsc {
            return None;
        }
        if state.bun_reader.is_none() {
            let found = state.mapped.iter().find_map(|mapped| {
                let img = image_of(&self.modules.images, mapped.image);
                if !img.bun {
                    return None;
                }
                let info = img.info.as_ref()?;
                let runtime = microscope_lang_bun::runtime_from_image(&info.image)?;
                Some((
                    runtime,
                    mapped.loaded.load_bias.get(),
                    info.image.path().display().to_string(),
                ))
            })?;
            state.bun_reader = Some(microscope_lang_bun::BunFrameReader::new(&found.0, found.1));
            state.bun_path = Some(found.2);
        }

        let reader = state.bun_reader.as_mut()?;
        let pc_reg_num = match reader.arch() {
            microscope_lang_bun::Arch::X86_64 => crate::unwind::DwarfRegister::new(8),
            microscope_lang_bun::Arch::Aarch64 => crate::unwind::DwarfRegister::new(4),
        };
        let bytecode_pc_reg = self
            .unwind
            .registers
            .iter()
            .find_map(|&(reg, val)| (reg == pc_reg_num).then_some(val));

        let inputs: Vec<microscope_lang_bun::NativeFrameInput> = frames
            .iter()
            .map(|frame| {
                let is_generated = frame.module.and_then(|m| owners.get(m)).is_none_or(|o| {
                    let img = image_of(&self.modules.images, o.image);
                    img.generated || img.anonymous
                });
                microscope_lang_bun::NativeFrameInput {
                    pc: frame.address.get(),
                    frame_pointer: frame.frame_pointer,
                    is_generated,
                }
            })
            .collect();

        let access = self.modules.access_table.access(pid.get());
        let mut memory = AccessMemory { access: &access };
        let read = reader.read_sample(&mut memory, &inputs, stack_copy, bytecode_pc_reg);

        let bun_path = state
            .bun_path
            .clone()
            .unwrap_or_else(|| format!("pid {}", pid.get()));
        let record_missing_pc_map =
            read.innermost_missing_pc_map && !state.bun_missing_pc_map_noted;
        if record_missing_pc_map {
            state.bun_missing_pc_map_noted = true;
        }
        let record_fallback = reader.is_fallback_names_only() && !state.bun_fallback_noted;
        if record_fallback {
            state.bun_fallback_noted = true;
        }

        if record_missing_pc_map {
            self.sink
                .builder
                .setting(&format!("bun pc-map {bun_path}"), "missing");
        }
        if record_fallback {
            self.sink.builder.setting(
                &format!("bun runtime {bun_path}"),
                "names-only: Bun version has no exact layout in this build of microscope",
            );
        }

        if read.frames.is_empty() {
            return None;
        }

        let placed = read
            .frames
            .into_iter()
            .map(|frame| interpreted::PlacedFrame {
                frame_pointer: frame.frame_pointer,
                address: crate::VirtualAddress::new(frame.pc),
                functions: frame
                    .functions
                    .into_iter()
                    .map(|func| crate::RecordedFrame {
                        function: Arc::from(func.function),
                        language: crate::SourceLanguage::JavaScript,
                        place: func.file.map(|path| crate::RecordedPlace {
                            path: Arc::from(path),
                            line: func.line,
                            column: 0,
                        }),
                        generated: None,
                        first_line: None,
                        declared_in: None,
                        problem: None,
                    })
                    .collect(),
            })
            .collect();
        Some(placed)
    }
}

struct AccessMemory<'a> {
    access: &'a crate::process_atlas::ProcessAccess,
}

impl microscope_lang_bun::Memory for AccessMemory<'_> {
    fn read_exact(&mut self, addr: u64, buf: &mut [u8]) -> Option<()> {
        let n = self.access.read_memory(addr, buf).ok()?;
        (n == buf.len()).then_some(())
    }
}
