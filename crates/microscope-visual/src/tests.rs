use proptest::prelude::*;

use crate::{
    Anchor, ArrayKind, Color, Column, ColumnData, Control, Drawing, Error, HostValue, Payload,
    ShapeBody, Table, TimeAxis, decode_answer, decode_value, encode_value, is_path_data,
    is_select_path, is_visualizer_name, visualizer_names,
};

const FIXTURES: &str = include_str!("../fixtures/visual-v1.txt");

fn decode_hex(hex: &str) -> Vec<u8> {
    assert!(hex.len().is_multiple_of(2), "odd hex length");
    let mut out = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().as_chunks::<2>().0 {
        let s = std::str::from_utf8(pair).expect("ascii hex");
        out.push(u8::from_str_radix(s, 16).expect("valid hex byte"));
    }
    out
}

#[test]
fn shared_fixtures_match_rust_decoder() {
    let mut count = 0;
    for (lineno, raw_line) in FIXTURES.lines().enumerate() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split('\t').collect();
        assert_eq!(
            parts.len(),
            4,
            "line {}: expected 4 tab-separated columns",
            lineno + 1
        );
        let name = parts[0];
        let expect_accept = match parts[1] {
            "accept" => true,
            "reject" => false,
            other => panic!("line {}: unknown verdict `{other}`", lineno + 1),
        };
        let row_count: Option<usize> = match parts[2] {
            "none" => None,
            n => Some(n.parse().expect("row count")),
        };
        let bytes = decode_hex(parts[3]);
        let res = decode_answer(&bytes, row_count);
        if expect_accept {
            assert!(
                res.is_ok(),
                "fixture `{name}` should accept, got error: {:?}",
                res.err()
            );
        } else {
            assert!(
                res.is_err(),
                "fixture `{name}` should reject, got ok: {:?}",
                res.ok()
            );
        }
        count += 1;
    }
    assert!(
        count >= 25,
        "expected at least 25 shared fixtures, got {count}"
    );
}

#[test]
fn custom_section_parser_accepts_valid_and_rejects_invalid() {
    // Minimal wasm binary with custom section "microscope.visualizers" = "pool\nroutes\n"
    let mut wasm = vec![0x00, b'a', b's', b'm', 0x01, 0x00, 0x00, 0x00];
    let sec_name = b"microscope.visualizers";
    let payload = b"pool\nroutes\n";
    let sec_size = 1 + sec_name.len() + payload.len();
    wasm.push(0); // custom section
    wasm.push(u8::try_from(sec_size).unwrap());
    wasm.push(u8::try_from(sec_name.len()).unwrap());
    wasm.extend_from_slice(sec_name);
    wasm.extend_from_slice(payload);

    assert_eq!(
        visualizer_names(&wasm).expect("parse section"),
        vec!["pool".to_owned(), "routes".to_owned()]
    );

    // Duplicate name rejected
    let mut dup = vec![0x00, b'a', b's', b'm', 0x01, 0x00, 0x00, 0x00];
    let dup_payload = b"pool\npool\n";
    dup.push(0);
    dup.push(u8::try_from(1 + sec_name.len() + dup_payload.len()).unwrap());
    dup.push(u8::try_from(sec_name.len()).unwrap());
    dup.extend_from_slice(sec_name);
    dup.extend_from_slice(dup_payload);
    assert!(matches!(visualizer_names(&dup), Err(Error::Module(_))));

    // Missing section rejected
    assert!(matches!(
        visualizer_names(&[0x00, b'a', b's', b'm', 0x01, 0x00, 0x00, 0x00]),
        Err(Error::Module(_))
    ));

    // Name validator
    assert!(is_visualizer_name("bar-chart"));
    assert!(is_visualizer_name("team/threshold"));
    assert!(!is_visualizer_name(""));
    assert!(!is_visualizer_name("BadName"));
    assert!(!is_visualizer_name("a/b/c"));
    assert!(!is_visualizer_name("../escape"));
}

#[test]
fn host_value_encode_decode_round_trip() {
    let value = HostValue::Record(vec![
        ("null".to_owned(), HostValue::Null),
        ("t".to_owned(), HostValue::Bool(true)),
        ("f".to_owned(), HostValue::Bool(false)),
        ("num".to_owned(), HostValue::Num(-3.25)),
        ("int".to_owned(), HostValue::Int(-1_000_000_000_000)),
        ("wide".to_owned(), HostValue::Wide(u128::MAX)),
        ("str".to_owned(), HostValue::Str("hello".to_owned())),
        (
            "arr".to_owned(),
            HostValue::Array {
                kind: ArrayKind::I32,
                bytes: vec![1, 0, 0, 0, 2, 0, 0, 0],
            },
        ),
        (
            "enum".to_owned(),
            HostValue::Enum {
                name: Some("Red".to_owned()),
                value: Box::new(HostValue::Num(1.0)),
            },
        ),
        (
            "map".to_owned(),
            HostValue::Map(vec![(HostValue::Str("k".to_owned()), HostValue::Num(2.0))]),
        ),
        (
            "list".to_owned(),
            HostValue::List(vec![HostValue::Null, HostValue::Bool(true)]),
        ),
    ]);
    let encoded = encode_value(&value);
    assert_eq!(decode_value(&encoded), Ok(value));
    assert!(decode_value(&[]).is_err());
    assert!(decode_value(&[9, 6, 3, 0, 0, 0, 1, 2, 3]).is_err());
}

#[test]
fn select_path_and_svg_path_validators() {
    assert!(is_select_path("rows[0]"));
    assert!(is_select_path("pool[12].route"));
    assert!(is_select_path("[0]"));
    assert!(!is_select_path(""));
    assert!(!is_select_path("rows[-1]"));
    assert!(!is_select_path("a..b"));
    assert!(!is_select_path("url(javascript:alert(1))"));

    assert!(is_path_data("M0 0 L10 10 Z"));
    assert!(is_path_data("M 10,20 C 1 2 3 4 5 6 A 5 5 0 0 1 10 20 Z"));
    assert!(!is_path_data("L10 10"));
    assert!(!is_path_data("M10"));
    assert!(!is_path_data("M0 0 Z 1"));
    assert!(!is_path_data("M0 0 X 10 10"));
}

#[test]
fn mark_derived_bands_and_time_axis_depend_on_host_mode() {
    // Build a drawing with:
    // - Rect(10..110, 0..100) showing time 1000..2000 (extrapolated to 0..200 => 900..2900)
    // - Invisible hit rect (0..200, 0..20) showing rows[0]
    // - Visible rect (0..200, 20..40) filled #112233 showing rows[1]
    let mut b = vec![0_u8]; // drawing tag
    b.extend_from_slice(&200.0_f64.to_le_bytes()); // width
    b.extend_from_slice(&100.0_f64.to_le_bytes()); // height
    b.push(0); // no caption
    b.extend_from_slice(&3_u32.to_le_bytes()); // 3 marks

    // Mark 1: time rect
    b.extend_from_slice(&[0, 0, 0, 0]); // no fill/stroke/sw/opacity
    b.extend_from_slice(&0_u32.to_le_bytes()); // no dash
    b.push(0); // no tooltip
    b.push(2); // Meaning::Time
    b.extend_from_slice(&1000_i128.to_le_bytes());
    b.extend_from_slice(&2000_i128.to_le_bytes());
    b.push(0); // Rect
    for v in [10.0_f64, 0.0, 100.0, 100.0, 0.0] {
        b.extend_from_slice(&v.to_le_bytes());
    }

    // Mark 2: invisible hit rect showing rows[0]
    b.extend_from_slice(&[0, 0, 0, 0]);
    b.extend_from_slice(&0_u32.to_le_bytes());
    b.push(0);
    b.push(1); // Meaning::Shows
    b.extend_from_slice(&7_u32.to_le_bytes());
    b.extend_from_slice(b"rows[0]");
    b.push(0); // Rect
    for v in [0.0_f64, 0.0, 200.0, 20.0, 0.0] {
        b.extend_from_slice(&v.to_le_bytes());
    }

    // Mark 3: visible rect showing rows[1]
    b.push(1); // fill
    b.extend_from_slice(&0x0011_2233_u32.to_le_bytes());
    b.extend_from_slice(&[0, 0, 0]); // no stroke/sw/opacity
    b.extend_from_slice(&0_u32.to_le_bytes());
    b.push(0);
    b.push(1); // Meaning::Shows
    b.extend_from_slice(&7_u32.to_le_bytes());
    b.extend_from_slice(b"rows[1]");
    b.push(0); // Rect
    for v in [0.0_f64, 20.0, 200.0, 20.0, 0.0] {
        b.extend_from_slice(&v.to_le_bytes());
    }

    // Dashboard mode (row_count = Some(2)): gets time_axis, 2 bands, and only the visible rect!
    let dash = decode_answer(&b, Some(2)).expect("dashboard decode");
    let Payload::Drawing(Drawing {
        time_axis,
        bands,
        shapes,
        ..
    }) = dash.payload
    else {
        panic!("expected drawing");
    };
    assert_eq!(
        time_axis,
        Some(TimeAxis {
            from_ns: 900,
            to_ns: 2900
        })
    );
    let bands = bands.expect("bands");
    assert_eq!(bands.len(), 2);
    assert_eq!(bands[0].spans, vec![(0.0, 200.0, 0)]);
    assert_eq!(bands[1].spans, vec![(0.0, 200.0, 1)]);
    assert_eq!(shapes.len(), 1);
    assert_eq!(shapes[0].fill, Some(Color::Rgb(0x11, 0x22, 0x33)));
    assert_eq!(shapes[0].select, None);

    // Debugger mode (row_count = None): drops time_axis, no bands, preserves select on both rects!
    let dbg = decode_answer(&b, None).expect("debugger decode");
    let Payload::Drawing(Drawing {
        time_axis,
        bands,
        shapes,
        ..
    }) = dbg.payload
    else {
        panic!("expected drawing");
    };
    assert_eq!(time_axis, None);
    assert_eq!(bands, None);
    assert_eq!(shapes.len(), 2);
    assert_eq!(shapes[0].select.as_deref(), Some("rows[0]"));
    assert_eq!(shapes[1].select.as_deref(), Some("rows[1]"));

    // Out-of-range row index in dashboard mode is refused.
    assert!(decode_answer(&b, Some(1)).is_err());

    let _ = (
        Anchor::Start,
        Control::Toggle {
            name: String::new(),
            now: false,
        },
        ShapeBody::Circle {
            x: 0.0,
            y: 0.0,
            r: 0.0,
        },
    );
}

#[test]
fn extrapolate_time_axis_handles_overflow_and_fuzz_crash() {
    // Regression input from nightly visual-decode fuzz run 306.
    const CRASH: &[u8] = &[
        0, 230, 110, 96, 128, 251, 65, 1, 64, 0, 0, 0, 0, 0, 0, 1, 64, 0, 70, 10, 0, 0, 0, 1, 1,
        50, 64, 0, 0, 1, 0, 0, 0, 220, 254, 255, 249, 0, 1, 0, 0, 0, 0, 0, 0, 254, 255, 249, 0, 1,
        0, 2, 1, 0, 230, 110, 96, 128, 251, 65, 1, 64, 0, 0, 0, 0, 0, 0, 1, 64, 0, 70, 10, 0, 0, 0,
        1, 1, 50, 64, 0, 0, 1, 0, 0, 0, 254, 254, 255, 0, 0, 2, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 0, 0,
        0, 0, 0, 0, 0, 96, 0, 0, 253, 0, 0, 0, 0, 245, 0, 0, 0, 0, 0, 0, 0, 0, 153, 0, 0, 0, 0, 0,
        0, 0, 0, 1, 64, 0, 70, 10, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 0, 0, 0,
    ];
    let _ = decode_answer(CRASH, None);
    let _ = decode_answer(CRASH, Some(100));

    // Extreme i128 span and subnormal box width must fall back instead of overflowing.
    for (from_ns, to_ns, x, width) in [
        (i128::MIN, i128::MAX, 10.0_f64, 100.0_f64),
        (i128::MAX - 10, i128::MAX, 10.0_f64, 1.0_f64),
        (0_i128, 1_000_i128, 10.0_f64, 1e-320_f64),
        (i128::MIN, i128::MIN + 10, 100.0_f64, 1.0_f64),
    ] {
        let mut b = vec![0_u8];
        b.extend_from_slice(&200.0_f64.to_le_bytes());
        b.extend_from_slice(&100.0_f64.to_le_bytes());
        b.push(0);
        b.extend_from_slice(&1_u32.to_le_bytes());
        b.extend_from_slice(&[0, 0, 0, 0]);
        b.extend_from_slice(&0_u32.to_le_bytes());
        b.push(0);
        b.push(2);
        b.extend_from_slice(&from_ns.to_le_bytes());
        b.extend_from_slice(&to_ns.to_le_bytes());
        b.push(0);
        for v in [x, 0.0, width, 100.0, 0.0] {
            b.extend_from_slice(&v.to_le_bytes());
        }
        let answer = decode_answer(&b, Some(1)).expect("extreme time axis must decode");
        let Payload::Drawing(drawing) = answer.payload else {
            panic!("expected drawing");
        };
        assert_eq!(drawing.time_axis, Some(TimeAxis { from_ns, to_ns }));
    }
}

#[allow(clippy::too_many_lines)]
fn conformance_request(blob_bytes: usize) -> Vec<u8> {
    let palette = HostValue::Record(vec![
        ("ink".into(), HostValue::Str("#112233".into())),
        ("ink2".into(), HostValue::Str("#223344".into())),
        ("ink3".into(), HostValue::Str("#334455".into())),
        ("paper".into(), HostValue::Str("#f0f1f2".into())),
        ("surface".into(), HostValue::Str("#ffffff".into())),
        ("line".into(), HostValue::Str("#cccccc".into())),
        ("accent".into(), HostValue::Str("#2463c4".into())),
        ("changed".into(), HostValue::Str("#a85b00".into())),
        ("good".into(), HostValue::Str("#1f7a4d".into())),
        ("bad".into(), HostValue::Str("#c0322b".into())),
        (
            "series".into(),
            HostValue::List(vec![
                HostValue::Str("#aa1122".into()),
                HostValue::Str("#33bb44".into()),
            ]),
        ),
        (
            "heat".into(),
            HostValue::List(vec![
                HostValue::Str("#000000".into()),
                HostValue::Str("#ffffff".into()),
            ]),
        ),
    ]);
    let table = HostValue::Table(Table {
        row_count: 2,
        columns: vec![
            Column {
                name: "score".into(),
                data: ColumnData::F64 {
                    values: vec![12.5, 99.0],
                    valid: Some(vec![true, false]),
                },
            },
            Column {
                name: "ts".into(),
                data: ColumnData::I128 {
                    values: vec![1_000_000_000_000, 2_000_000_000_000],
                    valid: None,
                },
            },
            Column {
                name: "ok".into(),
                data: ColumnData::Bool {
                    values: vec![true, false],
                    valid: None,
                },
            },
            Column {
                name: "label".into(),
                data: ColumnData::Str {
                    values: vec!["alpha".into(), "beta".into()],
                    valid: None,
                },
            },
            Column {
                name: "empty".into(),
                data: ColumnData::Nulls,
            },
            Column {
                name: "extra".into(),
                data: ColumnData::Any(vec![HostValue::Int(-7), HostValue::Str("z".into())]),
            },
        ],
    });
    let mut f64_arr_bytes = Vec::with_capacity(16);
    f64_arr_bytes.extend_from_slice(&3.5_f64.to_le_bytes());
    f64_arr_bytes.extend_from_slice(&4.5_f64.to_le_bytes());

    let blob = vec![0x5a_u8; blob_bytes];

    let request = HostValue::Record(vec![
        (
            "input".into(),
            HostValue::Record(vec![
                ("nil".into(), HostValue::Null),
                ("flag_t".into(), HostValue::Bool(true)),
                ("flag_f".into(), HostValue::Bool(false)),
                ("num".into(), HostValue::Num(42.5)),
                ("int_neg".into(), HostValue::Int(-12345)),
                ("wide".into(), HostValue::Wide(u128::from(u64::MAX) + 10)),
                ("name".into(), HostValue::Str("probe-x".into())),
                (
                    "list".into(),
                    HostValue::List(vec![HostValue::Num(10.0), HostValue::Num(20.0)]),
                ),
                (
                    "f64s".into(),
                    HostValue::Array {
                        kind: ArrayKind::F64,
                        bytes: f64_arr_bytes,
                    },
                ),
                (
                    "blob".into(),
                    HostValue::Array {
                        kind: ArrayKind::U8,
                        bytes: blob,
                    },
                ),
                ("rows".into(), table),
                (
                    "status".into(),
                    HostValue::Enum {
                        name: Some("Ready".into()),
                        value: Box::new(HostValue::Int(7)),
                    },
                ),
                (
                    "kv".into(),
                    HostValue::Map(vec![(HostValue::Str("k1".into()), HostValue::Int(99))]),
                ),
            ]),
        ),
        (
            "context".into(),
            HostValue::Record(vec![
                ("previous".into(), HostValue::Null),
                ("paths".into(), HostValue::Record(vec![])),
                ("width".into(), HostValue::Num(512.0)),
                ("height".into(), HostValue::Num(320.0)),
                ("theme".into(), HostValue::Str("dark".into())),
                ("palette".into(), palette),
                ("zones".into(), HostValue::List(vec![])),
            ]),
        ),
        (
            "state".into(),
            HostValue::Record(vec![
                (
                    "controls".into(),
                    HostValue::Record(vec![
                        ("Cutoff".into(), HostValue::Num(75.0)),
                        ("Grid".into(), HostValue::Bool(true)),
                        ("Mode".into(), HostValue::Str("Log".into())),
                    ]),
                ),
                ("selected".into(), HostValue::Str("rows[0]".into())),
                ("hover".into(), HostValue::Str("rows[1]".into())),
            ]),
        ),
    ]);
    encode_value(&request)
}

#[allow(clippy::too_many_lines, clippy::float_cmp)]
fn assert_conformance_module(compiled: &crate::CompiledVisualModule, expected_prefix: &str) {
    assert_eq!(
        compiled.names(),
        &[
            format!("{expected_prefix}-full"),
            format!("{expected_prefix}-big"),
            format!("{expected_prefix}-err"),
            format!("{expected_prefix}-panic"),
        ]
    );

    // 1. Full shapes + styling + controls + input/context/theme/state decoding
    let req = conformance_request(16);
    let ans = compiled.draw(0, &req, Some(2)).expect("draw full");
    assert_eq!(
        ans.controls,
        vec![
            Control::Slider {
                name: "Cutoff".to_owned(),
                least: 0.0,
                most: 100.0,
                now: 75.0,
            },
            Control::Toggle {
                name: "Grid".to_owned(),
                now: true,
            },
            Control::Choice {
                name: "Mode".to_owned(),
                options: vec!["Linear".to_owned(), "Log".to_owned()],
                now: 1,
            },
        ]
    );
    let Payload::Drawing(d) = ans.payload else {
        panic!("expected drawing payload");
    };
    assert_eq!(d.width, 512.0);
    assert_eq!(d.height, 320.0);
    assert_eq!(d.caption.as_deref(), Some("dark:probe-x:Ready:99:alpha:1"));
    assert_eq!(
        d.time_axis,
        Some(TimeAxis {
            from_ns: 1_000_000_000_000,
            to_ns: 2_000_000_000_000,
        })
    );
    let bands = d.bands.as_ref().expect("derived dashboard bands");
    assert_eq!(bands.len(), 2);
    assert_eq!(bands[0].spans, vec![(0.0, 100.0, 0)]);
    assert_eq!(bands[1].spans, vec![(0.0, 100.0, 1)]);

    // Expected visible shapes (time rect & invisible rows[0] hit rect are consumed by host):
    // 0: visible Rect (rows[1]) with radius, fill, stroke, dash, opacity, tooltip
    // 1: Circle
    // 2: Dot (Circle r=4)
    // 3: Line
    // 4: Arrowhead Polygon (from line_arrow)
    // 5: Line (from line_arrow)
    // 6: Polyline
    // 7: Polygon
    // 8: Path (raw)
    // 9: Path (step builder)
    // 10: Text (mono, bold, center, baseline)
    // 11: Outer Group containing (inner Group with 1 Rect, + 1 Text)
    // 12: Image (2x2 RGBA smooth=true)
    assert_eq!(d.shapes.len(), 13, "shapes: {:#?}", d.shapes);

    // Rect
    assert_eq!(
        d.shapes[0].body,
        ShapeBody::Rect {
            x: 0.0,
            y: 20.0,
            width: 100.0,
            height: 20.0,
            radius: Some(4.0),
        }
    );
    assert_eq!(d.shapes[0].fill, Some(Color::Rgb(0x24, 0x63, 0xc4)));
    assert_eq!(d.shapes[0].stroke, Some(Color::Rgb(0x11, 0x22, 0x33)));
    assert_eq!(d.shapes[0].stroke_width, Some(2.0));
    assert_eq!(d.shapes[0].dash, vec![4.0, 2.0]);
    assert_eq!(d.shapes[0].opacity, Some(0.8));
    assert_eq!(d.shapes[0].title.as_deref(), Some("bar-tip"));

    // Circle & Dot
    assert_eq!(
        d.shapes[1].body,
        ShapeBody::Circle {
            x: 30.0,
            y: 40.0,
            r: 12.0,
        }
    );
    assert_eq!(d.shapes[1].fill, Some(Color::None));
    assert_eq!(
        d.shapes[2].body,
        ShapeBody::Circle {
            x: 60.0,
            y: 40.0,
            r: 4.0,
        }
    );
    assert_eq!(d.shapes[2].fill, Some(Color::Rgb(0xaa, 0x11, 0x22)));

    // Line + Arrow (Polygon + Line) + Polyline + Polygon
    assert!(matches!(d.shapes[3].body, ShapeBody::Line { .. }));
    assert!(matches!(d.shapes[4].body, ShapeBody::Polygon { ref points } if points.len() == 6));
    assert!(matches!(d.shapes[5].body, ShapeBody::Line { .. }));
    assert!(matches!(d.shapes[6].body, ShapeBody::Polyline { ref points } if points.len() == 6));
    assert!(matches!(d.shapes[7].body, ShapeBody::Polygon { ref points } if points.len() == 6));

    // Paths
    assert_eq!(
        d.shapes[8].body,
        ShapeBody::Path {
            d: "M0 0 L10 10 Z".to_owned(),
        }
    );
    assert!(
        matches!(d.shapes[9].body, ShapeBody::Path { ref d } if d.starts_with('M') && d.contains('A') && d.ends_with('Z'))
    );

    // Text
    assert_eq!(
        d.shapes[10].body,
        ShapeBody::Text {
            x: 12.0,
            y: 80.0,
            text: "v=75".to_owned(),
            size: Some(14.0),
            weight: Some(700),
            mono: true,
            anchor: Anchor::Middle,
            middle_baseline: false,
        }
    );

    // Nested Groups (proves deferred mark_count patching at multiple depths)
    let ShapeBody::Group {
        x: gx,
        y: gy,
        shapes: ref outer_children,
    } = d.shapes[11].body
    else {
        panic!("expected outer group at index 11");
    };
    assert_eq!((gx, gy), (10.0, 20.0));
    assert_eq!(outer_children.len(), 2);
    let ShapeBody::Group {
        x: ix,
        y: iy,
        shapes: ref inner_children,
    } = outer_children[0].body
    else {
        panic!("expected nested inner group");
    };
    assert_eq!((ix, iy), (5.0, 6.0));
    assert_eq!(inner_children.len(), 1);
    assert!(matches!(inner_children[0].body, ShapeBody::Rect { .. }));
    assert!(matches!(outer_children[1].body, ShapeBody::Text { .. }));

    // Image
    let ShapeBody::Image {
        columns,
        rows,
        smooth,
        ref pixels,
        ..
    } = d.shapes[12].body
    else {
        panic!("expected image at index 12");
    };
    assert_eq!((columns, rows, smooth), (2, 2, true));
    assert_eq!(
        pixels,
        &vec![
            255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 10, 20, 30, 128
        ]
    );

    // 2. >300 KiB input & >300 KiB output (dynamic Wasm linear memory growth!)
    let big_req = conformance_request(360_000);
    assert!(big_req.len() > 350_000);
    let big_ans = compiled.draw(1, &big_req, None).expect("draw >350 KiB");
    let Payload::Drawing(big_d) = big_ans.payload else {
        panic!("expected big drawing");
    };
    assert_eq!(big_d.caption.as_deref(), Some("blob=360000"));
    assert_eq!(big_d.shapes.len(), 1);
    let ShapeBody::Image {
        columns,
        rows,
        ref pixels,
        ..
    } = big_d.shapes[0].body
    else {
        panic!("expected big RGBA image");
    };
    assert_eq!((columns, rows), (300, 300));
    assert_eq!(pixels.len(), 360_000);
    assert!(pixels.iter().all(|&b| b == 0x5a));

    // 3. Error payload with controls preserved
    let err_ans = compiled.draw(2, &req, None).expect("draw error payload");
    assert_eq!(err_ans.controls.len(), 1);
    assert_eq!(
        err_ans.payload,
        Payload::Error("expected error with control".to_owned())
    );

    // 4. Trap + last_panic reporting
    let panic_err = compiled
        .draw(3, &req, None)
        .expect_err("panic visualizer should trap");
    let Error::Runtime(msg) = panic_err else {
        panic!("expected Error::Runtime, got {panic_err:?}");
    };
    assert!(
        msg.contains("intentional sdk panic"),
        "expected panic message from last_panic, got: {msg}"
    );
}

#[allow(clippy::too_many_lines)]
fn write_c_conformance_source(scratch: &std::path::Path) -> std::path::PathBuf {
    let c_src = scratch.join("conformance.c");
    std::fs::write(
        &c_src,
        r#"
#include "microscope_visualizer.h"

MICROSCOPE_VISUALIZERS("c-full", "c-big", "c-err", "c-panic")

static uint64_t draw_full(const mv_message *msg) {
    mv_drawing d = mv_drawing_new();
    double cutoff = mv_slider(&d, &msg->ctx, "Cutoff", 0.0, 100.0, 50.0);
    int grid = mv_toggle(&d, &msg->ctx, "Grid", 0);
    const char *modes[2] = { "Linear", "Log" };
    uint32_t mode = mv_choice(&d, &msg->ctx, "Mode", modes, 2);

    /* Validate decoding of every wire type + table + enum + map + context + state */
    int ft = 0, ff = 1;
    double num = 0.0, f0 = 0.0, f1 = 0.0, row0_score = 0.0;
    int64_t neg = 0, row0_extra = 0;
    mv_u128 wide = { 0, 0 };
    mv_i128 t0 = { 0, 0 }, t1 = { 0, 0 };
    mv_str_view name = { 0, 0 }, enum_name = { 0, 0 }, row0_label = { 0, 0 };
    int64_t map_v = 0;

    if (!mv_val_is_null(mv_val_member(msg->input, "nil"))) return mv_error("nil failed");
    if (!mv_val_as_bool(mv_val_get(msg->input, "flag_t"), &ft) || !ft) return mv_error("flag_t failed");
    if (!mv_val_as_bool(mv_val_get(msg->input, "flag_f"), &ff) || ff) return mv_error("flag_f failed");
    if (!mv_val_as_f64(mv_val_get(msg->input, "num"), &num) || num != 42.5) return mv_error("num failed");
    if (!mv_val_as_i64(mv_val_get(msg->input, "int_neg"), &neg) || neg != -12345) return mv_error("int_neg failed");
    if (!mv_val_as_u128(mv_val_get(msg->input, "wide"), &wide) || wide.hi != 1u || wide.lo != 9u) return mv_error("wide failed");
    if (!mv_val_as_str(mv_val_get(msg->input, "name"), &name)) return mv_error("name failed");

    mv_val f64s = mv_val_get(msg->input, "f64s");
    if (mv_val_len(f64s) != 2u || !mv_val_as_f64(mv_val_at(f64s, 0), &f0) || !mv_val_as_f64(mv_val_at(f64s, 1), &f1) || f0 + f1 != 8.0) {
        return mv_error("f64s array failed");
    }

    mv_val rows = mv_val_get(msg->input, "rows");
    if (mv_val_len(rows) != 2u) return mv_error("table len failed");
    mv_val r0 = mv_val_at(rows, 0);
    mv_val r1 = mv_val_at(rows, 1);
    if (!mv_val_as_f64(mv_val_get(r0, "score"), &row0_score) || row0_score != 12.5) return mv_error("r0.score failed");
    if (!mv_val_is_null(mv_val_member(r1, "score"))) return mv_error("r1.score validity failed");
    if (!mv_val_as_i128(mv_val_get(r0, "ts"), &t0) || !mv_val_as_i128(mv_val_get(r1, "ts"), &t1)) return mv_error("ts failed");
    if (!mv_val_as_str(mv_val_get(r0, "label"), &row0_label)) return mv_error("r0.label failed");
    if (!mv_val_as_i64(mv_val_get(r0, "extra"), &row0_extra) || row0_extra != -7) return mv_error("r0.extra failed");

    mv_val st = mv_val_get(msg->input, "status");
    int64_t st_v = 0;
    if (!mv_val_enum_name(st, &enum_name) || !mv_val_as_i64(mv_val_enum_value(st), &st_v) || st_v != 7) {
        return mv_error("enum failed");
    }

    mv_map_iter mit = mv_map_iter_init(mv_val_get(msg->input, "kv"));
    mv_val mk, mv_v;
    if (!mv_map_iter_next(&mit, &mk, &mv_v) || !mv_val_as_i64(mv_v, &map_v)) return mv_error("map failed");

    if (!mv_context_is_selected(&msg->ctx, "rows[0]") || !mv_context_is_hovered(&msg->ctx, "rows[1]")) {
        return mv_error("selection/hover failed");
    }
    if (!grid || mode != 1u) return mv_error("control state failed");

    mv_buf cap;
    mv_buf_init(&cap);
    mv_buf_cstr(&cap, msg->ctx.theme.dark ? "dark:" : "light:");
    mv_buf_write(&cap, name.ptr, name.len);
    mv_buf_u8(&cap, ':');
    mv_buf_write(&cap, enum_name.ptr, enum_name.len);
    mv_buf_u8(&cap, ':');
    mv_buf_fmt_i64(&cap, map_v);
    mv_buf_u8(&cap, ':');
    mv_buf_write(&cap, row0_label.ptr, row0_label.len);
    mv_buf_u8(&cap, ':');
    mv_buf_fmt_u64(&cap, mode);

    mv_begin_drawing_n(&d, msg->ctx.width, msg->ctx.height, (const char *)cap.data, cap.len);

    /* Time-axis rect + invisible hit rect (rows[0]) */
    mv_rect_time(&d, 0.0, 0.0, msg->ctx.width, msg->ctx.height, t0, t1);
    mv_rect(&d, 0.0, 0.0, 100.0, 20.0, 0.0, mv_look_with_shows(mv_look_default(), "rows[0]"));

    /* 0: Styled Rect (rows[1]) */
    double dash[2] = { 4.0, 2.0 };
    mv_look rl = mv_look_fill(msg->ctx.theme.accent);
    rl = mv_look_with_stroke(rl, msg->ctx.theme.ink, 2.0);
    rl = mv_look_with_dash(rl, dash, 2);
    rl = mv_look_with_opacity(rl, 0.8);
    rl = mv_look_with_tooltip(rl, "bar-tip");
    rl = mv_look_with_shows(rl, "rows[1]");
    mv_rect(&d, 0.0, 20.0, 100.0, 20.0, 4.0, rl);

    /* 1 & 2: Circle & Dot */
    mv_circle(&d, 30.0, 40.0, 12.0, mv_look_stroke(msg->ctx.theme.good, 1.5));
    mv_dot(&d, 60.0, 40.0, 8.0, mv_look_fill(mv_theme_series(&msg->ctx.theme, 0)));

    /* 3, 4+5, 6, 7: Line, LineArrow, Polyline, Polygon */
    mv_line(&d, 0.0, 0.0, 10.0, 10.0, mv_look_stroke(msg->ctx.theme.line, 1.0));
    mv_line_arrow(&d, 10.0, 10.0, 50.0, 10.0, mv_look_stroke(msg->ctx.theme.bad, 2.0));
    double pl[6] = { 0.0, 0.0, 10.0, 5.0, 20.0, 0.0 };
    mv_polyline(&d, pl, 3, mv_look_stroke(msg->ctx.theme.ink2, 1.0));
    double pg[6] = { 0.0, 0.0, 10.0, 0.0, 5.0, 10.0 };
    mv_polygon(&d, pg, 3, mv_look_fill_rgba(mv_rgba(1, 2, 3, 0.5)));

    /* 8 & 9: Raw Path + Step Path */
    mv_path_raw(&d, "M0 0 L10 10 Z", mv_look_stroke(msg->ctx.theme.changed, 1.0));
    mv_path_builder pb;
    mv_path_init(&pb);
    mv_path_move(&pb, 10.0, 10.0);
    mv_path_line(&pb, 20.0, 10.0);
    mv_path_curve(&pb, 25.0, 10.0, 25.0, 20.0, 20.0, 20.0);
    mv_path_arc(&pb, 15.0, 20.0, 1.57);
    mv_path_close(&pb);
    mv_path(&d, &pb, mv_look_stroke(msg->ctx.theme.accent, 1.0));

    /* 10: Text */
    mv_buf tbuf;
    mv_buf_init(&tbuf);
    mv_buf_cstr(&tbuf, "v=");
    mv_buf_fmt_f64(&tbuf, cutoff, 0);
    mv_text_opts to = mv_text_opts_default();
    to.size = 14.0;
    to.weight = 700;
    to.mono = 1;
    to.anchor = MV_ANCHOR_BASELINE_CENTER;
    mv_text_n(&d, 12.0, 80.0, (const char *)tbuf.data, tbuf.len, to, mv_look_fill(msg->ctx.theme.ink));

    /* 11: Nested Groups */
    mv_begin_group(&d, 10.0, 20.0, mv_look_default());
    mv_begin_group(&d, 5.0, 6.0, mv_look_default());
    mv_rect(&d, 0.0, 0.0, 8.0, 8.0, 0.0, mv_look_fill(msg->ctx.theme.good));
    mv_end_group(&d);
    mv_text(&d, 0.0, 0.0, "nested", mv_text_opts_default(), mv_look_fill(msg->ctx.theme.ink));
    mv_end_group(&d);

    /* 12: Image */
    uint8_t px[16] = { 255,0,0,255, 0,255,0,255, 0,0,255,255, 10,20,30,128 };
    mv_image(&d, 0.0, 0.0, 16.0, 16.0, 2, 2, 1, px, 16, mv_look_default());

    return mv_finish(&d);
}

static uint64_t draw_big(const mv_message *msg) {
    const uint8_t *blob = NULL;
    uint32_t blen = 0;
    if (!mv_val_as_bytes(mv_val_get(msg->input, "blob"), &blob, &blen, NULL) || blen != 360000u) {
        return mv_error("expected 360000-byte blob");
    }
    mv_buf cap;
    mv_buf_init(&cap);
    mv_buf_cstr(&cap, "blob=");
    mv_buf_fmt_u64(&cap, blen);
    mv_drawing d = mv_drawing_new();
    mv_begin_drawing_n(&d, 300.0, 300.0, (const char *)cap.data, cap.len);
    mv_image(&d, 0.0, 0.0, 300.0, 300.0, 300, 300, 0, blob, blen, mv_look_default());
    return mv_finish(&d);
}

__attribute__((export_name("draw")))
uint64_t draw(uint32_t which) {
    mv_message msg;
    mv_parse_message(&msg);
    if (which == 0) return draw_full(&msg);
    if (which == 1) return draw_big(&msg);
    if (which == 2) {
        mv_drawing d = mv_drawing_new();
        (void)mv_toggle(&d, &msg.ctx, "Debug", 1);
        return mv_finish_error(&d, "expected error with control");
    }
    if (which == 3) {
        mv_panic("intentional sdk panic from C");
    }
    return mv_error("unknown visualizer");
}
"#,
    )
    .unwrap();
    c_src
}

fn c_sdk_scratch_dir(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let scratch = std::env::temp_dir().join(format!(
        "microscope-visual-c-conf-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).unwrap();
    (repo_root, scratch)
}

#[test]
fn c_sdk_full_conformance_zig_cc() {
    let (repo_root, scratch) = c_sdk_scratch_dir("zigcc");
    let c_src = write_c_conformance_source(&scratch);

    let zig_wasm = scratch.join("conformance-zigcc.wasm");
    let st = std::process::Command::new("zig")
        .args([
            "cc",
            "--target=wasm32-freestanding",
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-Os",
            "-nostdlib",
            "-Wl,--no-entry",
            "-Wl,--export-dynamic",
            "-Wl,-z,stack-size=65536",
            &format!("-I{}", repo_root.join("sdk/c").display()),
            c_src.to_str().unwrap(),
            "-o",
            zig_wasm.to_str().unwrap(),
        ])
        .status()
        .expect("run zig cc");
    assert!(st.success(), "zig cc failed");

    let engine = crate::VisualEngine::new();
    let compiled = engine
        .compile(&std::fs::read(&zig_wasm).unwrap())
        .unwrap_or_else(|e| panic!("compile {}: {e}", zig_wasm.display()));
    assert_conformance_module(&compiled, "c");

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn c_sdk_full_conformance_clang() {
    let (repo_root, scratch) = c_sdk_scratch_dir("clang");
    let c_src = write_c_conformance_source(&scratch);

    let clang_obj = scratch.join("conformance-clang.o");
    let clang_wasm = scratch.join("conformance-clang.wasm");
    let st_c = std::process::Command::new("clang")
        .args([
            "--target=wasm32",
            "-ffreestanding",
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Os",
            "-c",
            &format!("-I{}", repo_root.join("sdk/c").display()),
            c_src.to_str().unwrap(),
            "-o",
            clang_obj.to_str().unwrap(),
        ])
        .status()
        .expect("run clang");
    assert!(st_c.success(), "clang -c failed");
    let st_ld = std::process::Command::new("wasm-ld")
        .args([
            "--no-entry",
            "--export-dynamic",
            "-z",
            "stack-size=65536",
            clang_obj.to_str().unwrap(),
            "-o",
            clang_wasm.to_str().unwrap(),
        ])
        .status()
        .expect("run wasm-ld");
    assert!(st_ld.success(), "wasm-ld failed");

    let engine = crate::VisualEngine::new();
    let compiled = engine
        .compile(&std::fs::read(&clang_wasm).unwrap())
        .unwrap_or_else(|e| panic!("compile {}: {e}", clang_wasm.display()));
    assert_conformance_module(&compiled, "c");

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
#[allow(clippy::too_many_lines)]
fn zig_sdk_full_conformance() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let scratch =
        std::env::temp_dir().join(format!("microscope-visual-zig-conf-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&scratch);
    std::fs::create_dir_all(&scratch).unwrap();

    let zig_src = scratch.join("conformance.zig");
    let zig_wasm = scratch.join("conformance-zig.wasm");
    std::fs::write(
        &zig_src,
        r#"
const std = @import("std");
const mv = @import("microscope_visualizer");

pub const panic = mv.panic;

comptime {
    _ = mv.reserve;
    _ = mv.last_panic;
    asm (mv.namesSection("zig-full\nzig-big\nzig-err\nzig-panic"));
}

fn drawFull(msg: *const mv.Message) u64 {
    var d = mv.Drawing.init();
    const cutoff = d.slider(&msg.ctx, "Cutoff", 0.0, 100.0, 50.0);
    const grid = d.toggle(&msg.ctx, "Grid", false);
    const modes = [_][]const u8{ "Linear", "Log" };
    const mode = d.choice(&msg.ctx, "Mode", &modes);

    if (!(msg.input.member("nil") orelse return mv.err("nil missing")).isNull()) return mv.err("nil");
    if ((msg.input.get("flag_t") orelse return mv.err("ft")).asBool() != true) return mv.err("ft val");
    if ((msg.input.get("flag_f") orelse return mv.err("ff")).asBool() != false) return mv.err("ff val");
    if ((msg.input.get("num") orelse return mv.err("num")).asF64() != 42.5) return mv.err("num val");
    if ((msg.input.get("int_neg") orelse return mv.err("neg")).asI64() != -12345) return mv.err("neg val");
    const wide = (msg.input.get("wide") orelse return mv.err("wide")).asU128() orelse return mv.err("wide u128");
    if (wide != (@as(u128, std.math.maxInt(u64)) + 10)) return mv.err("wide val");
    const name = (msg.input.get("name") orelse return mv.err("name")).asStr() orelse return mv.err("name str");

    const f64s = msg.input.get("f64s") orelse return mv.err("f64s");
    if (f64s.len() != 2) return mv.err("f64s len");
    const f0 = (f64s.at(0) orelse return mv.err("f0")).asF64() orelse return mv.err("f0 num");
    const f1 = (f64s.at(1) orelse return mv.err("f1")).asF64() orelse return mv.err("f1 num");
    if (f0 + f1 != 8.0) return mv.err("f64s sum");

    const rows = msg.input.get("rows") orelse return mv.err("rows");
    if (rows.len() != 2) return mv.err("rows len");
    const r0 = rows.at(0) orelse return mv.err("r0");
    const r1 = rows.at(1) orelse return mv.err("r1");
    if ((r0.get("score") orelse return mv.err("r0 score")).asF64() != 12.5) return mv.err("r0 score val");
    if (!(r1.member("score") orelse return mv.err("r1 score")).isNull()) return mv.err("r1 score valid");
    const t0 = (r0.get("ts") orelse return mv.err("t0")).asI128() orelse return mv.err("t0 i128");
    const t1 = (r1.get("ts") orelse return mv.err("t1")).asI128() orelse return mv.err("t1 i128");
    const row0_label = (r0.get("label") orelse return mv.err("label")).asStr() orelse return mv.err("label str");
    if ((r0.get("extra") orelse return mv.err("extra")).asI64() != -7) return mv.err("extra val");

    const st = msg.input.get("status") orelse return mv.err("status");
    const enum_name = st.enumName() orelse return mv.err("enum name");
    if ((st.enumValue() orelse return mv.err("enum val")).asI64() != 7) return mv.err("enum val 7");

    var mit = (msg.input.get("kv") orelse return mv.err("kv")).mapIter();
    const entry = mit.next() orelse return mv.err("kv entry");
    const map_v = entry.value.asI64() orelse return mv.err("kv val");

    if (!msg.ctx.isSelected("rows[0]") or !msg.ctx.isHovered("rows[1]")) return mv.err("sel/hover");
    if (!grid or mode != 1) return mv.err("controls");

    var cap_buf: [128]u8 = undefined;
    const cap = std.fmt.bufPrint(&cap_buf, "{s}:{s}:{s}:{d}:{s}:{d}", .{
        if (msg.ctx.theme.dark) "dark" else "light",
        name,
        enum_name,
        map_v,
        row0_label,
        mode,
    }) catch return mv.err("cap fmt");

    d.beginDrawing(msg.ctx.width, msg.ctx.height, cap);

    // Time-axis rect + invisible hit rect (rows[0])
    d.rectTime(0.0, 0.0, msg.ctx.width, msg.ctx.height, t0, t1);
    d.rect(0.0, 0.0, 100.0, 20.0, 0.0, .{ .meaning = .{ .shows = "rows[0]" } });

    // 0: Styled Rect (rows[1])
    const dash = [_]f64{ 4.0, 2.0 };
    d.rect(0.0, 20.0, 100.0, 20.0, 4.0, .{
        .fill = msg.ctx.theme.accent,
        .stroke = .{ .color = msg.ctx.theme.ink, .width = 2.0, .dashes = &dash },
        .opacity = 0.8,
        .tooltip = "bar-tip",
        .meaning = .{ .shows = "rows[1]" },
    });

    // 1 & 2: Circle & Dot
    d.circle(30.0, 40.0, 12.0, mv.Look.fromStroke(msg.ctx.theme.good, 1.5));
    d.dot(60.0, 40.0, 8.0, mv.Look.fromFill(msg.ctx.theme.series(0)));

    // 3, 4+5, 6, 7: Line, LineArrow, Polyline, Polygon
    d.line(0.0, 0.0, 10.0, 10.0, mv.Look.fromStroke(msg.ctx.theme.line, 1.0));
    d.lineArrow(10.0, 10.0, 50.0, 10.0, mv.Look.fromStroke(msg.ctx.theme.bad, 2.0));
    const pl = [_][2]f64{ .{ 0.0, 0.0 }, .{ 10.0, 5.0 }, .{ 20.0, 0.0 } };
    d.polyline(&pl, mv.Look.fromStroke(msg.ctx.theme.ink2, 1.0));
    const pg = [_][2]f64{ .{ 0.0, 0.0 }, .{ 10.0, 0.0 }, .{ 5.0, 10.0 } };
    d.polygon(&pg, mv.Look.fromRgba(mv.rgba(1, 2, 3, 0.5)));

    // 8 & 9: Raw Path + Step Path
    d.pathRaw("M0 0 L10 10 Z", mv.Look.fromStroke(msg.ctx.theme.changed, 1.0));
    var pb = mv.PathBuilder.init();
    pb.move(10.0, 10.0);
    pb.line(20.0, 10.0);
    pb.curve(25.0, 10.0, 25.0, 20.0, 20.0, 20.0);
    pb.arc(15.0, 20.0, 1.57);
    pb.close();
    d.path(&pb, mv.Look.fromStroke(msg.ctx.theme.accent, 1.0));

    // 10: Text
    var tbuf: [32]u8 = undefined;
    const tstr = std.fmt.bufPrint(&tbuf, "v={d:.0}", .{cutoff}) catch "v=?";
    d.text(12.0, 80.0, tstr, .{
        .size = 14.0,
        .weight = 700,
        .mono = true,
        .anchor = .baseline_center,
    }, mv.Look.fromFill(msg.ctx.theme.ink));

    // 11: Nested Groups
    d.beginGroup(10.0, 20.0, .{});
    d.beginGroup(5.0, 6.0, .{});
    d.rect(0.0, 0.0, 8.0, 8.0, 0.0, mv.Look.fromFill(msg.ctx.theme.good));
    d.endGroup();
    d.text(0.0, 0.0, "nested", .{}, mv.Look.fromFill(msg.ctx.theme.ink));
    d.endGroup();

    // 12: Image
    const px = [_]u8{ 255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 10, 20, 30, 128 };
    d.image(0.0, 0.0, 16.0, 16.0, 2, 2, true, &px, .{});

    return d.finish();
}

fn drawBig(msg: *const mv.Message) u64 {
    const blob = (msg.input.get("blob") orelse return mv.err("blob")).asBytes() orelse return mv.err("blob bytes");
    if (blob.len != 360_000) return mv.err("blob len");
    var cap_buf: [64]u8 = undefined;
    const cap = std.fmt.bufPrint(&cap_buf, "blob={d}", .{blob.len}) catch "blob";
    var d = mv.Drawing.init();
    d.beginDrawing(300.0, 300.0, cap);
    d.image(0.0, 0.0, 300.0, 300.0, 300, 300, false, blob, .{});
    return d.finish();
}

export fn draw(which: u32) u64 {
    const msg = mv.Message.parse();
    return switch (which) {
        0 => drawFull(&msg),
        1 => drawBig(&msg),
        2 => blk: {
            var d = mv.Drawing.init();
            _ = d.toggle(&msg.ctx, "Debug", true);
            break :blk d.finishError("expected error with control");
        },
        3 => @panic("intentional sdk panic from Zig"),
        else => mv.err("unknown visualizer"),
    };
}
"#,
    )
    .unwrap();

    let status = std::process::Command::new("zig")
        .args([
            "build-exe",
            "-target",
            "wasm32-freestanding",
            "-O",
            "ReleaseSmall",
            "-fno-entry",
            "-rdynamic",
            "--stack",
            "65536",
            "--dep",
            "microscope_visualizer",
            &format!("-Mroot={}", zig_src.display()),
            &format!(
                "-Mmicroscope_visualizer={}",
                repo_root
                    .join("sdk/zig/microscope_visualizer.zig")
                    .display()
            ),
            &format!("-femit-bin={}", zig_wasm.display()),
        ])
        .status()
        .expect("run zig build-exe");
    assert!(status.success(), "zig build-exe failed");

    let engine = crate::VisualEngine::new();
    let compiled = engine
        .compile(&std::fs::read(&zig_wasm).unwrap())
        .expect("compile Zig wasm");
    assert_conformance_module(&compiled, "zig");

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn builtins_wasm_compiles_and_draws_under_wasmi() {
    let wasm = crate::BUILT_IN_VISUALIZERS_WASM;
    let engine = crate::VisualEngine::new();
    let compiled = engine
        .compile(wasm)
        .expect("compile built-in visualizers.wasm");
    assert_eq!(
        compiled.names(),
        &[
            "bar-chart",
            "bitmap",
            "bits",
            "box-plot",
            "donut-chart",
            "flame-graph",
            "heatmap",
            "histogram",
            "line-plot",
            "scatter-plot",
            "series",
            "latency-budget",
            "events",
            "profile",
            "summary",
        ]
    );
    let palette = HostValue::Record(vec![
        ("ink".into(), HostValue::Str("#1b2230".into())),
        ("ink2".into(), HostValue::Str("#3f4756".into())),
        ("ink3".into(), HostValue::Str("#565e6d".into())),
        ("paper".into(), HostValue::Str("#f6f7f9".into())),
        ("surface".into(), HostValue::Str("#ffffff".into())),
        ("line".into(), HostValue::Str("#d8dce3".into())),
        ("accent".into(), HostValue::Str("#2463c4".into())),
        ("changed".into(), HostValue::Str("#a85b00".into())),
        ("good".into(), HostValue::Str("#1f7a4d".into())),
        ("bad".into(), HostValue::Str("#c0322b".into())),
        (
            "series".into(),
            HostValue::List(vec![HostValue::Str("#2463c4".into()); 8]),
        ),
        (
            "heat".into(),
            HostValue::List(vec![HostValue::Str("#2463c4".into()); 7]),
        ),
    ]);
    let request = HostValue::Record(vec![
        (
            "input".into(),
            HostValue::Record(vec![(
                "values".into(),
                HostValue::List(vec![
                    HostValue::Num(10.0),
                    HostValue::Num(40.0),
                    HostValue::Num(25.0),
                ]),
            )]),
        ),
        (
            "context".into(),
            HostValue::Record(vec![
                ("previous".into(), HostValue::Null),
                ("paths".into(), HostValue::Record(vec![])),
                ("width".into(), HostValue::Num(480.0)),
                ("height".into(), HostValue::Num(240.0)),
                ("theme".into(), HostValue::Str("light".into())),
                ("palette".into(), palette),
                ("zones".into(), HostValue::List(vec![])),
            ]),
        ),
        (
            "state".into(),
            HostValue::Record(vec![
                ("controls".into(), HostValue::Record(vec![])),
                ("selected".into(), HostValue::Null),
            ]),
        ),
    ]);
    let encoded = encode_value(&request);
    for name in ["bar-chart", "histogram", "line-plot", "donut-chart"] {
        let which = compiled.index_of(name).expect("index");
        let Payload::Drawing(d) = compiled.draw(which, &encoded, None).expect("draw").payload
        else {
            panic!("expected drawing from {name}");
        };
        assert!(!d.shapes.is_empty(), "{name} drew empty shapes");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn decode_answer_never_panics_on_arbitrary_bytes(
        bytes in prop::collection::vec(any::<u8>(), 0..512),
        rows in prop::option::of(0_usize..1000),
    ) {
        let _ = decode_answer(&bytes, rows);
    }

    #[test]
    fn visualizer_names_never_panics_on_arbitrary_bytes(
        bytes in prop::collection::vec(any::<u8>(), 0..512),
    ) {
        let _ = visualizer_names(&bytes);
    }
}
