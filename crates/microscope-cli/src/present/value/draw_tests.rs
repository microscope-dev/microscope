use super::*;
use microscope_engine::ThreadId;
use microscope_visual::{DEFAULT_FUEL, VisualEngine};
use proptest::prelude::*;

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

fn check_host_value_bounds(value: &HostValue) -> Result<(usize, u64), String> {
    fn visit(
        val: &HostValue,
        depth: usize,
        count: &mut u64,
        max_depth: &mut usize,
    ) -> Result<(), String> {
        if depth > super::super::host_value::MOST_DEPTH {
            return Err(format!(
                "the inputs nest more than {} deep",
                super::super::host_value::MOST_DEPTH
            ));
        }
        *max_depth = (*max_depth).max(depth);
        *count = count.saturating_add(1);
        if *count > super::super::host_value::MOST_VALUES {
            return Err(format!(
                "the inputs hold more than {} values",
                super::super::host_value::MOST_VALUES
            ));
        }
        match val {
            HostValue::List(items) => {
                for item in items {
                    visit(item, depth + 1, count, max_depth)?;
                }
            }
            HostValue::Record(fields) => {
                for (_, field) in fields {
                    visit(field, depth + 1, count, max_depth)?;
                }
            }
            HostValue::Map(entries) => {
                for (k, v) in entries {
                    visit(k, depth + 1, count, max_depth)?;
                    visit(v, depth + 1, count, max_depth)?;
                }
            }
            HostValue::Enum { value, .. } => {
                visit(value, depth + 1, count, max_depth)?;
            }
            HostValue::Array { kind, bytes } => {
                let len = (bytes.len() / kind.element_size().max(1)) as u64;
                *count = count.saturating_add(len / 64);
                if *count > super::super::host_value::MOST_VALUES {
                    return Err(format!(
                        "the inputs hold more than {} values",
                        super::super::host_value::MOST_VALUES
                    ));
                }
            }
            HostValue::Null
            | HostValue::Bool(_)
            | HostValue::Num(_)
            | HostValue::Int(_)
            | HostValue::Wide(_)
            | HostValue::Str(_)
            | HostValue::Table(_) => {}
        }
        Ok(())
    }

    let mut count = 0_u64;
    let mut max_depth = 0_usize;
    visit(value, 0, &mut count, &mut max_depth)?;
    Ok((max_depth, count))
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

fn nested_host_value(depth: usize) -> HostValue {
    let mut cur = HostValue::Int(1);
    for i in 0..depth {
        cur = HostValue::Record(vec![(format!("f{i}"), cur)]);
    }
    cur
}

proptest! {
    #[test]
    fn prop_depth_and_value_bounds_enforced(depth in 0usize..=22, extra_items in 0usize..=128) {
        let deep = nested_host_value(depth);
        let res = check_host_value_bounds(&deep);
        if depth > super::super::host_value::MOST_DEPTH {
            prop_assert!(res.is_err(), "depth {depth} should exceed MOST_DEPTH");
        } else {
            let (d, count) = res.expect("depth within MOST_DEPTH");
            prop_assert_eq!(d, depth);
            prop_assert_eq!(count, (depth as u64) + 1);
        }

        let near_cap = usize::try_from(super::super::host_value::MOST_VALUES)
            .expect("MOST_VALUES fits usize")
            - 64
            + extra_items;
        let list = HostValue::List(vec![HostValue::Null; near_cap]);
        let list_res = check_host_value_bounds(&list);
        if 1 + (near_cap as u64) > super::super::host_value::MOST_VALUES {
            prop_assert!(list_res.is_err());
        } else {
            prop_assert!(list_res.is_ok());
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
