use super::*;

async fn deref_variable(
    scenario: &Scenario,
    variable: microscope::Variable,
    context: &str,
) -> microscope::DereferencedValue {
    let VariableState::Available {
        dereference: microscope::DereferenceState::Available(reference),
        ..
    } = variable.state
    else {
        panic!("{context}: pointer was unavailable: {:?}", variable.state);
    };
    scenario
        .operation(
            "dereference pointer",
            scenario.handle().dereference(reference),
        )
        .await
}

async fn loaded_global_entry(
    scenario: &Scenario,
    entry: &microscope::LoadedGlobalVariableInfo,
) -> (microscope::GlobalVariableReference, microscope::Variable) {
    let module = entry.module.expect("DSO is loaded");
    let reference = microscope::GlobalVariableReference {
        module: module.id,
        image: entry.image,
        variable: entry.variable.id,
    };
    let value = scenario
        .operation(
            &format!("loaded global {}", entry.variable.name),
            scenario.handle().loaded_global(reference),
        )
        .await;
    (reference, value)
}

#[tokio::test]
async fn structural_inspection_preserves_dots_in_global_roots_before_selecting_members() {
    let fixture = "records-go-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.add_source_breakpoint("main.go", 22).await;
    run_go_to_breakpoint(&mut scenario, fixture).await;

    let root = inspect_path(&scenario, &["main", "globalRecord"]).await;
    record_page(&scenario, &root.state, 2, fixture).await;
    let member = inspect_path(&scenario, &["main", "globalRecord", "inner", "signedValue"]).await;
    assert_signed(&member.state, -7, fixture);

    resume_go_to_exit(&mut scenario, fixture).await;
    assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
}

const CPP_GLOBALS: &[&str] = &[
    "fixture::alpha::duplicate",
    "fixture::Holder::member",
    "fixture::Holder::constexpr_member",
];

#[tokio::test]
async fn global_catalogs_normalize_qualification_and_optimized_storage_and_list_in_pages() {
    for (fixture, expected) in [
        ("globals-c-gcc-o0", &["external_value", "duplicate"][..]),
        ("globals-cpp-gcc-o0", CPP_GLOBALS),
        ("globals-cpp-clang-o0", CPP_GLOBALS),
        (
            "globals-rust-o0",
            &[
                "globals::ROOT_IMMUTABLE",
                "globals::alpha::DUPLICATE",
                "globals::beta::DUPLICATE",
            ][..],
        ),
        (
            "globals-go-o0",
            &["main.packageValue", "main.packageMutable"][..],
        ),
        (
            "globals-zig-o0",
            &[
                "globals.root_value",
                "globals.Alpha.duplicate",
                "globals.Beta.duplicate",
            ][..],
        ),
    ] {
        let debugger = Debugger::new(Scenario::fixture(fixture)).expect("load global catalog");
        let handle = debugger.handle();
        let image = handle.module_image();
        for qualified in expected {
            catalog_global(&image, qualified);
        }
        for global in image.globals() {
            if let microscope::GlobalVariableType::Resolved(type_info) = &global.type_info {
                assert_eq!(
                    image.type_info(type_info.reference),
                    Some(type_info),
                    "{fixture}: global {} published type metadata that disagrees with its type graph node",
                    global.qualified_name
                );
            }
        }

        if fixture == "globals-go-o0" {
            let page = |offset, limit| {
                handle.globals(microscope::GlobalVariableQuery {
                    filter: Some("main.package".to_owned()),
                    offset,
                    limit,
                })
            };
            let first = page(0, 1).await.expect("first global page");
            let second = page(1, 1).await.expect("second global page");
            assert_eq!(
                (first.offset, first.total, first.variables.len()),
                (0, 7, 1)
            );
            assert_eq!((second.total, second.variables.len()), (7, 1));
            assert!(first.variables[0].module.is_none());
            assert!(
                first.variables[0].variable.qualified_name
                    < second.variables[0].variable.qualified_name
            );
            assert!(matches!(
                page(0, 0).await,
                Err(Error::InvalidGlobalPageLimit(0))
            ));
        }

        debugger
            .shutdown()
            .await
            .expect("shut down catalog debugger");
    }

    for fixture in ["globals-rust-o2", "globals-zig-o2"] {
        let debugger = Debugger::new(Scenario::fixture(fixture)).expect("load optimized catalog");
        let handle = debugger.handle();
        let global = handle
            .module_image()
            .globals()
            .find(|global| matches!(global.name.as_ref(), "OPTIMIZED_AWAY" | "root_constant"))
            .unwrap_or_else(|| panic!("{fixture} missing optimized global"));
        assert!(matches!(
            global.type_info,
            microscope::GlobalVariableType::Resolved(_)
        ));
        debugger
            .shutdown()
            .await
            .expect("shut down catalog debugger");
    }
}

#[tokio::test]
async fn c_globals_cover_local_shadowing_collisions_relocation_and_optimization() {
    for fixture in [
        "globals-c-gcc-o0",
        "globals-c-clang-o0",
        "globals-c-gcc-o2",
        "globals-c-clang-o2",
        "globals-c-gcc-nopie",
    ] {
        let mut scenario = Scenario::launch(fixture);
        scenario.run_to_line("main.c", 9).await;

        let shadow = var(&scenario, "external_value").await;
        assert_eq!(shadow.kind, VariableKind::Local);
        assert_variable_value(&shadow, ScalarValue::Signed(999));

        let external = catalog_global(&scenario.handle().module_image(), "external_value");
        let external = scenario
            .operation(
                "inspect exact external global",
                scenario.handle().main_global(external.id),
            )
            .await;
        assert_eq!(external.kind, VariableKind::Global);
        assert!(external.global.is_some());
        assert_variable_value(&external, ScalarValue::Signed(101));

        let dereferenced =
            deref_variable(&scenario, var(&scenario, "external_pointer").await, fixture).await;
        assert_signed(&dereferenced.state, 101, fixture);

        for (name, expected) in [("one.c::duplicate", 201), ("two.c::duplicate", 202)] {
            assert_variable_value(&var(&scenario, name).await, ScalarValue::Signed(expected));
        }
        assert!(matches!(
            scenario.handle().variable("duplicate").await,
            Err(Error::AmbiguousGlobalVariable { .. })
        ));

        assert_exits_zero(&mut scenario).await;
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn cpp_globals_resolve_namespaces_static_members_specifications_and_constants() {
    for fixture in [
        "globals-cpp-gcc-o0",
        "globals-cpp-clang-o0",
        "globals-cpp-gcc-o2",
        "globals-cpp-clang-o2",
    ] {
        let mut scenario = Scenario::launch(fixture);
        scenario.run_to("inspect_globals").await;

        for (name, expected) in [
            ("fixture::alpha::duplicate", 121),
            ("fixture::beta::duplicate", 122),
            ("fixture::Holder::member", 131),
            ("fixture::Holder::inline_member", 132),
            ("fixture::Holder::constexpr_member", 133),
            ("fixture::Holder::negative_constexpr_member", -123),
            ("fixture::{anonymous}::anonymous_value", 123),
        ] {
            assert_variable_value(&var(&scenario, name).await, ScalarValue::Signed(expected));
        }
        assert!(matches!(
            scenario.handle().variable("duplicate").await,
            Err(Error::AmbiguousGlobalVariable { .. })
        ));

        assert_exits_zero(&mut scenario).await;
        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn rust_globals_preserve_module_qualification_and_honest_optimized_unavailability() {
    let mut scenario = Scenario::launch("globals-rust-o0");
    scenario.run_to("inspect_globals").await;

    for (name, expected) in [
        ("globals::ROOT_IMMUTABLE", 141),
        ("globals::ROOT_MUTABLE", 142),
        ("globals::alpha::DUPLICATE", 151),
        ("globals::beta::DUPLICATE", 152),
    ] {
        assert_variable_value(&var(&scenario, name).await, ScalarValue::Signed(expected));
    }
    assert!(matches!(
        scenario.handle().variable("DUPLICATE").await,
        Err(Error::AmbiguousGlobalVariable { .. })
    ));
    assert_signed(
        &dereference_named(&scenario, "globals::ROOT_POINTER", 1)
            .await
            .state,
        157,
        "globals-rust-o0",
    );
    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;

    let mut optimized = Scenario::launch("globals-rust-o2");
    optimized.run_to("inspect_globals").await;
    let root = var(&optimized, "globals::ROOT_IMMUTABLE").await;
    assert!(matches!(
        root.state,
        VariableState::Unavailable(
            microscope::VariableUnavailableReason::OptimizedOut(_)
                | microscope::VariableUnavailableReason::UnavailableAtInstruction,
        )
    ));
    assert_signed(
        &dereference_named(&optimized, "globals::ROOT_POINTER", 1)
            .await
            .state,
        157,
        "globals-rust-o2",
    );
    assert_exits_zero(&mut optimized).await;
    optimized.shutdown().await;
}

#[tokio::test]
async fn go_code_names_what_its_package_has_without_the_package() {
    let mut scenario = Scenario::launch("globals-go-o0");
    scenario.bp("shop.Check").await;
    run_go_to_breakpoint(&mut scenario, "globals-go-o0").await;

    // A parameter comes before the package's variable of the same name.
    for (name, expected) in [("Stock", 1), ("packageValue", 6), ("Limit as i64", 10)] {
        assert_eq!(scenario.eval_i128(name).await, expected, "{name}");
    }

    let trace = scenario.bt().await;
    scenario
        .operation(
            "select main",
            scenario.handle().select_frame(trace.frames[1].id),
        )
        .await;
    assert_eq!(scenario.eval_i128("packageValue").await, 161);
    let missing = microscope::Expression::parse("Limit").expect("an expression");
    assert!(scenario.handle().evaluate(&missing).await.is_err());
    scenario.shutdown().await;
}

#[tokio::test]
async fn go_untyped_and_builtin_constants_are_readable() {
    let mut scenario = Scenario::launch("globals-go-o0");
    scenario.bp("shop.Check").await;
    run_go_to_breakpoint(&mut scenario, "globals-go-o0").await;

    for (expr, expected) in [
        ("ShopLimit", 20),
        ("TypedLimit", 30),
        ("main.MainLimit", 10),
        ("main.NegativeLimit", -5),
        ("ShopLimit + main.MainLimit", 30),
    ] {
        assert_eq!(scenario.eval_val(expr).await.integer(), expected, "{expr}");
    }

    let trace = scenario.bt().await;
    scenario
        .operation(
            "select main",
            scenario.handle().select_frame(trace.frames[1].id),
        )
        .await;
    for (expr, expected) in [
        ("MainLimit", 10),
        ("NegativeLimit", -5),
        ("main.MainLimit", 10),
        ("MainLimit + 5", 15),
    ] {
        assert_eq!(scenario.eval_val(expr).await.integer(), expected, "{expr}");
    }
    let missing = microscope::Expression::parse("ShopLimit").expect("an expression");
    assert!(scenario.handle().evaluate(&missing).await.is_err());
    scenario.shutdown().await;
}

#[tokio::test]
async fn go_package_globals_are_printable_without_source_stepping() {
    let fixture = "globals-go-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.bp("main.inspectGlobals").await;
    run_go_to_breakpoint(&mut scenario, fixture).await;

    for (name, expected) in [("main.packageValue", 161), ("main.packageMutable", 162)] {
        assert_variable_value(&var(&scenario, name).await, ScalarValue::Signed(expected));
    }
    assert_signed(
        &dereference_named(&scenario, "main.packagePointer", 1)
            .await
            .state,
        162,
        fixture,
    );
    assert_signed(
        &dereference_named(&scenario, "main.packagePointerPointer", 2)
            .await
            .state,
        162,
        fixture,
    );
    let nil = var(&scenario, "main.packageNil").await;
    assert!(matches!(
        nil.state,
        VariableState::Available {
            dereference: microscope::DereferenceState::Unavailable {
                reason: microscope::DereferenceUnavailableReason::Null,
                ..
            },
            ..
        }
    ));

    let pair = dereference_named(&scenario, "main.packagePairPointer", 1).await;
    record_page(&scenario, &pair.state, 2, fixture).await;
    resume_go_to_exit(&mut scenario, fixture).await;
    assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));

    let debugger =
        Debugger::new(Scenario::fixture("globals-go-o2")).expect("load optimized Go globals");
    let handle = debugger.handle();
    catalog_global(&handle.module_image(), "main.packageValue");
    let pointer = catalog_global(&handle.module_image(), "main.packagePointer");
    assert!(matches!(
        &pointer.type_info,
        microscope::GlobalVariableType::Resolved(microscope::TypeInfo {
            kind: microscope::TypeKind::Pointer { .. },
            ..
        })
    ));
    debugger
        .shutdown()
        .await
        .expect("shut down optimized Go debugger");
}

#[tokio::test]
async fn zig_globals_cover_containers_constants_pie_and_optimized_storage() {
    for fixture in ["globals-zig-o0", "globals-zig-nopie"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.run_to("inspectGlobals").await;

        for (name, expected) in [
            ("globals.root_value", 171),
            ("globals.root_constant", 172),
            ("globals.Alpha.duplicate", 181),
            ("globals.Alpha.constant", 182),
            ("globals.Beta.duplicate", 183),
        ] {
            assert_variable_value(&var(&scenario, name).await, ScalarValue::Signed(expected));
        }
        assert!(matches!(
            scenario.handle().variable("duplicate").await,
            Err(Error::AmbiguousGlobalVariable { .. })
        ));
        assert_signed(
            &dereference_named(&scenario, "globals.root_pointer", 1)
                .await
                .state,
            184,
            fixture,
        );
        assert_exits_zero(&mut scenario).await;
        scenario.shutdown().await;
    }

    let mut optimized = Scenario::launch("globals-zig-o2");
    optimized.run_to("inspectGlobals").await;
    for name in ["globals.root_constant", "globals.root_pointer"] {
        let variable = var(&optimized, name).await;
        assert!(
            matches!(
                variable.state,
                VariableState::Unavailable(microscope::VariableUnavailableReason::OptimizedOut(_))
            ),
            "{name}: {variable:?}"
        );
    }
    assert_exits_zero(&mut optimized).await;
    optimized.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one lifecycle scenario must retain identities across load, unload, and reload"
)]
async fn shared_library_globals_track_load_unload_reload_and_stale_identity() {
    let mut scenario = Scenario::launch("globals-shared");
    assert!(matches!(
        scenario.handle().loaded_modules().await,
        Err(Error::NotRunning)
    ));
    for name in ["after_load", "after_unload", "after_reload"] {
        scenario.bp(name).await;
    }
    let mut events = scenario.handle().subscribe();

    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));

    let Err(Error::AmbiguousLoadedGlobalVariable {
        selector,
        candidates,
    }) = scenario.handle().variable("module_collision").await
    else {
        panic!("same-name globals across modules must be ambiguous");
    };
    assert_eq!(selector, "module_collision");
    assert_eq!(candidates.len(), 2);

    let loaded = scenario
        .operation(
            "list loaded DSO globals",
            scenario.handle().globals(microscope::GlobalVariableQuery {
                filter: Some("dso_".to_owned()),
                ..microscope::GlobalVariableQuery::default()
            }),
        )
        .await;
    let find_dso = |name: &str| {
        loaded
            .variables
            .iter()
            .find(|entry| entry.variable.name.as_ref() == name)
            .unwrap_or_else(|| panic!("missing DSO global {name}"))
    };

    let (first_reference, value) = loaded_global_entry(&scenario, find_dso("dso_external")).await;
    let first_module = first_reference.module;
    assert_variable_value(&value, ScalarValue::Signed(211));

    let cross_module_id =
        catalog_global(&scenario.handle().module_image(), "cross_module_pointer").id;
    let cross_module_pointer = scenario
        .operation(
            "inspect main-image pointer into DSO",
            scenario.handle().main_global(cross_module_id),
        )
        .await;
    assert_signed(
        &deref_variable(&scenario, cross_module_pointer, "cross-module pointer")
            .await
            .state,
        211,
        "globals-shared",
    );

    let (_, dso_pointer) = loaded_global_entry(&scenario, find_dso("dso_pointer")).await;
    assert_signed(
        &deref_variable(&scenario, dso_pointer, "DSO pointer global")
            .await
            .state,
        211,
        "globals-shared",
    );

    let (_, tls_value) = loaded_global_entry(&scenario, find_dso("dso_tls")).await;
    assert_variable_value(&tls_value, ScalarValue::Signed(213));
    assert_eq!(tls_location_by_name(&scenario, "dso_tls").await.1, 213);

    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event,
            microscope::DebuggerEvent::ModuleLoaded { module, .. }
                if module.path.ends_with("libglobals.so")
        ))
    );

    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Breakpoint { .. }
    ));
    assert!(matches!(
        scenario.handle().loaded_global(first_reference).await,
        Err(Error::ModuleNotLoaded(id)) if id == first_module
    ));
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event,
            microscope::DebuggerEvent::ModuleUnloaded { module, .. }
                if module.module.id == first_module
        ))
    );

    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Breakpoint { .. }
    ));
    let reloaded = scenario
        .operation(
            "list reloaded DSO globals",
            scenario.handle().globals(microscope::GlobalVariableQuery {
                filter: Some("dso_external".to_owned()),
                ..microscope::GlobalVariableQuery::default()
            }),
        )
        .await;
    let reloaded = reloaded.variables.first().expect("reloaded DSO global");
    let (reloaded_ref, reloaded_value) = loaded_global_entry(&scenario, reloaded).await;
    assert_ne!(reloaded_ref.module, first_module);
    assert_ne!(reloaded_ref.image, first_reference.image);
    assert_variable_value(&reloaded_value, ScalarValue::Signed(211));
    assert_eq!(tls_location_by_name(&scenario, "dso_tls").await.1, 213);

    assert_exits_zero(&mut scenario).await;
    assert!(matches!(
        scenario.handle().loaded_modules().await,
        Err(Error::NotRunning)
    ));

    scenario.remove_all_breakpoints().await;
    scenario.run_to("after_load").await;
    let second_run = scenario
        .operation(
            "list second-run modules",
            scenario.handle().loaded_modules(),
        )
        .await;
    let second_run_dso = second_run
        .modules
        .iter()
        .filter(|module| {
            module
                .path
                .file_name()
                .is_some_and(|name| name == "libglobals.so")
        })
        .collect::<Vec<_>>();
    assert_eq!(second_run_dso.len(), 1, "{second_run:?}");
    assert_ne!(second_run_dso[0].module.id, reloaded_ref.module);

    scenario.remove_all_breakpoints().await;
    assert_exits_zero(&mut scenario).await;
    assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
}

#[tokio::test]
async fn tls_globals_resolve_per_selected_thread_for_gcc_and_clang() {
    for fixture in ["globals-tls-gcc", "globals-tls-clang"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.bp("tls_stop").await;
        scenario.bp("tls_after_join").await;
        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));

        let global = catalog_global(&scenario.handle().module_image(), "tls_value").id;
        let pointer = catalog_global(&scenario.handle().module_image(), "tls_pointer").id;
        let snapshot = scenario.snapshot().await;
        assert_eq!(snapshot.threads.len(), 3, "{fixture}: {snapshot:?}");
        let mut values = Vec::new();
        let mut thread_references = Vec::new();

        for thread in snapshot.threads.iter() {
            scenario
                .operation(
                    "select TLS thread",
                    scenario.handle().select_context(thread.id),
                )
                .await;
            let variable = scenario
                .operation(
                    "inspect selected thread TLS",
                    scenario.handle().main_global(global),
                )
                .await;
            let microscope::VariableValue::Scalar(ScalarValue::Signed(value)) =
                available_value(&variable.state)
            else {
                panic!("{fixture}: unavailable TLS variable {variable:?}");
            };
            values.push(*value);

            let (address, by_name) = tls_location_by_name(&scenario, "tls_value").await;
            assert_eq!(by_name, *value, "{fixture}");

            let pointer = scenario
                .operation(
                    "inspect selected thread TLS pointer",
                    scenario.handle().main_global(pointer),
                )
                .await;
            let microscope::VariableValue::Address(stored) = available_value(&pointer.state) else {
                panic!("{fixture}: TLS pointer is not an address: {pointer:?}");
            };
            assert_eq!(stored.address.get(), address, "{fixture}");
            let VariableState::Available {
                dereference: microscope::DereferenceState::Available(reference),
                ..
            } = pointer.state
            else {
                panic!("{fixture}: unavailable TLS pointer {:?}", pointer.state);
            };
            thread_references.push((thread.id, *value, reference.clone()));
            let tls_referent = scenario
                .operation(
                    "dereference selected thread TLS pointer",
                    scenario.handle().dereference(reference),
                )
                .await;
            assert_signed(&tls_referent.state, *value, fixture);
        }

        let selected = snapshot.threads.last().expect("TLS thread").id;
        scenario
            .operation(
                "change selection before reusing TLS capabilities",
                scenario.handle().select_context(selected),
            )
            .await;
        for (origin, value, reference) in thread_references {
            assert_eq!(reference.context(), origin.into());
            let tls_referent = scenario
                .operation(
                    "dereference TLS capability after changing selection",
                    scenario.handle().dereference(reference),
                )
                .await;
            assert_signed(&tls_referent.state, value, fixture);
        }

        values.sort_unstable();
        assert_eq!(values, [300, 301, 302], "{fixture}");
        assert!(matches!(
            scenario.resume_to_stop().await,
            StopReason::Breakpoint { .. }
        ));

        let after_exit = scenario.snapshot().await;
        assert_eq!(after_exit.threads.len(), 1, "{fixture}: {after_exit:?}");
        let surviving = scenario
            .operation(
                "inspect TLS after worker exit",
                scenario.handle().main_global(global),
            )
            .await;
        assert_variable_value(&surviving, ScalarValue::Signed(300));
        assert_exits_zero(&mut scenario).await;
        assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
    }
}

#[tokio::test]
async fn tls_of_every_module_resolves_per_thread_on_glibc_and_musl() {
    for (fixture, plugin, threads) in [
        ("tls-modules-gcc", true, 3),
        ("tls-modules-gcc-static", false, 3),
        ("tls-modules-clang-static-pie", false, 3),
        ("tls-modules-single-thread-gcc-static-pie", false, 1),
        ("tls-modules-single-thread-clang-static", false, 1),
        ("tls-modules-glibc2.27", true, 3),
        ("tls-modules-glibc2.31", true, 3),
        ("tls-modules-glibc2.35", true, 3),
        ("tls-modules-single-thread-glibc2.35", false, 1),
        ("tls-modules-musl-gcc-o0", true, 3),
        ("tls-modules-musl-gcc-static", false, 3),
        ("tls-modules-musl-clang-static-pie", false, 3),
    ] {
        let mut scenario = Scenario::launch(fixture);
        let entry = scenario
            .run_with_to_stop(LaunchOptions {
                stop_at_entry: true,
                ..LaunchOptions::default()
            })
            .await;
        assert_eq!(entry, StopReason::Entry, "{fixture}");

        let dynamic_glibc = fixture == "tls-modules-gcc" || fixture.contains("-glibc");
        if !dynamic_glibc {
            let early = var(&scenario, "main_tls").await;
            assert_eq!(
                early.state,
                VariableState::Unavailable(VariableUnavailableReason::TlsUnavailable(
                    microscope::TlsUnavailableReason::LookupFailed(
                        "the thread has not allocated the module's TLS block".into()
                    )
                )),
                "{fixture}"
            );
        }

        scenario.bp("tls_stop").await;
        assert!(
            matches!(
                scenario.resume_to_stop().await,
                StopReason::Breakpoint { .. }
            ),
            "{fixture}"
        );

        support::assert_tls_modules(&mut scenario, fixture, plugin, threads).await;
        assert_exits_zero(&mut scenario).await;
        assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
    }
}

#[tokio::test]
async fn a_library_with_no_code_is_a_module_with_its_globals_and_tls() {
    let mut scenario = Scenario::launch("data-library");
    scenario.run_to("data_stop").await;

    let modules = scenario
        .operation("modules", scenario.handle().loaded_modules())
        .await;
    assert!(
        modules
            .modules
            .iter()
            .any(|module| module.path.ends_with("libdata.so")),
        "{modules:#?}"
    );
    for (name, expected) in [("data_global", 7), ("data_tls", 42)] {
        assert_variable_value(&var(&scenario, name).await, ScalarValue::Signed(expected));
    }

    assert_exits_zero(&mut scenario).await;
    assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
}

#[tokio::test]
async fn tls_on_glibc_before_2_34_without_libpthread_is_unavailable_with_its_reason() {
    let mut scenario = Scenario::launch("tls-modules-single-thread-glibc2.31");
    scenario.run_to("tls_stop").await;

    for name in ["main_tls", "library_tls"] {
        let variable = var(&scenario, name).await;
        assert_eq!(
            variable.state,
            VariableState::Unavailable(VariableUnavailableReason::TlsUnavailable(
                microscope::TlsUnavailableReason::LookupFailed(
                    "no loaded module defines _thread_db_link_map_l_tls_modid, which glibc \
                     before 2.34 defines only in libpthread"
                        .into()
                )
            )),
            "{name}"
        );
    }

    assert_exits_zero(&mut scenario).await;
    assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
}

fn tls_location(variable: &microscope::Variable) -> (u64, i128) {
    match &variable.state {
        VariableState::Available {
            value: microscope::VariableValue::Scalar(ScalarValue::Signed(value)),
            source: microscope::VariableValueSource::Memory(address),
            ..
        } => (address.get(), *value),
        state => panic!("{} was not available in memory: {state:?}", variable.name),
    }
}

pub async fn tls_location_by_name(scenario: &Scenario, name: &str) -> (u64, i128) {
    tls_location(&var(scenario, name).await)
}

fn catalog_global(image: &ModuleImage, qualified_name: &str) -> microscope::GlobalVariableInfo {
    image
        .globals()
        .find(|global| global.qualified_name.as_ref() == qualified_name)
        .unwrap_or_else(|| {
            panic!(
                "missing global {qualified_name}; catalog: {:?}",
                image
                    .globals()
                    .map(|global| global.qualified_name)
                    .collect::<Vec<_>>()
            )
        })
}
