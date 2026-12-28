use super::{
    AddressRange, Arc, Architecture, BTreeMap, BreakpointEntry, ByteOrder, CodeInstanceId,
    CodeInstanceInfo, CodeInstanceKind, CodeRanges, ColumnNumber, ColumnType, Cow, DieKey,
    DwarfError, DwarfSet, EntryProvenance, Files, FunctionInfo, HashMap, HashMapExt, ImageAddress,
    IntoParallelRefMutIterator, LineNumber, LineProgram, LineTables, Object, ObjectSection,
    ParallelIterator, PathBuf, PointerWidth, RawFunction, RawFunctionKind, RawFunctions, Reader,
    Row, SourceLanguage, SourceLocation, StatementsByAddress, TargetDescription, TypeSignatures,
    UnitCatalog, UnitFiles, UnitFunctions, Units, any_pc_in_range_slice, die_code_ranges,
    is_type_unit, unit_dwarf, variables,
};
use crate::debug_info::dispatch;

#[expect(
    clippy::too_many_lines,
    reason = "handles fast direct DIE lookup for non-Rust units and namespace-preserving walk for Rust"
)]
pub(super) fn collect_targeted_unit_dies<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    unit_index: usize,
    offsets: &std::collections::BTreeSet<usize>,
) -> std::result::Result<UnitFunctions, DwarfError> {
    let units = &catalog.units;
    let unit = units.unit(unit_index)?;
    let mut batch = UnitFunctions::default();
    if is_type_unit(unit) || offsets.is_empty() {
        return Ok(batch);
    }

    let language = unit_language(dwarf, units, unit_index)?;
    if language != SourceLanguage::Rust {
        for &offset in offsets {
            let Ok(entry) = unit.entry(gimli::UnitOffset(offset)) else {
                continue;
            };
            let kind = match entry.tag() {
                gimli::DW_TAG_subprogram => RawFunctionKind::Subprogram,
                gimli::DW_TAG_inlined_subroutine => RawFunctionKind::Inline,
                _ => continue,
            };
            let key = DieKey {
                unit: unit_index,
                offset,
            };
            let ranges = die_code_ranges(dwarf, unit, &entry, &catalog.code)?.into();
            batch.functions.push(raw_function_with_ranges(
                dwarf,
                catalog,
                &entry,
                (key, kind, None, language),
                None,
                ranges,
                &mut batch.files,
                true,
            )?);
        }
        return Ok(batch);
    }

    // For Rust units, walk namespaces so `future_of` and `rust_role` get exact
    // enclosing namespace paths while skipping all unrelated DIE attributes.
    let mut entries = unit.entries_raw(None)?;
    let mut entry = gimli::DebuggingInformationEntry::null();
    let mut levels = Vec::<(Option<DieKey>, Option<usize>)>::new();
    let mut paths = Vec::<Arc<str>>::new();

    while !entries.is_empty() {
        let depth = entries.next_depth();
        let entry_offset = entries.next_offset().0;
        let mut next = entries.clone();
        let Some(abbreviation) = next.read_abbreviation()? else {
            entries = next;
            continue;
        };

        let depth = usize::try_from(depth).map_err(|_| DwarfError::InvalidEntryDepth)?;
        levels.truncate(depth);
        let (parent, namespace) = levels.last().copied().unwrap_or_default();
        let is_ns = abbreviation.tag() == gimli::DW_TAG_namespace;
        let is_target = offsets.contains(&entry_offset);
        if !is_ns && !is_target {
            next.skip_attributes(abbreviation.attributes())?;
            entries = next;
            levels.push((parent, namespace));
            continue;
        }

        entries.read_entry(&mut entry)?;
        let entry = &entry;
        let kind = match entry.tag() {
            gimli::DW_TAG_subprogram => Some(RawFunctionKind::Subprogram),
            gimli::DW_TAG_inlined_subroutine => Some(RawFunctionKind::Inline),
            _ => None,
        };
        let key = DieKey {
            unit: unit_index,
            offset: entry.offset().0,
        };

        #[expect(
            clippy::indexing_slicing,
            reason = "namespace indexes are positions this walk pushed to `paths`, which only grows"
        )]
        let inner = if is_ns {
            string_attribute(dwarf, unit, entry, gimli::DW_AT_name)?.map(|name| {
                paths.push(match namespace {
                    Some(outer) => format!("{}::{name}", paths[outer]).into(),
                    None => name,
                });
                paths.len() - 1
            })
        } else {
            namespace
        };

        levels.push((if kind.is_some() { Some(key) } else { parent }, inner));
        if !is_target {
            continue;
        }

        #[expect(
            clippy::indexing_slicing,
            reason = "namespace indexes are positions this walk pushed to `paths`, which only grows"
        )]
        let namespace = namespace.map(|index| &paths[index]);
        if let Some(function) = future_of(dwarf, unit, entry, namespace.map(|path| &**path))? {
            batch.futures.insert(key, function);
        }
        let Some(kind) = kind else {
            continue;
        };
        let ranges = die_code_ranges(dwarf, unit, entry, &catalog.code)?.into();
        batch.functions.push(raw_function_with_ranges(
            dwarf,
            catalog,
            entry,
            (key, kind, parent, language),
            namespace.cloned(),
            ranges,
            &mut batch.files,
            true,
        )?);
    }

    Ok(batch)
}

pub(super) fn raw_function<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    identity: (DieKey, RawFunctionKind, Option<DieKey>, SourceLanguage),
    namespace: Option<Arc<str>>,
    files: &mut UnitFiles,
    allow_missing_refs: bool,
) -> std::result::Result<RawFunction, DwarfError> {
    let unit = catalog.units.unit(identity.0.unit)?;
    let ranges = die_code_ranges(dwarf, unit, entry, &catalog.code)?.into();
    raw_function_with_ranges(
        dwarf,
        catalog,
        entry,
        identity,
        namespace,
        ranges,
        files,
        allow_missing_refs,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper sharing DIE decoding with precomputed code ranges"
)]
pub(super) fn raw_function_with_ranges<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    (key, kind, parent, language): (DieKey, RawFunctionKind, Option<DieKey>, SourceLanguage),
    namespace: Option<Arc<str>>,
    ranges: Arc<[AddressRange<ImageAddress>]>,
    files: &mut UnitFiles,
    allow_missing_refs: bool,
) -> std::result::Result<RawFunction, DwarfError> {
    let units = &catalog.units;
    let unit = units.unit(key.unit)?;
    Ok(RawFunction {
        key,
        language,
        kind,
        parent,
        abstract_origin: die_reference_opt(
            entry.attr_value(gimli::DW_AT_abstract_origin),
            key.unit,
            units,
            allow_missing_refs,
        )?,
        specification: die_reference_opt(
            entry.attr_value(gimli::DW_AT_specification),
            key.unit,
            units,
            allow_missing_refs,
        )?,
        name: string_attribute(dwarf, unit, entry, gimli::DW_AT_name)?,
        linkage_name: string_attribute(dwarf, unit, entry, gimli::DW_AT_linkage_name)?,
        trampoline: entry
            .attr_value(gimli::DW_AT_trampoline)
            .is_some_and(|value| value != gimli::AttributeValue::Flag(false)),
        main_subprogram: entry
            .attr_value(gimli::DW_AT_main_subprogram)
            .is_some_and(|value| value != gimli::AttributeValue::Flag(false)),
        declaration: entry_source_location(
            dwarf,
            units,
            unit,
            entry,
            [
                gimli::DW_AT_decl_file,
                gimli::DW_AT_decl_line,
                gimli::DW_AT_decl_column,
            ],
            files,
        )?,
        call_site: entry_source_location(
            dwarf,
            units,
            unit,
            entry,
            [
                gimli::DW_AT_call_file,
                gimli::DW_AT_call_line,
                gimli::DW_AT_call_column,
            ],
            files,
        )?,
        ranges,
        entry: entry
            .attr(gimli::DW_AT_entry_pc)
            .map(|attribute| unit_dwarf(dwarf, unit).attr_address(unit, attribute.value()))
            .transpose()?
            .flatten()
            .map(ImageAddress::new),
        namespace,
        returns: if language == SourceLanguage::Rust {
            die_reference_opt(
                entry.attr_value(gimli::DW_AT_type),
                key.unit,
                units,
                allow_missing_refs,
            )?
        } else {
            None
        },
    })
}

pub(super) type Futures = HashMap<DieKey, Arc<str>>;

pub(super) fn future_of(
    dwarf: &DwarfSet<'_>,
    unit: &gimli::Unit<Reader<'_>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
    namespace: Option<&str>,
) -> std::result::Result<Option<Arc<str>>, DwarfError> {
    if entry.tag() != gimli::DW_TAG_structure_type {
        return Ok(None);
    }

    let Some(name) = entry.attr_value(gimli::DW_AT_name) else {
        return Ok(None);
    };

    let name = unit_dwarf(dwarf, unit).attr_string(unit, name)?;
    Ok((crate::debug_info::coroutines::coroutine_kind(&text(name))
        == Some(microscope_core::CoroutineKind::AsyncFunction))
    .then(|| namespace.and_then(|namespace| namespace.rsplit("::").next()))
    .flatten()
    .map(Arc::from))
}

pub(super) fn unit_language(
    dwarf: &DwarfSet<'_>,
    units: &Units<'_>,
    unit_index: usize,
) -> std::result::Result<SourceLanguage, DwarfError> {
    let unit = units.unit(unit_index)?;
    let mut entries = unit.entries();
    let Some(root) = entries.next_dfs()? else {
        return Ok(SourceLanguage::Unknown);
    };

    let language = match root.attr_value(gimli::DW_AT_language) {
        Some(gimli::AttributeValue::Language(language)) => Some(language),
        _ => units.inherited_language(unit_index),
    };

    let producer = string_attribute(dwarf, unit, root, gimli::DW_AT_producer)?;
    let name = str_attribute(dwarf, unit, root, gimli::DW_AT_name)?;
    Ok(variables::source_language(
        language,
        variables::produced_language(producer.as_deref(), name.as_deref()),
    ))
}

pub(super) fn string_attribute(
    dwarf: &DwarfSet<'_>,
    unit: &gimli::Unit<Reader<'_>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'_>>,
    attribute: gimli::DwAt,
) -> std::result::Result<Option<Arc<str>>, DwarfError> {
    entry
        .attr_value(attribute)
        .map(|value| unit_dwarf(dwarf, unit).attr_string(unit, value))
        .transpose()
        .map_err(DwarfError::from)
        .map(|value| value.map(|value| Arc::<str>::from(text(value).as_ref())))
}

pub(super) fn str_attribute<'data>(
    dwarf: &DwarfSet<'data>,
    unit: &gimli::Unit<Reader<'data>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    attribute: gimli::DwAt,
) -> std::result::Result<Option<Cow<'data, str>>, DwarfError> {
    entry
        .attr_value(attribute)
        .map(|value| unit_dwarf(dwarf, unit).attr_string(unit, value))
        .transpose()
        .map_err(DwarfError::from)
        .map(|value| value.map(text))
}

pub(super) fn text(value: Reader<'_>) -> Cow<'_, str> {
    std::str::from_utf8(value.slice())
        .map_or_else(|_| String::from_utf8_lossy(value.slice()), Cow::Borrowed)
}

pub(super) fn die_reference_opt(
    value: Option<gimli::AttributeValue<Reader<'_>>>,
    unit_index: usize,
    units: &Units<'_>,
    allow_missing: bool,
) -> std::result::Result<Option<DieKey>, DwarfError> {
    match die_reference(value, unit_index, units) {
        Ok(found) => Ok(found),
        Err(
            DwarfError::ReferenceOutsideUnits(_)
            | DwarfError::SupplementaryReferenceOutsideUnits(_)
            | DwarfError::UnsupportedSupplementaryReference,
        ) if allow_missing => Ok(None),
        Err(error) => Err(error),
    }
}

pub(super) fn die_reference(
    value: Option<gimli::AttributeValue<Reader<'_>>>,
    unit_index: usize,
    units: &Units<'_>,
) -> std::result::Result<Option<DieKey>, DwarfError> {
    let Some(value) = value else {
        return Ok(None);
    };

    match value {
        gimli::AttributeValue::UnitRef(offset) => Ok(Some(DieKey {
            unit: unit_index,
            offset: offset.0,
        })),
        gimli::AttributeValue::DebugInfoRef(offset) => units
            .containing_from(unit_index, offset, units.is_supplementary(unit_index))
            .map(Some)
            .ok_or(DwarfError::ReferenceOutsideUnits(offset.0)),
        gimli::AttributeValue::DebugInfoRefSup(offset) => {
            if units.is_supplementary(unit_index) || units.supplementary_starts.is_empty() {
                return Err(DwarfError::UnsupportedSupplementaryReference);
            }

            units
                .containing(offset, true)
                .map(Some)
                .ok_or(DwarfError::SupplementaryReferenceOutsideUnits(offset.0))
        }
        _ => Err(DwarfError::UnsupportedReferenceForm),
    }
}

pub(super) fn die_reference_with_signatures(
    value: Option<gimli::AttributeValue<Reader<'_>>>,
    unit_index: usize,
    units: &Units<'_>,
    signatures: &TypeSignatures,
) -> std::result::Result<Option<DieKey>, DwarfError> {
    match value {
        Some(gimli::AttributeValue::DebugTypesRef(signature)) => signatures
            .get(&signature)
            .copied()
            .map(Some)
            .ok_or(DwarfError::TypeSignatureMissing(signature.0)),
        value => die_reference(value, unit_index, units),
    }
}

pub(super) fn definition_of(
    start: DieKey,
    raw: &RawFunctions,
) -> std::result::Result<usize, DwarfError> {
    let mut index = raw.at(start)?;

    for _ in 0..=raw.len() {
        let function = &raw[index];
        let Some(next) = function.abstract_origin.or(function.specification) else {
            return Ok(index);
        };

        index = raw.at(next)?;
    }

    Err(DwarfError::ReferenceCycle)
}

pub(super) fn containing_instance(
    mut key: Option<DieKey>,
    raw: &RawFunctions,
    instances: &[Option<CodeInstanceId>],
) -> Option<CodeInstanceId> {
    while let Some(current) = key {
        let index = raw.at(current).ok()?;
        if let Some(instance) = *instances.get(index)? {
            return Some(instance);
        }

        key = raw[index].parent;
    }

    None
}

pub(super) fn entry_source_location<'data>(
    dwarf: &DwarfSet<'data>,
    units: &Units<'data>,
    unit: &gimli::Unit<Reader<'data>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    [file_attribute, line_attribute, column_attribute]: [gimli::DwAt; 3],
    files: &mut UnitFiles,
) -> std::result::Result<Option<SourceLocation>, DwarfError> {
    let Some(file_index) = entry
        .attr(file_attribute)
        .and_then(gimli::Attribute::udata_value)
    else {
        return Ok(None);
    };

    let Some(line) = entry
        .attr(line_attribute)
        .and_then(gimli::Attribute::udata_value)
        .and_then(LineNumber::new)
    else {
        return Ok(None);
    };

    let file = if let Some(file) = files.by_index.get(&file_index) {
        *file
    } else {
        let header = units
            .line_program(unit)
            .map(gimli::IncompleteLineProgram::header);
        let named = header.and_then(|header| Some((header, header.file(file_index)?)));
        let file = match named {
            Some((header, file)) => {
                Some(files.files.intern(source_path(dwarf, unit, header, file)?))
            }
            None => None,
        };

        files.by_index.insert(file_index, file);
        file
    };

    let Some(file) = file else {
        return Ok(None);
    };

    Ok(Some(SourceLocation {
        file,
        line,
        column: entry
            .attr(column_attribute)
            .and_then(gimli::Attribute::udata_value)
            .and_then(ColumnNumber::new),
    }))
}

#[cfg(test)]
pub(super) fn load_lines<'data>(
    dwarf: &DwarfSet<'data>,
    unit: &gimli::Unit<Reader<'data>>,
    program: Option<&LineProgram<'data>>,
    code: &CodeRanges,
    files: &mut Files,
    tables: &mut LineTables,
) -> std::result::Result<(), DwarfError> {
    load_lines_remapped(dwarf, unit, program, code, None, None, files, tables)
}

pub(super) fn load_lines_filtered<'data>(
    dwarf: &DwarfSet<'data>,
    unit: &gimli::Unit<Reader<'data>>,
    program: Option<&LineProgram<'data>>,
    code: &CodeRanges,
    pcs: Option<&[ImageAddress]>,
    files: &mut Files,
    tables: &mut LineTables,
) -> std::result::Result<(), DwarfError> {
    load_lines_remapped(dwarf, unit, program, code, pcs, None, files, tables)
}

#[expect(
    clippy::too_many_arguments,
    reason = "DWARF line program decoding passes distinct immutable context and mutable output tables"
)]
pub(super) fn load_lines_remapped<'data>(
    dwarf: &DwarfSet<'data>,
    unit: &gimli::Unit<Reader<'data>>,
    program: Option<&LineProgram<'data>>,
    code: &CodeRanges,
    pcs: Option<&[ImageAddress]>,
    remap: Option<&super::debug_map::AddressRemap>,
    files: &mut Files,
    tables: &mut LineTables,
) -> std::result::Result<(), DwarfError> {
    let Some(program) = program else {
        return Ok(());
    };

    if program.header().raw_program_buf().is_empty() {
        return Ok(());
    }

    let program = program.clone();

    if let Some(remap) = remap {
        return load_lines_with_remap(dwarf, unit, program, code, pcs, remap, files, tables);
    }

    let mut rows = program.rows();
    let mut file_ids = HashMap::new();
    let mut sequence = Vec::new();
    let mut keep = None;

    while let Some((_, row)) = rows.next_row()? {
        let kept = *keep.get_or_insert_with(|| {
            let start = if row.end_sequence() { 0 } else { row.address() };
            code.contains_address(ImageAddress::new(start))
        });

        if kept {
            sequence.push(*row);
        }

        if !row.end_sequence() {
            continue;
        }

        if kept {
            let matches_pcs = pcs.is_none_or(|pcs| {
                let mut seq_start = u64::MAX;
                let mut seq_end = 0u64;
                for seq_row in &sequence {
                    let addr = seq_row.address();
                    seq_start = seq_start.min(addr);
                    seq_end = seq_end.max(addr);
                }
                any_pc_in_range_slice(pcs, seq_start, seq_end)
            });
            if matches_pcs {
                add_sequence(
                    dwarf,
                    unit,
                    rows.header(),
                    &sequence,
                    files,
                    tables,
                    &mut file_ids,
                )?;
            }
        }

        sequence.clear();
        keep = None;
    }

    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "remapped DWARF line program decoding passes distinct context, remap table, and output tables"
)]
fn load_lines_with_remap<'data>(
    dwarf: &DwarfSet<'data>,
    unit: &gimli::Unit<Reader<'data>>,
    program: LineProgram<'data>,
    code: &CodeRanges,
    pcs: Option<&[ImageAddress]>,
    remap: &super::debug_map::AddressRemap,
    files: &mut Files,
    tables: &mut LineTables,
) -> std::result::Result<(), DwarfError> {
    let mut rows = program.rows();
    let mut file_ids = HashMap::new();
    let mut chunk: Vec<(u64, gimli::LineRow)> = Vec::new();
    let mut last_delta: Option<u64> = None;

    let flush = |chunk: &mut Vec<(u64, gimli::LineRow)>,
                 header: &gimli::LineProgramHeader<Reader<'data>>,
                 files: &mut Files,
                 tables: &mut LineTables,
                 file_ids: &mut HashMap<u64, microscope_core::SourceFileId>|
     -> std::result::Result<(), DwarfError> {
        if chunk.is_empty() {
            return Ok(());
        }
        let matches_pcs = pcs.is_none_or(|pcs| {
            let mut seq_start = u64::MAX;
            let mut seq_end = 0u64;
            for &(addr, _) in chunk.iter() {
                seq_start = seq_start.min(addr);
                seq_end = seq_end.max(addr);
            }
            any_pc_in_range_slice(pcs, seq_start, seq_end)
        });
        if matches_pcs {
            add_sequence_mapped(dwarf, unit, header, chunk, files, tables, file_ids)?;
        }
        chunk.clear();
        Ok(())
    };

    while let Some((_, row)) = rows.next_row()? {
        let row = *row;
        let obj_addr = row.address();
        let mapped = remap
            .map_line_address(obj_addr, row.end_sequence())
            .filter(|&linked| {
                row.end_sequence() || code.contains_address(ImageAddress::new(linked))
            });
        if let Some(linked) = mapped {
            let delta = linked.wrapping_sub(obj_addr);
            if last_delta.is_some_and(|prev| prev != delta) {
                flush(&mut chunk, rows.header(), files, tables, &mut file_ids)?;
            }
            last_delta = Some(delta);
            chunk.push((linked, row));
            if row.end_sequence() {
                flush(&mut chunk, rows.header(), files, tables, &mut file_ids)?;
                last_delta = None;
            }
        } else {
            flush(&mut chunk, rows.header(), files, tables, &mut file_ids)?;
            last_delta = None;
        }
    }
    flush(&mut chunk, rows.header(), files, tables, &mut file_ids)
}

fn add_sequence_mapped(
    dwarf: &DwarfSet<'_>,
    unit: &gimli::Unit<Reader<'_>>,
    header: &gimli::LineProgramHeader<Reader<'_>>,
    sequence: &[(u64, gimli::LineRow)],
    files: &mut Files,
    tables: &mut LineTables,
    file_ids: &mut HashMap<u64, microscope_core::SourceFileId>,
) -> std::result::Result<(), DwarfError> {
    tables.begin_sequence()?;
    let mut open: Option<(u64, u32, bool)> = None;

    for &(address, row) in sequence {
        let line = row.line().map_or(0, std::num::NonZeroU64::get);

        let file = match row.file(header) {
            Some(file) if line != 0 => Some(if let Some(&id) = file_ids.get(&row.file_index()) {
                id
            } else {
                let id = files.intern(source_path(dwarf, unit, header, file)?);
                file_ids.insert(row.file_index(), id);
                id
            }),
            _ => None,
        };

        let decoded = Row {
            address,
            file,
            line: if file.is_some() { line } else { 0 },
            column: match row.column() {
                ColumnType::LeftEdge => 0,
                ColumnType::Column(column) => column.get(),
            },
            operation_index: row.op_index(),
            discriminator: row.discriminator(),
            isa: row.isa(),
            statement: row.is_stmt(),
            prologue_end: row.prologue_end(),
            epilogue_begin: row.epilogue_begin(),
            end_sequence: row.end_sequence(),
        };

        let at = tables.push_row(&decoded)?;

        if decoded.end_sequence || decoded.location().is_none() {
            close_line_range(&mut open, address, tables)?;
            continue;
        }

        if let Some((start, _, true)) = open
            && start == address
            && !row.is_stmt()
        {
            continue;
        }

        let statement = row.is_stmt()
            || open.is_some_and(|(start, _, statement)| start == address && statement);
        close_line_range(&mut open, address, tables)?;
        open = Some((address, at, statement));
    }

    Ok(())
}

pub(super) fn add_sequence(
    dwarf: &DwarfSet<'_>,
    unit: &gimli::Unit<Reader<'_>>,
    header: &gimli::LineProgramHeader<Reader<'_>>,
    sequence: &[gimli::LineRow],
    files: &mut Files,
    tables: &mut LineTables,
    file_ids: &mut HashMap<u64, microscope_core::SourceFileId>,
) -> std::result::Result<(), DwarfError> {
    tables.begin_sequence()?;
    let mut open: Option<(u64, u32, bool)> = None;

    for row in sequence {
        let line = row.line().map_or(0, std::num::NonZeroU64::get);

        let file = match row.file(header) {
            Some(file) if line != 0 => Some(if let Some(&id) = file_ids.get(&row.file_index()) {
                id
            } else {
                let id = files.intern(source_path(dwarf, unit, header, file)?);
                file_ids.insert(row.file_index(), id);
                id
            }),
            _ => None,
        };

        let decoded = Row {
            address: row.address(),
            file,
            line: if file.is_some() { line } else { 0 },
            column: match row.column() {
                ColumnType::LeftEdge => 0,
                ColumnType::Column(column) => column.get(),
            },
            operation_index: row.op_index(),
            discriminator: row.discriminator(),
            isa: row.isa(),
            statement: row.is_stmt(),
            prologue_end: row.prologue_end(),
            epilogue_begin: row.epilogue_begin(),
            end_sequence: row.end_sequence(),
        };

        let at = tables.push_row(&decoded)?;

        if decoded.end_sequence || decoded.location().is_none() {
            close_line_range(&mut open, row.address(), tables)?;
            continue;
        }

        if let Some((start, _, true)) = open
            && start == row.address()
            && !row.is_stmt()
        {
            continue;
        }

        let statement = row.is_stmt()
            || open.is_some_and(|(start, _, statement)| start == row.address() && statement);
        close_line_range(&mut open, row.address(), tables)?;
        open = Some((row.address(), at, statement));
    }

    Ok(())
}

pub(super) fn source_path(
    dwarf: &DwarfSet<'_>,
    unit: &gimli::Unit<Reader<'_>>,
    header: &gimli::LineProgramHeader<Reader<'_>>,
    file: &gimli::FileEntry<Reader<'_>>,
) -> std::result::Result<PathBuf, DwarfError> {
    let dwarf = unit_dwarf(dwarf, unit);
    let file_name = text(dwarf.attr_string(unit, file.path_name())?).into_owned();
    let file_name = PathBuf::from(file_name);
    if file_name.is_absolute() {
        return Ok(file_name);
    }

    let directory = file
        .directory(header)
        .map(|directory| dwarf.attr_string(unit, directory))
        .transpose()?
        .map(|directory| PathBuf::from(text(directory).into_owned()));
    let compilation_directory = unit
        .comp_dir
        .map(|directory| PathBuf::from(text(directory).into_owned()));
    let mut path = PathBuf::new();

    if let Some(directory) = directory {
        if !directory.is_absolute()
            && let Some(compilation_directory) = compilation_directory
        {
            path.push(compilation_directory);
        }

        path.push(directory);
    } else if let Some(compilation_directory) = compilation_directory {
        path.push(compilation_directory);
    }

    path.push(file_name);

    Ok(path)
}

pub(super) fn close_line_range(
    open: &mut Option<(u64, u32, bool)>,
    end: u64,
    tables: &mut LineTables,
) -> std::result::Result<(), DwarfError> {
    if let Some((start, row, statement)) = open.take()
        && start < end
    {
        tables.push_range(
            AddressRange {
                start: ImageAddress::new(start),
                end: ImageAddress::new(end),
            },
            row,
            statement,
        )?;
    }

    Ok(())
}

pub(super) fn refine_proved_prologue_entries(
    object: &object::File<'_>,
    target: TargetDescription,
    rows: &StatementsByAddress<'_>,
    instances: &mut [CodeInstanceInfo],
) {
    if target.architecture != Architecture::X86_64 {
        return;
    }

    instances.par_iter_mut().for_each(|instance| {
        if !matches!(instance.kind, CodeInstanceKind::OutOfLine)
            || instance
                .ranges
                .iter()
                .any(|range| rows.within(*range).any(|row| row.flags.prologue_end()))
        {
            return;
        }

        let Some(raw_entry) = instance.breakpoint_entry.map(|entry| entry.address) else {
            return;
        };

        let Some(entry_range) = instance
            .ranges
            .iter()
            .find(|range| range.contains(raw_entry))
        else {
            return;
        };

        let Some(candidate) = first_distinct_source_statement(rows, *entry_range, raw_entry) else {
            return;
        };

        let Some(bytes) = code_bytes(object, raw_entry.get(), candidate.get()) else {
            return;
        };

        if crate::debug_info::x86_64::prove_prologue_prefix(bytes, raw_entry.get()).is_ok() {
            instance.breakpoint_entry = Some(BreakpointEntry {
                address: candidate,
                provenance: EntryProvenance::AnalyzedPrologue,
            });
        }
    });
}

/// LLVM-built Zig ends the prologue before the argument spills, which stay on
/// the `fn` line with other setup. Zig keeps body code off that line, so enter
/// at the first statement on another line.
pub(super) fn skip_zig_header_lines(
    rows: &StatementsByAddress<'_>,
    functions: &[FunctionInfo],
    instances: &mut [CodeInstanceInfo],
) {
    instances.par_iter_mut().for_each(|instance| {
        let zig = functions
            .get(instance.function.index())
            .is_some_and(|function| function.language == SourceLanguage::Zig);
        if !zig || !matches!(instance.kind, CodeInstanceKind::OutOfLine) {
            return;
        }

        let Some(entry) = instance.breakpoint_entry.map(|entry| entry.address) else {
            return;
        };
        let Some(range) = instance.ranges.iter().find(|range| range.contains(entry)) else {
            return;
        };
        let Some(body) = first_distinct_source_statement(rows, *range, entry) else {
            return;
        };

        let header = AddressRange {
            start: entry,
            end: body,
        };
        if rows.within(header).any(|row| row.flags.prologue_end()) {
            instance.breakpoint_entry = Some(BreakpointEntry {
                address: body,
                provenance: EntryProvenance::AnalyzedPrologue,
            });
        }
    });
}

pub(super) struct ObjectCode<'a, 'data>(pub(super) &'a object::File<'data>);

impl ObjectCode<'_, '_> {
    pub(super) fn section_bytes(
        &self,
        address: u64,
        kinds: &[object::SectionKind],
    ) -> Option<(&[u8], usize)> {
        let section = self.0.sections().find(|section| {
            kinds.contains(&section.kind())
                && section.address() <= address
                && address < section.address().saturating_add(section.size())
        })?;
        let data = section.data().ok()?;
        Some((data, usize::try_from(address - section.address()).ok()?))
    }
}

impl dispatch::DispatchImage for ObjectCode<'_, '_> {
    fn code(&self, address: u64, length: usize) -> Option<&[u8]> {
        let (data, at) = self.section_bytes(address, &[object::SectionKind::Text])?;
        let bytes = data.get(at..)?;
        bytes.get(..bytes.len().min(length))
    }

    fn data(&self, address: u64, length: usize) -> Option<&[u8]> {
        let (data, at) = self.section_bytes(
            address,
            &[
                object::SectionKind::ReadOnlyData,
                object::SectionKind::ReadOnlyString,
                object::SectionKind::Text,
            ],
        )?;
        data.get(at..at.checked_add(length)?)
    }
}

pub(super) fn decode_resume_points(
    object: &object::File<'_>,
    rows: &StatementsByAddress<'_>,
    functions: &[FunctionInfo],
    instances: &mut [CodeInstanceInfo],
    coroutines: &BTreeMap<
        microscope_core::TypeId,
        std::result::Result<microscope_core::CoroutineInfo, Arc<str>>,
    >,
) -> Vec<(
    CodeInstanceId,
    std::result::Result<microscope_core::ResumePoints, Arc<str>>,
)> {
    let image = ObjectCode(object);
    let mut decoded = Vec::new();
    for instance in instances.iter_mut() {
        let Some(function) = functions.get(instance.function.index()) else {
            continue;
        };
        let Some(Ok(coroutine)) = function.coroutine.and_then(|ty| coroutines.get(&ty)) else {
            continue;
        };

        let header = function.declaration.as_ref().map(|location| location.line);
        let ranges = Arc::clone(&instance.ranges);
        let in_function = |address: u64| {
            let address = ImageAddress::new(address);
            ranges.iter().any(|range| range.contains(address))
        };

        let leading = |address: u64| {
            in_function(address)
                && rows
                    .line_at(ImageAddress::new(address))
                    .is_none_or(|line| line.get() == 0 || Some(line) == header)
        };

        let body_after = |start: ImageAddress| {
            dispatch::first_beyond(&image, start, &leading).filter(|body| in_function(body.get()))
        };

        if !matches!(instance.kind, CodeInstanceKind::OutOfLine) {
            if let Some(body) = instance
                .breakpoint_entry
                .and_then(|entry| body_after(entry.address))
            {
                instance.breakpoint_entry = Some(BreakpointEntry {
                    address: body,
                    provenance: EntryProvenance::CoroutineBody,
                });
            }

            continue;
        }

        let Some(entry) = ranges.iter().map(|range| range.start).min() else {
            continue;
        };

        let states = coroutine
            .states
            .iter()
            .map(|state| state.value)
            .collect::<Vec<_>>();
        let points =
            dispatch::decode(&image, &ranges, entry, coroutine.state, &states).map(|mut points| {
                let arrival = points
                    .points
                    .iter()
                    .find(|point| {
                        coroutine.state(point.state).is_some_and(|state| {
                            state.kind == microscope_core::CoroutineStateKind::Unresumed
                        })
                    })
                    .map(|point| dispatch::flood_all(&image, point.address, &in_function))
                    .filter(|(_, complete)| *complete)
                    .map(|(code, _)| code);
                let mut moved = points.points.to_vec();

                for point in &mut moved {
                    let Some(state) = coroutine.state(point.state) else {
                        continue;
                    };

                    if state.kind == microscope_core::CoroutineStateKind::Unresumed {
                        let body = body_after(point.address).unwrap_or(point.address);
                        point.resumption = [AddressRange {
                            start: point.address,
                            end: body.max(point.address),
                        }]
                        .into();
                        instance.breakpoint_entry = Some(BreakpointEntry {
                            address: body,
                            provenance: EntryProvenance::CoroutineBody,
                        });
                        continue;
                    }

                    let own = state.location.as_ref().map(|location| location.line);
                    let within = |address: u64| {
                        in_function(address)
                            && (rows.line_at(ImageAddress::new(address)).is_none_or(|line| {
                                line.get() == 0 || Some(line) == own || Some(line) == header
                            }) || arrival.as_ref().is_some_and(|arrival| {
                                let address = ImageAddress::new(address);
                                !arrival.iter().any(|range| range.contains(address))
                            }))
                    };

                    point.resumption = dispatch::flood(&image, point.address, &within);
                }

                points.points = moved.into();
                points
            });

        decoded.push((instance.id, points));
    }

    decoded
}

pub(super) fn first_distinct_source_statement(
    rows: &StatementsByAddress<'_>,
    range: AddressRange<ImageAddress>,
    raw_entry: ImageAddress,
) -> Option<ImageAddress> {
    let entry_end = ImageAddress::new(raw_entry.get().checked_add(1)?);
    let mut entry_rows = rows
        .within(AddressRange {
            start: raw_entry,
            end: entry_end,
        })
        .filter(|row| row.location.is_some());
    let entry_row = entry_rows.next_back()?;
    if entry_rows.any(|row| row.sequence != entry_row.sequence) {
        return None;
    }

    let entry_location = entry_row.location.as_ref()?;
    rows.within(AddressRange {
        start: entry_end,
        end: range.end,
    })
    .filter(|row| row.sequence == entry_row.sequence && row.flags.is_statement())
    .find(|row| {
        row.location.as_ref().is_some_and(|location| {
            location.file != entry_location.file || location.line != entry_location.line
        })
    })
    .map(|row| row.address)
}

#[must_use]
pub fn code_bytes<'data>(
    object: &'data object::File<'data>,
    start: u64,
    end: u64,
) -> Option<&'data [u8]> {
    let length = usize::try_from(end.checked_sub(start)?).ok()?;
    let section = object.sections().find(|section| {
        section.kind() == object::SectionKind::Text
            && section.address() <= start
            && section
                .address()
                .checked_add(section.size())
                .is_some_and(|section_end| end <= section_end)
    })?;
    let offset = usize::try_from(start - section.address()).ok()?;
    section
        .data()
        .ok()?
        .get(offset..offset.checked_add(length)?)
}

pub(in crate::debug_info) fn target_description<'data, R: object::ReadRef<'data>>(
    object: &object::File<'data, R>,
) -> std::result::Result<TargetDescription, DwarfError> {
    let architecture = match object.architecture() {
        object::Architecture::X86_64 => Architecture::X86_64,
        object::Architecture::Aarch64 => Architecture::Aarch64,
        other => return Err(DwarfError::UnsupportedArchitecture(other)),
    };

    let os = match object.format() {
        object::BinaryFormat::MachO => microscope_core::TargetOs::Macos,
        _ => microscope_core::TargetOs::Linux,
    };

    Ok(TargetDescription {
        architecture,
        os,
        byte_order: if object.is_little_endian() {
            ByteOrder::Little
        } else {
            ByteOrder::Big
        },
        pointer_width: if object.is_64() {
            PointerWidth::Bits64
        } else {
            PointerWidth::Bits32
        },
    })
}
