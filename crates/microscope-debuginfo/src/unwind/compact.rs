//! Apple Mach-O `__unwind_info` compact-unwind decoder for `AArch64`.
//!
//! Decodes the 2-level regular/compressed index, all `AArch64` compact-unwind
//! modes (`FRAMELESS`, `DWARF` fallback to `__eh_frame`, `FRAME`, and `FRAME_PAC`),
//! callee-saved register pairs (`x19..=x28`, `d8..=d15`), LSDA lookups, and
//! prologue/epilogue adjustments via [`crate::aarch64::Insn`].

use crate::aarch64::{Insn, PairIndex};
use crate::unwind::{
    DwarfRegister, MemoryReader, RegisterFile, UnwindStep, aarch64, strip_code_address,
};
use microscope_core::{
    AddressRange, ImageAddress, TargetDescription, UnwindTermination, VirtualAddress,
};

const UNWIND_SECTION_VERSION: u32 = 1;
const UNWIND_SECOND_LEVEL_REGULAR: u32 = 2;
const UNWIND_SECOND_LEVEL_COMPRESSED: u32 = 3;

const UNWIND_ARM64_MODE_MASK: u32 = 0x0f00_0000;
/// No compact unwind info for this range.
pub const UNWIND_ARM64_MODE_NONE: u32 = 0x0000_0000;
/// Frameless function with fixed stack size `(encoding & 0x00fff000) >> 12 * 16`.
pub const UNWIND_ARM64_MODE_FRAMELESS: u32 = 0x0200_0000;
/// Defer to DWARF `__eh_frame` at offset `encoding & 0x00ffffff`.
pub const UNWIND_ARM64_MODE_DWARF: u32 = 0x0300_0000;
/// Standard frame-pointer frame (`x29`/`x30` saved at `[x29]`, callee-saved pairs below `x29`).
pub const UNWIND_ARM64_MODE_FRAME: u32 = 0x0400_0000;
/// Frame-pointer frame with PAC-signed return address (`x30` authenticated on return).
pub const UNWIND_ARM64_MODE_FRAME_PAC: u32 = 0x0500_0000;

const UNWIND_ARM64_FRAMELESS_STACK_SIZE_MASK: u32 = 0x00ff_f000;
const UNWIND_ARM64_DWARF_OFFSET_MASK: u32 = 0x00ff_ffff;

/// Callee-saved register pair bits in `UNWIND_ARM64_MODE_FRAME` / `FRAME_PAC` encodings,
/// in exact descending stack-slot order starting at `fp - 8` (`low` at `ptr`, `high` at `ptr - 8`).
const FRAME_SAVED_PAIRS: [(u32, DwarfRegister, DwarfRegister); 9] = [
    (0x001, aarch64::X19, aarch64::X20),
    (0x002, DwarfRegister::new(21), DwarfRegister::new(22)),
    (0x004, DwarfRegister::new(23), DwarfRegister::new(24)),
    (0x008, DwarfRegister::new(25), DwarfRegister::new(26)),
    (0x010, DwarfRegister::new(27), aarch64::X28),
    (0x100, DwarfRegister::new(72), DwarfRegister::new(73)), // d8, d9
    (0x200, DwarfRegister::new(74), DwarfRegister::new(75)), // d10, d11
    (0x400, DwarfRegister::new(76), DwarfRegister::new(77)), // d12, d13
    (0x800, DwarfRegister::new(78), DwarfRegister::new(79)), // d14, d15
];

const MAX_INDEX_ENTRIES: usize = 1 << 20;

/// Decoded compact-unwind lookup entry for one function range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactEntry {
    /// Function start address (`text_base + function_offset`).
    pub start: u64,
    /// Exclusive function end address (start of next entry or sentinel).
    pub end: u64,
    /// Raw 32-bit Apple compact-unwind encoding.
    pub encoding: u32,
}

/// Outcome of attempting to unwind an `AArch64` frame via `__unwind_info`.
pub enum CompactUnwindResult {
    /// Successfully unwound one frame.
    Unwound(Box<UnwindStep>),
    /// Entry specifies `UNWIND_ARM64_MODE_DWARF`: caller should unwind via `__eh_frame`.
    UseDwarf { eh_frame_offset: u32 },
    /// No compact unwind entry covers this address (or mode is `0`).
    NoEntry,
    /// Unwinding failed with a terminal error (missing register or unreadable memory).
    Error(UnwindTermination),
}

struct Header {
    common_offset: usize,
    common_count: usize,
    index_offset: usize,
    index_count: usize,
}

fn parse_header(data: &[u8]) -> Option<Header> {
    if read_u32(data, 0)? != UNWIND_SECTION_VERSION {
        return None;
    }
    let common_offset = usize::try_from(read_u32(data, 4)?).ok()?;
    let common_count = usize::try_from(read_u32(data, 8)?).ok()?;
    let index_offset = usize::try_from(read_u32(data, 20)?).ok()?;
    let index_count = usize::try_from(read_u32(data, 24)?).ok()?;
    if !(2..=MAX_INDEX_ENTRIES).contains(&index_count) || common_count > MAX_INDEX_ENTRIES {
        return None;
    }
    // Validate common encodings and index bounds up front.
    common_offset
        .checked_add(common_count.checked_mul(4)?)
        .filter(|&end| end <= data.len())?;
    index_offset
        .checked_add(index_count.checked_mul(12)?)
        .filter(|&end| end <= data.len())?;
    Some(Header {
        common_offset,
        common_count,
        index_offset,
        index_count,
    })
}

fn first_level_entry(data: &[u8], header: &Header, idx: usize) -> Option<(u32, u32, u32)> {
    let off = header.index_offset.checked_add(idx.checked_mul(12)?)?;
    Some((
        read_u32(data, off)?,
        read_u32(data, off + 4)?,
        read_u32(data, off + 8)?,
    ))
}

/// Looks up the compact-unwind entry covering `address` (`text_base`-relative).
#[must_use]
pub fn lookup(data: &[u8], text_base: u64, address: ImageAddress) -> Option<CompactEntry> {
    let header = parse_header(data)?;
    let target_off = u32::try_from(address.get().checked_sub(text_base)?).ok()?;

    // Last first-level entry is the sentinel marking the end of all covered code.
    let (sentinel_off, _, _) = first_level_entry(data, &header, header.index_count - 1)?;
    let (first_off, _, _) = first_level_entry(data, &header, 0)?;
    if target_off < first_off || target_off >= sentinel_off {
        return None;
    }

    // Binary search first-level index for the last entry with func_offset <= target_off.
    let mut lo = 0_usize;
    let mut hi = header.index_count - 1;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        let (mid_off, _, _) = first_level_entry(data, &header, mid)?;
        if mid_off <= target_off {
            lo = mid;
        } else {
            hi = mid;
        }
    }

    let (page_base_off, page_sec_off, _) = first_level_entry(data, &header, lo)?;
    let (next_page_off, _, _) = first_level_entry(data, &header, lo + 1)?;
    if page_sec_off == 0 {
        return None;
    }

    let page_off = usize::try_from(page_sec_off).ok()?;
    let kind = read_u32(data, page_off)?;
    match kind {
        UNWIND_SECOND_LEVEL_REGULAR => {
            lookup_regular(data, page_off, text_base, target_off, next_page_off)
        }
        UNWIND_SECOND_LEVEL_COMPRESSED => lookup_compressed(
            data,
            &header,
            page_off,
            page_base_off,
            text_base,
            target_off,
            next_page_off,
        ),
        _ => None,
    }
}

fn lookup_regular(
    data: &[u8],
    page_off: usize,
    text_base: u64,
    target_off: u32,
    next_page_off: u32,
) -> Option<CompactEntry> {
    let entries_off = page_off.checked_add(usize::from(read_u16(data, page_off + 4)?))?;
    let count = usize::from(read_u16(data, page_off + 6)?);
    if count == 0 {
        return None;
    }
    entries_off
        .checked_add(count.checked_mul(8)?)
        .filter(|&end| end <= data.len())?;

    let mut lo = 0_usize;
    let mut hi = count;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        let off = read_u32(data, entries_off + mid * 8)?;
        if off <= target_off {
            lo = mid;
        } else {
            hi = mid;
        }
    }

    let func_off = read_u32(data, entries_off + lo * 8)?;
    if target_off < func_off {
        return None;
    }
    let encoding = read_u32(data, entries_off + lo * 8 + 4)?;
    let end_off = if lo + 1 < count {
        read_u32(data, entries_off + (lo + 1) * 8)?
    } else {
        next_page_off
    };
    if end_off <= func_off {
        return None;
    }
    Some(CompactEntry {
        start: text_base.checked_add(u64::from(func_off))?,
        end: text_base.checked_add(u64::from(end_off))?,
        encoding,
    })
}

fn lookup_compressed(
    data: &[u8],
    header: &Header,
    page_off: usize,
    page_base_off: u32,
    text_base: u64,
    target_off: u32,
    next_page_off: u32,
) -> Option<CompactEntry> {
    let entries_off = page_off.checked_add(usize::from(read_u16(data, page_off + 4)?))?;
    let count = usize::from(read_u16(data, page_off + 6)?);
    let page_enc_off = page_off.checked_add(usize::from(read_u16(data, page_off + 8)?))?;
    let page_enc_count = usize::from(read_u16(data, page_off + 10)?);
    if count == 0 {
        return None;
    }
    entries_off
        .checked_add(count.checked_mul(4)?)
        .filter(|&end| end <= data.len())?;
    page_enc_off
        .checked_add(page_enc_count.checked_mul(4)?)
        .filter(|&end| end <= data.len())?;

    let target_delta = target_off.checked_sub(page_base_off)?;
    let mut lo = 0_usize;
    let mut hi = count;
    while lo + 1 < hi {
        let mid = lo + (hi - lo) / 2;
        let raw = read_u32(data, entries_off + mid * 4)?;
        let delta = raw & 0x00ff_ffff;
        if delta <= target_delta {
            lo = mid;
        } else {
            hi = mid;
        }
    }

    let raw = read_u32(data, entries_off + lo * 4)?;
    let delta = raw & 0x00ff_ffff;
    if target_delta < delta {
        return None;
    }
    let func_off = page_base_off.checked_add(delta)?;
    let enc_idx = usize::try_from((raw >> 24) & 0xff).ok()?;
    let encoding = if enc_idx < header.common_count {
        read_u32(data, header.common_offset + enc_idx * 4)?
    } else {
        let local_idx = enc_idx.checked_sub(header.common_count)?;
        if local_idx >= page_enc_count {
            return None;
        }
        read_u32(data, page_enc_off + local_idx * 4)?
    };
    let end_off = if lo + 1 < count {
        let next_raw = read_u32(data, entries_off + (lo + 1) * 4)?;
        page_base_off.checked_add(next_raw & 0x00ff_ffff)?
    } else {
        next_page_off
    };
    if end_off <= func_off {
        return None;
    }
    Some(CompactEntry {
        start: text_base.checked_add(u64::from(func_off))?,
        end: text_base.checked_add(u64::from(end_off))?,
        encoding,
    })
}

/// Enumerates all non-empty function address ranges described in `__unwind_info`.
#[must_use]
pub fn function_ranges(data: &[u8], text_base: u64) -> Vec<AddressRange<ImageAddress>> {
    let Some(header) = parse_header(data) else {
        return Vec::new();
    };
    let mut ranges = Vec::new();

    for idx in 0..header.index_count.saturating_sub(1) {
        let Some((page_base_off, page_sec_off, _)) = first_level_entry(data, &header, idx) else {
            break;
        };
        let Some((next_page_off, _, _)) = first_level_entry(data, &header, idx + 1) else {
            break;
        };
        if page_sec_off == 0 {
            continue;
        }
        let Ok(page_off) = usize::try_from(page_sec_off) else {
            continue;
        };
        let Some(kind) = read_u32(data, page_off) else {
            continue;
        };
        match kind {
            UNWIND_SECOND_LEVEL_REGULAR => {
                let Some(entries_off) =
                    read_u16(data, page_off + 4).and_then(|o| page_off.checked_add(usize::from(o)))
                else {
                    continue;
                };
                let count = read_u16(data, page_off + 6).map_or(0, usize::from);
                for i in 0..count {
                    let Some(func_off) = read_u32(data, entries_off + i * 8) else {
                        break;
                    };
                    let end_off = if i + 1 < count {
                        read_u32(data, entries_off + (i + 1) * 8).unwrap_or(next_page_off)
                    } else {
                        next_page_off
                    };
                    if func_off < end_off
                        && let (Some(start), Some(end)) = (
                            text_base.checked_add(u64::from(func_off)),
                            text_base.checked_add(u64::from(end_off)),
                        )
                    {
                        ranges.push(AddressRange {
                            start: ImageAddress::new(start),
                            end: ImageAddress::new(end),
                        });
                    }
                }
            }
            UNWIND_SECOND_LEVEL_COMPRESSED => {
                let Some(entries_off) =
                    read_u16(data, page_off + 4).and_then(|o| page_off.checked_add(usize::from(o)))
                else {
                    continue;
                };
                let count = read_u16(data, page_off + 6).map_or(0, usize::from);
                for i in 0..count {
                    let Some(raw) = read_u32(data, entries_off + i * 4) else {
                        break;
                    };
                    let Some(func_off) = page_base_off.checked_add(raw & 0x00ff_ffff) else {
                        continue;
                    };
                    let end_off = if i + 1 < count {
                        read_u32(data, entries_off + (i + 1) * 4)
                            .and_then(|n| page_base_off.checked_add(n & 0x00ff_ffff))
                            .unwrap_or(next_page_off)
                    } else {
                        next_page_off
                    };
                    if func_off < end_off
                        && let (Some(start), Some(end)) = (
                            text_base.checked_add(u64::from(func_off)),
                            text_base.checked_add(u64::from(end_off)),
                        )
                    {
                        ranges.push(AddressRange {
                            start: ImageAddress::new(start),
                            end: ImageAddress::new(end),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    ranges
}

/// Returns the function start `ImageAddress` covering `address` when described
/// by a non-empty compact-unwind entry.
#[must_use]
pub fn function_start(data: &[u8], text_base: u64, address: ImageAddress) -> Option<u64> {
    let entry = lookup(data, text_base, address)?;
    ((entry.encoding & UNWIND_ARM64_MODE_MASK) != UNWIND_ARM64_MODE_NONE).then_some(entry.start)
}

/// Looks up the LSDA address for the function covering `address`, if present.
#[must_use]
pub fn lookup_lsda(
    data: &[u8],
    text_base: u64,
    address: ImageAddress,
) -> Option<crate::debug_info::lsda::Lsda> {
    let header = parse_header(data)?;
    let entry = lookup(data, text_base, address)?;
    let target_func_off = u32::try_from(entry.start.checked_sub(text_base)?).ok()?;

    let (_, _, lsda_start_raw) = first_level_entry(data, &header, 0)?;
    let (_, _, lsda_end_raw) = first_level_entry(data, &header, header.index_count - 1)?;
    let lsda_start = usize::try_from(lsda_start_raw).ok()?;
    let lsda_end = usize::try_from(lsda_end_raw).ok()?;
    if lsda_end <= lsda_start || lsda_end > data.len() {
        return None;
    }
    let count = (lsda_end - lsda_start) / 8;
    let mut lo = 0_usize;
    let mut hi = count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let func_off = read_u32(data, lsda_start + mid * 8)?;
        match func_off.cmp(&target_func_off) {
            std::cmp::Ordering::Less => lo = mid + 1,
            std::cmp::Ordering::Greater => hi = mid,
            std::cmp::Ordering::Equal => {
                let lsda_off = read_u32(data, lsda_start + mid * 8 + 4)?;
                return Some(crate::debug_info::lsda::Lsda {
                    address: ImageAddress::new(text_base.checked_add(u64::from(lsda_off))?),
                    function_start: ImageAddress::new(entry.start),
                });
            }
        }
    }
    None
}

/// Unwinds one `AArch64` frame using Apple's `__unwind_info` compact-unwind
/// table, applying prologue/epilogue adjustments via [`crate::aarch64::Insn`]
/// when `read_insn` can supply instruction words.
#[expect(clippy::too_many_arguments)]
pub fn unwind_arm64(
    data: &[u8],
    text_base: u64,
    address: ImageAddress,
    target: TargetDescription,
    registers: &RegisterFile,
    clobbered: &[DwarfRegister],
    memory: &mut dyn MemoryReader,
    read_insn: impl Fn(u64) -> Option<u32>,
) -> CompactUnwindResult {
    let Some(entry) = lookup(data, text_base, address) else {
        return CompactUnwindResult::NoEntry;
    };

    let mode = entry.encoding & UNWIND_ARM64_MODE_MASK;
    match mode {
        UNWIND_ARM64_MODE_NONE => CompactUnwindResult::NoEntry,
        UNWIND_ARM64_MODE_DWARF => CompactUnwindResult::UseDwarf {
            eh_frame_offset: entry.encoding & UNWIND_ARM64_DWARF_OFFSET_MASK,
        },
        UNWIND_ARM64_MODE_FRAMELESS => {
            let fallback = prefill_window_from_memory(
                entry.start,
                address.get(),
                16,
                target,
                registers,
                memory,
                &read_insn,
            );
            unwind_frameless(entry, address.get(), target, registers, clobbered, &|pc| {
                read_insn(pc).or_else(|| fallback.lookup(pc))
            })
        }
        UNWIND_ARM64_MODE_FRAME | UNWIND_ARM64_MODE_FRAME_PAC => {
            let fallback = prefill_window_from_memory(
                entry.start,
                address.get(),
                64,
                target,
                registers,
                memory,
                &read_insn,
            );
            unwind_frame(
                entry,
                address.get(),
                target,
                registers,
                clobbered,
                memory,
                &|pc| read_insn(pc).or_else(|| fallback.lookup(pc)),
            )
        }
        _ => CompactUnwindResult::Error(UnwindTermination::UnsupportedUnwindInfo {
            feature: format!("compact unwind mode {mode:#010x}").into(),
        }),
    }
}

struct InsnWindow {
    prologue_base: u64,
    prologue_len: usize,
    prologue: [Option<u32>; 17],
    epilogue_prev: Option<(u64, u32)>,
    epilogue_cur: Option<(u64, u32)>,
}

impl InsnWindow {
    fn lookup(&self, pc: u64) -> Option<u32> {
        if let Some((addr, word)) = self.epilogue_cur
            && addr == pc
        {
            return Some(word);
        }
        if let Some((addr, word)) = self.epilogue_prev
            && addr == pc
        {
            return Some(word);
        }
        if pc >= self.prologue_base && (pc - self.prologue_base).is_multiple_of(4) {
            let idx = usize::try_from((pc - self.prologue_base) / 4).ok()?;
            if idx < self.prologue_len {
                return *self.prologue.get(idx)?;
            }
        }
        None
    }
}

/// Prefetches up to `max_prologue_bytes` of prologue instructions plus `(pc - 4, pc)`
/// from runtime `memory` when `read_insn` does not supply static code bytes (e.g.
/// `dyld_shared_cache` virtual images or in-memory test modules) and `registers`
/// carries a real `PROGRAM_COUNTER`.
fn prefill_window_from_memory(
    func_start: u64,
    pc: u64,
    max_prologue_bytes: u64,
    target: TargetDescription,
    registers: &RegisterFile,
    memory: &mut dyn MemoryReader,
    read_insn: &impl Fn(u64) -> Option<u32>,
) -> InsnWindow {
    let mut win = InsnWindow {
        prologue_base: func_start,
        prologue_len: 0,
        prologue: [None; 17],
        epilogue_prev: None,
        epilogue_cur: None,
    };
    if read_insn(pc).is_some() {
        return win;
    }
    let Some(raw_runtime_pc) = registers.get(aarch64::PROGRAM_COUNTER) else {
        return win;
    };
    let runtime_pc = strip_code_address(target, raw_runtime_pc);
    let load_bias = runtime_pc.wrapping_sub(pc);
    let mut read_mem_u32 = |img_pc: u64| -> Option<u32> {
        let vaddr = img_pc.wrapping_add(load_bias);
        let aligned = vaddr & !7;
        let qword = memory.read_u64(VirtualAddress::new(aligned))?;
        let shift = (vaddr & 4) * 8;
        #[expect(clippy::cast_possible_truncation, reason = "masked to 32 bits")]
        Some(((qword >> shift) & 0xffff_ffff) as u32)
    };

    if let Some(w) = read_mem_u32(pc) {
        win.epilogue_cur = Some((pc, w));
        if let Some(prev) = pc.checked_sub(4)
            && let Some(pw) = read_mem_u32(prev)
        {
            win.epilogue_prev = Some((prev, pw));
        }
    }
    let offset = pc.saturating_sub(func_start);
    if offset <= max_prologue_bytes {
        let count = usize::try_from(offset / 4 + 1).unwrap_or(0).min(17);
        for (i, slot) in win.prologue.iter_mut().enumerate().take(count) {
            *slot = read_mem_u32(func_start.saturating_add((i as u64) * 4));
        }
        win.prologue_len = count;
    }
    win
}

fn unwind_frameless(
    entry: CompactEntry,
    pc: u64,
    target: TargetDescription,
    registers: &RegisterFile,
    clobbered: &[DwarfRegister],
    read_insn: &impl Fn(u64) -> Option<u32>,
) -> CompactUnwindResult {
    let Some(sp) = registers.get(aarch64::SP) else {
        return CompactUnwindResult::Error(UnwindTermination::RegisterUnavailable {
            register: "sp".into(),
        });
    };
    let Some(lr) = registers.get(aarch64::LR) else {
        return CompactUnwindResult::Error(UnwindTermination::RegisterUnavailable {
            register: "lr".into(),
        });
    };

    let full_stack_size =
        u64::from((entry.encoding & UNWIND_ARM64_FRAMELESS_STACK_SIZE_MASK) >> 12) * 16;
    let stack_size = adjust_frameless_stack(entry.start, pc, full_stack_size, read_insn);

    let Some(cfa) = sp.checked_add(stack_size) else {
        return CompactUnwindResult::Error(UnwindTermination::InvalidCaller {
            description: "compact unwind frameless CFA overflow".into(),
        });
    };

    let mut caller = registers.clone();
    for &reg in clobbered {
        caller.remove(reg);
    }
    caller.set(aarch64::SP, cfa);
    caller.set(aarch64::PC, strip_code_address(target, lr));

    CompactUnwindResult::Unwound(Box::new(UnwindStep {
        registers: caller,
        cfa: VirtualAddress::new(cfa),
        signal_frame: false,
    }))
}

fn adjust_frameless_stack(
    func_start: u64,
    pc: u64,
    full_stack_size: u64,
    read_insn: &impl Fn(u64) -> Option<u32>,
) -> u64 {
    if full_stack_size == 0 || pc == func_start {
        return 0;
    }
    // Check epilogue: if we are on `ret`/`retaa`/`retab` and the preceding
    // instruction already deallocated the stack, sp is already at CFA.
    if let Some(word) = read_insn(pc)
        && Insn::decode(word).is_return()
        && let Some(prev_word) = pc.checked_sub(4).and_then(read_insn)
    {
        match Insn::decode(prev_word) {
            Insn::AddImm {
                sf: true,
                rd: 31,
                rn: 31,
                ..
            }
            | Insn::Ldp {
                rn: 31,
                mode: PairIndex::PostIndex,
                ..
            }
            | Insn::LdpFp {
                rn: 31,
                mode: PairIndex::PostIndex,
                ..
            } => return 0,
            _ => {}
        }
    }

    // Check prologue: within the first 4 instructions, track whether any SP
    // decrement has executed before `pc`.
    let offset = pc.saturating_sub(func_start);
    if offset <= 16 {
        let mut saw_any = false;
        let mut delta = 0_u64;
        let mut cur = func_start;
        while cur < pc {
            let Some(word) = read_insn(cur) else {
                return full_stack_size;
            };
            saw_any = true;
            match Insn::decode(word) {
                Insn::SubImm {
                    sf: true,
                    rd: 31,
                    rn: 31,
                    imm,
                } => delta = delta.saturating_add(u64::from(imm)),
                Insn::Stp {
                    rn: 31,
                    offset,
                    mode: PairIndex::PreIndex,
                    ..
                }
                | Insn::StpFp {
                    rn: 31,
                    offset,
                    mode: PairIndex::PreIndex,
                    ..
                } if offset < 0 => delta = delta.saturating_add(offset.unsigned_abs()),
                _ => {}
            }
            cur = cur.saturating_add(4);
        }
        if saw_any {
            return delta.min(full_stack_size);
        }
    }

    full_stack_size
}

fn unwind_frame(
    entry: CompactEntry,
    pc: u64,
    target: TargetDescription,
    registers: &RegisterFile,
    clobbered: &[DwarfRegister],
    memory: &mut dyn MemoryReader,
    read_insn: &impl Fn(u64) -> Option<u32>,
) -> CompactUnwindResult {
    // Check prologue / epilogue before using FP-based unwinding.
    if let Some(adjusted) =
        try_frame_epilogue(entry.start, pc, target, registers, clobbered, read_insn).or_else(|| {
            try_frame_prologue(
                entry.start,
                pc,
                target,
                registers,
                clobbered,
                memory,
                read_insn,
            )
        })
    {
        return adjusted;
    }

    let Some(fp) = registers.get(aarch64::FP) else {
        return CompactUnwindResult::Error(UnwindTermination::RegisterUnavailable {
            register: "fp".into(),
        });
    };

    let Some(cfa) = fp.checked_add(16) else {
        return CompactUnwindResult::Error(UnwindTermination::InvalidCaller {
            description: "compact unwind frame CFA overflow".into(),
        });
    };

    let fp_addr = VirtualAddress::new(fp);
    let Some(caller_fp) = memory.read_u64(fp_addr) else {
        return CompactUnwindResult::Error(UnwindTermination::MemoryReadFailed {
            address: fp_addr,
        });
    };
    let lr_addr = VirtualAddress::new(fp.wrapping_add(8));
    let Some(raw_lr) = memory.read_u64(lr_addr) else {
        return CompactUnwindResult::Error(UnwindTermination::MemoryReadFailed {
            address: lr_addr,
        });
    };

    let mut caller = registers.clone();
    for &reg in clobbered {
        caller.remove(reg);
    }

    // Restore callee-saved register pairs stored below `fp` in descending
    // address order: `[fp - 8] = low_reg`, `[fp - 16] = high_reg`, etc.
    let mut slot_ptr = fp;
    for &(mask, low_reg, high_reg) in &FRAME_SAVED_PAIRS {
        if (entry.encoding & mask) != 0 {
            if let Some(low_addr) = slot_ptr.checked_sub(8) {
                if let Some(val) = memory.read_u64(VirtualAddress::new(low_addr)) {
                    caller.set(low_reg, val);
                } else {
                    caller.remove(low_reg);
                }
            }
            if let Some(high_addr) = slot_ptr.checked_sub(16) {
                if let Some(val) = memory.read_u64(VirtualAddress::new(high_addr)) {
                    caller.set(high_reg, val);
                } else {
                    caller.remove(high_reg);
                }
                slot_ptr = high_addr;
            } else {
                break;
            }
        }
    }

    caller.set(aarch64::FP, caller_fp);
    caller.set(aarch64::SP, cfa);
    caller.set(aarch64::PC, strip_code_address(target, raw_lr));

    CompactUnwindResult::Unwound(Box::new(UnwindStep {
        registers: caller,
        cfa: VirtualAddress::new(cfa),
        signal_frame: false,
    }))
}

fn try_frame_epilogue(
    func_start: u64,
    pc: u64,
    target: TargetDescription,
    registers: &RegisterFile,
    clobbered: &[DwarfRegister],
    read_insn: &impl Fn(u64) -> Option<u32>,
) -> Option<CompactUnwindResult> {
    let sp = registers.get(aarch64::SP)?;

    // At function entry (`pc == func_start`), neither FP nor SP has been modified.
    if pc == func_start {
        return Some(unwind_entry_like(sp, target, registers, clobbered));
    }

    // Epilogue: stopped at `ret`/`retaa`/`retab` (or `autiasp`/`autibsp` right
    // before return) after `ldp x29, x30` and stack pop already ran.
    let word = read_insn(pc)?;
    let insn = Insn::decode(word);
    let at_return_tail = insn.is_return()
        || (matches!(insn, Insn::Autiasp | Insn::Autibsp)
            && pc
                .checked_add(4)
                .and_then(read_insn)
                .is_some_and(|w| Insn::decode(w).is_return()));
    if !at_return_tail {
        return None;
    }

    // Look back up to 6 instructions for `ldp x29, x30` + stack restore.
    let mut saw_ldp_fp_lr = false;
    let mut saw_sp_pop = false;
    for step in 1_u64..=6 {
        let Some(prev) = pc.checked_sub(step * 4).filter(|&a| a >= func_start) else {
            break;
        };
        let Some(prev_word) = read_insn(prev) else {
            break;
        };
        match Insn::decode(prev_word) {
            Insn::Ldp {
                sf: true,
                rt: 29,
                rt2: 30,
                rn: 31,
                mode,
                ..
            } => {
                saw_ldp_fp_lr = true;
                if mode == PairIndex::PostIndex {
                    saw_sp_pop = true;
                }
            }
            Insn::Ldp {
                rn: 31,
                mode: PairIndex::PostIndex,
                ..
            }
            | Insn::LdpFp {
                rn: 31,
                mode: PairIndex::PostIndex,
                ..
            }
            | Insn::AddImm {
                sf: true,
                rd: 31,
                rn: 31,
                ..
            } => saw_sp_pop = true,
            _ => {}
        }
    }
    (saw_ldp_fp_lr && saw_sp_pop).then(|| unwind_entry_like(sp, target, registers, clobbered))
}

struct PrologueState {
    sp_delta: u64,
    fp_set: bool,
    fp_lr_off_from_sp: Option<i64>,
}

fn scan_frame_prologue(
    func_start: u64,
    pc: u64,
    read_insn: &impl Fn(u64) -> Option<u32>,
) -> Option<PrologueState> {
    let mut state = PrologueState {
        sp_delta: 0,
        fp_set: false,
        fp_lr_off_from_sp: None,
    };
    let mut cur = func_start;
    while cur < pc {
        let word = read_insn(cur)?;
        match Insn::decode(word) {
            Insn::SubImm {
                sf: true,
                rd: 31,
                rn: 31,
                imm,
            } => {
                state.sp_delta = state.sp_delta.saturating_add(u64::from(imm));
                if let Some(off) = state.fp_lr_off_from_sp.as_mut() {
                    *off = off.saturating_add(i64::from(imm));
                }
            }
            Insn::Stp {
                sf: true,
                rt,
                rt2,
                rn: 31,
                offset: stp_off,
                mode,
            } => {
                if mode == PairIndex::PreIndex && stp_off < 0 {
                    state.sp_delta = state.sp_delta.saturating_add(stp_off.unsigned_abs());
                    if let Some(off) = state.fp_lr_off_from_sp.as_mut() {
                        *off = off.saturating_add(stp_off.abs());
                    }
                }
                if rt == 29 && rt2 == 30 {
                    state.fp_lr_off_from_sp = Some(if mode == PairIndex::PreIndex {
                        0
                    } else {
                        stp_off
                    });
                }
            }
            Insn::StpFp {
                rn: 31,
                offset: stp_off,
                mode: PairIndex::PreIndex,
                ..
            } if stp_off < 0 => {
                state.sp_delta = state.sp_delta.saturating_add(stp_off.unsigned_abs());
                if let Some(off) = state.fp_lr_off_from_sp.as_mut() {
                    *off = off.saturating_add(stp_off.abs());
                }
            }
            Insn::MovReg {
                sf: true,
                rd: 29,
                rm: 31,
            }
            | Insn::AddImm {
                sf: true,
                rd: 29,
                rn: 31,
                ..
            } => {
                state.fp_set = true;
                break;
            }
            _ => {}
        }
        cur = cur.saturating_add(4);
    }
    Some(state)
}

fn try_frame_prologue(
    func_start: u64,
    pc: u64,
    target: TargetDescription,
    registers: &RegisterFile,
    clobbered: &[DwarfRegister],
    memory: &mut dyn MemoryReader,
    read_insn: &impl Fn(u64) -> Option<u32>,
) -> Option<CompactUnwindResult> {
    let sp = registers.get(aarch64::SP)?;
    // Prologue: within first 16 instructions, simulate SP/FP setup up to `pc`.
    let offset = pc.saturating_sub(func_start);
    if offset == 0 || offset > 64 {
        return None;
    }
    let state = scan_frame_prologue(func_start, pc, read_insn)?;
    if state.fp_set {
        return None;
    }

    let Some(cfa) = sp.checked_add(state.sp_delta) else {
        return Some(CompactUnwindResult::Error(
            UnwindTermination::InvalidCaller {
                description: "compact unwind prologue CFA overflow".into(),
            },
        ));
    };
    let mut caller = registers.clone();
    for &reg in clobbered {
        caller.remove(reg);
    }
    if let Some(off) = state.fp_lr_off_from_sp
        && let Some(slot) = sp.checked_add_signed(off)
        && let Some(saved_fp) = memory.read_u64(VirtualAddress::new(slot))
        && let Some(saved_lr) = memory.read_u64(VirtualAddress::new(slot.wrapping_add(8)))
    {
        caller.set(aarch64::FP, saved_fp);
        caller.set(aarch64::SP, cfa);
        caller.set(aarch64::PC, strip_code_address(target, saved_lr));
        return Some(CompactUnwindResult::Unwound(Box::new(UnwindStep {
            registers: caller,
            cfa: VirtualAddress::new(cfa),
            signal_frame: false,
        })));
    }
    let Some(lr) = registers.get(aarch64::LR) else {
        return Some(CompactUnwindResult::Error(
            UnwindTermination::RegisterUnavailable {
                register: "lr".into(),
            },
        ));
    };
    caller.set(aarch64::SP, cfa);
    caller.set(aarch64::PC, strip_code_address(target, lr));
    Some(CompactUnwindResult::Unwound(Box::new(UnwindStep {
        registers: caller,
        cfa: VirtualAddress::new(cfa),
        signal_frame: false,
    })))
}

fn unwind_entry_like(
    sp: u64,
    target: TargetDescription,
    registers: &RegisterFile,
    clobbered: &[DwarfRegister],
) -> CompactUnwindResult {
    let Some(lr) = registers.get(aarch64::LR) else {
        return CompactUnwindResult::Error(UnwindTermination::RegisterUnavailable {
            register: "lr".into(),
        });
    };
    let mut caller = registers.clone();
    for &reg in clobbered {
        caller.remove(reg);
    }
    caller.set(aarch64::SP, sp);
    caller.set(aarch64::PC, strip_code_address(target, lr));
    CompactUnwindResult::Unwound(Box::new(UnwindStep {
        registers: caller,
        cfa: VirtualAddress::new(sp),
        signal_frame: false,
    }))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    <[u8; 4]>::try_from(slice).ok().map(u32::from_le_bytes)
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    <[u8; 2]>::try_from(slice).ok().map(u16::from_le_bytes)
}

/// Fuzz entrypoint exercising `__unwind_info` header/index parsing, range
/// enumeration, LSDA lookup, and `AArch64` compact unwinding on arbitrary bytes.
pub(crate) fn fuzz_compact_unwind(data: &[u8]) {
    struct EmptyMem;
    impl MemoryReader for EmptyMem {
        fn read_u64(&mut self, _: VirtualAddress) -> Option<u64> {
            None
        }
    }

    let ranges = function_ranges(data, 0x1_0000_0000);
    let regs = RegisterFile::new([
        (aarch64::SP, 0x1_6f00_0000),
        (aarch64::FP, 0x1_6f00_0020),
        (aarch64::LR, 0x1_0000_1234),
    ]);
    let mut mem = EmptyMem;
    for range in ranges.iter().take(16) {
        let _ = lookup(data, 0x1_0000_0000, range.start);
        let _ = lookup_lsda(data, 0x1_0000_0000, range.start);
        let _ = unwind_arm64(
            data,
            0x1_0000_0000,
            range.start,
            TargetDescription::AARCH64_MACOS,
            &regs,
            &aarch64::CALL_CLOBBERED_REGISTERS,
            &mut mem,
            |_| None,
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    struct MapMemory(BTreeMap<u64, u64>);
    impl MemoryReader for MapMemory {
        fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
            self.0.get(&address.get()).copied()
        }
    }

    fn build_regular_unwind_info(entries: &[(u32, u32)], end_off: u32) -> Vec<u8> {
        // Header (28 bytes) + 2 first-level index entries (24 bytes) = 52 bytes
        let index_off = 28_u32;
        let page_off = 52_u32;
        let mut out = Vec::new();
        out.extend_from_slice(&UNWIND_SECTION_VERSION.to_le_bytes());
        out.extend_from_slice(&index_off.to_le_bytes()); // common_off
        out.extend_from_slice(&0_u32.to_le_bytes()); // common_count
        out.extend_from_slice(&index_off.to_le_bytes()); // personality_off
        out.extend_from_slice(&0_u32.to_le_bytes()); // personality_count
        out.extend_from_slice(&index_off.to_le_bytes()); // index_off
        out.extend_from_slice(&2_u32.to_le_bytes()); // index_count

        let first_func = entries.first().map_or(0, |&(f, _)| f);
        // Entry 0
        out.extend_from_slice(&first_func.to_le_bytes());
        out.extend_from_slice(&page_off.to_le_bytes());
        out.extend_from_slice(&page_off.to_le_bytes());
        // Sentinel entry 1
        out.extend_from_slice(&end_off.to_le_bytes());
        out.extend_from_slice(&0_u32.to_le_bytes());
        out.extend_from_slice(&page_off.to_le_bytes());

        // Second-level regular page header (8 bytes)
        out.extend_from_slice(&UNWIND_SECOND_LEVEL_REGULAR.to_le_bytes());
        out.extend_from_slice(&8_u16.to_le_bytes());
        out.extend_from_slice(&u16::try_from(entries.len()).unwrap().to_le_bytes());
        for &(func_off, encoding) in entries {
            out.extend_from_slice(&func_off.to_le_bytes());
            out.extend_from_slice(&encoding.to_le_bytes());
        }
        out
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "tests all four ARM64 compact-unwind modes and callee-saved register slots"
    )]
    fn decodes_all_four_arm64_modes_and_callee_saved_pairs() {
        let base = 0x1_0000_0000_u64;
        // 0x100: frameless stack=32 (2 * 16 -> 0x0200_2000)
        // 0x140: dwarf fallback offset 0x48 (0x0300_0048)
        // 0x180: frame with X19_X20 | X21_X22 | D8_D9 (0x0400_0103)
        // 0x200: frame_pac (0x0500_0000)
        // 0x240: none (0x0000_0000)
        let info = build_regular_unwind_info(
            &[
                (0x100, UNWIND_ARM64_MODE_FRAMELESS | (2 << 12)),
                (0x140, UNWIND_ARM64_MODE_DWARF | 0x48),
                (0x180, UNWIND_ARM64_MODE_FRAME | 0x103),
                (0x200, UNWIND_ARM64_MODE_FRAME_PAC),
                (0x240, UNWIND_ARM64_MODE_NONE),
            ],
            0x280,
        );

        let mut mem = MapMemory(BTreeMap::new());
        let fp = 0x1_6f00_1000_u64;
        // Frame layout for 0x0400_0103:
        // [fp] = caller_fp, [fp+8] = PAC-signed caller_lr
        // [fp-8] = x19, [fp-16] = x20, [fp-24] = x21, [fp-32] = x22, [fp-40] = d8, [fp-48] = d9
        mem.0.insert(fp, 0x1_6f00_2000);
        mem.0.insert(fp + 8, 0x00ab_0001_0000_9999);
        mem.0.insert(fp - 8, 0x1119);
        mem.0.insert(fp - 16, 0x1120);
        mem.0.insert(fp - 24, 0x1121);
        mem.0.insert(fp - 32, 0x1122);
        mem.0.insert(fp - 40, 0xdd08);
        mem.0.insert(fp - 48, 0xdd09);

        let regs = RegisterFile::new([
            (aarch64::SP, fp - 0x30),
            (aarch64::FP, fp),
            (aarch64::LR, 0x00cd_0001_0000_7777),
            (aarch64::X0, 0xdead),
        ]);

        // Mode 2: FRAMELESS (mid-body)
        let CompactUnwindResult::Unwound(step) = unwind_arm64(
            &info,
            base,
            ImageAddress::new(base + 0x110),
            TargetDescription::AARCH64_MACOS,
            &regs,
            &aarch64::CALL_CLOBBERED_REGISTERS,
            &mut mem,
            |_| None,
        ) else {
            panic!("expected frameless unwind");
        };
        assert_eq!(step.cfa.get(), (fp - 0x30) + 32);
        assert_eq!(step.registers.get(aarch64::PC), Some(0x1_0000_7777));
        assert_eq!(step.registers.get(aarch64::X0), None);

        // Mode 3: DWARF fallback
        let CompactUnwindResult::UseDwarf { eh_frame_offset } = unwind_arm64(
            &info,
            base,
            ImageAddress::new(base + 0x150),
            TargetDescription::AARCH64_MACOS,
            &regs,
            &aarch64::CALL_CLOBBERED_REGISTERS,
            &mut mem,
            |_| None,
        ) else {
            panic!("expected DWARF fallback");
        };
        assert_eq!(eh_frame_offset, 0x48);

        // Mode 4: FRAME with X19_X20 | X21_X22 | D8_D9 + PAC stripping
        let CompactUnwindResult::Unwound(step) = unwind_arm64(
            &info,
            base,
            ImageAddress::new(base + 0x190),
            TargetDescription::AARCH64_MACOS,
            &regs,
            &aarch64::CALL_CLOBBERED_REGISTERS,
            &mut mem,
            |_| None,
        ) else {
            panic!("expected frame unwind");
        };
        assert_eq!(step.cfa.get(), fp + 16);
        assert_eq!(step.registers.get(aarch64::FP), Some(0x1_6f00_2000));
        assert_eq!(step.registers.get(aarch64::PC), Some(0x1_0000_9999));
        assert_eq!(step.registers.get(aarch64::X19), Some(0x1119));
        assert_eq!(step.registers.get(aarch64::X20), Some(0x1120));
        assert_eq!(step.registers.get(DwarfRegister::new(21)), Some(0x1121));
        assert_eq!(step.registers.get(DwarfRegister::new(22)), Some(0x1122));
        assert_eq!(step.registers.get(DwarfRegister::new(72)), Some(0xdd08));
        assert_eq!(step.registers.get(DwarfRegister::new(73)), Some(0xdd09));

        // Mode 5: FRAME_PAC
        let CompactUnwindResult::Unwound(step) = unwind_arm64(
            &info,
            base,
            ImageAddress::new(base + 0x210),
            TargetDescription::AARCH64_MACOS,
            &regs,
            &aarch64::CALL_CLOBBERED_REGISTERS,
            &mut mem,
            |_| None,
        ) else {
            panic!("expected frame_pac unwind");
        };
        assert_eq!(step.registers.get(aarch64::PC), Some(0x1_0000_9999));

        // Mode 0: NONE
        assert!(matches!(
            unwind_arm64(
                &info,
                base,
                ImageAddress::new(base + 0x250),
                TargetDescription::AARCH64_MACOS,
                &regs,
                &aarch64::CALL_CLOBBERED_REGISTERS,
                &mut mem,
                |_| None,
            ),
            CompactUnwindResult::NoEntry
        ));
    }

    #[test]
    #[expect(
        clippy::similar_names,
        reason = "caller_sp and caller_fp are distinct register names"
    )]
    fn adjusts_frame_unwind_across_prologue_body_and_epilogue_instructions() {
        let base = 0x1_0000_0000_u64;
        let func = base + 0x100;
        let info = build_regular_unwind_info(&[(0x100, UNWIND_ARM64_MODE_FRAME)], 0x140);

        // Synthetic arm64 function:
        // +0x00: stp x29, x30, [sp, #-16]!   (0xa9bf_7bfd)
        // +0x04: mov x29, sp                 (0x9100_03fd)
        // +0x08: nop                         (0xd503_201f)
        // +0x0c: ldp x29, x30, [sp], #16     (0xa8c1_7bfd)
        // +0x10: ret                         (0xd65f_03c0)
        let code: [u32; 5] = [
            0xa9bf_7bfd,
            0x9100_03fd,
            0xd503_201f,
            0xa8c1_7bfd,
            0xd65f_03c0,
        ];
        let read_insn = |addr: u64| -> Option<u32> {
            let idx = usize::try_from(addr.checked_sub(func)? / 4).ok()?;
            code.get(idx).copied()
        };

        let caller_sp = 0x1_6f00_2000_u64;
        let caller_fp = 0x1_6f00_2040_u64;
        let caller_pc = 0x1_0000_5555_u64;
        let mut mem = MapMemory(BTreeMap::new());
        mem.0.insert(caller_sp - 16, caller_fp);
        mem.0.insert(caller_sp - 8, caller_pc);

        // 1. At +0x00 (entry, before stp): sp == caller_sp, fp == caller_fp, lr == caller_pc
        let regs_entry = RegisterFile::new([
            (aarch64::SP, caller_sp),
            (aarch64::FP, caller_fp),
            (aarch64::LR, caller_pc),
        ]);
        let CompactUnwindResult::Unwound(s0) = unwind_arm64(
            &info,
            base,
            ImageAddress::new(func),
            TargetDescription::AARCH64_MACOS,
            &regs_entry,
            &aarch64::CALL_CLOBBERED_REGISTERS,
            &mut mem,
            read_insn,
        ) else {
            panic!("entry unwind");
        };
        assert_eq!(s0.cfa.get(), caller_sp);
        assert_eq!(s0.registers.get(aarch64::FP), Some(caller_fp));
        assert_eq!(s0.registers.get(aarch64::PC), Some(caller_pc));

        // 2. At +0x04 (after stp, before mov x29, sp): sp == caller_sp - 16, fp still caller_fp
        let regs_after_stp = RegisterFile::new([
            (aarch64::SP, caller_sp - 16),
            (aarch64::FP, caller_fp),
            (aarch64::LR, caller_pc),
        ]);
        let CompactUnwindResult::Unwound(s1) = unwind_arm64(
            &info,
            base,
            ImageAddress::new(func + 4),
            TargetDescription::AARCH64_MACOS,
            &regs_after_stp,
            &aarch64::CALL_CLOBBERED_REGISTERS,
            &mut mem,
            read_insn,
        ) else {
            panic!("after-stp unwind");
        };
        assert_eq!(s1.cfa.get(), caller_sp);
        assert_eq!(s1.registers.get(aarch64::FP), Some(caller_fp));
        assert_eq!(s1.registers.get(aarch64::PC), Some(caller_pc));

        // 3. At +0x08 (body, after mov x29, sp): fp == caller_sp - 16
        let regs_body = RegisterFile::new([
            (aarch64::SP, caller_sp - 16),
            (aarch64::FP, caller_sp - 16),
            (aarch64::LR, 0xdead_beef),
        ]);
        let CompactUnwindResult::Unwound(s2) = unwind_arm64(
            &info,
            base,
            ImageAddress::new(func + 8),
            TargetDescription::AARCH64_MACOS,
            &regs_body,
            &aarch64::CALL_CLOBBERED_REGISTERS,
            &mut mem,
            read_insn,
        ) else {
            panic!("body unwind");
        };
        assert_eq!(s2.cfa.get(), caller_sp);
        assert_eq!(s2.registers.get(aarch64::FP), Some(caller_fp));
        assert_eq!(s2.registers.get(aarch64::PC), Some(caller_pc));

        // 4. At +0x10 (epilogue `ret`, after ldp): sp == caller_sp, fp == caller_fp, lr == caller_pc
        let CompactUnwindResult::Unwound(s3) = unwind_arm64(
            &info,
            base,
            ImageAddress::new(func + 16),
            TargetDescription::AARCH64_MACOS,
            &regs_entry,
            &aarch64::CALL_CLOBBERED_REGISTERS,
            &mut mem,
            read_insn,
        ) else {
            panic!("epilogue unwind");
        };
        assert_eq!(s3.cfa.get(), caller_sp);
        assert_eq!(s3.registers.get(aarch64::FP), Some(caller_fp));
        assert_eq!(s3.registers.get(aarch64::PC), Some(caller_pc));
    }

    #[test]
    fn fuzz_compact_unwind_handles_arbitrary_inputs() {
        fuzz_compact_unwind(&[]);
        fuzz_compact_unwind(&[1, 0, 0, 0, 0, 0, 0, 0]);
        fuzz_compact_unwind(&[0xff; 128]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn real_clang_arm64_macho_seals_and_unwinds_via_compact_unwind() {
        let dir = std::env::temp_dir().join(format!(
            "microscope-compact-unwind-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("mkdir");
        let src = dir.join("compact_test.c");
        let bin = dir.join("compact_test");
        std::fs::write(
            &src,
            r#"
__attribute__((noinline))
long leaf_fn(long a, long b) {
    return a * 3 + b;
}

__attribute__((noinline))
long frame_fn(long a, long b) {
    register long r19 __asm__("x19") = a + 7;
    __asm__ volatile("" : "+r"(r19));
    return leaf_fn(r19, b) + r19;
}

int main(void) {
    return (int)frame_fn(4, 5);
}
"#,
        )
        .expect("write source");

        let status = std::process::Command::new("clang")
            .args(["-O2", "-momit-leaf-frame-pointer"])
            .arg(&src)
            .arg("-o")
            .arg(&bin)
            .status()
            .expect("run clang");
        assert!(status.success(), "clang failed");

        let bytes = std::fs::read(&bin).expect("read binary");
        let info = crate::debug_info::load_bytes(&bin, &bytes).expect("load Mach-O");
        let view = crate::image::unwind::UnwindView::new(info.image.tables());
        assert!(
            !view.compact_unwind().is_empty(),
            "Mach-O binary must seal __unwind_info into TableKind::CompactUnwind"
        );

        let frame_sym = info
            .image
            .symbols()
            .find(|sym| sym.name() == "frame_fn")
            .expect("frame_fn symbol");
        let leaf_sym = info
            .image
            .symbols()
            .find(|sym| sym.name() == "leaf_fn")
            .expect("leaf_fn symbol");

        // Unwind leaf_fn (frameless): caller PC comes from LR (with PAC bits stripped).
        let leaf_pc = ImageAddress::new(leaf_sym.address().get() + 4);
        let caller_sp = 0x1_6f00_4000_u64;
        let caller_lr = 0x0000_0001_0000_3f00_u64;
        let leaf_regs = RegisterFile::new([
            (aarch64::SP, caller_sp),
            (aarch64::LR, caller_lr | (0xab_u64 << 48)),
        ]);
        let mut empty_mem = MapMemory(BTreeMap::new());
        let leaf_step = info
            .unwind
            .unwind(leaf_pc, &leaf_regs, &mut empty_mem)
            .expect("unwind frameless leaf_fn");
        assert_eq!(leaf_step.registers.get(aarch64::PC), Some(caller_lr));
        assert_eq!(leaf_step.cfa.get(), caller_sp);

        // Unwind frame_fn at +4 (mid-prologue, before x29 is established): must use static
        // `read_insn` rather than dereferencing unestablished x29!
        let caller_fp = 0x1_6f00_5000_u64;
        let mid_prologue_regs = RegisterFile::new([
            (aarch64::SP, caller_sp - 32),
            (aarch64::FP, caller_fp),
            (aarch64::LR, caller_lr),
        ]);
        let mid_step = info
            .unwind
            .unwind(
                ImageAddress::new(frame_sym.address().get() + 4),
                &mid_prologue_regs,
                &mut empty_mem,
            )
            .expect("unwind frame_fn mid-prologue via LazyProved read_insn");
        assert_eq!(mid_step.registers.get(aarch64::FP), Some(caller_fp));
        assert_eq!(mid_step.registers.get(aarch64::PC), Some(caller_lr));
        assert_eq!(mid_step.cfa.get(), caller_sp);

        // Unwind frame_fn in its body: frame_pointer_rule must report Kept!
        let frame_body = ImageAddress::new(frame_sym.address().get() + 16);
        assert_eq!(
            info.unwind.frame_pointer_rule(frame_body),
            crate::unwind::FramePointerRule::Kept
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
