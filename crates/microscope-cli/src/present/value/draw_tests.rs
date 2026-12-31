use std::sync::OnceLock;

use microscope_engine::{
    ArrayDimension, Debugger, DebuggerHandle, DereferenceState, InspectedValue,
    InspectionCompletion, InspectionUsage, Presentation, PresentedShape, ScalarValue, ThreadId,
    ValueChildren, VariableState, VariableValue, VariableValueSource, ViewName, VisualizerInput,
    VisualizerInputs, VisualizerValue,
};
use microscope_visual::{DEFAULT_FUEL, VisualEngine};
use proptest::prelude::*;

use super::super::host_value::{MOST_DEPTH, MOST_VALUES, Walk};
use super::*;

struct WalkTestEnv {
    rt: tokio::runtime::Runtime,
    _debugger: Debugger,
    handle: DebuggerHandle,
}

fn walk_env() -> &'static WalkTestEnv {
    static ENV: OnceLock<WalkTestEnv> = OnceLock::new();
    ENV.get_or_init(|| {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("create tokio test runtime");
        let exe = std::env::current_exe().expect("current test executable");
        let debugger = Debugger::new(&exe).expect("create debugger for Walk tests");
        let handle = debugger.handle();
        WalkTestEnv {
            rt,
            _debugger: debugger,
            handle,
        }
    })
}

fn scalar_inspected(value: i128) -> InspectedValue {
    InspectedValue {
        type_info: None,
        state: VariableState::Available {
            source: VariableValueSource::Computed,
            raw: None,
            value: VariableValue::Scalar(ScalarValue::Signed(value)),
            dereference: DereferenceState::NotApplicable,
            children: ValueChildren::NotApplicable,
            text: None,
            presentation: None,
        },
        completion: InspectionCompletion::Complete,
        usage: InspectionUsage::default(),
    }
}

fn nested_inspected(depth: usize) -> InspectedValue {
    let mut current = scalar_inspected(42);
    let view = Arc::new(ViewName {
        source: Arc::from("test.views"),
        line: 1,
        header: Arc::from("view wrap"),
        extend: false,
    });
    for _ in 0..depth {
        let presentation = Arc::new(Presentation {
            view: Arc::clone(&view),
            shape: PresentedShape::Value,
            count: None,
            summary: Arc::from("wrapped"),
            detail: None,
            children: ValueChildren::NotApplicable,
            problem: None,
            number: None,
            presented: Some(Arc::new(current)),
            visualizers: Arc::from([]),
        });
        current = InspectedValue {
            type_info: None,
            state: VariableState::Available {
                source: VariableValueSource::Computed,
                raw: None,
                value: VariableValue::Record,
                dereference: DereferenceState::NotApplicable,
                children: ValueChildren::NotApplicable,
                text: None,
                presentation: Some(presentation),
            },
            completion: InspectionCompletion::Complete,
            usage: InspectionUsage::default(),
        };
    }
    current
}

fn empty_inner_array_state(outer_rows: u64) -> VariableState {
    VariableState::Available {
        source: VariableValueSource::Computed,
        raw: None,
        value: VariableValue::Array {
            dimensions: Arc::from([
                ArrayDimension {
                    lower_bound: 0,
                    count: outer_rows,
                },
                ArrayDimension {
                    lower_bound: 0,
                    count: 0,
                },
            ]),
        },
        dereference: DereferenceState::NotApplicable,
        children: ValueChildren::NotApplicable,
        text: None,
        presentation: None,
    }
}

fn stop_key(stop: u64, thread: u64, frame: u32, digest: &str) -> DrawStopKey {
    DrawStopKey {
        stop_id: StopId::new(stop),
        execution: ExecutionContext::Thread(ThreadId::new(thread)),
        frame_id: StackFrameId::new(frame),
        module_digest: Arc::from(digest),
    }
}

fn cache_key(stop: DrawStopKey, expr: &str, renderer: &str) -> DrawCacheKey {
    DrawCacheKey {
        stop,
        expression: expr.to_owned(),
        renderer: renderer.to_owned(),
    }
}

#[test]
fn table_cache_invalidation_across_stop_frame_thread_and_digest() {
    let base = stop_key(1, 10, 0, "digest-a");
    let cases: &[(&str, DrawStopKey, bool)] = &[
        (
            "identical key keeps cache and selection",
            stop_key(1, 10, 0, "digest-a"),
            false,
        ),
        (
            "new stop_id invalidates",
            stop_key(2, 10, 0, "digest-a"),
            true,
        ),
        (
            "different thread invalidates",
            stop_key(1, 11, 0, "digest-a"),
            true,
        ),
        (
            "different frame_id invalidates",
            stop_key(1, 10, 1, "digest-a"),
            true,
        ),
        (
            "reloaded module_digest invalidates",
            stop_key(1, 10, 0, "digest-b"),
            true,
        ),
    ];

    for &(label, ref next, expect_invalidated) in cases {
        let mut cache = DrawCache::<String>::new();
        cache.begin_stop(base.clone());
        let k = cache_key(base.clone(), "life", "cells");
        cache
            .insert(k.clone(), "cached-entry".to_owned())
            .expect("insert");
        cache
            .set_selection(
                k.clone(),
                SelectedPart {
                    select_path: "cells[1311]".to_owned(),
                    expr_path: "life.cells[1311]".to_owned(),
                    value_text: "1".to_owned(),
                    title: Some("31,20: alive".to_owned()),
                },
            )
            .expect("set selection");

        let invalidated = cache.begin_stop(next.clone());
        assert_eq!(invalidated, expect_invalidated, "case: {label}");

        let mut memory_reads = 0usize;
        let read_res = cache.read_if_current(&base, || {
            memory_reads += 1;
            42
        });
        if expect_invalidated {
            assert_eq!(read_res, Err(StaleDrawKey), "stale key must fail: {label}");
            assert_eq!(memory_reads, 0, "stale key must never read memory: {label}");
            assert!(cache.get(&k).is_none(), "entry must be evicted: {label}");
            assert!(
                cache.active_selection(&k).is_none(),
                "selection must be cleared: {label}"
            );
        } else {
            assert_eq!(read_res, Ok(42), "current key must succeed: {label}");
            assert_eq!(memory_reads, 1, "current key reads once: {label}");
            assert_eq!(cache.get(&k).map(String::as_str), Some("cached-entry"));
            assert!(cache.active_selection(&k).is_some());
        }
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "compact table covering all control kinds and error categories"
)]
fn table_control_value_validation() {
    let controls = vec![
        Control::Slider {
            name: "threshold".to_owned(),
            least: 0.0,
            most: 100.0,
            now: 50.0,
        },
        Control::Toggle {
            name: "log".to_owned(),
            now: false,
        },
        Control::Choice {
            name: "scale".to_owned(),
            options: vec!["linear".to_owned(), "log".to_owned()],
            now: 0,
        },
    ];

    let typed_cases: &[(
        &str,
        &str,
        ControlValue,
        Result<ControlValue, ControlUpdateError>,
    )] = &[
        (
            "slider valid in range",
            "threshold",
            ControlValue::Number(75.5),
            Ok(ControlValue::Number(75.5)),
        ),
        (
            "slider lower bound",
            "threshold",
            ControlValue::Number(0.0),
            Ok(ControlValue::Number(0.0)),
        ),
        (
            "slider upper bound",
            "threshold",
            ControlValue::Number(100.0),
            Ok(ControlValue::Number(100.0)),
        ),
        (
            "slider out-of-range high",
            "threshold",
            ControlValue::Number(100.1),
            Err(ControlUpdateError::OutOfRange {
                name: "threshold".to_owned(),
                detail: "100.1 is outside 0..=100".to_owned(),
            }),
        ),
        (
            "slider out-of-range NaN",
            "threshold",
            ControlValue::Number(f64::NAN),
            Err(ControlUpdateError::OutOfRange {
                name: "threshold".to_owned(),
                detail: "NaN is outside 0..=100".to_owned(),
            }),
        ),
        (
            "slider mismatched type bool",
            "threshold",
            ControlValue::Bool(true),
            Err(ControlUpdateError::MismatchedType {
                name: "threshold".to_owned(),
                expected: "number",
                got: "boolean",
            }),
        ),
        (
            "toggle valid",
            "log",
            ControlValue::Bool(true),
            Ok(ControlValue::Bool(true)),
        ),
        (
            "toggle mismatched type number",
            "log",
            ControlValue::Number(1.0),
            Err(ControlUpdateError::MismatchedType {
                name: "log".to_owned(),
                expected: "boolean",
                got: "number",
            }),
        ),
        (
            "choice valid",
            "scale",
            ControlValue::Choice("log".to_owned()),
            Ok(ControlValue::Choice("log".to_owned())),
        ),
        (
            "choice out-of-range option",
            "scale",
            ControlValue::Choice("cubic".to_owned()),
            Err(ControlUpdateError::OutOfRange {
                name: "scale".to_owned(),
                detail: "`cubic` is not one of [linear, log]".to_owned(),
            }),
        ),
        (
            "choice mismatched type bool",
            "scale",
            ControlValue::Bool(false),
            Err(ControlUpdateError::MismatchedType {
                name: "scale".to_owned(),
                expected: "choice",
                got: "boolean",
            }),
        ),
        (
            "unknown key rejected",
            "missing",
            ControlValue::Bool(true),
            Err(ControlUpdateError::UnknownKey("missing".to_owned())),
        ),
    ];

    for (label, name, val, expected) in typed_cases {
        let actual = validate_control_update(&controls, name, val.clone());
        assert_eq!(&actual, expected, "case: {label}");
    }

    assert_eq!(
        parse_and_validate_control_arg(&controls, "threshold", "42"),
        Ok(ControlValue::Number(42.0))
    );
    assert_eq!(
        parse_and_validate_control_arg(&controls, "log", "on"),
        Ok(ControlValue::Bool(true))
    );
    assert_eq!(
        parse_and_validate_control_arg(&controls, "scale", "log"),
        Ok(ControlValue::Choice("log".to_owned()))
    );
    assert!(matches!(
        parse_and_validate_control_arg(&controls, "threshold", "200"),
        Err(ControlUpdateError::OutOfRange { .. })
    ));
    assert!(matches!(
        parse_and_validate_control_arg(&controls, "log", "42"),
        Err(ControlUpdateError::MismatchedType { .. })
    ));
    assert!(matches!(
        parse_and_validate_control_arg(&controls, "nope", "1"),
        Err(ControlUpdateError::UnknownKey(_))
    ));
}

#[test]
fn cells_selection_resolves_typed_u8_array_and_path_offset() {
    let mut bytes = vec![0u8; 48 * 64];
    bytes[1311] = 1;
    let prepared = PreparedInputs {
        meta: vec![DrawInputMeta {
            name: "cells".to_owned(),
            path: None,
            path_offset: None,
        }],
        record: vec![(
            "cells".to_owned(),
            HostValue::Array {
                kind: ArrayKind::U8,
                bytes,
            },
        )],
    };
    assert_eq!(
        prepared.resolve_expression_path("life", "cells[1311]"),
        "life.cells[1311]"
    );
    assert_eq!(
        prepared.resolve_selected_value("cells[1311]").as_deref(),
        Some("1")
    );
    assert_eq!(
        prepared.resolve_selected_value("cells[0]").as_deref(),
        Some("0")
    );

    let sliced = PreparedInputs {
        meta: vec![DrawInputMeta {
            name: "rows".to_owned(),
            path: Some("pool".to_owned()),
            path_offset: Some(10),
        }],
        record: vec![(
            "rows".to_owned(),
            HostValue::List(vec![HostValue::Int(100), HostValue::Int(200)]),
        )],
    };
    assert_eq!(
        sliced.resolve_selected_value("pool[11]").as_deref(),
        Some("200")
    );
    assert_eq!(sliced.resolve_selected_value("pool[9]"), None);
    assert_eq!(
        sliced.resolve_expression_path("state", "pool[11]"),
        "state.pool[11]"
    );
}

#[test]
fn indexed_base_path_with_offset_adjusts_only_tail_not_base() {
    let prepared = PreparedInputs {
        meta: vec![DrawInputMeta {
            name: "row".to_owned(),
            path: Some("matrix[0]".to_owned()),
            path_offset: Some(10),
        }],
        record: vec![(
            "row".to_owned(),
            HostValue::List(vec![HostValue::Int(77), HostValue::Int(88)]),
        )],
    };

    // Guest already applied path_offset = 10 to tail: must preserve `matrix[0][10]`, never mutate base!
    assert_eq!(
        prepared.resolve_expression_path("grid", "matrix[0][10]"),
        "grid.matrix[0][10]"
    );
    assert_eq!(
        prepared.resolve_selected_value("matrix[0][10]").as_deref(),
        Some("77")
    );
    assert_eq!(
        prepared.resolve_selected_value("matrix[0][11]").as_deref(),
        Some("88")
    );

    // Raw 0-based tail `< path_offset`: shifts ONLY the tail (`[2]` -> `[12]`), preserving `matrix[0]`.
    assert_eq!(
        prepared.resolve_expression_path("grid", "matrix[0][2]"),
        "grid.matrix[0][12]"
    );
}

#[test]
fn empty_base_path_resolves_bare_leading_fields_and_dollar_identifiers() {
    let prepared = PreparedInputs {
        meta: vec![DrawInputMeta {
            name: "values".to_owned(),
            path: Some(String::new()),
            path_offset: None,
        }],
        record: vec![(
            "values".to_owned(),
            HostValue::Record(vec![
                (
                    "foo".to_owned(),
                    HostValue::Record(vec![(
                        "bar".to_owned(),
                        HostValue::List(vec![HostValue::Int(10), HostValue::Int(20)]),
                    )]),
                ),
                (
                    "$inner".to_owned(),
                    HostValue::Record(vec![("$val".to_owned(), HostValue::Int(99))]),
                ),
            ]),
        )],
    };

    assert_eq!(
        prepared.resolve_selected_value("foo.bar[1]").as_deref(),
        Some("20")
    );
    assert_eq!(
        prepared.resolve_expression_path("obj", "foo.bar[1]"),
        "obj.foo.bar[1]"
    );
    assert_eq!(
        prepared.resolve_selected_value("$inner.$val").as_deref(),
        Some("99")
    );
    assert_eq!(
        prepared.resolve_expression_path("obj", "$inner.$val"),
        "obj.$inner.$val"
    );
}

fn uleb(mut v: usize) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let mut b = u8::try_from(v & 0x7f).expect("7-bit value fits u8");
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
    out
}

fn wasm_section(id: u8, body: &[u8]) -> Vec<u8> {
    let mut out = vec![id];
    out.extend(uleb(body.len()));
    out.extend_from_slice(body);
    out
}

fn custom_names_section(name: &str) -> Vec<u8> {
    let label = b"microscope.visualizers";
    let payload = format!("{name}\n");
    let mut body = Vec::new();
    body.extend(uleb(label.len()));
    body.extend_from_slice(label);
    body.extend_from_slice(payload.as_bytes());
    wasm_section(0, &body)
}

fn hostile_wasm(name: &str, infinite_loop: bool) -> Vec<u8> {
    let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    out.extend(wasm_section(
        1,
        &[2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 1, 0x7f, 1, 0x7e],
    ));
    out.extend(wasm_section(3, &[2, 0, 1]));
    out.extend(wasm_section(5, &[1, 0, 1]));
    let mut exports = vec![3];
    exports.push(6);
    exports.extend_from_slice(b"memory");
    exports.extend_from_slice(&[2, 0]);
    exports.push(7);
    exports.extend_from_slice(b"reserve");
    exports.extend_from_slice(&[0, 0]);
    exports.push(4);
    exports.extend_from_slice(b"draw");
    exports.extend_from_slice(&[0, 1]);
    out.extend(wasm_section(7, &exports));
    let reserve_body: &[u8] = &[0, 0x41, 0x80, 0x08, 0x0b];
    let draw_body: &[u8] = if infinite_loop {
        &[0, 0x03, 0x40, 0x0c, 0x00, 0x0b, 0x42, 0x00, 0x0b]
    } else {
        &[0, 0x00, 0x0b]
    };
    let mut code = vec![2];
    code.extend(uleb(reserve_body.len()));
    code.extend_from_slice(reserve_body);
    code.extend(uleb(draw_body.len()));
    code.extend_from_slice(draw_body);
    out.extend(wasm_section(10, &code));
    out.extend(custom_names_section(name));
    out
}

#[test]
fn wasm_trap_and_fuel_exhaustion_return_clean_errors_for_summary_fallback() {
    let engine = VisualEngine::new();
    let req = microscope_visual::encode_value(&HostValue::Record(Vec::new()));

    let trap_mod = engine
        .compile(&hostile_wasm("trap", false))
        .expect("compile trap wasm");
    let trap_err = trap_mod
        .draw_raw(0, &req, DEFAULT_FUEL)
        .expect_err("trap must return Err");
    assert!(
        matches!(trap_err, microscope_visual::Error::Runtime(_)),
        "expected Runtime trap error, got {trap_err:?}"
    );

    assert_eq!(DEFAULT_FUEL, 2_000_000_000);
    let loop_mod = engine
        .compile(&hostile_wasm("spin", true))
        .expect("compile loop wasm");
    let fuel_err = loop_mod
        .draw_raw(0, &req, 200_000)
        .expect_err("infinite loop must exhaust fuel");
    assert!(
        matches!(fuel_err, microscope_visual::Error::Runtime(_)),
        "expected fuel Runtime error, got {fuel_err:?}"
    );
}

#[test]
fn walk_inputs_enforces_most_values_boundary_on_production_walker() {
    let env = walk_env();
    let scalar = scalar_inspected(7);

    // Exactly MOST_VALUES inputs succeeds.
    let at_limit = VisualizerInputs {
        stop_id: StopId::new(1),
        inputs: (0..MOST_VALUES)
            .map(|i| VisualizerInput {
                name: Arc::from(format!("v{i}")),
                value: VisualizerValue::Value(Box::new(scalar.clone())),
                path: None,
            })
            .collect(),
    };
    let walked_ok = env.rt.block_on(async {
        let mut walk = Walk::new(&env.handle);
        walk.inputs(&at_limit).await
    });
    assert!(walked_ok.iter().all(|w| w.value.is_ok()));

    // MOST_VALUES + 1 triggers the production value-count guard.
    let over_limit = VisualizerInputs {
        stop_id: StopId::new(1),
        inputs: (0..=MOST_VALUES)
            .map(|i| VisualizerInput {
                name: Arc::from(format!("v{i}")),
                value: VisualizerValue::Value(Box::new(scalar.clone())),
                path: None,
            })
            .collect(),
    };
    let walked_err = env.rt.block_on(async {
        let mut walk = Walk::new(&env.handle);
        walk.inputs(&over_limit).await
    });
    assert!(
        walked_err
            .last()
            .and_then(|w| w.value.as_ref().err())
            .is_some_and(|msg| msg.contains("more than 65536 values")),
        "expected Walk::inputs to enforce MOST_VALUES"
    );
}

proptest! {
    #[test]
    fn prop_depth_and_value_bounds_enforced(depth in 0usize..=22, extra_rows in 0u64..=128) {
        let env = walk_env();

        // 1. Exercise real production `Walk::value` on nested `InspectedValue` presentation chains.
        let deep = nested_inspected(depth);
        let depth_res = env.rt.block_on(async {
            let mut walk = Walk::new(&env.handle);
            walk.value(deep.type_info.as_ref(), &deep.state, "root", 0).await
        });
        if depth > MOST_DEPTH {
            let err = depth_res.expect_err("depth > MOST_DEPTH must fail in Walk::value");
            prop_assert!(err.contains("nest more than 16 deep"), "unexpected err: {err}");
        } else {
            prop_assert_eq!(depth_res, Ok(HostValue::Num(42.0)));
        }

        // 2. Exercise real production `Walk::value` on `VariableValue::Array` row-list accounting
        //    near `MOST_VALUES = 65_536` (1 root array node + `rows` outer row lists).
        let rows = MOST_VALUES - 64 + extra_rows;
        let arr_state = empty_inner_array_state(rows);
        let count_res = env.rt.block_on(async {
            let mut walk = Walk::new(&env.handle);
            walk.value(None, &arr_state, "grid", 0).await
        });
        if 1 + rows > MOST_VALUES {
            let err = count_res.expect_err("1 + rows > MOST_VALUES must fail in Walk::value");
            prop_assert!(err.contains("more than 65536 values"), "unexpected err: {err}");
        } else {
            prop_assert_eq!(count_res, Ok(HostValue::List(Vec::new())));
        }
    }

    #[test]
    fn prop_path_offset_window_resolution(
        offset in 0usize..10_000,
        len in 1usize..64,
        rel_idx in 0usize..64,
    ) {
        let items: Vec<HostValue> = (0..len).map(|i| HostValue::Int(i as i128 * 10 + 3)).collect();
        let prepared = PreparedInputs {
            meta: vec![DrawInputMeta {
                name: "slice".to_owned(),
                path: Some("arr".to_owned()),
                path_offset: (offset > 0).then_some(offset as u64),
            }],
            record: vec![("slice".to_owned(), HostValue::List(items))],
        };
        let target_idx = offset + rel_idx;
        let select = format!("arr[{target_idx}]");
        let got = prepared.resolve_selected_value(&select);
        if rel_idx < len {
            prop_assert_eq!(got, Some(format!("{}", rel_idx * 10 + 3)));
        } else {
            prop_assert_eq!(got, None);
        }
        if offset > 0 {
            let below = format!("arr[{}]", offset - 1);
            prop_assert_eq!(prepared.resolve_selected_value(&below), None);
        }
        prop_assert_eq!(
            prepared.resolve_expression_path("root", &select),
            format!("root.arr[{target_idx}]")
        );
    }

    #[test]
    fn prop_stale_keys_never_invoke_memory_reader(
        transitions in proptest::collection::vec((1u64..8, 1u64..4, 0u32..4, 0u8..4), 2..25),
    ) {
        let mut cache = DrawCache::<u64>::new();
        let mut history = DrawHistory::default();
        let mut prev_keys: Vec<DrawStopKey> = Vec::new();

        for (step_idx, (stop, thread, frame, digest_id)) in transitions.into_iter().enumerate() {
            let key = stop_key(stop, thread, frame, &format!("d{digest_id}"));
            cache.begin_stop(key.clone());

            for old in &prev_keys {
                if old != &key {
                    let mut called = false;
                    let res = cache.read_if_current(old, || {
                        called = true;
                        1u8
                    });
                    prop_assert_eq!(res, Err(StaleDrawKey));
                    prop_assert!(!called, "stale key invoked memory reader!");
                }
            }

            let mut current_calls = 0usize;
            let ok = cache.read_if_current(&key, || {
                current_calls += 1;
                step_idx
            });
            prop_assert_eq!(ok, Ok(step_idx));
            prop_assert_eq!(current_calls, 1);

            if let Some(prev_val) = history.before("x", "life", key.stop_id) {
                prop_assert!(matches!(prev_val, HostValue::Int(_)));
            }
            history.remember("x", "life", key.stop_id, HostValue::Int(i128::from(stop)));
            prev_keys.push(key);
        }
    }
}
