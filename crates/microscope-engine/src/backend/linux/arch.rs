//! Linux `x86_64` bridge between `nix::libc::user_regs_struct` and the
//! platform-neutral [`crate::arch`] register types.

use nix::libc;

pub use crate::arch::x86_64::{
    AUDIT_ARCH_X86_64, BREAKPOINT_OPCODE, ELF_MACHINE, FLOATING_REGISTERS_SIZE,
    GENERAL_REGISTER_COUNT, NATIVE_AUDIT_ARCH, PROGRAM_COUNTER, PRSTATUS_SIZE, SYSCALL_INSTRUCTION,
    XSTATE_MAX_SIZE, is_program_counter,
};
pub use crate::arch::{FloatingRegisters, Registers};

pub const fn registers_from_native(native: libc::user_regs_struct) -> Registers {
    Registers::X86_64(crate::arch::x86_64::Registers::from_raw(
        crate::arch::x86_64::UserRegs {
            r15: native.r15,
            r14: native.r14,
            r13: native.r13,
            r12: native.r12,
            rbp: native.rbp,
            rbx: native.rbx,
            r11: native.r11,
            r10: native.r10,
            r9: native.r9,
            r8: native.r8,
            rax: native.rax,
            rcx: native.rcx,
            rdx: native.rdx,
            rsi: native.rsi,
            rdi: native.rdi,
            orig_rax: native.orig_rax,
            rip: native.rip,
            cs: native.cs,
            eflags: native.eflags,
            rsp: native.rsp,
            ss: native.ss,
            fs_base: native.fs_base,
            gs_base: native.gs_base,
            ds: native.ds,
            es: native.es,
            fs: native.fs,
            gs: native.gs,
        },
    ))
}

pub fn registers_to_native(registers: &Registers) -> Option<libc::user_regs_struct> {
    let raw = registers.as_x86_64()?.raw();
    Some(libc::user_regs_struct {
        r15: raw.r15,
        r14: raw.r14,
        r13: raw.r13,
        r12: raw.r12,
        rbp: raw.rbp,
        rbx: raw.rbx,
        r11: raw.r11,
        r10: raw.r10,
        r9: raw.r9,
        r8: raw.r8,
        rax: raw.rax,
        rcx: raw.rcx,
        rdx: raw.rdx,
        rsi: raw.rsi,
        rdi: raw.rdi,
        orig_rax: raw.orig_rax,
        rip: raw.rip,
        cs: raw.cs,
        eflags: raw.eflags,
        rsp: raw.rsp,
        ss: raw.ss,
        fs_base: raw.fs_base,
        gs_base: raw.gs_base,
        ds: raw.ds,
        es: raw.es,
        fs: raw.fs,
        gs: raw.gs,
    })
}

pub fn caller_variable_register(
    registers: &crate::unwind::RegisterFile,
    dwarf: crate::unwind::DwarfRegister,
) -> Result<crate::debug_info::VariableRegister, crate::debug_info::VariableRuntimeError> {
    crate::arch::x86_64::caller_variable_register(registers, dwarf)
}

pub fn floating_variable_register(
    registers: &FloatingRegisters,
    dwarf: crate::unwind::DwarfRegister,
) -> crate::debug_info::VariableRegister {
    match registers {
        FloatingRegisters::X86_64(fp) => crate::arch::x86_64::floating_variable_register(fp, dwarf),
        FloatingRegisters::Aarch64(fp) => {
            crate::arch::aarch64::floating_variable_register(fp, dwarf).unwrap_or_else(|| {
                crate::debug_info::VariableRegister {
                    descriptor: crate::RegisterDescriptor {
                        id: crate::RegisterId::new(u32::from(dwarf.number())),
                        name: format!("r{}", dwarf.number()).into(),
                        bits: 64,
                        role: None,
                    },
                    bytes: std::sync::Arc::from([0_u8; 8]),
                }
            })
        }
    }
}

pub const fn is_floating_register(dwarf: crate::unwind::DwarfRegister) -> bool {
    crate::arch::x86_64::is_floating_register(dwarf)
}

pub const fn stack_after_return(entry_stack: u64) -> u64 {
    crate::arch::x86_64::stack_after_return(entry_stack)
}
