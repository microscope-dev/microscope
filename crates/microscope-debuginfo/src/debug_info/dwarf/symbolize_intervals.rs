//! Computes piecewise-constant elementary address intervals `[start, end)` for
//! matched physical functions so the `.symbols` cache hits on any instruction
//! within a previously symbolized function.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::symbolize::{
    LazyLine, make_owned_line, pcs_in_range, resolve_elf_symbols_for_pcs, resolve_physical_name,
    resolve_qualified, unique_inline_chain,
};
use super::{FunctionMetadata, LineTables};
use crate::ModuleImage;
use crate::cache::symbols::CachedInterval;
use crate::profiler::OwnedLine;
use microscope_core::{CodeInstanceId, CodeInstanceKind, CodeRole, ImageAddress, SymbolInfo};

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
    reason = "shares already-resolved DWARF, line, ELF, and lazy unwind context from symbolize_bytes_with_cache"
)]
#[expect(
    clippy::too_many_lines,
    reason = "resolves line rows, inline chains, and ELF fallback across expanded function intervals"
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
            let mut iv_line_row: Vec<Option<u32>> = vec![None; starts.len()];
            for range in &line_tables.ranges {
                let row = range.row.get();
                for slot in iv_line_row
                    .get_mut(pcs_in_range(&starts, range.start.get(), range.end.get()))
                    .into_iter()
                    .flatten()
                {
                    *slot = Some(slot.map_or(row, |prev| prev.min(row)));
                }
            }

            let mut iv_phys: Vec<Option<CodeInstanceId>> = vec![None; starts.len()];
            let mut iv_inlines: Vec<Vec<CodeInstanceId>> = vec![Vec::new(); starts.len()];
            for ci in &meta.code_instances {
                for range in ci.ranges.iter() {
                    let slice = pcs_in_range(&starts, range.start.get(), range.end.get());
                    if slice.is_empty() {
                        continue;
                    }
                    match ci.kind {
                        CodeInstanceKind::OutOfLine => {
                            for slot in iv_phys.get_mut(slice).into_iter().flatten() {
                                *slot = Some(slot.map_or(ci.id, |prev| prev.min(ci.id)));
                            }
                        }
                        CodeInstanceKind::Inline { call_site: Some(_) } => {
                            for slot in iv_inlines.get_mut(slice).into_iter().flatten() {
                                if !slot.contains(&ci.id) {
                                    slot.push(ci.id);
                                }
                            }
                        }
                        CodeInstanceKind::Inline { call_site: None } => {}
                    }
                }
            }

            let iv_owned_syms = if existing.is_none() {
                let need_elf: Vec<ImageAddress> = starts
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &pc)| {
                        let needs = iv_phys
                            .get(i)
                            .copied()
                            .flatten()
                            .and_then(|ci_id| meta.code_instances.get(ci_id.index()))
                            .and_then(|ci| meta.functions.get(ci.function.index()))
                            .is_none_or(|f| f.linkage_name.is_none());
                        needs.then_some(pc)
                    })
                    .collect();
                (!need_elf.is_empty()).then(|| {
                    let mut syms = super::super::elf::load_symbols_for_pcs(
                        object,
                        dwarf_object,
                        &need_elf,
                        || {
                            get_owned_unwind().map_or_else(
                                Vec::new,
                                crate::image::unwind::Unwind::function_ranges,
                            )
                        },
                    );
                    syms.sort_by_key(|s| s.extent.map_or(u64::MAX, |ext| ext.range.start.get()));
                    syms
                })
            } else {
                None
            };
            let iv_elf_at: Vec<Option<&SymbolInfo>> = iv_owned_syms.as_ref().map_or_else(
                || vec![None; starts.len()],
                |syms| resolve_elf_symbols_for_pcs(syms, &starts),
            );

            for (i, &(start, end)) in elem.iter().enumerate() {
                let pc = ImageAddress::new(start);
                let source = iv_line_row.get(i).copied().flatten().and_then(|row_idx| {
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
                let phys_id = iv_phys.get(i).copied().flatten();
                let phys_fn = phys_id
                    .and_then(|ci_id| meta.code_instances.get(ci_id.index()))
                    .and_then(|ci| meta.functions.get(ci.function.index()));
                let elf_info: Option<(&str, Option<String>, CodeRole)> = existing.map_or_else(
                    || {
                        iv_elf_at.get(i).copied().flatten().map(|sym| {
                            (
                                sym.name.as_ref(),
                                microscope_core::demangle::demangle(&sym.name),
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
                let phys_disp: Option<Arc<str>> = phys_fn
                    .map(|func| resolve_physical_name(func, elf_info.as_ref().map(|(n, ..)| *n)));
                let mut out_lines = Vec::new();
                let mut cur_source = source;
                if let Some(candidates) = iv_inlines.get(i)
                    && !candidates.is_empty()
                    && let Some(chain) = unique_inline_chain(meta, candidates, pc, phys_id)
                {
                    let mut enclosing = phys_disp.clone();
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
                                file_path,
                            ));
                        }
                        cur_source = match &ci.kind {
                            CodeInstanceKind::Inline { call_site } => {
                                call_site.as_ref().and_then(|cs| {
                                    Some(LazyLine {
                                        file: file_path(cs.file)?,
                                        line: u32::try_from(cs.line.get()).unwrap_or(u32::MAX),
                                        column: cs.column.map_or(0, |c| {
                                            u32::try_from(c.get()).unwrap_or(u32::MAX)
                                        }),
                                    })
                                })
                            }
                            CodeInstanceKind::OutOfLine => None,
                        };
                    }
                }
                if let Some(func) = phys_fn {
                    let name = phys_disp.unwrap_or_else(|| {
                        resolve_physical_name(func, elf_info.as_ref().map(|(n, ..)| *n))
                    });
                    out_lines.push(make_owned_line(
                        name,
                        func.role,
                        func.declaration.as_ref(),
                        cur_source.as_ref(),
                        file_path,
                    ));
                }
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
