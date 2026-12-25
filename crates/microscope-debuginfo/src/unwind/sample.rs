//! Offline stack unwinder for perf samples.
//!
//! Walks DWARF CFI over the captured stack bytes first, then splices onto the
//! kernel-recorded frame-pointer `chain` when CFI hits an uncertain end (such
//! as running past the copied stack window).

use foldhash::HashMap;

use super::{
    Crossing, DwarfRegister, FRAME_POINTER, FramePointerRule, MemoryReader, Modules,
    PROGRAM_COUNTER, RegisterFile, STACK_POINTER, UnwindModule, frame_pointer,
    interrupted_registers_for, program_counter, stack_pointer, strip_code_address,
};

use microscope_core::{
    Architecture, CodeRole, ImageAddress, ModuleImageId, TargetDescription, UnwindTermination,
    VirtualAddress,
};
use microscope_primitives::Truncation;

#[derive(Debug, Clone, Copy)]
pub struct SampledState<'a> {
    pub registers: &'a [(DwarfRegister, u64)],

    pub stack: &'a [u8],

    pub chain: &'a [u64],

    /// What the sample holds of the thread's other stacks.
    pub others: Option<&'a dyn OtherStacks>,
}

/// The stacks a runtime keeps beside the one its thread was sampled on.
pub trait OtherStacks: std::fmt::Debug {
    fn read_u64(&self, address: VirtualAddress) -> Option<u64>;

    /// Finds the caller of a function that switches stacks, or `None` if the sample
    /// does not say. `stack` reads what the sample copied of any of them.
    fn cross(
        &self,
        image: &crate::ModuleImage,
        function: ImageAddress,
        registers: &RegisterFile,
        after_call: bool,
        stack: &mut dyn MemoryReader,
    ) -> Option<Crossing>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SampledFrame {
    pub address: VirtualAddress,

    pub module: Option<usize>,
    pub role: CodeRole,

    pub frame_pointer: Option<u64>,

    pub cfa: Option<u64>,
}

pub const CHAIN_LIMIT: u16 = 127;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackEnd {
    Complete,

    Truncated(Truncation, Option<usize>),
}

#[derive(Debug, Default)]
pub struct FrameRules {
    rules: HashMap<(ModuleImageId, u64), FramePointerRule>,
    roles: HashMap<(ModuleImageId, u64), CodeRole>,

    links: Vec<u64>,
    past_splice: Vec<SampledFrame>,
}

impl FrameRules {
    fn role(&mut self, module: &UnwindModule<'_>, image_address: ImageAddress) -> CodeRole {
        *self
            .roles
            .entry((module.loaded.image, image_address.get()))
            .or_insert_with(|| module.image.code_role(image_address))
    }

    fn rule(&mut self, module: &UnwindModule<'_>, address: VirtualAddress) -> FramePointerRule {
        let Ok(image_address) = module.loaded.image_address(address) else {
            return FramePointerRule::NoUnwindInfo;
        };
        *self
            .rules
            .entry((module.loaded.image, image_address.get()))
            .or_insert_with(|| module.unwind.frame_pointer_rule(image_address))
    }
}

struct StackCopy<'a> {
    start: Option<u64>,
    bytes: &'a [u8],
    others: Option<&'a dyn OtherStacks>,
}

impl StackCopy<'_> {
    fn read(&self, address: VirtualAddress) -> Option<u64> {
        let offset = usize::try_from(address.get().checked_sub(self.start?)?).ok()?;
        let word = self.bytes.get(offset..offset.checked_add(8)?)?;
        Some(u64::from_le_bytes(word.try_into().ok()?))
    }
}

impl MemoryReader for StackCopy<'_> {
    fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
        self.read(address)
            .or_else(|| self.others?.read_u64(address))
    }
}

pub fn unwind_sample<M: Modules + ?Sized>(
    modules: &M,
    target: TargetDescription,
    rules: &mut FrameRules,
    sample: SampledState<'_>,
    limit: usize,
) -> (Vec<SampledFrame>, StackEnd) {
    let mut frames = Vec::new();
    let end = unwind_sample_into(modules, target, rules, sample, limit, &mut frames);
    (frames, end)
}

pub fn unwind_sample_into<M: Modules + ?Sized>(
    modules: &M,
    target: TargetDescription,
    rules: &mut FrameRules,
    sample: SampledState<'_>,
    limit: usize,
    frames: &mut Vec<SampledFrame>,
) -> StackEnd {
    frames.clear();
    let end = sampled_frames(modules, target, rules, sample, limit, frames);
    debug_assert!(
        frames.len() <= limit,
        "a sample unwound to {} frames, past its limit of {limit}",
        frames.len()
    );
    end
}

fn sampled_frames<M: Modules + ?Sized>(
    modules: &M,
    target: TargetDescription,
    rules: &mut FrameRules,
    sample: SampledState<'_>,
    limit: usize,
    frames: &mut Vec<SampledFrame>,
) -> StackEnd {
    let registers = RegisterFile::new(sample.registers.iter().copied());
    let arch = target.architecture;
    let Some(instruction) = registers
        .get(program_counter(arch))
        .or_else(|| sample.chain.first().copied())
    else {
        return StackEnd::Truncated(Truncation::NoStack, None);
    };

    let mut memory = StackCopy {
        start: registers.get(stack_pointer(arch)),
        bytes: sample.stack,
        others: sample.others,
    };

    let walked = walk_cfi(
        modules,
        rules,
        target,
        instruction,
        registers,
        &mut memory,
        sample.others,
        limit,
        frames,
    );
    if walked.certain {
        return walked.end;
    }

    let Some((kept, link)) = splice(modules, rules, target, frames, sample, &mut memory) else {
        return walked.end;
    };

    let mut past = std::mem::take(&mut rules.past_splice);
    past.clear();
    past.extend(frames.drain(kept + 1..));
    let links = std::mem::take(&mut rules.links);
    let end = match follow_chain(
        modules,
        rules,
        frames,
        (
            sample.chain.get(link..).unwrap_or_default(),
            links.get(link..).unwrap_or_default(),
        ),
        limit,
    ) {
        StackEnd::Truncated(Truncation::ChainEnded, module)
            if sample.chain.len() >= usize::from(CHAIN_LIMIT) =>
        {
            StackEnd::Truncated(Truncation::ChainLimit, module)
        }
        end => end,
    };
    rules.links = links;

    let end = if frames.len() < kept + 1 + past.len() {
        frames.truncate(kept + 1);
        frames.extend_from_slice(&past);
        walked.end
    } else {
        end
    };
    rules.past_splice = past;
    end
}

pub fn unwind_memory<M: Modules + ?Sized>(
    modules: &M,
    target: TargetDescription,
    registers: &[(DwarfRegister, u64)],
    memory: &mut dyn MemoryReader,
    limit: usize,
) -> (Vec<SampledFrame>, StackEnd) {
    let registers = RegisterFile::new(registers.iter().copied());
    let Some(instruction) = registers.get(program_counter(target.architecture)) else {
        return (Vec::new(), StackEnd::Truncated(Truncation::NoStack, None));
    };

    let mut rules = FrameRules::default();
    let mut frames = Vec::new();
    let walked = walk_cfi(
        modules,
        &mut rules,
        target,
        instruction,
        registers,
        memory,
        None,
        limit,
        &mut frames,
    );
    let end = match walked.end {
        StackEnd::Truncated(Truncation::StackCopyExhausted, module) => {
            StackEnd::Truncated(Truncation::Unreadable, module)
        }
        end => end,
    };

    debug_assert!(
        frames.len() <= limit,
        "a stack unwound to {} frames, past its limit of {limit}",
        frames.len()
    );
    (frames, end)
}

struct Walked {
    end: StackEnd,
    certain: bool,
}

impl Walked {
    const fn certain(end: StackEnd) -> Self {
        Self { end, certain: true }
    }
}

#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "CFI stack walk handles outermost, stack switches, signal trampolines, and caller steps in one loop"
)]
fn walk_cfi<M: Modules + ?Sized>(
    modules: &M,
    rules: &mut FrameRules,
    target: TargetDescription,
    instruction: u64,
    mut registers: RegisterFile,
    memory: &mut dyn MemoryReader,
    others: Option<&dyn OtherStacks>,
    limit: usize,
    frames: &mut Vec<SampledFrame>,
) -> Walked {
    debug_assert!(frames.is_empty(), "a walk begins with no frames");
    let arch = target.architecture;
    let (pc_reg, fp_reg) = (program_counter(arch), frame_pointer(arch));
    let mut address = VirtualAddress::new(strip_code_address(target, instruction));
    let mut previous_cfa = None;
    let mut after_call = false;
    let end = loop {
        let found = modules.module_at(address);
        let index = found.map(|(index, _)| index);
        let role = found.map_or(CodeRole::Ordinary, |(index, image_address)| {
            rules.role(&modules.module(index), image_address)
        });
        frames.push(SampledFrame {
            address,
            module: index,
            role,
            frame_pointer: registers.get(fp_reg),
            cfa: None,
        });

        if frames.len() >= limit {
            return Walked::certain(StackEnd::Truncated(Truncation::DepthLimit, None));
        }

        if role == CodeRole::Outermost {
            return Walked::certain(StackEnd::Complete);
        }

        let switches = role == CodeRole::StackSwitch
            && !found.is_some_and(|(index, image_address)| {
                modules
                    .module(index)
                    .unwind
                    .stack_pointer_exact(image_address)
            });
        let crossing =
            found
                .filter(|_| switches)
                .zip(others)
                .and_then(|((index, function), others)| {
                    let module = modules.module(index);
                    others.cross(module.image, function, &registers, after_call, memory)
                });
        let known = crossing.is_some();
        match crossing {
            None | Some(Crossing::Stay) => {}
            Some(Crossing::Resume(caller)) => {
                registers = caller;
                previous_cfa = None;
            }
            Some(ref crossed @ (Crossing::Continue(ref caller) | Crossing::Begin(ref caller))) => {
                after_call = matches!(crossed, Crossing::Continue(_));
                let Some(instruction) = caller.get(pc_reg) else {
                    break StackEnd::Truncated(Truncation::StackSwitch, index);
                };
                let instruction = strip_code_address(target, instruction);
                address = VirtualAddress::new(instruction.wrapping_sub(u64::from(after_call)));
                registers = caller.clone();
                previous_cfa = None;
                continue;
            }
            Some(Crossing::Outermost) => return Walked::certain(StackEnd::Complete),
        }
        if switches && !known {
            if arch == Architecture::X86_64
                && let Some((cfa, next)) =
                    unwind_cgo_alignment_shim(modules, found, &mut registers, memory)
            {
                if let Some(last) = frames.last_mut() {
                    last.cfa = Some(cfa.get());
                }
                if previous_cfa == Some(cfa) {
                    break StackEnd::Truncated(Truncation::InvalidCaller, index);
                }
                previous_cfa = Some(cfa);
                address = next;
                after_call = true;
                continue;
            }
            break StackEnd::Truncated(Truncation::StackSwitch, index);
        }

        if role == CodeRole::SignalTrampoline {
            let trampoline_target =
                found.map_or(target, |(idx, _)| modules.module(idx).image.target());
            let Some((interrupted, instruction)) =
                unwind_signal_trampoline(trampoline_target, &registers, memory)
            else {
                break StackEnd::Truncated(Truncation::StackCopyExhausted, None);
            };
            address = instruction;
            registers = interrupted;
            after_call = false;
            continue;
        }

        let step = match found.map(|(index, at)| (modules.module(index), at)) {
            Some((module, image_address)) => {
                module.unwind.unwind(image_address, &registers, memory)
            }
            None => Err(UnwindTermination::ModuleNotFound { address }),
        };

        let (step, index) = match step {
            Ok(step) => (step, index),
            Err(UnwindTermination::Complete) => return Walked::certain(StackEnd::Complete),
            Err(
                ref err @ (UnwindTermination::ModuleNotFound { .. }
                | UnwindTermination::NoUnwindInfo { .. }),
            ) if after_call => {
                // Only fall back from `pc - 1` to `pc` when `pc - 1` is unmapped or has no
                // unwind info (e.g. a V8 deopt return address at a builtin entry preceded by
                // padding). Normal and `noreturn` calls at a function boundary resolve via
                // `pc - 1` above.
                match try_exact_caller_address(
                    modules,
                    rules,
                    VirtualAddress::new(address.get().wrapping_add(1)),
                    &registers,
                    memory,
                    frames,
                ) {
                    Some(Ok((step, exact_index))) => (step, Some(exact_index)),
                    Some(Err(StackEnd::Complete)) => return Walked::certain(StackEnd::Complete),
                    Some(Err(end)) => break end,
                    None => match err {
                        UnwindTermination::ModuleNotFound { .. } => {
                            break StackEnd::Truncated(Truncation::UnmappedAddress, None);
                        }
                        _ => break StackEnd::Truncated(Truncation::NoUnwindInfo, index),
                    },
                }
            }
            Err(UnwindTermination::ModuleNotFound { .. }) => {
                break StackEnd::Truncated(Truncation::UnmappedAddress, None);
            }
            Err(err) => break termination_end(&err, index),
        };

        if let Some(last) = frames.last_mut() {
            last.cfa = Some(step.cfa.get());
        }

        let caller = match step.registers.get(pc_reg) {
            None => return Walked::certain(StackEnd::Complete),
            Some(0) => return zero_return_address(arch, &registers, step.cfa, index),
            Some(caller) => strip_code_address(target, caller),
        };

        if previous_cfa == Some(step.cfa) {
            break StackEnd::Truncated(Truncation::InvalidCaller, index);
        }

        previous_cfa = Some(step.cfa);

        if let Some((trampoline, trampoline_target)) =
            signal_trampoline(modules, rules, fp_reg, caller, &step.registers)
        {
            frames.push(trampoline);
            if frames.len() >= limit {
                return Walked::certain(StackEnd::Truncated(Truncation::DepthLimit, None));
            }

            let Some((interrupted, instruction)) =
                unwind_signal_trampoline(trampoline_target, &step.registers, memory)
            else {
                break StackEnd::Truncated(Truncation::StackCopyExhausted, None);
            };
            address = instruction;
            registers = interrupted;
            after_call = false;
            continue;
        }

        after_call = !step.signal_frame;
        address = VirtualAddress::new(caller.wrapping_sub(u64::from(after_call)));

        registers = step.registers;
    };

    Walked {
        end,
        certain: false,
    }
}

fn try_exact_caller_address<M: Modules + ?Sized>(
    modules: &M,
    rules: &mut FrameRules,
    exact: VirtualAddress,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
    frames: &mut [SampledFrame],
) -> Option<Result<(crate::unwind::UnwindStep, usize), StackEnd>> {
    let (exact_index, exact_image) = modules.module_at(exact)?;
    let exact_module = modules.module(exact_index);
    let exact_role = rules.role(&exact_module, exact_image);
    let update_last = |frames: &mut [SampledFrame]| {
        if let Some(last) = frames.last_mut() {
            last.address = exact;
            last.module = Some(exact_index);
            last.role = exact_role;
        }
    };
    if exact_role == CodeRole::Outermost {
        update_last(frames);
        return Some(Err(StackEnd::Complete));
    }
    match exact_module.unwind.unwind(exact_image, registers, memory) {
        Ok(step) => {
            update_last(frames);
            Some(Ok((step, exact_index)))
        }
        Err(UnwindTermination::Complete) => {
            update_last(frames);
            Some(Err(StackEnd::Complete))
        }
        Err(UnwindTermination::NoUnwindInfo { .. }) => None,
        Err(err) => {
            update_last(frames);
            Some(Err(termination_end(&err, Some(exact_index))))
        }
    }
}

fn unwind_cgo_alignment_shim<M: Modules + ?Sized>(
    modules: &M,
    found: Option<(usize, ImageAddress)>,
    registers: &mut RegisterFile,
    memory: &mut dyn MemoryReader,
) -> Option<(VirtualAddress, VirtualAddress)> {
    // Go's C-ABI alignment shims (`callCgoSigaction`, `callCgoMmap`,
    // `callCgoMunmap`) are marked `sp_write` solely for `and $-16, %rsp`
    // alignment on the current stack and keep a standard `%rbp` frame.
    let (index, image_address) = found?;
    let sym = modules.module(index).image.symbolize(image_address)?;
    let name = sym.name.strip_suffix(".abi0").unwrap_or(&sym.name);
    let fp = registers.get(FRAME_POINTER)?;
    match name {
        "runtime.callCgoSigaction" | "runtime.callCgoMmap" | "runtime.callCgoMunmap" => {}
        "runtime.asmcgocall" => {
            // Only unwind via `%rbp` when `asmcgocall` is still on its caller's
            // stack (pre-switch prologue, post-switch epilogue, or already on `g0`).
            // Once switched onto `g0` for a goroutine call, `%rbp` points to the
            // goroutine's heap stack far from `%rsp`, which only the runtime's state finds.
            let sp = registers.get(STACK_POINTER)?;
            if fp < sp || fp.wrapping_sub(sp) > 64 {
                return None;
            }
        }
        _ => return None,
    }
    let saved_bp = memory.read_u64(VirtualAddress::new(fp))?;
    let caller_ip = memory.read_u64(VirtualAddress::new(fp.wrapping_add(8)))?;
    if caller_ip == 0 {
        return None;
    }
    let cfa = VirtualAddress::new(fp.wrapping_add(16));
    registers.set(FRAME_POINTER, saved_bp);
    registers.set(STACK_POINTER, cfa.get());
    registers.set(PROGRAM_COUNTER, caller_ip);
    Some((cfa, VirtualAddress::new(caller_ip.wrapping_sub(1))))
}

fn unwind_signal_trampoline(
    target: TargetDescription,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
) -> Option<(RegisterFile, VirtualAddress)> {
    let interrupted = interrupted_registers_for(target, registers, memory).ok()?;
    let pc = interrupted.get(program_counter(target.architecture))?;
    let instruction = strip_code_address(target, pc);
    Some((interrupted, VirtualAddress::new(instruction)))
}

const fn termination_end(err: &UnwindTermination, index: Option<usize>) -> StackEnd {
    match err {
        UnwindTermination::NoUnwindInfo { .. } => {
            StackEnd::Truncated(Truncation::NoUnwindInfo, index)
        }
        UnwindTermination::MemoryReadFailed { .. } => {
            StackEnd::Truncated(Truncation::StackCopyExhausted, None)
        }
        _ => StackEnd::Truncated(Truncation::InvalidCaller, index),
    }
}

fn zero_return_address(
    arch: Architecture,
    registers: &RegisterFile,
    cfa: VirtualAddress,
    index: Option<usize>,
) -> Walked {
    if registers
        .get(stack_pointer(arch))
        .is_none_or(|sp| cfa.get() > sp)
    {
        return Walked::certain(StackEnd::Complete);
    }

    Walked {
        end: StackEnd::Truncated(Truncation::InvalidCaller, index),
        certain: false,
    }
}

fn signal_trampoline<M: Modules + ?Sized>(
    modules: &M,
    rules: &mut FrameRules,
    fp_reg: DwarfRegister,
    caller: u64,
    registers: &RegisterFile,
) -> Option<(SampledFrame, TargetDescription)> {
    let (index, image_address) = modules.module_at(VirtualAddress::new(caller))?;
    let module = modules.module(index);
    (rules.role(&module, image_address) == CodeRole::SignalTrampoline).then(|| {
        (
            SampledFrame {
                address: VirtualAddress::new(caller),
                module: Some(index),
                role: CodeRole::SignalTrampoline,
                frame_pointer: registers.get(fp_reg),
                cfa: None,
            },
            module.image.target(),
        )
    })
}

/// Finds the deepest CFI-unwound frame that aligns with `sample.chain` so
/// unwinding can continue via frame pointers.
///
/// Reconstructs frame-pointer link addresses from the stack copy and requires
/// [`FramePointerRule::Kept`], plus a matching caller return address when
/// splicing at an interior CFI frame.
fn splice<M: Modules + ?Sized>(
    modules: &M,
    rules: &mut FrameRules,
    target: TargetDescription,
    unwound: &[SampledFrame],
    sample: SampledState<'_>,
    memory: &mut StackCopy<'_>,
) -> Option<(usize, usize)> {
    let fp_reg = frame_pointer(target.architecture);
    let mut links = std::mem::take(&mut rules.links);
    links.clear();
    let mut link = sample
        .registers
        .iter()
        .find_map(|(register, value)| (*register == fp_reg).then_some(*value));

    while let Some(current) = link {
        links.push(current);
        if links.len() >= sample.chain.len() {
            break;
        }

        match memory.read_u64(VirtualAddress::new(current.wrapping_add(8))) {
            Some(return_address)
                if sample.chain.get(links.len())
                    != Some(&strip_code_address(target, return_address)) =>
            {
                break;
            }
            _ => {}
        }

        link = memory.read_u64(VirtualAddress::new(current));
    }

    let found = unwound.iter().enumerate().rev().find_map(|(index, frame)| {
        let position = links
            .iter()
            .position(|link| Some(*link) == frame.frame_pointer)?;
        let caller = position + 1;
        let chained = *sample.chain.get(caller)?;

        let module = modules.module(frame.module?);
        if rules.rule(&module, frame.address) != FramePointerRule::Kept {
            return None;
        }

        if let Some(next) = unwound.get(index + 1)
            && next.address.get().wrapping_add(1) != chained
            && next.address.get() != chained
        {
            return None;
        }

        Some((index, caller))
    });
    rules.links = links;
    found
}

fn follow_chain<M: Modules + ?Sized>(
    modules: &M,
    rules: &mut FrameRules,
    frames: &mut Vec<SampledFrame>,
    (chain, links): (&[u64], &[u64]),
    limit: usize,
) -> StackEnd {
    for (position, &return_address) in chain.iter().enumerate() {
        let entry = VirtualAddress::new(return_address);
        let address = match modules.module_at(entry) {
            Some((index, image_address))
                if rules.role(&modules.module(index), image_address)
                    == CodeRole::SignalTrampoline =>
            {
                entry
            }
            _ => VirtualAddress::new(return_address.wrapping_sub(1)),
        };
        let (address, index, image_address) = match modules.module_at(address) {
            Some((index, image_address))
                if address == entry
                    || rules.rule(&modules.module(index), address)
                        != FramePointerRule::NoUnwindInfo =>
            {
                (address, index, image_address)
            }
            prev => match modules.module_at(entry).filter(|&(exact_idx, _)| {
                rules.rule(&modules.module(exact_idx), entry) != FramePointerRule::NoUnwindInfo
            }) {
                Some((exact_idx, exact_image)) => (entry, exact_idx, exact_image),
                None => match prev {
                    Some((index, image_address)) => (address, index, image_address),
                    None => return StackEnd::Truncated(Truncation::UnmappedAddress, None),
                },
            },
        };

        let module = modules.module(index);
        let index = Some(index);
        let role = rules.role(&module, image_address);
        let kept = rules.rule(&module, address);
        let frame_pointer = links.get(position).copied();
        frames.push(SampledFrame {
            address,
            module: index,
            role,
            frame_pointer,
            cfa: frame_pointer
                .filter(|_| kept == FramePointerRule::Kept)
                .map(|link| link.wrapping_add(16)),
        });
        if role == CodeRole::Outermost {
            return StackEnd::Complete;
        }

        if frames.len() >= limit {
            return StackEnd::Truncated(Truncation::DepthLimit, None);
        }

        if role == CodeRole::StackSwitch
            && !(kept == FramePointerRule::Kept && position + 1 < chain.len())
        {
            return StackEnd::Truncated(Truncation::StackSwitch, index);
        }

        match kept {
            FramePointerRule::Kept if position + 1 < chain.len() => {}
            FramePointerRule::Kept => return StackEnd::Truncated(Truncation::ChainEnded, index),
            FramePointerRule::Outermost => return StackEnd::Complete,
            FramePointerRule::NotKept => {
                return StackEnd::Truncated(Truncation::FramePointerNotKept, index);
            }
            FramePointerRule::NoUnwindInfo => {
                return StackEnd::Truncated(Truncation::NoUnwindInfo, index);
            }
        }
    }

    StackEnd::Truncated(Truncation::ChainEnded, None)
}

#[cfg(test)]
mod boundary_tests;

#[cfg(test)]
mod model;

#[cfg(test)]
mod tests {
    use std::path::Path;

    use iced_x86::{Decoder, DecoderOptions, Mnemonic, Register};
    use object::{Object as _, ObjectSection as _, ObjectSymbol as _};

    use super::*;
    use microscope_core::{LoadedModule, ModuleId, ModuleImageId};

    struct Work {
        info: crate::debug_info::DebugInfo,

        body: u64,

        epilogue: u64,
        returns_to: u64,
    }

    impl Work {
        fn new() -> Self {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join("build/test-programs/pieces-clang-o2");
            let data = std::fs::read(&path).expect("build the test programs");
            let info =
                crate::debug_info::load_bytes(&path, &data).expect("load its debug information");
            let file = object::File::parse(&*data).expect("parse it");
            let text = file.section_by_name(".text").expect("a text section");
            let instructions = Decoder::with_ip(
                64,
                text.data().expect("text bytes"),
                text.address(),
                DecoderOptions::NONE,
            )
            .iter()
            .collect::<Vec<_>>();

            let symbol = |name: &str| {
                file.symbols()
                    .find(|symbol| symbol.name() == Ok(name))
                    .expect("the symbol")
                    .address()
            };

            let after = |start: u64, found: &dyn Fn(&iced_x86::Instruction) -> bool| {
                instructions
                    .iter()
                    .skip_while(|instruction| instruction.ip() < start)
                    .find(|instruction| found(instruction))
                    .expect("the instruction")
                    .ip()
            };

            let pop = |register| {
                move |instruction: &iced_x86::Instruction| {
                    instruction.mnemonic() == Mnemonic::Pop
                        && instruction.op0_register() == register
                }
            };

            let body = after(symbol("split"), &|instruction| {
                instruction.mnemonic() == Mnemonic::Mov
                    && instruction.op0_register() == Register::RBP
                    && instruction.op1_register() == Register::RSP
            });

            let body = instructions
                .iter()
                .find(|instruction| instruction.ip() == body)
                .expect("the frame's setup")
                .next_ip();
            let epilogue = after(
                after(symbol("split"), &pop(Register::RBX)),
                &pop(Register::R14),
            );
            let call = after(symbol("main"), &|instruction| {
                instruction.mnemonic() == Mnemonic::Call
                    && instruction.near_branch_target() == symbol("split")
            });
            let returns_to = instructions
                .iter()
                .find(|instruction| instruction.ip() == call)
                .expect("the call")
                .next_ip();

            Self {
                info,
                body,
                epilogue,
                returns_to,
            }
        }

        fn unwind(
            &self,
            rip: u64,
            registers: &[(DwarfRegister, u64)],
            words: &[u64],
        ) -> (Vec<u64>, StackEnd) {
            unwind_in(&self.info, registers, words, &[rip, self.returns_to])
        }
    }

    fn unwind_in(
        info: &crate::debug_info::DebugInfo,
        registers: &[(DwarfRegister, u64)],
        words: &[u64],
        chain: &[u64],
    ) -> (Vec<u64>, StackEnd) {
        let stack = words
            .iter()
            .flat_map(|word| word.to_le_bytes())
            .collect::<Vec<_>>();

        let modules = [UnwindModule {
            loaded: LoadedModule {
                id: ModuleId::new(1),
                image: ModuleImageId::new(1),
                load_bias: microscope_core::LoadBias::default(),
                window: None,
            },
            image: &info.image,
            unwind: info.unwind.as_ref(),
        }];

        let (frames, end) = unwind_sample(
            &modules[..],
            info.image.target(),
            &mut FrameRules::default(),
            SampledState {
                registers,
                stack: &stack,
                chain,
                others: None,
            },
            16,
        );

        let addresses = frames.iter().map(|frame| frame.address.get()).collect();
        (addresses, end)
    }

    struct Clone {
        info: crate::debug_info::DebugInfo,

        tail: u64,

        returns_to: u64,
    }

    impl Clone {
        fn new(program: &str, function: &str) -> Self {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join("build/test-programs")
                .join(program);
            let data = std::fs::read(&path).expect("build the test programs");
            let info =
                crate::debug_info::load_bytes(&path, &data).expect("load its debug information");
            let file = object::File::parse(&*data).expect("parse it");
            let text = file.section_by_name(".text").expect("a text section");
            let instructions = Decoder::with_ip(
                64,
                text.data().expect("text bytes"),
                text.address(),
                DecoderOptions::NONE,
            )
            .iter()
            .collect::<Vec<_>>();
            let start = file
                .symbols()
                .find(|symbol| symbol.name() == Ok(function))
                .expect("the clone function")
                .address();

            let tail = instructions
                .iter()
                .find(|instruction| {
                    instruction.ip() >= start && instruction.mnemonic() == Mnemonic::Syscall
                })
                .expect("its system call")
                .next_ip();
            let returns_to = instructions
                .iter()
                .find(|instruction| {
                    instruction.mnemonic() == Mnemonic::Call
                        && instruction.near_branch_target() == start
                })
                .expect("a call to it")
                .next_ip();

            Self {
                info,
                tail,
                returns_to,
            }
        }

        fn unwind(&self, rax: Option<u64>, top: u64) -> (Vec<u64>, StackEnd) {
            let mut registers = vec![
                (PROGRAM_COUNTER, self.tail),
                (STACK_POINTER, 0x7000_0000),
                (FRAME_POINTER, 0x7100_0000),
            ];
            registers.extend(rax.map(|rax| (crate::unwind::x86_64::RAX, rax)));
            unwind_in(&self.info, &registers, &[top], &[self.tail])
        }
    }

    fn both_threads_of_a_sampled_clone_unwind_as_the_debuggers(clone: &Clone) {
        let arguments = 0x7000_0040;
        assert_eq!(
            clone.unwind(Some(0), arguments),
            (vec![clone.tail], StackEnd::Complete)
        );

        for rax in [1234, (-38_i64).cast_unsigned()] {
            let (frames, end) = clone.unwind(Some(rax), clone.returns_to);
            assert_eq!(frames, [clone.tail, clone.returns_to - 1], "rax {rax:#x}");
            assert_eq!(
                end,
                StackEnd::Truncated(Truncation::StackCopyExhausted, None)
            );
        }

        assert_eq!(
            clone.unwind(None, clone.returns_to),
            (
                vec![clone.tail],
                StackEnd::Truncated(Truncation::InvalidCaller, Some(0))
            )
        );
    }

    #[test]
    fn both_threads_of_a_sampled_glibc_clone_unwind_as_the_debuggers() {
        both_threads_of_a_sampled_clone_unwind_as_the_debuggers(&Clone::new(
            "tls-modules-gcc-static",
            "__clone3",
        ));
    }

    #[test]
    fn both_threads_of_a_sampled_musl_clone_unwind_as_the_debuggers() {
        both_threads_of_a_sampled_clone_unwind_as_the_debuggers(&Clone::new(
            "threads-musl-static",
            "__clone",
        ));
    }

    #[test]
    fn a_register_saved_below_the_copy_still_leaves_its_caller_found() {
        let work = Work::new();

        let sp = 0x7000_0000_u64;
        let rip = work.epilogue;
        assert_eq!(
            work.unwind(
                rip,
                &[
                    (PROGRAM_COUNTER, rip),
                    (STACK_POINTER, sp),
                    (FRAME_POINTER, sp + 16)
                ],
                &[7, 8, 0, work.returns_to],
            ),
            (
                vec![rip, work.returns_to - 1],
                StackEnd::Truncated(Truncation::ChainEnded, Some(0))
            )
        );
    }

    #[test]
    fn a_copy_without_its_stack_pointer_names_no_caller() {
        let work = Work::new();
        let rip = work.body;
        let (addresses, _) = work.unwind(
            rip,
            &[(PROGRAM_COUNTER, rip), (FRAME_POINTER, 0x10)],
            &[0, 0, 0, work.returns_to + 0x20],
        );
        assert_eq!(addresses, [rip, work.returns_to - 1]);
    }

    /// Before its prologue and after its epilogue, a function that switches stacks
    /// is on its caller's stack and `RBP` is the caller's, so a walk by `RBP`
    /// would skip the caller.
    #[test]
    fn a_sampled_go_stack_switch_finds_its_caller_outside_its_frame() {
        const STACK: u64 = 0x7000_0000;
        const CALLERS_FRAME: u64 = STACK + 0x40;

        for name in ["callers-go", "cgo-go-pie"] {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../build/test-programs")
                .join(name);
            let data = std::fs::read(&path).expect("build the test programs");
            let info =
                crate::debug_info::load_bytes(&path, &data).expect("load its debug information");
            let file = object::File::parse(&*data).expect("parse it");
            let text = file.section_by_name(".text").expect("a text section");
            let code = text.data().expect("text bytes");
            let returns_to = file
                .symbols()
                .find(|symbol| {
                    symbol.name().is_ok_and(|name| {
                        name.starts_with("runtime.goexit")
                            && !name.starts_with("runtime.goexit0")
                            && !name.starts_with("runtime.goexit1")
                    })
                })
                .expect("goexit")
                .address()
                + 1;

            let table = crate::debug_info::gopclntab::load(&file)
                .expect("read the function table")
                .expect("a function table");
            let mut checked = std::collections::BTreeMap::<String, usize>::new();

            for function in table.functions() {
                if !function.is_go()
                    || info.image.code_role(ImageAddress::new(function.entry))
                        != CodeRole::StackSwitch
                {
                    continue;
                }

                let start = usize::try_from(function.entry - text.address()).expect("an offset");
                let end = usize::try_from(function.end - text.address()).expect("an offset");
                let instructions =
                    Decoder::with_ip(64, &code[start..end], function.entry, DecoderOptions::NONE)
                        .iter()
                        .collect::<Vec<_>>();

                let mut places = vec![(function.entry, vec![returns_to])];
                if instructions[0].mnemonic() == Mnemonic::Push
                    && instructions[0].op0_register() == Register::RBP
                {
                    places.push((instructions[0].next_ip(), vec![CALLERS_FRAME, returns_to]));
                    places.extend(
                        instructions
                            .iter()
                            .filter(|instruction| instruction.mnemonic() == Mnemonic::Ret)
                            .map(|instruction| (instruction.ip(), vec![returns_to])),
                    );
                }

                let function_name = table.name(function).expect("a name").to_string();
                for (rip, words) in places {
                    let (addresses, end) = unwind_in(
                        &info,
                        &[
                            (PROGRAM_COUNTER, rip),
                            (STACK_POINTER, STACK),
                            (FRAME_POINTER, CALLERS_FRAME),
                        ],
                        &words,
                        &[rip, 0xdead],
                    );
                    assert_eq!(
                        (addresses, end),
                        (vec![rip, returns_to - 1], StackEnd::Complete),
                        "{name}: {function_name} at {rip:#x}"
                    );
                    *checked.entry(function_name.clone()).or_default() += 1;
                }
            }

            for (function, places) in [
                ("runtime.mcall", 3),
                ("runtime.morestack", 1),
                ("runtime.nanotime1", 3),
                ("runtime.systemstack", 3),
                ("time.now", 3),
            ] {
                let found = checked
                    .iter()
                    .find(|(name, _)| name.strip_suffix(".abi0").unwrap_or(name) == function)
                    .map(|(_, places)| *places);
                assert_eq!(found, Some(places), "{name}: {function} in {checked:?}");
            }
        }
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "sets up mock Mach-O image, Darwin ucontext/mcontext memory, and verifies full 4-frame unwind"
    )]
    fn darwin_arm64_sigtramp_recovers_interrupted_frame() {
        use crate::unwind::{UnwindStep, aarch64};
        use microscope_core::{
            AddressRange, SymbolBinding, SymbolExtent, SymbolExtentProvenance, SymbolId,
            SymbolInfo, SymbolKind,
        };
        use std::collections::BTreeMap;
        use std::path::PathBuf;

        struct MapMemory(BTreeMap<u64, u64>);
        impl MemoryReader for MapMemory {
            fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
                self.0.get(&address.get()).copied()
            }
        }

        struct Arm64FrameUnwind {
            handler_start: u64,
            trampoline_pc: u64,
            ucontext_addr: u64,
            leaf_start: u64,
            outermost_pc: u64,
        }

        impl crate::debug_info::UnwindInfo for Arm64FrameUnwind {
            fn cfa(
                &self,
                _address: ImageAddress,
                registers: &RegisterFile,
                _memory: &mut dyn MemoryReader,
            ) -> Result<VirtualAddress, UnwindTermination> {
                Ok(VirtualAddress::new(
                    registers.get(aarch64::SP).unwrap_or(0) + 16,
                ))
            }

            fn unwind(
                &self,
                address: ImageAddress,
                registers: &RegisterFile,
                _memory: &mut dyn MemoryReader,
            ) -> Result<UnwindStep, UnwindTermination> {
                if address.get() == self.handler_start {
                    let mut caller = registers.clone();
                    caller.set(aarch64::PC, self.trampoline_pc);
                    caller.set(aarch64::X20, self.ucontext_addr);
                    let cfa = VirtualAddress::new(registers.get(aarch64::SP).unwrap() + 32);
                    caller.set(aarch64::SP, cfa.get());
                    return Ok(UnwindStep {
                        registers: caller,
                        cfa,
                        signal_frame: false,
                    });
                }
                if address.get() == self.leaf_start {
                    let mut caller = registers.clone();
                    caller.set(aarch64::PC, self.outermost_pc + 4);
                    let cfa = VirtualAddress::new(registers.get(aarch64::SP).unwrap() + 16);
                    caller.set(aarch64::SP, cfa.get());
                    return Ok(UnwindStep {
                        registers: caller,
                        cfa,
                        signal_frame: false,
                    });
                }
                Err(UnwindTermination::NoUnwindInfo {
                    address: VirtualAddress::new(address.get()),
                })
            }
        }

        let make_sym = |id: u32, name: &str, start: u64, role: CodeRole| SymbolInfo {
            id: SymbolId::new(id),
            name: name.into(),
            kind: SymbolKind::Function,
            binding: SymbolBinding::Global,
            exported: true,
            address: ImageAddress::new(start),
            extent: Some(SymbolExtent {
                range: AddressRange {
                    start: ImageAddress::new(start),
                    end: ImageAddress::new(start + 0x40),
                },
                provenance: SymbolExtentProvenance::Declared,
            }),
            storage: None,
            role,
        };
        let image = crate::ModuleImage::new(
            PathBuf::from("/usr/lib/system/libsystem_platform.dylib"),
            TargetDescription::AARCH64_MACOS,
            AddressRange {
                start: ImageAddress::new(0x1_0000_0000),
                end: ImageAddress::new(0x1_0000_4000),
            },
            crate::model::ModuleMetadata {
                symbols: vec![
                    make_sym(0, "sig_handler", 0x1_0000_1000, CodeRole::Ordinary),
                    make_sym(1, "_sigtramp", 0x1_0000_2000, CodeRole::SignalTrampoline),
                    make_sym(2, "interrupted_leaf", 0x1_0000_3000, CodeRole::Ordinary),
                    make_sym(3, "start", 0x1_0000_3800, CodeRole::Outermost),
                ],
                ..crate::model::ModuleMetadata::default()
            },
        );

        let uc_addr = 0x1_6fff_0000_u64;
        let mc_addr = 0x1_6fff_0200_u64;
        let state_base = mc_addr + aarch64::DARWIN_MCONTEXT_THREAD_STATE_OFFSET;
        let mut mem_map = BTreeMap::new();
        mem_map.insert(uc_addr + aarch64::DARWIN_UCONTEXT_MCONTEXT_OFFSET, mc_addr);
        for slot in 0_u64..33 {
            mem_map.insert(state_base + slot * 8, 0x100 + slot);
        }
        // Set interrupted PC (slot 32) with PAC upper bits to verify stripping too.
        mem_map.insert(state_base + 32 * 8, 0xab12_0001_0000_3000);
        mem_map.insert(state_base + 31 * 8, 0x1_6fff_8000);
        mem_map.insert(state_base + 29 * 8, 0x1_6fff_8020);
        let mut memory = MapMemory(mem_map);

        let unwind = Arm64FrameUnwind {
            handler_start: 0x1_0000_1000,
            trampoline_pc: 0x1_0000_2010,
            ucontext_addr: uc_addr,
            leaf_start: 0x1_0000_3000,
            outermost_pc: 0x1_0000_3800,
        };
        let modules = [UnwindModule {
            loaded: LoadedModule {
                id: ModuleId::new(1),
                image: ModuleImageId::new(1),
                load_bias: microscope_core::LoadBias::default(),
                window: None,
            },
            image: &image,
            unwind: &unwind,
        }];
        let regs = [
            (aarch64::PC, 0x1_0000_1000),
            (aarch64::SP, 0x1_6fff_4000),
            (aarch64::FP, 0x1_6fff_4010),
        ];
        let (frames, end) = unwind_memory(
            &modules[..],
            TargetDescription::AARCH64_MACOS,
            &regs,
            &mut memory,
            16,
        );
        assert_eq!(end, StackEnd::Complete);
        let pcs: Vec<u64> = frames.iter().map(|f| f.address.get()).collect();
        assert_eq!(
            pcs,
            vec![0x1_0000_1000, 0x1_0000_2010, 0x1_0000_3000, 0x1_0000_3803]
        );
        assert_eq!(frames[1].role, CodeRole::SignalTrampoline);
        assert_eq!(frames[3].role, CodeRole::Outermost);
    }

    #[test]
    fn explicit_target_uses_aarch64_pc_even_when_x16_points_into_an_x86_stub() {
        use std::path::PathBuf;

        use microscope_core::AddressRange;

        use crate::unwind::{UnwindStep, aarch64};

        struct StubUnwind;
        impl crate::debug_info::UnwindInfo for StubUnwind {
            fn cfa(
                &self,
                address: ImageAddress,
                _registers: &RegisterFile,
                _memory: &mut dyn MemoryReader,
            ) -> Result<VirtualAddress, UnwindTermination> {
                Err(UnwindTermination::NoUnwindInfo {
                    address: VirtualAddress::new(address.get()),
                })
            }

            fn unwind(
                &self,
                address: ImageAddress,
                _registers: &RegisterFile,
                _memory: &mut dyn MemoryReader,
            ) -> Result<UnwindStep, UnwindTermination> {
                Err(UnwindTermination::NoUnwindInfo {
                    address: VirtualAddress::new(address.get()),
                })
            }
        }

        let x86_stub = crate::ModuleImage::new(
            PathBuf::from("/usr/lib/system/libcorecrypto.dylib"),
            TargetDescription::X86_64,
            AddressRange {
                start: ImageAddress::new(0x1_8080_0000),
                end: ImageAddress::new(0x1_8090_0000),
            },
            crate::model::ModuleMetadata::default(),
        );
        let unwind = StubUnwind;
        let modules = [UnwindModule {
            loaded: LoadedModule {
                id: ModuleId::new(1),
                image: ModuleImageId::new(1),
                load_bias: microscope_core::LoadBias::default(),
                window: None,
            },
            image: &x86_stub,
            unwind: &unwind,
        }];
        let regs = [
            (DwarfRegister::new(16), 0x1_8089_4944), // AArch64 x16, collides with x86_64::RIP
            (aarch64::PC, 0x1_0400_1234),            // Unmapped / unloaded AArch64 PC
        ];
        let (frames, end) = unwind_sample(
            &modules[..],
            TargetDescription::AARCH64_LINUX,
            &mut FrameRules::default(),
            SampledState {
                registers: &regs,
                stack: &[],
                chain: &[],
                others: None,
            },
            16,
        );
        assert_eq!(frames.len(), 1);
        assert_eq!(frames[0].address.get(), 0x1_0400_1234);
        assert_eq!(end, StackEnd::Truncated(Truncation::UnmappedAddress, None));
    }
}
