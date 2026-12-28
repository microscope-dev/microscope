use super::super::super::{ControlFlow, InstructionReferenceKind};
use super::super::{Decoded, branch_target, format_pair_addr, reg, reg_x, seq, sign_extend};
use super::{fp_reg, v_reg, vec_arr};
use crate::aarch64::{Insn, PairIndex};

pub(super) fn decode(address: u64, w: u32, insn: Insn) -> Option<Decoded> {
    decode_pair(w, insn)
        .or_else(|| decode_single_unsigned_imm(w))
        .or_else(|| decode_single_unscaled_indexed_or_reg(w))
        .or_else(|| decode_literal(address, w))
        .or_else(|| decode_multi_struct(w))
}

const fn fp_pair_reg_size(bytes: u8) -> u32 {
    match bytes {
        4 => 2,
        8 => 3,
        _ => 4,
    }
}

fn decode_pair(w: u32, insn: Insn) -> Option<Decoded> {
    match insn {
        Insn::StpFp {
            size,
            rt,
            rt2,
            rn,
            offset,
            mode,
        } => {
            let reg_sz = fp_pair_reg_size(size);
            let addr = format_pair_addr(reg_x(u32::from(rn), true), mode, offset);
            return Some(seq(
                "stp",
                format!(
                    "{}, {}, {addr}",
                    fp_reg(reg_sz, u32::from(rt)),
                    fp_reg(reg_sz, u32::from(rt2))
                ),
            ));
        }
        Insn::LdpFp {
            size,
            rt,
            rt2,
            rn,
            offset,
            mode,
        } => {
            let reg_sz = fp_pair_reg_size(size);
            let addr = format_pair_addr(reg_x(u32::from(rn), true), mode, offset);
            return Some(seq(
                "ldp",
                format!(
                    "{}, {}, {addr}",
                    fp_reg(reg_sz, u32::from(rt)),
                    fp_reg(reg_sz, u32::from(rt2))
                ),
            ));
        }
        _ => {}
    }

    // Non-temporal SIMD&FP pair (STNP / LDNP, mode == 0)
    if (w & 0x3a00_0000) != 0x2800_0000 || ((w >> 26) & 1) != 1 {
        return None;
    }
    let opc = (w >> 30) & 0x3;
    let mode_bits = (w >> 23) & 0x3;
    if opc == 3 || mode_bits != 0 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rt2 = (w >> 10) & 0x1f;
    let load = ((w >> 22) & 1) != 0;
    let imm7 = sign_extend((w >> 15) & 0x7f, 7);
    let (reg_sz, scale) = match opc {
        0 => (2, 4_i64),
        1 => (3, 8_i64),
        _ => (4, 16_i64),
    };
    let mn = if load { "ldnp" } else { "stnp" };
    let addr = format_pair_addr(reg_x(rn, true), PairIndex::SignedOffset, imm7 * scale);
    Some(seq(
        mn,
        format!("{}, {}, {addr}", fp_reg(reg_sz, rd), fp_reg(reg_sz, rt2)),
    ))
}

fn decode_single_unsigned_imm(w: u32) -> Option<Decoded> {
    if (w & 0x3f00_0000) != 0x3d00_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let size = (w >> 30) & 0x3;
    let opc = (w >> 22) & 0x3;
    let (mn, reg_sz, shift) = match (size, opc) {
        (0, 0) => ("str", 0, 0),
        (0, 1) => ("ldr", 0, 0),
        (0, 2) => ("str", 4, 4),
        (0, 3) => ("ldr", 4, 4),
        (1, 0) => ("str", 1, 1),
        (1, 1) => ("ldr", 1, 1),
        (2, 0) => ("str", 2, 2),
        (2, 1) => ("ldr", 2, 2),
        (3, 0) => ("str", 3, 3),
        (3, 1) => ("ldr", 3, 3),
        _ => return None,
    };
    let imm = u64::from((w >> 10) & 0xfff) << shift;
    let base = reg_x(rn, true);
    let addr = if imm == 0 {
        format!("[{base}]")
    } else {
        format!("[{base}, #{imm:#x}]")
    };
    Some(seq(mn, format!("{}, {addr}", fp_reg(reg_sz, rd))))
}

fn decode_single_unscaled_indexed_or_reg(w: u32) -> Option<Decoded> {
    if (w & 0x3f00_0000) != 0x3c00_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let size = (w >> 30) & 0x3;
    let opc = (w >> 22) & 0x3;
    let op2 = (w >> 10) & 0x3;
    let reg_sz = match (size, opc) {
        (0, 0 | 1) => 0,
        (0, 2 | 3) => 4,
        (1, 0 | 1) => 1,
        (2, 0 | 1) => 2,
        (3, 0 | 1) => 3,
        _ => return None,
    };
    let load = (opc & 1) != 0;
    let base = reg_x(rn, true);

    if op2 == 2 && ((w >> 21) & 1) == 1 {
        let option = (w >> 13) & 0x7;
        let s_bit = ((w >> 12) & 1) != 0;
        let shift = if reg_sz == 4 { 4 } else { reg_sz };
        let idx_reg = if (option & 1) == 1 {
            reg_x(rm, false)
        } else {
            reg(false, rm, false)
        };
        let ext = match (option, s_bit) {
            (0b010, false) => ", uxtw".to_owned(),
            (0b010, true) => format!(", uxtw #{shift}"),
            (0b011, false) => String::new(),
            (0b011, true) => format!(", lsl #{shift}"),
            (0b110, false) => ", sxtw".to_owned(),
            (0b110, true) => format!(", sxtw #{shift}"),
            (0b111, false) => ", sxtx".to_owned(),
            (0b111, true) => format!(", sxtx #{shift}"),
            _ => return None,
        };
        let mn = if load { "ldr" } else { "str" };
        return Some(seq(
            mn,
            format!("{}, [{base}, {idx_reg}{ext}]", fp_reg(reg_sz, rd)),
        ));
    }

    if ((w >> 21) & 1) == 0 && op2 != 2 {
        let simm9 = sign_extend((w >> 12) & 0x1ff, 9);
        let (mn, addr) = match (op2, load) {
            (0, false) => (
                "stur",
                if simm9 == 0 {
                    format!("[{base}]")
                } else {
                    format!("[{base}, #{simm9}]")
                },
            ),
            (0, true) => (
                "ldur",
                if simm9 == 0 {
                    format!("[{base}]")
                } else {
                    format!("[{base}, #{simm9}]")
                },
            ),
            (1, false) => ("str", format!("[{base}], #{simm9}")),
            (1, true) => ("ldr", format!("[{base}], #{simm9}")),
            (_, false) => ("str", format!("[{base}, #{simm9}]!")),
            (_, true) => ("ldr", format!("[{base}, #{simm9}]!")),
        };
        return Some(seq(mn, format!("{}, {addr}", fp_reg(reg_sz, rd))));
    }

    None
}

fn decode_literal(address: u64, w: u32) -> Option<Decoded> {
    if (w & 0x3f00_0000) != 0x1c00_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let opc = (w >> 30) & 0x3;
    let reg_sz = match opc {
        0 => 2,
        1 => 3,
        2 => 4,
        _ => return None,
    };
    let imm19 = sign_extend((w >> 5) & 0x7ffff, 19) * 4;
    let target = branch_target(address, imm19);
    Some((
        "ldr".into(),
        format!("{}, {target:#x}", fp_reg(reg_sz, rd)),
        ControlFlow::Sequential,
        vec![(InstructionReferenceKind::MemoryOperand, target)],
    ))
}

fn decode_multi_struct(w: u32) -> Option<Decoded> {
    if (w & 0xbf00_0000) != 0x0c00_0000 || ((w >> 24) & 1) != 0 || ((w >> 21) & 1) != 0 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let q = ((w >> 30) & 1) != 0;
    let post = ((w >> 23) & 1) != 0;
    let load = ((w >> 22) & 1) != 0;
    let opcode = (w >> 12) & 0xf;
    let size = (w >> 10) & 0x3;
    let arr = vec_arr(q, size)?;
    let (struct_n, count) = match opcode {
        0b0111 => (1, 1_u32),
        0b1010 => (1, 2),
        0b0110 => (1, 3),
        0b0010 => (1, 4),
        0b1000 => (2, 2),
        0b0100 => (3, 3),
        0b0000 => (4, 4),
        _ => return None,
    };
    let regs = (0..count)
        .map(|i| format!("{}.{arr}", v_reg((rd + i) & 0x1f)))
        .collect::<Vec<_>>()
        .join(", ");
    let base = reg_x(rn, true);
    let addr = if !post {
        format!("[{base}]")
    } else if rm == 31 {
        let bytes = u64::from(count) * if q { 16 } else { 8 };
        format!("[{base}], #{bytes}")
    } else {
        format!("[{base}], {}", reg_x(rm, false))
    };
    let prefix = if load { "ld" } else { "st" };
    Some(seq(
        &format!("{prefix}{struct_n}"),
        format!("{{{regs}}}, {addr}"),
    ))
}
