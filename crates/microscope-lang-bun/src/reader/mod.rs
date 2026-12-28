//! Live frame reader for Bun / `JavaScriptCore` processes.
//!
//! Reads JS/TS function names, file paths, 1-based line numbers, and DFG/FTL
//! inlined call chains directly from the target process's memory without
//! requiring BPF probes or debug info on the Bun binary.

mod deferred;
mod jsc_inspect;
mod source_map_live;

use foldhash::HashMap;

use crate::decode::expression_info::{self, Entry as ExprEntry};
use crate::extract::{BunRuntime, candidate_layouts};
use crate::layout::{Arch, BunLayout, Constant, Field};
use jsc_inspect::{
    PcMapLookup, build_code_block_entry, classify_tier, decode_origin_word, is_plausible_ptr,
    load_source_provider, lookup_pc_to_code_origin, read_code_type, read_stack_u32, read_stack_u64,
    resolve_caller_origin, validate_frame_for_probe, validate_function_callee,
};
use source_map_live::SourceMapCache;

/// Maximum memory reads allowed while walking a single sample.
const MAX_READS_PER_SAMPLE: usize = 512;
/// Maximum string length read from `WTF::StringImpl`.
const MAX_STRING_LEN: usize = 512;
/// Maximum source text read for building a line-start offset table (8 MiB).
const MAX_SOURCE_BYTES: usize = 8 * 1024 * 1024;
/// Maximum `ExpressionInfo` payload copied from the target process (2 MiB).
const MAX_EXPR_INFO_BYTES: usize = 2 * 1024 * 1024;
/// Maximum `PCToCodeOriginMap` compressed buffer copied (2 MiB).
const MAX_PC_MAP_BYTES: usize = 2 * 1024 * 1024;
/// Maximum depth of DFG/FTL `InlineCallFrame` chain followed per native frame.
const MAX_INLINE_DEPTH: usize = 64;
/// Upper bound on cached `CodeBlock` entries per process.
const MAX_CODE_BLOCK_CACHE: usize = 4096;
/// Upper bound on cached `SourceProvider` line tables per process.
const MAX_SOURCE_CACHE: usize = 512;
/// Maximum bytes read from the `__jsc_opcodes` handler pointer table.
const MAX_OPCODES_BYTES: usize = 64 * 1024;
/// Span attributed to each `LLInt` opcode handler when building handler clusters.
const OPCODE_HANDLER_SPAN: u64 = 128;
/// Gap threshold for coalescing adjacent `LLInt` opcode handlers into one range.
const OPCODE_CLUSTER_GAP: u64 = 4096;

/// Abstract byte reader over a live target process's virtual address space.
pub trait Memory {
    /// Copies `buf.len()` bytes starting at `addr`, returning `None` if unreadable.
    fn read_exact(&mut self, addr: u64, buf: &mut [u8]) -> Option<()>;

    fn read_u8(&mut self, addr: u64) -> Option<u8> {
        let mut b = [0_u8; 1];
        self.read_exact(addr, &mut b)?;
        Some(b[0])
    }

    fn read_u32(&mut self, addr: u64) -> Option<u32> {
        let mut b = [0_u8; 4];
        self.read_exact(addr, &mut b)?;
        Some(u32::from_le_bytes(b))
    }

    fn read_i32(&mut self, addr: u64) -> Option<i32> {
        Some(self.read_u32(addr)?.cast_signed())
    }

    fn read_u64(&mut self, addr: u64) -> Option<u64> {
        let mut b = [0_u8; 8];
        self.read_exact(addr, &mut b)?;
        Some(u64::from_le_bytes(b))
    }
}

/// Wrapper enforcing a hard per-sample read count budget.
struct BoundedMemory<'a, M: Memory + ?Sized> {
    inner: &'a mut M,
    reads_left: usize,
}

impl<'a, M: Memory + ?Sized> BoundedMemory<'a, M> {
    const fn new(inner: &'a mut M, limit: usize) -> Self {
        Self {
            inner,
            reads_left: limit,
        }
    }
}

impl<M: Memory + ?Sized> Memory for BoundedMemory<'_, M> {
    fn read_exact(&mut self, addr: u64, buf: &mut [u8]) -> Option<()> {
        if self.reads_left == 0 || addr < 0x1000 {
            return None;
        }
        self.reads_left -= 1;
        self.inner.read_exact(addr, buf)
    }
}

/// One unwound native frame passed to [`BunFrameReader::read_sample`].
#[derive(Debug, Clone, Copy)]
pub struct NativeFrameInput {
    pub pc: u64,
    pub frame_pointer: Option<u64>,
    /// True if `pc` lies in anonymous/generated JSC JIT memory.
    pub is_generated: bool,
}

/// One resolved JavaScript / TypeScript function (possibly an inlined callee).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedJsFunction {
    pub function: String,
    pub file: Option<String>,
    /// 1-based source line, or `0` when unknown / omitted.
    pub line: u32,
    pub tier: Option<&'static str>,
}

/// Resolved JS frames corresponding to one native frame in the sample.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBunFrame {
    pub pc: u64,
    pub frame_pointer: u64,
    /// Ordered innermost-first (inlined callee before its inlined caller).
    pub functions: Vec<ResolvedJsFunction>,
}

/// Result of reading Bun JS frames for a single sample.
#[derive(Debug, Default)]
pub struct SampleRead {
    pub frames: Vec<ResolvedBunFrame>,
    /// Set when the innermost frame was in optimized JIT code without a
    /// `PCToCodeOriginMap` (typical when attaching without
    /// `BUN_JSC_alwaysGeneratePCToCodeOriginMap=1`).
    pub innermost_missing_pc_map: bool,
}

/// Layout selection state for a process.
#[derive(Debug, Clone)]
enum LayoutState {
    /// Exact version/commit match from `BunRuntime`.
    Exact(BunLayout),
    /// Unknown Bun version: probe known layouts newest-first on live frames.
    Probing { candidates: Vec<BunLayout> },
    /// Unknown Bun version matched a candidate layout; emit names only (no lines).
    FallbackNamesOnly(BunLayout),
    /// No layout matched after probing.
    Unsupported,
}

impl LayoutState {
    const fn active(&self) -> Option<(&BunLayout, bool)> {
        match self {
            Self::Exact(layout) => Some((layout, true)),
            Self::FallbackNamesOnly(layout) => Some((layout, false)),
            Self::Probing { .. } | Self::Unsupported => None,
        }
    }
}

#[derive(Debug, Clone)]
struct CachedCodeBlock {
    owner_executable: u64,
    unlinked_code: u64,
    function_name: String,
    source_provider: u64,
    source_start_offset: u32,
    instructions_ptr: u64,
    instructions_len: u64,
    expr_payload: Option<CachedExprInfo>,
}

#[derive(Debug, Clone)]
struct CachedExprInfo {
    chapters: u32,
    encoded_count: u32,
    extensions_count: u32,
    payload: Vec<u8>,
}

#[derive(Debug, Clone)]
struct CachedSource {
    url: String,
    bun_vm: u64,
    start_line: i32,
    start_col: i32,
    /// Byte/char offsets of each `\n` + 1 (line 0 starts at 0).
    line_starts: Vec<u32>,
    /// True when the file looks like TypeScript/JSX that Bun transpiled.
    transpiled: bool,
}

impl CachedSource {
    /// Converts a source character offset into 0-based `(line, column)`.
    fn offset_to_line_col(&self, offset: u32) -> (i32, i32) {
        let idx = self.line_starts.partition_point(|&start| start <= offset);
        let line_idx = idx.saturating_sub(1);
        let line_start = self.line_starts.get(line_idx).copied().unwrap_or(0);
        let in_line = offset.saturating_sub(line_start);
        let line_idx_i32 = i32::try_from(line_idx).unwrap_or(i32::MAX);
        let in_line_i32 = i32::try_from(in_line).unwrap_or(i32::MAX);
        let line = self.start_line.saturating_add(line_idx_i32);
        let col = if line_idx == 0 {
            self.start_col.saturating_add(in_line_i32)
        } else {
            in_line_i32
        };
        (line, col)
    }
}

/// Per-process stateful reader for Bun / `JavaScriptCore` frames.
#[derive(Debug)]
pub struct BunFrameReader {
    arch: Arch,
    layout_state: LayoutState,
    opcodes_section: Option<(u64, u64)>,
    opcode_ranges: Vec<(u64, u64)>,
    opcodes_loaded: bool,
    code_blocks: HashMap<u64, CachedCodeBlock>,
    sources: HashMap<u64, CachedSource>,
    source_maps: SourceMapCache,
    probe_failures: u32,
}

impl BunFrameReader {
    /// Creates a frame reader for a process running `runtime` mapped with `load_bias`.
    #[must_use]
    pub fn new(runtime: &BunRuntime, load_bias: u64) -> Self {
        let layout_state = runtime.layout.as_ref().map_or_else(
            || {
                let candidates = candidate_layouts(runtime.arch);
                if candidates.is_empty() {
                    LayoutState::Unsupported
                } else {
                    LayoutState::Probing { candidates }
                }
            },
            |layout| LayoutState::Exact(layout.clone()),
        );
        let opcodes_section = runtime.opcodes_section.map(|r| {
            (
                r.start.get().wrapping_add(load_bias),
                r.end.get().wrapping_add(load_bias),
            )
        });
        let mut opcode_ranges: Vec<(u64, u64)> = runtime
            .llint_code_ranges
            .iter()
            .map(|r| {
                (
                    r.start.get().wrapping_add(load_bias),
                    r.end.get().wrapping_add(load_bias),
                )
            })
            .collect();
        opcode_ranges.sort_unstable_by_key(|&(start, _)| start);
        Self {
            arch: runtime.arch,
            layout_state,
            opcodes_section,
            opcode_ranges,
            opcodes_loaded: false,
            code_blocks: HashMap::default(),
            sources: HashMap::default(),
            source_maps: SourceMapCache::default(),
            probe_failures: 0,
        }
    }

    /// Creates a reader directly from an explicit [`BunLayout`] (useful in unit tests).
    #[must_use]
    pub fn with_layout(layout: BunLayout, opcode_ranges: Vec<(u64, u64)>) -> Self {
        Self {
            arch: layout.arch,
            layout_state: LayoutState::Exact(layout),
            opcodes_section: None,
            opcode_ranges,
            opcodes_loaded: true,
            code_blocks: HashMap::default(),
            sources: HashMap::default(),
            source_maps: SourceMapCache::default(),
            probe_failures: 0,
        }
    }

    /// Returns true if an unknown Bun version fell back to names-only mode.
    #[must_use]
    pub const fn is_fallback_names_only(&self) -> bool {
        matches!(self.layout_state, LayoutState::FallbackNamesOnly(_))
    }

    /// Returns true if probing determined no compiled layout matches this process.
    #[must_use]
    pub const fn is_unsupported(&self) -> bool {
        matches!(self.layout_state, LayoutState::Unsupported)
    }

    /// Returns the architecture this reader targets.
    #[must_use]
    pub const fn arch(&self) -> Arch {
        self.arch
    }

    /// Reads JavaScript / TypeScript frames for one unwound native sample.
    ///
    /// - `stack_copy`: `(sp, bytes)` from the sample's captured user stack.
    /// - `bytecode_pc_reg`: value of `r8` (x86-64) or `x4` (arm64) at sample time.
    pub fn read_sample<M: Memory + ?Sized>(
        &mut self,
        mem: &mut M,
        frames: &[NativeFrameInput],
        stack_copy: Option<(u64, &[u8])>,
        bytecode_pc_reg: Option<u64>,
    ) -> SampleRead {
        let mut out = SampleRead::default();
        if matches!(self.layout_state, LayoutState::Unsupported) || frames.is_empty() {
            return out;
        }

        let mut bmem = BoundedMemory::new(mem, MAX_READS_PER_SAMPLE);

        if !self.opcodes_loaded {
            self.load_opcode_ranges(&mut bmem);
        }

        if matches!(self.layout_state, LayoutState::Probing { .. }) {
            self.try_probe_layout(&mut bmem, frames, stack_copy);
        }

        let Some((layout, include_lines)) = self.layout_state.active() else {
            return out;
        };
        let layout = layout.clone();

        for (index, frame) in frames.iter().enumerate() {
            let is_llint = self.is_llint_pc(frame.pc);
            if !frame.is_generated && !is_llint {
                continue;
            }
            let Some(fp) = frame.frame_pointer else {
                continue;
            };
            if fp < 0x1000 {
                continue;
            }

            let is_innermost = index == 0;
            let resolved = self.read_js_frame(
                &mut bmem,
                &layout,
                include_lines,
                fp,
                frame.pc,
                is_innermost,
                is_llint,
                stack_copy,
                bytecode_pc_reg,
                &mut out.innermost_missing_pc_map,
            );
            if let Some(functions) = resolved
                && !functions.is_empty()
            {
                out.frames.push(ResolvedBunFrame {
                    pc: frame.pc,
                    frame_pointer: fp,
                    functions,
                });
            }
        }

        out
    }

    /// Returns `true` when `pc` falls inside one of the process's `LLInt` opcode handler ranges.
    #[must_use]
    pub fn is_llint_pc(&self, pc: u64) -> bool {
        let idx = self.opcode_ranges.partition_point(|&(_, end)| end <= pc);
        self.opcode_ranges
            .get(idx)
            .is_some_and(|&(start, end)| pc >= start && pc < end)
    }

    fn load_opcode_ranges<M: Memory + ?Sized>(&mut self, mem: &mut M) {
        self.opcodes_loaded = true;
        let Some((start, end)) = self.opcodes_section else {
            return;
        };
        let len = usize::try_from(end.saturating_sub(start))
            .unwrap_or(0)
            .min(MAX_OPCODES_BYTES);
        if len < 8 {
            return;
        }
        let mut buf = vec![0_u8; len];
        if mem.read_exact(start, &mut buf).is_none() {
            self.opcodes_loaded = false;
            return;
        }
        let pac_mask = if self.arch == Arch::Aarch64 {
            0x0000_ffff_ffff_ffff_u64
        } else {
            u64::MAX
        };
        let (chunks, _) = buf.as_chunks::<8>();
        let mut addrs: Vec<u64> = chunks
            .iter()
            .map(|c| u64::from_le_bytes(*c) & pac_mask)
            .filter(|&a| a >= 0x10000)
            .collect();
        if addrs.is_empty() {
            // JSC populates `__jsc_opcodes` during `LLInt::initialize()`; retry
            // on later samples if we caught the process during early startup.
            self.opcodes_loaded = false;
            return;
        }
        addrs.sort_unstable();
        addrs.dedup();

        // Cluster nearby LLInt handlers into tight ranges rather than spanning
        // one giant min..max range across unrelated code.
        let mut ranges: Vec<(u64, u64)> = Vec::new();
        for addr in addrs {
            let span_end = addr.saturating_add(OPCODE_HANDLER_SPAN);
            if let Some(last) = ranges.last_mut()
                && addr <= last.1.saturating_add(OPCODE_CLUSTER_GAP)
            {
                last.1 = last.1.max(span_end);
            } else {
                ranges.push((addr, span_end));
            }
        }
        // Merge with any static LLInt section ranges (e.g. Mach-O `__jsc_int` / `__jsc_bytecode`)
        // and coalesce adjacent/overlapping ranges.
        ranges.extend_from_slice(&self.opcode_ranges);
        ranges.sort_unstable_by_key(|&(s, _)| s);
        let mut merged: Vec<(u64, u64)> = Vec::with_capacity(ranges.len());
        for (s, e) in ranges {
            if let Some(last) = merged.last_mut()
                && s <= last.1
            {
                last.1 = last.1.max(e);
            } else {
                merged.push((s, e));
            }
        }
        self.opcode_ranges = merged;
    }

    fn try_probe_layout<M: Memory + ?Sized>(
        &mut self,
        mem: &mut M,
        frames: &[NativeFrameInput],
        stack_copy: Option<(u64, &[u8])>,
    ) {
        let LayoutState::Probing { candidates } = &self.layout_state else {
            return;
        };
        let candidates = candidates.clone();
        let js_fps: Vec<u64> = frames
            .iter()
            .filter(|f| f.is_generated || self.is_llint_pc(f.pc))
            .filter_map(|f| f.frame_pointer)
            .filter(|&fp| fp >= 0x1000)
            .collect();
        if js_fps.is_empty() {
            return;
        }

        for candidate in candidates {
            let mut matched = 0_usize;
            for &fp in &js_fps {
                if validate_frame_for_probe(mem, &candidate, fp, stack_copy) {
                    matched += 1;
                }
            }
            if matched > 0 && matched * 2 >= js_fps.len() {
                self.layout_state = LayoutState::FallbackNamesOnly(candidate);
                return;
            }
        }

        self.probe_failures += 1;
        if self.probe_failures >= 16 {
            self.layout_state = LayoutState::Unsupported;
        }
    }

    #[expect(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "per-frame JS resolution needs frame registers, stack copy, and process caches together"
    )]
    fn read_js_frame<M: Memory + ?Sized>(
        &mut self,
        mem: &mut M,
        layout: &BunLayout,
        include_lines: bool,
        fp: u64,
        pc: u64,
        is_innermost: bool,
        is_llint: bool,
        stack_copy: Option<(u64, &[u8])>,
        bytecode_pc_reg: Option<u64>,
        missing_pc_map: &mut bool,
    ) -> Option<Vec<ResolvedJsFunction>> {
        let code_block = read_stack_u64(
            mem,
            stack_copy,
            fp.checked_add(layout.field(Field::CallFrameCodeBlock))?,
        )?;
        if !is_plausible_ptr(code_block) {
            return None;
        }
        let callee = read_stack_u64(
            mem,
            stack_copy,
            fp.checked_add(layout.field(Field::CallFrameCallee))?,
        )?;

        let strict_cell_type = include_lines;
        let cb =
            self.load_and_validate_code_block(mem, layout, code_block, callee, strict_cell_type)?;

        let jit_code_ptr = code_block
            .checked_add(layout.field(Field::CodeBlockJitCode))
            .and_then(|addr| mem.read_u64(addr))
            .unwrap_or(0);
        let jit_type = if is_plausible_ptr(jit_code_ptr) {
            mem.read_u8(jit_code_ptr.checked_add(layout.field(Field::JitCodeJitType))?)
                .map(u64::from)
        } else {
            None
        };
        let tier = classify_tier(layout, jit_type, is_llint);

        if !include_lines {
            return Some(vec![ResolvedJsFunction {
                function: cb.function_name,
                file: self.source_url(mem, layout, cb.source_provider),
                line: 0,
                tier,
            }]);
        }

        // Determine bytecode offset and optional `InlineCallFrame*` chain.
        let (bytecode_offset, inline_cf) = if is_innermost {
            if is_llint || jit_type == Some(layout.constant(Constant::JitTypeInterpreterThunk)) {
                let bc = bytecode_pc_reg.and_then(|reg| {
                    if cb.instructions_ptr != 0
                        && reg >= cb.instructions_ptr
                        && reg < cb.instructions_ptr.saturating_add(cb.instructions_len)
                    {
                        u32::try_from(reg - cb.instructions_ptr).ok()
                    } else if reg < cb.instructions_len {
                        u32::try_from(reg).ok()
                    } else {
                        None
                    }
                });
                (bc, 0)
            } else {
                match lookup_pc_to_code_origin(mem, layout, jit_code_ptr, jit_type, pc) {
                    PcMapLookup::Found(origin) => {
                        (Some(origin.bytecode_offset), origin.inline_call_frame)
                    }
                    PcMapLookup::Missing => {
                        *missing_pc_map = true;
                        (None, 0)
                    }
                    PcMapLookup::PresentUnmatched | PcMapLookup::NotApplicable => (None, 0),
                }
            }
        } else {
            let call_site_raw = read_stack_u32(
                mem,
                stack_copy,
                fp.checked_add(layout.field(Field::CallFrameCallSiteIndex))?,
            )?;
            resolve_caller_origin(mem, layout, jit_code_ptr, jit_type, call_site_raw)
        };

        // Walk the `InlineCallFrame` chain (innermost inlined callee first,
        // down to the outer compiled `CodeBlock`).
        let mut functions = Vec::new();
        let mut cur_inline = inline_cf;
        let mut cur_bc = bytecode_offset;

        for _ in 0..MAX_INLINE_DEPTH {
            if cur_inline == 0 {
                break;
            }
            if !is_plausible_ptr(cur_inline) {
                break;
            }
            let inline_cb_ptr = mem.read_u64(
                cur_inline.checked_add(layout.field(Field::InlineCallFrameBaselineCodeBlock))?,
            )?;
            if is_plausible_ptr(inline_cb_ptr)
                && let Some(inline_cb) = self.load_code_block_unchecked(mem, layout, inline_cb_ptr)
            {
                let (file, line) = self.resolve_location(mem, layout, &inline_cb, cur_bc);
                functions.push(ResolvedJsFunction {
                    function: inline_cb.function_name,
                    file,
                    line,
                    tier,
                });
            }

            let direct_caller_word = mem.read_u64(
                cur_inline.checked_add(layout.field(Field::InlineCallFrameDirectCaller))?,
            )?;
            let Some((next_bc, next_inline)) = decode_origin_word(mem, layout, direct_caller_word)
            else {
                break;
            };
            cur_bc = Some(next_bc);
            cur_inline = next_inline;
        }

        let (file, line) = self.resolve_location(mem, layout, &cb, cur_bc);
        functions.push(ResolvedJsFunction {
            function: cb.function_name,
            file,
            line,
            tier,
        });

        Some(functions)
    }

    fn load_and_validate_code_block<M: Memory + ?Sized>(
        &mut self,
        mem: &mut M,
        layout: &BunLayout,
        code_block: u64,
        callee: u64,
        strict_cell_type: bool,
    ) -> Option<CachedCodeBlock> {
        let owner_addr = code_block.checked_add(layout.field(Field::CodeBlockOwnerExecutable))?;
        let unlinked_addr = code_block.checked_add(layout.field(Field::CodeBlockUnlinkedCode))?;
        let (Some(owner_exec), Some(unlinked)) =
            (mem.read_u64(owner_addr), mem.read_u64(unlinked_addr))
        else {
            // If the process exited while tail samples were still being drained
            // from the reorder buffer, previously validated CodeBlocks remain
            // valid because GC can no longer reuse their addresses.
            return self.code_blocks.get(&code_block).cloned();
        };
        if !is_plausible_ptr(owner_exec) || !is_plausible_ptr(unlinked) {
            return None;
        }

        // Read code_type byte to know whether callee validation applies.
        let code_type = read_code_type(mem, layout, unlinked)?;
        let code_type_u64 = u64::from(code_type);
        if code_type_u64 == layout.constant(Constant::CodeTypeFunction) {
            if !validate_function_callee(mem, layout, callee, owner_exec, strict_cell_type) {
                return None;
            }
        } else if code_type_u64 != layout.constant(Constant::CodeTypeGlobal)
            && code_type_u64 != layout.constant(Constant::CodeTypeModule)
            && code_type_u64 != layout.constant(Constant::CodeTypeEval)
        {
            return None;
        }

        // Re-validate cache hits against live `(owner_exec, unlinked)` so GC
        // address reuse never serves stale metadata.
        if let Some(cached) = self.code_blocks.get(&code_block)
            && cached.owner_executable == owner_exec
            && cached.unlinked_code == unlinked
        {
            return Some(cached.clone());
        }

        let loaded = build_code_block_entry(mem, layout, owner_exec, unlinked, code_type)?;
        if self.code_blocks.len() >= MAX_CODE_BLOCK_CACHE {
            self.code_blocks.clear();
        }
        self.code_blocks.insert(code_block, loaded.clone());
        Some(loaded)
    }

    fn load_code_block_unchecked<M: Memory + ?Sized>(
        &mut self,
        mem: &mut M,
        layout: &BunLayout,
        code_block: u64,
    ) -> Option<CachedCodeBlock> {
        let owner_addr = code_block.checked_add(layout.field(Field::CodeBlockOwnerExecutable))?;
        let unlinked_addr = code_block.checked_add(layout.field(Field::CodeBlockUnlinkedCode))?;
        let (Some(owner_exec), Some(unlinked)) =
            (mem.read_u64(owner_addr), mem.read_u64(unlinked_addr))
        else {
            // If the process exited while tail samples were still being drained
            // from the reorder buffer, previously validated CodeBlocks remain
            // valid because GC can no longer reuse their addresses.
            return self.code_blocks.get(&code_block).cloned();
        };
        if !is_plausible_ptr(owner_exec) || !is_plausible_ptr(unlinked) {
            return None;
        }
        if let Some(cached) = self.code_blocks.get(&code_block)
            && cached.owner_executable == owner_exec
            && cached.unlinked_code == unlinked
        {
            return Some(cached.clone());
        }
        let code_type = read_code_type(mem, layout, unlinked)?;
        let loaded = build_code_block_entry(mem, layout, owner_exec, unlinked, code_type)?;
        if self.code_blocks.len() >= MAX_CODE_BLOCK_CACHE {
            self.code_blocks.clear();
        }
        self.code_blocks.insert(code_block, loaded.clone());
        Some(loaded)
    }

    fn source_url<M: Memory + ?Sized>(
        &mut self,
        mem: &mut M,
        layout: &BunLayout,
        provider: u64,
    ) -> Option<String> {
        if !is_plausible_ptr(provider) {
            return None;
        }
        if let Some(src) = self.sources.get(&provider) {
            return (!src.url.is_empty()).then(|| src.url.clone());
        }
        let src = load_source_provider(mem, layout, provider)?;
        let url = (!src.url.is_empty()).then(|| src.url.clone());
        if self.sources.len() >= MAX_SOURCE_CACHE {
            self.sources.clear();
        }
        self.sources.insert(provider, src);
        url
    }

    fn resolve_location<M: Memory + ?Sized>(
        &mut self,
        mem: &mut M,
        layout: &BunLayout,
        cb: &CachedCodeBlock,
        bytecode_offset: Option<u32>,
    ) -> (Option<String>, u32) {
        if !is_plausible_ptr(cb.source_provider) {
            return (None, 0);
        }
        if !self.sources.contains_key(&cb.source_provider)
            && let Some(src) = load_source_provider(mem, layout, cb.source_provider)
        {
            if self.sources.len() >= MAX_SOURCE_CACHE {
                self.sources.clear();
            }
            self.sources.insert(cb.source_provider, src);
        }
        let Some(src) = self.sources.get(&cb.source_provider).cloned() else {
            return (None, 0);
        };
        let file = (!src.url.is_empty()).then(|| src.url.clone());

        let Some(bc) = bytecode_offset else {
            return (file, 0);
        };
        let divot_offset = cb
            .expr_payload
            .as_ref()
            .and_then(|expr| {
                let entry: ExprEntry = expression_info::find_entry(
                    &expr.payload,
                    expr.chapters,
                    expr.encoded_count,
                    expr.extensions_count,
                    bc,
                )?;
                Some(cb.source_start_offset.saturating_add(entry.divot))
            })
            .or(Some(cb.source_start_offset));

        let Some(char_offset) = divot_offset else {
            return (file, 0);
        };
        if src.line_starts.is_empty() {
            return (file, 0);
        }

        let (gen_line0, gen_col0) = src.offset_to_line_col(char_offset);
        if src.bun_vm != 0 && !src.url.starts_with("/$bunfs/") {
            if let Some(orig) = self
                .source_maps
                .remap(mem, src.bun_vm, &src.url, gen_line0, gen_col0)
            {
                let line1 = u32::try_from(orig.line.saturating_add(1)).unwrap_or(0);
                return (file, line1);
            }
            if src.transpiled {
                // Do not report a misleading transpiled line number for a TS/JSX
                // file whose source map was not found.
                return (file, 0);
            }
        }

        let line1 = u32::try_from(gen_line0.saturating_add(1)).unwrap_or(0);
        (file, line1)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::extract::lookup_layout;
    use crate::layout::BunVersion;

    struct FakeMemory {
        pages: BTreeMap<u64, Vec<u8>>,
        mutate_every_read: bool,
        reads: usize,
    }

    impl FakeMemory {
        fn new() -> Self {
            Self {
                pages: BTreeMap::new(),
                mutate_every_read: false,
                reads: 0,
            }
        }

        fn write(&mut self, addr: u64, data: &[u8]) {
            self.pages.insert(addr, data.to_vec());
        }

        fn write_u8(&mut self, addr: u64, v: u8) {
            self.write(addr, &[v]);
        }

        fn write_u32(&mut self, addr: u64, v: u32) {
            self.write(addr, &v.to_le_bytes());
        }

        fn write_u64(&mut self, addr: u64, v: u64) {
            self.write(addr, &v.to_le_bytes());
        }

        fn read_byte(&self, addr: u64) -> Option<u8> {
            for (&start, data) in self.pages.range(..=addr).rev() {
                let end = start.checked_add(data.len() as u64)?;
                if addr < end {
                    let off = usize::try_from(addr - start).ok()?;
                    return data.get(off).copied();
                }
            }
            None
        }
    }

    impl Memory for FakeMemory {
        fn read_exact(&mut self, addr: u64, buf: &mut [u8]) -> Option<()> {
            self.reads += 1;
            let delta = u8::try_from(self.reads & 0xff).expect("masked u8");
            for (i, slot) in buf.iter_mut().enumerate() {
                let b = self.read_byte(addr.checked_add(i as u64)?)?;
                *slot = if self.mutate_every_read {
                    b.wrapping_add(delta)
                } else {
                    b
                };
            }
            Some(())
        }
    }

    fn write_wtf_string(
        mem: &mut FakeMemory,
        layout: &BunLayout,
        impl_addr: u64,
        data_addr: u64,
        text: &str,
    ) {
        mem.write_u32(
            impl_addr + layout.field(Field::StringImplLength),
            u32::try_from(text.len()).expect("len"),
        );
        mem.write_u64(impl_addr + layout.field(Field::StringImplData), data_addr);
        mem.write_u32(
            impl_addr + layout.field(Field::StringImplHashAndFlags),
            u32::try_from(layout.constant(Constant::StringImplFlag8Bit)).expect("flag"),
        );
        mem.write(data_addr, text.as_bytes());
    }

    #[allow(
        clippy::too_many_lines,
        reason = "synthetic JSC heap fixture setup and GC reuse assertions live in one test"
    )]
    #[test]
    fn reads_validated_js_frame_and_detects_gc_reuse() {
        let layout = lookup_layout(
            Some(BunVersion {
                major: 1,
                minor: 5,
                patch: 0,
            }),
            None,
            Arch::X86_64,
        )
        .expect("1.5.0 layout");
        let mut mem = FakeMemory::new();

        let fp = 0x7000_1000_u64;
        let cb = 0x2000_0000_u64;
        let callee = 0x2001_0000_u64;
        let owner_exec = 0x2002_0000_u64;
        let unlinked_cb = 0x2003_0000_u64;
        let unlinked_fn = 0x2004_0000_u64;
        let jit_code = 0x2005_0000_u64;
        let provider = 0x2006_0000_u64;

        // CallFrame slots on stack.
        mem.write_u64(fp + layout.field(Field::CallFrameCodeBlock), cb);
        mem.write_u64(fp + layout.field(Field::CallFrameCallee), callee);
        mem.write_u32(fp + layout.field(Field::CallFrameCallSiteIndex), 0);

        // Callee -> JSFunction -> owner_exec.
        mem.write_u8(
            callee + layout.field(Field::JSCellType),
            u8::try_from(layout.constant(Constant::JSFunctionType)).expect("js fn type"),
        );
        mem.write_u64(
            callee + layout.field(Field::JSFunctionExecutableOrRareData),
            owner_exec,
        );

        // CodeBlock -> owner_exec, unlinked_cb, jit_code.
        mem.write_u64(
            cb + layout.field(Field::CodeBlockOwnerExecutable),
            owner_exec,
        );
        mem.write_u64(cb + layout.field(Field::CodeBlockUnlinkedCode), unlinked_cb);
        mem.write_u64(cb + layout.field(Field::CodeBlockJitCode), jit_code);
        mem.write_u8(
            jit_code + layout.field(Field::JitCodeJitType),
            u8::try_from(layout.constant(Constant::JitTypeBaseline)).expect("jit type"),
        );
        mem.write_u64(jit_code + layout.field(Field::BaselineJitCodePcMap), 0);

        // UnlinkedCodeBlock codeType = FunctionCode.
        let mask = u8::try_from(layout.field(Field::UnlinkedCodeBlockCodeTypeMask)).expect("mask");
        let ct_val = u8::try_from(layout.constant(Constant::CodeTypeFunction)).expect("ct")
            << mask.trailing_zeros();
        mem.write_u8(
            unlinked_cb + layout.field(Field::UnlinkedCodeBlockCodeTypeByte),
            ct_val,
        );
        mem.write_u64(
            unlinked_cb + layout.field(Field::UnlinkedCodeBlockInstructions),
            0,
        );
        mem.write_u64(
            unlinked_cb + layout.field(Field::UnlinkedCodeBlockExpressionInfo),
            0,
        );
        mem.write_u64(
            unlinked_cb + layout.field(Field::UnlinkedCodeBlockCachedExpressionInfo),
            0,
        );

        // OwnerExecutable -> UnlinkedFunctionExecutable + SourceProvider.
        mem.write_u64(
            owner_exec + layout.field(Field::FunctionExecutableUnlinked),
            unlinked_fn,
        );
        mem.write_u64(
            owner_exec + layout.field(Field::ScriptExecutableSourceProvider),
            provider,
        );
        mem.write_u32(
            owner_exec + layout.field(Field::ScriptExecutableSourceStartOffset),
            0,
        );
        mem.write_u8(
            unlinked_fn + layout.field(Field::UnlinkedFunctionExecutableNameIsDeferred),
            0,
        );
        mem.write_u64(
            unlinked_fn + layout.field(Field::UnlinkedFunctionExecutableEcmaName),
            0x2007_0000,
        );
        write_wtf_string(&mut mem, &layout, 0x2007_0000, 0x2007_1000, "scoreAll");

        // SourceProvider URL + source text.
        mem.write_u64(
            provider + layout.field(Field::SourceProviderUrl),
            0x2008_0000,
        );
        write_wtf_string(&mut mem, &layout, 0x2008_0000, 0x2008_1000, "/app/main.js");
        mem.write_u32(provider + layout.field(Field::SourceProviderStartLine), 0);
        mem.write_u32(provider + layout.field(Field::SourceProviderStartColumn), 0);
        mem.write_u64(provider + layout.field(Field::ZigSourceProviderBunVm), 0);
        mem.write_u64(provider + layout.field(Field::ZigSourceProviderSource), 0);
        mem.write_u64(
            provider + layout.field(Field::StringSourceProviderSource),
            0x2009_0000,
        );
        write_wtf_string(
            &mut mem,
            &layout,
            0x2009_0000,
            0x2009_1000,
            "function scoreAll() {\n  return 42;\n}\n",
        );

        let mut reader = BunFrameReader::with_layout(layout.clone(), Vec::new());
        let sample = reader.read_sample(
            &mut mem,
            &[NativeFrameInput {
                pc: 0x3000_0010,
                frame_pointer: Some(fp),
                is_generated: true,
            }],
            None,
            None,
        );
        assert_eq!(sample.frames.len(), 1);
        assert_eq!(sample.frames[0].functions[0].function, "scoreAll");
        assert_eq!(
            sample.frames[0].functions[0].file.as_deref(),
            Some("/app/main.js")
        );
        assert!(sample.innermost_missing_pc_map);

        // Simulate GC reusing the same CodeBlock address for a different function:
        // cache MUST revalidate owner_executable and return the new name.
        let owner_exec2 = 0x2012_0000_u64;
        let unlinked_fn2 = 0x2014_0000_u64;
        mem.write_u64(
            cb + layout.field(Field::CodeBlockOwnerExecutable),
            owner_exec2,
        );
        mem.write_u64(
            callee + layout.field(Field::JSFunctionExecutableOrRareData),
            owner_exec2,
        );
        mem.write_u64(
            owner_exec2 + layout.field(Field::FunctionExecutableUnlinked),
            unlinked_fn2,
        );
        mem.write_u64(
            owner_exec2 + layout.field(Field::ScriptExecutableSourceProvider),
            provider,
        );
        mem.write_u32(
            owner_exec2 + layout.field(Field::ScriptExecutableSourceStartOffset),
            0,
        );
        mem.write_u8(
            unlinked_fn2 + layout.field(Field::UnlinkedFunctionExecutableNameIsDeferred),
            0,
        );
        mem.write_u64(
            unlinked_fn2 + layout.field(Field::UnlinkedFunctionExecutableEcmaName),
            0x2017_0000,
        );
        write_wtf_string(&mut mem, &layout, 0x2017_0000, 0x2017_1000, "reusedFn");

        let sample2 = reader.read_sample(
            &mut mem,
            &[NativeFrameInput {
                pc: 0x3000_0010,
                frame_pointer: Some(fp),
                is_generated: true,
            }],
            None,
            None,
        );
        assert_eq!(sample2.frames.len(), 1);
        assert_eq!(sample2.frames[0].functions[0].function, "reusedFn");
    }

    #[test]
    fn bad_and_mutating_memory_never_panics_or_loops() {
        let layout = lookup_layout(
            Some(BunVersion {
                major: 1,
                minor: 5,
                patch: 0,
            }),
            None,
            Arch::X86_64,
        )
        .expect("1.5.0 layout");
        let mut reader = BunFrameReader::with_layout(layout, vec![(0x4000_0000, 0x4000_1000)]);

        // Empty unreadable memory.
        let mut empty = FakeMemory::new();
        let res = reader.read_sample(
            &mut empty,
            &[NativeFrameInput {
                pc: 0x4000_0020,
                frame_pointer: Some(0x7000_0000),
                is_generated: true,
            }],
            None,
            Some(0x5000_0000),
        );
        assert!(res.frames.is_empty());

        // Self-referential / mutating garbage memory bounded by read limit.
        let mut chaos = FakeMemory::new();
        chaos.mutate_every_read = true;
        let garbage = vec![0x42_u8; 4096];
        chaos.write(0x4242_4242_0000, &garbage);
        chaos.write(0x7000_0000, &garbage);
        let res2 = reader.read_sample(
            &mut chaos,
            &[NativeFrameInput {
                pc: 0x4000_0020,
                frame_pointer: Some(0x7000_0000),
                is_generated: true,
            }],
            Some((0x7000_0000, &garbage)),
            Some(0x5000_0000),
        );
        assert!(chaos.reads <= MAX_READS_PER_SAMPLE + 16);
        let _ = res2;
    }
}
