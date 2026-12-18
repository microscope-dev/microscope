mod simd;

use std::sync::Arc;

use super::{
    ControlFlow, InstructionReferenceKind, InstructionToken, InstructionTokenKind, RawDecode,
    RawIndirect,
};
use crate::aarch64::Insn;
use crate::unwind::{DwarfRegister, RegisterFile};
use microscope_core::ByteOrder;

const A64_LEN: usize = 4;

pub(super) type Decoded = (
    String,
    String,
    ControlFlow,
    Vec<(InstructionReferenceKind, u64)>,
);

pub struct Decoder;

impl Decoder {
    pub const fn new() -> Self {
        Self
    }
}

impl super::InstructionDecoder for Decoder {
    fn max_instruction_length(&self) -> usize {
        A64_LEN
    }

    fn byte_order(&self) -> ByteOrder {
        ByteOrder::Little
    }

    fn decode(
        &mut self,
        address: u64,
        bytes: &[u8],
        registers: Option<&RegisterFile>,
    ) -> RawDecode {
        let Some(word_bytes) = bytes
            .get(..A64_LEN)
            .and_then(|s| <[u8; 4]>::try_from(s).ok())
        else {
            return RawDecode::Incomplete;
        };
        let word = u32::from_le_bytes(word_bytes);
        let insn = Insn::decode(word);
        let (mnemonic, operands, flow, references) = decode_a64(address, word, insn);
        let indirect = indirect_target(insn, registers);
        let mut tokens = Vec::with_capacity(4);
        tokens.push(tok(InstructionTokenKind::Mnemonic, mnemonic));
        if !operands.is_empty() {
            tokens.push(tok(InstructionTokenKind::Text, " "));
            tokens.push(tok(InstructionTokenKind::Text, operands));
        }
        RawDecode::Instruction {
            length: A64_LEN,
            tokens,
            flow,
            references,
            indirect,
        }
    }
}

fn indirect_target(insn: Insn, registers: Option<&RegisterFile>) -> Option<RawIndirect> {
    let reg = insn.indirect_target_reg()?;
    let Some(registers) = registers else {
        return Some(RawIndirect::NeedsRegisters);
    };
    let value = if reg == 31 {
        0
    } else {
        let Some(raw) = registers.get(DwarfRegister::new(u16::from(reg))) else {
            return Some(RawIndirect::NeedsRegisters);
        };
        raw
    };
    let value = if insn.is_pac_branch() {
        value & 0x0000_7fff_ffff_ffff
    } else {
        value
    };
    Some(RawIndirect::Value(value))
}

fn tok(kind: InstructionTokenKind, text: impl Into<Arc<str>>) -> InstructionToken {
    InstructionToken {
        kind,
        text: text.into(),
    }
}

pub(super) fn reg_x(r: u32, sp: bool) -> &'static str {
    const X: [&str; 31] = [
        "x0", "x1", "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13",
        "x14", "x15", "x16", "x17", "x18", "x19", "x20", "x21", "x22", "x23", "x24", "x25", "x26",
        "x27", "x28", "x29", "x30",
    ];
    X.get(r as usize)
        .copied()
        .unwrap_or(if sp { "sp" } else { "xzr" })
}

fn reg_w(r: u32, sp: bool) -> &'static str {
    const W: [&str; 31] = [
        "w0", "w1", "w2", "w3", "w4", "w5", "w6", "w7", "w8", "w9", "w10", "w11", "w12", "w13",
        "w14", "w15", "w16", "w17", "w18", "w19", "w20", "w21", "w22", "w23", "w24", "w25", "w26",
        "w27", "w28", "w29", "w30",
    ];
    W.get(r as usize)
        .copied()
        .unwrap_or(if sp { "wsp" } else { "wzr" })
}

pub(super) fn reg(sf: bool, r: u32, sp: bool) -> &'static str {
    if sf { reg_x(r, sp) } else { reg_w(r, sp) }
}

fn cond_name(c: u32) -> &'static str {
    const C: [&str; 16] = [
        "eq", "ne", "cs", "cc", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le", "al",
        "nv",
    ];
    C.get((c & 0xf) as usize).copied().unwrap_or("al")
}

pub(super) fn sign_extend(value: u32, bits: u32) -> i64 {
    let shift = 64 - bits;
    (i64::from(value) << shift) >> shift
}

pub(super) const fn branch_target(address: u64, offset: i64) -> u64 {
    address.wrapping_add_signed(offset)
}

const fn decode_bit_mask(sf: bool, n: u32, s_bits: u32, r_bits: u32) -> Option<u64> {
    if !sf && n != 0 {
        return None;
    }
    let comb = (n << 6) | (!s_bits & 0x3f);
    if comb == 0 {
        return None;
    }
    let len = comb.ilog2();
    let esize = 1_u32 << len;
    let levels = esize - 1;
    let s = s_bits & levels;
    if s == levels {
        return None;
    }
    let r = r_bits & levels;
    let welem = if s == 63 {
        u64::MAX
    } else {
        (1_u64 << (s + 1)) - 1
    };
    let elem_mask = if esize == 64 {
        u64::MAX
    } else {
        (1_u64 << esize) - 1
    };
    let rotated = if r == 0 {
        welem
    } else {
        ((welem >> r) | (welem << (esize - r))) & elem_mask
    };
    let mut val = 0_u64;
    let mut pos = 0_u32;
    while pos < 64 {
        val |= rotated << pos;
        pos += esize;
    }
    Some(if sf { val } else { val & 0xffff_ffff })
}

fn barrier_option(crm: u32) -> String {
    match crm {
        0xf => "sy".into(),
        0xe => "st".into(),
        0xd => "ld".into(),
        0xb => "ish".into(),
        0xa => "ishst".into(),
        0x9 => "ishld".into(),
        0x7 => "nsh".into(),
        0x6 => "nshst".into(),
        0x5 => "nshld".into(),
        0x3 => "osh".into(),
        0x2 => "oshst".into(),
        0x1 => "oshld".into(),
        _ => format!("#{crm:#x}"),
    }
}

fn sysreg_name(op0: u32, op1: u32, crn: u32, crm: u32, op2: u32) -> String {
    match (op0, op1, crn, crm, op2) {
        (3, 3, 13, 0, 2) => "tpidr_el0".into(),
        (3, 3, 13, 0, 3) => "tpidrro_el0".into(),
        (3, 3, 4, 2, 0) => "nzcv".into(),
        (3, 3, 4, 4, 0) => "fpcr".into(),
        (3, 3, 4, 4, 1) => "fpsr".into(),
        (3, 3, 14, 0, 0) => "cntfrq_el0".into(),
        (3, 3, 14, 0, 2) => "cntvct_el0".into(),
        (3, 3, 0, 0, 7) => "dczid_el0".into(),
        (3, 3, 0, 0, 1) => "ctr_el0".into(),
        _ => format!("s{op0}_{op1}_c{crn}_c{crm}_{op2}"),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "decodes the main AArch64 fixed-width instruction groups in one flat dispatcher"
)]
fn decode_a64(address: u64, w: u32, insn: Insn) -> Decoded {
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let sf = (w >> 31) != 0;
    let seq = |mn: &str, ops: String| {
        (
            mn.to_owned(),
            ops,
            ControlFlow::Sequential,
            Vec::<(InstructionReferenceKind, u64)>::new(),
        )
    };

    match insn {
        Insn::Ret { rn } => {
            let ops = if rn == 30 {
                String::new()
            } else {
                reg_x(u32::from(rn), false).into()
            };
            return ("ret".into(), ops, ControlFlow::Return, Vec::new());
        }
        Insn::Retaa => {
            return (
                "retaa".into(),
                String::new(),
                ControlFlow::Return,
                Vec::new(),
            );
        }
        Insn::Retab => {
            return (
                "retab".into(),
                String::new(),
                ControlFlow::Return,
                Vec::new(),
            );
        }
        Insn::Br { rn } => {
            return (
                "br".into(),
                reg_x(u32::from(rn), false).into(),
                ControlFlow::IndirectJump,
                Vec::new(),
            );
        }
        Insn::Blr { rn } => {
            return (
                "blr".into(),
                reg_x(u32::from(rn), false).into(),
                ControlFlow::IndirectCall,
                Vec::new(),
            );
        }
        Insn::Braa { rn, rm } => {
            let (mn, ops) = rm.map_or_else(
                || ("braaz", reg_x(u32::from(rn), false).into()),
                |m| {
                    (
                        "braa",
                        format!(
                            "{}, {}",
                            reg_x(u32::from(rn), false),
                            reg_x(u32::from(m), true)
                        ),
                    )
                },
            );
            return (mn.into(), ops, ControlFlow::IndirectJump, Vec::new());
        }
        Insn::Brab { rn, rm } => {
            let (mn, ops) = rm.map_or_else(
                || ("brabz", reg_x(u32::from(rn), false).into()),
                |m| {
                    (
                        "brab",
                        format!(
                            "{}, {}",
                            reg_x(u32::from(rn), false),
                            reg_x(u32::from(m), true)
                        ),
                    )
                },
            );
            return (mn.into(), ops, ControlFlow::IndirectJump, Vec::new());
        }
        Insn::Blraa { rn, rm } => {
            let (mn, ops) = rm.map_or_else(
                || ("blraaz", reg_x(u32::from(rn), false).into()),
                |m| {
                    (
                        "blraa",
                        format!(
                            "{}, {}",
                            reg_x(u32::from(rn), false),
                            reg_x(u32::from(m), true)
                        ),
                    )
                },
            );
            return (mn.into(), ops, ControlFlow::IndirectCall, Vec::new());
        }
        Insn::Blrab { rn, rm } => {
            let (mn, ops) = rm.map_or_else(
                || ("blrabz", reg_x(u32::from(rn), false).into()),
                |m| {
                    (
                        "blrab",
                        format!(
                            "{}, {}",
                            reg_x(u32::from(rn), false),
                            reg_x(u32::from(m), true)
                        ),
                    )
                },
            );
            return (mn.into(), ops, ControlFlow::IndirectCall, Vec::new());
        }
        Insn::Brk { imm } => {
            return (
                "brk".into(),
                format!("#{imm:#x}"),
                ControlFlow::Interrupt,
                Vec::new(),
            );
        }
        Insn::Svc { imm } => {
            return (
                "svc".into(),
                format!("#{imm:#x}"),
                ControlFlow::Interrupt,
                Vec::new(),
            );
        }
        Insn::B { offset } => {
            let target = branch_target(address, offset);
            return (
                "b".into(),
                format!("{target:#x}"),
                ControlFlow::Jump,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            );
        }
        Insn::Bl { offset } => {
            let target = branch_target(address, offset);
            return (
                "bl".into(),
                format!("{target:#x}"),
                ControlFlow::Call,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            );
        }
        Insn::BCond { cond, offset } => {
            let target = branch_target(address, offset);
            return (
                format!("b.{}", cond_name(u32::from(cond))),
                format!("{target:#x}"),
                ControlFlow::ConditionalJump,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            );
        }
        Insn::Cbz { sf, rt, offset } => {
            let target = branch_target(address, offset);
            return (
                "cbz".into(),
                format!("{}, {target:#x}", reg(sf, u32::from(rt), false)),
                ControlFlow::ConditionalJump,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            );
        }
        Insn::Cbnz { sf, rt, offset } => {
            let target = branch_target(address, offset);
            return (
                "cbnz".into(),
                format!("{}, {target:#x}", reg(sf, u32::from(rt), false)),
                ControlFlow::ConditionalJump,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            );
        }
        Insn::Tbz { rt, bit, offset } => {
            let target = branch_target(address, offset);
            return (
                "tbz".into(),
                format!(
                    "{}, #{bit}, {target:#x}",
                    reg(bit >= 32, u32::from(rt), false)
                ),
                ControlFlow::ConditionalJump,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            );
        }
        Insn::Tbnz { rt, bit, offset } => {
            let target = branch_target(address, offset);
            return (
                "tbnz".into(),
                format!(
                    "{}, #{bit}, {target:#x}",
                    reg(bit >= 32, u32::from(rt), false)
                ),
                ControlFlow::ConditionalJump,
                vec![(InstructionReferenceKind::BranchTarget, target)],
            );
        }
        Insn::Adr { rd, offset } => {
            let target = address.wrapping_add_signed(offset);
            return (
                "adr".into(),
                format!("{}, {target:#x}", reg_x(u32::from(rd), false)),
                ControlFlow::Sequential,
                vec![(InstructionReferenceKind::MemoryOperand, target)],
            );
        }
        Insn::Adrp { rd, offset } => {
            let target = (address & !0xfff).wrapping_add_signed(offset);
            return (
                "adrp".into(),
                format!("{}, {target:#x}", reg_x(u32::from(rd), false)),
                ControlFlow::Sequential,
                vec![(InstructionReferenceKind::MemoryOperand, target)],
            );
        }
        _ => {}
    }

    // Permanently undefined (UDF)
    if (w & 0xffff_0000) == 0 {
        return (
            "udf".into(),
            format!("#{:#x}", w & 0xffff),
            ControlFlow::Interrupt,
            Vec::new(),
        );
    }

    // System hints: NOP / YIELD / WFE / WFI / SEV / PAC / AUT / BTI
    if (w & 0xffff_f01f) == 0xd503_201f {
        let crm_op2 = (w >> 5) & 0x7f;
        let (mn, ops) = match crm_op2 {
            0x00 => ("nop", String::new()),
            0x01 => ("yield", String::new()),
            0x02 => ("wfe", String::new()),
            0x03 => ("wfi", String::new()),
            0x04 => ("sev", String::new()),
            0x05 => ("sevl", String::new()),
            0x19 => ("paciasp", String::new()),
            0x1b => ("pacibsp", String::new()),
            0x1d => ("autiasp", String::new()),
            0x1f => ("autibsp", String::new()),
            0x20 => ("bti", String::new()),
            0x22 => ("bti", "c".into()),
            0x24 => ("bti", "j".into()),
            0x26 => ("bti", "jc".into()),
            _ => ("hint", format!("#{crm_op2:#x}")),
        };
        return seq(mn, ops);
    }

    // Barriers: CLREX / DSB / DMB / ISB
    if (w & 0xffff_f01f) == 0xd503_301f {
        let crm = (w >> 8) & 0xf;
        let op2 = (w >> 5) & 0x7;
        match op2 {
            2 => {
                return seq(
                    "clrex",
                    if crm == 0xf {
                        String::new()
                    } else {
                        format!("#{crm:#x}")
                    },
                );
            }
            4 => return seq("dsb", barrier_option(crm)),
            5 => return seq("dmb", barrier_option(crm)),
            6 => {
                return seq(
                    "isb",
                    if crm == 0xf {
                        String::new()
                    } else {
                        format!("#{crm:#x}")
                    },
                );
            }
            _ => {}
        }
    }

    // MRS / MSR (system register)
    if (w & 0xffd0_0000) == 0xd510_0000 {
        let is_mrs = ((w >> 21) & 1) != 0;
        let op0 = 2 + ((w >> 19) & 1);
        let op1 = (w >> 16) & 0x7;
        let crn = (w >> 12) & 0xf;
        let crm = (w >> 8) & 0xf;
        let op2 = (w >> 5) & 0x7;
        let sr = sysreg_name(op0, op1, crn, crm, op2);
        return if is_mrs {
            seq("mrs", format!("{}, {sr}", reg_x(rd, false)))
        } else {
            seq("msr", format!("{sr}, {}", reg_x(rd, false)))
        };
    }

    // Add/subtract immediate
    if (w & 0x1f80_0000) == 0x1100_0000 {
        let sub = ((w >> 30) & 1) != 0;
        let set_flags = ((w >> 29) & 1) != 0;
        let sh = ((w >> 22) & 1) != 0;
        let imm12 = (w >> 10) & 0xfff;
        let shift = if sh { ", lsl #12" } else { "" };
        if !sub && !set_flags && imm12 == 0 && !sh && (rd == 31 || rn == 31) {
            return seq(
                "mov",
                format!("{}, {}", reg(sf, rd, true), reg(sf, rn, true)),
            );
        }
        if set_flags && rd == 31 {
            let mn = if sub { "cmp" } else { "cmn" };
            return seq(mn, format!("{}, #{imm12:#x}{shift}", reg(sf, rn, true)));
        }
        let mn = match (sub, set_flags) {
            (false, false) => "add",
            (false, true) => "adds",
            (true, false) => "sub",
            (true, true) => "subs",
        };
        return seq(
            mn,
            format!(
                "{}, {}, #{imm12:#x}{shift}",
                reg(sf, rd, !set_flags),
                reg(sf, rn, true)
            ),
        );
    }

    // Logical immediate: AND / ORR / EOR / ANDS / TST / MOV
    if (w & 0x1f80_0000) == 0x1200_0000 {
        let opc = (w >> 29) & 0x3;
        let n = (w >> 22) & 1;
        let r_bits = (w >> 16) & 0x3f;
        let s_bits = (w >> 10) & 0x3f;
        if let Some(imm) = decode_bit_mask(sf, n, s_bits, r_bits) {
            if opc == 1 && rn == 31 {
                return seq("mov", format!("{}, #{imm:#x}", reg(sf, rd, true)));
            }
            if opc == 3 && rd == 31 {
                return seq("tst", format!("{}, #{imm:#x}", reg(sf, rn, false)));
            }
            let mn = match opc {
                0 => "and",
                1 => "orr",
                2 => "eor",
                _ => "ands",
            };
            return seq(
                mn,
                format!(
                    "{}, {}, #{imm:#x}",
                    reg(sf, rd, opc != 3),
                    reg(sf, rn, false)
                ),
            );
        }
    }

    // Move wide immediate: MOVN / MOVZ / MOVK
    if (w & 0x1f80_0000) == 0x1280_0000 {
        let opc = (w >> 29) & 0x3;
        let hw = ((w >> 21) & 0x3) * 16;
        let imm16 = (w >> 5) & 0xffff;
        let mn = match opc {
            0 => "movn",
            2 => "movz",
            3 => "movk",
            _ => ".inst",
        };
        if mn != ".inst" {
            let shift = if hw > 0 {
                format!(", lsl #{hw}")
            } else {
                String::new()
            };
            return seq(mn, format!("{}, #{imm16:#x}{shift}", reg(sf, rd, false)));
        }
    }

    // Bitfield: SBFM / BFM / UBFM (and LSL / LSR / ASR / SXTB..UXTH / UBFX / BFI aliases)
    if (w & 0x1f80_0000) == 0x1300_0000 {
        let opc = (w >> 29) & 0x3;
        let n = ((w >> 22) & 1) != 0;
        let r_bits = (w >> 16) & 0x3f;
        let s_bits = (w >> 10) & 0x3f;
        let max_s = if sf { 63 } else { 31 };
        if sf == n && opc <= 2 && r_bits <= max_s && s_bits <= max_s {
            let reg_bits = max_s + 1;
            let dst = reg(sf, rd, false);
            let src = reg(sf, rn, false);
            return match opc {
                2 => {
                    if s_bits == max_s {
                        seq("lsr", format!("{dst}, {src}, #{r_bits}"))
                    } else if s_bits + 1 == r_bits {
                        seq("lsl", format!("{dst}, {src}, #{}", max_s - s_bits))
                    } else if !sf && r_bits == 0 && s_bits == 7 {
                        seq("uxtb", format!("{dst}, {src}"))
                    } else if !sf && r_bits == 0 && s_bits == 15 {
                        seq("uxth", format!("{dst}, {src}"))
                    } else if s_bits >= r_bits {
                        seq(
                            "ubfx",
                            format!("{dst}, {src}, #{r_bits}, #{}", s_bits - r_bits + 1),
                        )
                    } else {
                        seq(
                            "ubfiz",
                            format!("{dst}, {src}, #{}, #{}", reg_bits - r_bits, s_bits + 1),
                        )
                    }
                }
                0 => {
                    if s_bits == max_s {
                        seq("asr", format!("{dst}, {src}, #{r_bits}"))
                    } else if r_bits == 0 && s_bits == 7 {
                        seq("sxtb", format!("{dst}, {}", reg_w(rn, false)))
                    } else if r_bits == 0 && s_bits == 15 {
                        seq("sxth", format!("{dst}, {}", reg_w(rn, false)))
                    } else if sf && r_bits == 0 && s_bits == 31 {
                        seq("sxtw", format!("{dst}, {}", reg_w(rn, false)))
                    } else if s_bits >= r_bits {
                        seq(
                            "sbfx",
                            format!("{dst}, {src}, #{r_bits}, #{}", s_bits - r_bits + 1),
                        )
                    } else {
                        seq(
                            "sbfiz",
                            format!("{dst}, {src}, #{}, #{}", reg_bits - r_bits, s_bits + 1),
                        )
                    }
                }
                _ => {
                    if s_bits >= r_bits {
                        let width = s_bits - r_bits + 1;
                        if rn == 31 {
                            seq("bfc", format!("{dst}, #{r_bits}, #{width}"))
                        } else {
                            seq("bfxil", format!("{dst}, {src}, #{r_bits}, #{width}"))
                        }
                    } else {
                        let lsb = reg_bits - r_bits;
                        let width = s_bits + 1;
                        if rn == 31 {
                            seq("bfc", format!("{dst}, #{lsb}, #{width}"))
                        } else {
                            seq("bfi", format!("{dst}, {src}, #{lsb}, #{width}"))
                        }
                    }
                }
            };
        }
    }

    // Extract: EXTR / ROR
    if (w & 0x1f80_0000) == 0x1380_0000 {
        let op21 = (w >> 29) & 0x3;
        let n = ((w >> 22) & 1) != 0;
        let o0 = ((w >> 21) & 1) != 0;
        let imms = (w >> 10) & 0x3f;
        if op21 == 0 && sf == n && !o0 && (sf || imms < 32) {
            if rn == rm {
                return seq(
                    "ror",
                    format!("{}, {}, #{imms}", reg(sf, rd, false), reg(sf, rn, false)),
                );
            }
            return seq(
                "extr",
                format!(
                    "{}, {}, {}, #{imms}",
                    reg(sf, rd, false),
                    reg(sf, rn, false),
                    reg(sf, rm, false)
                ),
            );
        }
    }

    // Add/subtract shifted register
    if (w & 0x1f20_0000) == 0x0b00_0000 {
        let sub = ((w >> 30) & 1) != 0;
        let set_flags = ((w >> 29) & 1) != 0;
        let shift_type = (w >> 22) & 0x3;
        let imm6 = (w >> 10) & 0x3f;
        let sh_name = match shift_type {
            0 => "lsl",
            1 => "lsr",
            2 => "asr",
            _ => "ror",
        };
        let suffix = if imm6 > 0 {
            format!(", {sh_name} #{imm6}")
        } else {
            String::new()
        };
        if set_flags && rd == 31 {
            let mn = if sub { "cmp" } else { "cmn" };
            return seq(
                mn,
                format!("{}, {}{suffix}", reg(sf, rn, false), reg(sf, rm, false)),
            );
        }
        if sub && !set_flags && rn == 31 {
            return seq(
                "neg",
                format!("{}, {}{suffix}", reg(sf, rd, false), reg(sf, rm, false)),
            );
        }
        let mn = match (sub, set_flags) {
            (false, false) => "add",
            (false, true) => "adds",
            (true, false) => "sub",
            (true, true) => "subs",
        };
        return seq(
            mn,
            format!(
                "{}, {}, {}{suffix}",
                reg(sf, rd, false),
                reg(sf, rn, false),
                reg(sf, rm, false)
            ),
        );
    }

    // Add/subtract extended register
    if (w & 0x1f20_0000) == 0x0b20_0000 {
        let sub = ((w >> 30) & 1) != 0;
        let set_flags = ((w >> 29) & 1) != 0;
        let opt = (w >> 22) & 0x3;
        let option = (w >> 13) & 0x7;
        let imm3 = (w >> 10) & 0x7;
        if opt == 0 && imm3 <= 4 {
            let rm_reg = if option == 3 || option == 7 {
                reg_x(rm, false)
            } else {
                reg_w(rm, false)
            };
            let ext_name = match option {
                0 => "uxtb",
                1 => "uxth",
                2 => "uxtw",
                3 => "uxtx",
                4 => "sxtb",
                5 => "sxth",
                6 => "sxtw",
                _ => "sxtx",
            };
            let use_lsl = (rd == 31 || rn == 31) && ((sf && option == 3) || (!sf && option == 2));
            let suffix = if use_lsl && imm3 == 0 {
                String::new()
            } else if use_lsl {
                format!(", lsl #{imm3}")
            } else if imm3 == 0 {
                format!(", {ext_name}")
            } else {
                format!(", {ext_name} #{imm3}")
            };
            if set_flags && rd == 31 {
                let mn = if sub { "cmp" } else { "cmn" };
                return seq(mn, format!("{}, {rm_reg}{suffix}", reg(sf, rn, true)));
            }
            let mn = match (sub, set_flags) {
                (false, false) => "add",
                (false, true) => "adds",
                (true, false) => "sub",
                (true, true) => "subs",
            };
            return seq(
                mn,
                format!(
                    "{}, {}, {rm_reg}{suffix}",
                    reg(sf, rd, !set_flags),
                    reg(sf, rn, true)
                ),
            );
        }
    }

    // Logical shifted register (includes MOV / MVN / TST aliases)
    if (w & 0x1f00_0000) == 0x0a00_0000 {
        let opc = (w >> 29) & 0x3;
        let shift_type = (w >> 22) & 0x3;
        let n = ((w >> 21) & 1) != 0;
        let imm6 = (w >> 10) & 0x3f;
        let sh_name = match shift_type {
            0 => "lsl",
            1 => "lsr",
            2 => "asr",
            _ => "ror",
        };
        let suffix = if imm6 > 0 {
            format!(", {sh_name} #{imm6}")
        } else {
            String::new()
        };
        if opc == 1 && !n && rn == 31 && imm6 == 0 && shift_type == 0 {
            return seq(
                "mov",
                format!("{}, {}", reg(sf, rd, false), reg(sf, rm, false)),
            );
        }
        if opc == 1 && n && rn == 31 {
            return seq(
                "mvn",
                format!("{}, {}{suffix}", reg(sf, rd, false), reg(sf, rm, false)),
            );
        }
        if opc == 3 && !n && rd == 31 {
            return seq(
                "tst",
                format!("{}, {}{suffix}", reg(sf, rn, false), reg(sf, rm, false)),
            );
        }
        let mn = match (opc, n) {
            (0, false) => "and",
            (0, true) => "bic",
            (1, false) => "orr",
            (1, true) => "orn",
            (2, false) => "eor",
            (2, true) => "eon",
            (3, false) => "ands",
            _ => "bics",
        };
        return seq(
            mn,
            format!(
                "{}, {}, {}{suffix}",
                reg(sf, rd, false),
                reg(sf, rn, false),
                reg(sf, rm, false)
            ),
        );
    }

    // Conditional compare: CCMN / CCMP
    if (w & 0x1fe0_0410) == 0x1a40_0000 && ((w >> 29) & 1) != 0 {
        let is_ccmp = ((w >> 30) & 1) != 0;
        let is_imm = ((w >> 11) & 1) != 0;
        let cond = (w >> 12) & 0xf;
        let nzcv = w & 0xf;
        let mn = if is_ccmp { "ccmp" } else { "ccmn" };
        let rhs = if is_imm {
            format!("#{rm}")
        } else {
            reg(sf, rm, false).to_owned()
        };
        return seq(
            mn,
            format!(
                "{}, {rhs}, #{nzcv:#x}, {}",
                reg(sf, rn, false),
                cond_name(cond)
            ),
        );
    }

    // Conditional select: CSEL / CSINC / CSINV / CSNEG (and CSET / CSETM / CINC / CINV / CNEG)
    if (w & 0x1fe0_0800) == 0x1a80_0000 && ((w >> 29) & 1) == 0 {
        let op = ((w >> 30) & 1) != 0;
        let cond = (w >> 12) & 0xf;
        let o2 = ((w >> 10) & 1) != 0;
        let dst = reg(sf, rd, false);
        if rn == 31 && rm == 31 && (cond & 0xe) != 0xe {
            let inv = cond_name(cond ^ 1);
            match (op, o2) {
                (false, true) => return seq("cset", format!("{dst}, {inv}")),
                (true, false) => return seq("csetm", format!("{dst}, {inv}")),
                _ => {}
            }
        }
        if rn == rm && rn != 31 && (cond & 0xe) != 0xe && (op || o2) {
            let inv = cond_name(cond ^ 1);
            let src = reg(sf, rn, false);
            let mn = match (op, o2) {
                (false, true) => "cinc",
                (true, false) => "cinv",
                _ => "cneg",
            };
            return seq(mn, format!("{dst}, {src}, {inv}"));
        }
        let mn = match (op, o2) {
            (false, false) => "csel",
            (false, true) => "csinc",
            (true, false) => "csinv",
            (true, true) => "csneg",
        };
        return seq(
            mn,
            format!(
                "{dst}, {}, {}, {}",
                reg(sf, rn, false),
                reg(sf, rm, false),
                cond_name(cond)
            ),
        );
    }

    // Data-processing (3-source): MADD / MSUB / MUL / MNEG / SMADDL / UMADDL / SMULH / UMULH
    if (w & 0x7f00_0000) == 0x1b00_0000 {
        let op31 = (w >> 21) & 0x7;
        let o0 = ((w >> 15) & 1) != 0;
        let ra = (w >> 10) & 0x1f;
        match (op31, o0) {
            (0, false) => {
                if ra == 31 {
                    return seq(
                        "mul",
                        format!(
                            "{}, {}, {}",
                            reg(sf, rd, false),
                            reg(sf, rn, false),
                            reg(sf, rm, false)
                        ),
                    );
                }
                return seq(
                    "madd",
                    format!(
                        "{}, {}, {}, {}",
                        reg(sf, rd, false),
                        reg(sf, rn, false),
                        reg(sf, rm, false),
                        reg(sf, ra, false)
                    ),
                );
            }
            (0, true) => {
                if ra == 31 {
                    return seq(
                        "mneg",
                        format!(
                            "{}, {}, {}",
                            reg(sf, rd, false),
                            reg(sf, rn, false),
                            reg(sf, rm, false)
                        ),
                    );
                }
                return seq(
                    "msub",
                    format!(
                        "{}, {}, {}, {}",
                        reg(sf, rd, false),
                        reg(sf, rn, false),
                        reg(sf, rm, false),
                        reg(sf, ra, false)
                    ),
                );
            }
            (1, false) if sf => {
                if ra == 31 {
                    return seq(
                        "smull",
                        format!(
                            "{}, {}, {}",
                            reg_x(rd, false),
                            reg_w(rn, false),
                            reg_w(rm, false)
                        ),
                    );
                }
                return seq(
                    "smaddl",
                    format!(
                        "{}, {}, {}, {}",
                        reg_x(rd, false),
                        reg_w(rn, false),
                        reg_w(rm, false),
                        reg_x(ra, false)
                    ),
                );
            }
            (1, true) if sf => {
                if ra == 31 {
                    return seq(
                        "smnegl",
                        format!(
                            "{}, {}, {}",
                            reg_x(rd, false),
                            reg_w(rn, false),
                            reg_w(rm, false)
                        ),
                    );
                }
                return seq(
                    "smsubl",
                    format!(
                        "{}, {}, {}, {}",
                        reg_x(rd, false),
                        reg_w(rn, false),
                        reg_w(rm, false),
                        reg_x(ra, false)
                    ),
                );
            }
            (2, false) if sf && ra == 31 => {
                return seq(
                    "smulh",
                    format!(
                        "{}, {}, {}",
                        reg_x(rd, false),
                        reg_x(rn, false),
                        reg_x(rm, false)
                    ),
                );
            }
            (5, false) if sf => {
                if ra == 31 {
                    return seq(
                        "umull",
                        format!(
                            "{}, {}, {}",
                            reg_x(rd, false),
                            reg_w(rn, false),
                            reg_w(rm, false)
                        ),
                    );
                }
                return seq(
                    "umaddl",
                    format!(
                        "{}, {}, {}, {}",
                        reg_x(rd, false),
                        reg_w(rn, false),
                        reg_w(rm, false),
                        reg_x(ra, false)
                    ),
                );
            }
            (5, true) if sf => {
                if ra == 31 {
                    return seq(
                        "umnegl",
                        format!(
                            "{}, {}, {}",
                            reg_x(rd, false),
                            reg_w(rn, false),
                            reg_w(rm, false)
                        ),
                    );
                }
                return seq(
                    "umsubl",
                    format!(
                        "{}, {}, {}, {}",
                        reg_x(rd, false),
                        reg_w(rn, false),
                        reg_w(rm, false),
                        reg_x(ra, false)
                    ),
                );
            }
            (6, false) if sf && ra == 31 => {
                return seq(
                    "umulh",
                    format!(
                        "{}, {}, {}",
                        reg_x(rd, false),
                        reg_x(rn, false),
                        reg_x(rm, false)
                    ),
                );
            }
            _ => {}
        }
    }

    // Data-processing (2-source): UDIV / SDIV / LSLV / LSRV / ASRV / RORV
    if (w & 0x5fe0_0000) == 0x1ac0_0000 {
        let opcode = (w >> 10) & 0x3f;
        let mn = match opcode {
            2 => Some("udiv"),
            3 => Some("sdiv"),
            8 => Some("lsl"),
            9 => Some("lsr"),
            10 => Some("asr"),
            11 => Some("ror"),
            _ => None,
        };
        if let Some(mn) = mn {
            return seq(
                mn,
                format!(
                    "{}, {}, {}",
                    reg(sf, rd, false),
                    reg(sf, rn, false),
                    reg(sf, rm, false)
                ),
            );
        }
    }

    // Data-processing (1-source): RBIT / REV16 / REV32 / REV / CLZ / CLS
    if (w & 0x5fe0_0000) == 0x5ac0_0000 && rm == 0 {
        let opcode = (w >> 10) & 0x3f;
        let mn = match opcode {
            0 => Some("rbit"),
            1 => Some("rev16"),
            2 => Some(if sf { "rev32" } else { "rev" }),
            3 if sf => Some("rev"),
            4 => Some("clz"),
            5 => Some("cls"),
            _ => None,
        };
        if let Some(mn) = mn {
            return seq(
                mn,
                format!("{}, {}", reg(sf, rd, false), reg(sf, rn, false)),
            );
        }
    }

    // GP Literal PC-relative LDR / LDRSW
    if (w & 0x3b00_0000) == 0x1800_0000 && ((w >> 26) & 1) == 0 {
        let opc = (w >> 30) & 0x3;
        let imm19 = sign_extend((w >> 5) & 0x7ffff, 19) * 4;
        let target = branch_target(address, imm19);
        let pair = match opc {
            0 => Some(("ldr", false)),
            1 => Some(("ldr", true)),
            2 => Some(("ldrsw", true)),
            _ => None,
        };
        if let Some((mn, is_64)) = pair {
            return (
                mn.into(),
                format!("{}, {target:#x}", reg(is_64, rd, false)),
                ControlFlow::Sequential,
                vec![(InstructionReferenceKind::MemoryOperand, target)],
            );
        }
    }

    // Load-Acquire / Store-Release / Exclusive / CAS
    if (w & 0x3f00_0000) == 0x0800_0000 {
        let size = (w >> 30) & 0x3;
        let sz_sfx = match size {
            0 => "b",
            1 => "h",
            _ => "",
        };
        let is_64 = size == 3;
        if (w & 0x3fa0_7c00) == 0x08a0_7c00 {
            let acq = ((w >> 22) & 1) != 0;
            let rel = ((w >> 15) & 1) != 0;
            let ord = match (acq, rel) {
                (false, false) => "",
                (true, false) => "a",
                (false, true) => "l",
                (true, true) => "al",
            };
            return seq(
                &format!("cas{ord}{sz_sfx}"),
                format!(
                    "{}, {}, [{}]",
                    reg(is_64, rm, false),
                    reg(is_64, rd, false),
                    reg_x(rn, true)
                ),
            );
        }
        if ((w >> 21) & 1) == 0 {
            let o2 = ((w >> 23) & 1) != 0;
            let l = ((w >> 22) & 1) != 0;
            let o0 = ((w >> 15) & 1) != 0;
            let base = reg_x(rn, true);
            match (o2, l, o0) {
                (true, true, true) => {
                    return seq(
                        &format!("ldar{sz_sfx}"),
                        format!("{}, [{base}]", reg(is_64, rd, false)),
                    );
                }
                (true, false, true) => {
                    return seq(
                        &format!("stlr{sz_sfx}"),
                        format!("{}, [{base}]", reg(is_64, rd, false)),
                    );
                }
                (false, true, ord) => {
                    let prefix = if ord { "ldaxr" } else { "ldxr" };
                    return seq(
                        &format!("{prefix}{sz_sfx}"),
                        format!("{}, [{base}]", reg(is_64, rd, false)),
                    );
                }
                (false, false, ord) => {
                    let prefix = if ord { "stlxr" } else { "stxr" };
                    return seq(
                        &format!("{prefix}{sz_sfx}"),
                        format!("{}, {}, [{base}]", reg_w(rm, false), reg(is_64, rd, false)),
                    );
                }
                _ => {}
            }
        }
    }

    // GP Load/store pair (STP / LDP / STNP / LDNP / LDPSW)
    if (w & 0x3a00_0000) == 0x2800_0000 && ((w >> 26) & 1) == 0 {
        let opc = (w >> 30) & 0x3;
        let load = ((w >> 22) & 1) != 0;
        let mode = (w >> 23) & 0x3;
        let rt2 = (w >> 10) & 0x1f;
        let imm7 = sign_extend((w >> 15) & 0x7f, 7);
        if opc == 0 || opc == 2 || (opc == 1 && load && mode != 0) {
            let is_64 = opc >= 1;
            let scale = if opc == 2 { 8 } else { 4 };
            let off = imm7 * scale;
            let mn = match (opc, mode, load) {
                (1, _, true) => "ldpsw",
                (_, 0, false) => "stnp",
                (_, 0, true) => "ldnp",
                (_, _, false) => "stp",
                (_, _, true) => "ldp",
            };
            let base = reg_x(rn, true);
            let addr = match mode {
                1 => format!("[{base}], #{off}"),
                3 => format!("[{base}, #{off}]!"),
                _ if off == 0 => format!("[{base}]"),
                _ => format!("[{base}, #{off}]"),
            };
            return seq(
                mn,
                format!(
                    "{}, {}, {addr}",
                    reg(is_64, rd, false),
                    reg(is_64, rt2, false)
                ),
            );
        }
    }

    // GP Load/store register unsigned immediate
    if (w & 0x3b00_0000) == 0x3900_0000 && ((w >> 26) & 1) == 0 {
        let size = (w >> 30) & 0x3;
        let opc = (w >> 22) & 0x3;
        let imm12 = u64::from((w >> 10) & 0xfff) << size;
        let pair = match (size, opc) {
            (0, 0) => Some(("strb", false)),
            (0, 1) => Some(("ldrb", false)),
            (0, 2) => Some(("ldrsb", true)),
            (0, 3) => Some(("ldrsb", false)),
            (1, 0) => Some(("strh", false)),
            (1, 1) => Some(("ldrh", false)),
            (1, 2) => Some(("ldrsh", true)),
            (1, 3) => Some(("ldrsh", false)),
            (2, 0) => Some(("str", false)),
            (2, 1) => Some(("ldr", false)),
            (2, 2) => Some(("ldrsw", true)),
            (3, 0) => Some(("str", true)),
            (3, 1) => Some(("ldr", true)),
            _ => None,
        };
        if let Some((mn, is_64)) = pair {
            let base = reg_x(rn, true);
            let addr = if imm12 == 0 {
                format!("[{base}]")
            } else {
                format!("[{base}, #{imm12:#x}]")
            };
            return seq(mn, format!("{}, {addr}", reg(is_64, rd, false)));
        }
    }

    // GP Load/store unscaled / post-index / pre-index / register-offset / LSE atomics
    if (w & 0x3b00_0000) == 0x3800_0000 && ((w >> 26) & 1) == 0 {
        let size = (w >> 30) & 0x3;
        let opc = (w >> 22) & 0x3;
        let bit21 = ((w >> 21) & 1) != 0;
        let op2 = (w >> 10) & 0x3;
        let base = reg_x(rn, true);

        // LSE Atomic memory operations (LDADD / LDCLR / LDEOR / LDSET / SWP)
        if bit21 && op2 == 0 {
            let acq = (opc & 2) != 0;
            let rel = (opc & 1) != 0 && rd != 31;
            let op_code = (w >> 12) & 0xf;
            let stem = match op_code {
                0 => Some("ldadd"),
                1 => Some("ldclr"),
                2 => Some("ldeor"),
                3 => Some("ldset"),
                4 => Some("ldsmax"),
                5 => Some("ldsmin"),
                6 => Some("ldumax"),
                7 => Some("ldumin"),
                8 => Some("swp"),
                _ => None,
            };
            if let Some(stem) = stem {
                let ord = match (acq, rel) {
                    (false, false) => "",
                    (true, false) => "a",
                    (false, true) => "l",
                    (true, true) => "al",
                };
                let sz_sfx = match size {
                    0 => "b",
                    1 => "h",
                    _ => "",
                };
                let is_64 = size == 3;
                return seq(
                    &format!("{stem}{ord}{sz_sfx}"),
                    format!(
                        "{}, {}, [{base}]",
                        reg(is_64, rm, false),
                        reg(is_64, rd, false)
                    ),
                );
            }
        }

        let pair = match (size, opc) {
            (0, 0) => Some(("strb", "sturb", false)),
            (0, 1) => Some(("ldrb", "ldurb", false)),
            (0, 2) => Some(("ldrsb", "ldursb", true)),
            (0, 3) => Some(("ldrsb", "ldursb", false)),
            (1, 0) => Some(("strh", "sturh", false)),
            (1, 1) => Some(("ldrh", "ldurh", false)),
            (1, 2) => Some(("ldrsh", "ldursh", true)),
            (1, 3) => Some(("ldrsh", "ldursh", false)),
            (2, 0) => Some(("str", "stur", false)),
            (2, 1) => Some(("ldr", "ldur", false)),
            (2, 2) => Some(("ldrsw", "ldursw", true)),
            (3, 0) => Some(("str", "stur", true)),
            (3, 1) => Some(("ldr", "ldur", true)),
            _ => None,
        };
        if let Some((mn_idx, mn_unscaled, is_64)) = pair {
            if bit21 && op2 == 2 {
                let option = (w >> 13) & 0x7;
                let s_bit = ((w >> 12) & 1) != 0;
                let idx_reg = if (option & 1) == 1 {
                    reg_x(rm, false)
                } else {
                    reg_w(rm, false)
                };
                let ext = match (option, s_bit) {
                    (0b010, false) => Some(", uxtw".to_owned()),
                    (0b010, true) => Some(format!(", uxtw #{size}")),
                    (0b011, false) => Some(String::new()),
                    (0b011, true) => Some(format!(", lsl #{size}")),
                    (0b110, false) => Some(", sxtw".to_owned()),
                    (0b110, true) => Some(format!(", sxtw #{size}")),
                    (0b111, false) => Some(", sxtx".to_owned()),
                    (0b111, true) => Some(format!(", sxtx #{size}")),
                    _ => None,
                };
                if let Some(ext) = ext {
                    return seq(
                        mn_idx,
                        format!("{}, [{base}, {idx_reg}{ext}]", reg(is_64, rd, false)),
                    );
                }
            } else if !bit21 && op2 != 2 {
                let simm9 = sign_extend((w >> 12) & 0x1ff, 9);
                let (mn, addr) = match op2 {
                    0 => (
                        mn_unscaled,
                        if simm9 == 0 {
                            format!("[{base}]")
                        } else {
                            format!("[{base}, #{simm9}]")
                        },
                    ),
                    1 => (mn_idx, format!("[{base}], #{simm9}")),
                    _ => (mn_idx, format!("[{base}, #{simm9}]!")),
                };
                return seq(mn, format!("{}, {addr}", reg(is_64, rd, false)));
            }
        }
    }

    // SIMD & Floating-Point instructions
    if let Some(decoded) = simd::decode_simd_or_fp(address, w) {
        return decoded;
    }

    // Fallback: valid 4-byte A64 word not in the decoded subset
    (
        ".inst".into(),
        format!("{w:#010x}"),
        ControlFlow::Sequential,
        Vec::new(),
    )
}

#[cfg(test)]
mod tests;
