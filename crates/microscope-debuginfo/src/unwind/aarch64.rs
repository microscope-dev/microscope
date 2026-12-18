//! `aarch64` AAPCS64 and Go DWARF register numbers, plus Darwin `_sigtramp`
//! (`ucontext_t`) signal-frame register recovery.

use super::{DwarfRegister, MemoryReader, RegisterFile};
use microscope_core::VirtualAddress;

pub const X0: DwarfRegister = DwarfRegister(0);
pub const X1: DwarfRegister = DwarfRegister(1);
pub const X2: DwarfRegister = DwarfRegister(2);
pub const X3: DwarfRegister = DwarfRegister(3);
pub const X4: DwarfRegister = DwarfRegister(4);
pub const X5: DwarfRegister = DwarfRegister(5);
pub const X6: DwarfRegister = DwarfRegister(6);
pub const X7: DwarfRegister = DwarfRegister(7);
pub const X8: DwarfRegister = DwarfRegister(8);
pub const X16: DwarfRegister = DwarfRegister(16);
pub const X17: DwarfRegister = DwarfRegister(17);
pub const X18: DwarfRegister = DwarfRegister(18);
pub const X19: DwarfRegister = DwarfRegister(19);
pub const X20: DwarfRegister = DwarfRegister(20);
pub const X26: DwarfRegister = DwarfRegister(26);
pub const X28: DwarfRegister = DwarfRegister(28);
pub const FP: DwarfRegister = DwarfRegister(29);
pub const LR: DwarfRegister = DwarfRegister(30);
pub const SP: DwarfRegister = DwarfRegister(31);
pub const PC: DwarfRegister = DwarfRegister(32);

/// DWARF pseudo-register toggled by `DW_CFA_AARCH64_negate_ra_state`.
pub const RA_SIGN_STATE: DwarfRegister = DwarfRegister(34);

pub const PROGRAM_COUNTER: DwarfRegister = PC;

pub const STACK_POINTER: DwarfRegister = SP;

pub const FRAME_POINTER: DwarfRegister = FP;

pub const LINK_REGISTER: DwarfRegister = LR;

/// Go arm64 goroutine pointer register (`g`).
pub const GO_TASK_REGISTER: DwarfRegister = X28;

pub const ARGUMENTS: [DwarfRegister; 8] = [X0, X1, X2, X3, X4, X5, X6, X7];

/// AAPCS64 caller-saved registers: `x0..=x18`, `v0..=v7` (64..=71), `v16..=v31` (80..=95).
/// Note `x30` (LR) is omitted because leaf functions leave return address in `x30`.
pub const CALL_CLOBBERED_REGISTERS: [DwarfRegister; 43] = DwarfRegister::each([
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 64, 65, 66, 67, 68, 69, 70,
    71, 80, 81, 82, 83, 84, 85, 86, 87, 88, 89, 90, 91, 92, 93, 94, 95,
]);

/// AAPCS64 callee-saved general-purpose registers: `x19..=x29` and `x30` (LR).
pub const CALLEE_SAVED_REGISTERS: [DwarfRegister; 12] =
    DwarfRegister::each([19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30]);

/// Go arm64 clobbers all general registers except `SP` (31), `FP` (29), `LR` (30), and `g` (`x28`).
pub const GO_CALL_CLOBBERED_REGISTERS: [DwarfRegister; 60] = DwarfRegister::each([
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 64, 65, 66, 67, 68, 69, 70, 71, 72, 73, 74, 75, 76, 77, 78, 79, 80, 81, 82, 83, 84, 85,
    86, 87, 88, 89, 90, 91, 92, 93, 94, 95,
]);

/// `offsetof(ucontext_t, uc_mcontext)` on Darwin arm64.
pub const DARWIN_UCONTEXT_MCONTEXT_OFFSET: u64 = 48;

/// `offsetof(struct __darwin_mcontext64, __ss)` on Darwin arm64.
pub const DARWIN_MCONTEXT_THREAD_STATE_OFFSET: u64 = 16;

/// Number of consecutive 64-bit registers (`x0..=x28`, `fp`, `lr`, `sp`, `pc`)
/// at the start of `__darwin_arm_thread_state64`.
const DARWIN_THREAD_STATE_GPR_COUNT: u16 = 33;

/// Recovers the interrupted thread's `x0..=x28`, `fp`, `lr`, `sp`, and `pc`
/// from Darwin `_sigtramp`'s `ucontext_t *` held in callee-saved `x20`.
///
/// `_sigtramp` in `libsystem_platform.dylib` preserves `uc` in `x20`, where
/// `uc->uc_mcontext` (`*(u64 *)(uc + 48)`) points to `__darwin_mcontext64` and
/// `__ss` (`arm_thread_state64_t`) begins at `mcontext + 16`.
pub fn darwin_interrupted_registers(
    ucontext_pointer: u64,
    memory: &mut dyn MemoryReader,
) -> Result<RegisterFile, VirtualAddress> {
    let mcontext_ptr_addr = ucontext_pointer
        .checked_add(DARWIN_UCONTEXT_MCONTEXT_OFFSET)
        .map(VirtualAddress::new)
        .ok_or_else(|| VirtualAddress::new(ucontext_pointer))?;
    let mcontext = memory
        .read_u64(mcontext_ptr_addr)
        .filter(|&addr| addr != 0)
        .ok_or(mcontext_ptr_addr)?;
    let state_base = mcontext
        .checked_add(DARWIN_MCONTEXT_THREAD_STATE_OFFSET)
        .ok_or_else(|| VirtualAddress::new(mcontext))?;

    let mut registers = RegisterFile::new([]);
    for slot in 0..DARWIN_THREAD_STATE_GPR_COUNT {
        let address = state_base
            .checked_add(8 * u64::from(slot))
            .map(VirtualAddress::new)
            .ok_or_else(|| VirtualAddress::new(state_base))?;
        let value = memory.read_u64(address).ok_or(address)?;
        registers.set(DwarfRegister::new(slot), value);
    }

    Ok(registers)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    struct MapMemory(BTreeMap<u64, u64>);

    impl MemoryReader for MapMemory {
        fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
            self.0.get(&address.get()).copied()
        }
    }

    #[test]
    fn darwin_sigtramp_recovers_all_33_gprs_and_pc() {
        let uc = 0x1_0000_2000_u64;
        let mcontext = 0x1_0000_4000_u64;
        let mut mem = MapMemory(BTreeMap::new());
        mem.0.insert(uc + DARWIN_UCONTEXT_MCONTEXT_OFFSET, mcontext);
        for slot in 0..DARWIN_THREAD_STATE_GPR_COUNT {
            mem.0.insert(
                mcontext + DARWIN_MCONTEXT_THREAD_STATE_OFFSET + 8 * u64::from(slot),
                0xdead_0000 + u64::from(slot),
            );
        }

        let regs = darwin_interrupted_registers(uc, &mut mem).expect("recovers registers");
        assert_eq!(regs.get(X0), Some(0xdead_0000));
        assert_eq!(regs.get(FP), Some(0xdead_0000 + 29));
        assert_eq!(regs.get(LR), Some(0xdead_0000 + 30));
        assert_eq!(regs.get(SP), Some(0xdead_0000 + 31));
        assert_eq!(regs.get(PC), Some(0xdead_0000 + 32));
    }

    #[test]
    fn darwin_sigtramp_rejects_null_mcontext() {
        let uc = 0x1_0000_2000_u64;
        let mut mem = MapMemory(BTreeMap::new());
        mem.0.insert(uc + DARWIN_UCONTEXT_MCONTEXT_OFFSET, 0);
        let err = darwin_interrupted_registers(uc, &mut mem).unwrap_err();
        assert_eq!(
            err,
            VirtualAddress::new(uc + DARWIN_UCONTEXT_MCONTEXT_OFFSET)
        );
    }
}
