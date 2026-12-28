use super::super::{Decoded, reg, seq};
use super::{elem_type, fp_reg, v_reg, vec_arr};

pub(super) fn decode(w: u32) -> Option<Decoded> {
    decode_copy(w)
        .or_else(|| decode_ext(w))
        .or_else(|| decode_tbl(w))
        .or_else(|| decode_permute(w))
        .or_else(|| decode_three_same(w))
        .or_else(|| decode_across_lanes(w))
        .or_else(|| decode_two_reg_misc(w))
        .or_else(|| decode_shift_or_mod_imm(w))
}

fn decode_copy(w: u32) -> Option<Decoded> {
    if (w & 0xbfa0_0400) != 0x0e00_0400 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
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
        return Some(seq(
            "ins",
            format!(
                "{}.{ts}[{dst_idx}], {}.{ts}[{src_idx}]",
                v_reg(rd),
                v_reg(rn)
            ),
        ));
    }
    match imm4 {
        0b0000 => {
            let arr = vec_arr(q, tz)?;
            Some(seq(
                "dup",
                format!("{}.{arr}, {}.{ts}[{dst_idx}]", v_reg(rd), v_reg(rn)),
            ))
        }
        0b0001 => {
            let arr = vec_arr(q, tz)?;
            Some(seq(
                "dup",
                format!("{}.{arr}, {}", v_reg(rd), reg(tz == 3, rn, false)),
            ))
        }
        0b0011 => Some(seq(
            "ins",
            format!("{}.{ts}[{dst_idx}], {}", v_reg(rd), reg(tz == 3, rn, false)),
        )),
        0b0101 => {
            if tz == 3 {
                return None;
            }
            Some(seq(
                "smov",
                format!("{}, {}.{ts}[{dst_idx}]", reg(q, rd, false), v_reg(rn)),
            ))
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
            Some(seq(
                mn,
                format!("{}, {}.{ts}[{dst_idx}]", reg(is_64, rd, false), v_reg(rn)),
            ))
        }
        _ => None,
    }
}

fn decode_ext(w: u32) -> Option<Decoded> {
    if (w & 0xbfe0_8400) != 0x2e00_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let q = ((w >> 30) & 1) != 0;
    let imm4 = (w >> 11) & 0xf;
    if !q && imm4 >= 8 {
        return None;
    }
    let arr = if q { "16b" } else { "8b" };
    Some(seq(
        "ext",
        format!(
            "{}.{arr}, {}.{arr}, {}.{arr}, #{imm4}",
            v_reg(rd),
            v_reg(rn),
            v_reg(rm)
        ),
    ))
}

fn decode_tbl(w: u32) -> Option<Decoded> {
    if (w & 0xbfe0_9c00) != 0x0e00_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let q = ((w >> 30) & 1) != 0;
    let len = ((w >> 13) & 0x3) + 1;
    let is_tbx = ((w >> 12) & 1) != 0;
    let arr = if q { "16b" } else { "8b" };
    let tbl_regs = (0..len)
        .map(|i| format!("{}.16b", v_reg((rn + i) & 0x1f)))
        .collect::<Vec<_>>()
        .join(", ");
    let mn = if is_tbx { "tbx" } else { "tbl" };
    Some(seq(
        mn,
        format!("{}.{arr}, {{{tbl_regs}}}, {}.{arr}", v_reg(rd), v_reg(rm)),
    ))
}

fn decode_permute(w: u32) -> Option<Decoded> {
    if (w & 0xbf20_8c00) != 0x0e00_0800 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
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
    Some(seq(
        mn,
        format!(
            "{}.{arr}, {}.{arr}, {}.{arr}",
            v_reg(rd),
            v_reg(rn),
            v_reg(rm)
        ),
    ))
}

fn decode_three_same(w: u32) -> Option<Decoded> {
    if (w & 0x9f20_0400) != 0x0e20_0400 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let q = ((w >> 30) & 1) != 0;
    let u = ((w >> 29) & 1) != 0;
    let size = (w >> 22) & 0x3;
    let opcode = (w >> 11) & 0x1f;

    if opcode == 0b00011 {
        return Some(decode_three_same_bitwise(rd, rn, rm, q, u, size));
    }
    if opcode >= 0b11000 {
        return decode_three_same_fp(rd, rn, rm, q, u, size, opcode);
    }
    decode_three_same_int(rd, rn, rm, q, u, size, opcode)
}

fn decode_three_same_bitwise(rd: u32, rn: u32, rm: u32, q: bool, u: bool, size: u32) -> Decoded {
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
    seq(
        mn,
        format!(
            "{}.{arr}, {}.{arr}, {}.{arr}",
            v_reg(rd),
            v_reg(rn),
            v_reg(rm)
        ),
    )
}

fn decode_three_same_fp(
    rd: u32,
    rn: u32,
    rm: u32,
    q: bool,
    u: bool,
    size: u32,
    opcode: u32,
) -> Option<Decoded> {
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
    Some(seq(
        mn,
        format!(
            "{}.{f_arr}, {}.{f_arr}, {}.{f_arr}",
            v_reg(rd),
            v_reg(rn),
            v_reg(rm)
        ),
    ))
}

fn decode_three_same_int(
    rd: u32,
    rn: u32,
    rm: u32,
    q: bool,
    u: bool,
    size: u32,
    opcode: u32,
) -> Option<Decoded> {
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
    Some(seq(
        mn,
        format!(
            "{}.{arr}, {}.{arr}, {}.{arr}",
            v_reg(rd),
            v_reg(rn),
            v_reg(rm)
        ),
    ))
}

fn decode_across_lanes(w: u32) -> Option<Decoded> {
    if (w & 0x9f3e_0c00) != 0x0e30_0800 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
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
    Some(seq(
        mn,
        format!("{}, {}.{arr}", fp_reg(size, rd), v_reg(rn)),
    ))
}

fn decode_two_reg_misc(w: u32) -> Option<Decoded> {
    if (w & 0x9f3e_0c00) != 0x0e20_0800 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let q = ((w >> 30) & 1) != 0;
    let u = ((w >> 29) & 1) != 0;
    let size = (w >> 22) & 0x3;
    let opcode = (w >> 12) & 0x1f;
    if opcode == 0b10010 && !u && size < 3 {
        let dst_arr = vec_arr(q, size)?;
        let src_arr = vec_arr(true, size + 1)?;
        let mn = if q { "xtn2" } else { "xtn" };
        return Some(seq(
            mn,
            format!("{}.{dst_arr}, {}.{src_arr}", v_reg(rd), v_reg(rn)),
        ));
    }
    let arr = vec_arr(q, size)?;
    let (mn, cmp_zero) = match (u, opcode) {
        (false, 0b00000) => ("rev64", false),
        (true, 0b00000) => ("rev32", false),
        (false, 0b00001) => ("rev16", false),
        (false, 0b00101) if size == 0 => ("cnt", false),
        (true, 0b00101) if size == 0 => ("mvn", false),
        (true, 0b00101) if size == 1 => ("rbit", false),
        (false, 0b01011) => ("abs", false),
        (true, 0b01011) => ("neg", false),
        (false, 0b01000) => ("cmgt", true),
        (true, 0b01000) => ("cmge", true),
        (false, 0b01001) => ("cmeq", true),
        (true, 0b01001) => ("cmle", true),
        (false, 0b01010) => ("cmlt", true),
        _ => return None,
    };
    let ops = if cmp_zero {
        format!("{}.{arr}, {}.{arr}, #0", v_reg(rd), v_reg(rn))
    } else {
        format!("{}.{arr}, {}.{arr}", v_reg(rd), v_reg(rn))
    };
    Some(seq(mn, ops))
}

fn expand_byte_mask_64(byte_val: u32) -> u64 {
    let mut imm64 = 0_u64;
    for bit in 0..8 {
        if ((byte_val >> bit) & 1) != 0 {
            imm64 |= 0xff_u64 << (bit * 8);
        }
    }
    imm64
}

fn decode_modified_imm(w: u32, rd: u32, q: bool, op: bool) -> Option<Decoded> {
    let cmode = (w >> 12) & 0xf;
    let o2 = (w >> 11) & 1;
    if o2 != 0 {
        return None;
    }
    let abc = (w >> 16) & 0x7;
    let defgh = (w >> 5) & 0x1f;
    let byte_val = (abc << 5) | defgh;
    if cmode == 0b1110 {
        if op && q {
            let imm64 = expand_byte_mask_64(byte_val);
            return Some(seq("movi", format!("{}.2d, #{imm64:#x}", v_reg(rd))));
        }
        if op && !q {
            let imm64 = expand_byte_mask_64(byte_val);
            return Some(seq("movi", format!("{}, #{imm64:#x}", fp_reg(3, rd))));
        }
        let arr = if q { "16b" } else { "8b" };
        return Some(seq("movi", format!("{}.{arr}, #{byte_val:#x}", v_reg(rd))));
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
        return Some(seq(mn, format!("{}.{arr}, #{byte_val:#x}{sfx}", v_reg(rd))));
    }
    None
}

fn decode_shift_or_mod_imm(w: u32) -> Option<Decoded> {
    if (w & 0x9f80_0400) != 0x0f00_0400 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let q = ((w >> 30) & 1) != 0;
    let u = ((w >> 29) & 1) != 0;
    let hi_mask = (w >> 19) & 0xf;
    if hi_mask == 0 {
        return decode_modified_imm(w, rd, q, u);
    }

    let lo_mask = (w >> 16) & 0x7;
    let opcode = (w >> 11) & 0x1f;
    let esize_log2 = hi_mask.ilog2();
    let shift_enc = (hi_mask << 3) | lo_mask;
    let bits = 8_u32 << esize_log2;

    match opcode {
        0b00000 => {
            let arr = vec_arr(q, esize_log2)?;
            let shift = 2 * bits - shift_enc;
            let mn = if u { "ushr" } else { "sshr" };
            Some(seq(
                mn,
                format!("{}.{arr}, {}.{arr}, #{shift}", v_reg(rd), v_reg(rn)),
            ))
        }
        0b00010 => {
            let arr = vec_arr(q, esize_log2)?;
            let shift = 2 * bits - shift_enc;
            let mn = if u { "usra" } else { "ssra" };
            Some(seq(
                mn,
                format!("{}.{arr}, {}.{arr}, #{shift}", v_reg(rd), v_reg(rn)),
            ))
        }
        0b01010 => {
            let arr = vec_arr(q, esize_log2)?;
            let shift = shift_enc - bits;
            Some(seq(
                "shl",
                format!("{}.{arr}, {}.{arr}, #{shift}", v_reg(rd), v_reg(rn)),
            ))
        }
        0b10000 if !u && esize_log2 < 3 => {
            let dst_arr = vec_arr(q, esize_log2)?;
            let src_arr = vec_arr(true, esize_log2 + 1)?;
            let shift = 2 * bits - shift_enc;
            let mn = if q { "shrn2" } else { "shrn" };
            Some(seq(
                mn,
                format!("{}.{dst_arr}, {}.{src_arr}, #{shift}", v_reg(rd), v_reg(rn)),
            ))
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
            Some(seq(
                mn,
                format!("{}.{dst_arr}, {}.{src_arr}, #{shift}", v_reg(rd), v_reg(rn)),
            ))
        }
        _ => None,
    }
}
