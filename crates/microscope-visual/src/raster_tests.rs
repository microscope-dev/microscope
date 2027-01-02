use proptest::prelude::*;
use skrifa::{GlyphId, MetadataProvider};

use crate::{
    Anchor, ArrayKind, BUILT_IN_VISUALIZERS_WASM, Band, Color, Drawing, DrillDownAction, Error,
    FaceId, HitKind, HostValue, MAX_PATH_SEGMENTS, Palette, Payload, RasterOptions, RasterSession,
    Selection, SelectionValue, Shape, ShapeBody, ThemeMode, TimeIntervalNs, VisualEngine,
    apply_path_offset, encode_rgba_png, encode_rgba_zlib, encode_value, gpos_pair_kern_fu,
    gpos_pair_kern_px, hit_at, join_expression_path, navigate_band_vertical, parse_row_index,
    parse_svg_path, rasterize_drawing, rasterize_scene, render_scene_svg, resolve_glyph,
    resolve_scene, shape_text, strip_path_offset, truncate_to_width,
};

fn context_input(width: f64, mode: ThemeMode, palette: &Palette, value: HostValue) -> HostValue {
    let context = HostValue::Record(vec![
        ("previous".to_owned(), HostValue::Null),
        ("paths".to_owned(), HostValue::Record(Vec::new())),
        ("width".to_owned(), HostValue::Num(width)),
        ("height".to_owned(), HostValue::Num(220.0)),
        ("theme".to_owned(), HostValue::Str(mode.as_str().to_owned())),
        ("palette".to_owned(), palette.to_host_value()),
        ("zones".to_owned(), HostValue::List(Vec::new())),
        ("path_offsets".to_owned(), HostValue::Record(Vec::new())),
    ]);
    let state = HostValue::Record(vec![
        ("controls".to_owned(), HostValue::Record(Vec::new())),
        ("selected".to_owned(), HostValue::Null),
    ]);
    HostValue::Record(vec![
        ("input".to_owned(), value),
        ("context".to_owned(), context),
        ("state".to_owned(), state),
    ])
}

fn panel_input(projection: &str, rows: HostValue, extra: Vec<(String, HostValue)>) -> HostValue {
    let mut members = vec![
        ("rows".to_owned(), rows),
        (
            "units".to_owned(),
            HostValue::Record(vec![("value".to_owned(), HostValue::Str("ms".to_owned()))]),
        ),
        ("top".to_owned(), HostValue::Num(0.0)),
        ("step".to_owned(), HostValue::Num(24.0)),
        ("rowCount".to_owned(), HostValue::Num(4.0)),
        ("height".to_owned(), HostValue::Num(220.0)),
        (
            "projection".to_owned(),
            HostValue::Str(projection.to_owned()),
        ),
        ("range".to_owned(), HostValue::Record(Vec::new())),
    ];
    if !extra.iter().any(|(k, _)| k == "options") {
        members.push(("options".to_owned(), HostValue::Record(Vec::new())));
    }
    members.extend(extra);
    HostValue::Record(members)
}

#[expect(
    clippy::too_many_lines,
    reason = "sample inputs for all 15 built-in visualizers"
)]
fn sample_inputs_for_all_15_builtins() -> Vec<(&'static str, HostValue)> {
    let nums = HostValue::List(vec![
        HostValue::Num(10.0),
        HostValue::Num(42.0),
        HostValue::Num(17.5),
        HostValue::Num(88.0),
        HostValue::Num(5.0),
        HostValue::Num(63.0),
    ]);
    let heatmap_rows = HostValue::List(
        (0..8)
            .map(|r| {
                HostValue::List(
                    (0..24)
                        .map(|c| {
                            if r == 3 && c == 8 {
                                HostValue::Num(f64::NAN)
                            } else {
                                let v =
                                    (900.0 * ((f64::from(c) / 3.5) + f64::from(r)).sin()).round();
                                HostValue::Num(v)
                            }
                        })
                        .collect(),
                )
            })
            .collect(),
    );
    let series_rows = HostValue::List(vec![
        HostValue::Record(vec![
            ("x".to_owned(), HostValue::Num(0.0)),
            ("value".to_owned(), HostValue::Num(12.0)),
            (
                "time".to_owned(),
                HostValue::Str("1700000000000000000".to_owned()),
            ),
        ]),
        HostValue::Record(vec![
            ("x".to_owned(), HostValue::Num(60_000.0)),
            ("value".to_owned(), HostValue::Num(245.0)),
            (
                "time".to_owned(),
                HostValue::Str("1700000060000000000".to_owned()),
            ),
        ]),
        HostValue::Record(vec![
            ("x".to_owned(), HostValue::Num(120_000.0)),
            ("value".to_owned(), HostValue::Num(80.0)),
            (
                "time".to_owned(),
                HostValue::Str("1700000120000000000".to_owned()),
            ),
        ]),
    ]);
    let event_rows = HostValue::List(vec![
        HostValue::Record(vec![
            ("x".to_owned(), HostValue::Num(0.0)),
            ("duration".to_owned(), HostValue::Num(400.0)),
            (
                "name".to_owned(),
                HostValue::Str("POST /checkout".to_owned()),
            ),
            ("service".to_owned(), HostValue::Str("checkout".to_owned())),
            ("depth".to_owned(), HostValue::Num(0.0)),
            ("orphan".to_owned(), HostValue::Bool(false)),
            ("status".to_owned(), HostValue::Str("ok".to_owned())),
            (
                "time".to_owned(),
                HostValue::Str("1700000000000000000".to_owned()),
            ),
        ]),
        HostValue::Record(vec![
            ("x".to_owned(), HostValue::Num(20.0)),
            ("duration".to_owned(), HostValue::Num(200.0)),
            ("name".to_owned(), HostValue::Str("charge".to_owned())),
            ("service".to_owned(), HostValue::Str("checkout".to_owned())),
            ("depth".to_owned(), HostValue::Num(1.0)),
            ("orphan".to_owned(), HostValue::Bool(false)),
            ("status".to_owned(), HostValue::Str("error".to_owned())),
            (
                "time".to_owned(),
                HostValue::Str("1700000000020000000".to_owned()),
            ),
        ]),
    ]);
    let profile_rows = HostValue::List(vec![
        HostValue::Record(vec![
            ("name".to_owned(), HostValue::Str("main".to_owned())),
            ("x".to_owned(), HostValue::Num(0.0)),
            ("y".to_owned(), HostValue::Num(0.0)),
            ("end".to_owned(), HostValue::Num(480.0)),
            ("depth".to_owned(), HostValue::Num(0.0)),
            ("self".to_owned(), HostValue::Num(10.0)),
            ("inclusive".to_owned(), HostValue::Num(100.0)),
            ("baseline".to_owned(), HostValue::Num(90.0)),
        ]),
        HostValue::Record(vec![
            ("name".to_owned(), HostValue::Str("work".to_owned())),
            ("x".to_owned(), HostValue::Num(0.0)),
            ("y".to_owned(), HostValue::Num(22.0)),
            ("end".to_owned(), HostValue::Num(432.0)),
            ("depth".to_owned(), HostValue::Num(1.0)),
            ("self".to_owned(), HostValue::Num(90.0)),
            ("inclusive".to_owned(), HostValue::Num(90.0)),
            ("baseline".to_owned(), HostValue::Num(70.0)),
        ]),
    ]);
    let summary_rows = HostValue::List(vec![
        HostValue::Record(vec![
            ("label".to_owned(), HostValue::Str("checkout".to_owned())),
            ("value".to_owned(), HostValue::Num(42.5)),
        ]),
        HostValue::Record(vec![
            ("label".to_owned(), HostValue::Str("inventory".to_owned())),
            ("value".to_owned(), HostValue::Num(18.2)),
        ]),
    ]);

    vec![
        (
            "bar-chart",
            HostValue::Record(vec![("values".to_owned(), nums.clone())]),
        ),
        (
            "bitmap",
            HostValue::Record(vec![
                (
                    "pixels".to_owned(),
                    HostValue::Array {
                        kind: ArrayKind::U8,
                        bytes: (0u8..64).map(|i| i.wrapping_mul(4)).collect(),
                    },
                ),
                ("columns".to_owned(), HostValue::Num(8.0)),
            ]),
        ),
        (
            "bits",
            HostValue::Record(vec![(
                "values".to_owned(),
                HostValue::Int(0xDEAD_BEEF_i128),
            )]),
        ),
        (
            "box-plot",
            HostValue::Record(vec![(
                "groups".to_owned(),
                HostValue::Record(vec![
                    ("a".to_owned(), nums.clone()),
                    (
                        "b".to_owned(),
                        HostValue::List(vec![
                            HostValue::Num(3.0),
                            HostValue::Num(9.0),
                            HostValue::Num(14.0),
                            HostValue::Num(22.0),
                        ]),
                    ),
                ]),
            )]),
        ),
        (
            "donut-chart",
            HostValue::Record(vec![(
                "entries".to_owned(),
                HostValue::Record(vec![
                    ("heap".to_owned(), HostValue::Num(45.0)),
                    ("stack".to_owned(), HostValue::Num(25.0)),
                    ("code".to_owned(), HostValue::Num(30.0)),
                ]),
            )]),
        ),
        (
            "flame-graph",
            HostValue::Record(vec![(
                "stacks".to_owned(),
                HostValue::Record(vec![
                    ("main;parse;lex".to_owned(), HostValue::Num(60.0)),
                    ("main;render".to_owned(), HostValue::Num(45.0)),
                ]),
            )]),
        ),
        (
            "heatmap",
            HostValue::Record(vec![
                ("values".to_owned(), heatmap_rows),
                (
                    "row_labels".to_owned(),
                    HostValue::List((0..8).map(|i| HostValue::Str(format!("cpu{i}"))).collect()),
                ),
            ]),
        ),
        (
            "histogram",
            HostValue::Record(vec![(
                "values".to_owned(),
                HostValue::List(
                    (0..40)
                        .map(|i| HostValue::Num(f64::from((i * 17) % 53)))
                        .collect(),
                ),
            )]),
        ),
        (
            "line-plot",
            HostValue::Record(vec![("values".to_owned(), nums.clone())]),
        ),
        (
            "scatter-plot",
            HostValue::Record(vec![
                ("x".to_owned(), nums),
                (
                    "y".to_owned(),
                    HostValue::List(vec![
                        HostValue::Num(5.0),
                        HostValue::Num(19.0),
                        HostValue::Num(33.0),
                        HostValue::Num(71.0),
                        HostValue::Num(12.0),
                        HostValue::Num(44.0),
                    ]),
                ),
            ]),
        ),
        (
            "series",
            panel_input(
                "line",
                series_rows.clone(),
                vec![
                    ("extent".to_owned(), HostValue::Num(120_000.0)),
                    ("stride".to_owned(), HostValue::Num(60_000.0)),
                ],
            ),
        ),
        (
            "latency-budget",
            panel_input(
                "latency-budget",
                series_rows,
                vec![
                    ("extent".to_owned(), HostValue::Num(120_000.0)),
                    (
                        "options".to_owned(),
                        HostValue::Record(vec![("above".to_owned(), HostValue::Num(200.0))]),
                    ),
                ],
            ),
        ),
        (
            "events",
            panel_input(
                "waterfall",
                event_rows,
                vec![
                    ("extent".to_owned(), HostValue::Num(400.0)),
                    ("peak".to_owned(), HostValue::Num(400.0)),
                ],
            ),
        ),
        (
            "profile",
            panel_input(
                "differential",
                profile_rows,
                vec![
                    (
                        "profile".to_owned(),
                        HostValue::Record(vec![
                            ("current".to_owned(), HostValue::Num(100.0)),
                            ("baseline".to_owned(), HostValue::Num(90.0)),
                        ]),
                    ),
                    ("step".to_owned(), HostValue::Num(22.0)),
                ],
            ),
        ),
        (
            "summary",
            panel_input(
                "ranked",
                summary_rows,
                vec![
                    ("maximum".to_owned(), HostValue::Num(42.5)),
                    ("sum".to_owned(), HostValue::Num(60.7)),
                ],
            ),
        ),
    ]
}

fn non_bg_pixel_count(rgba: &[u8], bg: Color) -> usize {
    let Color::Rgb(br, bg_g, bb) = bg else {
        return 0;
    };
    rgba.as_chunks::<4>()
        .0
        .iter()
        .filter(|px| px[0] != br || px[1] != bg_g || px[2] != bb)
        .count()
}

#[test]
fn compact_charts_fit_their_content_in_a_wide_viewport() {
    let compiled = VisualEngine::new()
        .compile(BUILT_IN_VISUALIZERS_WASM)
        .unwrap();
    let draw = |name: &str, input| {
        let request = context_input(1456.0, ThemeMode::Dark, &Palette::dark(), input);
        let answer = compiled
            .draw(
                compiled.index_of(name).unwrap(),
                &encode_value(&request),
                None,
            )
            .unwrap();
        let Payload::Drawing(drawing) = answer.payload else {
            panic!("expected a drawing for {name}");
        };
        drawing
    };
    for (name, input) in sample_inputs_for_all_15_builtins() {
        let expected = match name {
            "bits" => 150.0..=160.0,
            "heatmap" => 708.0..=720.0,
            "donut-chart" => 480.0..=640.0,
            _ => continue,
        };
        let chart = draw(name, input);
        assert!(expected.contains(&chart.width), "{name}: {}", chart.width);
    }

    // Eight rows fit. A ninth entry needs a summary row for the two smallest.
    for count in [8, 9] {
        let entries = (1..=count)
            .map(|i| (format!("key{i}"), HostValue::Num(f64::from(i))))
            .collect();
        let input = HostValue::Record(vec![("entries".into(), HostValue::Record(entries))]);
        let chart = draw("bar-chart", input);
        assert!(chart.height <= 220.0);
        let caption = chart.caption.unwrap();
        assert_eq!(
            caption.contains("top 7 + Other (2 more, total 3)"),
            count == 9,
            "{caption}"
        );
    }
}

#[test]
fn all_15_builtins_render_conformantly_across_themes_and_scales() {
    let engine = VisualEngine::new();
    let compiled = engine
        .compile(BUILT_IN_VISUALIZERS_WASM)
        .expect("compile built-in visualizers");
    let mut session = RasterSession::new();
    let cases = sample_inputs_for_all_15_builtins();
    assert_eq!(cases.len(), 15, "all 15 built-ins must be covered");

    let names = compiled.names();
    for (name, payload) in cases {
        let which = u32::try_from(
            names
                .iter()
                .position(|n| n == name)
                .unwrap_or_else(|| panic!("built-in export {name} not found in {names:?}")),
        )
        .expect("which fits u32");
        for (mode, palette) in [
            (ThemeMode::Light, Palette::light()),
            (ThemeMode::Dark, Palette::dark()),
        ] {
            let input = context_input(480.0, mode, &palette, payload.clone());
            let encoded = encode_value(&input);
            let answer = compiled
                .draw(which, &encoded, Some(4))
                .unwrap_or_else(|e| panic!("draw failed for {name}: {e}"));
            let Payload::Drawing(drawing) = answer.payload else {
                panic!(
                    "built-in {name} returned error payload: {:?}",
                    answer.payload
                );
            };
            let scene = resolve_scene(&drawing, &palette).expect("resolve_scene");
            let svg = render_scene_svg(&scene).expect("render_scene_svg");
            assert!(
                svg.starts_with("<svg") && svg.ends_with("</svg>"),
                "{name}: invalid SVG"
            );

            for scale in [1.0f32, 2.0f32] {
                let img = session
                    .rasterize_scene(
                        &scene,
                        RasterOptions {
                            scale,
                            ..RasterOptions::default()
                        },
                    )
                    .unwrap_or_else(|e| panic!("raster failed for {name}@{scale}x: {e}"));
                assert_eq!(
                    img.rgba.len(),
                    (img.width as usize) * (img.height as usize) * 4
                );
                // Zero-copy opaque RGBA8 invariant: alpha == 255 on every single pixel.
                assert!(
                    img.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255),
                    "{name}@{scale}x violated opaque alpha==255 invariant"
                );
                assert!(
                    non_bg_pixel_count(&img.rgba, scene.background) > 0,
                    "{name}@{scale}x painted zero non-background pixels"
                );
                let png = encode_rgba_png(img.width, img.height, &img.rgba).expect("png");
                assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
                let z = encode_rgba_zlib(&img.rgba).expect("zlib");
                assert!(!z.is_empty());
            }
        }
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "mirrors 3,074-shape cells.wasm scene and checks hits + 2x pixels"
)]
fn cells_3074_shapes_and_life_image_hit_and_raster_parity() {
    // Mirrors web/e2e/visualizers/cells.rs (3,074 shapes, crossing 2,000/2,001 threshold):
    // 64x48 cells (6x6 px each) + overlapping rotated polygon marker at (300, 40) + circle.
    let mut shapes = Vec::with_capacity(3_074);
    for row in 0..48u32 {
        for col in 0..64u32 {
            let idx = row * 64 + col;
            let alive = col == 31 && row == 20;
            let fill = if alive {
                Color::Rgb(0x1a, 0x22, 0x30)
            } else {
                Color::Rgb(0xf4, 0xf6, 0xf9)
            };
            shapes.push(Shape {
                body: ShapeBody::Rect {
                    x: f64::from(col * 6),
                    y: f64::from(row * 6),
                    width: 6.0,
                    height: 6.0,
                    radius: None,
                },
                fill: Some(fill),
                stroke: Some(Color::Rgb(0xc0, 0xc8, 0xd4)),
                stroke_width: Some(0.5),
                opacity: None,
                dash: Vec::new(),
                title: Some(format!(
                    "{col},{row}: {}",
                    if alive { "alive" } else { "dead" }
                )),
                select: Some(format!("cells[{idx}]")),
            });
        }
    }
    // Rotated 50x20 polygon centered around (300, 40) rotated 30 deg (same math as cells.rs).
    let (cx, cy, a) = (300.0f64, 40.0f64, 30.0f64.to_radians());
    let (ca, sa) = (a.cos(), a.sin());
    let mut marker_pts = Vec::with_capacity(8);
    for (dx, dy) in [
        (-25.0_f64, -10.0_f64),
        (25.0, -10.0),
        (25.0, 10.0),
        (-25.0, 10.0),
    ] {
        marker_pts.push(dx.mul_add(ca, -dy * sa) + cx);
        marker_pts.push(dx.mul_add(sa, dy * ca) + cy);
    }
    shapes.push(Shape {
        body: ShapeBody::Polygon { points: marker_pts },
        fill: Some(Color::Rgb(0xe1, 0x57, 0x59)),
        stroke: None,
        stroke_width: None,
        opacity: Some(0.7),
        dash: Vec::new(),
        title: Some("marker".to_owned()),
        select: None,
    });
    shapes.push(Shape {
        body: ShapeBody::Circle {
            x: 340.0,
            y: 240.0,
            r: 24.0,
        },
        fill: Some(Color::None),
        stroke: Some(Color::Rgb(0x4e, 0x79, 0xa7)),
        stroke_width: Some(3.0),
        opacity: None,
        dash: Vec::new(),
        title: None,
        select: None,
    });
    assert_eq!(shapes.len(), 3_074);

    let drawing = Drawing {
        width: 384.0,
        height: 288.0,
        caption: Some("life cells".to_owned()),
        time_axis: None,
        bands: None,
        shapes,
    };
    let palette = Palette::light();
    let scene = resolve_scene(&drawing, &palette).expect("resolve");

    // 1. Click cell (31, 20) center (189, 123) -> cells[1311] + "31,20: alive"
    let h1 = hit_at(&scene, 189.0, 123.0).expect("hit cell (31,20)");
    assert_eq!(h1.select.as_deref(), Some("cells[1311]"));
    assert_eq!(h1.title.as_deref(), Some("31,20: alive"));
    assert_eq!(
        join_expression_path("life", h1.select.as_deref().unwrap()),
        "life.cells[1311]"
    );

    // 2. Cell (5, 40) -> "5,40: dead"
    let h2 = hit_at(&scene, 33.0, 243.0).expect("hit cell (5,40)");
    assert_eq!(h2.title.as_deref(), Some("5,40: dead"));

    // 3. Overlapping marker at (310, 46) wins reverse-paint-order hit test over cell underneath
    let h3 = hit_at(&scene, 310.0, 46.0).expect("hit marker");
    assert_eq!(h3.title.as_deref(), Some("marker"));
    assert_eq!(h3.select, None);

    // 4. Raster at 2x produces 768x576 opaque RGBA8 matching alive cell pixel color
    let img = rasterize_scene(
        &scene,
        RasterOptions {
            scale: 2.0,
            ..RasterOptions::default()
        },
    )
    .expect("raster 2x");
    assert_eq!((img.width, img.height), (768, 576));
    assert!(img.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
    // Center of cell (31, 20) in 2x backing coords is (378, 246) -> #1a2230
    let off = (246 * 768 + 378) * 4;
    assert_eq!(&img.rgba[off..off + 4], &[0x1a, 0x22, 0x30, 255]);
}

#[test]
fn gpos_kerning_and_mono_to_sans_fallback_boundary_table() {
    // 1. GPOS PairPos kerning: explicitly exercise BOTH Format 1 AND Format 2 subtables in
    // IBMPlexSans-Regular.ttf, while confirming IBMPlexMono never applies proportional kerning.
    let sans_font = FaceId::SansRegular.font_ref().expect("sans font");
    let sans_cm = sans_font.charmap();
    // Format 1 explicit pair records in IBMPlexSans-Regular:
    let format1_pairs = [('f', '_', -70_i16), ('f', '?', 30_i16), ('B', 'V', -20_i16)];
    for (a, b, expected_fu) in format1_pairs {
        let g1 = sans_cm.map(a).expect("glyph a");
        let g2 = sans_cm.map(b).expect("glyph b");
        let fu = gpos_pair_kern_fu(FaceId::SansRegular, g1, g2);
        assert_eq!(fu, expected_fu, "GPOS Format 1 pair {a:?}{b:?} mismatch");
        assert!(
            gpos_pair_kern_px(FaceId::MonoRegular, g1, g2, 16.0).abs() <= f32::EPSILON,
            "mono face must never apply proportional kerning"
        );
    }
    // Format 2 class-based pair records in IBMPlexSans-Regular:
    let format2_pairs = [('A', 'V'), ('T', 'o'), ('W', 'a'), ('V', 'a'), ('L', 'T')];
    for (a, b) in format2_pairs {
        let g1 = sans_cm.map(a).expect("glyph a");
        let g2 = sans_cm.map(b).expect("glyph b");
        let fu = gpos_pair_kern_fu(FaceId::SansRegular, g1, g2);
        let px = gpos_pair_kern_px(FaceId::SansRegular, g1, g2, 16.0);
        assert!(
            fu < 0 && px < 0.0,
            "GPOS Format 2 pair {a}{b} expected negative kern, got fu={fu}"
        );
        assert!(
            gpos_pair_kern_px(FaceId::MonoRegular, g1, g2, 16.0).abs() <= f32::EPSILON,
            "mono face must never apply proportional kerning"
        );
    }

    // 2. Mono -> Sans fallback table: symbols + Greek Delta (strict Sans fallback!) + combining + tofu
    let (delta_face, delta_gid) = resolve_glyph(FaceId::MonoRegular, '\u{0394}');
    assert_eq!(
        delta_face,
        FaceId::SansRegular,
        "U+0394 Delta is absent from IBMPlexMono and must fall back to IBMPlexSans"
    );
    assert_ne!(delta_gid, GlyphId::NOTDEF);

    let fallback_table: &[(char, bool)] = &[
        ('\u{0394}', true),   // Greek capital Delta (Mono -> Sans fallback)
        ('\u{00B5}', true),   // micro sign
        ('\u{2026}', true),   // horizontal ellipsis
        ('\u{2192}', true),   // rightwards arrow
        ('\u{2013}', true),   // en dash
        ('\u{2014}', true),   // em dash
        ('\u{00D7}', true),   // multiplication sign
        ('\u{00B1}', true),   // plus-minus
        ('\u{221E}', true),   // infinity
        ('\u{2264}', true),   // less-than or equal
        ('\u{0301}', true),   // combining acute accent
        ('\u{1F980}', false), // emoji not in IBM Plex -> .notdef tofu
    ];
    for &(ch, should_resolve) in fallback_table {
        let (face, gid) = resolve_glyph(FaceId::MonoRegular, ch);
        if should_resolve {
            assert_ne!(
                gid,
                GlyphId::NOTDEF,
                "U+{:04X} must resolve in Mono or Sans fallback",
                u32::from(ch)
            );
            assert!(
                face == FaceId::MonoRegular || face == FaceId::SansRegular,
                "unexpected face {face:?}"
            );
        } else {
            assert_eq!(
                gid,
                GlyphId::NOTDEF,
                "U+{:04X} expected NOTDEF tofu",
                u32::from(ch)
            );
        }
    }

    // 3. max_width ellipsis clipping boundary table
    let clip_cases: &[(&str, f32, bool)] = &[
        ("", 100.0, false),
        ("abc", 0.0, false),
        ("abc", f32::NAN, false),
        ("abc", 200.0, false),
        ("microscope_flamegraph_function_name", 60.0, true),
        ("a", 2.0, false),
    ];
    for &(input, max_w, expect_ellipsis) in clip_cases {
        let out = truncate_to_width(input, true, 400, 12.0, max_w);
        if expect_ellipsis {
            assert!(
                out.ends_with('\u{2026}'),
                "expected ellipsis for {input:?} at max_w={max_w}, got {out:?}"
            );
            let measured = shape_text(&out, true, 400, 12.0).width_px;
            assert!(
                measured <= max_w + 0.01,
                "truncated width {measured} exceeded max_w {max_w}"
            );
        } else if max_w.is_finite() && max_w >= 200.0 {
            assert_eq!(out, input);
        } else if !max_w.is_finite() || max_w <= 2.0 {
            assert!(out.is_empty());
        }
    }
}

#[test]
fn degenerate_svg_arcs_and_selection_boundary_table() {
    // 1. Degenerate SVG arc parameters: rx=0, ry=0, coincident endpoints, large_arc/sweep, huge radii
    let arc_cases: &[(&str, bool)] = &[
        ("M 10 10 A 0 20 0 0 1 50 50", true),
        ("M 10 10 A 20 0 0 1 0 50 50", true),
        ("M 10 10 A 20 20 0 0 1 10 10", true),
        ("M 10 10 A 20 20 45 1 1 50 10", true),
        ("M 10 10 A 1e30 1e30 0 0 1 50 50", true),
        ("M 10 10 a 5 5 0 1 0 10 0 Z", true),
    ];
    for &(d, ok) in arc_cases {
        let mut budget = MAX_PATH_SEGMENTS;
        let res = parse_svg_path(d, 0.0, 0.0, &mut budget);
        assert_eq!(res.is_ok(), ok, "arc case {d:?} => {res:?}");
    }

    // 2. Half-open TimeIntervalNs [from_ns, to_ns) + path_offset + Selection JSON round-trip
    let epoch: i128 = 1_798_744_800_000_000_000; // > 2^53 - 1
    assert!(TimeIntervalNs::new(epoch, epoch).is_none());
    assert!(TimeIntervalNs::new(epoch + 1, epoch).is_none());
    let iv = TimeIntervalNs::new(epoch, epoch + 1_000).expect("valid interval");
    assert!(!iv.contains(epoch - 1));
    assert!(iv.contains(epoch));
    assert!(iv.contains(epoch + 999));
    assert!(!iv.contains(epoch + 1_000));

    assert_eq!(parse_row_index("rows[0]"), Some(0));
    assert_eq!(parse_row_index("rows[42]"), Some(42));
    assert_eq!(parse_row_index("rows[-1]"), None);
    assert_eq!(parse_row_index("cells[0]"), None);

    assert_eq!(
        apply_path_offset("pool[2].x", 10).as_deref(),
        Some("pool[12].x")
    );
    assert_eq!(
        strip_path_offset("pool[12].x", 10).as_deref(),
        Some("pool[2].x")
    );
    assert_eq!(strip_path_offset("pool[5].x", 10), None);

    let sel = Selection {
        dataset_revision: 7,
        view_id: "profile".to_owned(),
        key: "main;work".to_owned(),
        caller_chain: vec!["main".to_owned(), "work".to_owned()],
        values: vec![SelectionValue {
            label: "inclusive".to_owned(),
            value: 42.5,
            unit: Some("ms".to_owned()),
        }],
        interval_ns: Some(iv),
        actions: vec![DrillDownAction {
            id: "focus".to_owned(),
            label: "Focus frame".to_owned(),
            target_view: Some("flame".to_owned()),
        }],
        title: Some("work".to_owned()),
        cell: None,
        row_index: Some(1),
    };
    let json = serde_json::to_string(&sel).expect("serialize selection");
    let decoded: Selection = serde_json::from_str(&json).expect("deserialize selection");
    assert_eq!(decoded, sel);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "tests band search, vertical navigation, transparent hits, and invisible shapes"
)]
fn band_binary_search_and_vertical_navigation_and_transparent_hits() {
    let bands = vec![
        Band {
            top: 0.0,
            end: 22.0,
            spans: vec![(0.0, 200.0, 0), (200.0, 400.0, 1)],
        },
        Band {
            top: 22.0,
            end: 44.0,
            spans: vec![(0.0, 90.0, 2), (90.0, 320.0, 3), (320.0, 400.0, 4)],
        },
    ];
    let scene = resolve_scene(
        &Drawing {
            width: 400.0,
            height: 44.0,
            caption: None,
            time_axis: None,
            bands: Some(bands.clone()),
            shapes: Vec::new(),
        },
        &Palette::dark(),
    )
    .expect("resolve");

    let hit = hit_at(&scene, 250.0, 10.0).expect("hit band 0 span 1");
    assert_eq!(
        hit.kind,
        HitKind::Band {
            band_index: 0,
            span_index: 1,
            row_index: 1,
        }
    );
    assert_eq!(hit.select.as_deref(), Some("rows[1]"));
    // Center of (200..400) is 300, which falls inside band 1's span 1 [90, 320) -> distance 0 => span 1!
    assert_eq!(navigate_band_vertical(&bands, 0, 1, false), Some((1, 1)));
    assert_eq!(navigate_band_vertical(&bands, 0, 1, true), None);

    // Flamegraph enclosing-parent regression: narrow child [900, 990] (center 945) under wide
    // parent [0, 1000] next to unrelated sibling [1000, 1020] MUST jump up to parent [0, 1000].
    let flame_bands = vec![
        Band {
            top: 0.0,
            end: 22.0,
            spans: vec![(0.0, 1000.0, 0), (1000.0, 1020.0, 1)],
        },
        Band {
            top: 22.0,
            end: 44.0,
            spans: vec![(900.0, 990.0, 2)],
        },
    ];
    assert_eq!(
        navigate_band_vertical(&flame_bands, 1, 0, true),
        Some((0, 0))
    );

    // Transparent hit target + thin 1px stroke widened to 6px + invisible fill=None/stroke=None non-hittable
    let scene2 = resolve_scene(
        &Drawing {
            width: 200.0,
            height: 100.0,
            caption: None,
            time_axis: None,
            bands: None,
            shapes: vec![
                Shape {
                    body: ShapeBody::Rect {
                        x: 10.0,
                        y: 10.0,
                        width: 40.0,
                        height: 40.0,
                        radius: None,
                    },
                    fill: Some(Color::Transparent),
                    stroke: None,
                    stroke_width: None,
                    opacity: None,
                    dash: Vec::new(),
                    title: Some("overlay".to_owned()),
                    select: Some("rows[0]".to_owned()),
                },
                Shape {
                    body: ShapeBody::Rect {
                        x: 10.0,
                        y: 60.0,
                        width: 40.0,
                        height: 30.0,
                        radius: None,
                    },
                    fill: Some(Color::None),
                    stroke: Some(Color::None),
                    stroke_width: Some(2.0),
                    opacity: None,
                    dash: Vec::new(),
                    title: Some("invisible".to_owned()),
                    select: Some("rows[9]".to_owned()),
                },
                Shape {
                    body: ShapeBody::Line {
                        x1: 80.0,
                        y1: 50.0,
                        x2: 180.0,
                        y2: 50.0,
                    },
                    fill: None,
                    stroke: Some(Color::Rgb(0, 0, 0)),
                    stroke_width: Some(1.0),
                    opacity: None,
                    dash: Vec::new(),
                    title: Some("thin-line".to_owned()),
                    select: None,
                },
            ],
        },
        &Palette::light(),
    )
    .expect("resolve");
    assert_eq!(
        hit_at(&scene2, 25.0, 25.0).and_then(|h| h.title),
        Some("overlay".to_owned())
    );
    // Invisible shape with fill=None & stroke=None must NOT be hittable (parity with canvas.ts/svg.ts)
    assert!(hit_at(&scene2, 25.0, 75.0).is_none());
    // 2.5px away from 1px stroke is within 6px/2 = 3.0px hit width; 4.0px away misses.
    assert_eq!(
        hit_at(&scene2, 120.0, 52.5).and_then(|h| h.title),
        Some("thin-line".to_owned())
    );
    assert!(hit_at(&scene2, 120.0, 54.0).is_none());
}

#[test]
fn work_caps_fail_gracefully_without_panic() {
    let huge = Drawing {
        width: 10_000.0,
        height: 10_000.0,
        caption: None,
        time_axis: None,
        bands: None,
        shapes: Vec::new(),
    };
    let err = rasterize_drawing(&huge, &Palette::dark(), RasterOptions::default()).unwrap_err();
    assert!(matches!(err, Error::WorkCapExceeded(_)));

    // Segment cap exceeded in ResolvedScene
    let mut huge_path = String::from("M 0 0");
    for i in 0..300_000 {
        use std::fmt::Write;
        let _ = write!(huge_path, " L {} 1", i % 100);
    }
    let seg_drawing = Drawing {
        width: 100.0,
        height: 100.0,
        caption: None,
        time_axis: None,
        bands: None,
        shapes: vec![Shape {
            body: ShapeBody::Path { d: huge_path },
            fill: Some(Color::Rgb(0, 0, 0)),
            stroke: None,
            stroke_width: None,
            opacity: None,
            dash: Vec::new(),
            title: None,
            select: None,
        }],
    };
    assert!(resolve_scene(&seg_drawing, &Palette::light()).is_err());

    // Blended pixel-write cap exceeded (> max(64 * viewport, 67_108_864) writes)
    let mut overdraw_shapes = Vec::with_capacity(75);
    for _ in 0..75 {
        overdraw_shapes.push(Shape {
            body: ShapeBody::Rect {
                x: 0.0,
                y: 0.0,
                width: 1024.0,
                height: 1024.0,
                radius: None,
            },
            fill: Some(Color::Rgb(0x20, 0x40, 0x60)),
            stroke: None,
            stroke_width: None,
            opacity: None,
            dash: Vec::new(),
            title: None,
            select: None,
        });
    }
    let overdraw = Drawing {
        width: 1024.0,
        height: 1024.0,
        caption: None,
        time_axis: None,
        bands: None,
        shapes: overdraw_shapes,
    };
    let err = rasterize_drawing(&overdraw, &Palette::dark(), RasterOptions::default()).unwrap_err();
    assert!(matches!(err, Error::WorkCapExceeded(_)));
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "tests 2,000/2,001 threshold and >1,000-row dense flamegraph raster"
)]
fn three_way_conformance_2000_vs_2001_threshold_and_dense_flame_raster() {
    // 1. Threshold check: identical visible hit geometry at 2,000 shapes (SVG) and 2,001 shapes (Canvas).
    for shape_count in [2_000usize, 2_001usize] {
        let mut shapes = Vec::with_capacity(shape_count);
        // Filler background micro-rects
        for i in 0..(shape_count - 5) {
            shapes.push(Shape {
                body: ShapeBody::Rect {
                    x: f64::from(u16::try_from(i % 200).unwrap_or(0)),
                    y: 0.0,
                    width: 1.0,
                    height: 1.0,
                    radius: None,
                },
                fill: Some(Color::Rgb(0xee, 0xee, 0xee)),
                stroke: None,
                stroke_width: None,
                opacity: None,
                dash: Vec::new(),
                title: None,
                select: None,
            });
        }
        // Translated group with rect
        shapes.push(Shape {
            body: ShapeBody::Group {
                x: 20.0,
                y: 30.0,
                shapes: vec![Shape {
                    body: ShapeBody::Rect {
                        x: 10.0,
                        y: 10.0,
                        width: 40.0,
                        height: 30.0,
                        radius: Some(4.0),
                    },
                    fill: Some(Color::Rgb(0x17, 0x58, 0x9c)),
                    stroke: None,
                    stroke_width: None,
                    opacity: None,
                    dash: Vec::new(),
                    title: Some("grouped".to_owned()),
                    select: Some("group[0]".to_owned()),
                }],
            },
            fill: None,
            stroke: None,
            stroke_width: None,
            opacity: None,
            dash: Vec::new(),
            title: None,
            select: None,
        });
        // Transparent hit target
        shapes.push(Shape {
            body: ShapeBody::Rect {
                x: 100.0,
                y: 20.0,
                width: 40.0,
                height: 40.0,
                radius: None,
            },
            fill: Some(Color::Transparent),
            stroke: None,
            stroke_width: None,
            opacity: None,
            dash: Vec::new(),
            title: Some("transparent-hit".to_owned()),
            select: Some("overlay[0]".to_owned()),
        });
        // Thin 1px stroke widened to 6px hit width
        shapes.push(Shape {
            body: ShapeBody::Line {
                x1: 20.0,
                y1: 100.0,
                x2: 180.0,
                y2: 100.0,
            },
            fill: None,
            stroke: Some(Color::Rgb(0xb3, 0x15, 0x2b)),
            stroke_width: Some(1.0),
            opacity: None,
            dash: Vec::new(),
            title: Some("stroke-hit".to_owned()),
            select: Some("line[0]".to_owned()),
        });
        // Scaled 4x4 Image grid
        shapes.push(Shape {
            body: ShapeBody::Image {
                x: 160.0,
                y: 20.0,
                width: 40.0,
                height: 40.0,
                columns: 4,
                rows: 4,
                smooth: false,
                pixels: vec![0x80; 4 * 4 * 4],
            },
            fill: None,
            stroke: None,
            stroke_width: None,
            opacity: None,
            dash: Vec::new(),
            title: Some("grid".to_owned()),
            select: Some("grid".to_owned()),
        });

        let drawing = Drawing {
            width: 240.0,
            height: 140.0,
            caption: Some(format!("{shape_count} shapes")),
            time_axis: None,
            bands: None,
            shapes,
        };
        for palette in [Palette::light(), Palette::dark()] {
            let scene = resolve_scene(&drawing, &palette).expect("resolve");
            assert_eq!(
                hit_at(&scene, 45.0, 55.0).and_then(|h| h.select),
                Some("group[0]".to_owned())
            );
            assert_eq!(
                hit_at(&scene, 120.0, 40.0).and_then(|h| h.select),
                Some("overlay[0]".to_owned())
            );
            assert_eq!(
                hit_at(&scene, 80.0, 102.5).and_then(|h| h.select),
                Some("line[0]".to_owned())
            );
            let img_hit = hit_at(&scene, 185.0, 35.0).expect("image hit");
            assert_eq!(img_hit.title.as_deref(), Some("grid: column 2, row 1"));

            let svg = render_scene_svg(&scene).expect("svg");
            assert!(svg.contains("<image "));
            for scale in [1.0_f32, 2.0_f32] {
                let img = rasterize_scene(
                    &scene,
                    RasterOptions {
                        scale,
                        ..RasterOptions::default()
                    },
                )
                .expect("raster");
                assert!(img.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
            }
        }
    }

    // 2. >1,000-row dense raster flamegraph via built-in `profile` export
    let mut frames = Vec::with_capacity(2_047);
    let mut stack: Vec<(usize, Option<usize>, u32)> = vec![(1, None, 0)];
    while let Some((heap_idx, parent_pos, depth)) = stack.pop() {
        let pos = frames.len();
        let is_leaf = heap_idx * 2 >= 2_048;
        let self_v = if is_leaf { 1000.0 } else { 0.0 };
        let inc_v = 1000.0 * f64::from(1u32 << (10 - depth));
        frames.push(crate::ProfileFrame {
            key: format!("node_{heap_idx}"),
            name: format!("node_{heap_idx}"),
            parent: parent_pos,
            depth: depth as usize,
            self_weight: self_v,
            inclusive: inc_v,
            baseline: None,
        });
        if !is_leaf {
            stack.push((heap_idx * 2 + 1, Some(pos), depth + 1));
            stack.push((heap_idx * 2, Some(pos), depth + 1));
        }
    }
    let tree = crate::ProfileTree {
        frames,
        unit: "nanoseconds".to_owned(),
        from_ns: None,
        to_ns: None,
        resolution: None,
        truncated: false,
        functions: None,
    };
    let slice = crate::tree_slice(crate::ProfileMark::Flame, &tree, 286.0, 0.0, 1056.0, None)
        .expect("slice");
    assert!(
        slice.rows.row_count > 1_000,
        "must exercise >1,000-row Image flamegraph"
    );

    let engine = VisualEngine::new();
    let compiled = engine.compile(BUILT_IN_VISUALIZERS_WASM).expect("compile");
    let which = compiled.index_of("profile").expect("profile export");
    let palette = Palette::dark();
    let input = context_input(
        1056.0,
        ThemeMode::Dark,
        &palette,
        panel_input(
            "flame",
            HostValue::Table(slice.rows),
            vec![
                (
                    "profile".to_owned(),
                    HostValue::Record(vec![(
                        "current".to_owned(),
                        HostValue::Num(slice.profile.current),
                    )]),
                ),
                ("step".to_owned(), HostValue::Num(22.0)),
                ("height".to_owned(), HostValue::Num(286.0)),
            ],
        ),
    );
    let encoded = encode_value(&input);
    let answer = compiled
        .draw(which, &encoded, Some(tree.frames.len()))
        .expect("draw dense flame");
    let Payload::Drawing(drawing) = answer.payload else {
        panic!("expected drawing");
    };
    assert!(
        drawing
            .shapes
            .iter()
            .any(|s| matches!(s.body, ShapeBody::Image { .. })),
        "dense flamegraph >1,000 rows must emit ShapeBody::Image"
    );
    assert!(drawing.bands.is_some(), "dense flamegraph must emit Bands");
    let scene = resolve_scene(&drawing, &palette).expect("resolve");
    let img = rasterize_scene(
        &scene,
        RasterOptions {
            scale: 2.0,
            ..RasterOptions::default()
        },
    )
    .expect("raster dense 2x");
    assert!(img.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
    assert!(non_bg_pixel_count(&img.rgba, scene.background) > 50_000);
    let bands = scene.bands.as_ref().expect("bands");
    let first_band = &bands[0];
    let first_span = first_band.spans[0];
    let hit = hit_at(
        &scene,
        f64::midpoint(first_span.0, first_span.1),
        f64::midpoint(first_band.top, first_band.end),
    )
    .expect("hit first band span");
    assert_eq!(
        hit.kind,
        HitKind::Band {
            band_index: 0,
            span_index: 0,
            row_index: first_span.2,
        }
    );
    assert!(navigate_band_vertical(bands, 0, 0, false).is_some());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn prop_translated_groups_opaque_alpha_and_image_cell_hits(
        gx in 0u16..40,
        gy in 0u16..40,
        rx in 5u16..80,
        ry in 5u16..80,
        rw in 10u16..60,
        rh in 10u16..60,
        opacity_pct in 20u8..=100,
        cols in 1u32..16,
        rows in 1u32..16,
        dark in any::<bool>(),
        scale_2x in any::<bool>(),
    ) {
        let palette = if dark { Palette::dark() } else { Palette::light() };
        let fg = if dark { Color::Rgb(0x60, 0xb8, 0xff) } else { Color::Rgb(0x12, 0x45, 0x88) };
        let img_pixels = vec![0xaa; (cols as usize) * (rows as usize) * 4];
        let drawing = Drawing {
            width: 240.0,
            height: 240.0,
            caption: None,
            time_axis: None,
            bands: None,
            shapes: vec![
                Shape {
                    body: ShapeBody::Group {
                        x: f64::from(gx),
                        y: f64::from(gy),
                        shapes: vec![
                            Shape {
                                body: ShapeBody::Rect {
                                    x: f64::from(rx),
                                    y: f64::from(ry),
                                    width: f64::from(rw),
                                    height: f64::from(rh),
                                    radius: Some(2.0),
                                },
                                fill: Some(fg),
                                stroke: None,
                                stroke_width: None,
                                opacity: None,
                                dash: Vec::new(),
                                title: Some("box".to_owned()),
                                select: Some("items[0]".to_owned()),
                            },
                            Shape {
                                body: ShapeBody::Text {
                                    x: f64::from(rx) + 2.0,
                                    y: f64::from(ry) + 12.0,
                                    text: "\u{0394}12".to_owned(),
                                    size: Some(10.0),
                                    weight: Some(500),
                                    mono: true,
                                    anchor: Anchor::Start,
                                    middle_baseline: false,
                                },
                                fill: None,
                                stroke: None,
                                stroke_width: None,
                                opacity: None,
                                dash: Vec::new(),
                                title: None,
                                select: None,
                            },
                        ],
                    },
                    fill: None,
                    stroke: None,
                    stroke_width: None,
                    opacity: Some(f64::from(opacity_pct) / 100.0),
                    dash: Vec::new(),
                    title: None,
                    select: None,
                },
                Shape {
                    body: ShapeBody::Image {
                        x: 160.0,
                        y: 160.0,
                        width: 64.0,
                        height: 64.0,
                        columns: cols,
                        rows,
                        smooth: false,
                        pixels: img_pixels,
                    },
                    fill: None,
                    stroke: None,
                    stroke_width: None,
                    opacity: None,
                    dash: Vec::new(),
                    title: Some("grid".to_owned()),
                    select: Some("grid".to_owned()),
                },
            ],
        };
        let scene = resolve_scene(&drawing, &palette).expect("resolve");
        let scale = if scale_2x { 2.0 } else { 1.0 };
        let img = rasterize_scene(
            &scene,
            RasterOptions {
                scale,
                ..RasterOptions::default()
            },
        )
        .expect("raster");
        prop_assert!(img.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));

        // Center of translated rect hits "box" unless obscured by the later image at (160..224, 160..224).
        let cx = f64::from(rw).mul_add(0.5, f64::from(gx) + f64::from(rx));
        let cy = f64::from(rh).mul_add(0.5, f64::from(gy) + f64::from(ry));
        let hit = hit_at(&scene, cx, cy);
        prop_assert!(hit.is_some());
        if !(160.0..=224.0).contains(&cx) || !(160.0..=224.0).contains(&cy) {
            prop_assert_eq!(hit.as_ref().and_then(|h| h.select.as_deref()), Some("items[0]"));
        }

        // Image cell hit resolves exact (col, row)
        let target_c = cols / 2;
        let target_r = rows / 2;
        let ix = (f64::from(target_c) + 0.5).mul_add(64.0 / f64::from(cols), 160.0);
        let iy = (f64::from(target_r) + 0.5).mul_add(64.0 / f64::from(rows), 160.0);
        let ihit = hit_at(&scene, ix, iy).expect("image hit");
        prop_assert_eq!(
            ihit.kind,
            HitKind::Shape {
                shape_index: 2,
                cell: Some((target_c, target_r)),
            }
        );
        let expected_title = format!("grid: column {target_c}, row {target_r}");
        prop_assert_eq!(ihit.title.as_deref(), Some(expected_title.as_str()));

        // Verify painted pixel at non-obscured rect center differs from background
        if !(160.0..=224.0).contains(&cx) || !(160.0..=224.0).contains(&cy) {
            #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "within 240x240")]
            let px_x = (cx * f64::from(scale)).floor() as usize;
            #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "within 240x240")]
            let px_y = (cy * f64::from(scale)).floor() as usize;
            let off = (px_y * (img.width as usize) + px_x) * 4;
            if let Color::Rgb(br, bg_g, bb) = scene.background {
                prop_assert!(
                    img.rgba[off] != br || img.rgba[off + 1] != bg_g || img.rgba[off + 2] != bb
                );
            }
        }
    }

    #[test]
    fn prop_extreme_coords_nested_layers_and_dashed_lines_never_panic(
        extreme in prop_oneof![
            Just(-1e300_f64),
            Just(-1e20_f64),
            Just(1e20_f64),
            Just(1e300_f64),
            Just(f64::NAN),
            Just(f64::INFINITY),
            Just(f64::NEG_INFINITY),
        ],
        stroke_w in prop_oneof![Just(0.5_f64), Just(1e30_f64), Just(f64::NAN)],
    ) {
        // 32 nested translucent groups (each with 2 leaves) must stay within the 2-buffer cap
        let mut inner = vec![
            Shape {
                body: ShapeBody::Text {
                    x: extreme,
                    y: extreme,
                    text: "A\u{0394}".to_owned(),
                    size: Some(14.0),
                    weight: Some(400),
                    mono: true,
                    anchor: Anchor::Start,
                    middle_baseline: false,
                },
                fill: Some(Color::Rgb(255, 255, 255)),
                stroke: Some(Color::Rgb(200, 100, 50)),
                stroke_width: Some(stroke_w),
                opacity: None,
                dash: Vec::new(),
                title: Some("t".to_owned()),
                select: None,
            },
            Shape {
                body: ShapeBody::Line {
                    x1: extreme,
                    y1: 10.0,
                    x2: -extreme,
                    y2: 10.0,
                },
                fill: None,
                stroke: Some(Color::Rgb(255, 0, 0)),
                stroke_width: Some(stroke_w),
                opacity: None,
                dash: vec![1.0, 1.0],
                title: Some("l".to_owned()),
                select: None,
            },
            Shape {
                body: ShapeBody::Image {
                    x: extreme,
                    y: 0.0,
                    width: extreme.abs(),
                    height: 16.0,
                    columns: 2,
                    rows: 2,
                    smooth: false,
                    pixels: vec![0xff; 16],
                },
                fill: None,
                stroke: None,
                stroke_width: None,
                opacity: None,
                dash: Vec::new(),
                title: None,
                select: None,
            },
        ];
        for _ in 0..16 {
            inner = vec![Shape {
                body: ShapeBody::Group {
                    x: 1.0,
                    y: 1.0,
                    shapes: inner,
                },
                fill: None,
                stroke: None,
                stroke_width: None,
                opacity: Some(0.85),
                dash: Vec::new(),
                title: None,
                select: None,
            }];
        }
        let drawing = Drawing {
            width: 128.0,
            height: 128.0,
            caption: None,
            time_axis: None,
            bands: None,
            shapes: inner,
        };
        let scene = resolve_scene(&drawing, &Palette::dark()).expect("resolve");
        let _ = hit_at(&scene, extreme, extreme);
        let _ = hit_at(&scene, 64.0, 64.0);
        let img = rasterize_scene(&scene, RasterOptions::default()).expect("raster");
        prop_assert!(img.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255));
    }
}

fn make_png_chunk(kind: [u8; 4], body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&u32::try_from(body.len()).expect("len").to_be_bytes());
    out.extend_from_slice(&kind);
    out.extend_from_slice(body);
    let mut h = crc32fast::Hasher::new();
    h.update(&kind);
    h.update(body);
    out.extend_from_slice(&h.finalize().to_be_bytes());
    out
}

fn build_png_with_filter(width: u32, height: u32, rgba: &[u8], filter: u8) -> Vec<u8> {
    use std::io::Write as _;

    let stride = (width as usize) * 4;
    let mut raw = Vec::with_capacity((stride + 1) * (height as usize));
    for y in 0..(height as usize) {
        raw.push(filter);
        for x in 0..stride {
            let cur = rgba[y * stride + x];
            let a = if x >= 4 { rgba[y * stride + x - 4] } else { 0 };
            let b = if y > 0 { rgba[(y - 1) * stride + x] } else { 0 };
            let c = if x >= 4 && y > 0 {
                rgba[(y - 1) * stride + x - 4]
            } else {
                0
            };
            let pred = match filter {
                0 => 0,
                1 => a,
                2 => b,
                3 => u8::try_from(u16::midpoint(u16::from(a), u16::from(b))).unwrap_or(0),
                4 => {
                    let (ai, bi, ci) = (i16::from(a), i16::from(b), i16::from(c));
                    let p = ai + bi - ci;
                    let (pa, pb, pc) = ((p - ai).abs(), (p - bi).abs(), (p - ci).abs());
                    if pa <= pb && pa <= pc {
                        a
                    } else if pb <= pc {
                        b
                    } else {
                        c
                    }
                }
                _ => unreachable!(),
            };
            raw.push(cur.wrapping_sub(pred));
        }
    }
    let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(&raw).expect("zlib write");
    let idat = enc.finish().expect("zlib finish");
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&width.to_be_bytes());
    ihdr[4..8].copy_from_slice(&height.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = 6;
    let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    png.extend_from_slice(&make_png_chunk(*b"IHDR", &ihdr));
    png.extend_from_slice(&make_png_chunk(*b"IDAT", &idat));
    png.extend_from_slice(&make_png_chunk(*b"IEND", &[]));
    png
}

#[test]
fn png_decoder_all_five_filters_and_error_table() {
    // 1. Happy path across all 5 PNG scanline filters (None, Sub, Up, Average, Paeth)
    let (w, h) = (5u32, 4u32);
    let mut expected = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            expected.push(u8::try_from((x * 47 + y * 31) % 256).unwrap_or(0));
            expected.push(u8::try_from((x * 13 + y * 83 + 50) % 256).unwrap_or(0));
            expected.push(u8::try_from((x * 97 + y * 19 + 11) % 256).unwrap_or(0));
            expected.push(255);
        }
    }
    for filter in 0..=4u8 {
        let png = build_png_with_filter(w, h, &expected, filter);
        let (dw, dh, drgba) = crate::decode_rgba_png(&png)
            .unwrap_or_else(|e| panic!("filter {filter} decode failed: {e}"));
        assert_eq!((dw, dh), (w, h), "filter {filter} dims");
        assert_eq!(drgba, expected, "filter {filter} pixels");
    }

    // 1b. Reusable PngEncoder opaque-RGB24 fast path round-trips across sizes & reuse.
    let mut enc = crate::PngEncoder::new();
    for (rw, rh) in [(w, h), (1, 1), (17, 13), (w, h)] {
        let mut buf = Vec::with_capacity((rw as usize) * (rh as usize) * 4);
        for y in 0..rh {
            for x in 0..rw {
                buf.push(u8::try_from((x * 29 + y * 7) % 256).unwrap_or(0));
                buf.push(u8::try_from((x * 11 + y * 53) % 256).unwrap_or(0));
                buf.push(u8::try_from((x * 71 + y * 17) % 256).unwrap_or(0));
                buf.push(255);
            }
        }
        let rgb_png = enc
            .encode_opaque_rgba_as_rgb(rw, rh, &buf)
            .expect("encode opaque rgb png");
        let (dw, dh, drgba) = crate::decode_rgba_png(&rgb_png).expect("decode rgb png");
        assert_eq!((dw, dh), (rw, rh), "rgb png dims");
        assert_eq!(drgba, buf, "rgb png pixels");
    }

    // 2. Sad paths table: bad sig, bad CRC, missing IEND, nonempty IEND, duplicate IHDR,
    //    IDAT before IHDR, trailing truncated header, MAX_PIXELS cap, zlib cap.
    let valid = encode_rgba_png(w, h, &expected).expect("encode valid");
    let mut bad_crc = valid.clone();
    let last = bad_crc.len() - 1;
    bad_crc[last] ^= 0xFF;

    let missing_iend = valid[..valid.len() - 12].to_vec();
    let mut trailing_stub = missing_iend.clone();
    trailing_stub.extend_from_slice(&[0, 0, 0, 0, b'I']);

    let mut nonempty_iend = missing_iend.clone();
    nonempty_iend.extend_from_slice(&make_png_chunk(*b"IEND", &[1]));

    let mut ihdr_bytes = [0u8; 13];
    ihdr_bytes[0..4].copy_from_slice(&w.to_be_bytes());
    ihdr_bytes[4..8].copy_from_slice(&h.to_be_bytes());
    ihdr_bytes[8] = 8;
    ihdr_bytes[9] = 6;
    let mut dup_ihdr = vec![137, 80, 78, 71, 13, 10, 26, 10];
    dup_ihdr.extend_from_slice(&make_png_chunk(*b"IHDR", &ihdr_bytes));
    dup_ihdr.extend_from_slice(&make_png_chunk(*b"IHDR", &ihdr_bytes));
    dup_ihdr.extend_from_slice(&make_png_chunk(*b"IEND", &[]));

    let mut idat_before_ihdr = vec![137, 80, 78, 71, 13, 10, 26, 10];
    idat_before_ihdr.extend_from_slice(&make_png_chunk(*b"IDAT", &[]));
    idat_before_ihdr.extend_from_slice(&make_png_chunk(*b"IHDR", &ihdr_bytes));
    idat_before_ihdr.extend_from_slice(&make_png_chunk(*b"IEND", &[]));

    let mut huge_ihdr = [0u8; 13];
    huge_ihdr[0..4].copy_from_slice(&50_000u32.to_be_bytes());
    huge_ihdr[4..8].copy_from_slice(&50_000u32.to_be_bytes());
    huge_ihdr[8] = 8;
    huge_ihdr[9] = 6;
    let mut huge_png = vec![137, 80, 78, 71, 13, 10, 26, 10];
    huge_png.extend_from_slice(&make_png_chunk(*b"IHDR", &huge_ihdr));
    huge_png.extend_from_slice(&make_png_chunk(*b"IEND", &[]));

    let bad_cases: &[(&str, &[u8])] = &[
        ("bad signature", b"not a png"),
        ("bad CRC", &bad_crc),
        ("missing IEND", &missing_iend),
        ("trailing stub", &trailing_stub),
        ("nonempty IEND", &nonempty_iend),
        ("duplicate IHDR", &dup_ihdr),
        ("IDAT before IHDR", &idat_before_ihdr),
        ("exceeds MAX_PIXELS", &huge_png),
    ];
    for &(label, bytes) in bad_cases {
        assert!(
            crate::decode_rgba_png(bytes).is_err(),
            "expected decode error for {label}"
        );
    }

    // 3. Zlib max_bytes cap and usize::MAX saturation check
    let z = encode_rgba_zlib(&expected).expect("encode zlib");
    assert_eq!(
        crate::decode_rgba_zlib(&z, expected.len()).expect("exact cap"),
        expected
    );
    assert!(crate::decode_rgba_zlib(&z, expected.len() - 1).is_err());
    assert_eq!(
        crate::decode_rgba_zlib(&z, usize::MAX).expect("usize::MAX cap"),
        expected
    );
}
