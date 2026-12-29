use super::{
    AddressRange, Arc, BTreeMap, BreakpointEntry, CodeInstanceId, CodeInstanceInfo,
    CodeInstanceKind, DwarfError, DwarfSet, EntryProvenance, Files, FunctionId, FunctionInfo,
    Futures, HashMap, HashMapExt, ImageAddress, IndexedParallelIterator, IntoParallelIterator,
    IntoParallelRefIterator, ParallelIterator, PathBuf, Reader, SourceLanguage, SourceLocation,
    UnitCatalog, collect_targeted_unit_dies, containing_instance, definition_of, describe_unit,
    die_code_ranges, first_error, future_of, is_type_unit, raw_function, raw_function_with_ranges,
    string_attribute, unit_dwarf, unit_language,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct DieKey {
    pub(super) unit: usize,
    pub(super) offset: usize,
}

#[derive(Clone)]
pub(super) struct DieMap<V> {
    pub(super) first: usize,
    pub(super) units: Vec<HashMap<usize, V>>,
}

impl<V> Default for DieMap<V> {
    fn default() -> Self {
        Self {
            first: 0,
            units: Vec::new(),
        }
    }
}

impl<V> DieMap<V> {
    pub(super) fn unit(&self, unit: usize) -> Option<&HashMap<usize, V>> {
        self.units.get(unit.checked_sub(self.first)?)
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "the maps were just extended to hold `index`"
    )]
    pub(super) fn unit_mut(&mut self, unit: usize) -> &mut HashMap<usize, V> {
        if self.units.is_empty() {
            self.first = unit;
        } else if unit < self.first {
            self.units.splice(
                0..0,
                std::iter::repeat_with(HashMap::new).take(self.first - unit),
            );
            self.first = unit;
        }

        let index = unit - self.first;
        if index >= self.units.len() {
            self.units.resize_with(index + 1, HashMap::new);
        }

        &mut self.units[index]
    }

    pub(super) fn get(&self, key: &DieKey) -> Option<&V> {
        self.unit(key.unit)?.get(&key.offset)
    }

    pub(super) fn contains_key(&self, key: &DieKey) -> bool {
        self.get(key).is_some()
    }

    pub(super) fn insert(&mut self, key: DieKey, value: V) -> Option<V> {
        self.unit_mut(key.unit).insert(key.offset, value)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.units.iter().all(HashMap::is_empty)
    }

    pub(super) fn remove(&mut self, key: &DieKey) -> Option<V> {
        let index = key.unit.checked_sub(self.first)?;
        self.units.get_mut(index)?.remove(&key.offset)
    }

    pub(super) fn into_entries(self) -> impl Iterator<Item = (DieKey, V)> {
        let first = self.first;
        self.units
            .into_iter()
            .enumerate()
            .flat_map(move |(index, entries)| {
                entries.into_iter().map(move |(offset, value)| {
                    (
                        DieKey {
                            unit: first + index,
                            offset,
                        },
                        value,
                    )
                })
            })
    }

    pub(super) fn extend(&mut self, other: Self) {
        let first = other.first;
        for (index, entries) in other.units.into_iter().enumerate() {
            if entries.is_empty() {
                continue;
            }

            let unit = self.unit_mut(first + index);
            if unit.is_empty() {
                *unit = entries;
            } else {
                unit.extend(entries);
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RawFunctionKind {
    Subprogram,
    Inline,
}

pub(super) struct RawFunction {
    pub(super) key: DieKey,

    pub(super) language: SourceLanguage,
    pub(super) kind: RawFunctionKind,
    pub(super) parent: Option<DieKey>,
    pub(super) abstract_origin: Option<DieKey>,
    pub(super) specification: Option<DieKey>,
    pub(super) name: Option<Arc<str>>,
    pub(super) linkage_name: Option<Arc<str>>,

    pub(super) trampoline: bool,

    pub(super) main_subprogram: bool,
    pub(super) declaration: Option<SourceLocation>,
    pub(super) call_site: Option<SourceLocation>,

    pub(super) ranges: Arc<[AddressRange<ImageAddress>]>,
    pub(super) entry: Option<ImageAddress>,

    pub(super) namespace: Option<Arc<str>>,

    pub(super) returns: Option<DieKey>,
}

pub(super) struct FunctionMetadata {
    pub(super) functions: Vec<FunctionInfo>,
    pub(super) code_instances: Vec<CodeInstanceInfo>,

    pub(super) instance_ids: DieMap<CodeInstanceId>,

    pub(super) body_futures: Vec<(FunctionId, Arc<str>)>,
}

pub(super) fn load_function_metadata<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    go_table: Option<&crate::debug_info::gopclntab::GoTable>,
    files: &mut Files,
) -> std::result::Result<FunctionMetadata, DwarfError> {
    load_function_metadata_with_mode(dwarf, catalog, go_table, files, false, None)
}

#[expect(
    clippy::indexing_slicing,
    reason = "each definition is an index into `raw`, from `definition_of`, and each table \
              indexed by one is `raw.len()` long"
)]
#[expect(
    clippy::too_many_lines,
    reason = "coordinates DIE collection, abstract-origin resolution, Go merging, and role classification"
)]
pub(super) fn load_function_metadata_with_mode<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    go_table: Option<&crate::debug_info::gopclntab::GoTable>,
    files: &mut Files,
    allow_missing_refs: bool,
    pc_filter: Option<(&[ImageAddress], &std::collections::BTreeSet<usize>, bool)>,
) -> std::result::Result<FunctionMetadata, DwarfError> {
    let phase = microscope_infra::span!("functions.collect");
    let (raw, futures) = match pc_filter {
        Some((pcs, primary_units, keep_matched_inlines)) => collect_function_dies_for_pcs(
            dwarf,
            catalog,
            files,
            pcs,
            primary_units,
            keep_matched_inlines,
        )?,
        None => collect_function_dies(dwarf, catalog, files, allow_missing_refs)?,
    };
    microscope_infra::count!("function_dies", raw.len());
    drop(phase);
    let _phase = microscope_infra::span!("functions.resolve");

    let definitions = first_error(
        raw.par_iter()
            .map(|function| definition_of(function.key, &raw))
            .collect(),
    )?;

    let mut concrete = vec![false; raw.len()];
    for (function, definition) in raw.iter().zip(&definitions) {
        if !function.ranges.is_empty() {
            concrete[*definition] = true;
        }
    }

    let mut seen = vec![false; raw.len()];
    let order = definitions
        .iter()
        .copied()
        .filter(|definition| !std::mem::replace(&mut seen[*definition], true))
        .collect::<Vec<_>>();
    let named = order
        .par_iter()
        .map(|definition| {
            let origin = &raw[*definition];

            function_name(origin).map(|name| {
                let role = match origin_role(origin, &name, &futures) {
                    microscope_core::CodeRole::Ordinary if in_zig_library(origin, catalog) => {
                        microscope_core::CodeRole::Library
                    }
                    role => role,
                };
                (name, role)
            })
        })
        .collect::<Vec<_>>();

    let mut function_ids = vec![None; raw.len()];
    let mut nameless = vec![false; raw.len()];
    let mut named_definitions = Vec::new();
    for (definition, named) in order.iter().zip(&named) {
        if named.is_some() {
            let id = u32::try_from(named_definitions.len())
                .map_err(|_| gimli::Error::UnsupportedOffset)?;
            function_ids[*definition] = Some(FunctionId::new(id));
            named_definitions.push(*definition);
        } else {
            nameless[*definition] = concrete[*definition];
        }
    }

    let named = named.into_iter().flatten().collect::<Vec<_>>();
    let mut functions = named_definitions
        .par_iter()
        .zip(named)
        .enumerate()
        .map(|(id, (definition, (name, role)))| {
            let origin = &raw[*definition];
            FunctionInfo {
                #[expect(clippy::cast_possible_truncation, reason = "numbered as u32 above")]
                id: FunctionId::new(id as u32),
                name,
                linkage_name: origin.linkage_name.clone(),
                declaration: origin.declaration.clone(),
                language: origin.language,
                role,
                enclosing: None,
                coroutine: None,
                generics: Arc::from([]),
                main_subprogram: origin.main_subprogram,
            }
        })
        .collect::<Vec<_>>();
    let trampolines = named_definitions
        .par_iter()
        .map(|definition| raw[*definition].trampoline)
        .collect::<Vec<_>>();
    let body_futures = body_futures(&raw, &named_definitions, &function_ids);

    let (code_instances, instance_ids) =
        code_instances(&raw, &definitions, &function_ids, &nameless)?;
    microscope_infra::count!("functions", functions.len());
    microscope_infra::count!("code_instances", code_instances.len());
    let roles = microscope_infra::span!("functions.roles");
    assign_go_function_roles(
        &mut functions,
        &trampolines,
        files.paths(),
        &code_instances,
        go_table,
    );
    crate::debug_info::roles::mark_library(&mut functions, files.paths(), |function| {
        // GNAT writes an instance of a generic into the function that makes it.
        let index = *named_definitions.get(function.id.index())?;
        (function.language == SourceLanguage::Ada)
            .then(|| enclosing_file(&raw, index))
            .flatten()
    });
    drop(roles);
    let records = raw.len();
    crate::model::free(raw, records);

    Ok(FunctionMetadata {
        functions,
        code_instances,
        instance_ids,
        body_futures,
    })
}

pub(super) fn body_futures(
    raw: &RawFunctions,
    definitions: &[usize],
    function_ids: &[Option<FunctionId>],
) -> Vec<(FunctionId, Arc<str>)> {
    definitions
        .par_iter()
        .filter_map(|definition| {
            let origin = &raw[*definition];
            if origin.language != SourceLanguage::Rust {
                return None;
            }

            let future = origin
                .name
                .as_deref()
                .zip(origin.namespace.as_deref())
                .and_then(|(name, namespace)| {
                    crate::debug_info::coroutines::body_future(name, namespace)
                })?;
            Some((
                function_ids.get(*definition).copied().flatten()?,
                Arc::from(future),
            ))
        })
        .collect()
}

#[expect(
    clippy::indexing_slicing,
    reason = "definitions and function indexes are into `raw`, and each table indexed by one \
              is `raw.len()` long"
)]
pub(super) fn code_instances(
    raw: &RawFunctions,
    definitions: &[usize],
    function_ids: &[Option<FunctionId>],
    nameless: &[bool],
) -> std::result::Result<(Vec<CodeInstanceInfo>, DieMap<CodeInstanceId>), DwarfError> {
    debug_assert!(
        nameless.len() == raw.len() && function_ids.len() == raw.len(),
        "{} functions, but {} nameless flags and {} function ids",
        raw.len(),
        nameless.len(),
        function_ids.len(),
    );

    let has_code = raw
        .par_iter()
        .zip(definitions)
        .map(|(function, definition)| !function.ranges.is_empty() && !nameless[*definition])
        .collect::<Vec<_>>();
    let mut instances = vec![None; raw.len()];
    let mut instance_functions = Vec::new();
    for ((index, has_code), definition) in has_code.into_iter().enumerate().zip(definitions) {
        if has_code {
            let id = CodeInstanceId::new(
                u32::try_from(instance_functions.len())
                    .map_err(|_| gimli::Error::UnsupportedOffset)?,
            );
            let Some(of) = function_ids[*definition] else {
                let key = raw[index].key;
                return Err(DwarfError::ReferencedFunctionMissing {
                    unit: key.unit,
                    offset: key.offset,
                });
            };
            instances[index] = Some(id);
            instance_functions.push((index, of));
        }
    }

    let instance_ids = DieMap {
        first: 0,
        units: raw
            .units
            .par_iter()
            .zip(&raw.starts)
            .map(|(unit, start)| {
                (*start..)
                    .zip(unit)
                    .filter_map(|(index, function)| Some((function.key.offset, instances[index]?)))
                    .collect()
            })
            .collect(),
    };

    let code_instances = instance_functions
        .par_iter()
        .enumerate()
        .map(|(id, (index, of))| {
            let function = &raw[*index];
            CodeInstanceInfo {
                #[expect(clippy::cast_possible_truncation, reason = "numbered as u32 above")]
                id: CodeInstanceId::new(id as u32),
                function: *of,
                parent: match function.kind {
                    RawFunctionKind::Inline => {
                        containing_instance(function.parent, raw, &instances)
                    }
                    RawFunctionKind::Subprogram => None,
                },
                kind: match function.kind {
                    RawFunctionKind::Subprogram => CodeInstanceKind::OutOfLine,
                    RawFunctionKind::Inline => CodeInstanceKind::Inline {
                        call_site: function.call_site.clone(),
                    },
                },
                ranges: Arc::clone(&function.ranges),
                breakpoint_entry: breakpoint_entry(function),
            }
        })
        .collect::<Vec<_>>();

    Ok((code_instances, instance_ids))
}

pub(super) fn origin_role(
    origin: &RawFunction,
    name: &str,
    futures: &Futures,
) -> microscope_core::CodeRole {
    let role = crate::debug_info::roles::function_role(
        origin.linkage_name.as_deref().unwrap_or(name),
        origin.trampoline || builds_future(origin, futures),
    );

    if origin.language == SourceLanguage::Rust && role != microscope_core::CodeRole::Wrapper {
        if let (Some(namespace), Some(own)) = (&origin.namespace, &origin.name)
            && let Some(rust) = crate::debug_info::roles::rust_role(namespace, own)
        {
            return rust;
        }
        if let Some((namespace, own)) = name.rsplit_once("::")
            && let Some(rust) = crate::debug_info::roles::rust_role(namespace, own)
        {
            return rust;
        }
    }

    if origin.language == SourceLanguage::D
        && role == microscope_core::CodeRole::Ordinary
        && origin
            .linkage_name
            .as_deref()
            .is_some_and(crate::debug_info::roles::is_d_library)
    {
        return microscope_core::CodeRole::Library;
    }

    // What the compiler writes for a class, such as its destructor, has no file.
    if origin.language == SourceLanguage::Cpp
        && origin.declaration.is_none()
        && role == microscope_core::CodeRole::Ordinary
        && origin
            .namespace
            .as_deref()
            .is_some_and(crate::debug_info::roles::is_cpp_library)
    {
        return microscope_core::CodeRole::Library;
    }

    role
}

fn enclosing_file(raw: &RawFunctions, index: usize) -> Option<microscope_core::SourceFileId> {
    let mut parent = raw[index].parent;
    while let Some(current) = parent {
        let function = &raw[raw.at(current).ok()?];
        if let Some(declaration) = &function.declaration {
            return Some(declaration.file);
        }
        parent = function.parent;
    }

    None
}

fn in_zig_library(function: &RawFunction, catalog: &UnitCatalog<'_>) -> bool {
    function.language == SourceLanguage::Zig
        && function.declaration.is_none()
        && catalog
            .units
            .unit(function.key.unit)
            .ok()
            .and_then(|unit| unit.comp_dir.as_ref())
            .is_some_and(|directory| {
                crate::debug_info::roles::is_zig_library(&super::text(*directory))
            })
}

pub(super) fn written_name(language: SourceLanguage, name: &str) -> Option<String> {
    match language {
        SourceLanguage::Nim => microscope_core::demangle::qualified_name(name),
        SourceLanguage::Ada => microscope_core::demangle::ada_name(name),
        _ => None,
    }
}

pub(super) fn own_name(language: SourceLanguage, name: &str) -> Option<String> {
    let written = written_name(language, name);
    let qualified = written.as_deref().unwrap_or(name);
    let own = match language {
        SourceLanguage::Nim | SourceLanguage::Odin => qualified.rsplit("::").next(),
        SourceLanguage::Ada => qualified.rsplit('.').next(),
        _ => None,
    };

    own.map(str::to_owned).or(written)
}

pub(super) fn function_name(function: &RawFunction) -> Option<Arc<str>> {
    if let Some(written) = function
        .name
        .as_deref()
        .and_then(|name| written_name(function.language, name))
    {
        return Some(written.into());
    }

    let name = function.name.clone().or_else(|| {
        function
            .linkage_name
            .as_deref()
            .and_then(microscope_core::demangle::demangle)
            .map(Arc::from)
    });

    match (&name, &function.namespace) {
        (Some(raw), Some(namespace)) if function.language == SourceLanguage::Rust => {
            crate::debug_info::coroutines::body_name(raw, namespace).or(name)
        }
        _ => name,
    }
}

pub(super) fn link_bodies_by_name(
    functions: &mut [FunctionInfo],
    body_futures: &[(FunctionId, Arc<str>)],
    types: &[microscope_core::TypeNode],
    coroutines: &BTreeMap<
        microscope_core::TypeId,
        std::result::Result<microscope_core::CoroutineInfo, Arc<str>>,
    >,
) {
    if body_futures.iter().all(|(function, _)| {
        functions
            .get(function.index())
            .is_none_or(|function| function.coroutine.is_some())
    }) {
        return;
    }

    let mut named: HashMap<String, Vec<microscope_core::TypeId>> = HashMap::new();
    for ty in coroutines
        .iter()
        .filter_map(|(ty, info)| info.is_ok().then_some(*ty))
    {
        let Some(microscope_core::TypeNode::Resolved(info)) = types.get(ty.index()) else {
            continue;
        };

        let Some(identity) = info.identity.as_deref() else {
            continue;
        };

        let mut name = identity.path.join("::");
        name.push_str("::");
        name.push_str(&info.name);
        named.entry(name).or_default().push(ty);
    }

    for (function, future) in body_futures {
        let Some(function) = functions.get_mut(function.index()) else {
            continue;
        };
        if function.coroutine.is_none()
            && let Some(ty) = named.get(&**future).and_then(|types| types.first())
        {
            function.coroutine = Some(*ty);
        }
    }
}

pub(super) fn builds_future(function: &RawFunction, futures: &Futures) -> bool {
    function.language == SourceLanguage::Rust
        && function
            .returns
            .and_then(|returns| futures.get(&returns))
            .zip(
                function
                    .name
                    .as_deref()
                    .and_then(crate::debug_info::coroutines::without_arguments),
            )
            .is_some_and(|(of, own)| **of == *own)
}

pub(super) fn breakpoint_entry(function: &RawFunction) -> Option<BreakpointEntry> {
    function
        .entry
        .filter(|entry| function.ranges.iter().any(|range| range.contains(*entry)))
        .map(|address| BreakpointEntry {
            address,
            provenance: EntryProvenance::Explicit,
        })
        .or_else(|| {
            function.ranges.first().map(|range| BreakpointEntry {
                address: range.start,
                provenance: EntryProvenance::RangeStart,
            })
        })
}

/// Where each function that has no file is inlined, and none is inlined in it.
fn inlined_only(
    functions: &[FunctionInfo],
    instances: &[CodeInstanceInfo],
) -> HashMap<FunctionId, ImageAddress> {
    let mut within: HashMap<CodeInstanceId, Vec<AddressRange<ImageAddress>>> = HashMap::new();
    let without_a_file = |instance: &&CodeInstanceInfo| {
        functions
            .get(instance.function.index())
            .is_some_and(|function| {
                function.declaration.is_none() && function.language == SourceLanguage::Go
            })
    };
    for instance in instances.iter().filter(without_a_file) {
        within.entry(instance.id).or_default();
    }
    for instance in instances {
        if let Some(inner) = instance.parent.and_then(|parent| within.get_mut(&parent)) {
            inner.extend(instance.ranges.iter().copied());
        }
    }

    let mut places = HashMap::new();
    for instance in instances.iter().filter(without_a_file) {
        let inner = within.get(&instance.id).map_or(&[][..], Vec::as_slice);
        // The first address, or the end of what is inlined there.
        let own = instance
            .ranges
            .iter()
            .map(|range| range.start)
            .chain(inner.iter().map(|range| range.end))
            .find(|at| instance.contains(*at) && !inner.iter().any(|range| range.contains(*at)));
        if let Some(own) = own {
            places.entry(instance.function).or_insert(own);
        }
    }

    places
}

pub(super) fn assign_go_function_roles(
    functions: &mut [FunctionInfo],
    trampolines: &[bool],
    source_files: &[PathBuf],
    instances: &[CodeInstanceInfo],
    go_table: Option<&crate::debug_info::gopclntab::GoTable>,
) {
    let cgo = crate::debug_info::roles::cgo_generated(functions, source_files);
    let runtime_c = crate::debug_info::roles::cgo_runtime(functions, source_files);
    let inlined = go_table.map(|table| (table, inlined_only(functions, instances)));
    let library = crate::debug_info::roles::go_library(functions, source_files, |function| {
        let (table, inlined) = inlined.as_ref()?;
        let address = inlined.get(&function.id)?.get();
        let around = table.function_containing(address)?;
        Some(table.position(around, address).ok()??.file)
    });
    let generated = crate::debug_info::roles::abi_wrappers(functions, source_files)
        .into_iter()
        .zip(trampolines)
        .zip(&cgo)
        .map(|((abi_wrapper, trampoline), cgo)| abi_wrapper || *trampoline || *cgo)
        .collect::<Vec<_>>();
    let mut facts = vec![None; functions.len()];

    if let Some(table) = go_table {
        for instance in instances
            .iter()
            .filter(|instance| matches!(instance.kind, CodeInstanceKind::OutOfLine))
        {
            let Some(entry) = instance.ranges.first().map(|range| range.start.get()) else {
                continue;
            };

            if let Some(facts) = facts.get_mut(instance.function.index()) {
                *facts = table
                    .function_containing(entry)
                    .filter(|function| function.entry == entry)
                    .map(|function| function.facts);
            }
        }
    }

    for (((function, (facts, generated)), runtime_c), library) in functions
        .iter_mut()
        .zip(facts.into_iter().zip(generated))
        .zip(runtime_c)
        .zip(library)
    {
        if function.language == SourceLanguage::Go {
            function.role =
                crate::debug_info::roles::go_role(&function.name, facts, generated, library);
        } else if function.role == microscope_core::CodeRole::Ordinary {
            if generated {
                function.role = microscope_core::CodeRole::Wrapper;
            } else if runtime_c && go_table.is_some() {
                function.role = microscope_core::CodeRole::RuntimeInternal;
            }
        }
    }
}

#[derive(Default)]
pub(super) struct UnitFunctions {
    pub(super) functions: Vec<RawFunction>,
    pub(super) futures: Futures,
    pub(super) files: UnitFiles,
}

#[derive(Default)]
pub(super) struct UnitFiles {
    pub(super) files: Files,

    pub(super) by_index: HashMap<u64, Option<microscope_core::SourceFileId>>,
}

pub(super) struct RawFunctions {
    pub(super) units: Vec<Vec<RawFunction>>,

    pub(super) starts: Vec<usize>,

    pub(super) unit_of: Vec<u32>,
}

impl RawFunctions {
    pub(super) fn len(&self) -> usize {
        self.starts.last().copied().unwrap_or(0)
    }

    pub(super) fn iter(&self) -> impl Iterator<Item = &RawFunction> {
        self.units.iter().flatten()
    }

    pub(super) fn par_iter(&self) -> impl IndexedParallelIterator<Item = &RawFunction> {
        (0..self.len()).into_par_iter().map(|index| &self[index])
    }

    pub(super) fn at(&self, key: DieKey) -> std::result::Result<usize, DwarfError> {
        self.units
            .get(key.unit)
            .and_then(|unit| {
                unit.binary_search_by_key(&key.offset, |function| function.key.offset)
                    .ok()
            })
            .and_then(|index| Some(self.starts.get(key.unit)? + index))
            .ok_or(DwarfError::ReferencedFunctionMissing {
                unit: key.unit,
                offset: key.offset,
            })
    }
}

impl std::ops::Index<usize> for RawFunctions {
    type Output = RawFunction;

    #[expect(
        clippy::indexing_slicing,
        reason = "callers index below `len()`, `unit_of` names the unit of each function, and \
                  `starts` has one more entry than `units`"
    )]
    fn index(&self, index: usize) -> &RawFunction {
        debug_assert!(index < self.len(), "function {index} of {}", self.len());
        let unit = self.unit_of[index] as usize;
        &self.units[unit][index - self.starts[unit]]
    }
}

pub(super) fn collect_function_dies<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    files: &mut Files,
    allow_missing_refs: bool,
) -> std::result::Result<(RawFunctions, Futures), DwarfError> {
    let batches = first_error(
        catalog
            .units
            .par_iter()
            .enumerate()
            .map(|(index, unit)| {
                collect_unit_functions(dwarf, catalog, index, allow_missing_refs)
                    .map_err(|error| error.within(|| describe_unit(unit)))
            })
            .collect(),
    )?;
    let _merge = microscope_infra::span!("functions.merge");
    let mut futures = Futures::new();
    let mut starts = vec![0];
    let mut renumbered = Vec::with_capacity(batches.len());
    for batch in batches {
        let ids = batch
            .files
            .files
            .paths()
            .iter()
            .map(|path| files.intern(path.clone()))
            .collect::<Vec<_>>();
        starts.push(starts.last().copied().unwrap_or(0) + batch.functions.len());
        futures.extend(batch.futures);
        renumbered.push((batch.functions, ids));
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "a unit's functions name only its own files, which `ids` maps one to one"
    )]
    let units: Vec<Vec<RawFunction>> = renumbered
        .into_par_iter()
        .map(|(mut functions, ids)| {
            for function in &mut functions {
                for location in [&mut function.declaration, &mut function.call_site]
                    .into_iter()
                    .flatten()
                {
                    location.file = ids[location.file.index()];
                }
            }

            functions
        })
        .collect();

    let unit_of = (0..units.len())
        .into_par_iter()
        .flat_map_iter(|unit: usize| {
            #[expect(clippy::cast_possible_truncation, reason = "units are numbered by u32")]
            std::iter::repeat_n(unit as u32, units.get(unit).map_or(0, Vec::len))
        })
        .collect();

    Ok((
        RawFunctions {
            units,
            starts,
            unit_of,
        },
        futures,
    ))
}

pub(super) fn collect_unit_functions<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    unit_index: usize,
    allow_missing_refs: bool,
) -> std::result::Result<UnitFunctions, DwarfError> {
    let units = &catalog.units;
    let unit = units.unit(unit_index)?;
    let mut batch = UnitFunctions::default();
    if is_type_unit(unit) {
        return Ok(batch);
    }

    let language = unit_language(dwarf, units, unit_index)?;

    let wanted = |tag| match tag {
        gimli::DW_TAG_subprogram | gimli::DW_TAG_inlined_subroutine | gimli::DW_TAG_namespace => {
            true
        }
        gimli::DW_TAG_structure_type => language == SourceLanguage::Rust,
        _ => false,
    };

    let mut entries = unit.entries_raw(None)?;
    let mut entry = gimli::DebuggingInformationEntry::null();

    let mut levels = Vec::<(Option<DieKey>, Option<usize>)>::new();
    let mut paths = Vec::<Arc<str>>::new();

    while !entries.is_empty() {
        let depth = entries.next_depth();
        let mut next = entries.clone();

        let Some(abbreviation) = next.read_abbreviation()? else {
            entries = next;
            continue;
        };

        let depth = usize::try_from(depth).map_err(|_| DwarfError::InvalidEntryDepth)?;
        levels.truncate(depth);
        let (parent, namespace) = levels.last().copied().unwrap_or_default();
        if !wanted(abbreviation.tag()) {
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
        let inner = if entry.tag() == gimli::DW_TAG_namespace {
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
        #[expect(
            clippy::indexing_slicing,
            reason = "namespace indexes are positions this walk pushed to `paths`, which only grows"
        )]
        let namespace = namespace.map(|index| &paths[index]);
        if language == SourceLanguage::Rust
            && let Some(function) = future_of(dwarf, unit, entry, namespace.map(|path| &**path))?
        {
            batch.futures.insert(key, function);
        }

        let Some(kind) = kind else {
            continue;
        };

        batch.functions.push(raw_function(
            dwarf,
            catalog,
            entry,
            (key, kind, parent, language),
            namespace.cloned(),
            &mut batch.files,
            allow_missing_refs,
        )?);
    }

    Ok(batch)
}

#[inline]
pub(super) fn any_pc_in_range_slice(pcs: &[ImageAddress], start: u64, end: u64) -> bool {
    if start >= end {
        return false;
    }
    let idx = pcs.partition_point(|pc| pc.get() < start);
    pcs.get(idx).is_some_and(|pc| pc.get() < end)
}

/// Demand-driven function DIE collector for lazy symbolication.
///
/// Pass 1 scans primary CUs and materializes ONLY subprograms/inlines whose
/// code ranges cover a sampled PC (skipping 99.9%+ of cold DIEs in giant
/// `UnifiedSource` / Rust codegen-unit CUs). Pass 2 resolves the tiny closure of
/// referenced `abstract_origin`, `specification`, `parent`, and Rust `DW_AT_type`
/// DIEs via direct `unit.entry(offset)` lookups (or lightweight namespace walks
/// for Rust units).
#[expect(
    clippy::too_many_lines,
    reason = "coordinates PC-filtered pass 1, transitive origin pass 2, and unit merging"
)]
pub(super) fn collect_function_dies_for_pcs<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    files: &mut Files,
    pcs: &[ImageAddress],
    primary_units: &std::collections::BTreeSet<usize>,
    keep_matched_inlines: bool,
) -> std::result::Result<(RawFunctions, Futures), DwarfError> {
    let mut batches: Vec<UnitFunctions> = first_error(
        (0..catalog.units.len())
            .into_par_iter()
            .map(|unit_index| {
                if !primary_units.contains(&unit_index) {
                    return Ok(UnitFunctions::default());
                }
                let unit = catalog.units.unit(unit_index)?;
                collect_unit_functions_for_pcs(
                    dwarf,
                    catalog,
                    unit_index,
                    pcs,
                    keep_matched_inlines,
                )
                .map_err(|error| error.within(|| describe_unit(unit)))
            })
            .collect(),
    )?;

    // Track already-collected DIE offsets per unit so pass 2 never duplicates.
    let mut seen: Vec<std::collections::BTreeSet<usize>> = batches
        .iter()
        .map(|batch| batch.functions.iter().map(|f| f.key.offset).collect())
        .collect();

    let mut pending: std::collections::BTreeMap<usize, std::collections::BTreeSet<usize>> =
        std::collections::BTreeMap::new();
    let enqueue_from = |func: &RawFunction,
                        seen: &[std::collections::BTreeSet<usize>],
                        pending: &mut std::collections::BTreeMap<
        usize,
        std::collections::BTreeSet<usize>,
    >| {
        for key in [
            func.abstract_origin,
            func.specification,
            func.returns,
            func.parent,
        ]
        .into_iter()
        .flatten()
        {
            if key.unit < seen.len()
                && seen
                    .get(key.unit)
                    .is_some_and(|set| !set.contains(&key.offset))
            {
                pending.entry(key.unit).or_default().insert(key.offset);
            }
        }
    };

    for batch in &batches {
        for func in &batch.functions {
            enqueue_from(func, &seen, &mut pending);
        }
    }

    while !pending.is_empty() {
        let wave = std::mem::take(&mut pending);
        for (&unit_index, offsets) in &wave {
            if let Some(set) = seen.get_mut(unit_index) {
                set.extend(offsets.iter().copied());
            }
        }

        let resolved: Vec<(usize, UnitFunctions)> = first_error(
            wave.into_iter()
                .collect::<Vec<_>>()
                .into_par_iter()
                .map(|(unit_index, offsets)| {
                    let unit = catalog.units.unit(unit_index)?;
                    let extra = collect_targeted_unit_dies(dwarf, catalog, unit_index, &offsets)
                        .map_err(|error| error.within(|| describe_unit(unit)))?;
                    Ok::<_, DwarfError>((unit_index, extra))
                })
                .collect(),
        )?;

        for (unit_index, extra) in resolved {
            for func in &extra.functions {
                enqueue_from(func, &seen, &mut pending);
            }
            if let Some(target) = batches.get_mut(unit_index) {
                let ids: Vec<microscope_core::SourceFileId> = extra
                    .files
                    .files
                    .paths()
                    .iter()
                    .map(|path| target.files.files.intern(path.clone()))
                    .collect();
                for mut func in extra.functions {
                    for location in [&mut func.declaration, &mut func.call_site]
                        .into_iter()
                        .flatten()
                    {
                        if let Some(&mapped) = ids.get(location.file.index()) {
                            location.file = mapped;
                        }
                    }
                    target.functions.push(func);
                }
                target.futures.extend(extra.futures);
            }
        }
    }

    let mut futures = Futures::new();
    let mut starts = vec![0];
    let mut renumbered = Vec::with_capacity(batches.len());
    for mut batch in batches {
        batch.functions.sort_unstable_by_key(|f| f.key.offset);
        batch.functions.dedup_by_key(|f| f.key.offset);
        let ids = batch
            .files
            .files
            .paths()
            .iter()
            .map(|path| files.intern(path.clone()))
            .collect::<Vec<_>>();
        starts.push(starts.last().copied().unwrap_or(0) + batch.functions.len());
        futures.extend(batch.futures);
        renumbered.push((batch.functions, ids));
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "a unit's functions name only its own files, which `ids` maps one to one"
    )]
    let units: Vec<Vec<RawFunction>> = renumbered
        .into_par_iter()
        .map(|(mut functions, ids)| {
            for function in &mut functions {
                for location in [&mut function.declaration, &mut function.call_site]
                    .into_iter()
                    .flatten()
                {
                    location.file = ids[location.file.index()];
                }
            }
            functions
        })
        .collect();

    let unit_of = (0..units.len())
        .into_par_iter()
        .flat_map_iter(|unit: usize| {
            #[expect(clippy::cast_possible_truncation, reason = "units are numbered by u32")]
            std::iter::repeat_n(unit as u32, units.get(unit).map_or(0, Vec::len))
        })
        .collect();

    Ok((
        RawFunctions {
            units,
            starts,
            unit_of,
        },
        futures,
    ))
}

pub(super) const fn sibling_skippable_tag(tag: gimli::DwTag) -> bool {
    matches!(
        tag,
        gimli::DW_TAG_enumeration_type
            | gimli::DW_TAG_subroutine_type
            | gimli::DW_TAG_array_type
            | gimli::DW_TAG_formal_parameter
            | gimli::DW_TAG_variable
            | gimli::DW_TAG_member
            | gimli::DW_TAG_typedef
            | gimli::DW_TAG_const_type
            | gimli::DW_TAG_pointer_type
            | gimli::DW_TAG_reference_type
            | gimli::DW_TAG_rvalue_reference_type
            | gimli::DW_TAG_call_site
            | gimli::DW_TAG_GNU_call_site
            | gimli::DW_TAG_template_type_parameter
            | gimli::DW_TAG_template_value_parameter
            | gimli::DW_TAG_GNU_template_parameter_pack
            | gimli::DW_TAG_imported_declaration
            | gimli::DW_TAG_imported_module
    )
}

pub(super) fn read_sibling_attr(
    raw: &mut gimli::EntriesRaw<'_, Reader<'_>>,
    specs: &[gimli::AttributeSpecification],
) -> gimli::Result<Option<gimli::UnitOffset>> {
    for spec in specs {
        let attr = raw.read_attribute(*spec)?;
        if attr.name() == gimli::DW_AT_sibling {
            return Ok(match attr.value() {
                gimli::AttributeValue::UnitRef(offset) => Some(offset),
                _ => None,
            });
        }
    }
    Ok(None)
}

/// Zero-allocation check for whether a DIE's concrete address range intersects `pcs`.
pub(super) fn die_matches_pcs<'data>(
    dwarf: &DwarfSet<'data>,
    unit: &gimli::Unit<Reader<'data>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    pcs: &[ImageAddress],
) -> std::result::Result<bool, DwarfError> {
    if entry.attr_value(gimli::DW_AT_ranges).is_some() {
        let mut list = unit_dwarf(dwarf, unit).die_ranges(unit, entry)?;
        while let Some(range) = list.next()? {
            if dwarf
                .linked(unit, range)
                .is_some_and(|range| any_pc_in_range_slice(pcs, range.begin, range.end))
            {
                return Ok(true);
            }
        }
        return Ok(false);
    }

    if let (Some(low), Some(high)) = (
        entry.attr_value(gimli::DW_AT_low_pc),
        entry.attr_value(gimli::DW_AT_high_pc),
    ) && let Some(begin) = unit_dwarf(dwarf, unit).attr_address(unit, low)?
    {
        let end = unit_dwarf(dwarf, unit)
            .attr_address(unit, high)?
            .or_else(|| high.udata_value().and_then(|size| begin.checked_add(size)));
        if let Some(end) = end {
            return Ok(any_pc_in_range_slice(pcs, begin, end));
        }
    }

    Ok(false)
}

#[expect(
    clippy::too_many_lines,
    reason = "performs tag-first, DW_AT_sibling-accelerated DIE scan with Rust namespace tracking"
)]
pub(super) fn collect_unit_functions_for_pcs<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    unit_index: usize,
    pcs: &[ImageAddress],
    keep_matched_inlines: bool,
) -> std::result::Result<UnitFunctions, DwarfError> {
    let units = &catalog.units;
    let unit = units.unit(unit_index)?;
    let mut batch = UnitFunctions::default();
    if is_type_unit(unit) {
        return Ok(batch);
    }

    let language = unit_language(dwarf, units, unit_index)?;
    let track_namespaces = language == SourceLanguage::Rust;
    let wanted = |tag| {
        matches!(
            tag,
            gimli::DW_TAG_subprogram | gimli::DW_TAG_inlined_subroutine
        ) || (track_namespaces && tag == gimli::DW_TAG_namespace)
    };

    let mut entries = unit.entries_raw(None)?;
    let mut base_depth: isize = 0;
    let mut entry = gimli::DebuggingInformationEntry::null();
    let mut levels = Vec::<(Option<DieKey>, Option<usize>)>::new();
    let mut paths = Vec::<Arc<str>>::new();
    let mut matched_subprogram_depth: Option<usize> = None;

    while !entries.is_empty() {
        let abs_depth = base_depth + entries.next_depth();
        let die_offset = entries.next_offset();
        let mut next = entries.clone();
        let Some(abbreviation) = next.read_abbreviation()? else {
            entries = next;
            continue;
        };

        let depth = usize::try_from(abs_depth).map_err(|_| DwarfError::InvalidEntryDepth)?;
        levels.truncate(depth);
        if matched_subprogram_depth.is_some_and(|d| depth <= d) {
            matched_subprogram_depth = None;
        }
        let (parent, namespace) = levels.last().copied().unwrap_or_default();
        let tag = abbreviation.tag();

        if !wanted(tag) {
            if abbreviation.has_children()
                && sibling_skippable_tag(tag)
                && abbreviation
                    .attributes()
                    .iter()
                    .any(|attr| attr.name() == gimli::DW_AT_sibling)
                && let Some(sibling) = read_sibling_attr(&mut next, abbreviation.attributes())?
                && sibling.0 > die_offset.0
                && let Ok(jumped) = unit.entries_raw(Some(sibling))
            {
                entries = jumped;
                base_depth = abs_depth;
                continue;
            }
            next.skip_attributes(abbreviation.attributes())?;
            entries = next;
            levels.push((parent, namespace));
            continue;
        }

        // Skip declaration / abstract-origin subprograms and inlines without
        // decoding their attributes when the abbreviation carries no range attrs.
        if matches!(
            tag,
            gimli::DW_TAG_subprogram | gimli::DW_TAG_inlined_subroutine
        ) && !abbreviation
            .attributes()
            .iter()
            .any(|attr| matches!(attr.name(), gimli::DW_AT_low_pc | gimli::DW_AT_ranges))
        {
            next.skip_attributes(abbreviation.attributes())?;
            entries = next;
            levels.push((
                Some(DieKey {
                    unit: unit_index,
                    offset: die_offset.0,
                }),
                namespace,
            ));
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
        let inner = if entry.tag() == gimli::DW_TAG_namespace {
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

        let Some(kind) = kind else {
            levels.push((parent, inner));
            continue;
        };

        let inside_matched_subprogram = keep_matched_inlines
            && matched_subprogram_depth.is_some()
            && kind == RawFunctionKind::Inline;

        if !inside_matched_subprogram && !die_matches_pcs(dwarf, unit, entry, pcs)? {
            // Cold `DW_TAG_inlined_subroutine` subtrees cannot contain a
            // matching inline chain; jump straight to `DW_AT_sibling` if present.
            // Never skip cold `DW_TAG_subprogram` children (nested C++ lambdas
            // and closures can have disjoint PC ranges).
            if kind == RawFunctionKind::Inline
                && entry.has_children()
                && let Some(gimli::AttributeValue::UnitRef(sibling)) =
                    entry.attr_value(gimli::DW_AT_sibling)
                && sibling.0 > entry.offset().0
                && let Ok(jumped) = unit.entries_raw(Some(sibling))
            {
                entries = jumped;
                base_depth = abs_depth;
                continue;
            }
            levels.push((Some(key), inner));
            continue;
        }

        levels.push((Some(key), inner));

        let ranges = die_code_ranges(dwarf, unit, entry, &catalog.code)?;
        let hits_pc = ranges
            .iter()
            .any(|range| any_pc_in_range_slice(pcs, range.start.get(), range.end.get()));
        if ranges.is_empty() || (!hits_pc && !inside_matched_subprogram) {
            continue;
        }
        if hits_pc && kind == RawFunctionKind::Subprogram && keep_matched_inlines {
            matched_subprogram_depth = Some(depth);
        }

        #[expect(
            clippy::indexing_slicing,
            reason = "namespace indexes are positions this walk pushed to `paths`, which only grows"
        )]
        let namespace = namespace.map(|index| paths[index].clone());
        batch.functions.push(raw_function_with_ranges(
            dwarf,
            catalog,
            entry,
            (key, kind, parent, language),
            namespace,
            ranges.into(),
            &mut batch.files,
            true,
        )?);
    }

    Ok(batch)
}
