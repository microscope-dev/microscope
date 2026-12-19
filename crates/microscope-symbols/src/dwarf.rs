//! Budgeted DWARF compilation-unit, line-program, and inline-DIE extraction
//! for [`super::parse`].

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Instant;

use gimli::{
    AttributeValue, DebuggingInformationEntry, Dwarf, EndianSlice, RunTimeEndian, SectionId, Unit,
    UnitOffset,
};
use object::Object as _;
use rayon::prelude::*;

use super::index::{IndexBuilder, InlineFrame, LineSpan, NO_INDEX};
use super::parse::{ChainId, DwarfRanges, RawRange, read_section_budgeted};
use super::{ParseBudget, SymbolError, demangle_symbol_cow};

type DwarfReader<'a> = EndianSlice<'a, RunTimeEndian>;

const MAX_STANDALONE_SYMBOL_THREADS: usize = 4;

fn with_bounded_symbol_pool<R: Send>(work: impl FnOnce() -> R + Send) -> R {
    static SYMBOL_POOL: OnceLock<Option<rayon::ThreadPool>> = OnceLock::new();
    if rayon::current_thread_index().is_some() {
        return work();
    }
    let pool = SYMBOL_POOL.get_or_init(|| {
        let threads = std::thread::available_parallelism()
            .map_or(2, |n| n.get().clamp(1, MAX_STANDALONE_SYMBOL_THREADS));
        rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|idx| format!("microscope-symbols-{idx}"))
            .build()
            .ok()
    });
    match pool {
        Some(pool) => pool.install(work),
        None => work(),
    }
}

struct UnitParsed {
    builder: IndexBuilder,
    lines: Vec<LineSpan>,
    ranges: DwarfRanges,
}

#[expect(
    clippy::too_many_lines,
    reason = "loads DWARF sections, fans out multi-CU parsing across a bounded rayon pool, and merges deterministically"
)]
pub(super) fn collect_dwarf(
    file: &object::File<'_>,
    builder: &mut IndexBuilder,
    out_ranges: &mut DwarfRanges,
    out_lines: &mut Vec<LineSpan>,
    decompressed_used: &mut u64,
    started: Instant,
    budget: &ParseBudget,
) -> Result<bool, SymbolError> {
    let debug_info = read_section_budgeted(file, ".debug_info", decompressed_used, budget)?;
    if debug_info.is_empty() {
        return Ok(false);
    }

    let endian = if file.is_little_endian() {
        RunTimeEndian::Little
    } else {
        RunTimeEndian::Big
    };

    let section_names = [
        SectionId::DebugAbbrev,
        SectionId::DebugAddr,
        SectionId::DebugAranges,
        SectionId::DebugInfo,
        SectionId::DebugLine,
        SectionId::DebugLineStr,
        SectionId::DebugRanges,
        SectionId::DebugRngLists,
        SectionId::DebugStr,
        SectionId::DebugStrOffsets,
    ];

    let mut owned_sections: BTreeMap<SectionId, Cow<'_, [u8]>> = BTreeMap::new();
    owned_sections.insert(SectionId::DebugInfo, debug_info);
    for id in section_names {
        if id == SectionId::DebugInfo {
            continue;
        }
        let bytes = read_section_budgeted(file, id.name(), decompressed_used, budget)?;
        if id == SectionId::DebugAbbrev && bytes.len() > budget.max_abbrev_bytes {
            return Err(SymbolError::BudgetExceeded(
                ".debug_abbrev exceeds max abbreviation bytes".to_owned(),
            ));
        }
        owned_sections.insert(id, bytes);
    }

    let dwarf = Dwarf::load(|id| -> Result<DwarfReader<'_>, SymbolError> {
        let slice = owned_sections
            .get(&id)
            .map_or(&[][..], std::convert::AsRef::as_ref);
        Ok(EndianSlice::new(slice, endian))
    })?;

    let mut units = dwarf.units();
    let mut headers = Vec::new();
    while let Ok(Some(header)) = units.next() {
        if headers.len() >= budget.max_units {
            break;
        }
        headers.push(header);
    }

    if headers.len() < 4 {
        let mut order = 0_u32;
        for header in headers {
            if started.elapsed() > budget.max_parse_time {
                return Err(SymbolError::BudgetExceeded(
                    "symbol parse exceeded its time budget".to_owned(),
                ));
            }
            let Ok(unit) = dwarf.unit(header) else {
                continue;
            };
            let unit_files = parse_unit_lines(&dwarf, &unit, builder, out_lines, budget)?;
            parse_unit_functions(
                &dwarf,
                &unit,
                &unit_files,
                builder,
                out_ranges,
                &mut order,
                budget,
            )?;
        }
        return Ok(true);
    }

    let parsed: Vec<Result<Option<UnitParsed>, SymbolError>> = with_bounded_symbol_pool(|| {
        headers
            .into_par_iter()
            .map(|header| {
                if started.elapsed() > budget.max_parse_time {
                    return Err(SymbolError::BudgetExceeded(
                        "symbol parse exceeded its time budget".to_owned(),
                    ));
                }
                let Ok(unit) = dwarf.unit(header) else {
                    return Ok(None);
                };
                let mut local_builder = IndexBuilder::new(*budget);
                let mut local_lines = Vec::new();
                let mut local_ranges = DwarfRanges::default();
                let mut local_order = 0_u32;
                let unit_files =
                    parse_unit_lines(&dwarf, &unit, &mut local_builder, &mut local_lines, budget)?;
                parse_unit_functions(
                    &dwarf,
                    &unit,
                    &unit_files,
                    &mut local_builder,
                    &mut local_ranges,
                    &mut local_order,
                    budget,
                )?;
                Ok(Some(UnitParsed {
                    builder: local_builder,
                    lines: local_lines,
                    ranges: local_ranges,
                }))
            })
            .collect()
    });

    let mut order = 0_u32;
    for item in parsed {
        let Some(unit_out) = item? else {
            continue;
        };
        if unit_out.lines.is_empty() && unit_out.ranges.ranges.is_empty() {
            continue;
        }
        let (file_remap, func_remap) = builder.merge_tables(&unit_out.builder)?;
        for mut ls in unit_out.lines {
            if out_lines.len() >= budget.max_line_spans {
                break;
            }
            if ls.file != NO_INDEX {
                ls.file = file_remap[ls.file as usize];
            }
            out_lines.push(ls);
        }
        let mut chain_remap: Vec<ChainId> = Vec::with_capacity(unit_out.ranges.chains.nodes.len());
        for node in &unit_out.ranges.chains.nodes {
            let parent = node.parent.map(|p| chain_remap[p.0 as usize]);
            let frame = InlineFrame {
                function: func_remap[node.frame.function as usize],
                call_file: if node.frame.call_file == NO_INDEX {
                    NO_INDEX
                } else {
                    file_remap[node.frame.call_file as usize]
                },
                call_line: node.frame.call_line,
            };
            let global_id = out_ranges.chains.intern(frame, parent)?;
            chain_remap.push(global_id);
        }
        for mut r in unit_out.ranges.ranges {
            if out_ranges.ranges.len() >= budget.max_spans {
                break;
            }
            order = order.saturating_add(1);
            r.order = order;
            r.chain = chain_remap[r.chain.0 as usize];
            out_ranges.ranges.push(r);
        }
    }

    Ok(true)
}

fn parse_unit_lines(
    dwarf: &Dwarf<DwarfReader<'_>>,
    unit: &Unit<DwarfReader<'_>>,
    builder: &mut IndexBuilder,
    out_lines: &mut Vec<LineSpan>,
    budget: &ParseBudget,
) -> Result<Vec<u32>, SymbolError> {
    let Some(program) = unit.line_program.clone() else {
        return Ok(Vec::new());
    };
    let header = program.header();
    let comp_dir = unit
        .comp_dir
        .as_ref()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();

    let file_entries = header.file_names();
    let mut unit_files = Vec::with_capacity(file_entries.len() + 1);
    // DWARF v2-v4 file indices are 1-based; DWARF v5 is 0-based.
    if header.version() < 5 {
        unit_files.push(NO_INDEX);
    }
    for entry in file_entries {
        let path = resolve_line_file_path(dwarf, unit, header, entry, &comp_dir);
        let fid = if path.is_empty() {
            NO_INDEX
        } else {
            builder.intern_file(&path)?
        };
        unit_files.push(fid);
    }

    let mut rows = program.rows();
    let mut prev: Option<(u64, u32, u32, u32)> = None;
    let mut row_guard = 0_usize;
    while let Ok(Some((_, row))) = rows.next_row() {
        row_guard += 1;
        if row_guard > budget.max_line_spans || out_lines.len() >= budget.max_line_spans {
            break;
        }
        let addr = row.address();
        if let Some((p_addr, p_file, p_line, p_col)) = prev
            && addr > p_addr
            && p_file != NO_INDEX
            && p_line > 0
        {
            out_lines.push(LineSpan {
                start: p_addr,
                end: addr,
                file: p_file,
                line: p_line,
                column: p_col,
            });
        }
        if row.end_sequence() {
            prev = None;
        } else {
            let fidx = usize::try_from(row.file_index()).unwrap_or(usize::MAX);
            let file_id = unit_files.get(fidx).copied().unwrap_or(NO_INDEX);
            let line = row
                .line()
                .map_or(0, |l| u32::try_from(l.get()).unwrap_or(u32::MAX));
            let col = match row.column() {
                gimli::ColumnType::LeftEdge => 0,
                gimli::ColumnType::Column(c) => u32::try_from(c.get()).unwrap_or(u32::MAX),
            };
            prev = Some((addr, file_id, line, col));
        }
    }

    Ok(unit_files)
}

fn is_target_path_absolute(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.first().is_some_and(|&b| b == b'/' || b == b'\\')
        || matches!(bytes, [d, b':', sep, ..] if d.is_ascii_alphabetic() && (*sep == b'/' || *sep == b'\\'))
}

fn resolve_line_file_path(
    dwarf: &Dwarf<DwarfReader<'_>>,
    unit: &Unit<DwarfReader<'_>>,
    header: &gimli::LineProgramHeader<DwarfReader<'_>>,
    entry: &gimli::FileEntry<DwarfReader<'_>>,
    comp_dir: &str,
) -> String {
    let name = dwarf
        .attr_string(unit, entry.path_name())
        .ok()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name.is_empty() {
        return String::new();
    }
    if is_target_path_absolute(&name) {
        return name;
    }
    let dir = entry
        .directory(header)
        .and_then(|attr| dwarf.attr_string(unit, attr).ok())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let sep = if (dir.contains('\\') && !dir.contains('/'))
        || (dir.is_empty() && comp_dir.contains('\\') && !comp_dir.contains('/'))
    {
        '\\'
    } else {
        '/'
    };

    if is_target_path_absolute(&dir) {
        format!("{}{sep}{name}", dir.trim_end_matches(['/', '\\']))
    } else if !dir.is_empty() && !comp_dir.is_empty() {
        format!(
            "{}{sep}{}{sep}{name}",
            comp_dir.trim_end_matches(['/', '\\']),
            dir.trim_matches(['/', '\\'])
        )
    } else if !dir.is_empty() {
        format!("{}{sep}{name}", dir.trim_end_matches(['/', '\\']))
    } else if !comp_dir.is_empty() {
        format!("{}{sep}{name}", comp_dir.trim_end_matches(['/', '\\']))
    } else {
        name
    }
}

#[derive(Clone, Copy)]
struct ResolvedDieRef {
    name_id: u32,
    decl_file: u32,
    decl_line: u32,
}

fn parse_unit_functions(
    dwarf: &Dwarf<DwarfReader<'_>>,
    unit: &Unit<DwarfReader<'_>>,
    unit_files: &[u32],
    builder: &mut IndexBuilder,
    out: &mut DwarfRanges,
    order: &mut u32,
    budget: &ParseBudget,
) -> Result<(), SymbolError> {
    let mut name_cache: foldhash::HashMap<usize, ResolvedDieRef> = foldhash::HashMap::default();
    let mut entries = unit.entries();
    let mut stack: Vec<(isize, ChainId)> = Vec::new();
    let mut die_count = 0_usize;

    while let Ok(Some(entry)) = entries.next_dfs() {
        die_count += 1;
        if die_count > budget.max_dies_per_unit || out.ranges.len() >= budget.max_spans {
            break;
        }
        let depth = entry.depth();
        while stack.last().is_some_and(|(d, _)| *d >= depth) {
            stack.pop();
        }

        let tag = entry.tag();
        if tag != gimli::DW_TAG_subprogram && tag != gimli::DW_TAG_inlined_subroutine {
            continue;
        }
        if stack.len() >= budget.max_inline_depth {
            continue;
        }

        let resolved =
            resolve_die_info(dwarf, unit, entry, unit_files, builder, &mut name_cache, 0)?;
        if resolved.name_id == NO_INDEX {
            continue;
        }

        let func_id = builder.intern_function_by_name_id(
            resolved.name_id,
            resolved.decl_file,
            resolved.decl_line,
        )?;
        let (call_file, call_line) = if tag == gimli::DW_TAG_inlined_subroutine {
            let cf = entry
                .attr_value(gimli::DW_AT_call_file)
                .and_then(attr_file_index)
                .and_then(|idx| unit_files.get(idx).copied())
                .unwrap_or(NO_INDEX);
            let cl = entry
                .attr_value(gimli::DW_AT_call_line)
                .and_then(|v| v.udata_value())
                .map_or(0, |v| u32::try_from(v).unwrap_or(u32::MAX));
            (cf, cl)
        } else {
            (NO_INDEX, 0)
        };

        let frame = InlineFrame {
            function: func_id,
            call_file,
            call_line,
        };
        let chain = out.chains.intern(frame, stack.last().map(|&(_, id)| id))?;
        stack.push((depth, chain));

        if let Ok(mut ranges) = dwarf.die_ranges(unit, entry) {
            let chain_depth = u32::try_from(stack.len()).unwrap_or(u32::MAX);
            while let Ok(Some(range)) = ranges.next() {
                if range.end <= range.begin || range.begin == 0 {
                    continue;
                }
                if out.ranges.len() >= budget.max_spans {
                    break;
                }
                *order = order.saturating_add(1);
                out.ranges.push(RawRange {
                    start: range.begin,
                    end: range.end,
                    depth: chain_depth,
                    order: *order,
                    chain,
                });
            }
        }
    }

    Ok(())
}

fn resolve_die_info<'a>(
    dwarf: &Dwarf<DwarfReader<'a>>,
    unit: &Unit<DwarfReader<'a>>,
    entry: &DebuggingInformationEntry<DwarfReader<'a>>,
    unit_files: &[u32],
    builder: &mut IndexBuilder,
    cache: &mut foldhash::HashMap<usize, ResolvedDieRef>,
    recursion: u8,
) -> Result<ResolvedDieRef, SymbolError> {
    let offset = entry.offset().0;
    if let Some(&cached) = cache.get(&offset) {
        return Ok(cached);
    }
    if recursion >= 8 {
        return Ok(ResolvedDieRef {
            name_id: NO_INDEX,
            decl_file: NO_INDEX,
            decl_line: 0,
        });
    }

    let mut name_id = if let Some(raw) = attr_str_cow(dwarf, unit, entry, gimli::DW_AT_linkage_name)
        .or_else(|| attr_str_cow(dwarf, unit, entry, gimli::DW_AT_MIPS_linkage_name))
    {
        if raw.is_empty() {
            NO_INDEX
        } else {
            let demangled = demangle_symbol_cow(&raw);
            builder.intern_string(&demangled)?
        }
    } else if let Some(raw) = attr_str_cow(dwarf, unit, entry, gimli::DW_AT_name) {
        if raw.is_empty() {
            NO_INDEX
        } else {
            builder.intern_string(&raw)?
        }
    } else {
        NO_INDEX
    };

    let mut decl_file = entry
        .attr_value(gimli::DW_AT_decl_file)
        .and_then(attr_file_index)
        .and_then(|idx| unit_files.get(idx).copied())
        .unwrap_or(NO_INDEX);
    let mut decl_line = entry
        .attr_value(gimli::DW_AT_decl_line)
        .and_then(|v| v.udata_value())
        .map_or(0, |v| u32::try_from(v).unwrap_or(u32::MAX));

    if name_id == NO_INDEX || decl_file == NO_INDEX {
        for ref_attr in [gimli::DW_AT_abstract_origin, gimli::DW_AT_specification] {
            if let Some(AttributeValue::UnitRef(UnitOffset(target))) = entry.attr_value(ref_attr)
                && target != offset
                && let Ok(target_entry) = unit.entry(UnitOffset(target))
            {
                let parent = resolve_die_info(
                    dwarf,
                    unit,
                    &target_entry,
                    unit_files,
                    builder,
                    cache,
                    recursion + 1,
                )?;
                if name_id == NO_INDEX {
                    name_id = parent.name_id;
                }
                if decl_file == NO_INDEX {
                    decl_file = parent.decl_file;
                }
                if decl_line == 0 {
                    decl_line = parent.decl_line;
                }
            }
        }
    }

    let resolved = ResolvedDieRef {
        name_id,
        decl_file,
        decl_line,
    };
    cache.insert(offset, resolved);
    Ok(resolved)
}

fn attr_str_cow<'a>(
    dwarf: &Dwarf<DwarfReader<'a>>,
    unit: &Unit<DwarfReader<'a>>,
    entry: &DebuggingInformationEntry<DwarfReader<'a>>,
    attr: gimli::DwAt,
) -> Option<Cow<'a, str>> {
    let val = entry.attr_value(attr)?;
    let s = dwarf.attr_string(unit, val).ok()?;
    Some(String::from_utf8_lossy(s.slice()))
}

fn attr_file_index(val: AttributeValue<DwarfReader<'_>>) -> Option<usize> {
    match val {
        AttributeValue::FileIndex(idx) => usize::try_from(idx).ok(),
        other => other
            .udata_value()
            .and_then(|idx| usize::try_from(idx).ok()),
    }
}
