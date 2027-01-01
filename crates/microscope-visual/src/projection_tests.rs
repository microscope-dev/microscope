//! Tests for profile/table projections, decimation, `ResolvedScene`, SVG
//! rendering, and 51-case golden parity against `views/visualizers-wasm`.

use std::collections::BTreeMap;

use proptest::prelude::*;
use serde::Deserialize;

use crate::{
    Anchor, Color, ColumnSpec, DataResult, Drawing, FitProblem, HostValue, Palette, ProfileFrame,
    ProfileMark, ProfileTree, Projection, ResolvedBody, RowsData, Shape, ShapeBody, decimate,
    encode_value, fit, project, resolve_scene, tree_slice,
};

#[cfg(not(target_arch = "wasm32"))]
use crate::{BUILT_IN_VISUALIZERS_WASM, DEFAULT_FUEL, VisualEngine, render_drawing_svg};

#[cfg(not(target_arch = "wasm32"))]
fn sha256_hex(bytes: &[u8]) -> String {
    let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, bytes);
    let mut out = String::with_capacity(64);
    for b in digest.as_ref() {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

#[cfg(not(target_arch = "wasm32"))]
fn json_to_host(value: &serde_json::Value) -> HostValue {
    match value {
        serde_json::Value::Null => HostValue::Null,
        serde_json::Value::Bool(b) => HostValue::Bool(*b),
        serde_json::Value::Number(n) => HostValue::Num(n.as_f64().unwrap_or(0.0)),
        serde_json::Value::String(s) => HostValue::Str(s.clone()),
        serde_json::Value::Array(items) => {
            HostValue::List(items.iter().map(json_to_host).collect())
        }
        serde_json::Value::Object(map) => HostValue::Record(
            map.iter()
                .map(|(k, v)| (k.clone(), json_to_host(v)))
                .collect(),
        ),
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Deserialize)]
struct ProfileCase {
    input: String,
    mark: String,
    width: f64,
    height: f64,
    offset_px: f64,
    focus_index: Option<usize>,
    visible: usize,
    answer_sha256: String,
}

#[cfg(not(target_arch = "wasm32"))]
#[derive(Deserialize)]
struct ProfileFixture {
    context: serde_json::Value,
    state: serde_json::Value,
    trees: BTreeMap<String, ProfileTree>,
    cases: Vec<ProfileCase>,
}

#[cfg(not(target_arch = "wasm32"))]
fn build_dense_tree() -> ProfileTree {
    // 8,191-node binary heap in left-first preorder: root = heap index 1,
    // children 2i and 2i+1 for i < 4096, self = 1000 at leaves, inclusive = 1000 * 2^(12 - depth).
    let mut frames = Vec::with_capacity(8_191);
    let mut stack: Vec<(usize, Option<usize>, usize)> = vec![(1, None, 0)];
    while let Some((heap_idx, parent, depth)) = stack.pop() {
        let pos = frames.len();
        let is_leaf = heap_idx >= 4_096;
        let self_weight = if is_leaf { 1_000.0 } else { 0.0 };
        let inclusive = 1_000.0 * f64::from(1_u32 << (12 - depth));
        frames.push(ProfileFrame {
            key: pos.to_string(),
            name: format!("node_{heap_idx}"),
            parent,
            depth,
            self_weight,
            inclusive,
            baseline: None,
        });
        if !is_leaf {
            stack.push((2 * heap_idx + 1, Some(pos), depth + 1));
            stack.push((2 * heap_idx, Some(pos), depth + 1));
        }
    }
    ProfileTree {
        frames,
        unit: "nanoseconds".to_owned(),
        from_ns: None,
        to_ns: None,
        resolution: None,
        truncated: false,
        functions: None,
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[test]
fn profile_cases_51_golden_sha256_parity() {
    let raw = include_str!("../fixtures/profile-cases.json");
    let fixture: ProfileFixture = serde_json::from_str(raw).expect("parse profile-cases.json");
    assert_eq!(fixture.cases.len(), 51, "expected 51 golden profile cases");

    let dense = build_dense_tree();
    let engine = VisualEngine::new();
    let compiled = engine
        .compile(BUILT_IN_VISUALIZERS_WASM)
        .expect("compile built-in visualizers");
    let profile_idx = compiled.index_of("profile").expect("profile export");

    for (idx, case) in fixture.cases.iter().enumerate() {
        let tree = if case.input == "dense" {
            &dense
        } else {
            fixture
                .trees
                .get(&case.input)
                .unwrap_or_else(|| panic!("missing tree `{}`", case.input))
        };
        let mark = Projection::parse(&case.mark).expect("valid mark");
        let focus = case.focus_index.map(|fi| tree.frames[fi].key.as_str());
        let projected = project(
            mark,
            &BTreeMap::new(),
            &DataResult::Tree(tree.clone()),
            case.width,
            case.offset_px,
            case.height,
            focus,
            &BTreeMap::new(),
        )
        .unwrap_or_else(|e| panic!("case {idx} ({} {}): {e}", case.input, case.mark));

        assert_eq!(
            projected.row_count, case.visible,
            "case {idx} ({} {}) visible row mismatch",
            case.input, case.mark
        );

        let mut ctx = fixture.context.clone();
        ctx["width"] = serde_json::json!(case.width);
        ctx["height"] = serde_json::json!(case.height);
        let request = HostValue::Record(vec![
            ("input".to_owned(), projected.input),
            ("context".to_owned(), json_to_host(&ctx)),
            ("state".to_owned(), json_to_host(&fixture.state)),
        ]);
        let encoded = encode_value(&request);
        let reply = compiled
            .draw_raw(profile_idx, &encoded, DEFAULT_FUEL)
            .unwrap_or_else(|e| panic!("case {idx} draw_raw failed: {e}"));
        let got = sha256_hex(&reply);
        assert_eq!(
            got, case.answer_sha256,
            "case {idx} ({} {} {}x{} @{} focus={:?}) answer SHA-256 mismatch",
            case.input, case.mark, case.width, case.height, case.offset_px, case.focus_index
        );
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "compact table covering all Fit error paths"
)]
#[test]
fn projection_fit_and_error_table() {
    struct Case {
        name: &'static str,
        mark: Projection,
        fields: BTreeMap<String, String>,
        cols: Vec<ColumnSpec>,
        expected: Vec<(&'static str, Option<usize>, Option<FitProblem>)>,
    }

    let col = |name: &str, ty: &str, unit: Option<&str>| ColumnSpec {
        name: name.to_owned(),
        col_type: ty.to_owned(),
        unit: unit.map(str::to_owned),
    };
    let map = |pairs: &[(&str, &str)]| -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    };

    let cases = vec![
        Case {
            name: "line happy path via aliases",
            mark: Projection::Line,
            fields: map(&[]),
            cols: vec![
                col("ts_ns", "timestamp", None),
                col("cpu", "f64", Some("ms")),
            ],
            expected: vec![("time", Some(0), None), ("value", Some(1), None)],
        },
        Case {
            name: "line missing value",
            mark: Projection::Line,
            fields: map(&[]),
            cols: vec![col("ts", "timestamp", None)],
            expected: vec![
                ("time", Some(0), None),
                ("value", None, Some(FitProblem::Missing)),
            ],
        },
        Case {
            name: "stat ambiguous numeric",
            mark: Projection::Stat,
            fields: map(&[]),
            cols: vec![col("a", "f64", None), col("b", "u64", None)],
            expected: vec![("value", None, Some(FitProblem::Ambiguous))],
        },
        Case {
            name: "stat explicit non-numeric fails",
            mark: Projection::Stat,
            fields: map(&[("value", "label")]),
            cols: vec![col("label", "string", None)],
            expected: vec![("value", Some(0), Some(FitProblem::Numeric))],
        },
        Case {
            name: "line non-timestamp time fails",
            mark: Projection::Line,
            fields: map(&[("time", "note")]),
            cols: vec![col("note", "string", None), col("v", "f64", None)],
            expected: vec![
                ("time", Some(0), Some(FitProblem::Timestamp)),
                ("value", Some(1), None),
            ],
        },
        Case {
            name: "latency requires ms unit",
            mark: Projection::Latency,
            fields: map(&[]),
            cols: vec![
                col("ts", "timestamp", None),
                col("dur_ns", "duration", None),
            ],
            expected: vec![
                ("time", Some(0), None),
                ("value", Some(1), Some(FitProblem::Ms)),
            ],
        },
        Case {
            name: "latency accepts ms suffix",
            mark: Projection::Latency,
            fields: map(&[]),
            cols: vec![col("ts", "timestamp", None), col("p99_ms", "f64", None)],
            expected: vec![("time", Some(0), None), ("value", Some(1), None)],
        },
        Case {
            name: "logs optional roles omitted cleanly",
            mark: Projection::Logs,
            fields: map(&[]),
            cols: vec![
                col("ts", "timestamp", None),
                col("severity", "string", None),
                col("body", "string", None),
            ],
            expected: vec![
                ("time", Some(0), None),
                ("severity", Some(1), None),
                ("message", Some(2), None),
                ("service", None, None),
                ("trace", None, None),
            ],
        },
        Case {
            name: "heatmap binds bucket and count aliases",
            mark: Projection::Heatmap,
            fields: map(&[]),
            cols: vec![
                col("start_ns", "timestamp", None),
                col("le", "f64", None),
                col("n", "u64", None),
            ],
            expected: vec![
                ("time", Some(0), None),
                ("bucket", Some(1), None),
                ("count", Some(2), None),
            ],
        },
        Case {
            name: "table binds empty role list",
            mark: Projection::Table,
            fields: map(&[]),
            cols: vec![col("anything", "string", None)],
            expected: vec![],
        },
        Case {
            name: "bars binds time and value",
            mark: Projection::Bars,
            fields: map(&[]),
            cols: vec![col("t", "timestamp", None), col("n", "u64", None)],
            expected: vec![("time", Some(0), None), ("value", Some(1), None)],
        },
        Case {
            name: "ranked binds string label and numeric value",
            mark: Projection::Ranked,
            fields: map(&[]),
            cols: vec![col("service", "string", None), col("errors", "i64", None)],
            expected: vec![("label", Some(0), None), ("value", Some(1), None)],
        },
        Case {
            name: "breakdown binds string label and numeric value",
            mark: Projection::Breakdown,
            fields: map(&[]),
            cols: vec![col("route", "string", None), col("hits", "double", None)],
            expected: vec![("label", Some(0), None), ("value", Some(1), None)],
        },
        Case {
            name: "histogram binds bucket and count",
            mark: Projection::Histogram,
            fields: map(&[]),
            cols: vec![col("bound", "f64", None), col("n", "integer", None)],
            expected: vec![("bucket", Some(0), None), ("count", Some(1), None)],
        },
        Case {
            name: "traces binds time trace duration",
            mark: Projection::Traces,
            fields: map(&[]),
            cols: vec![
                col("ts", "timestamp", None),
                col("trace_id", "string", None),
                col("duration_ns", "duration", None),
            ],
            expected: vec![
                ("time", Some(0), None),
                ("trace", Some(1), None),
                ("duration", Some(2), None),
                ("service", None, None),
                ("label", None, None),
            ],
        },
        Case {
            name: "timeline binds time duration label",
            mark: Projection::Timeline,
            fields: map(&[]),
            cols: vec![
                col("start_ns", "timestamp", None),
                col("duration_ns", "duration", None),
                col("thread", "string", None),
            ],
            expected: vec![
                ("time", Some(0), None),
                ("duration", Some(1), None),
                ("label", Some(2), None),
                ("service", None, None),
                ("status", None, None),
            ],
        },
        Case {
            name: "profile marks have no SQL role specs",
            mark: Projection::Flame,
            fields: map(&[]),
            cols: vec![col("x", "f64", None)],
            expected: vec![],
        },
        Case {
            name: "waterfall binds optional span/parent/trace",
            mark: Projection::Waterfall,
            fields: map(&[]),
            cols: vec![
                col("start_ns", "timestamp", None),
                col("duration_ns", "duration", None),
                col("name", "string", None),
                col("span_id", "string", None),
                col("parent_span_id", "string", None),
                col("trace_id", "string", None),
            ],
            expected: vec![
                ("time", Some(0), None),
                ("duration", Some(1), None),
                ("label", Some(2), None),
                ("span", Some(3), None),
                ("parent", Some(4), None),
                ("trace", Some(5), None),
                ("service", None, None),
                ("status", None, None),
            ],
        },
    ];

    for case in cases {
        let got = fit(case.mark, &case.fields, &case.cols);
        let summary: Vec<_> = got
            .iter()
            .map(|r| (r.role.as_str(), r.column, r.problem))
            .collect();
        assert_eq!(summary, case.expected, "fit table case `{}`", case.name);
    }

    // Frame cap (> 48,000 visible frames) returns an explicit error.
    let mut frames = Vec::with_capacity(48_002);
    for i in 0..48_002 {
        frames.push(ProfileFrame {
            key: i.to_string(),
            name: "f".to_owned(),
            parent: None,
            depth: 0,
            self_weight: 1.0,
            inclusive: 1.0,
            baseline: None,
        });
    }
    let big = ProfileTree {
        frames,
        unit: "ns".to_owned(),
        from_ns: None,
        to_ns: None,
        resolution: None,
        truncated: false,
        functions: None,
    };
    let err = tree_slice(ProfileMark::Flame, &big, 100_000.0, 0.0, 22.0, None)
        .expect_err("must reject > 48,000 visible frames");
    assert!(err.to_string().contains("Too many visible frames"), "{err}");
}

#[cfg(not(target_arch = "wasm32"))]
#[expect(
    clippy::too_many_lines,
    reason = "table covering scene inheritance and SVG PNG output"
)]
#[test]
fn resolved_scene_and_svg_inheritance_and_large_image_table() {
    let palette = Palette::light();
    let ink = palette.ink_color();
    let large_pixels = vec![0x80_u8; 65 * 65 * 4]; // 4,225 pixels (> 4,096)

    let drawing = Drawing {
        width: 200.0,
        height: 100.0,
        caption: Some("test & <svg>".to_owned()),
        time_axis: None,
        bands: None,
        shapes: vec![
            Shape {
                body: ShapeBody::Text {
                    x: 10.0,
                    y: 20.0,
                    text: "hello".to_owned(),
                    size: None,
                    weight: None,
                    mono: false,
                    anchor: Anchor::Start,
                    middle_baseline: false,
                },
                fill: None,
                stroke: None,
                stroke_width: None,
                opacity: None,
                dash: vec![],
                title: None,
                select: None,
            },
            Shape {
                body: ShapeBody::Line {
                    x1: 0.0,
                    y1: 0.0,
                    x2: 50.0,
                    y2: 50.0,
                },
                fill: None,
                stroke: None,
                stroke_width: None,
                opacity: None,
                dash: vec![],
                title: None,
                select: None,
            },
            Shape {
                body: ShapeBody::Group {
                    x: 15.0,
                    y: 25.0,
                    shapes: vec![Shape {
                        body: ShapeBody::Rect {
                            x: 5.0,
                            y: 5.0,
                            width: 10.0,
                            height: 10.0,
                            radius: None,
                        },
                        fill: None,
                        stroke: None,
                        stroke_width: None,
                        opacity: Some(0.5),
                        dash: vec![],
                        title: None,
                        select: None,
                    }],
                },
                fill: Some(Color::Rgb(1, 2, 3)),
                stroke: None,
                stroke_width: None,
                opacity: Some(0.5),
                dash: vec![],
                title: Some("inherited".to_owned()),
                select: Some("a.b".to_owned()),
            },
            Shape {
                body: ShapeBody::Image {
                    x: 0.0,
                    y: 0.0,
                    width: 65.0,
                    height: 65.0,
                    columns: 65,
                    rows: 65,
                    smooth: false,
                    pixels: large_pixels,
                },
                fill: None,
                stroke: None,
                stroke_width: None,
                opacity: None,
                dash: vec![],
                title: None,
                select: None,
            },
        ],
    };

    let scene = resolve_scene(&drawing, &palette).expect("resolve scene");
    assert_eq!(scene.shapes.len(), 4);
    assert_eq!(scene.shapes[0].fill, ink, "text inherits palette ink");
    assert_eq!(scene.shapes[1].fill, Color::None, "line forces fill=none");
    assert_eq!(
        scene.shapes[1].stroke,
        Some(ink),
        "line defaults stroke to ink"
    );
    assert_eq!(
        scene.shapes[2].fill,
        Color::Rgb(1, 2, 3),
        "group child inherits fill"
    );
    assert!((scene.shapes[2].opacity - 0.25).abs() < 1e-9);
    assert_eq!(scene.shapes[2].select.as_deref(), Some("a.b"));
    match scene.shapes[2].body {
        ResolvedBody::Rect { x, y, .. } => {
            assert!((x - 20.0).abs() < 1e-9 && (y - 30.0).abs() < 1e-9);
        }
        ref other => panic!("expected translated rect, got {other:?}"),
    }

    let svg = render_drawing_svg(&drawing, &palette).expect("render svg");
    assert!(
        svg.contains(&format!("fill=\"{}\"", ink.to_css())),
        "text must render with palette ink, not fill=none: {svg}"
    );
    assert!(
        svg.contains("href=\"data:image/png;base64,"),
        "large image (>4096 px) must embed base64 PNG instead of gray placeholder"
    );
    assert!(svg.contains("image-rendering:pixelated"));
    // Regression: huge SVG arc radii must not overflow rx^2*ry^2 to NaN/Inf,
    // and nested translucent groups must preserve a single composited Layer.
    let mut budget = crate::MAX_PATH_SEGMENTS;
    let huge_arc = crate::parse_svg_path("M 0 0 A 1e80 1e80 0 0 1 10 0", 0.0, 0.0, &mut budget)
        .expect("huge arc radii must succeed");
    assert!(!huge_arc.is_empty());
    for cmd in huge_arc {
        match cmd {
            crate::PathCmd::CubicTo(c1x, c1y, c2x, c2y, ex, ey) => {
                assert!(
                    [c1x, c1y, c2x, c2y, ex, ey].iter().all(|v| v.is_finite()),
                    "cubic must stay finite"
                );
            }
            crate::PathCmd::MoveTo(px, py) | crate::PathCmd::LineTo(px, py) => {
                assert!(px.is_finite() && py.is_finite());
            }
            crate::PathCmd::QuadTo(qx, qy, ex, ey) => {
                assert!([qx, qy, ex, ey].iter().all(|v| v.is_finite()));
            }
            crate::PathCmd::Close => {}
        }
    }

    let nested_group = Drawing {
        width: 100.0,
        height: 100.0,
        caption: None,
        time_axis: None,
        bands: None,
        shapes: vec![Shape {
            body: ShapeBody::Group {
                x: 0.0,
                y: 0.0,
                shapes: vec![Shape {
                    body: ShapeBody::Group {
                        x: 5.0,
                        y: 5.0,
                        shapes: vec![
                            Shape {
                                body: ShapeBody::Rect {
                                    x: 0.0,
                                    y: 0.0,
                                    width: 10.0,
                                    height: 10.0,
                                    radius: None,
                                },
                                fill: None,
                                stroke: None,
                                stroke_width: None,
                                opacity: None,
                                dash: vec![],
                                title: None,
                                select: None,
                            },
                            Shape {
                                body: ShapeBody::Rect {
                                    x: 5.0,
                                    y: 5.0,
                                    width: 10.0,
                                    height: 10.0,
                                    radius: None,
                                },
                                fill: None,
                                stroke: None,
                                stroke_width: None,
                                opacity: None,
                                dash: vec![],
                                title: None,
                                select: None,
                            },
                        ],
                    },
                    fill: None,
                    stroke: None,
                    stroke_width: None,
                    opacity: None,
                    dash: vec![],
                    title: None,
                    select: None,
                }],
            },
            fill: None,
            stroke: None,
            stroke_width: None,
            opacity: Some(0.5),
            dash: vec![],
            title: None,
            select: None,
        }],
    };
    let nested_scene = resolve_scene(&nested_group, &palette).expect("nested translucent group");
    assert!(matches!(
        nested_scene.shapes.as_slice(),
        [crate::ResolvedShape {
            body: ResolvedBody::Layer { shapes, .. },
            ..
        }] if shapes.len() == 2
    ));

    // Regression: custom rows_to_columnar handles numeric type aliases & string-encoded ints,
    // and waterfall Null parent with empty span_id is a root rather than a self-cycle.
    let (custom_tbl, _) = crate::rows_to_columnar(&RowsData {
        columns: vec![
            ColumnSpec {
                name: "cnt".to_owned(),
                col_type: "u64".to_owned(),
                unit: None,
            },
            ColumnSpec {
                name: "ms".to_owned(),
                col_type: "f64".to_owned(),
                unit: None,
            },
        ],
        rows: vec![vec![
            serde_json::json!("9007199254740992"),
            serde_json::json!(1.5),
        ]],
        from_ns: None,
        to_ns: None,
        resolution: None,
        truncated: false,
    });
    match &custom_tbl.columns[0].data {
        crate::ColumnData::F64 { values, valid } => {
            assert!(valid.is_none(), "string-encoded u64 must not become null");
            assert!((values[0] - 9_007_199_254_740_992.0).abs() < 1.0);
        }
        other => panic!("expected F64 column for u64 alias, got {other:?}"),
    }

    let empty_span_waterfall = project(
        Projection::Waterfall,
        &BTreeMap::new(),
        &DataResult::Rows(RowsData {
            columns: vec![
                ColumnSpec {
                    name: "ts".to_owned(),
                    col_type: "timestamp".to_owned(),
                    unit: Some("ns".to_owned()),
                },
                ColumnSpec {
                    name: "duration_ns".to_owned(),
                    col_type: "duration".to_owned(),
                    unit: Some("ns".to_owned()),
                },
                ColumnSpec {
                    name: "name".to_owned(),
                    col_type: "string".to_owned(),
                    unit: None,
                },
                ColumnSpec {
                    name: "span_id".to_owned(),
                    col_type: "string".to_owned(),
                    unit: None,
                },
                ColumnSpec {
                    name: "parent_id".to_owned(),
                    col_type: "string".to_owned(),
                    unit: None,
                },
                ColumnSpec {
                    name: "trace_id".to_owned(),
                    col_type: "string".to_owned(),
                    unit: None,
                },
            ],
            rows: vec![vec![
                serde_json::json!(1_700_000_000_000_000_001_u64),
                serde_json::json!(5),
                serde_json::json!("root"),
                serde_json::json!(""),
                serde_json::Value::Null,
                serde_json::json!(""),
            ]],
            from_ns: None,
            to_ns: None,
            resolution: None,
            truncated: false,
        }),
        400.0,
        0.0,
        200.0,
        None,
        &BTreeMap::new(),
    )
    .expect("null parent with empty span_id must be treated as root, not self-cycle");
    assert_eq!(empty_span_waterfall.indices, vec![0]);

    // Regression: duplicate span IDs are rejected; JSON integer epochs > 2^53 preserve exact deltas.
    let dup_err = project(
        Projection::Waterfall,
        &BTreeMap::new(),
        &DataResult::Rows(RowsData {
            columns: vec![
                ColumnSpec {
                    name: "ts".to_owned(),
                    col_type: "timestamp".to_owned(),
                    unit: Some("ns".to_owned()),
                },
                ColumnSpec {
                    name: "duration_ns".to_owned(),
                    col_type: "duration".to_owned(),
                    unit: Some("ns".to_owned()),
                },
                ColumnSpec {
                    name: "name".to_owned(),
                    col_type: "string".to_owned(),
                    unit: None,
                },
                ColumnSpec {
                    name: "span_id".to_owned(),
                    col_type: "string".to_owned(),
                    unit: None,
                },
                ColumnSpec {
                    name: "parent_id".to_owned(),
                    col_type: "string".to_owned(),
                    unit: None,
                },
                ColumnSpec {
                    name: "trace_id".to_owned(),
                    col_type: "string".to_owned(),
                    unit: None,
                },
            ],
            rows: vec![
                vec![
                    serde_json::json!(1_700_000_000_000_000_000_u64),
                    serde_json::json!(5),
                    serde_json::json!("a"),
                    serde_json::json!("s1"),
                    serde_json::Value::Null,
                    serde_json::json!("t1"),
                ],
                vec![
                    serde_json::json!(1_700_000_000_000_000_003_u64),
                    serde_json::json!(2),
                    serde_json::json!("b"),
                    serde_json::json!("s1"),
                    serde_json::Value::Null,
                    serde_json::json!("t1"),
                ],
            ],
            from_ns: None,
            to_ns: None,
            resolution: None,
            truncated: false,
        }),
        400.0,
        0.0,
        200.0,
        None,
        &BTreeMap::new(),
    )
    .expect_err("duplicate span IDs must error");
    assert!(dup_err.to_string().contains("duplicate span IDs"));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn tree_slice_preserves_root_totals_across_zoom_and_diff(
        leaf_weights in prop::collection::vec((0.0_f64..1e6, 0.0_f64..1e6), 1..16),
        width in 100.0_f64..2000.0,
        focus_pick in 0_usize..16,
    ) {
        let mut frames = Vec::new();
        let total_curr: f64 = leaf_weights.iter().map(|(c, _)| *c).sum();
        let total_base: f64 = leaf_weights.iter().map(|(_, b)| *b).sum();
        frames.push(ProfileFrame {
            key: "0".to_owned(),
            name: "root".to_owned(),
            parent: None,
            depth: 0,
            self_weight: 0.0,
            inclusive: total_curr,
            baseline: Some(total_base),
        });
        for (idx, &(curr, base)) in leaf_weights.iter().enumerate() {
            frames.push(ProfileFrame {
                key: format!("0[{}]", idx + 1),
                name: format!("fn_{}", idx % 4),
                parent: Some(0),
                depth: 1,
                self_weight: curr * 0.5,
                inclusive: curr,
                baseline: Some(base),
            });
            let parent_pos = frames.len() - 1;
            // Recursive depth-2 child sharing the same function key suffix.
            frames.push(ProfileFrame {
                key: format!("0[{}][{}]", idx + 1, idx + 1),
                name: format!("fn_{}", idx % 4),
                parent: Some(parent_pos),
                depth: 2,
                self_weight: curr * 0.5,
                inclusive: curr * 0.5,
                baseline: Some(base * 0.5),
            });
        }
        let tree = ProfileTree {
            frames,
            unit: "ns".to_owned(),
            from_ns: None,
            to_ns: None,
            resolution: None,
            truncated: false,
            functions: None,
        };
        let root_slice = tree_slice(ProfileMark::Differential, &tree, width, 0.0, 200.0, None)
            .expect("root diff slice");
        let focus_idx = 1 + (focus_pick % leaf_weights.len()) * 2;
        let focus_key = tree.frames[focus_idx].key.as_str();
        let zoomed = tree_slice(
            ProfileMark::Differential,
            &tree,
            width,
            0.0,
            200.0,
            Some(focus_key),
        )
        .expect("zoomed diff slice");
        // Full-capture root totals must stay invariant across zoom.
        prop_assert!((root_slice.profile.current - zoomed.profile.current).abs() < 1e-6);
        prop_assert_eq!(root_slice.profile.baseline, zoomed.profile.baseline);
        // Functions/Comparison recursion rollup never double-counts recursive inclusive cost.
        let funcs = tree_slice(ProfileMark::Comparison, &tree, width, 0.0, 200.0, None)
            .expect("comparison slice");
        prop_assert!((funcs.profile.current - root_slice.profile.current).abs() < 1e-6);
    }

    #[test]
    fn i128_epoch_above_2_53_preserves_exact_nanosecond_deltas(
        base_ns in 1_700_000_000_000_000_000_i128..1_900_000_000_000_000_000_i128,
        deltas in prop::collection::vec(1_i128..1_000_000, 2..12),
        as_json_int in any::<bool>(),
    ) {
        let mut t = base_ns;
        let mut rows = Vec::with_capacity(deltas.len());
        let mut expected_offsets = Vec::with_capacity(deltas.len());
        let mut acc = 0_i128;
        for (i, d) in deltas.iter().enumerate() {
            if i > 0 {
                t += *d;
                acc += *d;
            }
            let ts_val = if as_json_int {
                serde_json::json!(i64::try_from(t).unwrap_or(0))
            } else {
                serde_json::Value::String(t.to_string())
            };
            rows.push(vec![
                ts_val,
                serde_json::json!(f64::from(u32::try_from(i).unwrap_or(0)) + 1.0),
            ]);
            expected_offsets.push(f64::from(i32::try_from(acc).unwrap_or(0)));
        }
        let data = RowsData {
            columns: vec![
                ColumnSpec { name: "ts".to_owned(), col_type: "timestamp".to_owned(), unit: None },
                ColumnSpec { name: "v".to_owned(), col_type: "f64".to_owned(), unit: None },
            ],
            rows,
            from_ns: None,
            to_ns: None,
            resolution: None,
            truncated: false,
        };
        let sliced = project(
            Projection::Bars,
            &BTreeMap::new(),
            &DataResult::Rows(data),
            600.0,
            0.0,
            200.0,
            None,
            &BTreeMap::new(),
        )
        .expect("project bars with >2^53 epoch");
        let HostValue::Record(ref members) = sliced.input else {
            prop_assert!(false, "expected record");
            unreachable!();
        };
        let table = members
            .iter()
            .find_map(|(k, v)| match (k.as_str(), v) {
                ("rows", HostValue::Table(t)) => Some(t),
                _ => None,
            })
            .expect("columnar rows table");
        let x_col = table
            .columns
            .iter()
            .find(|c| c.name == "x")
            .expect("x column");
        let crate::ColumnData::F64 { values, .. } = &x_col.data else {
            prop_assert!(false, "expected f64 x column");
            unreachable!();
        };
        prop_assert_eq!(values, &expected_offsets);
    }

    #[test]
    fn decimate_preserves_spikes_and_gaps(
        ys in prop::collection::vec(prop::option::of(-1000.0_f64..1000.0), 10..200),
        cols in 4.0_f64..40.0,
    ) {
        let xs: Vec<f64> = (0..ys.len())
            .map(|i| f64::from(u32::try_from(i).unwrap_or(0)))
            .collect();
        let vals: Vec<f64> = ys.iter().map(|v| v.unwrap_or(f64::NAN)).collect();
        let dec = decimate(
            &xs,
            &vals,
            0.0,
            f64::from(u32::try_from(ys.len() - 1).unwrap_or(0)),
            cols,
        );
        let finite_in: Vec<f64> = vals.iter().copied().filter(|v| !v.is_nan()).collect();
        if !finite_in.is_empty() {
            let min_in = finite_in.iter().copied().fold(f64::INFINITY, f64::min);
            let max_in = finite_in.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let min_out = dec.ys.iter().copied().filter(|v| !v.is_nan()).fold(f64::INFINITY, f64::min);
            let max_out = dec.ys.iter().copied().filter(|v| !v.is_nan()).fold(f64::NEG_INFINITY, f64::max);
            prop_assert_eq!(min_in.to_bits(), min_out.to_bits());
            prop_assert_eq!(max_in.to_bits(), max_out.to_bits());
        }
        let had_gap = vals.iter().any(|v| v.is_nan());
        let has_gap = dec.ys.iter().any(|v| v.is_nan());
        prop_assert_eq!(had_gap, has_gap);
    }

    #[test]
    fn waterfall_rejects_cycles_and_marks_orphans(
        has_cycle in any::<bool>(),
        orphan_parent in any::<bool>(),
    ) {
        let rows = if has_cycle {
            vec![
                vec![serde_json::json!("100"), serde_json::json!(10), serde_json::json!("a"), serde_json::json!("s1"), serde_json::json!("s2"), serde_json::json!("t1")],
                vec![serde_json::json!("105"), serde_json::json!(5), serde_json::json!("b"), serde_json::json!("s2"), serde_json::json!("s1"), serde_json::json!("t1")],
            ]
        } else {
            let parent = if orphan_parent { "deadbeef" } else { "00000000" };
            vec![
                vec![serde_json::json!("100"), serde_json::json!(10), serde_json::json!("a"), serde_json::json!("s1"), serde_json::json!(parent), serde_json::json!("t1")],
                vec![serde_json::json!("102"), serde_json::json!(4), serde_json::json!("b"), serde_json::json!("s2"), serde_json::json!("s1"), serde_json::json!("t1")],
            ]
        };
        let data = RowsData {
            columns: vec![
                ColumnSpec { name: "ts".to_owned(), col_type: "timestamp".to_owned(), unit: Some("ns".to_owned()) },
                ColumnSpec { name: "duration_ns".to_owned(), col_type: "duration".to_owned(), unit: Some("ns".to_owned()) },
                ColumnSpec { name: "name".to_owned(), col_type: "string".to_owned(), unit: None },
                ColumnSpec { name: "span_id".to_owned(), col_type: "string".to_owned(), unit: None },
                ColumnSpec { name: "parent_id".to_owned(), col_type: "string".to_owned(), unit: None },
                ColumnSpec { name: "trace_id".to_owned(), col_type: "string".to_owned(), unit: None },
            ],
            rows,
            from_ns: None,
            to_ns: None,
            resolution: None,
            truncated: false,
        };
        let res = project(
            Projection::Waterfall,
            &BTreeMap::new(),
            &DataResult::Rows(data),
            600.0,
            0.0,
            200.0,
            None,
            &BTreeMap::new(),
        );
        if has_cycle {
            prop_assert!(res.is_err());
        } else {
            let ok = res.expect("valid waterfall");
            prop_assert_eq!(ok.indices, vec![0, 1]);
            let HostValue::Record(members) = ok.input else {
                prop_assert!(false);
                unreachable!();
            };
            let table = members.iter().find_map(|(k, v)| match (k.as_str(), v) {
                ("rows", HostValue::Table(t)) => Some(t),
                _ => None,
            }).expect("rows table");
            let orphan_col = table.columns.iter().find(|c| c.name == "orphan").expect("orphan col");
            match &orphan_col.data {
                crate::ColumnData::Bool { values, .. } => {
                    prop_assert_eq!(values[0], orphan_parent);
                }
                _ => prop_assert!(false, "expected bool orphan col"),
            }
        }
    }

    #[test]
    fn counter_resets_and_explicit_exponential_histograms_proptest(
        raw_values in prop::collection::vec((0_i128..50, 0.0_f64..1000.0, any::<bool>(), 0_i128..3), 1..32),
        explicit_counts in prop::collection::vec(0_u64..100, 6..=6),
        exp_scale in -2_i8..=4_i8,
        exp_pos in prop::collection::vec(0_u64..50, 1..8),
        exp_zero in 0_u64..20,
    ) {
        let base_ts: i128 = 1_700_000_000_000_000_000;
        let samples: Vec<crate::project::CounterSample> = raw_values
            .iter()
            .map(|&(dt, value, is_delta, epoch_id)| crate::project::CounterSample {
                ts_ns: base_ts + dt * 1_000_000,
                start_ts_ns: Some(base_ts + epoch_id * 10_000_000_000),
                value,
                is_delta,
            })
            .collect();
        let norm = crate::project::normalize_counter_series(&samples);
        prop_assert_eq!(norm.len(), samples.len());
        for (_, delta) in &norm {
            prop_assert!(delta.is_finite() && *delta >= 0.0, "negative/non-finite delta {delta}");
        }
        for pair in norm.windows(2) {
            prop_assert!(pair[0].0 <= pair[1].0, "timestamps must be non-decreasing");
        }

        // Explicit histogram projection preserves total count.
        let bounds = [50.0, 100.0, 250.0, 500.0, 1000.0];
        let buckets = crate::project::explicit_histogram_buckets(&bounds, &explicit_counts, "ms");
        let total_explicit: u64 = buckets.iter().map(|b| b.count).sum();
        prop_assert_eq!(total_explicit, explicit_counts.iter().sum::<u64>());
        prop_assert_eq!(&buckets[3].label, "(250, 500] ms");
        let iv = crate::TimeIntervalNs::new(base_ts, base_ts + 1_000_000_000).expect("interval");
        let rows = crate::project::histogram_buckets_to_rows(&buckets, "ms", Some(iv));
        let proj = project(
            Projection::Histogram,
            &BTreeMap::new(),
            &DataResult::Rows(rows),
            600.0,
            0.0,
            200.0,
            None,
            &BTreeMap::new(),
        )
        .expect("histogram projection");
        prop_assert_eq!(proj.row_count, buckets.len());

        // Exponential histogram projection preserves total non-zero count and finite bounds.
        let exp_buckets = crate::project::exponential_histogram_buckets(
            exp_scale, exp_zero, 0, &exp_pos, 0, &[], "ms",
        );
        let expected_exp_total = exp_zero + exp_pos.iter().sum::<u64>();
        let got_exp_total: u64 = exp_buckets.iter().map(|b| b.count).sum();
        prop_assert_eq!(got_exp_total, expected_exp_total);
        for b in &exp_buckets {
            prop_assert!(b.lower.is_finite() && b.upper.is_finite() && b.lower <= b.upper);
        }
    }

    #[test]
    fn tied_logs_multiline_c0_esc_sanitized_and_half_open_i128_filter(
        base_ns in 1_700_000_000_000_000_000_i128..1_800_000_000_000_000_000_i128,
        payloads in prop::collection::vec("[a-zA-Z0-9\n\r\t\x00\x07\x1b]{1,24}", 2..12),
    ) {
        let end_ns = base_ns + 1_000_000_000;
        let interval = crate::TimeIntervalNs::new(base_ns, end_ns).expect("half-open");
        let mut rows = Vec::new();
        // Out-of-range low (T - 1)
        rows.push(vec![
            serde_json::Value::String((base_ns - 1).to_string()),
            serde_json::json!("INFO"),
            serde_json::json!("before-start"),
            serde_json::json!("checkout"),
            serde_json::json!(""),
        ]);
        // Tied in-range logs at exact `base_ns` with C0/ESC/multiline payloads
        for (i, raw) in payloads.iter().enumerate() {
            let body = format!("\x1b[31m{raw}\x1b_Ga=T;\x1b\\\nline{i}\r\x07");
            rows.push(vec![
                serde_json::Value::String(base_ns.to_string()),
                serde_json::json!("ERROR"),
                serde_json::Value::String(body),
                serde_json::json!("checkout"),
                serde_json::json!(""),
            ]);
        }
        // Exclusive-end (T + 10^9) must be excluded!
        rows.push(vec![
            serde_json::Value::String(end_ns.to_string()),
            serde_json::json!("INFO"),
            serde_json::json!("at-exclusive-end"),
            serde_json::json!("checkout"),
            serde_json::json!(""),
        ]);
        let data = RowsData {
            columns: vec![
                ColumnSpec { name: "ts".to_owned(), col_type: "timestamp".to_owned(), unit: Some("ns".to_owned()) },
                ColumnSpec { name: "severity".to_owned(), col_type: "string".to_owned(), unit: None },
                ColumnSpec { name: "body".to_owned(), col_type: "string".to_owned(), unit: None },
                ColumnSpec { name: "service".to_owned(), col_type: "string".to_owned(), unit: None },
                ColumnSpec { name: "trace_id".to_owned(), col_type: "string".to_owned(), unit: None },
            ],
            rows,
            from_ns: None,
            to_ns: None,
            resolution: None,
            truncated: false,
        };
        let filtered = crate::project::filter_rows_by_interval(&data, 0, interval);
        prop_assert_eq!(filtered.rows.len(), payloads.len());
        let proj = project(
            Projection::Logs,
            &BTreeMap::new(),
            &DataResult::Rows(filtered),
            600.0,
            0.0,
            400.0,
            None,
            &BTreeMap::new(),
        )
        .expect("project sanitized tied logs");
        prop_assert_eq!(proj.row_count, payloads.len());
        let HostValue::Record(members) = proj.input else {
            prop_assert!(false);
            unreachable!();
        };
        let table = members.iter().find_map(|(k, v)| match (k.as_str(), v) {
            ("rows", HostValue::Table(t)) => Some(t),
            _ => None,
        }).expect("rows table");
        let msg_col = table.columns.iter().find(|c| c.name == "message").expect("message col");
        if let crate::ColumnData::Str { values, .. } = &msg_col.data {
            for (i, msg) in values.iter().enumerate() {
                prop_assert!(!msg.contains('\x1b'), "ESC leaked in log {i}: {msg:?}");
                prop_assert!(!msg.contains('\n') && !msg.contains('\r'), "newline leaked in log {i}: {msg:?}");
                prop_assert!(
                    msg.chars().all(|c| (c as u32) >= 0x20 && (c as u32) != 0x7f),
                    "C0/DEL leaked in log {i}: {msg:?}"
                );
                prop_assert!(msg.contains(&format!("line{i}")), "order broken at {i}: {msg:?}");
            }
        }
    }

    #[test]
    fn waterfall_arbitrary_span_dags_never_loop_on_root_attached_cycles(
        parent_map in prop::collection::vec(0_usize..8, 2..7),
    ) {
        let n = parent_map.len();
        let mut rows = Vec::with_capacity(n);
        for (i, &p) in parent_map.iter().enumerate() {
            let parent = if i == 0 {
                serde_json::Value::Null
            } else if p >= n {
                serde_json::json!("missing-parent")
            } else {
                serde_json::json!(format!("s{p}"))
            };
            rows.push(vec![
                serde_json::Value::String((1_700_000_000_000_000_000_i128 + i as i128 * 1000).to_string()),
                serde_json::json!(500),
                serde_json::json!(format!("span_{i}")),
                serde_json::json!(format!("s{i}")),
                parent,
                serde_json::json!("4bf92f3577b34da6a3ce929d0e0e4736"),
            ]);
        }
        let data = RowsData {
            columns: vec![
                ColumnSpec { name: "ts".to_owned(), col_type: "timestamp".to_owned(), unit: Some("ns".to_owned()) },
                ColumnSpec { name: "duration_ns".to_owned(), col_type: "duration".to_owned(), unit: Some("ns".to_owned()) },
                ColumnSpec { name: "name".to_owned(), col_type: "string".to_owned(), unit: None },
                ColumnSpec { name: "span_id".to_owned(), col_type: "string".to_owned(), unit: None },
                ColumnSpec { name: "parent_id".to_owned(), col_type: "string".to_owned(), unit: None },
                ColumnSpec { name: "trace_id".to_owned(), col_type: "string".to_owned(), unit: None },
            ],
            rows,
            from_ns: None,
            to_ns: None,
            resolution: None,
            truncated: false,
        };
        // Must terminate cleanly (either Ok with all n rows or Err for cyclic parents), never hang.
        match project(
            Projection::Waterfall,
            &BTreeMap::new(),
            &DataResult::Rows(data),
            600.0,
            0.0,
            400.0,
            None,
            &BTreeMap::new(),
        ) {
            Ok(ok) => prop_assert_eq!(ok.indices.len(), n),
            Err(e) => prop_assert!(e.to_string().contains("cyclic"), "unexpected error: {e}"),
        }
    }
}

#[test]
fn pack_histogram_overflow_negative_bounds_counter_clamp_and_mixed_i128_time() {
    // 1. Overflow (+inf) bucket gets a strictly distinct finite coordinate > last finite bound.
    let buckets = crate::project::explicit_histogram_buckets(
        &[50.0, 100.0, 250.0],
        &[1, 2, 3, 4, 99, 100], // extra trailing counts beyond bounds.len()+1 must be capped!
        "ms",
    );
    assert_eq!(buckets.len(), 4, "must cap counts to bounds.len() + 1");
    let rows = crate::project::histogram_buckets_to_rows(&buckets, "ms", None);
    let coords: Vec<f64> = rows
        .rows
        .iter()
        .map(|r| r[0].as_f64().expect("finite bucket coord"))
        .collect();
    assert_eq!(coords[0..3], [50.0, 100.0, 250.0]);
    assert!(
        coords[3] > 250.0 && coords[3].is_finite(),
        "+inf overflow bucket must sit strictly above last finite bound, got {}",
        coords[3]
    );

    // 2. Negative first explicit bound uses -inf lower so lower <= upper holds.
    let neg_buckets =
        crate::project::explicit_histogram_buckets(&[-10.0, 0.0, 10.0], &[5, 2, 1, 0], "");
    assert!(neg_buckets[0].lower.is_infinite() && neg_buckets[0].lower.is_sign_negative());
    assert_eq!(neg_buckets[0].upper.to_bits(), (-10.0_f64).to_bits());
    assert_eq!(neg_buckets[0].label, "(-inf, -10]");

    // 3. Negative cumulative counter sample clamps prev_val to 0.0 so next delta is never inflated.
    let norm = crate::project::normalize_counter_series(&[
        crate::project::CounterSample {
            ts_ns: 1_000,
            start_ts_ns: Some(0),
            value: -50.0,
            is_delta: false,
        },
        crate::project::CounterSample {
            ts_ns: 2_000,
            start_ts_ns: Some(0),
            value: 10.0,
            is_delta: false,
        },
    ]);
    assert_eq!(norm, vec![(1_000, 0.0), (2_000, 10.0)]);

    // 4. Mixed JSON string and integer timestamps > 2^53 preserve exact 1ns deltas in host_time_difference.
    let base: i128 = 1_700_000_000_000_000_000;
    let mixed = RowsData {
        columns: vec![
            ColumnSpec {
                name: "ts".to_owned(),
                col_type: "timestamp".to_owned(),
                unit: Some("ns".to_owned()),
            },
            ColumnSpec {
                name: "v".to_owned(),
                col_type: "f64".to_owned(),
                unit: None,
            },
        ],
        rows: vec![
            vec![
                serde_json::Value::String(base.to_string()),
                serde_json::json!(1.0),
            ],
            vec![
                serde_json::json!(i64::try_from(base + 1).expect("fits i64")),
                serde_json::json!(2.0),
            ],
        ],
        from_ns: None,
        to_ns: None,
        resolution: None,
        truncated: false,
    };
    let proj = project(
        Projection::Bars,
        &BTreeMap::new(),
        &DataResult::Rows(mixed),
        400.0,
        0.0,
        200.0,
        None,
        &BTreeMap::new(),
    )
    .expect("mixed i128 string/int bars");
    let HostValue::Record(members) = proj.input else {
        panic!("expected record");
    };
    let tbl = members
        .iter()
        .find_map(|(k, v)| match (k.as_str(), v) {
            ("rows", HostValue::Table(t)) => Some(t),
            _ => None,
        })
        .expect("rows table");
    let x_col = tbl.columns.iter().find(|c| c.name == "x").expect("x col");
    match &x_col.data {
        crate::ColumnData::F64 { values, .. } => assert_eq!(values, &[0.0, 1.0]),
        other => panic!("expected F64 x col, got {other:?}"),
    }
}
