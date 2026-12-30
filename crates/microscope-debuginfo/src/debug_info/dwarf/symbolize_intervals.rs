//! Computes piecewise-constant elementary address intervals `[start, end)` for
//! matched physical functions so the `.symbols` cache hits on any instruction
//! within a previously symbolized function.

use std::collections::{BTreeMap, BTreeSet};

use super::symbolize::{
    elf_symbol_info, load_missing_elf_symbols, resolve_best_line_rows, resolve_code_instances,
    resolve_elf_symbols_for_pcs, resolve_pc_lines,
};
use super::{FunctionMetadata, LineTables};
use crate::ModuleImage;
use crate::cache::symbols::CachedInterval;
use crate::profiler::OwnedLine;
use microscope_core::{CodeInstanceId, CodeInstanceKind, ImageAddress, SymbolInfo};

const MAX_EXPANDED_INTERVALS: usize = 16_384;

/// Returns sorted, non-overlapping half-open `(start, end)` intervals covering
/// the matched physical functions such that line table row, physical function,
/// and inline chain are constant across every byte of each interval.
fn elementary_function_intervals(
    meta: &FunctionMetadata,
    line_tables: &LineTables,
    matched_physical: &BTreeSet<CodeInstanceId>,
) -> Vec<(u64, u64)> {
    if matched_physical.is_empty() {
        return Vec::new();
    }

    let mut out_of_line: Vec<(u64, u64, CodeInstanceId)> = Vec::new();
    let mut inline_ranges: Vec<(u64, u64)> = Vec::new();
    for ci in &meta.code_instances {
        match ci.kind {
            CodeInstanceKind::OutOfLine => {
                for r in ci.ranges.iter() {
                    if r.start.get() < r.end.get() {
                        out_of_line.push((r.start.get(), r.end.get(), ci.id));
                    }
                }
            }
            CodeInstanceKind::Inline { call_site: Some(_) } => {
                for r in ci.ranges.iter() {
                    if r.start.get() < r.end.get() {
                        inline_ranges.push((r.start.get(), r.end.get()));
                    }
                }
            }
            CodeInstanceKind::Inline { call_site: None } => {}
        }
    }
    inline_ranges.sort_unstable();

    let mut line_bounds: Vec<(u64, u64)> = line_tables
        .ranges
        .iter()
        .filter_map(|r| (r.start.get() < r.end.get()).then_some((r.start.get(), r.end.get())))
        .collect();
    line_bounds.sort_unstable();

    let mut intervals: Vec<(u64, u64)> = Vec::new();
    let mut splits: Vec<u64> = Vec::new();

    for &ci_id in matched_physical {
        let Some(ci) = meta.code_instances.get(ci_id.index()) else {
            continue;
        };
        if ci.kind != CodeInstanceKind::OutOfLine {
            continue;
        }
        let overlaps_other = ci.ranges.iter().any(|r| {
            let (s, e) = (r.start.get(), r.end.get());
            out_of_line
                .iter()
                .any(|&(os, oe, oid)| oid != ci_id && os < e && s < oe)
        });
        if overlaps_other {
            continue;
        }

        for r in ci.ranges.iter() {
            let (start, end) = (r.start.get(), r.end.get());
            if start >= end {
                continue;
            }
            splits.clear();
            splits.push(start);
            splits.push(end);

            for &(ls, le) in &line_bounds {
                if ls >= end {
                    break;
                }
                if le > start {
                    splits.push(ls.max(start));
                    splits.push(le.min(end));
                }
            }

            for &(is, ie) in &inline_ranges {
                if is >= end {
                    break;
                }
                if ie > start {
                    splits.push(is.max(start));
                    splits.push(ie.min(end));
                }
            }

            splits.sort_unstable();
            splits.dedup();
            if intervals
                .len()
                .saturating_add(splits.len().saturating_sub(1))
                > MAX_EXPANDED_INTERVALS
            {
                return intervals;
            }
            for pair in splits.windows(2) {
                if let [a, b] = *pair
                    && a < b
                {
                    intervals.push((a, b));
                }
            }
        }
    }

    intervals.sort_unstable();
    intervals
}

/// Builds cache intervals for all matched physical functions plus single-PC
/// entries for any ELF-only or unnamed PCs not covered by expanded intervals.
#[expect(
    clippy::too_many_arguments,
    reason = "shares already-resolved DWARF, line, ELF, and lazy unwind context from finish_symbolize"
)]
pub(super) fn build_cache_intervals<'a, 'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    dwarf_object: Option<&object::File<'_>>,
    existing: Option<&ModuleImage>,
    function_metadata: Option<&FunctionMetadata>,
    line_tables: &LineTables,
    physical_ci: &[Option<CodeInstanceId>],
    lines_by_pc: &BTreeMap<ImageAddress, Vec<OwnedLine>>,
    file_path: &impl Fn(microscope_core::SourceFileId) -> Option<String>,
    get_owned_unwind: &impl Fn() -> Option<&'a crate::image::unwind::Unwind>,
) -> Vec<CachedInterval> {
    let mut fresh_intervals = Vec::new();
    let mut expanded_ranges: Vec<(u64, u64)> = Vec::new();

    if let Some(meta) = function_metadata {
        let matched_physical: BTreeSet<CodeInstanceId> =
            physical_ci.iter().copied().flatten().collect();
        let elem = elementary_function_intervals(meta, line_tables, &matched_physical);
        if !elem.is_empty() {
            let starts: Vec<ImageAddress> =
                elem.iter().map(|&(s, _)| ImageAddress::new(s)).collect();
            let iv_line_row = resolve_best_line_rows(line_tables, &starts);
            let (iv_phys, iv_inlines) = resolve_code_instances(Some(meta), &starts);
            let iv_owned_syms = load_missing_elf_symbols(
                object,
                dwarf_object,
                existing,
                Some(meta),
                &iv_phys,
                &starts,
                get_owned_unwind,
            );
            let iv_elf_at: Vec<Option<&SymbolInfo>> = iv_owned_syms.as_ref().map_or_else(
                || vec![None; starts.len()],
                |syms| resolve_elf_symbols_for_pcs(syms, &starts),
            );

            for (i, &(start, end)) in elem.iter().enumerate() {
                let pc = ImageAddress::new(start);
                let elf_sym = elf_symbol_info(existing, &iv_elf_at, i, pc);
                let (out_lines, _, _) = resolve_pc_lines(
                    Some(meta),
                    line_tables,
                    iv_line_row.get(i).copied().flatten(),
                    iv_phys.get(i).copied().flatten(),
                    iv_inlines.get(i).map(Vec::as_slice),
                    pc,
                    elf_sym.as_ref(),
                    file_path,
                );
                expanded_ranges.push((start, end));
                fresh_intervals.push(CachedInterval {
                    start,
                    end,
                    lines: out_lines,
                });
            }
        }
    }

    for (&pc, lines) in lines_by_pc {
        let addr = pc.get();
        let pos = expanded_ranges.partition_point(|&(s, _)| s <= addr);
        let covered = pos
            .checked_sub(1)
            .and_then(|idx| expanded_ranges.get(idx))
            .is_some_and(|&(_, e)| addr < e);
        if !covered && let Some(end) = addr.checked_add(1) {
            fresh_intervals.push(CachedInterval {
                start: addr,
                end,
                lines: lines.clone(),
            });
        }
    }

    fresh_intervals
}
