//! `AArch64` (`arm64`) register state, register snapshots, and hardware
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

/// Index of `pc` in the `AArch64` `RegisterSnapshot` descriptor table (`x0..=x28`, `fp`, `lr`, `sp`, `pc`).
pub const PROGRAM_COUNTER_ID: u32 = 32;

/// Number of hardware breakpoint register pairs (`__bvr`/`__bcr`) on Apple Silicon.
pub const HARDWARE_BREAKPOINT_SLOTS: usize = 6;

/// Number of hardware watchpoint register pairs (`__wvr`/`__wcr`) on Apple Silicon.
pub const HARDWARE_WATCHPOINT_SLOTS: usize = 4;

/// Maximum byte width covered by a single `ARMv8` byte-address-select watchpoint slot.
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

    /// On `AArch64`, `brk #0` traps with `pc` pointing directly at the trap instruction.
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
            let value = caller.map_or_else(
                || {
                    registers.and_then(|r| match number {
                        0..=28 => r.x.get(usize::from(number)).copied(),
                        29 => Some(r.fp),
                        30 => Some(r.lr),
                        31 => Some(r.sp),
                        32 => Some(r.pc),
                        _ => None,
                    })
                },
                |file| file.get(dwarf),
            );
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

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FloatingRegisters {
    pub v: [[u8; 16]; 32],
    pub fpsr: u32,
    pub fpcr: u32,
}

#[must_use]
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

/// `ARMv8` hardware breakpoint control register (`DBGBCR_EL1`) encoding for EL0
/// instruction-address match (E=1, PMC=0b10 for EL0, BAS=0b1111 for 4-byte A64).
#[must_use]
pub const fn encode_bcr_enabled() -> u64 {
    // E (bit 0) = 1, PMC (bits 2:1) = 0b10 (EL0), BAS (bits 8:5) = 0b1111
    1 | (0b10 << 1) | (0b1111 << 5)
}

/// `ARMv8` hardware watchpoint address and control register (`DBGWVR`/`DBGWCR`)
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

/// Evaluates an `AArch64` 4-bit condition code (`cond & 0xf`) against the NZCV
/// flags in `cpsr` (bits 31..=28: N=31, Z=30, C=29, V=28).
#[must_use]
pub const fn cond_holds(cond: u8, cpsr: u32) -> bool {
    let n = (cpsr >> 31) & 1 != 0;
    let z = (cpsr >> 30) & 1 != 0;
    let c = (cpsr >> 29) & 1 != 0;
    let v = (cpsr >> 28) & 1 != 0;
    let base = match (cond >> 1) & 0x7 {
        0b000 => z,
        0b001 => c,
        0b010 => n,
        0b011 => v,
        0b100 => c && !z,
        0b101 => n == v,
        0b110 => (n == v) && !z,
        _ => true,
    };
    if (cond & 1) == 1 && (cond & 0xe) != 0xe {
        !base
    } else {
        base
    }
}

/// Scans an `AArch64` instruction window starting at `pc` to detect an
/// exclusive-monitor atomic sequence (`ldxr`/`ldaxr`/`ldxp` .. `stxr`/`stlxr`/`stxp`).
///
/// Hardware single-stepping (`MDSCR_EL1.SS`) clears the CPU's exclusive
/// monitor on every debug exception, causing `stxr` retry loops to livelock.
/// When `words[0]` is a `LoadExclusive`, this returns the address of the first
/// instruction after the matching `StoreExclusive` (and after its trailing
/// retry branch `cbnz`/`b.ne` back to `pc`, if present) so the caller can
/// step over the atomic block with a temporary breakpoint instead.
#[must_use]
pub fn find_exclusive_sequence_end(pc: u64, words: &[u32]) -> Option<u64> {
    use microscope_debuginfo::aarch64::Insn;

    let first = *words.first()?;
    if !matches!(Insn::decode(first), Insn::LoadExclusive { .. }) {
        return None;
    }

    let limit = words.len().min(32);
    for (idx, &word) in words.iter().enumerate().take(limit).skip(1) {
        let insn = Insn::decode(word);
        match insn {
            Insn::StoreExclusive { .. } => {
                let mut end_idx = idx + 1;
                // Skip a trailing backward retry branch (`cbnz ws, ldxr` or `b.ne ldxr`)
                // so a temporary breakpoint lands cleanly outside the LL/SC loop.
                if let Some(&next_word) = words.get(end_idx) {
                    let branch_pc = pc.wrapping_add((end_idx as u64) * 4);
                    let backward_to_loop = match Insn::decode(next_word) {
                        Insn::Cbnz { offset, .. }
                        | Insn::Cbz { offset, .. }
                        | Insn::BCond { offset, .. } => {
                            let target = branch_pc.wrapping_add_signed(offset);
                            target >= pc && target <= branch_pc
                        }
                        _ => false,
                    };
                    if backward_to_loop {
                        end_idx += 1;
                    }
                }
                return Some(pc.wrapping_add((end_idx as u64) * 4));
            }
            Insn::ClearExclusive
            | Insn::Ret { .. }
            | Insn::Retaa
            | Insn::Retab
            | Insn::B { .. }
            | Insn::Bl { .. }
            | Insn::Br { .. }
            | Insn::Blr { .. }
            | Insn::Svc { .. } => return None,
            _ => {}
        }
    }
    None
}

/// Computes the temporary-breakpoint step-over address when a pre-access
/// `ARM64` hardware watchpoint traps at `pc` inside an exclusive-monitor
/// (`ldxr`/`ldaxr`/`ldxp` .. `stxr`/`stlxr`/`stxp`) atomic sequence.
///
/// A write watchpoint traps at `StoreExclusive` (whose debug exception clears
/// the CPU's exclusive monitor so single-stepping `stxr` would fail and loop
/// forever), whereas a read/read-write watchpoint traps at `LoadExclusive`.
#[must_use]
pub fn find_watchpoint_exclusive_end(pc: u64, words: &[u32]) -> Option<u64> {
    use microscope_debuginfo::aarch64::Insn;

    let first = *words.first()?;
    match Insn::decode(first) {
        Insn::LoadExclusive { .. } => find_exclusive_sequence_end(pc, words),
        Insn::StoreExclusive { .. } => {
            let mut end_idx = 1_usize;
            if let Some(&next_word) = words.get(1) {
                let backward = matches!(
                    Insn::decode(next_word),
                    Insn::Cbnz { offset, .. }
                        | Insn::Cbz { offset, .. }
                        | Insn::BCond { offset, .. }
                        if offset < 0
                );
                if backward {
                    end_idx = 2;
                }
            }
            Some(pc.wrapping_add((end_idx as u64) * 4))
        }
        _ => None,
    }
}

/// Emulates simple `AArch64` instructions used in syscall stubs and trap
/// handlers (`movz`, `movn`, `b`, `b.cond`, `ret`, `nop`) directly on `regs`.
///
/// Returns `true` if `insn` was emulated and `regs.pc` updated.
pub fn emulate_simple_insn(
    insn: microscope_debuginfo::aarch64::Insn,
    regs: &mut Registers,
) -> bool {
    use microscope_debuginfo::aarch64::Insn;

    match insn {
        Insn::Nop => {
            regs.pc = regs.pc.wrapping_add(4);
            true
        }
        Insn::Movz { sf, rd, imm, shift } => {
            let mut val = u64::from(imm) << shift;
            if !sf {
                val &= 0xffff_ffff;
            }
            if let Some(slot) = regs.x.get_mut(usize::from(rd)) {
                *slot = val;
            }
            regs.pc = regs.pc.wrapping_add(4);
            true
        }
        Insn::Movn { sf, rd, imm, shift } => {
            let mut val = !(u64::from(imm) << shift);
            if !sf {
                val &= 0xffff_ffff;
            }
            if let Some(slot) = regs.x.get_mut(usize::from(rd)) {
                *slot = val;
            }
            regs.pc = regs.pc.wrapping_add(4);
            true
        }
        Insn::B { offset } => {
            regs.pc = regs.pc.wrapping_add_signed(offset);
            true
        }
        Insn::BCond { cond, offset } => {
            if cond_holds(cond, regs.cpsr) {
                regs.pc = regs.pc.wrapping_add_signed(offset);
            } else {
                regs.pc = regs.pc.wrapping_add(4);
            }
            true
        }
        Insn::Ret { rn } => {
            let target = match rn {
                0..=28 => regs.x.get(usize::from(rn)).copied().unwrap_or(0),
                29 => regs.fp,
                30 => regs.lr,
                _ => 0,
            };
            regs.pc = target;
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cond_holds_matches_all_16_arm64_condition_codes() {
        let cpsr = |n: bool, z: bool, c: bool, v: bool| -> u32 {
            (u32::from(n) << 31)
                | (u32::from(z) << 30)
                | (u32::from(c) << 29)
                | (u32::from(v) << 28)
        };
        for bits in 0_u8..16 {
            let (n, z, c, v) = (
                (bits & 8) != 0,
                (bits & 4) != 0,
                (bits & 2) != 0,
                (bits & 1) != 0,
            );
            let flags = cpsr(n, z, c, v);
            assert_eq!(cond_holds(0x0, flags), z); // EQ
            assert_eq!(cond_holds(0x1, flags), !z); // NE
            assert_eq!(cond_holds(0x2, flags), c); // CS / HS
            assert_eq!(cond_holds(0x3, flags), !c); // CC / LO
            assert_eq!(cond_holds(0x4, flags), n); // MI
            assert_eq!(cond_holds(0x5, flags), !n); // PL
            assert_eq!(cond_holds(0x6, flags), v); // VS
            assert_eq!(cond_holds(0x7, flags), !v); // VC
            assert_eq!(cond_holds(0x8, flags), c && !z); // HI
            assert_eq!(cond_holds(0x9, flags), !c || z); // LS
            assert_eq!(cond_holds(0xa, flags), n == v); // GE
            assert_eq!(cond_holds(0xb, flags), n != v); // LT
            assert_eq!(cond_holds(0xc, flags), !z && (n == v)); // GT
            assert_eq!(cond_holds(0xd, flags), z || (n != v)); // LE
            assert!(cond_holds(0xe, flags)); // AL
            assert!(cond_holds(0xf, flags)); // NV/AL
        }
    }

    #[test]
    fn exclusive_sequence_scan_steps_past_ldxr_stxr_retry_loop() {
        // ldxr x8, [x0]; add x8, x8, #1; stxr w9, x8, [x0]; cbnz w9, #-12; ret
        let words = [
            0xc85f_7c08_u32, // ldxr x8, [x0]
            0x9100_0508_u32, // add x8, x8, #1
            0xc809_7c08_u32, // stxr w9, x8, [x0]
            0x35ff_ffa9_u32, // cbnz w9, #-12
            0xd65f_03c0_u32, // ret
        ];
        assert_eq!(find_exclusive_sequence_end(0x1000, &words), Some(0x1010));
        assert_eq!(find_watchpoint_exclusive_end(0x1000, &words), Some(0x1010));
        // Write watchpoint trapping directly at `stxr` (0x1008) steps past `cbnz` to 0x1010.
        assert_eq!(
            find_watchpoint_exclusive_end(0x1008, &words[2..]),
            Some(0x1010)
        );
        // Non-exclusive instruction returns None.
        assert_eq!(find_exclusive_sequence_end(0x1000, &words[1..]), None);
        assert_eq!(find_watchpoint_exclusive_end(0x1000, &words[1..]), None);
    }

    #[test]
    fn emulate_simple_insn_handles_syscall_stub_ops() {
        use microscope_debuginfo::aarch64::Insn;
        let mut regs = Registers {
            pc: 0x1000,
            lr: 0x2000,
            cpsr: 1 << 29, // C = 1 (BSD syscall error carry)
            ..Registers::default()
        };
        assert!(emulate_simple_insn(
            Insn::Movz {
                sf: true,
                rd: 16,
                imm: 5,
                shift: 0,
            },
            &mut regs
        ));
        assert_eq!(regs.x[16], 5);
        assert_eq!(regs.pc, 0x1004);

        // b.cc +16 when C=1 -> not taken -> pc += 4
        assert!(emulate_simple_insn(
            Insn::BCond {
                cond: 0x3,
                offset: 16
            },
            &mut regs
        ));
        assert_eq!(regs.pc, 0x1008);

        // b.cs +16 when C=1 -> taken -> pc += 16
        assert!(emulate_simple_insn(
            Insn::BCond {
                cond: 0x2,
                offset: 16
            },
            &mut regs
        ));
        assert_eq!(regs.pc, 0x1018);

        assert!(emulate_simple_insn(Insn::Ret { rn: 30 }, &mut regs));
        assert_eq!(regs.pc, 0x2000);
    }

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
