use crate::support;

use std::collections::BTreeMap;
use std::sync::Arc;

use microscope::{
    Backtrace, EmbeddedSymbolTable, Error, ImageAddress, LoadedModuleSnapshot, ModuleImage,
    StopReason, Symbol, SymbolExtentProvenance, UnwindTermination, VirtualAddress,
};
use support::Scenario;

struct Modules {
    snapshot: LoadedModuleSnapshot,
    images: BTreeMap<microscope::ModuleId, Arc<ModuleImage>>,
}

impl Modules {
    async fn load(scenario: &Scenario) -> Self {
        let snapshot = scenario
            .operation("modules", scenario.handle().loaded_modules())
            .await;
        let mut images = BTreeMap::new();
        for record in snapshot.modules.iter() {
            images.insert(
                record.module.id,
                scenario
                    .operation(
                        "module image",
                        scenario.handle().loaded_module_image(record.module.id),
                    )
                    .await,
            );
        }

        Self { snapshot, images }
    }

    fn bias(&self, module: microscope::ModuleId) -> u64 {
        self.snapshot
            .modules
            .iter()
            .find(|record| record.module.id == module)
            .expect("known module")
            .module
            .load_bias
            .get()
    }

    fn named(&self, file_name: &str) -> (microscope::ModuleId, &ModuleImage) {
        let record = self
            .snapshot
            .modules
            .iter()
            .find(|record| {
                record
                    .path
                    .file_name()
                    .is_some_and(|name| name == file_name)
            })
            .unwrap_or_else(|| panic!("no loaded module named {file_name}"));
        (record.module.id, &self.images[&record.module.id])
    }
}

fn symbol_named<'a>(image: &'a ModuleImage, name: &str) -> Symbol<'a> {
    let matches = image
        .symbols()
        .filter(|symbol| symbol.name() == name)
        .collect::<Vec<_>>();
    let [symbol] = matches.as_slice() else {
        panic!("expected one symbol named {name}, found {matches:#?}");
    };
    *symbol
}

fn assert_frame_symbols_are_consistent(trace: &Backtrace, modules: &Modules, context: &str) {
    for frame in trace.frames.iter() {
        let Some(symbol) = &frame.symbol else {
            continue;
        };

        let module = frame
            .module
            .unwrap_or_else(|| panic!("{context}: symbolized frame without a module"));
        let image = &modules.images[&module];
        let info = image
            .symbol(symbol.symbol)
            .unwrap_or_else(|| panic!("{context}: unknown symbol {symbol:?}"));
        assert_eq!(info.name(), &*symbol.name, "{context}");

        let image_instruction = frame
            .instruction
            .expect("a thread's frame has an instruction")
            .get()
            - modules.bias(module);

        assert_eq!(
            image_instruction - info.address().get(),
            symbol.offset,
            "{context}: frame #{}",
            frame.level
        );

        let extent = info.extent().expect("a frame symbol names code");
        assert_eq!(extent.provenance, symbol.provenance, "{context}");

        let lookup = if frame.level == 0 {
            image_instruction
        } else {
            image_instruction - 1
        };

        assert!(
            extent.range.contains(ImageAddress::new(lookup)),
            "{context}: frame #{} lookup {lookup:#x} is outside {extent:?}",
            frame.level
        );
    }
}

async fn assert_relocated_description(
    scenario: &Scenario,
    modules: &Modules,
    executable: &str,
    (file, name, offset, section, provenance): (&str, &str, u64, &str, SymbolExtentProvenance),
) {
    let (module, image) = modules.named(file);
    let address = modules.bias(module) + symbol_named(image, name).address().get() + offset;
    let found = scenario
        .operation(
            "describe address",
            scenario
                .handle()
                .describe_address(VirtualAddress::new(address)),
        )
        .await
        .module
        .unwrap_or_else(|| panic!("{executable}: {name}+{offset} is in no module"));

    assert_eq!(found.module, module, "{executable}: {name}");
    assert_eq!(
        found.image.section.as_ref().map(|sec| sec.name.as_ref()),
        Some(section),
        "{executable}: {name}"
    );
    assert_eq!(
        found
            .image
            .symbol
            .as_ref()
            .map(|sym| (sym.name.as_ref(), sym.offset, sym.provenance)),
        Some((name, offset, provenance)),
        "{executable}: {name}"
    );
}

async fn run_to_lib_fault(executable: &str) -> (Scenario, Modules, Backtrace) {
    let mut scenario = Scenario::launch(executable);
    let stop = scenario.run_to_stop().await;
    assert!(
        matches!(&stop, StopReason::Exception(exception) if exception.code == 4),
        "{executable}: {stop:?}"
    );

    let modules = Modules::load(&scenario).await;
    let trace = scenario
        .operation("backtrace", scenario.handle().backtrace())
        .await;
    assert_eq!(
        trace.termination,
        UnwindTermination::Complete,
        "{executable}"
    );
    assert_frame_symbols_are_consistent(&trace, &modules, executable);
    (scenario, modules, trace)
}

#[tokio::test]
async fn pie_nopie_and_shared_library_symbols_relocate_with_load_bias() {
    use SymbolExtentProvenance::{Declared, Inferred};

    let idle = Scenario::launch("elf-symbols-gcc-o0");
    assert!(matches!(
        idle.handle().describe_address(VirtualAddress::new(8)).await,
        Err(Error::NotRunning)
    ));
    idle.shutdown().await;

    for (executable, library, is_pie) in [
        ("elf-symbols-gcc-o0", "libelf-symbols-gcc.so", true),
        ("elf-symbols-gcc-nopie", "libelf-symbols-gcc.so", false),
    ] {
        let (scenario, modules, trace) = run_to_lib_fault(executable).await;
        let (exec_module, exec_image) = modules.named(executable);
        let (lib_module, _) = modules.named(library);
        let exec_bias = modules.bias(exec_module);

        assert_eq!(exec_bias != 0, is_pie, "{executable}: bias {exec_bias:#x}");
        assert_ne!(modules.bias(lib_module), 0, "{executable}: library bias");

        let main_addr = scenario
            .operation("main address", scenario.handle().runtime_address("main"))
            .await;
        assert_eq!(
            main_addr.get(),
            exec_bias + symbol_named(exec_image, "main").address().get(),
            "{executable}"
        );

        let location = scenario
            .operation("location", scenario.handle().current_location())
            .await;
        assert_eq!(location.module, lib_module, "{executable}");
        assert_eq!(Some(location.address), trace.frames[0].instruction);
        assert!(location.image.function.is_none() && location.image.source.is_none());
        assert_eq!(
            location.image.symbol.as_ref().map(|sym| sym.name.as_ref()),
            Some("lib_fault"),
            "{executable}"
        );
        assert!(matches!(
            scenario.handle().source_context(3).await,
            Err(Error::SourceLocationUnavailable)
        ));

        for probe in [
            (library, "asm_nested_outer", 9, ".text", Declared),
            (library, "asm_data_outer", 4, ".data", Declared),
            (library, "asm_data_unsized", 0, ".data", Inferred),
            (library, "asm_bss_object", 31, ".bss", Declared),
            (executable, "symbols_sink", 3, ".bss", Declared),
        ] {
            assert_relocated_description(&scenario, &modules, executable, probe).await;
        }

        let unmapped = scenario
            .operation(
                "describe unmapped address",
                scenario.handle().describe_address(VirtualAddress::new(8)),
            )
            .await;
        assert_eq!(unmapped.module, None, "{executable}");
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn stripped_and_minidebug_libraries_fall_back_to_dynamic_and_embedded_symbols() {
    for (executable, library, expected_embedded, has_static_helper) in [
        (
            "elf-symbols-stripped",
            "libelf-symbols-stripped.so",
            EmbeddedSymbolTable::Absent,
            false,
        ),
        (
            "elf-symbols-minidebug",
            "libelf-symbols-minidebug.so",
            EmbeddedSymbolTable::Loaded,
            true,
        ),
    ] {
        let (scenario, modules, trace) = run_to_lib_fault(executable).await;
        let (lib_module, lib_image) = modules.named(library);
        let sources = lib_image.symbol_sources();
        assert!(
            sources.dynamic_table && !sources.static_table,
            "{executable}"
        );
        assert_eq!(sources.embedded_table, expected_embedded, "{executable}");

        assert_eq!(trace.frames[0].module, Some(lib_module), "{executable}");
        assert_eq!(
            trace.frames[0].symbol.as_ref().map(|sym| sym.name.as_ref()),
            Some("lib_fault"),
            "{executable}"
        );

        let exported_pos = trace
            .frames
            .iter()
            .position(|frame| {
                frame
                    .symbol
                    .as_ref()
                    .is_some_and(|sym| sym.name.as_ref() == "lib_exported_entry")
            })
            .unwrap_or_else(|| panic!("{executable}: missing lib_exported_entry in {trace:#?}"));
        assert_eq!(trace.frames[exported_pos].module, Some(lib_module));

        let helper = &trace.frames[exported_pos - 1];
        assert_eq!(helper.module, Some(lib_module), "{executable}");
        assert_eq!(
            helper.symbol.as_ref().map(|sym| sym.name.as_ref()),
            has_static_helper.then_some("lib_static_helper"),
            "{executable}: {helper:#?}"
        );

        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn thread_local_symbols_have_no_runtime_address() {
    let mut scenario = Scenario::new("tls", Scenario::fixture("globals-tls-gcc"));
    scenario.add_breakpoint("main").await;
    scenario.run_to_stop().await;

    assert!(matches!(
        scenario.handle().runtime_address("tls_pointer").await,
        Err(Error::SymbolNotFound(name)) if name == "tls_pointer"
    ));

    let main = scenario
        .operation("main address", scenario.handle().runtime_address("main"))
        .await;
    let location = scenario
        .operation("location", scenario.handle().current_location())
        .await;
    let symbol = location.image.symbol.expect("main is a code symbol");
    assert_eq!(symbol.name.as_ref(), "main");
    assert_eq!(main.get() + symbol.offset, location.address.get());

    scenario.shutdown().await;
}

#[tokio::test]
async fn instructions_outside_every_module_have_no_location() {
    let mut scenario =
        Scenario::new("null call", Scenario::fixture("c-stepping")).with_args(&["null-call"]);
    let stop = scenario.run_to_stop().await;
    assert!(
        matches!(&stop, StopReason::Exception(exception) if exception.code == 11),
        "{stop:?}"
    );

    assert!(matches!(
        scenario.handle().current_location().await,
        Err(Error::AddressOutsideModule)
    ));

    let trace = scenario
        .operation("backtrace", scenario.handle().backtrace())
        .await;
    let [frame] = &trace.frames[..] else {
        panic!("{trace:#?}");
    };
    assert_eq!(
        frame
            .instruction
            .expect("a thread's frame has an instruction")
            .get(),
        0
    );
    assert!(frame.module.is_none() && frame.symbol.is_none() && frame.function.is_none());
    assert!(
        matches!(trace.termination, UnwindTermination::ModuleNotFound { address } if address.get() == 0),
        "{trace:#?}"
    );

    scenario.shutdown().await;
}
