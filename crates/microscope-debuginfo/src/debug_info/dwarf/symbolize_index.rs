//! Accelerator tables (`.gdb_index`, `.debug_aranges`), root-DIE CU range
//! filtering, and scoped `pread`/byte-slice ELF section loading for demand-driven
//! DWARF symbolication.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::path::Path;

use gimli::{DwarfSections, RunTimeEndian, SectionId};
use object::Object as _;

use super::super::compressed::SectionReadMode;
use super::{
    DwarfError, LoadLimits, Reader, Sections, check_object, is_runtime_binary, parse_object,
    parse_object_ref,
};
use microscope_core::ImageAddress;

pub(super) type SectionMap<'data> = std::collections::HashMap<SectionId, Cow<'data, [u8]>>;

/// Minimal sections needed to enumerate CU headers and filter address ranges.
const FILTER_SECTIONS: &[SectionId] = &[
    SectionId::DebugInfo,
    SectionId::DebugAbbrev,
    SectionId::DebugAddr,
    SectionId::DebugRanges,
    SectionId::DebugRngLists,
];

/// Non-line detail sections needed once matched CUs are selected.
const STRING_SECTIONS: &[SectionId] = &[
    SectionId::DebugStr,
    SectionId::DebugStrOffsets,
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

#[derive(Clone, Copy)]
pub(super) enum ElfSource<'a> {
    Bytes(&'a [u8]),
    File(&'a std::fs::File, u64),
}

pub(super) struct HeaderProbe {
    pub(super) is_runtime: bool,
    pub(super) endian: RunTimeEndian,
    pub(super) separate: Option<super::super::separate::DebugFile>,
    pub(super) rejected: Option<(super::super::separate::DebugFile, String)>,
    pub(super) supplementary: super::Supplementary,
    pub(super) exec_ranges: Vec<microscope_core::AddressRange<ImageAddress>>,
    pub(super) has_debug_info: bool,
    pub(super) has_debug_map: bool,
}

fn probe_object<'data, R: object::ReadRef<'data>>(
    path: &Path,
    object: &object::File<'data, R>,
    search: &super::super::DebugFileSearch,
) -> std::result::Result<HeaderProbe, DwarfError> {
    check_object(object)?;
    let is_runtime = is_runtime_binary(object, search.extensions());
    let endian = if object.is_little_endian() {
        RunTimeEndian::Little
    } else {
        RunTimeEndian::Big
    };
    if is_runtime {
        return Ok(HeaderProbe {
            is_runtime: true,
            endian,
            separate: None,
            rejected: None,
            supplementary: super::Supplementary::None,
            exec_ranges: Vec::new(),
            has_debug_info: false,
            has_debug_map: false,
        });
    }
    let super::super::separate::Search {
        found: separate,
        rejected,
    } = search.find(path, object);
    let supplementary = separate.as_ref().map_or_else(
        || search.supplementary(path, object),
        |file| {
            super::parse_object(file.data.as_slice()).map_or(super::Supplementary::None, |debug| {
                search.supplementary(&file.path, &debug)
            })
        },
    );
    let has_debug_info = super::super::separate::has_dwarf(object);
    let has_debug_map = !has_debug_info
        && separate.is_none()
        && object.format() == object::BinaryFormat::MachO
        && super::debug_map::parse(object).is_some();
    Ok(HeaderProbe {
        is_runtime: false,
        endian,
        separate,
        rejected,
        supplementary,
        exec_ranges: super::super::elf::executable_ranges(object),
        has_debug_info,
        has_debug_map,
    })
}

impl<'a> ElfSource<'a> {
    pub(super) fn probe(
        self,
        path: &Path,
        search: &super::super::DebugFileSearch,
    ) -> std::result::Result<HeaderProbe, DwarfError> {
        match self {
            Self::Bytes(data) => probe_object(path, &parse_object(data)?, search),
            Self::File(file, len) => {
                let cache = super::super::elf_file::read_cache(file, len);
                probe_object(path, &parse_object_ref(&cache, len)?, search)
            }
        }
    }

    pub(super) fn read_all(self) -> std::result::Result<Cow<'a, [u8]>, DwarfError> {
        match self {
            Self::Bytes(data) => Ok(Cow::Borrowed(data)),
            Self::File(file, len) => Ok(Cow::Owned(super::super::elf_file::read_all(file, len)?)),
        }
    }

    /// Reads `.gdb_index` if present without touching `.debug_info`.
    pub(super) fn load_gdb_index(
        self,
        limits: LoadLimits,
    ) -> std::result::Result<Option<Cow<'a, [u8]>>, DwarfError> {
        match self {
            Self::Bytes(data) => {
                let object = parse_object(data)?;
                let Some(section) = object.section_by_name(".gdb_index") else {
                    return Ok(None);
                };
                Ok(Some(super::super::compressed::read_one(
                    Some(section),
                    limits.most_decompressed,
                )?))
            }
            Self::File(file, len) => {
                let cache = super::super::elf_file::read_cache(file, len);
                let object = parse_object_ref(&cache, len)?;
                let Some(section) = object.section_by_name(".gdb_index") else {
                    return Ok(None);
                };
                let bytes =
                    super::super::compressed::read_one(Some(section), limits.most_decompressed)?;
                Ok(Some(Cow::Owned(bytes.into_owned())))
            }
        }
    }

    /// Loads `FILTER_SECTIONS` (optionally truncating `.debug_info` to `info_prefix`
    /// uncompressed bytes) and `.debug_aranges` (only when `info_prefix` is `None`).
    pub(super) fn load_filter_sections(
        self,
        info_prefix: Option<u64>,
        limits: LoadLimits,
    ) -> std::result::Result<(SectionMap<'a>, Cow<'a, [u8]>), DwarfError> {
        match self {
            Self::Bytes(data) => {
                load_filter_sections_ref(&parse_object(data)?, info_prefix, limits)
            }
            Self::File(file, len) => {
                let cache = super::super::elf_file::read_cache(file, len);
                let object = parse_object_ref(&cache, len)?;
                let (map, aranges) = load_filter_sections_ref(&object, info_prefix, limits)?;
                let owned_map = map
                    .into_iter()
                    .map(|(id, cow)| (id, Cow::Owned(cow.into_owned())))
                    .collect();
                Ok((owned_map, Cow::Owned(aranges.into_owned())))
            }
        }
    }

    /// Loads string sections and `.debug_line` (prefix-truncated through the
    /// end of the line program at `max_stmt_list`, or skipped completely when
    /// `max_stmt_list` is `None`).
    pub(super) fn load_detail_sections(
        self,
        max_stmt_list: Option<u64>,
        little_endian: bool,
        limits: LoadLimits,
    ) -> std::result::Result<SectionMap<'a>, DwarfError> {
        match self {
            Self::Bytes(data) => {
                load_detail_sections_ref(&parse_object(data)?, max_stmt_list, little_endian, limits)
            }
            Self::File(file, len) => {
                let cache = super::super::elf_file::read_cache(file, len);
                let object = parse_object_ref(&cache, len)?;
                let map = load_detail_sections_ref(&object, max_stmt_list, little_endian, limits)?;
                Ok(map
                    .into_iter()
                    .map(|(id, cow)| (id, Cow::Owned(cow.into_owned())))
                    .collect())
            }
        }
    }
}

fn load_filter_sections_ref<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    info_prefix: Option<u64>,
    limits: LoadLimits,
) -> std::result::Result<(SectionMap<'data>, Cow<'data, [u8]>), DwarfError> {
    let mut requests = Vec::with_capacity(FILTER_SECTIONS.len() + 1);
    for &id in FILTER_SECTIONS {
        let mode = match (id, info_prefix) {
            (SectionId::DebugInfo, Some(len)) => SectionReadMode::Prefix(len),
            _ => SectionReadMode::Full,
        };
        requests.push((object.section_by_name(id.name()), mode));
    }
    if info_prefix.is_none() {
        requests.push((
            object.section_by_name(".debug_aranges"),
            SectionReadMode::Full,
        ));
    }

    let mut data = super::super::compressed::read_mixed(requests, limits.most_decompressed)?;
    let aranges = if info_prefix.is_none() {
        data.pop().unwrap_or(Cow::Borrowed(&[][..]))
    } else {
        Cow::Borrowed(&[][..])
    };
    let loaded = FILTER_SECTIONS.iter().copied().zip(data).collect();
    Ok((loaded, aranges))
}

fn load_detail_sections_ref<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    max_stmt_list: Option<u64>,
    little_endian: bool,
    limits: LoadLimits,
) -> std::result::Result<SectionMap<'data>, DwarfError> {
    let mut requests = Vec::with_capacity(STRING_SECTIONS.len() + 1);
    for &id in STRING_SECTIONS {
        requests.push((object.section_by_name(id.name()), SectionReadMode::Full));
    }
    if let Some(max_off) = max_stmt_list {
        requests.push((
            object.section_by_name(SectionId::DebugLine.name()),
            SectionReadMode::DwarfLinePrefix {
                max_stmt_list: max_off,
                little_endian,
            },
        ));
    }

    let mut data = super::super::compressed::read_mixed(requests, limits.most_decompressed)?;
    let debug_line = if max_stmt_list.is_some() {
        data.pop()
    } else {
        None
    };
    let mut loaded: SectionMap<'data> = STRING_SECTIONS.iter().copied().zip(data).collect();
    if let Some(line) = debug_line {
        loaded.insert(SectionId::DebugLine, line);
    }
    Ok(loaded)
}

pub(super) fn load_symbolize_sections<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
    limits: LoadLimits,
) -> std::result::Result<Sections<'data>, DwarfError> {
    let found: Vec<_> = SYMBOLIZE_SECTIONS
        .iter()
        .map(|id| object.section_by_name(id.name()))
        .collect();
    let data = super::super::compressed::read(found, limits.most_decompressed)?;
    let mut loaded: SectionMap<'data> = SYMBOLIZE_SECTIONS.iter().copied().zip(data).collect();
    DwarfSections::load(|id| Ok::<_, DwarfError>(loaded.remove(&id).unwrap_or(Cow::Borrowed(&[]))))
}

#[inline]
fn any_pc_in_range(pcs: &[ImageAddress], start: u64, end: u64) -> bool {
    if start >= end {
        return false;
    }
    let idx = pcs.partition_point(|pc| pc.get() < start);
    pcs.get(idx).is_some_and(|pc| pc.get() < end)
}

/// Result of consulting `.gdb_index` against sorted `pcs`.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct GdbIndexMatch {
    /// `.debug_info` offsets of CUs whose indexed address ranges intersect `pcs`.
    pub(super) matched_cu_offsets: BTreeSet<usize>,
    /// Minimum `.debug_info` prefix length covering every matched CU (`0` if empty).
    pub(super) max_cu_end: u64,
}

fn read_le_u32(data: &[u8], at: usize) -> Option<u32> {
    let bytes: [u8; 4] = data.get(at..at.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_le_bytes(bytes))
}

fn read_le_u64(data: &[u8], at: usize) -> Option<u64> {
    let bytes: [u8; 8] = data.get(at..at.checked_add(8)?)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

/// Parses `.gdb_index` (versions 7–9) to identify matching CU `.debug_info`
/// offsets and the maximum CU end offset without decompressing `.debug_info`.
///
/// Returns `None` if the section is corrupt, unsupported, or has an empty
/// address area (in which case the caller falls back to normal CU scanning).
pub(super) fn parse_gdb_index_matches(data: &[u8], pcs: &[ImageAddress]) -> Option<GdbIndexMatch> {
    if data.len() < 24 {
        return None;
    }
    let version = read_le_u32(data, 0)?;
    if !matches!(version, 7..=9) {
        return None;
    }
    let cu_list_off = usize::try_from(read_le_u32(data, 4)?).ok()?;
    let types_cu_off = usize::try_from(read_le_u32(data, 8)?).ok()?;
    let addr_area_off = usize::try_from(read_le_u32(data, 12)?).ok()?;
    let symtab_off = usize::try_from(read_le_u32(data, 16)?).ok()?;
    let const_pool_off = usize::try_from(read_le_u32(data, 20)?).ok()?;

    if cu_list_off < 24
        || cu_list_off > types_cu_off
        || types_cu_off > addr_area_off
        || addr_area_off > symtab_off
        || symtab_off > const_pool_off
        || const_pool_off > data.len()
    {
        return None;
    }

    let cu_bytes = types_cu_off - cu_list_off;
    let addr_bytes = symtab_off - addr_area_off;
    if cu_bytes == 0
        || !cu_bytes.is_multiple_of(16)
        || addr_bytes == 0
        || !addr_bytes.is_multiple_of(20)
    {
        return None;
    }
    let cu_count = cu_bytes / 16;
    let addr_count = addr_bytes / 20;

    let mut matched_cu_offsets = BTreeSet::new();
    let mut max_cu_end = 0u64;

    for i in 0..addr_count {
        let base = addr_area_off + i * 20;
        let low = read_le_u64(data, base)?;
        let high = read_le_u64(data, base + 8)?;
        if !any_pc_in_range(pcs, low, high) {
            continue;
        }
        let cu_idx = usize::try_from(read_le_u32(data, base + 16)?).ok()?;
        if cu_idx >= cu_count {
            // Invalid or type-unit index: conservatively bail out to full scan.
            return None;
        }
        let cu_entry = cu_list_off + cu_idx * 16;
        let cu_off = read_le_u64(data, cu_entry)?;
        let cu_len = read_le_u64(data, cu_entry + 8)?;
        let cu_end = cu_off.checked_add(cu_len)?;
        matched_cu_offsets.insert(usize::try_from(cu_off).ok()?);
        max_cu_end = max_cu_end.max(cu_end);
    }

    Some(GdbIndexMatch {
        matched_cu_offsets,
        max_cu_end,
    })
}

/// Scans `.debug_aranges` to find covered CUs and which ones intersect `pcs`.
pub(super) fn scan_aranges(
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
pub(super) fn cu_header_matches_pcs<'data>(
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

    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_gdb_index(version: u32, cus: &[(u64, u64)], addrs: &[(u64, u64, u32)]) -> Vec<u8> {
        let cu_list_off = 24u32;
        let types_cu_off = cu_list_off + u32::try_from(cus.len() * 16).expect("cu bytes");
        let addr_area_off = types_cu_off;
        let symtab_off = addr_area_off + u32::try_from(addrs.len() * 20).expect("addr bytes");
        let const_pool_off = symtab_off;

        let mut out = Vec::new();
        out.extend_from_slice(&version.to_le_bytes());
        out.extend_from_slice(&cu_list_off.to_le_bytes());
        out.extend_from_slice(&types_cu_off.to_le_bytes());
        out.extend_from_slice(&addr_area_off.to_le_bytes());
        out.extend_from_slice(&symtab_off.to_le_bytes());
        out.extend_from_slice(&const_pool_off.to_le_bytes());
        for &(off, len) in cus {
            out.extend_from_slice(&off.to_le_bytes());
            out.extend_from_slice(&len.to_le_bytes());
        }
        for &(low, high, cu_idx) in addrs {
            out.extend_from_slice(&low.to_le_bytes());
            out.extend_from_slice(&high.to_le_bytes());
            out.extend_from_slice(&cu_idx.to_le_bytes());
        }
        out
    }

    #[test]
    fn gdb_index_matches_cus_computes_prefix_end_and_rejects_malformed() {
        let data = build_gdb_index(
            8,
            &[(0, 100), (100, 250), (350, 500)],
            &[
                (0x1000, 0x1100, 0),
                (0x2000, 0x2200, 1),
                (0x3000, 0x3300, 2),
            ],
        );

        let hit_cu0 =
            parse_gdb_index_matches(&data, &[ImageAddress::new(0x1050)]).expect("valid index");
        assert_eq!(hit_cu0.matched_cu_offsets, BTreeSet::from([0]));
        assert_eq!(hit_cu0.max_cu_end, 100);

        let hit_cu01 = parse_gdb_index_matches(
            &data,
            &[ImageAddress::new(0x10ff), ImageAddress::new(0x2100)],
        )
        .expect("valid index");
        assert_eq!(hit_cu01.matched_cu_offsets, BTreeSet::from([0, 100]));
        assert_eq!(hit_cu01.max_cu_end, 350);

        // Half-open boundary miss returns empty set with 0 prefix end.
        let miss =
            parse_gdb_index_matches(&data, &[ImageAddress::new(0x1100)]).expect("valid index");
        assert!(miss.matched_cu_offsets.is_empty());
        assert_eq!(miss.max_cu_end, 0);

        // Unsupported version, empty address area, and out-of-range cu_idx return None.
        let bad_ver = build_gdb_index(6, &[(0, 100)], &[(0x1000, 0x1100, 0)]);
        assert!(parse_gdb_index_matches(&bad_ver, &[ImageAddress::new(0x1050)]).is_none());

        let empty_addrs = build_gdb_index(8, &[(0, 100)], &[]);
        assert!(parse_gdb_index_matches(&empty_addrs, &[ImageAddress::new(0x1050)]).is_none());

        let bad_idx = build_gdb_index(8, &[(0, 100)], &[(0x1000, 0x1100, 5)]);
        assert!(parse_gdb_index_matches(&bad_idx, &[ImageAddress::new(0x1050)]).is_none());
    }
}
