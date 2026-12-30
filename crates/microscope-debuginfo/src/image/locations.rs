//! Content-deduplicated DWARF expressions, location lists, and evaluation units.
//!
//! Variable, call-site, and dynamic-layout tables reference locations by
//! compact [`ExpressionId`] and [`LocationListId`] handles rather than
//! duplicating raw DWARF bytecode.

use std::hash::BuildHasher as _;

use gimli::ValueType;

use super::{Builder, Image, NONE, TableKind};
use microscope_core::{AddressRange, ImageAddress};

#[derive(Debug, Clone, Default, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct LocationsBlob {
    pub bytes: Vec<u8>,
    pub expressions: Vec<ExpressionEntry>,
    pub addresses: Vec<(u64, u64)>,
    pub procedures: Vec<ProcedureEntry>,
    pub lists: Vec<(u32, u32)>,
    pub entries: Vec<LocationEntry>,
    pub units: Vec<EvaluationUnitEntry>,
    pub base_types: Vec<BaseTypeEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct ExpressionEntry {
    pub bytes_start: u32,
    pub bytes_len: u32,
    pub unit: u32,
    pub addresses_first: u32,
    pub addresses_count: u32,
    pub procedures_first: u32,
    pub procedures_count: u32,
    pub version: u16,
    pub address_size: u8,
    pub dwarf64: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct ProcedureEntry {
    pub offset: u64,
    pub list: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct LocationEntry {
    pub start: u64,
    pub end: u64,
    pub expression: u32,
    pub is_default: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct EvaluationUnitEntry {
    pub offset: Option<u64>,
    pub base_types_first: u32,
    pub base_types_count: u32,
    pub language: Option<u16>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, rkyv::Archive, rkyv::Serialize, rkyv::Deserialize)]
pub(super) struct BaseTypeEntry {
    pub offset: u64,
    pub value_type: u8,
}

impl LocationsBlob {
    const fn is_empty(&self) -> bool {
        self.bytes.is_empty()
            && self.expressions.is_empty()
            && self.addresses.is_empty()
            && self.procedures.is_empty()
            && self.lists.is_empty()
            && self.entries.is_empty()
            && self.units.is_empty()
            && self.base_types.is_empty()
    }

    const fn estimated_bytes(&self) -> usize {
        self.bytes.len()
            + self.expressions.len() * size_of::<ArchivedExpressionEntry>()
            + self.addresses.len() * size_of::<(rkyv::rend::u64_le, rkyv::rend::u64_le)>()
            + self.procedures.len() * size_of::<ArchivedProcedureEntry>()
            + self.lists.len() * size_of::<(rkyv::rend::u32_le, rkyv::rend::u32_le)>()
            + self.entries.len() * size_of::<ArchivedLocationEntry>()
            + self.units.len() * size_of::<ArchivedEvaluationUnitEntry>()
            + self.base_types.len() * size_of::<ArchivedBaseTypeEntry>()
            + size_of::<ArchivedLocationsBlob>()
            + 128
    }
}

const VALUE_TYPES: [ValueType; 10] = [
    ValueType::I8,
    ValueType::U8,
    ValueType::I16,
    ValueType::U16,
    ValueType::I32,
    ValueType::U32,
    ValueType::I64,
    ValueType::U64,
    ValueType::F32,
    ValueType::F64,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExpressionId(pub u32);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LocationListId(pub u32);

#[derive(Debug, Clone, Default)]
pub struct EvaluationUnit {
    pub offset: Option<u64>,
    pub language: Option<gimli::DwLang>,

    pub base_types: Vec<(u64, ValueType)>,
}

#[derive(Debug, Default, Clone)]
pub struct LocationsBuilder {
    blob: LocationsBlob,
    pooled_expressions: super::strings::Pooled,
    pooled_lists: super::strings::Pooled,

    /// Lists below this row are in `pooled_lists`. `absorb` appends lists no
    /// earlier list can equal without hashing them, and `list` indexes
    /// them only when it has to look one up.
    indexed_lists: usize,
    scanned_lists: usize,
    empty_list: Option<LocationListId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the locations do not fit an image")]
pub struct TooLarge;

fn index(length: usize) -> Result<u32, TooLarge> {
    u32::try_from(length)
        .ok()
        .filter(|index| *index != NONE)
        .ok_or(TooLarge)
}

fn slice_bounds(first: u32, count: u32, len: usize) -> bool {
    (first as usize)
        .checked_add(count as usize)
        .is_some_and(|end| end <= len)
}

/// Lookups may scan this many times the pool's lists before indexing it.
const SCAN_BUDGET: usize = 4;

fn list_hash(entries: &[(Option<AddressRange<ImageAddress>>, ExpressionId)]) -> u64 {
    foldhash::fast::FixedState::default().hash_one(entries)
}

impl LocationsBuilder {
    pub fn unit(&mut self, unit: &EvaluationUnit) -> Result<u32, TooLarge> {
        let mut base_types = unit.base_types.clone();
        base_types.sort_unstable_by_key(|(offset, _)| *offset);
        base_types.dedup_by_key(|(offset, _)| *offset);
        let first = index(self.blob.base_types.len())?;

        for (offset, value_type) in &base_types {
            let code = VALUE_TYPES
                .iter()
                .position(|known| known == value_type)
                .ok_or(TooLarge)?;
            self.blob.base_types.push(BaseTypeEntry {
                offset: *offset,
                value_type: u8::try_from(code + 1).map_err(|_| TooLarge)?,
            });
        }

        self.blob.units.push(EvaluationUnitEntry {
            offset: unit.offset,
            base_types_first: first,
            base_types_count: index(base_types.len())?,
            language: unit.language.map(|language| language.0),
        });
        index(self.blob.units.len() - 1)
    }

    pub fn expression(
        &mut self,
        bytes: &[u8],
        unit: u32,
        encoding: gimli::Encoding,
        addresses: &[(u64, u64)],
        procedures: &[(u64, Option<LocationListId>)],
    ) -> Result<ExpressionId, TooLarge> {
        let mut addresses = addresses.to_vec();
        addresses.sort_unstable();
        addresses.dedup_by_key(|(index, _)| *index);
        let mut procedures = procedures.to_vec();
        procedures.sort_unstable_by_key(|(offset, _)| *offset);
        procedures.dedup_by_key(|(offset, _)| *offset);
        let hash = foldhash::fast::FixedState::default().hash_one((
            bytes,
            unit,
            encoding,
            &addresses,
            &procedures,
        ));
        let same = |tables: LocationTables<'_>, id: u32| {
            let found = tables.expression(ExpressionId(id));
            found.bytes() == bytes
                && found.unit() == unit
                && found.encoding() == encoding
                && found.addresses().eq(addresses.iter().copied())
                && found.procedures().eq(procedures.iter().copied())
        };

        if let Some(id) = self
            .pooled_expressions
            .find(hash, |id| same(self.tables(), id))
        {
            return Ok(ExpressionId(id));
        }

        let id = index(self.blob.expressions.len())?;
        let record = ExpressionEntry {
            bytes_start: index(self.blob.bytes.len())?,
            bytes_len: index(bytes.len())?,
            unit,
            addresses_first: index(self.blob.addresses.len())?,
            addresses_count: index(addresses.len())?,
            procedures_first: index(self.blob.procedures.len())?,
            procedures_count: index(procedures.len())?,
            version: encoding.version,
            address_size: encoding.address_size,
            dwarf64: encoding.format == gimli::Format::Dwarf64,
        };

        self.blob.bytes.extend_from_slice(bytes);
        index(self.blob.bytes.len())?;
        self.blob.addresses.extend_from_slice(&addresses);
        self.blob
            .procedures
            .extend(procedures.iter().map(|&(offset, list)| ProcedureEntry {
                offset,
                list: list.map(|list| list.0),
            }));
        self.blob.expressions.push(record);
        self.pooled_expressions.insert(hash, id);
        Ok(ExpressionId(id))
    }

    pub fn list(
        &mut self,
        entries: &[(Option<AddressRange<ImageAddress>>, ExpressionId)],
    ) -> Result<LocationListId, TooLarge> {
        if entries.is_empty() {
            return self.empty_list.map_or_else(|| self.push_list(entries), Ok);
        }

        let hash = list_hash(entries);
        let same = |tables: LocationTables<'_>, id: u32| {
            tables
                .list(LocationListId(id))
                .entries()
                .map(|(range, expression)| (range, expression.id()))
                .eq(entries.iter().copied())
        };

        if let Some(id) = self.pooled_lists.find(hash, |id| same(self.tables(), id)) {
            return Ok(LocationListId(id));
        }

        let unindexed = self.indexed_lists..self.blob.lists.len();
        if !unindexed.is_empty() {
            // Scanning a row costs far less than hashing it in, so a rare
            // lookup scans, up to a budget that keeps many from going quadratic.
            if self.scanned_lists + unindexed.len() <= SCAN_BUDGET * self.blob.lists.len() {
                self.scanned_lists += unindexed.len();
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "`push_list` checks every row fits"
                )]
                if let Some(row) = unindexed
                    .map(|row| row as u32)
                    .find(|row| same(self.tables(), *row))
                {
                    return Ok(LocationListId(row));
                }

                return self.push_list(entries);
            }

            self.index_lists();
            if let Some(id) = self.pooled_lists.find(hash, |id| same(self.tables(), id)) {
                return Ok(LocationListId(id));
            }
        }

        let id = self.push_list(entries)?;
        self.pooled_lists.insert(hash, id.0);
        self.indexed_lists = self.blob.lists.len();
        Ok(id)
    }

    fn push_list(
        &mut self,
        entries: &[(Option<AddressRange<ImageAddress>>, ExpressionId)],
    ) -> Result<LocationListId, TooLarge> {
        let id = LocationListId(index(self.blob.lists.len())?);
        self.blob
            .lists
            .push((index(self.blob.entries.len())?, index(entries.len())?));
        self.blob
            .entries
            .extend(entries.iter().map(|(range, expression)| LocationEntry {
                start: range.map_or(0, |range| range.start.get()),
                end: range.map_or(0, |range| range.end.get()),
                expression: expression.0,
                is_default: range.is_none(),
            }));
        index(self.blob.entries.len())?;

        if entries.is_empty() && self.empty_list.is_none() {
            self.empty_list = Some(id);
        }

        Ok(id)
    }

    /// Adds the lists `absorb` appended to `pooled_lists`.
    fn index_lists(&mut self) {
        let mut entries = Vec::new();
        for row in self.indexed_lists..self.blob.lists.len() {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "`push_list` checks every row fits"
            )]
            let id = LocationListId(row as u32);
            entries.clear();
            entries.extend(
                self.tables()
                    .list(id)
                    .entries()
                    .map(|(range, expression)| (range, expression.id())),
            );
            self.pooled_lists.insert(list_hash(&entries), id.0);
        }

        self.indexed_lists = self.blob.lists.len();
    }

    #[must_use]
    pub const fn counts(&self) -> (usize, usize) {
        (self.blob.expressions.len(), self.blob.lists.len())
    }

    #[must_use]
    pub fn largest_table(&self) -> usize {
        [
            self.blob.bytes.len(),
            self.blob.expressions.len(),
            self.blob.addresses.len(),
            self.blob.procedures.len(),
            self.blob.lists.len(),
            self.blob.entries.len(),
        ]
        .into_iter()
        .max()
        .unwrap_or(0)
    }

    /// Merges another builder's expressions and lists into `self`, returning ID remaps.
    ///
    /// Expressions can reference location lists via `DW_OP_call*` procedures and
    /// location lists reference expressions, so this interleaves both pools and
    /// emits each record once all of its referenced IDs have been remapped.
    pub fn absorb(
        &mut self,
        other: &Self,
    ) -> Result<(Vec<ExpressionId>, Vec<LocationListId>), TooLarge> {
        let tables = other.tables();
        let expressions_before = self.blob.expressions.len();
        let mut expressions = Vec::with_capacity(other.blob.expressions.len());
        let mut lists = Vec::<LocationListId>::with_capacity(other.blob.lists.len());
        let mut procedures = Vec::new();
        let mut entries = Vec::new();

        while expressions.len() < other.blob.expressions.len()
            || lists.len() < other.blob.lists.len()
        {
            if let Some(record) = other.blob.expressions.get(expressions.len()) {
                let first = record.procedures_first as usize;
                let end = first + record.procedures_count as usize;
                let called = other.blob.procedures.get(first..end).unwrap_or_default();
                if called.iter().all(|procedure| {
                    procedure
                        .list
                        .is_none_or(|list| (list as usize) < lists.len())
                }) {
                    let expression = tables.expression(ExpressionId(index(expressions.len())?));
                    #[expect(
                        clippy::indexing_slicing,
                        reason = "the check above found every list the expression names pooled"
                    )]
                    let pooled = |list: LocationListId| lists[list.0 as usize];
                    procedures.clear();
                    procedures.extend(
                        expression
                            .procedures()
                            .map(|(offset, list)| (offset, list.map(pooled))),
                    );
                    let addresses = expression.addresses().collect::<Vec<_>>();
                    expressions.push(self.expression(
                        expression.bytes(),
                        expression.unit(),
                        expression.encoding(),
                        &addresses,
                        &procedures,
                    )?);
                    continue;
                }
            }

            let list = tables.list(LocationListId(index(lists.len())?));
            #[expect(
                clippy::indexing_slicing,
                reason = "a builder pools a list only after every expression it names, and \
                          those are pooled here first"
            )]
            let pooled = |expression: Expression<'_>| expressions[expression.id().0 as usize];
            entries.clear();
            entries.extend(
                list.entries()
                    .map(|(range, expression)| (range, pooled(expression))),
            );

            // Earlier lists name only earlier expressions, and `other`'s lists
            // differ from each other, so a list naming a new expression is new.
            let new = entries
                .iter()
                .any(|(_, id)| id.0 as usize >= expressions_before);
            lists.push(if new {
                self.push_list(&entries)?
            } else {
                self.list(&entries)?
            });
        }

        Ok((expressions, lists))
    }

    #[must_use]
    pub const fn tables(&self) -> LocationTables<'_> {
        LocationTables { data: &self.blob }
    }

    pub fn add_to(&self, builder: &mut Builder<'_>) -> Result<(), TooLarge> {
        if self.blob.is_empty() {
            return Ok(());
        }

        builder
            .rkyv_with_capacity(
                TableKind::Locations,
                &self.blob,
                self.blob.estimated_bytes(),
            )
            .map_err(|_| TooLarge)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LocationTables<'a> {
    data: &'a LocationsBlob,
}

impl<'a> LocationTables<'a> {
    #[must_use]
    pub fn new(image: &'a Image) -> Self {
        let data = image
            .caches()
            .locations
            .get_or_init(|| image.decode_rkyv(TableKind::Locations).unwrap_or_default());
        Self { data }
    }

    #[must_use]
    pub const fn expression_count(self) -> usize {
        self.data.expressions.len()
    }

    #[must_use]
    pub const fn list_count(self) -> usize {
        self.data.lists.len()
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "callers pass ids from records whose validation checks every expression id \
                  against this table"
    )]
    #[must_use]
    pub fn expression(self, id: ExpressionId) -> Expression<'a> {
        debug_assert!(
            (id.0 as usize) < self.data.expressions.len(),
            "an expression id is outside its table"
        );
        Expression {
            tables: self,
            id,
            record: &self.data.expressions[id.0 as usize],
        }
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "callers pass ids from records whose validation checks every list id against \
                  this table"
    )]
    #[must_use]
    pub fn list(self, id: LocationListId) -> LocationList<'a> {
        debug_assert!(
            (id.0 as usize) < self.data.lists.len(),
            "list {} is not one of {}",
            id.0,
            self.data.lists.len()
        );
        let (first, count) = self.data.lists[id.0 as usize];
        let start = first as usize;
        LocationList {
            tables: self,
            entries: self
                .data
                .entries
                .get(start..start + count as usize)
                .unwrap_or_default(),
        }
    }

    #[must_use]
    pub fn unit_offset(self, unit: u32) -> Option<u64> {
        self.data.units.get(unit as usize)?.offset
    }

    #[must_use]
    pub fn unit_language(self, unit: u32) -> Option<gimli::DwLang> {
        self.data
            .units
            .get(unit as usize)?
            .language
            .map(gimli::DwLang)
    }

    #[must_use]
    pub fn base_type(self, unit: u32, offset: u64) -> Option<ValueType> {
        let record = self.data.units.get(unit as usize)?;
        let start = record.base_types_first as usize;
        let types = self
            .data
            .base_types
            .get(start..start + record.base_types_count as usize)
            .unwrap_or_default();
        let found = types
            .binary_search_by_key(&offset, |record| record.offset)
            .ok()?;
        let code = usize::from(types.get(found)?.value_type);
        VALUE_TYPES.get(code.checked_sub(1)?).copied()
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Expression<'a> {
    tables: LocationTables<'a>,
    id: ExpressionId,
    record: &'a ExpressionEntry,
}

impl<'a> Expression<'a> {
    #[must_use]
    pub const fn id(self) -> ExpressionId {
        self.id
    }

    #[must_use]
    pub fn bytes(self) -> &'a [u8] {
        let start = self.record.bytes_start as usize;
        self.tables
            .data
            .bytes
            .get(start..start + self.record.bytes_len as usize)
            .unwrap_or_default()
    }

    #[must_use]
    pub const fn unit(self) -> u32 {
        self.record.unit
    }

    #[must_use]
    pub fn unit_offset(self) -> Option<u64> {
        self.tables.unit_offset(self.unit())
    }

    #[must_use]
    pub fn base_type(self, offset: u64) -> Option<ValueType> {
        self.tables.base_type(self.unit(), offset)
    }

    #[must_use]
    pub const fn encoding(self) -> gimli::Encoding {
        gimli::Encoding {
            format: if self.record.dwarf64 {
                gimli::Format::Dwarf64
            } else {
                gimli::Format::Dwarf32
            },
            version: self.record.version,
            address_size: self.record.address_size,
        }
    }

    fn address_records(self) -> &'a [(u64, u64)] {
        let start = self.record.addresses_first as usize;
        self.tables
            .data
            .addresses
            .get(start..start + self.record.addresses_count as usize)
            .unwrap_or_default()
    }

    fn procedure_records(self) -> &'a [ProcedureEntry] {
        let start = self.record.procedures_first as usize;
        self.tables
            .data
            .procedures
            .get(start..start + self.record.procedures_count as usize)
            .unwrap_or_default()
    }

    pub fn addresses(self) -> impl Iterator<Item = (u64, u64)> + 'a {
        self.address_records().iter().copied()
    }

    pub fn procedures(self) -> impl Iterator<Item = (u64, Option<LocationListId>)> + 'a {
        self.procedure_records()
            .iter()
            .map(|record| (record.offset, record.list.map(LocationListId)))
    }

    #[must_use]
    pub fn indexed_address(self, index: u64) -> Option<u64> {
        let records = self.address_records();
        let found = records.binary_search_by_key(&index, |&(key, _)| key).ok()?;
        Some(records.get(found)?.1)
    }

    #[must_use]
    pub fn procedure(self, offset: u64) -> Option<Procedure<'a>> {
        let records = self.procedure_records();
        let found = records
            .binary_search_by_key(&offset, |record| record.offset)
            .ok()?;
        Some(
            records
                .get(found)?
                .list
                .map_or(Procedure::Unlocated, |list| {
                    Procedure::Located(self.tables.list(LocationListId(list)))
                }),
        )
    }
}

#[derive(Debug, Clone, Copy)]
pub enum Procedure<'a> {
    Located(LocationList<'a>),

    Unlocated,
}

impl<'a> Procedure<'a> {
    #[must_use]
    pub const fn locations(self) -> Option<LocationList<'a>> {
        match self {
            Self::Located(list) => Some(list),
            Self::Unlocated => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct LocationList<'a> {
    tables: LocationTables<'a>,
    entries: &'a [LocationEntry],
}

impl<'a> LocationList<'a> {
    #[must_use]
    pub fn entries(
        self,
    ) -> impl ExactSizeIterator<Item = (Option<AddressRange<ImageAddress>>, Expression<'a>)> + 'a
    {
        self.entries.iter().map(move |entry| {
            let range = (!entry.is_default).then(|| AddressRange {
                start: ImageAddress::new(entry.start),
                end: ImageAddress::new(entry.end),
            });
            (
                range,
                self.tables.expression(ExpressionId(entry.expression)),
            )
        })
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.entries.is_empty()
    }
}

pub(super) fn counts(image: &Image) -> Result<(usize, usize), String> {
    Ok(image
        .access_rkyv::<LocationsBlob>(TableKind::Locations)?
        .map_or((0, 0), |blob| (blob.expressions.len(), blob.lists.len())))
}

pub(super) fn validate(image: &Image) -> Result<(), String> {
    let Some(blob) = image.access_rkyv::<LocationsBlob>(TableKind::Locations)? else {
        return Ok(());
    };

    if !blob.units.iter().all(|unit| {
        let first = unit.base_types_first.to_native();
        let count = unit.base_types_count.to_native();
        slice_bounds(first, count, blob.base_types.len()) && {
            let start = first as usize;
            let types = blob
                .base_types
                .get(start..start + count as usize)
                .unwrap_or_default();
            types
                .iter()
                .all(|record| (1..=VALUE_TYPES.len()).contains(&usize::from(record.value_type)))
                && types.is_sorted_by(|earlier, later| {
                    earlier.offset.to_native() < later.offset.to_native()
                })
        }
    }) {
        return Err("an evaluation unit is malformed".into());
    }

    if !blob
        .lists
        .iter()
        .all(|list| slice_bounds(list.0.to_native(), list.1.to_native(), blob.entries.len()))
        || !blob.entries.iter().all(|entry| {
            (entry.expression.to_native() as usize) < blob.expressions.len()
                && if entry.is_default {
                    entry.start.to_native() == 0 && entry.end.to_native() == 0
                } else {
                    entry.start.to_native() < entry.end.to_native()
                }
        })
    {
        return Err("a location list is malformed".into());
    }

    if !blob.expressions.iter().all(|record| {
        let addresses_first = record.addresses_first.to_native();
        let addresses_count = record.addresses_count.to_native();
        let procedures_first = record.procedures_first.to_native();
        let procedures_count = record.procedures_count.to_native();
        (record.unit.to_native() as usize) < blob.units.len()
            && (2..=5).contains(&record.version.to_native())
            && matches!(record.address_size, 1 | 2 | 4 | 8)
            && slice_bounds(
                record.bytes_start.to_native(),
                record.bytes_len.to_native(),
                blob.bytes.len(),
            )
            && slice_bounds(addresses_first, addresses_count, blob.addresses.len())
            && slice_bounds(procedures_first, procedures_count, blob.procedures.len())
            && {
                let start = addresses_first as usize;
                blob.addresses
                    .get(start..start + addresses_count as usize)
                    .unwrap_or_default()
                    .is_sorted_by(|earlier, later| earlier.0.to_native() < later.0.to_native())
            }
            && {
                let start = procedures_first as usize;
                let procedures = blob
                    .procedures
                    .get(start..start + procedures_count as usize)
                    .unwrap_or_default();
                procedures.iter().all(|procedure| {
                    procedure
                        .list
                        .as_ref()
                        .is_none_or(|list| (list.to_native() as usize) < blob.lists.len())
                }) && procedures.is_sorted_by(|earlier, later| {
                    earlier.offset.to_native() < later.offset.to_native()
                })
            }
    }) {
        return Err("an expression is malformed".into());
    }

    Ok(())
}
