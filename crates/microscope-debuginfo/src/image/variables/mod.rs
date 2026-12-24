//! Local variables, parameters, globals, closures, return conventions, and DWARF procedures.
//!
//! Shared scope ranges, enclosing instances, and frame bases are deduplicated
//! into [`ScopeRecord`] so individual [`ObjectRecord`]s stay compact.

use std::sync::Arc;

use zerocopy::little_endian::{U16, U32, U64};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

use super::functions::{LocationRecord, language_code, language_of, valid_language};
use super::locations::LocationListId;
use super::paged::Paged;
use super::strings::{StrId, Strings, StringsBuilder};
use super::types::Item;
use super::{Builder, Image, NONE, Record, SharedRecord, Span, TableKind};
use microscope_core::{
    AddressRange, CodeInstanceId, ImageAddress, SourceLanguage, SourceLocation, TypeId,
    VariableKind,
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

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct CodeRange {
    pub start: U64,
    pub end: U64,
}

impl Record for CodeRange {
    const KIND: TableKind = TableKind::ScopeRanges;
}

impl SharedRecord for CodeRange {
    const NAME: &'static str = "CodeRange";
}

impl CodeRange {
    pub(super) const fn get(&self) -> AddressRange<ImageAddress> {
        AddressRange {
            start: ImageAddress::new(self.start.get()),
            end: ImageAddress::new(self.end.get()),
        }
    }
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct GlobalRecord {
    pub object: U32,
    pub qualified_name: U32,

    pub linkage_name: U32,
    pub external: u8,
}

impl Record for GlobalRecord {
    const KIND: TableKind = TableKind::Globals;
}

#[derive(Debug, Clone, Copy)]
pub struct GlobalEntry<'a> {
    pub object: Object<'a>,
    pub qualified_name: &'a str,
    pub linkage_name: Option<&'a str>,
    pub external: bool,
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct ScopeRecord {
    pub ranges: Span<CodeRange>,

    pub instance: U32,

    pub go_instance: U32,
    pub lexical_depth: U32,
    pub frame_base: U32,
    pub frame_base_kind: u8,
}

impl Record for ScopeRecord {
    const KIND: TableKind = TableKind::Scopes;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct ObjectRecord {
    pub name: U32,
    pub declaration: LocationRecord,
    pub scope: U32,

    pub ty: U32,
    pub escaped: U32,
    pub coroutine: U32,

    pub value: U32,

    pub malformed: U32,
    pub debug_info_offset: U64,
    pub kind: u8,
    pub value_kind: u8,
    pub flags: u8,
}

impl Record for ObjectRecord {
    const KIND: TableKind = TableKind::DataObjects;
}

pub mod object_flags {
    pub const HIDDEN: u8 = 1 << 0;

    pub const TYPE_MALFORMED: u8 = 1 << 1;

    pub const OFFSET: u8 = 1 << 2;

    pub const GO_DECLARED: u8 = 1 << 3;

    pub const ALL: u8 = HIDDEN | TYPE_MALFORMED | OFFSET | GO_DECLARED;
}

pub mod value_kinds {
    pub const LOCATION: u8 = 0;

    pub const CONSTANT: u8 = 1;

    pub const NO_LOCATION: u8 = 2;

    pub const NO_FRAME_BASE: u8 = 3;

    pub const NOT_APPLICABLE: u8 = 4;

    pub const MALFORMED: u8 = 5;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct ConstantRecord {
    pub low: U64,

    pub high: U64,
    pub kind: u8,
}

impl Record for ConstantRecord {
    const KIND: TableKind = TableKind::Constants;
}

pub mod constant_kinds {
    pub const UNSIGNED: u8 = 0;

    pub const SIGNED: u8 = 1;

    pub const FIXED: u8 = 2;

    pub const BYTES: u8 = 3;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct VariableFunctionRecord {
    pub ranges: Span<CodeRange>,
    pub objects: Span<Item>,

    pub name: U32,

    pub captures: Span<CaptureRecord>,
    pub returned_name: U32,

    pub returned_type: U32,
    pub other_language: U16,
    pub language: u8,
    pub returns: u8,
    pub flags: u8,
}

impl Record for VariableFunctionRecord {
    const KIND: TableKind = TableKind::VariableFunctions;
}

pub mod function_flags {
    pub const CAPTURES_MALFORMED: u8 = 1 << 0;

    pub const RETURNED_MALFORMED: u8 = 1 << 1;

    pub const REWRITTEN: u8 = 1 << 2;

    pub const ALL: u8 = CAPTURES_MALFORMED | RETURNED_MALFORMED | REWRITTEN;
}

pub mod returns {
    pub const UNKNOWN: u8 = 0;

    pub const GO_REGISTERS: u8 = 1;

    pub const SYSTEM_V: u8 = 2;

    pub const AAPCS64: u8 = 3;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct CaptureRecord {
    pub name: U32,
    pub offset: U64,

    pub ty: U32,
    pub malformed: u8,
}

impl Record for CaptureRecord {
    const KIND: TableKind = TableKind::Captures;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct FunctionStartRecord {
    pub start: U64,
    pub end: U64,
    pub prefix_max_end: U64,
    pub function: U32,
}

impl Record for FunctionStartRecord {
    const KIND: TableKind = TableKind::FunctionStarts;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct Keyed {
    pub key: U64,
    pub value: U32,
}

impl SharedRecord for Keyed {
    const NAME: &'static str = "Keyed";
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct DwarfProcedureRecord {
    pub offset: U64,
    pub location: U32,
    pub location_kind: u8,
}

impl Record for DwarfProcedureRecord {
    const KIND: TableKind = TableKind::DwarfProcedures;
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

fn text(strings: &mut StringsBuilder, text: &str) -> Result<U32, TooMany> {
    strings.push(text).map(|id| id.0.into()).ok_or(TooMany)
}

fn optional(id: Option<u32>) -> U32 {
    id.unwrap_or(NONE).into()
}

const fn some(value: U32) -> Option<u32> {
    match value.get() {
        NONE => None,
        value => Some(value),
    }
}

fn resolution(
    strings: &mut StringsBuilder,
    resolution: &TypeResolution,
) -> Result<(U32, bool), TooMany> {
    match resolution {
        TypeResolution::Resolved(id) => Ok((id.get().into(), false)),
        TypeResolution::Malformed(why) => Ok((text(strings, why)?, true)),
    }
}

#[derive(Default)]
struct Encoder {
    constants: Vec<ConstantRecord>,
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

/// Pools equal range lists, in the order one pass would add them.
fn pool_ranges(
    lists: &[&[AddressRange<ImageAddress>]],
) -> Result<(Vec<CodeRange>, Vec<Span<CodeRange>>), TooMany> {
    let firsts = first_occurrences(lists);
    let mut rows = Vec::new();
    let mut spans = Vec::<Span<CodeRange>>::with_capacity(lists.len());

    for (index, (list, first)) in lists.iter().zip(&firsts).enumerate() {
        let span = if *first as usize == index {
            let span = Span::new(number(rows.len())?, number(list.len())?);
            rows.extend(list.iter().map(|range| CodeRange {
                start: range.start.get().into(),
                end: range.end.get().into(),
            }));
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
fn pool_scopes(scopes: &[ScopeRecord]) -> Result<(Vec<ScopeRecord>, Vec<U32>), TooMany> {
    let firsts = first_occurrences(scopes);
    let mut unique = Vec::new();
    let mut ids = Vec::<U32>::with_capacity(scopes.len());

    for (index, (scope, first)) in scopes.iter().zip(&firsts).enumerate() {
        let id = if *first as usize == index {
            unique.push(*scope);
            number(unique.len() - 1)?.into()
        } else {
            *ids.get(*first as usize).ok_or(TooMany)?
        };
        ids.push(id);
    }

    Ok((unique, ids))
}

impl Encoder {
    fn constant(&mut self, constant: &ConstantValue) -> Result<U32, TooMany> {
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
            (low.into(), high.into())
        };

        let record = match constant {
            ConstantValue::Unsigned(value) => {
                let (low, high) = split(*value);
                ConstantRecord {
                    low,
                    high,
                    kind: constant_kinds::UNSIGNED,
                }
            }
            ConstantValue::Signed(value) => {
                let (low, high) = split(value.cast_unsigned());
                ConstantRecord {
                    low,
                    high,
                    kind: constant_kinds::SIGNED,
                }
            }
            ConstantValue::Fixed(value) => {
                let (low, high) = split(*value);
                ConstantRecord {
                    low,
                    high,
                    kind: constant_kinds::FIXED,
                }
            }
            ConstantValue::Bytes(bytes) => {
                let first = number(self.constant_bytes.len())?;
                self.constant_bytes.extend_from_slice(bytes);
                number(self.constant_bytes.len())?;
                ConstantRecord {
                    low: u64::from(first).into(),
                    high: u64::from(number(bytes.len())?).into(),
                    kind: constant_kinds::BYTES,
                }
            }
        };

        let id = number(self.constants.len())?;
        self.constants.push(record);
        Ok(id.into())
    }

    fn value(
        &mut self,
        strings: &mut StringsBuilder,
        value: &Metadata<ValueDescription>,
    ) -> Result<(u8, U32), TooMany> {
        match value {
            Metadata::Value(ValueDescription::Constant(constant)) => {
                Ok((value_kinds::CONSTANT, self.constant(constant)?))
            }
            Metadata::Value(ValueDescription::Location(list)) => {
                Ok((value_kinds::LOCATION, list.0.into()))
            }
            Metadata::Absent(absence) => Ok(absent(*absence)),
            Metadata::Malformed(why) => Ok((value_kinds::MALFORMED, text(strings, why)?)),
        }
    }
}

fn absent(absence: MetadataAbsence) -> (u8, U32) {
    let kind = match absence {
        MetadataAbsence::NoLocation => value_kinds::NO_LOCATION,
        MetadataAbsence::NoFrameBase => value_kinds::NO_FRAME_BASE,
        MetadataAbsence::NotApplicable => value_kinds::NOT_APPLICABLE,
    };

    (kind, 0.into())
}

pub(super) fn location(
    strings: &mut StringsBuilder,
    location: &Metadata<LocationListId>,
) -> Result<(u8, U32), TooMany> {
    match location {
        Metadata::Value(list) => Ok((value_kinds::LOCATION, list.0.into())),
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
    let lists_of_ranges = variables
        .objects
        .iter()
        .map(|object| &*object.ranges)
        .chain(variables.functions.iter().map(|function| &*function.ranges))
        .collect::<Vec<_>>();
    let (pooled, ids) = rayon::join(
        || pool_ranges(&lists_of_ranges),
        || {
            variables
                .objects
                .iter()
                .map(|object| object_strings(&mut encoder, strings, object))
                .collect::<Result<Vec<_>, TooMany>>()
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

    let mut functions = Vec::with_capacity(variables.functions.len());
    let mut lists = FunctionLists::default();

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
    let mut procedures = Vec::<DwarfProcedureRecord>::new();
    let mut sorted = variables.procedures.iter().rev().collect::<Vec<_>>();
    sorted.sort_by_key(|(offset, _)| *offset);
    sorted.dedup_by_key(|(offset, _)| *offset);

    for (offset, list) in sorted {
        let (location_kind, location) = location(strings, list)?;
        procedures.push(DwarfProcedureRecord {
            offset: (*offset).into(),
            location,
            location_kind,
        });
    }

    let globals = variables
        .globals
        .iter()
        .map(|global| {
            Ok(GlobalRecord {
                object: global.object.into(),
                qualified_name: text(strings, &global.qualified_name)?,
                linkage_name: match &global.linkage_name {
                    Some(name) => text(strings, name)?,
                    None => NONE.into(),
                },
                external: u8::from(global.external),
            })
        })
        .collect::<Result<Vec<_>, TooMany>>()?;

    builder
        .owned_table(ranges)
        .owned_table(scopes)
        .owned_table(objects)
        .owned_table(encoder.constants)
        .bytes(TableKind::ConstantBytes, encoder.constant_bytes)
        .owned_table(functions)
        .owned_shared(TableKind::FunctionObjects, lists.objects)
        .owned_table(lists.captures)
        .owned_table(starts)
        .owned_shared(TableKind::GoEntries, go_entries)
        .owned_shared(TableKind::ObjectOffsets, offsets)
        .owned_table(procedures)
        .owned_table(globals);

    let records = variables.functions.len() + variables.globals.len() + variables.procedures.len();
    crate::model::free(variables, records);
    Ok(())
}

/// Encodes each object's scope and record, pooling equal scopes. Takes the
/// spans and strings so they are freed as soon as the records are built.
fn object_records(
    objects: &Paged<DataObject>,
    spans: Vec<Span<CodeRange>>,
    ids: Vec<ObjectStrings>,
) -> Result<(Vec<ScopeRecord>, Vec<ObjectRecord>), TooMany> {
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

#[derive(Default)]
struct FunctionLists {
    objects: Vec<Item>,
    captures: Vec<CaptureRecord>,
}

fn encode_function(
    strings: &mut StringsBuilder,
    lists: &mut FunctionLists,
    function: &Function,
    ranges: Span<CodeRange>,
) -> Result<VariableFunctionRecord, TooMany> {
    let first = number(lists.objects.len())?;
    lists
        .objects
        .extend(function.objects.iter().map(|object| Item {
            value: (*object).into(),
        }));
    let mut flags = 0;

    let captures = match &function.captures {
        Ok(list) => {
            let first = number(lists.captures.len())?;
            for capture in list {
                let (ty, malformed) = resolution(strings, &capture.type_info)?;
                lists.captures.push(CaptureRecord {
                    name: text(strings, &capture.name)?,
                    offset: capture.offset.into(),
                    ty,
                    malformed: u8::from(malformed),
                });
            }

            Span::new(first, number(list.len())?)
        }
        Err(why) => {
            flags |= function_flags::CAPTURES_MALFORMED;
            Span::new(text(strings, why)?.get(), 0)
        }
    };

    let mut record = VariableFunctionRecord {
        ranges,
        objects: Span::new(first, number(function.objects.len())?),
        name: match &function.name {
            Some(name) => text(strings, name)?,
            None => NONE.into(),
        },
        captures,
        returned_name: NONE.into(),
        returned_type: NONE.into(),
        other_language: 0.into(),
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
            record.other_language = other.into();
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

fn function_starts(functions: &[Function]) -> Result<Vec<FunctionStartRecord>, TooMany> {
    let mut starts = Vec::new();

    for (index, function) in functions.iter().enumerate() {
        let index = number(index)?;
        starts.extend(
            function
                .ranges
                .iter()
                .map(|range| (range.start.get(), index, range.end.get())),
        );
    }

    starts.sort_unstable();
    let mut prefix_max_end = 0;

    Ok(starts
        .into_iter()
        .map(|(start, function, end)| {
            prefix_max_end = prefix_max_end.max(end);
            FunctionStartRecord {
                start: start.into(),
                end: end.into(),
                prefix_max_end: prefix_max_end.into(),
                function: function.into(),
            }
        })
        .collect())
}

/// Finds the function covering `address` using `starts` grouped by equal `start`.
///
/// Grouping equal `start` values breaks ties in ascending `function` (DWARF)
/// order while scanning `start`s backward until `prefix_max_end <= address`.
fn function_at(
    starts: &[FunctionStartRecord],
    address: ImageAddress,
    contains: impl Fn(u32) -> bool,
) -> Option<u32> {
    let address = address.get();
    let mut group_end = starts.partition_point(|start| start.start.get() <= address);

    while group_end > 0 {
        let before = starts.get(..group_end)?;
        let start = before.last()?.start.get();
        let group_start = before.partition_point(|row| row.start.get() < start);

        if let Some(found) = before
            .get(group_start..)?
            .iter()
            .map(|row| row.function.get())
            .find(|function| contains(*function))
        {
            return Some(found);
        }

        let previous = before.get(group_start.checked_sub(1)?)?;
        if previous.prefix_max_end.get() <= address {
            return None;
        }

        group_end = group_start;
    }

    None
}

#[derive(Debug)]
pub struct FunctionIndex<'a> {
    functions: &'a [Function],
    starts: Vec<FunctionStartRecord>,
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

fn keyed(pairs: impl Iterator<Item = (u64, u32)>) -> Vec<Keyed> {
    let mut sorted = pairs.collect::<Vec<_>>();
    sorted.reverse();
    sorted.sort_by_key(|(key, _)| *key);
    sorted.dedup_by_key(|(key, _)| *key);

    sorted
        .into_iter()
        .map(|(key, value)| Keyed {
            key: key.into(),
            value: value.into(),
        })
        .collect()
}

/// An object's string and constant ids, which depend on the order objects are
/// encoded in, so they are taken in one pass before the rest is built apart.
struct ObjectStrings {
    frame_base_kind: u8,
    frame_base: U32,
    ty: U32,
    ty_malformed: bool,
    value_kind: u8,
    value: U32,
    name: U32,
    malformed: U32,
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
        None => NONE.into(),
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

fn object_scope(object: &DataObject, ranges: Span<CodeRange>, ids: &ObjectStrings) -> ScopeRecord {
    let go_instance = object
        .go_declaration
        .as_ref()
        .and_then(|declared| declared.instance.map(CodeInstanceId::get));
    ScopeRecord {
        ranges,
        instance: optional(object.instance.map(CodeInstanceId::get)),
        go_instance: optional(go_instance),
        lexical_depth: object.lexical_depth.into(),
        frame_base: ids.frame_base,
        frame_base_kind: ids.frame_base_kind,
    }
}

fn object_record(object: &DataObject, scope: U32, ids: &ObjectStrings) -> ObjectRecord {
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

    ObjectRecord {
        name: ids.name,
        declaration: LocationRecord::of(object.declaration.as_ref()),
        scope,
        ty: ids.ty,
        escaped: optional(object.escaped.map(TypeId::get)),
        coroutine: optional(object.coroutine.map(TypeId::get)),
        value: ids.value,
        malformed: ids.malformed,
        debug_info_offset: object.debug_info_offset.unwrap_or(0).into(),
        kind: {
            debug_assert!(VARIABLE_KINDS.contains(&object.kind), "{:?}", object.kind);
            variable_kind(object.kind)
        },
        value_kind: ids.value_kind,
        flags,
    }
}

mod view;

pub use view::{Object, ObjectId, VariableFunction, VariableFunctionId, VariableView};
pub(in crate::image) use view::{decode_location, valid_location, validate};
