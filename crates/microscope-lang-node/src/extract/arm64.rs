//! `AArch64` (macOS `arm64` / Linux `arm64`) instruction-level extractors for V8
//! and Node.js runtime metadata.
//!
//! Uses [`microscope_debuginfo::aarch64::Insn`] and [`ExtractorSymbols`],
//! failing loudly when an unrecognized instruction shape is encountered.

use std::sync::Arc;

use microscope_core::ImageAddress;
use microscope_debuginfo::aarch64::{Insn, MemIndex, PairIndex};

use crate::image::v8::{
    Constant, DispatchTable, EmbeddedBlob, Field, InspectorStartup, InspectorTargets, NODEDBG,
    NodeInspector, NodeTasks, V8Layout, V8Version,
};

use super::symbols::{ExtractorSymbols, REGISTRIES, is_writable_data};

// --- Shared AArch64 instruction decoders (backed by `microscope_debuginfo::aarch64::Insn`) ---

fn read_text_words(
    syms: &ExtractorSymbols<'_, '_>,
    address: u64,
    cap: usize,
) -> Option<Vec<(u64, u32)>> {
    let bytes = syms.text_prefix(address, cap)?;
    Some(words_from_bytes(address, bytes))
}

fn func_words(
    syms: &ExtractorSymbols<'_, '_>,
    address: u64,
    size: u64,
    cap: usize,
) -> Option<Vec<(u64, u32)>> {
    let bytes = syms.function_bytes(address, size, cap)?;
    Some(words_from_bytes(address, bytes))
}

fn words_from_bytes(address: u64, bytes: &[u8]) -> Vec<(u64, u32)> {
    let (chunks, _) = bytes.as_chunks::<4>();
    let mut out = Vec::with_capacity(chunks.len());
    for (idx, &raw) in chunks.iter().enumerate() {
        let pc = address.wrapping_add((idx as u64).wrapping_mul(4));
        out.push((pc, u32::from_le_bytes(raw)));
    }
    out
}

const fn sign_extend(val: u64, bits: u32) -> i64 {
    let shift = 64 - bits;
    ((val << shift).cast_signed()) >> shift
}

/// `ADRP xd, page`: returns `(rd, page_va)`.
pub(super) const fn decode_adrp(pc: u64, word: u32) -> Option<(u8, u64)> {
    match Insn::decode(word) {
        Insn::Adrp { rd, offset } => Some((rd, (pc & !0xfff).wrapping_add_signed(offset))),
        _ => None,
    }
}

/// `ADR xd, target`: returns `(rd, target_va)`.
pub(super) const fn decode_adr(pc: u64, word: u32) -> Option<(u8, u64)> {
    match Insn::decode(word) {
        Insn::Adr { rd, offset } => Some((rd, pc.wrapping_add_signed(offset))),
        _ => None,
    }
}

/// `ADD xd, xn, #imm12` (64-bit, optional shift 12): returns `(rd, rn, imm)`.
pub(super) const fn decode_add_imm(word: u32) -> Option<(u8, u8, u64)> {
    match Insn::decode(word) {
        Insn::AddImm {
            sf: true,
            rd,
            rn,
            imm,
        } => Some((rd, rn, imm as u64)),
        _ => None,
    }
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

/// `MOV rd, rm` (`orr xd, xzr, xm`, `orr wd, wzr, wm`, or SP move): returns `(rd, rm)`.
pub(super) const fn decode_mov_reg(word: u32) -> Option<(u8, u8)> {
    match Insn::decode(word) {
        Insn::MovReg { rd, rm, .. } if rd != 31 && rm != 31 => Some((rd, rm)),
        _ => None,
    }
}

/// `MOVZ rd, #imm16, lsl #(hw*16)`: returns `(rd, shifted_val)`.
pub(super) const fn decode_movz(word: u32) -> Option<(u8, u64)> {
    match Insn::decode(word) {
        Insn::Movz { rd, imm, shift, .. } => Some((rd, (imm as u64) << shift)),
        _ => None,
    }
}

/// `MOVK rd, #imm16, lsl #(hw*16)`: returns `(rd, hw, imm16)`.
pub(super) const fn decode_movk(word: u32) -> Option<(u8, u32, u64)> {
    match Insn::decode(word) {
        Insn::Movk { rd, imm, shift, .. } => Some((rd, (shift / 16) as u32, imm as u64)),
        _ => None,
    }
}

/// `LDR xt, [xn, #uimm]` (64-bit unsigned offset): returns `(rt, rn, byte_offset)`.
pub(super) const fn decode_ldr64_uimm(word: u32) -> Option<(u8, u8, u64)> {
    match Insn::decode(word) {
        Insn::LdrImm {
            size: 8,
            rt,
            rn,
            offset,
            mode: MemIndex::UnsignedOffset,
        } => Some((rt, rn, offset.cast_unsigned())),
        _ => None,
    }
}

/// `LDR wt, [xn, #uimm]` (32-bit unsigned zero-extending load): returns `(rt, rn, byte_offset)`.
pub(super) const fn decode_ldr32_uimm(word: u32) -> Option<(u8, u8, u64)> {
    // Require unsigned `LDR Wt` (`opc == 0b01`), excluding sign-extending `LDRSW`.
    if (word & 0xffc0_0000) != 0xb940_0000 {
        return None;
    }
    match Insn::decode(word) {
        Insn::LdrImm {
            size: 4,
            rt,
            rn,
            offset,
            mode: MemIndex::UnsignedOffset,
        } => Some((rt, rn, offset.cast_unsigned())),
        _ => None,
    }
}

/// `LDRH wt, [xn, #uimm]` (16-bit unsigned zero-extending load): returns `(rt, rn, byte_offset)`.
pub(super) const fn decode_ldrh_uimm(word: u32) -> Option<(u8, u8, u64)> {
    if (word & 0xffc0_0000) != 0x7940_0000 {
        return None;
    }
    match Insn::decode(word) {
        Insn::LdrImm {
            size: 2,
            rt,
            rn,
            offset,
            mode: MemIndex::UnsignedOffset,
        } => Some((rt, rn, offset.cast_unsigned())),
        _ => None,
    }
}

/// `LDRB` / `LDRSB wt/xt, [xn, #uimm]` (8-bit unsigned offset): returns `(rt, rn, byte_offset)`.
pub(super) const fn decode_ldrb_any_uimm(word: u32) -> Option<(u8, u8, u64)> {
    match Insn::decode(word) {
        Insn::LdrImm {
            size: 1,
            rt,
            rn,
            offset,
            mode: MemIndex::UnsignedOffset,
        } => Some((rt, rn, offset.cast_unsigned())),
        _ => None,
    }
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
pub(super) const fn decode_ldur64(word: u32) -> Option<(u8, u8, i64)> {
    match Insn::decode(word) {
        Insn::LdrImm {
            size: 8,
            rt,
            rn,
            offset,
            mode: MemIndex::Unscaled,
        } => Some((rt, rn, offset)),
        _ => None,
    }
}

/// `LDUR qt, [xn, #simm9]` or `LDR qt, [xn, #uimm]` (128-bit SIMD load): returns `(rt, rn, signed_offset)`.
pub(super) const fn decode_ldr128_offset(word: u32) -> Option<(u8, u8, i64)> {
    if (word & 0xffe0_0c00) == 0x3cc0_0000 {
        let simm9 = sign_extend(((word >> 12) & 0x1ff) as u64, 9);
        let rn = ((word >> 5) & 0x1f) as u8;
        let rt = (word & 0x1f) as u8;
        return Some((rt, rn, simm9));
    }
    if (word & 0xffc0_0000) == 0x3dc0_0000 {
        let imm = (((word >> 10) & 0xfff) as i64) * 16;
        let rn = ((word >> 5) & 0x1f) as u8;
        let rt = (word & 0x1f) as u8;
        return Some((rt, rn, imm));
    }
    None
}

/// `STR xt, [xn, #uimm]` (64-bit unsigned offset): returns `(rt, rn, byte_offset)`.
pub(super) const fn decode_str64_uimm(word: u32) -> Option<(u8, u8, u64)> {
    match Insn::decode(word) {
        Insn::StrImm {
            size: 8,
            rt,
            rn,
            offset,
            mode: MemIndex::UnsignedOffset,
        } => Some((rt, rn, offset.cast_unsigned())),
        _ => None,
    }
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
    if (word & 0xffe0_dc00) != 0xf860_5800 {
        return None;
    }
    let rm = ((word >> 16) & 0x1f) as u8;
    let rn = ((word >> 5) & 0x1f) as u8;
    let rt = (word & 0x1f) as u8;
    Some((rt, rn, rm))
}

/// `BL target` or `B target`: returns `(is_link, target_va)`.
pub(super) const fn decode_branch(pc: u64, word: u32) -> Option<(bool, u64)> {
    match Insn::decode(word) {
        Insn::Bl { offset } => Some((true, pc.wrapping_add_signed(offset))),
        Insn::B { offset } => Some((false, pc.wrapping_add_signed(offset))),
        _ => None,
    }
}

/// `BLR xn` (including `arm64e` PAC `BLRAA` / `BLRAB` / `BLRAAZ` / `BLRABZ`): returns `rn`.
pub(super) const fn decode_blr(word: u32) -> Option<u8> {
    match Insn::decode(word) {
        Insn::Blr { rn } | Insn::Blraa { rn, .. } | Insn::Blrab { rn, .. } => Some(rn),
        _ => None,
    }
}

/// `LDP xt1, xt2, [xn, #simm7*8]` (64-bit signed offset): returns `(rt1, rt2, rn, signed_offset)`.
pub(super) const fn decode_ldp64_offset(word: u32) -> Option<(u8, u8, u8, i64)> {
    match Insn::decode(word) {
        Insn::Ldp {
            sf: true,
            rt,
            rt2,
            rn,
            offset,
            mode: PairIndex::SignedOffset,
        } => Some((rt, rt2, rn, offset)),
        _ => None,
    }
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
pub(super) const fn decode_cbz64(word: u32) -> Option<(bool, u8)> {
    match Insn::decode(word) {
        Insn::Cbz { sf: true, rt, .. } => Some((false, rt)),
        Insn::Cbnz { sf: true, rt, .. } => Some((true, rt)),
        _ => None,
    }
}

/// Returns `true` for `RET`, `RETAA`, or `RETAB`.
pub(super) const fn is_ret(word: u32) -> bool {
    matches!(
        Insn::decode(word),
        Insn::Ret { .. } | Insn::Retaa | Insn::Retab
    )
}

// --- 1. V8 Accessors (`accessors.rs` AArch64 paths) ---

/// Decodes `ExternalReference::js_dispatch_table_address` on `AArch64`.
pub(super) fn dispatch_table(
    syms: &ExtractorSymbols<'_, '_>,
    version: V8Version,
) -> Result<Option<DispatchTable>, Arc<str>> {
    if (version.major, version.minor) < super::LEAPTIERING {
        return Ok(None);
    }

    let (addr, _) = syms
        .find_function_prefix("_ZN2v88internal17ExternalReference25js_dispatch_table_address")
        .ok_or_else(|| -> Arc<str> {
            format!("V8 {version} names no ExternalReference::js_dispatch_table_address on AArch64")
                .into()
        })?;

    let words = read_text_words(syms, addr, 96)
        .ok_or_else(|| -> Arc<str> { format!("no code at {addr:#x}").into() })?;

    let mut pages = [None::<u64>; 32];
    let mut group_reg: Option<(u8, u64)> = None;

    for &(pc, word) in &words {
        if let Some((rd, page)) = decode_adrp(pc, word).or_else(|| decode_adr(pc, word)) {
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
                group_reg = Some((rt, target));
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
pub(super) fn embedded_blob(syms: &ExtractorSymbols<'_, '_>) -> Result<EmbeddedBlob, Arc<str>> {
    let (addr, size) = syms
        .find_named_function("_ZN2v87Isolate20GetEmbeddedCodeRangeEPPKvPm")
        .ok_or_else(|| -> Arc<str> {
            "the module names no v8::Isolate::GetEmbeddedCodeRange".into()
        })?;
    let words = func_words(syms, addr, size, 256)
        .ok_or_else(|| -> Arc<str> { "GetEmbeddedCodeRange has no code".into() })?;

    let mut calls = Vec::new();
    let mut direct_globals = Vec::new();
    let mut pages = [None::<u64>; 32];

    for &(pc, word) in &words {
        if let Some((true, target)) = decode_branch(pc, word) {
            calls.push(target);
        } else if let Some((rd, page)) = decode_adrp(pc, word).or_else(|| decode_adr(pc, word)) {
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
            decode_single_global_load(syms, code_fn, true),
            decode_single_global_load(syms, code_size_fn, false),
            decode_single_global_load(syms, data_fn, true),
            decode_single_global_load(syms, data_size_fn, false),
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

fn decode_single_global_load(
    syms: &ExtractorSymbols<'_, '_>,
    addr: u64,
    is_64: bool,
) -> Option<u64> {
    let words = read_text_words(syms, addr, 64)?;
    let mut pages = [None::<u64>; 32];
    for &(pc, word) in &words {
        if let Some((rd, page)) = decode_adrp(pc, word).or_else(|| decode_adr(pc, word)) {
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
pub(super) fn entry_stack(syms: &ExtractorSymbols<'_, '_>) -> Result<u64, Arc<str>> {
    let (addr, size) = syms
        .find_named_function("_ZN2v87Isolate7IsInUseEv")
        .ok_or_else(|| -> Arc<str> { "the module names no v8::Isolate::IsInUse".into() })?;
    let words = func_words(syms, addr, size, 96)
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
pub(super) fn node_version_address(syms: &ExtractorSymbols<'_, '_>) -> Result<u64, Arc<str>> {
    let (addr, size) = syms
        .find_named_function("napi_get_node_version")
        .ok_or_else(|| -> Arc<str> { "the module names no napi_get_node_version".into() })?;
    let words = func_words(syms, addr, size, 128)
        .ok_or_else(|| -> Arc<str> { "napi_get_node_version has no code".into() })?;

    let mut pages = [None::<u64>; 32];
    let mut addrs = [None::<u64>; 32];
    for &(pc, word) in &words {
        if let Some((rd, target)) = decode_adr(pc, word) {
            if let Some(slot) = addrs.get_mut(usize::from(rd)) {
                *slot = Some(target);
            }
        } else if let Some((rd, page)) = decode_adrp(pc, word) {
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
    syms: &ExtractorSymbols<'_, '_>,
    layout: &V8Layout,
) -> Result<NodeTasks, Arc<str>> {
    let needed = |name: &str| -> Result<u64, Arc<str>> {
        syms.find_named(name)
            .map(|(a, _)| a)
            .ok_or_else(|| format!("the module names no {name}").into())
    };

    // 1. `v8::Isolate::GetCurrentContext` -> `ldr xr, [x0, #off]; cbz xr`
    let current_context = {
        let (addr, size) = syms
            .find_named_function("_ZN2v87Isolate17GetCurrentContextEv")
            .ok_or("the module names no v8::Isolate::GetCurrentContext")?;
        let words =
            func_words(syms, addr, size, 64).ok_or("v8::Isolate::GetCurrentContext has no code")?;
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
        let (addr, size) = syms
            .find_named_function(
                "_ZN4node6timers11BindingData11SetupTimersERKN2v820FunctionCallbackInfoINS2_5ValueEEE",
            )
            .ok_or("the module names no node::timers::BindingData::SetupTimers")?;
        let (set_timers_addr, _) = syms
            .find_named_function(
                "_ZN4node14PrincipalRealm28set_timers_callback_functionEN2v85LocalINS1_8FunctionEEE",
            )
            .ok_or("the module names no node::PrincipalRealm::set_timers_callback_function")?;
        let context_tag_addr = needed("_ZN4node18ContextEmbedderTag18kNodeContextTagPtrE")?;

        let words = func_words(syms, addr, size, 1024).ok_or("SetupTimers has no code")?;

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
            if let Some((rd, page)) = decode_adrp(pc, word).or_else(|| decode_adr(pc, word))
                && let Some(slot) = pages.get_mut(usize::from(rd))
            {
                *slot = Some(page);
            }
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
        let (addr, size) = syms
            .find_named_function(
                "_ZN4node14PrincipalRealm28set_timers_callback_functionEN2v85LocalINS1_8FunctionEEE",
            )
            .ok_or("the module names no PrincipalRealm::set_timers_callback_function")?;
        let words =
            func_words(syms, addr, size, 256).ok_or("set_timers_callback_function has no code")?;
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
                found = Some(off);
                break;
            }
        }
        found.ok_or("set_timers_callback_function has unrecognized AArch64 shape")?
    };

    // 4. `node::AsyncWrap::MemoryInfoName` -> `(provider_type, provider_names)`
    let (provider_type, provider_names) = {
        let (addr, size) = syms
            .find_named_function("_ZNK4node9AsyncWrap14MemoryInfoNameEv")
            .ok_or("the module names no AsyncWrap::MemoryInfoName")?;
        let words =
            func_words(syms, addr, size, 128).ok_or("AsyncWrap::MemoryInfoName has no code")?;
        let mut ptype: Option<(u8, u64)> = None;
        let mut pages = [None::<u64>; 32];
        let mut tables = [None::<u64>; 32];
        let mut found = None;
        for &(pc, word) in &words {
            if let Some((rt, 0, off)) = decode_ldr32_uimm(word) {
                ptype = Some((rt, off));
            } else if let Some((rd, target)) = decode_adr(pc, word) {
                if let Some(slot) = tables.get_mut(usize::from(rd)) {
                    *slot = Some(target);
                }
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
        let (addr, size) = syms
            .find_named_function(
                "_ZN4node9AsyncWrap10GetAsyncIdERKN2v820FunctionCallbackInfoINS1_5ValueEEE",
            )
            .ok_or("the module names no AsyncWrap::GetAsyncId")?;
        let words = func_words(syms, addr, size, 256).ok_or("AsyncWrap::GetAsyncId has no code")?;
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
        pool: super::node_tasks::pool(syms.object()),
    })
}

// --- 3. Node Inspector (`inspector.rs`, `inspector_activation.rs`, `inspector_targets.rs` AArch64 paths) ---

/// Recovers the complete [`NodeInspector`] layout from an `AArch64` Node binary
/// (supporting both `libc++` Mach-O/ELF and `libstdc++` ELF builds).
pub(super) fn node_inspector(syms: &ExtractorSymbols<'_, '_>) -> Result<NodeInspector, Arc<str>> {
    // 1. Agent::GetWsUrl -> `io` offset (`ldr x0, [x0, #io]; cbz x0`)
    let io = {
        let (addr, size) = syms
            .find_cpp_function("GetWsUrl", "node::inspector::Agent::GetWsUrl() const")
            .ok_or("the module names no node::inspector::Agent::GetWsUrl")?;
        let words = func_words(syms, addr, size, 128).ok_or("Agent::GetWsUrl has no code")?;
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
        let (addr, size) = syms
            .find_cpp_function("GetWsUrl", "node::inspector::InspectorIo::GetWsUrl() const")
            .ok_or("the module names no node::inspector::InspectorIo::GetWsUrl")?;
        let (fmt_addr, _) = syms
            .find_cpp_function(
                "FormatWsAddress",
                "node::inspector::FormatWsAddress(std::string const&, int, std::string const&, bool)",
            )
            .ok_or("the module names no node::inspector::FormatWsAddress")?;
        let words = func_words(syms, addr, size, 512).ok_or("InspectorIo::GetWsUrl has no code")?;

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
    let (signal_handler, registry, vector, startup) = inspector_activation_arm64(syms)?;

    // 4. Close hooks (`SameThreadInspectorSession::Dispatch`, `Agent::Stop`)
    let close = syms
        .find_cpp_function(
            "SameThreadInspectorSession",
            "node::inspector::_GLOBAL__N_1::SameThreadInspectorSession::Dispatch(v8_inspector::StringView const&)",
        )
        .zip(syms.find_cpp_function("Stop", "node::inspector::Agent::Stop()"))
        .map(|((d, _), (s, _))| (ImageAddress::new(d), ImageAddress::new(s)));

    // 5. Targets (`InspectorIoDelegate::GetTargetIds` + `InspectorSocketServer` callers)
    let targets = inspector_targets_arm64(syms)?;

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
/// by scanning `Agent::Start` for the `adr`/`adrp+add` passed in `x1` to
/// `node::RegisterSignalHandler` and in `x2` to `pthread_create`.
fn find_activation_via_agent_start(syms: &ExtractorSymbols<'_, '_>) -> Option<(u64, Option<u64>)> {
    let (start_addr, start_size) = syms.find_cpp_function(
        "Agent5Start",
        "node::inspector::Agent::Start(std::string const&, node::DebugOptions const&, std::shared_ptr<node::ExclusiveAccess<node::HostPort, node::MutexBase<node::LibuvMutexTraits>>>, bool)",
    )?;
    let (reg_addr, _) = syms.find_cpp_function(
        "RegisterSignalHandler",
        "node::RegisterSignalHandler(int, void (*)(int, siginfo_t*, void*), bool)",
    )?;
    let words = func_words(syms, start_addr, start_size, 2048)?;
    let mut pages = [None::<u64>; 32];
    let mut x1_target = None;
    let mut x2_targets = Vec::new();
    let mut wakeup = None;
    for &(pc, word) in &words {
        if let Some((rd, target)) = decode_adr(pc, word) {
            if rd == 1 {
                x1_target = Some(target);
            } else if rd == 2 {
                x2_targets.push(target);
            }
        } else if let Some((rd, page)) = decode_adrp(pc, word) {
            if let Some(slot) = pages.get_mut(usize::from(rd)) {
                *slot = Some(page);
            }
        } else if let Some((rd, rn, imm)) = decode_add_imm(word) {
            if let Some(Some(page)) = pages.get(usize::from(rn)) {
                let target = page.wrapping_add(imm);
                if rd == 1 {
                    x1_target = Some(target);
                } else if rd == 2 {
                    x2_targets.push(target);
                }
            }
        } else if let Some((true, target)) = decode_branch(pc, word)
            && target == reg_addr
            && let Some(w) = x1_target
        {
            wakeup = Some(w);
            break;
        }
    }
    Some((wakeup?, x2_targets.last().copied()))
}

fn extract_request_io_thread_async_offset(syms: &ExtractorSymbols<'_, '_>) -> Option<u64> {
    let (req_addr, req_size) = syms.find_cpp_function(
        "RequestIoThreadStart",
        "node::inspector::Agent::RequestIoThreadStart()",
    )?;
    let async_send_fn = syms.find_named_function("uv_async_send").map(|(a, _)| a);
    let words = func_words(syms, req_addr, req_size, 512)?;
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

#[expect(
    clippy::too_many_lines,
    reason = "proves wakeup semaphore, registry vector/scalar layout, and StartIoThreadMain checkpoint together"
)]
fn inspector_activation_arm64(
    syms: &ExtractorSymbols<'_, '_>,
) -> Result<(ImageAddress, ImageAddress, bool, Option<InspectorStartup>), Arc<str>> {
    let object = syms.object();
    let agent_start = find_activation_via_agent_start(syms);
    let (handler_addr, handler_size) = syms
        .find_cpp_function(
            "StartIoThreadWakeup",
            "node::inspector::_GLOBAL__N_1::StartIoThreadWakeup(int, siginfo_t*, void*)",
        )
        .or_else(|| agent_start.map(|(h, _)| (h, 64)))
        .ok_or("the module names no StartIoThreadWakeup")?;

    // Extract semaphore address and `uv_sem_post` target from `StartIoThreadWakeup`.
    let handler_words = func_words(syms, handler_addr, handler_size, 64)
        .ok_or("StartIoThreadWakeup has no code")?;
    let mut pages = [None::<u64>; 32];
    let mut sem_addr: Option<u64> = None;
    let mut sem_post_target: Option<u64> = None;
    for &(pc, word) in &handler_words {
        if let Some((0, target)) = decode_adr(pc, word) {
            sem_addr = Some(target);
        } else if let Some((rd, page)) = decode_adrp(pc, word) {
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
    for (name, is_vec) in REGISTRIES {
        let addr = syms
            .find_unique_named(name)
            .map_err(|()| -> Arc<str> { "Node's inspector activation symbols disagree".into() })?
            .map(|(a, _)| a);
        if let Some(addr) = addr
            && is_writable_data(object, addr, if is_vec { 24 } else { 8 })
        {
            if named_registry.is_some_and(|prev| prev != (addr, is_vec)) {
                return Err("Node's inspector registry symbols disagree".into());
            }
            named_registry = Some((addr, is_vec));
        }
    }

    // Locate `StartIoThreadMain` (either directly by symbol or via `Agent::Start`).
    let main_addr = syms
        .find_cpp_function(
            "StartIoThreadMain",
            "node::inspector::_GLOBAL__N_1::StartIoThreadMain(void*)",
        )
        .map(|(a, _)| a)
        .or_else(|| agent_start.and_then(|(_, m)| m))
        .ok_or("the module names no StartIoThreadMain")?;

    let main_words =
        read_text_words(syms, main_addr, 768).ok_or("StartIoThreadMain has no code")?;
    let sem_wait_fn = syms.find_named_function("uv_sem_wait").map(|(a, _)| a);

    let StartIoThreadMainScan {
        registry: registry_candidate,
        wait_calls,
    } = scan_start_io_thread_main(
        &main_words,
        named_registry,
        sem_addr,
        sem_post_target,
        sem_wait_fn,
        |va, size| is_writable_data(object, va, size),
    );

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

    let check_addr = syms
        .find_cpp_function(
            "CheckImmediate",
            "node::Environment::CheckImmediate(uv_check_s*)",
        )
        .map(|(a, _)| ImageAddress::new(a));
    let async_offset = if vector {
        extract_request_io_thread_async_offset(syms)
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

pub(super) struct StartIoThreadMainScan {
    pub(super) registry: Option<(u64, bool)>,
    pub(super) wait_calls: Vec<(u64, u64)>,
}

pub(super) fn scan_start_io_thread_main(
    main_words: &[(u64, u32)],
    named_registry: Option<(u64, bool)>,
    sem_addr: u64,
    sem_post_target: Option<u64>,
    sem_wait_fn: Option<u64>,
    is_writable: impl Fn(u64, u64) -> bool,
) -> StartIoThreadMainScan {
    let mut m_pages = [None::<u64>; 32];
    let mut m_addrs = [None::<u64>; 32];
    let mut last_x0: Option<u64> = None;
    let mut wait_calls: Vec<(u64, u64)> = Vec::new();
    let mut registry_candidate: Option<(u64, bool)> = named_registry;
    let mut last_global_ldr: Option<(u8, u64)> = None;
    let mut last_pair_regs: Option<(u8, u8, u64)> = None;

    for &(pc, word) in main_words {
        if let Some((rd, target)) = decode_adr(pc, word) {
            if let Some(slot) = m_addrs.get_mut(usize::from(rd)) {
                *slot = Some(target);
            }
            if rd == 0 {
                last_x0 = Some(target);
            }
        } else if let Some((rd, page)) = decode_adrp(pc, word) {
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
                if is_writable(va, 24) {
                    last_pair_regs = Some((rt1, rt2, va));
                }
            }
        } else if let Some((rt, rn, off)) = decode_ldr64_uimm(word)
            .map(|(rt, rn, off)| (rt, rn, off.cast_signed()))
            .or_else(|| decode_ldur64(word))
            && registry_candidate.is_none()
        {
            let base = m_addrs
                .get(usize::from(rn))
                .copied()
                .flatten()
                .or_else(|| m_pages.get(usize::from(rn)).copied().flatten());
            if let Some(b) = base {
                let va = b.wrapping_add_signed(off);
                if let Some((prev_rt, prev_va)) = last_global_ldr
                    && va == prev_va.wrapping_add(8)
                    && is_writable(prev_va, 24)
                {
                    last_pair_regs = Some((prev_rt, rt, prev_va));
                }
                if is_writable(va, 8) {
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

    StartIoThreadMainScan {
        registry: registry_candidate,
        wait_calls,
    }
}

/// Recovers `target_id` byte offset inside `InspectorIoDelegate` from the
/// `AArch64` instruction stream of `InspectorIoDelegate::GetTargetIds`,
/// supporting all 3 `std::string` ABIs:
/// - 128-bit SIMD copy (`ldur q0, [x0, #off]` or `ldr q0, [x0, #off]`),
/// - Apple `arm64` `libc++` MSB tag load (`ldrsb`/`ldrb w*, [x0, #off + 23]`),
/// - Linux `arm64` `libstdc++` / `libc++` paired 64-bit loads (`ldp x*, x*, [x0, #off]`
///   or two `ldr x*, [x0, #off]` + `ldr x*, [x0, #off + 8]`).
pub(super) fn decode_get_target_ids_offset(words: &[(u64, u32)]) -> Option<u64> {
    let mut gpr_loads_from_x0: Vec<u64> = Vec::new();
    for &(_, word) in words {
        if let Some((_, 0, simm)) = decode_ldr128_offset(word)
            && simm > 0
            && simm <= 4096
        {
            return Some(simm.cast_unsigned());
        }
        if let Some((_, 0, off)) = decode_ldrb_any_uimm(word) {
            if off >= 23 && (off - 23).is_multiple_of(8) && (off - 23) <= 4096 {
                return Some(off - 23);
            }
            if off > 0 && off <= 4096 && off.is_multiple_of(8) {
                return Some(off);
            }
        }
        if let Some((_, _, 0, off)) = decode_ldp64_offset(word)
            && off > 0
            && off <= 4096
        {
            return Some(off.cast_unsigned());
        }
        if let Some((_, 0, off)) = decode_ldr64_uimm(word)
            && off > 0
            && off <= 4096
        {
            gpr_loads_from_x0.push(off);
            if gpr_loads_from_x0.len() >= 2 {
                gpr_loads_from_x0.sort_unstable();
                gpr_loads_from_x0.dedup();
                for pair in gpr_loads_from_x0.windows(2) {
                    if let &[low, high] = pair
                        && low.checked_add(8) == Some(high)
                    {
                        return Some(low);
                    }
                }
            }
        }
        if is_ret(word) {
            break;
        }
    }
    None
}

fn inspector_targets_arm64(syms: &ExtractorSymbols<'_, '_>) -> Result<InspectorTargets, Arc<str>> {
    let (entry_addr, entry_size) = syms
        .find_cpp_function(
            "GetTargetIds",
            "node::inspector::InspectorIoDelegate::GetTargetIds()",
        )
        .ok_or("the module names no InspectorIoDelegate::GetTargetIds")?;

    let words = func_words(syms, entry_addr, entry_size, 256).ok_or("GetTargetIds has no code")?;
    let source = decode_get_target_ids_offset(&words)
        .ok_or("GetTargetIds: could not recover target_id offset on AArch64")?;

    let find_vtable_slot4_caller = |clue: &str, canonical: &str| -> Option<ImageAddress> {
        let (addr, size) = syms.find_cpp_function(clue, canonical)?;
        let bytes = syms.function_bytes(addr, size, 65536)?;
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
