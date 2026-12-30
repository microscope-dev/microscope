//! Shared `x86_64` instruction decoder, register-state tracker, CFG walker,
//! and template matcher used by V8 and Node runtime extractors.

use std::collections::{BTreeMap, BTreeSet};

use iced_x86::{
    Decoder, DecoderOptions, FlowControl, Instruction, InstructionInfoFactory, Mnemonic, OpAccess,
    OpKind, Register,
};

/// System V AMD64 caller-saved 64-bit general-purpose registers (including `RAX`).
pub(super) const CALLER_SAVED: [Register; 9] = [
    Register::RAX,
    Register::RCX,
    Register::RDX,
    Register::RSI,
    Register::RDI,
    Register::R8,
    Register::R9,
    Register::R10,
    Register::R11,
];

/// Fixed-size map over the 16 `x86_64` 64-bit general-purpose registers (`RAX`..`R15`).
///
/// Copying `RegFile` is stack-only with no heap allocations, keeping path-sensitive
/// CFG exploration cheap while remaining `Ord` for visited-state deduplication.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct RegFile<V>([Option<V>; 16]);

impl<V: Copy> Default for RegFile<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V: Copy> RegFile<V> {
    #[must_use]
    pub(super) const fn new() -> Self {
        Self([None; 16])
    }

    #[must_use]
    pub(super) fn with(register: Register, value: V) -> Self {
        let mut regs = Self::new();
        regs.set(register, value);
        regs
    }

    #[must_use]
    pub(super) fn get(&self, register: Register) -> Option<V> {
        let full = register.full_register();
        full.is_gpr64()
            .then(|| self.0.get(full.number()).copied().flatten())
            .flatten()
    }

    #[must_use]
    pub(super) fn get_or(&self, register: Register, default: V) -> V {
        self.get(register).unwrap_or(default)
    }

    pub(super) fn set(&mut self, register: Register, value: V) {
        let full = register.full_register();
        if full.is_gpr64()
            && let Some(slot) = self.0.get_mut(full.number())
        {
            *slot = Some(value);
        }
    }

    pub(super) fn clear(&mut self, register: Register) {
        let full = register.full_register();
        if full.is_gpr64()
            && let Some(slot) = self.0.get_mut(full.number())
        {
            *slot = None;
        }
    }

    pub(super) const fn clear_all(&mut self) {
        self.0 = [None; 16];
    }

    pub(super) fn clobber_caller_saved(&mut self) {
        for reg in CALLER_SAVED {
            self.clear(reg);
        }
    }

    pub(super) fn clobber_written(
        &mut self,
        instruction: &Instruction,
        factory: &mut InstructionInfoFactory,
    ) {
        for used in factory.info(instruction).used_registers() {
            if is_write_access(used.access()) {
                self.clear(used.register());
            }
        }
    }
}

#[must_use]
pub(super) const fn is_write_access(access: OpAccess) -> bool {
    matches!(
        access,
        OpAccess::Write | OpAccess::CondWrite | OpAccess::ReadWrite | OpAccess::ReadCondWrite
    )
}

#[must_use]
pub(super) fn writes_register(
    factory: &mut InstructionInfoFactory,
    instruction: &Instruction,
    register: Register,
) -> bool {
    let target = register.full_register();
    factory
        .info(instruction)
        .used_registers()
        .iter()
        .any(|used| used.register().full_register() == target && is_write_access(used.access()))
}

#[must_use]
pub(super) fn is_prologue(instruction: &Instruction) -> bool {
    instruction.mnemonic() == Mnemonic::Endbr64
        || microscope_debuginfo::debug_info::x86_64::is_push_register(instruction, Register::RBP)
        || microscope_debuginfo::debug_info::x86_64::is_register_move(
            instruction,
            Register::RBP,
            Register::RSP,
        )
}

/// Decodes all instructions in `bytes` at `address`, returning `None` if any
/// instruction fails to decode cleanly.
#[must_use]
pub(super) fn decode_strict(bytes: &[u8], address: u64) -> Option<Vec<Instruction>> {
    let mut decoder = Decoder::with_ip(64, bytes, address, DecoderOptions::NONE);
    let mut out = Vec::new();
    while decoder.can_decode() {
        let instruction = decoder.decode();
        if instruction.is_invalid() {
            return None;
        }
        out.push(instruction);
    }
    Some(out)
}

/// Decodes instructions in `bytes` at `address`, stopping at the first invalid opcode.
#[must_use]
pub(super) fn decode_until_invalid(bytes: &[u8], address: u64) -> Vec<Instruction> {
    let mut decoder = Decoder::with_ip(64, bytes, address, DecoderOptions::NONE);
    let mut out = Vec::new();
    while decoder.can_decode() {
        let instruction = decoder.decode();
        if instruction.is_invalid() {
            break;
        }
        out.push(instruction);
    }
    out
}

/// Decodes an accessor body, dropping standard frame-pointer prologues and
/// stopping after the first `ret` or `jmp`.
#[must_use]
pub(super) fn decode_accessor(bytes: &[u8], address: u64) -> Vec<Instruction> {
    let mut decoder = Decoder::with_ip(64, bytes, address, DecoderOptions::NONE);
    let mut kept = Vec::new();
    while decoder.can_decode() {
        let instruction = decoder.decode();
        if !is_prologue(&instruction) {
            kept.push(instruction);
        }
        if matches!(instruction.mnemonic(), Mnemonic::Ret | Mnemonic::Jmp) {
            break;
        }
    }
    kept
}

/// Decodes all instructions in `bytes` at `address` into an IP-indexed map.
#[must_use]
pub(super) fn decode_by_ip(bytes: &[u8], address: u64) -> BTreeMap<u64, Instruction> {
    let mut decoder = Decoder::with_ip(64, bytes, address, DecoderOptions::NONE);
    let mut out = BTreeMap::new();
    while decoder.can_decode() {
        let instruction = decoder.decode();
        out.insert(instruction.ip(), instruction);
    }
    out
}

/// Returns the set of instruction addresses reachable from `body[0]` via intra-body
/// control flow.
///
/// When `strict_range` is `Some((start, end))`, rejects branches into `start..end`
/// that do not land on a decoded instruction boundary as well as unexpected flow
/// control kinds (indirect jumps, interrupts, etc.).
#[must_use]
pub(super) fn reachable_ips(
    body: &[Instruction],
    strict_range: Option<(u64, u64)>,
) -> Option<BTreeSet<u64>> {
    let by_ip: BTreeMap<_, _> = body
        .iter()
        .map(|instruction| (instruction.ip(), instruction))
        .collect();
    let mut queue: Vec<_> = body.first().map(Instruction::ip).into_iter().collect();
    let mut seen = BTreeSet::new();
    while let Some(ip) = queue.pop() {
        if !seen.insert(ip) {
            continue;
        }
        let Some(instruction) = by_ip.get(&ip) else {
            if let Some((start, end)) = strict_range
                && (start..end).contains(&ip)
            {
                return None;
            }
            continue;
        };
        match instruction.flow_control() {
            FlowControl::Next | FlowControl::Call | FlowControl::IndirectCall => {
                queue.push(instruction.next_ip());
            }
            FlowControl::ConditionalBranch => {
                queue.push(instruction.near_branch_target());
                queue.push(instruction.next_ip());
            }
            FlowControl::UnconditionalBranch => queue.push(instruction.near_branch_target()),
            FlowControl::Return | FlowControl::Exception => {}
            _ if strict_range.is_some() => return None,
            _ => {}
        }
    }
    Some(seen)
}

#[derive(Debug, Clone, Copy)]
pub(super) enum TemplateBranchMode {
    /// Normalize every `NearBranch64` operand to match the template target.
    NormalizeAll,
    /// Normalize calls (and optionally a trailing jump when `tail` is true), while
    /// requiring internal branches to preserve their exact relative offset from `base`.
    PreserveInternal { base: u64, tail: bool },
}

/// Decodes `bytes` at `address` and verifies that every instruction matches `template`
/// up to RIP-relative displacements and branch normalization under `mode`.
#[must_use]
pub(super) fn match_template(
    bytes: &[u8],
    address: u64,
    template: &[u8],
    mode: TemplateBranchMode,
) -> Option<Vec<Instruction>> {
    let actual = decode_strict(bytes, address)?;
    let expected = decode_strict(template, 0)?;
    if actual.len() != expected.len() {
        return None;
    }
    for (index, (actual, expected)) in actual.iter().zip(&expected).enumerate() {
        let mut normalized = *actual;
        normalized.set_ip(expected.ip());
        if actual.is_ip_rel_memory_operand() {
            normalized.set_memory_displacement64(expected.memory_displacement64());
        }
        if actual.op0_kind() == OpKind::NearBranch64 {
            let target = match mode {
                TemplateBranchMode::NormalizeAll => expected.near_branch_target(),
                TemplateBranchMode::PreserveInternal { base, tail } => {
                    if actual.flow_control() == FlowControl::Call
                        || (tail && index + 1 == expected.len())
                    {
                        expected.near_branch_target()
                    } else {
                        actual.near_branch_target().checked_sub(base)?
                    }
                }
            };
            normalized.set_near_branch64(target);
        }
        if normalized != *expected {
            return None;
        }
    }
    Some(actual)
}

/// Matches `mov r64, [base + disp]` with no index register and no segment prefix.
#[must_use]
pub(super) fn gpr64_load(instruction: &Instruction) -> Option<(Register, Register, u64)> {
    (instruction.mnemonic() == Mnemonic::Mov
        && instruction.op_count() == 2
        && instruction.op0_kind() == OpKind::Register
        && instruction.op0_register().is_gpr64()
        && instruction.op1_kind() == OpKind::Memory
        && instruction.memory_index() == Register::None
        && instruction.segment_prefix() == Register::None)
        .then(|| {
            (
                instruction.op0_register(),
                instruction.memory_base(),
                instruction.memory_displacement64(),
            )
        })
}

/// Matches `mov to, [base + disp]` with no index register and no segment prefix.
#[must_use]
pub(super) fn load_from(instruction: &Instruction, to: Register, base: Register) -> Option<u64> {
    (instruction.mnemonic() == Mnemonic::Mov
        && instruction.op_count() == 2
        && instruction.op0_kind() == OpKind::Register
        && instruction.op0_register() == to
        && instruction.op1_kind() == OpKind::Memory
        && instruction.memory_base() == base
        && instruction.memory_index() == Register::None
        && instruction.segment_prefix() == Register::None)
        .then(|| instruction.memory_displacement64())
}

#[must_use]
pub(super) fn is_self_test(instruction: &Instruction, register: Register) -> bool {
    instruction.mnemonic() == Mnemonic::Test
        && instruction.op0_kind() == OpKind::Register
        && instruction.op1_kind() == OpKind::Register
        && instruction.op0_register() == register
        && instruction.op1_register() == register
}

#[must_use]
pub(super) fn near_branch(instruction: &Instruction, mnemonic: Mnemonic) -> Option<u64> {
    (instruction.mnemonic() == mnemonic && instruction.op0_kind() == OpKind::NearBranch64)
        .then(|| instruction.near_branch_target())
}

#[must_use]
pub(super) fn imm32_mov(instruction: &Instruction, register: Register) -> Option<u64> {
    (instruction.mnemonic() == Mnemonic::Mov
        && instruction.op0_kind() == OpKind::Register
        && instruction.op0_register() == register
        && instruction.op1_kind() == OpKind::Immediate32)
        .then(|| instruction.immediate(1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CfgFlowError {
    OutOfBounds,
    InvalidInstruction,
    UnsupportedFlow,
    BudgetExceeded,
}

/// Runs a bounded path-sensitive worklist over `bytes` starting at `entry` with
/// `initial` register values.
///
/// For every `Call` (or `UnconditionalBranch` when `tail` is true) whose target
/// satisfies `is_target`, invokes `on_target(&registers)` and stops that path.
/// Stops paths at `Return` and `is_terminal` calls; forks at conditional branches;
/// clobbers caller-saved registers across non-target calls; and invokes `transfer`
/// on every fallthrough instruction.
#[expect(
    clippy::too_many_arguments,
    reason = "CFG worklist evaluator takes entry state, budget, target/terminal predicates, and transfer hooks"
)]
pub(super) fn explore_cfg<V, E>(
    bytes: &[u8],
    entry: u64,
    initial: RegFile<V>,
    budget: usize,
    tail: bool,
    is_target: &dyn Fn(u64) -> bool,
    is_terminal: &dyn Fn(u64) -> bool,
    mut on_target: impl FnMut(&RegFile<V>) -> Result<(), E>,
    mut transfer: impl FnMut(&Instruction, &mut RegFile<V>, &mut InstructionInfoFactory),
    map_err: impl Fn(CfgFlowError) -> E,
) -> Result<(), E>
where
    V: Copy + Eq + Ord,
{
    let instructions = decode_by_ip(bytes, entry);
    let mut queue = vec![(entry, initial)];
    let mut seen = BTreeSet::new();
    let mut factory = InstructionInfoFactory::new();

    for _ in 0..budget {
        let Some((ip, mut registers)) = queue.pop() else {
            return Ok(());
        };
        if !seen.insert((ip, registers)) {
            continue;
        }
        if !instructions.contains_key(&ip) && is_terminal(ip) {
            continue;
        }
        let Some(instruction) = instructions.get(&ip) else {
            return Err(map_err(CfgFlowError::OutOfBounds));
        };
        if instruction.is_invalid() {
            return Err(map_err(CfgFlowError::InvalidInstruction));
        }
        match instruction.flow_control() {
            FlowControl::Call | FlowControl::UnconditionalBranch
                if (instruction.flow_control() == FlowControl::UnconditionalBranch) == tail
                    && is_target(instruction.near_branch_target()) =>
            {
                on_target(&registers)?;
                continue;
            }
            FlowControl::Call if is_terminal(instruction.near_branch_target()) => continue,
            FlowControl::Return => continue,
            FlowControl::ConditionalBranch => {
                queue.push((instruction.near_branch_target(), registers));
            }
            FlowControl::UnconditionalBranch => {
                queue.push((instruction.near_branch_target(), registers));
                continue;
            }
            FlowControl::Call | FlowControl::IndirectCall => {
                registers.clobber_caller_saved();
                queue.push((instruction.next_ip(), registers));
                continue;
            }
            FlowControl::Next => {}
            _ => return Err(map_err(CfgFlowError::UnsupportedFlow)),
        }
        transfer(instruction, &mut registers, &mut factory);
        queue.push((instruction.next_ip(), registers));
    }
    Err(map_err(CfgFlowError::BudgetExceeded))
}
