//! Compile-time byte-layout registry for every [`TableKind`].
//!
//! Every record size and field offset is derived directly from the `#[repr(C)]`
//! record definitions via `size_of` and `std::mem::offset_of!`. [`layout_fingerprint`]
//! hashes this table into the image header so any layout change automatically
//! invalidates cached images.

use std::mem::offset_of;
use std::sync::OnceLock;

use super::calls::{CallSiteRecord, CallingFunctionRecord, SiteParameterRecord};
use super::declarations::{NamedConstantRecord, VtableRecord};
use super::extensions::ExtensionEntryRecord;
use super::facts::{FactsRecord, ThreadLocalRecord};
use super::format::{self, TableKind};
use super::functions::{
    EntryRecord, FunctionRecord, GenericRecord, InstanceRecord, Member, RangeRecord, StartRecord,
};
use super::index::{Interval, NameEntry};
use super::lines::{
    ControlBoundary, FileRecord, LineExtra, LineRange, LineRow, LineSequence, RowAddress,
    StatementKey,
};
use super::locations::{
    BaseTypeRecord, EvaluationUnitRecord, ExpressionRecord, IndexedAddressRecord,
    LocationEntryRecord, LocationListRecord, ProcedureRecord,
};
use super::packages::{PackageRecord, PackagedRecord};
use super::resumes::{HeldRecord, ResumePointRecord, ResumeRecord};
use super::symbols::{GotRecord, SectionRecord, SymbolRecord};
use super::type_facts::{ComplexPartRecord, DynamicLayoutRecord, TypeFactRecord};
use super::types::{
    ArgumentRecord, BaseRecord, DimensionRecord, EnumeratorRecord, IdentityRecord, Item,
    MemberRecord, RuntimeDimensionRecord, RuntimeTypeRecord, SelectorRecord, TypeRecord,
    VariantRecord,
};
use super::unwind::{FrameSaveRecord, UnwindRecord};
use super::variables::{
    CaptureRecord, CodeRange, ConstantRecord, DwarfProcedureRecord, FunctionStartRecord,
    GlobalRecord, Keyed, ObjectRecord, ScopeRecord, VariableFunctionRecord,
};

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
    record_schema!(TableKind::Facts, FactsRecord => [embedded_reason, runtime_reason, embedded_table, runtime_table, flags, debug_reason, debug_file, address_start, address_end, dwarf_reason, dwarf, locals_reason]),
    record_schema!(TableKind::ThreadLocals, ThreadLocalRecord => [name, value, reason, place]),
    record_schema!(TableKind::Packages, PackageRecord => [path, name]),
    record_schema!(TableKind::PackagedNames, PackagedRecord => [package, local]),
    names(TableKind::LocalNames),
    record_schema!(TableKind::Types, TypeRecord => [name, text, base_name, identity, target, parts.first, parts.count, bases.first, bases.count, variants.first, variants.count, discriminant, byte_size, value, bit_size, flags, kind, detail]),
    record_schema!(TableKind::TypeMembers, MemberRecord => [name, ty, offset, bit_size, declaration.file, declaration.line, declaration.column, layout, accessibility, flags]),
    record_schema!(TableKind::TypeBases, BaseRecord => [ty, offset, bit_size, layout, accessibility, virtual_base]),
    record_schema!(TableKind::TypeVariants, VariantRecord => [name, selectors.first, selectors.count, members.first, members.count, default]),
    record_schema!(TableKind::TypeSelectors, SelectorRecord => [low.bits, low.signed, high.bits, high.signed, range]),
    record_schema!(TableKind::TypeEnumerators, EnumeratorRecord => [name, value.bits, value.signed]),
    record_schema!(TableKind::TypeDimensions, DimensionRecord => [lower_bound, count]),
    items(TableKind::TypeParameters),
    record_schema!(TableKind::TypeIdentities, IdentityRecord => [path.first, path.count, inline.first, inline.count, base, arguments.first, arguments.count, pack, runtime_type, other_language, language, origin, go_kind, flags]),
    items(TableKind::IdentityStrings),
    record_schema!(TableKind::TypeArguments, ArgumentRecord => [value.bits, value.signed, reference, kind]),
    names(TableKind::TypeNames),
    names(TableKind::TypeBaseNames),
    items(TableKind::TypeClasses),
    names(TableKind::EnumeratorNames),
    record_schema!(TableKind::GoRuntimeTypes, RuntimeTypeRecord => [offset, ty]),
    bytes(TableKind::ExpressionBytes),
    record_schema!(TableKind::Expressions, ExpressionRecord => [bytes, length, unit, addresses.first, addresses.count, procedures.first, procedures.count, version, address_size, dwarf64]),
    record_schema!(TableKind::IndexedAddresses, IndexedAddressRecord => [index, address]),
    record_schema!(TableKind::Procedures, ProcedureRecord => [offset, list]),
    record_schema!(TableKind::LocationLists, LocationListRecord => [entries.first, entries.count]),
    record_schema!(TableKind::LocationEntries, LocationEntryRecord => [start, end, expression, flags]),
    record_schema!(TableKind::EvaluationUnits, EvaluationUnitRecord => [offset, base_types.first, base_types.count, language, flags]),
    record_schema!(TableKind::BaseTypes, BaseTypeRecord => [offset, value_type]),
    record_schema!(TableKind::ScopeRanges, CodeRange => [start, end]),
    record_schema!(TableKind::Scopes, ScopeRecord => [ranges.first, ranges.count, instance, go_instance, lexical_depth, frame_base, frame_base_kind]),
    record_schema!(TableKind::DataObjects, ObjectRecord => [name, declaration.file, declaration.line, declaration.column, scope, ty, escaped, coroutine, value, malformed, debug_info_offset, kind, value_kind, flags]),
    record_schema!(TableKind::Constants, ConstantRecord => [low, high, kind]),
    bytes(TableKind::ConstantBytes),
    record_schema!(TableKind::VariableFunctions, VariableFunctionRecord => [ranges.first, ranges.count, objects.first, objects.count, name, captures.first, captures.count, returned_name, returned_type, other_language, language, returns, flags]),
    items(TableKind::FunctionObjects),
    record_schema!(TableKind::Captures, CaptureRecord => [name, offset, ty, malformed]),
    record_schema!(TableKind::FunctionStarts, FunctionStartRecord => [start, end, prefix_max_end, function]),
    keyed(TableKind::GoEntries),
    keyed(TableKind::ObjectOffsets),
    record_schema!(TableKind::DwarfProcedures, DwarfProcedureRecord => [offset, location, location_kind]),
    record_schema!(TableKind::Globals, GlobalRecord => [object, qualified_name, linkage_name, external]),
    record_schema!(TableKind::CallingFunctions, CallingFunctionRecord => [name, frame_base, tail_calls.first, tail_calls.count, frame_base_kind, flags]),
    items(TableKind::TailCalls),
    record_schema!(TableKind::CallSites, CallSiteRecord => [function, return_address, target, enters, jump_instruction, jump_lookup, parameters.first, parameters.count, malformed, target_kind, flags]),
    record_schema!(TableKind::SiteParameters, SiteParameterRecord => [register, parameter, value, data_value, flags]),
    keyed(TableKind::CallReturns),
    record_schema!(TableKind::DictionaryIndices, TypeFactRecord => [ty, value]),
    record_schema!(TableKind::PassedByValue, TypeFactRecord => [ty, value]),
    record_schema!(TableKind::ComplexParts, ComplexPartRecord => [name, size, ty]),
    record_schema!(TableKind::DynamicLayouts, DynamicLayoutRecord => [aggregate, first, second, expression, kind]),
    record_schema!(TableKind::ResumeRanges, CodeRange => [start, end]),
    record_schema!(TableKind::Resumes, ResumeRecord => [instance, dispatch.first, dispatch.count, points.first, points.count, malformed]),
    record_schema!(TableKind::ResumePoints, ResumePointRecord => [state, address, resumption.first, resumption.count]),
    record_schema!(TableKind::Held, HeldRecord => [offset, state, ranges.first, ranges.count]),
    record_schema!(TableKind::NamedConstants, NamedConstantRecord => [name, value, signed]),
    record_schema!(TableKind::Vtables, VtableRecord => [address, ty]),
    items(TableKind::Producers),
    bytes(TableKind::EmbeddedViews),
    record_schema!(TableKind::RuntimeDimensions, RuntimeDimensionRecord => [lower.value, lower.kind, lower.byte_size, lower.signed, extent.value, extent.kind, extent.byte_size, extent.signed, stride.value, stride.kind, stride.byte_size, stride.signed, ends]),
    intervals(TableKind::StubFrames),
    intervals(TableKind::RestoredFrames),
    intervals(TableKind::ProvedFrames),
    intervals(TableKind::ProvedFunctions),
    record_schema!(TableKind::ExtensionEntries, ExtensionEntryRecord => [tag, offset, length]),
    bytes(TableKind::ExtensionBytes),
    bytes(TableKind::CompactUnwind),
];

const fn keyed(kind: TableKind) -> TableSchema {
    record_schema!(kind, Keyed => [key, value])
}

const fn items(kind: TableKind) -> TableSchema {
    record_schema!(kind, Item => [value])
}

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
