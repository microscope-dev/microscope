use super::fuzz::fuzz_object;
use super::sections::{decompress, stub_frames};
use crate::ThreadLocal;
use object::write;
use object::{Architecture, BinaryFormat, Endianness};
use proptest::strategy::Strategy as _;

use super::*;

fn damaged(bytes: &[u8]) -> impl proptest::strategy::Strategy<Value = Vec<u8>> + use<> {
    use proptest::prelude::*;

    let bytes = bytes.to_vec();
    (
        proptest::collection::vec((any::<prop::sample::Index>(), any::<u8>()), 0..8),
        prop_oneof![3 => Just(None), 1 => any::<prop::sample::Index>().prop_map(Some)],
    )
        .prop_map(move |(writes, cut)| {
            let mut bytes = bytes.clone();
            for (at, byte) in writes {
                let at = at.index(bytes.len());
                bytes[at] = byte;
            }
            if let Some(cut) = cut {
                bytes.truncate(cut.index(bytes.len() + 1));
            }
            bytes
        })
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

    /// Symbols of a synthesized object, read from its structure or as
    /// a file, damaged or not, keep the catalog's invariants, and every
    /// lookup agrees with a scan of the extents that contain it.
    #[test]
    fn symbol_lookups_agree_with_a_scan_of_their_extents(
        (data, damage) in proptest::collection::vec(proptest::prelude::any::<u8>(), 1..160)
            .prop_flat_map(|data| {
                let object = fuzz_object(&data).0;
                (proptest::strategy::Just(data), damaged(&object))
            }),
    ) {
        fuzz(&data);
        fuzz(&damage);
    }

    /// The same for a damaged real library, with symbols in its
    /// MiniDebugInfo.
    #[test]
    fn a_damaged_librarys_lookups_agree_with_a_scan_of_their_extents(
        data in damaged(include_bytes!("../../../../../fuzz/corpus/elf-symbols/minidebuginfo-library")),
    ) {
        fuzz(&data);
    }
}

#[test]
fn accessors_are_decoded_to_their_variables_under_every_tls_model() {
    let fixture = |name: &str| {
        std::fs::read(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../..")
                .join("build/test-programs")
                .join(name),
        )
        .expect("the fixture; run `just build-test-programs`")
    };
    let library = fixture("libtls-accessors.so");
    let descriptors = fixture("libtls-accessors-desc.so");
    let program = fixture("tls-accessors");
    for (data, accessor, variable) in [
        (&library, "tls_general_get", "tls_general"),
        (&library, "tls_hidden_get", "tls_hidden"),
        (&library, "tls_local_get", "tls_local_first"),
        (&library, "tls_initial_get", "tls_initial"),
        (&descriptors, "tls_general_get", "tls_general"),
        (&descriptors, "tls_hidden_get", "tls_hidden"),
        (&descriptors, "tls_local_get", "tls_local_first"),
        (&descriptors, "tls_initial_get", "tls_initial"),
        (&program, "tls_program_get", "tls_program"),
    ] {
        let object = object::File::parse(data.as_slice()).expect("an ELF file");
        let address = object
            .symbols()
            .find(|symbol| symbol.name() == Ok(accessor))
            .expect("the accessor")
            .address();
        let placed = load_thread_locals(&object);
        assert_eq!(
            accessor_thread_local(&object, address),
            placed[variable].clone(),
            "{accessor}"
        );
    }

    let object = object::File::parse(library.as_slice()).expect("an ELF file");
    let placed = load_thread_locals(&object);
    for (name, offset) in [("tls_general", 0x20), ("tls_hidden", 0x18)] {
        assert_eq!(placed[name], Ok(ThreadLocal::Dynamic(offset)), "{name}");
    }
    assert!(matches!(placed["tls_initial"], Ok(ThreadLocal::Slot(_))));

    let set = object
        .symbols()
        .find(|symbol| symbol.name() == Ok("tls_set"))
        .expect("tls_set")
        .address();
    assert!(accessor_thread_local(&object, set).is_err());
}

struct Spec {
    name: &'static [u8],
    value: u64,
    size: u64,
    st_type: u8,
    st_bind: u8,
    section: write::SymbolSection,
}

impl Spec {
    fn new(name: &'static str, section: write::SymbolSection) -> Self {
        Self::named(name.as_bytes(), section)
    }

    const fn named(name: &'static [u8], section: write::SymbolSection) -> Self {
        Self {
            name,
            value: 0,
            size: 0,
            st_type: elf::STT_FUNC,
            st_bind: elf::STB_GLOBAL,
            section,
        }
    }

    const fn at(mut self, value: u64, size: u64) -> Self {
        self.value = value;
        self.size = size;
        self
    }

    const fn typed(mut self, st_type: u8, st_bind: u8) -> Self {
        self.st_type = st_type;
        self.st_bind = st_bind;
        self
    }
}

struct Sections {
    text: write::SectionId,
    data: write::SectionId,
    tls: write::SectionId,
}

fn object(
    architecture: Architecture,
    symbols: impl FnOnce(&Sections) -> Vec<Spec>,
    extra: &[(&str, Vec<u8>)],
) -> Vec<u8> {
    let mut object = write::Object::new(BinaryFormat::Elf, architecture, Endianness::Little);
    let sections = Sections {
        text: object.add_section(Vec::new(), b".text".to_vec(), object::SectionKind::Text),
        data: object.add_section(Vec::new(), b".data".to_vec(), object::SectionKind::Data),
        tls: object.add_section(Vec::new(), b".tdata".to_vec(), object::SectionKind::Tls),
    };

    object.append_section_data(sections.text, &[0xcc; 0x40], 16);
    object.append_section_data(sections.data, &[0; 0x10], 8);
    object.append_section_data(sections.tls, &[0; 0x10], 8);

    for (name, data) in extra {
        let section = object.add_section(
            Vec::new(),
            name.as_bytes().to_vec(),
            object::SectionKind::Other,
        );
        object.append_section_data(section, data, 1);
    }

    for spec in symbols(&sections) {
        object.add_symbol(write::Symbol {
            name: spec.name.to_vec(),
            value: spec.value,
            size: spec.size,
            kind: object::SymbolKind::Unknown,
            scope: if spec.st_bind == elf::STB_LOCAL {
                object::SymbolScope::Compilation
            } else {
                object::SymbolScope::Dynamic
            },
            weak: spec.st_bind == elf::STB_WEAK,
            section: spec.section,
            flags: object::SymbolFlags::Elf {
                st_info: (spec.st_bind << 4) | spec.st_type,
                st_other: 0,
            },
        });
    }

    object.write().expect("write test object")
}

fn load(data: &[u8], unwind: &[(u64, u64)]) -> SymbolTable {
    let object = object::File::parse(data).expect("parse test object");
    let unwind = unwind
        .iter()
        .map(|&(start, end)| AddressRange {
            start: ImageAddress::new(start),
            end: ImageAddress::new(end),
        })
        .collect::<Vec<_>>();

    load_symbols(&object, None, &unwind)
}

type Summary<'a> = (&'a str, SymbolKind, SymbolBinding, Option<(u64, u64)>);

fn summary(table: &SymbolTable) -> Vec<Summary<'_>> {
    table
        .symbols
        .iter()
        .map(|symbol| {
            (
                symbol.name.as_ref(),
                symbol.kind,
                symbol.binding,
                symbol
                    .extent
                    .map(|extent| (extent.range.start.get(), extent.range.end.get())),
            )
        })
        .collect()
}

fn xz(data: &[u8]) -> Vec<u8> {
    let mut compressed = Vec::new();
    lzma_rs::xz_compress(&mut io::BufReader::new(data), &mut compressed).expect("compress");
    compressed
}

#[test]
fn only_addressable_symbols_are_cataloged_and_only_trustworthy_code_has_extents() {
    use SymbolBinding::{Global, Local, Weak};
    use SymbolKind::{Data, Function, IndirectFunction, Unknown};
    use write::SymbolSection::{Absolute, Section, Undefined};

    let data = object(
        Architecture::X86_64,
        |sections| {
            let text = Section(sections.text);
            vec![
                Spec::new("sized", text).at(0x00, 0x10),
                Spec::new("unsized", text).at(0x10, 0),
                Spec::new("label", text)
                    .at(0x18, 0)
                    .typed(elf::STT_NOTYPE, elf::STB_LOCAL),
                Spec::new("local", text)
                    .at(0x20, 0x08)
                    .typed(elf::STT_FUNC, elf::STB_LOCAL),
                Spec::new("resolver", text)
                    .at(0x28, 0x04)
                    .typed(elf::STT_GNU_IFUNC, elf::STB_WEAK),
                Spec::new("overflowing", text).at(0x30, u64::MAX),
                Spec::new("past_section", text).at(0x38, 0x10),
                Spec::new("unsized_last", text).at(0x3c, 0),
                Spec::new("misplaced", Section(sections.data)).at(0x0, 0x4),
                Spec::new("object", Section(sections.data))
                    .at(0x8, 0x8)
                    .typed(elf::STT_OBJECT, elf::STB_GNU_UNIQUE),
                Spec::new("thread_local", Section(sections.tls))
                    .at(0x8, 0x8)
                    .typed(elf::STT_TLS, elf::STB_GLOBAL),
                Spec::new("undefined", Undefined).at(0x20, 0),
                Spec::new("absolute", Absolute)
                    .at(0x20, 0)
                    .typed(elf::STT_OBJECT, elf::STB_GLOBAL),
                Spec::new("section", text).typed(elf::STT_SECTION, elf::STB_LOCAL),
                Spec::new("file.c", Absolute).typed(elf::STT_FILE, elf::STB_LOCAL),
            ]
        },
        &[],
    );

    let table = load(&data, &[]);
    assert_eq!(
        summary(&table),
        [
            ("misplaced", Function, Global, None),
            ("sized", Function, Global, Some((0x00, 0x10))),
            ("object", Data, Global, None),
            ("unsized", Function, Global, Some((0x10, 0x20))),
            ("label", Unknown, Local, None),
            ("local", Function, Local, Some((0x20, 0x28))),
            ("resolver", IndirectFunction, Weak, Some((0x28, 0x2c))),
            ("overflowing", Function, Global, None),
            ("past_section", Function, Global, None),
            ("unsized_last", Function, Global, Some((0x3c, 0x40))),
        ]
    );

    assert!(table.symbols.iter().enumerate().all(|(index, symbol)| {
        symbol.id == SymbolId::new(u32::try_from(index).expect("test symbol count"))
    }));
    assert_eq!(
        table.sources,
        SymbolTableSources {
            static_table: true,
            dynamic_table: false,
            embedded_table: EmbeddedSymbolTable::Absent,
            runtime_function_table: EmbeddedSymbolTable::Absent,
        }
    );
    let provenance = |name: &str| {
        table
            .symbols
            .iter()
            .find(|symbol| symbol.name.as_ref() == name)
            .and_then(|symbol| symbol.extent)
            .map(|extent| extent.provenance)
    };

    assert_eq!(provenance("sized"), Some(SymbolExtentProvenance::Declared));
    assert_eq!(
        provenance("unsized"),
        Some(SymbolExtentProvenance::Inferred)
    );

    let table = load(&data, &[(0x10, 0x14), (0x3c, 0x3e)]);
    assert_eq!(summary(&table)[3].3, Some((0x10, 0x14)));
    assert_eq!(summary(&table)[9].3, Some((0x3c, 0x3e)));
    let table = load(&data, &[(0x0, 0x10), (0x18, 0x20)]);
    assert_eq!(summary(&table)[3].3, Some((0x10, 0x18)));
}

#[test]
fn untyped_code_symbols_name_their_code_for_entrypoints_globals_and_weak_bindings() {
    use SymbolBinding::{Global, Local, Weak};
    use SymbolKind::{Function, Unknown};
    use write::SymbolSection::Section;

    type Case = (
        &'static str,
        &'static [(&'static str, u64, u64, u8, u8)],
        &'static [Summary<'static>],
    );
    let cases: &[Case] = &[
        (
            "untyped entry point",
            &[
                ("_start", 0x00, 0, elf::STT_NOTYPE, elf::STB_LOCAL),
                ("_dl_start_user", 0x08, 0, elf::STT_NOTYPE, elf::STB_LOCAL),
                ("_dl_start", 0x20, 0x10, elf::STT_FUNC, elf::STB_LOCAL),
            ],
            &[
                ("_start", Unknown, Local, Some((0x00, 0x20))),
                ("_dl_start_user", Unknown, Local, None),
                ("_dl_start", Function, Local, Some((0x20, 0x30))),
            ],
        ),
        (
            "global and weak untyped code symbols",
            &[
                ("crosscall1", 0x00, 0, elf::STT_NOTYPE, elf::STB_GLOBAL),
                ("local_label", 0x08, 0, elf::STT_NOTYPE, elf::STB_LOCAL),
                ("weak_asm", 0x10, 0, elf::STT_NOTYPE, elf::STB_WEAK),
                ("next_fn", 0x20, 0x10, elf::STT_FUNC, elf::STB_GLOBAL),
            ],
            &[
                ("crosscall1", Unknown, Global, Some((0x00, 0x10))),
                ("local_label", Unknown, Local, None),
                ("weak_asm", Unknown, Weak, Some((0x10, 0x20))),
                ("next_fn", Function, Global, Some((0x20, 0x30))),
            ],
        ),
    ];

    for &(case, specs, expected) in cases {
        let data = object(
            Architecture::X86_64,
            |sections| {
                let text = Section(sections.text);
                specs
                    .iter()
                    .map(|&(name, val, sz, ty, bind)| {
                        Spec::new(name, text).at(val, sz).typed(ty, bind)
                    })
                    .collect()
            },
            &[],
        );
        let table = load(&data, &[]);
        assert_eq!(summary(&table), expected, "{case}");
        if case == "untyped entry point" {
            assert_eq!(table.symbols[0].role, microscope_core::CodeRole::Outermost);
        }
    }
}

#[test]
fn data_symbols_name_storage_only_within_allocated_non_thread_local_sections() {
    use write::SymbolSection::Section;

    let mut object =
        write::Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
    let text = object.add_section(Vec::new(), b".text".to_vec(), object::SectionKind::Text);
    let data = object.add_section(Vec::new(), b".data".to_vec(), object::SectionKind::Data);
    let tdata = object.add_section(Vec::new(), b".tdata".to_vec(), object::SectionKind::Tls);
    let tbss = object.add_section(
        Vec::new(),
        b".tbss".to_vec(),
        object::SectionKind::UninitializedTls,
    );
    let note = object.add_section(Vec::new(), b".note".to_vec(), object::SectionKind::Other);
    object.append_section_data(text, &[0xcc; 0x10], 16);
    object.append_section_data(data, &[0; 0x10], 8);
    object.append_section_data(tdata, &[0; 0x10], 8);
    object.append_section_bss(tbss, 0x10, 8);
    object.append_section_data(note, &[0; 0x10], 1);

    for (name, section, value, size) in [
        ("object", data, 0x8, 0x8),
        ("unsized", data, 0x4, 0),
        ("overflowing", data, 0xc, 0x8),
        ("at_end", data, 0x10, 0),
        ("thread_template", tdata, 0x0, 0x8),
        ("unallocated", note, 0x0, 0x8),
    ] {
        object.add_symbol(write::Symbol {
            name: name.as_bytes().to_vec(),
            value,
            size,
            kind: object::SymbolKind::Unknown,
            scope: object::SymbolScope::Dynamic,
            weak: false,
            section: Section(section),
            flags: object::SymbolFlags::Elf {
                st_info: (elf::STB_GLOBAL << 4) | elf::STT_OBJECT,
                st_other: 0,
            },
        });
    }

    let bytes = object.write().expect("write test object");
    let object = object::File::parse(bytes.as_slice()).expect("parse test object");

    let storage = load_symbols(&object, None, &[])
        .symbols
        .into_iter()
        .map(|symbol| {
            (
                symbol.name.to_string(),
                symbol
                    .storage
                    .map(|range| (range.start.get(), range.end.get())),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let expected = [
        ("at_end", None),
        ("object", Some((0x8, 0x10))),
        ("overflowing", None),
        ("thread_template", None),
        ("unallocated", None),
        ("unsized", Some((0x4, 0x4))),
    ]
    .map(|(name, range)| (name.to_owned(), range));
    assert_eq!(storage, BTreeMap::from(expected));

    let sections = load_sections(&object)
        .into_iter()
        .map(|section| {
            (
                section.name.to_string(),
                section.range.end.get(),
                section.executable,
                section.writable,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        sections,
        [
            (".data".to_owned(), 0x10, false, true),
            (".tdata".to_owned(), 0x10, false, true),
            (".text".to_owned(), 0x10, true, false),
        ]
    );
}

#[test]
fn names_that_are_not_utf8_stay_distinct_when_their_spellings_collide() {
    use SymbolBinding::{Global, Local};
    use SymbolKind::Function;
    use write::SymbolSection::Section;

    let data = object(
        Architecture::X86_64,
        |sections| {
            vec![
                Spec::named(b"\xffa", Section(sections.text))
                    .at(0x0, 0x10)
                    .typed(elf::STT_FUNC, elf::STB_LOCAL),
                Spec::named(b"\xfea", Section(sections.text)).at(0x0, 0x10),
            ]
        },
        &[],
    );
    assert_eq!(
        summary(&load(&data, &[])),
        [
            ("\u{fffd}a", Function, Global, Some((0x0, 0x10))),
            ("\u{fffd}a", Function, Local, Some((0x0, 0x10))),
        ]
    );
}

#[test]
fn embedded_symbol_tables_merge_or_explain_why_they_are_unusable() {
    let embedded_text = |name: &'static str, architecture| {
        object(
            architecture,
            |sections| {
                vec![
                    Spec::new(name, write::SymbolSection::Section(sections.text))
                        .at(0x20, 0x08)
                        .typed(elf::STT_FUNC, elf::STB_LOCAL),
                ]
            },
            &[],
        )
    };

    let with_embedded = |payload: Vec<u8>| {
        object(
            Architecture::X86_64,
            |sections| {
                vec![
                    Spec::new("exported", write::SymbolSection::Section(sections.text))
                        .at(0x0, 0x10),
                ]
            },
            &[(".gnu_debugdata", payload)],
        )
    };

    let table = load(
        &with_embedded(xz(&embedded_text("hidden", Architecture::X86_64))),
        &[],
    );
    assert_eq!(table.sources.embedded_table, EmbeddedSymbolTable::Loaded);
    assert_eq!(
        summary(&table),
        [
            (
                "exported",
                SymbolKind::Function,
                SymbolBinding::Global,
                Some((0x0, 0x10))
            ),
            (
                "hidden",
                SymbolKind::Function,
                SymbolBinding::Local,
                Some((0x20, 0x28))
            ),
        ]
    );

    let unusable = |payload: Vec<u8>| {
        let table = load(&with_embedded(payload), &[]);
        assert_eq!(
            table.symbols.len(),
            1,
            "only the image's own symbol remains"
        );
        match table.sources.embedded_table {
            EmbeddedSymbolTable::Unusable { reason } => reason,
            other => panic!("expected an unusable table, got {other:?}"),
        }
    };

    assert!(unusable(b"not xz".to_vec()).contains("xz stream"));
    assert!(unusable(xz(b"not an object")).contains("malformed"));
    assert!(
        unusable(xz(&embedded_text("foreign", Architecture::Aarch64))).contains("architecture")
    );

    let large = vec![0_u8; 0x1000];
    assert!(decompress(&xz(&large), large.len()).is_ok());
    assert!(
        decompress(&xz(&large), large.len() - 1)
            .expect_err("over the limit")
            .contains("exceeds")
    );
}

#[test]
fn plt_stubs_count_the_words_they_push() {
    type StubCase<'a> = (&'a str, Vec<u8>, &'a [(u64, u64, u32)]);

    let frames = |code: &[u8]| {
        let mut frames = Vec::new();
        stub_frames(code, 0x1000, &mut frames);
        frames
            .into_iter()
            .map(|(range, pushed)| (range.start.get() - 0x1000, range.end.get() - 0x1000, pushed))
            .collect::<Vec<_>>()
    };

    let jmp_got = &[0xff, 0x25, 0, 0, 0, 0][..];
    let push_idx = &[0x68, 1, 0, 0, 0][..];
    let jmp_hdr = &[0xe9, 0, 0, 0, 0][..];
    let endbr64 = &[0xf3, 0x0f, 0x1e, 0xfa][..];

    let cases: &[StubCase<'_>] = &[
        (
            "classic lazy stub",
            [jmp_got, push_idx, jmp_hdr].concat(),
            &[(0, 6, 0), (6, 11, 0), (11, 16, 1)],
        ),
        (
            "cet lazy stub",
            [endbr64, push_idx, &[0xf2], jmp_hdr].concat(),
            &[(0, 4, 0), (4, 9, 0), (9, 15, 1)],
        ),
        (
            "cet direct stub",
            [endbr64, &[0xf2], jmp_got, &[0x66, 0x90]].concat(),
            &[(0, 4, 0), (4, 11, 0), (11, 13, 0)],
        ),
        (
            "r11 mov + jmp",
            [&[0x41, 0xbb, 1, 0, 0, 0][..], jmp_got, &[0xcc; 4]].concat(),
            &[(0, 6, 0), (6, 12, 0)],
        ),
        (
            "got jmp + nop",
            [jmp_got, &[0x66, 0x90]].concat(),
            &[(0, 6, 0), (6, 8, 0)],
        ),
        (
            "sub rsp rejected",
            [&[0x48, 0x83, 0xec, 0x08][..], jmp_got].concat(),
            &[],
        ),
        (
            "push r11 rejected",
            [&[0x41, 0x53][..], jmp_got].concat(),
            &[],
        ),
        (
            "int3 padding rejected",
            [endbr64, &[0xcc; 12]].concat(),
            &[],
        ),
        (
            "excessive pushes rejected",
            [push_idx, push_idx, push_idx, jmp_hdr].concat(),
            &[],
        ),
    ];

    for (case, code, expected) in cases {
        assert_eq!(frames(code), *expected, "{case}");
    }
}

#[test]
fn a_plt_that_is_not_code_has_no_stubs() {
    let mut data =
        include_bytes!("../../../../../fuzz/corpus/elf-symbols/minidebuginfo-library").to_vec();
    let (header, start, end) = {
        let object = object::File::parse(data.as_slice()).expect("the library");
        let object::File::Elf64(elf) = &object else {
            panic!("a 64-bit library");
        };
        let section = object.section_by_name(".plt.got").expect("a .plt.got");
        let shoff = elf.elf_header().e_shoff(Endianness::Little);
        let header = shoff + section.index().0 as u64 * 64;
        (
            header,
            section.address(),
            section.address() + section.size(),
        )
    };

    let flags = usize::try_from(header + 8).expect("an offset");
    data[flags..flags + 8].fill(0);

    let object = object::File::parse(data.as_slice()).expect("the library");
    let table = load_symbols(&object, None, &[]);
    let inside: Vec<_> = table
        .symbols
        .iter()
        .filter(|symbol| (start..end).contains(&symbol.address.get()))
        .map(|symbol| symbol.name.clone())
        .collect();
    assert!(inside.is_empty(), "{inside:?}");
}

#[test]
fn a_plt_past_the_last_address_has_no_stubs() {
    const STUB: [u8; 16] = [
        0xf3, 0x0f, 0x1e, 0xfa, 0xff, 0x25, 0, 0, 0, 0, 0x66, 0x0f, 0x1f, 0x44, 0, 0,
    ];
    let mut data = object(
        Architecture::X86_64,
        |_| Vec::new(),
        &[(".plt.sec", STUB.repeat(2))],
    );
    let index = object::File::parse(&*data)
        .expect("parse test object")
        .section_by_name(".plt.sec")
        .expect("the stubs' section")
        .index()
        .0;
    let word = |at: usize| u64::from_le_bytes(data[at..at + 8].try_into().expect("a word"));
    let headers = usize::try_from(word(0x28)).expect("a header offset");
    let address = headers + index * 64 + 0x10;
    data[address..address + 8].copy_from_slice(&(u64::MAX - 8).to_le_bytes());

    let object = object::File::parse(&*data).expect("parse test object");
    assert_eq!(plt_frames(&object, |_| true), []);
}

#[test]
fn plt_resolver_header_is_symbolized() {
    const HEADER: [u8; 16] = [
        0xff, 0x35, 0xca, 0xef, 0x16, 0x00, // push qword ptr [rip + ...]
        0xff, 0x25, 0xcc, 0xef, 0x16, 0x00, // jmp qword ptr [rip + ...]
        0x0f, 0x1f, 0x40, 0x00, // nop
    ];
    let mut obj = write::Object::new(BinaryFormat::Elf, Architecture::X86_64, Endianness::Little);
    let plt = obj.add_section(Vec::new(), b".plt".to_vec(), object::SectionKind::Text);
    obj.append_section_data(plt, &HEADER, 16);
    let bytes = obj.write().expect("write test object");
    let parsed = object::File::parse(bytes.as_slice()).expect("parse test object");
    let table = load_symbols(&parsed, None, &[]);
    let plt_sym = table
        .symbols
        .iter()
        .find(|symbol| symbol.name.as_ref() == ".plt")
        .expect("synthetic .plt header symbol");
    assert_eq!(plt_sym.kind, SymbolKind::Function);
    let extent = plt_sym.extent.expect(".plt header extent");
    assert_eq!(extent.range.end.get() - extent.range.start.get(), 16);
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(128))]

    #[test]
    fn corrupted_debugdata_and_plt_sections_never_panic(
        debugdata in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..96),
        plt_bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..96),
        plt_addr in proptest::prelude::any::<u64>(),
    ) {
        let mut data = object(
            Architecture::X86_64,
            |s| vec![Spec::new("f", write::SymbolSection::Section(s.text)).at(0, 0x10)],
            &[(".gnu_debugdata", debugdata), (".plt.sec", plt_bytes)],
        );
        if let Ok(parsed) = object::File::parse(data.as_slice())
            && let Some(sec) = parsed.section_by_name(".plt.sec")
        {
            let idx = sec.index().0;
            let headers = usize::try_from(u64::from_le_bytes(
                data[0x28..0x30].try_into().expect("shoff"),
            ))
            .expect("usize");
            let addr_off = headers + idx * 64 + 0x10;
            if addr_off + 8 <= data.len() {
                data[addr_off..addr_off + 8].copy_from_slice(&plt_addr.to_le_bytes());
            }
        }
        if let Ok(parsed) = object::File::parse(data.as_slice()) {
            let _ = load_symbols(&parsed, None, &[]);
            let _ = plt_frames(&parsed, |_| true);
            let _ = load_sections(&parsed);
        }
    }
}
