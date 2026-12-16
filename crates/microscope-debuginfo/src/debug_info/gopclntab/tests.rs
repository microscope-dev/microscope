use super::*;

const SEED: &[u8] = include_bytes!("../../../../../fuzz/corpus/gopclntab/inlined-call");

#[test]
fn the_fuzz_seed_is_a_table_of_functions() {
    let word = SEED[8..16].try_into().expect("eight bytes");
    let gofunc = 0x1000 + u64::from_le_bytes(word) % 0x1_0000;
    let release = GoRelease {
        major: 1,
        minor: 27,
    };
    let table = GoTable::parse(SEED.into(), 0x1000, 0x40_0000, Some(gofunc), Some(release))
        .expect("the seed parses");
    assert!(!table.functions().is_empty());
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(256))]

    /// Everything a damaged table decodes keeps what its decoding
    /// promises: ranges within their functions, lookups that find the
    /// function holding an address, and line tables that seal.
    #[test]
    fn a_damaged_tables_decodings_keep_their_promises(
        writes in proptest::collection::vec(
            (proptest::prelude::any::<proptest::sample::Index>(), proptest::prelude::any::<u8>()),
            0..6,
        ),
        cut in proptest::prelude::any::<proptest::sample::Index>(),
        whole in proptest::prelude::any::<bool>(),
    ) {
        let mut bytes = SEED.to_vec();
        for (at, byte) in writes {
            let at = at.index(bytes.len());
            bytes[at] = byte;
        }
        if !whole {
            bytes.truncate(cut.index(bytes.len() + 1));
        }

        fuzz(&bytes);
    }

    #[test]
    fn any_tables_decodings_keep_their_promises(
        bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..256),
    ) {
        fuzz(&bytes);
    }
}

fn fixture(name: &str) -> Vec<u8> {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("build/test-programs")
        .join(name);

    std::fs::read(&path).unwrap_or_else(|error| {
        panic!(
            "missing {}: {error}; run `just build-test-programs`",
            path.display()
        )
    })
}

#[test]
fn the_reader_agrees_with_go_debug_gosym() {
    for name in ["callers-go", "callers-go-stripped"] {
        let bytes = fixture(name);
        let object = object::File::parse(bytes.as_slice()).expect("parse the fixture");
        let table = load(&object)
            .expect("read the function table")
            .expect("a Go image has a function table");
        let oracle = String::from_utf8(fixture(&format!("{name}.gosym"))).expect("text");
        let mut lines = oracle.lines();
        assert_eq!(lines.next(), Some("microscope-gosym-oracle-v1"));
        let hex = |field: &str| {
            u64::from_str_radix(field.trim_start_matches("0x"), 16).expect("hex address")
        };

        let mut functions = Vec::new();
        let mut positions = 0;

        for line in lines {
            match line.split('\t').collect::<Vec<_>>().as_slice() {
                ["func", entry, end, function] => {
                    functions.push((hex(entry), hex(end), (*function).to_owned()));
                }
                ["line", pc, file, line] => {
                    let pc = hex(pc);
                    let function = table.function_containing(pc).expect("a sampled function");
                    let expected = (!file.is_empty()).then(|| GoPosition {
                        file: (*file).into(),
                        line: line.parse().expect("line number"),
                    });
                    assert_eq!(
                        table.position(function, pc).expect("read the position"),
                        expected,
                        "{name}: {pc:#x}"
                    );
                    positions += 1;
                }
                other => panic!("unknown oracle line {other:?}"),
            }
        }

        let read = table
            .functions()
            .iter()
            .map(|function| {
                let name = table.name(function).expect("a name");
                (function.entry, function.end, name.to_string())
            })
            .collect::<Vec<_>>();
        assert_eq!(read, functions, "{name}");
        assert!(functions.len() > 1000 && positions > 3000, "{name}");
    }
}

#[test]
fn prologue_ends_agree_with_go_dwarf() {
    use object::{Object, ObjectSection};

    for name in ["callers-go", "crash-go-o0"] {
        let bytes = fixture(name);
        let object = object::File::parse(bytes.as_slice()).expect("parse the fixture");
        let table = load(&object).expect("read the table").expect("a table");
        let text = object.section_by_name(".text").expect("a text section");
        let code_bytes = text.data().expect("text bytes");
        let code = |address: u64, length: usize| {
            let start = usize::try_from(address.checked_sub(text.address())?).ok()?;
            code_bytes.get(start..start.checked_add(length)?)
        };

        let image = crate::debug_info::load_program(
            std::path::Path::new(name),
            &bytes,
            &crate::debug_info::DebugFileSearch::default(),
        )
        .expect("load the fixture's DWARF")
        .image;
        let mut compared = 0;

        for instance in image.code_instances().filter(|instance| {
            matches!(
                instance.kind(),
                microscope_core::CodeInstanceKind::OutOfLine
            )
        }) {
            let entry = instance.ranges().next().expect("a range").start.get();
            let Some(function) = table
                .function_containing(entry)
                .filter(|function| function.entry == entry && !function.facts.assembly)
            else {
                continue;
            };

            let marked = image
                .recommended_entries_for_instance(instance.id())
                .filter(|entry| entry.provenance == microscope_core::EntryProvenance::Statement)
                .map(|entry| entry.address.get())
                .collect::<Vec<_>>();
            let derived = table.prologue(function, code).expect("a prologue").end;
            assert_eq!(
                marked,
                derived.into_iter().collect::<Vec<_>>(),
                "{name}: {}",
                table.name(function).expect("a name")
            );
            compared += 1;
        }

        assert!(compared > 1000, "{name}: {compared}");
    }
}
