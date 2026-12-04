use std::sync::Arc;

use super::{
    ControlFlow, InstructionReferenceKind, InstructionToken, InstructionTokenKind, RawDecode,
};
use crate::ByteOrder;
use crate::unwind::RegisterFile;

const A64_LEN: usize = 4;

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
        _registers: Option<&RegisterFile>,
    ) -> RawDecode {
        let Some(word_bytes) = bytes
            .get(..A64_LEN)
            .and_then(|s| <[u8; 4]>::try_from(s).ok())
        else {
            return RawDecode::Incomplete;
        };
        let word = u32::from_le_bytes(word_bytes);
        let (mnemonic, operands, flow, references) = decode_a64(address, word);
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
            indirect: None,
        }
    }
}

fn tok(kind: InstructionTokenKind, text: impl Into<Arc<str>>) -> InstructionToken {
    InstructionToken {
        kind,
        text: text.into(),
    }
}

fn reg_x(r: u32, sp: bool) -> &'static str {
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

fn reg(sf: bool, r: u32, sp: bool) -> &'static str {
    if sf { reg_x(r, sp) } else { reg_w(r, sp) }
}

fn cond_name(c: u32) -> &'static str {
    const C: [&str; 16] = [
        "eq", "ne", "cs", "cc", "mi", "pl", "vs", "vc", "hi", "ls", "ge", "lt", "gt", "le", "al",
        "nv",
    ];
    C.get((c & 0xf) as usize).copied().unwrap_or("al")
}

fn sign_extend(value: u32, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((i64::from(value)) << shift) >> shift
}

const fn branch_target(address: u64, offset: i64) -> u64 {
    address.wrapping_add_signed(offset)
}

#[expect(
    clippy::too_many_lines,
    reason = "decodes the main AArch64 fixed-width instruction groups in one flat dispatcher"
)]
fn decode_a64(
    address: u64,
    w: u32,
) -> (
    String,
    String,
    ControlFlow,
    Vec<(InstructionReferenceKind, u64)>,
) {
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let sf = (w >> 31) != 0;

    // System / NOP / RET / BR / BLR / BRK / SVC
    if w == 0xd503_201f {
        return (
            "nop".into(),
            String::new(),
            ControlFlow::Sequential,
            Vec::new(),
        );
    }
    if (w & 0xffff_fc1f) == 0xd65f_0000 {
        let ops = if rn == 30 {
            String::new()
        } else {
            reg_x(rn, false).into()
        };
        return ("ret".into(), ops, ControlFlow::Return, Vec::new());
    }
    if (w & 0xffff_fc1f) == 0xd61f_0000 {
        return (
            "br".into(),
            reg_x(rn, false).into(),
            ControlFlow::IndirectJump,
            Vec::new(),
        );
    }
    if (w & 0xffff_fc1f) == 0xd63f_0000 {
        return (
            "blr".into(),
            reg_x(rn, false).into(),
            ControlFlow::IndirectCall,
            Vec::new(),
        );
    }
    if (w & 0xffe0_001f) == 0xd420_0000 {
        let imm16 = (w >> 5) & 0xffff;
        return (
            "brk".into(),
            format!("#{imm16:#x}"),
            ControlFlow::Interrupt,
            Vec::new(),
        );
    }
    if (w & 0xffe0_001f) == 0xd400_0001 {
        let imm16 = (w >> 5) & 0xffff;
        return (
            "svc".into(),
            format!("#{imm16:#x}"),
            ControlFlow::Interrupt,
            Vec::new(),
        );
    }

    // Unconditional branch immediate: B / BL
    if (w & 0x7c00_0000) == 0x1400_0000 {
        let is_bl = (w >> 31) != 0;
        let target = branch_target(address, sign_extend(w & 0x03ff_ffff, 26) * 4);
        let mn = if is_bl { "bl" } else { "b" };
        let flow = if is_bl {
            ControlFlow::Call
        } else {
            ControlFlow::Jump
        };
        return (
            mn.into(),
            format!("{target:#x}"),
            flow,
            vec![(InstructionReferenceKind::BranchTarget, target)],
        );
    }

    // Conditional branch immediate: B.<cond>
    if (w & 0xff00_0010) == 0x5400_0000 {
        let target = branch_target(address, sign_extend((w >> 5) & 0x7ffff, 19) * 4);
        return (
            format!("b.{}", cond_name(w & 0xf)),
            format!("{target:#x}"),
            ControlFlow::ConditionalJump,
            vec![(InstructionReferenceKind::BranchTarget, target)],
        );
    }

    // Compare & branch: CBZ / CBNZ
    if (w & 0x7e00_0000) == 0x3400_0000 {
        let nz = ((w >> 24) & 1) != 0;
        let target = branch_target(address, sign_extend((w >> 5) & 0x7ffff, 19) * 4);
        let mn = if nz { "cbnz" } else { "cbz" };
        return (
            mn.into(),
            format!("{}, {target:#x}", reg(sf, rd, false)),
            ControlFlow::ConditionalJump,
            vec![(InstructionReferenceKind::BranchTarget, target)],
        );
    }

    // Test & branch: TBZ / TBNZ
    if (w & 0x7e00_0000) == 0x3600_0000 {
        let nz = ((w >> 24) & 1) != 0;
        let bit = (((w >> 31) & 1) << 5) | ((w >> 19) & 0x1f);
        let target = branch_target(address, sign_extend((w >> 5) & 0x3fff, 14) * 4);
        let mn = if nz { "tbnz" } else { "tbz" };
        return (
            mn.into(),
            format!("{}, #{bit}, {target:#x}", reg(bit >= 32, rd, false)),
            ControlFlow::ConditionalJump,
            vec![(InstructionReferenceKind::BranchTarget, target)],
        );
    }

    // PC-relative: ADR / ADRP
    if (w & 0x1f00_0000) == 0x1000_0000 {
        let is_adrp = (w >> 31) != 0;
        let immlo = (w >> 29) & 0x3;
        let immhi = (w >> 5) & 0x7ffff;
        let imm = sign_extend((immhi << 2) | immlo, 21);
        let (mn, target) = if is_adrp {
            ("adrp", (address & !0xfff).wrapping_add_signed(imm << 12))
        } else {
            ("adr", address.wrapping_add_signed(imm))
        };
        return (
            mn.into(),
            format!("{}, {target:#x}", reg_x(rd, false)),
            ControlFlow::Sequential,
            vec![(InstructionReferenceKind::MemoryOperand, target)],
        );
    }

    // Add/subtract immediate
    if (w & 0x1f80_0000) == 0x1100_0000 {
        let sub = ((w >> 30) & 1) != 0;
        let set_flags = ((w >> 29) & 1) != 0;
        let sh = ((w >> 22) & 1) != 0;
        let imm12 = (w >> 10) & 0xfff;
        let shift = if sh { ", lsl #12" } else { "" };
        if !sub && !set_flags && imm12 == 0 && !sh && (rd == 31 || rn == 31) {
            return (
                "mov".into(),
                format!("{}, {}", reg(sf, rd, true), reg(sf, rn, true)),
                ControlFlow::Sequential,
                Vec::new(),
            );
        }
        if set_flags && rd == 31 {
            let mn = if sub { "cmp" } else { "cmn" };
            return (
                mn.into(),
                format!("{}, #{imm12:#x}{shift}", reg(sf, rn, true)),
                ControlFlow::Sequential,
                Vec::new(),
            );
        }
        let mn = match (sub, set_flags) {
            (false, false) => "add",
            (false, true) => "adds",
            (true, false) => "sub",
            (true, true) => "subs",
        };
        return (
            mn.into(),
            format!(
                "{}, {}, #{imm12:#x}{shift}",
                reg(sf, rd, !set_flags),
                reg(sf, rn, true)
            ),
            ControlFlow::Sequential,
            Vec::new(),
        );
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
            return (
                mn.into(),
                format!("{}, #{imm16:#x}{shift}", reg(sf, rd, false)),
                ControlFlow::Sequential,
                Vec::new(),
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
            return (
                mn.into(),
                format!("{}, {}{suffix}", reg(sf, rn, false), reg(sf, rm, false)),
                ControlFlow::Sequential,
                Vec::new(),
            );
        }
        let mn = match (sub, set_flags) {
            (false, false) => "add",
            (false, true) => "adds",
            (true, false) => "sub",
            (true, true) => "subs",
        };
        return (
            mn.into(),
            format!(
                "{}, {}, {}{suffix}",
                reg(sf, rd, false),
                reg(sf, rn, false),
                reg(sf, rm, false)
            ),
            ControlFlow::Sequential,
            Vec::new(),
        );
    }

    // Logical shifted register (includes MOV register alias: ORR rd, xzr, rm)
    if (w & 0x1f00_0000) == 0x0a00_0000 {
        let opc = (w >> 29) & 0x3;
        let n = ((w >> 21) & 1) != 0;
        let imm6 = (w >> 10) & 0x3f;
        if opc == 1 && !n && rn == 31 && imm6 == 0 {
            return (
                "mov".into(),
                format!("{}, {}", reg(sf, rd, false), reg(sf, rm, false)),
                ControlFlow::Sequential,
                Vec::new(),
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
        return (
            mn.into(),
            format!(
                "{}, {}, {}",
                reg(sf, rd, false),
                reg(sf, rn, false),
                reg(sf, rm, false)
            ),
            ControlFlow::Sequential,
            Vec::new(),
        );
    }

    // Load/store pair (STP / LDP)
    if (w & 0x3a00_0000) == 0x2800_0000 && ((w >> 26) & 1) == 0 {
        let opc = (w >> 30) & 0x3;
        let load = ((w >> 22) & 1) != 0;
        let mode = (w >> 23) & 0x3;
        let rt2 = (w >> 10) & 0x1f;
        let imm7 = sign_extend((w >> 15) & 0x7f, 7);
        let is_64 = opc >= 2;
        let scale = if is_64 { 8 } else { 4 };
        let off = imm7 * scale;
        let mn = if load { "ldp" } else { "stp" };
        let base = reg_x(rn, true);
        let addr = match mode {
            1 => format!("[{base}], #{off}"),
            2 => {
                if off == 0 {
                    format!("[{base}]")
                } else {
                    format!("[{base}, #{off}]")
                }
            }
            3 => format!("[{base}, #{off}]!"),
            _ => format!("[{base}, #{off}]"),
        };
        return (
            mn.into(),
            format!(
                "{}, {}, {addr}",
                reg(is_64, rd, false),
                reg(is_64, rt2, false)
            ),
            ControlFlow::Sequential,
            Vec::new(),
        );
    }

    // Load/store register unsigned immediate (LDR / STR / LDRB / STRB / LDRH / STRH)
    if (w & 0x3b00_0000) == 0x3900_0000 && ((w >> 26) & 1) == 0 {
        let size = (w >> 30) & 0x3;
        let opc = (w >> 22) & 0x3;
        let imm12 = u64::from((w >> 10) & 0xfff) << size;
        let (mn, is_64) = match (size, opc) {
            (0, 0) => ("strb", false),
            (0, 1) => ("ldrb", false),
            (1, 0) => ("strh", false),
            (1, 1) => ("ldrh", false),
            (2, 0) => ("str", false),
            (2, 1) => ("ldr", false),
            (2, 2) => ("ldrsw", true),
            (3, 0) => ("str", true),
            (3, 1) => ("ldr", true),
            _ => (".inst", true),
        };
        if mn != ".inst" {
            let base = reg_x(rn, true);
            let addr = if imm12 == 0 {
                format!("[{base}]")
            } else {
                format!("[{base}, #{imm12:#x}]")
            };
            return (
                mn.into(),
                format!("{}, {addr}", reg(is_64, rd, false)),
                ControlFlow::Sequential,
                Vec::new(),
            );
        }
    }

    // Fallback: valid 4-byte A64 word not in the decoded subset
    (
        ".inst".into(),
        format!("{w:#010x}"),
        ControlFlow::Sequential,
        Vec::new(),
    )
}
