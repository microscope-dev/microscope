use super::{Decoded, cond_name, reg, reg_w, reg_x, seq};

pub(super) fn decode(w: u32) -> Option<Decoded> {
    decode_add_sub_shifted(w)
        .or_else(|| decode_add_sub_extended(w))
        .or_else(|| decode_logical_shifted(w))
        .or_else(|| decode_cond_compare(w))
        .or_else(|| decode_cond_select(w))
        .or_else(|| decode_three_source(w))
        .or_else(|| decode_two_source(w))
        .or_else(|| decode_one_source(w))
}

fn shift_suffix(shift_type: u32, imm6: u32) -> String {
    if imm6 == 0 {
        return String::new();
    }
    let sh_name = match shift_type {
        0 => "lsl",
        1 => "lsr",
        2 => "asr",
        _ => "ror",
    };
    format!(", {sh_name} #{imm6}")
}

fn decode_add_sub_shifted(w: u32) -> Option<Decoded> {
    if (w & 0x1f20_0000) != 0x0b00_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let sf = (w >> 31) != 0;
    let sub = ((w >> 30) & 1) != 0;
    let set_flags = ((w >> 29) & 1) != 0;
    let suffix = shift_suffix((w >> 22) & 0x3, (w >> 10) & 0x3f);

    if set_flags && rd == 31 {
        let mn = if sub { "cmp" } else { "cmn" };
        return Some(seq(
            mn,
            format!("{}, {}{suffix}", reg(sf, rn, false), reg(sf, rm, false)),
        ));
    }
    if sub && !set_flags && rn == 31 {
        return Some(seq(
            "neg",
            format!("{}, {}{suffix}", reg(sf, rd, false), reg(sf, rm, false)),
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
            "{}, {}, {}{suffix}",
            reg(sf, rd, false),
            reg(sf, rn, false),
            reg(sf, rm, false)
        ),
    ))
}

fn decode_add_sub_extended(w: u32) -> Option<Decoded> {
    if (w & 0x1f20_0000) != 0x0b20_0000 {
        return None;
    }
    let opt = (w >> 22) & 0x3;
    let imm3 = (w >> 10) & 0x7;
    if opt != 0 || imm3 > 4 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let sf = (w >> 31) != 0;
    let sub = ((w >> 30) & 1) != 0;
    let set_flags = ((w >> 29) & 1) != 0;
    let option = (w >> 13) & 0x7;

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
        return Some(seq(mn, format!("{}, {rm_reg}{suffix}", reg(sf, rn, true))));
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
            "{}, {}, {rm_reg}{suffix}",
            reg(sf, rd, !set_flags),
            reg(sf, rn, true)
        ),
    ))
}

fn decode_logical_shifted(w: u32) -> Option<Decoded> {
    if (w & 0x1f00_0000) != 0x0a00_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let sf = (w >> 31) != 0;
    let opc = (w >> 29) & 0x3;
    let shift_type = (w >> 22) & 0x3;
    let n = ((w >> 21) & 1) != 0;
    let imm6 = (w >> 10) & 0x3f;
    let suffix = shift_suffix(shift_type, imm6);

    if opc == 1 && !n && rn == 31 && imm6 == 0 && shift_type == 0 {
        return Some(seq(
            "mov",
            format!("{}, {}", reg(sf, rd, false), reg(sf, rm, false)),
        ));
    }
    if opc == 1 && n && rn == 31 {
        return Some(seq(
            "mvn",
            format!("{}, {}{suffix}", reg(sf, rd, false), reg(sf, rm, false)),
        ));
    }
    if opc == 3 && !n && rd == 31 {
        return Some(seq(
            "tst",
            format!("{}, {}{suffix}", reg(sf, rn, false), reg(sf, rm, false)),
        ));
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
    Some(seq(
        mn,
        format!(
            "{}, {}, {}{suffix}",
            reg(sf, rd, false),
            reg(sf, rn, false),
            reg(sf, rm, false)
        ),
    ))
}

fn decode_cond_compare(w: u32) -> Option<Decoded> {
    if (w & 0x1fe0_0410) != 0x1a40_0000 || ((w >> 29) & 1) == 0 {
        return None;
    }
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let sf = (w >> 31) != 0;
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
    Some(seq(
        mn,
        format!(
            "{}, {rhs}, #{nzcv:#x}, {}",
            reg(sf, rn, false),
            cond_name(cond)
        ),
    ))
}

fn decode_cond_select(w: u32) -> Option<Decoded> {
    if (w & 0x1fe0_0800) != 0x1a80_0000 || ((w >> 29) & 1) != 0 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let sf = (w >> 31) != 0;
    let op = ((w >> 30) & 1) != 0;
    let cond = (w >> 12) & 0xf;
    let o2 = ((w >> 10) & 1) != 0;
    let dst = reg(sf, rd, false);

    if rn == 31 && rm == 31 && (cond & 0xe) != 0xe {
        let inv = cond_name(cond ^ 1);
        match (op, o2) {
            (false, true) => return Some(seq("cset", format!("{dst}, {inv}"))),
            (true, false) => return Some(seq("csetm", format!("{dst}, {inv}"))),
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
        return Some(seq(mn, format!("{dst}, {src}, {inv}")));
    }
    let mn = match (op, o2) {
        (false, false) => "csel",
        (false, true) => "csinc",
        (true, false) => "csinv",
        (true, true) => "csneg",
    };
    Some(seq(
        mn,
        format!(
            "{dst}, {}, {}, {}",
            reg(sf, rn, false),
            reg(sf, rm, false),
            cond_name(cond)
        ),
    ))
}

fn format_mul_acc(
    mn3: &str,
    mn4: &str,
    dst: &str,
    src1: &str,
    src2: &str,
    acc: Option<&str>,
) -> Decoded {
    acc.map_or_else(
        || seq(mn3, format!("{dst}, {src1}, {src2}")),
        |a| seq(mn4, format!("{dst}, {src1}, {src2}, {a}")),
    )
}

fn decode_three_source(w: u32) -> Option<Decoded> {
    if (w & 0x7f00_0000) != 0x1b00_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let sf = (w >> 31) != 0;
    let op31 = (w >> 21) & 0x7;
    let o0 = ((w >> 15) & 1) != 0;
    let ra = (w >> 10) & 0x1f;

    let decoded = match (op31, o0) {
        (0, false) => format_mul_acc(
            "mul",
            "madd",
            reg(sf, rd, false),
            reg(sf, rn, false),
            reg(sf, rm, false),
            (ra != 31).then(|| reg(sf, ra, false)),
        ),
        (0, true) => format_mul_acc(
            "mneg",
            "msub",
            reg(sf, rd, false),
            reg(sf, rn, false),
            reg(sf, rm, false),
            (ra != 31).then(|| reg(sf, ra, false)),
        ),
        (1, false) if sf => format_mul_acc(
            "smull",
            "smaddl",
            reg_x(rd, false),
            reg_w(rn, false),
            reg_w(rm, false),
            (ra != 31).then(|| reg_x(ra, false)),
        ),
        (1, true) if sf => format_mul_acc(
            "smnegl",
            "smsubl",
            reg_x(rd, false),
            reg_w(rn, false),
            reg_w(rm, false),
            (ra != 31).then(|| reg_x(ra, false)),
        ),
        (2, false) if sf && ra == 31 => seq(
            "smulh",
            format!(
                "{}, {}, {}",
                reg_x(rd, false),
                reg_x(rn, false),
                reg_x(rm, false)
            ),
        ),
        (5, false) if sf => format_mul_acc(
            "umull",
            "umaddl",
            reg_x(rd, false),
            reg_w(rn, false),
            reg_w(rm, false),
            (ra != 31).then(|| reg_x(ra, false)),
        ),
        (5, true) if sf => format_mul_acc(
            "umnegl",
            "umsubl",
            reg_x(rd, false),
            reg_w(rn, false),
            reg_w(rm, false),
            (ra != 31).then(|| reg_x(ra, false)),
        ),
        (6, false) if sf && ra == 31 => seq(
            "umulh",
            format!(
                "{}, {}, {}",
                reg_x(rd, false),
                reg_x(rn, false),
                reg_x(rm, false)
            ),
        ),
        _ => return None,
    };
    Some(decoded)
}

fn decode_two_source(w: u32) -> Option<Decoded> {
    if (w & 0x5fe0_0000) != 0x1ac0_0000 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let rm = (w >> 16) & 0x1f;
    let sf = (w >> 31) != 0;
    let opcode = (w >> 10) & 0x3f;
    let mn = match opcode {
        2 => "udiv",
        3 => "sdiv",
        8 => "lsl",
        9 => "lsr",
        10 => "asr",
        11 => "ror",
        _ => return None,
    };
    Some(seq(
        mn,
        format!(
            "{}, {}, {}",
            reg(sf, rd, false),
            reg(sf, rn, false),
            reg(sf, rm, false)
        ),
    ))
}

fn decode_one_source(w: u32) -> Option<Decoded> {
    let rm = (w >> 16) & 0x1f;
    if (w & 0x5fe0_0000) != 0x5ac0_0000 || rm != 0 {
        return None;
    }
    let rd = w & 0x1f;
    let rn = (w >> 5) & 0x1f;
    let sf = (w >> 31) != 0;
    let opcode = (w >> 10) & 0x3f;
    let mn = match opcode {
        0 => "rbit",
        1 => "rev16",
        2 => {
            if sf {
                "rev32"
            } else {
                "rev"
            }
        }
        3 if sf => "rev",
        4 => "clz",
        5 => "cls",
        _ => return None,
    };
    Some(seq(
        mn,
        format!("{}, {}", reg(sf, rd, false), reg(sf, rn, false)),
    ))
}
