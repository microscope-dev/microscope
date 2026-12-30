use super::*;

async fn assert_enum_table(
    scenario: &Scenario,
    fixture: &str,
    cases: &[(&str, microscope::IntegerValue, &[&str])],
) {
    for &(name, expected, expected_names) in cases {
        let inspected = dereference_named(scenario, name, 1).await;
        let microscope::VariableValue::Enumeration { value, matches } =
            available_value(&inspected.state)
        else {
            panic!("{fixture} {name}: value was not an enumeration: {inspected:?}");
        };
        assert_eq!(*value, expected, "{fixture} {name}: {inspected:?}");
        assert_eq!(
            matches
                .iter()
                .map(|enumerator| enumerator.name.as_ref())
                .collect::<Vec<_>>(),
            expected_names,
            "{fixture} {name}: {inspected:?}"
        );
    }
}

fn assert_implicit_pointer(variable: &microscope::Variable) {
    assert!(
        matches!(
            variable.state,
            VariableState::Available {
                source: microscope::VariableValueSource::ImplicitPointer,
                raw: None,
                dereference: microscope::DereferenceState::Available(_),
                ..
            }
        ) && matches!(
            available_value(&variable.state),
            microscope::VariableValue::ImplicitPointer
        ),
        "{variable:?}"
    );
}

#[tokio::test]
async fn c_enums_and_raw_unions_preserve_values_names_aliases_and_interpretations() {
    let fixture = "enums-c-gcc-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.run_to("inspect_enums").await;

    assert_enum_table(
        &scenario,
        fixture,
        &[
            (
                "signed_value",
                microscope::IntegerValue::Signed(-3),
                &["SIGNED_NEGATIVE"],
            ),
            (
                "zero_alias",
                microscope::IntegerValue::Signed(0),
                &["SIGNED_ZERO", "SIGNED_ZERO_ALIAS"],
            ),
            (
                "flags",
                microscope::IntegerValue::Unsigned(3),
                &["FLAG_READ", "FLAG_WRITE"],
            ),
            (
                "byte_value",
                microscope::IntegerValue::Unsigned(255),
                &["BYTE_MAX"],
            ),
            ("sequence", microscope::IntegerValue::Unsigned(3), &[]),
        ],
    )
    .await;

    let raw = dereference_named(&scenario, "raw", 1).await;
    assert!(
        matches!(
            available_value(&raw.state),
            microscope::VariableValue::Union
        ),
        "{fixture}: raw value was not a union: {raw:?}"
    );
    let page = record_page(&scenario, &raw.state, 2, fixture).await;
    assert_eq!(
        page.children
            .iter()
            .filter_map(|child| match &child.relationship {
                ValueChildRelationship::Member(member) => member.name.as_deref(),
                _ => None,
            })
            .collect::<Vec<_>>(),
        ["integer", "floating"],
        "{fixture}: {raw:?}"
    );
    assert_signed(&named_child(&page, "integer").state, 42, fixture);
    assert_signed(
        &inspect_path(&scenario, &["raw", "integer"]).await.state,
        42,
        fixture,
    );

    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn rust_enums_decode_their_variants_and_unit_payloads() {
    let fixture = "enums-rust-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.run_to("inspect_enum").await;

    assert_enum_table(
        &scenario,
        fixture,
        &[
            (
                "fieldless",
                microscope::IntegerValue::Signed(-3),
                &["Negative"],
            ),
            (
                "wide",
                microscope::IntegerValue::Unsigned((1_u128 << 100) + 9),
                &["Huge"],
            ),
        ],
    )
    .await;

    let value = dereference_named(&scenario, "value", 1).await;
    let microscope::VariableValue::Variant {
        discriminant,
        active: Some(active),
    } = available_value(&value.state)
    else {
        panic!("payload enum did not decode as an active variant: {value:?}");
    };
    assert_eq!(
        *discriminant,
        Some(microscope::IntegerValue::Unsigned(1)),
        "{value:?}"
    );
    assert_eq!(active.members.len(), 1, "{value:?}");
    assert_eq!(
        active.members[0].name.as_deref(),
        Some("Integer"),
        "{value:?}"
    );

    for (name, variant) in [("optional", "Some"), ("empty", "None")] {
        let inspected = dereference_named(&scenario, name, 1).await;
        assert!(
            matches!(
                available_value(&inspected.state),
                microscope::VariableValue::Variant {
                    active: Some(active),
                    ..
                } if active.members.first().and_then(|member| member.name.as_deref())
                    == Some(variant)
            ),
            "{fixture} {name}: {inspected:?}"
        );
    }

    for (name, variant) in [("done", "Ok"), ("failed", "Err")] {
        let value = dereference_named(&scenario, name, 1).await;
        let page = record_page(&scenario, &value.state, 1, fixture).await;
        let active = named_child(&page, variant);
        let payload_page = record_page(&scenario, &active.state, 1, fixture).await;
        let payload = named_child(&payload_page, "__0");
        let decoded = match (name, available_value(&payload.state)) {
            ("done", microscope::VariableValue::Record) => {
                record_page(&scenario, &payload.state, 0, fixture)
                    .await
                    .children
                    .is_empty()
            }
            ("failed", microscope::VariableValue::Scalar(ScalarValue::Unsigned(5))) => true,
            _ => false,
        };
        assert!(decoded, "{fixture} {name}: {payload:?}");
    }

    let variant_page = record_page(&scenario, &value.state, 1, fixture).await;
    let integer = named_child(&variant_page, "Integer");
    let payload_page = record_page(&scenario, &integer.state, 1, fixture).await;
    assert_unsigned(&named_child(&payload_page, "__0").state, 42, fixture);

    assert_unsigned(
        &inspect_path(&scenario, &["value", "Integer", "__0"])
            .await
            .state,
        42,
        fixture,
    );

    let inactive_payload = inspect_path(&scenario, &["value", "Unit"]).await;
    assert!(
        matches!(
            inactive_payload.state,
            VariableState::Unavailable(microscope::VariableUnavailableReason::ValueAccess(
                microscope::ValueAccessUnavailableReason::InactiveVariant(Some(_))
            ))
        ),
        "{inactive_payload:?}"
    );

    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn go_named_integer_constants_reconstruct_symbolic_values() {
    let fixture = "enums-go-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.bp("main.inspectEnums").await;
    run_go_to_breakpoint(&mut scenario, fixture).await;

    assert_enum_table(
        &scenario,
        fixture,
        &[
            (
                "negative",
                microscope::IntegerValue::Signed(-3),
                &["main.StateNegative"],
            ),
            (
                "alias",
                microscope::IntegerValue::Signed(0),
                &["main.StateZero", "main.StateAlias"],
            ),
        ],
    )
    .await;

    let unknown = dereference_named(&scenario, "unknown", 1).await;
    assert_signed(&unknown.state, 5, fixture);

    resume_go_to_exit(&mut scenario, fixture).await;
    assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
}

#[tokio::test]
async fn cpp_scoped_enums_and_unions_preserve_language_semantics() {
    let fixture = "enums-cpp-gcc-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.run_to("inspect_enums").await;

    assert_enum_table(
        &scenario,
        fixture,
        &[
            ("state", microscope::IntegerValue::Signed(-3), &["Negative"]),
            (
                "alias",
                microscope::IntegerValue::Signed(0),
                &["Zero", "Alias"],
            ),
        ],
    )
    .await;

    let raw = dereference_named(&scenario, "raw", 1).await;
    assert!(
        matches!(
            available_value(&raw.state),
            microscope::VariableValue::Union
        ) && available_children(&raw.state).total() == 2,
        "{fixture}: {raw:?}"
    );

    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn zig_enums_tagged_unions_and_bare_unions_decode_without_guessing() {
    let fixture = "enums-zig-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario
        .run_to_line("tests/fixtures/zig/enums.zig", 27)
        .await;

    assert_enum_table(
        &scenario,
        fixture,
        &[("state", microscope::IntegerValue::Signed(-3), &["negative"])],
    )
    .await;

    let tagged = dereference_named(&scenario, "tagged", 1).await;
    let microscope::VariableValue::Variant {
        active: Some(active),
        ..
    } = available_value(&tagged.state)
    else {
        panic!("{fixture}: tagged union did not select an arm: {tagged:?}");
    };
    assert!(
        active
            .members
            .iter()
            .any(|member| member.name.as_deref() == Some("integer")),
        "{fixture}: integer arm missing: {tagged:?}"
    );
    let tagged_page = record_page(&scenario, &tagged.state, 1, fixture).await;
    assert_unsigned(&named_child(&tagged_page, "integer").state, 42, fixture);

    let raw = dereference_named(&scenario, "raw", 1).await;
    assert!(
        matches!(
            available_value(&raw.state),
            microscope::VariableValue::Union
        ) && available_children(&raw.state).total() == 2,
        "{fixture}: {raw:?}"
    );

    for (name, arm, expected) in [("optional", "some", 43), ("failure", "success", 44)] {
        let inspected = dereference_named(&scenario, name, 1).await;
        let microscope::VariableValue::Variant {
            active: Some(active),
            ..
        } = available_value(&inspected.state)
        else {
            panic!("{fixture}: {name} did not select an arm: {inspected:?}");
        };
        assert_eq!(active.name.as_deref(), Some(arm), "{inspected:?}");
        assert_eq!(active.members.len(), 1, "{inspected:?}");
        let page = record_page(&scenario, &inspected.state, 1, fixture).await;
        assert_unsigned(&page.children[0].state, expected, fixture);
    }

    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one scenario proves scalar, child-page, indexed, and ranged boundary reads"
)]
async fn dereference_reads_are_all_or_unavailable_across_an_unmapped_boundary() {
    let fixture = "pointer-memory-gcc-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.run_to("inspect_boundaries").await;

    assert_signed(
        &dereference_named(&scenario, "valid_pointer", 1).await.state,
        42,
        fixture,
    );
    let boundary = dereference_named(&scenario, "boundary_pointer", 1).await;
    assert!(
        matches!(
            boundary.state,
            VariableState::Unavailable(VariableUnavailableReason::MemoryInaccessible {
                address,
                requested: 4,
                completed: 2,
                next_address,
            }) if next_address.get() == address.get() + 2
        ),
        "{boundary:?}"
    );
    assert_signed(
        &dereference_named(&scenario, "valid_pointer", 1).await.state,
        42,
        fixture,
    );

    let array = dereference_named(&scenario, "boundary_array", 1).await;
    assert!(
        matches!(
            array.state,
            VariableState::Available {
                raw: None,
                value: microscope::VariableValue::Array { .. },
                ..
            }
        ) && available_children(&array.state).total() == 4,
        "{fixture}: array summary performed an eager boundary read: {array:?}"
    );

    let readable = child_page(&scenario, &array.state, 0, 2).await;
    assert_signed(&readable.children[0].state, 41, fixture);
    assert_signed(&readable.children[1].state, 42, fixture);
    let unreadable = child_page(&scenario, &array.state, 2, 2).await;
    assert_eq!(unreadable.children.len(), 2, "{fixture}: {unreadable:?}");
    assert!(
        unreadable.children.iter().all(|child| matches!(
            child.state,
            VariableState::Unavailable(VariableUnavailableReason::MemoryInaccessible {
                completed: 0,
                ..
            })
        )),
        "{fixture}: an unmapped child was reported as readable: {unreadable:?}"
    );
    assert_eq!(
        child_page(&scenario, &array.state, 2, 2).await,
        unreadable,
        "{fixture}: repeated page evaluation changed at one stop"
    );

    assert_signed(
        &inspect_expr(&scenario, "(*boundary_array)[1]").await.state,
        42,
        fixture,
    );
    let indexed_unreadable = inspect_expr(&scenario, "(*boundary_array)[2]").await;
    assert!(
        matches!(
            indexed_unreadable.state,
            VariableState::Unavailable(VariableUnavailableReason::MemoryInaccessible {
                requested: 4,
                completed: 0,
                ..
            })
        ),
        "{fixture}: {indexed_unreadable:?}"
    );

    let range = scenario
        .operation(
            "inspect a range crossing an unmapped boundary",
            evaluate_range(
                scenario.handle(),
                "(*boundary_array)[0..4]",
                microscope::InspectionLimits::default(),
            ),
        )
        .await;
    assert_eq!(range.children.len(), 4, "{fixture}: {range:?}");
    assert_signed(&range.children[0].state, 41, fixture);
    assert_signed(&range.children[1].state, 42, fixture);
    assert!(
        range.children[2..].iter().all(|child| matches!(
            child.state,
            VariableState::Unavailable(VariableUnavailableReason::MemoryInaccessible {
                completed: 0,
                ..
            })
        )),
        "{fixture}: {range:?}"
    );

    let pointer = var(&scenario, "boundary_array").await;
    let microscope::VariableValue::Address(boundary) = available_value(&pointer.state) else {
        panic!("{fixture}: boundary array was not an address: {pointer:?}");
    };
    let end = VirtualAddress::new(boundary.address.get() + 8);
    let prefix = scenario
        .operation(
            "read across the boundary",
            scenario.handle().read_memory(boundary.address, 16),
        )
        .await;
    assert_eq!(
        prefix.bytes.as_ref(),
        [41_i32.to_le_bytes(), 42_i32.to_le_bytes()].concat()
    );
    let inaccessible = microscope::MemoryReadCompletion::Incomplete {
        next_address: end,
        reason: microscope::MemoryReadUnavailableReason::Inaccessible,
    };
    assert_eq!(prefix.completion, inaccessible);
    let none = scenario
        .operation(
            "read past the boundary",
            scenario.handle().read_memory(end, 8),
        )
        .await;
    assert!(none.bytes.is_empty(), "{none:?}");
    assert_eq!(none.completion, inaccessible);

    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;
}

#[tokio::test]
async fn value_child_pages_are_arbitrary_repeatable_bounded_and_stop_scoped() {
    let fixture = "variables-gcc-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.run_to_line("variables.c", 68).await;

    let array = dereference_named(&scenario, "array_pointer", 1).await;
    let reference = available_children(&array.state).clone();
    assert_eq!(reference.total(), 2);
    let pointer = var(&scenario, "pointer").await;
    let VariableState::Available {
        dereference: microscope::DereferenceState::Available(target),
        ..
    } = pointer.state
    else {
        panic!("pointer was not dereferenceable: {pointer:?}");
    };

    let first = scenario
        .operation("dereference", scenario.handle().dereference(target.clone()))
        .await;
    assert_eq!(
        scenario
            .operation(
                "dereference again",
                scenario.handle().dereference(target.clone())
            )
            .await,
        first
    );

    let tail = child_page(&scenario, &array.state, 1, 1).await;
    assert_eq!((tail.offset, tail.total, tail.children.len()), (1, 2, 1));
    assert_signed(&tail.children[0].state, 22, fixture);
    assert!(matches!(
        &tail.children[0].relationship,
        ValueChildRelationship::ArrayElement { index: 1, indices }
            if indices.as_ref() == [1]
    ));
    assert_eq!(
        child_page(&scenario, &array.state, 1, 1).await,
        tail,
        "{fixture}: a repeated page changed at the same stop"
    );

    let beyond = child_page(&scenario, &array.state, u64::MAX, 1).await;
    assert_eq!(beyond.offset, u64::MAX);
    assert!(beyond.children.is_empty());

    for limit in [0, 257] {
        assert!(matches!(
            scenario
                .handle()
                .value_children(
                    reference.clone(),
                    microscope::ValueChildQuery { offset: 0, limit },
                )
                .await,
            Err(Error::InvalidValueChildPageLimit(actual)) if actual == limit
        ));
    }

    assert!(matches!(
        scenario.resume_to_stop().await,
        StopReason::Breakpoint { .. }
    ));
    assert!(matches!(
        scenario
            .handle()
            .value_children(
                reference,
                microscope::ValueChildQuery {
                    offset: 0,
                    limit: 1,
                },
            )
            .await,
        Err(Error::StaleStop)
    ));
    assert!(matches!(
        scenario.handle().dereference(target).await,
        Err(Error::StaleStop)
    ));

    let fresh = dereference_named(&scenario, "array_pointer", 1).await;
    let head = child_page(&scenario, &fresh.state, 0, 1).await;
    assert_signed(&head.children[0].state, 20, fixture);
    scenario.shutdown().await;
}

#[tokio::test]
async fn stop_scoped_capabilities_reject_running_state_before_becoming_stale() {
    let mut scenario = Scenario::launch("spin");
    scenario.run_to("main").await;

    let array = var(&scenario, "spin_values").await;
    let children = available_children(&array.state).clone();
    let pointer = var(&scenario, "spin_pointer").await;
    let VariableState::Available {
        dereference: microscope::DereferenceState::Available(target),
        ..
    } = pointer.state
    else {
        panic!("spin pointer was not dereferenceable: {pointer:?}");
    };
    let page = microscope::ValueChildQuery {
        offset: 0,
        limit: 1,
    };

    scenario.remove_all_breakpoints().await;
    let running = scenario.start_resuming().await;
    assert!(matches!(
        scenario
            .handle()
            .value_children(children.clone(), page.clone())
            .await,
        Err(Error::NotStopped)
    ));
    assert!(matches!(
        scenario.handle().dereference(target.clone()).await,
        Err(Error::NotStopped)
    ));

    assert_eq!(scenario.handle().pause().await.unwrap(), StopReason::Pause);
    assert_eq!(running.await.unwrap().unwrap(), StopReason::Pause);
    assert!(matches!(
        scenario.handle().value_children(children, page).await,
        Err(Error::StaleStop)
    ));
    assert!(matches!(
        scenario.handle().dereference(target).await,
        Err(Error::StaleStop)
    ));

    scenario.shutdown().await;
}

#[tokio::test]
async fn optimized_implicit_pointer_chains_reconstruct_the_referent_without_an_address() {
    let fixture = "variables-gcc-o2";
    let mut scenario = Scenario::launch(fixture);
    scenario.run_to_line("variables.c", 80).await;
    assert_implicit_pointer(&var(&scenario, "pointer_pointer").await);
    assert_signed(
        &dereference_named(&scenario, "pointer_pointer", 2)
            .await
            .state,
        42,
        fixture,
    );
    assert_signed(
        &inspect_expr(&scenario, "**pointer_pointer").await.state,
        42,
        fixture,
    );
    scenario.shutdown().await;

    let mut offset = Scenario::launch(fixture);
    offset.run_to_line("variables.c", 87).await;
    assert_implicit_pointer(&var(&offset, "byte_pointer").await);
    assert_unsigned(
        &dereference_named(&offset, "byte_pointer", 1).await.state,
        42,
        fixture,
    );
    assert_unsigned(
        &inspect_expr(&offset, "*byte_pointer").await.state,
        42,
        fixture,
    );
    offset.shutdown().await;
}

#[tokio::test]
async fn go_slices_decode_subranges_empty_and_nil_descriptors() {
    let fixture = "variables-go-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.add_source_breakpoint("main.go", 88).await;
    run_go_to_breakpoint(&mut scenario, fixture).await;

    for (name, capacity, expected) in [
        ("values", Some(3), &[20_i128, 22][..]),
        ("empty", Some(4), &[][..]),
        ("nilSlice", Some(0), &[][..]),
    ] {
        let variable = var(&scenario, name).await;
        assert_slice_values(&scenario, &variable, capacity, expected, fixture).await;
    }

    let mut reason = scenario.resume_to_stop().await;
    for _ in 0..32 {
        match reason {
            StopReason::Exited(ExitStatus::Code(0)) => break,
            StopReason::Breakpoint { .. } => reason = scenario.resume_to_stop().await,
            StopReason::Exception(ref exception) if exception.code == 23 => {
                reason = scenario.resume_to_stop().await;
            }
            _ => panic!("{fixture} stopped unexpectedly while exiting: {reason:?}"),
        }
    }
    assert_eq!(reason, StopReason::Exited(ExitStatus::Code(0)));
    assert_eq!(scenario.shutdown().await, Some(ExitStatus::Code(0)));
}

#[tokio::test]
async fn readable_invalid_boolean_bytes_are_not_reported_as_unavailable_or_malformed() {
    let fixture = "variables-gcc-o0";
    let mut scenario = Scenario::launch(fixture);
    scenario.run_to("inspect_invalid_boolean").await;

    let value = inspect_expr(&scenario, "*invalid").await;
    assert!(
        matches!(
            value.state,
            VariableState::Invalid {
                source: microscope::VariableValueSource::Memory(_),
                ref raw,
                reason: microscope::VariableInvalidReason::BooleanRepresentation(2),
            } if raw.as_ref() == [2]
        ),
        "{fixture}: {value:?}"
    );

    assert_exits_zero(&mut scenario).await;
    scenario.shutdown().await;
}

fn text(bytes: &[u8], completion: microscope::TextCompletion) -> microscope::TextSummary {
    microscope::TextSummary {
        extent: None,
        bytes: bytes.into(),
        completion,
    }
}

fn truncated(byte: u8, length: Option<u64>) -> microscope::TextSummary {
    text(
        &[byte; microscope::TextSummary::MAX_BYTES],
        microscope::TextCompletion::Truncated { length },
    )
}

fn ending(text: microscope::TextSummary, extent: u64) -> microscope::TextSummary {
    microscope::TextSummary {
        extent: Some(extent),
        ..text
    }
}

async fn assert_strings(
    fixture: &str,
    source: &str,
    function: Option<&str>,
    expected: &[(&str, Option<microscope::TextSummary>)],
) {
    let mut scenario = Scenario::launch(fixture);
    if let Some(function) = function {
        scenario.run_to(function).await;
    } else {
        let line = source_line(&format!("tests/fixtures/{source}"), "strings stop here");
        let file = source.rsplit('/').next().expect("a file name");
        scenario.run_to_line(file, line).await;
    }

    let variables = scenario.vars().await;
    for (name, expected) in expected {
        assert_eq!(&text_of(&variables, name), expected, "{fixture} {name}");
    }
    scenario.shutdown().await;
}

#[tokio::test]
async fn c_strings_read_up_to_their_terminator_limit_or_unreadable_memory() {
    use microscope::TextCompletion::{Complete, Unreadable};

    let unreadable = Unreadable {
        address: VirtualAddress::new(1),
    };

    assert_strings(
        "strings-c-gcc-o0",
        "c/strings.c",
        None,
        &[
            (
                "greeting",
                Some(ending(text(b"hello, world", Complete), 13)),
            ),
            (
                "escaped",
                Some(ending(
                    text(b"tab\there \"quoted\" \\ \xc3\xa9\x80", Complete),
                    24,
                )),
            ),
            ("long_text", Some(truncated(b'x', None))),
            ("buffer", Some(ending(text(b"abc", Complete), 4))),
            ("unterminated", Some(text(b"wxyz", Complete))),
            ("null_text", None),
            ("invalid", Some(text(b"", unreadable))),
            ("bytes", Some(ending(text(b"A\xff", Complete), 3))),
            (
                "wide",
                Some(ending(text("wide é".as_bytes(), Complete), 7 * 4)),
            ),
            (
                "sixteen",
                Some(ending(text("sixteen λ 🦀".as_bytes(), Complete), 13 * 2)),
            ),
            (
                "thirty_two",
                Some(ending(text("thirty-two 🦀".as_bytes(), Complete), 13 * 4)),
            ),
            ("wide_buffer", Some(ending(text(b"buf", Complete), 4 * 4))),
            (
                "lone",
                Some(ending(text("a\u{fffd}".as_bytes(), Complete), 3 * 2)),
            ),
        ],
    )
    .await;
}

#[tokio::test]
async fn cpp_rust_and_go_strings_read_their_recorded_length() {
    use microscope::TextCompletion::Complete;

    assert_strings(
        "strings-cpp-clang-o0",
        "cpp/strings.cpp",
        None,
        &[
            ("short_text", Some(text(b"short", Complete))),
            ("long_text", Some(truncated(b'y', Some(300)))),
            ("empty", Some(text(b"", Complete))),
            ("with_nul", Some(text(b"a\0b", Complete))),
        ],
    )
    .await;

    assert_strings(
        "strings-rust-o0",
        "rust/strings.rs",
        Some("strings_target"),
        &[
            ("borrowed", Some(text("héllo".as_bytes(), Complete))),
            ("owned", Some(text(b"owned text", Complete))),
            ("empty", Some(text(b"", Complete))),
            ("long", Some(truncated(b'z', Some(300)))),
        ],
    )
    .await;

    assert_strings(
        "strings-go-o0",
        "go/strings/main.go",
        None,
        &[
            ("name", Some(text(b"gopher", Complete))),
            ("long", Some(truncated(b'g', Some(300)))),
            ("empty", Some(text(b"", Complete))),
        ],
    )
    .await;
}

#[tokio::test]
async fn text_running_into_an_unmapped_page_stops_at_the_page() {
    let mut scenario = Scenario::launch("strings-c-gcc-o0");
    scenario.run_to("strings_target").await;

    let variables = scenario.vars().await;
    let edge = text_of(&variables, "edge").expect("text");
    assert_eq!(&*edge.bytes, b"eeeee");
    let microscope::TextCompletion::Unreadable { address } = edge.completion else {
        panic!("the text continues into an unmapped page: {edge:?}");
    };
    assert_eq!(address.get() % 4096, 0);
    scenario.shutdown().await;
}

#[tokio::test]
async fn a_variable_whose_location_wraps_the_address_space_is_unavailable() {
    let mut scenario = Scenario::launch("freestanding-entry-clang");
    let entry = scenario
        .run_with_to_stop(LaunchOptions {
            stop_at_entry: true,
            ..LaunchOptions::default()
        })
        .await;
    assert_eq!(entry, StopReason::Entry);

    for _ in 0..2 {
        scenario.step_to_stop(StepKind::Instruction).await;
    }

    let loc = location(&scenario).await;
    assert_eq!(
        loc.image
            .symbol
            .as_ref()
            .map(|symbol| (symbol.name.as_ref(), symbol.offset)),
        Some(("main", 0)),
        "expected to land on main+0 before the prologue"
    );

    let variables = scenario.vars().await;
    let seed = variables
        .iter()
        .find(|variable| variable.name.as_ref() == "seed")
        .expect("main's local variable");
    assert!(
        matches!(seed.state, microscope::VariableState::Unavailable(_)),
        "{seed:?}"
    );
    scenario.shutdown().await;
}
