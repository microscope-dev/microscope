use super::super::{Decoded, reg, reg_x, seq};
use super::{fp_reg, ftype_size, v_reg};

pub(super) fn decode(w: u32) -> Option<Decoded> {
    decode_int_conv_or_fmov(w).or_else(|| decode_data_processing(w))
}

fn decode_int_conv_or_fmov(w: u32) -> Option<Decoded> {
    if (w & 0x5f20_fc00) != 0x1e20_0000 {
        return None;
    }
    let s_bit = ((w >> 29) & 1) != 0;
    if s_bit {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let sf = ((w >> 31) & 1) != 0;
    let ftype = (w >> 22) & 0x3;
    let rmode = (w >> 19) & 0x3;
    let opcode = (w >> 16) & 0x7;

    if ftype == 2 && sf && rmode == 1 {
        return match opcode {
            6 => Some(seq(
                "fmov",
                format!("{}, {}.d[1]", reg_x(rd, false), v_reg(rn)),
            )),
            7 => Some(seq(
                "fmov",
                format!("{}.d[1], {}", v_reg(rd), reg_x(rn, false)),
            )),
            _ => None,
        };
    }

    let fsz = ftype_size(ftype)?;
    match (rmode, opcode) {
        (0, 6) => Some(seq(
            "fmov",
            format!("{}, {}", reg(sf, rd, false), fp_reg(fsz, rn)),
        )),
        (0, 7) => Some(seq(
            "fmov",
            format!("{}, {}", fp_reg(fsz, rd), reg(sf, rn, false)),
        )),
        (0, 2) => Some(seq(
            "scvtf",
            format!("{}, {}", fp_reg(fsz, rd), reg(sf, rn, false)),
        )),
        (0, 3) => Some(seq(
            "ucvtf",
            format!("{}, {}", fp_reg(fsz, rd), reg(sf, rn, false)),
        )),
        (3, 0) => Some(seq(
            "fcvtzs",
            format!("{}, {}", reg(sf, rd, false), fp_reg(fsz, rn)),
        )),
        (3, 1) => Some(seq(
            "fcvtzu",
            format!("{}, {}", reg(sf, rd, false), fp_reg(fsz, rn)),
        )),
        (0, 0) => Some(seq(
            "fcvtns",
            format!("{}, {}", reg(sf, rd, false), fp_reg(fsz, rn)),
        )),
        (0, 1) => Some(seq(
            "fcvtnu",
            format!("{}, {}", reg(sf, rd, false), fp_reg(fsz, rn)),
        )),
        _ => None,
    }
}

fn decode_data_processing(w: u32) -> Option<Decoded> {
    if (w & 0x5f20_0000) != 0x1e20_0000 || ((w >> 29) & 1) != 0 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let fsz = ftype_size((w >> 22) & 0x3)?;

    // 2-source
    if (w & 0x0000_0c00) == 0x0000_0800 && ((w >> 21) & 1) == 1 {
        let opcode = (w >> 12) & 0xf;
        let mn = match opcode {
            0 => "fmul",
            1 => "fdiv",
            2 => "fadd",
            3 => "fsub",
            4 => "fmax",
            5 => "fmin",
            6 => "fmaxnm",
            7 => "fminnm",
            _ => return None,
        };
        return Some(seq(
            mn,
            format!(
                "{}, {}, {}",
                fp_reg(fsz, rd),
                fp_reg(fsz, rn),
                fp_reg(fsz, rm)
            ),
        ));
    }

    // 1-source
    if (w & 0x0020_7c00) == 0x0020_4000 {
        let opcode = (w >> 15) & 0x3f;
        return match opcode {
            0 => Some(seq(
                "fmov",
                format!("{}, {}", fp_reg(fsz, rd), fp_reg(fsz, rn)),
            )),
            1 => Some(seq(
                "fabs",
                format!("{}, {}", fp_reg(fsz, rd), fp_reg(fsz, rn)),
            )),
            2 => Some(seq(
                "fneg",
                format!("{}, {}", fp_reg(fsz, rd), fp_reg(fsz, rn)),
            )),
            3 => Some(seq(
                "fsqrt",
                format!("{}, {}", fp_reg(fsz, rd), fp_reg(fsz, rn)),
            )),
            4 | 5 | 7 => {
                let dst_sz = ftype_size(opcode & 0x3)?;
                Some(seq(
                    "fcvt",
                    format!("{}, {}", fp_reg(dst_sz, rd), fp_reg(fsz, rn)),
                ))
            }
            _ => None,
        };
    }

    // Compare (FCMP / FCMPE)
    if (w & 0x0020_fc07) == 0x0020_2000 {
        let e = ((w >> 4) & 1) != 0;
        let zero = ((w >> 3) & 1) != 0;
        let mn = if e { "fcmpe" } else { "fcmp" };
        let rhs = if zero { "#0.0" } else { fp_reg(fsz, rm) };
        return Some(seq(mn, format!("{}, {rhs}", fp_reg(fsz, rn))));
    }

    None
}
