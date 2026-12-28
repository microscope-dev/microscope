//! Architecture-neutral register, trap-instruction, and hardware-debug abstractions.

use std::sync::Arc;

use crate::debug_info::{VariableRegister, VariableRuntimeError};
use crate::unwind::{DwarfRegister, RegisterFile};
use crate::{
    Architecture, CallingConvention, ExecutionContext, RegisterId, RegisterSnapshot,
    TargetDescription, TargetOs, VirtualAddress,
};

pub mod aarch64;
pub mod debug_registers;
pub mod x86_64;

/// Saved original instruction bytes displaced by a software breakpoint trap.
///
/// Supports both 1-byte traps (`x86_64` `int3` = `0xcc`) and 4-byte traps
/// (`aarch64` `brk #0` = `0xd4200000`), as well as future architectures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SavedTrap {
    pub bytes: [u8; 4],
    pub len: u8,
}

impl SavedTrap {
    pub const X86_64_TRAP: Self = Self::from_byte(x86_64::BREAKPOINT_OPCODE);
    pub const AARCH64_TRAP: Self = Self::from_bytes_4(aarch64::BREAKPOINT_OPCODE_BYTES);

    #[must_use]
    pub const fn from_byte(byte: u8) -> Self {
        Self {
            bytes: [byte, 0, 0, 0],
            len: 1,
        }
    }

    #[must_use]
    pub const fn from_bytes_4(bytes: [u8; 4]) -> Self {
        Self { bytes, len: 4 }
    }

    #[must_use]
    pub fn from_slice(slice: &[u8]) -> Option<Self> {
        if slice.is_empty() || slice.len() > 4 {
            return None;
        }
        let mut bytes = [0_u8; 4];
        bytes.get_mut(..slice.len())?.copy_from_slice(slice);
        #[expect(clippy::cast_possible_truncation, reason = "checked len <= 4")]
        Some(Self {
            bytes,
            len: slice.len() as u8,
        })
    }

    #[must_use]
    pub const fn trap_for(arch: Architecture) -> Self {
        match arch {
            Architecture::X86_64 => Self::X86_64_TRAP,
            Architecture::Aarch64 => Self::AARCH64_TRAP,
        }
    }

    #[must_use]
    pub fn is_trap(self, arch: Architecture) -> bool {
        let trap = Self::trap_for(arch);
        self.len == trap.len && self.as_slice() == trap.as_slice()
    }

    /// Returns true if the displaced original instruction is a plain `nop`
    /// (`0x90` on `x86_64`, `0xd503201f` on `aarch64`).
    #[must_use]
    pub fn is_nop(self, arch: Architecture) -> bool {
        match arch {
            Architecture::X86_64 => self.len == 1 && self.bytes[0] == 0x90,
            Architecture::Aarch64 => self.len == 4 && self.bytes == [0x1f, 0x20, 0x03, 0xd5],
        }
    }

    #[must_use]
    pub fn is_program_trap_bytes(arch: Architecture, bytes: &[u8]) -> bool {
        match arch {
            Architecture::X86_64 => bytes.first().copied() == Some(x86_64::BREAKPOINT_OPCODE),
            Architecture::Aarch64 => bytes
                .get(..4)
                .and_then(|s| <[u8; 4]>::try_from(s).ok())
                .is_some_and(|b| (u32::from_le_bytes(b) & 0xffe0_001f) == 0xd420_0000),
        }
    }

    #[must_use]
    #[expect(clippy::indexing_slicing, reason = "len is bounded to 1..=4")]
    pub fn as_slice(&self) -> &[u8] {
        let len = (self.len as usize).min(4);
        &self.bytes[..len]
    }

    #[must_use]
    pub const fn len_usize(self) -> usize {
        self.len as usize
    }

    #[must_use]
    pub const fn len_u64(self) -> u64 {
        self.len as u64
    }

    #[must_use]
    pub const fn first_byte(self) -> u8 {
        self.bytes[0]
    }

    pub fn set_byte(&mut self, offset: usize, value: u8) {
        if let Some(slot) = self.bytes.get_mut(offset)
            && offset < self.len as usize
        {
            *slot = value;
        }
    }

    #[must_use]
    pub fn get_byte(&self, offset: usize) -> Option<u8> {
        (offset < self.len as usize)
            .then(|| self.bytes.get(offset).copied())
            .flatten()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PendingReturn {
    pub returns_to: VirtualAddress,
    pub stack: u64,
}

#[derive(Debug, Clone, Copy)]
pub enum Registers {
    X86_64(x86_64::Registers),
    Aarch64(aarch64::Registers),
}

impl From<x86_64::Registers> for Registers {
    fn from(regs: x86_64::Registers) -> Self {
        Self::X86_64(regs)
    }
}

impl From<aarch64::Registers> for Registers {
    fn from(regs: aarch64::Registers) -> Self {
        Self::Aarch64(regs)
    }
}

impl Registers {
    #[must_use]
    pub const fn architecture(&self) -> Architecture {
        match self {
            Self::X86_64(_) => Architecture::X86_64,
            Self::Aarch64(_) => Architecture::Aarch64,
        }
    }

    #[must_use]
    pub const fn as_x86_64(&self) -> Option<&x86_64::Registers> {
        match self {
            Self::X86_64(r) => Some(r),
            Self::Aarch64(_) => None,
        }
    }

    #[must_use]
    pub const fn as_x86_64_mut(&mut self) -> Option<&mut x86_64::Registers> {
        match self {
            Self::X86_64(r) => Some(r),
            Self::Aarch64(_) => None,
        }
    }

    #[must_use]
    pub const fn as_aarch64(&self) -> Option<&aarch64::Registers> {
        match self {
            Self::Aarch64(r) => Some(r),
            Self::X86_64(_) => None,
        }
    }

    #[must_use]
    pub const fn as_aarch64_mut(&mut self) -> Option<&mut aarch64::Registers> {
        match self {
            Self::Aarch64(r) => Some(r),
            Self::X86_64(_) => None,
        }
    }

    #[must_use]
    pub const fn from_general_registers(values: [u64; x86_64::GENERAL_REGISTER_COUNT]) -> Self {
        Self::X86_64(x86_64::Registers::from_general_registers(values))
    }

    #[cfg(test)]
    #[must_use]
    pub const fn general_registers(&self) -> [u64; x86_64::GENERAL_REGISTER_COUNT] {
        match self {
            Self::X86_64(r) => r.general_registers(),
            Self::Aarch64(_) => [0; x86_64::GENERAL_REGISTER_COUNT],
        }
    }

    #[must_use]
    pub const fn program_counter(&self) -> VirtualAddress {
        match self {
            Self::X86_64(r) => r.program_counter(),
            Self::Aarch64(r) => r.program_counter(),
        }
    }

    pub const fn set_program_counter(&mut self, address: VirtualAddress) {
        match self {
            Self::X86_64(r) => r.set_program_counter(address),
            Self::Aarch64(r) => r.set_program_counter(address),
        }
    }

    #[must_use]
    pub const fn stack_pointer(&self) -> u64 {
        match self {
            Self::X86_64(r) => r.stack_pointer(),
            Self::Aarch64(r) => r.stack_pointer(),
        }
    }

    #[cfg(test)]
    pub const fn set_stack_pointer(&mut self, value: u64) {
        match self {
            Self::X86_64(r) => r.set_stack_pointer(value),
            Self::Aarch64(r) => r.set_stack_pointer(value),
        }
    }

    #[must_use]
    pub const fn frame_pointer(&self) -> u64 {
        match self {
            Self::X86_64(r) => r.frame_pointer(),
            Self::Aarch64(r) => r.frame_pointer(),
        }
    }

    #[must_use]
    pub const fn thread_pointer(&self) -> u64 {
        match self {
            Self::X86_64(r) => r.thread_pointer(),
            Self::Aarch64(r) => r.thread_pointer(),
        }
    }

    pub const fn set_thread_pointer(&mut self, value: u64) {
        match self {
            Self::X86_64(r) => r.set_thread_pointer(value),
            Self::Aarch64(r) => r.set_thread_pointer(value),
        }
    }

    #[must_use]
    pub const fn arguments(&self) -> [u64; 6] {
        match self {
            Self::X86_64(r) => r.arguments(),
            Self::Aarch64(r) => r.arguments(),
        }
    }

    /// Address of the caller-allocated indirect-result (`sret`) buffer for a
    /// C++ function returning a non-trivial struct by value under `cc`.
    ///
    /// - `SystemV` / `Win64` (`x86_64`): `sret` is passed in the first argument
    ///   register (`rdi` / `rcx`), shifting `this` to the second argument register.
    /// - `Aapcs64` (`aarch64`): `sret` is passed in `x8` (`this` stays in `x0`).
    #[must_use]
    pub const fn indirect_result_pointer(&self, cc: CallingConvention) -> u64 {
        match (self, cc) {
            (Self::Aarch64(r), CallingConvention::Aapcs64 | CallingConvention::Arm64Windows) => {
                r.x[8]
            }
            (Self::X86_64(r), _) => r.arguments()[0],
            (Self::Aarch64(r), CallingConvention::SystemV | CallingConvention::Win64) => {
                r.arguments()[0]
            }
        }
    }

    /// First explicit parameter (`this` for a C++ member function) of a function
    /// returning a non-trivial struct via indirect result (`sret`) under `cc`.
    #[must_use]
    pub const fn indirect_result_first_arg(&self, cc: CallingConvention) -> u64 {
        match (self, cc) {
            (Self::Aarch64(r), CallingConvention::Aapcs64 | CallingConvention::Arm64Windows) => {
                r.arguments()[0]
            }
            (Self::X86_64(r), _) => r.arguments()[1],
            (Self::Aarch64(r), CallingConvention::SystemV | CallingConvention::Win64) => {
                r.arguments()[1]
            }
        }
    }

    pub const fn set_first_argument(&mut self, value: u64) {
        match self {
            Self::X86_64(r) => r.set_first_argument(value),
            Self::Aarch64(r) => r.set_first_argument(value),
        }
    }

    #[must_use]
    pub const fn return_value(&self) -> u64 {
        match self {
            Self::X86_64(r) => r.return_value(),
            Self::Aarch64(r) => r.return_value(),
        }
    }

    #[must_use]
    pub const fn exit_syscall_code(&self) -> Option<i32> {
        match self {
            Self::X86_64(r) => r.exit_syscall_code(),
            Self::Aarch64(_) => None,
        }
    }

    #[must_use]
    pub fn breakpoint_address(&self) -> Option<VirtualAddress> {
        match self {
            Self::X86_64(r) => r.breakpoint_address(),
            Self::Aarch64(r) => r.breakpoint_address(),
        }
    }

    pub fn pending_return(
        &self,
        read_word: impl FnOnce(u64) -> crate::Result<u64>,
    ) -> crate::Result<PendingReturn> {
        match self {
            Self::X86_64(r) => r.pending_return(read_word),
            Self::Aarch64(r) => Ok(r.pending_return()),
        }
    }

    pub const fn return_now(&mut self, pending: PendingReturn, value: u64) {
        match self {
            Self::X86_64(r) => r.return_now(pending, value),
            Self::Aarch64(r) => r.return_now(pending, value),
        }
    }

    #[must_use]
    pub const fn syscall_number(&self, os: TargetOs) -> u64 {
        match (self, os) {
            (Self::X86_64(r), _) => r.syscall_number(),
            (Self::Aarch64(r), TargetOs::Linux) => r.x[8],
            (Self::Aarch64(r), TargetOs::Macos) => r.x[16],
        }
    }

    #[must_use]
    pub const fn is_linux_thread_exit_syscall(&self) -> bool {
        match self {
            Self::X86_64(r) => r.syscall_number() == crate::target::events::LINUX_X86_64_SYS_EXIT,
            Self::Aarch64(r) => r.x[8] == crate::target::events::LINUX_AARCH64_SYS_EXIT,
        }
    }

    #[must_use]
    pub const fn syscall_audit_arch(&self) -> u32 {
        match self {
            Self::X86_64(r) => r.syscall_audit_arch(),
            Self::Aarch64(_) => crate::target::events::AUDIT_ARCH_AARCH64,
        }
    }

    #[must_use]
    pub const fn syscall_arguments(&self, audit_arch: u32) -> [u64; 6] {
        match self {
            Self::X86_64(r) => r.syscall_arguments(audit_arch),
            Self::Aarch64(r) => r.arguments(),
        }
    }

    #[must_use]
    pub const fn syscall_result(&self) -> u64 {
        match self {
            Self::X86_64(r) => r.syscall_result(),
            Self::Aarch64(r) => r.return_value(),
        }
    }

    pub const fn cancel_syscall_restart(&mut self) {
        if let Self::X86_64(r) = self {
            r.cancel_syscall_restart();
        }
    }

    pub const fn prepare_syscall(&mut self, os: TargetOs, number: i64, arguments: [u64; 6]) {
        match (self, os) {
            (Self::X86_64(r), _) => r.prepare_syscall(number, arguments),
            (Self::Aarch64(r), TargetOs::Linux) => {
                r.x[8] = number.cast_unsigned();
                [r.x[0], r.x[1], r.x[2], r.x[3], r.x[4], r.x[5]] = arguments;
            }
            (Self::Aarch64(r), TargetOs::Macos) => {
                r.x[16] = number.cast_unsigned();
                [r.x[0], r.x[1], r.x[2], r.x[3], r.x[4], r.x[5]] = arguments;
            }
        }
    }

    #[must_use]
    pub const fn after_syscall_instruction(&self, at: VirtualAddress) -> bool {
        match self {
            Self::X86_64(r) => r.after_syscall_instruction(at),
            Self::Aarch64(r) => r.pc == at.get().wrapping_add(4),
        }
    }

    #[must_use]
    pub const fn restarts_call(&self) -> bool {
        match self {
            Self::X86_64(r) => r.restarts_call(),
            Self::Aarch64(_) => false,
        }
    }

    #[must_use]
    pub fn register_file(&self) -> RegisterFile {
        match self {
            Self::X86_64(r) => r.register_file(),
            Self::Aarch64(r) => r.register_file(),
        }
    }

    #[must_use]
    pub fn next_instruction_file(&self) -> RegisterFile {
        match self {
            Self::X86_64(r) => r.next_instruction_file(),
            Self::Aarch64(r) => r.register_file(),
        }
    }

    #[must_use]
    pub fn variable_register(&self, dwarf: DwarfRegister) -> Option<VariableRegister> {
        match self {
            Self::X86_64(r) => r.variable_register(dwarf),
            Self::Aarch64(r) => r.variable_register(dwarf),
        }
    }

    pub const fn slot(&mut self, register: RegisterId) -> Option<&mut u64> {
        match self {
            Self::X86_64(r) => r.slot(register),
            Self::Aarch64(r) => r.slot(register),
        }
    }

    #[must_use]
    pub const fn is_program_counter(&self, register: RegisterId) -> bool {
        match self {
            Self::X86_64(_) => x86_64::is_program_counter(register),
            Self::Aarch64(_) => aarch64::is_program_counter(register),
        }
    }

    #[must_use]
    pub fn snapshot(
        registers: Option<&Self>,
        floating: Option<&FloatingRegisters>,
        revision: u64,
        context: ExecutionContext,
        target: TargetDescription,
        caller: Option<&RegisterFile>,
    ) -> RegisterSnapshot {
        match target.architecture {
            Architecture::X86_64 => x86_64::Registers::snapshot(
                registers.and_then(Self::as_x86_64),
                floating.and_then(FloatingRegisters::as_x86_64),
                revision,
                context,
                target,
                caller,
            ),
            Architecture::Aarch64 => aarch64::Registers::snapshot(
                registers.and_then(Self::as_aarch64),
                floating.and_then(FloatingRegisters::as_aarch64),
                revision,
                context,
                target,
                caller,
            ),
        }
    }
}

#[expect(
    clippy::large_enum_variant,
    reason = "x86-64 XSave + AArch64 NEON stay stack-allocated without heap churn"
)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FloatingRegisters {
    X86_64(x86_64::FloatingRegisters),
    Aarch64(aarch64::FloatingRegisters),
}

impl From<x86_64::FloatingRegisters> for FloatingRegisters {
    fn from(fp: x86_64::FloatingRegisters) -> Self {
        Self::X86_64(fp)
    }
}

impl From<aarch64::FloatingRegisters> for FloatingRegisters {
    fn from(fp: aarch64::FloatingRegisters) -> Self {
        Self::Aarch64(fp)
    }
}

impl FloatingRegisters {
    #[must_use]
    pub fn from_fxsave(bytes: &[u8; x86_64::FLOATING_REGISTERS_SIZE]) -> Self {
        Self::X86_64(x86_64::FloatingRegisters::from_fxsave(bytes))
    }

    #[must_use]
    pub fn from_xstate(bytes: &[u8]) -> Option<Self> {
        x86_64::FloatingRegisters::from_xstate(bytes).map(Self::X86_64)
    }

    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::X86_64(fp) => fp.as_bytes(),
            Self::Aarch64(_) => &[],
        }
    }

    #[must_use]
    pub const fn as_x86_64(&self) -> Option<&x86_64::FloatingRegisters> {
        match self {
            Self::X86_64(fp) => Some(fp),
            Self::Aarch64(_) => None,
        }
    }

    #[must_use]
    pub const fn as_aarch64(&self) -> Option<&aarch64::FloatingRegisters> {
        match self {
            Self::Aarch64(fp) => Some(fp),
            Self::X86_64(_) => None,
        }
    }

    #[must_use]
    pub const fn is_floating_register(arch: Architecture, dwarf: DwarfRegister) -> bool {
        match arch {
            Architecture::X86_64 => x86_64::is_floating_register(dwarf),
            Architecture::Aarch64 => aarch64::is_floating_register(dwarf),
        }
    }

    #[must_use]
    pub fn variable_register(&self, dwarf: DwarfRegister) -> Option<VariableRegister> {
        match self {
            Self::X86_64(fp) => x86_64::is_floating_register(dwarf)
                .then(|| x86_64::floating_variable_register(fp, dwarf)),
            Self::Aarch64(fp) => aarch64::floating_variable_register(fp, dwarf),
        }
    }
}

pub fn caller_variable_register(
    arch: Architecture,
    registers: &RegisterFile,
    dwarf: DwarfRegister,
) -> Result<VariableRegister, VariableRuntimeError> {
    match arch {
        Architecture::X86_64 => x86_64::caller_variable_register(registers, dwarf),
        Architecture::Aarch64 => aarch64::caller_variable_register(registers, dwarf),
    }
}

#[must_use]
pub const fn is_program_counter_for(arch: Architecture, register: RegisterId) -> bool {
    match arch {
        Architecture::X86_64 => x86_64::is_program_counter(register),
        Architecture::Aarch64 => aarch64::is_program_counter(register),
    }
}

/// Computes the caller's stack pointer right after a function returns when
/// stopped at the function's entry instruction.
#[must_use]
pub const fn stack_after_return(arch: Architecture, entry_stack: u64) -> u64 {
    match arch {
        Architecture::X86_64 => x86_64::stack_after_return(entry_stack),
        Architecture::Aarch64 => entry_stack,
    }
}

/// Convenience helper for converting a caller's raw bytes slice to `Arc<[u8]>`.
#[must_use]
pub fn copy_register_bytes(bytes: &[u8]) -> Arc<[u8]> {
    Arc::from(bytes)
}
