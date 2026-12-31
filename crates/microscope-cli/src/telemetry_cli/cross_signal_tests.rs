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
