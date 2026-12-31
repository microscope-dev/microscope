use super::*;
use crate::present::command_specs::command_named;
use crate::present::value::draw::DrawInputMeta;
use microscope_visual::{ArrayKind, BUILT_IN_VISUALIZERS_WASM};

#[test]
fn parse_draw_args_handles_flags_set_and_expressions() {
    let spec = command_named("draw").expect("draw spec");

    let plain = parse_draw_args("m", spec).expect("plain");
    assert_eq!(
        plain,
        DrawArgs {
            interactive: false,
            renderer: None,
            set: Vec::new(),
            expression: "m".to_owned(),
        }
    );

    let full = parse_draw_args(
        "-i -r heatmap --set log=on --set \"Limit, ms=250\" m.misses",
        spec,
    )
    .expect("full");
    assert!(full.interactive);
    assert_eq!(full.renderer.as_deref(), Some("heatmap"));
    assert_eq!(
        full.set,
        vec![
            ("log".to_owned(), "on".to_owned()),
            ("Limit, ms".to_owned(), "250".to_owned()),
        ]
    );
    assert_eq!(full.expression, "m.misses");

    let sep = parse_draw_args("--renderer=line-plot -- -x + 1", spec).expect("separator");
    assert_eq!(sep.renderer.as_deref(), Some("line-plot"));
    assert_eq!(sep.expression, "-x + 1");

    assert!(parse_draw_args("", spec).is_err());
    assert!(parse_draw_args("-i", spec).is_err());
    assert!(parse_draw_args("--unknown m", spec).is_err());
    assert!(parse_draw_args("--set badflag m", spec).is_err());
}

#[test]
fn fallback_and_summary_text_sanitize_untrusted_escape_sequences() {
    let renderer = TextRenderer::new(false);
    let malicious_name = "evil\x1b]52;c;ZGF0YQ==\x07\x1b[31m";
    let malicious_expr = "x\x1b[2J";
    let malicious_summary = "val\x1b_Ga=d\x1b\\";

    let fallback = format_fallback_text(
        malicious_expr,
        malicious_name,
        malicious_summary,
        Some("bad\x1b[0m"),
        renderer,
    );
    assert!(
        !fallback.contains('\x1b'),
        "fallback leaked ESC: {fallback:?}"
    );
    assert!(
        !fallback.contains('\x07'),
        "fallback leaked BEL: {fallback:?}"
    );

    let summary = format_text_summary_with_caption(
        malicious_expr,
        malicious_name,
        malicious_summary,
        Some("cap\x1b[31m"),
        renderer,
    );
    assert!(!summary.contains('\x1b'), "summary leaked ESC: {summary:?}");
    assert!(!summary.contains('\x07'), "summary leaked BEL: {summary:?}");
}

#[test]
fn reset_session_clears_previous_history_and_cache() {
    let mut state = ReplVisualState::default();
    state
        .history
        .remember("life", "life", StopId::new(1), HostValue::Int(1));
    assert!(
        state
            .history
            .before("life", "life", StopId::new(2))
            .is_some()
    );

    // `invalidate_views` keeps cross-stop history intact while clearing stop cache.
    state.invalidate_views();
    assert!(
        state
            .history
            .before("life", "life", StopId::new(2))
            .is_some()
    );

    // `reset_session` clears history too so a restarted inferior never diffs against a dead run.
    state.reset_session();
    assert!(
        state
            .history
            .before("life", "life", StopId::new(2))
            .is_none()
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "exercises built-in heatmap scene build, controls, and validation"
)]
fn controller_renders_built_in_heatmap_and_updates_status_on_click() {
    let engine = VisualEngine::new();
    let compiled = Arc::new(
        engine
            .compile(BUILT_IN_VISUALIZERS_WASM)
            .expect("compile built-ins"),
    );
    let which = compiled.index_of("heatmap").expect("heatmap index");

    let row0 = HostValue::Array {
        kind: ArrayKind::F64,
        bytes: [1.0_f64, -2.0_f64, 3.0_f64]
            .into_iter()
            .flat_map(f64::to_le_bytes)
            .collect(),
    };
    let row1 = HostValue::Array {
        kind: ArrayKind::F64,
        bytes: [-4.0_f64, 5.0_f64, 6.0_f64]
            .into_iter()
            .flat_map(f64::to_le_bytes)
            .collect(),
    };
    let inputs = PreparedInputs {
        meta: vec![DrawInputMeta {
            name: "values".to_owned(),
            path: Some("misses".to_owned()),
            path_offset: None,
        }],
        record: vec![("values".to_owned(), HostValue::List(vec![row0, row1]))],
    };

    let mut ctrl = DebuggerVisualController::new(
        "m".to_owned(),
        "heatmap".to_owned(),
        "built-in".to_owned(),
        compiled,
        which,
        inputs,
        "{<2 fields>}".to_owned(),
        None,
        BTreeMap::new(),
        vec![
            Control::Toggle {
                name: "log".to_owned(),
                now: false,
            },
            Control::Slider {
                name: "gain".to_owned(),
                least: 0.0,
                most: 10.0,
                now: 5.0,
            },
        ],
        None,
    );

    let scene = ctrl
        .build_scene(1, 600.0, 240.0, ThemeMode::Dark)
        .expect("build scene")
        .expect("some scene");
    ctrl.on_frame_activated(1);
    let (line1, _) = ctrl.status_lines();
    assert!(
        line1.contains("2 × 3 cells"),
        "expected heatmap caption in status, got: {line1}"
    );

    ctrl.controls = vec![
        Control::Toggle {
            name: "log".to_owned(),
            now: false,
        },
        Control::Slider {
            name: "gain".to_owned(),
            least: 0.0,
            most: 10.0,
            now: 5.0,
        },
    ];
    assert_eq!(
        ctrl.on_key(KeyEvent::Char(' '), Some(&scene)),
        ControllerAction::RedrawFrame
    );
    assert_eq!(
        ctrl.control_values.get("log"),
        Some(&ControlValue::Bool(true))
    );
    assert_eq!(
        ctrl.on_key(KeyEvent::Tab, Some(&scene)),
        ControllerAction::RedrawStatus
    );
    assert_eq!(ctrl.active_control, 1);
    assert_eq!(
        ctrl.on_key(KeyEvent::Char(']'), Some(&scene)),
        ControllerAction::RedrawFrame
    );
    assert_eq!(
        ctrl.control_values.get("gain"),
        Some(&ControlValue::Number(6.0))
    );
    assert!(
        ctrl.apply_control_update("gain", ControlValue::Number(99.0))
            .is_err()
    );
    assert!(
        ctrl.apply_control_update("missing", ControlValue::Bool(true))
            .is_err()
    );
}
