use super::{Decoded, reg, reg_w, seq};
use crate::aarch64::Insn;

pub(super) fn decode(w: u32, insn: Insn) -> Option<Decoded> {
    decode_move_wide(insn)
        .or_else(|| decode_add_sub_imm(w))
        .or_else(|| decode_logical_imm(w))
        .or_else(|| decode_bitfield(w))
        .or_else(|| decode_extract(w))
}

fn decode_move_wide(insn: Insn) -> Option<Decoded> {
    let (mn, sf, rd, imm, shift) = match insn {
        Insn::Movn { sf, rd, imm, shift } => ("movn", sf, rd, imm, shift),
        Insn::Movz { sf, rd, imm, shift } => ("movz", sf, rd, imm, shift),
        Insn::Movk { sf, rd, imm, shift } => ("movk", sf, rd, imm, shift),
        _ => return None,
    };
    let shift_str = if shift > 0 {
        format!(", lsl #{shift}")
    } else {
        String::new()
    };
    Some(seq(
        mn,
        format!("{}, #{imm:#x}{shift_str}", reg(sf, u32::from(rd), false)),
    ))
}

fn decode_add_sub_imm(w: u32) -> Option<Decoded> {
    if (w & 0x1f80_0000) != 0x1100_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let sf = (w >> 31) != 0;
    let sub = ((w >> 30) & 1) != 0;
    let set_flags = ((w >> 29) & 1) != 0;
    let sh = ((w >> 22) & 1) != 0;
    let imm12 = (w >> 10) & 0xfff;
    let shift = if sh { ", lsl #12" } else { "" };

    if !sub && !set_flags && imm12 == 0 && !sh && (rd == 31 || rn == 31) {
        return Some(seq(
            "mov",
            format!("{}, {}", reg(sf, rd, true), reg(sf, rn, true)),
        ));
    }
    if set_flags && rd == 31 {
        let mn = if sub { "cmp" } else { "cmn" };
        return Some(seq(
            mn,
            format!("{}, #{imm12:#x}{shift}", reg(sf, rn, true)),
        ));
    }
    let mn = match (sub, set_flags) {
        (false, false) => "add",
        (false, true) => "adds",
        (true, false) => "sub",
        (true, true) => "subs",
    };
    Some(seq(
        mn,
        format!(
            "{}, {}, #{imm12:#x}{shift}",
            reg(sf, rd, !set_flags),
            reg(sf, rn, true)
        ),
    ))
}

fn decode_logical_imm(w: u32) -> Option<Decoded> {
    if (w & 0x1f80_0000) != 0x1200_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let sf = (w >> 31) != 0;
    let opc = (w >> 29) & 0x3;
    let n = (w >> 22) & 1;
    let r_bits = (w >> 16) & 0x3f;
    let s_bits = (w >> 10) & 0x3f;
    let imm = decode_bit_mask(sf, n, s_bits, r_bits)?;

    if opc == 1 && rn == 31 {
        return Some(seq("mov", format!("{}, #{imm:#x}", reg(sf, rd, true))));
    }
    if opc == 3 && rd == 31 {
        return Some(seq("tst", format!("{}, #{imm:#x}", reg(sf, rn, false))));
    }
    let mn = match opc {
        0 => "and",
        1 => "orr",
        2 => "eor",
        _ => "ands",
    };
    Some(seq(
        mn,
        format!(
            "{}, {}, #{imm:#x}",
            reg(sf, rd, opc != 3),
            reg(sf, rn, false)
        ),
    ))
}

fn decode_bitfield(w: u32) -> Option<Decoded> {
    if (w & 0x1f80_0000) != 0x1300_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let sf = (w >> 31) != 0;
    let opc = (w >> 29) & 0x3;
    let n = ((w >> 22) & 1) != 0;
    let r_bits = (w >> 16) & 0x3f;
    let s_bits = (w >> 10) & 0x3f;
    let max_s = if sf { 63 } else { 31 };
    if sf != n || opc > 2 || r_bits > max_s || s_bits > max_s {
        return None;
    }
    let reg_bits = max_s + 1;
    let dst = reg(sf, rd, false);
    let src = reg(sf, rn, false);

    let decoded = match opc {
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
    Some(decoded)
}

fn decode_extract(w: u32) -> Option<Decoded> {
    if (w & 0x1f80_0000) != 0x1380_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let sf = (w >> 31) != 0;
    let op21 = (w >> 29) & 0x3;
    let n = ((w >> 22) & 1) != 0;
    let o0 = ((w >> 21) & 1) != 0;
    let imms = (w >> 10) & 0x3f;
    if op21 != 0 || sf != n || o0 || (!sf && imms >= 32) {
        return None;
    }
    if rn == rm {
        return Some(seq(
            "ror",
            format!("{}, {}, #{imms}", reg(sf, rd, false), reg(sf, rn, false)),
        ));
    }
    Some(seq(
        "extr",
        format!(
            "{}, {}, {}, #{imms}",
            reg(sf, rd, false),
            reg(sf, rn, false),
            reg(sf, rm, false)
        ),
    ))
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
