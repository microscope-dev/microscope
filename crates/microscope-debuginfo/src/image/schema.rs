//! Compile-time byte-layout registry for every [`TableKind`].
//!
//! Every record size and field offset is derived directly from the `#[repr(C)]`
//! record definitions via `size_of` and `std::mem::offset_of!`. [`layout_fingerprint`]
//! hashes this table into the image header so any layout change automatically
//! invalidates cached images.

use std::mem::offset_of;
use std::sync::OnceLock;

use super::format::{self, TableKind};
use super::functions::{
    EntryRecord, FunctionRecord, GenericRecord, InstanceRecord, Member, RangeRecord, StartRecord,
};
use super::index::{Interval, NameEntry};
use super::lines::{
    ControlBoundary, FileRecord, LineExtra, LineRange, LineRow, LineSequence, RowAddress,
    StatementKey,
};
use super::symbols::{GotRecord, SectionRecord, SymbolRecord};
use super::unwind::{FrameSaveRecord, UnwindRecord};

pub(super) type Field = (&'static str, usize, usize);

pub(super) struct TableSchema {
    pub kind: TableKind,
    pub record: &'static str,
    pub size: usize,
    pub fields: &'static [Field],
}

const fn field_size<T, F>(_: fn(&T) -> &F) -> usize {
    size_of::<F>()
}

macro_rules! field_entry {
    ($ty:ty, $field:ident) => {
        (
            stringify!($field),
            offset_of!($ty, $field),
            field_size::<$ty, _>(|record| &record.$field),
        )
    };
    ($ty:ty, $field:ident . $sub:ident) => {
        (
            concat!(stringify!($field), ".", stringify!($sub)),
            offset_of!($ty, $field.$sub),
            field_size::<$ty, _>(|record| &record.$field.$sub),
        )
    };
}

macro_rules! record_schema {
    ($kind:expr, $ty:ident => [$($($part:ident).+),* $(,)?]) => {
        TableSchema {
            kind: $kind,
            record: stringify!($ty),
            size: size_of::<$ty>(),
            fields: const { &[$(field_entry!($ty, $($part).+)),*] },
        }
    };
}

pub(super) const SCHEMA: &[TableSchema] = &[
    bytes(TableKind::Strings),
    record_schema!(TableKind::Files, FileRecord => [path]),
    record_schema!(TableKind::LineAddresses, RowAddress => [address]),
    record_schema!(TableKind::LineRows, LineRow => [file, line, column, flags, reserved]),
    record_schema!(TableKind::LineExtras, LineExtra => [row, operation_index, discriminator, isa, line, column]),
    record_schema!(TableKind::LineSequences, LineSequence => [first, rows]),
    record_schema!(TableKind::LineRanges, LineRange => [start, end, prefix_max_end, row, statement]),
    record_schema!(TableKind::StatementIndex, StatementKey => [file, line, row]),
    record_schema!(TableKind::ControlBoundaries, ControlBoundary => [row]),
    bytes(TableKind::Paths),
    record_schema!(TableKind::Symbols, SymbolRecord => [name, address, end, extent_rank, storage_rank, kind, binding, role, flags]),
    names(TableKind::SymbolNames),
    intervals(TableKind::SymbolExtents),
    intervals(TableKind::SymbolStorage),
    intervals(TableKind::UnsizedData),
    record_schema!(TableKind::Sections, SectionRecord => [name, start, end, flags]),
    intervals(TableKind::SectionRanges),
    record_schema!(TableKind::GotSlots, GotRecord => [address, target, name, kind]),
    record_schema!(TableKind::Functions, FunctionRecord => [name, linkage_name, declaration.file, declaration.line, declaration.column, enclosing, coroutine, generics.first, generics.count, instances.first, instances.count, other_language, language, role, main_subprogram]),
    names(TableKind::FunctionNames),
    record_schema!(TableKind::Generics, GenericRecord => [name, argument]),
    record_schema!(TableKind::FunctionInstances, Member => [value]),
    record_schema!(TableKind::CodeInstances, InstanceRecord => [function, parent, call_site.file, call_site.line, call_site.column, ranges.first, ranges.count, entries.first, entries.count, entry, provenance, inline]),
    record_schema!(TableKind::InstanceRanges, RangeRecord => [start, end]),
    intervals(TableKind::CodeRanges),
    record_schema!(TableKind::RecommendedEntries, EntryRecord => [address, provenance]),
    record_schema!(TableKind::InstructionStarts, StartRecord => [address, evidence]),
    record_schema!(TableKind::Unwind, UnwindRecord => [eh_frame_base, text_base, got_base, eh_frame_error_offset, debug_frame_error_offset, eh_frame_error, debug_frame_error, go_table, go_text, go_func, go_major, go_minor, flags, address_size]),
    bytes(TableKind::EhFrame),
    bytes(TableKind::DebugFrame),
    intervals(TableKind::EhFrameIndex),
    intervals(TableKind::DebugFrameIndex),
    intervals(TableKind::GoCode),
    bytes(TableKind::GoTable),
    record_schema!(TableKind::GoFrameSaves, FrameSaveRecord => [start, end, saved]),
    bytes(TableKind::Facts),
    bytes(TableKind::Packages),
    bytes(TableKind::Types),
    bytes(TableKind::Locations),
    bytes(TableKind::Variables),
    bytes(TableKind::Calls),
    bytes(TableKind::TypeFacts),
    bytes(TableKind::Resumes),
    bytes(TableKind::Declarations),
    bytes(TableKind::EmbeddedViews),
    intervals(TableKind::StubFrames),
    intervals(TableKind::RestoredFrames),
    intervals(TableKind::ProvedFrames),
    intervals(TableKind::ProvedFunctions),
    bytes(TableKind::Extensions),
    bytes(TableKind::CompactUnwind),
];

const fn bytes(kind: TableKind) -> TableSchema {
    TableSchema {
        kind,
        record: "u8",
        size: 1,
        fields: &[],
    }
}

const fn intervals(kind: TableKind) -> TableSchema {
    record_schema!(kind, Interval => [start, end, prefix_max_end, value])
}

const fn names(kind: TableKind) -> TableSchema {
    record_schema!(kind, NameEntry => [hash, name, value])
}

pub(super) fn layout_fingerprint() -> u64 {
    static FINGERPRINT: OnceLock<u64> = OnceLock::new();
    *FINGERPRINT.get_or_init(|| twox_hash::XxHash3_64::oneshot(schema_text().as_bytes()))
}

pub(super) fn schema_text() -> String {
    use std::fmt::Write as _;
    let mut text = format!("format {}\n", format::FORMAT_VERSION);

    for table in SCHEMA {
        let _ = write!(
            text,
            "{} {} {} {}",
            table.kind as u32,
            table.record,
            table.size,
            table.fields.len()
        );
        for (name, offset, size) in table.fields {
            let _ = write!(text, " {name}@{offset}:{size}");
        }

        text.push('\n');
    }

    text
}

pub(super) fn record(kind: TableKind) -> &'static str {
    SCHEMA
        .iter()
        .find(|table| table.kind == kind)
        .map_or("", |table| table.record)
}

pub(super) fn stride(kind: TableKind) -> usize {
    SCHEMA
        .iter()
        .find(|table| table.kind == kind)
        .map_or(0, |table| table.size)
}
