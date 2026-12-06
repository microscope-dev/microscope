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
    CodeRanges, DieWalk, DwarfError, Files, FunctionMetadata, LineTables, LoadKind, LoadLimits,
    Outward, Reader, Sections, UnitCatalog, Units, cache_key_for, check_object, describe_unit,
    first_error, is_runtime_binary, load_function_metadata_with_mode, load_lines, load_unwind_info,
    parse_object, split, target_description, unit_end, unit_failure,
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

fn load_symbolize_sections<'data>(
    object: &object::File<'data>,
    limits: LoadLimits,
) -> std::result::Result<(Sections<'data>, Cow<'data, [u8]>), DwarfError> {
    let mut found = Vec::with_capacity(SYMBOLIZE_SECTIONS.len() + 1);
    for id in SYMBOLIZE_SECTIONS {
        found.push(object.section_by_name(id.name()));
    }
    found.push(object.section_by_name(".debug_aranges"));

    let mut data = super::super::compressed::read(found, limits.most_decompressed)?;
    let aranges = data.pop().unwrap_or(Cow::Borrowed(&[]));
    let mut loaded: std::collections::HashMap<SectionId, Cow<'data, [u8]>> =
        SYMBOLIZE_SECTIONS.iter().copied().zip(data).collect();
    let sections = DwarfSections::load(|id| {
        Ok::<_, DwarfError>(loaded.remove(&id).unwrap_or(Cow::Borrowed(&[])))
    })?;
    Ok((sections, aranges))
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
    let mut has_stmt_list = false;

    for attr in root.attrs() {
        match attr.name() {
            gimli::DW_AT_addr_base | gimli::DW_AT_GNU_addr_base => {
                if let gimli::AttributeValue::DebugAddrBase(base) = attr.value() {
                    addr_base = base;
                }
            }
            gimli::DW_AT_rnglists_base | gimli::DW_AT_GNU_ranges_base => {
                if let gimli::AttributeValue::DebugRngListsBase(base) = attr.value() {
                    rnglists_base = base;
                }
            }
            gimli::DW_AT_low_pc => low_pc_attr = Some(attr.value()),
            gimli::DW_AT_high_pc => high_pc_attr = Some(attr.value()),
            gimli::DW_AT_ranges => ranges_attr = Some(attr.value()),
            gimli::DW_AT_stmt_list => has_stmt_list = true,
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
            // Main-file units (including split-DWARF skeletons) interpret
            // `RangeListsRef` relative to section start, not `rnglists_base`.
            gimli::AttributeValue::RangeListsRef(off) => gimli::RangeListsOffset(off.0),
            gimli::AttributeValue::DebugRngListsIndex(idx) => {
                dwarf.ranges.get_offset(encoding, rnglists_base, idx)?
            }
            _ => return Ok(true),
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

    // Rare non-standard CU without DW_AT_ranges or DW_AT_low_pc/high_pc:
    // include conservatively only if it has a line program and children.
    Ok(has_stmt_list && root.has_children())
}

fn try_cached_symbolize(
    path: &Path,
    data: &[u8],
    separate: Option<&super::super::separate::DebugFile>,
    rejected: Option<&(super::super::separate::DebugFile, String)>,
    supplementary: &super::Supplementary,
    pcs: &[ImageAddress],
) -> Option<SymbolizedModule> {
    let cache = crate::cache::current()?;
    let key = cache_key_for(
        path,
        data,
        separate,
        rejected,
        supplementary,
        LoadKind::Full,
    );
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
    crate::pool::install(|| symbolize_bytes_inner(path, data, addresses, existing, search))
        .map_err(Error::debug_info)?
}

#[expect(
    clippy::too_many_lines,
    reason = "demand-driven symbolization coordinates section loading, CU filtering, metadata extraction, and PC lookup"
)]
fn symbolize_bytes_inner(
    path: &Path,
    data: &[u8],
    addresses: &[ImageAddress],
    existing: Option<&ModuleImage>,
    search: &super::super::DebugFileSearch,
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

    if let Some(hit) = try_cached_symbolize(
        path,
        data,
        separate.as_ref(),
        rejected.as_ref(),
        &supplementary,
        &pcs,
    ) {
        return Ok(hit);
    }

    let endian = if object.is_little_endian() {
        RunTimeEndian::Little
    } else {
        RunTimeEndian::Big
    };

    let (dwarf_object, (function_metadata, line_tables, files, split_incomplete), fallback_note) =
        load_dwarf_with_fallback(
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
                        let named = crate::profiler::qualify_anonymous_callable(
                            resolve_qualified(func),
                            enclosing.as_deref(),
                            func.declaration.as_ref().and_then(|decl| {
                                Some((
                                    file_path(decl.file)?,
                                    u32::try_from(decl.line.get()).unwrap_or(u32::MAX),
                                ))
                            }),
                        );
                        enclosing = Some(named.clone());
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
                    owned_unwind
                        .as_ref()
                        .and_then(|unwind| unwind_function_start(unwind, pc))
                },
                |image| {
                    let view = crate::image::unwind::UnwindView::new(image.tables());
                    [view.eh_frame_index(), view.debug_frame_index()]
                        .into_iter()
                        .find_map(|index| index.function_start(pc.get()))
                        .or_else(|| view.proved_function_start(pc))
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

type LoadedDwarf = (
    Option<FunctionMetadata>,
    LineTables,
    Files,
    Option<Arc<str>>,
);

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
    let empty = || (None, LineTables::default(), Files::default(), None);

    let try_dwarf = |dwarf_elf: &object::File<'data>,
                     sup: &super::Supplementary|
     -> std::result::Result<LoadedDwarf, DwarfError> {
        if dwarf_elf.section_by_name(".debug_info").is_none() {
            return Ok(empty());
        }
        let (sections, aranges) = load_symbolize_sections(dwarf_elf, limits)?;
        load_matched_dwarf(path, object, &sections, &aranges, sup, endian, limits, pcs)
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

/// Checks whether a function/inlined DIE's address ranges intersect `pcs`.
/// Returns `true` conservatively if range decoding fails.
fn die_ranges_match_pcs<'data>(
    dwarf: &gimli::Dwarf<Reader<'data>>,
    unit: &gimli::Unit<Reader<'data>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    pcs: &[ImageAddress],
) -> bool {
    let Ok(mut iter) = dwarf.die_ranges(unit, entry) else {
        return true;
    };
    let mut saw_any = false;
    while let Ok(Some(range)) = iter.next() {
        saw_any = true;
        if any_pc_in_range(pcs, range.begin, range.end) {
            return true;
        }
    }
    let _ = saw_any;
    false
}

/// Collects only the cross-CU DIE references needed by lazy symbolication.
/// On wave 0 (initial PC-matched CUs), only concrete functions/inlines whose
/// address ranges cover a sampled PC are followed (plus `DW_TAG_imported_unit`),
/// preventing `ThinLTO` cold-function fan-out. On subsequent waves, all
/// function/inlined origins in the pulled-in unit are followed transitively.
fn symbolize_outward_references<'data>(
    dwarf: &gimli::Dwarf<Reader<'data>>,
    unit: &gimli::Unit<Reader<'data>>,
    pcs: &[ImageAddress],
    filter_by_pcs: bool,
) -> std::result::Result<Vec<Outward>, DwarfError> {
    let mut references = Vec::new();
    let mut walk = DieWalk::new(unit)?;
    let mut is_rust = false;

    while let Some(die) = walk.next()? {
        if die.depth == 0 {
            let entry = walk.decode()?;
            if matches!(
                entry.attr_value(gimli::DW_AT_language),
                Some(gimli::AttributeValue::Language(gimli::DW_LANG_Rust))
            ) {
                is_rust = true;
            }
            continue;
        }

        let (check_attrs, is_import): (&[gimli::DwAt], bool) = match die.tag {
            gimli::DW_TAG_subprogram
            | gimli::DW_TAG_inlined_subroutine
            | gimli::DW_TAG_entry_point => {
                if is_rust {
                    (
                        &[
                            gimli::DW_AT_abstract_origin,
                            gimli::DW_AT_specification,
                            gimli::DW_AT_type,
                        ],
                        false,
                    )
                } else {
                    (
                        &[gimli::DW_AT_abstract_origin, gimli::DW_AT_specification],
                        false,
                    )
                }
            }
            gimli::DW_TAG_imported_unit => (&[gimli::DW_AT_import], true),
            _ => continue,
        };

        let entry = walk.decode()?;
        if filter_by_pcs && !is_import && !die_ranges_match_pcs(dwarf, unit, entry, pcs) {
            continue;
        }
        for &attr in check_attrs {
            match entry.attr_value(attr) {
                Some(gimli::AttributeValue::DebugInfoRef(offset)) => {
                    references.push(Outward::Own(offset));
                }
                Some(gimli::AttributeValue::DebugInfoRefSup(offset)) => {
                    references.push(Outward::Supplementary(offset));
                }
                _ => {}
            }
        }
    }

    references.sort_unstable();
    references.dedup();
    Ok(references)
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper passing borrowed sections, supplementary, and sorted PCs"
)]
#[expect(
    clippy::too_many_lines,
    reason = "CU filtering, cross-CU BFS, split DWARF, and per-CU metadata loading"
)]
fn load_matched_dwarf<'s, 'data>(
    program: &Path,
    object: &object::File<'data>,
    sections: &'s Sections<'data>,
    aranges: &[u8],
    supplementary: &super::Supplementary,
    endian: RunTimeEndian,
    limits: LoadLimits,
    pcs: &[ImageAddress],
) -> std::result::Result<LoadedDwarf, DwarfError> {
    let mut raw_dwarf = sections.borrow(|section| EndianSlice::new(section, endian));
    raw_dwarf.populate_abbreviations_cache(gimli::AbbreviationsCacheStrategy::Duplicates);

    let mut all_headers = Vec::new();
    let mut next = 0;
    let mut unit_headers = raw_dwarf.units();
    while let Some(header) = unit_headers.next().map_err(|error| {
        DwarfError::from(error).within(|| format!("the unit header at .debug_info+{next:#x}"))
    })? {
        next = unit_end(&header);
        all_headers.push(header);
    }

    if all_headers.is_empty() {
        return Ok((None, LineTables::default(), Files::default(), None));
    }

    let (aranges_covered, aranges_hits) = scan_aranges(aranges, endian, pcs);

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
            cu_header_matches_pcs(&raw_dwarf, header, pcs).unwrap_or(true)
        })
        .collect();

    let mut loaded_indices: BTreeSet<usize> = matched_flags
        .into_iter()
        .enumerate()
        .filter_map(|(i, hit)| hit.then_some(i))
        .collect();
    if loaded_indices.is_empty() {
        return Ok((None, LineTables::default(), Files::default(), None));
    }

    // Build sorted `(debug_info_offset, header_index)` for cross-CU BFS (LTO abstract_origin).
    let mut header_starts: Vec<(usize, usize)> = all_headers
        .iter()
        .enumerate()
        .filter_map(|(idx, header)| Some((header.debug_info_offset()?.0, idx)))
        .collect();
    header_starts.sort_unstable();

    let header_at = |offset: gimli::DebugInfoOffset| -> Option<usize> {
        let after = header_starts.partition_point(|&(start, _)| start <= offset.0);
        let &(start, idx) = header_starts.get(after.checked_sub(1)?)?;
        let header = all_headers.get(idx)?;
        (offset.0 - start < header.length_including_self()).then_some(idx)
    };

    let mut wave: Vec<usize> = loaded_indices.iter().copied().collect();
    let mut loaded_pairs: Vec<(usize, gimli::Unit<Reader<'s>>)> = Vec::new();
    let mut needs_supplementary = false;
    let mut first_wave = true;

    while !wave.is_empty() {
        let filter_by_pcs = first_wave;
        first_wave = false;
        let batch: Vec<(usize, gimli::Unit<Reader<'s>>, Vec<Outward>)> = first_error(
            std::mem::take(&mut wave)
                .into_par_iter()
                .filter_map(|idx| all_headers.get(idx).map(|h| (idx, *h)))
                .map(|(idx, header)| {
                    let unit = raw_dwarf.unit(header).map_err(|error| {
                        DwarfError::from(error).within(|| unit_failure(&raw_dwarf, &header))
                    })?;
                    let refs = symbolize_outward_references(&raw_dwarf, &unit, pcs, filter_by_pcs)?;
                    Ok::<_, DwarfError>((idx, unit, refs))
                })
                .collect(),
        )?;

        for (idx, unit, refs) in batch {
            for r in refs {
                match r {
                    Outward::Own(offset) => {
                        if let Some(target_idx) = header_at(offset)
                            && loaded_indices.insert(target_idx)
                        {
                            wave.push(target_idx);
                        }
                    }
                    Outward::Supplementary(_) => {
                        needs_supplementary = true;
                    }
                }
            }
            loaded_pairs.push((idx, unit));
        }
    }

    loaded_pairs.sort_unstable_by_key(|(idx, _)| *idx);
    let units: Vec<gimli::Unit<Reader<'s>>> =
        loaded_pairs.into_iter().map(|(_, unit)| unit).collect();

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
            load_symbolize_sections(sup, limits).map(|(s, _)| s)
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
        || load_function_metadata_with_mode(&dwarf, &catalog, None, &mut files, true),
        || {
            catalog
                .units
                .par_iter()
                .filter(|unit| !super::is_type_unit(unit))
                .map(|unit| {
                    let mut unit_files = Files::default();
                    let mut tables = LineTables::default();
                    let program = catalog.units.line_program(unit);
                    load_lines(
                        &dwarf,
                        unit,
                        program,
                        &catalog.code,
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

    Ok((
        Some(function_metadata),
        line_tables,
        files,
        split_incomplete,
    ))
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
}
