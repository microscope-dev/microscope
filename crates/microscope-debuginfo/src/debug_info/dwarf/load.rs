use rayon::iter::IndexedParallelIterator as _;

use super::{
    AddressRange, Arc, Architecture, Binding, CodeRanges, Cow, DebugInfo, DieKey, DwarfError,
    DwarfSections, DwarfSet, DwarfUnwindInfo, EmbeddedSymbolTable, EndianSlice, Files, HashMap,
    HashMapExt, ImageAddress, IntoParallelIterator, IntoParallelRefIterator, LineTables, LoadKind,
    LoadLimits, ModuleImage, ModuleMetadata, Object, ObjectCode, ObjectSegment, ParallelIterator,
    Path, Reader, RunTimeEndian, Supplementary, TargetDescription, TypeSignatures, UnitCatalog,
    Units, code_bytes, decode_resume_points, describe_unit, describe_unit_offset, die_code_ranges,
    link_bodies_by_name, load_function_metadata, load_lines_remapped, load_unwind_info,
    parse_object, profile_cache_key, refine_proved_prologue_entries, skip_zig_header_lines, split,
    string_attribute, target_description, text, unit_dwarf, variables,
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
    inputs.extend(separate.map(|file| file.data.as_slice()));
    inputs.extend(rejected.map(|(file, _)| file.data.as_slice()));
    if let Supplementary::Found(file) = supplementary {
        inputs.push(file.data.as_slice());
    }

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

#[expect(clippy::too_many_arguments)]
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
    let mut loaded = wanted.into_iter().zip(data).collect::<HashMap<_, _>>();
    let sections = DwarfSections::load(|id| {
        Ok::<_, DwarfError>(loaded.remove(&id).unwrap_or(Cow::Borrowed(&[])))
    })?;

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

#[expect(
    clippy::too_many_lines,
    reason = "one loader assembles every table of an image from its sources"
)]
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
    let (sections, mut input) = match dwarf_use {
        DwarfUse::Read => load_sections(dwarf_object, limits)?,
        DwarfUse::Deferred | DwarfUse::Unusable(_) => (
            DwarfSections::load(|_| Ok::<_, DwarfError>(Cow::Borrowed(&[][..])))?,
            0,
        ),
    };

    let supplementary_sections = supplementary_object
        .as_ref()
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

    let endian = if object.is_little_endian() {
        RunTimeEndian::Little
    } else {
        RunTimeEndian::Big
    };

    let mut dwarf = sections.borrow_with_sup(supplementary_sections.as_ref(), |section| {
        EndianSlice::new(section, endian)
    });

    dwarf.populate_abbreviations_cache(gimli::AbbreviationsCacheStrategy::Duplicates);
    if let Some(supplementary) = dwarf.sup.as_mut().and_then(Arc::get_mut) {
        supplementary.populate_abbreviations_cache(gimli::AbbreviationsCacheStrategy::Duplicates);
    }
    let mut files = Files::default();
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

    let units = first_error(
        headers
            .into_par_iter()
            .map(|header| {
                dwarf.unit(header).map_err(|error| {
                    DwarfError::from(error).within(|| unit_failure(&dwarf, &header))
                })
            })
            .collect(),
    )?;

    let dwo_files: Vec<(usize, Vec<u8>)> = split::read_files(&dwarf, &units, program)
        .into_iter()
        .filter_map(|(index, found)| found.ok().map(|(_, bytes)| (index, bytes)))
        .collect();
    let dwo_bytes: u64 = dwo_files.iter().map(|(_, bytes)| bytes.len() as u64).sum();
    microscope_infra::count!("dwo_bytes", dwo_bytes);
    input += dwo_bytes;
    let dwo_sections: Vec<(usize, Sections<'_>)> = dwo_files
        .iter()
        .filter_map(|(index, bytes)| Some((*index, split::sections(bytes)?)))
        .collect();

    let loaded_debug_map = if matches!(dwarf_use, DwarfUse::Read)
        && !matches!(separate, Separate::Used(_))
        && units.is_empty()
        && object.format() == object::BinaryFormat::MachO
    {
        super::debug_map::parse(&object).map(|map| super::debug_map::load_objects(&map, limits))
    } else {
        None
    };
    let debug_map_warnings: Option<Arc<str>> = loaded_debug_map.as_ref().and_then(|loaded| {
        let first = loaded.warnings.first()?;
        let msg = if loaded.warnings.len() == 1 {
            first.clone()
        } else {
            format!(
                "{first} (and {} more object files)",
                loaded.warnings.len() - 1
            )
        };
        Some(msg.into())
    });

    let (dwarf, units, unit_groups) = if let Some(loaded) = &loaded_debug_map {
        input = input.saturating_add(loaded.input_bytes);
        split::with_object_units(dwarf, &loaded.objects, endian)
    } else {
        let (dwarf, units) = split::with_split_units(dwarf, units, &dwo_sections, endian);
        (dwarf, units, Vec::new())
    };
    let units = Units::load(&dwarf, units)?.with_groups(unit_groups);
    let catalog = UnitCatalog {
        type_signatures: type_signature_index(&units)?,
        units,
        code: CodeRanges(crate::debug_info::elf::executable_ranges(&object)),
    };

    microscope_infra::count!("units", catalog.units.len());
    drop(phase);

    let (mut go_table, mut runtime_function_table) =
        match crate::debug_info::gopclntab::load(&object) {
            Ok(Some(table)) => (Some(Arc::new(table)), EmbeddedSymbolTable::Loaded),
            Ok(None) => (None, EmbeddedSymbolTable::Absent),
            Err(error) => (None, unusable_table(&error)),
        };

    let (function_metadata, unit_lines) = rayon::join(
        || {
            let _phase = microscope_infra::span!("functions");
            load_function_metadata(&dwarf, &catalog, go_table.as_deref(), &mut files)
        },
        || {
            let _phase = microscope_infra::span!("lines");
            catalog
                .units
                .par_iter()
                .enumerate()
                .filter(|(_, unit)| !is_type_unit(unit))
                .map(|(unit_index, unit)| {
                    let mut files = Files::default();
                    let mut tables = LineTables::default();
                    let program = catalog.units.line_program(unit);
                    let remap = loaded_debug_map.as_ref().and_then(|loaded| {
                        let group = catalog.units.group_of(unit_index)?;
                        loaded.objects.get(group).map(|obj| &obj.remap)
                    });
                    load_lines_remapped(
                        &dwarf,
                        unit,
                        program,
                        &catalog.code,
                        None,
                        remap,
                        &mut files,
                        &mut tables,
                    )
                    .map_err(|error| {
                        error.within(|| format!("the line program of {}", describe_unit(unit)))
                    })?;
                    Ok::<_, DwarfError>((files, tables))
                })
                .collect::<Vec<_>>()
        },
    );
    let mut function_metadata = function_metadata?;
    let unit_lines = first_error(unit_lines)?;
    let phase = microscope_infra::span!("lines.merge");

    let unit_lines = unit_lines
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
    let mut line_tables = LineTables::concat(&unit_lines)?;
    crate::model::free(unit_lines, line_tables.rows.len());

    microscope_infra::count!("line_rows", line_tables.rows.len());
    drop(phase);

    let phase = microscope_infra::span!("go_completion");
    let code = |address: u64, length: usize| {
        code_bytes(&object, address, address.checked_add(length as u64)?)
    };

    if let Some(table) = &go_table
        && let Err(error) = crate::debug_info::gopclntab::complete_metadata(
            table,
            code,
            &mut crate::debug_info::gopclntab::Catalog {
                functions: &mut function_metadata.functions,
                code_instances: &mut function_metadata.code_instances,
                lines: &mut line_tables,
                source_file: &mut |path| files.intern(path),
            },
        )
    {
        runtime_function_table = unusable_table(&error);
        go_table = None;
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

    drop(phase);
    let phase = microscope_infra::span!("prologues");

    let statements = line_tables.statements_by_address();
    crate::debug_info::roles::link_loop_bodies(&mut function_metadata.functions);
    refine_proved_prologue_entries(
        &object,
        target,
        &statements,
        &mut function_metadata.code_instances,
    );
    skip_zig_header_lines(
        &statements,
        &function_metadata.functions,
        &mut function_metadata.code_instances,
    );

    drop(phase);

    let (variables, unwind_and_symbols) = rayon::join(
        || {
            let _phase = microscope_infra::span!("variables");
            let read = |files: &mut Files, locals| {
                variables::load_variable_info(
                    &dwarf,
                    &catalog,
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

            match read(&mut files, variables::Locals::Read) {
                Err(error @ DwarfError::Budget { .. }) => {
                    let _phase = microscope_infra::span!("variables.without_locals");
                    files.truncate(known);
                    read(&mut files, variables::Locals::LeftOut)
                        .map(|variables| (variables, Some(error)))
                }
                read => read.map(|variables| (variables, None)),
            }
        },
        || {
            let _phase = microscope_infra::span!("unwind_and_symbols");
            let go_code = go_code_ranges(&dwarf, &catalog)?;
            let go = go_table.as_ref().map(|table| {
                let (bytes, facts) = table.source();
                crate::image::unwind::GoTableData {
                    bytes: Arc::clone(bytes),
                    facts,
                    frame_saves: crate::debug_info::gopclntab::frame_saves(table, code),
                }
            });
            let unwind = load_unwind_info(
                &object,
                debug_object.as_ref(),
                target,
                go_code,
                go,
                limits.most_decompressed,
                matches!(dwarf_use, DwarfUse::Deferred),
                extensions,
            )?;
            let symbols = crate::debug_info::elf::load_symbols(
                &object,
                debug_object.as_ref(),
                &unwind.function_ranges(),
            );

            Ok::<_, DwarfError>((unwind, symbols))
        },
    );

    let (mut variables, locals_left_out) =
        variables.map_err(|error| error.within(|| "its variables and types".to_owned()))?;
    let locals_left_out = locals_left_out.map(|error| -> Arc<str> {
        format!("its locals and parameters were left out, as {error}").into()
    });
    let (unwind, mut symbols) = unwind_and_symbols?;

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

    let phase = microscope_infra::span!("resume_points");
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

    let resume_points = if target.architecture == Architecture::X86_64 {
        decode_resume_points(
            &object,
            &statements,
            &function_metadata.functions,
            &mut function_metadata.code_instances,
            &coroutines,
        )
    } else {
        Vec::new()
    };
    drop(statements);

    let held = variables::coroutine::held_ranges(
        &ObjectCode(&object),
        &variables.variables,
        &function_metadata.code_instances,
        &resume_points,
    );
    drop(phase);
    symbols.sources.runtime_function_table = runtime_function_table;
    if let Some(table) = &go_table {
        assign_go_symbol_roles(table, &mut symbols.symbols);
    }

    let mut thread_locals = crate::debug_info::elf::load_thread_locals(&object);
    let mut extension_payloads = Vec::new();
    for ext in extensions {
        let mut augment = crate::extension::ImageAugment {
            functions: &mut function_metadata.functions,
            symbols: &mut symbols.symbols,
            thread_locals: &mut thread_locals,
        };
        if let Some(payload) = ext.augment(&object, debug_object.as_ref(), &mut augment) {
            extension_payloads.push((ext.tag(), payload));
        }
    }

    Ok(Read {
        target,
        address_range: image_address_range(&object)?,
        metadata: ModuleMetadata {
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
            resumes: crate::image::resumes::Resumes {
                points: resume_points,
                held,
            },
            declarations: crate::image::declarations::Declarations {
                producers: {
                    let mut producers = unit_producers(&dwarf, &catalog)?;
                    if producers.is_empty() {
                        producers = comment_producers(&object);
                    }
                    producers
                },
                ..variables.declarations
            },
            packages: go_packages(&dwarf, &catalog)?,
            files,
            lines: line_tables,
            unwind: Some(unwind),
            sections: crate::debug_info::elf::load_sections(&object),
            thread_local_storage: crate::debug_info::elf::has_thread_local_storage(&object),
            thread_locals,
            extensions: extension_payloads,
            debug_information: match dwarf_use {
                DwarfUse::Deferred => microscope_core::DebugInformation::Incomplete {
                    reason: "unit DWARF deferred until collection ends".into(),
                },
                DwarfUse::Unusable(reason) => {
                    microscope_core::DebugInformation::Unusable { reason }
                }
                DwarfUse::Read => match (
                    split_units(&dwarf, &catalog)?,
                    &locals_left_out,
                    &debug_map_warnings,
                ) {
                    (Some(split), Some(locals), _) => {
                        microscope_core::DebugInformation::Incomplete {
                            reason: format!("{locals}; and {split}").into(),
                        }
                    }
                    (Some(reason), None, _) => {
                        microscope_core::DebugInformation::Incomplete { reason }
                    }
                    (None, Some(locals), Some(oso)) => {
                        microscope_core::DebugInformation::Incomplete {
                            reason: format!("{locals}; and {oso}").into(),
                        }
                    }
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
            },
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
            embedded_views: {
                let mut views = embedded_views(dwarf_object, limits.most_decompressed)?;
                if views.is_empty() && debug_object.is_some() {
                    views = embedded_views(&object, limits.most_decompressed)?;
                }
                if views.is_empty()
                    && let Some(loaded) = &loaded_debug_map
                    && !loaded.embedded_views.is_empty()
                {
                    views.clone_from(&loaded.embedded_views);
                }
                views
            },
        },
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
    for symbol in symbols {
        let Some(function) = table
            .function_containing(symbol.address.get())
            .filter(|function| function.entry == symbol.address.get() && function.is_go())
        else {
            continue;
        };

        if let Ok(name) = table.name(function) {
            symbol.role = crate::debug_info::roles::go_role(&name, Some(function.facts), false);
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
