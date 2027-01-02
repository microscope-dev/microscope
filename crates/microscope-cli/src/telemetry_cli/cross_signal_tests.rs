//! Unit, table, and property tests for cross-signal correlation, boundary
//! filtering, missing-`trace_id` link disablement, and lossless live-tail
//! pause/resume accounting.

use microscope_data::capture::{Capture, CaptureRecorder, NONE};
use microscope_primitives::{Pid, Tid};
use proptest::prelude::*;

use super::*;

fn build_boundary_capture(epoch_t: i64) -> Capture {
    let mut rec = CaptureRecorder::new();
    let checkout_pid = Pid::new(101);
    let other_pid = Pid::new(202);
    let checkout = rec.process(checkout_pid, 0);
    rec.process_name(checkout, "checkout");
    let checkout_t = rec.thread(checkout_pid, Tid::new(1001), 0);
    rec.thread_name(checkout_t, "checkout-worker");
    let other = rec.process(other_pid, 0);
    rec.process_name(other, "other-service");
    let other_t = rec.thread(other_pid, Tid::new(2002), 0);
    rec.thread_name(other_t, "other-worker");

    let f_before = rec.awaited("before_start_fn");
    let f_in = rec.awaited("checkout_charge");
    let f_last = rec.awaited("checkout_last_ns");
    let f_end = rec.awaited("checkout_at_exclusive_end");
    let f_other = rec.awaited("foreign_worker");

    let s_before = rec.stack(&[f_before]);
    let s_in = rec.stack(&[f_in]);
    let s_last = rec.stack(&[f_last]);
    let s_end = rec.stack(&[f_end]);
    let s_other = rec.stack(&[f_other]);

    rec.sample(checkout_t, epoch_t - 1, 10, s_before, NONE);
    rec.sample(checkout_t, epoch_t, 20, s_in, NONE);
    rec.sample(checkout_t, epoch_t + 999_999_999, 30, s_last, NONE);
    rec.sample(checkout_t, epoch_t + 1_000_000_000, 40, s_end, NONE);
    rec.sample(other_t, epoch_t, 50, s_other, NONE);

    rec.finish()
}

#[test]
fn half_open_i128_boundary_and_service_isolation_table() {
    struct Case {
        name: &'static str,
        ts: i128,
        in_range: bool,
    }
    let t: i128 = 1_700_000_000_000_000_000;
    let t_i64 = i64::try_from(t).expect("fits i64");
    let cap = build_boundary_capture(t_i64);
    let interval = TimeIntervalNs::new(t, t + 1_000_000_000).expect("valid half-open");

    let boundary_cases = [
        Case {
            name: "T - 1 excluded",
            ts: t - 1,
            in_range: false,
        },
        Case {
            name: "T inclusive start included",
            ts: t,
            in_range: true,
        },
        Case {
            name: "T + 10^9 - 1 included",
            ts: t + 999_999_999,
            in_range: true,
        },
        Case {
            name: "T + 10^9 exclusive end excluded",
            ts: t + 1_000_000_000,
            in_range: false,
        },
    ];
    for c in boundary_cases {
        assert_eq!(interval.contains(c.ts), c.in_range, "case: {}", c.name);
    }

    let correlated = correlate_profile_for_interval(&cap, Some("checkout"), None, None, interval);
    assert_eq!(
        correlated.sample_count, 2,
        "expected only T and T + 10^9 - 1 checkout samples"
    );
    let names: Vec<&str> = correlated
        .tree
        .frames
        .iter()
        .map(|f| f.name.as_str())
        .collect();
    assert!(names.contains(&"checkout_charge"));
    assert!(names.contains(&"checkout_last_ns"));
    assert!(!names.contains(&"before_start_fn"));
    assert!(!names.contains(&"checkout_at_exclusive_end"));
    assert!(
        !names.contains(&"foreign_worker"),
        "same-timestamp other-service sample MUST be excluded"
    );
}

#[test]
fn missing_trace_id_disables_direct_log_and_trace_links_table() {
    struct Case {
        name: &'static str,
        trace_id: &'static str,
        expect_link: bool,
    }
    let cases = [
        Case {
            name: "empty trace_id disables link",
            trace_id: "",
            expect_link: false,
        },
        Case {
            name: "all-zero trace_id disables link",
            trace_id: "00000000000000000000000000000000",
            expect_link: false,
        },
        Case {
            name: "short hex disables link",
            trace_id: "4bf92f35",
            expect_link: false,
        },
        Case {
            name: "valid 32-hex trace_id enables link",
            trace_id: "4bf92f3577b34da6a3ce929d0e0e4736",
            expect_link: true,
        },
    ];
    for c in cases {
        let span = SpanItem {
            ts_ns: 1_700_000_000_100_000_000,
            duration_ns: 380_000_000,
            service: "checkout".to_owned(),
            name: "POST /checkout".to_owned(),
            status: "ok".to_owned(),
            trace_id: c.trace_id.to_owned(),
            span_id: "00f067aa0ba902b7".to_owned(),
            parent_id: String::new(),
            pid: 101,
            tid: 1001,
        };
        let span_sel = selection_for_span(&span, 0, None, true, 1);
        assert_eq!(
            span_sel.actions.iter().any(|a| a.id == "drill.logs"),
            c.expect_link,
            "span drill.logs case: {}",
            c.name
        );

        let log = LogItem {
            ts_ns: 1_700_000_000_150_000_000,
            severity: "INFO".to_owned(),
            service: "checkout".to_owned(),
            body: "payment ok".to_owned(),
            trace_id: c.trace_id.to_owned(),
            span_id: String::new(),
        };
        let log_sel = selection_for_log(&log, 0, 1);
        assert_eq!(
            log_sel.actions.iter().any(|a| a.id == "drill.trace"),
            c.expect_link,
            "log drill.trace case: {}",
            c.name
        );
    }
}

#[derive(Clone, Debug)]
enum TailOp {
    Push(u64),
    Pause,
    Resume,
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn live_tail_pause_resume_lossless_skipped_event_accounting(
        capacity in 1_usize..16,
        ops in prop::collection::vec(
            prop_oneof![
                (0_u64..1000).prop_map(TailOp::Push),
                Just(TailOp::Pause),
                Just(TailOp::Resume),
            ],
            1..80
        ),
    ) {
        let mut buf = LiveTailBuffer::new(capacity);
        let mut expected_total = 0_u64;
        let mut paused_expected_arrived = 0_u64;
        let mut frozen_snapshot: Option<Vec<u64>> = None;

        for op in ops {
            match op {
                TailOp::Push(v) => {
                    buf.push(v);
                    expected_total += 1;
                    if buf.is_paused() {
                        paused_expected_arrived += 1;
                        let cur_vis: Vec<u64> = buf.visible_iter().copied().collect();
                        prop_assert_eq!(Some(cur_vis), frozen_snapshot.clone());
                        prop_assert_eq!(
                            buf.pending_len() as u64 + buf.dropped_while_paused(),
                            buf.arrived_while_paused()
                        );
                    }
                }
                TailOp::Pause => {
                    if !buf.is_paused() {
                        buf.pause();
                        paused_expected_arrived = 0;
                        frozen_snapshot = Some(buf.visible_iter().copied().collect());
                    }
                }
                TailOp::Resume => {
                    if buf.is_paused() {
                        let summary = buf.resume().expect("resume summary");
                        prop_assert_eq!(summary.arrived, paused_expected_arrived);
                        prop_assert_eq!(summary.applied + summary.dropped, summary.arrived);
                        prop_assert!(summary.applied <= capacity as u64);
                        paused_expected_arrived = 0;
                        frozen_snapshot = None;
                    }
                }
            }
            prop_assert!(buf.visible_len() <= capacity);
            prop_assert!(buf.pending_len() <= capacity);
            prop_assert_eq!(buf.total_ingested(), expected_total);
        }
    }
}

#[test]
fn break_span_cycles_deduplicates_colliding_suffixes_without_collision() {
    let mk = |span_id: &str, parent_id: &str| SpanItem {
        ts_ns: 1_700_000_000_000_000_000,
        duration_ns: 1_000_000,
        service: "checkout".to_owned(),
        name: span_id.to_owned(),
        status: "ok".to_owned(),
        trace_id: "4bf92f3577b34da6a3ce929d0e0e4736".to_owned(),
        span_id: span_id.to_owned(),
        parent_id: parent_id.to_owned(),
        pid: 1,
        tid: 1,
    };
    // Pre-existing `foo-1` must not collide when second `foo` is deduplicated!
    let spans = vec![mk("foo", ""), mk("foo-1", "foo"), mk("foo", "foo-1")];
    let safe = break_span_cycles_for_display(&spans);
    let unique: BTreeSet<&str> = safe.iter().map(|s| s.span_id.as_str()).collect();
    assert_eq!(unique.len(), 3, "span_ids must all be unique: {safe:?}");
}

#[test]
fn load_spans_for_bucket_returns_empty_when_no_span_matches_duration_range() {
    let dir = std::env::temp_dir().join(format!("microscope-bucket-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("mkdir");
    let db_path = dir.join("telemetry.duckdb");
    let t: i64 = 1_700_000_000_000_000_000;
    let store = LocalStore::open(&db_path).expect("open store");
    let batch = microscope_telemetry::normalizer::NormalizedBatch {
        project: Some("local".to_owned()),
        traces: Some(microscope_data::object::TracesChunk {
            meta: microscope_data::object::TelemetryMeta {
                agent: 1,
                number: 1,
                start_ns: t,
                end_ns: t + 1_000_000_000,
                policy: 1,
                rules: "default".to_owned(),
                sanitizer_counts: Vec::new(),
            },
            spans: vec![microscope_data::object::SpanRecord {
                ts_ns: t + 100_000_000,
                duration_ns: 40_000_000, // 40ms, NOT in (250, 500] ms!
                trace_id: [1u8; 16],
                span_id: 1,
                parent_span_id: 0,
                pid: 101,
                tid: 1001,
                name: "fast_span".to_owned(),
                kind: 2,
                status: 1,
                status_message: String::new(),
                service: "checkout".to_owned(),
                env: "prod".to_owned(),
                version: "1".to_owned(),
                process: "checkout".to_owned(),
                container: String::new(),
                namespace: String::new(),
                scope: String::new(),
                resource: BTreeMap::new(),
                attrs: BTreeMap::new(),
                events: Vec::new(),
                links: Vec::new(),
            }],
        }),
        ..Default::default()
    };
    store.ingest_batch(&batch, "host").expect("ingest");
    drop(store);

    let target = QueryTarget::LocalDuckDb {
        run_dir: dir.clone(),
        db_path,
        run_id: "test".to_owned(),
    };
    let iv = TimeIntervalNs::new(i128::from(t), i128::from(t) + 1_000_000_000).expect("iv");
    let matched = load_spans_for_bucket(&target, Some("checkout"), iv, Some((250.0, 500.0, "ms")))
        .expect("query spans");
    assert!(
        matched.is_empty(),
        "empty duration bucket must NOT fall back to unrelated 40ms spans: {matched:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn correlate_profile_code_look_hides_interpreter_frames_while_native_keeps_them() {
    use microscope_data::capture::builder::{InterpretedPlace, LineInput};
    use microscope_data::capture::{CaptureBuilder, FrameKind};
    use microscope_primitives::{CodeRole, role_number};

    let interp_role = role_number(CodeRole::Interpreter);
    let mut b = CaptureBuilder::new();
    let module = b.module("/usr/bin/python3", None, [0; 16], 0);
    let thread = b.thread(Pid::new(10), Tid::new(10), 0);

    let f_eval = b.frame(FrameKind::Native, module, 0x1000, interp_role);
    b.symbolize(
        f_eval,
        module,
        &[LineInput {
            function: "_PyEval_EvalFrameDefault",
            file: None,
            line: 0,
            column: 0,
            declared: None,
            role: interp_role,
        }],
    );
    let f_py = b.interpreted(&InterpretedPlace {
        function: "ShopHandler.do_GET",
        file: Some("server.py"),
        line: 120,
        declared: None,
    });
    // Leaf-first: Python frame called through CPython interpreter frame.
    let stack = b.stack(&[f_py, f_eval]);
    b.sample(thread, 1_000, 5_000_000, stack, NONE);
    let cap = b.finish();
    let iv = TimeIntervalNs::new(0, 10_000).expect("iv");

    let code_prof =
        correlate_profile_for_interval_with_look(&cap, None, None, None, iv, Look::Code);
    let code_names: Vec<&str> = code_prof
        .tree
        .frames
        .iter()
        .map(|f| f.name.as_str())
        .collect();
    assert!(
        code_names.iter().any(|&n| n.contains("ShopHandler.do_GET")),
        "Look::Code must keep Python frames: {code_names:?}"
    );
    assert!(
        !code_names
            .iter()
            .any(|&n| n.contains("_PyEval_EvalFrameDefault")),
        "Look::Code must hide interpreter frames: {code_names:?}"
    );

    let native_prof =
        correlate_profile_for_interval_with_look(&cap, None, None, None, iv, Look::Native);
    let native_names: Vec<&str> = native_prof
        .tree
        .frames
        .iter()
        .map(|f| f.name.as_str())
        .collect();
    assert!(
        native_names
            .iter()
            .any(|&n| n.contains("_PyEval_EvalFrameDefault")),
        "Look::Native must include C/interpreter frames: {native_names:?}"
    );
}
