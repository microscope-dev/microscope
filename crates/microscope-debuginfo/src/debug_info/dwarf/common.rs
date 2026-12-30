//! Shared DWARF plumbing used by both the full image loader and demand-driven symbolication.

use std::path::Path;
use std::sync::Arc;

use gimli::RunTimeEndian;
use object::Object as _;

use super::{
    Binding, CacheOutcome, DebugInfo, ImageAddress, Reader, Supplementary, bind, parse_object,
};

pub(super) struct UnitRootAttrs<'data> {
    pub(super) has_root: bool,
    pub(super) name: Option<gimli::AttributeValue<Reader<'data>>>,
    pub(super) comp_dir: Option<gimli::AttributeValue<Reader<'data>>>,
    pub(super) stmt_list: Option<gimli::AttributeValue<Reader<'data>>>,
}

pub(super) fn parse_unit_skeleton<'data>(
    dwarf: &gimli::Dwarf<Reader<'data>>,
    header: gimli::UnitHeader<Reader<'data>>,
) -> gimli::Result<(gimli::Unit<Reader<'data>>, UnitRootAttrs<'data>)> {
    let abbreviations = dwarf.abbreviations(&header)?;
    let mut unit = gimli::Unit {
        abbreviations,
        name: None,
        comp_dir: None,
        low_pc: 0,
        str_offsets_base: gimli::DebugStrOffsetsBase::default_for_encoding_and_file(
            header.encoding(),
            dwarf.file_type,
        ),
        addr_base: gimli::DebugAddrBase(0),
        loclists_base: gimli::DebugLocListsBase::default_for_encoding_and_file(
            header.encoding(),
            dwarf.file_type,
        ),
        rnglists_base: gimli::DebugRngListsBase::default_for_encoding_and_file(
            header.encoding(),
            dwarf.file_type,
        ),
        line_program: None,
        dwo_id: match header.type_() {
            gimli::UnitType::Skeleton(dwo_id) | gimli::UnitType::SplitCompilation(dwo_id) => {
                Some(dwo_id)
            }
            _ => None,
        },
        header,
    };

    let mut attrs = UnitRootAttrs {
        has_root: false,
        name: None,
        comp_dir: None,
        stmt_list: None,
    };
    let mut low_pc = None;
    let mut entries = unit.header.entries(&unit.abbreviations);
    if entries.next_dfs()?.is_some()
        && let Some(root) = entries.current()
    {
        attrs.has_root = true;
        for attribute in root.attrs() {
            match (attribute.name(), attribute.value()) {
                (gimli::DW_AT_name, value) => attrs.name = Some(value),
                (gimli::DW_AT_comp_dir, value) => attrs.comp_dir = Some(value),
                (gimli::DW_AT_low_pc, value) => low_pc = Some(value),
                (gimli::DW_AT_stmt_list, value) => attrs.stmt_list = Some(value),
                (
                    gimli::DW_AT_str_offsets_base,
                    gimli::AttributeValue::DebugStrOffsetsBase(base),
                ) => unit.str_offsets_base = base,
                (gimli::DW_AT_str_offsets_base, gimli::AttributeValue::SecOffset(base)) => {
                    unit.str_offsets_base = gimli::DebugStrOffsetsBase(base);
                }
                (
                    gimli::DW_AT_addr_base | gimli::DW_AT_GNU_addr_base,
                    gimli::AttributeValue::DebugAddrBase(base),
                ) => unit.addr_base = base,
                (
                    gimli::DW_AT_addr_base | gimli::DW_AT_GNU_addr_base,
                    gimli::AttributeValue::SecOffset(base),
                ) => unit.addr_base = gimli::DebugAddrBase(base),
                (gimli::DW_AT_loclists_base, gimli::AttributeValue::DebugLocListsBase(base)) => {
                    unit.loclists_base = base;
                }
                (
                    gimli::DW_AT_rnglists_base | gimli::DW_AT_GNU_ranges_base,
                    gimli::AttributeValue::DebugRngListsBase(base),
                ) => unit.rnglists_base = base,
                (
                    gimli::DW_AT_rnglists_base | gimli::DW_AT_GNU_ranges_base,
                    gimli::AttributeValue::SecOffset(base),
                ) => unit.rnglists_base = gimli::DebugRngListsBase(base),
                (gimli::DW_AT_GNU_dwo_id, gimli::AttributeValue::DwoId(dwo_id))
                    if unit.dwo_id.is_none() =>
                {
                    unit.dwo_id = Some(dwo_id);
                }
                _ => {}
            }
        }
    }

    if let Some(value) = low_pc
        && let Some(address) = dwarf.attr_address(&unit, value)?
    {
        unit.low_pc = address;
    }

    Ok((unit, attrs))
}

#[inline]
pub(super) fn pcs_in_range(pcs: &[ImageAddress], start: u64, end: u64) -> std::ops::Range<usize> {
    if start >= end {
        return 0..0;
    }
    let lo = pcs.partition_point(|pc| pc.get() < start);
    let hi = pcs.partition_point(|pc| pc.get() < end);
    lo..hi
}

#[inline]
pub(super) fn any_pc_in_range(pcs: &[ImageAddress], start: u64, end: u64) -> bool {
    if start >= end {
        return false;
    }
    let idx = pcs.partition_point(|pc| pc.get() < start);
    pcs.get(idx).is_some_and(|pc| pc.get() < end)
}

pub(super) fn endian_of<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> RunTimeEndian {
    if object.is_little_endian() {
        RunTimeEndian::Little
    } else {
        RunTimeEndian::Big
    }
}

pub(super) fn resolve_supplementary<'data, R: object::ReadRef<'data>>(
    path: &Path,
    object: &object::File<'data, R>,
    separate: Option<&super::super::separate::DebugFile>,
    search: &super::super::DebugFileSearch,
) -> Supplementary {
    separate.map_or_else(
        || search.supplementary(path, object),
        |file| {
            parse_object(file.data.as_slice()).map_or(Supplementary::None, |debug| {
                search.supplementary(&file.path, &debug)
            })
        },
    )
}

pub(super) fn push_debug_file_inputs<'a>(
    inputs: &mut Vec<&'a [u8]>,
    separate: Option<&'a super::super::separate::DebugFile>,
    rejected: Option<&'a (super::super::separate::DebugFile, String)>,
    supplementary: Option<&'a Supplementary>,
) {
    inputs.extend(separate.map(|file| file.data.as_slice()));
    inputs.extend(rejected.map(|(file, _)| file.data.as_slice()));
    if let Some(Supplementary::Found(file)) = supplementary {
        inputs.push(file.data.as_slice());
    }
}

pub(super) fn make_binding(
    path: &Path,
    separate: Option<&super::super::separate::DebugFile>,
    rejected: Option<&(super::super::separate::DebugFile, String)>,
    id: microscope_core::ModuleImageId,
) -> Binding {
    Binding {
        path: Arc::new(path.to_owned()),
        debug_path: separate
            .or_else(|| rejected.map(|(file, _)| file))
            .map(|file| Arc::new(file.path.clone())),
        id,
    }
}

pub(super) fn lookup_cached_image(
    cache: &crate::cache::ImageCache,
    key: crate::cache::Key,
    path: &Path,
    binding: &Binding,
) -> (Option<DebugInfo>, CacheOutcome) {
    match cache.get(key) {
        crate::cache::Lookup::Hit { image, stamp } => match bind(binding, image, None) {
            Ok(info) => {
                microscope_infra::count!("cache_hits", 1);
                (Some(info), CacheOutcome::Hit)
            }
            Err(error) => {
                crate::cache::report(format_args!("{key} for {}: {error}", path.display()));
                cache.discard(key, &stamp);
                (None, CacheOutcome::Corrupt)
            }
        },
        crate::cache::Lookup::Corrupt(error) => {
            crate::cache::report(format_args!("{key} for {}: {error}", path.display()));
            (None, CacheOutcome::Corrupt)
        }
        crate::cache::Lookup::Miss => (None, CacheOutcome::Miss),
    }
}

pub(super) fn profile_cache_key(
    digest: &[u8; 16],
    separate: Option<&super::super::separate::DebugFile>,
    rejected: Option<&(super::super::separate::DebugFile, String)>,
    extensions: &[Arc<dyn crate::extension::ImageExtension>],
) -> crate::cache::Key {
    let mut inputs: Vec<&[u8]> = vec![b"native-recording-without-unit-dwarf-v2", digest.as_slice()];
    push_debug_file_inputs(&mut inputs, separate, rejected, None);
    crate::cache::Key::of_with_extensions(&inputs, extensions)
}
