//! On-demand `x86_64` static stack-frame proving for large stripped binaries
//! without `.eh_frame` / `.debug_frame`.
//!
//! Avoids disassembling hundreds of megabytes of `.text` eagerly during
//! profiling; instead, when unwinding or symbolizing a PC that has no DWARF
//! CFI or eager proved frame, reads a bounded window around the PC from disk
//! (or from the already-loaded object) and proves only the containing function.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::sync::Mutex;

use object::{Object as _, ObjectSection as _, ReadRef};

use super::super::x86_64::frames::{self, CodeFrame};
use crate::image::unwind::{FdeLookup, UnwindView};
use microscope_core::{AddressRange, ImageAddress};

/// Undescribed `.text` threshold above which profiling defers static frame
/// proving to on-demand per-PC analysis.
pub(super) const DEFER_UNDESCRIBED_BYTES: u64 = 1024 * 1024;

const WINDOW_BACK: u64 = 64 * 1024;
const WINDOW_FWD: u64 = 64 * 1024;
const MAX_CACHED_FUNCTIONS: usize = 4096;
const MAX_MISSED_PCS: usize = 4096;

type ProvedWindow = (u64, u64, Vec<(AddressRange<ImageAddress>, u32)>);

#[derive(Debug, Clone, Copy)]
struct TextSection {
    vaddr: u64,
    file_offset: u64,
    size: u64,
}

struct CachedFunction {
    end: u64,
    frames: Vec<(AddressRange<ImageAddress>, u32)>,
}

#[derive(Default)]
struct LazyProvedCache {
    functions: BTreeMap<u64, CachedFunction>,
    missed: BTreeSet<u64>,
}

pub(super) struct LazyProved {
    file: File,
    sections: Vec<TextSection>,
    symbol_starts: Vec<u64>,
    cache: Mutex<LazyProvedCache>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "bridges lazy Mach-O/ELF file opening, compact-unwind tables, and live memory reader"
)]
pub(super) fn try_compact_unwind(
    slot: &std::sync::OnceLock<Option<LazyProved>>,
    path: &Path,
    tables: &crate::image::Image,
    view: UnwindView<'_>,
    address: ImageAddress,
    registers: &crate::unwind::RegisterFile,
    clobbered: &[crate::unwind::DwarfRegister],
    memory: &mut dyn crate::unwind::MemoryReader,
) -> Option<std::result::Result<crate::unwind::UnwindStep, microscope_core::UnwindTermination>> {
    let target = tables.target();
    if target.architecture != microscope_core::Architecture::Aarch64
        || target.os != microscope_core::TargetOs::Macos
        || view.compact_unwind().is_empty()
    {
        return None;
    }
    match crate::unwind::compact::unwind_arm64(
        view.compact_unwind(),
        view.text_base().unwrap_or(0),
        address,
        target,
        registers,
        clobbered,
        memory,
        |pc| read_code_u32(slot, path, tables, ImageAddress::new(pc)),
    ) {
        crate::unwind::compact::CompactUnwindResult::Unwound(step) => Some(Ok(*step)),
        crate::unwind::compact::CompactUnwindResult::Error(err) => Some(Err(err)),
        crate::unwind::compact::CompactUnwindResult::UseDwarf { .. }
        | crate::unwind::compact::CompactUnwindResult::NoEntry => None,
    }
}

pub(super) fn read_code_u32(
    slot: &std::sync::OnceLock<Option<LazyProved>>,
    path: &Path,
    tables: &crate::image::Image,
    address: ImageAddress,
) -> Option<u32> {
    slot.get_or_init(|| LazyProved::open(path, tables))
        .as_ref()?
        .read_u32(address)
}

/// Returns true when the ELF has more than [`DEFER_UNDESCRIBED_BYTES`] of
/// `.text` not covered by `.eh_frame` / `.debug_frame`.
pub(super) fn should_defer_undescribed(
    object: &object::File<'_>,
    unwind: &crate::image::unwind::Unwind,
) -> bool {
    let total_text: u64 = object
        .sections()
        .filter(|section| section.kind() == object::SectionKind::Text)
        .map(|section| section.size())
        .fold(0, u64::saturating_add);
    if total_text <= DEFER_UNDESCRIBED_BYTES {
        return false;
    }
    let described: u64 = [&unwind.eh_frame_index, &unwind.debug_frame_index]
        .iter()
        .flat_map(|index| index.entries.iter())
        .map(|entry| entry.end.get().saturating_sub(entry.start.get()))
        .fold(0, u64::saturating_add);
    total_text.saturating_sub(described) > DEFER_UNDESCRIBED_BYTES
}

impl LazyProved {
    /// Opens `path` and parses only its executable section headers (supporting
    /// ELF, thin Mach-O, and universal Mach-O slices) so individual functions or
    /// instructions can be read on demand via `pread`.
    pub(super) fn open(path: &Path, tables: &crate::image::Image) -> Option<Self> {
        let file = File::open(path).ok()?;
        let file_len = file.metadata().ok()?.len();
        let cache = object::read::ReadCache::new(&file);
        let head = ReadRef::read_bytes_at(&cache, 0, file_len.min(4)).ok()?;
        let (slice_offset, slice_len) = if crate::debug_info::macho::is_macho_magic(head) {
            crate::debug_info::macho::extract_macho_slice_range(&cache, file_len).ok()?
        } else {
            (0, file_len)
        };
        let slice = crate::debug_info::macho::SliceRef::new(&cache, slice_offset, slice_len);
        let object = object::File::parse(slice).ok()?;
        let sections: Vec<TextSection> = object
            .sections()
            .filter(|section| section.kind() == object::SectionKind::Text)
            .filter_map(|section| {
                let (rel_offset, size) = section.file_range()?;
                let file_offset = slice_offset.checked_add(rel_offset)?;
                (size > 0).then_some(TextSection {
                    vaddr: section.address(),
                    file_offset,
                    size,
                })
            })
            .collect();
        if sections.is_empty() {
            return None;
        }
        let mut symbol_starts: Vec<u64> = crate::image::symbols::SymbolView::new(tables)
            .all()
            .filter(|sym| sym.kind() == microscope_core::SymbolKind::Function)
            .map(|sym| sym.address().get())
            .collect();
        symbol_starts.sort_unstable();
        symbol_starts.dedup();
        drop(object);
        drop(cache);
        Some(Self {
            file,
            sections,
            symbol_starts,
            cache: Mutex::default(),
        })
    }

    pub(super) fn read_u32(&self, address: ImageAddress) -> Option<u32> {
        let mut word = [0_u8; 4];
        self.read_bytes(address, &mut word)
            .then(|| u32::from_le_bytes(word))
    }

    pub(super) fn read_bytes(&self, address: ImageAddress, buf: &mut [u8]) -> bool {
        let addr = address.get();
        let Some(end) = addr.checked_add(buf.len() as u64) else {
            return false;
        };
        let Some(section) = self
            .sections
            .iter()
            .find(|sec| addr >= sec.vaddr && end <= sec.vaddr.saturating_add(sec.size))
        else {
            return false;
        };
        let Some(file_offset) = section
            .file_offset
            .checked_add(addr.saturating_sub(section.vaddr))
        else {
            return false;
        };
        read_exact_at(&self.file, buf, file_offset).is_ok()
    }

    pub(super) fn frame(&self, view: UnwindView<'_>, address: ImageAddress) -> Option<CodeFrame> {
        self.prove(view, address).map(|(_, frame)| frame)
    }

    pub(super) fn prove(
        &self,
        view: UnwindView<'_>,
        address: ImageAddress,
    ) -> Option<(u64, CodeFrame)> {
        let addr = address.get();
        {
            let guard = self
                .cache
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((&start, func)) = guard.functions.range(..=addr).next_back()
                && addr < func.end
            {
                return lookup_frame(&func.frames, address).map(|frame| (start, frame));
            }
            if guard.missed.contains(&addr) {
                return None;
            }
        }

        let section = self
            .sections
            .iter()
            .find(|sec| addr >= sec.vaddr && addr - sec.vaddr < sec.size)?;
        let sec_end = section.vaddr.saturating_add(section.size);
        let win_start = addr.saturating_sub(WINDOW_BACK).max(section.vaddr);
        let win_end = addr.saturating_add(WINDOW_FWD).min(sec_end);
        let win_len = usize::try_from(win_end.saturating_sub(win_start)).ok()?;
        let file_offset = section
            .file_offset
            .checked_add(win_start.checked_sub(section.vaddr)?)?;

        let mut buf = vec![0u8; win_len];
        read_exact_at(&self.file, &mut buf, file_offset).ok()?;

        let proved = prove_window(
            &buf,
            win_start,
            addr,
            &self.symbol_starts,
            view.eh_frame_index(),
            view.debug_frame_index(),
        );

        let mut guard = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some((func_start, func_end, proved_frames)) = proved else {
            if guard.missed.len() < MAX_MISSED_PCS {
                guard.missed.insert(addr);
            }
            return None;
        };
        let found = lookup_frame(&proved_frames, address);
        if guard.functions.len() < MAX_CACHED_FUNCTIONS {
            guard.functions.insert(
                func_start,
                CachedFunction {
                    end: func_end,
                    frames: proved_frames,
                },
            );
        }
        if found.is_none() && guard.missed.len() < MAX_MISSED_PCS {
            guard.missed.insert(addr);
        }
        drop(guard);
        found.map(|frame| (func_start, frame))
    }
}

/// Proves the single function containing `address` directly from a parsed ELF
/// object (in-memory or `pread`-backed) without reading the whole `.text` section.
pub(super) fn prove_function_start_in_object<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    eh_frame: FdeLookup<'_>,
    debug_frame: FdeLookup<'_>,
    address: ImageAddress,
) -> Option<u64> {
    let addr = address.get();
    let (section, sec_vaddr, sec_size) = object
        .sections()
        .filter(|section| section.kind() == object::SectionKind::Text)
        .find_map(|section| {
            let start = section.address();
            let size = section.size();
            (addr >= start && addr - start < size).then_some((section, start, size))
        })?;
    let sec_end = sec_vaddr.saturating_add(sec_size);
    let win_start = addr.saturating_sub(WINDOW_BACK).max(sec_vaddr);
    let win_end = addr.saturating_add(WINDOW_FWD).min(sec_end);
    let window = section
        .data_range(win_start, win_end.checked_sub(win_start)?)
        .ok()??;

    let (func_start, _, proved_frames) =
        prove_window(window, win_start, addr, &[], eh_frame, debug_frame)?;
    lookup_frame(&proved_frames, address).map(|_| func_start)
}

fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    while !buf.is_empty() {
        let n = file.read_at(buf, offset)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "unexpected EOF reading executable section",
            ));
        }
        let Some(rest) = buf.get_mut(n..) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "short read slice overflow",
            ));
        };
        buf = rest;
        offset = offset.saturating_add(n as u64);
    }
    Ok(())
}

fn lookup_frame(
    frames: &[(AddressRange<ImageAddress>, u32)],
    address: ImageAddress,
) -> Option<CodeFrame> {
    let idx = frames.partition_point(|(range, _)| range.start <= address);
    let (range, encoded) = frames.get(idx.checked_sub(1)?)?;
    (address < range.end)
        .then_some(*encoded)
        .and_then(CodeFrame::decode)
}

fn fde_starts_in_window(index: FdeLookup<'_>, lo: u64, hi: u64, out: &mut Vec<u64>) {
    let first = index
        .entries
        .partition_point(|entry| entry.start.get() < lo);
    for entry in index.entries.get(first..).into_iter().flatten() {
        let start = entry.start.get();
        if start >= hi {
            break;
        }
        out.push(start);
    }
}

fn prove_window(
    window: &[u8],
    win_start: u64,
    addr: u64,
    symbol_starts: &[u64],
    eh_frame: FdeLookup<'_>,
    debug_frame: FdeLookup<'_>,
) -> Option<ProvedWindow> {
    let win_end = win_start.saturating_add(window.len() as u64);
    let mut entries = frames::code_entries(window, win_start);

    let sym_lo = symbol_starts.partition_point(|&start| start < win_start);
    for &start in symbol_starts.get(sym_lo..).into_iter().flatten() {
        if start >= win_end {
            break;
        }
        entries.push(start);
    }

    let mut bounds = entries.clone();
    fde_starts_in_window(eh_frame, win_start, win_end, &mut bounds);
    fde_starts_in_window(debug_frame, win_start, win_end, &mut bounds);

    entries.sort_unstable();
    entries.dedup();
    bounds.sort_unstable();
    bounds.dedup();

    let entry_idx = entries
        .partition_point(|&start| start <= addr)
        .checked_sub(1)?;
    let func_start = *entries.get(entry_idx)?;
    let next_bound = bounds.partition_point(|&bound| bound <= func_start);
    let func_end = bounds
        .get(next_bound)
        .copied()
        .unwrap_or(win_end)
        .min(win_end);
    if addr >= func_end {
        return None;
    }

    let lo = usize::try_from(func_start.checked_sub(win_start)?).ok()?;
    let hi = usize::try_from(func_end.checked_sub(win_start)?).ok()?;
    let func_code = window.get(lo..hi)?;

    if let Some(proved) = frames::musl_clone(func_code, func_start) {
        return Some((func_start, func_end, proved));
    }

    let convention = func_code.starts_with(&frames::PROLOGUE);
    let mut proved = Vec::new();
    frames::runtime_frames(func_code, func_start, convention, &mut proved);
    Some((func_start, func_end, proved))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::debug_info::DebugFileSearch;
    use crate::debug_info::dwarf::{LoadLimits, load_unwind_info, target_description};

    #[test]
    fn lazy_proved_matches_eager_proved_on_nocfi_fixture() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs/profile-stacks-clang-o2-nocfi");
        let Ok(bytes) = std::fs::read(&path) else {
            return;
        };
        let object = object::File::parse(bytes.as_slice()).expect("parse ELF");
        let target = target_description(&object).expect("target");
        let eager = load_unwind_info(
            &object,
            None,
            target,
            Vec::new(),
            None,
            LoadLimits::default().most_decompressed,
            false,
            &[],
        )
        .expect("eager unwind");
        assert!(
            !eager.proved_frames.is_empty(),
            "nocfi fixture should have eager proved frames"
        );

        let full = crate::debug_info::load_module_bytes(
            &path,
            &bytes,
            microscope_core::ModuleImageId::new(0),
            &DebugFileSearch::default(),
        )
        .expect("load image");
        let lazy = LazyProved::open(&path, full.image.tables()).expect("open lazy proved");
        let view = UnwindView::new(full.image.tables());

        // Verify lazy proving finds the same function start and CodeFrame for
        // interior addresses of eager proved functions.
        let mut checked = 0usize;
        for &(range, encoded) in eager.proved_frames.iter().take(32) {
            let Some(expected_frame) = CodeFrame::decode(encoded) else {
                continue;
            };
            let Some((start, actual_frame)) = lazy.prove(view, range.start) else {
                continue;
            };
            assert_eq!(
                actual_frame, expected_frame,
                "mismatch at {:?} (func start {start:#x})",
                range.start
            );
            let obj_start = prove_function_start_in_object(
                &object,
                view.eh_frame_index(),
                view.debug_frame_index(),
                range.start,
            );
            assert_eq!(obj_start, Some(start));
            checked += 1;
        }
        assert!(checked > 0, "expected at least one verified proved frame");
    }
}
