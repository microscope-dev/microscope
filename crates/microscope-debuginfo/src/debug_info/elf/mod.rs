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

#[derive(Clone)]
pub(super) enum SymbolName<'data> {
    Borrowed(&'data [u8]),
    Owned(Box<[u8]>),
}

impl SymbolName<'_> {
    pub(super) fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Owned(bytes) => bytes,
        }
    }
}

pub(super) struct RawEntry<'data> {
    pub(super) name: SymbolName<'data>,
    pub(super) address: u64,
    pub(super) order: u32,
    pub(super) symbol: RawSymbol<'data>,
}

pub(super) struct RawSymbol<'data> {
    pub(super) kind: SymbolKind,
    pub(super) binding: SymbolBinding,
    pub(super) exported: bool,
    pub(super) unversioned: bool,
    pub(super) size: u64,
    pub(super) code_section: Option<(u64, u64)>,
    pub(super) storage_section: Option<(u64, u64)>,
    #[expect(
        clippy::box_collection,
        reason = "keeps RawSymbol 16 bytes smaller when >99% of symbols have no GNU versions"
    )]
    pub(super) versions: Option<Box<Vec<(SymbolName<'data>, bool)>>>,
}

#[derive(Default)]
pub(super) struct RawTable<'data> {
    pub(super) entries: Vec<RawEntry<'data>>,
    next_order: u32,
}

impl<'data> RawTable<'data> {
    pub(super) fn push(&mut self, name: SymbolName<'data>, address: u64, symbol: RawSymbol<'data>) {
        let order = self.next_order;
        self.next_order = self.next_order.saturating_add(1);
        self.entries.push(RawEntry {
            name,
            address,
            order,
            symbol,
        });
    }

    pub(super) fn dedup(&mut self) {
        self.entries.sort_unstable_by(|left, right| {
            (left.name.as_bytes(), left.address, left.order).cmp(&(
                right.name.as_bytes(),
                right.address,
                right.order,
            ))
        });
        self.entries.dedup_by(|later, kept| {
            if later.name.as_bytes() != kept.name.as_bytes() || later.address != kept.address {
                return false;
            }
            kept.symbol.exported |= later.symbol.exported;
            kept.symbol.unversioned |= later.symbol.unversioned;
            if let Some(mut extra) = later.symbol.versions.take() {
                match &mut kept.symbol.versions {
                    Some(existing) => existing.append(&mut extra),
                    None => kept.symbol.versions = Some(extra),
                }
            }
            true
        });
    }

    pub(super) fn get_mut(&mut self, name: &[u8], address: u64) -> Option<&mut RawSymbol<'data>> {
        let index = self
            .entries
            .binary_search_by(|entry| (entry.name.as_bytes(), entry.address).cmp(&(name, address)))
            .ok()?;
        self.entries.get_mut(index).map(|entry| &mut entry.symbol)
    }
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

    let mut raw = RawTable::default();

    collect_borrowed(object, object.symbols(), &sections, false, &mut raw);

    if let Some(debug_object) = debug_object {
        collect_owned(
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

    collect_borrowed(object, object.dynamic_symbols(), &sections, true, &mut raw);
    raw.dedup();
    collect_versions(object, &mut raw);
    raw.entries = distinguish_versions(raw.entries);
    let got_slots = got_slots(object);
    let before_plt = raw.entries.len();
    collect_plt(object, &got_slots, &mut raw);
    for stub in crate::debug_info::macho::collect_stubs(object) {
        raw.push(
            SymbolName::Owned(stub.name),
            stub.address,
            RawSymbol {
                kind: SymbolKind::Function,
                binding: SymbolBinding::Local,
                exported: false,
                size: stub.size,
                code_section: Some(stub.section_range),
                storage_section: None,
                unversioned: true,
                versions: None,
            },
        );
    }
    if raw.entries.len() > before_plt {
        raw.dedup();
    }

    let extra_starts = crate::debug_info::macho::function_starts(object);
    let symbols = if extra_starts.is_empty() {
        normalize(raw.entries, unwind_functions)
    } else {
        let mut code_starts: Vec<u64> = raw
            .entries
            .iter()
            .filter(|entry| entry.symbol.code_section.is_some())
            .map(|entry| entry.address)
            .collect();
        code_starts.extend(extra_starts);
        code_starts.sort_unstable();
        code_starts.dedup();
        normalize_with_code_starts(raw.entries, &code_starts, unwind_functions)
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
fn scan_sized_and_zero_addrs<'data, 'd, R2: object::ReadRef<'d>>(
    source: &object::File<'d, R2>,
    symbols: object::SymbolIterator<'d, '_, R2>,
    sections: &ImageSections<'_>,
    pcs: &[ImageAddress],
    max_pc: ImageAddress,
    exported: bool,
    raw: &mut RawTable<'data>,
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
            if kind == SymbolKind::Unknown && binding == SymbolBinding::Local {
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
        if name.is_empty()
            || (kind == SymbolKind::Unknown
                && binding == SymbolBinding::Local
                && !entry_label(name))
        {
            continue;
        }
        let symbol_exported = exported || (is_macho && binding == SymbolBinding::Global);
        raw.push(
            SymbolName::Owned(Box::from(name)),
            addr,
            RawSymbol {
                kind,
                binding,
                exported: symbol_exported,
                size,
                code_section: Some(code_section),
                storage_section: None,
                unversioned: !exported,
                versions: None,
            },
        );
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
        let mut plt_raw = RawTable::default();
        let slots = got_slots(object);
        collect_plt(object, &slots, &mut plt_raw);
        for entry in plt_raw.entries {
            if entry.address >= min_addr
                && entry.address < max_addr
                && entry.symbol.code_section.is_some()
            {
                starts.push(ImageAddress::new(entry.address));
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

    let mut raw = RawTable::default();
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
    raw.dedup();

    let mut has_declared = vec![false; pcs.len()];
    for entry in &raw.entries {
        if entry.symbol.size > 0
            && let Some((sec_start, sec_end)) = entry.symbol.code_section
            && entry.address >= sec_start
            && let Some(end) = entry.address.checked_add(entry.symbol.size)
            && end <= sec_end
        {
            let lo = pcs.partition_point(|pc| pc.get() < entry.address);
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
    let mut code_starts: Vec<u64> = Vec::new();
    let mut unwind_ranges = Vec::new();
    if !surviving_zero_addrs.is_empty() {
        // Collect every code symbol start to bound zero-size extents accurately,
        // and materialize only the surviving zero-size symbols themselves.
        fn collect_zero_and_starts<'data, 'd, R2: object::ReadRef<'d>>(
            source: &object::File<'d, R2>,
            symbols: object::SymbolIterator<'d, '_, R2>,
            sections: &ImageSections<'_>,
            surviving_zero_addrs: &BTreeSet<u64>,
            exported: bool,
            code_starts: &mut Vec<u64>,
            raw: &mut RawTable<'data>,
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
                if kind == SymbolKind::Unknown && binding == SymbolBinding::Local {
                    let Ok(raw_name) = symbol.name_bytes() else {
                        continue;
                    };
                    let name = normalize_symbol_name(raw_name, is_macho);
                    if name.is_empty() || !entry_label(name) {
                        continue;
                    }
                }
                code_starts.push(addr);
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
                    raw.push(
                        SymbolName::Owned(Box::from(name)),
                        addr,
                        RawSymbol {
                            kind,
                            binding,
                            exported: symbol_exported,
                            size: 0,
                            code_section: Some(code_section),
                            storage_section: None,
                            unversioned: !exported,
                            versions: None,
                        },
                    );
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
        code_starts.sort_unstable();
        code_starts.dedup();
        // Only invoke `load_unwind` if at least one surviving zero-size symbol
        // has no intervening code symbol start before a target PC.
        let needs_unwind = surviving_zero_addrs.iter().any(|&z_addr| {
            let idx = code_starts.partition_point(|&start| start <= z_addr);
            let next_start = code_starts.get(idx).copied().unwrap_or(u64::MAX);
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
                raw.push(
                    SymbolName::Owned(stub.name),
                    stub.address,
                    RawSymbol {
                        kind: SymbolKind::Function,
                        binding: SymbolBinding::Local,
                        exported: false,
                        size: stub.size,
                        code_section: Some(stub.section_range),
                        storage_section: None,
                        unversioned: true,
                        versions: None,
                    },
                );
            }
        }
    }

    raw.dedup();
    if object.format() == object::BinaryFormat::Elf
        && raw.entries.iter().any(|entry| entry.symbol.exported)
    {
        // Pull in any dynamic symbols sharing a name with a matched exported
        // symbol so GNU symbol versioning disambiguates identically to `load_symbols`.
        let matched_names: BTreeSet<Box<[u8]>> = raw
            .entries
            .iter()
            .filter(|entry| entry.symbol.exported)
            .map(|entry| Box::from(entry.name.as_bytes()))
            .collect();
        for symbol in object.dynamic_symbols() {
            let Ok(name) = symbol.name_bytes() else {
                continue;
            };
            if matched_names.contains(name) {
                raw.push(
                    SymbolName::Borrowed(name),
                    symbol.address(),
                    RawSymbol {
                        kind: SymbolKind::Function,
                        binding: SymbolBinding::Global,
                        exported: true,
                        size: symbol.size(),
                        code_section: None,
                        storage_section: None,
                        unversioned: false,
                        versions: None,
                    },
                );
            }
        }
        raw.dedup();
        collect_versions(object, &mut raw);
        raw.entries = distinguish_versions(raw.entries);
    }

    // Ensure `normalize` uses the complete `code_starts` set when inferring zero-size extents.
    let mut symbols = normalize_with_code_starts(raw.entries, &code_starts, &unwind_ranges);
    symbols.retain(|sym| sym.extent.is_some());
    symbols
}

pub use crate::debug_info::tls::{accessor_thread_local, load_thread_locals};

mod fuzz;
mod headers;
mod sections;
#[cfg(test)]
mod tests;

pub use headers::{
    ElfHeaderMeta, elf_load_bias, is_bun_file, is_bun_object, parse_elf_header_meta,
};

pub(in crate::debug_info) use fuzz::fuzz;
use sections::{
    ImageSections, SectionFilter, classify_symbol, collect_borrowed, collect_embedded,
    collect_owned, collect_plt, collect_versions, distinguish_versions, entry_label, got_slots,
    image_section, image_sections, normalize, normalize_symbol_name, normalize_with_code_starts,
};
pub(in crate::debug_info) use sections::{executable_ranges, is_executable};
pub use sections::{has_thread_local_storage, load_sections, plt_frames};
