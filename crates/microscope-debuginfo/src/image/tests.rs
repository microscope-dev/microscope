use super::calls::{CallSiteRecord, CallingFunctionRecord, SiteParameterRecord};
use super::declarations::{NamedConstantRecord, VtableRecord};
use super::extensions::ExtensionEntryRecord;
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
use super::packages::{PackageRecord, PackageView, PackagedRecord};
use super::python::PythonRuntimeRecord;
use super::resumes::{HeldRecord, ResumePointRecord, ResumeRecord};
use super::sample::{
    ENCODING, SAMPLE_PACKAGES, TARGET, read_everything, read_locations, reseal, sample,
    sample_address_range, sample_functions, sample_got, sample_instances, sample_locations,
    sample_packaged, sample_rows, sample_sections, sample_sources, sample_symbols,
    sample_thread_locals, sample_types, sample_unwind, seal,
};
use super::v8::V8RuntimeRecord;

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
    check!(TableKind::Packages, PackageRecord, [path, name]);
    check!(
        TableKind::PythonRuntime,
        PythonRuntimeRecord,
        [
            version,
            flags,
            reserved,
            runtime_start,
            runtime_end,
            problem,
            offsets,
            constants
        ]
    );
    check!(
        TableKind::V8Runtime,
        V8RuntimeRecord,
        [
            major,
            minor,
            build,
            patch,
            flags,
            reserved,
            problem,
            dispatch_kind,
            dispatch_reserved,
            dispatch_problem,
            dispatch_address,
            dispatch_offset,
            blob_problem,
            blob,
            node_problem,
            node,
            inspector_problem,
            inspector,
            tasks_problem,
            tasks,
            entry_stack_problem,
            entry_stack,
            offsets,
            constants
        ]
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
        TableKind::NamedConstants,
        NamedConstantRecord,
        [name, value, signed]
    );
    check!(TableKind::Vtables, VtableRecord, [address, ty]);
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
        TableKind::Producers,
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

    check!(TableKind::PackagedNames, PackagedRecord, [package, local]);
    assert_eq!(schema::record(TableKind::FunctionNames), "NameEntry");
    assert_eq!(schema::record(TableKind::LocalNames), "NameEntry");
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

    check!(
        TableKind::ExtensionEntries,
        ExtensionEntryRecord,
        [tag, offset, length]
    );

    let kinds = schema::SCHEMA
        .iter()
        .map(|table| table.kind)
        .collect::<Vec<_>>();
    assert_eq!(kinds, TableKind::ALL);

    assert_eq!(
        schema::layout_fingerprint(),
        0x054f_d49e_f732_fe42,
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
        header(|header| header.format = 2.into()),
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
            facts(|u| u[0].flags |= 0x80),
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
    let package = |change: fn(&mut [PackageRecord])| tampered(TableKind::Packages, change);
    assert_malformed(&[
        (
            "unordered packages",
            package(|p| p.swap(0, 1)),
            "package is malformed",
        ),
        (
            "a path past the pool",
            package(|p| p[0].path = 9999.into()),
            "package is malformed",
        ),
        (
            "a local without a package",
            tampered(TableKind::PackagedNames, |p: &mut [PackagedRecord]| {
                p[1].package = NONE.into();
            }),
            "packaged name",
        ),
    ]);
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
            local(|l| l[0].place = 4),
            "thread-local variable",
        ),
        (
            "unordered names",
            local(|l| l.swap(0, 1)),
            "thread-local variable",
        ),
    ]);
}

mod snapshot {
    use std::io::Write as _;

    use super::super::AlignedBytes;
    use super::super::backing::{FileStamp, ReadError};

    fn read_snapshot(
        path: &std::path::Path,
        limit: u64,
    ) -> Result<(AlignedBytes, FileStamp), ReadError> {
        read_snapshot_with(path, limit, &mut |_| {})
    }

    fn read_snapshot_with(
        path: &std::path::Path,
        limit: u64,
        between: &mut dyn FnMut(u32),
    ) -> Result<(AlignedBytes, FileStamp), ReadError> {
        super::super::backing::read_snapshot(path, limit, between, AlignedBytes::zeroed)
    }

    struct ScratchDir(std::path::PathBuf);

    impl ScratchDir {
        fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("microscope-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_snapshot_is_the_whole_file() {
        let dir = ScratchDir::new("image-snapshot");

        for length in [0_u16, 1, 4095, 4096, 4097] {
            let path = dir.path().join(format!("{length}"));
            let contents = (0..length)
                .map(|at| at.to_le_bytes()[0])
                .collect::<Vec<_>>();
            std::fs::write(&path, &contents).unwrap();
            let (bytes, stamp) = read_snapshot(&path, 1 << 20).unwrap();
            assert_eq!(&*bytes, contents, "{length}");
            assert_eq!(stamp.length, u64::from(length));
        }

        assert!(matches!(
            read_snapshot(&dir.path().join("4097"), 4096),
            Err(ReadError::TooLarge { .. })
        ));
        assert!(matches!(
            read_snapshot(dir.path(), 1),
            Err(ReadError::NotAFile { .. })
        ));
    }

    #[test]
    fn a_fifo_is_read_as_it_is_written() {
        let dir = ScratchDir::new("image-fifo");
        let path = dir.path().join("fifo");
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();

        for (contents, limit) in [(vec![7_u8; 5000], 1 << 20), (vec![1_u8; 65], 64)] {
            let writer = {
                let (path, contents) = (path.clone(), contents.clone());
                std::thread::spawn(move || {
                    let _ = std::fs::write(path, contents);
                })
            };

            let read = read_snapshot(&path, limit);
            writer.join().unwrap();
            if contents.len() as u64 <= limit {
                let (bytes, stamp) = read.unwrap();
                assert_eq!(&*bytes, contents);
                assert_eq!(stamp.length, contents.len() as u64);
            } else {
                assert!(matches!(read, Err(ReadError::TooLarge { .. })));
            }
        }
    }

    #[test]
    fn a_file_that_changes_is_read_again() {
        let dir = ScratchDir::new("image-changing");
        let path = dir.path().join("changing");
        std::fs::write(&path, b"first").unwrap();
        let (bytes, _) = read_snapshot_with(&path, 1 << 20, &mut |attempt| {
            if attempt == 0 {
                std::fs::write(&path, b"second, longer").unwrap();
            }
        })
        .unwrap();
        assert_eq!(&*bytes, b"second, longer");

        let error = read_snapshot_with(&path, 1 << 20, &mut |_| {
            let mut file = std::fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap();
            file.write_all(b"!").unwrap();
        })
        .unwrap_err();
        assert!(
            matches!(error, ReadError::Changed { attempts: 3, .. }),
            "{error}"
        );
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "one check for each field and query")]
fn locations_read_back_as_they_were_pooled() {
    use super::locations::{ExpressionId, LocationListId, LocationTables};

    let mut pool = sample_locations();
    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let read = LocationTables::new(&image);
    let (expressions, lists) = (
        image.table::<ExpressionRecord>().len(),
        image.table::<LocationListRecord>().len(),
    );
    assert_eq!((expressions, lists), (3, 3));
    assert_eq!(
        read_locations(read, expressions, lists),
        read_locations(pool.tables(), expressions, lists)
    );

    let caller = read.expression(ExpressionId(2));
    assert_eq!(caller.bytes(), [0x98, 0x20, 0, 0x9f]);
    assert_eq!(caller.unit_offset(), Some(0x100));
    assert_eq!(read.unit_language(caller.unit()), Some(gimli::DW_LANG_C11));
    assert_eq!(caller.encoding().format, gimli::Format::Dwarf64);
    assert_eq!(caller.encoding().address_size, 4);
    assert_eq!(caller.base_type(0x10), Some(gimli::ValueType::I64));
    assert_eq!(caller.base_type(0x30), Some(gimli::ValueType::U32));
    assert_eq!(caller.base_type(0x20), None);
    assert_eq!(
        caller.addresses().collect::<Vec<_>>(),
        [(1, 0x1800), (3, 0x2000)]
    );
    assert_eq!(caller.indexed_address(3), Some(0x2000));
    assert_eq!(caller.indexed_address(2), None);
    assert_eq!(
        caller.procedures().collect::<Vec<_>>(),
        [(0x120, None), (0x140, Some(LocationListId(0)))]
    );
    assert!(matches!(
        caller.procedure(0x120),
        Some(super::locations::Procedure::Unlocated)
    ));
    assert_eq!(
        caller
            .procedure(0x140)
            .and_then(super::locations::Procedure::locations)
            .map(|list| list
                .entries()
                .map(|(range, expression)| (range, expression.id()))
                .collect::<Vec<_>>()),
        Some(vec![
            (None, ExpressionId(0)),
            (Some(super::sample::range(0x1000, 0x1010)), ExpressionId(1))
        ])
    );
    assert!(caller.procedure(0x130).is_none());
    let second = read.expression(ExpressionId(1));
    assert_eq!((second.unit_offset(), read.unit_language(1)), (None, None));
    assert!(read.list(LocationListId(2)).is_empty());

    let unit = caller.unit();
    let encoding = caller.encoding();

    let again = pool
        .expression(
            &[0x98, 0x20, 0, 0x9f],
            unit,
            encoding,
            &[(1, 0x1800), (3, 0x2000)],
            &[(0x120, None), (0x140, Some(LocationListId(0)))],
        )
        .unwrap();
    assert_eq!(again, ExpressionId(2));
    let differing = [
        pool.expression(
            &[0x98, 0x20, 0, 0x9f],
            unit,
            ENCODING,
            &[(1, 0x1800), (3, 0x2000)],
            &[(0x120, None), (0x140, Some(LocationListId(0)))],
        ),
        pool.expression(
            &[0x98, 0x20, 0, 0x9f],
            unit,
            encoding,
            &[(1, 0x1800)],
            &[(0x120, None), (0x140, Some(LocationListId(0)))],
        ),
        pool.expression(
            &[0x98, 0x20, 0, 0x9f],
            unit,
            encoding,
            &[(1, 0x1800), (3, 0x2000)],
            &[(0x140, Some(LocationListId(0)))],
        ),
        pool.expression(
            &[0x98, 0x20, 0, 0x9f],
            1,
            encoding,
            &[(1, 0x1800), (3, 0x2000)],
            &[(0x120, None), (0x140, Some(LocationListId(0)))],
        ),
    ];
    assert_eq!(
        differing.map(Result::unwrap),
        [3, 4, 5, 6].map(ExpressionId)
    );
    assert_eq!(
        pool.list(&[
            (Some(super::sample::range(0x1000, 0x1004)), ExpressionId(2)),
            (None, ExpressionId(0))
        ]),
        Ok(LocationListId(1))
    );
    assert_eq!(
        pool.list(&[
            (None, ExpressionId(0)),
            (Some(super::sample::range(0x1000, 0x1004)), ExpressionId(2))
        ]),
        Ok(LocationListId(3))
    );
}

/// A list as a test writes it: each entry's range, if any, and the row of the
/// expression it names.
type ListSketch = Vec<(Option<(u64, u64)>, usize)>;

fn list_sketch() -> impl proptest::strategy::Strategy<Value = ListSketch> {
    proptest::collection::vec(
        (proptest::option::of((0_u64..4, 1_u64..3)), 0_usize..8),
        0..3,
    )
}

/// Adds `lists` to `pool`, naming the expressions in `ids`.
fn pool_lists(
    pool: &mut super::locations::LocationsBuilder,
    ids: &[super::locations::ExpressionId],
    lists: &[ListSketch],
) -> Vec<super::locations::LocationListId> {
    lists
        .iter()
        .map(|list| {
            let entries = list
                .iter()
                .map(|(range, row)| {
                    let range = range
                        .map(|(start, length)| super::sample::range(start * 4, start * 4 + length));
                    (range, ids[row % ids.len()])
                })
                .collect::<Vec<_>>();
            pool.list(&entries).unwrap()
        })
        .collect()
}

proptest::proptest! {
    /// Absorbing units pools what adding their expressions and lists to one
    /// builder pools, under the same IDs, and later lookups still find it.
    #[test]
    fn absorbing_pools_as_adding_each_does(
        units in proptest::collection::vec(
            (
                proptest::collection::vec(0_u8..6, 1..6),
                proptest::collection::vec(list_sketch(), 0..6),
            ),
            0..6,
        ),
        lookups in proptest::collection::vec(list_sketch(), 0..40),
    ) {
        use super::locations::{ExpressionId, LocationsBuilder};

        let expression = |pool: &mut LocationsBuilder, byte: u8| {
            pool.expression(&[0x30 + byte], 0, ENCODING, &[], &[]).unwrap()
        };
        let mut merged = LocationsBuilder::default();
        let mut each = LocationsBuilder::default();

        for (bytes, lists) in &units {
            let mut unit = LocationsBuilder::default();
            let unit_ids = bytes.iter().map(|byte| expression(&mut unit, *byte)).collect::<Vec<_>>();
            let unit_lists = pool_lists(&mut unit, &unit_ids, lists);
            let (expressions, absorbed) = merged.absorb(&unit).unwrap();

            let ids = bytes.iter().map(|byte| expression(&mut each, *byte)).collect::<Vec<_>>();
            let added = pool_lists(&mut each, &ids, lists);
            proptest::prop_assert_eq!(
                unit_ids.iter().map(|id| expressions[id.0 as usize]).collect::<Vec<_>>(),
                ids
            );
            proptest::prop_assert_eq!(
                unit_lists.iter().map(|id| absorbed[id.0 as usize]).collect::<Vec<_>>(),
                added
            );
        }

        let ids = (0..merged.counts().0)
            .map(|row| ExpressionId(u32::try_from(row).unwrap()))
            .collect::<Vec<_>>();
        if !ids.is_empty() {
            proptest::prop_assert_eq!(
                pool_lists(&mut merged, &ids, &lookups),
                pool_lists(&mut each, &ids, &lookups)
            );
        }

        proptest::prop_assert_eq!(merged.counts(), each.counts());
        let (expressions, lists) = merged.counts();
        proptest::prop_assert_eq!(
            read_locations(merged.tables(), expressions, lists),
            read_locations(each.tables(), expressions, lists)
        );
    }
}

#[test]
fn validation_rejects_locations_that_disagree() {
    assert_malformed(&[
        (
            "an unknown unit flag",
            tampered(
                TableKind::EvaluationUnits,
                |u: &mut [EvaluationUnitRecord]| {
                    u[0].flags |= 0x80;
                },
            ),
            "evaluation unit",
        ),
        (
            "base types out of order",
            tampered(TableKind::BaseTypes, |b: &mut [BaseTypeRecord]| {
                b.swap(0, 1);
            }),
            "evaluation unit",
        ),
        (
            "an empty range",
            tampered(
                TableKind::LocationEntries,
                |e: &mut [LocationEntryRecord]| {
                    e[1].end = e[1].start;
                },
            ),
            "location list",
        ),
        (
            "bytes past the pool",
            tampered(TableKind::Expressions, |x: &mut [ExpressionRecord]| {
                x[2].length = 5.into();
            }),
            "expression",
        ),
    ]);
}

#[test]
fn variables_read_back_as_they_were_encoded() {
    use super::variables::{
        ConstantValue, Metadata, MetadataAbsence, Object, ObjectId, ReturnConvention,
        TypeResolution, ValueDescription, VariableFunctionId, VariableView,
    };

    let input = super::sample::sample_variables();
    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = VariableView::new(&image);

    assert_eq!(image.table::<ScopeRecord>().len(), 4);
    assert_eq!(image.table::<CodeRange>().len(), 5);

    for (index, expected) in input.objects.iter().enumerate() {
        let object = view.object(ObjectId(u32::try_from(index).unwrap()));
        assert_eq!(object.name(), &*expected.name);
        assert_eq!(object.kind(), expected.kind);
        assert_eq!(object.declaration(), expected.declaration);
        assert!(object.ranges().eq(expected.ranges.iter().copied()));
        let go_declaration = object.go_declaration();
        assert_eq!(go_declaration.as_ref(), expected.go_declaration.as_deref());
        assert_eq!(object.instance(), expected.instance);
        assert_eq!(object.lexical_depth(), expected.lexical_depth);
        assert_eq!(object.type_info(), expected.type_info);
        assert_eq!(object.escaped(), expected.escaped);
        assert_eq!(object.hidden(), expected.hidden);
        assert_eq!(object.coroutine(), expected.coroutine);
        assert_eq!(object.value(), expected.value);
        assert_eq!(object.frame_base(), expected.frame_base);
        assert_eq!(object.malformed(), expected.malformed);
        assert_eq!(object.debug_info_offset(), expected.debug_info_offset);
    }

    let x = view.object(ObjectId(0));
    assert!(x.in_scope(ImageAddress::new(0x100f)) && !x.in_scope(ImageAddress::new(0x1010)));
    assert_eq!(x.location(), Some(super::locations::LocationListId(0)));
    assert_eq!(view.object(ObjectId(4)).location(), None);
    assert_eq!(
        view.object(ObjectId(4)).value(),
        Metadata::Value(ValueDescription::Constant(Box::new(
            ConstantValue::Unsigned(u128::MAX - 1)
        )))
    );

    for (index, expected) in input.functions.iter().enumerate() {
        let function = view.function(VariableFunctionId(u32::try_from(index).unwrap()));
        assert!(
            function
                .objects()
                .map(|object| object.id().0)
                .eq(expected.objects.iter().copied())
        );
        assert_eq!(function.name(), expected.name.as_deref());
        assert_eq!(function.captures(), expected.captures);
        assert_eq!(function.returns(), expected.returns);
    }

    assert_eq!(
        view.function(VariableFunctionId(0)).returns(),
        Some(ReturnConvention::GoRegisters)
    );
    let found = |address| {
        view.function_at(ImageAddress::new(address))
            .map(|f| f.id().0)
    };

    assert_eq!(
        [
            0xfff, 0x1000, 0x1006, 0x100c, 0x100f, 0x1010, 0x2007, 0x2008, 0x3000
        ]
        .map(found),
        [
            None,
            Some(0),
            Some(1),
            Some(0),
            Some(0),
            None,
            Some(0),
            None,
            Some(3)
        ]
    );
    let go = |address| {
        view.go_function(ImageAddress::new(address))
            .map(|f| f.id().0)
    };

    assert_eq!([0x1000, 0x1004, 0x1008].map(go), [Some(1), Some(1), None]);
    assert!(view.globals().map(Object::name).eq(["g"]));
    assert_eq!(view.global(0).map(Object::id), Some(ObjectId(2)));
    assert!(view.global(1).is_none());
    let at = |offset| view.object_at_offset(offset).map(|object| object.id().0);
    assert_eq!(
        [0x30, 0x40, 0x50, 0x41].map(at),
        [Some(5), Some(0), Some(3), None]
    );
    assert_eq!(
        view.procedure(0x80),
        Some(Metadata::Absent(MetadataAbsence::NoLocation))
    );
    assert_eq!(view.procedure(0x70), Some(Metadata::Malformed("m".into())));
    assert_eq!(view.procedure(0x60), None);
    assert!(matches!(
        view.object(ObjectId(1)).type_info(),
        TypeResolution::Malformed(why) if &*why == "no type"
    ));
    assert_eq!(view.object(ObjectId(1)).type_id(), None);
}

fn functions_are_found_where_their_code_holds_the_address(
    functions: Vec<Vec<(u64, u64)>>,
    addresses: Vec<u64>,
) -> Result<(), proptest::test_runner::TestCaseError> {
    use super::variables::{Function, VariableView, Variables, add_to};

    let functions = functions
        .into_iter()
        .map(|ranges| Function {
            ranges: ranges
                .into_iter()
                .map(|(start, length)| super::sample::range(start, start + length))
                .collect(),
            objects: Vec::new(),
            name: None,
            captures: Ok(Vec::new()),
            returns: None,
        })
        .collect::<Vec<_>>();
    let mut starts = std::collections::BTreeMap::<u64, Vec<usize>>::new();

    for (index, function) in functions.iter().enumerate() {
        for range in function.ranges.iter() {
            starts.entry(range.start.get()).or_default().push(index);
        }
    }

    let input = Variables {
        functions: functions.clone(),
        ..Variables::default()
    };
    let index = input.function_index().unwrap();
    let mut builder = Builder::new(TARGET);
    let mut strings = StringsBuilder::default();
    add_to(
        &mut builder,
        &mut strings,
        Variables {
            functions: functions.clone(),
            ..Variables::default()
        },
    )
    .unwrap();
    builder.bytes(TableKind::Strings, strings.into_bytes());

    let empty = functions
        .iter()
        .any(|function| function.ranges.iter().any(|range| range.start >= range.end));
    let sealed = builder.seal(Limits::default());
    if empty {
        proptest::prop_assert!(
            matches!(&sealed, Err(ImageError::Malformed(why)) if why.contains("empty")),
            "{:?}",
            sealed.err()
        );
    }
    let image = sealed.ok();
    let view = image.as_ref().map(VariableView::new);

    for address in addresses {
        let expected = starts
            .range(..=address)
            .rev()
            .flat_map(|(_, functions)| functions.iter().copied())
            .find(|index| {
                functions[*index]
                    .ranges
                    .iter()
                    .any(|range| range.contains(ImageAddress::new(address)))
            });
        if let Some(view) = view {
            let found = view
                .function_at(ImageAddress::new(address))
                .map(|function| function.id().0 as usize);
            proptest::prop_assert_eq!(found, expected, "at {:#x}", address);
        }

        let before = index.function_at(ImageAddress::new(address));
        proptest::prop_assert!(
            match (before, expected) {
                (Some(before), Some(found)) =>
                    std::ptr::eq(before, std::ptr::from_ref(&input.functions[found])),
                (before, found) => before.is_none() && found.is_none(),
            },
            "before sealing, at {:#x}",
            address
        );
    }
    Ok(())
}

#[test]
fn a_later_start_that_ends_first_leaves_the_earlier_function_found() {
    functions_are_found_where_their_code_holds_the_address(
        vec![vec![(22, 18)], vec![(18, 22), (23, 1)]],
        vec![24],
    )
    .unwrap();
}

use proptest::strategy::{Just, Strategy as _};

const REGIONS: [u64; 2] = [0, u64::MAX - 86];

proptest::proptest! {
    #[test]
    fn a_function_is_found_where_its_code_holds_the_address(
        (functions, addresses) in proptest::sample::select(REGIONS.to_vec()).prop_flat_map(|region| (
            proptest::collection::vec(
                proptest::collection::vec(
                    (0_u64..64, proptest::prop_oneof![1 => Just(0), 15 => 1_u64..24])
                        .prop_map(move |(offset, length)| (region + offset, length)),
                    0..3,
                ),
                0..8,
            ),
            proptest::collection::vec(
                (0_u64..96).prop_map(move |offset| region.saturating_add(offset)),
                1..16,
            ),
        )),
    ) {
        functions_are_found_where_their_code_holds_the_address(functions, addresses)?;
    }
}

#[test]
fn globals_read_back_with_their_names() {
    use super::variables::{ObjectId, VariableView};

    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = VariableView::new(&image);
    assert_eq!(view.global_count(), 1);
    let global = view.global_entry(0).unwrap();
    assert_eq!(global.object.id(), ObjectId(2));
    assert_eq!(
        (global.qualified_name, global.linkage_name, global.external),
        ("ns::g", Some("_ZN2ns1gE"), true)
    );
    assert!(view.global_entry(1).is_none());
}

#[test]
fn validation_rejects_variables_that_disagree() {
    assert_malformed(&[
        (
            "empty code",
            tampered(TableKind::ScopeRanges, |r: &mut [CodeRange]| {
                r[0].end = r[0].start;
            }),
            "code is empty",
        ),
        (
            "code past the table",
            tampered(TableKind::Scopes, |s: &mut [ScopeRecord]| {
                s[0].ranges.count = 9.into();
            }),
            "scope",
        ),
        (
            "an unknown kind",
            tampered(TableKind::DataObjects, |o: &mut [ObjectRecord]| {
                o[0].kind = 5;
            }),
            "data object",
        ),
        (
            "a wrong prefix",
            tampered(
                TableKind::FunctionStarts,
                |s: &mut [FunctionStartRecord]| {
                    s[1].prefix_max_end = 0x100c.into();
                },
            ),
            "function starts",
        ),
    ]);
}

#[test]
fn calls_read_back_as_they_were_encoded() {
    use super::calls::{CallView, SiteId};

    let input = super::sample::sample_calls();
    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = CallView::new(&image);

    for (index, expected) in (0_u32..).zip(&input.functions) {
        let function = view.function(index);
        assert_eq!(function.name(), expected.name);
        assert_eq!(function.frame_base(), expected.frame_base);
        assert_eq!(
            function.tail_calls_described(),
            expected.tail_calls_described
        );
        assert!(
            function
                .tail_calls()
                .map(|site| site.0)
                .eq(expected.tail_calls.iter().copied())
        );
    }

    for (index, expected) in (0_u32..).zip(&input.sites) {
        let site = view.site(SiteId(index)).unwrap();
        assert_eq!(site.function(), expected.function);
        assert_eq!(site.return_address(), expected.return_address);
        assert_eq!(site.target(), expected.target);
        assert_eq!(site.enters(), expected.enters);
        assert_eq!(site.jump(), expected.jump);
        assert!(site.parameters().eq(expected.parameters.iter().copied()));
        assert_eq!(site.malformed(), expected.malformed);
    }

    assert!(view.site(SiteId(5)).is_none());
    let returning = |address| {
        view.returning_to(ImageAddress::new(address))
            .map(|site| site.0)
            .collect::<Vec<_>>()
    };

    assert_eq!(returning(0x1008), [0, 3]);
    assert_eq!(returning(0x1004), [4]);
    assert_eq!(returning(0x1005), [0; 0]);
    assert_eq!(returning(0x2000), [0; 0]);
}

#[test]
fn a_calling_function_the_image_lacks_describes_no_tail_calls() {
    use super::calls::CallView;

    let image = Builder::new(TARGET).seal(Limits::default()).unwrap();
    let function = CallView::new(&image).function(0);
    assert!(!function.tail_calls_described());
    assert_eq!(function.tail_calls().len(), 0);
    assert_eq!(function.name(), None);
}

#[test]
fn validation_rejects_calls_that_disagree() {
    assert_malformed(&[
        (
            "an unknown flag",
            tampered(
                TableKind::CallingFunctions,
                |f: &mut [CallingFunctionRecord]| {
                    f[0].flags = 2;
                },
            ),
            "calling",
        ),
        (
            "a value of no expression",
            tampered(
                TableKind::SiteParameters,
                |p: &mut [SiteParameterRecord]| {
                    p[0].value = 3.into();
                },
            ),
            "parameter",
        ),
        (
            "an unknown target",
            tampered(TableKind::CallSites, |s: &mut [CallSiteRecord]| {
                s[0].target_kind = 5;
            }),
            "call site is",
        ),
        (
            "returns out of order",
            tampered(TableKind::CallReturns, |r: &mut [Keyed]| r.swap(0, 1)),
            "where calls return",
        ),
    ]);
}

#[test]
fn type_facts_read_back_by_their_keys() {
    use super::locations::ExpressionId;
    use super::type_facts::{LayoutChild, TypeFactsView};

    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = TypeFactsView::new(&image);
    let ty = microscope_core::TypeId::new;
    assert_eq!(
        [0, 2, 3, 5].map(|id| view.dictionary_index(ty(id))),
        [None, Some(1), None, Some(0)]
    );
    assert_eq!(
        [1, 2, 4].map(|id| view.passed_by_value(ty(id))),
        [Some(true), None, Some(false)]
    );
    assert_eq!(view.complex_part("float", 4), Some(ty(1)));
    assert_eq!(view.complex_part("double", 8), Some(ty(2)));
    assert_eq!(view.complex_part("float", 8), Some(ty(3)));
    assert_eq!(view.complex_part("float", 16), None);
    assert_eq!(view.complex_part("long double", 8), None);
    let layout = |aggregate, child| view.dynamic_layout(ty(aggregate), child);
    assert_eq!(layout(4, LayoutChild::Discriminant), Some(ExpressionId(0)));
    assert_eq!(layout(4, LayoutChild::Member(1)), Some(ExpressionId(2)));
    assert_eq!(layout(4, LayoutChild::Base(1)), None);
    assert_eq!(
        layout(
            1,
            LayoutChild::VariantMember {
                variant: 1,
                member: 0
            }
        ),
        Some(ExpressionId(1))
    );
    assert_eq!(
        layout(
            1,
            LayoutChild::VariantMember {
                variant: 0,
                member: 1
            }
        ),
        None
    );
}

#[test]
fn validation_rejects_type_facts_that_disagree() {
    assert_malformed(&[
        (
            "indices out of order",
            tampered(
                TableKind::DictionaryIndices,
                |f: &mut [TypeFactRecord]| {
                    f.swap(0, 1);
                },
            ),
            "type fact",
        ),
        (
            "a part of no type",
            tampered(TableKind::ComplexParts, |p: &mut [ComplexPartRecord]| {
                p[0].ty = 999.into();
            }),
            "complex",
        ),
        (
            "an unknown child",
            tampered(
                TableKind::DynamicLayouts,
                |l: &mut [DynamicLayoutRecord]| {
                    l[2].kind = 8;
                },
            ),
            "run-time layout",
        ),
    ]);
}

#[test]
fn declarations_read_back_by_name_and_address() {
    use super::declarations::DeclarationView;
    use microscope_core::IntegerValue::{Signed, Unsigned};

    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = DeclarationView::new(&image);
    assert_eq!(view.constant("runtime._Grunning"), Some(Signed(-1)));
    assert_eq!(view.constant("max"), Some(Unsigned(u128::MAX)));
    assert_eq!(view.constant("min"), Some(Signed(i128::MIN)));
    assert_eq!(view.constant("runtime"), None);
    assert!(
        view.constants()
            .map(|(name, _)| name)
            .eq(["max", "min", "runtime._Grunning"])
    );
    let vtable = |address| {
        view.vtable(ImageAddress::new(address))
            .map(microscope_core::TypeId::get)
    };

    assert_eq!(
        [0x5000, 0x6000, 0x5001].map(vtable),
        [Some(1), Some(0), None]
    );
    assert_eq!(view.vtables().len(), 2);
    assert!(view.producers().eq(["rustc", "clang"]));
}

#[test]
fn validation_rejects_declarations_that_disagree() {
    let constant =
        |change: fn(&mut [NamedConstantRecord])| tampered(TableKind::NamedConstants, change);
    assert_malformed(&[
        (
            "constants out of order",
            constant(|c| c.swap(0, 1)),
            "named constant",
        ),
        ("a sign", constant(|c| c[0].signed = 2), "named constant"),
        (
            "a vtable of no type",
            tampered(TableKind::Vtables, |v: &mut [VtableRecord]| {
                v[0].ty = 999.into();
            }),
            "vtable",
        ),
    ]);
}

#[test]
fn resumes_read_back_by_instance_and_state() {
    use super::resumes::ResumeView;
    use super::sample::sample_resumes;

    let (tables, files) = sample();
    let image = reopen(seal(&tables, &files).unwrap().as_bytes()).unwrap();
    let view = ResumeView::new(&image);
    let given = sample_resumes();
    let instance = CodeInstanceId::new;
    assert_eq!(
        view.resume_points(instance(0)),
        Some(given.points[1].1.clone())
    );
    assert_eq!(
        view.resume_points(instance(3)),
        Some(Err("an indirect dispatch".into()))
    );
    assert_eq!(view.resume_points(instance(1)), None);
    assert_eq!(view.resume_points(instance(9)), None);
    assert_eq!(
        view.resume_code()
            .map(|(code, instance)| (code.start.get(), code.end.get(), instance.get()))
            .collect::<Vec<_>>(),
        [
            (0x1000, 0x1002, 0),
            (0x1002, 0x1004, 0),
            (0x1008, 0x100c, 0),
            (0x2000, 0x2004, 0)
        ],
        "empty code is left out, and an undecodable instance has none"
    );
    let held = |offset, state| {
        view.held(offset, state).map(|held| {
            held.map(|code| (code.start.get(), code.end.get()))
                .collect::<Vec<_>>()
        })
    };

    assert_eq!(held(0x40, 3), Some(vec![(0x100c, 0x1010)]));
    assert_eq!(
        held(0x40, 4),
        Some(vec![(0x100c, 0x1010), (0x2000, 0x2008)])
    );
    assert_eq!(held(0x20, 3), Some(vec![]));
    assert_eq!(held(0x20, 4), None);
    assert_eq!(held(0x40, 0), None);
}

#[test]
fn validation_rejects_resumes_that_disagree() {
    let resume = |change: fn(&mut [ResumeRecord])| tampered(TableKind::Resumes, change);
    assert_malformed(&[
        (
            "instances out of order",
            resume(|r| r.swap(0, 1)),
            "resume points",
        ),
        (
            "points past the table",
            resume(|r| r[0].points.count = 4.into()),
            "resume points",
        ),
        (
            "held out of order",
            tampered(TableKind::Held, |h: &mut [HeldRecord]| h.swap(0, 1)),
            "held range",
        ),
    ]);

    tampered(TableKind::ResumeRanges, |r: &mut [CodeRange]| {
        r[0].end = 0.into();
    })
    .unwrap();
}

#[test]
fn a_type_table_finds_the_coroutines_the_graph_holds() {
    use std::sync::Arc;

    use microscope_core::{
        ModuleImageId, RecordKind, TypeId, TypeInfo, TypeKind, TypeNode, TypeReference,
    };

    let image = ModuleImageId::new(0);
    let reference = |id| TypeReference {
        image,
        id: TypeId::new(id),
    };

    let node = |id, name: &str, kind| {
        TypeNode::Resolved(TypeInfo {
            reference: reference(id),
            name: name.into(),
            byte_size: Some(8),
            kind,
            identity: None,
        })
    };

    let record = TypeKind::Record {
        kind: RecordKind::Struct,
        members: [].into(),
        bases: [].into(),
        incomplete: false,
    };

    let nodes = vec![
        node(0, "{async_fn_env#0}", record.clone()),
        node(
            1,
            "{async_block_env#1}",
            TypeKind::Pointer {
                target: Some(reference(0)),
                address_class: 0,
            },
        ),
        TypeNode::Malformed {
            reference: reference(2),
            description: "{async_fn_env#2}".into(),
        },
        node(3, "plain", record.clone()),
        node(4, "{async_closure_env#0}", record),
    ];
    let mut builder = Builder::new(TARGET);
    let mut strings = StringsBuilder::default();

    super::types::add_to(
        &mut builder,
        &mut strings,
        &super::types::Types {
            nodes: &nodes,
            classes: &[0, 1, 2, 3, 4],
        },
    )
    .unwrap();
    builder.bytes(TableKind::Strings, strings.into_bytes());
    let table = TypeTable::new(Arc::new(builder.seal(Limits::default()).unwrap()), image);
    let expected = crate::debug_info::coroutines::normalize(&nodes);
    assert_eq!(
        expected.keys().copied().collect::<Vec<_>>(),
        [TypeId::new(0), TypeId::new(4)]
    );

    for id in 0..5 {
        let id = TypeId::new(id);
        assert_eq!(
            table
                .coroutine(id)
                .map(|found| found.cloned().map_err(Arc::clone)),
            expected.get(&id).cloned(),
            "{id:?}"
        );
    }
}

#[test]
fn a_python_runtime_reads_back_with_its_layout_or_its_problem() {
    use super::python::{
        self, Constant, FREE_THREADED, Field, PyVersion, PythonLayout, PythonRuntime, TARGET_TABLE,
    };

    let sealed = |runtime: Option<&PythonRuntime>| {
        let mut builder = Builder::new(TARGET);
        let mut strings = StringsBuilder::default();
        python::add_to(&mut builder, &mut strings, runtime).unwrap();
        builder.bytes(TableKind::Strings, strings.into_bytes());
        python::runtime(&builder.seal(Limits::default()).unwrap())
    };

    let mut layout = PythonLayout::default();
    layout.set_field(Field::ThreadNext, 8);
    layout.set_field(Field::FrameTlbcIndex, 0x1_0000_0000);
    layout.set_constant(Constant::OwnerEntry, 3);
    let runtime = PythonRuntime {
        version: PyVersion(0x030e_04f0),
        flags: TARGET_TABLE | FREE_THREADED,
        runtime: AddressRange {
            start: ImageAddress::new(0x1000),
            end: ImageAddress::new(0x2000),
        },
        layout: Ok(layout),
    };
    let read = sealed(Some(&runtime)).unwrap();
    assert_eq!(read, runtime);
    let layout = read.layout.unwrap();
    assert_eq!(layout.field(Field::ThreadNext), Some(8));
    assert_eq!(layout.field(Field::FrameTlbcIndex), None, "past a u32");
    assert_eq!(layout.field(Field::CodeTlbc), None);
    assert_eq!(layout.constant(Constant::OwnerEntry), 3);

    let refused = PythonRuntime {
        layout: Err("CPython 3.16.0 is not supported".into()),
        ..runtime
    };
    assert_eq!(sealed(Some(&refused)), Some(refused));
    assert_eq!(sealed(None), None);
}

#[test]
fn validation_rejects_a_python_runtime_that_names_nothing() {
    let record = |start: u64, end: u64, problem: u32| PythonRuntimeRecord {
        version: 0x030d_0df0.into(),
        flags: 0.into(),
        reserved: 0.into(),
        runtime_start: start.into(),
        runtime_end: end.into(),
        problem: problem.into(),
        offsets: [u32::MAX.into(); super::python::Field::COUNT],
        constants: [0; super::python::Constant::COUNT],
    };

    let refusal = |records: Vec<PythonRuntimeRecord>| {
        let mut builder = Builder::new(TARGET);
        builder.owned_table(records);
        builder.seal(Limits::default()).unwrap_err().to_string()
    };

    assert!(refusal(vec![record(2, 1, u32::MAX)]).contains("ends before it begins"));
    assert!(refusal(vec![record(1, 2, 7)]).contains("is no string"));
    assert!(refusal(vec![record(1, 2, u32::MAX); 2]).contains("2 Python runtimes"));
    let mut flagged = record(1, 2, u32::MAX);
    flagged.flags = 8.into();
    assert!(refusal(vec![flagged]).contains("flags it does not define"));
    let mut reserved = record(1, 2, u32::MAX);
    reserved.reserved = 1.into();
    assert!(refusal(vec![reserved]).contains("flags it does not define"));
}

fn sealed_v8(runtime: Option<&super::v8::V8Runtime>) -> Option<super::v8::V8Runtime> {
    let mut builder = Builder::new(TARGET);
    let mut strings = StringsBuilder::default();
    super::v8::add_to(&mut builder, &mut strings, runtime).unwrap();
    builder.bytes(TableKind::Strings, strings.into_bytes());
    super::v8::runtime(&builder.seal(Limits::default()).unwrap())
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "one round trip for each part of a runtime"
)]
fn a_v8_runtime_reads_back_with_its_layout_or_its_problem() {
    use super::v8::{
        self, Constant, DYNAMIC_SYMBOLS, DispatchTable, EmbeddedBlob, Field, NodeRelease, V8Layout,
        V8Runtime, V8Version,
    };
    use microscope_core::ImageAddress;

    let mut layout = V8Layout::default();
    layout.set_field(Field::JSFunctionSharedFunctionInfo, 32);
    layout.set_field(Field::ScriptSource, 0x1_0000_0000);
    layout.set_constant(Constant::OffFpFunction, -16);
    layout.set_constant(Constant::ScriptType, 166);
    let runtime = V8Runtime {
        version: V8Version {
            major: 14,
            minor: 6,
            build: 202,
            patch: 33,
        },
        flags: DYNAMIC_SYMBOLS,
        layout: Ok(layout),
        dispatch_table: Ok(Some(DispatchTable::Group {
            group: ImageAddress::new(0x6bb_c928),
            offset: 0x3270,
        })),
        embedded_blob: Ok(EmbeddedBlob {
            code: ImageAddress::new(0x10),
            code_size: ImageAddress::new(0x18),
            data: ImageAddress::new(0x20),
            data_size: ImageAddress::new(0x28),
        }),
        node: Ok(NodeRelease {
            major: 26,
            minor: 12,
            patch: 1,
        }),
        inspector: Err("the fixture has no native inspector".into()),
        tasks: Err("the fixture has no Node tasks".into()),
        entry_stack: Ok(0xffe0),
    };
    let read = sealed_v8(Some(&runtime)).unwrap();
    assert_eq!(read, runtime);
    assert_eq!(read.version.to_string(), "14.6.202.33");
    let layout = read.layout.unwrap();
    assert_eq!(layout.field(Field::JSFunctionSharedFunctionInfo), Some(32));
    assert_eq!(layout.field(Field::ScriptSource), None, "past a u32");
    assert_eq!(layout.field(Field::JSFunctionCode), None);
    assert_eq!(layout.constant(Constant::OffFpFunction), Some(-16));
    assert_eq!(layout.constant(Constant::ScriptType), Some(166));
    assert_eq!(layout.constant(Constant::FrameTurbofan), None);

    let refused = V8Runtime {
        layout: Err("V8 12.3 has no layout in this build of microscope".into()),
        dispatch_table: Err("names no js_dispatch_table_address".into()),
        embedded_blob: Err("names no GetEmbeddedCodeRange".into()),
        node: Err("names no napi_get_node_version".into()),
        inspector: Err("names no native inspector registry".into()),
        tasks: Err("names no GetCurrentContext".into()),
        entry_stack: Err("names no v8::Isolate::IsInUse".into()),
        ..runtime
    };
    assert_eq!(sealed_v8(Some(&refused)), Some(refused));
    for dispatch_table in [Ok(None), Ok(Some(DispatchTable::Isolate { offset: 0x268 }))] {
        let other = V8Runtime {
            dispatch_table,
            ..runtime.clone()
        };
        assert_eq!(sealed_v8(Some(&other)), Some(other));
    }
    for close in [
        None,
        Some((ImageAddress::new(0x100), ImageAddress::new(0x200))),
    ] {
        let other = V8Runtime {
            inspector: Ok(v8::NodeInspector {
                registry: ImageAddress::new(0x300),
                signal_handler: ImageAddress::new(0x400),
                vector: true,
                io: 24,
                host_port: 32,
                host: 40,
                port: 72,
                id: 184,
                close,
                startup: Some(v8::InspectorStartup {
                    before_wait: ImageAddress::new(0x500),
                    after_wait: ImageAddress::new(0x505),
                    check: ImageAddress::new(0x600),
                    async_offset: 192,
                }),
                targets: v8::InspectorTargets {
                    entry: ImageAddress::new(0x700),
                    source: 160,
                    hidden: [0x800, 0x900, 0xa00].map(ImageAddress::new),
                    upgrade: ImageAddress::new(0xb00),
                },
            }),
            ..runtime.clone()
        };
        assert_eq!(sealed_v8(Some(&other)), Some(other));
    }
    for pool in [
        None,
        Some(v8::UvPool {
            threads: ImageAddress::new(0xc00),
            nthreads: ImageAddress::new(0xc08),
            idle_threads: ImageAddress::new(0xc10),
            cond: ImageAddress::new(0xc18),
            mutex: ImageAddress::new(0xc20),
        }),
    ] {
        let other = V8Runtime {
            tasks: Ok(v8::NodeTasks {
                current_context: 0x158,
                environment_slot: 0x10f,
                tag_slot: 0x147,
                context_tag: ImageAddress::new(0xd00),
                principal_realm: 0xbc8,
                timers_callback: 0x288,
                provider_type: 0x30,
                provider_names: ImageAddress::new(0xe00),
                async_id: 0x38,
                object_wrapper: 0x28,
                nodedbg: std::array::from_fn(|at| ImageAddress::new(0xf00 + 8 * at as u64)),
                pool,
            }),
            ..runtime.clone()
        };
        assert_eq!(sealed_v8(Some(&other)), Some(other));
    }
    assert_eq!(sealed_v8(None), None);
}

#[test]
fn validation_rejects_a_v8_runtime_that_names_nothing() {
    let record = |problem: u32| V8RuntimeRecord {
        major: 14.into(),
        minor: 6.into(),
        build: 0.into(),
        patch: 0.into(),
        flags: 0.into(),
        reserved: 0.into(),
        problem: problem.into(),
        dispatch_kind: 0.into(),
        dispatch_reserved: 0.into(),
        dispatch_problem: u32::MAX.into(),
        dispatch_address: 0.into(),
        dispatch_offset: 0.into(),
        blob_problem: u32::MAX.into(),
        blob: [0.into(); 4],
        node_problem: u32::MAX.into(),
        node: [0.into(); 3],
        inspector_problem: u32::MAX.into(),
        inspector: [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 160, 2, 3, 4, 5].map(Into::into),
        tasks_problem: u32::MAX.into(),
        tasks: [0.into(); super::v8::NodeTasks::WORDS],
        entry_stack_problem: u32::MAX.into(),
        entry_stack: 0.into(),
        offsets: [u32::MAX.into(); super::v8::Field::COUNT],
        constants: [i64::MIN.into(); super::v8::Constant::COUNT],
    };

    let refusal = |records: Vec<V8RuntimeRecord>| {
        let mut builder = Builder::new(TARGET);
        builder.owned_table(records);
        builder.seal(Limits::default()).unwrap_err().to_string()
    };

    assert!(refusal(vec![record(7)]).contains("is no string"));
    assert!(refusal(vec![record(u32::MAX); 2]).contains("2 V8 runtimes"));
    let mut flagged = record(u32::MAX);
    flagged.flags = 2.into();
    assert!(refusal(vec![flagged]).contains("flags it does not define"));
    let mut bad_inspector = record(u32::MAX);
    bad_inspector.inspector[8] = 8.into();
    assert!(refusal(vec![bad_inspector]).contains("invalid Node inspector layout"));
    let mut bad_kind = record(u32::MAX);
    bad_kind.dispatch_kind = 3.into();
    assert!(refusal(vec![bad_kind]).contains("dispatch table of kind 3"));

    let mut strings = StringsBuilder::default();
    let problem = strings.push("no accessor").unwrap().0;
    let mut both = record(u32::MAX);
    both.blob = [8.into(); 4];
    both.blob_problem = problem.into();
    let mut builder = Builder::new(TARGET);
    builder.owned_table(vec![both]);
    builder.bytes(TableKind::Strings, strings.into_bytes());
    let refused = builder.seal(Limits::default()).unwrap_err().to_string();
    assert!(
        refused.contains("places its embedded blob and says it cannot"),
        "{refused}"
    );
}
