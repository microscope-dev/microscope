mod enums_and_strings;

use super::*;
use microscope::ValueChildRelationship;

#[tokio::test]
async fn pointer_variables_are_available_and_explicitly_dereferenceable() {
    let mut partial = Scenario::launch("variables-gcc-o0");
    partial.add_source_breakpoint("variables.c", 48).await;
    assert!(matches!(
        partial.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));

    let variables = partial
        .operation("partial variables", partial.handle().variables())
        .await;

    assert_eq!(variables.variables.len(), 2);
    assert_variable_value(&variables.variables[0], ScalarValue::Signed(42));
    let pointer = &variables.variables[1];
    assert!(matches!(
        pointer.type_info.as_ref().map(|info| &info.kind),
        Some(microscope::TypeKind::Pointer { .. })
    ));

    let reference = match &pointer.state {
        VariableState::Available {
            value,
            dereference: microscope::DereferenceState::Available(reference),
            ..
        } => {
            let microscope::VariableValue::Address(value) = value else {
                panic!("pointer value was not an address: {value:?}");
            };

            assert_ne!(value.address.get(), 0);
            reference.clone()
        }
        state => panic!("pointer was not available for dereference: {state:?}"),
    };

    let dereferenced = partial
        .operation(
            "dereference pointer",
            partial.handle().dereference(reference.clone()),
        )
        .await;

    assert!(matches!(
        dereferenced.state,
        VariableState::Available {
            dereference: microscope::DereferenceState::NotApplicable,
            ..
        }
    ));

    assert_eq!(
        available_value(&dereferenced.state),
        &microscope::VariableValue::Scalar(ScalarValue::Signed(42))
    );

    let constrained = partial
        .operation(
            "bound scalar dereference bytes",
            partial.handle().dereference_with_limits(
                reference,
                microscope::InspectionLimits {
                    memory_bytes: 3,
                    ..microscope::InspectionLimits::default()
                },
            ),
        )
        .await;

    assert!(matches!(
        constrained.state,
        VariableState::Unavailable(VariableUnavailableReason::InspectionLimit(
            microscope::InspectionExhaustion {
                resource: microscope::InspectionLimit::MemoryBytes,
                limit: 3,
                used: 0,
                requested: 4,
            }
        ))
    ));

    assert!(matches!(
        constrained.completion,
        microscope::InspectionCompletion::Truncated(microscope::InspectionExhaustion {
            resource: microscope::InspectionLimit::MemoryBytes,
            limit: 3,
            used: 0,
            requested: 4,
        })
    ));

    partial.shutdown().await;
}

#[tokio::test]
async fn structural_inspection_dereferences_each_intermediate_pointer_only_when_needed() {
    for fixture in ["variables-gcc-o0", "variables-clang-o2"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.add_source_breakpoint("variables.c", 68).await;
        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));

        let terminal_pointer = scenario
            .operation(
                "inspect terminal pointer member",
                scenario
                    .handle()
                    .inspect(&value_expression(&["recursive_pointer", "next"])),
            )
            .await;

        assert!(
            matches!(
                terminal_pointer.type_info.as_ref().map(|info| &info.kind),
                Some(microscope::TypeKind::Pointer { .. })
            ) && matches!(
                available_value(&terminal_pointer.state),
                microscope::VariableValue::Address(microscope::AddressValue { address, .. })
                    if address.get() != 0
            ),
            "{fixture}: terminal pointer was implicitly dereferenced: {terminal_pointer:?}"
        );

        for (components, expected) in [
            (&["pair", "first"][..], 20),
            (&["pair", "second"][..], 22),
            (&["structure_pointer", "first"][..], 20),
            (&["structure_pointer", "second"][..], 22),
            (&["recursive_pointer", "value"][..], 40),
            (&["recursive_pointer", "next", "value"][..], 41),
            (&["recursive_pointer", "next", "next", "value"][..], 42),
        ] {
            let value = scenario
                .operation(
                    "inspect pointer member chain",
                    scenario.handle().inspect(&value_expression(components)),
                )
                .await;

            assert_signed(&value.state, expected, fixture);
        }

        let unavailable = scenario
            .operation(
                "inspect through null intermediate pointer",
                scenario.handle().inspect(&value_expression(&[
                    "recursive_pointer",
                    "next",
                    "next",
                    "next",
                    "value",
                ])),
            )
            .await;

        assert_eq!(
            unavailable
                .type_info
                .as_ref()
                .map(|type_info| type_info.name.as_ref()),
            Some("int"),
            "{fixture}: terminal type was lost after the null hop: {unavailable:?}"
        );

        assert!(
            matches!(
                unavailable.state,
                VariableState::Unavailable(VariableUnavailableReason::ValueAccess(
                    microscope::ValueAccessUnavailableReason::NullPointer
                ))
            ),
            "{fixture}: {unavailable:?}"
        );

        scenario.shutdown().await;
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one table-driven scenario keeps the cross-language pointer contract identical"
)]
async fn thin_pointers_and_references_dereference_across_the_language_matrix() {
    for (fixture, source, line, pointer, nested, null) in [
        (
            "variables-gcc-o0",
            "variables.c",
            68,
            "pointer",
            "pointer_pointer",
            "null_pointer",
        ),
        (
            "variables-cpp-gcc-o0",
            "variables.cpp",
            50,
            "lvalue_reference",
            "pointer_pointer",
            "null_pointer",
        ),
        (
            "variables-rust-o0",
            "variables.rs",
            63,
            "shared",
            "raw_pointer",
            "null_pointer",
        ),
        (
            "variables-rust-o2",
            "variables.rs",
            76,
            "shared",
            "raw_pointer",
            "null_pointer",
        ),
        (
            "variables-zig-o0",
            "variables.zig",
            73,
            "pointer",
            "pointer_pointer",
            "null_pointer",
        ),
    ] {
        let mut scenario = Scenario::launch(fixture);
        scenario.add_source_breakpoint(source, line).await;
        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));

        let pointee = dereference_named(&scenario, pointer, 1).await;
        assert_signed(&pointee.state, 42, fixture);
        let nested_pointee = dereference_named(&scenario, nested, 2).await;
        assert_signed(&nested_pointee.state, 42, fixture);

        let null = scenario
            .operation("inspect null pointer", scenario.handle().variable(null))
            .await;

        assert!(
            matches!(
                null.state,
                VariableState::Available {
                    dereference: microscope::DereferenceState::Unavailable {
                        reason: microscope::DereferenceUnavailableReason::Null,
                        ..
                    },
                    ..
                }
            ) && matches!(
                available_value(&null.state),
                microscope::VariableValue::Address(microscope::AddressValue { address, .. })
                    if address.get() == 0
            ),
            "{fixture}: {null:?}"
        );

        if source == "variables.c" {
            assert_signed(
                &dereference_named(&scenario, "pointer_parameter", 1)
                    .await
                    .state,
                42,
                fixture,
            );

            assert_signed(
                &dereference_named(&scenario, "alias_pointer", 1).await.state,
                42,
                fixture,
            );

            assert_signed(
                &dereference_named(&scenario, "const_pointee", 1).await.state,
                42,
                fixture,
            );

            assert_signed(
                &dereference_named(&scenario, "const_pointer", 1).await.state,
                42,
                fixture,
            );

            let void_pointer = scenario
                .operation(
                    "inspect void pointer",
                    scenario.handle().variable("void_pointer"),
                )
                .await;

            assert!(
                matches!(
                    void_pointer.state,
                    VariableState::Available {
                        dereference: microscope::DereferenceState::Unavailable {
                            reason: microscope::DereferenceUnavailableReason::UnspecifiedPointee,
                            ..
                        },
                        ..
                    }
                ),
                "{fixture}: {void_pointer:?}"
            );

            let invalid = dereference_named(&scenario, "invalid_pointer", 1).await;
            assert!(
                matches!(
                    invalid.state,
                    VariableState::Unavailable(VariableUnavailableReason::MemoryInaccessible {
                        completed: 0,
                        ..
                    })
                ),
                "{fixture}: {invalid:?}"
            );
        }

        if source == "variables.cpp" {
            assert_signed(
                &dereference_named(&scenario, "pointer_parameter", 1)
                    .await
                    .state,
                42,
                fixture,
            );

            assert_signed(
                &dereference_named(&scenario, "reference_parameter", 1)
                    .await
                    .state,
                42,
                fixture,
            );

            assert_signed(
                &dereference_named(&scenario, "const_reference", 1)
                    .await
                    .state,
                42,
                fixture,
            );

            assert_signed(
                &dereference_named(&scenario, "alias_pointer", 1).await.state,
                42,
                fixture,
            );

            for (name, kind) in [
                ("lvalue_reference", microscope::ReferenceKind::Lvalue),
                ("rvalue_reference", microscope::ReferenceKind::Rvalue),
            ] {
                let variable = scenario
                    .operation(
                        "inspect C++ reference kind",
                        scenario.handle().variable(name),
                    )
                    .await;

                assert!(
                    matches!(
                        variable.type_info.as_ref().map(|info| &info.kind),
                        Some(microscope::TypeKind::Reference { kind: actual, .. }) if *actual == kind
                    ),
                    "{fixture}: {variable:?}"
                );
            }

            assert_signed(
                &dereference_named(&scenario, "rvalue_reference", 1)
                    .await
                    .state,
                42,
                fixture,
            );

            let member = scenario
                .operation(
                    "member through a reference",
                    scenario
                        .handle()
                        .inspect(&value_expression(&["structure_reference", "second"])),
                )
                .await;

            assert_signed(&member.state, 22, fixture);
            assert_signed(
                &dereference_named(&scenario, "reference_to_pointer", 2)
                    .await
                    .state,
                42,
                fixture,
            );
        }

        if source == "variables.rs" {
            for name in [
                "shared_parameter",
                "raw_parameter",
                "raw_const",
                "alias_pointer",
            ] {
                assert_signed(
                    &dereference_named(&scenario, name, 1).await.state,
                    42,
                    fixture,
                );
            }

            let slice = scenario
                .operation("inspect Rust slice", scenario.handle().variable("slice"))
                .await;

            assert_slice_values(&scenario, &slice, None, &[20, 22], fixture).await;
            if fixture == "variables-rust-o0" {
                let indexed = scenario
                    .operation(
                        "inspect one Rust slice element directly",
                        scenario
                            .handle()
                            .inspect(&parsed_value_expression("slice[1]")),
                    )
                    .await;

                assert_signed(&indexed.state, 22, fixture);
                let range_page = scenario
                    .operation(
                        "inspect one bounded Rust slice range",
                        evaluate_range(
                            scenario.handle(),
                            "slice[0..2]",
                            microscope::InspectionLimits::default(),
                        ),
                    )
                    .await;

                assert_eq!(range_page.children.len(), 2, "{fixture}: {range_page:?}");
                let out_of_bounds = scenario
                    .handle()
                    .inspect(&parsed_value_expression("slice[2]"))
                    .await;

                assert!(
                    matches!(
                        out_of_bounds,
                        Ok(microscope::InspectedValue {
                            state: VariableState::Unavailable(
                                microscope::VariableUnavailableReason::IndexOutOfBounds {
                                    index: 2,
                                    lower_bound: 0,
                                    count: 2,
                                }
                            ),
                            ..
                        })
                    ),
                    "{fixture}: {out_of_bounds:?}"
                );
            } else {
                assert!(
                    matches!(
                        slice.state,
                        VariableState::Available {
                            source: microscope::VariableValueSource::Composite,
                            ..
                        }
                    ),
                    "{fixture}: {slice:?}"
                );

                assert_slice_values(&scenario, &slice, None, &[20, 22], fixture).await;
            }
        }

        if source == "variables.zig" {
            for name in [
                "pointer_parameter",
                "const_pointer",
                "alias_pointer",
                "many_pointer",
            ] {
                assert_signed(
                    &dereference_named(&scenario, name, 1).await.state,
                    42,
                    fixture,
                );
            }
        }

        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn record_pointees_are_bounded_values_and_unsupported_pointees_remain_printable() {
    let fixture = "variables-gcc-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.add_source_breakpoint("variables.c", 68).await;
    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));

    let pair = scenario
        .operation("inspect direct record", scenario.handle().variable("pair"))
        .await;
    record_page(&scenario, &pair.state, 2, &format!("{fixture} pair")).await;

    for (name, members) in [
        ("structure_pointer", &[("first", 20), ("second", 22)][..]),
        ("recursive_pointer", &[("value", 40)]),
    ] {
        let value = dereference_named(&scenario, name, 1).await;
        let page = record_page(&scenario, &value.state, 2, &format!("{fixture} {name}")).await;
        for &(member, expected) in members {
            assert_eq!(
                available_value(&named_child(&page, member).state),
                &microscope::VariableValue::Scalar(microscope::ScalarValue::Signed(expected)),
                "{fixture} {name}.{member}"
            );
        }
    }

    let function_pointer = scenario
        .operation(
            "inspect unsupported pointee",
            scenario.handle().variable("function_pointer"),
        )
        .await;
    assert!(
        matches!(
            function_pointer.state,
            VariableState::Available {
                dereference: microscope::DereferenceState::Unavailable {
                    reason: microscope::DereferenceUnavailableReason::UnsupportedPointee(_),
                    ..
                },
                ..
            }
        ) && matches!(
            available_value(&function_pointer.state),
            microscope::VariableValue::Address(_)
        ),
        "{fixture} function_pointer: {function_pointer:?}"
    );

    let array = scenario
        .operation(
            "dereference bounded array",
            scenario.handle().variable("array_pointer"),
        )
        .await;

    let microscope::VariableState::Available {
        dereference: microscope::DereferenceState::Available(reference),
        ..
    } = array.state
    else {
        panic!("{fixture} array pointer did not expose a dereference: {array:?}");
    };

    let value = scenario
        .operation(
            "read bounded array",
            scenario.handle().dereference(reference),
        )
        .await;

    assert_array_values(&scenario, &value, fixture).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn c_records_cover_nesting_arrays_bit_fields_and_globals() {
    for fixture in ["records-c-gcc-o0", "records-c-clang-o0"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.add_breakpoint("inspect_records").await;
        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));

        let global = scenario
            .operation(
                "inspect global record",
                scenario.handle().variable("global_record"),
            )
            .await;

        let global_page = record_page(&scenario, &global.state, 2, fixture).await;
        assert!(
            global_page
                .children
                .iter()
                .filter_map(|child| match &child.relationship {
                    ValueChildRelationship::Member(member) => Some(member),
                    _ => None,
                })
                .all(|member| member.declaration.is_some()),
            "{fixture}: record member declarations were not preserved: {global:?}"
        );

        let inner = named_child(&global_page, "inner");
        let inner_page = record_page(&scenario, &inner.state, 2, fixture).await;
        assert_signed(&named_child(&inner_page, "signed_value").state, -7, fixture);

        let record = dereference_named(&scenario, "record", 1).await;
        record_page(&scenario, &record.state, 2, fixture).await;

        let bits = dereference_named(&scenario, "bits", 1).await;
        let bits_page = record_page(&scenario, &bits.state, 3, fixture).await;
        assert_signed(&named_child(&bits_page, "negative").state, -3, fixture);
        assert!(matches!(
            available_value(&named_child(&bits_page, "first").state),
            microscope::VariableValue::Scalar(ScalarValue::Unsigned(5))
        ));

        assert!(matches!(
            available_value(&named_child(&bits_page, "second").state),
            microscope::VariableValue::Scalar(ScalarValue::Unsigned(42))
        ));

        let records = dereference_named(&scenario, "records", 1).await;
        let microscope::VariableValue::Array { .. } = available_value(&records.state) else {
            panic!("{fixture}: pointer-to-array did not decode: {records:?}");
        };

        let records_page = child_page(&scenario, &records.state, 0, 2).await;
        assert_eq!(records_page.children.len(), 2, "{fixture}: {records:?}");
        let second_page = record_page(&scenario, &records_page.children[1].state, 2, fixture).await;

        let values = named_child(&second_page, "values");
        let microscope::VariableValue::Array { .. } = available_value(&values.state) else {
            panic!("{fixture}: nested array was not decoded: {records:?}");
        };

        let values_page = child_page(&scenario, &values.state, 0, 2).await;
        assert_signed(&values_page.children[1].state, 44, fixture);

        let flexible = dereference_named(&scenario, "flexible", 1).await;
        let flexible_page = record_page(&scenario, &flexible.state, 2, fixture).await;
        assert_signed(&named_child(&flexible_page, "count").state, 2, fixture);

        assert_eq!(
            named_child(&flexible_page, "values").state,
            VariableState::Unavailable(VariableUnavailableReason::ValueAccess(
                microscope::ValueAccessUnavailableReason::UnknownLength
            )),
            "{fixture}"
        );

        let incomplete = scenario
            .operation(
                "inspect incomplete record pointer",
                scenario.handle().variable("incomplete"),
            )
            .await;

        assert!(matches!(
            incomplete.state,
            VariableState::Available {
                dereference: microscope::DereferenceState::Unavailable {
                    reason: microscope::DereferenceUnavailableReason::UnsupportedPointee(_),
                    ..
                },
                ..
            }
        ));

        let mut reason = scenario.resume_to_stop().await;

        for _ in 0..8 {
            if matches!(reason, StopReason::Breakpoint { .. }) {
                reason = scenario.resume_to_stop().await;
            } else {
                break;
            }
        }

        assert_eq!(reason, StopReason::Exited(ExitStatus::Code(0)));
        scenario.shutdown().await;
    }
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario proves lazy record and array access plus the existing structural path across both C compilers"
)]
async fn structural_inspection_reads_a_small_field_without_materializing_a_large_record() {
    let fixture = "records-c-gcc-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.add_breakpoint("inspect_records").await;
    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));

    let whole_record = dereference_named(&scenario, "large", 1).await;
    assert!(
        matches!(
            whole_record.state,
            VariableState::Available {
                raw: None,
                value: microscope::VariableValue::Record,
                ..
            }
        ) && available_children(&whole_record.state).total() == 2,
        "{fixture}: the large record was eagerly read: {whole_record:?}"
    );

    let tail = child_page(&scenario, &whole_record.state, 1, 1).await;
    assert_eq!(tail.children.len(), 1, "{fixture}: {tail:?}");
    assert_signed(&tail.children[0].state, 73, fixture);
    let header = child_page(&scenario, &whole_record.state, 0, 1).await;
    let padding = &header.children[0];
    assert!(
        matches!(
            available_value(&padding.state),
            microscope::VariableValue::Array { .. }
        ) && available_children(&padding.state).total() == 2048,
        "{fixture}: large member did not remain lazy: {padding:?}"
    );

    let middle = child_page(&scenario, &padding.state, 1024, 256).await;
    assert_eq!(middle.children.len(), 256, "{fixture}: {middle:?}");
    assert!(middle.children.iter().all(|child| matches!(
        available_value(&child.state),
        microscope::VariableValue::Scalar(ScalarValue::Unsigned(0))
    )));

    assert!(matches!(
        &middle.children[255].relationship,
        ValueChildRelationship::ArrayElement {
            index: 1279,
            indices,
        } if indices.as_ref() == [1279]
    ));

    let huge = scenario
        .operation(
            "inspect a large array",
            scenario.handle().variable("huge_array"),
        )
        .await;

    assert!(
        matches!(
            huge.state,
            VariableState::Available {
                raw: None,
                value: microscope::VariableValue::Array { .. },
                ..
            }
        ) && available_children(&huge.state).total() == 1024 * 1024 + 1,
        "{fixture}: large array was rejected or read eagerly: {huge:?}"
    );

    let huge_tail = child_page(&scenario, &huge.state, 1024 * 1024, 1).await;
    assert!(matches!(
        available_value(&huge_tail.children[0].state),
        microscope::VariableValue::Scalar(ScalarValue::Unsigned(0))
    ));

    for expression in ["huge_array[0]", "huge_array[1048576]"] {
        let indexed = scenario
            .operation(
                "inspect one large-array element directly",
                scenario
                    .handle()
                    .inspect(&parsed_value_expression(expression)),
            )
            .await;

        assert!(
            matches!(
                available_value(&indexed.state),
                microscope::VariableValue::Scalar(ScalarValue::Unsigned(0))
            ),
            "{fixture}: {expression}: {indexed:?}"
        );
    }

    let nested_array_member = scenario
        .operation(
            "inspect through an explicitly dereferenced array",
            scenario
                .handle()
                .inspect(&parsed_value_expression("(*records)[1].values[1]")),
        )
        .await;

    assert_signed(&nested_array_member.state, 44, fixture);
    let matrix_element = scenario
        .operation(
            "inspect one multidimensional array element",
            scenario
                .handle()
                .inspect(&parsed_value_expression("matrix[1][2]")),
        )
        .await;

    assert_signed(&matrix_element.state, 6, fixture);
    let range_page = scenario
        .operation(
            "inspect one bounded array range",
            evaluate_range(
                scenario.handle(),
                "huge_array[3..7]",
                microscope::InspectionLimits::default(),
            ),
        )
        .await;

    assert_eq!(range_page.offset, 3, "{fixture}: {range_page:?}");
    assert_eq!(range_page.children.len(), 4, "{fixture}: {range_page:?}");
    assert!(range_page.children.iter().enumerate().all(|(relative, child)| {
        matches!(
            &child.relationship,
            ValueChildRelationship::ArrayElement { index, indices }
                if *index == 3 + u64::try_from(relative).expect("small index")
                    && indices.as_ref() == [i128::try_from(3 + relative).expect("small index")]
        )
    }));

    let sources = range_page
        .children
        .iter()
        .map(|child| match &child.state {
            VariableState::Available {
                source: microscope::VariableValueSource::Memory(address),
                ..
            } => address.get(),
            other => panic!("{fixture}: element is not in memory: {other:?}"),
        })
        .collect::<Vec<_>>();

    assert!(
        sources.windows(2).all(|pair| pair[1] == pair[0] + 1),
        "{fixture}: element sources {sources:#x?}"
    );

    let empty_page = scenario
        .operation(
            "inspect one empty in-bounds range",
            evaluate_range(
                scenario.handle(),
                "huge_array[7..7]",
                microscope::InspectionLimits::default(),
            ),
        )
        .await;

    assert_eq!(empty_page.offset, 7, "{fixture}: {empty_page:?}");
    assert!(empty_page.children.is_empty(), "{fixture}: {empty_page:?}");
    for expression in [
        "huge_array[7..3]",
        "huge_array[0..257]",
        "huge_array[1048576..1048578]",
        "matrix[0..1]",
        "global_record[0..1]",
    ] {
        let result = evaluate_range(
            scenario.handle(),
            expression,
            microscope::InspectionLimits::default(),
        )
        .await;

        let expected = match expression {
            "huge_array[7..3]" | "huge_array[1048576..1048578]" => matches!(
                &result,
                Err(Error::Expression(error)) if error.kind == microscope::ExpressionErrorKind::Bounds
            ),
            "global_record[0..1]" => matches!(
                &result,
                Err(Error::Expression(error)) if error.kind == microscope::ExpressionErrorKind::Type
            ),
            _ => matches!(&result, Err(Error::InvalidValueRange(_))),
        };

        assert!(expected, "{fixture}: {expression}: {result:?}");
    }

    let out_of_bounds = scenario
        .handle()
        .inspect(&parsed_value_expression("huge_array[1048577]"))
        .await;

    assert!(
        matches!(
            &out_of_bounds,
            Err(microscope::Error::Expression(error))
                if error.kind == microscope::ExpressionErrorKind::Bounds
        ),
        "{fixture}: {out_of_bounds:?}"
    );

    let pointer_index = scenario
        .handle()
        .inspect(&parsed_value_expression("records[0]"))
        .await;

    assert_eq!(
        pointer_index
            .as_ref()
            .ok()
            .and_then(|value| value.type_info.as_ref())
            .map(|info| info.name.as_ref()),
        Some("outer_record[2]"),
        "{fixture}: {pointer_index:?}"
    );

    for (components, expected) in [
        (&["record", "inner", "signed_value"][..], -7),
        (&["bits", "negative"][..], -3),
    ] {
        let value = scenario
            .operation(
                "inspect nested or bit-field member",
                scenario.handle().inspect(&value_expression(components)),
            )
            .await;

        assert_signed(&value.state, expected, fixture);
    }

    let unsigned_bit_field = scenario
        .operation(
            "inspect unsigned bit-field member",
            scenario
                .handle()
                .inspect(&value_expression(&["bits", "second"])),
        )
        .await;

    assert!(
        matches!(
            available_value(&unsigned_bit_field.state),
            microscope::VariableValue::Scalar(ScalarValue::Unsigned(42))
        ),
        "{fixture}: {unsigned_bit_field:?}"
    );

    let selected = scenario
        .operation(
            "inspect small field in large record",
            scenario
                .handle()
                .inspect(&value_expression(&["large", "small"])),
        )
        .await;

    assert_signed(&selected.state, 73, fixture);

    scenario.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one public scenario proves every budget resource and resumable partial pages"
)]
async fn inspection_budgets_report_typed_partial_results_at_each_public_boundary() {
    let fixture = "records-c-gcc-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.add_breakpoint("inspect_records").await;
    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));

    let limits = microscope::InspectionLimits {
        variables: 1,
        ..microscope::InspectionLimits::default()
    };

    let variables = scenario
        .operation(
            "truncate visible variables at the exact variable boundary",
            scenario.handle().variables_with_limits(limits),
        )
        .await;

    assert_eq!(variables.variables.len(), 1, "{variables:?}");
    assert!(matches!(
        variables.completion,
        microscope::InspectionCompletion::Truncated(microscope::InspectionExhaustion {
            resource: microscope::InspectionLimit::Variables,
            limit: 1,
            used: 1,
            requested: 1,
        })
    ));

    let node_limited_variables = scenario
        .operation(
            "reserve each visible variable and value node atomically",
            scenario
                .handle()
                .variables_with_limits(microscope::InspectionLimits {
                    value_nodes: 1,
                    ..microscope::InspectionLimits::default()
                }),
        )
        .await;

    assert_eq!(
        node_limited_variables.variables.len(),
        1,
        "{node_limited_variables:?}"
    );

    assert_eq!(
        node_limited_variables.usage.variables, 1,
        "{node_limited_variables:?}"
    );

    assert!(matches!(
        node_limited_variables.completion,
        microscope::InspectionCompletion::Truncated(microscope::InspectionExhaustion {
            resource: microscope::InspectionLimit::ValueNodes,
            limit: 1,
            used: 1,
            requested: 1,
        })
    ));

    let huge = scenario
        .operation(
            "obtain a stop-scoped large-array capability",
            scenario
                .handle()
                .inspect(&parsed_value_expression("huge_array")),
        )
        .await;

    let reference = available_children(&huge.state).clone();

    let range = scenario
        .operation(
            "share one value-node budget across range selection and its child page",
            evaluate_range(
                scenario.handle(),
                "huge_array[0..4]",
                microscope::InspectionLimits {
                    value_nodes: 3,
                    ..microscope::InspectionLimits::default()
                },
            ),
        )
        .await;

    assert_eq!(range.children.len(), 3, "{range:?}");
    assert!(matches!(
        range.completion,
        microscope::InspectionCompletion::Truncated(microscope::InspectionExhaustion {
            resource: microscope::InspectionLimit::ValueNodes,
            limit: 3,
            used: 3,
            requested: 1,
        })
    ));

    let node_limits = microscope::InspectionLimits {
        value_nodes: 2,
        ..microscope::InspectionLimits::default()
    };

    let nodes = scenario
        .operation(
            "truncate a child page by value nodes",
            scenario.handle().value_children_with_limits(
                reference.clone(),
                microscope::ValueChildQuery {
                    offset: 0,
                    limit: 4,
                },
                node_limits,
            ),
        )
        .await;

    assert_eq!(nodes.children.len(), 2, "{nodes:?}");
    assert!(matches!(
        nodes.completion,
        microscope::InspectionCompletion::Truncated(microscope::InspectionExhaustion {
            resource: microscope::InspectionLimit::ValueNodes,
            limit: 2,
            used: 2,
            requested: 1,
        })
    ));

    let resumed = scenario
        .operation(
            "resume after a truncated child prefix with a fresh budget",
            scenario.handle().value_children_with_limits(
                reference.clone(),
                microscope::ValueChildQuery {
                    offset: 2,
                    limit: 2,
                },
                node_limits,
            ),
        )
        .await;

    assert!(matches!(
        resumed.children.as_ref(),
        [first, second]
            if matches!(
                &first.relationship,
                ValueChildRelationship::ArrayElement { index: 2, .. }
            ) && matches!(
                &second.relationship,
                ValueChildRelationship::ArrayElement { index: 3, .. }
            )
    ));

    let byte_limits = microscope::InspectionLimits {
        memory_bytes: 2,
        ..microscope::InspectionLimits::default()
    };

    let bytes = scenario
        .operation(
            "truncate a child page by requested memory bytes",
            scenario.handle().value_children_with_limits(
                reference.clone(),
                microscope::ValueChildQuery {
                    offset: 0,
                    limit: 4,
                },
                byte_limits,
            ),
        )
        .await;

    assert_eq!(bytes.children.len(), 2, "{bytes:?}");
    assert_eq!(bytes.usage.memory_bytes, 2, "{bytes:?}");
    assert!(matches!(
        bytes.completion,
        microscope::InspectionCompletion::Truncated(microscope::InspectionExhaustion {
            resource: microscope::InspectionLimit::MemoryBytes,
            limit: 2,
            used: 2,
            requested: 1,
        })
    ));

    let read_limits = microscope::InspectionLimits {
        memory_reads: 1,
        memory_bytes: 3,
        ..microscope::InspectionLimits::default()
    };

    let reads = scenario
        .operation(
            "truncate a child page by logical memory reads",
            scenario.handle().value_children_with_limits(
                reference,
                microscope::ValueChildQuery {
                    offset: 0,
                    limit: 4,
                },
                read_limits,
            ),
        )
        .await;

    assert_eq!(reads.children.len(), 1, "{reads:?}");
    assert_eq!(reads.usage.memory_reads, 1, "{reads:?}");
    assert!(matches!(
        reads.completion,
        microscope::InspectionCompletion::Truncated(microscope::InspectionExhaustion {
            resource: microscope::InspectionLimit::MemoryReads,
            limit: 1,
            used: 1,
            requested: 1,
        })
    ));

    let work_limits = microscope::InspectionLimits {
        expression_work: 1,
        ..microscope::InspectionLimits::default()
    };

    let work = scenario
        .operation(
            "truncate evaluation by expression work",
            scenario
                .handle()
                .inspect_with_limits(&parsed_value_expression("huge_array[0]"), work_limits),
        )
        .await;

    assert!(
        matches!(
            work.completion,
            microscope::InspectionCompletion::Truncated(microscope::InspectionExhaustion {
                resource: microscope::InspectionLimit::ExpressionWork,
                limit: 1,
                ..
            })
        ),
        "{work:?}"
    );

    let invalid = microscope::InspectionLimits {
        memory_reads: 0,
        ..microscope::InspectionLimits::default()
    };

    assert!(matches!(
        scenario
            .handle()
            .inspect_with_limits(&parsed_value_expression("huge_array"), invalid)
            .await,
        Err(microscope::Error::InvalidInspectionLimit {
            resource: microscope::InspectionLimit::MemoryReads,
            value: 0,
            maximum: 4_096,
        })
    ));

    scenario.shutdown().await;
}

#[tokio::test]
async fn cpp_records_cover_multiple_and_virtual_base_metadata() {
    for fixture in ["records-cpp-gcc-o0", "records-cpp-clang-o0"] {
        let mut scenario = Scenario::launch(fixture);
        scenario.add_breakpoint("inspect_records").await;
        assert!(matches!(
            scenario.run_to_stop().await,
            StopReason::Breakpoint { .. }
        ));

        let derived = dereference_named(&scenario, "derived", 1).await;
        let derived_page = record_page(&scenario, &derived.state, 3, fixture).await;
        let bases = derived_page
            .children
            .iter()
            .filter(|child| matches!(child.relationship, ValueChildRelationship::Base(_)))
            .collect::<Vec<_>>();

        assert_eq!(bases.len(), 2, "{fixture}: {derived:?}");
        assert!(
            derived_page
                .children
                .iter()
                .filter_map(|child| match &child.relationship {
                    ValueChildRelationship::Member(member) => Some(member),
                    _ => None,
                })
                .all(|member| member.name.as_deref() != Some("static_value")),
            "{fixture}: static member appeared in instance: {derived:?}"
        );

        assert_signed(&named_child(&derived_page, "own").state, 22, fixture);
        let left_page = record_page(&scenario, &bases[0].state, 1, fixture).await;
        assert_signed(&named_child(&left_page, "left").state, 9, fixture);
        let right_page = record_page(&scenario, &bases[1].state, 1, fixture).await;
        assert_signed(&named_child(&right_page, "right").state, 11, fixture);

        let virtual_derived = dereference_named(&scenario, "virtual_derived", 1).await;
        let virtual_page = record_page(&scenario, &virtual_derived.state, 1, fixture).await;
        let bases = virtual_page
            .children
            .iter()
            .filter(|child| matches!(child.relationship, ValueChildRelationship::Base(_)))
            .collect::<Vec<_>>();

        assert_eq!(bases.len(), 1, "{fixture}: {virtual_derived:?}");
        assert!(matches!(
            bases[0].relationship,
            ValueChildRelationship::Base(microscope::BaseClass {
                virtuality: microscope::BaseClassVirtuality::Virtual,
                ..
            })
        ));

        let virtual_base_page = record_page(&scenario, &bases[0].state, 1, fixture).await;
        assert_signed(
            &named_child(&virtual_base_page, "virtual_value").state,
            22,
            fixture,
        );

        let diamond = dereference_named(&scenario, "diamond", 1).await;
        let diamond_page = record_page(&scenario, &diamond.state, 2, fixture).await;
        let bases = diamond_page
            .children
            .iter()
            .filter(|child| matches!(child.relationship, ValueChildRelationship::Base(_)))
            .collect::<Vec<_>>();

        assert_eq!(bases.len(), 2, "{fixture}: {diamond:?}");

        for branch in &bases {
            let branch_page = record_page(&scenario, &branch.state, 1, fixture).await;
            let root = branch_page
                .children
                .iter()
                .find(|child| matches!(child.relationship, ValueChildRelationship::Base(_)))
                .unwrap_or_else(|| {
                    panic!("{fixture}: diamond branch had no base: {branch_page:?}")
                });

            assert!(
                matches!(
                    available_value(&root.state),
                    microscope::VariableValue::Record
                ),
                "{fixture}: virtual root was not lazy-expandable: {root:?}"
            );
        }

        assert_eq!(
            scenario.resume_to_stop().await,
            StopReason::Exited(ExitStatus::Code(0))
        );

        scenario.shutdown().await;
    }
}

#[tokio::test]
async fn language_specific_record_metadata_preserves_packed_and_embedded_fields() {
    let zig = "records-zig-o0";
    let mut scenario = Scenario::launch(zig);
    scenario.add_source_breakpoint("records.zig", 28).await;
    assert!(matches!(
        scenario.run_to_stop().await,
        StopReason::Breakpoint { .. }
    ));

    let packed = dereference_named(&scenario, "packed_record", 1).await;
    let packed_page = record_page(&scenario, &packed.state, 1, zig).await;
    assert_eq!(packed_page.children.len(), 1, "{packed:?}");
    assert_eq!(
        match &packed_page.children[0].relationship {
            ValueChildRelationship::Member(member) => member.name.as_deref(),
            _ => None,
        },
        Some("bits"),
        "{packed:?}"
    );
    scenario.shutdown().await;

    let go = "records-go-o0";
    let mut scenario = Scenario::launch(go);
    scenario.add_source_breakpoint("main.go", 22).await;
    run_go_to_breakpoint(&mut scenario, go).await;

    let record = dereference_named(&scenario, "record", 1).await;
    let record_page = record_page(&scenario, &record.state, 2, go).await;
    assert!(
        record_page.children.iter().any(|child| matches!(
            &child.relationship,
            ValueChildRelationship::Member(member) if member.embedded
        )),
        "{go}: Go embedded-field metadata was lost: {record:?}"
    );

    resume_go_to_exit(&mut scenario, go).await;
    assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
}

async fn assert_array_values(
    scenario: &Scenario,
    value: &microscope::DereferencedValue,
    fixture: &str,
) {
    let microscope::VariableValue::Array { .. } = available_value(&value.state) else {
        panic!("{fixture}: expected decoded array, got {value:?}");
    };

    let page = child_page(scenario, &value.state, 0, 2).await;
    let values: Vec<i128> = page
        .children
        .iter()
        .map(|child| match available_value(&child.state) {
            microscope::VariableValue::Scalar(microscope::ScalarValue::Signed(value)) => *value,
            other => panic!("{fixture}: expected scalar array element, got {other:?}"),
        })
        .collect();

    assert_eq!(values, [20, 22], "{fixture}");
}

async fn evaluate_range(
    handle: &microscope::DebuggerHandle,
    text: &str,
    limits: microscope::InspectionLimits,
) -> microscope::Result<microscope::ValueChildPage> {
    match handle
        .evaluate_with(
            &parsed_value_expression(text),
            microscope::EvaluationMode::Read,
            limits,
        )
        .await?
    {
        microscope::Evaluation::Range(page) => Ok(page),
        other => panic!("`{text}` is not a range: {other:?}"),
    }
}
