//! `AArch64` (macOS arm64 / Linux arm64) instruction-level extractors for V8
//! and Node.js runtime metadata.
//!
//! Decodes compiler-emitted `AArch64` accessors using explicit bit-field checks
//! and [`microscope_debuginfo::aarch64::Insn`], failing loudly when an
//! unrecognized instruction shape is encountered.

use std::sync::Arc;

use microscope_core::ImageAddress;
use microscope_debuginfo::aarch64::Insn;
use object::{Object, ObjectSection, ObjectSymbol, SectionKind, SymbolKind};

use crate::image::v8::{
    Constant, DispatchTable, EmbeddedBlob, Field, InspectorStartup, InspectorTargets, NODEDBG,
    NodeInspector, NodeTasks, V8Layout, V8Version,
};

use super::symbols::{
    find_cpp_function, find_named, find_named_function, function_size, image_bytes,
    is_writable_data, sym_name,
};

// --- Shared AArch64 instruction decoders ---

fn read_text_words(
    object: &object::File<'_>,
    address: u64,
    max_bytes: usize,
) -> Option<Vec<(u64, u32)>> {
    let bytes = object.sections().find_map(|section| {
        if section.kind() != SectionKind::Text {
            return None;
        }
        let start = section.address();
        let end = start.checked_add(section.size())?;
        if !(start..end).contains(&address) {
            return None;
        }
        let data = section.data().ok()?;
        let at = usize::try_from(address - start).ok()?;
        let limit = data.len().min(at.saturating_add(max_bytes));
        data.get(at..limit)
    })?;
    let (chunks, _) = bytes.as_chunks::<4>();
    let mut out = Vec::with_capacity(chunks.len());
    for (idx, &raw) in chunks.iter().enumerate() {
        let pc = address.wrapping_add((idx as u64).wrapping_mul(4));
        out.push((pc, u32::from_le_bytes(raw)));
    }
    Some(out)
}

fn func_words(
    object: &object::File<'_>,
    address: u64,
    size: u64,
    cap: usize,
) -> Option<Vec<(u64, u32)>> {
    let resolved = function_size(object, address, size);
    let len = if resolved == 0 {
        cap
    } else {
        usize::try_from(resolved).ok()?.min(cap)
    };
    read_text_words(object, address, len)
}

const fn sign_extend(val: u64, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((val << shift).cast_signed()) >> shift
}

/// `ADRP xd, page`: returns `(rd, page_va)`.
const fn decode_adrp(pc: u64, word: u32) -> Option<(u8, u64)> {
    if (word & 0x9f00_0000) != 0x9000_0000 {
        return None;
    }
    let rd = (word & 0x1f) as u8;
    let immlo = ((word >> 29) & 0x3) as u64;
    let immhi = ((word >> 5) & 0x7_ffff) as u64;
    let signed = sign_extend((immhi << 2) | immlo, 21);
    Some((rd, (pc & !0xfff).wrapping_add_signed(signed << 12)))
}

/// `ADR xd, target`: returns `(rd, target_va)`.
const fn decode_adr(pc: u64, word: u32) -> Option<(u8, u64)> {
    if (word & 0x9f00_0000) != 0x1000_0000 {
        return None;
    }
    let rd = (word & 0x1f) as u8;
    let immlo = ((word >> 29) & 0x3) as u64;
    let immhi = ((word >> 5) & 0x7_ffff) as u64;
    let signed = sign_extend((immhi << 2) | immlo, 21);
    Some((rd, pc.wrapping_add_signed(signed)))
}

/// `ADD xd, xn, #imm12` (64-bit, optional shift 12): returns `(rd, rn, imm)`.
const fn decode_add_imm(word: u32) -> Option<(u8, u8, u64)> {
    if (word & 0xff80_0000) != 0x9100_0000 {
        return None;
    }
    let shift = (word >> 22) & 1;
    let imm12 = ((word >> 10) & 0xfff) as u64;
    let rn = ((word >> 5) & 0x1f) as u8;
    let rd = (word & 0x1f) as u8;
    Some((rd, rn, if shift == 1 { imm12 << 12 } else { imm12 }))
}

/// `ADD xd, xn, xm` (64-bit shifted register, shift 0): returns `(rd, rn, rm)`.
const fn decode_add_reg(word: u32) -> Option<(u8, u8, u8)> {
    if (word & 0xffe0_fc00) != 0x8b00_0000 {
        return None;
    }
    let rm = ((word >> 16) & 0x1f) as u8;
    let rn = ((word >> 5) & 0x1f) as u8;
    let rd = (word & 0x1f) as u8;
    Some((rd, rn, rm))
}

/// `MOV rd, rm` (`orr xd, xzr, xm` or `orr wd, wzr, wm`): returns `(rd, rm)`.
const fn decode_mov_reg(word: u32) -> Option<(u8, u8)> {
    if (word & 0x7fe0_ffe0) == 0x2a00_03e0 {
        let rm = ((word >> 16) & 0x1f) as u8;
        let rd = (word & 0x1f) as u8;
        return Some((rd, rm));
    }
    None
}

/// `MOVZ rd, #imm16, lsl #(hw*16)`: returns `(rd, shifted_val)`.
const fn decode_movz(word: u32) -> Option<(u8, u64)> {
    if (word & 0x7f80_0000) != 0x5280_0000 {
        return None;
    }
    let hw = (word >> 21) & 3;
    let imm = ((word >> 5) & 0xffff) as u64;
    let rd = (word & 0x1f) as u8;
    Some((rd, imm << (hw * 16)))
}

/// `MOVK rd, #imm16, lsl #(hw*16)`: returns `(rd, hw, imm16)`.
const fn decode_movk(word: u32) -> Option<(u8, u32, u64)> {
    if (word & 0x7f80_0000) != 0x7280_0000 {
        return None;
    }
    let hw = (word >> 21) & 3;
    let imm = ((word >> 5) & 0xffff) as u64;
    let rd = (word & 0x1f) as u8;
    Some((rd, hw, imm))
}

/// `LDR xt, [xn, #uimm]` (64-bit unsigned offset): returns `(rt, rn, byte_offset)`.
const fn decode_ldr64_uimm(word: u32) -> Option<(u8, u8, u64)> {
    if (word & 0xffc0_0000) != 0xf940_0000 {
        return None;
    }
    let imm = ((word >> 10) & 0xfff) as u64;
    let rn = ((word >> 5) & 0x1f) as u8;
    let rt = (word & 0x1f) as u8;
    Some((rt, rn, imm * 8))
}

/// `LDR wt, [xn, #uimm]` (32-bit unsigned offset): returns `(rt, rn, byte_offset)`.
const fn decode_ldr32_uimm(word: u32) -> Option<(u8, u8, u64)> {
    if (word & 0xffc0_0000) != 0xb940_0000 {
        return None;
    }
    let imm = ((word >> 10) & 0xfff) as u64;
    let rn = ((word >> 5) & 0x1f) as u8;
    let rt = (word & 0x1f) as u8;
    Some((rt, rn, imm * 4))
}

/// `LDRH wt, [xn, #uimm]` (16-bit unsigned offset): returns `(rt, rn, byte_offset)`.
const fn decode_ldrh_uimm(word: u32) -> Option<(u8, u8, u64)> {
    if (word & 0xffc0_0000) != 0x7940_0000 {
        return None;
    }
    let imm = ((word >> 10) & 0xfff) as u64;
    let rn = ((word >> 5) & 0x1f) as u8;
    let rt = (word & 0x1f) as u8;
    Some((rt, rn, imm * 2))
}

/// `LDRSB wt/xt, [xn, #uimm]`: returns `(rt, rn, byte_offset)`.
const fn decode_ldrsb_uimm(word: u32) -> Option<(u8, u8, u64)> {
    if (word & 0xff80_0000) != 0x3980_0000 {
        return None;
    }
    let imm = ((word >> 10) & 0xfff) as u64;
    let rn = ((word >> 5) & 0x1f) as u8;
    let rt = (word & 0x1f) as u8;
    Some((rt, rn, imm))
}

/// `LDR dt, [xn, #uimm]` (64-bit FP scalar unsigned offset): returns `(dt, rn, byte_offset)`.
const fn decode_ldr_f64_uimm(word: u32) -> Option<(u8, u8, u64)> {
    if (word & 0xffc0_0000) != 0xfd40_0000 {
        return None;
    }
    let imm = ((word >> 10) & 0xfff) as u64;
    let rn = ((word >> 5) & 0x1f) as u8;
    let rt = (word & 0x1f) as u8;
    Some((rt, rn, imm * 8))
}

/// `LDUR xt, [xn, #simm9]` (64-bit unscaled): returns `(rt, rn, signed_offset)`.
const fn decode_ldur64(word: u32) -> Option<(u8, u8, i64)> {
    if (word & 0xffe0_0c00) != 0xf840_0000 {
        return None;
    }
    let simm9 = sign_extend(((word >> 12) & 0x1ff) as u64, 9);
    let rn = ((word >> 5) & 0x1f) as u8;
    let rt = (word & 0x1f) as u8;
    Some((rt, rn, simm9))
}

/// `LDUR qt, [xn, #simm9]` (128-bit SIMD unscaled): returns `(rt, rn, signed_offset)`.
const fn decode_ldur128(word: u32) -> Option<(u8, u8, i64)> {
    if (word & 0xffe0_0c00) != 0x3cc0_0000 {
        return None;
    }
    let simm9 = sign_extend(((word >> 12) & 0x1ff) as u64, 9);
    let rn = ((word >> 5) & 0x1f) as u8;
    let rt = (word & 0x1f) as u8;
    Some((rt, rn, simm9))
}

/// `STR xt, [xn, #uimm]` (64-bit unsigned offset): returns `(rt, rn, byte_offset)`.
const fn decode_str64_uimm(word: u32) -> Option<(u8, u8, u64)> {
    if (word & 0xffc0_0000) != 0xf900_0000 {
        return None;
    }
    let imm = ((word >> 10) & 0xfff) as u64;
    let rn = ((word >> 5) & 0x1f) as u8;
    let rt = (word & 0x1f) as u8;
    Some((rt, rn, imm * 8))
}

/// `LDAR xt, [xn]` (64-bit load-acquire): returns `(rt, rn)`.
const fn decode_ldar64(word: u32) -> Option<(u8, u8)> {
    if (word & 0xffff_fc00) != 0xc8df_fc00 {
        return None;
    }
    let rn = ((word >> 5) & 0x1f) as u8;
    let rt = (word & 0x1f) as u8;
    Some((rt, rn))
}

/// `LDR xt, [xn, xm, lsl #3]` (64-bit scaled register load): returns `(rt, rn, rm)`.
const fn decode_ldr64_reg_lsl3(word: u32) -> Option<(u8, u8, u8)> {
    // 1111_1000_011_rm_011_1_10_rn_rt (option=011 LSL, S=1 -> scale 3) or UXTW (010)
    if (word & 0xffe0_dc00) != 0xf860_5800 {
        return None;
    }
    let rm = ((word >> 16) & 0x1f) as u8;
    let rn = ((word >> 5) & 0x1f) as u8;
    let rt = (word & 0x1f) as u8;
    Some((rt, rn, rm))
}

/// `BL target` or `B target`: returns `(is_link, target_va)`.
const fn decode_branch(pc: u64, word: u32) -> Option<(bool, u64)> {
    let top = word & 0xfc00_0000;
    if top != 0x1400_0000 && top != 0x9400_0000 {
        return None;
    }
    let is_link = top == 0x9400_0000;
    let simm26 = sign_extend((word & 0x03ff_ffff) as u64, 26);
    Some((is_link, pc.wrapping_add_signed(simm26 << 2)))
}

/// `BLR xn`: returns `rn`.
const fn decode_blr(word: u32) -> Option<u8> {
    if (word & 0xffff_fc1f) != 0xd63f_0000 {
        return None;
    }
    Some(((word >> 5) & 0x1f) as u8)
}

/// `LDP xt1, xt2, [xn, #simm7*8]` (64-bit signed offset): returns `(rt1, rt2, rn, signed_offset)`.
const fn decode_ldp64_offset(word: u32) -> Option<(u8, u8, u8, i64)> {
    if (word & 0xffc0_0000) != 0xa940_0000 {
        return None;
    }
    let simm7 = sign_extend(((word >> 15) & 0x7f) as u64, 7) * 8;
    let rt2 = ((word >> 10) & 0x1f) as u8;
    let rn = ((word >> 5) & 0x1f) as u8;
    let rt1 = (word & 0x1f) as u8;
    Some((rt1, rt2, rn, simm7))
}

/// `CMP xn, xm` (`SUBS xzr, xn, xm` 64-bit shifted register, shift 0): returns `(rn, rm)`.
const fn decode_cmp64_reg(word: u32) -> Option<(u8, u8)> {
    if (word & 0xffe0_fc1f) != 0xeb00_001f {
        return None;
    }
    let rm = ((word >> 16) & 0x1f) as u8;
    let rn = ((word >> 5) & 0x1f) as u8;
    Some((rn, rm))
}

/// `CBZ` / `CBNZ` (64-bit): returns `(is_nz, rt)`.
const fn decode_cbz64(word: u32) -> Option<(bool, u8)> {
    if (word & 0xfe00_0000) != 0xb400_0000 {
        return None;
    }
    let is_nz = ((word >> 24) & 1) != 0;
    let rt = (word & 0x1f) as u8;
    Some((is_nz, rt))
}

const fn is_ret(word: u32) -> bool {
    matches!(Insn::decode(word), Insn::Ret { .. })
}

// --- 1. V8 Accessors (`accessors.rs` AArch64 paths) ---

/// Decodes `ExternalReference::js_dispatch_table_address` on `AArch64`.
pub(super) fn dispatch_table(
    object: &object::File<'_>,
    version: V8Version,
) -> Result<Option<DispatchTable>, Arc<str>> {
    if (version.major, version.minor) < super::LEAPTIERING {
        return Ok(None);
    }

    let addr = object
        .symbols()
        .chain(object.dynamic_symbols())
        .find(|s| {
            s.kind() == SymbolKind::Text
                && s.is_definition()
                && s.name().is_ok_and(|raw| {
                    sym_name(object, raw).starts_with(
                        "_ZN2v88internal17ExternalReference25js_dispatch_table_address",
                    )
                })
        })
        .map(|s| s.address())
        .ok_or_else(|| -> Arc<str> {
            format!("V8 {version} names no ExternalReference::js_dispatch_table_address on AArch64")
                .into()
        })?;

    let words = read_text_words(object, addr, 96)
        .ok_or_else(|| -> Arc<str> { format!("no code at {addr:#x}").into() })?;

    let mut pages = [None::<u64>; 32];
    let mut group_reg: Option<(u8, u64)> = None;

    for &(pc, word) in &words {
        if let Some((rd, page)) = decode_adrp(pc, word) {
            if let Some(slot) = pages.get_mut(usize::from(rd)) {
                *slot = Some(page);
            }
            continue;
        }
        if let Some((rd, rn, imm)) = decode_add_imm(word)
            && rd == 0
            && rn == 0
        {
            return Ok(Some(DispatchTable::Isolate { offset: imm }));
        }
        if let Some((rt, rn, off)) = decode_ldr64_uimm(word) {
            if let Some((gr, group_va)) = group_reg
                && rn == gr
                && rt == 0
            {
                return Ok(Some(DispatchTable::Group {
                    group: ImageAddress::new(group_va),
                    offset: off,
                }));
            }
            if let Some(Some(page)) = pages.get(usize::from(rn)) {
                let target = page.wrapping_add(off);
                if rt == 0 {
                    // Could be `Global` loaded directly or `Group` loaded into x0 first.
                    group_reg = Some((0, target));
                } else {
                    group_reg = Some((rt, target));
                }
            }
            continue;
        }
        if is_ret(word) {
            break;
        }
    }

    Err(format!(
        "V8 {version}'s ExternalReference::js_dispatch_table_address has unrecognized AArch64 shape"
    )
    .into())
}

/// Decodes `v8::Isolate::GetEmbeddedCodeRange` on `AArch64`.
pub(super) fn embedded_blob(object: &object::File<'_>) -> Result<EmbeddedBlob, Arc<str>> {
    let (addr, size) = find_named_function(object, "_ZN2v87Isolate20GetEmbeddedCodeRangeEPPKvPm")
        .ok_or_else(|| -> Arc<str> {
        "the module names no v8::Isolate::GetEmbeddedCodeRange".into()
    })?;
    let words = func_words(object, addr, size, 256)
        .ok_or_else(|| -> Arc<str> { "GetEmbeddedCodeRange has no code".into() })?;

    let mut calls = Vec::new();
    let mut direct_globals = Vec::new();
    let mut pages = [None::<u64>; 32];

    for &(pc, word) in &words {
        if let Some((true, target)) = decode_branch(pc, word) {
            calls.push(target);
        } else if let Some((rd, page)) = decode_adrp(pc, word) {
            if let Some(slot) = pages.get_mut(usize::from(rd)) {
                *slot = Some(page);
            }
        } else if let Some((_rt, rn, off)) = decode_ldr64_uimm(word)
            && let Some(Some(page)) = pages.get(usize::from(rn))
        {
            direct_globals.push((page.wrapping_add(off), 8_u8));
        } else if let Some((_rt, rn, off)) = decode_ldr32_uimm(word)
            && let Some(Some(page)) = pages.get(usize::from(rn))
        {
            direct_globals.push((page.wrapping_add(off), 4_u8));
        } else if is_ret(word) {
            break;
        }
    }

    if let (Some(&code_fn), Some(&code_size_fn), Some(&data_fn), Some(&data_size_fn)) =
        (calls.first(), calls.get(1), calls.get(2), calls.get(3))
        && let (Some(code_va), Some(code_size_va), Some(data_va), Some(data_size_va)) = (
            decode_single_global_load(object, code_fn, true),
            decode_single_global_load(object, code_size_fn, false),
            decode_single_global_load(object, data_fn, true),
            decode_single_global_load(object, data_size_fn, false),
        )
    {
        return Ok(EmbeddedBlob {
            code: ImageAddress::new(code_va),
            code_size: ImageAddress::new(code_size_va),
            data: ImageAddress::new(data_va),
            data_size: ImageAddress::new(data_size_va),
        });
    }

    if let (
        Some(&(code_va, 8)),
        Some(&(code_size_va, _)),
        Some(&(data_va, 8)),
        Some(&(data_size_va, _)),
    ) = (
        direct_globals.first(),
        direct_globals.get(1),
        direct_globals.get(2),
        direct_globals.get(3),
    ) {
        return Ok(EmbeddedBlob {
            code: ImageAddress::new(code_va),
            code_size: ImageAddress::new(code_size_va),
            data: ImageAddress::new(data_va),
            data_size: ImageAddress::new(data_size_va),
        });
    }

    Err("v8::Isolate::GetEmbeddedCodeRange has unrecognized AArch64 shape".into())
}

fn decode_single_global_load(object: &object::File<'_>, addr: u64, is_64: bool) -> Option<u64> {
    let words = read_text_words(object, addr, 64)?;
    let mut pages = [None::<u64>; 32];
    for &(pc, word) in &words {
        if let Some((rd, page)) = decode_adrp(pc, word) {
            if let Some(slot) = pages.get_mut(usize::from(rd)) {
                *slot = Some(page);
            }
        } else if is_64
            && let Some((0, rn, off)) = decode_ldr64_uimm(word)
            && let Some(Some(page)) = pages.get(usize::from(rn))
        {
            return Some(page.wrapping_add(off));
        } else if !is_64
            && let Some((0, rn, off)) = decode_ldr32_uimm(word).or_else(|| decode_ldr64_uimm(word))
            && let Some(Some(page)) = pages.get(usize::from(rn))
        {
            return Some(page.wrapping_add(off));
        } else if is_ret(word) {
            break;
        }
    }
    None
}

/// Decodes `v8::Isolate::IsInUse()` on `AArch64` to recover `entry_stack` offset.
pub(super) fn entry_stack(object: &object::File<'_>) -> Result<u64, Arc<str>> {
    let (addr, size) = find_named_function(object, "_ZN2v87Isolate7IsInUseEv")
        .ok_or_else(|| -> Arc<str> { "the module names no v8::Isolate::IsInUse".into() })?;
    let words = func_words(object, addr, size, 96)
        .ok_or_else(|| -> Arc<str> { "v8::Isolate::IsInUse has no code".into() })?;

    let mut imm_regs = [None::<u64>; 32];
    let mut offset_from_x0 = [None::<u64>; 32];
    offset_from_x0[0] = Some(0);

    for &(_, word) in &words {
        if let Some((rd, val)) = decode_movz(word) {
            if let Some(slot) = imm_regs.get_mut(usize::from(rd)) {
                *slot = Some(val);
            }
        } else if let Some((rd, hw, imm16)) = decode_movk(word) {
            if let Some(Some(cur)) = imm_regs.get_mut(usize::from(rd)) {
                *cur |= imm16 << (hw * 16);
            }
        } else if let Some((rd, rn, imm)) = decode_add_imm(word) {
            if let Some(Some(base)) = offset_from_x0.get(usize::from(rn)).copied()
                && let Some(slot) = offset_from_x0.get_mut(usize::from(rd))
            {
                *slot = Some(base.wrapping_add(imm));
            }
        } else if let Some((rd, rn, rm)) = decode_add_reg(word) {
            let lhs_base = offset_from_x0
                .get(usize::from(rn))
                .copied()
                .flatten()
                .zip(imm_regs.get(usize::from(rm)).copied().flatten());
            let rhs_base = offset_from_x0
                .get(usize::from(rm))
                .copied()
                .flatten()
                .zip(imm_regs.get(usize::from(rn)).copied().flatten());
            if let Some((base, off)) = lhs_base.or(rhs_base)
                && let Some(slot) = offset_from_x0.get_mut(usize::from(rd))
            {
                *slot = Some(base.wrapping_add(off));
            }
        } else if let Some((_rt, rn)) = decode_ldar64(word) {
            if let Some(Some(off)) = offset_from_x0.get(usize::from(rn)) {
                return Ok(*off);
            }
        } else if let Some((_rt, rn, off)) = decode_ldr64_uimm(word) {
            if let Some(Some(base)) = offset_from_x0.get(usize::from(rn)) {
                return Ok(base.wrapping_add(off));
            }
        } else if is_ret(word) {
            break;
        }
    }

    Err("v8::Isolate::IsInUse has unrecognized AArch64 shape".into())
}

/// Decodes `napi_get_node_version` on `AArch64` to recover the `napi_node_version` address.
pub(super) fn node_version_address(object: &object::File<'_>) -> Result<u64, Arc<str>> {
    let (addr, size) = find_named_function(object, "napi_get_node_version")
        .ok_or_else(|| -> Arc<str> { "the module names no napi_get_node_version".into() })?;
    let words = func_words(object, addr, size, 128)
        .ok_or_else(|| -> Arc<str> { "napi_get_node_version has no code".into() })?;

    let mut pages = [None::<u64>; 32];
    let mut addrs = [None::<u64>; 32];
    for &(pc, word) in &words {
        if let Some((rd, page)) = decode_adrp(pc, word) {
            if let Some(slot) = pages.get_mut(usize::from(rd)) {
                *slot = Some(page);
            }
        } else if let Some((rd, rn, imm)) = decode_add_imm(word) {
            if let Some(Some(page)) = pages.get(usize::from(rn))
                && let Some(slot) = addrs.get_mut(usize::from(rd))
            {
                *slot = Some(page.wrapping_add(imm));
            }
        } else if let Some((rt, rn, 0)) = decode_str64_uimm(word)
            && rn == 1
            && let Some(Some(va)) = addrs.get(usize::from(rt))
        {
            return Ok(*va);
        } else if is_ret(word) {
            break;
        }
    }
    Err("napi_get_node_version has unrecognized AArch64 shape".into())
}

// --- 2. Node Tasks (`node_tasks.rs` AArch64 path) ---

#[expect(
    clippy::too_many_lines,
    reason = "recovers all NodeTasks offsets from exported AArch64 methods in one pass"
)]
pub(super) fn node_tasks(
    object: &object::File<'_>,
    layout: &V8Layout,
) -> Result<NodeTasks, Arc<str>> {
    let needed = |name: &str| -> Result<u64, Arc<str>> {
        find_named(object, name)
            .map(|(a, _)| a)
            .ok_or_else(|| format!("the module names no {name}").into())
    };

    // 1. `v8::Isolate::GetCurrentContext` -> `ldr xr, [x0, #off]; cbz xr`
    let current_context = {
        let (addr, size) = find_named_function(object, "_ZN2v87Isolate17GetCurrentContextEv")
            .ok_or("the module names no v8::Isolate::GetCurrentContext")?;
        let words = func_words(object, addr, size, 64)
            .ok_or("v8::Isolate::GetCurrentContext has no code")?;
        let mut found = None;
        let mut loaded: Option<(u8, u64)> = None;
        for &(_, word) in &words {
            if let Some((rt, 0, off)) = decode_ldr64_uimm(word) {
                loaded = Some((rt, off));
            } else if let Some((false, rt)) = decode_cbz64(word)
                && let Some((lr, off)) = loaded
                && lr == rt
            {
                found = Some(off);
                break;
            }
        }
        found.ok_or("v8::Isolate::GetCurrentContext has unrecognized AArch64 shape")?
    };

    // 2. `node::timers::BindingData::SetupTimers` -> `(environment_slot, tag_slot, principal_realm)`
    let tag = layout
        .constant(Constant::HeapObjectTag)
        .ok_or("the layout has no heap object tag")?
        .cast_unsigned();
    let elements = layout
        .field(Field::ContextElements)
        .ok_or("the layout has no context elements")?;
    let index = layout
        .constant(Constant::ContextEmbedderDataIndex)
        .ok_or("the layout has no embedder data slot")?
        .cast_unsigned();
    let embedder_data = (elements + 8 * index).wrapping_sub(tag);

    let (environment_slot, tag_slot, principal_realm) = {
        let (addr, size) = find_named_function(
            object,
            "_ZN4node6timers11BindingData11SetupTimersERKN2v820FunctionCallbackInfoINS2_5ValueEEE",
        )
        .ok_or("the module names no node::timers::BindingData::SetupTimers")?;
        let (set_timers_addr, _) = find_named_function(
            object,
            "_ZN4node14PrincipalRealm28set_timers_callback_functionEN2v85LocalINS1_8FunctionEEE",
        )
        .ok_or("the module names no node::PrincipalRealm::set_timers_callback_function")?;
        let context_tag_addr = needed("_ZN4node18ContextEmbedderTag18kNodeContextTagPtrE")?;

        let words = func_words(object, addr, size, 1024).ok_or("SetupTimers has no code")?;

        let mut embedder_reg: Option<u8> = None;
        let mut add_offsets = [None::<u64>; 32];
        let mut tag_slot: Option<u64> = None;
        let mut env_slot: Option<u64> = None;
        let mut env_reg: Option<u8> = None;
        let mut realm_off: Option<u64> = None;
        let mut pages = [None::<u64>; 32];
        let mut saw_tag_ptr = false;
        let mut pending_realm: Option<u64> = None;

        for &(pc, word) in &words {
            if let Some((rd, page)) = decode_adrp(pc, word)
                && let Some(slot) = pages.get_mut(usize::from(rd))
            {
                *slot = Some(page);
            }
            // Locate `ldur x8, [x8, #embedder_data]`
            if let Some((rt, _rn, simm)) = decode_ldur64(word)
                && simm >= 0
                && simm.cast_unsigned() == embedder_data
            {
                embedder_reg = Some(rt);
                add_offsets = [None; 32];
                continue;
            }
            if let Some(ereg) = embedder_reg {
                if let Some((rd, rn, imm)) = decode_add_imm(word)
                    && rn == ereg
                {
                    if let Some(slot) = add_offsets.get_mut(usize::from(rd)) {
                        *slot = Some(imm);
                    }
                    continue;
                }
                if let Some((rt, rn, 0)) = decode_ldr64_uimm(word)
                    && let Some(Some(off)) = add_offsets.get(usize::from(rn)).copied()
                {
                    if !saw_tag_ptr && tag_slot.is_none() {
                        tag_slot = Some(off);
                    } else if saw_tag_ptr && env_slot.is_none() {
                        env_slot = Some(off);
                        env_reg = Some(rt);
                    }
                    continue;
                }
                if let Some((_rt, rn, off)) = decode_ldr64_uimm(word)
                    && let Some(Some(page)) = pages.get(usize::from(rn))
                    && page.wrapping_add(off) == context_tag_addr
                {
                    saw_tag_ptr = true;
                    continue;
                }
            }
            if let Some(er) = env_reg
                && let Some((0, rn, off)) = decode_ldr64_uimm(word)
                && rn == er
            {
                pending_realm = Some(off);
            }
            if let Some((_, target)) = decode_branch(pc, word)
                && target == set_timers_addr
                && let Some(off) = pending_realm
            {
                realm_off = Some(off);
            }
        }

        (
            env_slot.ok_or("SetupTimers: could not recover environment_slot on AArch64")?,
            tag_slot.ok_or("SetupTimers: could not recover tag_slot on AArch64")?,
            realm_off.ok_or("SetupTimers: could not recover principal_realm on AArch64")?,
        )
    };

    // 3. `node::PrincipalRealm::set_timers_callback_function` -> `timers_callback` offset
    let timers_callback = {
        let (addr, size) = find_named_function(
            object,
            "_ZN4node14PrincipalRealm28set_timers_callback_functionEN2v85LocalINS1_8FunctionEEE",
        )
        .ok_or("the module names no PrincipalRealm::set_timers_callback_function")?;
        let words = func_words(object, addr, size, 256)
            .ok_or("set_timers_callback_function has no code")?;
        let mut this_reg: u8 = 0;
        let mut found = None;
        for &(_, word) in &words {
            if let Some((rd, 0)) = decode_mov_reg(word)
                && rd >= 19
            {
                this_reg = rd;
            }
            if let Some((31, rn, off)) = decode_str64_uimm(word)
                && rn == this_reg
            {
                // `str xzr, [this_reg, #off]` clears the Global<Function> slot!
                found = Some(off);
                break;
            }
        }
        found.ok_or("set_timers_callback_function has unrecognized AArch64 shape")?
    };

    // 4. `node::AsyncWrap::MemoryInfoName` -> `(provider_type, provider_names)`
    let (provider_type, provider_names) = {
        let (addr, size) = find_named_function(object, "_ZNK4node9AsyncWrap14MemoryInfoNameEv")
            .ok_or("the module names no AsyncWrap::MemoryInfoName")?;
        let words =
            func_words(object, addr, size, 128).ok_or("AsyncWrap::MemoryInfoName has no code")?;
        let mut ptype: Option<(u8, u64)> = None;
        let mut pages = [None::<u64>; 32];
        let mut tables = [None::<u64>; 32];
        let mut found = None;
        for &(pc, word) in &words {
            if let Some((rt, 0, off)) = decode_ldr32_uimm(word) {
                ptype = Some((rt, off));
            } else if let Some((rd, page)) = decode_adrp(pc, word) {
                if let Some(slot) = pages.get_mut(usize::from(rd)) {
                    *slot = Some(page);
                }
            } else if let Some((rd, rn, imm)) = decode_add_imm(word) {
                if let Some(Some(page)) = pages.get(usize::from(rn))
                    && let Some(slot) = tables.get_mut(usize::from(rd))
                {
                    *slot = Some(page.wrapping_add(imm));
                }
            } else if let Some((0, rn, rm)) = decode_ldr64_reg_lsl3(word)
                && let (Some((idx_reg, pt_off)), Some(Some(tbl))) =
                    (ptype, tables.get(usize::from(rn)).copied())
                && rm == idx_reg
            {
                found = Some((pt_off, tbl));
                break;
            }
        }
        found.ok_or("AsyncWrap::MemoryInfoName has unrecognized AArch64 shape")?
    };

    // 5. `node::AsyncWrap::GetAsyncId` -> `(object_wrapper, async_id)`
    let (wrapper_minus_tag, async_id) = {
        let (addr, size) = find_named_function(
            object,
            "_ZN4node9AsyncWrap10GetAsyncIdERKN2v820FunctionCallbackInfoINS1_5ValueEEE",
        )
        .ok_or("the module names no AsyncWrap::GetAsyncId")?;
        let words =
            func_words(object, addr, size, 256).ok_or("AsyncWrap::GetAsyncId has no code")?;
        let mut wrapper: Option<u64> = None;
        let mut id_off: Option<u64> = None;
        for &(_, word) in &words {
            if let Some((0, _rn, simm)) = decode_ldur64(word)
                && simm > 0
            {
                wrapper = Some(simm.cast_unsigned());
            } else if let Some((0, 0, off)) = decode_ldr_f64_uimm(word) {
                id_off = Some(off);
            }
        }
        (
            wrapper.ok_or("AsyncWrap::GetAsyncId: could not recover wrapper offset on AArch64")?,
            id_off.ok_or("AsyncWrap::GetAsyncId: could not recover async_id offset on AArch64")?,
        )
    };

    let mut nodedbg = [ImageAddress::new(0); NODEDBG.len()];
    for (slot, name) in nodedbg.iter_mut().zip(NODEDBG) {
        *slot = ImageAddress::new(needed(name)?);
    }

    Ok(NodeTasks {
        current_context,
        environment_slot,
        tag_slot,
        context_tag: ImageAddress::new(needed(
            "_ZN4node18ContextEmbedderTag18kNodeContextTagPtrE",
        )?),
        principal_realm,
        timers_callback,
        provider_type,
        provider_names: ImageAddress::new(provider_names),
        async_id,
        object_wrapper: wrapper_minus_tag.wrapping_add(tag),
        nodedbg,
        pool: None,
    })
}

// --- 3. Node Inspector (`inspector.rs`, `inspector_activation.rs`, `inspector_targets.rs` AArch64 paths) ---

/// Recovers the complete [`NodeInspector`] layout from an `AArch64` Node binary
/// (supporting both `libc++` Mach-O and `libstdc++` ELF builds).
#[expect(
    clippy::too_many_lines,
    reason = "proves inspector activation, URL offsets, close hooks, startup hooks, and targets together"
)]
pub(super) fn node_inspector(object: &object::File<'_>) -> Result<NodeInspector, Arc<str>> {
    // 1. Agent::GetWsUrl -> `io` offset (`ldr x0, [x0, #io]; cbz x0`)
    let io = {
        let (addr, size) = find_cpp_function(
            object,
            "GetWsUrl",
            "node::inspector::Agent::GetWsUrl() const",
        )
        .ok_or("the module names no node::inspector::Agent::GetWsUrl")?;
        let words = func_words(object, addr, size, 128).ok_or("Agent::GetWsUrl has no code")?;
        let mut found = None;
        for &(_, word) in &words {
            if let Some((0, 0, off)) = decode_ldr64_uimm(word) {
                found = Some(off);
                break;
            }
        }
        found.ok_or("Agent::GetWsUrl has unrecognized AArch64 shape")?
    };

    // 2. InspectorIo::GetWsUrl -> `(host_port, host, port, id)` around `bl FormatWsAddress`
    let (host_port, host, port, id) = {
        let (addr, size) = find_cpp_function(
            object,
            "GetWsUrl",
            "node::inspector::InspectorIo::GetWsUrl() const",
        )
        .ok_or("the module names no node::inspector::InspectorIo::GetWsUrl")?;
        let (fmt_addr, _) = find_cpp_function(
            object,
            "FormatWsAddress",
            "node::inspector::FormatWsAddress(std::string const&, int, std::string const&, bool)",
        )
        .ok_or("the module names no node::inspector::FormatWsAddress")?;
        let words =
            func_words(object, addr, size, 512).ok_or("InspectorIo::GetWsUrl has no code")?;

        let mut this_reg: u8 = 0;
        let mut host_port_reg: Option<(u8, u64)> = None;
        let mut found_host: Option<u64> = None;
        let mut found_port: Option<u64> = None;
        let mut found_id: Option<u64> = None;
        let mut result = None;

        for &(pc, word) in &words {
            if let Some((rd, 0)) = decode_mov_reg(word)
                && rd >= 19
            {
                this_reg = rd;
            }
            if let Some((rt, rn, off)) = decode_ldr64_uimm(word)
                && rn == this_reg
                && off > 0
                && off <= 256
            {
                host_port_reg = Some((rt, off));
            }
            if let Some((hpr, _)) = host_port_reg {
                if let Some((1, rn, off)) = decode_ldrh_uimm(word)
                    && rn == hpr
                {
                    found_port = Some(off);
                }
                if let Some((0, rn, off)) = decode_add_imm(word)
                    && rn == hpr
                {
                    found_host = Some(off);
                }
            }
            if let Some((2, rn, off)) = decode_add_imm(word)
                && rn == this_reg
            {
                found_id = Some(off);
            }
            if let Some((true, target)) = decode_branch(pc, word)
                && target == fmt_addr
                && let (Some((_, hp)), Some(h), Some(p), Some(i)) =
                    (host_port_reg, found_host, found_port, found_id)
            {
                result = Some((hp, h, p, i));
                break;
            }
        }
        result.ok_or("InspectorIo::GetWsUrl has unrecognized AArch64 shape")?
    };

    // 3. Activation (`signal_handler`, `registry`, `vector`, `startup`)
    let (signal_handler, registry, vector, startup) = inspector_activation_arm64(object)?;

    // 4. Close hooks (`SameThreadInspectorSession::Dispatch`, `Agent::Stop`)
    let close = find_cpp_function(
        object,
        "SameThreadInspectorSession",
        "node::inspector::_GLOBAL__N_1::SameThreadInspectorSession::Dispatch(v8_inspector::StringView const&)",
    )
    .zip(find_cpp_function(
        object,
        "Stop",
        "node::inspector::Agent::Stop()",
    ))
    .map(|((d, _), (s, _))| (ImageAddress::new(d), ImageAddress::new(s)));

    // 5. Targets (`InspectorIoDelegate::GetTargetIds` + `InspectorSocketServer` callers)
    let targets = inspector_targets_arm64(object)?;

    Ok(NodeInspector {
        registry,
        signal_handler,
        vector,
        io,
        host_port,
        host,
        port,
        id,
        close,
        startup,
        targets,
    })
}

/// Fallback for stripped Node binaries: recovers `(StartIoThreadWakeup, Option<StartIoThreadMain>)`
/// by scanning `Agent::Start` for the `adr x1, <wakeup>` passed to `node::RegisterSignalHandler`
/// and the `adr x2, <main>` passed to `pthread_create`.
fn find_activation_via_agent_start(object: &object::File<'_>) -> Option<(u64, Option<u64>)> {
    let (start_addr, start_size) = find_cpp_function(
        object,
        "Agent5Start",
        "node::inspector::Agent::Start(std::string const&, node::DebugOptions const&, std::shared_ptr<node::ExclusiveAccess<node::HostPort, node::MutexBase<node::LibuvMutexTraits>>>, bool)",
    )?;
    let (reg_addr, _) = find_cpp_function(
        object,
        "RegisterSignalHandler",
        "node::RegisterSignalHandler(int, void (*)(int, siginfo_t*, void*), bool)",
    )?;
    let words = func_words(object, start_addr, start_size, 2048)?;
    let mut x1_adr = None;
    let mut x2_adrs = Vec::new();
    let mut wakeup = None;
    for &(pc, word) in &words {
        if let Some((rd, target)) = decode_adr(pc, word) {
            if rd == 1 {
                x1_adr = Some(target);
            } else if rd == 2 {
                x2_adrs.push(target);
            }
        } else if let Some((true, target)) = decode_branch(pc, word)
            && target == reg_addr
            && let Some(w) = x1_adr
        {
            wakeup = Some(w);
            break;
        }
    }
    Some((wakeup?, x2_adrs.last().copied()))
}

const ARM64_REGISTRIES: [(&str, bool); 4] = [
    (
        "_ZN4node9inspector12_GLOBAL__N_1L22start_io_thread_agentsE",
        true,
    ),
    (
        "_ZN4node9inspector12_GLOBAL__N_122start_io_thread_agentsE",
        true,
    ),
    (
        "_ZN4node9inspector12_GLOBAL__N_1L21start_io_thread_asyncE",
        false,
    ),
    (
        "_ZN4node9inspector12_GLOBAL__N_121start_io_thread_asyncE",
        false,
    ),
];

fn extract_request_io_thread_async_offset(object: &object::File<'_>) -> Option<u64> {
    let (req_addr, req_size) = find_cpp_function(
        object,
        "RequestIoThreadStart",
        "node::inspector::Agent::RequestIoThreadStart()",
    )?;
    let async_send_fn = find_named_function(object, "uv_async_send").map(|(a, _)| a);
    let words = func_words(object, req_addr, req_size, 512)?;
    let mut this_reg = 0_u8;
    let mut candidate_off: Option<u64> = None;
    for &(pc, word) in &words {
        if let Some((rd, rm)) = decode_mov_reg(word)
            && rm == this_reg
        {
            this_reg = rd;
        } else if let Some((0, rn, off)) = decode_ldr64_uimm(word)
            && rn == this_reg
            && off > 0
            && off <= 4096
        {
            candidate_off = Some(off);
        } else if let Some((_, target)) = decode_branch(pc, word) {
            if let Some(off) = candidate_off
                && async_send_fn.is_none_or(|fn_addr| target == fn_addr)
            {
                return Some(off);
            }
            candidate_off = None;
        } else if is_ret(word) {
            break;
        }
    }
    None
}

fn inspector_activation_arm64(
    object: &object::File<'_>,
) -> Result<(ImageAddress, ImageAddress, bool, Option<InspectorStartup>), Arc<str>> {
    let (handler_addr, handler_size) = find_cpp_function(
        object,
        "StartIoThreadWakeup",
        "node::inspector::_GLOBAL__N_1::StartIoThreadWakeup(int, siginfo_t*, void*)",
    )
    .or_else(|| find_activation_via_agent_start(object).map(|(h, _)| (h, 64)))
    .ok_or("the module names no StartIoThreadWakeup")?;

    // Extract semaphore address and `uv_sem_post` target from `StartIoThreadWakeup`.
    let handler_words = func_words(object, handler_addr, handler_size, 64)
        .ok_or("StartIoThreadWakeup has no code")?;
    let mut pages = [None::<u64>; 32];
    let mut sem_addr: Option<u64> = None;
    let mut sem_post_target: Option<u64> = None;
    for &(pc, word) in &handler_words {
        if let Some((rd, page)) = decode_adrp(pc, word) {
            if let Some(slot) = pages.get_mut(usize::from(rd)) {
                *slot = Some(page);
            }
        } else if let Some((0, rn, imm)) = decode_add_imm(word)
            && let Some(Some(page)) = pages.get(usize::from(rn))
        {
            sem_addr = Some(page.wrapping_add(imm));
        } else if let Some((_, target)) = decode_branch(pc, word)
            && sem_addr.is_some()
        {
            sem_post_target = Some(target);
            break;
        }
    }
    let sem_addr = sem_addr.ok_or("StartIoThreadWakeup does not address start_io_thread_sem")?;

    // Check named registry symbols (`start_io_thread_agents` vector vs `start_io_thread_async`).
    let mut named_registry: Option<(u64, bool)> = None;
    for (name, is_vec) in ARM64_REGISTRIES {
        if let Some((addr, _)) = find_named(object, name)
            && is_writable_data(object, addr, if is_vec { 24 } else { 8 })
        {
            if named_registry.is_some_and(|prev| prev != (addr, is_vec)) {
                return Err("Node's inspector registry symbols disagree".into());
            }
            named_registry = Some((addr, is_vec));
        }
    }

    // Locate `StartIoThreadMain` (either directly by symbol or via `adr` inside `Agent::Start`).
    let main_addr = find_cpp_function(
        object,
        "StartIoThreadMain",
        "node::inspector::_GLOBAL__N_1::StartIoThreadMain(void*)",
    )
    .map(|(a, _)| a)
    .or_else(|| find_activation_via_agent_start(object).and_then(|(_, m)| m))
    .ok_or("the module names no StartIoThreadMain")?;

    let main_words =
        read_text_words(object, main_addr, 768).ok_or("StartIoThreadMain has no code")?;
    let sem_wait_fn = find_named_function(object, "uv_sem_wait").map(|(a, _)| a);

    // Walk `StartIoThreadMain`:
    // - `adrp + add x_base, ...` computes base near `sem_addr`
    // - `add x0, x_base, #d` where `base + d == sem_addr` followed by `bl uv_sem_wait`
    //   -> `before_wait = bl_pc`, `after_wait = bl_pc + 4`
    // - single-agent (`vector = false`): `ldr x_agent, [x_reg, #off]` + `cbz x_agent`
    // - vector-of-agents (`vector = true`): `ldp x_b, x_e, [x_base, #off]` (or paired `ldr`
    //   at `va` and `va + 8`) + `cmp x_b, x_e`
    let mut m_pages = [None::<u64>; 32];
    let mut m_addrs = [None::<u64>; 32];
    let mut last_x0: Option<u64> = None;
    let mut wait_calls: Vec<(u64, u64)> = Vec::new();
    let mut registry_candidate: Option<(u64, bool)> = named_registry;
    let mut last_global_ldr: Option<(u8, u64)> = None;
    let mut last_pair_regs: Option<(u8, u8, u64)> = None;

    for &(pc, word) in &main_words {
        if let Some((rd, page)) = decode_adrp(pc, word) {
            if let Some(slot) = m_pages.get_mut(usize::from(rd)) {
                *slot = Some(page);
            }
        } else if let Some((rd, rn, imm)) = decode_add_imm(word) {
            let base = m_addrs
                .get(usize::from(rn))
                .copied()
                .flatten()
                .or_else(|| m_pages.get(usize::from(rn)).copied().flatten());
            if let Some(b) = base {
                let va = b.wrapping_add(imm);
                if let Some(slot) = m_addrs.get_mut(usize::from(rd)) {
                    *slot = Some(va);
                }
                if rd == 0 {
                    last_x0 = Some(va);
                }
            }
        } else if let Some((true, target)) = decode_branch(pc, word) {
            if last_x0 == Some(sem_addr)
                && Some(target) != sem_post_target
                && sem_wait_fn.is_none_or(|fn_addr| target == fn_addr)
            {
                wait_calls.push((pc, target));
            }
            last_x0 = None;
        } else if let Some((rt1, rt2, rn, off)) = decode_ldp64_offset(word)
            && registry_candidate.is_none()
        {
            let base = m_addrs
                .get(usize::from(rn))
                .copied()
                .flatten()
                .or_else(|| m_pages.get(usize::from(rn)).copied().flatten());
            if let Some(b) = base {
                let va = b.wrapping_add_signed(off);
                if is_writable_data(object, va, 24) {
                    last_pair_regs = Some((rt1, rt2, va));
                }
            }
        } else if let Some((rt, rn, off)) = decode_ldr64_uimm(word)
            && registry_candidate.is_none()
        {
            let base = m_addrs
                .get(usize::from(rn))
                .copied()
                .flatten()
                .or_else(|| m_pages.get(usize::from(rn)).copied().flatten());
            if let Some(b) = base {
                let va = b.wrapping_add(off);
                if let Some((prev_rt, prev_va)) = last_global_ldr
                    && va == prev_va.wrapping_add(8)
                    && is_writable_data(object, prev_va, 24)
                {
                    last_pair_regs = Some((prev_rt, rt, prev_va));
                }
                if is_writable_data(object, va, 8) {
                    last_global_ldr = Some((rt, va));
                }
            }
        } else if let Some((rn, rm)) = decode_cmp64_reg(word)
            && let Some((r1, r2, va)) = last_pair_regs
            && ((rn == r1 && rm == r2) || (rn == r2 && rm == r1))
            && registry_candidate.is_none()
        {
            registry_candidate = Some((va, true));
        } else if let Some((false, rt)) = decode_cbz64(word)
            && let Some((lrt, va)) = last_global_ldr
            && lrt == rt
            && registry_candidate.is_none()
        {
            registry_candidate = Some((va, false));
        } else if is_ret(word) {
            break;
        }
    }

    let (registry, vector) = registry_candidate
        .ok_or("StartIoThreadMain does not load start_io_thread_async/start_io_thread_agents")?;

    // All semaphore-wait calls on `sem_addr` must invoke the same `uv_sem_wait` target;
    // prefer the loop's `uv_sem_wait` call (second call if there's an initial + loop wait).
    let wait_pc = match wait_calls.first().copied() {
        Some((_, first_target)) if wait_calls.iter().all(|&(_, t)| t == first_target) => wait_calls
            .get(1)
            .or_else(|| wait_calls.first())
            .map(|&(pc, _)| pc),
        _ => None,
    };

    let check_addr = find_cpp_function(
        object,
        "CheckImmediate",
        "node::Environment::CheckImmediate(uv_check_s*)",
    )
    .map(|(a, _)| ImageAddress::new(a));
    let async_offset = if vector {
        extract_request_io_thread_async_offset(object)
    } else {
        Some(0)
    };

    let startup = match (wait_pc, check_addr, async_offset) {
        (Some(wp), Some(check), Some(async_offset)) => Some(InspectorStartup {
            before_wait: ImageAddress::new(wp),
            after_wait: ImageAddress::new(wp.wrapping_add(4)),
            check,
            async_offset,
        }),
        _ => None,
    };

    Ok((
        ImageAddress::new(handler_addr),
        ImageAddress::new(registry),
        vector,
        startup,
    ))
}

fn inspector_targets_arm64(object: &object::File<'_>) -> Result<InspectorTargets, Arc<str>> {
    let (entry_addr, entry_size) = find_cpp_function(
        object,
        "GetTargetIds",
        "node::inspector::InspectorIoDelegate::GetTargetIds()",
    )
    .ok_or("the module names no InspectorIoDelegate::GetTargetIds")?;

    let words =
        func_words(object, entry_addr, entry_size, 256).ok_or("GetTargetIds has no code")?;

    // On Darwin `libc++` (24-byte SSO `std::string`), `GetTargetIds` reads either
    // `ldrsb w8, [x0, #off + 23]` or `ldur q0, [x0, #off]`; on `libstdc++` (32-byte),
    // two 8-byte loads `[x0, #off]` and `[x0, #off + 8]`.
    let mut source_off: Option<u64> = None;
    for &(_, word) in &words {
        if let Some((_, 0, simm)) = decode_ldur128(word)
            && simm > 0
            && simm <= 4096
        {
            source_off = Some(simm.cast_unsigned());
            break;
        }
        if let Some((_, 0, off)) = decode_ldrsb_uimm(word)
            && off >= 23
            && (off - 23).is_multiple_of(8)
        {
            source_off = Some(off - 23);
            break;
        }
    }
    let source = source_off.ok_or("GetTargetIds: could not recover target_id offset on AArch64")?;

    let find_vtable_slot4_caller = |clue: &str, canonical: &str| -> Option<ImageAddress> {
        let (addr, size) = find_cpp_function(object, clue, canonical)?;
        let resolved = function_size(object, addr, size);
        let len = usize::try_from(resolved).ok()?.min(65536);
        let bytes = image_bytes(object, addr, len, true)?;
        let (chunks, _) = bytes.as_chunks::<4>();
        let mut slot4_regs = [false; 32];
        let mut matches = Vec::new();
        for (idx, &raw) in chunks.iter().enumerate() {
            let pc = addr.wrapping_add((idx as u64).wrapping_mul(4));
            let word = u32::from_le_bytes(raw);
            if let Some((rt, _rn, off)) = decode_ldr64_uimm(word) {
                if let Some(slot) = slot4_regs.get_mut(usize::from(rt)) {
                    *slot = off == 0x20;
                }
            } else if let Some(rn) = decode_blr(word) {
                if slot4_regs.get(usize::from(rn)).copied().unwrap_or(false) {
                    matches.push(ImageAddress::new(pc.wrapping_add(4)));
                }
                // Call clobbers caller-saved registers x0..x18.
                for slot in slot4_regs.iter_mut().take(19) {
                    *slot = false;
                }
            } else if decode_branch(pc, word).is_some_and(|(is_link, _)| is_link) {
                for slot in slot4_regs.iter_mut().take(19) {
                    *slot = false;
                }
            } else if let Some((rd, rm)) = decode_mov_reg(word) {
                let carried = slot4_regs.get(usize::from(rm)).copied().unwrap_or(false);
                if let Some(slot) = slot4_regs.get_mut(usize::from(rd)) {
                    *slot = carried;
                }
            }
        }
        match matches.as_slice() {
            &[only] => Some(only),
            _ => None,
        }
    };

    let start = find_vtable_slot4_caller(
        "InspectorSocketServer",
        "node::inspector::InspectorSocketServer::Start()",
    )
    .ok_or("InspectorSocketServer::Start vtable call not proven on AArch64")?;
    let end = find_vtable_slot4_caller(
        "SessionTerminated",
        "node::inspector::InspectorSocketServer::SessionTerminated(int)",
    )
    .ok_or("InspectorSocketServer::SessionTerminated vtable call not proven on AArch64")?;
    let list = find_vtable_slot4_caller(
        "SendListResponse",
        "node::inspector::InspectorSocketServer::SendListResponse(node::inspector::InspectorSocket*, std::string const&, node::inspector::SocketSession*)",
    )
    .ok_or("InspectorSocketServer::SendListResponse vtable call not proven on AArch64")?;
    let upgrade = find_vtable_slot4_caller(
        "TargetExists",
        "node::inspector::InspectorSocketServer::TargetExists(std::string const&)",
    )
    .ok_or("InspectorSocketServer::TargetExists vtable call not proven on AArch64")?;

    Ok(InspectorTargets {
        entry: ImageAddress::new(entry_addr),
        source,
        hidden: [start, end, list],
        upgrade,
    })
}

#[cfg(all(test, target_os = "macos", target_arch = "aarch64"))]
mod tests {
    use std::process::Command;

    use microscope_debuginfo::ThreadLocal;

    use super::super::{add_thread_locals, builtin_ranges, carries_runtime, runtime};
    use crate::image::v8::CURRENT_ISOLATE;

    #[test]
    fn extracts_complete_v8_and_node_runtime_from_host_arm64_node() {
        let out = Command::new("node")
            .args(["-p", "process.execPath"])
            .output()
            .expect("invoke node");
        assert!(out.status.success(), "node -p process.execPath failed");
        let node_path = String::from_utf8(out.stdout)
            .expect("utf8")
            .trim()
            .to_owned();
        let bytes = std::fs::read(&node_path).expect("read node binary");
        let slice = microscope_debuginfo::debug_info::macho::extract_macho_slice(&bytes)
            .expect("extract Mach-O arm64 slice");
        let obj = object::File::parse(slice).expect("parse Mach-O node");

        assert!(
            carries_runtime(&obj),
            "carries_runtime must be true on macOS arm64 node"
        );

        let mut tls = std::collections::BTreeMap::new();
        add_thread_locals(&obj, &mut tls);
        let isolate_tls = tls
            .get(CURRENT_ISOLATE)
            .expect("CURRENT_ISOLATE TLS entry")
            .as_ref()
            .expect("CURRENT_ISOLATE decoded");
        assert!(
            matches!(isolate_tls, ThreadLocal::MachOTlv(addr) if addr.get() != 0),
            "expected ThreadLocal::MachOTlv, got {isolate_tls:?}"
        );

        let builtins = builtin_ranges(&obj);
        assert!(
            builtins.len() > 100,
            "expected >100 V8 builtin ranges, got {}",
            builtins.len()
        );

        let rt = runtime(&obj).expect("extract V8Runtime from macOS arm64 node");
        eprintln!(
            "node={node_path} V8={} node_release={:?}",
            rt.version, rt.node
        );
        assert!(rt.layout.is_ok(), "layout failed: {:?}", rt.layout);
        assert!(
            rt.dispatch_table.as_ref().is_ok_and(Option::is_some),
            "dispatch_table failed: {:?}",
            rt.dispatch_table
        );
        assert!(
            rt.embedded_blob.is_ok(),
            "embedded_blob failed: {:?}",
            rt.embedded_blob
        );
        assert!(
            rt.entry_stack.is_ok(),
            "entry_stack failed: {:?}",
            rt.entry_stack
        );
        let rel = rt.node.as_ref().expect("node release");
        assert_eq!(rel.major, 24);
        let tasks = rt.tasks.as_ref().expect("node tasks layout");
        eprintln!(
            "tasks: ctx={:#x} env_slot={:#x} tag_slot={:#x} realm={:#x} timers_cb={:#x} ptype={:#x} wrapper={:#x} async_id={:#x}",
            tasks.current_context,
            tasks.environment_slot,
            tasks.tag_slot,
            tasks.principal_realm,
            tasks.timers_callback,
            tasks.provider_type,
            tasks.object_wrapper,
            tasks.async_id
        );
        let insp = rt.inspector.as_ref().expect("node inspector layout");
        eprintln!(
            "inspector: registry={:#x} vec={} sig={:#x} io={:#x} hp={:#x} host={:#x} port={:#x} id={:#x} close={:?} startup={:?} targets={:?}",
            insp.registry.get(),
            insp.vector,
            insp.signal_handler.get(),
            insp.io,
            insp.host_port,
            insp.host,
            insp.port,
            insp.id,
            insp.close,
            insp.startup,
            insp.targets
        );
        assert!(insp.close.is_some(), "expected inspector close hooks");
        let startup = insp.startup.expect("expected inspector startup hooks");
        let (check_imm_addr, _) = super::find_cpp_function(
            &obj,
            "CheckImmediate",
            "node::Environment::CheckImmediate(uv_check_s*)",
        )
        .expect("Environment::CheckImmediate symbol");
        assert_eq!(
            startup.check.get(),
            check_imm_addr,
            "startup.check must point to main-thread Environment::CheckImmediate, not StartIoThreadMain"
        );
    }
}
