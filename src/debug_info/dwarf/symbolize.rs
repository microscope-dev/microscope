//! Demand-driven (lazy) DWARF symbolication for profiler PCs.
//!
//! Instead of decoding every compilation unit, type, variable, and `.debug_line`
//! table in a large binary, this module:
//! 1. Checks the warm full-image cache if available (fast-path hit).
//! 2. Loads only the minimal DWARF sections needed for address lookup (skipping
//!    `.debug_loc`, `.debug_loclists`, `.debug_types`, `.debug_frame`).
//! 3. Filters compilation units via `.debug_aranges` and a parallel root-DIE
//!    range scan without parsing `.debug_line` headers for cold CUs.
//! 4. Loads only matched CUs (plus cross-CU / split `.dwo` / `dwz` dependencies
//!    reached by BFS) and resolves the exact sampled PCs with identical rules
//!    to [`crate::ModuleImage::locate`].

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use gimli::{DwarfSections, EndianSlice, RunTimeEndian, SectionId};
use object::Object as _;
use rayon::prelude::*;

use super::{
    CodeRanges, DwarfError, Files, FunctionMetadata, LineTables, LoadLimits, Reader, Sections,
    UnitCatalog, Units, check_object, describe_unit, first_error, is_runtime_binary,
    load_function_metadata_with_mode, load_lines_filtered, load_unwind_info, parse_object, split,
    symbolize_bfs::select_matched_units, target_description, unit_end,
};
use crate::profiler::OwnedLine;
use crate::{
    CodeInstanceId, CodeInstanceKind, CodeRole, Error, FunctionInfo, ImageAddress, ModuleImage,
    ModuleImageId, SourceLocation, SymbolInfo, SymbolKind,
};

pub struct SymbolizedModule {
    pub lines: BTreeMap<ImageAddress, Vec<OwnedLine>>,
    pub incomplete: Option<Arc<str>>,
}

/// Minimal sections needed to enumerate CU headers and filter address ranges.
const FILTER_SECTIONS: &[SectionId] = &[
    SectionId::DebugInfo,
    SectionId::DebugAbbrev,
    SectionId::DebugAddr,
    SectionId::DebugRanges,
    SectionId::DebugRngLists,
];

/// String and line-table sections needed only once at least one CU matches `pcs`.
const DETAIL_SECTIONS: &[SectionId] = &[
    SectionId::DebugStr,
    SectionId::DebugStrOffsets,
    SectionId::DebugLine,
    SectionId::DebugLineStr,
];

const SYMBOLIZE_SECTIONS: &[SectionId] = &[
    SectionId::DebugInfo,
    SectionId::DebugAbbrev,
    SectionId::DebugAddr,
    SectionId::DebugRanges,
    SectionId::DebugRngLists,
    SectionId::DebugStr,
    SectionId::DebugStrOffsets,
    SectionId::DebugLine,
    SectionId::DebugLineStr,
];

type SectionMap<'data> = std::collections::HashMap<SectionId, Cow<'data, [u8]>>;

fn load_section_subset<'data>(
    object: &object::File<'data>,
    ids: &[SectionId],
    limits: LoadLimits,
) -> std::result::Result<SectionMap<'data>, DwarfError> {
    let found: Vec<_> = ids
        .iter()
        .map(|id| object.section_by_name(id.name()))
        .collect();
    let data = super::super::compressed::read(found, limits.most_decompressed)?;
    Ok(ids.iter().copied().zip(data).collect())
}

fn load_symbolize_sections<'data>(
    object: &object::File<'data>,
    limits: LoadLimits,
) -> std::result::Result<Sections<'data>, DwarfError> {
    let mut loaded = load_section_subset(object, SYMBOLIZE_SECTIONS, limits)?;
    DwarfSections::load(|id| Ok::<_, DwarfError>(loaded.remove(&id).unwrap_or(Cow::Borrowed(&[]))))
}

fn load_filter_sections<'data>(
    object: &object::File<'data>,
    limits: LoadLimits,
) -> std::result::Result<(SectionMap<'data>, Cow<'data, [u8]>), DwarfError> {
    let mut found = Vec::with_capacity(FILTER_SECTIONS.len() + 1);
    for id in FILTER_SECTIONS {
        found.push(object.section_by_name(id.name()));
    }
    found.push(object.section_by_name(".debug_aranges"));

    let mut data = super::super::compressed::read(found, limits.most_decompressed)?;
    let aranges = data.pop().unwrap_or(Cow::Borrowed(&[]));
    let loaded = FILTER_SECTIONS.iter().copied().zip(data).collect();
    Ok((loaded, aranges))
}

#[inline]
fn any_pc_in_range(pcs: &[ImageAddress], start: u64, end: u64) -> bool {
    if start >= end {
        return false;
    }
    let idx = pcs.partition_point(|pc| pc.get() < start);
    pcs.get(idx).is_some_and(|pc| pc.get() < end)
}

#[inline]
fn pcs_in_range(pcs: &[ImageAddress], start: u64, end: u64) -> std::ops::Range<usize> {
    if start >= end {
        return 0..0;
    }
    let lo = pcs.partition_point(|pc| pc.get() < start);
    let hi = pcs.partition_point(|pc| pc.get() < end);
    lo..hi
}

/// Scans `.debug_aranges` to find covered CUs and which ones intersect `pcs`.
fn scan_aranges(
    aranges: &[u8],
    endian: RunTimeEndian,
    pcs: &[ImageAddress],
) -> (BTreeSet<usize>, BTreeSet<usize>) {
    let mut covered = BTreeSet::new();
    let mut hits = BTreeSet::new();
    if aranges.is_empty() {
        return (covered, hits);
    }

    let section = gimli::DebugAranges::new(aranges, endian);
    let mut headers = section.headers();
    while let Ok(Some(header)) = headers.next() {
        let cu_offset = header.debug_info_offset().0;
        let mut entries = header.entries();
        let mut had_entry = false;
        let mut complete = true;
        loop {
            match entries.next() {
                Ok(Some(entry)) => {
                    let start = entry.address();
                    let len = entry.length();
                    if len == 0 {
                        continue;
                    }
                    had_entry = true;
                    let end = start.saturating_add(len);
                    if any_pc_in_range(pcs, start, end) {
                        hits.insert(cu_offset);
                    }
                }
                Ok(None) => break,
                Err(_) => {
                    complete = false;
                    break;
                }
            }
        }
        if complete && had_entry {
            covered.insert(cu_offset);
        }
    }
    (covered, hits)
}

/// Checks whether a single CU's root DIE address ranges intersect `pcs`,
/// without constructing `gimli::Unit` or parsing `DW_AT_stmt_list`.
fn cu_header_matches_pcs<'data>(
    dwarf: &gimli::Dwarf<Reader<'data>>,
    header: &gimli::UnitHeader<Reader<'data>>,
    pcs: &[ImageAddress],
) -> std::result::Result<bool, DwarfError> {
    if matches!(
        header.type_(),
        gimli::UnitType::Type { .. } | gimli::UnitType::SplitType { .. }
    ) {
        return Ok(false);
    }
    let abbrevs = dwarf.abbreviations(header)?;
    let mut entries = header.entries(&abbrevs);
    let Some(root) = entries.next_dfs()? else {
        return Ok(false);
    };
    if root.tag() == gimli::DW_TAG_partial_unit {
        return Ok(false);
    }

    let mut addr_base = gimli::DebugAddrBase(0usize);
    let mut rnglists_base = gimli::DebugRngListsBase(0usize);
    let mut low_pc_attr = None;
    let mut high_pc_attr = None;
    let mut ranges_attr = None;

    for attr in root.attrs() {
        match attr.name() {
            gimli::DW_AT_addr_base | gimli::DW_AT_GNU_addr_base => match attr.value() {
                gimli::AttributeValue::DebugAddrBase(base) => addr_base = base,
                gimli::AttributeValue::SecOffset(off) => {
                    addr_base = gimli::DebugAddrBase(off);
                }
                _ => {}
            },
            gimli::DW_AT_rnglists_base | gimli::DW_AT_GNU_ranges_base => match attr.value() {
                gimli::AttributeValue::DebugRngListsBase(base) => rnglists_base = base,
                gimli::AttributeValue::SecOffset(off) => {
                    rnglists_base = gimli::DebugRngListsBase(off);
                }
                _ => {}
            },
            gimli::DW_AT_low_pc => low_pc_attr = Some(attr.value()),
            gimli::DW_AT_high_pc => high_pc_attr = Some(attr.value()),
            gimli::DW_AT_ranges => ranges_attr = Some(attr.value()),
            _ => {}
        }
    }

    let encoding = header.encoding();
    let resolve_addr = |val: gimli::AttributeValue<Reader<'data>>| -> std::result::Result<Option<u64>, gimli::Error> {
        match val {
            gimli::AttributeValue::Addr(addr) => Ok(Some(addr)),
            gimli::AttributeValue::DebugAddrIndex(index) => dwarf
                .debug_addr
                .get_address(encoding.address_size, addr_base, index)
                .map(Some),
            _ => Ok(None),
        }
    };

    let low_pc = match low_pc_attr {
        Some(val) => resolve_addr(val)?,
        None => None,
    };

    if let Some(val) = ranges_attr {
        let offset = match val {
            // Raw `root.attrs()` yields `SecOffset` for `DW_FORM_sec_offset`
            // (and `RangeListsRef` if already normalized).
            gimli::AttributeValue::RangeListsRef(off) => gimli::RangeListsOffset(off.0),
            gimli::AttributeValue::SecOffset(off) => gimli::RangeListsOffset(off),
            gimli::AttributeValue::DebugRngListsIndex(idx) => {
                dwarf.ranges.get_offset(encoding, rnglists_base, idx)?
            }
            other => match other.udata_value() {
                Some(off) => gimli::RangeListsOffset(usize::try_from(off).unwrap_or(usize::MAX)),
                None => return Ok(true),
            },
        };
        let mut iter = dwarf.ranges.ranges(
            offset,
            encoding,
            low_pc.unwrap_or(0),
            &dwarf.debug_addr,
            addr_base,
        )?;
        while let Some(range) = iter.next()? {
            if any_pc_in_range(pcs, range.begin, range.end) {
                return Ok(true);
            }
        }
        return Ok(false);
    }

    if let Some(low) = low_pc {
        let high = match high_pc_attr {
            Some(gimli::AttributeValue::Addr(addr)) => Some(addr),
            Some(gimli::AttributeValue::DebugAddrIndex(idx)) => Some(
                dwarf
                    .debug_addr
                    .get_address(encoding.address_size, addr_base, idx)?,
            ),
            Some(val) => val.udata_value().map(|offset| low.saturating_add(offset)),
            None => None,
        };
        if let Some(high) = high {
            return Ok(any_pc_in_range(pcs, low, high));
        }
    }

    // A CU with neither `DW_AT_ranges` nor `DW_AT_low_pc`+`DW_AT_high_pc`
    // contributes no concrete machine code (e.g. ThinLTO / dead-stripped CUs
    // that retain only types or abstract origins; any needed abstract origins
    // are pulled in on demand by cross-CU BFS).
    Ok(false)
}

fn full_image_non_split_key(
    data: &[u8],
    separate: Option<&super::super::separate::DebugFile>,
    rejected: Option<&(super::super::separate::DebugFile, String)>,
    supplementary: &super::Supplementary,
) -> crate::cache::Key {
    let mut inputs = vec![data];
    inputs.extend(separate.map(|file| file.data.as_slice()));
    inputs.extend(rejected.map(|(file, _)| file.data.as_slice()));
    if let super::Supplementary::Found(file) = supplementary {
        inputs.push(file.data.as_slice());
    }
    crate::cache::Key::of(&inputs)
}

fn symbol_cache_key(
    path: &Path,
    data: &[u8],
    separate: Option<&super::super::separate::DebugFile>,
    rejected: Option<&(super::super::separate::DebugFile, String)>,
    supplementary: &super::Supplementary,
) -> crate::cache::Key {
    let mut inputs: Vec<&[u8]> = vec![b"lazy-symbols-v1", data];
    if let Some(name) = path.file_name() {
        inputs.push(name.as_encoded_bytes());
    }
    inputs.extend(separate.map(|file| file.data.as_slice()));
    inputs.extend(rejected.map(|(file, _)| file.data.as_slice()));
    if let super::Supplementary::Found(file) = supplementary {
        inputs.push(file.data.as_slice());
    }
    crate::cache::Key::of(&inputs)
}

fn try_cached_symbolize(
    cache: &crate::cache::ImageCache,
    path: &Path,
    data: &[u8],
    separate: Option<&super::super::separate::DebugFile>,
    rejected: Option<&(super::super::separate::DebugFile, String)>,
    supplementary: &super::Supplementary,
    pcs: &[ImageAddress],
) -> Option<SymbolizedModule> {
    // Only probe the non-split full-image key so cache misses never decompress
    // all DWARF sections just to compute a split-DWARF fingerprint.
    let key = full_image_non_split_key(data, separate, rejected, supplementary);
    let (image, stamp) = match cache.get(key) {
        crate::cache::Lookup::Hit { image, stamp } => (image, stamp),
        crate::cache::Lookup::Corrupt(error) => {
            crate::cache::report(format_args!("{key} for {}: {error}", path.display()));
            return None;
        }
        crate::cache::Lookup::Miss => return None,
    };
    let binding = super::Binding {
        path: Arc::new(path.to_owned()),
        debug_path: separate
            .or_else(|| rejected.map(|(file, _)| file))
            .map(|file| Arc::new(file.path.clone())),
        id: ModuleImageId::new(0),
    };
    let info = match super::bind(&binding, image, None) {
        Ok(info) => info,
        Err(error) => {
            crate::cache::report(format_args!("{key} for {}: {error}", path.display()));
            cache.discard(key, &stamp);
            return None;
        }
    };
    let incomplete = match info.image.debug_information() {
        crate::DebugInformation::Incomplete { reason }
            if info.image.locals_left_out().as_deref() != Some(&*reason) =>
        {
            Some(reason)
        }
        _ => None,
    };
    let mut lines = BTreeMap::new();
    for &pc in pcs {
        lines.insert(pc, crate::profiler::symbolize_lines(&info.image, pc));
    }
    Some(SymbolizedModule { lines, incomplete })
}

struct LazyLine {
    file: String,
    line: u32,
    column: u32,
}

pub fn symbolize_bytes(
    path: &Path,
    data: &[u8],
    addresses: &[ImageAddress],
    existing: Option<&ModuleImage>,
    search: &super::super::DebugFileSearch,
) -> crate::Result<SymbolizedModule> {
    crate::pool::install(|| {
        symbolize_bytes_with_cache(
            path,
            data,
            addresses,
            existing,
            search,
            crate::cache::current(),
        )
    })
    .map_err(Error::debug_info)?
}

#[expect(
    clippy::too_many_lines,
    reason = "demand-driven symbolization coordinates cache lookup, section loading, CU filtering, metadata extraction, and PC lookup"
)]
fn symbolize_bytes_with_cache(
    path: &Path,
    data: &[u8],
    addresses: &[ImageAddress],
    existing: Option<&ModuleImage>,
    search: &super::super::DebugFileSearch,
    cache: Option<&crate::cache::ImageCache>,
) -> crate::Result<SymbolizedModule> {
    let mut pcs: Vec<ImageAddress> = addresses.to_vec();
    pcs.sort_unstable();
    pcs.dedup();
    if pcs.is_empty() {
        return Ok(SymbolizedModule {
            lines: BTreeMap::new(),
            incomplete: None,
        });
    }

    let limits = LoadLimits::default();
    let object = parse_object(data).map_err(Error::debug_info)?;
    check_object(&object).map_err(Error::debug_info)?;

    // Runtime binaries (CPython, asyncio, V8, Go) require full role assignment
    // and gopclntab completion; use the full loader so roles match identically.
    if is_runtime_binary(&object) {
        let info = super::load_bytes(path, data, ModuleImageId::new(0), search)?;
        let incomplete = match info.image.debug_information() {
            crate::DebugInformation::Incomplete { reason }
                if info.image.locals_left_out().as_deref() != Some(&*reason) =>
            {
                Some(reason)
            }
            _ => None,
        };
        let mut lines = BTreeMap::new();
        for &pc in &pcs {
            lines.insert(pc, crate::profiler::symbolize_lines(&info.image, pc));
        }
        return Ok(SymbolizedModule { lines, incomplete });
    }

    let super::super::separate::Search {
        found: separate,
        rejected,
    } = search.find(path, &object);
    let supplementary = separate.as_ref().map_or_else(
        || search.supplementary(path, &object),
        |file| {
            object::File::parse(file.data.as_slice()).map_or(super::Supplementary::None, |debug| {
                search.supplementary(&file.path, &debug)
            })
        },
    );

    let sym_key = cache.map(|_| {
        symbol_cache_key(
            path,
            data,
            separate.as_ref(),
            rejected.as_ref(),
            &supplementary,
        )
    });
    let cached_symbols = cache
        .zip(sym_key)
        .and_then(|(cache, key)| cache.get_symbols(key));

    let mut cached_hits = BTreeMap::new();
    let mut miss_pcs = Vec::new();
    if let Some(ref cached) = cached_symbols {
        for &pc in &pcs {
            if let Some(lines) = cached.get(&pc) {
                cached_hits.insert(pc, lines.clone());
            } else {
                miss_pcs.push(pc);
            }
        }
        if miss_pcs.is_empty() {
            return Ok(SymbolizedModule {
                lines: cached_hits,
                incomplete: None,
            });
        }
    } else {
        miss_pcs = pcs;
    }

    if let Some(cache) = cache
        && let Some(mut hit) = try_cached_symbolize(
            cache,
            path,
            data,
            separate.as_ref(),
            rejected.as_ref(),
            &supplementary,
            &miss_pcs,
        )
    {
        hit.lines.extend(cached_hits);
        return Ok(hit);
    }

    let pcs = miss_pcs;
    let endian = if object.is_little_endian() {
        RunTimeEndian::Little
    } else {
        RunTimeEndian::Big
    };

    let (
        dwarf_object,
        LoadedDwarf {
            metadata: function_metadata,
            line_tables,
            files,
            split_incomplete,
            used_split_dwo,
        },
        fallback_note,
    ) = load_dwarf_with_fallback(
        path,
        &object,
        separate.as_ref(),
        rejected.as_ref(),
        &supplementary,
        endian,
        limits,
        &pcs,
    );
    let incomplete = fallback_note.or(split_incomplete);

    // When no collection-time `ModuleImage` is supplied, load unwind tables
    // first so zero-size ELF symbols get identical extents and unnamed PCs use
    // O(log N) FDE/proved lookup.
    let owned_unwind = if existing.is_none() {
        target_description(&object)
            .and_then(|target| {
                load_unwind_info(
                    &object,
                    dwarf_object.as_ref(),
                    target,
                    Vec::new(),
                    None,
                    limits.most_decompressed,
                    true,
                )
            })
            .ok()
    } else {
        None
    };

    let owned_symbols = if existing.is_none() {
        let unwind_ranges = owned_unwind
            .as_ref()
            .map_or_else(Vec::new, crate::image::unwind::Unwind::function_ranges);
        let mut syms =
            super::super::elf::load_symbols(&object, dwarf_object.as_ref(), &unwind_ranges).symbols;
        syms.sort_by_key(|symbol| {
            symbol
                .extent
                .map_or(u64::MAX, |extent| extent.range.start.get())
        });
        Some(syms)
    } else {
        None
    };

    // Clip line ranges at ELF function starts (identical to model::seal).
    let mut line_tables = line_tables;
    if !line_tables.ranges.is_empty() {
        let mut starts = existing.map_or_else(
            || {
                owned_symbols.as_ref().map_or_else(Vec::new, |syms| {
                    syms.iter()
                        .filter(|sym| sym.kind == SymbolKind::Function && sym.extent.is_some())
                        .map(|sym| sym.address)
                        .collect()
                })
            },
            |image| {
                image
                    .symbols()
                    .filter(|sym| sym.kind() == SymbolKind::Function && sym.extent().is_some())
                    .map(crate::image::symbols::Symbol::address)
                    .collect()
            },
        );
        starts.sort_unstable();
        starts.dedup();
        line_tables.clip_at(&starts);
    }

    // Resolve covering DWARF source line per PC (lowest row tie-break).
    let mut best_line_row: Vec<Option<u32>> = vec![None; pcs.len()];
    for range in &line_tables.ranges {
        let start = range.start.get();
        let end = range.end.get();
        let row = range.row.get();
        for slot in best_line_row
            .get_mut(pcs_in_range(&pcs, start, end))
            .into_iter()
            .flatten()
        {
            *slot = Some(slot.map_or(row, |prev| prev.min(row)));
        }
    }

    // Resolve covering physical CodeInstance and inline CodeInstances per PC.
    let mut physical_ci: Vec<Option<CodeInstanceId>> = vec![None; pcs.len()];
    let mut inline_cis: Vec<Vec<CodeInstanceId>> = vec![Vec::new(); pcs.len()];
    if let Some(meta) = &function_metadata {
        for ci in &meta.code_instances {
            for range in ci.ranges.iter() {
                let slice = pcs_in_range(&pcs, range.start.get(), range.end.get());
                if slice.is_empty() {
                    continue;
                }
                match ci.kind {
                    CodeInstanceKind::OutOfLine => {
                        for slot in physical_ci.get_mut(slice).into_iter().flatten() {
                            *slot = Some(slot.map_or(ci.id, |prev| prev.min(ci.id)));
                        }
                    }
                    CodeInstanceKind::Inline { call_site: Some(_) } => {
                        for slot in inline_cis.get_mut(slice).into_iter().flatten() {
                            if !slot.contains(&ci.id) {
                                slot.push(ci.id);
                            }
                        }
                    }
                    CodeInstanceKind::Inline { call_site: None } => {}
                }
            }
        }
    }

    // Prepare ELF symbol lookup per PC when `existing` is None.
    let owned_sym_at: Vec<Option<&SymbolInfo>> = owned_symbols.as_ref().map_or_else(
        || vec![None; pcs.len()],
        |syms| resolve_elf_symbols_for_pcs(syms, &pcs),
    );

    let file_paths = files.paths();
    let file_path = |id: crate::SourceFileId| -> Option<String> {
        file_paths
            .get(id.index())
            .map(|p| p.to_string_lossy().into_owned())
    };
    let module_basename = path
        .file_name()
        .map_or_else(|| path.to_string_lossy(), |name| name.to_string_lossy());

    let mut lines_by_pc = BTreeMap::new();
    for (idx, &pc) in pcs.iter().enumerate() {
        let source = best_line_row
            .get(idx)
            .copied()
            .flatten()
            .and_then(|row_idx| {
                let row = line_tables.row(row_idx as usize);
                let loc = row.location()?;
                Some(LazyLine {
                    file: file_path(loc.file)?,
                    line: u32::try_from(loc.line.get()).unwrap_or(u32::MAX),
                    column: loc
                        .column
                        .map_or(0, |c| u32::try_from(c.get()).unwrap_or(u32::MAX)),
                })
            });

        let physical_id = physical_ci.get(idx).copied().flatten();
        let physical_fn: Option<&FunctionInfo> = function_metadata
            .as_ref()
            .zip(physical_id)
            .and_then(|(meta, ci_id)| meta.code_instances.get(ci_id.index()))
            .and_then(|ci| {
                function_metadata
                    .as_ref()?
                    .functions
                    .get(ci.function.index())
            });

        let elf_sym_info: Option<(&str, Option<String>, CodeRole)> = existing.map_or_else(
            || {
                owned_sym_at.get(idx).copied().flatten().map(|sym| {
                    (
                        sym.name.as_ref(),
                        crate::demangle::demangle(&sym.name),
                        sym.role,
                    )
                })
            },
            |image| {
                image.symbolize(pc).and_then(|found| {
                    let sym = image.symbol(found.symbol)?;
                    Some((sym.name(), sym.demangled_name(), sym.role()))
                })
            },
        );

        let physical_display: Option<Arc<str>> = physical_fn.map_or_else(
            || {
                elf_sym_info.as_ref().map(|(raw, demangled, _)| {
                    demangled
                        .as_deref()
                        .map_or_else(|| Arc::from(*raw), Arc::from)
                })
            },
            |func| {
                Some(resolve_physical_name(
                    func,
                    elf_sym_info.as_ref().map(|(n, ..)| *n),
                ))
            },
        );

        let mut out_lines = Vec::new();
        let mut cur_source = source;

        if let (Some(meta), Some(candidates)) = (&function_metadata, inline_cis.get(idx))
            && !candidates.is_empty()
            && let Some(chain) = unique_inline_chain(meta, candidates, pc, physical_id)
        {
            let mut enclosing = physical_display.clone();
            let mut inline_names: Vec<Option<Arc<str>>> = Vec::with_capacity(chain.len());
            for &ci_id in &chain {
                let resolved = meta
                    .code_instances
                    .get(ci_id.index())
                    .and_then(|ci| meta.functions.get(ci.function.index()))
                    .map(|func| {
                        let raw = resolve_qualified(func);
                        let named = crate::profiler::qualify_anonymous_callable(
                            raw.clone(),
                            enclosing.as_deref(),
                            func.declaration.as_ref().and_then(|decl| {
                                Some((
                                    file_path(decl.file)?,
                                    u32::try_from(decl.line.get()).unwrap_or(u32::MAX),
                                ))
                            }),
                        );
                        if !crate::profiler::is_anonymous_callable(&raw) {
                            enclosing = Some(named.clone());
                        }
                        named
                    });
                inline_names.push(resolved);
            }

            for (&ci_id, resolved_name) in chain.iter().zip(inline_names).rev() {
                let Some(ci) = meta.code_instances.get(ci_id.index()) else {
                    continue;
                };
                if let Some(func) = meta.functions.get(ci.function.index()) {
                    let name = resolved_name.unwrap_or_else(|| resolve_qualified(func));
                    out_lines.push(make_owned_line(
                        name,
                        func.role,
                        func.declaration.as_ref(),
                        cur_source.as_ref(),
                        &file_path,
                    ));
                }
                cur_source = match &ci.kind {
                    CodeInstanceKind::Inline { call_site } => call_site.as_ref().and_then(|cs| {
                        Some(LazyLine {
                            file: file_path(cs.file)?,
                            line: u32::try_from(cs.line.get()).unwrap_or(u32::MAX),
                            column: cs
                                .column
                                .map_or(0, |c| u32::try_from(c.get()).unwrap_or(u32::MAX)),
                        })
                    }),
                    CodeInstanceKind::OutOfLine => None,
                };
            }
        }

        if let Some(func) = physical_fn {
            let name = physical_display.unwrap_or_else(|| {
                resolve_physical_name(func, elf_sym_info.as_ref().map(|(n, ..)| *n))
            });
            out_lines.push(make_owned_line(
                name,
                func.role,
                func.declaration.as_ref(),
                cur_source.as_ref(),
                &file_path,
            ));
        } else if let Some((_, _, role)) = elf_sym_info {
            let name = physical_display.unwrap_or_else(|| Arc::from(""));
            out_lines.push(make_owned_line(
                name,
                role,
                None,
                cur_source.as_ref(),
                &file_path,
            ));
        } else {
            let unnamed_start = existing.map_or_else(
                || {
                    owned_unwind.as_ref().and_then(|unwind| {
                        unwind_function_start(unwind, pc).or_else(|| {
                            #[cfg(target_arch = "x86_64")]
                            {
                                super::lazy_unwind::prove_function_start_in_object(
                                    &object,
                                    unwind.eh_frame_index.lookup(),
                                    unwind.debug_frame_index.lookup(),
                                    pc,
                                )
                            }
                            #[cfg(not(target_arch = "x86_64"))]
                            {
                                None
                            }
                        })
                    })
                },
                |image| {
                    let view = crate::image::unwind::UnwindView::new(image.tables());
                    [view.eh_frame_index(), view.debug_frame_index()]
                        .into_iter()
                        .find_map(|index| index.function_start(pc.get()))
                        .or_else(|| view.proved_function_start(pc))
                        .or_else(|| {
                            #[cfg(target_arch = "x86_64")]
                            {
                                super::lazy_unwind::prove_function_start_in_object(
                                    &object,
                                    view.eh_frame_index(),
                                    view.debug_frame_index(),
                                    pc,
                                )
                            }
                            #[cfg(not(target_arch = "x86_64"))]
                            {
                                None
                            }
                        })
                },
            );
            if let Some(start) = unnamed_start {
                let name = Arc::from(format!("<unnamed {module_basename}+{start:#x}>"));
                out_lines.push(make_owned_line(
                    name,
                    CodeRole::Ordinary,
                    None,
                    cur_source.as_ref(),
                    &file_path,
                ));
            }
        }

        lines_by_pc.insert(pc, out_lines);
    }

    if incomplete.is_none()
        && !used_split_dwo
        && let (Some(cache), Some(key)) = (cache, sym_key)
    {
        let merged =
            crate::cache::symbols::merge_capped(cached_symbols.unwrap_or_default(), &lines_by_pc);
        if let Err(error) = cache.put_symbols(key, &merged) {
            crate::cache::report(format_args!("{key} for {}: {error}", path.display()));
        }
    }

    lines_by_pc.extend(cached_hits);

    Ok(SymbolizedModule {
        lines: lines_by_pc,
        incomplete,
    })
}

fn unwind_function_start(unwind: &crate::image::unwind::Unwind, pc: ImageAddress) -> Option<u64> {
    unwind
        .eh_frame_index
        .lookup()
        .function_start(pc.get())
        .or_else(|| unwind.debug_frame_index.lookup().function_start(pc.get()))
        .or_else(|| {
            let has_proved = unwind
                .proved_frames
                .iter()
                .any(|(range, _)| range.contains(pc));
            if !has_proved {
                return None;
            }
            let end = unwind
                .proved_functions
                .partition_point(|range| range.start.get() <= pc.get());
            unwind
                .proved_functions
                .get(..end)?
                .iter()
                .rev()
                .find(|range| pc.get() < range.end.get())
                .map(|range| range.start.get())
        })
}

#[derive(Default)]
struct LoadedDwarf {
    metadata: Option<FunctionMetadata>,
    line_tables: LineTables,
    files: Files,
    split_incomplete: Option<Arc<str>>,
    used_split_dwo: bool,
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors read_debug_info separate/supplementary fallback rules for lazy symbolication"
)]
fn load_dwarf_with_fallback<'data>(
    path: &Path,
    object: &object::File<'data>,
    separate: Option<&'data super::super::separate::DebugFile>,
    rejected: Option<&(super::super::separate::DebugFile, String)>,
    supplementary: &super::Supplementary,
    endian: RunTimeEndian,
    limits: LoadLimits,
    pcs: &[ImageAddress],
) -> (Option<object::File<'data>>, LoadedDwarf, Option<Arc<str>>) {
    let rejected_note = || {
        rejected
            .map(|(file, reason)| Arc::<str>::from(format!("{}: {reason}", file.path.display())))
    };
    let empty = LoadedDwarf::default;

    let try_dwarf = |dwarf_elf: &object::File<'data>,
                     sup: &super::Supplementary|
     -> std::result::Result<LoadedDwarf, DwarfError> {
        if dwarf_elf.section_by_name(".debug_info").is_none() {
            return Ok(empty());
        }
        load_matched_dwarf(path, object, dwarf_elf, sup, endian, limits, pcs)
    };

    let try_own = |note: Option<Arc<str>>, sup: &super::Supplementary| match try_dwarf(object, sup)
    {
        Ok(loaded) => (None, loaded, note),
        Err(error) => (None, empty(), Some(Arc::<str>::from(error.to_string()))),
    };

    match (separate, supplementary) {
        (None, super::Supplementary::Missing(reason)) => {
            (None, empty(), Some(Arc::<str>::from(reason.as_str())))
        }
        (None, sup) => try_own(rejected_note(), sup),
        (Some(sep), super::Supplementary::Missing(reason)) => {
            let note = Arc::<str>::from(format!("{}: {reason}", sep.path.display()));
            try_own(Some(note), &super::Supplementary::None)
        }
        (Some(sep), sup) => match parse_object(sep.data.as_slice()) {
            Ok(sep_obj) => match try_dwarf(&sep_obj, sup) {
                Ok(loaded) => (Some(sep_obj), loaded, None),
                Err(error) => {
                    let note = Arc::<str>::from(format!("{}: {error}", sep.path.display()));
                    try_own(Some(note), &super::Supplementary::None)
                }
            },
            Err(error) => {
                let note = Arc::<str>::from(format!("{}: {error}", sep.path.display()));
                try_own(Some(note), &super::Supplementary::None)
            }
        },
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "staged section decompression, CU filtering, targeted cross-CU BFS, and per-CU loading"
)]
fn load_matched_dwarf<'data>(
    program: &Path,
    object: &object::File<'data>,
    dwarf_elf: &object::File<'data>,
    supplementary: &super::Supplementary,
    endian: RunTimeEndian,
    limits: LoadLimits,
    pcs: &[ImageAddress],
) -> std::result::Result<LoadedDwarf, DwarfError> {
    let (mut section_map, aranges) = load_filter_sections(dwarf_elf, limits)?;
    let filter_sections = DwarfSections::load(|id| {
        Ok::<_, DwarfError>(
            section_map
                .get(&id)
                .map_or(Cow::Borrowed(&[][..]), |cow| Cow::Borrowed(cow.as_ref())),
        )
    })?;
    let mut filter_dwarf = filter_sections.borrow(|section| EndianSlice::new(section, endian));
    filter_dwarf.populate_abbreviations_cache(gimli::AbbreviationsCacheStrategy::Duplicates);

    let mut all_headers = Vec::new();
    let mut next = 0;
    let mut unit_headers = filter_dwarf.units();
    while let Some(header) = unit_headers.next().map_err(|error| {
        DwarfError::from(error).within(|| format!("the unit header at .debug_info+{next:#x}"))
    })? {
        next = unit_end(&header);
        all_headers.push(header);
    }

    if all_headers.is_empty() {
        return Ok(LoadedDwarf::default());
    }

    let (aranges_covered, aranges_hits) = scan_aranges(&aranges, endian, pcs);

    // Parallel root-DIE range scan for all CUs not covered by `.debug_aranges`.
    // On a malformed CU header/range list, conservatively include the CU so
    // valid CUs in the same module are never dropped.
    let matched_flags: Vec<bool> = all_headers
        .par_iter()
        .map(|header| {
            let offset = header.debug_info_offset().map_or(usize::MAX, |off| off.0);
            if aranges_hits.contains(&offset) {
                return true;
            }
            if aranges_covered.contains(&offset) {
                return false;
            }
            cu_header_matches_pcs(&filter_dwarf, header, pcs).unwrap_or(true)
        })
        .collect();

    let wave0_indices: BTreeSet<usize> = matched_flags
        .into_iter()
        .enumerate()
        .filter_map(|(i, hit)| hit.then_some(i))
        .collect();
    if wave0_indices.is_empty() {
        return Ok(LoadedDwarf::default());
    }
    drop(filter_dwarf);
    drop(filter_sections);
    drop(aranges);

    // Only decompress `.debug_str`, `.debug_str_offsets`, `.debug_line`, and
    // `.debug_line_str` once at least one CU actually matches `pcs`.
    let detail_map = load_section_subset(dwarf_elf, DETAIL_SECTIONS, limits)?;
    section_map.extend(detail_map);
    let sections: Sections<'data> = DwarfSections::load(|id| {
        Ok::<_, DwarfError>(section_map.remove(&id).unwrap_or(Cow::Borrowed(&[])))
    })?;

    let mut raw_dwarf = sections.borrow(|section| EndianSlice::new(section, endian));
    raw_dwarf.populate_abbreviations_cache(gimli::AbbreviationsCacheStrategy::Duplicates);

    let mut all_headers = Vec::new();
    let mut unit_headers = raw_dwarf.units();
    while let Some(header) = unit_headers.next()? {
        all_headers.push(header);
    }

    let (loaded_pairs, primary_units, needs_supplementary) =
        select_matched_units(&raw_dwarf, &all_headers, wave0_indices, pcs)?;

    let mut primary_positions = BTreeSet::new();
    let mut units: Vec<gimli::Unit<Reader<'_>>> = Vec::with_capacity(loaded_pairs.len());
    for (pos, (idx, unit)) in loaded_pairs.into_iter().enumerate() {
        if primary_units.contains(&idx) {
            primary_positions.insert(pos);
        }
        units.push(unit);
    }

    // Load supplementary (`dwz`/`.debug_sup`) sections ONLY if matched CUs reference them.
    let sup_object = if needs_supplementary && let super::Supplementary::Found(file) = supplementary
    {
        Some(parse_object(file.data.as_slice())?)
    } else {
        None
    };
    let sup_sections = sup_object
        .as_ref()
        .map(|sup| {
            if sup.is_little_endian() != object.is_little_endian() {
                return Err(DwarfError::Supplementary(
                    "its dwz supplementary file has another byte order".to_owned(),
                ));
            }
            load_symbolize_sections(sup, limits)
        })
        .transpose()?;

    let mut dwarf = sections.borrow_with_sup(sup_sections.as_ref(), |section| {
        EndianSlice::new(section, endian)
    });
    if let Some(sup) = dwarf.sup.as_mut().and_then(Arc::get_mut) {
        sup.populate_abbreviations_cache(gimli::AbbreviationsCacheStrategy::Duplicates);
    }

    // Load split `.dwo` files ONLY for matched skeleton CUs.
    let dwo_files: Vec<(usize, Vec<u8>)> = if units.iter().any(split::is_skeleton) {
        split::read_files(&dwarf, &units, program)
            .into_iter()
            .filter_map(|(index, found)| found.ok().map(|(_, bytes)| (index, bytes)))
            .collect()
    } else {
        Vec::new()
    };
    let used_split_dwo = !dwo_files.is_empty();
    let dwo_sections: Vec<(usize, Sections<'_>)> = dwo_files
        .iter()
        .filter_map(|(index, bytes)| Some((*index, split::sections(bytes)?)))
        .collect();
    let (dwarf, units) = split::with_split_units(dwarf, units, &dwo_sections, endian);

    let units = Units::load(&dwarf, units)?;
    let catalog = UnitCatalog {
        type_signatures: std::collections::HashMap::default(),
        units,
        code: CodeRanges(super::super::elf::executable_ranges(object)),
    };

    let split_incomplete = super::split_units(&dwarf, &catalog)?;
    let mut files = Files::default();
    let (function_metadata, unit_lines) = rayon::join(
        || {
            load_function_metadata_with_mode(
                &dwarf,
                &catalog,
                None,
                &mut files,
                true,
                Some((pcs, &primary_positions)),
            )
        },
        || {
            catalog
                .units
                .par_iter()
                .enumerate()
                .filter(|(pos, unit)| primary_positions.contains(pos) && !super::is_type_unit(unit))
                .map(|(_, unit)| {
                    let mut unit_files = Files::default();
                    let mut tables = LineTables::default();
                    let program = catalog.units.line_program(unit);
                    load_lines_filtered(
                        &dwarf,
                        unit,
                        program,
                        &catalog.code,
                        Some(pcs),
                        &mut unit_files,
                        &mut tables,
                    )
                    .map_err(|error| {
                        error.within(|| format!("the line program of {}", describe_unit(unit)))
                    })?;
                    Ok::<_, DwarfError>((unit_files, tables))
                })
                .collect::<Vec<_>>()
        },
    );

    let mut function_metadata = function_metadata?;
    super::super::roles::link_loop_bodies(&mut function_metadata.functions);
    let unit_lines = first_error(unit_lines)?;
    let merged: Vec<(LineTables, Vec<crate::SourceFileId>)> = unit_lines
        .into_iter()
        .map(|(unit_files, tables)| {
            let ids = unit_files
                .paths()
                .iter()
                .map(|path| files.intern(path.clone()))
                .collect();
            (tables, ids)
        })
        .collect();
    let line_tables = LineTables::concat(&merged)?;

    Ok(LoadedDwarf {
        metadata: Some(function_metadata),
        line_tables,
        files,
        split_incomplete,
        used_split_dwo,
    })
}

fn unique_inline_chain(
    meta: &FunctionMetadata,
    candidates: &[CodeInstanceId],
    address: ImageAddress,
    physical: Option<CodeInstanceId>,
) -> Option<Vec<CodeInstanceId>> {
    let mut chains: Vec<Vec<CodeInstanceId>> = Vec::new();
    for &start_id in candidates {
        let mut chain = Vec::new();
        let mut current_id = start_id;
        let valid = loop {
            let Some(ci) = meta.code_instances.get(current_id.index()) else {
                break false;
            };
            if !ci.ranges.iter().any(|r| r.contains(address)) {
                break false;
            }
            match ci.kind {
                CodeInstanceKind::Inline { call_site: Some(_) } => chain.push(ci.id),
                CodeInstanceKind::Inline { call_site: None } => break false,
                CodeInstanceKind::OutOfLine => {
                    break Some(ci.id) == physical;
                }
            }
            let Some(parent) = ci.parent else {
                break false;
            };
            current_id = parent;
        };
        if valid {
            chain.reverse();
            if !chains.contains(&chain) {
                chains.push(chain);
            }
        }
    }

    let maximal: Vec<Vec<CodeInstanceId>> = chains
        .iter()
        .filter(|candidate| {
            !chains.iter().any(|other| {
                candidate.len() < other.len() && other.starts_with(candidate.as_slice())
            })
        })
        .cloned()
        .collect();

    <[Vec<CodeInstanceId>; 1]>::try_from(maximal)
        .ok()
        .map(|[only]| only)
}

fn resolve_elf_symbols_for_pcs<'a>(
    symbols: &'a [SymbolInfo],
    pcs: &[ImageAddress],
) -> Vec<Option<&'a SymbolInfo>> {
    let mut best: Vec<Option<&'a SymbolInfo>> = vec![None; pcs.len()];
    let leading_underscores = |name: &str| name.bytes().take_while(|&b| b == b'_').count();
    let rank_of = |symbol: &'a SymbolInfo| {
        symbol.extent.map(|extent| {
            (
                extent.provenance,
                std::cmp::Reverse(extent.range.start),
                extent.range.end.get() - extent.range.start.get(),
                symbol.kind,
                symbol.binding,
                !symbol.exported,
                leading_underscores(&symbol.name),
                symbol.name.as_ref(),
                symbol.id,
            )
        })
    };

    for symbol in symbols {
        let Some(extent) = symbol.extent else {
            continue;
        };
        let slice = pcs_in_range(pcs, extent.range.start.get(), extent.range.end.get());
        if slice.is_empty() {
            continue;
        }
        let cand_rank = rank_of(symbol);
        for slot in best.get_mut(slice).into_iter().flatten() {
            let replace = slot.is_none_or(|prev| cand_rank < rank_of(prev));
            if replace {
                *slot = Some(symbol);
            }
        }
    }
    best
}

fn resolve_physical_name(function: &FunctionInfo, elf_name: Option<&str>) -> Arc<str> {
    if function.linkage_name.is_none()
        && let Some(named) = elf_name.and_then(crate::demangle::qualified_name)
        && named
            .strip_suffix(&*function.name)
            .is_some_and(|scopes| scopes.ends_with("::"))
    {
        return named.into();
    }
    resolve_qualified(function)
}

fn resolve_qualified(function: &FunctionInfo) -> Arc<str> {
    function
        .linkage_name
        .as_deref()
        .and_then(crate::demangle::qualified_name)
        .map_or_else(|| function.name.clone(), Arc::from)
}

fn make_owned_line(
    function: Arc<str>,
    role: CodeRole,
    declaration: Option<&SourceLocation>,
    source: Option<&LazyLine>,
    file_path: &impl Fn(crate::SourceFileId) -> Option<String>,
) -> OwnedLine {
    let declared = declaration.and_then(|decl| {
        Some((
            file_path(decl.file)?,
            u32::try_from(decl.line.get()).unwrap_or(u32::MAX),
        ))
    });
    OwnedLine::new(
        function,
        role,
        source.map(|s| s.file.clone()),
        source.map_or(0, |s| s.line),
        source.map_or(0, |s| s.column),
        declared,
    )
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::debug_info::DebugFileSearch;

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("build/test-programs")
            .join(name)
    }

    fn search(dirs: &[&str]) -> DebugFileSearch {
        DebugFileSearch::new(&crate::DebugFileOptions {
            directories: dirs.iter().map(|dir| fixture(dir)).collect(),
            ..crate::DebugFileOptions::default()
        })
    }

    #[test]
    fn lazy_symbolization_matches_full_image_across_fixtures() {
        let cases: &[(&str, &[&str])] = &[
            ("variables-cpp-clang-o2", &[]),
            ("basic-split-dwarf", &[]),
            ("dwz/gcc-o2/split/shapes", &["dwz/gcc-o2/debug-root"]),
            ("dwz/clang-o2/dwz/shapes", &[]),
            ("callers-go-stripped", &[]),
            ("assembly-after-code", &[]),
            ("split/basic-build-id", &["split/debug-root"]),
        ];

        for &(name, dirs) in cases {
            let path = fixture(name);
            let Ok(bytes) = std::fs::read(&path) else {
                continue;
            };
            let search = search(dirs);
            let full = super::super::load_bytes(&path, &bytes, ModuleImageId::new(0), &search)
                .expect("full load");
            let (profile, _) =
                super::super::load_profile_bytes(&path, &bytes, ModuleImageId::new(0), &search)
                    .expect("profile load");

            let obj = parse_object(&bytes).expect("parse ELF");
            let ranges = super::super::super::elf::executable_ranges(&obj);
            let mut pcs = Vec::new();
            for range in &ranges {
                let len = range.end.get().saturating_sub(range.start.get());
                let step = (len / 32).max(1);
                let mut addr = range.start.get();
                while addr < range.end.get() && pcs.len() < 128 {
                    pcs.push(ImageAddress::new(addr));
                    addr = addr.saturating_add(step);
                }
            }
            // Also include function symbol starts and interior offsets (+1, +4).
            for sym in full.image.symbols() {
                if sym.kind() == SymbolKind::Function && sym.extent().is_some() && pcs.len() < 256 {
                    pcs.push(sym.address());
                    if let Some(ext) = sym.extent()
                        && ext.range.end.get() > sym.address().get() + 4
                    {
                        pcs.push(ImageAddress::new(sym.address().get() + 4));
                    }
                }
            }
            pcs.sort_unstable();
            pcs.dedup();
            assert!(!pcs.is_empty(), "{name}: no executable PCs");

            let lazy_with_existing =
                symbolize_bytes(&path, &bytes, &pcs, Some(&profile.image), &search)
                    .expect("lazy with existing");
            let lazy_standalone =
                symbolize_bytes(&path, &bytes, &pcs, None, &search).expect("lazy standalone");

            for &pc in &pcs {
                let expected = crate::profiler::symbolize_lines(&full.image, pc);
                let got_existing = lazy_with_existing
                    .lines
                    .get(&pc)
                    .cloned()
                    .unwrap_or_default();
                let got_standalone = lazy_standalone.lines.get(&pc).cloned().unwrap_or_default();
                assert_eq!(
                    got_existing, expected,
                    "{name} (with existing) mismatch at {pc:?}"
                );
                assert_eq!(
                    got_standalone, expected,
                    "{name} (standalone) mismatch at {pc:?}"
                );
            }
        }
    }

    #[test]
    fn cu_header_filter_handles_raw_sec_offset_ranges_in_dwarf4_and_dwarf5() {
        use gimli::write::{
            Address, AttributeValue, Dwarf, EndianVec, LineProgram, Range, RangeList, Sections,
            Unit,
        };
        use gimli::{Encoding, Format, LittleEndian};

        for version in [4u16, 5u16] {
            let encoding = Encoding {
                format: Format::Dwarf32,
                version,
                address_size: 8,
            };
            let mut dwarf = Dwarf::new();
            let cu = dwarf.units.add(Unit::new(encoding, LineProgram::none()));
            let unit = dwarf.units.get_mut(cu);
            let ranges = unit.ranges.add(RangeList(vec![Range::StartLength {
                begin: Address::Constant(0x4000),
                length: 0x100,
            }]));
            let root = unit.root();
            unit.get_mut(root)
                .set(gimli::DW_AT_ranges, AttributeValue::RangeListRef(ranges));

            let mut sections = Sections::new(EndianVec::new(LittleEndian));
            dwarf.write(&mut sections).expect("write DWARF");
            let read_sections = gimli::DwarfSections::load(|id| {
                Ok::<_, gimli::Error>(
                    sections
                        .get(id)
                        .map_or_else(Vec::new, |sec| sec.slice().to_vec()),
                )
            })
            .expect("load sections");
            let read_dwarf =
                read_sections.borrow(|sec| EndianSlice::new(sec.as_slice(), RunTimeEndian::Little));
            let mut units = read_dwarf.units();
            let header = units.next().expect("header").expect("one unit");

            assert!(
                cu_header_matches_pcs(&read_dwarf, &header, &[ImageAddress::new(0x4050)])
                    .expect("hot pc"),
                "DWARF v{version}: hot PC inside DW_AT_ranges must match"
            );
            assert!(
                !cu_header_matches_pcs(&read_dwarf, &header, &[ImageAddress::new(0x9000)])
                    .expect("cold pc"),
                "DWARF v{version}: cold PC outside DW_AT_ranges must NOT match"
            );
        }

        // A code-less CU (has DW_AT_stmt_list and child DIEs, but no DW_AT_ranges
        // or DW_AT_low_pc/DW_AT_high_pc — common in ThinLTO/Rust) must NOT match wave 0.
        let encoding = Encoding {
            format: Format::Dwarf32,
            version: 5,
            address_size: 8,
        };
        let mut dwarf = Dwarf::new();
        let cu = dwarf.units.add(Unit::new(encoding, LineProgram::none()));
        let unit = dwarf.units.get_mut(cu);
        let root = unit.root();
        unit.get_mut(root)
            .set(gimli::DW_AT_stmt_list, AttributeValue::LineProgramRef);
        let child = unit.add(root, gimli::DW_TAG_subprogram);
        unit.get_mut(child).set(
            gimli::DW_AT_name,
            AttributeValue::String(b"abstract_only".to_vec()),
        );
        let mut sections = Sections::new(EndianVec::new(LittleEndian));
        dwarf.write(&mut sections).expect("write DWARF");
        let read_sections = gimli::DwarfSections::load(|id| {
            Ok::<_, gimli::Error>(
                sections
                    .get(id)
                    .map_or_else(Vec::new, |sec| sec.slice().to_vec()),
            )
        })
        .expect("load sections");
        let read_dwarf =
            read_sections.borrow(|sec| EndianSlice::new(sec.as_slice(), RunTimeEndian::Little));
        let mut units = read_dwarf.units();
        let header = units.next().expect("header").expect("one unit");
        assert!(
            !cu_header_matches_pcs(&read_dwarf, &header, &[ImageAddress::new(0x4050)])
                .expect("codeless cu"),
            "code-less ThinLTO CU must not match wave 0"
        );
    }

    #[test]
    fn lazy_symbol_cache_hits_merges_partial_misses_and_respects_no_cache() {
        let path = fixture("profile-stacks-gcc-o0");
        let bytes = std::fs::read(&path).expect("fixture");
        let s = search(&[]);
        let full =
            super::super::load_bytes(&path, &bytes, ModuleImageId::new(0), &s).expect("full image");

        let mut pcs = Vec::new();
        for symbol in full.image.symbols() {
            if let Some(extent) = symbol.extent() {
                pcs.push(extent.range.start);
            }
        }
        pcs.sort_unstable();
        pcs.dedup();
        assert!(pcs.len() >= 4, "fixture must have at least 4 symbols");
        let first_half = &pcs[..2];
        let all_four = &pcs[..4];

        let dir =
            std::env::temp_dir().join(format!("microscope-lazy-sym-cache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cache =
            crate::cache::ImageCache::open(&dir, crate::cache::DEFAULT_CAPACITY).expect("cache");

        // None (--no-cache) neither reads nor writes cache files.
        let uncached = symbolize_bytes_with_cache(&path, &bytes, first_half, None, &s, None)
            .expect("uncached");
        assert!(
            std::fs::read_dir(&dir).expect("dir").next().is_none(),
            "--no-cache must not write symbol cache files"
        );

        // Cold miss populates the `.symbols` cache file.
        let cold = symbolize_bytes_with_cache(&path, &bytes, first_half, None, &s, Some(&cache))
            .expect("cold");
        assert_eq!(cold.lines, uncached.lines);
        let files: Vec<String> = std::fs::read_dir(&dir)
            .expect("dir")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(files.len(), 1);
        assert!(
            files[0].ends_with(".symbols"),
            "expected .symbols file: {files:?}"
        );

        // Warm hit returns exact cached results.
        let warm = symbolize_bytes_with_cache(&path, &bytes, first_half, None, &s, Some(&cache))
            .expect("warm");
        assert_eq!(warm.lines, cold.lines);

        // Partial hit merges cached PCs with newly symbolized PCs and updates the cache.
        let partial = symbolize_bytes_with_cache(&path, &bytes, all_four, None, &s, Some(&cache))
            .expect("partial");
        let expected_all = symbolize_bytes_with_cache(&path, &bytes, all_four, None, &s, None)
            .expect("expected all");
        assert_eq!(partial.lines, expected_all.lines);

        let key = symbol_cache_key(
            &path,
            &bytes,
            None,
            None,
            &super::super::Supplementary::None,
        );
        let stored = cache.get_symbols(key).expect("updated cache");
        for pc in all_four {
            assert!(stored.contains_key(pc), "missing merged pc {pc:?}");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
