use super::super::{ControlFlow, InstructionReferenceKind};
use super::{Decoded, branch_target, format_pair_addr, reg, reg_w, reg_x, seq, sign_extend};
use crate::aarch64::{Insn, PairIndex};

pub(super) fn decode(address: u64, w: u32, insn: Insn) -> Option<Decoded> {
    decode_literal(address, w, insn)
        .or_else(|| decode_atomic_exclusive(w))
        .or_else(|| decode_pair(w, insn))
        .or_else(|| decode_unsigned_imm(w))
        .or_else(|| decode_unscaled_indexed_or_lse(w))
}

fn decode_literal(address: u64, w: u32, insn: Insn) -> Option<Decoded> {
    let Insn::LdrLit { size, rt, offset } = insn else {
        return None;
    };
    let opc = (w >> 30) & 0x3;
    let (mn, is_64) = if opc == 2 {
        ("ldrsw", true)
    } else {
        ("ldr", size == 8)
    };
    let target = branch_target(address, offset);
    Some((
        mn.into(),
        format!("{}, {target:#x}", reg(is_64, u32::from(rt), false)),
        ControlFlow::Sequential,
        vec![(InstructionReferenceKind::MemoryOperand, target)],
    ))
}

fn decode_atomic_exclusive(w: u32) -> Option<Decoded> {
    if (w & 0x3f00_0000) != 0x0800_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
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
        return Some(seq(
            &format!("cas{ord}{sz_sfx}"),
            format!(
                "{}, {}, [{}]",
                reg(is_64, rm, false),
                reg(is_64, rd, false),
                reg_x(rn, true)
            ),
        ));
    }

    if ((w >> 21) & 1) != 0 {
        return None;
    }
    let o2 = ((w >> 23) & 1) != 0;
    let l = ((w >> 22) & 1) != 0;
    let o0 = ((w >> 15) & 1) != 0;
    let base = reg_x(rn, true);
    match (o2, l, o0) {
        (true, true, true) => Some(seq(
            &format!("ldar{sz_sfx}"),
            format!("{}, [{base}]", reg(is_64, rd, false)),
        )),
        (true, false, true) => Some(seq(
            &format!("stlr{sz_sfx}"),
            format!("{}, [{base}]", reg(is_64, rd, false)),
        )),
        (false, true, ord) => {
            let prefix = if ord { "ldaxr" } else { "ldxr" };
            Some(seq(
                &format!("{prefix}{sz_sfx}"),
                format!("{}, [{base}]", reg(is_64, rd, false)),
            ))
        }
        (false, false, ord) => {
            let prefix = if ord { "stlxr" } else { "stxr" };
            Some(seq(
                &format!("{prefix}{sz_sfx}"),
                format!("{}, {}, [{base}]", reg_w(rm, false), reg(is_64, rd, false)),
            ))
        }
        _ => None,
    }
}

fn decode_pair(w: u32, insn: Insn) -> Option<Decoded> {
    match insn {
        Insn::Stp {
            sf,
            rt,
            rt2,
            rn,
            offset,
            mode,
        } => {
            let addr = format_pair_addr(reg_x(u32::from(rn), true), mode, offset);
            return Some(seq(
                "stp",
                format!(
                    "{}, {}, {addr}",
                    reg(sf, u32::from(rt), false),
                    reg(sf, u32::from(rt2), false)
                ),
            ));
        }
        Insn::Ldp {
            sf,
            rt,
            rt2,
            rn,
            offset,
            mode,
        } => {
            let addr = format_pair_addr(reg_x(u32::from(rn), true), mode, offset);
            return Some(seq(
                "ldp",
                format!(
                    "{}, {}, {addr}",
                    reg(sf, u32::from(rt), false),
                    reg(sf, u32::from(rt2), false)
                ),
            ));
        }
        _ => {}
    }

    if (w & 0x3a00_0000) != 0x2800_0000 || ((w >> 26) & 1) != 0 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let opc = (w >> 30) & 0x3;
    let load = ((w >> 22) & 1) != 0;
    let mode_bits = (w >> 23) & 0x3;
    let rt2 = (w >> 10) & 0x1f;
    let imm7 = sign_extend((w >> 15) & 0x7f, 7);

    // Remaining GP pair encodings not covered by Insn::{Stp, Ldp}:
    // non-temporal pairs (STNP/LDNP, mode == 0) and signed word pair load (LDPSW, opc == 1).
    let (mn, is_64, scale, mode) = match (opc, mode_bits, load) {
        (0, 0, false) => ("stnp", false, 4, PairIndex::SignedOffset),
        (0, 0, true) => ("ldnp", false, 4, PairIndex::SignedOffset),
        (2, 0, false) => ("stnp", true, 8, PairIndex::SignedOffset),
        (2, 0, true) => ("ldnp", true, 8, PairIndex::SignedOffset),
        (1, 1, true) => ("ldpsw", true, 4, PairIndex::PostIndex),
        (1, 2, true) => ("ldpsw", true, 4, PairIndex::SignedOffset),
        (1, 3, true) => ("ldpsw", true, 4, PairIndex::PreIndex),
        _ => return None,
    };
    let addr = format_pair_addr(reg_x(rn, true), mode, imm7 * scale);
    Some(seq(
        mn,
        format!(
            "{}, {}, {addr}",
            reg(is_64, rd, false),
            reg(is_64, rt2, false)
        ),
    ))
}

fn decode_unsigned_imm(w: u32) -> Option<Decoded> {
    if (w & 0x3b00_0000) != 0x3900_0000 || ((w >> 26) & 1) != 0 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let size = (w >> 30) & 0x3;
    let opc = (w >> 22) & 0x3;
    let imm12 = u64::from((w >> 10) & 0xfff) << size;
    let (mn, is_64) = match (size, opc) {
        (0, 0) => ("strb", false),
        (0, 1) => ("ldrb", false),
        (0, 2) => ("ldrsb", true),
        (0, 3) => ("ldrsb", false),
        (1, 0) => ("strh", false),
        (1, 1) => ("ldrh", false),
        (1, 2) => ("ldrsh", true),
        (1, 3) => ("ldrsh", false),
        (2, 0) => ("str", false),
        (2, 1) => ("ldr", false),
        (2, 2) => ("ldrsw", true),
        (3, 0) => ("str", true),
        (3, 1) => ("ldr", true),
        _ => return None,
    };
    let base = reg_x(rn, true);
    let addr = if imm12 == 0 {
        format!("[{base}]")
    } else {
        format!("[{base}, #{imm12:#x}]")
    };
    Some(seq(mn, format!("{}, {addr}", reg(is_64, rd, false))))
}

fn decode_lse_atomic(w: u32, size: u32, opc: u32, base: &str) -> Option<Decoded> {
    let rd = w & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let acq = (opc & 2) != 0;
    let rel = (opc & 1) != 0 && rd != 31;
    let op_code = (w >> 12) & 0xf;
    let stem = match op_code {
        0 => "ldadd",
        1 => "ldclr",
        2 => "ldeor",
        3 => "ldset",
        4 => "ldsmax",
        5 => "ldsmin",
        6 => "ldumax",
        7 => "ldumin",
        8 => "swp",
        _ => return None,
    };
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
    Some(seq(
        &format!("{stem}{ord}{sz_sfx}"),
        format!(
            "{}, {}, [{base}]",
            reg(is_64, rm, false),
            reg(is_64, rd, false)
        ),
    ))
}

fn decode_unscaled_indexed_or_lse(w: u32) -> Option<Decoded> {
    if (w & 0x3b00_0000) != 0x3800_0000 || ((w >> 26) & 1) != 0 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let size = (w >> 30) & 0x3;
    let opc = (w >> 22) & 0x3;
    let bit21 = ((w >> 21) & 1) != 0;
    let op2 = (w >> 10) & 0x3;
    let base = reg_x(rn, true);

    if bit21 && op2 == 0 {
        return decode_lse_atomic(w, size, opc, base);
    }

    let (mn_idx, mn_unscaled, is_64) = match (size, opc) {
        (0, 0) => ("strb", "sturb", false),
        (0, 1) => ("ldrb", "ldurb", false),
        (0, 2) => ("ldrsb", "ldursb", true),
        (0, 3) => ("ldrsb", "ldursb", false),
        (1, 0) => ("strh", "sturh", false),
        (1, 1) => ("ldrh", "ldurh", false),
        (1, 2) => ("ldrsh", "ldursh", true),
        (1, 3) => ("ldrsh", "ldursh", false),
        (2, 0) => ("str", "stur", false),
        (2, 1) => ("ldr", "ldur", false),
        (2, 2) => ("ldrsw", "ldursw", true),
        (3, 0) => ("str", "stur", true),
        (3, 1) => ("ldr", "ldur", true),
        _ => return None,
    };

    if bit21 && op2 == 2 {
        let option = (w >> 13) & 0x7;
        let s_bit = ((w >> 12) & 1) != 0;
        let idx_reg = if (option & 1) == 1 {
            reg_x(rm, false)
        } else {
            reg_w(rm, false)
        };
        let ext = match (option, s_bit) {
            (0b010, false) => ", uxtw".to_owned(),
            (0b010, true) => format!(", uxtw #{size}"),
            (0b011, false) => String::new(),
            (0b011, true) => format!(", lsl #{size}"),
            (0b110, false) => ", sxtw".to_owned(),
            (0b110, true) => format!(", sxtw #{size}"),
            (0b111, false) => ", sxtx".to_owned(),
            (0b111, true) => format!(", sxtx #{size}"),
            _ => return None,
        };
        return Some(seq(
            mn_idx,
            format!("{}, [{base}, {idx_reg}{ext}]", reg(is_64, rd, false)),
        ));
    }

    if !bit21 && op2 != 2 {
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
        return Some(seq(mn, format!("{}, {addr}", reg(is_64, rd, false))));
    }

    None
}
