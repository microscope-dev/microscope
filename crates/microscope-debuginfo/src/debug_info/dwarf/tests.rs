use std::collections::BTreeMap;

use foldhash::HashMap;

use gimli::write::{
    Address, Dwarf as WriteDwarf, EndianVec, LineProgram, LineString, Sections, Unit,
};

use gimli::{Encoding, Format, LineEncoding, LittleEndian, Register};

use super::*;
use microscope_core::{LineSequenceId, SourceFileId, StatementFlags, StatementRow};
use std::fs;

fn elf_with_dwarf(
    address: u64,
    size: usize,
    sections: &Sections<EndianVec<LittleEndian>>,
) -> Vec<u8> {
    let mut debug = Vec::new();
    sections
        .for_each(|id, data| {
            if !data.slice().is_empty() {
                debug.push((id.name(), data.slice().to_vec(), 0));
            }
            Ok::<_, gimli::Error>(())
        })
        .expect("the sections");

    elf_with_sections(address, size, &debug)
}

fn elf_with_sections(address: u64, size: usize, debug: &[(&str, Vec<u8>, u64)]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut writer = object::write::elf::Writer::new(object::Endianness::Little, true, &mut bytes);
    let text = writer.add_section_name(b".text");
    let names: Vec<_> = debug
        .iter()
        .map(|(name, ..)| writer.add_section_name(name.as_bytes()))
        .collect();
    writer.reserve_file_header();
    writer.reserve_null_section_index();
    writer.reserve_section_index();
    for _ in debug {
        writer.reserve_section_index();
    }
    let code = writer.reserve(size, 16);
    let offsets: Vec<_> = debug
        .iter()
        .map(|(_, data, _)| writer.reserve(data.len(), 1))
        .collect();
    writer.reserve_shstrtab_section_index();
    writer.reserve_shstrtab();
    writer.reserve_section_headers();

    writer
        .write_file_header(&object::write::elf::FileHeader {
            os_abi: 0,
            abi_version: 0,
            e_type: object::elf::ET_DYN,
            e_machine: object::elf::EM_X86_64,
            e_entry: 0,
            e_flags: 0,
        })
        .expect("a header");
    writer.write_align(16);
    writer.write(&vec![0xc3; size]);
    for (_, data, _) in debug {
        writer.write(data);
    }
    writer.write_shstrtab();
    writer.write_null_section_header();
    writer.write_section_header(&object::write::elf::SectionHeader {
        name: Some(text),
        sh_type: object::elf::SHT_PROGBITS,
        sh_flags: u64::from(object::elf::SHF_ALLOC | object::elf::SHF_EXECINSTR),
        sh_addr: address,
        sh_offset: code as u64,
        sh_size: size as u64,
        sh_link: 0,
        sh_info: 0,
        sh_addralign: 16,
        sh_entsize: 0,
    });
    for ((name, (_, data, sh_flags)), offset) in names.into_iter().zip(debug).zip(offsets) {
        writer.write_section_header(&object::write::elf::SectionHeader {
            name: Some(name),
            sh_type: object::elf::SHT_PROGBITS,
            sh_flags: *sh_flags,
            sh_addr: 0,
            sh_offset: offset as u64,
            sh_size: data.len() as u64,
            sh_link: 0,
            sh_info: 0,
            sh_addralign: 1,
            sh_entsize: 0,
        });
    }
    writer.write_shstrtab_section_header();
    bytes
}

#[test]
fn a_compressed_section_is_read_only_within_its_claim_and_our_limits() {
    use crate::test_memory::memory_cap::{start_totals, stop_totals, totals};

    let compressed = |kind: u32, claim: u64, payload: &[u8]| {
        let mut data = Vec::new();
        data.extend_from_slice(&kind.to_le_bytes());
        data.extend_from_slice(&0_u32.to_le_bytes());
        data.extend_from_slice(&claim.to_le_bytes());
        data.extend_from_slice(&1_u64.to_le_bytes());
        data.extend_from_slice(payload);
        let flags = u64::from(object::elf::SHF_COMPRESSED);
        elf_with_sections(0x1000, 0x10, &[(".debug_info", data, flags)])
    };

    let zlib = |data: &[u8]| {
        use std::io::Write as _;
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
        encoder.write_all(data).expect("compress");
        encoder.finish().expect("compress")
    };

    let mut state = 1_u64;
    let noise: Vec<u8> = (0..2 << 20)
        .map(|_| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            state.to_le_bytes()[7]
        })
        .collect();

    let cases = [
        (
            "a zlib claim of 64 GiB",
            compressed(object::elf::ELFCOMPRESS_ZLIB, 64 << 30, &zlib(&[0; 4096])),
            LoadLimits::default(),
            "its .debug_info section claims to decompress to 68719476736 bytes from ",
        ),
        (
            "an honest claim past the file's limit",
            compressed(object::elf::ELFCOMPRESS_ZLIB, 2 << 20, &zlib(&noise)),
            LoadLimits {
                most_decompressed: 1 << 20,
                ..LoadLimits::default()
            },
            "its compressed sections claim to decompress to 2097152 bytes, more than the \
             1048576 one file may",
        ),
    ];

    for (case, elf, limits, expected) in cases {
        start_totals();
        let before = totals();
        let loaded = load_debug_info(
            Path::new("bomb"),
            &elf,
            microscope_core::ModuleImageId::new(0),
            &super::super::DebugFileSearch::default(),
            limits,
            None,
        );
        let used = totals().since(&before).allocated.bytes;
        stop_totals();

        let (info, _) = loaded.expect(case);
        let microscope_core::DebugInformation::Unusable { reason } = info.image.debug_information()
        else {
            panic!("{case}: {:?}", info.image.debug_information());
        };
        assert!(reason.starts_with(expected), "{case}: {reason}");
        assert!(used < 8 << 20, "{case}: {used} bytes");
    }
}

#[test]
fn code_sections_claiming_more_bytes_than_a_number_holds_still_load() {
    let code = u64::from(object::elf::SHF_ALLOC | object::elf::SHF_EXECINSTR);
    let mut elf = elf_with_sections(
        0x1000,
        0x10,
        &[
            (".text.a", vec![0xc3; 0x10], code),
            (".text.b", vec![0xc3; 0x10], code),
        ],
    );
    let headers = usize::try_from(u64::from_le_bytes(elf[0x28..0x30].try_into().unwrap())).unwrap();
    for section in [2, 3] {
        let size = headers + section * 64 + 0x20;
        elf[size..size + 8].copy_from_slice(&(1_u64 << 63).to_le_bytes());
    }

    load_debug_info(
        Path::new("claims"),
        &elf,
        microscope_core::ModuleImageId::new(0),
        &super::super::DebugFileSearch::default(),
        LoadLimits::default(),
        None,
    )
    .expect("a load");
}

#[test]
fn a_runtime_function_sized_past_the_address_space_still_loads() {
    use object::write;

    #[derive(Debug)]
    struct BuiltinExt;

    impl crate::extension::ImageExtension for BuiltinExt {
        fn tag(&self) -> crate::extension::ExtensionTag {
            crate::extension::ExtensionTag::new(*b"TESTEXT1")
        }

        fn schema_digest(&self) -> u128 {
            1
        }

        fn is_runtime_binary(&self, _: &dyn crate::extension::RuntimeProbe) -> bool {
            false
        }

        fn unwind_builtins(
            &self,
            _: &object::File<'_>,
            _: Option<&object::File<'_>>,
        ) -> Vec<AddressRange<ImageAddress>> {
            vec![AddressRange {
                start: ImageAddress::new(0x10),
                end: ImageAddress::new(0x20),
            }]
        }
    }

    let mut object = write::Object::new(
        object::BinaryFormat::Elf,
        object::Architecture::X86_64,
        object::Endianness::Little,
    );
    let text = object.add_section(Vec::new(), b".text".to_vec(), object::SectionKind::Text);
    object.append_section_data(text, &[0xc3; 0x100], 16);
    for (name, value, size) in [
        (b"Builtins_Abort".as_slice(), 0x10, 0x10),
        (b"PushAllRegistersAndIterateStack", 0x40, u64::MAX - 0x20),
    ] {
        object.add_symbol(write::Symbol {
            name: name.to_vec(),
            value,
            size,
            kind: object::SymbolKind::Text,
            scope: object::SymbolScope::Dynamic,
            weak: false,
            section: write::SymbolSection::Section(text),
            flags: object::SymbolFlags::None,
        });
    }

    let ext: Arc<dyn crate::extension::ImageExtension> = Arc::new(BuiltinExt);
    let search = super::super::DebugFileSearch::default().with_extensions(vec![ext]);
    load_debug_info(
        Path::new("runtime"),
        &object.write().unwrap(),
        microscope_core::ModuleImageId::new(0),
        &search,
        LoadLimits::default(),
        None,
    )
    .expect("a load");
}

#[test]
fn a_function_with_code_and_no_name_leaves_the_rest_loaded() {
    use gimli::write::AttributeValue;

    let encoding = Encoding {
        format: Format::Dwarf32,
        version: 4,
        address_size: 8,
    };
    let mut written = WriteDwarf::new();
    let id = written.units.add(Unit::new(encoding, LineProgram::none()));
    let unit = written.units.get_mut(id);
    let root = unit.root();
    unit.get_mut(root)
        .set(gimli::DW_AT_name, AttributeValue::String(b"a.c".to_vec()));
    unit.get_mut(root).set(
        gimli::DW_AT_language,
        AttributeValue::Language(gimli::DW_LANG_C99),
    );
    for (name, start) in [(None, 0x1000), (Some("named"), 0x1010)] {
        let die = unit.add(root, gimli::DW_TAG_subprogram);
        let entry = unit.get_mut(die);
        if let Some(name) = name {
            entry.set(gimli::DW_AT_name, AttributeValue::String(name.into()));
        }
        entry.set(
            gimli::DW_AT_low_pc,
            AttributeValue::Address(Address::Constant(start)),
        );
        entry.set(gimli::DW_AT_high_pc, AttributeValue::Udata(0x10));
    }
    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    written.write(&mut sections).expect("write test DWARF");

    let elf = elf_with_dwarf(0x1000, 0x20, &sections);
    let info = load_transient_bytes(
        Path::new("nameless"),
        &elf,
        microscope_core::ModuleImageId::new(0),
    )
    .expect("load");
    assert_eq!(
        info.image.debug_information(),
        microscope_core::DebugInformation::Loaded
    );
    let named = info.image.function_named("named").expect("named");
    assert_eq!(
        info.image
            .locate(ImageAddress::new(0x1018))
            .physical_instance
            .and_then(|instance| info.image.code_instance(instance))
            .map(crate::image::functions::CodeInstance::function),
        Some(named.id())
    );
    assert!(
        info.image
            .locate(ImageAddress::new(0x1008))
            .physical_instance
            .is_none()
    );
}

#[test]
fn a_slice_of_a_type_reached_through_a_pointer_to_it_names_its_element() {
    use gimli::write::{AttributeValue, Expression};

    let encoding = Encoding {
        format: Format::Dwarf32,
        version: 4,
        address_size: 8,
    };
    let mut written = WriteDwarf::new();
    let id = written.units.add(Unit::new(encoding, LineProgram::none()));
    let unit = written.units.get_mut(id);
    let root = unit.root();
    unit.get_mut(root)
        .set(gimli::DW_AT_name, AttributeValue::String(b"a.rs".to_vec()));
    unit.get_mut(root).set(
        gimli::DW_AT_language,
        AttributeValue::Language(gimli::DW_LANG_Rust),
    );

    let pointer = unit.add(root, gimli::DW_TAG_pointer_type);
    let remote = unit.add(root, gimli::DW_TAG_structure_type);
    let slice = unit.add(root, gimli::DW_TAG_structure_type);
    let usize = unit.add(root, gimli::DW_TAG_base_type);

    let entry = unit.get_mut(pointer);
    entry.set(
        gimli::DW_AT_name,
        AttributeValue::String(b"*const Remote".to_vec()),
    );
    entry.set(gimli::DW_AT_type, AttributeValue::UnitRef(remote));
    entry.set(gimli::DW_AT_byte_size, AttributeValue::Udata(8));

    let entry = unit.get_mut(usize);
    entry.set(gimli::DW_AT_name, AttributeValue::String(b"usize".to_vec()));
    entry.set(
        gimli::DW_AT_encoding,
        AttributeValue::Encoding(gimli::DW_ATE_unsigned),
    );
    entry.set(gimli::DW_AT_byte_size, AttributeValue::Udata(8));

    for (record, name, members) in [
        (remote, "Remote", &[("remotes", slice)][..]),
        (
            slice,
            "&[Remote]",
            &[("data_ptr", pointer), ("length", usize)][..],
        ),
    ] {
        let entry = unit.get_mut(record);
        entry.set(gimli::DW_AT_name, AttributeValue::String(name.into()));
        entry.set(gimli::DW_AT_byte_size, AttributeValue::Udata(16));
        for (offset, (member, ty)) in (0..).step_by(8).zip(members) {
            let die = unit.add(record, gimli::DW_TAG_member);
            let entry = unit.get_mut(die);
            entry.set(gimli::DW_AT_name, AttributeValue::String((*member).into()));
            entry.set(gimli::DW_AT_type, AttributeValue::UnitRef(*ty));
            entry.set(
                gimli::DW_AT_data_member_location,
                AttributeValue::Udata(offset),
            );
        }
    }

    let global = unit.add(root, gimli::DW_TAG_variable);
    let mut location = Expression::new();
    location.op_addr(Address::Constant(0x1000));
    let entry = unit.get_mut(global);
    entry.set(gimli::DW_AT_name, AttributeValue::String(b"FIRST".to_vec()));
    entry.set(gimli::DW_AT_type, AttributeValue::UnitRef(pointer));
    entry.set(gimli::DW_AT_location, AttributeValue::Exprloc(location));

    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    written.write(&mut sections).expect("write test DWARF");

    let elf = elf_with_dwarf(0x1000, 0x20, &sections);
    let info = load_transient_bytes(
        Path::new("remotes"),
        &elf,
        microscope_core::ModuleImageId::new(0),
    )
    .expect("load");
    let named = |name: &str| {
        info.image.types().find_map(|node| match node {
            microscope_core::TypeNode::Resolved(info) if info.name.as_ref() == name => Some(info),
            _ => None,
        })
    };

    let Some(microscope_core::TypeInfo {
        kind: microscope_core::TypeKind::Slice { element, .. },
        ..
    }) = named("&[Remote]")
    else {
        panic!("{:?}", info.image.types().collect::<Vec<_>>());
    };
    assert_eq!(
        Some(element.id),
        named("Remote").map(|remote| remote.reference.id)
    );
}

#[test]
fn type_signature_references_resolve_only_indexed_primary_dies() {
    let signature = gimli::DebugTypeSignature(0x1234_5678_9abc_def0);
    let key = DieKey {
        unit: 3,
        offset: 0x40,
    };

    let signatures = HashMap::from_iter([(signature, key)]);
    let units = Units::new(Vec::new());

    assert_eq!(
        die_reference_with_signatures(
            Some(gimli::AttributeValue::DebugTypesRef(signature)),
            0,
            &units,
            &signatures,
        )
        .expect("indexed signature"),
        Some(key)
    );
    assert!(matches!(
        die_reference_with_signatures(
            Some(gimli::AttributeValue::DebugTypesRef(
                gimli::DebugTypeSignature(7)
            )),
            0,
            &units,
            &signatures,
        ),
        Err(DwarfError::TypeSignatureMissing(7))
    ));
}

#[test]
fn relative_type_unit_source_paths_coalesce_only_with_a_unique_absolute_suffix() {
    let mut files = Files::default();
    let absolute = files.intern_suffix(PathBuf::from("/work/project/src/types.cpp"));
    assert_eq!(
        files.intern_suffix(PathBuf::from("src/types.cpp")),
        absolute
    );
    assert_eq!(files.paths().len(), 1);

    files.intern_suffix(PathBuf::from("/other/project/src/types.cpp"));
    let ambiguous_relative = files.intern_suffix(PathBuf::from("src/types.cpp"));
    assert_ne!(ambiguous_relative, absolute);
    assert_eq!(files.paths().len(), 3);
}

struct TestMemory {
    values: BTreeMap<VirtualAddress, u64>,
}

#[test]
fn line_loader_retains_unattributed_control_boundaries_and_equal_address_order() {
    let encoding = Encoding {
        format: Format::Dwarf32,
        version: 4,
        address_size: 8,
    };

    let mut program = LineProgram::new(
        encoding,
        LineEncoding::default(),
        LineString::String(b"/test".to_vec()),
        None,
        LineString::String(b"boundary.c".to_vec()),
        None,
    );
    let file = program.add_file(
        LineString::String(b"boundary.c".to_vec()),
        program.default_directory(),
        None,
    );
    program.begin_sequence(Some(Address::Constant(0x100)));
    program.row().file = file;
    program.row().line = 0;
    program.row().is_statement = false;
    program.row().prologue_end = true;
    program.generate_row();
    program.row().file = file;
    program.row().line = 10;
    program.row().is_statement = true;
    program.row().epilogue_begin = true;
    program.generate_row();
    program.end_sequence(4);

    let mut written = WriteDwarf::new();
    written.units.add(Unit::new(encoding, program));
    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    written.write(&mut sections).expect("write test DWARF");
    let dwarf = gimli::Dwarf::load(|id| {
        let bytes = sections.get(id).map(EndianVec::slice).unwrap_or_default();
        Ok::<_, gimli::Error>(EndianSlice::new(bytes, RunTimeEndian::Little))
    })
    .expect("read test DWARF");
    let dwarf = DwarfSet::from(dwarf);
    let mut headers = dwarf.units();
    let header = headers.next().unwrap().expect("one test unit");
    let unit = dwarf.unit(header).expect("read test unit");
    let mut files = Files::default();
    let mut tables = LineTables::default();

    let code = |start, end| {
        CodeRanges(vec![AddressRange {
            start: ImageAddress::new(start),
            end: ImageAddress::new(end),
        }])
    };

    load_lines(
        &dwarf,
        &unit,
        unit.line_program.as_ref(),
        &code(0x200, 0x300),
        &mut files,
        &mut tables,
    )
    .expect("load test line program");
    assert!(tables.rows.is_empty() && tables.ranges.is_empty());

    load_lines(
        &dwarf,
        &unit,
        unit.line_program.as_ref(),
        &code(0x100, 0x200),
        &mut files,
        &mut tables,
    )
    .expect("load test line program");
    let statements = tables.statement_rows();
    let lines = tables.line_entries();

    assert_eq!(statements.len(), 2);
    assert_eq!(statements[0].address, ImageAddress::new(0x100));
    assert_eq!(statements[0].ordinal, 0);
    assert!(statements[0].location.is_none());
    assert!(statements[0].flags.prologue_end());
    assert_eq!(statements[1].address, ImageAddress::new(0x100));
    assert_eq!(statements[1].ordinal, 1);
    assert_eq!(
        statements[1]
            .location
            .as_ref()
            .map(|location| location.line),
        LineNumber::new(10)
    );
    assert!(statements[1].flags.epilogue_begin());
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].range.start, ImageAddress::new(0x100));
    assert_eq!(lines[0].range.end, ImageAddress::new(0x104));
}

#[derive(Debug, Clone, Copy)]
struct ModelRow {
    advance: u64,
    line: u64,
    statement: bool,
}

#[derive(Debug, Clone)]
struct ModelSequence {
    rows: Vec<ModelRow>,
    tail: u64,
    in_code: bool,
}

fn model_sequence_start(index: usize) -> u64 {
    0x1000 * (index as u64 + 1)
}

fn load_model_lines(version: u16, sequences: &[ModelSequence]) -> LineTables {
    let encoding = Encoding {
        format: Format::Dwarf32,
        version,
        address_size: 8,
    };

    let mut program = LineProgram::new(
        encoding,
        LineEncoding::default(),
        LineString::String(b"/test".to_vec()),
        None,
        LineString::String(b"model.c".to_vec()),
        None,
    );
    let file = program.add_file(
        LineString::String(b"model.c".to_vec()),
        program.default_directory(),
        None,
    );

    let mut column = 0;
    for (index, sequence) in sequences.iter().enumerate() {
        program.begin_sequence(Some(Address::Constant(model_sequence_start(index))));
        let mut offset = 0;
        for row in &sequence.rows {
            offset += row.advance;
            column += 1;
            program.row().address_offset = offset;
            program.row().file = file;
            program.row().line = row.line;
            program.row().column = column;
            program.row().is_statement = row.statement;
            program.generate_row();
        }
        program.end_sequence(offset + sequence.tail);
    }

    let mut written = WriteDwarf::new();
    written.units.add(Unit::new(encoding, program));
    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    written.write(&mut sections).expect("write test DWARF");
    let dwarf = gimli::Dwarf::load(|id| {
        let bytes = sections.get(id).map(EndianVec::slice).unwrap_or_default();
        Ok::<_, gimli::Error>(EndianSlice::new(bytes, RunTimeEndian::Little))
    })
    .expect("read test DWARF");
    let dwarf = DwarfSet::from(dwarf);
    let header = dwarf.units().next().unwrap().expect("one test unit");
    let unit = dwarf.unit(header).expect("read test unit");

    let code = CodeRanges(
        sequences
            .iter()
            .enumerate()
            .filter(|(_, sequence)| sequence.in_code)
            .map(|(index, sequence)| {
                let start = model_sequence_start(index);
                let length = sequence.rows.iter().map(|row| row.advance).sum::<u64>();
                AddressRange {
                    start: ImageAddress::new(start),
                    end: ImageAddress::new(start + length + sequence.tail + 1),
                }
            })
            .collect(),
    );

    let mut tables = LineTables::default();
    load_lines(
        &dwarf,
        &unit,
        unit.line_program.as_ref(),
        &code,
        &mut Files::default(),
        &mut tables,
    )
    .expect("load test line program");
    tables
}

fn loaded_ranges(tables: &LineTables) -> Vec<(u64, u64, u64, bool)> {
    tables
        .ranges
        .iter()
        .map(|range| {
            let row = tables.row(range.row.get() as usize);
            (
                range.start.get(),
                range.end.get(),
                row.column,
                range.statement != 0,
            )
        })
        .collect()
}

fn model_ranges(sequences: &[ModelSequence]) -> Vec<(u64, u64, u64, bool)> {
    let mut ranges = Vec::new();
    let mut column = 0;
    for (index, sequence) in sequences.iter().enumerate() {
        let start = model_sequence_start(index);
        let mut rows = Vec::new();
        let mut offset = 0;
        for row in &sequence.rows {
            offset += row.advance;
            column += 1;
            rows.push((start + offset, column, *row));
        }

        let end = start + offset + sequence.tail;
        if !sequence.in_code {
            continue;
        }

        let groups = rows
            .chunk_by(|left, right| left.0 == right.0)
            .collect::<Vec<_>>();
        for (at, group) in groups.iter().enumerate() {
            let address = group[0].0;
            let next = groups.get(at + 1).map_or(end, |next| next[0].0);
            let after = group
                .iter()
                .rposition(|(_, _, row)| row.line == 0)
                .map_or(0, |last| last + 1);
            let counted = &group[after..];
            let Some(last) = counted.last() else {
                continue;
            };

            if address < next {
                let location = counted
                    .iter()
                    .rev()
                    .find(|(_, _, row)| row.statement)
                    .unwrap_or(last);
                let statement = counted.iter().any(|(_, _, row)| row.statement);
                ranges.push((address, next, location.1, statement));
            }
        }
    }

    ranges
}

#[test]
fn a_line_0_row_after_a_statement_at_one_address_leaves_it_without_a_line() {
    let row = |advance, line, statement| ModelRow {
        advance,
        line,
        statement,
    };
    let sequence = ModelSequence {
        rows: vec![row(0, 7, true), row(0, 0, false), row(4, 8, true)],
        tail: 4,
        in_code: true,
    };

    let tables = load_model_lines(5, std::slice::from_ref(&sequence));
    assert_eq!(loaded_ranges(&tables), [(0x1004, 0x1008, 3, true)]);
}

fn model_sequence() -> impl proptest::strategy::Strategy<Value = ModelSequence> {
    use proptest::prelude::*;

    let row = (
        prop_oneof![3 => Just(0_u64), 2 => 1_u64..5],
        prop_oneof![1 => Just(0_u64), 3 => 1_u64..6],
        any::<bool>(),
    )
        .prop_map(|(advance, line, statement)| ModelRow {
            advance,
            line,
            statement,
        });

    (
        proptest::collection::vec(row, 1..12),
        prop_oneof![1 => Just(0_u64), 3 => 1_u64..5],
        prop_oneof![1 => Just(false), 4 => Just(true)],
    )
        .prop_map(|(rows, tail, in_code)| ModelSequence {
            rows,
            tail,
            in_code,
        })
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

    /// Line ranges are what the model above says, they never overlap,
    /// and a sequence outside the image's code leaves no rows.
    #[test]
    fn line_ranges_follow_the_rows_at_each_address(
        version in proptest::sample::select(vec![4_u16, 5]),
        sequences in proptest::collection::vec(model_sequence(), 1..4),
    ) {
        let tables = load_model_lines(version, &sequences);
        let ranges = loaded_ranges(&tables);
        proptest::prop_assert_eq!(&ranges, &model_ranges(&sequences));

        let mut sorted = ranges;
        sorted.sort_unstable();
        for pair in sorted.windows(2) {
            proptest::prop_assert!(pair[0].1 <= pair[1].0, "{:x?} overlap", pair);
        }

        let rows = sequences
            .iter()
            .filter(|sequence| sequence.in_code)
            .map(|sequence| sequence.rows.len() + 1)
            .sum::<usize>();
        proptest::prop_assert_eq!(tables.rows.len(), rows);
    }
}

fn analyzed_entry_row(address: u64, line: u64, sequence: u32, ordinal: u32) -> StatementRow {
    StatementRow {
        address: ImageAddress::new(address),
        operation_index: 0,
        location: Some(SourceLocation {
            file: SourceFileId::new(0),
            line: LineNumber::new(line).expect("nonzero test line"),
            column: None,
        }),
        discriminator: 0,
        flags: StatementFlags::empty().with_statement(true),
        isa: 0,
        sequence: LineSequenceId::new(sequence),
        ordinal,
    }
}

#[test]
fn analyzed_entry_skips_the_signature_line_within_one_sequence() {
    let row = analyzed_entry_row;
    for (rows, expected) in [
        (
            [
                row(0x100, 10, 0, 0),
                row(0x110, 10, 0, 1),
                row(0x120, 11, 0, 2),
            ],
            Some(0x120),
        ),
        (
            [
                row(0x100, 10, 0, 0),
                row(0x100, 50, 1, 0),
                row(0x120, 11, 0, 1),
            ],
            None,
        ),
        (
            [
                row(0x100, 10, 0, 0),
                row(0x110, 50, 1, 0),
                row(0x120, 11, 0, 1),
            ],
            Some(0x120),
        ),
    ] {
        let mut rows = rows;
        rows.sort_by_key(|row| (row.sequence, row.ordinal));
        let tables = crate::image::lines::from_statement_rows(&rows);
        assert_eq!(
            first_distinct_source_statement(
                &tables.statements_by_address(),
                AddressRange {
                    start: ImageAddress::new(0x100),
                    end: ImageAddress::new(0x130),
                },
                ImageAddress::new(0x100),
            ),
            expected.map(ImageAddress::new)
        );
    }
}

impl MemoryReader for TestMemory {
    fn read_u64(&mut self, address: VirtualAddress) -> Option<u64> {
        self.values.get(&address).copied()
    }
}

const TEST_ENCODING: Encoding = Encoding {
    format: Format::Dwarf32,
    version: 4,
    address_size: 8,
};

#[test]
fn register_rules_distinguish_locations_values_and_frozen_registers() {
    let dwarf = DwarfRegister::new;
    let current = RegisterFile::new([(dwarf(1), 100), (dwarf(2), 200), (dwarf(3), 300)]);
    let mut caller = current.clone();
    let mut memory = TestMemory {
        values: [(0xff8, 0xfeed), (0x64, 0xbeef)]
            .into_iter()
            .map(|(address, value)| (VirtualAddress::new(address), value))
            .collect(),
    };

    let expressions: [&[u8]; 5] = [
        &[0x38, 0x1c],
        &[0x40, 0x22],
        &[0x31, 0x22, 0x9f],
        &[0x71, 0x00],
        &[0x9f],
    ];
    let bytes = expressions.concat();
    let section = EhFrame::new(&bytes, RunTimeEndian::Little);
    let mut offset = 0;
    let [below, above, stack_value, through_register, malformed] = expressions.map(|bytes| {
        let expression = UnwindExpression {
            offset,
            length: bytes.len(),
        };

        offset += bytes.len();
        expression
    });
    let mut apply = |caller: &mut RegisterFile, cfa, register, rule| {
        RuleContext {
            current: &current,
            cfa: VirtualAddress::new(cfa),
            section: &section,
            encoding: TEST_ENCODING,
        }
        .apply(caller, &mut memory, dwarf(register), &rule)
    };

    for (register, rule) in [
        (1, RegisterRule::Constant(999)),
        (4, RegisterRule::Register(Register(1))),
        (5, RegisterRule::Offset(-8)),
        (6, RegisterRule::ValOffset(-8)),
        (3, RegisterRule::Undefined),
        (7, RegisterRule::Expression(below)),
        (8, RegisterRule::ValExpression(above)),
        (9, RegisterRule::ValExpression(stack_value)),
        (10, RegisterRule::Expression(through_register)),
    ] {
        apply(&mut caller, 0x1000, register, rule).unwrap();
    }

    assert_eq!(caller.get(dwarf(1)), Some(999));
    assert_eq!(
        caller.get(dwarf(4)),
        Some(100),
        "rule read mutated caller state"
    );
    assert_eq!(caller.get(dwarf(5)), Some(0xfeed));
    assert_eq!(caller.get(dwarf(6)), Some(0xff8));
    assert_eq!(caller.get(dwarf(3)), None);
    assert_eq!(caller.get(dwarf(7)), Some(0xfeed));
    assert_eq!(caller.get(dwarf(8)), Some(0x1010));
    assert_eq!(caller.get(dwarf(9)), Some(0x1001));
    assert_eq!(
        caller.get(dwarf(10)),
        Some(0xbeef),
        "expressions read the callee's registers"
    );
    assert_eq!(
        apply(&mut caller, 0x1000, 11, RegisterRule::Expression(malformed)),
        Err(UnwindTermination::CorruptUnwindInfo {
            description: "register expression: a value where a saved register's address \
                          belongs"
                .into(),
        })
    );

    for (cfa, rule, failure) in [
        (
            0,
            RegisterRule::Offset(-1),
            UnwindTermination::InvalidCaller {
                description: "saved-register address overflow".into(),
            },
        ),
        (
            0x1000,
            RegisterRule::Offset(0),
            UnwindTermination::MemoryReadFailed {
                address: VirtualAddress::new(0x1000),
            },
        ),
        (
            0,
            RegisterRule::Register(Register(9)),
            UnwindTermination::RegisterUnavailable {
                register: "DWARF register 9".into(),
            },
        ),
    ] {
        assert_eq!(apply(&mut caller, cfa, 1, rule), Err(failure));
    }
}

#[test]
fn unwind_expressions_reject_non_default_address_spaces() {
    let bytes = [0x30, 0x31, 0x18];
    let section = EhFrame::new(&bytes, RunTimeEndian::Little);
    let expression = UnwindExpression {
        offset: 0usize,
        length: bytes.len(),
    };

    let registers = RegisterFile::new([]);
    let mut memory = TestMemory {
        values: BTreeMap::new(),
    };

    assert!(matches!(
        evaluate_unwind_expression(
            &expression,
            &section,
            TEST_ENCODING,
            &registers,
            &mut memory,
            None,
            "CFA",
        ),
        Err(UnwindTermination::UnsupportedUnwindInfo { feature })
            if &*feature == "CFA expression: non-default memory address space"
    ));
}

fn check_fde_index<'data, S: UnwindSection<Reader<'data>>>(
    section: &S,
    bases: &BaseAddresses,
    index: crate::image::unwind::FdeLookup<'_>,
    extra: &[u64],
) {
    use crate::image::unwind::FdeMiss;

    let mut probes = vec![0, u64::MAX];
    probes.extend(extra);
    for fde in index.entries {
        let (start, end) = (fde.start.get(), fde.end.get());
        probes.extend([start.wrapping_sub(1), start, start + 1, end - 1, end]);
    }

    let mut open = probes
        .iter()
        .copied()
        .collect::<std::collections::BTreeSet<_>>();
    let mut found = std::collections::BTreeMap::new();
    let mut entries = section.entries(bases);
    let failure = loop {
        let partial = match entries.next() {
            Ok(Some(gimli::CieOrFde::Fde(partial))) => partial,
            Ok(Some(gimli::CieOrFde::Cie(_))) => continue,
            Ok(None) => break None,
            Err(error) => break Some(error),
        };

        let fde = match partial.parse(S::cie_from_offset) {
            Ok(fde) => fde,
            Err(error) => break Some(error),
        };

        let contained = open
            .range(fde.initial_address()..)
            .take_while(|&&address| fde.contains(address))
            .copied()
            .collect::<Vec<_>>();
        for address in contained {
            open.remove(&address);
            found.insert(address, fde.offset());
        }
    };

    for address in probes {
        let walk = found.get(&address).copied().ok_or_else(|| {
            failure
                .filter(|&error| error != gimli::Error::NoUnwindInfoForAddress)
                .map(|error| error.to_string())
        });
        let indexed = index.lookup(address).map_err(|miss| match miss {
            FdeMiss::NoEntry => None,
            FdeMiss::Malformed(error) => Some(error.to_owned()),
        });
        assert_eq!(indexed, walk, "address {address:#x}");
    }
}

#[test]
fn every_number_of_workers_loads_the_same_image() {
    let mut rewalked = 0;

    for fixture in [
        "containers-cpp-clang-o2",
        "containers-rust-o2",
        "tokio-server-1.51-o3",
        "values-go-o0",
        "containers-zig-self-hosted",
        "callers-go-stripped",
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs")
            .join(fixture);
        let data = fs::read(&path).expect("run `just build-test-programs`");
        let load_with = |jobs, limits| {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(jobs)
                .build()
                .expect("a pool");
            let (info, _) = pool
                .install(|| {
                    load_debug_info(
                        &path,
                        &data,
                        microscope_core::ModuleImageId::new(0),
                        &super::super::DebugFileSearch::default(),
                        limits,
                        None,
                    )
                })
                .expect("load the fixture");

            info.image.image_bytes().to_vec()
        };

        let load = |jobs| load_with(jobs, LoadLimits::default());
        let serial = load(1);

        let waiting = LoadLimits {
            walk_ahead: 1,
            ..LoadLimits::default()
        };

        assert!(
            load_with(8, waiting) == serial,
            "{fixture} differs walking one unit ahead"
        );
        assert!(!serial.is_empty(), "{fixture}");
        let recording = microscope_infra::timings::Recording::start(
            microscope_infra::timings::Options::default(),
        )
        .expect("no other recording");
        let apart = load(8);
        let report = recording.finish().unwrap();
        assert!(apart == serial, "{fixture} differs with 8 workers");
        assert_eq!(
            report.counters.get("units_walked_in_order"),
            None,
            "{fixture} walks its units apart with 8 workers"
        );
        rewalked += report
            .counters
            .get("units_rewalked_in_order")
            .copied()
            .unwrap_or(0);
    }

    assert!(
        rewalked > 0,
        "some fixture walks a unit in order after its types differ"
    );
}

#[test]
fn plt_stubs_unwind_to_their_callers_without_call_frame_information() {
    for (fixture, stub, offsets) in [
        ("disassembly-gcc-mold", "printf@plt", &[0, 6][..]),
        ("disassembly-gcc-mold", "__cxa_finalize@plt", &[0]),
    ] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs")
            .join(fixture);
        let data = fs::read(&path).expect("run `just build-test-programs`");
        let (info, _) = load_debug_info(
            &path,
            &data,
            microscope_core::ModuleImageId::new(0),
            &super::super::DebugFileSearch::default(),
            LoadLimits::default(),
            None,
        )
        .expect("the fixture loads");
        let start = info
            .image
            .symbols_named(stub)
            .next()
            .unwrap_or_else(|| panic!("{fixture}'s {stub}"))
            .address()
            .get();
        let stack = 0x7fff_0000;
        let mut memory = TestMemory {
            values: std::iter::once((VirtualAddress::new(stack), 0x1234)).collect(),
        };

        for offset in offsets {
            let address = ImageAddress::new(start + offset);
            let registers = RegisterFile::new([
                (crate::unwind::STACK_POINTER, stack),
                (crate::unwind::PROGRAM_COUNTER, address.get()),
                (DwarfRegister::new(3), 0xb),
                (DwarfRegister::new(0), 0xa),
            ]);
            let step = info
                .unwind
                .unwind(address, &registers, &mut memory)
                .unwrap_or_else(|end| panic!("{fixture}: {stub}+{offset}: {end}"));
            assert_eq!(step.cfa, VirtualAddress::new(stack + 8), "{stub}+{offset}");
            assert_eq!(
                info.unwind.cfa(address, &registers, &mut memory),
                Ok(step.cfa)
            );
            assert_eq!(
                step.registers.get(crate::unwind::PROGRAM_COUNTER),
                Some(0x1234)
            );
            assert_eq!(
                step.registers.get(crate::unwind::STACK_POINTER),
                Some(stack + 8)
            );
            assert_eq!(
                step.registers.get(DwarfRegister::new(3)),
                Some(0xb),
                "rbx survives a call"
            );
            assert_eq!(
                step.registers.get(DwarfRegister::new(0)),
                None,
                "rax need not"
            );
        }

        let header = info
            .image
            .sections()
            .iter()
            .find(|section| &*section.name == ".plt")
            .expect("a .plt")
            .range
            .start;
        let registers = RegisterFile::new([
            (crate::unwind::STACK_POINTER, stack),
            (crate::unwind::PROGRAM_COUNTER, header.get()),
        ]);
        assert!(
            matches!(
                info.unwind.unwind(header, &registers, &mut memory),
                Err(UnwindTermination::NoUnwindInfo { .. })
            ),
            "{fixture}'s .plt header"
        );
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "a budget too small for anything, then one for the locals alone"
)]
fn a_load_past_its_budget_leaves_its_locals_out_and_keeps_the_rest() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs/tokio-std-async-o0");
    let data = fs::read(&path).expect("run `just build-test-programs`");
    let load = |floor| {
        load_debug_info(
            &path,
            &data,
            microscope_core::ModuleImageId::new(0),
            &super::super::DebugFileSearch::default(),
            LoadLimits {
                per_input_byte: 0,
                floor,
                ..LoadLimits::default()
            },
            None,
        )
        .expect("a load")
        .0
    };

    let full = load(u64::MAX);
    assert_eq!(
        full.image.debug_information(),
        microscope_core::DebugInformation::Loaded
    );

    let over = load(64 << 10);
    let microscope_core::DebugInformation::Unusable { reason } = over.image.debug_information()
    else {
        panic!("{:?}", over.image.debug_information());
    };
    assert!(
        ["types", "data objects", "symbolic names"]
            .iter()
            .any(|what| reason.starts_with(&format!(
                "the debug information needs more than its load budget of {} bytes: {what} \
                 asked for ",
                64 << 10
            ))),
        "{reason}"
    );
    assert_eq!(over.image.functions().len(), 0);
    assert_ne!(over.image.symbols().count(), 0, "its symbols describe it");

    let (mut small, mut large) = (64_u64 << 10, 1 << 32);
    let partial = loop {
        assert!(small + 1 < large, "no budget leaves out only the locals");
        let floor = (small.isqrt() * large.isqrt()).clamp(small + 1, large - 1);
        let info = load(floor);
        match info.image.debug_information() {
            microscope_core::DebugInformation::Loaded => large = floor,
            microscope_core::DebugInformation::Unusable { .. } => small = floor,
            _ => break info,
        }
    };

    let microscope_core::DebugInformation::Incomplete { reason } =
        partial.image.debug_information()
    else {
        panic!("{:?}", partial.image.debug_information());
    };

    assert!(
        reason.starts_with("its locals and parameters were left out, as the debug information needs more than its load budget of "),
        "{reason}"
    );
    assert_eq!(partial.image.locals_left_out(), Some(reason.clone()));
    assert_eq!(full.image.locals_left_out(), None);
    let coroutines = |info: &DebugInfo| {
        info.image
            .functions()
            .filter(|function| function.coroutine().is_some())
            .count()
    };

    assert_ne!(coroutines(&full), 0);
    assert_eq!(coroutines(&partial), coroutines(&full));
    assert_eq!(
        partial.image.functions().len(),
        full.image.functions().len()
    );
    assert_eq!(
        partial.image.statement_rows().count(),
        full.image.statement_rows().count()
    );
    assert_ne!(partial.image.globals().count(), 0);
    assert_eq!(
        partial.image.globals().count(),
        full.image.globals().count()
    );

    let run = full
        .image
        .functions_named("run")
        .find(|function| {
            function
                .linkage_name()
                .is_some_and(|name| name.contains("std_async"))
        })
        .and_then(|function| function.instances().next())
        .expect("the fixture's run");
    let address = run.ranges().next().expect("run's code").start;
    let line = |info: &DebugInfo| info.image.source_location(address).map(|at| at.line);
    assert!(line(&full).is_some());
    assert_eq!(line(&partial), line(&full));
    let visible = |info: &DebugInfo| info.variables.visible_object(address, None, "tasks");
    assert!(visible(&full).is_ok(), "{:?}", visible(&full).err());
    assert!(
        matches!(
            visible(&partial),
            Err(microscope_core::Error::LocalsLeftOut(ref why)) if *why == reason
        ),
        "{:?}",
        visible(&partial)
    );
}

#[test]
fn indexed_fde_lookups_match_a_walk_of_real_sections() {
    let mut indexed = 0;
    let mut truncations = 0;
    for fixture in ["basic", "containers-cpp-gcc-o2", "callers-go"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs")
            .join(fixture);
        let data = fs::read(&path).expect("run `just build-test-programs`");
        let object = object::File::parse(&*data).expect("ELF");
        let target = target_description(&object).expect("target");
        let unwind = load_unwind_info(
            &object,
            None,
            target,
            Vec::new(),
            None,
            LoadLimits::default().most_decompressed,
            false,
            &[],
        )
        .expect("CFI");
        let sections = UnwindSections::of(&unwind, target.architecture);
        check_fde_index(
            &sections.eh_frame(),
            &sections.bases,
            unwind.eh_frame_index.lookup(),
            &[],
        );
        check_fde_index(
            &sections.debug_frame(),
            &sections.bases,
            unwind.debug_frame_index.lookup(),
            &[],
        );
        indexed += unwind.eh_frame_index.entries.len() + unwind.debug_frame_index.entries.len();

        let info = load_bytes(
            &path,
            &data,
            microscope_core::ModuleImageId::new(0),
            &super::super::DebugFileSearch::default(),
        )
        .expect("load the fixture");
        let view = crate::image::unwind::UnwindView::new(info.image.tables());
        let kept = UnwindSections::in_image(view, info.image.target().architecture);
        check_fde_index(&kept.eh_frame(), &kept.bases, view.eh_frame_index(), &[]);
        check_fde_index(
            &kept.debug_frame(),
            &kept.bases,
            view.debug_frame_index(),
            &[],
        );
        assert_eq!(view.eh_frame_index().entries, unwind.eh_frame_index.entries);

        let probes: Vec<u64> = unwind
            .function_ranges()
            .iter()
            .map(|range| range.start.get())
            .collect();
        let mut eh_frame = EhFrame::new(
            &unwind.eh_frame[..unwind.eh_frame.len() / 2],
            RunTimeEndian::Little,
        );
        eh_frame.set_address_size(8);
        let debug_frame = DebugFrame::new(
            &unwind.debug_frame[..unwind.debug_frame.len() / 2],
            RunTimeEndian::Little,
        );
        let index = fde_index(&eh_frame, &sections.bases);
        truncations += usize::from(index.first_error.is_some());
        check_fde_index(&eh_frame, &sections.bases, index.lookup(), &probes);
        let index = fde_index(&debug_frame, &sections.bases);
        truncations += usize::from(index.first_error.is_some());
        check_fde_index(&debug_frame, &sections.bases, index.lookup(), &probes);
    }

    assert!(indexed > 1000, "the fixtures describe {indexed} functions");
    assert!(
        truncations >= 2,
        "only {truncations} sections ended mid-entry"
    );
}

#[test]
fn an_epilogue_that_restored_its_callers_registers_unwinds_from_a_samples_copy() {
    use gimli::write::CallFrameInstruction;

    let mut code = vec![
        0x55, 0x48, 0x89, 0xe5, 0x53, 0x48, 0x8b, 0x5d, 0xf8, 0xc9, 0x31, 0xd2, 0x31, 0xc9, 0xc3,
    ];
    let handler = [
        0x55, 0x48, 0x89, 0xe5, 0x48, 0x83, 0xec, 0x30, 0x48, 0x83, 0xc4, 0x30, 0x5d, 0x49, 0x81,
        0x3c, 0xc0, 0x40, 0x1d, 0xa0, 0x01, 0x0f, 0x84, 0x00, 0x10, 0x00, 0x00, 0x41, 0xff, 0x24,
        0xc0,
    ];
    let (start, dispatch) = (0x1000, 0x2000);
    let mut cie = gimli::write::CommonInformationEntry::new(TEST_ENCODING, 1, -8, Register(16));
    cie.add_instruction(CallFrameInstruction::Cfa(Register(7), 8));
    cie.add_instruction(CallFrameInstruction::Offset(Register(16), -8));
    let mut table = gimli::write::FrameTable::default();
    let cie = table.add_cie(cie);
    let frame = |at: u64, length: usize, instructions: &[(u32, CallFrameInstruction)]| {
        let length = u32::try_from(length).expect("short");
        let mut fde = gimli::write::FrameDescriptionEntry::new(Address::Constant(at), length);
        for (offset, instruction) in instructions {
            fde.add_instruction(*offset, instruction.clone());
        }
        fde
    };
    let set_up = [
        (1, CallFrameInstruction::CfaOffset(16)),
        (1, CallFrameInstruction::Offset(Register(6), -16)),
        (4, CallFrameInstruction::CfaRegister(Register(6))),
    ];
    let mut malloc = set_up.to_vec();
    malloc.push((5, CallFrameInstruction::Offset(Register(3), -24)));
    malloc.push((10, CallFrameInstruction::Cfa(Register(7), 8)));
    table.add_fde(cie, frame(start, code.len(), &malloc));
    let mut freed = set_up.to_vec();
    freed.push((13, CallFrameInstruction::Cfa(Register(7), 8)));
    table.add_fde(cie, frame(dispatch, handler.len(), &freed));
    let mut written = gimli::write::DebugFrame(EndianVec::new(LittleEndian));
    table.write_debug_frame(&mut written).expect("write");
    let bytes = written.0.into_vec();
    let section = DebugFrame::new(&bytes, RunTimeEndian::Little);
    let bases = BaseAddresses::default();

    let range = |from, to| AddressRange {
        start: ImageAddress::new(from),
        end: ImageAddress::new(to),
    };
    assert_eq!(
        restored_returns(&section, &bases, &[(start, &code), (dispatch, &handler)]),
        [
            (range(start + 10, start + 15), 0x3f),
            (range(dispatch + 13, dispatch + 27), 2),
        ]
    );

    let stack = 0x7fff_0000;
    let registers = RegisterFile::new([
        (crate::unwind::STACK_POINTER, stack),
        (crate::unwind::PROGRAM_COUNTER, start + 12),
        (DwarfRegister::new(6), 0xf00d),
        (DwarfRegister::new(3), 0xb0b),
    ]);
    let copy = || TestMemory {
        values: std::iter::once((VirtualAddress::new(stack), 0x4242)).collect(),
    };
    let index = fde_index(&section, &bases);
    let unwind = |restored, memory: &mut TestMemory| {
        unwind_from_section(
            &section,
            index.lookup(),
            &bases,
            ImageAddress::new(start + 12),
            &registers,
            (&crate::unwind::CALL_CLOBBERED_REGISTERS, restored),
            memory,
        )
        .expect("a caller")
    };
    let kept = |step: &UnwindStep| {
        [6, 3, 16].map(|register| step.registers.get(DwarfRegister::new(register)))
    };

    let step = unwind(0x3f, &mut copy());
    assert_eq!(step.cfa, VirtualAddress::new(stack + 8));
    assert_eq!(kept(&step), [Some(0xf00d), Some(0xb0b), Some(0x4242)]);
    assert_eq!(
        kept(&unwind(2, &mut copy())),
        [Some(0xf00d), None, Some(0x4242)]
    );
    assert_eq!(kept(&unwind(0, &mut copy())), [None, None, Some(0x4242)]);

    let mut live = copy();
    live.values.insert(VirtualAddress::new(stack - 8), 0xbeef);
    live.values.insert(VirtualAddress::new(stack - 16), 0xcafe);
    assert_eq!(
        kept(&unwind(0x3f, &mut live)),
        [Some(0xbeef), Some(0xcafe), Some(0x4242)]
    );

    code[13] = 0xdb;
    assert_eq!(
        restored_returns(&section, &bases, &[(start, &code)]),
        [(range(start + 10, start + 14), 2)]
    );
}

#[test]
fn indexed_fde_lookups_follow_section_order() {
    let mut table = gimli::write::FrameTable::default();
    let cie = table.add_cie(gimli::write::CommonInformationEntry::new(
        Encoding {
            format: Format::Dwarf32,
            version: 1,
            address_size: 8,
        },
        1,
        -8,
        Register(16),
    ));
    for (start, length) in [
        (0x1000, 0x100),
        (0x1080, 0x180),
        (0x0f00, 0x1100),
        (0x1100, 0),
        (0x1040, 0x10),
        (0x3000, 0x100),
    ] {
        table.add_fde(
            cie,
            gimli::write::FrameDescriptionEntry::new(Address::Constant(start), length),
        );
    }

    let mut written = gimli::write::DebugFrame(EndianVec::new(LittleEndian));
    table.write_debug_frame(&mut written).expect("write");
    let mut bytes = written.0.into_vec();
    let bases = BaseAddresses::default();
    let section = DebugFrame::new(&bytes, RunTimeEndian::Little);
    let index = fde_index(&section, &bases);
    assert_eq!(index.entries.len(), 5);
    check_fde_index(&section, &bases, index.lookup(), &[0x1050, 0x1150, 0x1fff]);

    let mut offsets: Vec<usize> = index
        .entries
        .iter()
        .map(|fde| fde.value.get() as usize)
        .collect();
    offsets.sort_unstable();
    let second = offsets[1];
    bytes[second + 4..second + 8].copy_from_slice(&0x7fff_0000_u32.to_le_bytes());
    let section = DebugFrame::new(&bytes, RunTimeEndian::Little);
    let index = fde_index(&section, &bases);
    assert!(index.first_error.is_some());
    check_fde_index(
        &section,
        &bases,
        index.lookup(),
        &[0x1050, 0x1150, 0x1fff, 0x3050],
    );
}

#[test]
fn loading_a_large_program_allocates_in_proportion_to_its_debug_information() {
    use crate::test_memory::memory_cap::{start_totals, stop_totals, totals};
    use object::{Object, ObjectSection};

    for fixture in ["gofmt-go-o0", "gofmt-go-o2"] {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .join("build/test-programs")
            .join(fixture);
        let data = fs::read(&path).expect("run `just build-test-programs`");
        let object = object::File::parse(&*data).expect("ELF");
        let debug = object
            .sections()
            .filter(|section| section.name().is_ok_and(|name| name.starts_with(".debug_")))
            .map(|section| {
                section
                    .compressed_data()
                    .expect("a section")
                    .uncompressed_size
            })
            .sum::<u64>();

        start_totals();
        let before = totals();
        let info = load_bytes(
            &path,
            &data,
            microscope_core::ModuleImageId::new(0),
            &super::super::DebugFileSearch::default(),
        )
        .expect("load");
        let used = totals().since(&before).allocated;
        stop_totals();
        let (blocks, bytes) = (used.blocks, used.bytes);
        assert!(info.image.functions().len() > 4000, "{fixture}");
        let work = format!("{fixture}: {debug} debug bytes: {blocks} blocks, {bytes} bytes");
        assert!(blocks <= debug * 7 / 10, "{work}");
        assert!(bytes <= debug * 150, "{work}");
    }
}

#[test]
fn async_bodies_link_by_name_to_the_one_coroutine_they_run() {
    let function = |id: u32, coroutine: Option<u32>| FunctionInfo {
        id: FunctionId::new(id),
        name: "body".into(),
        linkage_name: None,
        declaration: None,
        language: SourceLanguage::Rust,
        role: microscope_core::CodeRole::Ordinary,
        enclosing: None,
        coroutine: coroutine.map(microscope_core::TypeId::new),
        generics: Arc::from([]),
        main_subprogram: false,
    };
    let coroutine_type = |id: u32, path: &[&str], name: &str| {
        microscope_core::TypeNode::Resolved(microscope_core::TypeInfo {
            reference: microscope_core::TypeReference {
                image: microscope_core::ModuleImageId::new(0),
                id: microscope_core::TypeId::new(id),
            },
            name: name.into(),
            byte_size: Some(16),
            kind: microscope_core::TypeKind::Opaque {
                description: "a coroutine".into(),
            },
            identity: Some(Arc::new(microscope_core::TypeIdentity {
                language: SourceLanguage::Rust,
                path: path.iter().map(|&part| part.into()).collect(),
                inline_namespaces: Arc::new([]),
                base: name.into(),
                arguments: Arc::new([]),
                pack: None,
                origin: microscope_core::ArgumentOrigin::Dwarf,
                go: None,
            })),
        })
    };
    let info = || microscope_core::CoroutineInfo {
        kind: microscope_core::CoroutineKind::AsyncFunction,
        state: microscope_core::StateMember { offset: 0, size: 1 },
        states: Arc::new([]),
        captures: Arc::new([]),
    };

    let types = vec![
        coroutine_type(0, &["steps", "leaf"], "{async_fn_env#0}"),
        coroutine_type(1, &["steps", "leaf"], "{async_fn_env#0}<u32>"),
        coroutine_type(2, &["steps", "twice"], "{async_fn_env#0}"),
        coroutine_type(3, &["steps", "twice"], "{async_fn_env#0}"),
        coroutine_type(4, &["steps", "broken"], "{async_fn_env#0}"),
        coroutine_type(5, &["steps", "linked"], "{async_fn_env#0}"),
    ];
    let coroutines = BTreeMap::from_iter([
        (microscope_core::TypeId::new(0), Ok(info())),
        (microscope_core::TypeId::new(1), Ok(info())),
        (microscope_core::TypeId::new(2), Ok(info())),
        (microscope_core::TypeId::new(3), Ok(info())),
        (
            microscope_core::TypeId::new(4),
            Err(Arc::from("its layout is damaged")),
        ),
        (microscope_core::TypeId::new(5), Ok(info())),
    ]);
    let mut functions = (0..6).map(|id| function(id, None)).collect::<Vec<_>>();
    functions[5].coroutine = Some(microscope_core::TypeId::new(0));
    let futures = [
        (FunctionId::new(0), "steps::leaf::{async_fn_env#0}"),
        (FunctionId::new(1), "steps::leaf::{async_fn_env#0}<u32>"),
        (FunctionId::new(2), "steps::twice::{async_fn_env#0}"),
        (FunctionId::new(3), "steps::broken::{async_fn_env#0}"),
        (FunctionId::new(4), "steps::absent::{async_fn_env#0}"),
        (FunctionId::new(5), "steps::linked::{async_fn_env#0}"),
    ]
    .map(|(function, name)| (function, Arc::<str>::from(name)));

    link_bodies_by_name(&mut functions, &futures, &types, &coroutines);
    let linked = functions
        .iter()
        .map(|function| function.coroutine.map(microscope_core::TypeId::get))
        .collect::<Vec<_>>();
    assert_eq!(linked, [Some(0), Some(1), Some(2), None, None, Some(0)]);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "constructs synthetic DWARF tree exercising DW_AT_sibling, nested lambdas, declarations, and cold inlines"
)]
fn sibling_skip_preserves_nested_lambdas_and_skips_cold_subtrees() {
    let encoding = Encoding {
        format: Format::Dwarf32,
        version: 4,
        address_size: 8,
    };
    let mut dwarf = WriteDwarf::new();
    let unit_id = dwarf.units.add(Unit::new(encoding, LineProgram::none()));
    let unit = dwarf.units.get_mut(unit_id);
    let root = unit.root();
    unit.get_mut(root).set(
        gimli::DW_AT_language,
        gimli::write::AttributeValue::Language(gimli::DW_LANG_C_plus_plus),
    );

    // 1. Cold enumeration with children and DW_AT_sibling.
    let enum_id = unit.add(root, gimli::DW_TAG_enumeration_type);
    let enumerator = unit.add(enum_id, gimli::DW_TAG_enumerator);
    unit.get_mut(enumerator).set(
        gimli::DW_AT_name,
        gimli::write::AttributeValue::String(b"E0".to_vec()),
    );

    // 2. Cold outer subprogram with DW_AT_sibling AND a hot nested lambda child
    //    at a disjoint address range (must NOT be skipped!).
    let cold_fn = unit.add(root, gimli::DW_TAG_subprogram);
    unit.get_mut(cold_fn).set(
        gimli::DW_AT_name,
        gimli::write::AttributeValue::String(b"cold_fn".to_vec()),
    );
    unit.get_mut(cold_fn).set(
        gimli::DW_AT_low_pc,
        gimli::write::AttributeValue::Address(Address::Constant(0x1000)),
    );
    unit.get_mut(cold_fn).set(
        gimli::DW_AT_high_pc,
        gimli::write::AttributeValue::Udata(0x20),
    );
    let nested_lambda = unit.add(cold_fn, gimli::DW_TAG_subprogram);
    unit.get_mut(nested_lambda).set(
        gimli::DW_AT_name,
        gimli::write::AttributeValue::String(b"nested_lambda".to_vec()),
    );
    unit.get_mut(nested_lambda).set(
        gimli::DW_AT_low_pc,
        gimli::write::AttributeValue::Address(Address::Constant(0x2000)),
    );
    unit.get_mut(nested_lambda).set(
        gimli::DW_AT_high_pc,
        gimli::write::AttributeValue::Udata(0x20),
    );

    // 3. Declaration-only subprogram (no low_pc/ranges) to exercise pre-decode skip.
    let decl_fn = unit.add(root, gimli::DW_TAG_subprogram);
    unit.get_mut(decl_fn).set(
        gimli::DW_AT_name,
        gimli::write::AttributeValue::String(b"decl_only".to_vec()),
    );

    // 4. Hot subprogram containing a cold inlined_subroutine (with DW_AT_sibling)
    //    followed by a hot inlined_subroutine.
    let hot_fn = unit.add(root, gimli::DW_TAG_subprogram);
    unit.get_mut(hot_fn).set(
        gimli::DW_AT_name,
        gimli::write::AttributeValue::String(b"hot_fn".to_vec()),
    );
    unit.get_mut(hot_fn).set(
        gimli::DW_AT_low_pc,
        gimli::write::AttributeValue::Address(Address::Constant(0x3000)),
    );
    unit.get_mut(hot_fn).set(
        gimli::DW_AT_high_pc,
        gimli::write::AttributeValue::Udata(0x40),
    );

    let cold_inline = unit.add(hot_fn, gimli::DW_TAG_inlined_subroutine);
    unit.get_mut(cold_inline).set(
        gimli::DW_AT_name,
        gimli::write::AttributeValue::String(b"cold_inline".to_vec()),
    );
    unit.get_mut(cold_inline).set(
        gimli::DW_AT_low_pc,
        gimli::write::AttributeValue::Address(Address::Constant(0x3000)),
    );
    unit.get_mut(cold_inline).set(
        gimli::DW_AT_high_pc,
        gimli::write::AttributeValue::Udata(0x10),
    );
    let param = unit.add(cold_inline, gimli::DW_TAG_formal_parameter);
    unit.get_mut(param).set(
        gimli::DW_AT_name,
        gimli::write::AttributeValue::String(b"x".to_vec()),
    );

    let hot_inline = unit.add(hot_fn, gimli::DW_TAG_inlined_subroutine);
    unit.get_mut(hot_inline).set(
        gimli::DW_AT_name,
        gimli::write::AttributeValue::String(b"hot_inline".to_vec()),
    );
    unit.get_mut(hot_inline).set(
        gimli::DW_AT_low_pc,
        gimli::write::AttributeValue::Address(Address::Constant(0x3020)),
    );
    unit.get_mut(hot_inline).set(
        gimli::DW_AT_high_pc,
        gimli::write::AttributeValue::Udata(0x10),
    );

    // Wire DW_AT_sibling links.
    unit.get_mut(enum_id).set_sibling(true);
    unit.get_mut(cold_fn).set_sibling(true);
    unit.get_mut(cold_inline).set_sibling(true);

    let mut sections = Sections::new(EndianVec::new(LittleEndian));
    dwarf.write(&mut sections).expect("write dwarf");

    let read_sections = gimli::DwarfSections::load(|id| {
        Ok::<_, DwarfError>(
            sections
                .get(id)
                .map_or(Cow::Borrowed(&[][..]), |s| Cow::Borrowed(s.slice())),
        )
    })
    .expect("load sections");
    let read_dwarf = read_sections.borrow(|s| EndianSlice::new(s, RunTimeEndian::Little));
    let mut headers = read_dwarf.units();
    let header = headers.next().expect("next").expect("header");
    let parsed_unit = read_dwarf.unit(header).expect("unit");

    let dwarf_set = DwarfSet::from(read_dwarf);
    let catalog = UnitCatalog {
        units: Units::new(vec![parsed_unit]),
        type_signatures: HashMap::default(),
        code: CodeRanges(vec![AddressRange {
            start: ImageAddress::new(0x1000),
            end: ImageAddress::new(0x4000),
        }]),
    };

    let pcs = [ImageAddress::new(0x2008), ImageAddress::new(0x3024)];
    let found =
        collect_unit_functions_for_pcs(&dwarf_set, &catalog, 0, &pcs, false).expect("collect");
    let names: Vec<&str> = found
        .functions
        .iter()
        .filter_map(|f| f.name.as_deref())
        .collect();
    assert_eq!(names, vec!["nested_lambda", "hot_fn", "hot_inline"]);
    // Verify hot_inline's parent is hot_fn (depth tracking stayed exact across DW_AT_sibling jumps).
    let hot_fn_key = found.functions[1].key;
    assert_eq!(found.functions[2].parent, Some(hot_fn_key));
}
