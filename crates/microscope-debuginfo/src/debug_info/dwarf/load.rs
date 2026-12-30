use rayon::iter::IndexedParallelIterator as _;

use super::{
    AddressRange, Arc, Architecture, Binding, CodeRanges, Cow, DebugInfo, DieKey, DwarfError,
    DwarfSections, DwarfSet, DwarfUnwindInfo, EmbeddedSymbolTable, EndianSlice, Files, HashMap,
    HashMapExt, ImageAddress, IntoParallelIterator, IntoParallelRefIterator, LineTables, LoadKind,
    LoadLimits, ModuleImage, ModuleMetadata, Object, ObjectCode, ObjectSegment, ParallelIterator,
    Path, Reader, RunTimeEndian, Supplementary, TargetDescription, TypeSignatures, UnitCatalog,
    Units, code_bytes, decode_resume_points, describe_unit, describe_unit_offset, die_code_ranges,
    endian_of, link_bodies_by_name, load_function_metadata, load_lines_remapped, load_unwind_info,
    parse_object, profile_cache_key, push_debug_file_inputs, refine_proved_prologue_entries,
    skip_zig_header_lines, split, string_attribute, target_description, text, unit_dwarf,
    variables,
};

pub(super) fn cache_key_for(
    path: &Path,
    data: &[u8],
    separate: Option<&crate::debug_info::separate::DebugFile>,
    rejected: Option<&(crate::debug_info::separate::DebugFile, String)>,
    supplementary: &Supplementary,
    kind: LoadKind,
    extensions: &[Arc<dyn crate::extension::ImageExtension>],
) -> crate::cache::Key {
    if kind == LoadKind::Profile {
        let digest = twox_hash::XxHash3_128::oneshot(data).to_le_bytes();
        return profile_cache_key(&digest, separate, rejected, extensions);
    }

    let mut inputs = vec![data];
    push_debug_file_inputs(&mut inputs, separate, rejected, Some(supplementary));

    let dwarf_data = separate.map_or(data, |file| file.data.as_slice());
    let parsed = parse_object(dwarf_data).ok();
    let split = parsed
        .as_ref()
        .and_then(|object| split::fingerprint(object, path));
    inputs.extend(split.as_deref());

    let oso = if separate.is_none() {
        parsed.as_ref().and_then(super::debug_map::fingerprint)
    } else {
        None
    };
    inputs.extend(oso.as_deref());

    crate::cache::Key::of_with_extensions(&inputs, extensions)
}

pub(super) fn cache_and_map(
    cache: &crate::cache::ImageCache,
    key: crate::cache::Key,
    path: &Path,
    tables: crate::image::Image,
) -> (Arc<crate::image::Image>, Option<crate::cache::Unkept>) {
    match cache.put(key, &tables) {
        Ok(()) => match cache.get(key) {
            crate::cache::Lookup::Hit { image, .. } => (image, None),
            _ => (Arc::new(tables), None),
        },
        Err(error) => (
            Arc::new(tables),
            Some(crate::cache::unwritten(path, &error)),
        ),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "top-level DWARF orchestration forwards separate, supplementary, limits, kind, and extensions to load_image"
)]
pub(super) fn read_debug_info(
    program: &Path,
    data: &[u8],
    separate: Option<&crate::debug_info::separate::DebugFile>,
    rejected: Option<&(&crate::debug_info::separate::DebugFile, Arc<str>)>,
    supplementary: &Supplementary,
    limits: LoadLimits,
    kind: LoadKind,
    extensions: &[Arc<dyn crate::extension::ImageExtension>],
) -> std::result::Result<Read, DwarfError> {
    let none_found = || {
        rejected.map_or(Separate::None, |(file, reason)| {
            Separate::Unusable(&file.path, Arc::clone(reason))
        })
    };

    let image = |separate, supplementary, dwarf| {
        load_image(
            program,
            data,
            separate,
            supplementary,
            dwarf,
            limits,
            extensions,
        )
    };

    if kind == LoadKind::Profile {
        return image(
            separate.map_or_else(none_found, Separate::Used),
            None,
            DwarfUse::Deferred,
        );
    }

    let own = |separate: Separate<'_>, supplementary| {
        load_image(
            program,
            data,
            separate.clone(),
            supplementary,
            DwarfUse::Read,
            limits,
            extensions,
        )
        .or_else(|error| {
            load_image(
                program,
                data,
                separate,
                None,
                DwarfUse::Unusable(error.to_string().into()),
                limits,
                extensions,
            )
        })
    };

    match (separate, supplementary) {
        (None, Supplementary::Missing(reason)) => image(
            none_found(),
            None,
            DwarfUse::Unusable(reason.as_str().into()),
        ),
        (None, Supplementary::None) => own(none_found(), None),
        (None, Supplementary::Found(file)) => own(none_found(), Some(file)),
        (Some(separate), Supplementary::Missing(reason)) => own(
            Separate::Unusable(&separate.path, reason.as_str().into()),
            None,
        ),
        (Some(separate), supplementary) => {
            let supplementary = match supplementary {
                Supplementary::Found(file) => Some(file),
                Supplementary::None | Supplementary::Missing(_) => None,
            };

            image(Separate::Used(separate), supplementary, DwarfUse::Read).or_else(|error| {
                own(
                    Separate::Unusable(&separate.path, error.to_string().into()),
                    None,
                )
            })
        }
    }
}

pub(super) enum DwarfUse {
    Read,

    Deferred,

    Unusable(Arc<str>),
}

pub(super) type Sections<'data> = DwarfSections<Cow<'data, [u8]>>;

pub(super) fn dwarf_sections_from_map(
    mut loaded: HashMap<gimli::SectionId, Cow<'_, [u8]>>,
) -> std::result::Result<Sections<'_>, DwarfError> {
    DwarfSections::load(|id| Ok::<_, DwarfError>(loaded.remove(&id).unwrap_or(Cow::Borrowed(&[]))))
}

pub(super) fn load_sections<'data>(
    object: &object::File<'data>,
    limits: LoadLimits,
) -> std::result::Result<(Sections<'data>, u64), DwarfError> {
    let mut wanted = Vec::new();
    DwarfSections::load(|id| {
        wanted.push(id);
        Ok::<_, DwarfError>(())
    })?;

    let found = wanted
        .iter()
        .map(|id| object.section_by_name(id.name()))
        .collect();
    let data = crate::debug_info::compressed::read(found, limits.most_decompressed)?;
    let input = data.iter().map(|data| data.len() as u64).sum();
    let loaded = wanted.into_iter().zip(data).collect::<HashMap<_, _>>();
    let sections = dwarf_sections_from_map(loaded)?;

    Ok((sections, input))
}

#[derive(Clone)]
pub(super) enum Separate<'a> {
    None,
    Used(&'a crate::debug_info::separate::DebugFile),

    Unusable(&'a Path, Arc<str>),
}

pub(super) struct Read {
    pub(super) target: TargetDescription,
    pub(super) address_range: AddressRange<ImageAddress>,
    pub(super) metadata: ModuleMetadata,
}

impl Read {
    pub(super) fn seal(self) -> std::result::Result<crate::image::Image, DwarfError> {
        let _phase = microscope_infra::span!("image_indexes");
        crate::model::seal(self.target, self.address_range, self.metadata).map_err(DwarfError::Seal)
    }
}

struct LoadedMapWithWarning {
    loaded: super::debug_map::LoadedDebugMap,
    warning: Option<Arc<str>>,
}

fn load_dwarf_units<'data>(
    dwarf: &gimli::Dwarf<Reader<'data>>,
) -> std::result::Result<Vec<gimli::Unit<Reader<'data>>>, DwarfError> {
    let mut headers = Vec::new();
    let mut next = 0;
    let mut unit_headers = dwarf.units();
    while let Some(header) = unit_headers.next().map_err(|error| {
        DwarfError::from(error).within(|| format!("the unit header at .debug_info+{next:#x}"))
    })? {
        next = unit_end(&header);
        headers.push(header);
    }

    let mut next = 0;
    let mut type_unit_headers = dwarf.type_units();
    while let Some(header) = type_unit_headers.next().map_err(|error| {
        DwarfError::from(error).within(|| format!("the unit header at .debug_types+{next:#x}"))
    })? {
        next = unit_end(&header);
        headers.push(header);
    }

    first_error(
        headers
            .into_par_iter()
            .map(|header| {
                dwarf.unit(header).map_err(|error| {
                    DwarfError::from(error).within(|| unit_failure(dwarf, &header))
                })
            })
            .collect(),
    )
}

fn load_macho_debug_map(
    object: &object::File<'_>,
    dwarf_use: &DwarfUse,
    separate: &Separate<'_>,
    units_empty: bool,
    limits: LoadLimits,
) -> Option<LoadedMapWithWarning> {
    if !matches!(dwarf_use, DwarfUse::Read)
        || matches!(separate, Separate::Used(_))
        || !units_empty
        || object.format() != object::BinaryFormat::MachO
    {
        return None;
    }
    let map = super::debug_map::parse(object)?;
    let loaded = super::debug_map::load_objects(&map, limits);
    let warning = loaded.warnings.first().map(|first| {
        if loaded.warnings.len() == 1 {
            Arc::from(first.as_str())
        } else {
            Arc::from(format!(
                "{first} (and {} more object files)",
                loaded.warnings.len() - 1
            ))
        }
    });
    Some(LoadedMapWithWarning { loaded, warning })
}

pub(super) fn load_unit_lines<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    primary_units: Option<&std::collections::BTreeSet<usize>>,
    pcs: Option<&[ImageAddress]>,
    loaded_debug_map: Option<&super::debug_map::LoadedDebugMap>,
) -> std::result::Result<Vec<(Files, LineTables)>, DwarfError> {
    first_error(
        catalog
            .units
            .par_iter()
            .enumerate()
            .filter(|(unit_index, unit)| {
                !is_type_unit(unit)
                    && primary_units.is_none_or(|primary| primary.contains(unit_index))
            })
            .map(|(unit_index, unit)| {
                let mut unit_files = Files::default();
                let mut tables = LineTables::default();
                let program = catalog.units.line_program(unit);
                let remap = loaded_debug_map.and_then(|loaded| {
                    let group = catalog.units.group_of(unit_index)?;
                    loaded.objects.get(group).map(|obj| &obj.remap)
                });
                load_lines_remapped(
                    dwarf,
                    unit,
                    program,
                    &catalog.code,
                    pcs,
                    remap,
                    &mut unit_files,
                    &mut tables,
                )
                .map_err(|error| {
                    error.within(|| format!("the line program of {}", describe_unit(unit)))
                })?;
                Ok::<_, DwarfError>((unit_files, tables))
            })
            .collect(),
    )
}

pub(super) fn merge_unit_lines(
    unit_lines: Vec<(Files, LineTables)>,
    files: &mut Files,
) -> std::result::Result<LineTables, DwarfError> {
    let merged = unit_lines
        .into_iter()
        .map(|(unit_files, tables)| {
            let ids = unit_files
                .paths()
                .iter()
                .map(|path| files.intern(path.clone()))
                .collect::<Vec<_>>();
            (tables, ids)
        })
        .collect::<Vec<_>>();
    let line_tables = LineTables::concat(&merged)?;
    crate::model::free(merged, line_tables.rows.len());
    Ok(line_tables)
}

fn load_functions_and_lines<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    go_table: Option<&crate::debug_info::gopclntab::GoTable>,
    loaded_debug_map: Option<&super::debug_map::LoadedDebugMap>,
    files: &mut Files,
) -> std::result::Result<(super::FunctionMetadata, LineTables), DwarfError> {
    let (function_metadata, unit_lines) = rayon::join(
        || {
            let _phase = microscope_infra::span!("functions");
            load_function_metadata(dwarf, catalog, go_table, files)
        },
        || {
            let _phase = microscope_infra::span!("lines");
            load_unit_lines(dwarf, catalog, None, None, loaded_debug_map)
        },
    );
    let function_metadata = function_metadata?;
    let unit_lines = unit_lines?;
    let _phase = microscope_infra::span!("lines.merge");
    let line_tables = merge_unit_lines(unit_lines, files)?;
    microscope_infra::count!("line_rows", line_tables.rows.len());

    Ok((function_metadata, line_tables))
}

fn complete_go_metadata(
    object: &object::File<'_>,
    go_table: &mut Option<Arc<crate::debug_info::gopclntab::GoTable>>,
    runtime_function_table: &mut EmbeddedSymbolTable,
    function_metadata: &mut super::FunctionMetadata,
    line_tables: &mut LineTables,
    files: &mut Files,
) {
    let _phase = microscope_infra::span!("go_completion");
    let code = |address: u64, length: usize| {
        code_bytes(object, address, address.checked_add(length as u64)?)
    };

    if let Some(table) = go_table
        && let Err(error) = crate::debug_info::gopclntab::complete_metadata(
            table,
            code,
            &mut crate::debug_info::gopclntab::Catalog {
                functions: &mut function_metadata.functions,
                code_instances: &mut function_metadata.code_instances,
                lines: line_tables,
                source_file: &mut |path| files.intern(path),
            },
        )
    {
        *runtime_function_table = unusable_table(&error);
        *go_table = None;
    }

    for (index, function) in function_metadata.functions.iter().enumerate() {
        debug_assert_eq!(
            function.id.index(),
            index,
            "function {:?} is not at its identifier's position",
            function.id
        );
    }

    for (index, instance) in function_metadata.code_instances.iter().enumerate() {
        debug_assert_eq!(
            instance.id.index(),
            index,
            "code instance {:?} is not at its identifier's position",
            instance.id
        );
    }
}

struct VariablesAndUnwind {
    variables: variables::LoadedVariables,
    locals_left_out: Option<Arc<str>>,
    unwind: crate::image::unwind::Unwind,
    symbols: crate::debug_info::elf::SymbolTable,
}

#[expect(
    clippy::too_many_arguments,
    reason = "runs variable loading and unwind/symbol extraction in parallel across shared image context"
)]
fn load_variables_and_unwind<'data>(
    object: &object::File<'_>,
    debug_object: Option<&object::File<'_>>,
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    target: TargetDescription,
    function_metadata: &super::FunctionMetadata,
    go_table: Option<&Arc<crate::debug_info::gopclntab::GoTable>>,
    files: &mut Files,
    input: u64,
    limits: LoadLimits,
    deferred_dwarf: bool,
    extensions: &[Arc<dyn crate::extension::ImageExtension>],
) -> std::result::Result<VariablesAndUnwind, DwarfError> {
    let code = |address: u64, length: usize| {
        code_bytes(object, address, address.checked_add(length as u64)?)
    };
    let (variables, unwind_and_symbols) = rayon::join(
        || {
            let _phase = microscope_infra::span!("variables");
            let read = |files: &mut Files, locals| {
                variables::load_variable_info(
                    dwarf,
                    catalog,
                    target,
                    microscope_core::ModuleImageId::new(0),
                    variables::CodeMetadata {
                        instance_ids: &function_metadata.instance_ids,
                    },
                    files,
                    locals,
                    limits.budget(input),
                    limits.walk_ahead,
                )
            };

            let known = files.paths().len();
            match read(files, variables::Locals::Read) {
                Err(error @ DwarfError::Budget { .. }) => {
                    let _phase = microscope_infra::span!("variables.without_locals");
                    files.truncate(known);
                    read(files, variables::Locals::LeftOut).map(|vars| (vars, Some(error)))
                }
                read => read.map(|vars| (vars, None)),
            }
        },
        || {
            let _phase = microscope_infra::span!("unwind_and_symbols");
            let go_code = go_code_ranges(dwarf, catalog)?;
            let go = go_table.map(|table| {
                let (bytes, facts) = table.source();
                crate::image::unwind::GoTableData {
                    bytes: Arc::clone(bytes),
                    facts,
                    frame_saves: crate::debug_info::gopclntab::frame_saves(table, code),
                }
            });
            let unwind = load_unwind_info(
                object,
                debug_object,
                target,
                go_code,
                go,
                limits.most_decompressed,
                deferred_dwarf,
                extensions,
            )?;
            let symbols = crate::debug_info::elf::load_symbols(
                object,
                debug_object,
                &unwind.function_ranges(),
            );
            Ok::<_, DwarfError>((unwind, symbols))
        },
    );

    let (variables, locals_left_out) =
        variables.map_err(|error| error.within(|| "its variables and types".to_owned()))?;
    let locals_left_out = locals_left_out.map(|error| -> Arc<str> {
        format!("its locals and parameters were left out, as {error}").into()
    });
    let (unwind, symbols) = unwind_and_symbols?;
    Ok(VariablesAndUnwind {
        variables,
        locals_left_out,
        unwind,
        symbols,
    })
}

fn build_resumes(
    object: &object::File<'_>,
    target: TargetDescription,
    statements: &crate::image::lines::StatementsByAddress<'_>,
    function_metadata: &mut super::FunctionMetadata,
    variables: &mut variables::LoadedVariables,
) -> crate::image::resumes::Resumes {
    for (instance, generics) in std::mem::take(&mut variables.function_generics) {
        if let Some(function) = function_metadata
            .code_instances
            .get(instance.index())
            .and_then(|instance| {
                function_metadata
                    .functions
                    .get_mut(instance.function.index())
            })
        {
            function.generics = generics;
        }
    }

    let _phase = microscope_infra::span!("resume_points");
    let coroutines = std::mem::take(&mut variables.coroutines);

    for (instance, ty) in &variables.coroutine_bodies {
        if let Some(Ok(_)) = coroutines.get(ty)
            && let Some(function) = function_metadata
                .code_instances
                .get(instance.index())
                .and_then(|instance| {
                    function_metadata
                        .functions
                        .get_mut(instance.function.index())
                })
        {
            function.coroutine = Some(*ty);
        }
    }

    link_bodies_by_name(
        &mut function_metadata.functions,
        &function_metadata.body_futures,
        &variables.types,
        &coroutines,
    );

    let points = if target.architecture == Architecture::X86_64 {
        decode_resume_points(
            object,
            statements,
            &function_metadata.functions,
            &mut function_metadata.code_instances,
            &coroutines,
        )
    } else {
        Vec::new()
    };

    let held = variables::coroutine::held_ranges(
        &ObjectCode(object),
        &variables.variables,
        &function_metadata.code_instances,
        &points,
    );
    crate::image::resumes::Resumes { points, held }
}

fn debug_information_status<'data>(
    dwarf_use: DwarfUse,
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    locals_left_out: Option<&Arc<str>>,
    debug_map_warnings: Option<&Arc<str>>,
) -> std::result::Result<microscope_core::DebugInformation, DwarfError> {
    Ok(match dwarf_use {
        DwarfUse::Deferred => microscope_core::DebugInformation::Incomplete {
            reason: "unit DWARF deferred until collection ends".into(),
        },
        DwarfUse::Unusable(reason) => microscope_core::DebugInformation::Unusable { reason },
        DwarfUse::Read => match (
            split_units(dwarf, catalog)?,
            locals_left_out,
            debug_map_warnings,
        ) {
            (Some(split), Some(locals), _) => microscope_core::DebugInformation::Incomplete {
                reason: format!("{locals}; and {split}").into(),
            },
            (Some(reason), None, _) => microscope_core::DebugInformation::Incomplete { reason },
            (None, Some(locals), Some(oso)) => microscope_core::DebugInformation::Incomplete {
                reason: format!("{locals}; and {oso}").into(),
            },
            (None, Some(reason), None) | (None, None, Some(reason)) => {
                microscope_core::DebugInformation::Incomplete {
                    reason: Arc::clone(reason),
                }
            }
            (None, None, None) if catalog.units.is_empty() => {
                microscope_core::DebugInformation::Absent
            }
            (None, None, None) => microscope_core::DebugInformation::Loaded,
        },
    })
}

fn load_embedded_views(
    object: &object::File<'_>,
    debug_object: Option<&object::File<'_>>,
    dwarf_object: &object::File<'_>,
    loaded_debug_map: Option<&super::debug_map::LoadedDebugMap>,
    most_decompressed: u64,
) -> std::result::Result<Vec<u8>, DwarfError> {
    let mut views = embedded_views(dwarf_object, most_decompressed)?;
    if views.is_empty() && debug_object.is_some() {
        views = embedded_views(object, most_decompressed)?;
    }
    if views.is_empty()
        && let Some(loaded) = loaded_debug_map
        && !loaded.embedded_views.is_empty()
    {
        views.clone_from(&loaded.embedded_views);
    }
    Ok(views)
}

fn load_sections_pair<'data>(
    object: &object::File<'_>,
    dwarf_object: &object::File<'data>,
    supplementary_object: Option<&object::File<'data>>,
    dwarf_use: &DwarfUse,
    limits: LoadLimits,
) -> std::result::Result<(Sections<'data>, Option<Sections<'data>>, u64), DwarfError> {
    let (sections, mut input) = match dwarf_use {
        DwarfUse::Read => load_sections(dwarf_object, limits)?,
        DwarfUse::Deferred | DwarfUse::Unusable(_) => (
            DwarfSections::load(|_| Ok::<_, DwarfError>(Cow::Borrowed(&[][..])))?,
            0,
        ),
    };

    let supplementary_sections = supplementary_object
        .map(|supplementary| {
            if supplementary.is_little_endian() != object.is_little_endian() {
                return Err(DwarfError::Supplementary(
                    "its dwz supplementary file has another byte order".to_owned(),
                ));
            }
            load_sections(supplementary, limits)
        })
        .transpose()?
        .map(|(sections, bytes)| {
            input += bytes;
            sections
        });
    microscope_infra::count!("debug_bytes", input);
    Ok((sections, supplementary_sections, input))
}

type ThreadLocalMap =
    std::collections::BTreeMap<Arc<str>, std::result::Result<crate::model::ThreadLocal, Arc<str>>>;

struct AugmentedExtensions {
    thread_locals: ThreadLocalMap,
    payloads: Vec<(crate::extension::ExtensionTag, Vec<u8>)>,
}

fn augment_image_extensions(
    object: &object::File<'_>,
    debug_object: Option<&object::File<'_>>,
    extensions: &[Arc<dyn crate::extension::ImageExtension>],
    functions: &mut Vec<crate::model::FunctionInfo>,
    symbols: &mut Vec<crate::model::SymbolInfo>,
) -> AugmentedExtensions {
    let mut thread_locals = crate::debug_info::elf::load_thread_locals(object);
    let mut payloads = Vec::new();
    for ext in extensions {
        let mut augment = crate::extension::ImageAugment {
            functions,
            symbols,
            thread_locals: &mut thread_locals,
        };
        if let Some(payload) = ext.augment(object, debug_object, &mut augment) {
            payloads.push((ext.tag(), payload));
        }
    }
    AugmentedExtensions {
        thread_locals,
        payloads,
    }
}

struct LoadedDwarfBase<'data> {
    dwarf: gimli::Dwarf<Reader<'data>>,
    units: Vec<gimli::Unit<Reader<'data>>>,
    dwo_files: Vec<(usize, Vec<u8>)>,
}

fn build_dwarf_and_dwo<'data>(
    sections: &'data Sections<'data>,
    supplementary_sections: Option<&'data Sections<'data>>,
    endian: RunTimeEndian,
    program: &Path,
) -> std::result::Result<LoadedDwarfBase<'data>, DwarfError> {
    let mut dwarf = sections.borrow_with_sup(supplementary_sections, |section| {
        EndianSlice::new(section, endian)
    });
    dwarf.populate_abbreviations_cache(gimli::AbbreviationsCacheStrategy::Duplicates);
    if let Some(supplementary) = dwarf.sup.as_mut().and_then(Arc::get_mut) {
        supplementary.populate_abbreviations_cache(gimli::AbbreviationsCacheStrategy::Duplicates);
    }

    let units = load_dwarf_units(&dwarf)?;
    let dwo_files: Vec<(usize, Vec<u8>)> = split::read_files(&dwarf, &units, program)
        .into_iter()
        .filter_map(|(index, found)| found.ok().map(|(_, bytes)| (index, bytes)))
        .collect();
    Ok(LoadedDwarfBase {
        dwarf,
        units,
        dwo_files,
    })
}

fn build_unit_catalog<'data>(
    object: &object::File<'_>,
    dwarf: gimli::Dwarf<Reader<'data>>,
    units: Vec<gimli::Unit<Reader<'data>>>,
    dwo_sections: &'data [(usize, Sections<'data>)],
    debug_map: Option<&'data LoadedMapWithWarning>,
    endian: RunTimeEndian,
    input: &mut u64,
) -> std::result::Result<(DwarfSet<'data>, UnitCatalog<'data>), DwarfError> {
    let (dwarf, units, unit_groups) = if let Some(map) = debug_map {
        *input = input.saturating_add(map.loaded.input_bytes);
        split::with_object_units(dwarf, &map.loaded.objects, endian)
    } else {
        let (dwarf, units) = split::with_split_units(dwarf, units, dwo_sections, endian);
        (dwarf, units, Vec::new())
    };
    let units = Units::load(&dwarf, units)?.with_groups(unit_groups);
    let catalog = UnitCatalog {
        type_signatures: type_signature_index(&units)?,
        units,
        code: CodeRanges(crate::debug_info::elf::executable_ranges(object)),
    };
    microscope_infra::count!("units", catalog.units.len());
    Ok((dwarf, catalog))
}

fn load_go_table(
    object: &object::File<'_>,
) -> (
    Option<Arc<crate::debug_info::gopclntab::GoTable>>,
    EmbeddedSymbolTable,
) {
    match crate::debug_info::gopclntab::load(object) {
        Ok(Some(table)) => (Some(Arc::new(table)), EmbeddedSymbolTable::Loaded),
        Ok(None) => (None, EmbeddedSymbolTable::Absent),
        Err(error) => (None, unusable_table(&error)),
    }
}

fn refine_prologues<'a>(
    object: &object::File<'_>,
    target: TargetDescription,
    line_tables: &'a LineTables,
    function_metadata: &mut super::FunctionMetadata,
) -> crate::image::lines::StatementsByAddress<'a> {
    let _phase = microscope_infra::span!("prologues");
    let statements = line_tables.statements_by_address();
    crate::debug_info::roles::link_loop_bodies(&mut function_metadata.functions);
    refine_proved_prologue_entries(
        object,
        target,
        &statements,
        &mut function_metadata.code_instances,
    );
    skip_zig_header_lines(
        &statements,
        &function_metadata.functions,
        &mut function_metadata.code_instances,
    );
    statements
}

#[expect(
    clippy::too_many_arguments,
    reason = "assembles the final ModuleMetadata struct from all parallel loading stages"
)]
fn assemble_metadata<'data>(
    object: &object::File<'_>,
    debug_object: Option<&object::File<'_>>,
    dwarf_object: &object::File<'_>,
    separate: Separate<'_>,
    dwarf_use: DwarfUse,
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    debug_map: Option<&LoadedMapWithWarning>,
    function_metadata: super::FunctionMetadata,
    symbols: crate::debug_info::elf::SymbolTable,
    variables: variables::LoadedVariables,
    resumes: crate::image::resumes::Resumes,
    files: Files,
    line_tables: LineTables,
    unwind: crate::image::unwind::Unwind,
    locals_left_out: Option<Arc<str>>,
    augmented: AugmentedExtensions,
    most_decompressed: u64,
) -> std::result::Result<ModuleMetadata, DwarfError> {
    let mut producers = unit_producers(dwarf, catalog)?;
    if producers.is_empty() {
        producers = comment_producers(object);
    }
    let debug_information = debug_information_status(
        dwarf_use,
        dwarf,
        catalog,
        locals_left_out.as_ref(),
        debug_map.and_then(|m| m.warning.as_ref()),
    )?;
    let embedded_views = load_embedded_views(
        object,
        debug_object,
        dwarf_object,
        debug_map.map(|m| &m.loaded),
        most_decompressed,
    )?;

    Ok(ModuleMetadata {
        functions: function_metadata.functions,
        code_instances: function_metadata.code_instances,
        symbols: symbols.symbols,
        symbol_sources: symbols.sources,
        got_slots: symbols.got_slots,
        types: variables.types,
        locations: variables.locations,
        variables: variables.variables,
        calls: variables.calls,
        type_facts: variables.type_facts,
        resumes,
        declarations: crate::image::declarations::Declarations {
            producers,
            ..variables.declarations
        },
        packages: go_packages(dwarf, catalog)?,
        files,
        lines: line_tables,
        unwind: Some(unwind),
        sections: crate::debug_info::elf::load_sections(object),
        thread_local_storage: crate::debug_info::elf::has_thread_local_storage(object),
        thread_locals: augmented.thread_locals,
        extensions: augmented.payloads,
        debug_information,
        locals_left_out,
        debug_file: match separate {
            Separate::None => None,
            Separate::Used(file) => Some(microscope_core::DebugFile::Used(Arc::new(
                file.path.clone(),
            ))),
            Separate::Unusable(path, reason) => Some(microscope_core::DebugFile::Unusable {
                path: Arc::new(path.to_path_buf()),
                reason,
            }),
        },
        embedded_views,
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "runs functions, lines, Go completion, variables, unwind, resumes, and extensions over a built DWARF catalog"
)]
fn load_metadata_from_catalog<'data>(
    object: &object::File<'_>,
    debug_object: Option<&object::File<'_>>,
    dwarf_object: &object::File<'_>,
    target: TargetDescription,
    separate: Separate<'_>,
    dwarf_use: DwarfUse,
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    debug_map: Option<&LoadedMapWithWarning>,
    input: u64,
    limits: LoadLimits,
    extensions: &[Arc<dyn crate::extension::ImageExtension>],
) -> std::result::Result<ModuleMetadata, DwarfError> {
    let mut files = Files::default();
    let (mut go_table, mut runtime_function_table) = load_go_table(object);
    let (mut function_metadata, mut line_tables) = load_functions_and_lines(
        dwarf,
        catalog,
        go_table.as_deref(),
        debug_map.map(|m| &m.loaded),
        &mut files,
    )?;
    complete_go_metadata(
        object,
        &mut go_table,
        &mut runtime_function_table,
        &mut function_metadata,
        &mut line_tables,
        &mut files,
    );
    let statements = refine_prologues(object, target, &line_tables, &mut function_metadata);

    let VariablesAndUnwind {
        mut variables,
        locals_left_out,
        unwind,
        mut symbols,
    } = load_variables_and_unwind(
        object,
        debug_object,
        dwarf,
        catalog,
        target,
        &function_metadata,
        go_table.as_ref(),
        &mut files,
        input,
        limits,
        matches!(dwarf_use, DwarfUse::Deferred),
        extensions,
    )?;
    let resumes = build_resumes(
        object,
        target,
        &statements,
        &mut function_metadata,
        &mut variables,
    );
    drop(statements);

    symbols.sources.runtime_function_table = runtime_function_table;
    if let Some(table) = &go_table {
        assign_go_symbol_roles(table, &mut symbols.symbols);
    }
    let augmented = augment_image_extensions(
        object,
        debug_object,
        extensions,
        &mut function_metadata.functions,
        &mut symbols.symbols,
    );
    assemble_metadata(
        object,
        debug_object,
        dwarf_object,
        separate,
        dwarf_use,
        dwarf,
        catalog,
        debug_map,
        function_metadata,
        symbols,
        variables,
        resumes,
        files,
        line_tables,
        unwind,
        locals_left_out,
        augmented,
        limits.most_decompressed,
    )
}

pub(super) fn load_image(
    program: &Path,
    data: &[u8],
    separate: Separate<'_>,
    supplementary: Option<&crate::debug_info::separate::DebugFile>,
    dwarf_use: DwarfUse,
    limits: LoadLimits,
    extensions: &[Arc<dyn crate::extension::ImageExtension>],
) -> std::result::Result<Read, DwarfError> {
    let object = parse_object(data)?;
    let target = target_description(&object)?;
    let debug_object = match &separate {
        Separate::Used(file) => Some(parse_object(file.data.as_slice())?),
        Separate::None | Separate::Unusable(..) => None,
    };

    let dwarf_object = debug_object.as_ref().unwrap_or(&object);
    let supplementary_object = supplementary
        .map(|file| parse_object(file.data.as_slice()))
        .transpose()?;

    let phase = microscope_infra::span!("sections");
    let (sections, supplementary_sections, mut input) = load_sections_pair(
        &object,
        dwarf_object,
        supplementary_object.as_ref(),
        &dwarf_use,
        limits,
    )?;

    let endian = endian_of(&object);

    let LoadedDwarfBase {
        dwarf,
        units,
        dwo_files,
    } = build_dwarf_and_dwo(&sections, supplementary_sections.as_ref(), endian, program)?;
    let dwo_bytes: u64 = dwo_files.iter().map(|(_, bytes)| bytes.len() as u64).sum();
    microscope_infra::count!("dwo_bytes", dwo_bytes);
    input += dwo_bytes;
    let dwo_sections: Vec<(usize, Sections<'_>)> = dwo_files
        .iter()
        .filter_map(|(index, bytes)| Some((*index, split::sections(bytes)?)))
        .collect();

    let debug_map = load_macho_debug_map(&object, &dwarf_use, &separate, units.is_empty(), limits);
    let (dwarf, catalog) = build_unit_catalog(
        &object,
        dwarf,
        units,
        &dwo_sections,
        debug_map.as_ref(),
        endian,
        &mut input,
    )?;
    drop(phase);

    let metadata = load_metadata_from_catalog(
        &object,
        debug_object.as_ref(),
        dwarf_object,
        target,
        separate,
        dwarf_use,
        &dwarf,
        &catalog,
        debug_map.as_ref(),
        input,
        limits,
        extensions,
    )?;

    Ok(Read {
        target,
        address_range: image_address_range(&object)?,
        metadata,
    })
}

pub(in crate::debug_info) fn bind(
    binding: &Binding,
    tables: Arc<crate::image::Image>,
    unkept: Option<crate::cache::Unkept>,
) -> std::result::Result<DebugInfo, crate::image::facts::Unbound> {
    let mut image = ModuleImage::bind(binding, tables)?;
    image.unkept = unkept;
    let image = Arc::new(image);
    Ok(DebugInfo {
        unwind: Arc::new(DwarfUnwindInfo {
            tables: Arc::clone(image.tables()),
            path: Arc::clone(&binding.path),
            go: std::sync::OnceLock::new(),
            rows: std::sync::Mutex::default(),
            lazy_proved: std::sync::OnceLock::new(),
        }),
        variables: Arc::new(variables::DwarfVariableInfo::new(&image)),
        image,
    })
}

pub(in crate::debug_info) fn no_variables(
    image: &ModuleImage,
) -> Arc<variables::DwarfVariableInfo> {
    Arc::new(variables::DwarfVariableInfo::new(image))
}

pub(super) fn embedded_views(
    object: &object::File<'_>,
    most: u64,
) -> std::result::Result<Vec<u8>, DwarfError> {
    let section = microscope_core::EMBEDDED_VIEWS_SECTIONS
        .into_iter()
        .find_map(|name| object.section_by_name(name));
    Ok(crate::debug_info::compressed::read_one(section, most)?.into_owned())
}

pub(super) fn unit_failure(
    dwarf: &gimli::Dwarf<Reader<'_>>,
    header: &gimli::UnitHeader<Reader<'_>>,
) -> String {
    let at = describe_unit_offset(header);
    let Ok(abbreviations) = dwarf.abbreviations(header) else {
        return format!(
            "the abbreviations at .debug_abbrev+{:#x} of the unit at {at}",
            header.debug_abbrev_offset().0
        );
    };

    let mut entries = header.entries(&abbreviations);
    let line_program = match entries.next_dfs() {
        Ok(Some(root)) => root.attr_value(gimli::DW_AT_stmt_list),
        _ => return format!("the unit at {at}"),
    };

    match line_program {
        Some(gimli::AttributeValue::DebugLineRef(offset)) => {
            format!(
                "the line program at .debug_line+{:#x} of the unit at {at}",
                offset.0
            )
        }
        _ => format!("the unit at {at}"),
    }
}

pub(super) fn unit_end(header: &gimli::UnitHeader<Reader<'_>>) -> usize {
    header
        .offset()
        .0
        .saturating_add(header.length_including_self())
}

pub(super) fn split_units<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
) -> std::result::Result<Option<Arc<str>>, DwarfError> {
    let (mut compile_units, mut unread, mut first) = (0, 0, None);
    for unit in catalog.units.iter().filter(|unit| !is_type_unit(unit)) {
        compile_units += 1;
        if split::is_skeleton(unit) && dwarf.split_of(unit).is_none() {
            unread += 1;
            first.get_or_insert(unit);
        }
    }

    let Some(first) = first else {
        return Ok(None);
    };

    let file = match first.dwo_name()? {
        Some(name) => Some(text(unit_dwarf(dwarf, first).attr_string(first, name)?).into_owned()),
        None => None,
    };

    let file = |such_as| file.map_or_else(String::new, |file| format!(", {such_as}{file}"));
    let reason = if compile_units == 1 {
        format!(
            "its compile unit is described in a split DWARF file{} that was not found or could \
             not be read; its functions are known only by their symbols, without inlines, \
             variables, or types",
            file("")
        )
    } else {
        format!(
            "{unread} of its {compile_units} compile units are described in split DWARF files{} \
             that were not found or could not be read; their functions are known only by their \
             symbols, without inlines, variables, or types",
            file("such as ")
        )
    };

    Ok(Some(reason.into()))
}

pub(super) fn unit_producers<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
) -> std::result::Result<Vec<Arc<str>>, DwarfError> {
    let mut producers = Vec::<Arc<str>>::new();
    for unit in catalog.units.iter() {
        let mut entries = unit.entries();
        let Some(root) = entries.next_dfs()? else {
            continue;
        };

        if let Some(producer) = string_attribute(dwarf, unit, root, gimli::DW_AT_producer)? {
            producers.push(producer);
        }
    }

    Ok(producers)
}

pub(super) fn comment_producers(object: &object::File<'_>) -> Vec<Arc<str>> {
    let Some(section) = object::Object::section_by_name(object, ".comment") else {
        return Vec::new();
    };
    let Ok(data) = object::ObjectSection::data(&section) else {
        return Vec::new();
    };
    data.split(|&byte| byte == 0)
        .filter(|entry| !entry.is_empty())
        .filter_map(|entry| std::str::from_utf8(entry).ok())
        .map(Arc::from)
        .collect()
}

pub(super) const DW_AT_GO_PACKAGE_NAME: gimli::DwAt = gimli::DwAt(0x2905);

pub(super) fn go_packages(
    dwarf: &DwarfSet<'_>,
    catalog: &UnitCatalog<'_>,
) -> std::result::Result<Vec<crate::model::PackageInfo>, DwarfError> {
    let mut packages = Vec::new();
    for unit in catalog.units.iter().filter(|unit| !is_type_unit(unit)) {
        let mut entries = unit.entries();
        let Some(root) = entries.next_dfs()? else {
            continue;
        };

        if let (Some(path), Some(name)) = (
            string_attribute(dwarf, unit, root, gimli::DW_AT_name)?,
            string_attribute(dwarf, unit, root, DW_AT_GO_PACKAGE_NAME)?,
        ) {
            packages.push(crate::model::PackageInfo { path, name });
        }
    }

    Ok(packages)
}

pub(super) fn unusable_table(
    error: &crate::debug_info::gopclntab::PclntabError,
) -> EmbeddedSymbolTable {
    EmbeddedSymbolTable::Unusable {
        reason: error.to_string().into(),
    }
}

pub(super) fn assign_go_symbol_roles(
    table: &crate::debug_info::gopclntab::GoTable,
    symbols: &mut [microscope_core::SymbolInfo],
) {
    let file_at = |address: u64| {
        let function = table.function_containing(address)?;
        Some(table.position(function, address).ok()??.file)
    };
    let file_of = |name: &str| {
        let symbol = symbols.iter().find(|symbol| &*symbol.name == name)?;
        file_at(symbol.address.get())
    };
    let library = crate::debug_info::roles::GoStd::new(
        file_of("runtime.main").as_deref(),
        file_of("main.main").as_deref(),
    );

    for symbol in symbols {
        let Some(function) = table
            .function_containing(symbol.address.get())
            .filter(|function| function.entry == symbol.address.get() && function.is_go())
        else {
            continue;
        };

        if let Ok(name) = table.name(function) {
            let library = file_at(symbol.address.get()).is_some_and(|file| library.contains(&file));
            symbol.role =
                crate::debug_info::roles::go_role(&name, Some(function.facts), false, library);
        }
    }
}

pub(super) fn go_code_ranges<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
) -> std::result::Result<Vec<AddressRange<ImageAddress>>, DwarfError> {
    let mut ranges = Vec::new();
    for unit in catalog.units.iter().filter(|unit| !is_type_unit(unit)) {
        let mut entries = unit.entries();
        let Some(root) = entries.next_dfs()? else {
            continue;
        };

        if matches!(
            root.attr_value(gimli::DW_AT_language),
            Some(gimli::AttributeValue::Language(gimli::DW_LANG_Go))
        ) {
            ranges.extend(die_code_ranges(dwarf, unit, root, &catalog.code)?);
        }
    }

    ranges.sort_unstable_by_key(|range| range.start);
    let mut merged: Vec<AddressRange<ImageAddress>> = Vec::with_capacity(ranges.len());
    for range in ranges {
        match merged.last_mut() {
            Some(last) if range.start <= last.end => last.end = last.end.max(range.end),
            _ => merged.push(range),
        }
    }

    Ok(merged)
}

pub(super) fn first_error<T, E>(
    results: Vec<std::result::Result<T, E>>,
) -> std::result::Result<Vec<T>, E> {
    results.into_iter().collect()
}

pub(super) fn type_signature_index(
    units: &[gimli::Unit<Reader<'_>>],
) -> std::result::Result<TypeSignatures, DwarfError> {
    let mut signatures = HashMap::new();
    for (unit_index, unit) in units.iter().enumerate() {
        let (gimli::UnitType::Type {
            type_signature,
            type_offset,
        }
        | gimli::UnitType::SplitType {
            type_signature,
            type_offset,
        }) = unit.header.type_()
        else {
            continue;
        };

        if signatures
            .insert(
                type_signature,
                DieKey {
                    unit: unit_index,
                    offset: type_offset.0,
                },
            )
            .is_some()
        {
            return Err(DwarfError::DuplicateTypeSignature(type_signature.0));
        }
    }

    Ok(signatures)
}

pub(super) fn is_type_unit(unit: &gimli::Unit<Reader<'_>>) -> bool {
    matches!(
        unit.header.type_(),
        gimli::UnitType::Type { .. } | gimli::UnitType::SplitType { .. }
    )
}

pub(in crate::debug_info) fn image_address_range(
    object: &object::File<'_>,
) -> std::result::Result<AddressRange<ImageAddress>, DwarfError> {
    let mut start = u64::MAX;
    let mut end = 0;

    for segment in object.segments() {
        if crate::debug_info::macho::is_pagezero_segment(&segment) {
            continue;
        }
        start = start.min(segment.address());
        end = end.max(
            segment
                .address()
                .checked_add(segment.size())
                .ok_or(gimli::Error::AddressOverflow)?,
        );
    }

    if start == u64::MAX
        && let Some(allocated) = crate::debug_info::gdb_jit::allocated_range(object)?
    {
        (start, end) = (allocated.start, allocated.end);
    }

    if start == u64::MAX {
        start = 0;
    }

    Ok(AddressRange {
        start: ImageAddress::new(start),
        end: ImageAddress::new(end),
    })
}
