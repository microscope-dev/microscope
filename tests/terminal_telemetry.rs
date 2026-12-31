//! End-to-end headless terminal UAT (`libghostty-vt` PTY, zero sleeps),
//! cross-signal drill-down, `service-health.json` panel rendering, live UDS
//! `GET /api/telemetry/status`, and `--selection-json` vs `--json` parity tests.

#[path = "support/ghostty_vt.rs"]
mod ghostty_vt;
mod support;

use std::collections::BTreeMap;
use std::io::BufWriter;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ghostty_vt::HeadlessTerm;
use microscope_cli::local_store::LocalStore;
use microscope_cli::microscope_telemetry::normalizer::{
    NormalizedBatch, TelemetryStats, TelemetryStatusSnapshot,
};
use microscope_cli::telemetry_cli::uds_server::UdsServerHandle;
use microscope_cli::telemetry_cli::visual::{
    DashboardPanelSpec, DashboardSpec, TelemetryView, TelemetryVisualController,
    render_dashboard_panel,
};
use microscope_cli::telemetry_cli::{
    QueryTarget, cross_signal::load_histogram_buckets, fetch_local_telemetry_status,
};
use microscope_data::capture::{CaptureRecorder, NONE};
use microscope_data::model::{Pid, Tid};
use microscope_data::object::{
    LogRecord, LogsChunk, MetricHistogramRecord, MetricSeriesRecord, MetricsChunk, SpanRecord,
    TelemetryMeta, TracesChunk, compute_series_hash,
};
use microscope_visual::{Selection, ThemeMode, TimeIntervalNs};
use support::microscope_bin;

const EPOCH_T: i128 = 1_700_000_000_000_000_000;
const EPOCH_T_END: i128 = EPOCH_T + 1_000_000_000;
const TRACE_ID_HEX: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const TRACE_ID_BYTES: [u8; 16] = [
    0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e, 0x47, 0x36,
];

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "microscope-term-telemetry-{tag}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn assert_no_escapes(bytes: &[u8], context: &str) {
    assert!(
        !bytes.contains(&0x1b),
        "{context}: unexpectedly emitted ESC bytes: {:?}",
        String::from_utf8_lossy(bytes)
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "constructs deterministic checkout fixture with histogram, spans, logs, and profile.usprof"
)]
fn build_checkout_fixture(run_dir: &Path) -> (PathBuf, PathBuf) {
    let db_path = run_dir.join("telemetry.duckdb");
    let profile_path = run_dir.join("profile.usprof");
    let t_i64 = i64::try_from(EPOCH_T).expect("epoch fits i64");
    let t_end_i64 = i64::try_from(EPOCH_T_END).expect("end fits i64");

    let store = LocalStore::open(&db_path).expect("open LocalStore");
    let meta = TelemetryMeta {
        agent: 1,
        number: 1,
        start_ns: t_i64,
        end_ns: t_end_i64,
        policy: 1,
        rules: "default".to_owned(),
        sanitizer_counts: Vec::new(),
    };

    let bounds = vec![50.0, 100.0, 250.0, 500.0, 1000.0];
    let series_id = compute_series_hash(
        "http_request_duration_ms",
        "checkout",
        "prod",
        "1.0.0",
        1,
        0,
        "histogram",
        &bounds,
        &BTreeMap::new(),
        &BTreeMap::new(),
    );
    let hist_series = MetricSeriesRecord {
        series: series_id,
        metric: "http_request_duration_ms".to_owned(),
        service: "checkout".to_owned(),
        env: "prod".to_owned(),
        version: "1.0.0".to_owned(),
        process: "checkout".to_owned(),
        container: String::new(),
        namespace: String::new(),
        kind: "histogram".to_owned(),
        unit: "ms".to_owned(),
        temporality: 1,
        monotonic: true,
        bounds: bounds.clone(),
        resource: BTreeMap::new(),
        attrs: BTreeMap::new(),
    };
    let hist_rec = MetricHistogramRecord {
        series: series_id,
        metric: "http_request_duration_ms".to_owned(),
        ts_ms: t_i64.div_euclid(1_000_000),
        count_increase: 14,
        sum_increase: 3_500.0,
        scale: i8::MIN,
        bounds,
        // Buckets: (0,50]=1, (50,100]=2, (100,250]=3, (250,500]=7, (500,1000]=1, (1000,+inf)=0
        counts_increase: vec![1, 2, 3, 7, 1, 0],
        zero_count_increase: 0,
        positive_offset: 0,
        negative_offset: 0,
        negative_counts_increase: Vec::new(),
    };

    let spans = vec![
        SpanRecord {
            ts_ns: t_i64 + 100_000_000,
            duration_ns: 380_000_000,
            trace_id: TRACE_ID_BYTES,
            span_id: 0x00f0_67aa_0ba9_02b7,
            parent_span_id: 0,
            pid: 101,
            tid: 1001,
            name: "POST /checkout".to_owned(),
            kind: 2,   // server
            status: 1, // ok
            status_message: String::new(),
            service: "checkout".to_owned(),
            env: "prod".to_owned(),
            version: "1.0.0".to_owned(),
            process: "checkout".to_owned(),
            container: String::new(),
            namespace: String::new(),
            scope: String::new(),
            resource: BTreeMap::new(),
            attrs: BTreeMap::new(),
            events: Vec::new(),
            links: Vec::new(),
        },
        SpanRecord {
            ts_ns: t_i64 + 50_000_000,
            duration_ns: 40_000_000,
            trace_id: [0u8; 16], // absent trace_id -> direct log link MUST be disabled
            span_id: 0x0000_0000_0000_0042,
            parent_span_id: 0,
            pid: 101,
            tid: 1001,
            name: "unlinked_err".to_owned(),
            kind: 2,   // server
            status: 2, // error
            status_message: "card declined".to_owned(),
            service: "checkout".to_owned(),
            env: "prod".to_owned(),
            version: "1.0.0".to_owned(),
            process: "checkout".to_owned(),
            container: String::new(),
            namespace: String::new(),
            scope: String::new(),
            resource: BTreeMap::new(),
            attrs: BTreeMap::new(),
            events: Vec::new(),
            links: Vec::new(),
        },
    ];

    let logs = vec![
        LogRecord {
            ts_ns: t_i64 + 150_000_000,
            observed_ts_ns: t_i64 + 150_000_000,
            trace_id: TRACE_ID_BYTES,
            span_id: 0x00f0_67aa_0ba9_02b7,
            pid: 101,
            tid: 1001,
            severity: 9, // INFO
            severity_text: "INFO".to_owned(),
            event: String::new(),
            body: "checkout charge authorized".to_owned(),
            service: "checkout".to_owned(),
            env: "prod".to_owned(),
            version: "1.0.0".to_owned(),
            process: "checkout".to_owned(),
            container: String::new(),
            namespace: String::new(),
            scope: String::new(),
            resource: BTreeMap::new(),
            attrs: BTreeMap::new(),
        },
        LogRecord {
            ts_ns: t_i64 + 250_000_000,
            observed_ts_ns: t_i64 + 250_000_000,
            trace_id: [0u8; 16], // absent trace_id -> direct trace link disabled
            span_id: 0,
            pid: 101,
            tid: 1001,
            severity: 17, // ERROR
            severity_text: "ERROR".to_owned(),
            event: String::new(),
            body: "\x1b[31mcard retry\x1b_Ga=T;\x1b\\\nline2\x07".to_owned(),
            service: "checkout".to_owned(),
            env: "prod".to_owned(),
            version: "1.0.0".to_owned(),
            process: "checkout".to_owned(),
            container: String::new(),
            namespace: String::new(),
            scope: String::new(),
            resource: BTreeMap::new(),
            attrs: BTreeMap::new(),
        },
    ];

    let batch = NormalizedBatch {
        project: Some("local".to_owned()),
        logs: Some(LogsChunk {
            meta: meta.clone(),
            records: logs,
        }),
        traces: Some(TracesChunk {
            meta: meta.clone(),
            spans,
        }),
        metrics: Some(MetricsChunk {
            meta,
            series: vec![hist_series],
            points: Vec::new(),
            histograms: vec![hist_rec],
        }),
        restart_gap: None,
    };
    let counts = store
        .ingest_batch(&batch, "checkout-host")
        .expect("ingest fixture batch");
    assert_eq!(counts.histograms, 1);
    assert_eq!(counts.spans, 2);
    assert_eq!(counts.logs, 2);
    drop(store);

    // Build deterministic profile.usprof:
    // (a) single in-range checkout sample at T + 200ms
    // (b) same-timestamp other-service sample at T + 200ms (MUST be excluded)
    // (c) exclusive-end T + 10^9 checkout sample (MUST be excluded)
    let mut rec = CaptureRecorder::new();
    let p_checkout = Pid::new(101);
    let p_other = Pid::new(202);
    let proc_checkout = rec.process(p_checkout, t_i64);
    rec.process_name(proc_checkout, "checkout");
    let t_checkout = rec.thread(p_checkout, Tid::new(1001), t_i64);
    rec.thread_name(t_checkout, "checkout-worker");

    let proc_other = rec.process(p_other, t_i64);
    rec.process_name(proc_other, "other-service");
    let t_other = rec.thread(p_other, Tid::new(2002), t_i64);
    rec.thread_name(t_other, "other-worker");

    let f_handle = rec.awaited("checkout_handle");
    let f_charge = rec.awaited("checkout_charge");
    let f_foreign = rec.awaited("foreign_worker");
    let f_end = rec.awaited("boundary_end_fn");

    let s_checkout = rec.stack(&[f_charge, f_handle]);
    let s_foreign = rec.stack(&[f_foreign]);
    let s_end = rec.stack(&[f_end]);

    rec.sample(
        t_checkout,
        t_i64 + 200_000_000,
        10_000_000,
        s_checkout,
        NONE,
    );
    rec.sample(t_other, t_i64 + 200_000_000, 90_000_000, s_foreign, NONE);
    rec.sample(t_checkout, t_end_i64, 50_000_000, s_end, NONE);

    let capture = rec.finish();
    let file = std::fs::File::create(&profile_path).expect("create profile.usprof");
    microscope_data::capture::file::write(&capture, BufWriter::new(file))
        .expect("write profile.usprof");

    (db_path, profile_path)
}

#[expect(
    clippy::too_many_lines,
    reason = "end-to-end zero-sleep PTY UAT covering checkout cross-signal drill-down, pause/resume, Esc stack, --selection-json parity, and --json stability"
)]
#[test]
fn checkout_cross_signal_pty_drilldown_selection_json_parity_and_json_unchanged() {
    let dir = temp_dir("checkout-e2e");
    let (db_path, profile_path) = build_checkout_fixture(&dir);
    let dir_s = dir.to_str().expect("utf8 run dir");
    let prof_s = profile_path.to_str().expect("utf8 profile path");
    let from_s = EPOCH_T.to_string();
    let to_s = EPOCH_T_END.to_string();
    let bin = microscope_bin();

    // 1. Drive compiled `microscope` binary in HeadlessTerm (zero sleeps):
    //    Histogram (250, 500] ms (7 obs) -> Enter -> 380ms waterfall span ->
    //    l -> trace-linked log -> Space pause/resume -> Esc -> waterfall ->
    //    c -> single in-range checkout CPU sample -> Esc -> Esc -> histogram -> q.
    let mut term = HeadlessTerm::new(110, 28, 18, 36, true);
    let saved_termios = term.slave_termios();
    let mut child = term
        .spawn(
            &bin,
            &[
                "metrics",
                "http_request_duration_ms",
                "--service",
                "checkout",
                "--run",
                dir_s,
                "--from",
                &from_s,
                "--to",
                &to_s,
                "--visual=interactive",
            ],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn metrics --visual=interactive");

    assert!(
        term.wait_until(
            |t| !t.is_primary_screen()
                && t.kitty_generation() >= 1
                && !t.placements().is_empty()
                && t.screen_text().contains("(250, 500] ms")
                && t.screen_text().contains("count=7"),
            Duration::from_secs(10)
        ),
        "timed out waiting for (250, 500] ms bucket (count=7); screen:\n{}",
        term.screen_text()
    );

    // Drill from (250, 500] ms latency bucket into 380 ms trace waterfall span.
    let gen_hist = term.kitty_generation();
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_ENTER,
        ghostty_vt::GHOSTTY_MODS_NONE,
        None,
    )
    .expect("Enter drill to waterfall");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_hist
                && t.screen_text().contains("waterfall")
                && t.screen_text().contains("POST /checkout")
                && t.screen_text().contains("380.0ms"),
            Duration::from_secs(5)
        ),
        "expected drill-down to 380ms POST /checkout waterfall; screen:\n{}",
        term.screen_text()
    );

    // Jump to trace-linked log (`l`).
    let gen_wf = term.kitty_generation();
    term.write_input(b"l").expect("l jump to linked logs");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_wf
                && t.screen_text().contains("logs")
                && t.screen_text().contains("checkout charge authorized"),
            Duration::from_secs(5)
        ),
        "expected trace-linked log view; screen:\n{}",
        term.screen_text()
    );

    // Exercise live-tail pause/resume via Space key.
    term.write_input(b" ").expect("Space pause");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("PAUSED"),
            Duration::from_secs(3)
        ),
        "expected PAUSED status badge; screen:\n{}",
        term.screen_text()
    );
    term.write_input(b" ").expect("Space resume");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("LIVE") && !t.screen_text().contains("PAUSED"),
            Duration::from_secs(3)
        ),
        "expected LIVE badge after resume; screen:\n{}",
        term.screen_text()
    );

    // Esc back-navigation pops from logs -> waterfall.
    let gen_logs = term.kitty_generation();
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_ESCAPE,
        ghostty_vt::GHOSTTY_MODS_NONE,
        None,
    )
    .expect("Esc back to waterfall");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_logs && t.screen_text().contains("POST /checkout"),
            Duration::from_secs(5)
        ),
        "expected Esc to pop back to waterfall; screen:\n{}",
        term.screen_text()
    );

    // Jump to correlated CPU profile (`c`): must show ONLY the single in-range checkout sample!
    let gen_wf2 = term.kitty_generation();
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_C,
        ghostty_vt::GHOSTTY_MODS_NONE,
        Some("c"),
    )
    .expect("c jump to CPU profile");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_wf2
                && t.screen_text().contains("profile")
                && t.screen_text().contains("samples=1"),
            Duration::from_secs(5)
        ),
        "expected correlated checkout CPU profile with samples=1; screen:\n{}",
        term.screen_text()
    );
    let prof_screen = term.screen_text();
    assert!(
        prof_screen.contains("checkout_handle") || prof_screen.contains("checkout_charge"),
        "expected checkout frame in profile readout, got:\n{prof_screen}"
    );
    assert!(
        !prof_screen.contains("foreign_worker") && !prof_screen.contains("boundary_end_fn"),
        "must exclude same-timestamp foreign service and exclusive-end samples:\n{prof_screen}"
    );

    // Esc back twice: profile -> waterfall -> histogram.
    let gen_prof = term.kitty_generation();
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_ESCAPE,
        ghostty_vt::GHOSTTY_MODS_NONE,
        None,
    )
    .expect("Esc to waterfall");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_prof && t.screen_text().contains("POST /checkout"),
            Duration::from_secs(5)
        ),
        "expected Esc back to waterfall"
    );
    let gen_wf3 = term.kitty_generation();
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_ESCAPE,
        ghostty_vt::GHOSTTY_MODS_NONE,
        None,
    )
    .expect("Esc to histogram");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_wf3 && t.screen_text().contains("(250, 500] ms"),
            Duration::from_secs(5)
        ),
        "expected Esc back to histogram"
    );

    // Quit cleanly and assert byte-for-byte termios restoration & primary screen.
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_Q,
        ghostty_vt::GHOSTTY_MODS_NONE,
        Some("q"),
    )
    .expect("q quit");
    let status = term.wait_for_exit(&mut child, Duration::from_secs(5));
    assert!(status.success(), "interactive metrics exited {status}");
    assert!(term.is_primary_screen(), "must restore primary screen");
    assert_eq!(term.slave_termios(), saved_termios, "must restore termios");

    // 2. Non-TTY `--selection-json` parity (zero escape bytes on piped stdout!).
    let sel_metrics = Command::new(&bin)
        .args([
            "metrics",
            "http_request_duration_ms",
            "--service",
            "checkout",
            "--run",
            dir_s,
            "--from",
            &from_s,
            "--to",
            &to_s,
            "--select",
            "(250, 500] ms",
            "--selection-json",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run metrics --selection-json");
    assert!(
        sel_metrics.status.success(),
        "metrics --selection-json failed: {}",
        String::from_utf8_lossy(&sel_metrics.stderr)
    );
    assert_no_escapes(&sel_metrics.stdout, "metrics --selection-json stdout");
    let parsed_bucket_sel: Selection =
        serde_json::from_slice(&sel_metrics.stdout).expect("parse bucket Selection JSON");
    assert_eq!(parsed_bucket_sel.view_id, "metrics.histogram");
    assert_eq!(parsed_bucket_sel.key, "(250, 500] ms");
    assert_eq!(
        parsed_bucket_sel.interval_ns,
        Some(TimeIntervalNs {
            from_ns: EPOCH_T,
            to_ns: EPOCH_T_END,
        })
    );
    assert!(
        parsed_bucket_sel
            .values
            .iter()
            .any(|v| v.label == "observations" && (v.value - 7.0).abs() < 1e-9)
    );
    assert!(
        parsed_bucket_sel
            .actions
            .iter()
            .any(|a| a.id == "drill.traces")
    );

    // Assert exact parity with TelemetryVisualController::active_selection()!
    let target = QueryTarget::LocalDuckDb {
        run_dir: dir.clone(),
        db_path,
        run_id: "checkout".to_owned(),
    };
    let iv = TimeIntervalNs::new(EPOCH_T, EPOCH_T_END).expect("interval");
    let buckets = load_histogram_buckets(&target, "http_request_duration_ms", Some("checkout"), iv)
        .expect("load buckets");
    let bucket_idx = buckets
        .iter()
        .position(|b| b.label == "(250, 500] ms")
        .expect("bucket index");
    let ctrl = TelemetryVisualController::new(
        target.clone(),
        TelemetryView::Histogram {
            buckets,
            selected: bucket_idx,
        },
    )
    .expect("init controller");
    assert_eq!(
        ctrl.active_selection(),
        Some(parsed_bucket_sel),
        "interactive active_selection must match --selection-json identically"
    );

    // Trace selection JSON: linked span has drill.logs + drill.profile; unlinked span disables drill.logs!
    let sel_linked_span = Command::new(&bin)
        .args([
            "traces",
            "--service",
            "checkout",
            "--run",
            dir_s,
            "--from",
            &from_s,
            "--to",
            &to_s,
            "--select",
            "POST /checkout",
            "--selection-json",
        ])
        .output()
        .expect("run linked span --selection-json");
    assert!(sel_linked_span.status.success());
    assert_no_escapes(&sel_linked_span.stdout, "linked span --selection-json");
    let linked_span: Selection =
        serde_json::from_slice(&sel_linked_span.stdout).expect("parse linked span Selection");
    assert!(linked_span.actions.iter().any(|a| a.id == "drill.logs"));
    assert!(linked_span.actions.iter().any(|a| a.id == "drill.profile"));

    let sel_unlinked_span = Command::new(&bin)
        .args([
            "traces",
            "--service",
            "checkout",
            "--run",
            dir_s,
            "--from",
            &from_s,
            "--to",
            &to_s,
            "--select",
            "unlinked_err",
            "--selection-json",
        ])
        .output()
        .expect("run unlinked span --selection-json");
    assert!(sel_unlinked_span.status.success());
    let unlinked_span: Selection =
        serde_json::from_slice(&sel_unlinked_span.stdout).expect("parse unlinked span Selection");
    assert!(
        !unlinked_span.actions.iter().any(|a| a.id == "drill.logs"),
        "direct log link MUST be disabled when trace_id is absent"
    );

    // Logs selection JSON: linked log enables drill.trace; unlinked log disables drill.trace & sanitizes C0/ESC!
    let sel_linked_log = Command::new(&bin)
        .args([
            "logs",
            "--service",
            "checkout",
            "--run",
            dir_s,
            "--from",
            &from_s,
            "--to",
            &to_s,
            "--select",
            TRACE_ID_HEX,
            "--selection-json",
        ])
        .output()
        .expect("run linked log --selection-json");
    assert!(sel_linked_log.status.success());
    assert_no_escapes(&sel_linked_log.stdout, "linked log --selection-json");
    let linked_log: Selection =
        serde_json::from_slice(&sel_linked_log.stdout).expect("parse linked log Selection");
    assert!(linked_log.actions.iter().any(|a| a.id == "drill.trace"));

    let sel_unlinked_log = Command::new(&bin)
        .args([
            "logs",
            "--service",
            "checkout",
            "--run",
            dir_s,
            "--from",
            &from_s,
            "--to",
            &to_s,
            "--select",
            "card retry",
            "--selection-json",
        ])
        .output()
        .expect("run unlinked log --selection-json");
    assert!(sel_unlinked_log.status.success());
    assert_no_escapes(&sel_unlinked_log.stdout, "unlinked log --selection-json");
    let unlinked_log: Selection =
        serde_json::from_slice(&sel_unlinked_log.stdout).expect("parse unlinked log Selection");
    assert!(
        !unlinked_log.actions.iter().any(|a| a.id == "drill.trace"),
        "direct trace link MUST be disabled when trace_id is absent"
    );
    assert!(
        !unlinked_log.title.as_deref().unwrap_or("").contains('\x1b'),
        "sanitized log title must contain zero ESC bytes"
    );

    // Profile `--selection-json` (non-TTY piped stdout, zero escape bytes).
    let sel_prof = Command::new(&bin)
        .args(["profile", prof_s, "--selection-json"])
        .output()
        .expect("run profile --selection-json");
    assert!(
        sel_prof.status.success(),
        "profile --selection-json failed: {}",
        String::from_utf8_lossy(&sel_prof.stderr)
    );
    assert_no_escapes(&sel_prof.stdout, "profile --selection-json");
    let prof_sel: Selection =
        serde_json::from_slice(&sel_prof.stdout).expect("parse profile Selection");
    assert_eq!(prof_sel.view_id, "profile.flame");

    // 3. Verify existing `--json` report schemas stay 100% unchanged!
    let json_metrics = Command::new(&bin)
        .args([
            "metrics",
            "http_request_duration_ms",
            "--service",
            "checkout",
            "--run",
            dir_s,
            "--from",
            &from_s,
            "--to",
            &to_s,
            "--json",
        ])
        .output()
        .expect("run metrics --json");
    assert!(json_metrics.status.success());
    let jm: serde_json::Value = serde_json::from_slice(&json_metrics.stdout).expect("metrics json");
    assert_eq!(jm["schema_version"], 1);
    assert_eq!(jm["table"], "histograms");
    assert!(jm["rows"].is_array());

    let json_traces = Command::new(&bin)
        .args([
            "traces",
            TRACE_ID_HEX,
            "--run",
            dir_s,
            "--from",
            &from_s,
            "--to",
            &to_s,
            "--json",
        ])
        .output()
        .expect("run traces <id> --json");
    assert!(json_traces.status.success());
    let jt: serde_json::Value = serde_json::from_slice(&json_traces.stdout).expect("trace json");
    assert_eq!(jt["schema_version"], 1);
    assert_eq!(jt["trace_id"], TRACE_ID_HEX);
    assert_eq!(jt["span_count"], 1);
    assert!(jt["spans"].is_array());
    assert!(jt["logs"].is_array());

    let json_logs = Command::new(&bin)
        .args([
            "logs",
            "--service",
            "checkout",
            "--run",
            dir_s,
            "--from",
            &from_s,
            "--to",
            &to_s,
            "--json",
        ])
        .output()
        .expect("run logs --json");
    assert!(json_logs.status.success());
    let jl: serde_json::Value = serde_json::from_slice(&json_logs.stdout).expect("logs json");
    assert_eq!(jl["schema_version"], 1);
    assert_eq!(jl["table"], "logs");
    assert!(jl["rows"].is_array());

    let json_prof = Command::new(&bin)
        .args(["profile", prof_s, "--json"])
        .output()
        .expect("run profile --json");
    assert!(json_prof.status.success());
    let jp: serde_json::Value = serde_json::from_slice(&json_prof.stdout).expect("profile json");
    assert!(jp.get("functions").is_some() || jp.get("total").is_some());

    // 4. Verify `service-health.json` panels render across series, latency-budget, events, summary, profile!
    let dash_path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("web/src/dashboards/service-health.json");
    let spec: DashboardSpec = serde_json::from_str(
        &std::fs::read_to_string(&dash_path).expect("read service-health.json"),
    )
    .expect("parse service-health.json");
    assert_eq!(spec.panels.len(), 8);
    for panel in &spec.panels {
        let (scene, sel) = render_dashboard_panel(
            &target,
            panel,
            iv,
            Some("checkout"),
            ThemeMode::Dark,
            800.0,
            260.0,
        )
        .unwrap_or_else(|e| panic!("panel {} failed: {e:#}", panel.id));
        assert!(
            scene.is_some(),
            "service-health panel `{}` ({}) should produce a ResolvedScene",
            panel.id,
            panel.view
        );
        assert!(
            sel.is_some(),
            "service-health panel `{}` ({}) should produce a Selection",
            panel.id,
            panel.view
        );
    }
    // Also exercise `latency` (`latency-budget`) and `stat` (`summary`) projections explicitly.
    let latency_panel = DashboardPanelSpec {
        id: "latency-budget".to_owned(),
        title: "Latency budget".to_owned(),
        width: 6,
        sql: Some(
            "SELECT time_bucket(ts, '1 minute') AS t, avg(duration) / 1000000.0 AS p95_ms \
             FROM spans WHERE service = 'checkout' GROUP BY t ORDER BY t"
                .to_owned(),
        ),
        profile: None,
        view: "latency".to_owned(),
        options: BTreeMap::from([("above".to_owned(), serde_json::json!(250.0))]),
    };
    let (lat_scene, _) = render_dashboard_panel(
        &target,
        &latency_panel,
        iv,
        Some("checkout"),
        ThemeMode::Dark,
        800.0,
        240.0,
    )
    .expect("latency-budget panel");
    assert!(
        lat_scene.is_some(),
        "latency-budget must render ResolvedScene"
    );

    let summary_panel = DashboardPanelSpec {
        id: "span-count".to_owned(),
        title: "Span count".to_owned(),
        width: 6,
        sql: Some("SELECT count(*) AS total FROM spans WHERE service = 'checkout'".to_owned()),
        profile: None,
        view: "stat".to_owned(),
        options: BTreeMap::new(),
    };
    let (sum_scene, _) = render_dashboard_panel(
        &target,
        &summary_panel,
        iv,
        Some("checkout"),
        ThemeMode::Dark,
        400.0,
        160.0,
    )
    .expect("summary stat panel");
    assert!(
        sum_scene.is_some(),
        "summary stat must render ResolvedScene"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn uds_telemetry_status_endpoint_reports_bounded_snapshot_and_unavailable_when_unattached() {
    let dir = temp_dir("uds-status");
    let sock_path = dir.join("query.sock");
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio runtime");

    let store = Arc::new(Mutex::new(
        LocalStore::open_in_memory().expect("in-memory duckdb"),
    ));
    let (updates_tx, _) = tokio::sync::broadcast::channel::<()>(8);

    // 1. Before attaching TelemetryStats, GET /api/telemetry/status returns 503 -> None ("unavailable").
    let server = rt
        .block_on(async { UdsServerHandle::spawn(&sock_path, Arc::clone(&store), updates_tx) })
        .expect("spawn UDS server");
    let target = QueryTarget::LocalUds {
        run_dir: dir.clone(),
        sock_path,
        run_id: "live".to_owned(),
    };
    assert_eq!(
        fetch_local_telemetry_status(&target),
        None,
        "unattached stats must report unavailable (None), never 0"
    );

    // 2. Attach TelemetryStats with retryable refusals, permanent drops, freshness, and occupancy.
    let stats = Arc::new(TelemetryStats::default());
    stats.set_receiver_status("otlp_http", "listening 127.0.0.1:4318");
    stats.record_refused("otlp_http", "queue_full", 9);
    stats.record_drop("otlp_http", "batch_exceeds_queue", 2);
    stats.record_truncation("normalizer", "log_body", 4);
    stats.record_accepted("otlp_http", Some("traces"), 1_700_000_000_000_000_000);
    stats.update_queue_occupancy(12, 1024);
    server.attach_telemetry_stats(Arc::clone(&stats));

    let snap: TelemetryStatusSnapshot =
        fetch_local_telemetry_status(&target).expect("fetch live status snapshot");
    assert_eq!(snap.total_refused(), 9);
    assert_eq!(snap.total_drops(), 2);
    assert_eq!(snap.total_truncations(), 4);
    assert_eq!(snap.queue_occupancy_label(), "12/1024");
    assert_eq!(snap.last_accepted_ns, Some(1_700_000_000_000_000_000));

    rt.block_on(server.stop());
    let _ = std::fs::remove_dir_all(&dir);
}
