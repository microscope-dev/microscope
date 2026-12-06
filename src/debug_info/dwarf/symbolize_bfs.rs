//! Targeted cross-CU BFS for demand-driven DWARF symbolication.
//!
//! Wave 0 seeds only DIEs whose address ranges intersect sampled PCs; wave 1+
//! inspects only the exact referenced DIE offsets via `unit.entry(offset)` so
//! cold functions in pulled-in CUs never trigger transitive `ThinLTO` fan-out.

use std::collections::{BTreeMap, BTreeSet};

use rayon::prelude::*;

use super::{DieWalk, DwarfError, Reader, first_error, unit_failure};
use crate::ImageAddress;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum OutwardTarget {
    /// Specific DIE referenced via `DW_AT_abstract_origin`,
    /// `DW_AT_specification`, or Rust `DW_AT_type`.
    Die(gimli::DebugInfoOffset),
    /// Entire partial/compile unit pulled in via `DW_TAG_imported_unit`.
    ImportedUnit(gimli::DebugInfoOffset),
    /// Reference into the `dwz` supplementary DWARF file.
    Supplementary,
}

#[inline]
fn any_pc_in_range(pcs: &[ImageAddress], start: u64, end: u64) -> bool {
    if start >= end {
        return false;
    }
    let idx = pcs.partition_point(|pc| pc.get() < start);
    pcs.get(idx).is_some_and(|pc| pc.get() < end)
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
    while let Ok(Some(range)) = iter.next() {
        if any_pc_in_range(pcs, range.begin, range.end) {
            return true;
        }
    }
    false
}

fn unit_is_rust(unit: &gimli::Unit<Reader<'_>>) -> bool {
    let mut entries = unit.entries();
    entries.next_dfs().ok().flatten().is_some_and(|root| {
        matches!(
            root.attr_value(gimli::DW_AT_language),
            Some(gimli::AttributeValue::Language(gimli::DW_LANG_Rust))
        )
    })
}

fn collect_die_attr_refs<'data>(
    unit: &gimli::Unit<Reader<'data>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    is_rust: bool,
    local_work: &mut Vec<gimli::UnitOffset>,
    outward: &mut Vec<OutwardTarget>,
) {
    let is_import = entry.tag() == gimli::DW_TAG_imported_unit;
    let check_attrs: &[gimli::DwAt] = if is_import {
        &[gimli::DW_AT_import]
    } else if is_rust {
        &[
            gimli::DW_AT_abstract_origin,
            gimli::DW_AT_specification,
            gimli::DW_AT_type,
        ]
    } else {
        &[gimli::DW_AT_abstract_origin, gimli::DW_AT_specification]
    };

    for &attr in check_attrs {
        match entry.attr_value(attr) {
            Some(gimli::AttributeValue::UnitRef(local)) if !is_import => {
                local_work.push(local);
            }
            Some(gimli::AttributeValue::DebugInfoRef(offset)) => {
                if !is_import && let Some(local) = offset.to_unit_offset(&unit.header) {
                    local_work.push(local);
                } else if is_import {
                    outward.push(OutwardTarget::ImportedUnit(offset));
                } else {
                    outward.push(OutwardTarget::Die(offset));
                }
            }
            Some(gimli::AttributeValue::DebugInfoRefSup(_)) => {
                outward.push(OutwardTarget::Supplementary);
            }
            _ => {}
        }
    }
}

fn follow_local_die_refs(
    unit: &gimli::Unit<Reader<'_>>,
    seeds: Vec<gimli::UnitOffset>,
    is_rust: bool,
    outward: &mut Vec<OutwardTarget>,
) {
    let mut seen = BTreeSet::new();
    let mut work = seeds;
    while let Some(offset) = work.pop() {
        if !seen.insert(offset.0) {
            continue;
        }
        let Ok(entry) = unit.entry(offset) else {
            continue;
        };
        collect_die_attr_refs(unit, &entry, is_rust, &mut work, outward);
    }
}

fn scan_unit_outward_refs<'data>(
    dwarf: &gimli::Dwarf<Reader<'data>>,
    unit: &gimli::Unit<Reader<'data>>,
    pcs: &[ImageAddress],
    filter_by_pcs: bool,
) -> std::result::Result<Vec<OutwardTarget>, DwarfError> {
    let mut outward = Vec::new();
    let mut local_seeds = Vec::new();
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

        let is_import = die.tag == gimli::DW_TAG_imported_unit;
        if !is_import
            && !matches!(
                die.tag,
                gimli::DW_TAG_subprogram
                    | gimli::DW_TAG_inlined_subroutine
                    | gimli::DW_TAG_entry_point
            )
        {
            continue;
        }

        let entry = walk.decode()?;
        if filter_by_pcs && !is_import && !die_ranges_match_pcs(dwarf, unit, entry, pcs) {
            continue;
        }
        collect_die_attr_refs(unit, entry, is_rust, &mut local_seeds, &mut outward);
    }

    follow_local_die_refs(unit, local_seeds, is_rust, &mut outward);
    outward.sort_unstable();
    outward.dedup();
    Ok(outward)
}

fn follow_targeted_unit_refs(
    unit: &gimli::Unit<Reader<'_>>,
    targets: &[gimli::UnitOffset],
) -> Vec<OutwardTarget> {
    let is_rust = unit_is_rust(unit);
    let mut outward = Vec::new();
    follow_local_die_refs(unit, targets.to_vec(), is_rust, &mut outward);
    outward.sort_unstable();
    outward.dedup();
    outward
}

/// Runs demand-driven CU selection: wave 0 matches CUs intersecting `pcs`, and
/// wave 1+ follows only exact referenced DIE offsets (or `DW_TAG_imported_unit`
/// targets), returning `(selected_units, primary_unit_indices, needs_sup)`.
#[expect(
    clippy::too_many_lines,
    reason = "BFS coordinates full wave-0 scans, targeted DIE lookups, and imported-unit expansion"
)]
#[expect(
    clippy::type_complexity,
    reason = "internal helper returning loaded units, primary CU indices, and supplementary flag"
)]
pub(super) fn select_matched_units<'data>(
    raw_dwarf: &gimli::Dwarf<Reader<'data>>,
    all_headers: &[gimli::UnitHeader<Reader<'data>>],
    wave0_indices: BTreeSet<usize>,
    pcs: &[ImageAddress],
) -> std::result::Result<
    (
        Vec<(usize, gimli::Unit<Reader<'data>>)>,
        BTreeSet<usize>,
        bool,
    ),
    DwarfError,
> {
    let mut header_starts: Vec<(usize, usize)> = all_headers
        .iter()
        .enumerate()
        .filter_map(|(idx, header)| Some((header.debug_info_offset()?.0, idx)))
        .collect();
    header_starts.sort_unstable();

    let header_at = |offset: gimli::DebugInfoOffset| -> Option<(usize, gimli::UnitOffset)> {
        let after = header_starts.partition_point(|&(start, _)| start <= offset.0);
        let &(start, idx) = header_starts.get(after.checked_sub(1)?)?;
        let header = all_headers.get(idx)?;
        let within = offset.to_unit_offset(header)?;
        (offset.0 - start < header.length_including_self()).then_some((idx, within))
    };

    let mut primary_units = wave0_indices.clone();
    let mut full_scanned = BTreeSet::new();
    let mut visited_dies = BTreeSet::new();
    let mut loaded_units: BTreeMap<usize, gimli::Unit<Reader<'data>>> = BTreeMap::new();
    let mut needs_supplementary = false;

    let mut full_wave: Vec<(usize, bool)> =
        wave0_indices.into_iter().map(|idx| (idx, true)).collect();
    let mut target_wave: BTreeMap<usize, Vec<gimli::UnitOffset>> = BTreeMap::new();

    while !full_wave.is_empty() || !target_wave.is_empty() {
        let current_full = std::mem::take(&mut full_wave);
        let current_targets = std::mem::take(&mut target_wave);

        let full_batch: Vec<(usize, gimli::Unit<Reader<'data>>, Vec<OutwardTarget>)> = first_error(
            current_full
                .into_par_iter()
                .filter_map(|(idx, filter_by_pcs)| {
                    all_headers.get(idx).map(|h| (idx, *h, filter_by_pcs))
                })
                .map(|(idx, header, filter_by_pcs)| {
                    let unit = raw_dwarf.unit(header).map_err(|error| {
                        DwarfError::from(error).within(|| unit_failure(raw_dwarf, &header))
                    })?;
                    let refs = scan_unit_outward_refs(raw_dwarf, &unit, pcs, filter_by_pcs)?;
                    Ok::<_, DwarfError>((idx, unit, refs))
                })
                .collect(),
        )?;

        let missing_target_units: Vec<(usize, gimli::UnitHeader<Reader<'data>>)> = current_targets
            .keys()
            .filter(|idx| !loaded_units.contains_key(idx))
            .filter_map(|&idx| all_headers.get(idx).map(|&h| (idx, h)))
            .collect();
        let newly_loaded: Vec<(usize, gimli::Unit<Reader<'data>>)> = first_error(
            missing_target_units
                .into_par_iter()
                .map(|(idx, header)| {
                    let unit = raw_dwarf.unit(header).map_err(|error| {
                        DwarfError::from(error).within(|| unit_failure(raw_dwarf, &header))
                    })?;
                    Ok::<_, DwarfError>((idx, unit))
                })
                .collect(),
        )?;
        for (idx, unit) in newly_loaded {
            loaded_units.insert(idx, unit);
        }

        let target_refs: Vec<Vec<OutwardTarget>> = current_targets
            .into_iter()
            .collect::<Vec<_>>()
            .into_par_iter()
            .filter_map(|(idx, offsets)| {
                let unit = loaded_units.get(&idx)?;
                Some(follow_targeted_unit_refs(unit, &offsets))
            })
            .collect();

        let mut enqueue = |r: OutwardTarget| match r {
            OutwardTarget::Die(offset) => {
                if !visited_dies.insert(offset.0) {
                    return;
                }
                if let Some((target_idx, unit_offset)) = header_at(offset)
                    && !full_scanned.contains(&target_idx)
                {
                    target_wave.entry(target_idx).or_default().push(unit_offset);
                }
            }
            OutwardTarget::ImportedUnit(offset) => {
                if let Some((target_idx, _)) = header_at(offset)
                    && full_scanned.insert(target_idx)
                {
                    primary_units.insert(target_idx);
                    full_wave.push((target_idx, false));
                }
            }
            OutwardTarget::Supplementary => {
                needs_supplementary = true;
            }
        };

        for (idx, unit, refs) in full_batch {
            loaded_units.insert(idx, unit);
            for r in refs {
                enqueue(r);
            }
        }
        for refs in target_refs {
            for r in refs {
                enqueue(r);
            }
        }
    }

    Ok((
        loaded_units.into_iter().collect(),
        primary_units,
        needs_supplementary,
    ))
}

#[cfg(test)]
mod tests {
    use gimli::write::{
        Address, AttributeValue, DebugInfoRef, Dwarf, EndianVec, LineProgram, Sections, Unit,
    };
    use gimli::{Encoding, EndianSlice, Format, LittleEndian, RunTimeEndian};

    use super::*;

    #[test]
    fn targeted_bfs_does_not_pull_in_cold_transitive_units() {
        // Construct a 3-CU ThinLTO-like DWARF graph:
        // - CU0 has a sampled function `hot` at [0x1000, 0x1020) whose
        //   DW_AT_abstract_origin points to `hot_origin` in CU1.
        // - CU1 defines `hot_origin` AND an unrelated cold function `cold`
        //   whose DW_AT_abstract_origin points to `cold_origin` in CU2.
        // - CU2 defines `cold_origin`.
        // Targeted BFS for PC 0x1008 must select {CU0, CU1} (primary={CU0})
        // and MUST NOT pull in CU2.
        let encoding = Encoding {
            format: Format::Dwarf32,
            version: 4,
            address_size: 8,
        };
        let mut dwarf = Dwarf::new();

        // CU2: cold_origin
        let cu2 = dwarf.units.add(Unit::new(encoding, LineProgram::none()));
        let cu2_unit = dwarf.units.get_mut(cu2);
        let cu2_root = cu2_unit.root();
        let cold_origin = cu2_unit.add(cu2_root, gimli::DW_TAG_subprogram);
        cu2_unit.get_mut(cold_origin).set(
            gimli::DW_AT_name,
            AttributeValue::String(b"cold_origin".to_vec()),
        );

        // CU1: hot_origin + unrelated cold -> CU2::cold_origin
        let cu1 = dwarf.units.add(Unit::new(encoding, LineProgram::none()));
        let cu1_unit = dwarf.units.get_mut(cu1);
        let cu1_root = cu1_unit.root();
        let hot_origin = cu1_unit.add(cu1_root, gimli::DW_TAG_subprogram);
        cu1_unit.get_mut(hot_origin).set(
            gimli::DW_AT_name,
            AttributeValue::String(b"hot_origin".to_vec()),
        );
        let cold_fn = cu1_unit.add(cu1_root, gimli::DW_TAG_subprogram);
        cu1_unit.get_mut(cold_fn).set(
            gimli::DW_AT_abstract_origin,
            AttributeValue::DebugInfoRef(DebugInfoRef::Entry(cu2, cold_origin)),
        );

        // CU0: sampled hot [0x1000, 0x1020) -> CU1::hot_origin
        let cu0 = dwarf.units.add(Unit::new(encoding, LineProgram::none()));
        let cu0_unit = dwarf.units.get_mut(cu0);
        let cu0_root = cu0_unit.root();
        cu0_unit.get_mut(cu0_root).set(
            gimli::DW_AT_low_pc,
            AttributeValue::Address(Address::Constant(0x1000)),
        );
        cu0_unit
            .get_mut(cu0_root)
            .set(gimli::DW_AT_high_pc, AttributeValue::Udata(0x20));
        let hot_fn = cu0_unit.add(cu0_root, gimli::DW_TAG_subprogram);
        cu0_unit.get_mut(hot_fn).set(
            gimli::DW_AT_low_pc,
            AttributeValue::Address(Address::Constant(0x1000)),
        );
        cu0_unit
            .get_mut(hot_fn)
            .set(gimli::DW_AT_high_pc, AttributeValue::Udata(0x20));
        cu0_unit.get_mut(hot_fn).set(
            gimli::DW_AT_abstract_origin,
            AttributeValue::DebugInfoRef(DebugInfoRef::Entry(cu1, hot_origin)),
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
        let mut headers = Vec::new();
        let mut iter = read_dwarf.units();
        while let Some(header) = iter.next().expect("unit header") {
            headers.push(header);
        }
        assert_eq!(headers.len(), 3);

        // CU0 is index 2 (added third: CU2=0, CU1=1, CU0=2).
        let wave0: BTreeSet<usize> = std::iter::once(2).collect();
        let pcs = [ImageAddress::new(0x1008)];
        let (selected, primary, needs_sup) =
            select_matched_units(&read_dwarf, &headers, wave0, &pcs).expect("select units");

        let selected_indices: Vec<usize> = selected.into_iter().map(|(idx, _)| idx).collect();
        assert_eq!(
            selected_indices,
            vec![1, 2],
            "CU2 (index 0) must not be pulled in"
        );
        assert_eq!(primary, std::iter::once(2).collect());
        assert!(!needs_sup);
    }
}
