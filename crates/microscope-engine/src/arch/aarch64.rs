//! AArch64 (`arm64`) register state, register snapshots, and hardware
//! breakpoint/watchpoint (`DBGBCR`/`DBGWCR`) register encoders.

use std::sync::Arc;

use crate::debug_info::{VariableRegister, VariableRuntimeError};
use crate::unwind::{DwarfRegister, RegisterFile};
use crate::{
    ExecutionContext, RegisterDescriptor, RegisterId, RegisterRole, RegisterSnapshot,
    RegisterValue, TargetDescription, UnsupportedVariableFeature, VariableUnavailableReason,
    VirtualAddress,
};

use super::PendingReturn;

/// `brk #0` instruction encoding (`0xd420_0000`, little-endian).
pub const BREAKPOINT_OPCODE: u32 = 0xd420_0000;
pub const BREAKPOINT_OPCODE_BYTES: [u8; 4] = BREAKPOINT_OPCODE.to_le_bytes();

/// `svc #0x80` Darwin syscall instruction encoding (`0xd400_1001`, little-endian).
pub const DARWIN_SVC_OPCODE: u32 = 0xd400_1001;

/// Index of `pc` in the AArch64 `RegisterSnapshot` descriptor table (`x0..=x28`, `fp`, `lr`, `sp`, `pc`).
pub const PROGRAM_COUNTER_ID: u32 = 32;

/// Number of hardware breakpoint register pairs (`__bvr`/`__bcr`) on Apple Silicon.
pub const HARDWARE_BREAKPOINT_SLOTS: usize = 6;

/// Number of hardware watchpoint register pairs (`__wvr`/`__wcr`) on Apple Silicon.
pub const HARDWARE_WATCHPOINT_SLOTS: usize = 4;

/// Maximum byte width covered by a single ARMv8 byte-address-select watchpoint slot.
pub const MAX_WATCHPOINT_SLOT_BYTES: u64 = 8;

/// Bit 0 (`SS`) of `MDSCR_EL1` enables single-step exception after one instruction.
pub const MDSCR_EL1_SS: u64 = 1;

#[must_use]
pub const fn is_program_counter(register: RegisterId) -> bool {
    register.get() == PROGRAM_COUNTER_ID
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct Registers {
    pub x: [u64; 29],
    pub fp: u64,
    pub lr: u64,
    pub sp: u64,
    pub pc: u64,
    pub cpsr: u32,
    pub tpidrro: u64,
}

impl std::fmt::Debug for Registers {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Aarch64Registers")
            .field("pc", &format_args!("{:#x}", self.pc))
            .field("sp", &format_args!("{:#x}", self.sp))
            .field("lr", &format_args!("{:#x}", self.lr))
            .finish_non_exhaustive()
    }
}

impl Registers {
    #[must_use]
    pub const fn program_counter(&self) -> VirtualAddress {
        VirtualAddress::new(self.pc)
    }

    pub const fn set_program_counter(&mut self, address: VirtualAddress) {
        self.pc = address.get();
    }

    #[must_use]
    pub const fn stack_pointer(&self) -> u64 {
        self.sp
    }

    #[cfg(test)]
    pub const fn set_stack_pointer(&mut self, value: u64) {
        self.sp = value;
    }

    #[must_use]
    pub const fn frame_pointer(&self) -> u64 {
        self.fp
    }

    #[must_use]
    pub const fn link_register(&self) -> u64 {
        self.lr
    }

    #[must_use]
    pub const fn thread_pointer(&self) -> u64 {
        self.tpidrro
    }

    pub const fn set_thread_pointer(&mut self, value: u64) {
        self.tpidrro = value;
    }

    #[must_use]
    pub const fn arguments(&self) -> [u64; 6] {
        [
            self.x[0], self.x[1], self.x[2], self.x[3], self.x[4], self.x[5],
        ]
    }

    pub const fn set_first_argument(&mut self, value: u64) {
        self.x[0] = value;
    }

    #[must_use]
    pub const fn return_value(&self) -> u64 {
        self.x[0]
    }

    /// On AArch64, `brk #0` traps with `pc` pointing directly at the trap instruction.
    #[must_use]
    pub const fn breakpoint_address(&self) -> Option<VirtualAddress> {
        Some(VirtualAddress::new(self.pc))
    }

    #[must_use]
    pub const fn pending_return(&self) -> PendingReturn {
        PendingReturn {
            returns_to: VirtualAddress::new(self.lr),
            stack: self.sp,
        }
    }

    pub const fn return_now(&mut self, pending: PendingReturn, value: u64) {
        self.x[0] = value;
        self.pc = pending.returns_to.get();
        self.sp = pending.stack;
    }

    #[must_use]
    pub fn register_file(&self) -> RegisterFile {
        let mut entries = [(DwarfRegister::new(0), 0_u64); 33];
        for (i, slot) in entries.iter_mut().enumerate().take(29) {
            #[expect(clippy::cast_possible_truncation, reason = "i < 29")]
            let reg = DwarfRegister::new(i as u16);
            if let Some(&val) = self.x.get(i) {
                *slot = (reg, val);
            }
        }
        entries[29] = (DwarfRegister::new(29), self.fp);
        entries[30] = (DwarfRegister::new(30), self.lr);
        entries[31] = (DwarfRegister::new(31), self.sp);
        entries[32] = (DwarfRegister::new(32), self.pc);
        RegisterFile::new(entries)
    }

    #[must_use]
    pub fn variable_register(&self, dwarf: DwarfRegister) -> Option<VariableRegister> {
        let number = dwarf.number();
        let value = match number {
            0..=28 => *self.x.get(usize::from(number))?,
            29 => self.fp,
            30 => self.lr,
            31 => self.sp,
            32 => self.pc,
            _ => return None,
        };
        Some(VariableRegister {
            descriptor: general_descriptor(number)?,
            bytes: Arc::from(value.to_le_bytes()),
        })
    }

    pub const fn slot(&mut self, register: RegisterId) -> Option<&mut u64> {
        let id = register.get();
        Some(match id {
            0 => &mut self.x[0],
            1 => &mut self.x[1],
            2 => &mut self.x[2],
            3 => &mut self.x[3],
            4 => &mut self.x[4],
            5 => &mut self.x[5],
            6 => &mut self.x[6],
            7 => &mut self.x[7],
            8 => &mut self.x[8],
            9 => &mut self.x[9],
            10 => &mut self.x[10],
            11 => &mut self.x[11],
            12 => &mut self.x[12],
            13 => &mut self.x[13],
            14 => &mut self.x[14],
            15 => &mut self.x[15],
            16 => &mut self.x[16],
            17 => &mut self.x[17],
            18 => &mut self.x[18],
            19 => &mut self.x[19],
            20 => &mut self.x[20],
            21 => &mut self.x[21],
            22 => &mut self.x[22],
            23 => &mut self.x[23],
            24 => &mut self.x[24],
            25 => &mut self.x[25],
            26 => &mut self.x[26],
            27 => &mut self.x[27],
            28 => &mut self.x[28],
            29 => &mut self.fp,
            30 => &mut self.lr,
            31 => &mut self.sp,
            32 => &mut self.pc,
            _ => return None,
        })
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
        let mut out = Vec::with_capacity(69);

        for number in 0_u16..33 {
            let Some(descriptor) = general_descriptor(number) else {
                continue;
            };
            let dwarf = DwarfRegister::new(number);
            let value = match caller {
                Some(file) => file.get(dwarf),
                None => registers.and_then(|r| match number {
                    0..=28 => r.x.get(usize::from(number)).copied(),
                    29 => Some(r.fp),
                    30 => Some(r.lr),
                    31 => Some(r.sp),
                    32 => Some(r.pc),
                    _ => None,
                }),
            };
            out.push(RegisterValue {
                register: descriptor,
                bytes: value.map(|v| Arc::from(v.to_le_bytes())),
            });
        }

        out.push(RegisterValue {
            register: RegisterDescriptor {
                id: RegisterId::new(33),
                name: Arc::from("cpsr"),
                bits: 32,
                role: None,
            },
            bytes: registers
                .filter(|_| caller.is_none())
                .map(|r| Arc::from(r.cpsr.to_le_bytes())),
        });

        out.push(RegisterValue {
            register: RegisterDescriptor {
                id: RegisterId::new(34),
                name: Arc::from("tpidrro"),
                bits: 64,
                role: None,
            },
            bytes: registers.map(|r| Arc::from(r.tpidrro.to_le_bytes())),
        });

        if let Some(fp) = floating.filter(|_| caller.is_none()) {
            for (index, bytes) in fp.v.iter().enumerate() {
                #[expect(clippy::cast_possible_truncation, reason = "index < 32")]
                let id = RegisterId::new(35 + index as u32);
                out.push(RegisterValue {
                    register: RegisterDescriptor {
                        id,
                        name: Arc::from(format!("v{index}")),
                        bits: 128,
                        role: None,
                    },
                    bytes: Some(Arc::from(bytes.as_slice())),
                });
            }
            out.push(RegisterValue {
                register: RegisterDescriptor {
                    id: RegisterId::new(67),
                    name: Arc::from("fpsr"),
                    bits: 32,
                    role: None,
                },
                bytes: Some(Arc::from(fp.fpsr.to_le_bytes())),
            });
            out.push(RegisterValue {
                register: RegisterDescriptor {
                    id: RegisterId::new(68),
                    name: Arc::from("fpcr"),
                    bits: 32,
                    role: None,
                },
                bytes: Some(Arc::from(fp.fpcr.to_le_bytes())),
            });
        }

        RegisterSnapshot {
            revision,
            context,
            target,
            registers: out.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FloatingRegisters {
    pub v: [[u8; 16]; 32],
    pub fpsr: u32,
    pub fpcr: u32,
}

impl Default for FloatingRegisters {
    fn default() -> Self {
        Self {
            v: [[0; 16]; 32],
            fpsr: 0,
            fpcr: 0,
        }
    }
}

pub const fn is_floating_register(dwarf: DwarfRegister) -> bool {
    matches!(dwarf.number(), 64..=95)
}

#[must_use]
pub fn floating_variable_register(
    registers: &FloatingRegisters,
    dwarf: DwarfRegister,
) -> Option<VariableRegister> {
    let index = dwarf.number().checked_sub(64)?;
    let bytes = registers.v.get(usize::from(index))?;
    Some(VariableRegister {
        descriptor: RegisterDescriptor {
            id: RegisterId::new(35 + u32::from(index)),
            name: Arc::from(format!("v{index}")),
            bits: 128,
            role: None,
        },
        bytes: Arc::from(bytes.as_slice()),
    })
}

pub fn caller_variable_register(
    registers: &RegisterFile,
    dwarf: DwarfRegister,
) -> Result<VariableRegister, VariableRuntimeError> {
    if let Some(descriptor) = general_descriptor(dwarf.number()) {
        return match registers.get(dwarf) {
            Some(value) => Ok(VariableRegister {
                descriptor,
                bytes: Arc::from(value.to_le_bytes()),
            }),
            None => Err(VariableUnavailableReason::RegisterNotSaved(descriptor.name).into()),
        };
    }

    let number = dwarf.number();
    if (64..=95).contains(&number) {
        return Err(VariableUnavailableReason::RegisterNotSaved(
            format!("v{}", number - 64).into(),
        )
        .into());
    }

    Err(VariableUnavailableReason::Unsupported(UnsupportedVariableFeature::RegisterClass).into())
}

fn general_descriptor(number: u16) -> Option<RegisterDescriptor> {
    let (name, role): (Arc<str>, Option<RegisterRole>) = match number {
        0..=28 => (Arc::from(format!("x{number}")), None),
        29 => (Arc::from("fp"), Some(RegisterRole::FramePointer)),
        30 => (Arc::from("lr"), None),
        31 => (Arc::from("sp"), Some(RegisterRole::StackPointer)),
        32 => (Arc::from("pc"), Some(RegisterRole::ProgramCounter)),
        _ => return None,
    };

    Some(RegisterDescriptor {
        id: RegisterId::new(u32::from(number)),
        name,
        bits: 64,
        role,
    })
}

/// ARMv8 hardware breakpoint control register (`DBGBCR_EL1`) encoding for EL0
/// instruction-address match (E=1, PMC=0b10 for EL0, BAS=0b1111 for 4-byte A64).
#[must_use]
pub const fn encode_bcr_enabled() -> u64 {
    // E (bit 0) = 1, PMC (bits 2:1) = 0b10 (EL0), BAS (bits 8:5) = 0b1111
    1 | (0b10 << 1) | (0b1111 << 5)
}

/// ARMv8 hardware watchpoint address and control register (`DBGWVR`/`DBGWCR`)
/// encoding for an aligned 1..=8 byte watchpoint at `address` with `length` bytes.
///
/// Returns `None` if `length == 0`, `length > 8`, or the range crosses an 8-byte
/// doubleword boundary.
#[must_use]
pub const fn encode_watchpoint(
    address: u64,
    length: u64,
    read: bool,
    write: bool,
) -> Option<(u64, u64)> {
    if length == 0 || length > MAX_WATCHPOINT_SLOT_BYTES || (!read && !write) {
        return None;
    }
    let aligned = address & !7;
    let byte_offset = address & 7;
    if byte_offset + length > 8 {
        return None;
    }
    let bas: u64 = (((1_u64 << length) - 1) << byte_offset) & 0xff;
    let lsc: u64 = ((read as u64) | ((write as u64) << 1)) << 3;
    // E (bit 0) = 1, PAC (bits 2:1) = 0b10 (EL0), LSC (bits 4:3), BAS (bits 12:5)
    let wcr = 1 | (0b10 << 1) | lsc | (bas << 5);
    Some((aligned, wcr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchpoint_encoder_packs_bas_and_lsc() {
        // 4-byte write watchpoint at offset 4 inside an 8-byte word.
        let (wvr, wcr) = encode_watchpoint(0x1000_0004, 4, false, true).expect("valid");
        assert_eq!(wvr, 0x1000_0000);
        // E=1, PAC=0b10, LSC=0b10 (write), BAS=0xf0
        assert_eq!(wcr, 1 | (0b10 << 1) | (0b10 << 3) | (0xf0 << 5));

        // Crossing an 8-byte boundary is rejected.
        assert!(encode_watchpoint(0x1000_0006, 4, true, true).is_none());
        assert!(encode_watchpoint(0x1000_0000, 0, true, false).is_none());
        assert!(encode_watchpoint(0x1000_0000, 4, false, false).is_none());
    }

    #[test]
    fn register_file_and_snapshot_cover_all_arm64_gprs_and_neon() {
        let mut regs = Registers::default();
        regs.x[0] = 0x1111;
        regs.x[28] = 0x2828;
        regs.fp = 0x2929;
        regs.lr = 0x3030;
        regs.sp = 0x3131;
        regs.pc = 0x3232;
        regs.cpsr = 0x6000_0000;
        regs.tpidrro = 0x1_0000_8000;

        let file = regs.register_file();
        assert_eq!(file.get(DwarfRegister::new(0)), Some(0x1111));
        assert_eq!(file.get(DwarfRegister::new(28)), Some(0x2828));
        assert_eq!(file.get(DwarfRegister::new(29)), Some(0x2929));
        assert_eq!(file.get(DwarfRegister::new(30)), Some(0x3030));
        assert_eq!(file.get(DwarfRegister::new(31)), Some(0x3131));
        assert_eq!(file.get(DwarfRegister::new(32)), Some(0x3232));

        let mut fp = FloatingRegisters::default();
        fp.v[0] = [0xaa; 16];
        let snap = Registers::snapshot(
            Some(&regs),
            Some(&fp),
            1,
            ExecutionContext::Thread(crate::ThreadId::new(1)),
            TargetDescription::AARCH64_MACOS,
            None,
        );
        assert_eq!(snap.registers.len(), 69);
        assert!(
            snap.registers.iter().any(
                |r| r.register.name.as_ref() == "v0" && r.bytes.as_deref() == Some(&[0xaa; 16])
            )
        );
    }
}
