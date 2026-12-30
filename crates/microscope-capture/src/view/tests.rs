use std::sync::Arc;

use serde_json::json;

use crate::capture::fixture::CaptureFixture;
use crate::capture::records::{FrameKind, NONE};

use super::{AnswerOptions, CaptureView};

fn sample_view() -> CaptureView {
    let mut f = CaptureFixture::empty();
    f.setting("program", "/usr/bin/demo")
        .setting("start", "1000")
        .setting("end", "3000")
        .setting(
            "arguments 0",
            r#"["/usr/bin/demo","--token","ghp_1234567890abcdef1234567890abcdef1234"]"#,
        )
        .setting(
            "command 0",
            "/usr/bin/demo --token ghp_1234567890abcdef1234567890abcdef1234",
        )
        .setting("weight", "nanoseconds");

    let module = f.module("/usr/bin/demo", Some("aabbccdd"), [1; 16], 4096);
    let main_frame = f.frame_in(
        module,
        "main",
        Some("/src/demo.rs"),
        10,
        Some(("/src/demo.rs", 1)),
    );
    let work_frame = f.frame_in(
        module,
        "do_work",
        Some("/src/demo.rs"),
        42,
        Some(("/src/demo.rs", 35)),
    );
    let stack = f.stack(&[work_frame, main_frame]);
    let thread = f.thread(100, 100, None, 1000);
    f.sample(thread, 1500, 20_000, stack)
        .sample(thread, 2500, 30_000, stack);

    CaptureView::new(
        Arc::new(f.finish()),
        "capture:1".to_owned(),
        "demo.usprof".to_owned(),
        None,
    )
}

#[test]
fn capture_view_answers_core_profile_queries() {
    let view = sample_view();
    let opts = AnswerOptions::hosted();

    let (summary, bin) = view.answer("profile", json!({}), opts).unwrap();
    assert!(bin.is_empty());
    assert_eq!(summary["name"], "demo.usprof");
    assert_eq!(summary["samples"], 2);
    assert_eq!(summary["weight"], 50_000);

    let (inspect, _) = view.answer("profileInspect", json!({}), opts).unwrap();
    assert_eq!(inspect["frames"], 2);
    assert_eq!(inspect["distinctStacks"], 1);

    let (tree, bytes) = view
        .answer("profileTree", json!({ "profile": "capture:1" }), opts)
        .unwrap();
    assert_eq!(tree["nodes"], 2);
    assert_eq!(tree["weight"], 50_000);
    assert!(!bytes.is_empty());

    let (funcs, _) = view
        .answer("profileFunctions", json!({ "profile": "capture:1" }), opts)
        .unwrap();
    assert_eq!(funcs["weight"], 50_000);
    assert_eq!(funcs["rows"].as_array().unwrap().len(), 2);

    let (timeline, _) = view
        .answer(
            "profileTimeline",
            json!({ "profile": "capture:1", "buckets": 16 }),
            opts,
        )
        .unwrap();
    assert_eq!(timeline["lanes"].as_array().unwrap().len(), 1);

    let (lines, _) = view
        .answer(
            "profileLines",
            json!({ "profile": "capture:1", "function": "do_work" }),
            opts,
        )
        .unwrap();
    assert_eq!(lines["files"].as_array().unwrap().len(), 1);
    assert!(lines["files"][0]["unread"].as_str().is_some());

    let (code, _) = view
        .answer(
            "profileCode",
            json!({ "profile": "capture:1", "function": "do_work" }),
            opts,
        )
        .unwrap();
    assert!(code["unavailable"].as_str().is_some());

    let (sc, _) = view
        .answer(
            "syscallSummary",
            json!({ "profile": "capture:1", "group": "syscall" }),
            opts,
        )
        .unwrap();
    assert_eq!(sc["calls"], 0);
}

#[test]
fn hosted_timeline_bounds_lanes_and_cells() {
    let mut f = CaptureFixture::empty();
    f.setting("start", "0")
        .setting("end", "10000")
        .setting("weight", "nanoseconds");
    let frame = f.builder_mut().frame(FrameKind::Native, NONE, 0x1000, 0);
    let stack = f.stack(&[frame]);
    for i in 1..=300_u32 {
        let t = f.thread(1, i, None, 0);
        f.sample(t, i64::from(i), 100, stack);
    }
    let view = CaptureView::new(
        Arc::new(f.finish()),
        "capture:many".into(),
        "many.usprof".into(),
        None,
    );

    let (clamped, _) = view
        .answer(
            "profileTimeline",
            json!({ "profile": "capture:many", "buckets": 4096 }),
            AnswerOptions::hosted(),
        )
        .unwrap();
    let lanes = clamped["lanes"].as_array().unwrap();
    assert_eq!(lanes.len(), 300);
    let bucket_len = lanes[0]["weights"].as_array().unwrap().len();
    assert!(
        bucket_len * lanes.len() <= crate::view::HOSTED_MAX_TIMELINE_CELLS,
        "expected cells bounded by hosted budget, got {} * {}",
        lanes.len(),
        bucket_len
    );

    let strict = AnswerOptions {
        max_timeline_lanes: Some(100),
        max_timeline_cells: Some(1000),
        ..AnswerOptions::hosted()
    };
    let err = view
        .answer(
            "profileTimeline",
            json!({ "profile": "capture:many", "buckets": 4096 }),
            strict,
        )
        .unwrap_err();
    assert!(matches!(err, crate::view::ViewError::Invalid(_)), "{err:?}");

    let (narrow, _) = view
        .answer(
            "profileTimeline",
            json!({ "profile": "capture:many", "buckets": 128, "threads": [0] }),
            strict,
        )
        .unwrap();
    assert_eq!(narrow["lanes"].as_array().unwrap().len(), 1);
}

proptest::proptest! {
    #[test]
    fn hosted_endpoints_survive_adversarial_numeric_params(
        start in proptest::prelude::prop_oneof![
            proptest::prelude::Just(i64::MIN),
            proptest::prelude::Just(i64::MAX),
            proptest::prelude::Just(0_i64),
            proptest::prelude::any::<i64>(),
        ],
        end in proptest::prelude::prop_oneof![
            proptest::prelude::Just(i64::MIN),
            proptest::prelude::Just(i64::MAX),
            proptest::prelude::Just(0_i64),
            proptest::prelude::any::<i64>(),
        ],
        width in proptest::prelude::prop_oneof![
            proptest::prelude::Just(0_u32),
            proptest::prelude::Just(1_u32),
            proptest::prelude::Just(u32::MAX),
            0_u32..50_000,
        ],
        buckets in proptest::prelude::prop_oneof![
            proptest::prelude::Just(0_u32),
            proptest::prelude::Just(1_u32),
            proptest::prelude::Just(u32::MAX),
            0_u32..100_000,
        ],
    ) {
        let view = sample_view();
        let opts = AnswerOptions::hosted();
        let _ = view.answer(
            "profileTimeline",
            json!({ "profile": "capture:1", "during": { "from": start, "to": end }, "buckets": buckets }),
            opts,
        );
        let _ = view.answer(
            "profileZones",
            json!({ "profile": "capture:1", "from": start, "to": end, "width": width }),
            opts,
        );
        let _ = view.answer(
            "profileZoneStats",
            json!({ "profile": "capture:1", "from": start, "to": end }),
            opts,
        );
        let _ = view.answer(
            "syscallHeatmap",
            json!({ "profile": "capture:1", "during": { "from": start, "to": end }, "columns": buckets }),
            opts,
        );
        let _ = view.answer(
            "syscallLog",
            json!({ "profile": "capture:1", "from": start, "to": end, "limit": width }),
            opts,
        );
    }
}

#[test]
fn hosted_timeline_focus_transform_excludes_filtered_lanes() {
    let mut f = CaptureFixture::empty();
    f.setting("start", "0")
        .setting("end", "1000")
        .setting("weight", "nanoseconds");
    let f1 = f.frame_in(NONE, "alpha", None, 0, None);
    let f2 = f.frame_in(NONE, "beta", None, 0, None);
    let s1 = f.stack(&[f1]);
    let s2 = f.stack(&[f2]);
    let t1 = f.thread(1, 1, None, 0);
    let t2 = f.thread(1, 2, None, 0);
    f.sample(t1, 100, 10, s1).sample(t2, 200, 10, s2);
    let focus_view = CaptureView::new(
        Arc::new(f.finish()),
        "capture:focus".into(),
        "focus.usprof".into(),
        None,
    );
    let one_lane = AnswerOptions {
        max_timeline_lanes: Some(1),
        max_timeline_cells: Some(64),
        ..AnswerOptions::hosted()
    };
    let (focused, _) = focus_view
        .answer(
            "profileTimeline",
            json!({
                "profile": "capture:focus",
                "buckets": 32,
                "transforms": [{ "op": "focus", "name": "alpha" }]
            }),
            one_lane,
        )
        .unwrap();
    assert_eq!(focused["lanes"].as_array().unwrap().len(), 1);
}

#[test]
fn syscall_losses_includes_skipped_in_summary_and_syscall_summary() {
    let mut f = CaptureFixture::empty();
    f.builder_mut()
        .count(crate::capture::AccountKind::SyscallsSkipped as u32, 7);
    let view = CaptureView::new(
        Arc::new(f.finish()),
        "capture:skipped".into(),
        "skipped.usprof".into(),
        None,
    );
    let (summary, _) = view
        .answer("profile", json!({}), AnswerOptions::default())
        .expect("summary");
    assert_eq!(summary["syscallsLost"]["skipped"], json!(7));

    let (syscalls, _) = view
        .answer("syscallSummary", json!({}), AnswerOptions::default())
        .expect("syscall summary");
    assert_eq!(syscalls["lost"]["skipped"], json!(7));
}
