use super::*;
use proptest::prelude::*;

use super::super::terminal::{Look, Palette, PathStyle, ThemeName, ThemeOverrides, plain};

fn links() -> Renderer<'static> {
    static LOOK: std::sync::OnceLock<Look> = std::sync::OnceLock::new();
    let look = LOOK.get_or_init(|| Look {
        palette: Palette::new(ThemeName::Default, &ThemeOverrides::default()),
        paths: PathStyle::Absolute,
        root: None,
        unicode: false,
        hyperlinks: true,
    });
    Renderer::with_look(true, look)
}

fn segment() -> impl Strategy<Value = String> {
    let text = prop::collection::vec(
        prop::sample::select(vec!["a", "b", " ", "é", "日本", "🦀", "\\", "\n"]),
        0..8,
    )
    .prop_map(|pieces| pieces.concat());
    prop_oneof![
        3 => text.clone(),
        2 => (prop::sample::select(Role::ALL.to_vec()), text.clone())
            .prop_map(|(role, text)| Renderer::new(true).paint(role, text).to_string()),
        2 => (prop::sample::select(vec!["/a b/é.c", "/src/x.rs"]), 1..1000_u32)
            .prop_map(|(path, line)| links().location(std::path::Path::new(path), line)),
        1 => Just("\u{1b}7".to_owned()),
        1 => text.prop_map(|title| format!("\u{1b}]0;{title}\u{7}")),
    ]
}

fn shown(text: &str) -> Result<String, String> {
    let mut shown = String::new();
    let mut characters = text.char_indices().peekable();
    let mut link_open = false;

    while let Some((start, character)) = characters.next() {
        if character != '\u{1b}' {
            shown.push(character);
            continue;
        }

        match characters.next() {
            Some((_, '[')) => {
                if !characters.any(|(_, character)| matches!(character, '@'..='~')) {
                    return Err(format!("control sequence at {start} is open"));
                }
            }
            Some((body, ']')) => {
                let mut end = None;
                while let Some((index, character)) = characters.next() {
                    if character == '\u{7}' {
                        end = Some(index);
                        break;
                    }

                    if character == '\u{1b}'
                        && characters.next_if(|(_, next)| *next == '\\').is_some()
                    {
                        end = Some(index);
                        break;
                    }
                }

                let end = end.ok_or_else(|| format!("command at {start} is open"))?;
                if let Some(link) = text[body + 1..end].strip_prefix("8;") {
                    link_open = link.split_once(';').is_some_and(|(_, url)| !url.is_empty());
                }
            }
            Some(_) => {}
            None => return Err(format!("escape at {start} ends the text")),
        }
    }

    if link_open {
        return Err("a link is left open".to_owned());
    }

    Ok(shown)
}

proptest! {
    /// Bounded output keeps to its limit, marks exactly the output it
    /// cut, and cuts only where the plain text keeps a prefix of the
    /// input and every escape and link is whole.
    #[test]
    fn bounded_output_is_a_whole_prefix_within_its_limit(
        segments in prop::collection::vec(segment(), 0..=6),
        limit in 1..80_usize,
    ) {
        let mut output = BoundedOutput::new(limit);
        for segment in &segments {
            output.push_str(segment);
        }

        let truncated = output.is_truncated();
        let rendered = output.into_string();
        let input = segments.concat();
        let marker = &OUTPUT_TRUNCATION_MARKER[..OUTPUT_TRUNCATION_MARKER.len().min(limit)];

        prop_assert!(rendered.len() <= limit, "{:?}", rendered);
        prop_assert_eq!(truncated, input.len() > limit);
        prop_assert_eq!(Ok(plain(&input)), shown(&input));
        if truncated {
            let content = rendered.strip_suffix(marker);
            prop_assert!(content.is_some(), "{:?}", rendered);
            let content = shown(content.unwrap_or_default());
            prop_assert!(content.is_ok(), "{:?}: {:?}", rendered, content);
            let content = content.unwrap_or_default();
            prop_assert!(
                plain(&input).starts_with(&content),
                "{:?} is no prefix of {:?}", content, input
            );
        } else {
            prop_assert_eq!(&rendered, &input);
        }
    }
}

fn docs() -> impl Strategy<Value = Vec<Doc>> {
    let leaf = prop::sample::select(vec!["a", "bb", "x=", "0x7f", "longer_leaf_text", "é"])
        .prop_map(|text| Doc::Text(text.to_owned()));
    let doc = leaf.prop_recursive(4, 40, 4, |inner| {
        (
            prop::sample::select(vec![
                ("{", "}"),
                ("[", "]"),
                ("Some(", ")"),
                ("{", "} <active member unknown>"),
            ]),
            prop::collection::vec(prop::collection::vec(inner, 1..3), 0..5),
        )
            .prop_map(|((open, close), items)| Doc::Group {
                open: open.to_owned(),
                items,
                close: close.to_owned(),
            })
    });
    prop::collection::vec(doc, 1..3)
}

fn layout(width: usize, indent: usize) -> Layout {
    Layout {
        lines: Lines::Pretty,
        width,
        indent,
        hexadecimal: false,
        raw: false,
        max_depth: 0,
        max_elements: 0,
    }
}

proptest! {
    /// A pretty value is the compact one when it fits, and otherwise
    /// the same text broken into lines that fit, but for a line no
    /// break can shorten, which holds no two items side by side.
    #[test]
    fn pretty_layout_breaks_the_compact_form_into_lines_that_fit(
        docs in docs(),
        width in 1..80_usize,
        indent in 1..5_usize,
        start in 0..20_usize,
    ) {
        let mut flat = BoundedOutput::new(OUTPUT_LIMIT);
        compact(&docs, &mut flat);
        let flat = flat.into_string();
        let mut broken = BoundedOutput::new(OUTPUT_LIMIT);
        let mut column = start;
        pretty(&docs, layout(width, indent), 0, 0, &mut column, &mut broken);
        let broken = broken.into_string();

        if start + flat.chars().count() <= width {
            prop_assert_eq!(&broken, &flat);
        }

        let bare = |text: &str| text.chars().filter(|c| *c != ',' && !c.is_whitespace()).collect::<String>();
        prop_assert_eq!(bare(&broken), bare(&flat));

        for (index, line) in broken.split('\n').enumerate() {
            let columns = line.chars().count() + if index == 0 { start } else { 0 };
            prop_assert!(
                columns <= width || !line.contains(", "),
                "line {} of {:?} is {} columns wide", index, broken, columns
            );
        }

        prop_assert_eq!(column, broken.rsplit('\n').next().unwrap_or_default().chars().count()
            + if broken.contains('\n') { 0 } else { start });
    }
}

#[test]
fn bounded_output_keeps_a_prefix_and_closes_the_link_it_cuts() {
    let mut output = BoundedOutput::new(26);
    output.push_str("aé");
    output.push_str(&"x".repeat(30));
    assert_eq!(output.into_string(), format!("a{OUTPUT_TRUNCATION_MARKER}"));

    let start = "\u{1b}]8;;file:///a%20b/%C3%A9.c\u{1b}\\";
    let link = format!("{start}/a b/é.c:1{LINK_END}");
    let mut output = BoundedOutput::new(56);
    output.push_str(&link);
    output.push_str(&link);
    assert_eq!(output.into_string(), OUTPUT_TRUNCATION_MARKER);

    let mut output = BoundedOutput::new(68);
    output.push_str(&link);
    output.push_str(&link);
    assert_eq!(
        output.into_string(),
        format!("{start}/a b{LINK_END}{OUTPUT_TRUNCATION_MARKER}")
    );
}

#[test]
fn plain_text_drops_an_escape_the_text_ends_inside() {
    assert_eq!(plain("a\u{1b}[3"), "a");
}

#[test]
fn bounded_output_closes_ansi_style_before_its_marker() {
    let styled = Renderer::new(true)
        .paint(Role::Value, "é".repeat(32))
        .to_string();
    let mut output = BoundedOutput::new(48);
    output.push_str(&styled);
    let rendered = output.into_string();
    let content = rendered
        .strip_suffix(OUTPUT_TRUNCATION_MARKER)
        .expect("truncated output ends with its marker");

    assert!(rendered.len() <= 48, "{rendered:?}");
    assert!(plain(content).starts_with('é'), "{rendered:?}");
    assert!(content.ends_with(ANSI_RESET), "{rendered:?}");
}

#[test]
fn range_and_untyped_rendering_bound_the_complete_emitted_value() {
    let page = ValueChildPage {
        stop_id: microscope_engine::StopId::new(1),
        offset: 0,
        total: 0,
        children: [].into(),
        completion: microscope_engine::InspectionCompletion::Complete,
        usage: microscope_engine::InspectionUsage::default(),
    };

    let state = VariableState::Malformed(microscope_engine::VariableMalformedReason {
        kind: microscope_engine::VariableMalformedKind::InvalidAttribute,
        description: "x".repeat(OUTPUT_LIMIT).into(),
    });
    for rendered in [
        range(&"x".repeat(OUTPUT_LIMIT), &page, Renderer::new(false)),
        untyped("value", &state, Renderer::new(false)),
    ] {
        assert!(
            rendered.len() <= OUTPUT_LIMIT,
            "rendered {} bytes",
            rendered.len()
        );
        assert!(rendered.ends_with(OUTPUT_TRUNCATION_MARKER));
    }
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "table of character, float, NaN, and infinity rendering test cases"
)]
fn scalars_render_characters_and_special_floats() {
    use microscope_engine::Characters;
    let character = |value: i128| {
        microscope_engine::scalar_text(&ScalarValue::Signed(value), Characters::Bytes)
    };
    assert_eq!(character(65), "65 'A'");
    assert_eq!(character(39), r"39 '\''");
    assert_eq!(character(92), r"92 '\\'");
    assert_eq!(character(-1), "-1");

    assert_eq!(character(233), "233");
    assert_eq!(
        microscope_engine::scalar_text(&ScalarValue::Unsigned(66), Characters::Bytes),
        "66 'B'"
    );
    assert_eq!(
        microscope_engine::scalar_text(&ScalarValue::Unsigned(66), Characters::None),
        "66"
    );
    let unicode = |value: u128| {
        microscope_engine::scalar_text(&ScalarValue::Unsigned(value), Characters::Unicode)
    };
    assert_eq!(unicode(233), "233 'é'");
    assert_eq!(unicode(10), "10");
    assert_eq!(unicode(0xd800), "55296");

    let float = microscope_engine::float_text;
    assert_eq!(
        float(microscope_engine::FloatValue::Binary32(
            f32::INFINITY.to_bits()
        )),
        "inf"
    );
    assert_eq!(
        float(microscope_engine::FloatValue::Binary64(
            (-0.0_f64).to_bits()
        )),
        "-0"
    );
    assert_eq!(
        float(microscope_engine::FloatValue::X87Extended {
            significand: 0xc800_0000_0000_0000,
            sign_exponent: 0x4000,
        }),
        "3.125"
    );

    let double = |value: f64| float(microscope_engine::FloatValue::Binary64(value.to_bits()));
    assert_eq!(double(3e300), "3e300");
    assert_eq!(double(1e21), "1e21");
    assert_eq!(
        double(123_456_789_012_345_680_000.0),
        "123456789012345680000"
    );
    assert_eq!(double(0.000_001), "0.000001");
    assert_eq!(double(-1.5e-7), "-1.5e-7");
    assert_eq!(double(0.1), "0.1");
    assert_eq!(
        float(microscope_engine::FloatValue::Binary32(f32::MAX.to_bits())),
        "3.4028235e38"
    );

    let quad = |text: &str| {
        use rustc_apfloat::Float as _;
        let value =
            rustc_apfloat::ieee::Quad::from_str_r(text, rustc_apfloat::Round::NearestTiesToEven)
                .expect("a number")
                .value;
        float(microscope_engine::FloatValue::Binary128(value.to_bits()))
    };

    assert_eq!(quad("0.1"), "0.1");
    assert_eq!(quad("123456"), "123456");
    assert_eq!(quad("-1e30"), "-1e30");
    assert_eq!(quad("1e-9"), "1e-9");
    assert_eq!(quad("0.000001"), "0.000001");
    assert_eq!(
        float(microscope_engine::FloatValue::Binary16(0x3e00)),
        "1.5"
    );

    assert_eq!(
        float(microscope_engine::FloatValue::Binary16(0x7bff)),
        "65500"
    );
    assert_eq!(float(microscope_engine::FloatValue::Binary16(1)), "6e-8");
    assert_eq!(
        float(microscope_engine::FloatValue::Binary16(0x7c00)),
        "inf"
    );
    assert_eq!(
        float(microscope_engine::FloatValue::BFloat16(0xc049)),
        "-3.14"
    );
    assert_eq!(
        float(microscope_engine::FloatValue::X87Extended {
            significand: 0xcccc_cccc_cccc_cccd,
            sign_exponent: 0x3ffb,
        }),
        "0.1"
    );
    assert_eq!(
        microscope_engine::scalar_text(
            &ScalarValue::Complex {
                real: microscope_engine::FloatValue::Binary64(1.5_f64.to_bits()),
                imaginary: microscope_engine::FloatValue::Binary64((-2.0_f64).to_bits()),
            },
            Characters::None
        ),
        "(1.5-2i)"
    );
}

#[test]
fn watched_bytes_without_a_scalar_type_render_as_little_endian_hex() {
    assert_eq!(
        watched_bytes(Some(&[0x34, 0x12, 0, 0]), None, None),
        "0x00001234"
    );
    assert_eq!(watched_bytes(None, None, None), "<unreadable>");
}
