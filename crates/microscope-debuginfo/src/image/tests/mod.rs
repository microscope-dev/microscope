mod snapshot;
mod tables;

use super::calls::{CallSiteRecord, CallingFunctionRecord, SiteParameterRecord};
use super::facts::{FactsRecord, FactsView, ThreadLocalRecord};
use super::format::Header;
use super::functions::{
    EntryRecord, FunctionRecord, FunctionView, GenericRecord, InstanceRecord, Member, RangeRecord,
    StartRecord,
};
use super::index::{Interval, NameEntry};
use super::lines::{
    self, ControlBoundary, FileRecord, LineExtra, LineRange, LineRow, LineSequence, LineTables,
    RowAddress, StatementKey,
};
use super::locations::{
    BaseTypeRecord, EvaluationUnitRecord, ExpressionRecord, IndexedAddressRecord,
    LocationEntryRecord, LocationListRecord, ProcedureRecord,
};
use super::packages::PackageView;
use super::resumes::{HeldRecord, ResumePointRecord, ResumeRecord};
use super::sample::{
    ENCODING, SAMPLE_PACKAGES, TARGET, read_everything, read_locations, reseal, sample,
    sample_address_range, sample_functions, sample_got, sample_instances, sample_locations,
    sample_packaged, sample_rows, sample_sections, sample_sources, sample_symbols,
    sample_thread_locals, sample_types, sample_unwind, seal,
};

use super::symbols::{GotRecord, SectionRecord, SymbolRecord, SymbolView};
use super::type_facts::{ComplexPartRecord, DynamicLayoutRecord, TypeFactRecord};
use super::types::{
    ArgumentRecord, BaseRecord, DimensionRecord, EnumeratorRecord, IdentityRecord, Item,
    MemberRecord, RuntimeDimensionRecord, RuntimeTypeRecord, SelectorRecord, TypeRecord, TypeTable,
    TypeView, VariantRecord,
};

use super::unwind::{FdeMiss, FrameSaveRecord, UnwindRecord, UnwindView};
use super::variables::{
    CaptureRecord, CodeRange, ConstantRecord, DwarfProcedureRecord, FunctionStartRecord,
    GlobalRecord, Keyed, ObjectRecord, ScopeRecord, VariableFunctionRecord,
};

use super::*;
use microscope_core::{
    AddressRange, BreakpointEntry, CodeInstanceId, EntryProvenance, FunctionId, ImageAddress,
    ModuleImageId, SymbolId, TypeId,
};

fn reopen(bytes: &[u8]) -> Result<Image, ImageError> {
    Image::from_bytes(AlignedBytes::copy_of(bytes).unwrap(), Limits::default())
}

#[test]
#[expect(clippy::too_many_lines, reason = "one check for each table")]
fn the_schema_is_the_records_layout() {
    macro_rules! check {
        ($kind:expr, $record:ty, [$($($field:ident).+),*]) => {{
            let table = schema::SCHEMA.iter().find(|table| table.kind == $kind).unwrap();
            assert_eq!(table.record, stringify!($record));
            assert_eq!(table.size, size_of::<$record>(), "{}", table.record);
            let actual: &[(&str, usize)] = &[$((
                concat!($(stringify!($field), "."),+).trim_end_matches('.'),
                std::mem::offset_of!($record, $($field).+),
            )),*];
            assert_eq!(table.fields.len(), actual.len(), "{}", table.record);
            for ((name, offset, size), (field, at)) in table.fields.iter().zip(actual) {
                assert_eq!((name, offset), (field, at), "{}", table.record);
                let next = table.fields.iter().map(|field| field.1).filter(|next| next > offset).min();
                assert_eq!(offset + size, next.unwrap_or(table.size), "{}.{name}", table.record);
            }
        }};
    }

    check!(TableKind::Files, FileRecord, [path]);
    check!(TableKind::LineAddresses, RowAddress, [address]);
    check!(
        TableKind::LineRows,
        LineRow,
        [file, line, column, flags, reserved]
    );
    check!(
        TableKind::LineExtras,
        LineExtra,
        [row, operation_index, discriminator, isa, line, column]
    );
    check!(TableKind::LineSequences, LineSequence, [first, rows]);
    check!(
        TableKind::LineRanges,
        LineRange,
        [start, end, prefix_max_end, row, statement]
    );
    check!(TableKind::StatementIndex, StatementKey, [file, line, row]);
    check!(TableKind::ControlBoundaries, ControlBoundary, [row]);
    check!(
        TableKind::Symbols,
        SymbolRecord,
        [
            name,
            address,
            end,
            extent_rank,
            storage_rank,
            kind,
            binding,
            role,
            flags
        ]
    );
    check!(TableKind::SymbolNames, NameEntry, [hash, name, value]);
    check!(
        TableKind::SymbolExtents,
        Interval,
        [start, end, prefix_max_end, value]
    );
    check!(
        TableKind::Sections,
        SectionRecord,
        [name, start, end, flags]
    );
    check!(
        TableKind::GotSlots,
        GotRecord,
        [address, target, name, kind]
    );
    check!(
        TableKind::Functions,
        FunctionRecord,
        [
            name,
            linkage_name,
            declaration.file,
            declaration.line,
            declaration.column,
            enclosing,
            coroutine,
            generics.first,
            generics.count,
            instances.first,
            instances.count,
            other_language,
            language,
            role,
            main_subprogram
        ]
    );
    check!(TableKind::Generics, GenericRecord, [name, argument]);
    check!(TableKind::FunctionInstances, Member, [value]);
    check!(
        TableKind::CodeInstances,
        InstanceRecord,
        [
            function,
            parent,
            call_site.file,
            call_site.line,
            call_site.column,
            ranges.first,
            ranges.count,
            entries.first,
            entries.count,
            entry,
            provenance,
            inline
        ]
    );
    check!(TableKind::InstanceRanges, RangeRecord, [start, end]);
    check!(
        TableKind::RecommendedEntries,
        EntryRecord,
        [address, provenance]
    );
    check!(
        TableKind::InstructionStarts,
        StartRecord,
        [address, evidence]
    );
    check!(
        TableKind::Unwind,
        UnwindRecord,
        [
            eh_frame_base,
            text_base,
            got_base,
            eh_frame_error_offset,
            debug_frame_error_offset,
            eh_frame_error,
            debug_frame_error,
            go_table,
            go_text,
            go_func,
            go_major,
            go_minor,
            flags,
            address_size
        ]
    );
    check!(
        TableKind::GoFrameSaves,
        FrameSaveRecord,
        [start, end, saved]
    );
    check!(
        TableKind::Facts,
        FactsRecord,
        [
            embedded_reason,
            runtime_reason,
            embedded_table,
            runtime_table,
            flags,
            debug_reason,
            debug_file,
            address_start,
            address_end,
            dwarf_reason,
            dwarf,
            locals_reason
        ]
    );
    check!(
        TableKind::ThreadLocals,
        ThreadLocalRecord,
        [name, value, reason, place]
    );
    check!(
        TableKind::Types,
        TypeRecord,
        [
            name,
            text,
            base_name,
            identity,
            target,
            parts.first,
            parts.count,
            bases.first,
            bases.count,
            variants.first,
            variants.count,
            discriminant,
            byte_size,
            value,
            bit_size,
            flags,
            kind,
            detail
        ]
    );
    check!(
        TableKind::TypeMembers,
        MemberRecord,
        [
            name,
            ty,
            offset,
            bit_size,
            declaration.file,
            declaration.line,
            declaration.column,
            layout,
            accessibility,
            flags
        ]
    );
    check!(
        TableKind::TypeBases,
        BaseRecord,
        [ty, offset, bit_size, layout, accessibility, virtual_base]
    );
    check!(
        TableKind::TypeVariants,
        VariantRecord,
        [
            name,
            selectors.first,
            selectors.count,
            members.first,
            members.count,
            default
        ]
    );
    check!(
        TableKind::TypeSelectors,
        SelectorRecord,
        [low.bits, low.signed, high.bits, high.signed, range]
    );
    check!(
        TableKind::TypeEnumerators,
        EnumeratorRecord,
        [name, value.bits, value.signed]
    );
    check!(
        TableKind::TypeDimensions,
        DimensionRecord,
        [lower_bound, count]
    );
    check!(
        TableKind::RuntimeDimensions,
        RuntimeDimensionRecord,
        [
            lower.value,
            lower.kind,
            lower.byte_size,
            lower.signed,
            extent.value,
            extent.kind,
            extent.byte_size,
            extent.signed,
            stride.value,
            stride.kind,
            stride.byte_size,
            stride.signed,
            ends
        ]
    );
    check!(
        TableKind::TypeIdentities,
        IdentityRecord,
        [
            path.first,
            path.count,
            inline.first,
            inline.count,
            base,
            arguments.first,
            arguments.count,
            pack,
            runtime_type,
            other_language,
            language,
            origin,
            go_kind,
            flags
        ]
    );
    check!(
        TableKind::TypeArguments,
        ArgumentRecord,
        [value.bits, value.signed, reference, kind]
    );
    check!(TableKind::GoRuntimeTypes, RuntimeTypeRecord, [offset, ty]);
    check!(
        TableKind::Expressions,
        ExpressionRecord,
        [
            bytes,
            length,
            unit,
            addresses.first,
            addresses.count,
            procedures.first,
            procedures.count,
            version,
            address_size,
            dwarf64
        ]
    );
    check!(
        TableKind::IndexedAddresses,
        IndexedAddressRecord,
        [index, address]
    );
    check!(TableKind::Procedures, ProcedureRecord, [offset, list]);
    check!(
        TableKind::LocationLists,
        LocationListRecord,
        [entries.first, entries.count]
    );
    check!(
        TableKind::LocationEntries,
        LocationEntryRecord,
        [start, end, expression, flags]
    );
    check!(
        TableKind::EvaluationUnits,
        EvaluationUnitRecord,
        [offset, base_types.first, base_types.count, language, flags]
    );
    check!(TableKind::BaseTypes, BaseTypeRecord, [offset, value_type]);
    check!(TableKind::ScopeRanges, CodeRange, [start, end]);
    check!(
        TableKind::Scopes,
        ScopeRecord,
        [
            ranges.first,
            ranges.count,
            instance,
            go_instance,
            lexical_depth,
            frame_base,
            frame_base_kind
        ]
    );
    check!(
        TableKind::DataObjects,
        ObjectRecord,
        [
            name,
            declaration.file,
            declaration.line,
            declaration.column,
            scope,
            ty,
            escaped,
            coroutine,
            value,
            malformed,
            debug_info_offset,
            kind,
            value_kind,
            flags
        ]
    );
    check!(TableKind::Constants, ConstantRecord, [low, high, kind]);
    check!(
        TableKind::VariableFunctions,
        VariableFunctionRecord,
        [
            ranges.first,
            ranges.count,
            objects.first,
            objects.count,
            name,
            captures.first,
            captures.count,
            returned_name,
            returned_type,
            other_language,
            language,
            returns,
            flags
        ]
    );
    check!(
        TableKind::Captures,
        CaptureRecord,
        [name, offset, ty, malformed]
    );
    check!(
        TableKind::FunctionStarts,
        FunctionStartRecord,
        [start, end, prefix_max_end, function]
    );
    check!(
        TableKind::DwarfProcedures,
        DwarfProcedureRecord,
        [offset, location, location_kind]
    );
    check!(
        TableKind::CallingFunctions,
        CallingFunctionRecord,
        [
            name,
            frame_base,
            tail_calls.first,
            tail_calls.count,
            frame_base_kind,
            flags
        ]
    );
    check!(
        TableKind::CallSites,
        CallSiteRecord,
        [
            function,
            return_address,
            target,
            enters,
            jump_instruction,
            jump_lookup,
            parameters.first,
            parameters.count,
            malformed,
            target_kind,
            flags
        ]
    );
    check!(
        TableKind::SiteParameters,
        SiteParameterRecord,
        [register, parameter, value, data_value, flags]
    );
    for kind in [TableKind::DictionaryIndices, TableKind::PassedByValue] {
        assert_eq!(schema::record(kind), "TypeFactRecord");
        check!(kind, TypeFactRecord, [ty, value]);
    }

    check!(TableKind::ComplexParts, ComplexPartRecord, [name, size, ty]);
    check!(
        TableKind::DynamicLayouts,
        DynamicLayoutRecord,
        [aggregate, first, second, expression, kind]
    );
    check!(TableKind::ResumeRanges, CodeRange, [start, end]);
    check!(
        TableKind::Globals,
        GlobalRecord,
        [object, qualified_name, linkage_name, external]
    );
    check!(
        TableKind::Resumes,
        ResumeRecord,
        [
            instance,
            dispatch.first,
            dispatch.count,
            points.first,
            points.count,
            malformed
        ]
    );
    check!(
        TableKind::ResumePoints,
        ResumePointRecord,
        [state, address, resumption.first, resumption.count]
    );
    check!(
        TableKind::Held,
        HeldRecord,
        [offset, state, ranges.first, ranges.count]
    );
    for kind in [
        TableKind::GoEntries,
        TableKind::ObjectOffsets,
        TableKind::CallReturns,
    ] {
        assert_eq!(schema::record(kind), "Keyed");
        check!(kind, Keyed, [key, value]);
    }

    for kind in [
        TableKind::TypeParameters,
        TableKind::IdentityStrings,
        TableKind::TypeClasses,
        TableKind::FunctionObjects,
        TableKind::TailCalls,
    ] {
        assert_eq!(schema::record(kind), "Item");
        check!(kind, Item, [value]);
    }

    for kind in [
        TableKind::TypeNames,
        TableKind::TypeBaseNames,
        TableKind::EnumeratorNames,
    ] {
        assert_eq!(schema::record(kind), "NameEntry");
    }

    assert_eq!(schema::record(TableKind::FunctionNames), "NameEntry");
    assert_eq!(schema::record(TableKind::CodeRanges), "Interval");
    for kind in [
        TableKind::SymbolStorage,
        TableKind::UnsizedData,
        TableKind::SectionRanges,
        TableKind::EhFrameIndex,
        TableKind::DebugFrameIndex,
        TableKind::GoCode,
        TableKind::StubFrames,
        TableKind::RestoredFrames,
        TableKind::ProvedFrames,
        TableKind::ProvedFunctions,
    ] {
        assert_eq!(schema::record(kind), "Interval");
    }

    for kind in [
        TableKind::Packages,
        TableKind::Declarations,
        TableKind::Extensions,
    ] {
        assert_eq!(schema::record(kind), "u8");
    }

    let kinds = schema::SCHEMA
        .iter()
        .map(|table| table.kind)
        .collect::<Vec<_>>();
    assert_eq!(kinds, TableKind::ALL);

    assert_eq!(
        schema::layout_fingerprint(),
        0xb407_a8e0_89ff_e58e,
        "the layout changed:\n{}",
        schema::schema_text()
    );
}

#[test]
fn an_image_reads_back_what_was_built() {
    let (tables, files) = sample();
    let image = seal(&tables, &files).unwrap();
    let again = reopen(image.as_bytes()).unwrap();
    assert_eq!(again.as_bytes(), image.as_bytes());

    let rows = sample_rows().into_iter().flatten().collect::<Vec<_>>();
    let decoded = (0..rows.len())
        .map(|index| {
            lines::decode_row(
                again.table::<RowAddress>(),
                again.table::<LineRow>(),
                again.table::<LineExtra>(),
                index,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(decoded, rows);
    assert_eq!(
        lines::statement_rows(
            again.table(),
            again.table(),
            again.table(),
            again.table::<LineSequence>()
        )
        .collect::<Vec<_>>(),
        tables.statement_rows()
    );
    let paths = Paths(again.bytes(TableKind::Paths));
    let read = again
        .table::<FileRecord>()
        .iter()
        .map(|file| paths.get(PathId(file.path.get())).to_path_buf())
        .collect::<Vec<_>>();
    assert_eq!(read, files.paths());
    assert_eq!(again.table::<StatementKey>().len(), 5);
    assert_eq!(again.table::<ControlBoundary>().len(), 2);
}

#[test]
fn symbols_read_back_with_their_preferences() {
    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = SymbolView::new(&image);
    let infos = view.all().map(symbols::Symbol::info).collect::<Vec<_>>();
    assert_eq!(infos, sample_symbols());
    assert_eq!(symbols::sections(&image), sample_sections());
    assert_eq!(symbols::got_slots(&image), sample_got());

    let id = |symbol: Option<symbols::Symbol<'_>>| symbol.map(|symbol| symbol.id().get());
    let at = ImageAddress::new;

    assert_eq!(id(view.code_at(at(0x1008))), Some(0));
    assert_eq!(id(view.code_at(at(0x1010))), Some(1));
    assert_eq!(id(view.code_at(at(0x1020))), None);
    assert_eq!(id(view.data_at(at(0x3007))), Some(2));
    assert_eq!(id(view.data_at(at(0x3008))), None);

    assert_eq!(id(view.data_at(at(0x3010))), Some(3));
    assert_eq!(id(view.data_at(at(0x3011))), None);
    let named = |name| {
        view.named(name)
            .map(|symbol| symbol.id().get())
            .collect::<Vec<_>>()
    };

    assert_eq!(named("counter"), [2, 3]);
    assert_eq!(named("memcpy"), [] as [u32; 0]);
    let unversioned = view.get(SymbolId::new(4)).unwrap();
    assert!(unversioned.answers_to("memcpy"));
    assert_eq!(unversioned.unversioned_name(), "memcpy");
}

#[test]
fn functions_read_back_with_their_indexes() {
    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = FunctionView::new(&image);
    let functions = view
        .functions()
        .map(super::functions::Function::info)
        .collect::<Vec<_>>();
    assert_eq!(functions, sample_functions());
    let instances = view
        .instances()
        .map(super::functions::CodeInstance::info)
        .collect::<Vec<_>>();
    assert_eq!(instances, sample_instances());

    let ids = |instances: &mut dyn Iterator<Item = super::functions::CodeInstance<'_>>| {
        instances
            .map(|instance| instance.id().get())
            .collect::<Vec<_>>()
    };

    let function = |id| view.function(FunctionId::new(id)).unwrap();
    assert_eq!(ids(&mut function(0).instances()), [0, 3]);
    assert_eq!(ids(&mut function(2).instances()), [] as [u32; 0]);
    assert_eq!(ids(&mut function(3).instances()), [2]);
    let named = |name| view.named(name).map(|f| f.id().get()).collect::<Vec<_>>();

    assert_eq!(named("main"), [2]);
    assert_eq!(named("declared"), [2]);
    assert_eq!(named("missing"), [] as [u32; 0]);

    let at = ImageAddress::new;
    assert_eq!(ids(&mut view.instances_containing(at(0x1006))), [1, 0]);
    assert_eq!(
        ids(&mut view.instances_containing(at(0x1010))),
        [] as [u32; 0]
    );

    let entries = |id| {
        view.instance(CodeInstanceId::new(id))
            .unwrap()
            .recommended_entries()
            .collect::<Vec<_>>()
    };

    let entry = |address, provenance| BreakpointEntry {
        address: at(address),
        provenance,
    };

    assert_eq!(entries(0), [entry(0x1004, EntryProvenance::Statement)]);
    assert_eq!(entries(1), [entry(0x1004, EntryProvenance::RangeStart)]);
    assert_eq!(entries(2), []);
    assert_eq!(entries(3), [entry(0x4008, EntryProvenance::CoroutineBody)]);

    let starts = view
        .instruction_starts(AddressRange {
            start: at(0x1000),
            end: at(0x2000),
        })
        .count();
    assert_eq!(starts, 1);
}

#[test]
fn every_table_size_lays_out() {
    for length in [0, 1, 63, 64, 65, 4095, 4096, 4097] {
        let mut pool = vec![b'x'; length];
        if let Some(last) = pool.last_mut() {
            *last = 0;
        }

        let mut builder = Builder::new(TARGET);
        builder.bytes(TableKind::Paths, pool.clone());
        let image = builder.seal(Limits::default()).unwrap();
        assert_eq!(image.bytes(TableKind::Paths), pool, "{length}");
        assert_eq!(
            image.as_bytes().len() % format::TABLE_ALIGNMENT,
            8,
            "{length}"
        );
        reopen(image.as_bytes()).unwrap();
    }
}

#[test]
fn damage_is_caught_by_the_checksum_or_by_validation() {
    let (tables, files) = sample();
    let image = seal(&tables, &files).unwrap();
    let bytes = image.as_bytes();
    let header = size_of::<Header>();
    let trailer = size_of::<format::Trailer>();

    let mut lengths = vec![
        0,
        1,
        header.saturating_sub(1),
        header,
        header + 1,
        bytes.len().saturating_sub(trailer + 1),
        bytes.len().saturating_sub(trailer),
        bytes.len().saturating_sub(1),
    ];
    let step = (bytes.len() / 32).max(1);
    lengths.extend((0..bytes.len()).step_by(step));
    lengths.sort_unstable();
    lengths.dedup();
    for length in lengths {
        assert!(reopen(&bytes[..length]).is_err(), "truncated to {length}");
    }

    let mut accepted = 0;
    let probe_step = (bytes.len() / 64).max(1);
    let mut offsets: Vec<usize> = (0..bytes.len()).step_by(probe_step).collect();
    offsets.extend([
        0,
        header - 1,
        header,
        bytes.len() - trailer,
        bytes.len() - 1,
    ]);
    offsets.sort_unstable();
    offsets.dedup();
    for at in offsets {
        for flip in [0x01, 0x80, 0xff] {
            let mut damaged = bytes.to_vec();
            damaged[at] ^= flip;
            assert!(
                reopen(&damaged).is_err(),
                "byte {at} ^ {flip:#x} passed the checksum"
            );

            reseal(&mut damaged);
            if let Ok(image) = reopen(&damaged) {
                read_everything(&image);
                accepted += 1;
            }
        }
    }

    assert!(accepted > 0);
}

#[test]
fn the_header_is_checked() {
    let (tables, files) = sample();
    let bytes = seal(&tables, &files).unwrap().as_bytes().to_vec();
    let header = |change: fn(&mut Header)| {
        let mut bytes = bytes.clone();
        let (header, _) = <Header as zerocopy::FromBytes>::mut_from_prefix(&mut bytes).unwrap();
        change(header);
        reseal(&mut bytes);
        reopen(&bytes).unwrap_err()
    };

    assert_eq!(
        header(|header| header.magic[0] = b'X'),
        ImageError::NotAnImage
    );
    assert!(matches!(
        header(|header| header.format = (format::FORMAT_VERSION + 1).into()),
        ImageError::Format { .. }
    ));
    assert!(matches!(
        header(|header| header.normalization = (format::NORMALIZATION_REVISION + 1).into()),
        ImageError::Normalization { .. }
    ));
    assert_eq!(
        header(|header| header.layout = 1.into()),
        ImageError::Layout
    );
    assert_eq!(
        header(|header| header.length = 8.into()),
        ImageError::Truncated
    );
    assert!(matches!(
        header(|header| header.architecture = 9),
        ImageError::Malformed(_)
    ));
    assert!(matches!(
        header(|header| header.os = 0),
        ImageError::Malformed(_)
    ));
    assert!(matches!(
        header(|header| header.os = 9),
        ImageError::Malformed(_)
    ));
    assert!(matches!(
        header(|header| header.reserved[3] = 1),
        ImageError::Malformed(_)
    ));
    assert!(matches!(
        header(|header| header.tables = u32::try_from(TableKind::COUNT + 1).unwrap().into()),
        ImageError::Malformed(_)
    ));

    assert_eq!(
        header(|header| header.length = (7_u64 << 30).into()),
        ImageError::Truncated
    );

    let small = Limits { bytes: 64 };
    let error = Image::from_bytes(AlignedBytes::copy_of(&bytes).unwrap(), small).unwrap_err();
    assert_eq!(error, ImageError::TooLarge);

    let image = reopen(&bytes).unwrap();
    let mut gaps = image
        .tables
        .iter()
        .flatten()
        .map(|placed| placed.offset + placed.length)
        .filter(|end| end % format::TABLE_ALIGNMENT != 0)
        .collect::<Vec<_>>();
    assert!(!gaps.is_empty());
    gaps.push(bytes.len() - size_of::<format::Trailer>() - 1);
    for gap in gaps {
        let mut padded = bytes.clone();
        padded[gap] = 1;
        reseal(&mut padded);
        assert!(
            matches!(reopen(&padded).unwrap_err(), ImageError::Malformed(_)),
            "padding at {gap}"
        );
    }
}

struct Parts {
    tables: LineTables,
    ranges: Vec<LineRange>,
    statements: Vec<StatementKey>,
    boundaries: Vec<ControlBoundary>,
    files: Vec<FileRecord>,
    paths: Vec<u8>,
}

fn sabotaged(change: impl FnOnce(&mut Parts)) -> ImageError {
    let (tables, files) = sample();
    let indexes = lines::build_indexes(&tables);
    let mut paths = PathsBuilder::default();
    let records = files
        .paths()
        .iter()
        .map(|path| FileRecord {
            path: paths.intern(path).unwrap().0.into(),
        })
        .collect();

    let mut parts = Parts {
        tables,
        ranges: indexes.ranges,
        statements: indexes.statements,
        boundaries: indexes.boundaries,
        files: records,
        paths: paths.into_bytes(),
    };

    change(&mut parts);
    let mut builder = Builder::new(TARGET);
    builder
        .table(&parts.tables.addresses)
        .table(&parts.tables.rows)
        .table(&parts.tables.extras)
        .table(&parts.tables.sequences)
        .table(&parts.ranges)
        .table(&parts.statements)
        .table(&parts.boundaries)
        .table(&parts.files)
        .bytes(TableKind::Paths, parts.paths);
    builder.seal(Limits::default()).unwrap_err()
}

type Sabotage = (&'static str, &'static str, fn(&mut Parts));

const SABOTAGES: &[Sabotage] = &[
    (
        "an address too few",
        "rows and their addresses differ",
        |parts| {
            parts.tables.addresses.pop();
        },
    ),
    (
        "a file out of range",
        "names a file that does not exist",
        |parts| parts.tables.rows[0].file = 2.into(),
    ),
    ("an unknown flag", "flags it does not define", |parts| {
        parts.tables.rows[0].flags |= 0x80;
    }),
    (
        "ranges out of order",
        "line ranges are out of order",
        |parts| parts.ranges.swap(0, 1),
    ),
    (
        "an unterminated path",
        "path pool is not NUL-terminated",
        |parts| {
            parts.paths.pop();
        },
    ),
];

#[test]
fn validation_rejects_tables_that_disagree() {
    for (name, expected, sabotage) in SABOTAGES {
        let error = sabotaged(sabotage);
        assert!(
            matches!(&error, ImageError::Malformed(why) if why.contains(expected)),
            "{name}: {error}"
        );
    }
}

fn tampered<T>(kind: TableKind, change: impl FnOnce(&mut [T])) -> Result<(), ImageError>
where
    T: zerocopy::FromBytes + zerocopy::IntoBytes + zerocopy::KnownLayout,
{
    let (tables, files) = sample();
    let image = seal(&tables, &files).unwrap();
    let placed = image.tables[kind.index()].unwrap();
    let mut bytes = image.as_bytes().to_vec();

    change(
        <[T]>::mut_from_bytes(&mut bytes[placed.offset..placed.offset + placed.length]).unwrap(),
    );
    reseal(&mut bytes);
    reopen(&bytes).map(drop)
}

fn tampered_rkyv<T>(kind: TableKind, change: impl FnOnce(&mut T)) -> Result<(), ImageError>
where
    T: rkyv::Archive
        + for<'b> rkyv::Serialize<
            rkyv::api::high::HighSerializer<
                rkyv::util::AlignedVec,
                rkyv::ser::allocator::ArenaHandle<'b>,
                rkyv::rancor::Error,
            >,
        >,
    T::Archived: for<'b> rkyv::bytecheck::CheckBytes<rkyv::api::high::HighValidator<'b, rkyv::rancor::Error>>
        + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
{
    let (tables, files) = sample();
    let image = seal(&tables, &files).unwrap();
    let mut blob = image.decode_rkyv::<T>(kind).unwrap();
    change(&mut blob);

    let mut builder = Builder::new(TARGET);
    for other in TableKind::ALL {
        if other == kind {
            builder.rkyv(kind, &blob).unwrap();
        } else if let Some(placed) = image.tables[other.index()] {
            let stride = schema::stride(other);
            let raw = image.as_bytes()[placed.offset..placed.offset + placed.length].to_vec();
            let count = raw.len() / stride;
            builder.add(other, stride, count, TableBytes::Owned(Box::new(raw)));
        }
    }
    builder.seal(Limits::default()).map(drop)
}

fn assert_malformed(cases: &[(&str, Result<(), ImageError>, &str)]) {
    for (name, error, expected) in cases {
        assert!(
            matches!(error, Err(ImageError::Malformed(why)) if why.contains(expected)),
            "{name}: {error:?}"
        );
    }
}

#[test]
fn validation_rejects_symbols_that_disagree() {
    let symbol = |change: fn(&mut [SymbolRecord])| tampered(TableKind::Symbols, change);
    assert_malformed(&[
        (
            "an unknown kind",
            symbol(|s| s[4].kind = 9),
            "symbol is malformed",
        ),
        (
            "a name past the pool",
            symbol(|s| s[4].name = 9999.into()),
            "symbol is malformed",
        ),
        (
            "an empty extent",
            symbol(|s| s[0].end = s[0].address),
            "symbol is malformed",
        ),
        (
            "names out of order",
            tampered(TableKind::SymbolNames, |n: &mut [NameEntry]| n.swap(0, 1)),
            "name index disagrees",
        ),
        (
            "an unknown GOT slot",
            tampered(TableKind::GotSlots, |g: &mut [GotRecord]| g[0].kind = 2),
            "GOT slot is malformed",
        ),
    ]);
}

#[test]
fn validation_rejects_functions_that_disagree() {
    let function = |change: fn(&mut [FunctionRecord])| tampered(TableKind::Functions, change);
    assert_malformed(&[
        (
            "a name past the pool",
            function(|f| f[0].name = 9999.into()),
            "function is malformed",
        ),
        (
            "an unknown language",
            function(|f| f[0].language = 200),
            "function is malformed",
        ),
        (
            "ranges past their table",
            tampered(TableKind::CodeInstances, |i: &mut [InstanceRecord]| {
                i[3].ranges.count = 9.into();
            }),
            "instance is malformed",
        ),
        (
            "unordered starts",
            tampered(TableKind::InstructionStarts, |s: &mut [StartRecord]| {
                s.swap(0, 1);
            }),
            "instruction starts are malformed",
        ),
    ]);
}

#[test]
fn proved_functions_read_back_by_where_they_begin() {
    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = UnwindView::new(&image);
    for (address, start) in [
        (0x35ff, None),
        (0x3600, Some(0x3600)),
        (0x3603, Some(0x3600)),
        (0x3604, Some(0x3604)),
        (0x3605, Some(0x3604)),
        (0x3606, None),
    ] {
        assert_eq!(
            view.proved_function_start(ImageAddress::new(address)),
            start,
            "{address:#x}"
        );
    }
}

#[test]
fn unwinding_tables_read_back_as_their_lookups() {
    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = UnwindView::new(&image);
    let sample = sample_unwind();
    assert_eq!(view.eh_frame(), &*sample.eh_frame);
    assert_eq!(view.debug_frame(), &*sample.debug_frame);
    assert_eq!(
        (view.eh_frame_base(), view.text_base(), view.got_base()),
        (Some(0x9000), Some(0x1000), None)
    );
    assert_eq!((view.big_endian(), view.address_size()), (false, 8));

    let eh_frame = view.eh_frame_index();
    let debug_frame = view.debug_frame_index();

    for (address, before, kept) in [
        (0x1090, Ok(8), eh_frame),
        (0x1150, Ok(24), eh_frame),
        (
            0x1450,
            Err(FdeMiss::Malformed("a CIE is malformed")),
            eh_frame,
        ),
        (
            0x0fff,
            Err(FdeMiss::Malformed("a CIE is malformed")),
            eh_frame,
        ),
        (0x2050, Ok(0), debug_frame),
        (0x2100, Err(FdeMiss::NoEntry), debug_frame),
    ] {
        assert_eq!(kept.lookup(address), before, "{address:#x}");
    }

    assert_eq!(eh_frame.entries, sample.eh_frame_index.entries);
    for (address, go) in [
        (0x2fff, false),
        (0x3000, true),
        (0x3100, false),
        (0x32ff, true),
    ] {
        assert_eq!(
            view.is_go_code(ImageAddress::new(address)),
            go,
            "{address:#x}"
        );
    }

    for (address, pushed) in [
        (0x33ff, None),
        (0x3400, Some(0)),
        (0x340a, Some(0)),
        (0x340b, Some(1)),
        (0x3410, None),
    ] {
        assert_eq!(
            view.stub_pushes(ImageAddress::new(address)),
            pushed,
            "{address:#x}"
        );
    }

    for (address, restored) in [
        (0x34ff, 0),
        (0x3500, 0x3f),
        (0x350b, 0x3f),
        (0x350c, 2),
        (0x3510, 0),
    ] {
        assert_eq!(
            view.restored(ImageAddress::new(address)),
            restored,
            "{address:#x}"
        );
    }

    for (address, frame) in [
        (0x35ff, None),
        (0x3600, Some(0)),
        (0x3601, Some(0x21)),
        (0x3603, Some(0x21)),
        (0x3604, Some(0)),
        (0x3606, None),
    ] {
        assert_eq!(
            view.proved_frame(ImageAddress::new(address)),
            frame,
            "{address:#x}"
        );
    }

    let go = sample.go.unwrap();
    let (bytes, facts) = view.go().unwrap();
    assert_eq!((bytes, facts), (&*go.bytes, go.facts));
    assert_eq!(view.frame_saves().collect::<Vec<_>>(), go.frame_saves);
}

#[test]
fn validation_rejects_unwinding_tables_that_disagree() {
    let facts = |change: fn(&mut [UnwindRecord])| tampered(TableKind::Unwind, change);
    assert_malformed(&[
        (
            "an unknown flag",
            facts(|u| u[0].flags = (u[0].flags.get() | 0x0100).into()),
            "facts are malformed",
        ),
        (
            "an address size of 2",
            facts(|u| u[0].address_size = 2),
            "facts are malformed",
        ),
        (
            "an entry past its section",
            tampered(TableKind::EhFrameIndex, |i: &mut [Interval]| {
                i[0].value = 64.into();
            }),
            "unwinding index is malformed",
        ),
        (
            "a backward save",
            tampered(TableKind::GoFrameSaves, |s: &mut [FrameSaveRecord]| {
                s[0].end = 0x3000.into();
            }),
            "frame save is malformed",
        ),
    ]);
}

#[test]
fn a_pool_keeps_strings_whose_hashes_collide() {
    let mut pool = super::strings::StringsBuilder::default();
    let first = pool.push_hashed("first", 7).unwrap();
    let second = pool.push_hashed("second", 7).unwrap();
    let third = pool.push_hashed("third", 7).unwrap();
    assert_eq!(
        [
            pool.push_hashed("third", 7),
            pool.push_hashed("first", 7),
            pool.push_hashed("second", 7),
        ],
        [Some(third), Some(first), Some(second)]
    );
    let bytes = pool.into_bytes();
    let strings = super::strings::Strings(&bytes);
    assert_eq!(
        [first, second, third].map(|id| strings.get(id)),
        ["first", "second", "third"]
    );
    assert_eq!(bytes.len(), "first second third ".len());
}

#[test]
fn a_name_index_keeps_every_name_whose_hash_collides() {
    let mut seen = std::collections::HashMap::new();
    let (first, second) = (0..)
        .map(|number| format!("n{number}"))
        .find_map(|name| {
            seen.insert(index::hash(name.as_bytes()), name.clone())
                .map(|other| (other, name))
        })
        .unwrap();

    let mut strings = StringsBuilder::default();
    let ids = [
        strings.push(&first).unwrap(),
        strings.push(&second).unwrap(),
    ];
    let names = index::names([(first.as_str(), ids[0], 7), (second.as_str(), ids[1], 7)]);
    let pool = strings.into_bytes();
    let strings = Strings(&pool);
    assert_eq!(names.len(), 2);
    assert!(index::valid_names(&strings, &names, 8));
    for name in [&first, &second] {
        assert_eq!(index::named(strings, &names, name).collect::<Vec<_>>(), [7]);
    }
}

#[test]
fn types_read_back_with_their_indexes() {
    let (tables, files) = sample();
    let image = std::sync::Arc::new(reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap());
    let (nodes, classes) = sample_types();
    let table = TypeTable::new(std::sync::Arc::clone(&image), ModuleImageId::new(0));
    assert_eq!(table.nodes().cloned().collect::<Vec<_>>(), nodes);
    let view = TypeView::new(&image);
    let ids = |found: Vec<TypeId>| found.into_iter().map(TypeId::get).collect::<Vec<_>>();

    assert_eq!(ids(view.named("int *").collect()), [1, 20]);
    assert!(view.named("the type's size is negative").next().is_none());
    assert_eq!(ids(view.with_base("Point").collect()), [2]);

    assert_eq!(ids(view.with_base("short").collect()), [18]);
    assert_eq!(ids(view.with_enumerator("Red").collect()), [4]);
    assert!(view.with_enumerator("Blue").next().is_none());
    assert_eq!(view.go_runtime_type(0x100), Some(TypeId::new(4)));
    assert_eq!(view.go_runtime_type(0x101), None);

    for (index, class) in classes.iter().enumerate() {
        assert_eq!(
            view.class(TypeId::new(u32::try_from(index).unwrap())),
            Some(*class)
        );
    }

    let other = TypeTable::new(image, ModuleImageId::new(7));
    let first = other.node(TypeId::new(2)).unwrap();
    assert_eq!(first.reference().image, ModuleImageId::new(7));
    assert!(std::ptr::eq(first, other.node(TypeId::new(2)).unwrap()));
    assert!(other.node(TypeId::new(21)).is_none());
}

#[test]
fn validation_rejects_types_that_disagree() {
    let ty = |change: fn(&mut [TypeRecord])| tampered(TableKind::Types, change);
    assert_malformed(&[
        (
            "an unknown kind",
            ty(|t| t[0].kind = 16),
            "a type is malformed",
        ),
        (
            "a target past the types",
            ty(|t| t[1].target = 21.into()),
            "a type is malformed",
        ),
        (
            "an unknown layout",
            tampered(TableKind::TypeMembers, |m: &mut [MemberRecord]| {
                m[0].layout = 3;
            }),
            "member, base",
        ),
        (
            "a name for another type",
            tampered(TableKind::TypeNames, |n: &mut [NameEntry]| {
                n[0].value = 14.into();
            }),
            "type name index",
        ),
    ]);
}

#[test]
fn packages_read_back_with_functions_by_local_name() {
    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = PackageView::new(&image);
    assert_eq!(view.package_name("main"), Some("main"));
    assert_eq!(view.package_name("example.com/m/stack"), Some("stack"));
    assert_eq!(view.package_name("example.com/m"), None);

    for (index, expected) in sample_packaged().iter().enumerate() {
        let function = FunctionId::new(u32::try_from(index).unwrap());
        assert_eq!(
            view.packaged_name(function),
            expected
                .as_ref()
                .map(|(package, local)| (*package, local.as_str())),
        );
    }

    assert_eq!(view.packaged_name(FunctionId::new(4)), None);
    assert_eq!(
        view.with_local_name("Push").collect::<Vec<_>>(),
        [FunctionId::new(1), FunctionId::new(3)]
    );
    assert_eq!(view.with_local_name("Pop").count(), 0);
    assert_eq!(SAMPLE_PACKAGES.len(), 3);
}

#[test]
fn validation_rejects_packages_that_disagree() {
    use super::packages::PackagesBlob;

    let package = |change: fn(&mut PackagesBlob)| tampered_rkyv(TableKind::Packages, change);
    assert_malformed(&[
        (
            "unordered packages",
            package(|p| p.packages.swap(0, 1)),
            "package is malformed",
        ),
        (
            "a path past the pool",
            package(|p| p.packages[0].path = 9999),
            "package is malformed",
        ),
        (
            "a packaged name past the pool",
            package(|p| p.packaged[1] = Some((9999, 0))),
            "packaged name",
        ),
        (
            "locals out of order",
            package(|p| p.locals.swap(0, 1)),
            "local name index",
        ),
    ]);
}

#[test]
fn bytecheck_rejects_corrupted_rkyv_tables() {
    let mut builder = Builder::new(TARGET);
    builder
        .bytes(TableKind::Extensions, vec![0xff; 16])
        .bytes(TableKind::Packages, vec![0xff; 16])
        .bytes(TableKind::Declarations, vec![0xff; 16]);
    assert!(matches!(
        builder.seal(Limits::default()),
        Err(ImageError::Malformed(_))
    ));

    for kind in [
        TableKind::Extensions,
        TableKind::Packages,
        TableKind::Declarations,
    ] {
        let mut builder = Builder::new(TARGET);
        builder.bytes(kind, vec![0xff; 16]);
        assert!(
            matches!(
                builder.seal(Limits::default()),
                Err(ImageError::Malformed(_))
            ),
            "{kind:?} corrupted bytes should be rejected by bytecheck"
        );
    }
}

#[test]
fn facts_read_back_with_thread_locals_by_name() {
    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = FactsView::new(&image);
    assert_eq!(view.symbol_sources(), sample_sources());
    assert!(view.thread_local_storage());
    let expected = sample_thread_locals();
    let read = view
        .thread_locals()
        .map(|(name, place)| (std::sync::Arc::from(name), place))
        .collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(read, expected);

    for (name, place) in &expected {
        assert_eq!(view.thread_local(name).as_ref(), Some(place), "{name}");
    }

    assert_eq!(view.thread_local("count"), None);
    assert_eq!(view.thread_local("zzz"), None);
    assert_eq!(view.address_range(), sample_address_range());

    let path = std::sync::Arc::new(std::path::PathBuf::from("/elsewhere/a.debug"));
    assert_eq!(
        view.debug_file(Some(path.clone())),
        Ok(Some(microscope_core::DebugFile::Unusable {
            path,
            reason: "its build id differs".into(),
        }))
    );
    assert_eq!(view.debug_file(None), Err(super::facts::Unbound));
    assert_eq!(
        view.debug_information(),
        microscope_core::DebugInformation::Incomplete {
            reason: "a unit is in a split DWARF file".into(),
        }
    );
    assert_eq!(
        view.locals_left_out().as_deref(),
        Some("they exceed the budget")
    );
    assert_eq!(image.bytes(TableKind::EmbeddedViews), b"views");
}

#[test]
fn validation_rejects_facts_that_disagree() {
    let facts = |change: fn(&mut [FactsRecord])| tampered(TableKind::Facts, change);
    let local = |change: fn(&mut [ThreadLocalRecord])| tampered(TableKind::ThreadLocals, change);
    assert_malformed(&[
        (
            "an unknown flag",
            facts(|f| f[0].flags |= 0x80),
            "facts are malformed",
        ),
        (
            "an address range that ends before it starts",
            facts(|f| f[0].address_start = (f[0].address_end.get() + 1).into()),
            "facts are malformed",
        ),
        (
            "an unknown place",
            local(|l| l[0].place = 5),
            "thread-local variable",
        ),
        (
            "unordered names",
            local(|l| l.swap(0, 1)),
            "thread-local variable",
        ),
    ]);
}
