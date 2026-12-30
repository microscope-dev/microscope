use std::path::{Path, PathBuf};

use crate::extract::{self, layouts};
use crate::layout::{Constant, DYNAMIC_SYMBOLS, DispatchTable, Field};
use microscope_core::ImageAddress;

const BYTECODE_SIZES: &str = "_ZN2v88internal11interpreter9Bytecodes14kBytecodeSizesE";

fn check_bytecode_sizes(entry: &str, object: &object::File<'_>, version: crate::layout::V8Version) {
    use object::{Object, ObjectSection, ObjectSymbol, SectionKind};

    let generated = crate::layout::bytecode_sizes(version)
        .unwrap_or_else(|problem| panic!("{entry}: {problem}"));

    let symbol = object
        .symbols()
        .find(|symbol| symbol.name() == Ok(BYTECODE_SIZES));
    if let Some(symbol) = symbol {
        let section = object
            .section_by_index(symbol.section_index().expect("a section"))
            .expect("the symbol's section");
        let own = section
            .data_range(symbol.address(), symbol.size())
            .expect("the section's data")
            .expect("the symbol's bytes");
        assert_eq!(own, generated, "{entry}: kBytecodeSizes");
        return;
    }

    assert_eq!(entry, "debian-24", "{entry}: no {BYTECODE_SIZES}");
    let found: usize = object
        .sections()
        .filter(|section| section.kind() == SectionKind::ReadOnlyData)
        .map(|section| {
            let bytes = section.data().expect("the section's data");
            bytes
                .windows(generated.len())
                .filter(|window| *window == generated)
                .count()
        })
        .sum();
    assert_eq!(found, 1, "{entry}: copies of the generated sizes");
}

pub(in crate::extract) fn matrix() -> Vec<(&'static str, PathBuf, (u32, u32))> {
    let root = PathBuf::from(
        std::env::var_os("MICROSCOPE_NODE")
            .expect("MICROSCOPE_NODE names the Node builds; run tests in the dev shell"),
    );
    [
        ("26", (14, 6)),
        ("24", (13, 6)),
        ("22", (12, 4)),
        ("nixpkgs-24", (13, 6)),
        ("debian-24", (13, 6)),
    ]
    .into_iter()
    .map(|(entry, version)| {
        let path = if entry == "debian-24" {
            root.join("debian-24/root/usr/lib/x86_64-linux-gnu/libnode.so.137")
        } else {
            root.join(entry).join("node")
        };
        (entry, path, version)
    })
    .collect()
}

#[test]
fn every_build_in_the_matrix_binds_to_its_layout() {
    for (entry, path, (major, minor)) in matrix() {
        let data = std::fs::read(&path)
            .unwrap_or_else(|error| panic!("{entry}: read {}: {error}", path.display()));
        let object = object::File::parse(data.as_slice()).expect("an ELF file");
        let runtime = extract::runtime(&object).unwrap_or_else(|| panic!("{entry}: no V8 runtime"));
        assert_eq!(
            (runtime.version.major, runtime.version.minor),
            (major, minor),
            "{entry}: V8 {}",
            runtime.version
        );
        assert_eq!(
            runtime.flags & DYNAMIC_SYMBOLS != 0,
            entry == "debian-24",
            "{entry}: only Debian's libnode names its constants only dynamically"
        );

        let layout = runtime
            .layout
            .unwrap_or_else(|problem| panic!("{entry}: {problem}"));
        let generated = layouts::GENERATED
            .iter()
            .find(|generated| (generated.major, generated.minor) == (major, minor))
            .expect("a generated layout");

        assert_eq!(layout.field(Field::JSFunctionSharedFunctionInfo), Some(32));
        assert_eq!(layout.field(Field::HeapObjectMap), Some(0));
        assert_eq!(layout.field(Field::StringLength), Some(12));
        let exports = extract::exports(&object);
        let checked: usize = extract::CHECKED_FIELDS
            .iter()
            .map(|(_, name)| extract::class_values(&exports.values, name).count())
            .sum();
        let types = exports
            .values
            .keys()
            .filter_map(|name| name.strip_prefix("v8dbg_type_")?.rsplit_once("__"))
            .filter(|(_, name)| generated.instance_type(name).is_some())
            .count();
        let exported_types = match minor {
            4 => 204,
            6 if major == 13 => 215,
            _ => 217,
        };
        let checked_map = generated.checked_entries();
        let constants = checked_map
            .keys()
            .filter(|name| exports.values.contains_key(&format!("v8dbg_{name}")))
            .count();
        assert!(checked >= 55, "{entry}: {checked} fields checked");
        assert!(
            types >= exported_types,
            "{entry}: {types} instance types checked"
        );
        let unexported: Vec<_> = checked_map
            .keys()
            .copied()
            .filter(|name| !exports.values.contains_key(&format!("v8dbg_{name}")))
            .filter(|name| !name.starts_with("DeoptimizationData"))
            .collect();
        assert!(
            unexported.is_empty(),
            "{entry}: {unexported:?} are not exported"
        );

        check_code_fields(entry, &object, &layout, (major, minor));

        let node = runtime
            .node
            .as_ref()
            .unwrap_or_else(|problem| panic!("{entry}: {problem}"));
        let line = entry.rsplit('-').next().expect("an entry");
        assert_eq!(node.major.to_string(), line, "{entry}: Node {node}");
        let text = format!("v{node}\0");
        assert!(
            memchr::memmem::find(&data, text.as_bytes()).is_some(),
            "{entry}: Node {node}, which the binary does not name"
        );

        check_accessors(
            entry,
            &object,
            &runtime.dispatch_table,
            &runtime.embedded_blob,
        );

        assert_eq!(layout.constant(Constant::TaggedSize), Some(8), "{entry}");
        assert_eq!(layout.constant(Constant::SmiTag), Some(0), "{entry}");
        assert!(
            layout
                .constant(Constant::OffFpFunction)
                .is_some_and(|offset| offset < 0),
            "{entry}"
        );
        check_bytecode_sizes(entry, &object, runtime.version);
        check_builtins(entry, &path, runtime.version);
        check_inspector(entry, &object, &runtime.inspector);
        check_tasks(entry, &runtime.tasks, (major, minor));
        eprintln!(
            "{entry}: V8 {}, {checked} field constants, {types} instance types, and \
             {constants} header constants agree; dispatch table {:?}; embedded blob {:?}; \
             Node {node}",
            runtime.version, runtime.dispatch_table, runtime.embedded_blob
        );
    }
}

fn check_builtins(entry: &str, path: &Path, version: crate::layout::V8Version) {
    let (count, numbers) =
        crate::layout::builtins(version).unwrap_or_else(|problem| panic!("{entry}: {problem}"));
    let names = extract::builtins::names(path);
    assert_eq!(names.len(), count as usize, "{entry}: how many builtins");
    for (builtin, number) in numbers {
        assert_eq!(
            names[usize::try_from(*number).expect("a number")],
            builtin.name(),
            "{entry}: builtin {number}"
        );
    }
}

fn check_inspector(
    entry: &str,
    object: &object::File<'_>,
    inspector: &Result<crate::layout::NodeInspector, std::sync::Arc<str>>,
) {
    use object::Object;

    let inspector = inspector
        .as_ref()
        .unwrap_or_else(|problem| panic!("{entry}: {problem}"));
    assert_ne!(inspector.registry.get(), 0, "{entry}");
    assert!(inspector.startup.is_some(), "{entry}: no proven startup");
    let close = if entry == "debian-24" {
        assert_eq!(object.symbols().count(), 0, "{entry}: a symbol table");
        assert_eq!(
            (
                inspector.registry,
                inspector.vector,
                inspector.signal_handler
            ),
            (
                ImageAddress::new(0x464_f830),
                true,
                ImageAddress::new(0x85_5b40)
            ),
            "{entry}: activation"
        );
        (0x85_bc80, 0x85_63d0)
    } else {
        let named = |name| {
            extract::inspector::named_function(object, name)
                .unwrap_or_else(|| panic!("{entry}: {name}"))
                .0
        };
        (
            named(extract::inspector::DISPATCH),
            named(extract::inspector::STOP),
        )
    };
    assert_eq!(
        inspector.close,
        Some((ImageAddress::new(close.0), ImageAddress::new(close.1))),
        "{entry}: close"
    );
}

fn check_tasks(
    entry: &str,
    tasks: &Result<crate::layout::NodeTasks, std::sync::Arc<str>>,
    (major, minor): (u32, u32),
) {
    let tasks = tasks
        .as_ref()
        .unwrap_or_else(|problem| panic!("{entry}: {problem}"));
    let context = match (major, minor) {
        (12, 4) => 0x120,
        (13, 6) => 0x150,
        _ => 0x158,
    };
    assert_eq!(tasks.current_context, context, "{entry}");
    assert_eq!(
        (tasks.environment_slot, tasks.tag_slot),
        (0x10f, 0x147),
        "{entry}: kEnvironment 32 and kContextTag 39 of an EmbedderDataArray"
    );
    assert_eq!(
        (tasks.provider_type, tasks.async_id),
        (0x30, 0x38),
        "{entry}"
    );
    assert_eq!(
        tasks.object_wrapper,
        if major == 12 { 0x20 } else { 0x28 },
        "{entry}"
    );
    let measured = match entry {
        "22" => Some((0xb80, 0x288)),
        "24" | "debian-24" => Some((0xbc8, 0x280)),
        "26" => Some((0xc88, 0x288)),
        "nixpkgs-24" => Some((0xbd0, 0x280)),
        _ => None,
    };
    if let Some(measured) = measured {
        assert_eq!(
            (tasks.principal_realm, tasks.timers_callback),
            measured,
            "{entry}"
        );
    }
    assert_eq!(
        tasks.pool.is_some(),
        matches!(entry, "22" | "24" | "26"),
        "{entry}: only the official builds link libuv statically"
    );
}

fn defines(object: &object::File<'_>, name: &str) -> bool {
    use object::{Object, ObjectSymbol};

    object
        .symbols()
        .chain(object.dynamic_symbols())
        .any(|symbol| symbol.is_definition() && symbol.name() == Ok(name))
}

fn variable(object: &object::File<'_>, part: &str) -> Option<ImageAddress> {
    use object::{Object, ObjectSymbol};

    object
        .symbols()
        .find(|symbol| {
            symbol.name().is_ok_and(|name| {
                name.starts_with("_ZN2v88internal12_GLOBAL__N_1") && name.contains(part)
            })
        })
        .map(|symbol| ImageAddress::new(symbol.address()))
}

fn check_accessors(
    entry: &str,
    object: &object::File<'_>,
    dispatch: &Result<Option<DispatchTable>, std::sync::Arc<str>>,
    blob: &Result<crate::layout::EmbeddedBlob, std::sync::Arc<str>>,
) {
    let group = {
        use object::{Object, ObjectSymbol};
        object
            .symbols()
            .find(|symbol| {
                symbol.name() == Ok("_ZN2v88internal12IsolateGroup22default_isolate_group_E")
            })
            .map(|symbol| ImageAddress::new(symbol.address()))
    };
    match entry {
        "22" => assert_eq!(dispatch, &Ok(None), "{entry}"),
        "26" => {
            assert_eq!(
                dispatch,
                &Ok(Some(DispatchTable::Isolate { offset: 0x268 })),
                "{entry}"
            );
        }
        "24" | "nixpkgs-24" => {
            let group = group.expect("IsolateGroup::default_isolate_group_");
            assert_eq!(
                dispatch,
                &Ok(Some(DispatchTable::Group {
                    group,
                    offset: 0x3270
                })),
                "{entry}"
            );
            assert_eq!(
                extract::accessors::exported_dispatch_table(object).map(Some),
                *dispatch,
                "{entry}: from exported code"
            );
        }
        _ => {
            let what = "Debian's js_dispatch_table_address";
            let accessor = extract::accessors::instructions(object, 0xdb_5140)
                .and_then(|code| extract::accessors::decode_dispatch_table(&code, what))
                .map(Some);
            let group = ImageAddress::new(0x465_e7e0);
            assert_eq!(
                accessor,
                Ok(Some(DispatchTable::Group {
                    group,
                    offset: 0x3270
                })),
                "{entry}"
            );
            assert_eq!(dispatch, &accessor, "{entry}");
        }
    }

    let blob = blob
        .as_ref()
        .unwrap_or_else(|problem| panic!("{entry}: {problem}"));
    let names = [
        ("27current_embedded_blob_code_E", blob.code),
        ("32current_embedded_blob_code_size_E", blob.code_size),
        ("27current_embedded_blob_data_E", blob.data),
        ("32current_embedded_blob_data_size_E", blob.data_size),
    ];
    if entry == "debian-24" {
        let addresses = names.map(|(_, at)| at.get());
        assert_eq!(addresses, [0x465_c518, 0x465_c510, 0x465_c508, 0x465_c500]);
        return;
    }
    for (part, decoded) in names {
        assert_eq!(variable(object, part), Some(decoded), "{entry}: {part}");
    }
}

fn check_code_fields(
    entry: &str,
    object: &object::File<'_>,
    layout: &crate::layout::V8Layout,
    (major, minor): (u32, u32),
) {
    let code = |field: Field| layout.field(field).unwrap_or(u64::MAX);
    assert_eq!(code(Field::CodeInstructionStart), 40, "{entry}");
    assert_eq!(code(Field::CodeWrapperCode), 8, "{entry}");
    let (flags, builtin_id) = match (major, minor) {
        (12, 4) => (48, 80),
        (13, 6) => (52, 86),
        _ => (52, 90),
    };
    assert_eq!(
        (code(Field::CodeFlags), code(Field::CodeBuiltinId)),
        (flags, builtin_id),
        "{entry}"
    );
    if (major, minor) == (14, 6) {
        assert!(
            defines(
                object,
                "_ZN2v88internal4Code11DisassembleEPKcRSoPNS0_7IsolateEm"
            ),
            "{entry}: built without the disassembler the layout assumes"
        );
    }
}
