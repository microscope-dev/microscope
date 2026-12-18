//! Zero-allocation `AArch64` (`A64`) fixed-width instruction decoder.
//!
//! Shared across disassembly, compact-unwind prologue/epilogue analysis,
//! exclusive atomic step-over, syscall stub inspection, and profiler call-site
//! scanning.

/// Addressing mode for `AArch64` load/store pair (`STP`/`LDP`) instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairIndex {
    /// `[Xn, #imm]!` — updates `Xn` before memory access.
    PreIndex,
    /// `[Xn], #imm` — updates `Xn` after memory access.
    PostIndex,
    /// `[Xn, #imm]` — does not modify `Xn`.
    SignedOffset,
}

/// Addressing mode for single-register `AArch64` load/store immediate instructions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemIndex {
    /// `[Xn, #uimm]` (scaled 12-bit unsigned offset).
    UnsignedOffset,
    /// `[Xn, #simm9]!` (signed 9-bit pre-indexed).
    PreIndex,
    /// `[Xn], #simm9` (signed 9-bit post-indexed).
    PostIndex,
    /// `[Xn, #simm9]` (unscaled `LDUR`/`STUR`).
    Unscaled,
}

/// Decoded `AArch64` instruction classification (zero heap allocations).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Insn {
    // Branches & calls
    B {
        offset: i64,
    },
    Bl {
        offset: i64,
    },
    BCond {
        cond: u8,
        offset: i64,
    },
    Cbz {
        sf: bool,
        rt: u8,
        offset: i64,
    },
    Cbnz {
        sf: bool,
        rt: u8,
        offset: i64,
    },
    Tbz {
        rt: u8,
        bit: u8,
        offset: i64,
    },
    Tbnz {
        rt: u8,
        bit: u8,
        offset: i64,
    },
    Br {
        rn: u8,
    },
    Blr {
        rn: u8,
    },
    Ret {
        rn: u8,
    },
    Retaa,
    Retab,
    /// `BRAA Xn, Xm` (`rm = Some(m)`) or `BRAAZ Xn` (`rm = None`).
    Braa {
        rn: u8,
        rm: Option<u8>,
    },
    /// `BRAB Xn, Xm` (`rm = Some(m)`) or `BRABZ Xn` (`rm = None`).
    Brab {
        rn: u8,
        rm: Option<u8>,
    },
    /// `BLRAA Xn, Xm` (`rm = Some(m)`) or `BLRAAZ Xn` (`rm = None`).
    Blraa {
        rn: u8,
        rm: Option<u8>,
    },
    /// `BLRAB Xn, Xm` (`rm = Some(m)`) or `BLRABZ Xn` (`rm = None`).
    Blrab {
        rn: u8,
        rm: Option<u8>,
    },

    // Traps & syscalls
    Brk {
        imm: u16,
    },
    Svc {
        imm: u16,
    },

    // Hints & PAC
    Nop,
    Paciasp,
    Pacibsp,
    Autiasp,
    Autibsp,
    Bti,

    // Address & immediates
    Adr {
        rd: u8,
        offset: i64,
    },
    Adrp {
        rd: u8,
        offset: i64,
    },
    Movz {
        sf: bool,
        rd: u8,
        imm: u16,
        shift: u8,
    },
    Movn {
        sf: bool,
        rd: u8,
        imm: u16,
        shift: u8,
    },
    Movk {
        sf: bool,
        rd: u8,
        imm: u16,
        shift: u8,
    },
    AddImm {
        sf: bool,
        rd: u8,
        rn: u8,
        imm: u32,
    },
    SubImm {
        sf: bool,
        rd: u8,
        rn: u8,
        imm: u32,
    },
    /// Register-to-register move: `ORR Xd/Wd, XZR/WZR, Xm/Wm` or
    /// `ADD Xd/Wd, SP/WSP, #0` / `ADD SP/WSP, Xn/Wn, #0`.
    MovReg {
        sf: bool,
        rd: u8,
        rm: u8,
    },

    // Stack / prologue / epilogue / loads / stores
    Stp {
        sf: bool,
        rt: u8,
        rt2: u8,
        rn: u8,
        offset: i64,
        mode: PairIndex,
    },
    Ldp {
        sf: bool,
        rt: u8,
        rt2: u8,
        rn: u8,
        offset: i64,
        mode: PairIndex,
    },
    /// SIMD/FP pair store (`STP St/Dt/Qt, ...`), used for callee-saved `d8..=d15`.
    StpFp {
        size: u8,
        rt: u8,
        rt2: u8,
        rn: u8,
        offset: i64,
        mode: PairIndex,
    },
    /// SIMD/FP pair load (`LDP St/Dt/Qt, ...`), used for callee-saved `d8..=d15`.
    LdpFp {
        size: u8,
        rt: u8,
        rt2: u8,
        rn: u8,
        offset: i64,
        mode: PairIndex,
    },
    LdrImm {
        size: u8,
        rt: u8,
        rn: u8,
        offset: i64,
        mode: MemIndex,
    },
    StrImm {
        size: u8,
        rt: u8,
        rn: u8,
        offset: i64,
        mode: MemIndex,
    },
    LdrLit {
        size: u8,
        rt: u8,
        offset: i64,
    },
    LdrReg {
        size: u8,
        rt: u8,
        rn: u8,
        rm: u8,
    },

    // Exclusive atomics (for `ldxr`/`stxr` step-over)
    LoadExclusive {
        rt: u8,
        rn: u8,
        pair: bool,
        acquire: bool,
    },
    StoreExclusive {
        rs: u8,
        rt: u8,
        rn: u8,
        pair: bool,
        release: bool,
    },
    ClearExclusive,

    Other,
}

#[inline]
const fn sign_extend(value: u32, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((value as i64) << shift) >> shift
}

impl Insn {
    /// Decodes a single 32-bit little-endian `AArch64` instruction word without
    /// allocating.
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "flat const AArch64 bitfield dispatcher keeps decoding branch-minimal and allocation-free"
    )]
    pub const fn decode(word: u32) -> Self {
        let rd = (word & 0x1f) as u8;
        let rn = ((word >> 5) & 0x1f) as u8;
        let rm = ((word >> 16) & 0x1f) as u8;
        let sf = (word >> 31) != 0;

        // Hints & PAC: NOP, PACIASP, PACIBSP, AUTIASP, AUTIBSP, BTI
        if (word & 0xffff_f01f) == 0xd503_201f {
            let crm_op2 = (word >> 5) & 0x7f;
            return match crm_op2 {
                0x00 => Self::Nop,
                0x19 => Self::Paciasp,
                0x1b => Self::Pacibsp,
                0x1d => Self::Autiasp,
                0x1f => Self::Autibsp,
                0x20 | 0x22 | 0x24 | 0x26 => Self::Bti,
                _ => Self::Other,
            };
        }

        // CLREX
        if (word & 0xffff_f0ff) == 0xd503_305f {
            return Self::ClearExclusive;
        }

        // Traps & syscalls: BRK / SVC
        if (word & 0xffe0_001f) == 0xd420_0000 {
            return Self::Brk {
                imm: ((word >> 5) & 0xffff) as u16,
            };
        }
        if (word & 0xffe0_001f) == 0xd400_0001 {
            return Self::Svc {
                imm: ((word >> 5) & 0xffff) as u16,
            };
        }

        // Unconditional branch (register) & PAC variants
        if word == 0xd65f_0bff {
            return Self::Retaa;
        }
        if word == 0xd65f_0fff {
            return Self::Retab;
        }
        if (word & 0xffff_fc1f) == 0xd61f_0000 {
            return Self::Br { rn };
        }
        if (word & 0xffff_fc1f) == 0xd63f_0000 {
            return Self::Blr { rn };
        }
        if (word & 0xffff_fc1f) == 0xd65f_0000 {
            return Self::Ret { rn };
        }
        if (word & 0xffff_fc1f) == 0xd61f_081f {
            return Self::Braa { rn, rm: None };
        }
        if (word & 0xffff_fc1f) == 0xd61f_0c1f {
            return Self::Brab { rn, rm: None };
        }
        if (word & 0xffff_fc1f) == 0xd63f_081f {
            return Self::Blraa { rn, rm: None };
        }
        if (word & 0xffff_fc1f) == 0xd63f_0c1f {
            return Self::Blrab { rn, rm: None };
        }
        if (word & 0xffff_fc00) == 0xd71f_0800 {
            return Self::Braa { rn, rm: Some(rd) };
        }
        if (word & 0xffff_fc00) == 0xd71f_0c00 {
            return Self::Brab { rn, rm: Some(rd) };
        }
        if (word & 0xffff_fc00) == 0xd73f_0800 {
            return Self::Blraa { rn, rm: Some(rd) };
        }
        if (word & 0xffff_fc00) == 0xd73f_0c00 {
            return Self::Blrab { rn, rm: Some(rd) };
        }

        // Unconditional branch immediate: B / BL
        if (word & 0x7c00_0000) == 0x1400_0000 {
            let offset = sign_extend(word & 0x03ff_ffff, 26) * 4;
            return if sf {
                Self::Bl { offset }
            } else {
                Self::B { offset }
            };
        }

        // Conditional branch immediate: B.<cond>
        if (word & 0xff00_0010) == 0x5400_0000 {
            let offset = sign_extend((word >> 5) & 0x7_ffff, 19) * 4;
            return Self::BCond {
                cond: (word & 0xf) as u8,
                offset,
            };
        }

        // Compare & branch: CBZ / CBNZ
        if (word & 0x7e00_0000) == 0x3400_0000 {
            let nz = ((word >> 24) & 1) != 0;
            let offset = sign_extend((word >> 5) & 0x7_ffff, 19) * 4;
            return if nz {
                Self::Cbnz { sf, rt: rd, offset }
            } else {
                Self::Cbz { sf, rt: rd, offset }
            };
        }

        // Test & branch: TBZ / TBNZ
        if (word & 0x7e00_0000) == 0x3600_0000 {
            let nz = ((word >> 24) & 1) != 0;
            let bit = (((((word >> 31) & 1) << 5) | ((word >> 19) & 0x1f)) & 0x3f) as u8;
            let offset = sign_extend((word >> 5) & 0x3fff, 14) * 4;
            return if nz {
                Self::Tbnz {
                    rt: rd,
                    bit,
                    offset,
                }
            } else {
                Self::Tbz {
                    rt: rd,
                    bit,
                    offset,
                }
            };
        }

        // PC-relative addressing: ADR / ADRP
        if (word & 0x1f00_0000) == 0x1000_0000 {
            let immlo = (word >> 29) & 0x3;
            let immhi = (word >> 5) & 0x7_ffff;
            let imm = sign_extend((immhi << 2) | immlo, 21);
            return if sf {
                Self::Adrp {
                    rd,
                    offset: imm << 12,
                }
            } else {
                Self::Adr { rd, offset: imm }
            };
        }

        // Move wide immediate: MOVN / MOVZ / MOVK
        if (word & 0x1f80_0000) == 0x1280_0000 {
            let opc = (word >> 29) & 0x3;
            let hw = ((word >> 21) & 0x3) as u8;
            if !sf && hw >= 2 {
                return Self::Other;
            }
            let shift = hw * 16;
            let imm = ((word >> 5) & 0xffff) as u16;
            return match opc {
                0 => Self::Movn { sf, rd, imm, shift },
                2 => Self::Movz { sf, rd, imm, shift },
                3 => Self::Movk { sf, rd, imm, shift },
                _ => Self::Other,
            };
        }

        // Add/subtract immediate (non-flag-setting): ADD / SUB / MOV (to/from SP)
        if (word & 0x3f80_0000) == 0x1100_0000 {
            let sub = ((word >> 30) & 1) != 0;
            let sh = ((word >> 22) & 1) != 0;
            let imm12 = (word >> 10) & 0xfff;
            let imm = if sh { imm12 << 12 } else { imm12 };
            if !sub && imm == 0 && (rd == 31 || rn == 31) {
                return Self::MovReg { sf, rd, rm: rn };
            }
            return if sub {
                Self::SubImm { sf, rd, rn, imm }
            } else {
                Self::AddImm { sf, rd, rn, imm }
            };
        }

        // Logical shifted register MOV alias: ORR Rd, XZR, Rm (shift = 0)
        if (word & 0x7fe0_ffe0) == 0x2a00_03e0 {
            return Self::MovReg { sf, rd, rm };
        }

        // Exclusive load/store (single and pair)
        if (word & 0x3fff_7c00) == 0x085f_7c00 {
            let acquire = ((word >> 15) & 1) != 0;
            return Self::LoadExclusive {
                rt: rd,
                rn,
                pair: false,
                acquire,
            };
        }
        if (word & 0xbfff_0000) == 0x887f_0000 {
            let acquire = ((word >> 15) & 1) != 0;
            return Self::LoadExclusive {
                rt: rd,
                rn,
                pair: true,
                acquire,
            };
        }
        if (word & 0x3fe0_7c00) == 0x0800_7c00 {
            let release = ((word >> 15) & 1) != 0;
            return Self::StoreExclusive {
                rs: rm,
                rt: rd,
                rn,
                pair: false,
                release,
            };
        }
        if (word & 0xbfe0_0000) == 0x8820_0000 {
            let release = ((word >> 15) & 1) != 0;
            return Self::StoreExclusive {
                rs: rm,
                rt: rd,
                rn,
                pair: true,
                release,
            };
        }

        // Load/store pair: GP (V=0) and SIMD/FP (V=1)
        if (word & 0x3a00_0000) == 0x2800_0000 {
            let is_fp = ((word >> 26) & 1) != 0;
            let opc = (word >> 30) & 0x3;
            let load = ((word >> 22) & 1) != 0;
            let mode_bits = (word >> 23) & 0x3;
            let mode = match mode_bits {
                1 => PairIndex::PostIndex,
                2 => PairIndex::SignedOffset,
                3 => PairIndex::PreIndex,
                _ => return Self::Other,
            };
            let rt2 = ((word >> 10) & 0x1f) as u8;
            let imm7 = sign_extend((word >> 15) & 0x7f, 7);
            if !is_fp {
                if opc == 0 || opc == 2 {
                    let is_64 = opc == 2;
                    let scale = if is_64 { 8 } else { 4 };
                    let offset = imm7 * scale;
                    return if load {
                        Self::Ldp {
                            sf: is_64,
                            rt: rd,
                            rt2,
                            rn,
                            offset,
                            mode,
                        }
                    } else {
                        Self::Stp {
                            sf: is_64,
                            rt: rd,
                            rt2,
                            rn,
                            offset,
                            mode,
                        }
                    };
                }
            } else if opc <= 2 {
                let size = 4_u8 << opc;
                let offset = imm7 * (size as i64);
                return if load {
                    Self::LdpFp {
                        size,
                        rt: rd,
                        rt2,
                        rn,
                        offset,
                        mode,
                    }
                } else {
                    Self::StpFp {
                        size,
                        rt: rd,
                        rt2,
                        rn,
                        offset,
                        mode,
                    }
                };
            }
        }

        // GP Literal PC-relative LDR / LDRSW
        if (word & 0x3b00_0000) == 0x1800_0000 && ((word >> 26) & 1) == 0 {
            let opc = (word >> 30) & 0x3;
            let offset = sign_extend((word >> 5) & 0x7_ffff, 19) * 4;
            let size = match opc {
                0 | 2 => 4,
                1 => 8,
                _ => return Self::Other,
            };
            return Self::LdrLit {
                size,
                rt: rd,
                offset,
            };
        }

        // GP Load/store register unsigned immediate
        if (word & 0x3b00_0000) == 0x3900_0000 && ((word >> 26) & 1) == 0 {
            let size_shift = (word >> 30) & 0x3;
            let opc = (word >> 22) & 0x3;
            let size = 1_u8 << size_shift;
            let offset = (((word >> 10) & 0xfff) as i64) << size_shift;
            return match (size_shift, opc) {
                (0..=3, 0) => Self::StrImm {
                    size,
                    rt: rd,
                    rn,
                    offset,
                    mode: MemIndex::UnsignedOffset,
                },
                (0..=3, 1) | (0..=2, 2) | (0..=1, 3) => Self::LdrImm {
                    size,
                    rt: rd,
                    rn,
                    offset,
                    mode: MemIndex::UnsignedOffset,
                },
                _ => Self::Other,
            };
        }

        // GP Load/store unscaled / post-index / pre-index / register-offset
        if (word & 0x3b00_0000) == 0x3800_0000 && ((word >> 26) & 1) == 0 {
            let size_shift = (word >> 30) & 0x3;
            let opc = (word >> 22) & 0x3;
            let bit21 = ((word >> 21) & 1) != 0;
            let op2 = (word >> 10) & 0x3;
            let size = 1_u8 << size_shift;
            let is_store = opc == 0;
            let is_load =
                opc == 1 || (opc == 2 && size_shift <= 2) || (opc == 3 && size_shift <= 1);
            if bit21 && op2 == 2 && is_load {
                let option = (word >> 13) & 0x7;
                if matches!(option, 0b010 | 0b011 | 0b110 | 0b111) {
                    return Self::LdrReg {
                        size,
                        rt: rd,
                        rn,
                        rm,
                    };
                }
            } else if !bit21 && op2 != 2 && (is_store || is_load) {
                let offset = sign_extend((word >> 12) & 0x1ff, 9);
                let mode = match op2 {
                    0 => MemIndex::Unscaled,
                    1 => MemIndex::PostIndex,
                    _ => MemIndex::PreIndex,
                };
                return if is_store {
                    Self::StrImm {
                        size,
                        rt: rd,
                        rn,
                        offset,
                        mode,
                    }
                } else {
                    Self::LdrImm {
                        size,
                        rt: rd,
                        rn,
                        offset,
                        mode,
                    }
                };
            }
        }

        Self::Other
    }

    /// Computes the static branch target address for PC-relative branch
    /// instructions (`B`, `BL`, `B.<cond>`, `CBZ`, `CBNZ`, `TBZ`, `TBNZ`).
    #[must_use]
    pub const fn branch_target(self, pc: u64) -> Option<u64> {
        match self {
            Self::B { offset }
            | Self::Bl { offset }
            | Self::BCond { offset, .. }
            | Self::Cbz { offset, .. }
            | Self::Cbnz { offset, .. }
            | Self::Tbz { offset, .. }
            | Self::Tbnz { offset, .. } => Some(pc.wrapping_add_signed(offset)),
            _ => None,
        }
    }

    /// Evaluates an `AArch64` 4-bit condition code (`0..=15`) against PSTATE/CPSR
    /// `NZCV` flags (N=bit 31, Z=bit 30, C=bit 29, V=bit 28).
    ///
    /// Per the ARMv8-A specification (`ConditionHolds`), `cond == 0xf` (`NV`)
    /// evaluates to `true`, identical to `0xe` (`AL`).
    #[must_use]
    pub const fn eval_cond(cond: u8, nzcv: u32) -> bool {
        let n = ((nzcv >> 31) & 1) != 0;
        let z = ((nzcv >> 30) & 1) != 0;
        let c = ((nzcv >> 29) & 1) != 0;
        let v = ((nzcv >> 28) & 1) != 0;
        let code = cond & 0xf;
        let base = match code >> 1 {
            0b000 => z,            // EQ / NE
            0b001 => c,            // CS / CC
            0b010 => n,            // MI / PL
            0b011 => v,            // VS / VC
            0b100 => c && !z,      // HI / LS
            0b101 => n == v,       // GE / LT
            0b110 => n == v && !z, // GT / LE
            _ => true,             // AL / NV
        };
        if (code & 1) != 0 && code != 0xf {
            !base
        } else {
            base
        }
    }

    #[must_use]
    pub const fn is_load_exclusive(self) -> bool {
        matches!(self, Self::LoadExclusive { .. })
    }

    #[must_use]
    pub const fn is_store_exclusive(self) -> bool {
        matches!(self, Self::StoreExclusive { .. })
    }

    #[must_use]
    pub const fn is_call(self) -> bool {
        matches!(
            self,
            Self::Bl { .. } | Self::Blr { .. } | Self::Blraa { .. } | Self::Blrab { .. }
        )
    }

    #[must_use]
    pub const fn is_return(self) -> bool {
        matches!(self, Self::Ret { .. } | Self::Retaa | Self::Retab)
    }

    #[must_use]
    pub const fn is_unconditional_branch(self) -> bool {
        matches!(
            self,
            Self::B { .. } | Self::Br { .. } | Self::Braa { .. } | Self::Brab { .. }
        )
    }

    /// Returns the general-purpose register holding the branch target for
    /// register-indirect branches, calls, and returns.
    #[must_use]
    pub const fn indirect_target_reg(self) -> Option<u8> {
        match self {
            Self::Br { rn }
            | Self::Blr { rn }
            | Self::Ret { rn }
            | Self::Braa { rn, .. }
            | Self::Brab { rn, .. }
            | Self::Blraa { rn, .. }
            | Self::Blrab { rn, .. } => Some(rn),
            Self::Retaa | Self::Retab => Some(30),
            _ => None,
        }
    }

    /// True if this instruction strips/authenticates a PAC-signed branch target.
    #[must_use]
    pub const fn is_pac_branch(self) -> bool {
        matches!(
            self,
            Self::Retaa
                | Self::Retab
                | Self::Braa { .. }
                | Self::Brab { .. }
                | Self::Blraa { .. }
                | Self::Blrab { .. }
        )
    }
}

/// Evaluates an `AArch64` condition code against `NZCV` flags.
#[must_use]
pub const fn eval_cond(cond: u8, nzcv: u32) -> bool {
    Insn::eval_cond(cond, nzcv)
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "exhaustive llvm-mc verified instruction decode table"
    )]
    fn decodes_llvm_mc_verified_instruction_vectors() {
        let cases: &[(u32, Insn)] = &[
            // Branches & calls
            (0x1400_0004, Insn::B { offset: 16 }),
            (0x9400_0004, Insn::Bl { offset: 16 }),
            (0x17ff_fffc, Insn::B { offset: -16 }),
            (
                0x5400_0080,
                Insn::BCond {
                    cond: 0,
                    offset: 16,
                },
            ),
            (
                0xb400_0080,
                Insn::Cbz {
                    sf: true,
                    rt: 0,
                    offset: 16,
                },
            ),
            (
                0x3500_0081,
                Insn::Cbnz {
                    sf: false,
                    rt: 1,
                    offset: 16,
                },
            ),
            (
                0xb608_0082,
                Insn::Tbz {
                    rt: 2,
                    bit: 33,
                    offset: 16,
                },
            ),
            (
                0x3728_0083,
                Insn::Tbnz {
                    rt: 3,
                    bit: 5,
                    offset: 16,
                },
            ),
            (0xd61f_0200, Insn::Br { rn: 16 }),
            (0xd63f_0220, Insn::Blr { rn: 17 }),
            (0xd65f_03c0, Insn::Ret { rn: 30 }),
            (0xd65f_0020, Insn::Ret { rn: 1 }),
            (0xd65f_0bff, Insn::Retaa),
            (0xd65f_0fff, Insn::Retab),
            (
                0xd71f_0a11,
                Insn::Braa {
                    rn: 16,
                    rm: Some(17),
                },
            ),
            (
                0xd71f_0e11,
                Insn::Brab {
                    rn: 16,
                    rm: Some(17),
                },
            ),
            (0xd61f_0a1f, Insn::Braa { rn: 16, rm: None }),
            (0xd61f_0e1f, Insn::Brab { rn: 16, rm: None }),
            (
                0xd73f_0a11,
                Insn::Blraa {
                    rn: 16,
                    rm: Some(17),
                },
            ),
            (
                0xd73f_0e11,
                Insn::Blrab {
                    rn: 16,
                    rm: Some(17),
                },
            ),
            (0xd63f_0a1f, Insn::Blraa { rn: 16, rm: None }),
            (0xd63f_0e1f, Insn::Blrab { rn: 16, rm: None }),
            // Traps & syscalls
            (0xd420_0000, Insn::Brk { imm: 0 }),
            (0xd420_0020, Insn::Brk { imm: 1 }),
            (0xd400_1001, Insn::Svc { imm: 0x80 }),
            // Hints & PAC
            (0xd503_201f, Insn::Nop),
            (0xd503_233f, Insn::Paciasp),
            (0xd503_237f, Insn::Pacibsp),
            (0xd503_23bf, Insn::Autiasp),
            (0xd503_23ff, Insn::Autibsp),
            (0xd503_245f, Insn::Bti),
            // Address & immediates
            (0x1000_0080, Insn::Adr { rd: 0, offset: 16 }),
            (
                0xb000_0000,
                Insn::Adrp {
                    rd: 0,
                    offset: 4096,
                },
            ),
            (
                0xd280_00b0,
                Insn::Movz {
                    sf: true,
                    rd: 16,
                    imm: 5,
                    shift: 0,
                },
            ),
            (
                0x9280_0010,
                Insn::Movn {
                    sf: true,
                    rd: 16,
                    imm: 0,
                    shift: 0,
                },
            ),
            (
                0xf2a2_4690,
                Insn::Movk {
                    sf: true,
                    rd: 16,
                    imm: 0x1234,
                    shift: 16,
                },
            ),
            (
                0x9100_4020,
                Insn::AddImm {
                    sf: true,
                    rd: 0,
                    rn: 1,
                    imm: 16,
                },
            ),
            (
                0xd100_83ff,
                Insn::SubImm {
                    sf: true,
                    rd: 31,
                    rn: 31,
                    imm: 32,
                },
            ),
            (
                0x9100_03fd,
                Insn::MovReg {
                    sf: true,
                    rd: 29,
                    rm: 31,
                },
            ),
            (
                0x9100_03bf,
                Insn::MovReg {
                    sf: true,
                    rd: 31,
                    rm: 29,
                },
            ),
            (
                0xaa01_03e0,
                Insn::MovReg {
                    sf: true,
                    rd: 0,
                    rm: 1,
                },
            ),
            // Stack / prologue / epilogue / loads / stores
            (
                0xa9bf_7bfd,
                Insn::Stp {
                    sf: true,
                    rt: 29,
                    rt2: 30,
                    rn: 31,
                    offset: -16,
                    mode: PairIndex::PreIndex,
                },
            ),
            (
                0xa8c1_7bfd,
                Insn::Ldp {
                    sf: true,
                    rt: 29,
                    rt2: 30,
                    rn: 31,
                    offset: 16,
                    mode: PairIndex::PostIndex,
                },
            ),
            (
                0xa901_53f3,
                Insn::Stp {
                    sf: true,
                    rt: 19,
                    rt2: 20,
                    rn: 31,
                    offset: 16,
                    mode: PairIndex::SignedOffset,
                },
            ),
            (
                0x6dbf_27e8,
                Insn::StpFp {
                    size: 8,
                    rt: 8,
                    rt2: 9,
                    rn: 31,
                    offset: -16,
                    mode: PairIndex::PreIndex,
                },
            ),
            (
                0xf940_07e0,
                Insn::LdrImm {
                    size: 8,
                    rt: 0,
                    rn: 31,
                    offset: 8,
                    mode: MemIndex::UnsignedOffset,
                },
            ),
            (
                0xf900_07e0,
                Insn::StrImm {
                    size: 8,
                    rt: 0,
                    rn: 31,
                    offset: 8,
                    mode: MemIndex::UnsignedOffset,
                },
            ),
            (
                0x5800_0080,
                Insn::LdrLit {
                    size: 8,
                    rt: 0,
                    offset: 16,
                },
            ),
            (
                0xf862_7820,
                Insn::LdrReg {
                    size: 8,
                    rt: 0,
                    rn: 1,
                    rm: 2,
                },
            ),
            // Exclusive atomics
            (
                0xc85f_7c20,
                Insn::LoadExclusive {
                    rt: 0,
                    rn: 1,
                    pair: false,
                    acquire: false,
                },
            ),
            (
                0x885f_fc20,
                Insn::LoadExclusive {
                    rt: 0,
                    rn: 1,
                    pair: false,
                    acquire: true,
                },
            ),
            (
                0xc87f_0820,
                Insn::LoadExclusive {
                    rt: 0,
                    rn: 1,
                    pair: true,
                    acquire: false,
                },
            ),
            (
                0xc87f_8820,
                Insn::LoadExclusive {
                    rt: 0,
                    rn: 1,
                    pair: true,
                    acquire: true,
                },
            ),
            (
                0xc803_7c20,
                Insn::StoreExclusive {
                    rs: 3,
                    rt: 0,
                    rn: 1,
                    pair: false,
                    release: false,
                },
            ),
            (
                0xc803_fc20,
                Insn::StoreExclusive {
                    rs: 3,
                    rt: 0,
                    rn: 1,
                    pair: false,
                    release: true,
                },
            ),
            (
                0xc823_0820,
                Insn::StoreExclusive {
                    rs: 3,
                    rt: 0,
                    rn: 1,
                    pair: true,
                    release: false,
                },
            ),
            (
                0xc823_8820,
                Insn::StoreExclusive {
                    rs: 3,
                    rt: 0,
                    rn: 1,
                    pair: true,
                    release: true,
                },
            ),
            (0xd503_3f5f, Insn::ClearExclusive),
        ];

        for &(word, expected) in cases {
            assert_eq!(Insn::decode(word), expected, "word={word:#010x}");
        }
    }

    #[test]
    fn condition_code_16x16_truth_table() {
        // Exhaustively verify all 16 condition codes against all 16 NZCV flag combinations.
        for flags in 0_u32..16 {
            let n = (flags & 0b1000) != 0;
            let z = (flags & 0b0100) != 0;
            let c = (flags & 0b0010) != 0;
            let v = (flags & 0b0001) != 0;
            let nzcv = flags << 28;

            let expected = [
                z,            // 0x0 EQ
                !z,           // 0x1 NE
                c,            // 0x2 CS/HS
                !c,           // 0x3 CC/LO
                n,            // 0x4 MI
                !n,           // 0x5 PL
                v,            // 0x6 VS
                !v,           // 0x7 VC
                c && !z,      // 0x8 HI
                !c || z,      // 0x9 LS
                n == v,       // 0xa GE
                n != v,       // 0xb LT
                !z && n == v, // 0xc GT
                z || n != v,  // 0xd LE
                true,         // 0xe AL
                true,         // 0xf NV (ARMv8 A64: always true)
            ];

            for (cond, &want) in expected.iter().enumerate() {
                let got = Insn::eval_cond(u8::try_from(cond).unwrap(), nzcv);
                assert_eq!(
                    got, want,
                    "cond={cond:#x} flags={flags:#06b} (N={n} Z={z} C={c} V={v})"
                );
            }
        }
    }

    #[test]
    fn helper_predicates_and_branch_targets() {
        assert_eq!(Insn::B { offset: -16 }.branch_target(0x1000), Some(0x0ff0));
        assert_eq!(Insn::Bl { offset: 32 }.branch_target(0x1000), Some(0x1020));
        assert_eq!(Insn::Nop.branch_target(0x1000), None);

        assert!(Insn::Bl { offset: 4 }.is_call());
        assert!(Insn::Blr { rn: 16 }.is_call());
        assert!(Insn::Blraa { rn: 16, rm: None }.is_call());
        assert!(
            Insn::Blrab {
                rn: 16,
                rm: Some(17)
            }
            .is_call()
        );
        assert!(!Insn::B { offset: 4 }.is_call());

        assert!(Insn::Ret { rn: 30 }.is_return());
        assert!(Insn::Retaa.is_return());
        assert!(Insn::Retab.is_return());
        assert!(!Insn::Br { rn: 30 }.is_return());

        assert!(Insn::B { offset: 4 }.is_unconditional_branch());
        assert!(Insn::Br { rn: 16 }.is_unconditional_branch());
        assert!(Insn::Braa { rn: 16, rm: None }.is_unconditional_branch());
        assert!(
            Insn::Brab {
                rn: 16,
                rm: Some(17)
            }
            .is_unconditional_branch()
        );
        assert!(!Insn::BCond { cond: 0, offset: 4 }.is_unconditional_branch());

        assert!(Insn::decode(0xc85f_7c20).is_load_exclusive());
        assert!(Insn::decode(0xc87f_8820).is_load_exclusive());
        assert!(!Insn::decode(0xc803_7c20).is_load_exclusive());
        assert!(Insn::decode(0xc803_7c20).is_store_exclusive());
        assert!(Insn::decode(0xc823_8820).is_store_exclusive());
        assert!(!Insn::decode(0xc85f_7c20).is_store_exclusive());
    }

    proptest! {
        #[test]
        fn decode_never_panics_and_predicates_are_mutually_consistent(word in any::<u32>()) {
            let insn = Insn::decode(word);
            // Mutually exclusive control-flow categories.
            let classes = usize::from(insn.is_call())
                + usize::from(insn.is_return())
                + usize::from(insn.is_unconditional_branch());
            prop_assert!(classes <= 1);
            // Exclusives are disjoint.
            prop_assert!(!(insn.is_load_exclusive() && insn.is_store_exclusive()));
        }
    }
}
