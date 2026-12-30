//! DWARF variable, type-graph, call-site, and return-value extraction and inspection.
//!
//! Indexes compilation units into compact `ModuleImage` tables at load time and
//! implements `VariableInfo` (`DwarfVariableInfo`) for runtime inspection.

use crate::debug_info::dwarf::DwarfSet;
use crate::image::lines::Files;
use crate::image::paged::Paged;
use std::collections::BTreeMap;
use std::sync::{Arc, PoisonError};

use foldhash::{HashMap, HashMapExt};
use gimli::RunTimeEndian;
use rayon::prelude::*;

use crate::debug_info::{
    Accessed, CallSite, CallSiteId, EntryParameter, Located, ObjectKey, ObjectStorage, PlannedStep,
    TextLocation, VariableContext, VariableRuntime, VariableRuntimeError,
};

use microscope_core::inspection::InspectionBudget;
use microscope_core::{
    AddressRange, ByteOrder, CodeInstanceId, DereferenceReference, DereferencedValue, Error,
    GlobalVariableId, ImageAddress, InspectedValue, ModuleImageId, Result, SourceFileId,
    SourceLanguage, SourceLocation, TargetDescription, TypeId, TypeInfo, TypeNode, TypeReference,
    ValueChildPage, ValueChildrenReference, Variable, VariableKind, VariableMalformedKind,
    VariableMalformedReason, VariableQuery, VariableState,
};

use super::{
    DieKey, DieWalk, DwarfError, Reader, UnitCatalog, Units, die_code_ranges, die_reference,
    is_type_unit, unit_dwarf,
};

use crate::image::variables::{
    Capture, ConstantValue, DataObject, Function, Metadata, MetadataAbsence, Object, ObjectId,
    ValueDescription, VariableView,
};

use die::{
    copy_name, data_object_scope_ranges, debug_info_offset, declaration_with_origins,
    is_type_scope, origin_chain, strict_flag, string_with_origins, type_with_origins,
    variable_order_key,
};

use evaluate::FrameBaseCache;
use globals::load_globals;
pub(in crate::debug_info) use identity::{produced_language, source_language};

pub(in crate::debug_info) use inspect::{PathStep, array_byte_offset};
use inspect::{data_object, evaluate_error_state, inspected_value};
use location::{
    LocationListId, LocationTables, LocationsBuilder, copy_data_object_value,
    copy_optional_location, load_evaluation_units,
};

use types::{
    DynamicAggregateChild, TypeArenaBuilder, TypeEntry, TypeMetadataEntry, TypeResolution,
};

mod call_sites;
mod codec;
pub(super) mod coroutine;

mod dedup;
mod die;
mod evaluate;
mod generic;
mod globals;
mod identity;
mod in_order;
mod inspect;
mod layered;
mod location;
mod merge;
mod pieces;
mod returns;
mod runtime_array;
mod shape;
mod storage;
mod text;
mod types;
mod variant;
mod visibility;

const MAX_SCALAR_BYTES: u64 = 16;
/// Zig's widest integer, u65535.
const MAX_INTEGER_BYTES: u64 = 8_192;
const MAX_EVALUATION_ITERATIONS: u32 = 10_000;
const MAX_EVALUATION_MEMORY_BYTES: usize = 1_024;
const MAX_LOCATION_PIECES: usize = 64;
const MAX_TYPE_RESOLUTION_DEPTH: usize = 256;
const MAX_RECORD_CHILDREN: usize = 4_096;
const MAX_VARIANT_METADATA: usize = 4_096;
const MAX_AGGREGATE_DEPTH: usize = 64;

const MAX_BUILT_TYPES: usize = u32::MAX as usize - 4;

fn row(index: usize) -> u32 {
    let row = u32::try_from(index);
    debug_assert!(row.is_ok(), "row {index} is past a module's entries");
    row.unwrap_or(u32::MAX)
}

pub(super) fn lock_unpoisoned<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn remap_object_types(object: &mut DataObject, map_id: impl Fn(TypeId) -> TypeId) {
    if let TypeResolution::Resolved(id) = &mut object.type_info {
        *id = map_id(*id);
    }
    for ty in [&mut object.escaped, &mut object.coroutine]
        .into_iter()
        .flatten()
    {
        *ty = map_id(*ty);
    }
}

pub(super) fn remap_function_types(function: &mut Function, map_id: impl Fn(TypeId) -> TypeId) {
    if let Ok(captures) = &mut function.captures {
        for capture in captures {
            if let TypeResolution::Resolved(id) = &mut capture.type_info {
                *id = map_id(*id);
            }
        }
    }

    if let Some(
        returns::ReturnConvention::SystemV(convention)
        | returns::ReturnConvention::Aapcs64(convention),
    ) = &mut function.returns
        && let TypeResolution::Resolved(id) = &mut convention.ty
    {
        *id = map_id(*id);
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "unit indices come from enumerating `units` or from `DieKey`s that `Units` resolved, \
              so each names one of its units"
)]
fn unit_at<'u, 'data>(units: &'u Units<'data>, index: usize) -> &'u gimli::Unit<Reader<'data>> {
    &units[index]
}

const fn malformed_reason(
    kind: VariableMalformedKind,
    description: Arc<str>,
) -> VariableMalformedReason {
    VariableMalformedReason { kind, description }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RustScope {
    AsyncCaptures,
    Other,
}

impl RustScope {
    fn routine<'data>(
        dwarf: &DwarfSet<'data>,
        units: &Units<'data>,
        unit_index: usize,
        unit: &gimli::Unit<Reader<'data>>,
        entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    ) -> Self {
        if async_fn_body(dwarf, units, unit_index, unit, entry) {
            Self::AsyncCaptures
        } else {
            Self::Other
        }
    }
}

#[derive(Clone)]
struct Scope {
    ranges: Arc<[AddressRange<ImageAddress>]>,
    lexical_depth: u32,
    frame_base: Metadata<LocationListId>,

    routine: bool,
    function: usize,

    instance: Option<CodeInstanceId>,

    code_instance: Option<CodeInstanceId>,

    go_file: Option<SourceFileId>,

    rust: Option<RustScope>,

    awaitee: Option<microscope_core::LineNumber>,
    malformed: Option<Arc<str>>,

    defined: bool,
}

const DW_AT_GO_CLOSURE_OFFSET: gimli::DwAt = gimli::DwAt(0x2907);

pub struct DwarfVariableInfo {
    types: Arc<crate::image::types::TypeTable>,
    target: TargetDescription,
    endian: RunTimeEndian,
}

pub(super) struct LoadedVariables {
    pub types: Arc<[microscope_core::TypeNode]>,

    pub variables: crate::image::variables::Variables,

    pub calls: crate::image::calls::Calls,

    pub type_facts: crate::image::type_facts::TypeFacts,

    pub locations: LocationsBuilder,

    pub declarations: crate::image::declarations::Declarations,

    pub coroutine_bodies: BTreeMap<CodeInstanceId, TypeId>,

    pub coroutines: BTreeMap<TypeId, std::result::Result<microscope_core::CoroutineInfo, Arc<str>>>,

    pub function_generics: BTreeMap<CodeInstanceId, microscope_core::FunctionGenerics>,
}

fn unit_producer(
    dwarf: &DwarfSet<'_>,
    unit: &gimli::Unit<Reader<'_>>,
) -> std::result::Result<Option<Arc<str>>, DwarfError> {
    let mut entries = unit.entries();
    let Some(root) = entries.next_dfs()? else {
        return Ok(None);
    };

    super::string_attribute(dwarf, unit, root, gimli::DW_AT_producer)
}

#[expect(
    clippy::too_many_arguments,
    reason = "ABI return resolution needs DWARF unit context, DIE, calling convention, and mutable type arena"
)]
fn abi_returns<'data>(
    dwarf: &DwarfSet<'data>,
    units: &Units<'data>,
    unit_index: usize,
    unit: &gimli::Unit<Reader<'data>>,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    language: SourceLanguage,
    calling_convention: microscope_core::CallingConvention,
    types: &mut TypeArenaBuilder<'_, 'data>,
) -> Option<returns::ReturnConvention> {
    let chain = origin_chain(units, unit_index, entry).unwrap_or_default();
    let (type_unit, type_value) = type_with_origins(unit_index, entry, &chain);
    let type_value = type_value?;
    let name = string_with_origins(dwarf, units, unit, entry, &chain, gimli::DW_AT_name)
        .ok()
        .flatten()
        .unwrap_or_else(|| Arc::from("returned"));

    let name = super::own_name(language, &name).map_or(name, Arc::from);
    let rewritten = std::iter::once(entry)
        .chain(chain.iter().map(|(_, origin)| origin))
        .any(|entry| {
            entry.attr_value(gimli::DW_AT_calling_convention)
                == Some(gimli::AttributeValue::CallingConvention(
                    gimli::DW_CC_nocall,
                ))
        });
    let info = Box::new(returns::SystemV {
        name,
        ty: types.variable_type(type_unit, Some(type_value)),
        language,
        rewritten,
    });
    match calling_convention {
        microscope_core::CallingConvention::SystemV => {
            Some(returns::ReturnConvention::SystemV(info))
        }
        microscope_core::CallingConvention::Aapcs64 => {
            Some(returns::ReturnConvention::Aapcs64(info))
        }
        microscope_core::CallingConvention::Win64
        | microscope_core::CallingConvention::Arm64Windows => None,
    }
}

fn declared_file<'data>(
    dwarf: &DwarfSet<'data>,
    units: &Units<'data>,
    unit_index: usize,
    entry: &gimli::DebuggingInformationEntry<Reader<'data>>,
    files: &mut Files,
) -> Option<SourceFileId> {
    let chain = origin_chain(units, unit_index, entry).ok()?;
    declaration_with_origins(
        dwarf,
        units,
        unit_at(units, unit_index),
        entry,
        &chain,
        files,
    )
    .ok()
    .flatten()
    .map(|declaration| declaration.file)
}

fn fused_block_ranges(
    dwarf: &DwarfSet<'_>,
    unit: &gimli::Unit<Reader<'_>>,
    code: &super::CodeRanges,
) -> std::result::Result<HashMap<usize, Vec<AddressRange<ImageAddress>>>, DwarfError> {
    struct Open {
        depth: isize,
        offset: usize,
        block: bool,

        own: Vec<AddressRange<ImageAddress>>,
        ranges: Vec<AddressRange<ImageAddress>>,
    }

    fn close(
        open: Open,
        stack: &mut [Open],
        fused: &mut HashMap<usize, Vec<AddressRange<ImageAddress>>>,
    ) {
        let ranges = visibility::fused(open.ranges);
        if open.block && !open.own.is_empty() && ranges != open.own {
            fused.insert(open.offset, ranges.clone());
        }

        if let Some(parent) = stack.last_mut() {
            parent.ranges.extend(ranges);
        }
    }

    let mut fused = HashMap::new();
    let mut stack = Vec::<Open>::new();
    let mut entries = unit.entries();

    while let Some(entry) = entries.next_dfs()? {
        let depth = entry.depth();
        while let Some(open) = stack.pop_if(|open| open.depth >= depth) {
            close(open, &mut stack, &mut fused);
        }

        let ranges = match entry.tag() {
            gimli::DW_TAG_subprogram
            | gimli::DW_TAG_lexical_block
            | gimli::DW_TAG_inlined_subroutine => die_code_ranges(dwarf, unit, entry, code)?,
            _ => continue,
        };

        stack.push(Open {
            depth,
            offset: entry.offset().0,
            block: entry.tag() == gimli::DW_TAG_lexical_block,
            own: visibility::fused(ranges.clone()),
            ranges,
        });
    }

    while let Some(open) = stack.pop() {
        close(open, &mut stack, &mut fused);
    }

    Ok(fused)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Locals {
    Read,
    LeftOut,
}

#[derive(Clone, Copy)]
pub(super) struct CodeMetadata<'a> {
    pub(super) instance_ids: &'a super::DieMap<CodeInstanceId>,
}

#[expect(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "one depth-first DIE walk must keep scope, variable, and parameter state synchronized"
)]
pub(super) fn load_variable_info<'data>(
    dwarf: &DwarfSet<'data>,
    catalog: &UnitCatalog<'data>,
    target: TargetDescription,
    image_id: ModuleImageId,
    code: CodeMetadata<'_>,
    files: &mut Files,
    locals: Locals,
    budget: super::budget::Meter,
    walk_ahead: usize,
) -> std::result::Result<LoadedVariables, DwarfError> {
    let units = &catalog.units;
    let instance_ids = code.instance_ids;
    let mut walked = Walked::default();
    let phase = microscope_infra::span!("variables.evaluation_units");

    let pool = std::sync::Mutex::new(LocationsBuilder::default());
    load_evaluation_units(units, &mut lock_unpoisoned(&pool))?;
    let unit_count = u32::try_from(units.len()).map_err(|_| DwarfError::TooMany("units"))?;
    let languages = (0..unit_count)
        .map(|unit| lock_unpoisoned(&pool).tables().unit_language(unit))
        .collect::<Vec<_>>();
    drop(phase);
    let phase = microscope_infra::span!("variables.type_arena");
    let die_buffers = types::DieBuffers::default();
    let mut types = TypeArenaBuilder::new(
        dwarf,
        units,
        &catalog.type_signatures,
        image_id,
        target.byte_order,
        &pool,
        &die_buffers,
        budget,
    );
    drop(phase);
    let phase = microscope_infra::span!("variables.globals");
    let globals = load_globals(
        dwarf,
        units,
        &mut walked.objects,
        &mut walked.order,
        files,
        &mut types,
        &pool,
    )?;
    drop(phase);

    types.freeze();
    let phase = microscope_infra::span!("variables.main_walk");

    let mut declared_files = die::DeclaredFiles::default();
    let cx = WalkContext {
        dwarf,
        catalog,
        target,
        languages: &languages,
        instance_ids,
        locals,
    };

    if !merge::walk_units_apart(&cx, &mut walked, &mut types, files, &pool, walk_ahead) {
        microscope_infra::count!("units_walked_in_order", units.len());
        for (unit_index, unit) in units.iter().enumerate() {
            if is_type_unit(unit) {
                continue;
            }

            walk_unit(
                &cx,
                unit_index,
                &mut walked,
                &mut types,
                files,
                &mut declared_files,
            )?;
        }
    }

    let Walked {
        mut objects,
        mut functions,
        calls,
        procedures,
        mut vtables,
        go_function_entries,
        mut unnamed_parameters,
        mut abstract_bodies,
        mut function_generics,
        order: _,
        names: _,
    } = walked;

    functions.par_iter_mut().for_each(|function| {
        function
            .objects
            .sort_by_key(|index| objects.get(*index as usize).map(variable_order_key));
    });

    drop(phase);
    let phase = microscope_infra::span!("variables.constants_and_members");
    let constants = types.named_constants();
    types.populate_go_named_constants();
    types.populate_record_member_declarations(files);
    drop(phase);
    let phase = microscope_infra::span!("variables.finalize_types");
    types.finalize_type_graph();
    drop(phase);

    types.budget.check()?;
    microscope_infra::count!("budget_spent", types.budget.spent());
    let mut types = types.finish();
    let phase = microscope_infra::span!("types.deduplicate");

    if let Some(remap) = types.deduplicate() {
        remap_catalog(&remap, &mut objects, &mut functions);
        for (_, ty) in &mut vtables {
            *ty = remap.id(*ty);
        }

        for (_, ty, _) in &mut unnamed_parameters {
            *ty = remap.id(*ty);
        }

        for (_, ty) in &mut abstract_bodies {
            *ty = remap.id(*ty);
        }

        for generics in function_generics.values_mut() {
            *generics = generics
                .iter()
                .map(|(name, ty)| (Arc::clone(name), remap.id(*ty)))
                .collect();
        }
    }

    drop(phase);
    let _phase = microscope_infra::span!("variables.catalog");
    let finalized_types = std::mem::take(&mut types.entries)
        .into_iter()
        .enumerate()
        .map(|(index, entry)| {
            let description = match entry {
                TypeEntry::Resolved(info) => {
                    debug_assert_eq!(
                        info.reference.id.index(),
                        index,
                        "the type at {index} names another position as its own"
                    );
                    return TypeNode::Resolved(info);
                }
                TypeEntry::Malformed(description) => description,
                TypeEntry::Building => "type graph did not finish building".into(),
            };

            TypeNode::Malformed {
                reference: TypeReference {
                    image: image_id,
                    id: TypeId::new(row(index)),
                },
                description,
            }
        })
        .collect::<Arc<[_]>>();
    let coroutines = crate::debug_info::coroutines::normalize(&finalized_types);
    let mut coroutine_bodies = BTreeMap::new();

    for (instance, ty, object) in unnamed_parameters {
        if let Some(coroutine) =
            crate::debug_info::coroutines::pinned_coroutine(&finalized_types, ty)
        {
            coroutine_bodies.insert(instance, coroutine);

            if let Some(object) = object {
                let Some(future) = objects.get_mut(object) else {
                    debug_assert!(
                        false,
                        "an unnamed parameter's object is where the walk put it"
                    );
                    continue;
                };
                future.name = "$future".into();
                future.type_info = TypeResolution::Resolved(coroutine);
                future.escaped = Some(ty);
                future.coroutine = Some(coroutine);
            }
        }
    }

    for (instance, ty) in abstract_bodies {
        if let Some(coroutine) =
            crate::debug_info::coroutines::pinned_coroutine(&finalized_types, ty)
        {
            coroutine_bodies.entry(instance).or_insert(coroutine);
        }
    }

    Ok(LoadedVariables {
        coroutines,
        coroutine_bodies,
        function_generics,
        types: finalized_types,
        calls: calls.finish(),
        type_facts: crate::image::type_facts::TypeFacts {
            dictionary_indices: types.go_dict_indices.into_iter().collect(),
            passed_by_value: types.passed_by_value.into_iter().collect(),
            complex_parts: types
                .complex_parts
                .into_iter()
                .map(|((name, size), ty)| (name, size, ty))
                .collect(),
            dynamic_layouts: types
                .dynamic_record_layouts
                .into_iter()
                .filter_map(|(key, expression)| {
                    Some((key.aggregate, layout_child(key.child)?, expression))
                })
                .collect(),
        },
        variables: crate::image::variables::Variables {
            objects,
            functions,
            globals,
            go_entries: go_function_entries,
            procedures,
        },
        locations: pool.into_inner().unwrap_or_else(PoisonError::into_inner),
        declarations: crate::image::declarations::Declarations {
            constants: constants.into_iter().collect(),
            vtables: of_one_type(vtables),
            producers: Vec::new(),
        },
    })
}

/// The tables of trait objects that one type has to itself. The compiler merges
/// functions with the same code, so on macOS, where the first method stands for
/// the table, two types can share one.
fn of_one_type(mut tables: Vec<(u64, TypeId)>) -> Vec<(ImageAddress, TypeId)> {
    tables.sort_unstable();
    tables.dedup();
    tables
        .chunk_by(|(left, _), (right, _)| left == right)
        .filter_map(|same| match same {
            [(address, ty)] => Some((ImageAddress::new(*address), *ty)),
            _ => None,
        })
        .collect()
}

fn layout_child(child: DynamicAggregateChild) -> Option<crate::image::type_facts::LayoutChild> {
    use crate::image::type_facts::LayoutChild;
    let index = |index: usize| u32::try_from(index).ok();
    Some(match child {
        DynamicAggregateChild::Member(member) => LayoutChild::Member(index(member)?),
        DynamicAggregateChild::Base(base) => LayoutChild::Base(index(base)?),
        DynamicAggregateChild::Discriminant => LayoutChild::Discriminant,
        DynamicAggregateChild::VariantMember { variant, member } => LayoutChild::VariantMember {
            variant: index(variant)?,
            member: index(member)?,
        },
        DynamicAggregateChild::Bound { dimension, part } => LayoutChild::Bound {
            dimension: index(dimension)?,
            part,
        },
        DynamicAggregateChild::DataLocation => LayoutChild::DataLocation,
        DynamicAggregateChild::Allocated => LayoutChild::Allocated,
        DynamicAggregateChild::Associated => LayoutChild::Associated,
    })
}

struct WalkContext<'w, 'data> {
    dwarf: &'w DwarfSet<'data>,
    catalog: &'w UnitCatalog<'data>,
    target: TargetDescription,
    languages: &'w [Option<gimli::DwLang>],
    instance_ids: &'w super::DieMap<CodeInstanceId>,
    locals: Locals,
}

#[derive(Default)]
struct Walked {
    objects: Paged<DataObject>,
    functions: Vec<Function>,
    calls: call_sites::CallSiteBuilder,
    procedures: Vec<(u64, Metadata<LocationListId>)>,
    vtables: Vec<(u64, TypeId)>,
    go_function_entries: Vec<(ImageAddress, u32)>,

    unnamed_parameters: Vec<(CodeInstanceId, TypeId, Option<usize>)>,
    abstract_bodies: Vec<(CodeInstanceId, TypeId)>,
    function_generics: BTreeMap<CodeInstanceId, microscope_core::FunctionGenerics>,
    order: u64,
    names: Names,
}

#[derive(Default)]
struct Names(foldhash::HashSet<Arc<str>>);

impl Names {
    fn intern(&mut self, name: Arc<str>) -> Arc<str> {
        if let Some(held) = self.0.get(&*name) {
            return Arc::clone(held);
        }

        self.0.insert(Arc::clone(&name));
        name
    }
}

mod walk;
use walk::{async_fn_body, remap_catalog, walk_unit};

impl DwarfVariableInfo {
    pub fn inspect(
        &self,
        address: ImageAddress,
        selected: Option<CodeInstanceId>,
        query: &VariableQuery,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<Vec<Variable>> {
        let objects = match query {
            VariableQuery::All => {
                self.locals_read()?;
                self.function_at(address).map_or_else(Vec::new, |function| {
                    function
                        .objects()
                        .filter(|object| {
                            object.instance() == selected
                                && !object.hidden()
                                && self.visible_at(*object, address)
                        })
                        .collect()
                })
            }
            VariableQuery::Name(name) => {
                vec![self.find_visible_object(address, selected, name, false)?]
            }
            VariableQuery::Global(global) => {
                return Err(Error::VariableNotFound(global.variable.to_string()));
            }
            VariableQuery::InterpretedGlobals => Vec::new(),
        };

        let mut frame_base = FrameBaseCache::Empty;
        let resumption = self.function_at(address).and_then(|function| {
            coroutine::resumption(
                self,
                function,
                address,
                selected,
                runtime,
                &mut frame_base,
                budget,
            )
        });
        let mut variables = Vec::new();

        for object in objects {
            if budget.consume_variable_value().is_err() {
                break;
            }

            let mut variable = self.inspect_data_object(
                object,
                Some(address),
                context,
                runtime,
                &mut frame_base,
                budget,
            )?;

            if let Some(resumption) = &resumption {
                resumption.check(object, &mut variable);
            }

            variables.push(variable);
        }

        Ok(variables)
    }

    pub fn visible_object(
        &self,
        address: ImageAddress,
        selected: Option<CodeInstanceId>,
        name: &str,
    ) -> Result<ObjectKey> {
        self.find_visible_object(address, selected, name, false)
            .map(|object| ObjectKey(object.id().0))
    }

    pub fn captured_future(
        &self,
        address: ImageAddress,
        selected: Option<CodeInstanceId>,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Option<microscope_core::VirtualAddress> {
        let mut frame_base = FrameBaseCache::Empty;
        coroutine::resolve_captured_future(
            self,
            address,
            selected,
            runtime,
            &mut frame_base,
            budget,
        )
        .map(|(future, _)| future)
    }

    pub fn global_object(&self, id: GlobalVariableId) -> Result<ObjectKey> {
        self.catalog()
            .global(id.index())
            .map(|object| ObjectKey(object.id().0))
            .ok_or_else(|| Error::VariableNotFound(id.to_string()))
    }

    pub fn object_type(&self, object: ObjectKey) -> std::result::Result<TypeId, Arc<str>> {
        match self.object(object).type_info() {
            TypeResolution::Resolved(id) => Ok(id),
            TypeResolution::Malformed(description) => Err(description),
        }
    }

    pub fn locate(
        &self,
        object: ObjectKey,
        address: Option<ImageAddress>,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<Accessed> {
        let variable = self.object(object);
        let mut frame_base = FrameBaseCache::Empty;
        let ty = match variable.type_info() {
            TypeResolution::Resolved(id) => id,
            TypeResolution::Malformed(description) => {
                return Ok(Err(VariableState::Malformed(malformed_reason(
                    VariableMalformedKind::InvalidTypeGraph,
                    description,
                ))));
            }
        };

        let ty =
            match generic::generic_type(self, ty, variable.instance(), address, runtime, budget)? {
                generic::Generic::Resolved(argument) => argument,
                generic::Generic::Unresolved(shape, _) => shape,
                generic::Generic::Plain => ty,
            };

        match self.located_data_object(variable, address, runtime, &mut frame_base, budget) {
            Ok(storage) => {
                let resumption = address.and_then(|address| {
                    coroutine::resumption(
                        self,
                        self.function_at(address)?,
                        address,
                        variable.instance(),
                        runtime,
                        &mut frame_base,
                        budget,
                    )
                });
                let memory = match storage {
                    crate::model::ValueStorage::Memory(address) => Some(address),
                    _ => None,
                };

                if let Some(reason) =
                    resumption.and_then(|resumption| resumption.stale(variable, memory))
                {
                    return Ok(Err(VariableState::Unavailable(reason)));
                }

                Ok(Ok(Located { ty, storage }))
            }
            Err(error) => {
                evaluate_error_state(error, VariableMalformedKind::InvalidExpression).map(Err)
            }
        }
    }

    pub fn apply(
        &self,
        from: &Located,
        step: &PlannedStep,
        indices: &[i128],
        address: Option<ImageAddress>,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<Accessed> {
        let mut frame_base = FrameBaseCache::Empty;
        let storage = from.storage.clone();

        match self.apply_steps(
            storage,
            &step.steps,
            indices,
            address,
            runtime,
            &mut frame_base,
            budget,
        )? {
            Ok(storage) => {
                let Some(ty) = step.result else {
                    return Ok(Err(VariableState::Malformed(malformed_reason(
                        VariableMalformedKind::InvalidExpression,
                        "an untyped step unexpectedly reached storage".into(),
                    ))));
                };

                let storage = match self.value_shape(ty) {
                    Ok(shape) => storage::narrow(storage, shape.byte_size()),
                    Err(_) => storage,
                };

                Ok(Ok(Located { ty, storage }))
            }
            Err(error) => {
                evaluate_error_state(error, VariableMalformedKind::InvalidExpression).map(Err)
            }
        }
    }

    pub fn load(
        &self,
        at: &Located,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<std::result::Result<microscope_core::VariableValue, VariableState>> {
        match self.decode_state(at.ty, &at.storage, context, runtime, budget)? {
            VariableState::Available { value, .. } => Ok(Ok(value)),
            state => Ok(Err(state)),
        }
    }

    pub fn text_span(
        &self,
        at: &Located,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<std::result::Result<Option<TextLocation>, VariableState>> {
        let state = self.decode_state(at.ty, &at.storage, context, runtime, budget)?;
        let VariableState::Available { value, .. } = state else {
            return Ok(Err(state));
        };

        let Ok(shape) = self.value_shape(at.ty) else {
            return Ok(Ok(None));
        };

        Ok(
            text::text_location(self, at.ty, &shape, &value, &at.storage, runtime, budget)
                .map_err(VariableState::Unavailable),
        )
    }

    pub fn materialize(
        &self,
        at: &Located,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<InspectedValue> {
        let type_info = match Self::type_info(self, at.ty) {
            Ok(info) => info.clone(),
            Err(description) => {
                return Ok(inspected_value(
                    None,
                    VariableState::Malformed(malformed_reason(
                        VariableMalformedKind::InvalidTypeGraph,
                        description,
                    )),
                    budget,
                ));
            }
        };

        self.materialize_inspected_value(at.ty, type_info, &at.storage, context, runtime, budget)
    }

    /// The storage of a value, with the bytes of its pieces put together.
    pub fn whole(
        &self,
        at: &Located,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Option<crate::model::ValueStorage> {
        use crate::model::ValueStorage;

        if !matches!(at.storage, ValueStorage::Composite(_)) {
            return Some(at.storage.clone());
        }

        let size = Self::type_info(self, at.ty).ok()?.byte_size?;
        let size = usize::try_from(size).ok()?;
        let (source, raw) = storage::read(&at.storage, size, runtime, budget).ok()?;
        Some(ValueStorage::Bytes {
            source,
            start: 0,
            end: raw.len(),
            raw,
            address: None,
        })
    }

    #[must_use]
    pub fn object_storage(&self, object: ObjectKey) -> ObjectStorage {
        self.storage_of(self.object(object))
    }

    pub fn inspect_global(
        &self,
        id: GlobalVariableId,
        address: Option<ImageAddress>,
        context: VariableContext,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<Variable> {
        let object = self
            .catalog()
            .global(id.index())
            .ok_or_else(|| Error::VariableNotFound(id.to_string()))?;
        if let Err(exhaustion) = budget.consume_variable_value() {
            return Ok(data_object(
                object,
                None,
                VariableState::Unavailable(exhaustion.into()),
            ));
        }

        let mut frame_base = FrameBaseCache::Empty;
        self.inspect_data_object(object, address, context, runtime, &mut frame_base, budget)
    }

    pub fn returned(
        &self,
        function: ImageAddress,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<Option<Vec<crate::debug_info::ReturnedValue>>> {
        self.returned_values(function, runtime, budget)
    }

    pub fn dereference(
        &self,
        reference: &DereferenceReference,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<DereferencedValue> {
        self.dereference_value(reference, runtime, budget)
    }

    pub fn value_children(
        &self,
        reference: &ValueChildrenReference,
        offset: u64,
        limit: u32,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> Result<ValueChildPage> {
        self.value_child_page(reference, offset, limit, runtime, budget)
    }

    #[must_use]
    pub fn may_describe_call_site(&self, return_address: ImageAddress) -> bool {
        self.calls().returning_to(return_address).next().is_some()
    }

    pub fn call_site(
        &self,
        return_address: ImageAddress,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<Option<CallSite>, VariableRuntimeError> {
        self.described_call_site(return_address, runtime, budget)
    }

    pub fn tail_calls(
        &self,
        from: ImageAddress,
        to: ImageAddress,
    ) -> std::result::Result<crate::debug_info::TailCallChain, VariableRuntimeError> {
        self.tail_call_path(from, to)
    }

    pub fn call_site_value(
        &self,
        site: CallSiteId,
        parameter: EntryParameter,
        runtime: &mut dyn VariableRuntime,
        budget: &mut InspectionBudget,
    ) -> std::result::Result<u64, VariableRuntimeError> {
        self.site_parameter_value(site, parameter, runtime, budget)
    }
}

impl DwarfVariableInfo {
    #[must_use]
    pub fn new(image: &crate::ModuleImage) -> Self {
        let target = image.target();
        Self {
            types: Arc::clone(image.type_table()),
            target,
            endian: match target.byte_order {
                ByteOrder::Little => RunTimeEndian::Little,
                ByteOrder::Big => RunTimeEndian::Big,
            },
        }
    }

    fn locals_read(&self) -> Result<()> {
        crate::image::facts::FactsView::new(self.types.tables())
            .locals_left_out()
            .map_or(Ok(()), |reason| Err(Error::LocalsLeftOut(reason)))
    }

    fn locations(&self) -> LocationTables<'_> {
        LocationTables::new(self.types.tables())
    }

    fn type_facts(&self) -> crate::image::type_facts::TypeFactsView<'_> {
        crate::image::type_facts::TypeFactsView::new(self.types.tables())
    }

    fn resumes(&self) -> crate::image::resumes::ResumeView<'_> {
        crate::image::resumes::ResumeView::new(self.types.tables())
    }

    fn catalog(&self) -> VariableView<'_> {
        VariableView::new(self.types.tables())
    }

    fn object(&self, key: ObjectKey) -> Object<'_> {
        self.catalog().object(ObjectId(key.0))
    }

    fn visible_at(&self, object: Object<'_>, address: ImageAddress) -> bool {
        object.in_scope(address)
            && object.go_declaration().is_none_or(|declared| {
                visibility::visible_at(self.types.tables(), &declared, address)
            })
    }

    fn visible_ranges(&self, object: Object<'_>) -> Arc<[AddressRange<ImageAddress>]> {
        let ranges = object.ranges().collect::<Vec<_>>();
        match object.go_declaration() {
            Some(declared) => {
                visibility::visible_ranges(self.types.tables(), &ranges, &declared).into()
            }
            None => ranges.into(),
        }
    }
}

impl TypeMetadataEntry for TypeNode {
    fn type_info(&self) -> std::result::Result<&TypeInfo, Arc<str>> {
        match self {
            Self::Resolved(info) => Ok(info),
            Self::Malformed { description, .. } => Err(Arc::clone(description)),
        }
    }
}

#[cfg(test)]
mod tests;
