mod load_store;
mod scalar_fp;
mod vector;

use super::Decoded;
use crate::aarch64::Insn;

pub(super) fn decode_simd_or_fp(address: u64, w: u32, insn: Insn) -> Option<Decoded> {
    load_store::decode(address, w, insn)
        .or_else(|| vector::decode(w))
        .or_else(|| scalar_fp::decode(w))
}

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
