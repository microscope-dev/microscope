//! ELF symbol, section, GOT/PLT, and thread-local storage extraction.
//!
//! Merges static `.symtab`, separate debug symbols, `.gnu_debugdata` (`xz`-compressed
//! mini debug info), and `.dynsym` (with GNU symbol versioning), and infers symbol
//! extents from unwind tables when `st_size` is absent.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::sync::Arc;

use object::read::elf::{Dyn as _, ElfFile, FileHeader, ProgramHeader as _, SectionHeader as _};
use object::{
    Object, ObjectSection, ObjectSegment, ObjectSymbol, ObjectSymbolTable, SectionFlags,
    SectionKind, SegmentFlags, SymbolFlags, SymbolSection, elf,
};

use crate::ThreadLocal;
use microscope_core::{
    AddressRange, EmbeddedSymbolTable, GotSlot, GotTarget, ImageAddress, SectionId, SectionInfo,
    SymbolBinding, SymbolExtent, SymbolExtentProvenance, SymbolId, SymbolInfo, SymbolKind,
    SymbolTableSources,
};

const EMBEDDED_TABLE_LIMIT: usize = 64 << 20;

pub struct SymbolTable {
    pub symbols: Vec<SymbolInfo>,
    pub got_slots: Vec<GotSlot>,
    pub sources: SymbolTableSources,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ImageSection<'data> {
    name: &'data [u8],
    start: u64,
    end: u64,
}

struct RawSymbol {
    kind: SymbolKind,
    binding: SymbolBinding,
    exported: bool,
    size: u64,

    code_section: Option<(u64, u64)>,

    storage_section: Option<(u64, u64)>,

    unversioned: bool,

    versions: Vec<(Box<[u8]>, bool)>,
}

/// Fast SIMD pre-check across `.strtab` and `.dynstr` for a runtime marker symbol.
///
/// Avoids hundreds of thousands of per-symbol `read_bytes_at_until` lookups on
/// `ReadCache`-backed ELF objects.
pub fn strtab_might_contain<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    needle: &[u8],
) -> bool {
    let mut saw_table = false;
    for name in [".strtab", ".dynstr"] {
        let Some(section) = object.section_by_name(name) else {
            continue;
        };
        saw_table = true;
        if let Ok(bytes) = section.data()
            && memchr::memmem::find(bytes, needle).is_some()
        {
            return true;
        }
    }
    !saw_table
}

#[must_use]
pub fn load_symbols(
    object: &object::File<'_>,
    debug_object: Option<&object::File<'_>>,
    unwind_functions: &[AddressRange<ImageAddress>],
) -> SymbolTable {
    load_symbols_ref(object, debug_object, unwind_functions)
}

fn load_symbols_ref<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    debug_object: Option<&object::File<'_>>,
    unwind_functions: &[AddressRange<ImageAddress>],
) -> SymbolTable {
    let sections = ImageSections {
        code: image_sections(object, SectionFilter::Code),
        storage: image_sections(object, SectionFilter::Storage),
    };

    let mut raw = BTreeMap::new();

    collect(object, object.symbols(), &sections, false, &mut raw);

    if let Some(debug_object) = debug_object {
        collect(
            debug_object,
            debug_object.symbols(),
            &sections,
            false,
            &mut raw,
        );
    }

    let embedded_table = object
        .section_by_name(".gnu_debugdata")
        .map_or(EmbeddedSymbolTable::Absent, |section| {
            collect_embedded(object, &section, &sections, &mut raw)
        });

    collect(object, object.dynamic_symbols(), &sections, true, &mut raw);
    collect_versions(object, &mut raw);
    let mut raw = distinguish_versions(raw);
    let got_slots = got_slots(object);
    collect_plt(object, &got_slots, &mut raw);
    for stub in crate::debug_info::macho::collect_stubs(object) {
        raw.entry((stub.name, stub.address)).or_insert(RawSymbol {
            kind: SymbolKind::Function,
            binding: SymbolBinding::Local,
            exported: false,
            size: stub.size,
            code_section: Some(stub.section_range),
            storage_section: None,
            unversioned: true,
            versions: Vec::new(),
        });
    }

    let extra_starts = crate::debug_info::macho::function_starts(object);
    let symbols = if extra_starts.is_empty() {
        normalize(raw, unwind_functions)
    } else {
        let mut code_starts: BTreeSet<u64> = raw
            .iter()
            .filter(|(_, symbol)| symbol.code_section.is_some())
            .map(|((_, address), _)| *address)
            .collect();
        code_starts.extend(extra_starts);
        normalize_with_code_starts(raw, &code_starts, unwind_functions)
    };

    SymbolTable {
        symbols,
        got_slots,
        sources: SymbolTableSources {
            static_table: object.symbol_table().is_some()
                || debug_object.is_some_and(|debug_object| debug_object.symbol_table().is_some()),
            dynamic_table: object.dynamic_symbol_table().is_some(),
            embedded_table,
            runtime_function_table: EmbeddedSymbolTable::Absent,
        },
    }
}

#[inline]
fn any_pc_in_range(pcs: &[ImageAddress], start: u64, end: u64) -> bool {
    if start >= end {
        return false;
    }
    let idx = pcs.partition_point(|pc| pc.get() < start);
    pcs.get(idx).is_some_and(|pc| pc.get() < end)
}

fn scan_function_starts<'d, R2: object::ReadRef<'d>>(
    source: &object::File<'d, R2>,
    symbols: object::SymbolIterator<'d, '_, R2>,
    code_sections: &[ImageSection<'_>],
    min_addr: u64,
    max_addr: u64,
    out: &mut Vec<ImageAddress>,
) {
    for symbol in symbols {
        let Some((kind, _, is_macho)) = classify_symbol(&symbol) else {
            continue;
        };
        if kind != SymbolKind::Function {
            continue;
        }
        let addr = symbol.address();
        if addr < min_addr || addr >= max_addr {
            continue;
        }
        let SymbolSection::Section(index) = symbol.section() else {
            continue;
        };
        let valid_extent = source
            .section_by_index(index)
            .ok()
            .and_then(|section| image_section(&section, SectionFilter::Code))
            .filter(|section| code_sections.contains(section))
            .is_some_and(|section| {
                addr >= section.start
                    && addr < section.end
                    && (symbol.size() == 0
                        || addr
                            .checked_add(symbol.size())
                            .is_some_and(|end| end <= section.end))
            });
        if !valid_extent {
            continue;
        }
        let Ok(raw_name) = symbol.name_bytes() else {
            continue;
        };
        if !normalize_symbol_name(raw_name, is_macho).is_empty() {
            out.push(ImageAddress::new(addr));
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "generic helper shared across object and separate debug_object symbol tables"
)]
fn scan_sized_and_zero_addrs<'d, R2: object::ReadRef<'d>>(
    source: &object::File<'d, R2>,
    symbols: object::SymbolIterator<'d, '_, R2>,
    sections: &ImageSections<'_>,
    pcs: &[ImageAddress],
    max_pc: ImageAddress,
    exported: bool,
    raw: &mut BTreeMap<(Box<[u8]>, u64), RawSymbol>,
    best_zero_addr: &mut [Option<u64>],
    all_zero_addrs: &mut BTreeSet<u64>,
) {
    for symbol in symbols {
        let Some((kind, binding, is_macho)) = classify_symbol(&symbol) else {
            continue;
        };
        if !matches!(
            kind,
            SymbolKind::Function | SymbolKind::IndirectFunction | SymbolKind::Unknown
        ) {
            continue;
        }
        let addr = symbol.address();
        let size = symbol.size();
        if size > 0 {
            let Some(end) = addr.checked_add(size) else {
                continue;
            };
            if !any_pc_in_range(pcs, addr, end) {
                continue;
            }
        } else if addr > max_pc.get() {
            continue;
        }

        let SymbolSection::Section(index) = symbol.section() else {
            continue;
        };
        let Some(code_section) = source
            .section_by_index(index)
            .ok()
            .and_then(|section| image_section(&section, SectionFilter::Code))
            .filter(|section| sections.code.contains(section))
            .map(|section| (section.start, section.end))
        else {
            continue;
        };
        if addr < code_section.0 || addr >= code_section.1 {
            continue;
        }
        if size == 0 {
            let lo = pcs.partition_point(|pc| pc.get() < addr);
            let hi = pcs.partition_point(|pc| pc.get() < code_section.1);
            if lo >= hi {
                continue;
            }
            let could_improve = best_zero_addr
                .get(lo..hi)
                .into_iter()
                .flatten()
                .any(|slot| slot.is_none_or(|prev| addr >= prev));
            if !could_improve {
                continue;
            }
            if kind == SymbolKind::Unknown {
                let Ok(raw_name) = symbol.name_bytes() else {
                    continue;
                };
                let name = normalize_symbol_name(raw_name, is_macho);
                if name.is_empty() || !entry_label(name) {
                    continue;
                }
            }
            let mut improved = false;
            for slot in best_zero_addr.get_mut(lo..hi).into_iter().flatten() {
                if slot.is_none_or(|prev| addr >= prev) {
                    *slot = Some(addr);
                    improved = true;
                }
            }
            if improved {
                all_zero_addrs.insert(addr);
            }
            continue;
        }

        let Ok(raw_name) = symbol.name_bytes() else {
            continue;
        };
        let name = normalize_symbol_name(raw_name, is_macho);
        if name.is_empty() || (kind == SymbolKind::Unknown && !entry_label(name)) {
            continue;
        }
        let symbol_exported = exported || (is_macho && binding == SymbolBinding::Global);
        let entry = raw
            .entry((Box::from(name), addr))
            .or_insert_with(|| RawSymbol {
                kind,
                binding,
                exported: symbol_exported,
                size,
                code_section: Some(code_section),
                storage_section: None,
                unversioned: false,
                versions: Vec::new(),
            });
        entry.exported |= symbol_exported;
        entry.unversioned |= !exported;
    }
}

/// Returns sorted, deduplicated ELF function start addresses within
/// `[min_addr, max_addr)` without allocating strings or sorting the full `.symtab`.
pub fn function_starts_in_range<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    debug_object: Option<&object::File<'_>>,
    min_addr: u64,
    max_addr: u64,
) -> Vec<ImageAddress> {
    if min_addr >= max_addr {
        return Vec::new();
    }
    if object.section_by_name(".gnu_debugdata").is_some() {
        let table = load_symbols_ref(object, debug_object, &[]);
        let mut starts: Vec<ImageAddress> = table
            .symbols
            .into_iter()
            .filter(|sym| {
                sym.kind == SymbolKind::Function
                    && sym.extent.is_some()
                    && sym.address.get() >= min_addr
                    && sym.address.get() < max_addr
            })
            .map(|sym| sym.address)
            .collect();
        starts.sort_unstable();
        starts.dedup();
        return starts;
    }

    let code_sections = image_sections(object, SectionFilter::Code);
    let overlaps_code = code_sections
        .iter()
        .any(|section| section.start < max_addr && min_addr < section.end);
    if !overlaps_code {
        return Vec::new();
    }

    let mut starts = Vec::new();
    for addr in crate::debug_info::macho::function_starts(object) {
        if addr >= min_addr && addr < max_addr {
            starts.push(ImageAddress::new(addr));
        }
    }
    scan_function_starts(
        object,
        object.symbols(),
        &code_sections,
        min_addr,
        max_addr,
        &mut starts,
    );
    if let Some(debug_object) = debug_object {
        scan_function_starts(
            debug_object,
            debug_object.symbols(),
            &code_sections,
            min_addr,
            max_addr,
            &mut starts,
        );
    }
    scan_function_starts(
        object,
        object.dynamic_symbols(),
        &code_sections,
        min_addr,
        max_addr,
        &mut starts,
    );

    let overlaps_plt = code_sections.iter().any(|section| {
        matches!(section.name, b".plt" | b".plt.sec" | b".plt.got")
            && section.start < max_addr
            && min_addr < section.end
    });
    if overlaps_plt {
        let mut plt_raw = BTreeMap::new();
        let slots = got_slots(object);
        collect_plt(object, &slots, &mut plt_raw);
        for ((_, addr), sym) in plt_raw {
            if addr >= min_addr && addr < max_addr && sym.code_section.is_some() {
                starts.push(ImageAddress::new(addr));
            }
        }
    }

    let overlaps_macho_stubs = code_sections.iter().any(|section| {
        matches!(section.name, b"__stubs" | b"__auth_stubs")
            && section.start < max_addr
            && min_addr < section.end
    });
    if overlaps_macho_stubs {
        for stub in crate::debug_info::macho::collect_stubs(object) {
            if stub.address >= min_addr && stub.address < max_addr {
                starts.push(ImageAddress::new(stub.address));
            }
        }
    }

    starts.sort_unstable();
    starts.dedup();
    starts
}

/// Loads only the ELF code symbols capable of covering `pcs` (sorted, deduplicated),
/// invoking `load_unwind` lazily only if a zero-size code symbol survives.
#[expect(
    clippy::too_many_lines,
    reason = "targeted zero-allocation ELF symbol filter preserving full load_symbols tie-breaking and versioning"
)]
pub fn load_symbols_for_pcs<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    debug_object: Option<&object::File<'_>>,
    pcs: &[ImageAddress],
    load_unwind: impl FnOnce() -> Vec<AddressRange<ImageAddress>>,
) -> Vec<SymbolInfo> {
    let Some(&max_pc) = pcs.last() else {
        return Vec::new();
    };
    if object.section_by_name(".gnu_debugdata").is_some() {
        let unwind_ranges = load_unwind();
        return load_symbols_ref(object, debug_object, &unwind_ranges).symbols;
    }

    let sections = ImageSections {
        code: image_sections(object, SectionFilter::Code),
        storage: Vec::new(),
    };
    let overlaps_code = sections
        .code
        .iter()
        .any(|section| any_pc_in_range(pcs, section.start, section.end));
    if !overlaps_code {
        return Vec::new();
    }

    let mut raw: BTreeMap<(Box<[u8]>, u64), RawSymbol> = BTreeMap::new();
    // Track closest preceding zero-size code symbol address per PC index.
    let mut best_zero_addr: Vec<Option<u64>> = vec![None; pcs.len()];
    let mut all_zero_addrs: BTreeSet<u64> = BTreeSet::new();

    scan_sized_and_zero_addrs(
        object,
        object.symbols(),
        &sections,
        pcs,
        max_pc,
        false,
        &mut raw,
        &mut best_zero_addr,
        &mut all_zero_addrs,
    );
    if let Some(debug_object) = debug_object {
        scan_sized_and_zero_addrs(
            debug_object,
            debug_object.symbols(),
            &sections,
            pcs,
            max_pc,
            false,
            &mut raw,
            &mut best_zero_addr,
            &mut all_zero_addrs,
        );
    }
    scan_sized_and_zero_addrs(
        object,
        object.dynamic_symbols(),
        &sections,
        pcs,
        max_pc,
        true,
        &mut raw,
        &mut best_zero_addr,
        &mut all_zero_addrs,
    );

    let mut has_declared = vec![false; pcs.len()];
    for ((_, addr), sym) in &raw {
        if sym.size > 0
            && let Some((sec_start, sec_end)) = sym.code_section
            && *addr >= sec_start
            && let Some(end) = addr.checked_add(sym.size)
            && end <= sec_end
        {
            let lo = pcs.partition_point(|pc| pc.get() < *addr);
            let hi = pcs.partition_point(|pc| pc.get() < end);
            for slot in has_declared.get_mut(lo..hi).into_iter().flatten() {
                *slot = true;
            }
        }
    }

    // Only consider zero-size symbols for PCs lacking a sized (Declared) ELF symbol,
    // since Declared always outranks Inferred in symbol resolution.
    let surviving_zero_addrs: BTreeSet<u64> = best_zero_addr
        .into_iter()
        .zip(&has_declared)
        .filter_map(|(addr, &declared)| (!declared).then_some(addr).flatten())
        .collect();
    let mut code_starts: BTreeSet<u64> = BTreeSet::new();
    let mut unwind_ranges = Vec::new();
    if !surviving_zero_addrs.is_empty() {
        // Collect every code symbol start to bound zero-size extents accurately,
        // and materialize only the surviving zero-size symbols themselves.
        fn collect_zero_and_starts<'d, R2: object::ReadRef<'d>>(
            source: &object::File<'d, R2>,
            symbols: object::SymbolIterator<'d, '_, R2>,
            sections: &ImageSections<'_>,
            surviving_zero_addrs: &BTreeSet<u64>,
            exported: bool,
            code_starts: &mut BTreeSet<u64>,
            raw: &mut BTreeMap<(Box<[u8]>, u64), RawSymbol>,
        ) {
            for symbol in symbols {
                let Some((kind, binding, is_macho)) = classify_symbol(&symbol) else {
                    continue;
                };
                if !matches!(
                    kind,
                    SymbolKind::Function | SymbolKind::IndirectFunction | SymbolKind::Unknown
                ) {
                    continue;
                }
                let SymbolSection::Section(index) = symbol.section() else {
                    continue;
                };
                let Some(code_section) = source
                    .section_by_index(index)
                    .ok()
                    .and_then(|section| image_section(&section, SectionFilter::Code))
                    .filter(|section| sections.code.contains(section))
                    .map(|section| (section.start, section.end))
                else {
                    continue;
                };
                let addr = symbol.address();
                if kind == SymbolKind::Unknown {
                    let Ok(raw_name) = symbol.name_bytes() else {
                        continue;
                    };
                    let name = normalize_symbol_name(raw_name, is_macho);
                    if name.is_empty() || !entry_label(name) {
                        continue;
                    }
                }
                code_starts.insert(addr);
                if symbol.size() == 0 && surviving_zero_addrs.contains(&addr) {
                    let Ok(raw_name) = symbol.name_bytes() else {
                        continue;
                    };
                    let name = normalize_symbol_name(raw_name, is_macho);
                    if name.is_empty() {
                        continue;
                    }
                    let symbol_exported =
                        exported || (is_macho && binding == SymbolBinding::Global);
                    let entry = raw
                        .entry((Box::from(name), addr))
                        .or_insert_with(|| RawSymbol {
                            kind,
                            binding,
                            exported: symbol_exported,
                            size: 0,
                            code_section: Some(code_section),
                            storage_section: None,
                            unversioned: false,
                            versions: Vec::new(),
                        });
                    entry.exported |= symbol_exported;
                    entry.unversioned |= !exported;
                }
            }
        }
        collect_zero_and_starts(
            object,
            object.symbols(),
            &sections,
            &surviving_zero_addrs,
            false,
            &mut code_starts,
            &mut raw,
        );
        if let Some(debug_object) = debug_object {
            collect_zero_and_starts(
                debug_object,
                debug_object.symbols(),
                &sections,
                &surviving_zero_addrs,
                false,
                &mut code_starts,
                &mut raw,
            );
        }
        collect_zero_and_starts(
            object,
            object.dynamic_symbols(),
            &sections,
            &surviving_zero_addrs,
            true,
            &mut code_starts,
            &mut raw,
        );

        code_starts.extend(crate::debug_info::macho::function_starts(object));
        // Only invoke `load_unwind` if at least one surviving zero-size symbol
        // has no intervening code symbol start before a target PC.
        let needs_unwind = surviving_zero_addrs.iter().any(|&z_addr| {
            let next_start = code_starts
                .range(z_addr.saturating_add(1)..)
                .next()
                .copied()
                .unwrap_or(u64::MAX);
            any_pc_in_range(pcs, z_addr, next_start)
        });
        if needs_unwind {
            unwind_ranges = load_unwind();
        }
    }

    let hits_plt = sections.code.iter().any(|section| {
        matches!(section.name, b".plt" | b".plt.sec" | b".plt.got")
            && any_pc_in_range(pcs, section.start, section.end)
    });
    if hits_plt {
        let slots = got_slots(object);
        collect_plt(object, &slots, &mut raw);
    }

    let hits_macho_stubs = sections.code.iter().any(|section| {
        matches!(section.name, b"__stubs" | b"__auth_stubs")
            && any_pc_in_range(pcs, section.start, section.end)
    });
    if hits_macho_stubs {
        for stub in crate::debug_info::macho::collect_stubs(object) {
            if any_pc_in_range(pcs, stub.address, stub.address.saturating_add(stub.size)) {
                raw.entry((stub.name, stub.address)).or_insert(RawSymbol {
                    kind: SymbolKind::Function,
                    binding: SymbolBinding::Local,
                    exported: false,
                    size: stub.size,
                    code_section: Some(stub.section_range),
                    storage_section: None,
                    unversioned: true,
                    versions: Vec::new(),
                });
            }
        }
    }

    if object.format() == object::BinaryFormat::Elf && raw.values().any(|sym| sym.exported) {
        // Pull in any dynamic symbols sharing a name with a matched exported
        // symbol so GNU symbol versioning disambiguates identically to `load_symbols`.
        let matched_names: BTreeSet<Box<[u8]>> = raw
            .iter()
            .filter(|(_, sym)| sym.exported)
            .map(|((name, _), _)| name.clone())
            .collect();
        for symbol in object.dynamic_symbols() {
            let Ok(name) = symbol.name_bytes() else {
                continue;
            };
            if matched_names.contains(name) {
                let addr = symbol.address();
                raw.entry((Box::from(name), addr))
                    .or_insert_with(|| RawSymbol {
                        kind: SymbolKind::Function,
                        binding: SymbolBinding::Global,
                        exported: true,
                        size: symbol.size(),
                        code_section: None,
                        storage_section: None,
                        unversioned: false,
                        versions: Vec::new(),
                    });
            }
        }
        collect_versions(object, &mut raw);
        raw = distinguish_versions(raw);
    }

    // Ensure `normalize` uses the complete `code_starts` set when inferring zero-size extents.
    let mut symbols = normalize_with_code_starts(raw, &code_starts, &unwind_ranges);
    symbols.retain(|sym| sym.extent.is_some());
    symbols
}

/// Maps `STT_TLS` symbol names to their x86-64 thread-local storage location.
///
/// Prefers `R_X86_64_TPOFF64` GOT slots when present; otherwise computes the
/// static negative TP offset (`offset - aligned_tls_block_size`) for executables
/// or a dynamic module-relative offset for shared libraries.
pub fn load_thread_locals<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> BTreeMap<Arc<str>, Result<ThreadLocal, Arc<str>>> {
    if matches!(object, object::File::MachO64(_)) {
        return crate::debug_info::macho::load_thread_locals(object);
    }

    let object::File::Elf64(elf) = object else {
        return BTreeMap::new();
    };

    if object.architecture() != object::Architecture::X86_64 {
        return BTreeMap::new();
    }

    let endian = elf.endian();
    let mut offsets = BTreeMap::<Arc<str>, Option<u64>>::new();

    for symbol in object.symbols().chain(object.dynamic_symbols()) {
        if symbol.kind() != object::SymbolKind::Tls
            || !matches!(symbol.section(), SymbolSection::Section(_))
        {
            continue;
        }

        let Ok(name) = symbol.name() else {
            continue;
        };

        let address = symbol.address();
        offsets
            .entry(name.into())
            .and_modify(|offset| {
                if *offset != Some(address) {
                    *offset = None;
                }
            })
            .or_insert(Some(address));
    }

    if offsets.is_empty() {
        return BTreeMap::new();
    }

    let mut slots = BTreeMap::new();

    for (address, relocation) in object.dynamic_relocations().into_iter().flatten() {
        if relocation.flags()
            != (object::RelocationFlags::Elf {
                r_type: elf::R_X86_64_TPOFF64,
            })
        {
            continue;
        }

        let base = match relocation.target() {
            object::RelocationTarget::Absolute => Some(0),
            object::RelocationTarget::Symbol(index) => object
                .dynamic_symbol_table()
                .and_then(|table| table.symbol_by_index(index).ok())
                .filter(|symbol| matches!(symbol.section(), SymbolSection::Section(_)))
                .map(|symbol| symbol.address()),
            _ => None,
        };

        if let Some(offset) = base.and_then(|base| base.checked_add_signed(relocation.addend())) {
            slots.insert(offset, ImageAddress::new(address));
        }
    }

    let tls = elf
        .elf_program_headers()
        .iter()
        .find(|header| header.p_type(endian) == elf::PT_TLS)
        .map(|header| {
            (
                header.p_vaddr(endian),
                header.p_memsz(endian),
                header.p_align(endian).max(1),
            )
        });
    let executable = is_executable(elf);
    let fixed = |offset: u64| -> Result<ThreadLocal, Arc<str>> {
        if !executable {
            return Ok(ThreadLocal::Dynamic(offset));
        }

        let (start, size, align) = tls.ok_or("the image has no thread-local storage")?;
        if start % align != 0 {
            return Err("the image's thread-local storage is misaligned".into());
        }

        let block = size
            .checked_next_multiple_of(align)
            .and_then(|block| i64::try_from(block).ok())
            .ok_or("the image's thread-local storage is too large")?;
        let offset = i64::try_from(offset).map_err(|_| "its offset is too large")?;

        Ok(ThreadLocal::Offset(offset - block))
    };

    offsets
        .into_iter()
        .map(|(name, offset)| {
            let place = offset.map_or_else(
                || Err("several thread-local variables have its name".into()),
                |offset| {
                    slots
                        .get(&offset)
                        .map_or_else(|| fixed(offset), |slot| Ok(ThreadLocal::Slot(*slot)))
                },
            );

            (name, place)
        })
        .collect()
}

/// Decodes a compiler-emitted TLS accessor function into the [`ThreadLocal`]
/// descriptor it reads (ELF x86-64 GD/LD/IE/LE/TLSDESC or Mach-O `AArch64` TLV).
pub fn accessor_thread_local<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    address: u64,
) -> Result<ThreadLocal, Arc<str>> {
    if object.architecture() == object::Architecture::Aarch64 {
        return aarch64_accessor_thread_local(object, address);
    }
    let relocations: BTreeMap<u64, object::Relocation> =
        object.dynamic_relocations().into_iter().flatten().collect();
    match tls_access(object, &relocations, address)? {
        TlsAccess::Found(place) => Ok(place),
        TlsAccess::Jump(target) => match tls_access(object, &relocations, target)? {
            TlsAccess::Found(place) => Ok(place),
            TlsAccess::Jump(_) => Err("the accessor jumps more than once".into()),
        },
    }
}

/// Decodes an `AArch64` Mach-O TLV accessor (`v8::Isolate::GetCurrent()`):
/// ```text
/// adrp x0, page
/// add  x0, x0, #lo12     ; Mach-O TLV descriptor address
/// ldr  x8, [x0]          ; load tlv_get_addr thunk
/// blr  x8                ; call thunk -> x0 = &thread_local_var
/// ldr  x0, [x0]          ; load value
/// ```
fn aarch64_accessor_thread_local<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    address: u64,
) -> Result<ThreadLocal, Arc<str>> {
    use crate::aarch64::Insn;

    let bytes = object
        .sections()
        .find_map(|section| {
            let start = section.address();
            let end = start.checked_add(section.size())?;
            if section.kind() != SectionKind::Text || !(start..end).contains(&address) {
                return None;
            }
            let len = (end - address).min(64);
            section.data_range(address, len).ok()?
        })
        .ok_or("the accessor's code is not in the image")?;

    let (words, _) = bytes.as_chunks::<4>();
    let mut adrp_pages = [None::<u64>; 32];
    let mut x0_desc: Option<u64> = None;
    let mut loaded_thunk_reg: Option<u8> = None;
    let mut saw_blr = false;

    for (idx, &raw) in words.iter().enumerate() {
        let pc = address.wrapping_add((idx as u64).wrapping_mul(4));
        let word = u32::from_le_bytes(raw);

        // ADRP xd, page: 1_immlo(2)_10000_immhi(19)_rd(5)
        if (word & 0x9f00_0000) == 0x9000_0000 {
            let rd = usize::try_from(word & 0x1f).unwrap_or(31);
            let immlo = u64::from((word >> 29) & 0x3);
            let immhi = u64::from((word >> 5) & 0x7_ffff);
            let imm21 = (immhi << 2) | immlo;
            let signed = ((imm21 << 43).cast_signed()) >> 43;
            let page = (pc & !0xfff).wrapping_add_signed(signed << 12);
            if let Some(slot) = adrp_pages.get_mut(rd) {
                *slot = Some(page);
            }
            continue;
        }

        // ADD xd, xn, #imm12 (no shift): 1_00_100010_0_imm12_rn_rd
        if (word & 0xffc0_0000) == 0x9100_0000 {
            let rd = (word & 0x1f) as u8;
            let rn = usize::try_from((word >> 5) & 0x1f).unwrap_or(31);
            let imm12 = u64::from((word >> 10) & 0xfff);
            if rd == 0
                && let Some(Some(page)) = adrp_pages.get(rn)
            {
                x0_desc = Some(page.wrapping_add(imm12));
            }
            continue;
        }

        // LDR xt, [xn, #uimm] (64-bit unsigned offset): 1111_1001_01_imm12_rn_rt
        if (word & 0xffc0_0000) == 0xf940_0000 {
            let rt = (word & 0x1f) as u8;
            let rn = (word >> 5) & 0x1f;
            let imm = u64::from((word >> 10) & 0xfff) * 8;
            if !saw_blr && x0_desc.is_some() && rn == 0 && imm == 0 {
                loaded_thunk_reg = Some(rt);
            } else if saw_blr
                && rt == 0
                && rn == 0
                && imm == 0
                && let Some(desc) = x0_desc
            {
                return Ok(ThreadLocal::MachOTlv(ImageAddress::new(desc)));
            }
            continue;
        }

        // BLR xn: 1101_0110_0011_1111_0000_00_rn_00000
        if (word & 0xffff_fc1f) == 0xd63f_0000 {
            let rn = ((word >> 5) & 0x1f) as u8;
            if loaded_thunk_reg == Some(rn) {
                saw_blr = true;
            }
            continue;
        }

        if matches!(Insn::decode(word), Insn::Ret { .. }) {
            break;
        }
    }

    Err("the AArch64 TLS accessor's instructions are not a recognized Mach-O TLV call".into())
}

enum TlsAccess {
    Found(ThreadLocal),
    Jump(u64),
}

fn tls_access<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    relocations: &BTreeMap<u64, object::Relocation>,
    address: u64,
) -> Result<TlsAccess, Arc<str>> {
    use iced_x86::{Decoder, DecoderOptions, Mnemonic, OpKind, Register};

    let bytes = object
        .sections()
        .find_map(|section| {
            let start = section.address();
            let end = start.checked_add(section.size())?;
            if section.kind() != SectionKind::Text || !(start..end).contains(&address) {
                return None;
            }
            let len = (end - address).min(64);
            section.data_range(address, len).ok()?
        })
        .ok_or("the accessor's code is not in the image")?;
    let r_type = |slot: u64| match relocations.get(&slot).map(object::Relocation::flags) {
        Some(object::RelocationFlags::Elf { r_type }) => Some(r_type),
        _ => None,
    };
    let fs_access = |instruction: &iced_x86::Instruction| {
        instruction.segment_prefix() == Register::FS
            && (0..instruction.op_count())
                .any(|operand| instruction.op_kind(operand) == OpKind::Memory)
    };

    let mut decoder = Decoder::with_ip(64, bytes, address, DecoderOptions::NONE);
    let mut instructions = std::iter::from_fn(|| decoder.can_decode().then(|| decoder.decode()))
        .filter(|instruction| {
            instruction.mnemonic() != Mnemonic::Endbr64
                && !super::x86_64::is_push_register(instruction, Register::RBP)
                && !super::x86_64::is_register_move(instruction, Register::RBP, Register::RSP)
        });
    let first = instructions.next().ok_or("the accessor has no code")?;

    if first.mnemonic() == Mnemonic::Jmp && first.op0_kind() == OpKind::NearBranch64 {
        return Ok(TlsAccess::Jump(first.near_branch_target()));
    }

    if first.mnemonic() == Mnemonic::Lea
        && first.op0_register() == Register::RDI
        && first.is_ip_rel_memory_operand()
    {
        let pair = first.ip_rel_memory_address();
        if instructions
            .next()
            .is_none_or(|call| call.mnemonic() != Mnemonic::Call)
        {
            return Err("the accessor's lea is not followed by a call".into());
        }
        if r_type(pair) != Some(elf::R_X86_64_DTPMOD64) {
            return Err("the accessor's lea names no module and offset pair".into());
        }
        let at = usize::try_from(first.ip() - address).unwrap_or(usize::MAX);
        // General Dynamic starts with a `0x66` operand-size prefix (`data16 lea`)
        // and stores the offset in the second word of the GOT pair; Local Dynamic
        // omits `0x66` and indexes off the module base returned in `RAX`.
        if bytes.get(at) == Some(&0x66) {
            let offset = dynamic_pair_offset(object, relocations, pair + 8)?;
            return Ok(TlsAccess::Found(ThreadLocal::Dynamic(offset)));
        }
        let access = instructions
            .find(|instruction| {
                instruction.op_count() == 2
                    && instruction.op1_kind() == OpKind::Memory
                    && instruction.memory_base() == Register::RAX
                    && instruction.memory_index() == Register::None
            })
            .ok_or("the accessor reads nothing in its module's block")?;
        return Ok(TlsAccess::Found(ThreadLocal::Dynamic(
            access.memory_displacement64(),
        )));
    }

    // The descriptor dialect (`-mtls-dialect=gnu2`) calls through a GOT pair
    // and gets the variable's distance from the thread pointer back in `RAX`.
    // The pair names either the variable or its module's whole block, which
    // the access then indexes.
    if first.mnemonic() == Mnemonic::Lea
        && first.op0_register() == Register::RAX
        && first.is_ip_rel_memory_operand()
    {
        return tls_descriptor_access(
            object,
            relocations,
            first.ip_rel_memory_address(),
            &mut instructions,
        );
    }

    if first.mnemonic() == Mnemonic::Mov
        && first.op1_kind() == OpKind::Memory
        && first.is_ip_rel_memory_operand()
    {
        let slot = first.ip_rel_memory_address();
        if r_type(slot) != Some(elf::R_X86_64_TPOFF64) {
            return Err("the accessor's slot is not one the loader fills with an offset".into());
        }
        if !instructions.next().is_some_and(|next| fs_access(&next)) {
            return Err("the accessor reads its slot but not through the thread pointer".into());
        }
        return Ok(TlsAccess::Found(ThreadLocal::Slot(ImageAddress::new(slot))));
    }

    if fs_access(&first)
        && first.memory_base() == Register::None
        && first.memory_index() == Register::None
    {
        return Ok(TlsAccess::Found(ThreadLocal::Offset(
            first.memory_displacement64().cast_signed(),
        )));
    }

    Err("the accessor reads no thread-local variable the TLS ABI's way".into())
}

fn tls_descriptor_access<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    relocations: &BTreeMap<u64, object::Relocation>,
    descriptor: u64,
    instructions: &mut impl Iterator<Item = iced_x86::Instruction>,
) -> Result<TlsAccess, Arc<str>> {
    use iced_x86::{Mnemonic, OpKind, Register};

    let through_rax = |instruction: &iced_x86::Instruction| {
        instruction.memory_base() == Register::RAX && instruction.memory_index() == Register::None
    };
    let fs_access = |instruction: &iced_x86::Instruction| {
        instruction.segment_prefix() == Register::FS
            && (0..instruction.op_count())
                .any(|operand| instruction.op_kind(operand) == OpKind::Memory)
    };
    if !instructions.next().is_some_and(|call| {
        call.mnemonic() == Mnemonic::Call
            && call.op0_kind() == OpKind::Memory
            && through_rax(&call)
            && call.memory_displacement64() == 0
    }) {
        return Err("the accessor's lea is not followed by a call through it".into());
    }
    let relocation = relocations
        .get(&descriptor)
        .filter(|rel| {
            rel.flags()
                == (object::RelocationFlags::Elf {
                    r_type: elf::R_X86_64_TLSDESC,
                })
        })
        .ok_or("the accessor's lea names no descriptor")?;
    let named = block_offset(object, relocation)?;
    let access = instructions
        .next()
        .filter(|access| fs_access(access) && through_rax(access))
        .ok_or("the accessor does not read through its descriptor")?;
    named
        .checked_add_signed(access.memory_displacement64().cast_signed())
        .map(|offset| TlsAccess::Found(ThreadLocal::Dynamic(offset)))
        .ok_or_else(|| "the accessor's offset overflows".into())
}

fn dynamic_pair_offset<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    relocations: &BTreeMap<u64, object::Relocation>,
    slot: u64,
) -> Result<u64, Arc<str>> {
    if let Some(relocation) = relocations.get(&slot) {
        if relocation.flags()
            != (object::RelocationFlags::Elf {
                r_type: elf::R_X86_64_DTPOFF64,
            })
        {
            return Err("the pair's offset is relocated some other way".into());
        }
        return block_offset(object, relocation);
    }

    object
        .sections()
        .find_map(|section| {
            let word = section.data_range(slot, 8).ok()??;
            Some(u64::from_le_bytes(word.try_into().ok()?))
        })
        .ok_or_else(|| "the pair's offset is not in the image".into())
}

/// Where in its own module's TLS block a relocation's variable is.
fn block_offset<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    relocation: &object::Relocation,
) -> Result<u64, Arc<str>> {
    let base = match relocation.target() {
        object::RelocationTarget::Absolute => 0,
        object::RelocationTarget::Symbol(index) => object
            .dynamic_symbol_table()
            .and_then(|table| table.symbol_by_index(index).ok())
            .filter(|symbol| matches!(symbol.section(), SymbolSection::Section(_)))
            .ok_or("the relocation names a variable another module defines")?
            .address(),
        _ => return Err("the relocation names no variable".into()),
    };
    base.checked_add_signed(relocation.addend())
        .ok_or_else(|| "the relocation's offset overflows".into())
}

mod fuzz;
mod sections;
#[cfg(test)]
mod tests;

pub(in crate::debug_info) use fuzz::fuzz;
pub(in crate::debug_info) use sections::executable_ranges;
use sections::{
    ImageSections, SectionFilter, classify_symbol, collect, collect_embedded, collect_plt,
    collect_versions, distinguish_versions, entry_label, got_slots, image_section, image_sections,
    is_executable, normalize, normalize_symbol_name, normalize_with_code_starts,
};
pub use sections::{has_thread_local_storage, load_sections, plt_frames};
