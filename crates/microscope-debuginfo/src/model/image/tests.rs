use super::queries::path_matches;
use super::*;
use crate::model::{
    BaseType, BaseTypeEncoding, GlobalVariableType, GlobalVariableVisibility, LineSequenceId,
    StatementFlags, SymbolBinding, SymbolExtent, TypeId, TypeKind,
};
use microscope_core::EntryProvenance;

fn test_image(end: u64, metadata: ModuleMetadata) -> ModuleImage {
    ModuleImage::new(
        PathBuf::from("/test"),
        TargetDescription::X86_64,
        AddressRange {
            start: ImageAddress::new(0),
            end: ImageAddress::new(end),
        },
        metadata,
    )
}

fn files(paths: &[&str]) -> crate::image::lines::Files {
    let mut files = crate::image::lines::Files::default();
    for path in paths {
        files.intern(PathBuf::from(path));
    }

    files
}

fn functions(names: &[&str]) -> Vec<FunctionInfo> {
    names
        .iter()
        .enumerate()
        .map(|(id, name)| FunctionInfo {
            id: FunctionId::new(u32::try_from(id).expect("small function count")),
            name: (*name).into(),
            linkage_name: None,
            declaration: None,
            language: microscope_core::SourceLanguage::C,
            role: CodeRole::Ordinary,
            enclosing: None,
            coroutine: None,
            generics: std::sync::Arc::from([]),
            main_subprogram: false,
        })
        .collect()
}

fn two_globals() -> (ModuleImage, TypeInfo) {
    use crate::image::variables::{
        DataObject, Global, Metadata, MetadataAbsence, TypeResolution, Variables,
    };

    let int = TypeInfo {
        reference: TypeReference {
            image: ModuleImageId::new(0),
            id: TypeId::new(0),
        },
        name: "int".into(),
        byte_size: Some(4),
        kind: TypeKind::Base(BaseType {
            name: "int".into(),
            base_name: "int".into(),
            encoding: BaseTypeEncoding::Signed,
            byte_size: 4,
            bit_size: None,
        }),
        identity: None,
    };

    let object = |file, type_info| DataObject {
        debug_info_offset: None,
        kind: microscope_core::VariableKind::Global,
        name: "shared".into(),
        declaration: Some(SourceLocation {
            file: SourceFileId::new(file),
            line: LineNumber::new(7).expect("nonzero line"),
            column: None,
        }),
        ranges: Arc::from([]),
        go_declaration: None,
        instance: None,
        lexical_depth: 0,
        order: u64::from(file),
        type_info,
        escaped: None,
        hidden: false,
        coroutine: None,
        value: Metadata::Absent(MetadataAbsence::NoLocation),
        frame_base: Metadata::Absent(MetadataAbsence::NotApplicable),
        malformed: None,
    };

    let global = |object, qualified_name: &str, linkage_name: &str| Global {
        object,
        qualified_name: qualified_name.into(),
        linkage_name: Some(linkage_name.into()),
        external: object == 1,
    };

    let image = test_image(
        1,
        ModuleMetadata {
            types: Arc::from([TypeNode::Resolved(int.clone())]),
            variables: Variables {
                objects: vec![
                    object(0, TypeResolution::Resolved(TypeId::new(0))),
                    object(1, TypeResolution::Malformed("no type".into())),
                ]
                .into(),
                globals: vec![
                    global(0, "left::shared", "_ZL11left_shared"),
                    global(1, "right::shared", "_ZL12right_shared"),
                ],
                ..Variables::default()
            },
            files: files(&["/build/src/left.c", "/build/src/right.c"]),
            ..ModuleMetadata::default()
        },
    );

    (image, int)
}

#[test]
fn global_indexes_support_exact_qualification_and_structured_ambiguity() {
    let (image, int) = two_globals();
    let [left, right] = [0, 1].map(|id| {
        image
            .global(GlobalVariableId::new(id))
            .expect("the global exists")
    });
    assert_eq!(left.type_info, GlobalVariableType::Resolved(int));
    assert_eq!(
        right.type_info,
        GlobalVariableType::Malformed(microscope_core::VariableMalformedReason {
            kind: microscope_core::VariableMalformedKind::InvalidTypeGraph,
            description: "no type".into(),
        })
    );
    assert_eq!(
        [left.visibility, right.visibility],
        [
            GlobalVariableVisibility::CompilationUnit,
            GlobalVariableVisibility::External
        ]
    );
    assert!(image.global(GlobalVariableId::new(2)).is_none());
    assert_eq!(image.globals().count(), 2);
    let selected = |selector| image.global_named(selector).expect(selector).id;
    assert_eq!(selected("left::shared"), GlobalVariableId::new(0));
    assert_eq!(selected("right.c::right::shared"), GlobalVariableId::new(1));
    assert_eq!(selected("_ZL11left_shared"), GlobalVariableId::new(0));
    let Err(Error::AmbiguousGlobalVariable {
        selector,
        candidates,
    }) = image.global_named("shared")
    else {
        panic!("the basename is not ambiguous");
    };

    assert_eq!(selector, "shared");
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| (candidate.id, candidate.qualified_name.as_ref()))
            .collect::<Vec<_>>(),
        [
            (GlobalVariableId::new(0), "left::shared"),
            (GlobalVariableId::new(1), "right::shared"),
        ]
    );
}

#[test]
fn module_type_graph_resolves_only_owned_dense_references() {
    let image_id = ModuleImageId::new(7);
    let reference = |image, id| TypeReference {
        image,
        id: TypeId::new(id),
    };

    let image = test_image(
        1,
        ModuleMetadata {
            types: Arc::from([
                TypeNode::Resolved(TypeInfo {
                    reference: reference(image_id, 0),
                    name: "int".into(),
                    byte_size: Some(4),
                    kind: TypeKind::Opaque {
                        description: "test type".into(),
                    },
                    identity: None,
                }),
                TypeNode::Malformed {
                    reference: reference(image_id, 1),
                    description: "bad type".into(),
                },
            ]),
            ..ModuleMetadata::default()
        },
    );
    let image = ModuleImage::bind(
        &Binding {
            path: image.path_arc(),
            debug_path: None,
            id: image_id,
        },
        Arc::clone(image.tables()),
    )
    .unwrap();

    assert_eq!(
        image
            .type_info(reference(image_id, 0))
            .map(|info| &*info.name),
        Some("int")
    );
    assert!(matches!(
        image.type_node(reference(image_id, 1)),
        Some(TypeNode::Malformed { description, .. }) if &**description == "bad type"
    ));
    assert!(image.type_info(reference(image_id, 1)).is_none());
    assert!(
        image
            .type_node(reference(ModuleImageId::new(8), 0))
            .is_none()
    );
    assert!(image.type_node(reference(image_id, 2)).is_none());
}

#[test]
fn source_path_matching_uses_whole_trailing_components() {
    let candidate = Path::new("/build/project/src/main.c");
    assert!(path_matches(candidate, Path::new("main.c")));
    assert!(path_matches(candidate, Path::new("src/main.c")));
    assert!(path_matches(candidate, Path::new("./main.c")));
    assert!(path_matches(candidate, Path::new("src/./main.c")));
    assert!(!path_matches(candidate, Path::new(".")));
    assert!(path_matches(candidate, candidate));
    assert!(!path_matches(candidate, Path::new("rc/main.c")));
    assert!(!path_matches(candidate, Path::new("other/main.c")));
}

#[test]
fn a_file_under_the_current_directory_wins_over_one_elsewhere() {
    let here = std::env::current_dir().expect("a current directory");
    let own = here.join("src/lib.rs");
    let second = here.join("crates/inner/src/lib.rs");
    let elsewhere = ["/registry/serde/src/lib.rs", "/registry/tokio/src/lib.rs"];
    let image = |paths: &[&Path]| {
        let mut files = crate::image::lines::Files::default();
        for path in paths {
            files.intern(path.to_path_buf());
        }
        test_image(
            16,
            ModuleMetadata {
                files,
                ..ModuleMetadata::default()
            },
        )
    };
    let [serde, tokio] = elsewhere.map(Path::new);

    let found = image(&[serde, &own, tokio]);
    let found = found.source_file_matching(Path::new("lib.rs"));
    assert_eq!(found.expect("our own file").path.as_path(), own);

    for paths in [&[serde, &own, &second][..], &[serde, tokio]] {
        let error = image(paths)
            .source_file_matching(Path::new("lib.rs"))
            .expect_err("two files match equally well");
        assert!(
            matches!(&error, Error::AmbiguousSourceFile { matches, .. } if matches.len() == 2),
            "{error}"
        );
    }
}

fn source(line: u64) -> SourceLocation {
    SourceLocation {
        file: SourceFileId::new(0),
        line: LineNumber::new(line).expect("nonzero line"),
        column: None,
    }
}

fn instance(
    id: u32,
    function: u32,
    parent: Option<u32>,
    kind: CodeInstanceKind,
    ranges: &[(u64, u64)],
) -> CodeInstanceInfo {
    CodeInstanceInfo {
        id: CodeInstanceId::new(id),
        function: FunctionId::new(function),
        parent: parent.map(CodeInstanceId::new),
        kind,
        ranges: ranges
            .iter()
            .map(|&(start, end)| AddressRange {
                start: ImageAddress::new(start),
                end: ImageAddress::new(end),
            })
            .collect::<Vec<_>>()
            .into(),
        breakpoint_entry: None,
    }
}

fn inline_test_image(code_instances: Vec<CodeInstanceInfo>) -> ModuleImage {
    test_image(
        100,
        ModuleMetadata {
            functions: functions(&["physical", "middle", "leaf", "sibling"]),
            code_instances,
            files: files(&["/build/src/main.c"]),
            ..ModuleMetadata::default()
        },
    )
}

#[test]
fn instruction_starts_come_from_out_of_line_ranges_code_symbols_and_code_sections() {
    use crate::BoundaryEvidence::{CodeSymbol, FunctionRange, SectionStart};

    let code_symbol = |id, name: &str, start, end| SymbolInfo {
        id: SymbolId::new(id),
        name: name.into(),
        address: ImageAddress::new(start),
        kind: SymbolKind::Function,
        binding: SymbolBinding::Global,
        exported: true,
        extent: Some(SymbolExtent {
            range: AddressRange {
                start: ImageAddress::new(start),
                end: ImageAddress::new(end),
            },
            provenance: SymbolExtentProvenance::Declared,
        }),
        storage: None,
        role: CodeRole::Ordinary,
    };

    let section = |id, name: &str, start, end, executable| SectionInfo {
        id: SectionId::new(id),
        name: name.into(),
        range: AddressRange {
            start: ImageAddress::new(start),
            end: ImageAddress::new(end),
        },
        executable,
        writable: !executable,
    };

    let image = test_image(
        0x100,
        ModuleMetadata {
            functions: functions(&["split"]),
            code_instances: vec![
                instance(
                    0,
                    0,
                    None,
                    CodeInstanceKind::OutOfLine,
                    &[(0x20, 0x30), (0x60, 0x68)],
                ),
                instance(
                    1,
                    0,
                    Some(0),
                    CodeInstanceKind::Inline { call_site: None },
                    &[(0x24, 0x28)],
                ),
            ],
            symbols: vec![
                code_symbol(0, "split", 0x20, 0x30),
                code_symbol(1, "symbol_only", 0x40, 0x48),
            ],
            sections: vec![
                section(0, ".text", 0x10, 0x70, true),
                section(1, ".data", 0x80, 0x90, false),
            ],
            ..ModuleMetadata::default()
        },
    );
    let starts = |start, end| {
        image
            .instruction_starts(AddressRange {
                start: ImageAddress::new(start),
                end: ImageAddress::new(end),
            })
            .map(|(address, evidence)| (address.get(), evidence))
            .collect::<Vec<_>>()
    };

    assert_eq!(
        starts(0, 0x100),
        [
            (0x10, SectionStart),
            (0x20, FunctionRange),
            (0x40, CodeSymbol),
            (0x60, FunctionRange),
        ]
    );
    assert_eq!(
        starts(0x20, 0x60),
        [(0x20, FunctionRange), (0x40, CodeSymbol)]
    );
}

#[test]
fn control_boundaries_keep_exact_rows_and_enter_physical_instances_after_prologues() {
    let row = |address, location, flags, sequence, ordinal| StatementRow {
        address: ImageAddress::new(address),
        operation_index: 0,
        location,
        discriminator: 0,
        flags,
        isa: 0,
        sequence: LineSequenceId::new(sequence),
        ordinal,
    };

    let entry = |address, provenance| BreakpointEntry {
        address: ImageAddress::new(address),
        provenance,
    };

    let mut physical = instance(0, 0, None, CodeInstanceKind::OutOfLine, &[(0x10, 0x30)]);
    physical.breakpoint_entry = Some(entry(0x10, EntryProvenance::Explicit));
    let mut inline = instance(
        1,
        1,
        Some(0),
        CodeInstanceKind::Inline {
            call_site: Some(source(7)),
        },
        &[(0x14, 0x20)],
    );
    inline.breakpoint_entry = Some(entry(0x14, EntryProvenance::RangeStart));
    let flags = StatementFlags::empty;
    let image = test_image(
        0x40,
        ModuleMetadata {
            functions: functions(&["physical", "inline"]),
            code_instances: vec![physical, inline],
            files: files(&["/build/src/main.c"]),
            lines: crate::image::lines::from_statement_rows(&[
                row(
                    0x14,
                    None,
                    flags().with_statement(true).with_prologue_end(true),
                    0,
                    2,
                ),
                row(
                    0x14,
                    Some(source(8)),
                    flags().with_epilogue_begin(true),
                    0,
                    3,
                ),
                row(0x18, Some(source(9)), flags().with_prologue_end(true), 1, 0),
                row(0x20, None, flags().with_epilogue_begin(true), 1, 1),
            ]),
            ..ModuleMetadata::default()
        },
    );

    let exact = image
        .control_boundaries_at(ImageAddress::new(0x14))
        .map(|row| (row.sequence, row.ordinal, row.location.is_some()))
        .collect::<Vec<_>>();
    assert_eq!(
        exact,
        [
            (LineSequenceId::new(0), 2, false),
            (LineSequenceId::new(0), 3, true)
        ]
    );
    assert!(
        image
            .control_boundaries_at(ImageAddress::new(0x15))
            .next()
            .is_none()
    );
    let entries = |id| {
        image
            .recommended_entries_for_instance(CodeInstanceId::new(id))
            .collect::<Vec<_>>()
    };

    assert_eq!(
        entries(0),
        [
            entry(0x14, EntryProvenance::Statement),
            entry(0x18, EntryProvenance::Statement)
        ]
    );

    assert_eq!(entries(1), [entry(0x14, EntryProvenance::RangeStart)]);
    assert!(
        image
            .statement_addresses(SourceFileId::new(0), LineNumber::new(8).unwrap())
            .next()
            .is_none()
    );
}

#[test]
fn inline_lookup_preserves_nested_discontiguous_ranges_and_boundaries() {
    let image = inline_test_image(vec![
        instance(0, 0, None, CodeInstanceKind::OutOfLine, &[(0, 100)]),
        instance(
            1,
            1,
            Some(0),
            CodeInstanceKind::Inline {
                call_site: Some(source(10)),
            },
            &[(20, 30), (40, 50)],
        ),
        instance(
            2,
            2,
            Some(1),
            CodeInstanceKind::Inline {
                call_site: Some(source(20)),
            },
            &[(22, 25)],
        ),
        instance(
            3,
            3,
            Some(0),
            CodeInstanceKind::Inline { call_site: None },
            &[(60, 70)],
        ),
    ]);

    let InlineFrameLookup::Unique(nested) = image.locate(ImageAddress::new(22)).inline_frames
    else {
        panic!("nested inline chain was not unique")
    };

    assert_eq!(
        nested.instances.as_ref(),
        &[CodeInstanceId::new(1), CodeInstanceId::new(2)]
    );
    assert!(matches!(
        image.locate(ImageAddress::new(40)).inline_frames,
        InlineFrameLookup::Unique(_)
    ));
    for address in [30, 35, 50, 60] {
        assert_eq!(
            image.locate(ImageAddress::new(address)).inline_frames,
            InlineFrameLookup::None,
            "unexpected inline frame at {address}"
        );
    }
}

#[test]
fn overlapping_sibling_inline_instances_are_explicitly_ambiguous() {
    let image = inline_test_image(vec![
        instance(0, 0, None, CodeInstanceKind::OutOfLine, &[(0, 100)]),
        instance(
            1,
            1,
            Some(0),
            CodeInstanceKind::Inline {
                call_site: Some(source(10)),
            },
            &[(20, 30)],
        ),
        instance(
            2,
            2,
            Some(0),
            CodeInstanceKind::Inline {
                call_site: Some(source(11)),
            },
            &[(25, 35)],
        ),
    ]);

    let InlineFrameLookup::Ambiguous(chains) = image.locate(ImageAddress::new(26)).inline_frames
    else {
        panic!("overlapping siblings were not reported as ambiguous")
    };

    let mut chains = chains
        .iter()
        .map(|chain| chain.instances.as_ref())
        .collect::<Vec<_>>();
    chains.sort_unstable();
    assert_eq!(chains, [[CodeInstanceId::new(1)], [CodeInstanceId::new(2)]]);
}

type TestSymbol = (
    &'static str,
    u64,
    u64,
    SymbolExtentProvenance,
    SymbolKind,
    SymbolBinding,
    bool,
);

fn symbol_test_image(symbols: &[TestSymbol]) -> ModuleImage {
    sectioned_symbol_test_image(symbols, &[])
}

fn sectioned_symbol_test_image(
    symbols: &[TestSymbol],
    sections: &[(&'static str, u64, u64, bool)],
) -> ModuleImage {
    let sections = sections
        .iter()
        .enumerate()
        .map(|(index, &(name, start, end, executable))| SectionInfo {
            id: SectionId::new(u32::try_from(index).expect("test section count")),
            name: name.into(),
            range: AddressRange {
                start: ImageAddress::new(start),
                end: ImageAddress::new(end),
            },
            executable,
            writable: !executable,
        })
        .collect();
    let symbols = symbols
        .iter()
        .enumerate()
        .map(
            |(index, &(name, start, end, provenance, kind, binding, exported))| SymbolInfo {
                id: SymbolId::new(u32::try_from(index).expect("test symbol count")),
                name: name.into(),
                address: ImageAddress::new(start),
                kind,
                binding,
                exported,
                extent: (start < end && kind != SymbolKind::Data).then_some(SymbolExtent {
                    range: AddressRange {
                        start: ImageAddress::new(start),
                        end: ImageAddress::new(end),
                    },
                    provenance,
                }),
                storage: (kind == SymbolKind::Data).then_some(AddressRange {
                    start: ImageAddress::new(start),
                    end: ImageAddress::new(end),
                }),
                role: CodeRole::Ordinary,
            },
        )
        .collect();
    test_image(
        0x1000,
        ModuleMetadata {
            symbols,
            sections,
            ..ModuleMetadata::default()
        },
    )
}

fn symbolized(image: &ModuleImage, address: u64) -> Option<(&str, u64)> {
    image.symbolize(ImageAddress::new(address)).map(|location| {
        (
            image.symbol(location.symbol).expect("known").name(),
            location.offset,
        )
    })
}

#[test]
fn symbolization_uses_only_containing_extents_and_prefers_declared_innermost_code() {
    use SymbolBinding::{Global, Local};
    use SymbolExtentProvenance::{Declared, Inferred};
    use SymbolKind::{Data, Function};

    let image = symbol_test_image(&[
        ("outer", 0x100, 0x200, Declared, Function, Global, true),
        ("inner", 0x140, 0x160, Declared, Function, Local, false),
        ("label", 0x180, 0x190, Inferred, Function, Global, true),
        ("tail", 0x300, 0x340, Inferred, Function, Local, false),
        ("object", 0x240, 0x240, Declared, Data, Global, true),
    ]);

    assert_eq!(symbolized(&image, 0xff), None);
    assert_eq!(symbolized(&image, 0x100), Some(("outer", 0)));
    assert_eq!(symbolized(&image, 0x13f), Some(("outer", 0x3f)));
    assert_eq!(symbolized(&image, 0x140), Some(("inner", 0)));
    assert_eq!(symbolized(&image, 0x15f), Some(("inner", 0x1f)));
    assert_eq!(symbolized(&image, 0x160), Some(("outer", 0x60)));
    assert_eq!(symbolized(&image, 0x185), Some(("outer", 0x85)));
    assert_eq!(symbolized(&image, 0x1ff), Some(("outer", 0xff)));

    assert_eq!(symbolized(&image, 0x200), None);
    assert_eq!(symbolized(&image, 0x240), None);
    assert_eq!(symbolized(&image, 0x33f), Some(("tail", 0x3f)));
    assert_eq!(
        image
            .symbolize(ImageAddress::new(0x300))
            .map(|location| location.provenance),
        Some(Inferred)
    );
    assert_eq!(symbolized(&image, 0x340), None);
}

#[test]
fn same_extent_aliases_resolve_by_kind_binding_export_and_spelling() {
    use SymbolBinding::{Global, Local, Weak};
    use SymbolExtentProvenance::Declared;
    use SymbolKind::{Function, IndirectFunction};

    let ladder: [TestSymbol; 6] = [
        (
            "_a_resolver",
            0x10,
            0x20,
            Declared,
            IndirectFunction,
            Global,
            true,
        ),
        ("_b_local", 0x10, 0x20, Declared, Function, Local, false),
        ("_c_weak", 0x10, 0x20, Declared, Function, Weak, false),
        ("_d_hidden", 0x10, 0x20, Declared, Function, Global, false),
        ("_e_exported", 0x10, 0x20, Declared, Function, Global, true),
        ("f_exported", 0x10, 0x20, Declared, Function, Global, true),
    ];

    for count in 1..=ladder.len() {
        let image = symbol_test_image(&ladder[..count]);
        assert_eq!(
            symbolized(&image, 0x18).map(|(name, _)| name),
            Some(ladder[count - 1].0),
            "{count} candidates"
        );
    }

    let tied = symbol_test_image(&[
        ("beta", 0x10, 0x20, Declared, Function, Global, true),
        ("alpha", 0x10, 0x20, Declared, Function, Global, true),
    ]);
    assert_eq!(symbolized(&tied, 0x10), Some(("alpha", 0)));
    let aliases = tied
        .code_aliases_at(ImageAddress::new(0x14))
        .expect("same-extent exported aliases");
    assert_eq!(aliases.primary, "alpha");
    assert_eq!(aliases.aliases, vec!["beta".to_owned()]);
    assert_eq!((aliases.start, aliases.end), (0x10, 0x20));
}

#[test]
fn descriptions_prefer_code_then_declared_storage_and_never_guess_a_neighbor() {
    use SymbolBinding::{Global, Local};
    use SymbolExtentProvenance::{Declared, Inferred};
    use SymbolKind::{Data, Function};

    let image = sectioned_symbol_test_image(
        &[
            ("function", 0x100, 0x140, Declared, Function, Global, true),
            ("table", 0x120, 0x130, Declared, Data, Global, true),
            ("outer", 0x800, 0x840, Declared, Data, Global, true),
            ("inner", 0x810, 0x818, Declared, Data, Local, false),
            ("label", 0x880, 0x880, Declared, Data, Global, true),
            ("inside", 0x820, 0x820, Declared, Data, Global, true),
        ],
        &[
            (".text", 0x100, 0x200, true),
            (".data", 0x800, 0x900, false),
            (".overlap", 0x7f0, 0x8f0, false),
        ],
    );
    let described = |address: u64| {
        let description = image.describe(ImageAddress::new(address));
        (
            description
                .section
                .map(|section| (section.name.to_string(), section.offset)),
            description.symbol.map(|symbol| {
                (
                    symbol.name.to_string(),
                    symbol.kind,
                    symbol.offset,
                    symbol.provenance,
                )
            }),
        )
    };

    let text = |offset| Some((".text".to_owned(), offset));
    let data = |offset| Some((".data".to_owned(), offset));
    let symbol =
        |name: &str, kind, offset, provenance| Some((name.to_owned(), kind, offset, provenance));

    assert_eq!(
        described(0x124),
        (text(0x24), symbol("function", Function, 0x24, Declared))
    );
    assert_eq!(described(0x150), (text(0x50), None));
    assert_eq!(
        described(0x814),
        (data(0x14), symbol("inner", Data, 4, Declared))
    );
    assert_eq!(
        described(0x818),
        (data(0x18), symbol("outer", Data, 0x18, Declared))
    );

    assert_eq!(
        described(0x820),
        (data(0x20), symbol("outer", Data, 0x20, Declared))
    );
    assert_eq!(described(0x840), (data(0x40), None));
    assert_eq!(
        described(0x880),
        (data(0x80), symbol("label", Data, 0, Inferred))
    );
    assert_eq!(described(0x881), (data(0x81), None));
    assert_eq!(described(0x7f8), (Some((".overlap".to_owned(), 8)), None));
    assert_eq!(described(0x900), (None, None));
}

#[test]
fn seal_and_runtime_loaders_never_initialize_rayon_global_pool() {
    let range = AddressRange {
        start: ImageAddress::new(0x1000),
        end: ImageAddress::new(0x2000),
    };
    let sealed = seal(TargetDescription::X86_64, range, ModuleMetadata::default())
        .expect("empty metadata seals");
    let raw = crate::image::AlignedBytes::copy_of(sealed.as_bytes()).expect("aligned copy");
    let reopened =
        crate::image::Image::from_bytes(raw, crate::image::Limits::default()).expect("reopen");
    assert_eq!(reopened.as_bytes().len(), sealed.as_bytes().len());

    let jitted = [crate::debug_info::perf_map::Jitted {
        entry: crate::debug_info::perf_map::Entry {
            start: 0x1000,
            end: 0x1100,
            name: Arc::from("js_hot"),
        },
        code: None,
    }];
    let _perf = crate::debug_info::perf_map::load_with_options_for(
        std::path::Path::new("/tmp/perf-1.map"),
        ModuleImageId::new(1),
        range,
        &jitted,
        &[],
        true,
        TargetDescription::X86_64,
    )
    .expect("perf map loads");
    let _runtime = crate::debug_info::runtime_code::load_for(
        std::path::Path::new("[V8 code 0x1000]"),
        ModuleImageId::new(2),
        range,
        TargetDescription::X86_64,
    )
    .expect("runtime code loads");

    // In nextest (process-per-test), `build_global` only succeeds if none of
    // the calls above touched Rayon's unbounded global thread pool.
    if std::env::var_os("NEXTEST_RUN_ID").is_some() {
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build_global()
            .expect("model::seal, perf_map, runtime_code, and Image::from_bytes must stay on microscope_infra::pool");
    }
}

#[test]
fn free_reuses_single_bounded_drop_worker_and_falls_back_synchronously_when_full() {
    use std::sync::{Arc, Condvar, Mutex, mpsc};
    use std::thread::ThreadId;

    struct RecordThread {
        tx: mpsc::Sender<ThreadId>,
    }

    impl Drop for RecordThread {
        fn drop(&mut self) {
            let _ = self.tx.send(std::thread::current().id());
        }
    }

    struct BlockingDrop {
        entered: mpsc::Sender<()>,
        gate: Arc<(Mutex<bool>, Condvar)>,
    }

    impl Drop for BlockingDrop {
        fn drop(&mut self) {
            let _ = self.entered.send(());
            let (lock, cvar) = &*self.gate;
            let released = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let _guard = cvar
                .wait_while(released, |done| !*done)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    let caller = std::thread::current().id();
    let (tx, rx) = mpsc::channel();
    for _ in 0..128 {
        free(RecordThread { tx: tx.clone() }, 2_000);
    }
    drop(tx);

    let mut worker_threads = std::collections::HashSet::new();
    let mut dropped = 0_usize;
    for tid in rx {
        dropped += 1;
        if tid != caller {
            worker_threads.insert(tid);
        }
    }
    assert_eq!(dropped, 128, "every offloaded value must be dropped");
    assert_eq!(
        worker_threads.len(),
        1,
        "heavy churn must reuse a single background drop worker, saw {worker_threads:?}"
    );

    // Block the worker inside a Drop implementation, saturate the bounded queue,
    // and verify overflow drops synchronously on the calling thread instead of
    // spawning extra threads or blocking.
    let (entered_tx, entered_rx) = mpsc::channel();
    let gate = Arc::new((Mutex::new(false), Condvar::new()));
    free(
        BlockingDrop {
            entered: entered_tx,
            gate: Arc::clone(&gate),
        },
        2_000,
    );
    entered_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("drop worker picked up blocker");

    let (overflow_tx, overflow_rx) = mpsc::channel();
    let burst = DROP_QUEUE_CAPACITY + 16;
    for _ in 0..burst {
        free(
            RecordThread {
                tx: overflow_tx.clone(),
            },
            2_000,
        );
    }
    drop(overflow_tx);

    // Release the worker so queued items finish draining.
    {
        let (lock, cvar) = &*gate;
        let mut released = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *released = true;
        drop(released);
        cvar.notify_all();
    }

    let mut sync_drops = 0_usize;
    let mut total_burst = 0_usize;
    let mut burst_workers = std::collections::HashSet::new();
    for tid in overflow_rx {
        total_burst += 1;
        if tid == caller {
            sync_drops += 1;
        } else {
            burst_workers.insert(tid);
        }
    }
    assert_eq!(total_burst, burst);
    assert!(
        sync_drops >= 16,
        "expected >= 16 synchronous overflow drops when queue full, got {sync_drops}"
    );
    assert!(
        burst_workers.len() <= 1,
        "overflow must never spawn extra drop worker threads: {burst_workers:?}"
    );
}
