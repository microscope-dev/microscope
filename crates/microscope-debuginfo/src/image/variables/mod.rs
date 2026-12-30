//! Local variables, parameters, globals, closures, return conventions, and DWARF procedures.
//!
//! Shared scope ranges, enclosing instances, and frame bases are deduplicated
//! into [`ScopeEntry`] so individual [`ObjectEntry`] records stay compact.

use std::sync::Arc;

use super::functions::{language_code, language_of, valid_language};
use super::locations::LocationListId;
use super::paged::Paged;
use super::strings::{StrId, Strings, StringsBuilder};
use super::{Builder, Image, NONE, TableKind};
use microscope_core::{
    AddressRange, CodeInstanceId, ColumnNumber, ImageAddress, LineNumber, SourceFileId,
    SourceLanguage, SourceLocation, TypeId, VariableKind,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Metadata<T> {
    Value(T),
    Absent(MetadataAbsence),
    Malformed(Arc<str>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MetadataAbsence {
    NoLocation,
    NoFrameBase,
    NotApplicable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConstantValue {
    Unsigned(u128),
    Signed(i128),

    Fixed(u128),
    Bytes(Arc<[u8]>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValueDescription {
    Location(LocationListId),

    Constant(Box<ConstantValue>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TypeResolution {
    Resolved(TypeId),
    Malformed(Arc<str>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoDeclaration {
    pub location: SourceLocation,
    pub instance: Option<CodeInstanceId>,
}

#[derive(Debug, Clone)]
pub struct DataObject {
    pub debug_info_offset: Option<u64>,
    pub kind: VariableKind,
    pub name: Arc<str>,
    pub declaration: Option<SourceLocation>,

    pub ranges: Arc<[AddressRange<ImageAddress>]>,

    pub go_declaration: Option<Box<GoDeclaration>>,

    pub instance: Option<CodeInstanceId>,
    pub lexical_depth: u32,
    pub order: u64,
    pub type_info: TypeResolution,

    pub escaped: Option<TypeId>,

    pub hidden: bool,

    pub coroutine: Option<TypeId>,
    pub value: Metadata<ValueDescription>,
    pub frame_base: Metadata<LocationListId>,
    pub malformed: Option<Arc<str>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReturnConvention {
    GoRegisters,

    SystemV(Box<SystemV>),

    Aapcs64(Box<SystemV>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemV {
    pub name: Arc<str>,
    pub ty: TypeResolution,

    pub language: SourceLanguage,

    pub rewritten: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Capture {
    pub name: Arc<str>,

    pub offset: u64,
    pub type_info: TypeResolution,
}

#[derive(Debug, Clone)]
pub struct Function {
    pub ranges: Arc<[AddressRange<ImageAddress>]>,

    pub objects: Vec<u32>,

    pub name: Option<Arc<str>>,

    pub captures: Result<Vec<Capture>, Arc<str>>,

    pub returns: Option<ReturnConvention>,
}

#[derive(Debug, Clone)]
pub struct Global {
    pub object: u32,

    pub qualified_name: Arc<str>,

    pub linkage_name: Option<Arc<str>>,

    pub external: bool,
}

#[derive(Debug, Default)]
pub struct Variables {
    pub objects: Paged<DataObject>,
    pub functions: Vec<Function>,

    pub globals: Vec<Global>,

    pub go_entries: Vec<(ImageAddress, u32)>,

    pub procedures: Vec<(u64, Metadata<LocationListId>)>,
}

#[derive(Debug, Clone, Copy)]
pub struct GlobalEntry<'a> {
    pub object: Object<'a>,
    pub qualified_name: &'a str,
    pub linkage_name: Option<&'a str>,
    pub external: bool,
}

#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct VariablesBlob {
    pub ranges: Vec<(u64, u64)>,
    pub scopes: Vec<ScopeEntry>,
    pub objects: Vec<ObjectEntry>,
    pub constants: Vec<ConstantEntry>,
    pub constant_bytes: Vec<u8>,
    pub functions: Vec<VariableFunctionEntry>,
    pub function_objects: Vec<u32>,
    pub captures: Vec<CaptureEntry>,
    pub starts: Vec<FunctionStartEntry>,
    pub go_entries: Vec<(u64, u32)>,
    pub offsets: Vec<(u64, u32)>,
    pub procedures: Vec<DwarfProcedureEntry>,
    pub globals: Vec<GlobalEntryRecord>,
}

impl VariablesBlob {
    const fn estimated_bytes(&self) -> usize {
        self.ranges.len() * size_of::<(rkyv::rend::u64_le, rkyv::rend::u64_le)>()
            + self.scopes.len() * size_of::<ArchivedScopeEntry>()
            + self.objects.len() * size_of::<ArchivedObjectEntry>()
            + self.constants.len() * size_of::<ArchivedConstantEntry>()
            + self.constant_bytes.len()
            + self.functions.len() * size_of::<ArchivedVariableFunctionEntry>()
            + self.function_objects.len() * size_of::<rkyv::rend::u32_le>()
            + self.captures.len() * size_of::<ArchivedCaptureEntry>()
            + self.starts.len() * size_of::<ArchivedFunctionStartEntry>()
            + self.go_entries.len() * size_of::<(rkyv::rend::u64_le, rkyv::rend::u32_le)>()
            + self.offsets.len() * size_of::<(rkyv::rend::u64_le, rkyv::rend::u32_le)>()
            + self.procedures.len() * size_of::<ArchivedDwarfProcedureEntry>()
            + self.globals.len() * size_of::<ArchivedGlobalEntryRecord>()
            + size_of::<ArchivedVariablesBlob>()
            + 256
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize,
)]
pub(in crate::image) struct ScopeEntry {
    pub ranges_first: u32,
    pub ranges_count: u32,
    pub instance: u32,
    pub go_instance: u32,
    pub lexical_depth: u32,
    pub frame_base: u32,
    pub frame_base_kind: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct ObjectEntry {
    pub decl_line: u64,
    pub decl_column: u64,
    pub debug_info_offset: u64,
    pub decl_file: u32,
    pub name: u32,
    pub scope: u32,
    pub ty: u32,
    pub escaped: u32,
    pub coroutine: u32,
    pub value: u32,
    pub malformed: u32,
    pub kind: u8,
    pub value_kind: u8,
    pub flags: u8,
}

mod object_flags {
    pub const HIDDEN: u8 = 1 << 0;
    pub const TYPE_MALFORMED: u8 = 1 << 1;
    pub const OFFSET: u8 = 1 << 2;
    pub const GO_DECLARED: u8 = 1 << 3;
    pub const ALL: u8 = HIDDEN | TYPE_MALFORMED | OFFSET | GO_DECLARED;
}

mod value_kinds {
    pub const LOCATION: u8 = 0;
    pub const CONSTANT: u8 = 1;
    pub const NO_LOCATION: u8 = 2;
    pub const NO_FRAME_BASE: u8 = 3;
    pub const NOT_APPLICABLE: u8 = 4;
    pub const MALFORMED: u8 = 5;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct ConstantEntry {
    pub low: u64,
    pub high: u64,
    pub kind: u8,
}

mod constant_kinds {
    pub const UNSIGNED: u8 = 0;
    pub const SIGNED: u8 = 1;
    pub const FIXED: u8 = 2;
    pub const BYTES: u8 = 3;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct VariableFunctionEntry {
    pub ranges_first: u32,
    pub ranges_count: u32,
    pub objects_first: u32,
    pub objects_count: u32,
    pub name: u32,
    pub captures_first: u32,
    pub captures_count: u32,
    pub returned_name: u32,
    pub returned_type: u32,
    pub other_language: u16,
    pub language: u8,
    pub returns: u8,
    pub flags: u8,
}

mod function_flags {
    pub const CAPTURES_MALFORMED: u8 = 1 << 0;
    pub const RETURNED_MALFORMED: u8 = 1 << 1;
    pub const REWRITTEN: u8 = 1 << 2;
    pub const ALL: u8 = CAPTURES_MALFORMED | RETURNED_MALFORMED | REWRITTEN;
}

mod returns {
    pub const UNKNOWN: u8 = 0;
    pub const GO_REGISTERS: u8 = 1;
    pub const SYSTEM_V: u8 = 2;
    pub const AAPCS64: u8 = 3;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct CaptureEntry {
    pub offset: u64,
    pub name: u32,
    pub ty: u32,
    pub malformed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct FunctionStartEntry {
    pub start: u64,
    pub end: u64,
    pub prefix_max_end: u64,
    pub function: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct DwarfProcedureEntry {
    pub offset: u64,
    pub location: u32,
    pub location_kind: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(in crate::image) struct GlobalEntryRecord {
    pub object: u32,
    pub qualified_name: u32,
    pub linkage_name: u32,
    pub external: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the data objects do not fit an image")]
pub struct TooMany;

fn number(count: usize) -> Result<u32, TooMany> {
    u32::try_from(count)
        .ok()
        .filter(|count| *count < NONE)
        .ok_or(TooMany)
}

fn text(strings: &mut StringsBuilder, text: &str) -> Result<u32, TooMany> {
    strings.push(text).map(|id| id.0).ok_or(TooMany)
}

const fn optional(id: Option<u32>) -> u32 {
    match id {
        Some(id) => id,
        None => NONE,
    }
}

const fn some(value: u32) -> Option<u32> {
    match value {
        NONE => None,
        value => Some(value),
    }
}

fn resolution(
    strings: &mut StringsBuilder,
    resolution: &TypeResolution,
) -> Result<(u32, bool), TooMany> {
    match resolution {
        TypeResolution::Resolved(id) => Ok((id.get(), false)),
        TypeResolution::Malformed(why) => Ok((text(strings, why)?, true)),
    }
}

#[derive(Default)]
struct Encoder {
    constants: Vec<ConstantEntry>,
    constant_bytes: Vec<u8>,
}

/// For each key, the position of the first key equal to it: the answer one
/// pass in order gives, found on the pool by sharding keys on their hashes.
#[expect(
    clippy::indexing_slicing,
    reason = "every index is a key's position, below `keys.len()`, or a shard below `SHARDS`"
)]
fn first_occurrences<K: std::hash::Hash + Eq + Sync>(keys: &[K]) -> Vec<u32> {
    use rayon::prelude::*;
    const SHARDS: usize = 64;
    const CHUNK: usize = 1 << 14;

    if keys.is_empty() {
        return Vec::new();
    }

    assert!(
        u32::try_from(keys.len()).is_ok(),
        "keys are numbered by u32"
    );

    if rayon::current_num_threads() <= 1 || keys.len() < CHUNK {
        let mut seen = foldhash::HashMap::<&K, u32>::with_capacity_and_hasher(
            keys.len() / 2,
            foldhash::fast::RandomState::default(),
        );
        let mut out = Vec::with_capacity(keys.len());
        for (index, key) in keys.iter().enumerate() {
            #[expect(clippy::cast_possible_truncation, reason = "asserted above")]
            let index = index as u32;
            let first = *seen.entry(key).or_insert(index);
            out.push(first);
        }
        return out;
    }

    let state = foldhash::fast::FixedState::default();
    let hashes = keys
        .par_iter()
        .map(|key| std::hash::BuildHasher::hash_one(&state, key))
        .collect::<Vec<u64>>();
    let shard = |hash: u64| (hash >> 58) as usize;

    let chunks = hashes
        .par_chunks(CHUNK)
        .enumerate()
        .map(|(chunk, hashes)| {
            let mut shards = vec![Vec::new(); SHARDS];
            for (offset, hash) in hashes.iter().enumerate() {
                #[expect(clippy::cast_possible_truncation, reason = "asserted above")]
                shards[shard(*hash)].push((chunk * CHUNK + offset) as u32);
            }
            shards
        })
        .collect::<Vec<_>>();

    let firsts = (0..SHARDS)
        .into_par_iter()
        .map(|which| {
            let mut first = foldhash::HashMap::<u64, u32>::default();
            let mut collided = Vec::<u32>::new();
            chunks
                .iter()
                .map(|shards| {
                    shards[which]
                        .iter()
                        .map(|&index| {
                            let (hash, key) = (hashes[index as usize], &keys[index as usize]);
                            match first.get(&hash) {
                                None => {
                                    first.insert(hash, index);
                                    index
                                }
                                Some(&earlier) if keys[earlier as usize] == *key => earlier,
                                Some(_) => collided
                                    .iter()
                                    .copied()
                                    .find(|&earlier| {
                                        hashes[earlier as usize] == hash
                                            && keys[earlier as usize] == *key
                                    })
                                    .unwrap_or_else(|| {
                                        collided.push(index);
                                        index
                                    }),
                            }
                        })
                        .collect::<Vec<u32>>()
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();

    let mut out = vec![0; keys.len()];
    out.par_chunks_mut(CHUNK)
        .enumerate()
        .for_each(|(chunk, out)| {
            let mut cursors = [0_usize; SHARDS];
            for (offset, slot) in out.iter_mut().enumerate() {
                let which = shard(hashes[chunk * CHUNK + offset]);
                *slot = firsts[which][chunk][cursors[which]];
                cursors[which] += 1;
            }
        });

    debug_assert!(
        out.iter()
            .enumerate()
            .all(|(index, &first)| first as usize <= index),
        "a key's first occurrence comes after it"
    );
    out
}

type PooledRanges = (Vec<(u64, u64)>, Vec<(u32, u32)>);

/// Pools equal range lists, in the order one pass would add them.
fn pool_ranges(lists: &[&[AddressRange<ImageAddress>]]) -> Result<PooledRanges, TooMany> {
    let firsts = first_occurrences(lists);
    let unique_ranges = lists
        .iter()
        .zip(&firsts)
        .enumerate()
        .filter_map(|(index, (list, &first))| (first as usize == index).then_some(list.len()))
        .sum();
    let mut rows = Vec::with_capacity(unique_ranges);
    let mut spans = Vec::<(u32, u32)>::with_capacity(lists.len());

    for (index, (list, first)) in lists.iter().zip(&firsts).enumerate() {
        let span = if *first as usize == index {
            let span = (number(rows.len())?, number(list.len())?);
            rows.extend(
                list.iter()
                    .map(|range| (range.start.get(), range.end.get())),
            );
            number(rows.len())?;
            span
        } else {
            *spans.get(*first as usize).ok_or(TooMany)?
        };
        spans.push(span);
    }

    Ok((rows, spans))
}

/// Pools equal scopes, in the order one pass would add them.
fn pool_scopes(scopes: &[ScopeEntry]) -> Result<(Vec<ScopeEntry>, Vec<u32>), TooMany> {
    let firsts = first_occurrences(scopes);
    let unique_count = firsts
        .iter()
        .enumerate()
        .filter(|&(index, &first)| first as usize == index)
        .count();
    let mut unique = Vec::with_capacity(unique_count);
    let mut ids = Vec::<u32>::with_capacity(scopes.len());

    for (index, (scope, first)) in scopes.iter().zip(&firsts).enumerate() {
        let id = if *first as usize == index {
            unique.push(*scope);
            number(unique.len() - 1)?
        } else {
            *ids.get(*first as usize).ok_or(TooMany)?
        };
        ids.push(id);
    }

    Ok((unique, ids))
}

impl Encoder {
    fn constant(&mut self, constant: &ConstantValue) -> Result<u32, TooMany> {
        let split = |value: u128| {
            let [
                b0,
                b1,
                b2,
                b3,
                b4,
                b5,
                b6,
                b7,
                b8,
                b9,
                b10,
                b11,
                b12,
                b13,
                b14,
                b15,
            ] = value.to_le_bytes();
            let low = u64::from_le_bytes([b0, b1, b2, b3, b4, b5, b6, b7]);
            let high = u64::from_le_bytes([b8, b9, b10, b11, b12, b13, b14, b15]);
            (low, high)
        };

        let record = match constant {
            ConstantValue::Unsigned(value) => {
                let (low, high) = split(*value);
                ConstantEntry {
                    low,
                    high,
                    kind: constant_kinds::UNSIGNED,
                }
            }
            ConstantValue::Signed(value) => {
                let (low, high) = split(value.cast_unsigned());
                ConstantEntry {
                    low,
                    high,
                    kind: constant_kinds::SIGNED,
                }
            }
            ConstantValue::Fixed(value) => {
                let (low, high) = split(*value);
                ConstantEntry {
                    low,
                    high,
                    kind: constant_kinds::FIXED,
                }
            }
            ConstantValue::Bytes(bytes) => {
                let first = number(self.constant_bytes.len())?;
                self.constant_bytes.extend_from_slice(bytes);
                number(self.constant_bytes.len())?;
                ConstantEntry {
                    low: u64::from(first),
                    high: u64::from(number(bytes.len())?),
                    kind: constant_kinds::BYTES,
                }
            }
        };

        let id = number(self.constants.len())?;
        self.constants.push(record);
        Ok(id)
    }

    fn value(
        &mut self,
        strings: &mut StringsBuilder,
        value: &Metadata<ValueDescription>,
    ) -> Result<(u8, u32), TooMany> {
        match value {
            Metadata::Value(ValueDescription::Constant(constant)) => {
                Ok((value_kinds::CONSTANT, self.constant(constant)?))
            }
            Metadata::Value(ValueDescription::Location(list)) => {
                Ok((value_kinds::LOCATION, list.0))
            }
            Metadata::Absent(absence) => Ok(absent(*absence)),
            Metadata::Malformed(why) => Ok((value_kinds::MALFORMED, text(strings, why)?)),
        }
    }
}

const fn absent(absence: MetadataAbsence) -> (u8, u32) {
    let kind = match absence {
        MetadataAbsence::NoLocation => value_kinds::NO_LOCATION,
        MetadataAbsence::NoFrameBase => value_kinds::NO_FRAME_BASE,
        MetadataAbsence::NotApplicable => value_kinds::NOT_APPLICABLE,
    };

    (kind, 0)
}

fn location(
    strings: &mut StringsBuilder,
    location: &Metadata<LocationListId>,
) -> Result<(u8, u32), TooMany> {
    match location {
        Metadata::Value(list) => Ok((value_kinds::LOCATION, list.0)),
        Metadata::Absent(absence) => Ok(absent(*absence)),
        Metadata::Malformed(why) => Ok((value_kinds::MALFORMED, text(strings, why)?)),
    }
}

const fn variable_kind(kind: VariableKind) -> u8 {
    match kind {
        VariableKind::Parameter => 0,
        VariableKind::Result => 1,
        VariableKind::Local => 2,
        VariableKind::Global => 3,
        VariableKind::Returned => 4,
        VariableKind::Captured | VariableKind::Module | VariableKind::Unnamed => u8::MAX,
    }
}

const VARIABLE_KINDS: [VariableKind; 5] = [
    VariableKind::Parameter,
    VariableKind::Result,
    VariableKind::Local,
    VariableKind::Global,
    VariableKind::Returned,
];

pub fn add_to(
    builder: &mut Builder<'_>,
    strings: &mut StringsBuilder,
    mut variables: Variables,
) -> Result<(), TooMany> {
    if variables.objects.is_empty()
        && variables.functions.is_empty()
        && variables.go_entries.is_empty()
        && variables.procedures.is_empty()
        && variables.globals.is_empty()
    {
        return Ok(());
    }

    let mut encoder = Encoder::default();
    let mut lists_of_ranges =
        Vec::with_capacity(variables.objects.len() + variables.functions.len());
    lists_of_ranges.extend(variables.objects.iter().map(|object| &*object.ranges));
    lists_of_ranges.extend(variables.functions.iter().map(|function| &*function.ranges));
    let (pooled, ids) = rayon::join(
        || pool_ranges(&lists_of_ranges),
        || {
            let mut ids = Vec::with_capacity(variables.objects.len());
            for object in variables.objects.iter() {
                ids.push(object_strings(&mut encoder, strings, object)?);
            }
            Ok::<_, TooMany>(ids)
        },
    );
    drop(lists_of_ranges);
    let (ranges, mut spans) = pooled?;
    let ids = ids?;
    let function_spans = spans.split_off(variables.objects.len());

    let (scopes, objects) = object_records(&variables.objects, spans, ids)?;
    let offsets = keyed(
        (0_u32..)
            .zip(variables.objects.iter())
            .filter_map(|(index, object)| Some((object.debug_info_offset?, index))),
    );

    // Every object is encoded now, and the rest of the seal reads none of them.
    let records = variables.objects.len();
    crate::model::free(std::mem::take(&mut variables.objects), records);

    let total_function_objects = variables.functions.iter().map(|f| f.objects.len()).sum();
    let total_captures = variables
        .functions
        .iter()
        .filter_map(|f| f.captures.as_ref().ok().map(Vec::len))
        .sum();
    let mut functions = Vec::with_capacity(variables.functions.len());
    let mut lists = FunctionLists {
        objects: Vec::with_capacity(total_function_objects),
        captures: Vec::with_capacity(total_captures),
    };

    for (function, span) in variables.functions.iter().zip(function_spans) {
        functions.push(encode_function(strings, &mut lists, function, span)?);
    }

    let starts = function_starts(&variables.functions)?;
    let go_entries = keyed(
        variables
            .go_entries
            .iter()
            .map(|(address, function)| (address.get(), *function)),
    );
    let procedures = encode_procedures(strings, &variables.procedures)?;
    let globals = encode_globals(strings, &variables.globals)?;

    let records = variables.functions.len() + variables.globals.len() + variables.procedures.len();
    crate::model::free(variables, records);

    let blob = VariablesBlob {
        ranges,
        scopes,
        objects,
        constants: encoder.constants,
        constant_bytes: encoder.constant_bytes,
        functions,
        function_objects: lists.objects,
        captures: lists.captures,
        starts,
        go_entries,
        offsets,
        procedures,
        globals,
    };
    let capacity = blob.estimated_bytes();
    builder
        .rkyv_with_capacity(TableKind::Variables, &blob, capacity)
        .map_err(|_| TooMany)?;

    Ok(())
}

fn encode_procedures(
    strings: &mut StringsBuilder,
    procedures: &[(u64, Metadata<LocationListId>)],
) -> Result<Vec<DwarfProcedureEntry>, TooMany> {
    let mut sorted = procedures.iter().rev().collect::<Vec<_>>();
    sorted.sort_by_key(|(offset, _)| *offset);
    sorted.dedup_by_key(|(offset, _)| *offset);
    let mut out = Vec::with_capacity(sorted.len());

    for (offset, list) in sorted {
        let (location_kind, location) = location(strings, list)?;
        out.push(DwarfProcedureEntry {
            offset: *offset,
            location,
            location_kind,
        });
    }

    Ok(out)
}

fn encode_globals(
    strings: &mut StringsBuilder,
    globals: &[Global],
) -> Result<Vec<GlobalEntryRecord>, TooMany> {
    globals
        .iter()
        .map(|global| {
            Ok(GlobalEntryRecord {
                object: global.object,
                qualified_name: text(strings, &global.qualified_name)?,
                linkage_name: match &global.linkage_name {
                    Some(name) => text(strings, name)?,
                    None => NONE,
                },
                external: global.external,
            })
        })
        .collect()
}

/// Encodes each object's scope and record, pooling equal scopes. Takes the
/// spans and strings so they are freed as soon as the records are built.
fn object_records(
    objects: &Paged<DataObject>,
    spans: Vec<(u32, u32)>,
    ids: Vec<ObjectStrings>,
) -> Result<(Vec<ScopeEntry>, Vec<ObjectEntry>), TooMany> {
    use rayon::prelude::*;

    let unpooled = objects
        .par_iter()
        .zip(spans)
        .zip(&ids)
        .map(|((object, span), ids)| object_scope(object, span, ids))
        .collect::<Vec<_>>();
    let (scopes, scope_ids) = pool_scopes(&unpooled)?;
    drop(unpooled);

    let records = objects
        .par_iter()
        .zip(scope_ids)
        .zip(&ids)
        .map(|((object, scope), ids)| object_record(object, scope, ids))
        .collect();
    drop(ids);
    Ok((scopes, records))
}

struct FunctionLists {
    objects: Vec<u32>,
    captures: Vec<CaptureEntry>,
}

fn encode_function(
    strings: &mut StringsBuilder,
    lists: &mut FunctionLists,
    function: &Function,
    ranges: (u32, u32),
) -> Result<VariableFunctionEntry, TooMany> {
    let first = number(lists.objects.len())?;
    lists.objects.extend_from_slice(&function.objects);
    let mut flags = 0;

    let (captures_first, captures_count) = match &function.captures {
        Ok(list) => {
            let first = number(lists.captures.len())?;
            for capture in list {
                let (ty, malformed) = resolution(strings, &capture.type_info)?;
                lists.captures.push(CaptureEntry {
                    name: text(strings, &capture.name)?,
                    offset: capture.offset,
                    ty,
                    malformed,
                });
            }

            (first, number(list.len())?)
        }
        Err(why) => {
            flags |= function_flags::CAPTURES_MALFORMED;
            (text(strings, why)?, 0)
        }
    };

    let mut record = VariableFunctionEntry {
        ranges_first: ranges.0,
        ranges_count: ranges.1,
        objects_first: first,
        objects_count: number(function.objects.len())?,
        name: match &function.name {
            Some(name) => text(strings, name)?,
            None => NONE,
        },
        captures_first,
        captures_count,
        returned_name: NONE,
        returned_type: NONE,
        other_language: 0,
        language: 0,
        returns: returns::UNKNOWN,
        flags,
    };

    match &function.returns {
        None => {}
        Some(ReturnConvention::GoRegisters) => record.returns = returns::GO_REGISTERS,
        Some(ReturnConvention::SystemV(convention) | ReturnConvention::Aapcs64(convention)) => {
            let (ty, malformed) = resolution(strings, &convention.ty)?;
            let (language, other) = language_code(convention.language).ok_or(TooMany)?;
            record.returns = if matches!(function.returns, Some(ReturnConvention::Aapcs64(_))) {
                returns::AAPCS64
            } else {
                returns::SYSTEM_V
            };
            record.returned_name = text(strings, &convention.name)?;
            record.returned_type = ty;
            record.language = language;
            record.other_language = other;
            if malformed {
                record.flags |= function_flags::RETURNED_MALFORMED;
            }

            if convention.rewritten {
                record.flags |= function_flags::REWRITTEN;
            }
        }
    }

    Ok(record)
}

fn function_starts(functions: &[Function]) -> Result<Vec<FunctionStartEntry>, TooMany> {
    let total = functions.iter().map(|function| function.ranges.len()).sum();
    let mut starts = Vec::with_capacity(total);

    for (index, function) in functions.iter().enumerate() {
        let index = number(index)?;
        starts.extend(function.ranges.iter().map(|range| FunctionStartEntry {
            start: range.start.get(),
            end: range.end.get(),
            prefix_max_end: 0,
            function: index,
        }));
    }

    starts.sort_unstable_by_key(|row| (row.start, row.function, row.end));
    let mut prefix_max_end = 0;

    for row in &mut starts {
        prefix_max_end = prefix_max_end.max(row.end);
        row.prefix_max_end = prefix_max_end;
    }

    Ok(starts)
}

/// Finds the function covering `address` using `starts` grouped by equal `start`.
///
/// Grouping equal `start` values breaks ties in ascending `function` (DWARF)
/// order while scanning `start`s backward until `prefix_max_end <= address`.
fn function_at(
    starts: &[FunctionStartEntry],
    address: ImageAddress,
    contains: impl Fn(u32) -> bool,
) -> Option<u32> {
    let address = address.get();
    let mut group_end = starts.partition_point(|start| start.start <= address);

    while group_end > 0 {
        let before = starts.get(..group_end)?;
        let start = before.last()?.start;
        let group_start = before.partition_point(|row| row.start < start);

        if let Some(found) = before
            .get(group_start..)?
            .iter()
            .map(|row| row.function)
            .find(|function| contains(*function))
        {
            return Some(found);
        }

        let previous = before.get(group_start.checked_sub(1)?)?;
        if previous.prefix_max_end <= address {
            return None;
        }

        group_end = group_start;
    }

    None
}

#[derive(Debug)]
pub struct FunctionIndex<'a> {
    functions: &'a [Function],
    starts: Vec<FunctionStartEntry>,
}

impl Variables {
    pub fn function_index(&self) -> Result<FunctionIndex<'_>, TooMany> {
        Ok(FunctionIndex {
            functions: &self.functions,
            starts: function_starts(&self.functions)?,
        })
    }
}

impl<'a> FunctionIndex<'a> {
    #[must_use]
    pub fn function_at(&self, address: ImageAddress) -> Option<&'a Function> {
        let holds = |id: u32| {
            self.functions
                .get(id as usize)
                .is_some_and(|function| function.ranges.iter().any(|range| range.contains(address)))
        };

        function_at(&self.starts, address, holds).and_then(|id| self.functions.get(id as usize))
    }
}

fn keyed(pairs: impl Iterator<Item = (u64, u32)>) -> Vec<(u64, u32)> {
    let mut sorted = pairs.collect::<Vec<_>>();
    sorted.reverse();
    sorted.sort_by_key(|(key, _)| *key);
    sorted.dedup_by_key(|(key, _)| *key);
    sorted
}

/// An object's string and constant ids, which depend on the order objects are
/// encoded in, so they are taken in one pass before the rest is built apart.
struct ObjectStrings {
    frame_base_kind: u8,
    frame_base: u32,
    ty: u32,
    ty_malformed: bool,
    value_kind: u8,
    value: u32,
    name: u32,
    malformed: u32,
}

fn object_strings(
    encoder: &mut Encoder,
    strings: &mut StringsBuilder,
    object: &DataObject,
) -> Result<ObjectStrings, TooMany> {
    let (frame_base_kind, frame_base) = location(strings, &object.frame_base)?;
    let (ty, ty_malformed) = resolution(strings, &object.type_info)?;
    let (value_kind, value) = encoder.value(strings, &object.value)?;
    let name = text(strings, &object.name)?;
    let malformed = match &object.malformed {
        Some(why) => text(strings, why)?,
        None => NONE,
    };

    Ok(ObjectStrings {
        frame_base_kind,
        frame_base,
        ty,
        ty_malformed,
        value_kind,
        value,
        name,
        malformed,
    })
}

fn object_scope(object: &DataObject, ranges: (u32, u32), ids: &ObjectStrings) -> ScopeEntry {
    let go_instance = object
        .go_declaration
        .as_ref()
        .and_then(|declared| declared.instance.map(CodeInstanceId::get));
    ScopeEntry {
        ranges_first: ranges.0,
        ranges_count: ranges.1,
        instance: optional(object.instance.map(CodeInstanceId::get)),
        go_instance: optional(go_instance),
        lexical_depth: object.lexical_depth,
        frame_base: ids.frame_base,
        frame_base_kind: ids.frame_base_kind,
    }
}

fn object_record(object: &DataObject, scope: u32, ids: &ObjectStrings) -> ObjectEntry {
    let mut flags = 0;
    if let Some(declared) = &object.go_declaration {
        assert_eq!(
            Some(&declared.location),
            object.declaration.as_ref(),
            "a Go local is visible past its declaration"
        );
        flags |= object_flags::GO_DECLARED;
    }

    if ids.ty_malformed {
        flags |= object_flags::TYPE_MALFORMED;
    }

    if object.hidden {
        flags |= object_flags::HIDDEN;
    }

    if object.debug_info_offset.is_some() {
        flags |= object_flags::OFFSET;
    }

    let (decl_file, decl_line, decl_column) =
        object
            .declaration
            .as_ref()
            .map_or((NONE, 0, 0), |location| {
                (
                    location.file.get(),
                    location.line.get(),
                    location.column.map_or(0, ColumnNumber::get),
                )
            });

    ObjectEntry {
        decl_line,
        decl_column,
        debug_info_offset: object.debug_info_offset.unwrap_or(0),
        decl_file,
        name: ids.name,
        scope,
        ty: ids.ty,
        escaped: optional(object.escaped.map(TypeId::get)),
        coroutine: optional(object.coroutine.map(TypeId::get)),
        value: ids.value,
        malformed: ids.malformed,
        kind: {
            debug_assert!(VARIABLE_KINDS.contains(&object.kind), "{:?}", object.kind);
            variable_kind(object.kind)
        },
        value_kind: ids.value_kind,
        flags,
    }
}

mod view;

pub(in crate::image) use view::validate;
pub use view::{Object, ObjectId, VariableFunction, VariableFunctionId, VariableView};
