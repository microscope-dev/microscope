use super::super::{ControlFlow, InstructionReferenceKind};
use super::{Decoded, branch_target, reg, reg_x, sign_extend};

const fn fp_reg(size: u32, r: u32) -> &'static str {
    const B: [&str; 32] = [
        "b0", "b1", "b2", "b3", "b4", "b5", "b6", "b7", "b8", "b9", "b10", "b11", "b12", "b13",
        "b14", "b15", "b16", "b17", "b18", "b19", "b20", "b21", "b22", "b23", "b24", "b25", "b26",
        "b27", "b28", "b29", "b30", "b31",
    ];
    const H: [&str; 32] = [
        "h0", "h1", "h2", "h3", "h4", "h5", "h6", "h7", "h8", "h9", "h10", "h11", "h12", "h13",
        "h14", "h15", "h16", "h17", "h18", "h19", "h20", "h21", "h22", "h23", "h24", "h25", "h26",
        "h27", "h28", "h29", "h30", "h31",
    ];
    const S: [&str; 32] = [
        "s0", "s1", "s2", "s3", "s4", "s5", "s6", "s7", "s8", "s9", "s10", "s11", "s12", "s13",
        "s14", "s15", "s16", "s17", "s18", "s19", "s20", "s21", "s22", "s23", "s24", "s25", "s26",
        "s27", "s28", "s29", "s30", "s31",
    ];
    const D: [&str; 32] = [
        "d0", "d1", "d2", "d3", "d4", "d5", "d6", "d7", "d8", "d9", "d10", "d11", "d12", "d13",
        "d14", "d15", "d16", "d17", "d18", "d19", "d20", "d21", "d22", "d23", "d24", "d25", "d26",
        "d27", "d28", "d29", "d30", "d31",
    ];
    const Q: [&str; 32] = [
        "q0", "q1", "q2", "q3", "q4", "q5", "q6", "q7", "q8", "q9", "q10", "q11", "q12", "q13",
        "q14", "q15", "q16", "q17", "q18", "q19", "q20", "q21", "q22", "q23", "q24", "q25", "q26",
        "q27", "q28", "q29", "q30", "q31",
    ];
    let idx = (r & 0x1f) as usize;
    #[expect(clippy::indexing_slicing, reason = "idx is masked to 0..32")]
    match size {
        0 => B[idx],
        1 => H[idx],
        2 => S[idx],
        3 => D[idx],
        _ => Q[idx],
    }
}

const fn v_reg(r: u32) -> &'static str {
    const V: [&str; 32] = [
        "v0", "v1", "v2", "v3", "v4", "v5", "v6", "v7", "v8", "v9", "v10", "v11", "v12", "v13",
        "v14", "v15", "v16", "v17", "v18", "v19", "v20", "v21", "v22", "v23", "v24", "v25", "v26",
        "v27", "v28", "v29", "v30", "v31",
    ];
    #[expect(clippy::indexing_slicing, reason = "masked to 0..32")]
    V[(r & 0x1f) as usize]
}

const fn vec_arr(q: bool, size: u32) -> Option<&'static str> {
    match (q, size) {
        (false, 0) => Some("8b"),
        (true, 0) => Some("16b"),
        (false, 1) => Some("4h"),
        (true, 1) => Some("8h"),
        (false, 2) => Some("2s"),
        (true, 2) => Some("4s"),
        (false, 3) => Some("1d"),
        (true, 3) => Some("2d"),
        _ => None,
    }
}

const fn elem_type(tz: u32) -> &'static str {
    match tz {
        0 => "b",
        1 => "h",
        2 => "s",
        _ => "d",
    }
}

const fn ftype_size(ftype: u32) -> Option<u32> {
    match ftype {
        0 => Some(2), // single (s)
        1 => Some(3), // double (d)
        3 => Some(1), // half (h)
        _ => None,
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "flat A64 SIMD and floating-point instruction group decoder"
)]
pub(super) fn decode_simd_or_fp(address: u64, w: u32) -> Option<Decoded> {
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let seq = |mn: &str, ops: String| {
        Some((
            mn.to_owned(),
            ops,
            ControlFlow::Sequential,
            Vec::<(InstructionReferenceKind, u64)>::new(),
        ))
    };

    // SIMD&FP Load/Store Pair (STP / LDP / STNP / LDNP on s/d/q)
    if (w & 0x3a00_0000) == 0x2800_0000 && ((w >> 26) & 1) == 1 {
        let opc = (w >> 30) & 0x3;
        if opc == 3 {
            return None;
        }
        let load = ((w >> 22) & 1) != 0;
        let mode = (w >> 23) & 0x3;
        let rt2 = (w >> 10) & 0x1f;
        let imm7 = sign_extend((w >> 15) & 0x7f, 7);
        let (reg_sz, scale) = match opc {
            0 => (2, 4_i64),
            1 => (3, 8_i64),
            _ => (4, 16_i64),
        };
        let off = imm7 * scale;
        let mn = match (mode, load) {
            (0, false) => "stnp",
            (0, true) => "ldnp",
            (_, false) => "stp",
            (_, true) => "ldp",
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
            format!("{}, {}, {addr}", fp_reg(reg_sz, rd), fp_reg(reg_sz, rt2)),
        );
    }

    // SIMD&FP Load/Store Single Register (unsigned immediate)
    if (w & 0x3f00_0000) == 0x3d00_0000 {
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
        return seq(mn, format!("{}, {addr}", fp_reg(reg_sz, rd)));
    }

    // SIMD&FP Load/Store Single Register (unscaled / post-index / pre-index / register offset)
    if (w & 0x3f00_0000) == 0x3c00_0000 {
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
            return seq(
                mn,
                format!("{}, [{base}, {idx_reg}{ext}]", fp_reg(reg_sz, rd)),
            );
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
            return seq(mn, format!("{}, {addr}", fp_reg(reg_sz, rd)));
        }
    }

    // SIMD&FP Literal PC-relative LDR
    if (w & 0x3f00_0000) == 0x1c00_0000 {
        let opc = (w >> 30) & 0x3;
        let reg_sz = match opc {
            0 => 2,
            1 => 3,
            2 => 4,
            _ => return None,
        };
        let imm19 = sign_extend((w >> 5) & 0x7ffff, 19) * 4;
        let target = branch_target(address, imm19);
        return Some((
            "ldr".into(),
            format!("{}, {target:#x}", fp_reg(reg_sz, rd)),
            ControlFlow::Sequential,
            vec![(InstructionReferenceKind::MemoryOperand, target)],
        ));
    }

    // AdvSIMD Load/Store Multiple Structures (ld1..ld4 / st1..st4)
    if (w & 0xbf00_0000) == 0x0c00_0000 && ((w >> 24) & 1) == 0 {
        let q = ((w >> 30) & 1) != 0;
        let post = ((w >> 23) & 1) != 0;
        let load = ((w >> 22) & 1) != 0;
        if ((w >> 21) & 1) == 0 {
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
            return seq(
                &format!("{prefix}{struct_n}"),
                format!("{{{regs}}}, {addr}"),
            );
        }
    }

    // AdvSIMD Copy: DUP / INS / UMOV / SMOV
    if (w & 0xbfa0_0400) == 0x0e00_0400 {
        let q = ((w >> 30) & 1) != 0;
        let op = (w >> 29) & 1;
        let imm5 = (w >> 16) & 0x1f;
        let imm4 = (w >> 11) & 0xf;
        if imm5 == 0 {
            return None;
        }
        let tz = imm5.trailing_zeros();
        if tz > 3 {
            return None;
        }
        let ts = elem_type(tz);
        let dst_idx = imm5 >> (tz + 1);
        if op == 1 {
            let src_idx = imm4 >> tz;
            return seq(
                "ins",
                format!(
                    "{}.{ts}[{dst_idx}], {}.{ts}[{src_idx}]",
                    v_reg(rd),
                    v_reg(rn)
                ),
            );
        }
        return match imm4 {
            0b0000 => {
                let arr = vec_arr(q, tz)?;
                seq(
                    "dup",
                    format!("{}.{arr}, {}.{ts}[{dst_idx}]", v_reg(rd), v_reg(rn)),
                )
            }
            0b0001 => {
                let arr = vec_arr(q, tz)?;
                seq(
                    "dup",
                    format!("{}.{arr}, {}", v_reg(rd), reg(tz == 3, rn, false)),
                )
            }
            0b0011 => seq(
                "ins",
                format!("{}.{ts}[{dst_idx}], {}", v_reg(rd), reg(tz == 3, rn, false)),
            ),
            0b0101 => {
                if tz == 3 {
                    return None;
                }
                seq(
                    "smov",
                    format!("{}, {}.{ts}[{dst_idx}]", reg(q, rd, false), v_reg(rn)),
                )
            }
            0b0111 => {
                let is_64 = q && tz == 3;
                if q && tz != 3 {
                    return None;
                }
                let mn = if (tz == 2 && !q) || is_64 {
                    "mov"
                } else {
                    "umov"
                };
                seq(
                    mn,
                    format!("{}, {}.{ts}[{dst_idx}]", reg(is_64, rd, false), v_reg(rn)),
                )
            }
            _ => None,
        };
    }

    // AdvSIMD EXT (extract vector from pair)
    if (w & 0xbfe0_8400) == 0x2e00_0000 {
        let q = ((w >> 30) & 1) != 0;
        let imm4 = (w >> 11) & 0xf;
        if !q && imm4 >= 8 {
            return None;
        }
        let arr = if q { "16b" } else { "8b" };
        return seq(
            "ext",
            format!(
                "{}.{arr}, {}.{arr}, {}.{arr}, #{imm4}",
                v_reg(rd),
                v_reg(rn),
                v_reg(rm)
            ),
        );
    }

    // AdvSIMD TBL / TBX
    if (w & 0xbfe0_9c00) == 0x0e00_0000 {
        let q = ((w >> 30) & 1) != 0;
        let len = ((w >> 13) & 0x3) + 1;
        let is_tbx = ((w >> 12) & 1) != 0;
        let arr = if q { "16b" } else { "8b" };
        let tbl_regs = (0..len)
            .map(|i| format!("{}.16b", v_reg((rn + i) & 0x1f)))
            .collect::<Vec<_>>()
            .join(", ");
        let mn = if is_tbx { "tbx" } else { "tbl" };
        return seq(
            mn,
            format!("{}.{arr}, {{{tbl_regs}}}, {}.{arr}", v_reg(rd), v_reg(rm)),
        );
    }

    // AdvSIMD Permute: UZP1 / TRN1 / ZIP1 / UZP2 / TRN2 / ZIP2
    if (w & 0xbf20_8c00) == 0x0e00_0800 {
        let q = ((w >> 30) & 1) != 0;
        let size = (w >> 22) & 0x3;
        let opcode = (w >> 12) & 0x7;
        let arr = vec_arr(q, size)?;
        let mn = match opcode {
            0b001 => "uzp1",
            0b010 => "trn1",
            0b011 => "zip1",
            0b101 => "uzp2",
            0b110 => "trn2",
            0b111 => "zip2",
            _ => return None,
        };
        return seq(
            mn,
            format!(
                "{}.{arr}, {}.{arr}, {}.{arr}",
                v_reg(rd),
                v_reg(rn),
                v_reg(rm)
            ),
        );
    }

    // AdvSIMD Three-Same
    if (w & 0x9f20_0400) == 0x0e20_0400 {
        let q = ((w >> 30) & 1) != 0;
        let u = ((w >> 29) & 1) != 0;
        let size = (w >> 22) & 0x3;
        let opcode = (w >> 11) & 0x1f;

        if opcode == 0b00011 {
            let arr = if q { "16b" } else { "8b" };
            if !u && size == 2 && rm == rn {
                return seq("mov", format!("{}.{arr}, {}.{arr}", v_reg(rd), v_reg(rn)));
            }
            let mn = match (u, size) {
                (false, 0) => "and",
                (false, 1) => "bic",
                (false, 2) => "orr",
                (false, 3) => "orn",
                (true, 0) => "eor",
                (true, 1) => "bsl",
                (true, 2) => "bit",
                _ => "bif",
            };
            return seq(
                mn,
                format!(
                    "{}.{arr}, {}.{arr}, {}.{arr}",
                    v_reg(rd),
                    v_reg(rn),
                    v_reg(rm)
                ),
            );
        }

        if opcode >= 0b11000 {
            let sub_sz = ((size >> 1) & 1) != 0;
            let f_arr = match (q, size & 1) {
                (false, 0) => "2s",
                (true, 0) => "4s",
                (true, 1) => "2d",
                _ => return None,
            };
            let mn = match (u, sub_sz, opcode) {
                (false, false, 0b11010) => "fadd",
                (false, true, 0b11010) => "fsub",
                (true, false, 0b11011) => "fmul",
                (true, false, 0b11111) => "fdiv",
                (false, false, 0b11100) => "fcmeq",
                (true, false, 0b11100) => "fcmge",
                (true, true, 0b11100) => "fcmgt",
                (false, false, 0b11110) => "fmax",
                (false, true, 0b11110) => "fmin",
                (false, false, 0b11001) => "fmla",
                (false, true, 0b11001) => "fmls",
                (true, false, 0b11010) => "faddp",
                _ => return None,
            };
            return seq(
                mn,
                format!(
                    "{}.{f_arr}, {}.{f_arr}, {}.{f_arr}",
                    v_reg(rd),
                    v_reg(rn),
                    v_reg(rm)
                ),
            );
        }

        let arr = vec_arr(q, size)?;
        let mn = match (u, opcode) {
            (false, 0b00001) => "sqadd",
            (true, 0b00001) => "uqadd",
            (false, 0b00101) => "sqsub",
            (true, 0b00101) => "uqsub",
            (false, 0b00110) => "cmgt",
            (true, 0b00110) => "cmhi",
            (false, 0b00111) => "cmge",
            (true, 0b00111) => "cmhs",
            (false, 0b01000) => "sshl",
            (true, 0b01000) => "ushl",
            (false, 0b01100) if size < 3 => "smax",
            (true, 0b01100) if size < 3 => "umax",
            (false, 0b01101) if size < 3 => "smin",
            (true, 0b01101) if size < 3 => "umin",
            (false, 0b01110) if size < 3 => "sabd",
            (true, 0b01110) if size < 3 => "uabd",
            (false, 0b10000) => "add",
            (true, 0b10000) => "sub",
            (false, 0b10001) => "cmtst",
            (true, 0b10001) => "cmeq",
            (false, 0b10010) if size < 3 => "mla",
            (true, 0b10010) if size < 3 => "mls",
            (false, 0b10011) if size < 3 => "mul",
            (true, 0b10011) if size == 0 => "pmul",
            (false, 0b10100) if size < 3 => "smaxp",
            (true, 0b10100) if size < 3 => "umaxp",
            (false, 0b10101) if size < 3 => "sminp",
            (true, 0b10101) if size < 3 => "uminp",
            (false, 0b10111) => "addp",
            _ => return None,
        };
        return seq(
            mn,
            format!(
                "{}.{arr}, {}.{arr}, {}.{arr}",
                v_reg(rd),
                v_reg(rn),
                v_reg(rm)
            ),
        );
    }

    // AdvSIMD Across Lanes: ADDV / SMAXV / UMAXV / SMINV / UMINV
    if (w & 0x9f3e_0c00) == 0x0e30_0800 {
        let q = ((w >> 30) & 1) != 0;
        let u = ((w >> 29) & 1) != 0;
        let size = (w >> 22) & 0x3;
        let opcode = (w >> 12) & 0x1f;
        let arr = vec_arr(q, size)?;
        let mn = match (u, opcode) {
            (false, 0b01010) => "smaxv",
            (true, 0b01010) => "umaxv",
            (false, 0b11010) => "sminv",
            (true, 0b11010) => "uminv",
            (false, 0b11011) => "addv",
            _ => return None,
        };
        return seq(mn, format!("{}, {}.{arr}", fp_reg(size, rd), v_reg(rn)));
    }

    // AdvSIMD Two-Register Misc
    if (w & 0x9f3e_0c00) == 0x0e20_0800 {
        let q = ((w >> 30) & 1) != 0;
        let u = ((w >> 29) & 1) != 0;
        let size = (w >> 22) & 0x3;
        let opcode = (w >> 12) & 0x1f;
        if opcode == 0b10010 && !u && size < 3 {
            let dst_arr = vec_arr(q, size)?;
            let src_arr = vec_arr(true, size + 1)?;
            let mn = if q { "xtn2" } else { "xtn" };
            return seq(
                mn,
                format!("{}.{dst_arr}, {}.{src_arr}", v_reg(rd), v_reg(rn)),
            );
        }
        let arr = vec_arr(q, size)?;
        match (u, opcode) {
            (false, 0b00000) => {
                return seq("rev64", format!("{}.{arr}, {}.{arr}", v_reg(rd), v_reg(rn)));
            }
            (true, 0b00000) => {
                return seq("rev32", format!("{}.{arr}, {}.{arr}", v_reg(rd), v_reg(rn)));
            }
            (false, 0b00001) => {
                return seq("rev16", format!("{}.{arr}, {}.{arr}", v_reg(rd), v_reg(rn)));
            }
            (false, 0b00101) if size == 0 => {
                return seq("cnt", format!("{}.{arr}, {}.{arr}", v_reg(rd), v_reg(rn)));
            }
            (true, 0b00101) if size == 0 => {
                return seq("mvn", format!("{}.{arr}, {}.{arr}", v_reg(rd), v_reg(rn)));
            }
            (true, 0b00101) if size == 1 => {
                return seq("rbit", format!("{}.{arr}, {}.{arr}", v_reg(rd), v_reg(rn)));
            }
            (false, 0b01011) => {
                return seq("abs", format!("{}.{arr}, {}.{arr}", v_reg(rd), v_reg(rn)));
            }
            (true, 0b01011) => {
                return seq("neg", format!("{}.{arr}, {}.{arr}", v_reg(rd), v_reg(rn)));
            }
            (false, 0b01000) => {
                return seq(
                    "cmgt",
                    format!("{}.{arr}, {}.{arr}, #0", v_reg(rd), v_reg(rn)),
                );
            }
            (true, 0b01000) => {
                return seq(
                    "cmge",
                    format!("{}.{arr}, {}.{arr}, #0", v_reg(rd), v_reg(rn)),
                );
            }
            (false, 0b01001) => {
                return seq(
                    "cmeq",
                    format!("{}.{arr}, {}.{arr}, #0", v_reg(rd), v_reg(rn)),
                );
            }
            (true, 0b01001) => {
                return seq(
                    "cmle",
                    format!("{}.{arr}, {}.{arr}, #0", v_reg(rd), v_reg(rn)),
                );
            }
            (false, 0b01010) => {
                return seq(
                    "cmlt",
                    format!("{}.{arr}, {}.{arr}, #0", v_reg(rd), v_reg(rn)),
                );
            }
            _ => {}
        }
    }

    // AdvSIMD Shift by Immediate (and Modified Immediate when immh == 0)
    if (w & 0x9f80_0400) == 0x0f00_0400 {
        let q = ((w >> 30) & 1) != 0;
        let u = ((w >> 29) & 1) != 0;
        let hi_mask = (w >> 19) & 0xf;
        let lo_mask = (w >> 16) & 0x7;
        let opcode = (w >> 11) & 0x1f;

        if hi_mask == 0 {
            // AdvSIMD modified immediate (MOVI / MVNI / ORR / BIC)
            let op = u;
            let cmode = (w >> 12) & 0xf;
            let o2 = (w >> 11) & 1;
            if o2 == 0 {
                let abc = (w >> 16) & 0x7;
                let defgh = (w >> 5) & 0x1f;
                let byte_val = (abc << 5) | defgh;
                if cmode == 0b1110 {
                    if op && q {
                        // MOVI vD.2d, #imm64
                        let mut imm64 = 0_u64;
                        for bit in 0..8 {
                            if ((byte_val >> bit) & 1) != 0 {
                                imm64 |= 0xff_u64 << (bit * 8);
                            }
                        }
                        return seq("movi", format!("{}.2d, #{imm64:#x}", v_reg(rd)));
                    }
                    if op && !q {
                        let mut imm64 = 0_u64;
                        for bit in 0..8 {
                            if ((byte_val >> bit) & 1) != 0 {
                                imm64 |= 0xff_u64 << (bit * 8);
                            }
                        }
                        return seq("movi", format!("{}, #{imm64:#x}", fp_reg(3, rd)));
                    }
                    let arr = if q { "16b" } else { "8b" };
                    return seq("movi", format!("{}.{arr}, #{byte_val:#x}", v_reg(rd)));
                }
                if (cmode & 0b1001) == 0b0000 {
                    let shift = ((cmode >> 1) & 0x3) * 8;
                    let arr = if q { "4s" } else { "2s" };
                    let mn = if op { "mvni" } else { "movi" };
                    let sfx = if shift > 0 {
                        format!(", lsl #{shift}")
                    } else {
                        String::new()
                    };
                    return seq(mn, format!("{}.{arr}, #{byte_val:#x}{sfx}", v_reg(rd)));
                }
            }
            return None;
        }

        let esize_log2 = hi_mask.ilog2();
        let shift_enc = (hi_mask << 3) | lo_mask;
        let bits = 8_u32 << esize_log2;
        return match opcode {
            0b00000 => {
                let arr = vec_arr(q, esize_log2)?;
                let shift = 2 * bits - shift_enc;
                let mn = if u { "ushr" } else { "sshr" };
                seq(
                    mn,
                    format!("{}.{arr}, {}.{arr}, #{shift}", v_reg(rd), v_reg(rn)),
                )
            }
            0b00010 => {
                let arr = vec_arr(q, esize_log2)?;
                let shift = 2 * bits - shift_enc;
                let mn = if u { "usra" } else { "ssra" };
                seq(
                    mn,
                    format!("{}.{arr}, {}.{arr}, #{shift}", v_reg(rd), v_reg(rn)),
                )
            }
            0b01010 => {
                let arr = vec_arr(q, esize_log2)?;
                let shift = shift_enc - bits;
                seq(
                    "shl",
                    format!("{}.{arr}, {}.{arr}, #{shift}", v_reg(rd), v_reg(rn)),
                )
            }
            0b10000 if !u && esize_log2 < 3 => {
                let dst_arr = vec_arr(q, esize_log2)?;
                let src_arr = vec_arr(true, esize_log2 + 1)?;
                let shift = 2 * bits - shift_enc;
                let mn = if q { "shrn2" } else { "shrn" };
                seq(
                    mn,
                    format!("{}.{dst_arr}, {}.{src_arr}, #{shift}", v_reg(rd), v_reg(rn)),
                )
            }
            0b10100 if esize_log2 < 3 => {
                let src_arr = vec_arr(q, esize_log2)?;
                let dst_arr = vec_arr(true, esize_log2 + 1)?;
                let shift = shift_enc - bits;
                let mn = match (u, q) {
                    (false, false) => "sshll",
                    (false, true) => "sshll2",
                    (true, false) => "ushll",
                    (true, true) => "ushll2",
                };
                seq(
                    mn,
                    format!("{}.{dst_arr}, {}.{src_arr}, #{shift}", v_reg(rd), v_reg(rn)),
                )
            }
            _ => None,
        };
    }

    // Floating-point <-> integer conversions & FMOV (general <-> FP)
    if (w & 0x5f20_fc00) == 0x1e20_0000 {
        let sf = ((w >> 31) & 1) != 0;
        let s_bit = ((w >> 29) & 1) != 0;
        if s_bit {
            return None;
        }
        let ftype = (w >> 22) & 0x3;
        let rmode = (w >> 19) & 0x3;
        let opcode = (w >> 16) & 0x7;

        if ftype == 2 && sf && rmode == 1 {
            return match opcode {
                6 => seq("fmov", format!("{}, {}.d[1]", reg_x(rd, false), v_reg(rn))),
                7 => seq("fmov", format!("{}.d[1], {}", v_reg(rd), reg_x(rn, false))),
                _ => None,
            };
        }

        let fsz = ftype_size(ftype)?;
        return match (rmode, opcode) {
            (0, 6) => seq(
                "fmov",
                format!("{}, {}", reg(sf, rd, false), fp_reg(fsz, rn)),
            ),
            (0, 7) => seq(
                "fmov",
                format!("{}, {}", fp_reg(fsz, rd), reg(sf, rn, false)),
            ),
            (0, 2) => seq(
                "scvtf",
                format!("{}, {}", fp_reg(fsz, rd), reg(sf, rn, false)),
            ),
            (0, 3) => seq(
                "ucvtf",
                format!("{}, {}", fp_reg(fsz, rd), reg(sf, rn, false)),
            ),
            (3, 0) => seq(
                "fcvtzs",
                format!("{}, {}", reg(sf, rd, false), fp_reg(fsz, rn)),
            ),
            (3, 1) => seq(
                "fcvtzu",
                format!("{}, {}", reg(sf, rd, false), fp_reg(fsz, rn)),
            ),
            (0, 0) => seq(
                "fcvtns",
                format!("{}, {}", reg(sf, rd, false), fp_reg(fsz, rn)),
            ),
            (0, 1) => seq(
                "fcvtnu",
                format!("{}, {}", reg(sf, rd, false), fp_reg(fsz, rn)),
            ),
            _ => None,
        };
    }

    // Scalar Floating-Point Data-Processing (1-source, 2-source, compare, immediate)
    if (w & 0x5f20_0000) == 0x1e20_0000 && ((w >> 29) & 1) == 0 {
        let ftype = (w >> 22) & 0x3;
        let fsz = ftype_size(ftype)?;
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
            return seq(
                mn,
                format!(
                    "{}, {}, {}",
                    fp_reg(fsz, rd),
                    fp_reg(fsz, rn),
                    fp_reg(fsz, rm)
                ),
            );
        }
        // 1-source
        if (w & 0x0020_7c00) == 0x0020_4000 {
            let opcode = (w >> 15) & 0x3f;
            return match opcode {
                0 => seq("fmov", format!("{}, {}", fp_reg(fsz, rd), fp_reg(fsz, rn))),
                1 => seq("fabs", format!("{}, {}", fp_reg(fsz, rd), fp_reg(fsz, rn))),
                2 => seq("fneg", format!("{}, {}", fp_reg(fsz, rd), fp_reg(fsz, rn))),
                3 => seq("fsqrt", format!("{}, {}", fp_reg(fsz, rd), fp_reg(fsz, rn))),
                4 | 5 | 7 => {
                    let dst_sz = ftype_size(opcode & 0x3)?;
                    seq(
                        "fcvt",
                        format!("{}, {}", fp_reg(dst_sz, rd), fp_reg(fsz, rn)),
                    )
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
            return seq(mn, format!("{}, {rhs}", fp_reg(fsz, rn)));
        }
    }

    None
}
