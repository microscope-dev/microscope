use proptest::prelude::*;

use crate::{
    Anchor, ArrayKind, Color, Control, Drawing, Error, HostValue, Payload, ShapeBody, TimeAxis,
    decode_answer, decode_value, encode_value, is_path_data, is_select_path, is_visualizer_name,
    visualizer_names,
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
fn c_sdk_compiles_and_runs_under_wasmi() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let scratch = std::env::temp_dir().join(format!("microscope-visual-c-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();

    let c_src = scratch.join("demo.c");
    let c_wasm = scratch.join("demo-c.wasm");
    std::fs::write(
        &c_src,
        r#"
#include "microscope_visualizer.h"

MICROSCOPE_VISUALIZERS("c-demo")

__attribute__((export_name("draw")))
uint64_t draw(uint32_t which) {
    mv_writer w;
    if (which != 0) return mv_error(&w, "unknown visualizer");
    mv_begin_drawing(&w, 240.0, 80.0, "from C", 2);
    mv_rect(&w, 10.0, 10.0, 100.0, 40.0, 4.0, mv_rgb(0x24, 0x63, 0xc4), "bar", "rows[0]");
    mv_text(&w, 16.0, 30.0, "hello c", 12.0, mv_rgb(0xff, 0xff, 0xff));
    return mv_finish(&w);
}
"#,
    )
    .unwrap();
    let status = std::process::Command::new("zig")
        .args([
            "cc",
            "--target=wasm32-freestanding",
            "-Os",
            "-nostdlib",
            "-Wl,--no-entry",
            "-Wl,--export-dynamic",
            "-Wl,-z,stack-size=65536",
            &format!("-I{}", repo_root.join("sdk/c").display()),
            c_src.to_str().unwrap(),
            "-o",
            c_wasm.to_str().unwrap(),
        ])
        .status()
        .expect("run zig cc");
    assert!(status.success(), "zig cc failed");

    let engine = crate::VisualEngine::new();
    let compiled = engine
        .compile(&std::fs::read(&c_wasm).unwrap())
        .expect("compile C wasm");
    assert_eq!(compiled.names(), &["c-demo".to_owned()]);
    let Payload::Drawing(d) = compiled.draw(0, &[], Some(1)).expect("draw C").payload else {
        panic!("expected drawing from C");
    };
    assert_eq!(d.caption.as_deref(), Some("from C"));
    assert_eq!(d.shapes.len(), 2);
    assert_eq!(d.bands.as_ref().map(Vec::len), Some(1));
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn zig_sdk_compiles_and_runs_under_wasmi() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let scratch =
        std::env::temp_dir().join(format!("microscope-visual-zig-{}", std::process::id()));
    std::fs::create_dir_all(&scratch).unwrap();

    let zig_src = scratch.join("demo.zig");
    let zig_wasm = scratch.join("demo-zig.wasm");
    std::fs::write(
        &zig_src,
        r#"
const mv = @import("microscope_visualizer");
pub const reserve = mv.reserve;

comptime {
    asm (mv.namesSection("zig-demo"));
}

export fn draw(which: u32) u64 {
    var w = mv.Writer.init();
    if (which != 0) return w.err("unknown visualizer");
    w.beginDrawing(240.0, 80.0, "from Zig", 2);
    w.rect(10.0, 10.0, 100.0, 40.0, 4.0, mv.rgb(0x1f, 0x7a, 0x4d), "bar", "rows[0]");
    w.text(16.0, 30.0, "hello zig", 12.0, mv.rgb(0xff, 0xff, 0xff));
    return w.finish();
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
    assert_eq!(compiled.names(), &["zig-demo".to_owned()]);
    let Payload::Drawing(d) = compiled.draw(0, &[], Some(1)).expect("draw Zig").payload else {
        panic!("expected drawing from Zig");
    };
    assert_eq!(d.caption.as_deref(), Some("from Zig"));
    assert_eq!(d.shapes.len(), 2);
    assert_eq!(d.bands.as_ref().map(Vec::len), Some(1));
    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
fn builtins_wasm_compiles_and_draws_under_wasmi() {
    let wasm = include_bytes!("../../../views/visualizers.wasm");
    let engine = crate::VisualEngine::new();
    let compiled = engine
        .compile(wasm)
        .expect("compile views/visualizers.wasm");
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
