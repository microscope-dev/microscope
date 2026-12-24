//! Compact DWARF line-program tables and query indexes.
//!
//! Splits hot 12-byte [`LineRow`]s and 8-byte [`RowAddress`]es from rare
//! 64-bit overflow/VLIW fields in [`LineExtra`], alongside prebuilt indexes
//! for address ranges, `(file, line)` statements, and prologue/epilogue marks.

use std::path::PathBuf;

use rayon::iter::{
    IndexedParallelIterator as _, IntoParallelIterator as _, IntoParallelRefIterator as _,
    IntoParallelRefMutIterator as _, ParallelIterator as _,
};
use rayon::slice::{ParallelSlice as _, ParallelSliceMut as _};
use zerocopy::little_endian::{U16, U32, U64};
use zerocopy::{FromBytes, FromZeros, Immutable, IntoBytes, KnownLayout, Unaligned};

use super::{NONE, Record, TableKind};
use microscope_core::{
    AddressRange, ColumnNumber, ImageAddress, LineNumber, LineSequenceId, SourceFileId,
    SourceLocation, StatementFlags, StatementRow,
};

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct FileRecord {
    pub path: U32,
}

impl Record for FileRecord {
    const KIND: TableKind = TableKind::Files;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct RowAddress {
    pub address: U64,
}

impl Record for RowAddress {
    const KIND: TableKind = TableKind::LineAddresses;
}

/// Compact 12-byte line-program row paired by index with [`RowAddress`].
///
/// Lines or columns that meet or exceed [`WIDE_LINE`]/[`WIDE_COLUMN`], or rows
/// with a non-zero `operation_index`, `discriminator`, or `isa`, set
/// [`row_flags::EXTRA`] and spill their full values into [`LineExtra`].
#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct LineRow {
    pub file: U32,

    pub line: U32,

    pub column: U16,
    pub flags: u8,
    pub reserved: u8,
}

impl Record for LineRow {
    const KIND: TableKind = TableKind::LineRows;
}

pub const WIDE_LINE: u32 = u32::MAX;

pub const WIDE_COLUMN: u16 = u16::MAX;

pub mod row_flags {
    pub const STATEMENT: u8 = 1 << 0;

    pub const PROLOGUE_END: u8 = 1 << 1;

    pub const EPILOGUE_BEGIN: u8 = 1 << 2;

    pub const END_SEQUENCE: u8 = 1 << 3;

    pub const EXTRA: u8 = 1 << 4;

    pub const ALL: u8 = STATEMENT | PROLOGUE_END | EPILOGUE_BEGIN | END_SEQUENCE | EXTRA;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct LineExtra {
    pub row: U32,
    pub operation_index: U64,
    pub discriminator: U64,
    pub isa: U64,

    pub line: U64,

    pub column: U64,
}

impl Record for LineExtra {
    const KIND: TableKind = TableKind::LineExtras;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct LineSequence {
    pub first: U32,
    pub rows: U32,
}

impl Record for LineSequence {
    const KIND: TableKind = TableKind::LineSequences;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct LineRange {
    pub start: U64,
    pub end: U64,

    pub prefix_max_end: U64,
    pub row: U32,

    pub statement: u8,
}

impl Record for LineRange {
    const KIND: TableKind = TableKind::LineRanges;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct StatementKey {
    pub file: U32,
    pub line: U64,
    pub row: U32,
}

impl Record for StatementKey {
    const KIND: TableKind = TableKind::StatementIndex;
}

#[repr(C)]
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, FromBytes, IntoBytes, KnownLayout, Immutable, Unaligned,
)]
pub struct ControlBoundary {
    pub row: U32,
}

impl Record for ControlBoundary {
    const KIND: TableKind = TableKind::ControlBoundaries;
}

const _: () = assert!(size_of::<LineRow>() == 12);
const _: () = assert!(size_of::<RowAddress>() == 8);
const _: () = assert!(size_of::<LineRange>() == 29);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "a line-program row's flags, as DWARF names them"
)]
pub struct Row {
    pub address: u64,
    pub file: Option<SourceFileId>,

    pub line: u64,

    pub column: u64,
    pub operation_index: u64,
    pub discriminator: u64,
    pub isa: u64,
    pub statement: bool,
    pub prologue_end: bool,
    pub epilogue_begin: bool,
    pub end_sequence: bool,
}

impl Row {
    #[must_use]
    pub fn location(&self) -> Option<SourceLocation> {
        Some(SourceLocation {
            file: self.file?,
            line: LineNumber::new(self.line)?,
            column: ColumnNumber::new(self.column),
        })
    }

    #[must_use]
    pub fn is_public(&self) -> bool {
        !self.end_sequence
            && (self.location().is_some() || self.prologue_end || self.epilogue_begin)
    }
}

#[derive(Debug, Default, Clone)]
pub struct LineTables {
    pub addresses: Vec<RowAddress>,
    pub rows: Vec<LineRow>,
    pub extras: Vec<LineExtra>,
    pub sequences: Vec<LineSequence>,
    pub ranges: Vec<LineRange>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the line tables hold more than {} rows or ranges", super::MAX_ROWS)]
pub struct TooManyRows;

fn index(count: usize) -> Result<u32, TooManyRows> {
    u32::try_from(count)
        .ok()
        .filter(|index| *index != NONE)
        .ok_or(TooManyRows)
}

impl LineTables {
    #[must_use]
    pub fn prologue_ends(&self) -> Vec<ImageAddress> {
        self.rows
            .iter()
            .zip(&self.addresses)
            .filter(|(row, _)| is_public(row) && row.flags & row_flags::PROLOGUE_END != 0)
            .map(|(_, address)| ImageAddress::new(address.address.get()))
            .collect()
    }

    pub fn begin_sequence(&mut self) -> Result<(), TooManyRows> {
        let first = index(self.rows.len())?;
        index(self.sequences.len())?;
        self.sequences.push(LineSequence {
            first: first.into(),
            rows: 0.into(),
        });
        Ok(())
    }

    pub fn push_row(&mut self, row: &Row) -> Result<u32, TooManyRows> {
        let at = index(self.rows.len())?;
        let Some(sequence) = self.sequences.last_mut() else {
            debug_assert!(false, "row {at} was pushed before any sequence began");
            self.begin_sequence()?;
            return self.push_row(row);
        };

        sequence.rows = (sequence.rows.get() + 1).into();
        let line = u32::try_from(row.line)
            .ok()
            .filter(|line| *line != WIDE_LINE);
        let column = u16::try_from(row.column)
            .ok()
            .filter(|column| *column != WIDE_COLUMN);
        let extra = row.operation_index != 0
            || row.discriminator != 0
            || row.isa != 0
            || line.is_none()
            || column.is_none();

        let mut flags = 0;
        for (set, flag) in [
            (row.statement, row_flags::STATEMENT),
            (row.prologue_end, row_flags::PROLOGUE_END),
            (row.epilogue_begin, row_flags::EPILOGUE_BEGIN),
            (row.end_sequence, row_flags::END_SEQUENCE),
            (extra, row_flags::EXTRA),
        ] {
            if set {
                flags |= flag;
            }
        }

        let file = row.file.map_or(NONE, SourceFileId::get);

        self.addresses.push(RowAddress {
            address: row.address.into(),
        });
        self.rows.push(LineRow {
            file: file.into(),
            line: line.unwrap_or(WIDE_LINE).into(),
            column: column.unwrap_or(WIDE_COLUMN).into(),
            flags,
            reserved: 0,
        });

        if extra {
            self.extras.push(LineExtra {
                row: at.into(),
                operation_index: row.operation_index.into(),
                discriminator: row.discriminator.into(),
                isa: row.isa.into(),
                line: row.line.into(),
                column: row.column.into(),
            });
        }

        Ok(at)
    }

    pub fn push_range(
        &mut self,
        range: AddressRange<ImageAddress>,
        row: u32,
        statement: bool,
    ) -> Result<(), TooManyRows> {
        index(self.ranges.len())?;
        self.ranges.push(LineRange {
            start: range.start.get().into(),
            end: range.end.get().into(),
            prefix_max_end: 0.into(),
            row: row.into(),
            statement: u8::from(statement),
        });
        Ok(())
    }

    pub fn append(
        &mut self,
        other: &Self,
        file: impl Fn(SourceFileId) -> SourceFileId,
    ) -> Result<(), TooManyRows> {
        let base = index(self.rows.len())?;
        index(self.rows.len() + other.rows.len())?;
        index(self.ranges.len() + other.ranges.len())?;
        self.addresses.extend_from_slice(&other.addresses);
        self.rows.extend(other.rows.iter().map(|row| {
            LineRow {
                file: if row.file.get() == NONE {
                    NONE
                } else {
                    file(SourceFileId::new(row.file.get())).get()
                }
                .into(),
                ..*row
            }
        }));
        self.extras
            .extend(other.extras.iter().map(|extra| LineExtra {
                row: (extra.row.get() + base).into(),
                ..*extra
            }));
        self.sequences
            .extend(other.sequences.iter().map(|sequence| LineSequence {
                first: (sequence.first.get() + base).into(),
                rows: sequence.rows,
            }));
        self.ranges
            .extend(other.ranges.iter().map(|range| LineRange {
                row: (range.row.get() + base).into(),
                ..*range
            }));
        Ok(())
    }

    pub fn concat(parts: &[(Self, Vec<SourceFileId>)]) -> Result<Self, TooManyRows> {
        let total = |count: fn(&Self) -> usize| parts.iter().map(|(part, _)| count(part)).sum();
        let rows = total(|part| part.rows.len());
        index(rows)?;
        index(total(|part| part.ranges.len()))?;

        let mut tables = Self {
            addresses: zeroed(rows),
            rows: zeroed(rows),
            extras: zeroed(total(|part| part.extras.len())),
            sequences: zeroed(total(|part| part.sequences.len())),
            ranges: zeroed(total(|part| part.ranges.len())),
        };

        let addresses = split(&mut tables.addresses, parts, |part| part.addresses.len());
        let row_parts = split(&mut tables.rows, parts, |part| part.rows.len());
        let extras = split(&mut tables.extras, parts, |part| part.extras.len());
        let sequences = split(&mut tables.sequences, parts, |part| part.sequences.len());
        let ranges = split(&mut tables.ranges, parts, |part| part.ranges.len());
        let bases = parts.iter().scan(0, |base, (part, _)| {
            let first = *base;
            *base += part.rows.len();
            Some(first)
        });

        parts
            .par_iter()
            .zip(addresses)
            .zip(row_parts)
            .zip(extras)
            .zip(sequences)
            .zip(ranges)
            .zip(bases.collect::<Vec<_>>())
            .for_each(
                |(((((((part, ids), addresses), rows), extras), sequences), ranges), base)| {
                    #[expect(clippy::cast_possible_truncation, reason = "checked by index above")]
                    let base = base as u32;
                    addresses.copy_from_slice(&part.addresses);
                    #[expect(
                        clippy::indexing_slicing,
                        reason = "a part's rows name only its own files, which `ids` maps one to one"
                    )]
                    for (row, from) in rows.iter_mut().zip(&part.rows) {
                        let file = from.file.get();
                        *row = LineRow {
                            file: if file == NONE {
                                NONE
                            } else {
                                ids[file as usize].get()
                            }
                            .into(),
                            ..*from
                        };
                    }

                    for (extra, from) in extras.iter_mut().zip(&part.extras) {
                        *extra = LineExtra {
                            row: (from.row.get() + base).into(),
                            ..*from
                        };
                    }

                    for (sequence, from) in sequences.iter_mut().zip(&part.sequences) {
                        *sequence = LineSequence {
                            first: (from.first.get() + base).into(),
                            rows: from.rows,
                        };
                    }

                    for (range, from) in ranges.iter_mut().zip(&part.ranges) {
                        *range = LineRange {
                            row: (from.row.get() + base).into(),
                            ..*from
                        };
                    }
                },
            );

        Ok(tables)
    }

    /// Trims line ranges that run past a subsequent function start.
    ///
    /// DWARF line sequences can extend through inter-function padding or into
    /// an adjacent function; clipping prevents attributing that code to the
    /// preceding function's last line.
    pub fn clip_at(&mut self, function_starts: &[ImageAddress]) {
        debug_assert!(
            function_starts.is_sorted_by(|earlier, later| earlier < later),
            "the {} function starts that clip line ranges are not in strict order",
            function_starts.len()
        );
        if self.ranges.is_empty() || function_starts.is_empty() {
            return;
        }
        self.ranges.par_iter_mut().for_each(|range| {
            let start = ImageAddress::new(range.start.get());
            let end = ImageAddress::new(range.end.get());
            let after = function_starts.partition_point(|function| *function <= start);
            if let Some(&function) = function_starts.get(after)
                && function < end
            {
                range.end = function.get().into();
            }
        });
    }

    #[must_use]
    pub fn row(&self, index: usize) -> Row {
        decode_row(&self.addresses, &self.rows, &self.extras, index)
    }

    /// The locations of the rows after `row` at its address, in order.
    pub fn later_locations(&self, row: usize) -> impl Iterator<Item = SourceLocation> + '_ {
        let at = self.row(row).address;
        later_locations(&self.addresses, &self.rows, &self.extras, Some((row, at)))
    }

    #[cfg(test)]
    #[must_use]
    pub fn statement_rows(&self) -> Vec<StatementRow> {
        statement_rows(&self.addresses, &self.rows, &self.extras, &self.sequences).collect()
    }

    #[must_use]
    pub fn statements_by_address(&self) -> StatementsByAddress<'_> {
        let mut keyed = self
            .sequences
            .par_iter()
            .enumerate()
            .flat_map_iter(|(sequence, run)| {
                #[expect(
                    clippy::cast_possible_truncation,
                    reason = "`begin_sequence` keeps the sequences' count within u32"
                )]
                let sequence = sequence as u32;
                let first = run.first.get();
                (first..first + run.rows.get()).filter_map(move |index| {
                    let address = self.addresses.get(index as usize)?;
                    self.rows
                        .get(index as usize)
                        .is_some_and(is_public)
                        .then_some((address.address.get(), index, sequence))
                })
            })
            .collect::<Vec<_>>();

        keyed.par_sort_by_key(|&(address, ..)| address);
        let order = keyed
            .into_par_iter()
            .map(|(_, index, sequence)| (index, sequence))
            .collect::<Vec<_>>();
        let mut reach = 0;
        let reaches = order
            .iter()
            .map(|(_, sequence)| {
                reach = reach.max(self.sequence_end(*sequence));
                reach
            })
            .collect();
        StatementsByAddress {
            tables: self,
            order,
            reaches,
        }
    }

    fn sequence_end(&self, sequence: u32) -> u64 {
        let run = self.sequences.get(sequence as usize);
        debug_assert!(
            run.is_some(),
            "sequence {sequence} is not one of {}",
            self.sequences.len()
        );
        let Some(run) = run else {
            return 0;
        };

        let last = (run.first.get() + run.rows.get()).checked_sub(1);
        last.and_then(|last| {
            let last = last as usize;
            Some((self.rows.get(last)?, self.addresses.get(last)?))
        })
        .filter(|(row, _)| row.flags & row_flags::END_SEQUENCE != 0)
        .map_or(u64::MAX, |(_, address)| address.address.get())
    }

    #[cfg(test)]
    #[must_use]
    pub fn line_entries(&self) -> Vec<crate::model::LineEntry> {
        self.ranges
            .iter()
            .map(|range| {
                line_entry(&self.addresses, &self.rows, &self.extras, range)
                    .expect("every range has a location")
            })
            .collect()
    }
}

/// Address-sorted index of public line rows for range and point queries.
///
/// `reaches[i]` stores the running maximum `sequence_end` across `order[..=i]`,
/// letting [`Self::line_at`] stop scanning backward once no earlier sequence
/// can still cover the queried address.
#[derive(Debug)]
pub struct StatementsByAddress<'a> {
    tables: &'a LineTables,

    order: Vec<(u32, u32)>,

    reaches: Vec<u64>,
}

impl StatementsByAddress<'_> {
    #[expect(
        clippy::indexing_slicing,
        reason = "`statements_by_address` keeps in `order` only rows that `addresses` holds"
    )]
    fn address(&self, (index, _): (u32, u32)) -> ImageAddress {
        ImageAddress::new(self.tables.addresses[index as usize].address.get())
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "`statements_by_address` pairs each row of `order` with the index of the \
                  sequence it enumerated the row from"
    )]
    fn row(&self, (index, sequence): (u32, u32)) -> StatementRow {
        let tables = self.tables;
        let row = decode_row(
            &tables.addresses,
            &tables.rows,
            &tables.extras,
            index as usize,
        );
        let ordinal = index - tables.sequences[sequence as usize].first.get();
        statement_row(&row, sequence, ordinal)
    }

    #[must_use]
    pub fn line_at(&self, address: ImageAddress) -> Option<microscope_core::LineNumber> {
        let end = self
            .order
            .partition_point(|at| self.address(*at) <= address);
        let before = self.order.get(..end).unwrap_or_default();
        for (&at, &reach) in before.iter().zip(&self.reaches).rev() {
            if reach <= address.get() {
                return None;
            }

            let (_, sequence) = at;
            if address.get() < self.tables.sequence_end(sequence) {
                return self.row(at).location.map(|location| location.line);
            }
        }

        None
    }

    #[must_use]
    pub fn within(
        &self,
        range: AddressRange<ImageAddress>,
    ) -> impl DoubleEndedIterator<Item = StatementRow> + '_ {
        let start = self
            .order
            .partition_point(|at| self.address(*at) < range.start);
        let end = self
            .order
            .partition_point(|at| self.address(*at) < range.end);
        self.order
            .get(start..end.max(start))
            .unwrap_or_default()
            .iter()
            .map(|at| self.row(*at))
    }
}

pub(super) const fn is_located(row: &LineRow) -> bool {
    row.file.get() != NONE && row.line.get() != 0
}

pub(super) const fn is_public(row: &LineRow) -> bool {
    row.flags & row_flags::END_SEQUENCE == 0
        && (is_located(row)
            || row.flags & (row_flags::PROLOGUE_END | row_flags::EPILOGUE_BEGIN) != 0)
}

pub(super) fn row_line(rows: &[LineRow], extras: &[LineExtra], index: usize) -> Option<u64> {
    let row = rows.get(index)?;
    if row.line.get() != WIDE_LINE || row.flags & row_flags::EXTRA == 0 {
        return Some(u64::from(row.line.get()));
    }

    let extra = extras
        .binary_search_by_key(&index, |extra| extra.row.get() as usize)
        .ok()
        .and_then(|found| extras.get(found));
    Some(extra.map_or_else(|| u64::from(WIDE_LINE), |extra| extra.line.get()))
}

fn later_locations<'a>(
    addresses: &'a [RowAddress],
    rows: &'a [LineRow],
    extras: &'a [LineExtra],
    after: Option<(usize, u64)>,
) -> impl Iterator<Item = SourceLocation> + 'a {
    let first = after.map_or(rows.len(), |(row, _)| row + 1);
    let start = after.map(|(_, at)| at);
    (first..rows.len())
        .map(move |index| decode_row(addresses, rows, extras, index))
        .take_while(move |row| Some(row.address) == start && !row.end_sequence)
        .filter_map(|row| row.location())
}

#[expect(
    clippy::indexing_slicing,
    reason = "callers pass rows the builder made or validation checked: validation checks \
              every index's, range's, and sequence's rows, and that rows and addresses are \
              equal in number"
)]
pub(super) fn decode_row(
    addresses: &[RowAddress],
    rows: &[LineRow],
    extras: &[LineExtra],
    index: usize,
) -> Row {
    debug_assert!(
        index < rows.len() && index < addresses.len(),
        "row {index} is outside tables of {} rows and {} addresses",
        rows.len(),
        addresses.len()
    );
    let row = &rows[index];
    let flags = row.flags;
    let extra = (flags & row_flags::EXTRA != 0)
        .then(|| {
            let found = extras.binary_search_by_key(&index, |extra| extra.row.get() as usize);

            debug_assert!(found.is_ok(), "row {index} is flagged, but has no extra");
            found.ok().and_then(|found| extras.get(found))
        })
        .flatten();
    let line = match (row.line.get(), extra) {
        (WIDE_LINE, Some(extra)) => extra.line.get(),
        (line, _) => u64::from(line),
    };

    let column = match (row.column.get(), extra) {
        (WIDE_COLUMN, Some(extra)) => extra.column.get(),
        (column, _) => u64::from(column),
    };

    Row {
        address: addresses[index].address.get(),
        file: (row.file.get() != NONE).then(|| SourceFileId::new(row.file.get())),
        line,
        column,
        operation_index: extra.map_or(0, |extra| extra.operation_index.get()),
        discriminator: extra.map_or(0, |extra| extra.discriminator.get()),
        isa: extra.map_or(0, |extra| extra.isa.get()),
        statement: flags & row_flags::STATEMENT != 0,
        prologue_end: flags & row_flags::PROLOGUE_END != 0,
        epilogue_begin: flags & row_flags::EPILOGUE_BEGIN != 0,
        end_sequence: flags & row_flags::END_SEQUENCE != 0,
    }
}

pub(super) fn statement_row(row: &Row, sequence: u32, ordinal: u32) -> StatementRow {
    StatementRow {
        address: ImageAddress::new(row.address),
        operation_index: row.operation_index,
        location: row.location(),
        discriminator: row.discriminator,
        flags: StatementFlags::empty()
            .with_statement(row.statement)
            .with_prologue_end(row.prologue_end)
            .with_epilogue_begin(row.epilogue_begin),
        isa: row.isa,
        sequence: LineSequenceId::new(sequence),
        ordinal,
    }
}

pub(super) fn statement_rows<'a>(
    addresses: &'a [RowAddress],
    rows: &'a [LineRow],
    extras: &'a [LineExtra],
    sequences: &'a [LineSequence],
) -> impl Iterator<Item = StatementRow> + 'a {
    sequences
        .iter()
        .zip(0u32..)
        .flat_map(move |(run, sequence)| {
            let first = run.first.get();
            (first..first + run.rows.get()).filter_map(move |index| {
                let row = decode_row(addresses, rows, extras, index as usize);
                row.is_public()
                    .then(|| statement_row(&row, sequence, index - first))
            })
        })
}

pub(super) fn line_entry(
    addresses: &[RowAddress],
    rows: &[LineRow],
    extras: &[LineExtra],
    range: &LineRange,
) -> Option<crate::model::LineEntry> {
    let location = decode_row(addresses, rows, extras, range.row.get() as usize).location();
    debug_assert!(
        location.is_some(),
        "validation checked line range row {} has a location",
        range.row.get()
    );
    Some(crate::model::LineEntry {
        range: AddressRange {
            start: ImageAddress::new(range.start.get()),
            end: ImageAddress::new(range.end.get()),
        },
        location: location?,
        statement: range.statement != 0,
    })
}

pub(super) struct LineIndexes {
    pub ranges: Vec<LineRange>,
    pub statements: Vec<StatementKey>,
    pub boundaries: Vec<ControlBoundary>,
}

fn zeroed<T: FromZeros + Copy>(length: usize) -> Vec<T> {
    T::new_vec_zeroed(length).unwrap_or_else(|_| vec![T::new_zeroed(); length])
}

fn split<'a, T>(
    mut all: &'a mut [T],
    parts: &[(LineTables, Vec<SourceFileId>)],
    length: impl Fn(&LineTables) -> usize,
) -> Vec<&'a mut [T]> {
    parts
        .iter()
        .map(|(part, _)| {
            let length = length(part).min(all.len());
            let (part, rest) = std::mem::take(&mut all).split_at_mut(length);
            all = rest;
            part
        })
        .collect()
}

fn fill_prefix_max_ends(ranges: &mut [LineRange]) {
    const CHUNK: usize = 1 << 16;
    let chunk_ends = ranges
        .par_chunks(CHUNK)
        .map(|chunk| chunk.iter().map(|range| range.end.get()).max().unwrap_or(0))
        .collect::<Vec<_>>();
    let before = chunk_ends
        .iter()
        .scan(0, |most, end| {
            let before = *most;
            *most = before.max(*end);
            Some(before)
        })
        .collect::<Vec<_>>();

    ranges
        .par_chunks_mut(CHUNK)
        .zip(before)
        .for_each(|(chunk, mut prefix_max_end)| {
            for range in chunk {
                prefix_max_end = prefix_max_end.max(range.end.get());
                range.prefix_max_end = prefix_max_end.into();
            }
        });
}

pub(super) fn build_indexes(tables: &LineTables) -> LineIndexes {
    let mut ranges = tables.ranges.par_iter().copied().collect::<Vec<_>>();
    ranges.par_sort_unstable_by_key(|range| (range.start.get(), range.end.get(), range.row.get()));
    fill_prefix_max_ends(&mut ranges);

    let rows = || {
        (0..tables.rows.len()).into_par_iter().filter_map(|at| {
            let row = tables.row(at);
            #[expect(
                clippy::cast_possible_truncation,
                reason = "the rows are indexed by u32"
            )]
            row.is_public().then_some((at as u32, row))
        })
    };
    let mut statements = rows()
        .filter_map(|(at, row)| {
            let location = row.location().filter(|_| row.statement)?;
            Some(StatementKey {
                file: location.file.get().into(),
                line: location.line.get().into(),
                row: at.into(),
            })
        })
        .collect::<Vec<_>>();
    let mut boundaries = rows()
        .filter(|(_, row)| row.prologue_end || row.epilogue_begin)
        .map(|(at, _)| ControlBoundary { row: at.into() })
        .collect::<Vec<_>>();

    statements.par_sort_unstable_by_key(|key| (key.file.get(), key.line.get(), key.row.get()));
    boundaries.par_sort_unstable_by_key(|boundary| {
        (
            tables
                .addresses
                .get(boundary.row.get() as usize)
                .map(|address| address.address.get()),
            boundary.row.get(),
        )
    });
    LineIndexes {
        ranges,
        statements,
        boundaries,
    }
}

#[derive(Debug, Default, Clone)]
pub struct Files {
    paths: Vec<PathBuf>,
    ids: foldhash::HashMap<PathBuf, SourceFileId>,
}

impl Files {
    pub fn intern(&mut self, path: PathBuf) -> SourceFileId {
        if let Some(&id) = self.ids.get(&path) {
            return id;
        }

        let id = SourceFileId::new(u32::try_from(self.paths.len()).unwrap_or(u32::MAX));
        self.paths.push(path.clone());
        self.ids.insert(path, id);
        debug_assert_eq!(
            self.ids.len(),
            self.paths.len(),
            "every interned path has one file id"
        );
        id
    }

    pub fn truncate(&mut self, len: usize) {
        for path in self.paths.drain(len.min(self.paths.len())..) {
            self.ids.remove(&path);
        }

        debug_assert_eq!(
            self.ids.len(),
            self.paths.len(),
            "every kept path has one file id"
        );
    }

    pub fn intern_suffix(&mut self, path: PathBuf) -> SourceFileId {
        if path.is_relative() {
            let mut matches = self
                .paths
                .iter()
                .zip(0u32..)
                .filter(|(candidate, _)| candidate.is_absolute() && candidate.ends_with(&path));
            if let Some((_, index)) = matches.next()
                && matches.next().is_none()
            {
                return SourceFileId::new(index);
            }
        }

        self.intern(path)
    }

    #[must_use]
    pub fn paths(&self) -> &[PathBuf] {
        &self.paths
    }
}

#[cfg(test)]
pub fn from_statement_rows(statements: &[StatementRow]) -> LineTables {
    let mut tables = LineTables::default();
    let mut current = None;
    let mut next = 0;

    for statement in statements {
        if current != Some(statement.sequence) {
            tables.begin_sequence().expect("few rows");
            current = Some(statement.sequence);
            next = 0;
        }

        while next < statement.ordinal {
            tables
                .push_row(&Row {
                    address: statement.address.get(),
                    ..Row::default()
                })
                .expect("few rows");
            next += 1;
        }

        let location = statement.location.as_ref();
        tables
            .push_row(&Row {
                address: statement.address.get(),
                file: location.map(|location| location.file),
                line: location.map_or(0, |location| location.line.get()),
                column: location
                    .and_then(|location| location.column)
                    .map_or(0, ColumnNumber::get),
                operation_index: statement.operation_index,
                discriminator: statement.discriminator,
                isa: statement.isa,
                statement: statement.flags.is_statement(),
                prologue_end: statement.flags.prologue_end(),
                epilogue_begin: statement.flags.epilogue_begin(),
                end_sequence: false,
            })
            .expect("few rows");
        next += 1;
    }

    tables
}

impl LineTables {
    pub fn add_to<'a>(&'a self, builder: &mut super::Builder<'a>) {
        let indexes = build_indexes(self);
        builder
            .table(&self.addresses)
            .table(&self.rows)
            .table(&self.extras)
            .table(&self.sequences)
            .owned_table(indexes.ranges)
            .owned_table(indexes.statements)
            .owned_table(indexes.boundaries);
    }
}

impl Files {
    pub fn add_to(
        &self,
        builder: &mut super::Builder<'_>,
        paths: &mut super::PathsBuilder,
    ) -> Option<()> {
        let records = self
            .paths
            .iter()
            .map(|path| {
                Some(FileRecord {
                    path: paths.intern(path)?.0.into(),
                })
            })
            .collect::<Option<Vec<_>>>()?;

        builder.owned_table(records);
        Some(())
    }
}

#[derive(Clone, Copy)]
pub struct LineView<'a> {
    addresses: &'a [RowAddress],
    rows: &'a [LineRow],
    extras: &'a [LineExtra],
    sequences: &'a [LineSequence],
    ranges: &'a [LineRange],
    statements: &'a [StatementKey],
    boundaries: &'a [ControlBoundary],
}

impl<'a> LineView<'a> {
    #[must_use]
    pub fn new(image: &'a super::Image) -> Self {
        Self {
            addresses: image.table(),
            rows: image.table(),
            extras: image.table(),
            sequences: image.table(),
            ranges: image.table(),
            statements: image.table(),
            boundaries: image.table(),
        }
    }

    #[must_use]
    pub fn row(self, index: usize) -> Row {
        decode_row(self.addresses, self.rows, self.extras, index)
    }

    fn statement_row(self, at: u32) -> Option<StatementRow> {
        let sequence = self
            .sequences
            .partition_point(|sequence| sequence.first.get() <= at)
            .checked_sub(1);
        let first = sequence.and_then(|sequence| self.sequences.get(sequence));
        debug_assert!(
            first.is_some(),
            "validation checked the sequences cover row {at} from row 0"
        );

        let ordinal = at - first?.first.get();
        let sequence = u32::try_from(sequence?);
        debug_assert!(
            sequence.is_ok(),
            "validation bounds the sequences below u32"
        );

        Some(statement_row(
            &self.row(at as usize),
            sequence.unwrap_or(NONE),
            ordinal,
        ))
    }

    pub fn statement_rows(self) -> impl Iterator<Item = StatementRow> + 'a {
        statement_rows(self.addresses, self.rows, self.extras, self.sequences)
    }

    fn entries_in_order(
        self,
        mut indexes: Vec<usize>,
    ) -> impl Iterator<Item = crate::model::LineEntry> + 'a {
        indexes.sort_unstable_by_key(|index| self.ranges.get(*index).map(|range| range.row.get()));
        indexes.into_iter().filter_map(move |index| {
            line_entry(
                self.addresses,
                self.rows,
                self.extras,
                self.ranges.get(index)?,
            )
        })
    }

    pub fn line_entries(self) -> impl Iterator<Item = crate::model::LineEntry> + 'a {
        self.entries_in_order((0..self.ranges.len()).collect())
    }

    #[must_use]
    pub fn line_entry_containing(self, address: ImageAddress) -> Option<crate::model::LineEntry> {
        self.range_containing(address)
            .and_then(|range| line_entry(self.addresses, self.rows, self.extras, range))
    }

    /// The locations of the rows at the start of the entry containing
    /// `address` that come after the row the entry shows, in order. Those rows
    /// share its address but are not statements.
    pub fn later_locations_at(
        self,
        address: ImageAddress,
    ) -> impl Iterator<Item = SourceLocation> + 'a {
        let range = self.range_containing(address);
        let after = range.map(|range| (range.row.get() as usize, range.start.get()));
        later_locations(self.addresses, self.rows, self.extras, after)
    }

    fn range_containing(self, address: ImageAddress) -> Option<&'a LineRange> {
        let address = address.get();
        let mut index = self
            .ranges
            .partition_point(|range| range.start.get() <= address);
        let mut first = None::<&LineRange>;
        while index > 0 {
            index -= 1;
            let Some(range) = self.ranges.get(index) else {
                break;
            };

            if range.prefix_max_end.get() <= address {
                break;
            }

            if address < range.end.get()
                && first.is_none_or(|first| range.row.get() < first.row.get())
            {
                first = Some(range);
            }
        }

        first
    }

    pub fn line_entries_starting_in(
        self,
        within: impl IntoIterator<Item = AddressRange<ImageAddress>>,
    ) -> impl Iterator<Item = crate::model::LineEntry> + 'a {
        let mut indexes = Vec::new();
        for range in within {
            let first = self
                .ranges
                .partition_point(|entry| entry.start.get() < range.start.get());
            let end = self
                .ranges
                .partition_point(|entry| entry.start.get() < range.end.get());
            indexes.extend(first..end.max(first));
        }

        indexes.sort_unstable();
        indexes.dedup();
        self.entries_in_order(indexes)
    }

    pub fn control_boundaries_at(
        self,
        address: ImageAddress,
    ) -> impl Iterator<Item = StatementRow> + 'a {
        let address = address.get();
        let at = |boundary: &ControlBoundary| {
            self.addresses
                .get(boundary.row.get() as usize)
                .map(|row| row.address.get())
        };
        let first = self
            .boundaries
            .partition_point(|boundary| at(boundary) < Some(address));
        self.boundaries
            .get(first..)
            .unwrap_or_default()
            .iter()
            .take_while(move |boundary| at(boundary) == Some(address))
            .filter_map(move |boundary| self.statement_row(boundary.row.get()))
    }

    #[must_use]
    pub fn statements(
        self,
        file: SourceFileId,
        lines: std::ops::RangeInclusive<u64>,
    ) -> &'a [StatementKey] {
        let key = |line| (file.get(), line);
        let order = |entry: &StatementKey| (entry.file.get(), entry.line.get());
        let start = self
            .statements
            .partition_point(|entry| order(entry) < key(*lines.start()));
        let end = self
            .statements
            .partition_point(|entry| order(entry) <= key(*lines.end()));
        self.statements
            .get(start..end.max(start))
            .unwrap_or_default()
    }

    #[expect(
        clippy::indexing_slicing,
        reason = "callers pass the rows of statement keys and boundaries, which validation \
                  checks name rows, and rows and addresses are equal in number"
    )]
    #[must_use]
    pub const fn address(self, index: u32) -> ImageAddress {
        ImageAddress::new(self.addresses[index as usize].address.get())
    }
}

#[cfg(test)]
mod tests;
