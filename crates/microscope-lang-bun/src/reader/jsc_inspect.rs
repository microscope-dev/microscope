//! Pure `JavaScriptCore` heap and stack inspection helpers used by [`super::BunFrameReader`].

use crate::decode::code_origin::{self, DecodedOrigin};
use crate::decode::expression_info;
use crate::decode::pc_map;
use crate::layout::{BunLayout, Constant, Field};
use crate::reader::{
    CachedCodeBlock, CachedExprInfo, CachedSource, MAX_EXPR_INFO_BYTES, MAX_PC_MAP_BYTES,
    MAX_SOURCE_BYTES, MAX_STRING_LEN, Memory, deferred,
};

pub(super) fn validate_frame_for_probe<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    fp: u64,
    stack_copy: Option<(u64, &[u8])>,
) -> bool {
    let Some(code_block) = fp
        .checked_add(layout.field(Field::CallFrameCodeBlock))
        .and_then(|a| read_stack_u64(mem, stack_copy, a))
    else {
        return false;
    };
    let Some(callee) = fp
        .checked_add(layout.field(Field::CallFrameCallee))
        .and_then(|a| read_stack_u64(mem, stack_copy, a))
    else {
        return false;
    };
    if !is_plausible_ptr(code_block) || !is_plausible_ptr(callee) {
        return false;
    }
    let Some(owner_exec) = code_block
        .checked_add(layout.field(Field::CodeBlockOwnerExecutable))
        .and_then(|a| mem.read_u64(a))
    else {
        return false;
    };
    let Some(unlinked) = code_block
        .checked_add(layout.field(Field::CodeBlockUnlinkedCode))
        .and_then(|a| mem.read_u64(a))
    else {
        return false;
    };
    if !is_plausible_ptr(owner_exec) || !is_plausible_ptr(unlinked) {
        return false;
    }
    if !validate_function_callee(mem, layout, callee, owner_exec, false) {
        return false;
    }
    let Ok(fn_code_type) = u8::try_from(layout.constant(Constant::CodeTypeFunction)) else {
        return false;
    };
    read_function_name(mem, layout, owner_exec, fn_code_type).is_some_and(|n| !n.is_empty())
}

pub(super) fn validate_function_callee<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    callee: u64,
    owner_exec: u64,
    strict_cell_type: bool,
) -> bool {
    if !is_plausible_ptr(callee) {
        return false;
    }
    if strict_cell_type {
        let Some(cell_type) = callee
            .checked_add(layout.field(Field::JSCellType))
            .and_then(|a| mem.read_u8(a))
        else {
            return false;
        };
        if u64::from(cell_type) != layout.constant(Constant::JSFunctionType) {
            return false;
        }
    }
    let Some(exec_or_rare) = callee
        .checked_add(layout.field(Field::JSFunctionExecutableOrRareData))
        .and_then(|a| mem.read_u64(a))
    else {
        return false;
    };
    let rare_tag = layout.constant(Constant::JSFunctionRareDataTag);
    let exec = if (exec_or_rare & rare_tag) != 0 {
        let rare = exec_or_rare & !rare_tag;
        if !is_plausible_ptr(rare) {
            return false;
        }
        let Some(inner) = rare
            .checked_add(layout.field(Field::FunctionRareDataExecutable))
            .and_then(|a| mem.read_u64(a))
        else {
            return false;
        };
        inner
    } else {
        exec_or_rare
    };
    exec == owner_exec
}

pub(super) fn read_code_type<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    unlinked: u64,
) -> Option<u8> {
    let byte_off = layout.field(Field::UnlinkedCodeBlockCodeTypeByte);
    let mask = u8::try_from(layout.field(Field::UnlinkedCodeBlockCodeTypeMask)).ok()?;
    if mask == 0 {
        return None;
    }
    let raw = mem.read_u8(unlinked.checked_add(byte_off)?)?;
    Some((raw & mask) >> mask.trailing_zeros())
}

pub(super) fn build_code_block_entry<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    owner_exec: u64,
    unlinked: u64,
    code_type: u8,
) -> Option<CachedCodeBlock> {
    let function_name = read_function_name(mem, layout, owner_exec, code_type)
        .unwrap_or_else(|| default_name_for_code_type(layout, code_type).to_owned());

    let source_provider = mem
        .read_u64(owner_exec.checked_add(layout.field(Field::ScriptExecutableSourceProvider))?)
        .unwrap_or(0);
    let source_start_offset = mem
        .read_u32(owner_exec.checked_add(layout.field(Field::ScriptExecutableSourceStartOffset))?)
        .unwrap_or(0);

    let (instructions_ptr, instructions_len) = read_instruction_span(mem, layout, unlinked);
    let expr_payload = read_expression_info(mem, layout, unlinked);

    Some(CachedCodeBlock {
        owner_executable: owner_exec,
        unlinked_code: unlinked,
        function_name,
        source_provider,
        source_start_offset,
        instructions_ptr,
        instructions_len,
        expr_payload,
    })
}

fn default_name_for_code_type(layout: &BunLayout, code_type: u8) -> &'static str {
    let ct = u64::from(code_type);
    if ct == layout.constant(Constant::CodeTypeModule) {
        "(module)"
    } else if ct == layout.constant(Constant::CodeTypeGlobal) {
        "(program)"
    } else if ct == layout.constant(Constant::CodeTypeEval) {
        "(eval)"
    } else {
        "(anonymous)"
    }
}

fn read_function_name<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    owner_exec: u64,
    code_type: u8,
) -> Option<String> {
    if u64::from(code_type) != layout.constant(Constant::CodeTypeFunction) {
        return Some(default_name_for_code_type(layout, code_type).to_owned());
    }
    let unlinked_fn =
        mem.read_u64(owner_exec.checked_add(layout.field(Field::FunctionExecutableUnlinked))?)?;
    if !is_plausible_ptr(unlinked_fn) {
        return None;
    }

    let deferred_flag = mem
        .read_u8(
            unlinked_fn
                .checked_add(layout.field(Field::UnlinkedFunctionExecutableNameIsDeferred))?,
        )
        .unwrap_or(0);
    if deferred_flag != 0 {
        return deferred::read_deferred_name(mem, layout, unlinked_fn).filter(|s| !s.is_empty());
    }

    let impl_ptr = mem.read_u64(
        unlinked_fn.checked_add(layout.field(Field::UnlinkedFunctionExecutableEcmaName))?,
    )?;
    read_wtf_string(mem, layout, impl_ptr).filter(|s| !s.is_empty())
}

fn read_instruction_span<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    unlinked: u64,
) -> (u64, u64) {
    let Some(stream_ptr) = unlinked
        .checked_add(layout.field(Field::UnlinkedCodeBlockInstructions))
        .and_then(|a| mem.read_u64(a))
    else {
        return (0, 0);
    };
    if !is_plausible_ptr(stream_ptr) {
        return (0, 0);
    }
    let bytes_off = layout.field(Field::InstructionStreamBytes);
    let ptr = stream_ptr
        .checked_add(bytes_off)
        .and_then(|a| mem.read_u64(a))
        .unwrap_or(0);
    let len = stream_ptr
        .checked_add(bytes_off.saturating_add(8))
        .and_then(|a| mem.read_u64(a))
        .unwrap_or(0);
    if is_plausible_ptr(ptr) && len > 0 && len < (64 * 1024 * 1024) {
        (ptr, len)
    } else {
        (0, 0)
    }
}

fn read_expression_info<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    unlinked: u64,
) -> Option<CachedExprInfo> {
    let expr_ptr = mem
        .read_u64(unlinked.checked_add(layout.field(Field::UnlinkedCodeBlockExpressionInfo))?)
        .unwrap_or(0);
    if is_plausible_ptr(expr_ptr) {
        let chapters =
            mem.read_u32(expr_ptr.checked_add(layout.field(Field::ExpressionInfoChapters))?)?;
        let encoded_count =
            mem.read_u32(expr_ptr.checked_add(layout.field(Field::ExpressionInfoEncoded))?)?;
        let extensions_count =
            mem.read_u32(expr_ptr.checked_add(layout.field(Field::ExpressionInfoExtensions))?)?;
        let borrowed = mem
            .read_u64(expr_ptr.checked_add(layout.field(Field::ExpressionInfoBorrowedPayload))?)?;
        let payload_addr = if is_plausible_ptr(borrowed) {
            borrowed
        } else {
            expr_ptr.checked_add(layout.field(Field::ExpressionInfoSize))?
        };
        return read_expr_payload(mem, payload_addr, chapters, encoded_count, extensions_count);
    }

    let cached_ptr = mem
        .read_u64(unlinked.checked_add(layout.field(Field::UnlinkedCodeBlockCachedExpressionInfo))?)
        .unwrap_or(0);
    if !is_plausible_ptr(cached_ptr) {
        return None;
    }
    let mut header_bytes = [0_u8; 20];
    mem.read_exact(cached_ptr, &mut header_bytes)?;
    let hdr = expression_info::parse_cached_header(&header_bytes)?;
    let payload_addr = cached_ptr.checked_add(hdr.payload_offset as u64)?;
    read_expr_payload(
        mem,
        payload_addr,
        hdr.chapters,
        hdr.encoded_count,
        hdr.extensions_count,
    )
}

fn read_expr_payload<M: Memory + ?Sized>(
    mem: &mut M,
    payload_addr: u64,
    chapters: u32,
    encoded_count: u32,
    extensions_count: u32,
) -> Option<CachedExprInfo> {
    let chapter_bytes = usize::try_from(chapters).ok()?.checked_mul(16)?;
    let words = usize::try_from(encoded_count)
        .ok()?
        .checked_add(usize::try_from(extensions_count).ok()?)?;
    let total_bytes = chapter_bytes.checked_add(words.checked_mul(4)?)?;
    if total_bytes == 0 || total_bytes > MAX_EXPR_INFO_BYTES {
        return None;
    }
    let mut payload = vec![0_u8; total_bytes];
    mem.read_exact(payload_addr, &mut payload)?;
    Some(CachedExprInfo {
        chapters,
        encoded_count,
        extensions_count,
        payload,
    })
}

pub(super) fn load_source_provider<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    provider: u64,
) -> Option<CachedSource> {
    let url_ptr = mem
        .read_u64(provider.checked_add(layout.field(Field::SourceProviderUrl))?)
        .unwrap_or(0);
    let mut url = read_wtf_string(mem, layout, url_ptr).unwrap_or_default();
    if url.is_empty() {
        let origin_ptr = mem
            .read_u64(provider.checked_add(layout.field(Field::SourceProviderOriginUrl))?)
            .unwrap_or(0);
        url = read_wtf_string(mem, layout, origin_ptr).unwrap_or_default();
    }

    let start_line = mem
        .read_i32(provider.checked_add(layout.field(Field::SourceProviderStartLine))?)
        .unwrap_or(0);
    let start_col = mem
        .read_i32(provider.checked_add(layout.field(Field::SourceProviderStartColumn))?)
        .unwrap_or(0);

    let mut bun_vm = 0_u64;
    let zig_vm = mem
        .read_u64(provider.checked_add(layout.field(Field::ZigSourceProviderBunVm))?)
        .unwrap_or(0);
    let zig_src_ptr = mem
        .read_u64(provider.checked_add(layout.field(Field::ZigSourceProviderSource))?)
        .unwrap_or(0);

    let line_starts = if is_plausible_ptr(zig_vm)
        && is_plausible_ptr(zig_src_ptr)
        && let Some(starts) = build_line_starts(mem, layout, zig_src_ptr)
    {
        bun_vm = zig_vm;
        starts
    } else {
        let str_src_ptr = mem
            .read_u64(provider.checked_add(layout.field(Field::StringSourceProviderSource))?)
            .unwrap_or(0);
        build_line_starts(mem, layout, str_src_ptr).unwrap_or_default()
    };

    let transpiled = looks_transpiled(&url);
    Some(CachedSource {
        url,
        bun_vm,
        start_line,
        start_col,
        line_starts,
        transpiled,
    })
}

fn looks_transpiled(url: &str) -> bool {
    let ext = std::path::Path::new(url)
        .extension()
        .and_then(|s| s.to_str());
    ext.is_some_and(|e| {
        e.eq_ignore_ascii_case("ts")
            || e.eq_ignore_ascii_case("tsx")
            || e.eq_ignore_ascii_case("mts")
            || e.eq_ignore_ascii_case("cts")
            || e.eq_ignore_ascii_case("jsx")
    })
}

fn build_line_starts<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    string_impl: u64,
) -> Option<Vec<u32>> {
    if !is_plausible_ptr(string_impl) {
        return None;
    }
    let len = usize::try_from(
        mem.read_u32(string_impl.checked_add(layout.field(Field::StringImplLength))?)?,
    )
    .ok()?;
    if len == 0 || len > MAX_SOURCE_BYTES {
        return None;
    }
    let data_ptr = mem.read_u64(string_impl.checked_add(layout.field(Field::StringImplData))?)?;
    if !is_plausible_ptr(data_ptr) {
        return None;
    }
    let flags =
        mem.read_u32(string_impl.checked_add(layout.field(Field::StringImplHashAndFlags))?)?;
    let is_8bit = (u64::from(flags) & layout.constant(Constant::StringImplFlag8Bit)) != 0;

    let mut starts = vec![0_u32];
    if is_8bit {
        let mut buf = vec![0_u8; len];
        mem.read_exact(data_ptr, &mut buf)?;
        for (i, &b) in buf.iter().enumerate() {
            if b == b'\n'
                && let Ok(next) = u32::try_from(i + 1)
            {
                starts.push(next);
            }
        }
    } else {
        let byte_len = len.checked_mul(2)?;
        if byte_len > MAX_SOURCE_BYTES {
            return None;
        }
        let mut buf = vec![0_u8; byte_len];
        mem.read_exact(data_ptr, &mut buf)?;
        let (chunks, _) = buf.as_chunks::<2>();
        for (i, pair) in chunks.iter().enumerate() {
            let unit = u16::from_le_bytes(*pair);
            if unit == u16::from(b'\n')
                && let Ok(next) = u32::try_from(i + 1)
            {
                starts.push(next);
            }
        }
    }
    Some(starts)
}

fn read_wtf_string<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    string_impl: u64,
) -> Option<String> {
    if !is_plausible_ptr(string_impl) {
        return None;
    }
    let raw_len = mem.read_u32(string_impl.checked_add(layout.field(Field::StringImplLength))?)?;
    if raw_len == 0 || raw_len > 1_000_000 {
        return None;
    }
    let len = (raw_len as usize).min(MAX_STRING_LEN);
    let data_ptr = mem.read_u64(string_impl.checked_add(layout.field(Field::StringImplData))?)?;
    if !is_plausible_ptr(data_ptr) {
        return None;
    }
    let flags =
        mem.read_u32(string_impl.checked_add(layout.field(Field::StringImplHashAndFlags))?)?;
    let is_8bit = (u64::from(flags) & layout.constant(Constant::StringImplFlag8Bit)) != 0;

    if is_8bit {
        let mut buf = vec![0_u8; len];
        mem.read_exact(data_ptr, &mut buf)?;
        if buf.is_ascii() {
            Some(String::from_utf8_lossy(&buf).into_owned())
        } else {
            Some(buf.into_iter().map(char::from).collect())
        }
    } else {
        let mut buf = vec![0_u8; len.checked_mul(2)?];
        mem.read_exact(data_ptr, &mut buf)?;
        let (chunks, _) = buf.as_chunks::<2>();
        let units: Vec<u16> = chunks.iter().map(|c| u16::from_le_bytes(*c)).collect();
        Some(String::from_utf16_lossy(&units))
    }
}

pub(super) fn resolve_caller_origin<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    jit_code_ptr: u64,
    jit_type: Option<u64>,
    call_site_raw: u32,
) -> (Option<u32>, u64) {
    let Some(jt) = jit_type else {
        return (Some(call_site_raw >> 1), 0);
    };
    if jt == layout.constant(Constant::JitTypeDfg) || jt == layout.constant(Constant::JitTypeFtl) {
        if let Some((bc, inline)) =
            lookup_dfg_code_origin(mem, layout, jit_code_ptr, jt, call_site_raw)
        {
            return (Some(bc), inline);
        }
        return (None, 0);
    }
    (Some(call_site_raw >> 1), 0)
}

fn lookup_dfg_code_origin<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    jit_code_ptr: u64,
    jit_type: u64,
    call_site_raw: u32,
) -> Option<(u32, u64)> {
    let common_off = if jit_type == layout.constant(Constant::JitTypeFtl) {
        layout.field(Field::FtlJitCodeCommon)
    } else {
        layout.field(Field::DfgJitCodeCommon)
    };
    let common_addr = jit_code_ptr.checked_add(common_off)?;
    let origins_ptr =
        mem.read_u64(common_addr.checked_add(layout.field(Field::DfgCommonCodeOrigins))?)?;
    if !is_plausible_ptr(origins_ptr) {
        return None;
    }
    let buf_ptr =
        mem.read_u64(origins_ptr.checked_add(layout.field(Field::CodeOriginPoolBuffer))?)?;
    let pool_size =
        mem.read_u32(origins_ptr.checked_add(layout.field(Field::CodeOriginPoolSize))?)?;
    let idx = if (call_site_raw & 1) == 0 {
        call_site_raw >> 1
    } else {
        call_site_raw
    };
    if !is_plausible_ptr(buf_ptr) || idx >= pool_size {
        return None;
    }
    let composite = mem.read_u64(buf_ptr.checked_add(u64::from(idx).checked_mul(8)?)?)?;
    decode_origin_word(mem, layout, composite)
}

pub(super) fn decode_origin_word<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    composite: u64,
) -> Option<(u32, u64)> {
    let width = layout.constant(Constant::EffectiveAddressWidth);
    match code_origin::decode_composite(composite, width)? {
        DecodedOrigin::Inline {
            bytecode_offset,
            inline_call_frame,
        } => Some((bytecode_offset, inline_call_frame)),
        DecodedOrigin::OutOfLine(ptr) => {
            if !is_plausible_ptr(ptr) {
                return None;
            }
            let mut bytes = [0_u8; 12];
            mem.read_exact(ptr, &mut bytes)?;
            let (inline_cf, bc) = code_origin::decode_out_of_line(&bytes)?;
            Some((bc, inline_cf))
        }
    }
}

pub(super) enum PcMapLookup {
    Found(pc_map::MappedOrigin),
    /// The `JITCode` has a `PCToCodeOriginMap`, but `pc` was outside its
    /// mapped range (for example an entry/prologue instruction).
    PresentUnmatched,
    /// `m_pcToCodeOriginMap` is null (typical when attaching without
    /// `BUN_JSC_alwaysGeneratePCToCodeOriginMap=1`).
    Missing,
    /// Not an optimized JIT tier or unreadable memory.
    NotApplicable,
}

pub(super) fn lookup_pc_to_code_origin<M: Memory + ?Sized>(
    mem: &mut M,
    layout: &BunLayout,
    jit_code_ptr: u64,
    jit_type: Option<u64>,
    pc: u64,
) -> PcMapLookup {
    let Some(jt) = jit_type else {
        return PcMapLookup::NotApplicable;
    };
    if !is_plausible_ptr(jit_code_ptr) {
        return PcMapLookup::NotApplicable;
    }
    let map_ptr_opt = if jt == layout.constant(Constant::JitTypeBaseline) {
        jit_code_ptr
            .checked_add(layout.field(Field::BaselineJitCodePcMap))
            .and_then(|a| mem.read_u64(a))
    } else if jt == layout.constant(Constant::JitTypeDfg) {
        jit_code_ptr
            .checked_add(layout.field(Field::DfgJitCodeCommon))
            .and_then(|c| c.checked_add(layout.field(Field::DfgCommonPcMap)))
            .and_then(|a| mem.read_u64(a))
    } else if jt == layout.constant(Constant::JitTypeFtl) {
        jit_code_ptr
            .checked_add(layout.field(Field::FtlJitCodeCommon))
            .and_then(|c| c.checked_add(layout.field(Field::DfgCommonPcMap)))
            .and_then(|a| mem.read_u64(a))
    } else {
        return PcMapLookup::NotApplicable;
    };
    let Some(map_ptr) = map_ptr_opt else {
        return PcMapLookup::NotApplicable;
    };
    if map_ptr == 0 {
        return PcMapLookup::Missing;
    }
    if !is_plausible_ptr(map_ptr) {
        return PcMapLookup::NotApplicable;
    }

    let Some(pc_size) = map_ptr
        .checked_add(layout.field(Field::PcMapCompressedPcSize))
        .and_then(|a| mem.read_u64(a))
        .and_then(|v| usize::try_from(v).ok())
    else {
        return PcMapLookup::PresentUnmatched;
    };
    let Some(origin_size) = map_ptr
        .checked_add(layout.field(Field::PcMapCompressedOriginsSize))
        .and_then(|a| mem.read_u64(a))
        .and_then(|v| usize::try_from(v).ok())
    else {
        return PcMapLookup::PresentUnmatched;
    };
    if pc_size == 0
        || origin_size == 0
        || pc_size > MAX_PC_MAP_BYTES
        || origin_size > MAX_PC_MAP_BYTES
    {
        return PcMapLookup::PresentUnmatched;
    }
    let Some(pcs_ptr) = map_ptr
        .checked_add(layout.field(Field::PcMapCompressedPcs))
        .and_then(|a| mem.read_u64(a))
    else {
        return PcMapLookup::PresentUnmatched;
    };
    let Some(origins_ptr) = map_ptr
        .checked_add(layout.field(Field::PcMapCompressedOrigins))
        .and_then(|a| mem.read_u64(a))
    else {
        return PcMapLookup::PresentUnmatched;
    };
    let Some(range_start) = map_ptr
        .checked_add(layout.field(Field::PcMapRangeStart))
        .and_then(|a| mem.read_u64(a))
    else {
        return PcMapLookup::PresentUnmatched;
    };
    let Some(range_end) = map_ptr
        .checked_add(layout.field(Field::PcMapRangeEnd))
        .and_then(|a| mem.read_u64(a))
    else {
        return PcMapLookup::PresentUnmatched;
    };
    if pc < range_start
        || pc > range_end
        || !is_plausible_ptr(pcs_ptr)
        || !is_plausible_ptr(origins_ptr)
    {
        return PcMapLookup::PresentUnmatched;
    }

    let mut pcs = vec![0_u8; pc_size];
    let mut origins = vec![0_u8; origin_size];
    if mem.read_exact(pcs_ptr, &mut pcs).is_none()
        || mem.read_exact(origins_ptr, &mut origins).is_none()
    {
        return PcMapLookup::PresentUnmatched;
    }
    pc_map::find_pc(range_start, range_end, &pcs, &origins, pc)
        .map_or(PcMapLookup::PresentUnmatched, PcMapLookup::Found)
}

pub(super) fn classify_tier(
    layout: &BunLayout,
    jit_type: Option<u64>,
    is_llint: bool,
) -> Option<&'static str> {
    if is_llint {
        return Some("LLInt");
    }
    let jt = jit_type?;
    if jt == layout.constant(Constant::JitTypeInterpreterThunk) {
        Some("LLInt")
    } else if jt == layout.constant(Constant::JitTypeBaseline) {
        Some("Baseline")
    } else if jt == layout.constant(Constant::JitTypeDfg) {
        Some("DFG")
    } else if jt == layout.constant(Constant::JitTypeFtl) {
        Some("FTL")
    } else {
        None
    }
}

pub(super) fn read_stack_u64<M: Memory + ?Sized>(
    mem: &mut M,
    stack_copy: Option<(u64, &[u8])>,
    addr: u64,
) -> Option<u64> {
    if let Some((sp, bytes)) = stack_copy
        && addr >= sp
        && let Some(off) = addr.checked_sub(sp).and_then(|d| usize::try_from(d).ok())
        && let Some(slice) = bytes.get(off..off.saturating_add(8))
    {
        return Some(u64::from_le_bytes(slice.try_into().ok()?));
    }
    mem.read_u64(addr)
}

pub(super) fn read_stack_u32<M: Memory + ?Sized>(
    mem: &mut M,
    stack_copy: Option<(u64, &[u8])>,
    addr: u64,
) -> Option<u32> {
    if let Some((sp, bytes)) = stack_copy
        && addr >= sp
        && let Some(off) = addr.checked_sub(sp).and_then(|d| usize::try_from(d).ok())
        && let Some(slice) = bytes.get(off..off.saturating_add(4))
    {
        return Some(u32::from_le_bytes(slice.try_into().ok()?));
    }
    mem.read_u32(addr)
}

pub(super) const fn is_plausible_ptr(addr: u64) -> bool {
    addr >= 0x10000 && addr < 0x0001_0000_0000_0000
}
