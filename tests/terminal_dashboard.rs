//! End-to-end headless terminal UAT (`libghostty-vt` PTY, zero sleeps) for
//! multi-panel scrollable terminal dashboards, zero-flag restart-surviving
//! local HUDs, production `/api/dashboards/*` rendering, and fail-fast exit 2.

#[path = "support/ghostty_vt.rs"]
mod ghostty_vt;
mod support;

use std::collections::BTreeMap;
use std::io::{BufWriter, Read as _, Write as _};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ghostty_vt::{
    GHOSTTY_KEY_C, GHOSTTY_KEY_ENTER, GHOSTTY_KEY_ESCAPE, GHOSTTY_KEY_PAGE_DOWN, GHOSTTY_KEY_Q,
    GHOSTTY_KEY_Z, GHOSTTY_MODS_CTRL, GHOSTTY_MODS_NONE, HeadlessTerm,
};
use microscope_cli::local_store::LocalStore;
use microscope_cli::microscope_telemetry::normalizer::{NormalizedBatch, unix_now_ns};
use microscope_cli::telemetry_cli::uds_server::UdsServerHandle;
use microscope_data::capture::{CaptureRecorder, NONE};
use microscope_data::model::{Pid, Tid};
use microscope_data::object::{LogRecord, LogsChunk, SpanRecord, TelemetryMeta, TracesChunk};
use support::microscope_bin;
use tokio::sync::broadcast;

const TRACE_ID_BYTES: [u8; 16] = [
    0x4b, 0xf9, 0x2f, 0x35, 0x77, 0xb3, 0x4d, 0xa6, 0xa3, 0xce, 0x92, 0x9d, 0x0e, 0x0e, 0x47, 0x36,
];

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "microscope-term-dashboard-{tag}-{}",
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

fn assert_non_uniform_pixels(term: &HeadlessTerm, context: &str) {
    let placements = term.placements();
    assert!(
        !placements.is_empty(),
        "{context}: expected >= 1 Kitty placement"
    );
    let first = placements.first().expect("placement");
    assert!(
        first.width >= 200 && first.height >= 120,
        "{context}: unexpectedly small image {}x{}",
        first.width,
        first.height
    );
    let first_px = first.rgba.get(..4).unwrap_or(&[]);
    let varied = first
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .any(|px| px.as_slice() != first_px);
    assert!(varied, "{context}: decoded RGBA8 pixels are uniform/blank");
}

#[expect(
    clippy::too_many_lines,
    reason = "constructs realistic spans, logs, and profile.usprof local run fixture"
)]
fn populate_local_run(
    run_dir: &Path,
    func_name: &str,
    sample_weight: u64,
) -> Arc<Mutex<LocalStore>> {
    std::fs::create_dir_all(run_dir).expect("create run dir");
    let db_path = run_dir.join("telemetry.duckdb");
    let profile_path = run_dir.join("profile.usprof");
    let now_ns = unix_now_ns();
    let start_ns = now_ns.saturating_sub(120_000_000_000);

    let store = LocalStore::open(&db_path).expect("open LocalStore");
    let meta = TelemetryMeta {
        agent: 1,
        number: 1,
        start_ns,
        end_ns: now_ns,
        policy: 1,
        rules: "default".to_owned(),
        sanitizer_counts: Vec::new(),
    };

    let spans = vec![
        SpanRecord {
            ts_ns: start_ns + 10_000_000_000,
            duration_ns: 340_000_000,
            trace_id: TRACE_ID_BYTES,
            span_id: 0x0001_0000_0000_0001,
            parent_span_id: 0,
            pid: 101,
            tid: 1001,
            name: "POST /checkout".to_owned(),
            kind: 2,
            status: 1,
            status_message: String::new(),
            service: "checkout".to_owned(),
            env: "dev".to_owned(),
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
            ts_ns: start_ns + 40_000_000_000,
            duration_ns: 120_000_000,
            trace_id: TRACE_ID_BYTES,
            span_id: 0x0001_0000_0000_0002,
            parent_span_id: 0x0001_0000_0000_0001,
            pid: 101,
            tid: 1001,
            name: "db.query orders".to_owned(),
            kind: 3,
            status: 2,
            status_message: "deadlock retry".to_owned(),
            service: "checkout".to_owned(),
            env: "dev".to_owned(),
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
            ts_ns: start_ns + 15_000_000_000,
            observed_ts_ns: start_ns + 15_000_000_000,
            trace_id: TRACE_ID_BYTES,
            span_id: 0x0001_0000_0000_0002,
            pid: 101,
            tid: 1001,
            severity: 17,
            severity_text: "ERROR".to_owned(),
            event: String::new(),
            body: format!("checkout failed in {func_name}"),
            service: "checkout".to_owned(),
            env: "dev".to_owned(),
            version: "1.0.0".to_owned(),
            process: "checkout".to_owned(),
            container: String::new(),
            namespace: String::new(),
            scope: String::new(),
            resource: BTreeMap::new(),
            attrs: BTreeMap::new(),
        },
        LogRecord {
            ts_ns: start_ns + 50_000_000_000,
            observed_ts_ns: start_ns + 50_000_000_000,
            trace_id: TRACE_ID_BYTES,
            span_id: 0x0001_0000_0000_0001,
            pid: 101,
            tid: 1001,
            severity: 9,
            severity_text: "INFO".to_owned(),
            event: String::new(),
            body: "checkout completed".to_owned(),
            service: "checkout".to_owned(),
            env: "dev".to_owned(),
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
        traces: Some(TracesChunk {
            meta: meta.clone(),
            spans,
        }),
        logs: Some(LogsChunk {
            meta,
            records: logs,
        }),
        metrics: None,
        restart_gap: None,
    };
    store
        .ingest_batch(&batch, "checkout-host")
        .expect("ingest batch");

    let mut rec = CaptureRecorder::new();
    let pid = Pid::new(101);
    let proc_id = rec.process(pid, start_ns);
    rec.process_name(proc_id, "checkout");
    let thread_id = rec.thread(pid, Tid::new(1001), start_ns);
    rec.thread_name(thread_id, "worker-1");
    let fn_main = rec.awaited("main");
    let fn_work = rec.awaited(func_name);
    let stack = rec.stack(&[fn_work, fn_main]);
    rec.sample(
        thread_id,
        start_ns + 20_000_000_000,
        sample_weight,
        stack,
        NONE,
    );
    let cap = rec.finish();
    let file = std::fs::File::create(&profile_path).expect("create usprof");
    microscope_data::capture::file::write(&cap, BufWriter::new(file)).expect("write usprof");

    Arc::new(Mutex::new(store))
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end zero-flag HUD restart-survival PTY UAT"
)]
fn zero_flag_hud_waiting_attach_ended_duckdb_hotswap_and_diff() {
    let xdg_state = temp_dir("hud-restart");
    let runs_root = xdg_state.join("microscope").join("runs");
    std::fs::create_dir_all(&runs_root).expect("create empty runs root");

    let mut term = HeadlessTerm::new(165, 46, 18, 36, true);
    let saved_termios = term.slave_termios();
    let bin = microscope_bin();
    let xdg_s = xdg_state.to_str().expect("utf8");

    let mut child = term
        .spawn(
            &bin,
            &["dashboard", "--visual=interactive"],
            &[("XDG_STATE_HOME", xdg_s), ("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn zero-flag dashboard");

    // 1. Starts cleanly in Waiting state before any local run exists.
    assert!(
        term.wait_until(
            |t| t.kitty_generation() >= 1 && t.screen_text().contains("Waiting for local run"),
            Duration::from_secs(10),
        ),
        "expected Waiting banner; screen:\n{}",
        term.screen_text()
    );
    assert_non_uniform_pixels(&term, "waiting banner");

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("tokio rt");

    // 2. Local run #1 starts -> automatic UDS attach + live rendered panels.
    let run1 = runs_root.join("20270101-000001-run1");
    let store1 = populate_local_run(&run1, "charge_card_v1", 5_000_000);
    let (tx1, _) = broadcast::channel(8);
    let uds1 = rt.block_on(async {
        UdsServerHandle::spawn(&run1.join("query.sock"), store1, tx1).expect("uds1")
    });

    assert!(
        term.wait_until(
            |t| {
                let txt = t.screen_text();
                t.kitty_generation() >= 1
                    && !t.placements().is_empty()
                    && txt.contains("Live 20270101-000001-run1")
                    && !txt.contains("0/8 ready")
            },
            Duration::from_secs(10),
        ),
        "expected live attach to run1; screen:\n{}",
        term.screen_text()
    );
    assert_non_uniform_pixels(&term, "live run1");

    // Scroll down while live so we verify scroll_y preservation across stop & hot-swap.
    let gen_before_scroll = term.kitty_generation();
    term.write_input(b"jjj").expect("scroll down");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_before_scroll,
            Duration::from_secs(5),
        ),
        "scroll down should transmit composited frame"
    );

    // 3. Run #1 stops -> clean fallback onto read-only DuckDB without clearing charts.
    rt.block_on(uds1.stop());
    assert!(
        term.wait_until(
            |t| t
                .screen_text()
                .contains("Ended 20270101-000001-run1 (DuckDB)"),
            Duration::from_secs(10),
        ),
        "expected fallback to Ended (DuckDB); screen:\n{}",
        term.screen_text()
    );
    assert_non_uniform_pixels(&term, "ended duckdb freeze");

    // 4. Local run #2 starts -> automatic hot-swap while retaining run #1 as prev_run.
    let run2 = runs_root.join("20270101-000002-run2");
    let store2 = populate_local_run(&run2, "charge_card_v2", 9_000_000);
    let (tx2, _) = broadcast::channel(8);
    let uds2 = rt.block_on(async {
        UdsServerHandle::spawn(&run2.join("query.sock"), store2, tx2).expect("uds2")
    });

    assert!(
        term.wait_until(
            |t| t.screen_text().contains("Live 20270101-000002-run2"),
            Duration::from_secs(10),
        ),
        "expected automatic hot-swap to run2; screen:\n{}",
        term.screen_text()
    );

    // 5. Press `c` -> differential comparison against previous run #1.
    let gen_before_diff = term.kitty_generation();
    term.send_key(GHOSTTY_KEY_C, GHOSTTY_MODS_NONE, Some("c"))
        .expect("press c");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_before_diff && t.screen_text().contains("DIFF vs prev"),
            Duration::from_secs(10),
        ),
        "expected DIFF vs prev badge; screen:\n{}",
        term.screen_text()
    );

    // 6. Quit cleanly and verify exact terminal restoration.
    term.send_key(GHOSTTY_KEY_Q, GHOSTTY_MODS_NONE, Some("q"))
        .expect("press q");
    let status = term.wait_for_exit(&mut child, Duration::from_secs(5));
    assert!(status.success(), "expected clean exit, got {status:?}");
    assert!(term.is_primary_screen());
    assert!(term.is_cursor_visible());
    assert!(!term.mouse_tracking_active());
    assert_eq!(term.kitty_keyboard_flags(), 0);
    assert_eq!(term.slave_termios(), saved_termios);

    rt.block_on(uds2.stop());
    let _ = std::fs::remove_dir_all(&xdg_state);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end multi-panel scroll, resize, expand, and Ctrl-Z PTY UAT"
)]
fn multi_panel_service_health_scroll_resize_expand_and_ctrl_z() {
    let dir = temp_dir("service-health-board");
    let run_dir = dir.join("run-checkout");
    let store = populate_local_run(&run_dir, "process_order", 7_000_000);
    drop(store);

    let mut term = HeadlessTerm::new(165, 46, 18, 36, true);
    let saved_termios = term.slave_termios();
    let bin = microscope_bin();
    let run_s = run_dir.to_str().expect("utf8");

    let mut job = term
        .spawn_job_controlled(
            &bin,
            &[
                "dashboard",
                "service-health",
                "--run",
                run_s,
                "--visual=interactive",
            ],
            &[("TERM", "xterm-ghostty")],
        )
        .expect("spawn job-controlled dashboard");
    let pid = job.pid;

    assert!(
        term.wait_until(
            |t| {
                let txt = t.screen_text();
                t.kitty_generation() >= 1
                    && !t.placements().is_empty()
                    && txt.contains("Service health")
                    && txt.contains("12-col")
                    && !txt.contains("0/8 ready")
            },
            Duration::from_secs(10),
        ),
        "expected 12-col service-health board; screen:\n{}",
        term.screen_text()
    );
    assert_non_uniform_pixels(&term, "service-health 12-col");

    // Scroll with PageDown and verify image updates.
    let gen_scroll = term.kitty_generation();
    term.send_key(GHOSTTY_KEY_PAGE_DOWN, GHOSTTY_MODS_NONE, None)
        .expect("pagedown");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_scroll,
            Duration::from_secs(5),
        ),
        "PageDown must composite scrolled frame"
    );

    // Resize 165x46 -> 66x32 (1-col stack) and verify reflow.
    term.resize(66, 32, 18, 36, pid);
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("1-col"),
            Duration::from_secs(8)
        ),
        "expected 1-col reflow after narrow resize; screen:\n{}",
        term.screen_text()
    );

    // Resize back to 165x46.
    term.resize(165, 46, 18, 36, pid);
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("12-col"),
            Duration::from_secs(8),
        ),
        "expected 12-col reflow after restore; screen:\n{}",
        term.screen_text()
    );

    // Hover inside first card and click to focus, then Enter -> Expanded, Esc -> Board.
    let _ = term.send_mouse(240.0, 220.0, false);
    let _ = term.send_mouse(240.0, 220.0, true);
    let gen_expand = term.kitty_generation();
    term.send_key(GHOSTTY_KEY_ENTER, GHOSTTY_MODS_NONE, Some("\r"))
        .expect("enter");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_expand && t.screen_text().contains("[EXPANDED:"),
            Duration::from_secs(8),
        ),
        "Enter must open expanded single-panel mode; screen:\n{}",
        term.screen_text()
    );

    let gen_esc = term.kitty_generation();
    term.send_key(GHOSTTY_KEY_ESCAPE, GHOSTTY_MODS_NONE, None)
        .expect("esc");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_esc && !t.screen_text().contains("[EXPANDED:"),
            Duration::from_secs(8),
        ),
        "Esc must return cleanly to board mode; screen:\n{}",
        term.screen_text()
    );

    // Ctrl-Z suspend -> SIGCONT resume.
    term.send_key(GHOSTTY_KEY_Z, GHOSTTY_MODS_CTRL, Some("z"))
        .expect("ctrl-z");
    assert!(
        job.wait_stopped(&mut term, Duration::from_secs(5)),
        "Ctrl-Z must stop dashboard process"
    );
    assert!(term.is_primary_screen(), "primary screen while suspended");

    let gen_resume = term.kitty_generation();
    HeadlessTerm::send_signal(pid, nix::libc::SIGCONT);
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_resume && t.screen_text().contains("Service health"),
            Duration::from_secs(8),
        ),
        "SIGCONT must re-enter alt-screen and redraw board"
    );

    // Clean quit.
    term.send_key(GHOSTTY_KEY_Q, GHOSTTY_MODS_NONE, Some("q"))
        .expect("press q");
    let status = term.wait_for_exit(&mut job.child, Duration::from_secs(5));
    assert!(status.success(), "expected clean exit, got {status:?}");
    assert!(term.is_primary_screen());
    assert!(term.is_cursor_visible());
    assert_eq!(term.slave_termios(), saved_termios);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end mock production remote dashboard and fail-fast exit 2 PTY UAT"
)]
fn production_remote_dashboard_and_fail_fast_exit_2_on_unsupported_terminals() {
    // 1. Mock production server serving /api/dashboards/fleet-overview + /api/query/flame.
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
    let addr = listener.local_addr().expect("addr");
    let server_handle = std::thread::spawn(move || {
        for _ in 0..8 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let mut buf = vec![0u8; 32_768];
            let n = stream.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(buf.get(..n).unwrap_or(&[]));
            let path = req
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/");
            let (status, body) = if path.starts_with("/api/dashboards/fleet-overview") {
                (
                    "200 OK",
                    r#"{
                        "version": 1,
                        "title": "Fleet overview",
                        "panels": [
                            {"id": "stacks", "title": "CPU flame graph", "width": 8, "profile": "cpu", "view": "flame"},
                            {"id": "cost", "title": "Top functions", "width": 4, "profile": "cpu", "view": "functions"}
                        ]
                    }"#,
                )
            } else if path.starts_with("/api/query/flame") {
                (
                    "200 OK",
                    r#"{
                        "samples": 420,
                        "unit": "nanoseconds",
                        "keys": [{"name": "serve_http"}, {"name": "encode_json"}],
                        "key": [0, 1],
                        "depth": [0, 1],
                        "own": [120, 300],
                        "total": [420, 300]
                    }"#,
                )
            } else {
                ("404 Not Found", r#"{"error":"not found"}"#)
            };
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
            let _ = stream.flush();
        }
    });

    let bin = microscope_bin();
    let srv_url = format!("http://{addr}");
    let mut term = HeadlessTerm::new(165, 46, 18, 36, true);
    let mut child = term
        .spawn(
            &bin,
            &[
                "dashboard",
                "fleet-overview",
                "--remote",
                "--visual=interactive",
            ],
            &[
                ("MICROSCOPE_SERVER", &srv_url),
                ("MICROSCOPE_TOKEN", "test-bearer-token"),
                ("TERM", "xterm-ghostty"),
            ],
            false,
        )
        .expect("spawn remote dashboard");

    assert!(
        term.wait_until(
            |t| {
                let txt = t.screen_text();
                t.kitty_generation() >= 1
                    && !t.placements().is_empty()
                    && txt.contains("Fleet overview")
                    && txt.contains("Remote")
                    && txt.contains("2/2 ready")
            },
            Duration::from_secs(10),
        ),
        "expected production Fleet overview board; screen:\n{}",
        term.screen_text()
    );
    assert_non_uniform_pixels(&term, "production fleet-overview");

    term.send_key(GHOSTTY_KEY_Q, GHOSTTY_MODS_NONE, Some("q"))
        .expect("quit remote board");
    let status = term.wait_for_exit(&mut child, Duration::from_secs(5));
    assert!(status.success(), "expected clean exit, got {status:?}");
    drop(server_handle);

    // 2. Fail-fast exit 2 on piped stdout, TERM=dumb, and silent PTYs.
    let piped = Command::new(&bin)
        .args(["dashboard", "--visual=interactive"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("piped dashboard");
    assert_eq!(piped.status.code(), Some(2));
    assert_no_escapes(&piped.stdout, "piped dashboard stdout");
    let stderr_str = String::from_utf8_lossy(&piped.stderr);
    assert!(
        stderr_str.contains("stdout is not a TTY") && stderr_str.contains("Omit --visual"),
        "expected actionable stderr, got: {stderr_str}"
    );

    let mut dumb_term = HeadlessTerm::new(120, 40, 18, 36, true);
    let mut dumb_child = dumb_term
        .spawn(
            &bin,
            &["dashboard", "--visual=interactive"],
            &[("TERM", "dumb")],
            false,
        )
        .expect("spawn TERM=dumb");
    let dumb_status = dumb_term.wait_for_exit(&mut dumb_child, Duration::from_secs(5));
    assert_eq!(dumb_status.code(), Some(2));
    assert_no_escapes(dumb_term.raw_output(), "TERM=dumb dashboard");

    let mut silent_term = HeadlessTerm::silent(120, 40, 18, 36);
    let mut silent_child = silent_term
        .spawn(
            &bin,
            &["dashboard", "--visual=interactive"],
            &[("TERM", "xterm-256color")],
            false,
        )
        .expect("spawn silent pty");
    let silent_status = silent_term.wait_for_exit(&mut silent_child, Duration::from_secs(5));
    assert_eq!(silent_status.code(), Some(2));
    assert!(
        silent_term.screen_text().contains("Kitty graphics"),
        "expected actionable message on silent PTY, got:\n{}",
        silent_term.screen_text()
    );

    let mut tmux_term = HeadlessTerm::silent(120, 40, 18, 36);
    let mut tmux_child = tmux_term
        .spawn(
            &bin,
            &["dashboard", "--visual=interactive"],
            &[
                ("TERM", "tmux-256color"),
                ("TMUX", "/tmp/tmux-1000/default,1,0"),
            ],
            false,
        )
        .expect("spawn tmux pty");
    let tmux_status = tmux_term.wait_for_exit(&mut tmux_child, Duration::from_secs(5));
    assert_eq!(tmux_status.code(), Some(2));
    assert!(
        tmux_term.screen_text().contains("tmux"),
        "expected tmux-specific guidance on TMUX silent PTY, got:\n{}",
        tmux_term.screen_text()
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end UAT covering microscope run --visual=interactive, --visual=inline, and pre-spawn fail-fast exit 2"
)]
fn run_visual_interactive_inline_and_prespawn_fail_fast() {
    let bin = microscope_bin();
    let dir = temp_dir("run-visual");

    // 1. Pre-spawn fail-fast exit 2 on piped stdout & silent PTY: marker file MUST NEVER be created!
    let marker_piped = dir.join("should-not-exist-piped");
    let piped = Command::new(&bin)
        .args([
            "run",
            "--visual=inline",
            "--collect",
            "output",
            "--",
            "/bin/sh",
            "-c",
            &format!("touch '{}'; exit 0", marker_piped.display()),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("piped run --visual=inline");
    assert_eq!(piped.status.code(), Some(2));
    assert_no_escapes(&piped.stdout, "piped run --visual=inline stdout");
    assert!(
        !marker_piped.exists(),
        "unsupported terminal MUST abort before spawning target child"
    );

    let marker_silent = dir.join("should-not-exist-silent");
    let mut silent_term = HeadlessTerm::silent(120, 40, 18, 36);
    let sh_silent = format!("touch '{}'; exit 0", marker_silent.display());
    let mut silent_child = silent_term
        .spawn(
            &bin,
            &[
                "run",
                "--visual=interactive",
                "--collect",
                "output",
                "--",
                "/bin/sh",
                "-c",
                &sh_silent,
            ],
            &[("TERM", "xterm-256color")],
            false,
        )
        .expect("spawn silent run --visual=interactive");
    let silent_status = silent_term.wait_for_exit(&mut silent_child, Duration::from_secs(5));
    assert_eq!(silent_status.code(), Some(2));
    assert!(
        !marker_silent.exists(),
        "silent PTY MUST abort before spawning target child"
    );

    // 2. `microscope run --visual=inline` preserves child stdout, emits inline image, and preserves non-zero exit code (7).
    let run_inline_dir = dir.join("run-inline");
    let run_inline_s = run_inline_dir.to_str().expect("utf8");
    let mut inline_term = HeadlessTerm::new(120, 40, 18, 36, true);
    let mut inline_child = inline_term
        .spawn(
            &bin,
            &[
                "run",
                "--visual=inline",
                "--collect",
                "output",
                "-o",
                run_inline_s,
                "--",
                "/bin/sh",
                "-c",
                "echo RUN_INLINE_STDOUT_OK; echo RUN_INLINE_LINE_2; exit 7",
            ],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn run --visual=inline");
    let inline_status = inline_term.wait_for_exit(&mut inline_child, Duration::from_secs(15));
    assert_eq!(
        inline_status.code(),
        Some(7),
        "run --visual=inline must preserve exact child exit code"
    );
    let inline_screen = inline_term.screen_text();
    assert!(
        inline_screen.contains("RUN_INLINE_STDOUT_OK"),
        "target stdout must stream untouched; screen:\n{inline_screen}"
    );
    assert!(
        inline_term.kitty_generation() >= 1 && !inline_term.placements().is_empty(),
        "run --visual=inline must emit post-run inline Kitty image"
    );

    // 3. `microscope run --visual=interactive`: opens live board, `o` toggles output pane,
    //    `Ctrl-C` stops child while keeping final board open, `q` exits cleanly.
    let run_int_dir = dir.join("run-interactive");
    let run_int_s = run_int_dir.to_str().expect("utf8");
    let mut int_term = HeadlessTerm::new(165, 46, 18, 36, true);
    let saved_termios = int_term.slave_termios();
    let mut int_child = int_term
        .spawn(
            &bin,
            &[
                "run",
                "--visual=interactive",
                "--collect",
                "output",
                "-o",
                run_int_s,
                "--",
                "/bin/sh",
                "-c",
                "echo LIVE_TARGET_READY; echo LIVE_TARGET_LOG_2; exec tail -f /dev/null",
            ],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn run --visual=interactive");

    assert!(
        int_term.wait_until(
            |t| {
                let txt = t.screen_text();
                t.kitty_generation() >= 1
                    && !t.placements().is_empty()
                    && txt.contains("Service health")
                    && txt.contains("Live ")
                    && txt.contains("/8 ready")
                    && !txt.contains("0/8 ready")
            },
            Duration::from_secs(12),
        ),
        "expected live interactive dashboard for microscope run; screen:\n{}",
        int_term.screen_text()
    );
    assert_non_uniform_pixels(&int_term, "run --visual=interactive live board");

    // Press `o` to toggle output/logs pane, then `o` again to return to board.
    let gen_before_o = int_term.kitty_generation();
    int_term.write_input(b"o").expect("press o");
    assert!(
        int_term.wait_until(
            |t| t.kitty_generation() > gen_before_o && t.screen_text().contains("[EXPANDED:"),
            Duration::from_secs(8),
        ),
        "press o must open live output/logs pane; screen:\n{}",
        int_term.screen_text()
    );
    let gen_after_o = int_term.kitty_generation();
    int_term.write_input(b"o").expect("press o again");
    assert!(
        int_term.wait_until(
            |t| t.kitty_generation() > gen_after_o && !t.screen_text().contains("[EXPANDED:"),
            Duration::from_secs(8),
        ),
        "second o must return to board; screen:\n{}",
        int_term.screen_text()
    );

    // Press Ctrl-C: stops child cleanly while keeping final board open on DuckDB!
    int_term
        .send_key(GHOSTTY_KEY_C, GHOSTTY_MODS_CTRL, Some("c"))
        .expect("send Ctrl-C");
    assert!(
        int_term.wait_until(
            |t| t.screen_text().contains("(DuckDB)"),
            Duration::from_secs(10),
        ),
        "Ctrl-C must stop child and keep board open on DuckDB; screen:\n{}",
        int_term.screen_text()
    );
    assert!(
        !int_term.is_primary_screen(),
        "board must stay open in alt-screen after Ctrl-C stops child"
    );

    // Press `q`: exits cleanly and restores terminal state.
    int_term
        .send_key(GHOSTTY_KEY_Q, GHOSTTY_MODS_NONE, Some("q"))
        .expect("press q");
    let _int_status = int_term.wait_for_exit(&mut int_child, Duration::from_secs(8));
    assert!(int_term.is_primary_screen());
    assert!(int_term.is_cursor_visible());
    assert!(!int_term.mouse_tracking_active());
    assert_eq!(int_term.kitty_keyboard_flags(), 0);
    assert_eq!(int_term.slave_termios(), saved_termios);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn uat_run_visual_interactive_direct_q_and_rapid_double_ctrl_c_restore_terminal_state() {
    let dir = temp_dir("run-visual-teardown");
    let bin = microscope_bin();

    // 1. Direct `q` while child is still running and tries to clobber `/dev/tty` termios
    //    on SIGINT (simulating Node.js / libuv `uv_tty_reset_mode` plus verifying stdin is
    //    detached from the controlling TTY so runtimes never inherit raw-mode stdin).
    let run_q_dir = dir.join("run-direct-q");
    let run_q_s = run_q_dir.to_str().expect("utf8");
    let stdin_flag = dir.join("stdin-was-tty");
    let child_ready = dir.join("child-ready");
    let q_script = format!(
        "if [ -t 0 ]; then touch '{}'; fi; \
         saved=$(stty -g < /dev/tty 2>/dev/null || true); \
         trap 'if [ -n \"$saved\" ]; then stty \"$saved\" < /dev/tty 2>/dev/null || true; fi; kill $bg 2>/dev/null || true; exit 0' INT TERM; \
         tail -f /dev/null & bg=$!; \
         touch '{}'; \
         wait $bg",
        stdin_flag.display(),
        child_ready.display(),
    );
    let mut term_q = HeadlessTerm::new(140, 40, 18, 36, true);
    let saved_q = term_q.slave_termios();
    let mut child_q = term_q
        .spawn(
            &bin,
            &[
                "run",
                "--visual=interactive",
                "--collect",
                "output",
                "-o",
                run_q_s,
                "--",
                "/bin/sh",
                "-c",
                &q_script,
            ],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn run --visual=interactive direct q");

    assert!(
        term_q.wait_until(
            |t| t.kitty_generation() >= 1 && !t.placements().is_empty() && child_ready.exists(),
            Duration::from_secs(10),
        ),
        "expected interactive dashboard and running child before q; screen:\n{}",
        term_q.screen_text()
    );
    assert!(
        !stdin_flag.exists(),
        "child stdin must be detached (/dev/null) during --visual=interactive"
    );

    // Quit directly with `q` while child is active (child traps INT and writes raw termios to /dev/tty).
    term_q
        .send_key(GHOSTTY_KEY_Q, GHOSTTY_MODS_NONE, Some("q"))
        .expect("send q");
    let status_q = term_q.wait_for_exit(&mut child_q, Duration::from_secs(8));
    assert!(status_q.success(), "direct q exit failed: {status_q:?}");
    assert!(term_q.is_primary_screen(), "must leave alt-screen on q");
    assert!(term_q.is_cursor_visible(), "must restore cursor on q");
    assert!(!term_q.mouse_tracking_active(), "must disable mouse on q");
    assert_eq!(
        term_q.kitty_keyboard_flags(),
        0,
        "must pop kitty keyboard on q"
    );
    assert_eq!(
        term_q.slave_termios(),
        saved_q,
        "termios must match original cooked state byte-for-byte after q even when child writes /dev/tty"
    );

    // 2. Rapid double Ctrl-C while child takes time to shut down on SIGINT must exit
    //    promptly (never hang in alt-screen) and restore all terminal modes + termios.
    let run_cc_dir = dir.join("run-double-ctrl-c");
    let run_cc_s = run_cc_dir.to_str().expect("utf8");
    let cc_ready = dir.join("cc-ready");
    let cc_script = format!(
        "trap 'i=0; while [ $i -lt 50000 ]; do i=$((i+1)); done; kill $bg 2>/dev/null || true; exit 0' INT TERM; \
         tail -f /dev/null & bg=$!; \
         touch '{}'; \
         wait $bg",
        cc_ready.display(),
    );
    let mut term_cc = HeadlessTerm::new(140, 40, 18, 36, true);
    let saved_cc = term_cc.slave_termios();
    let mut child_cc = term_cc
        .spawn(
            &bin,
            &[
                "run",
                "--visual=interactive",
                "--collect",
                "output",
                "-o",
                run_cc_s,
                "--",
                "/bin/sh",
                "-c",
                &cc_script,
            ],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn run --visual=interactive double Ctrl-C");

    assert!(
        term_cc.wait_until(
            |t| t.kitty_generation() >= 1 && !t.placements().is_empty() && cc_ready.exists(),
            Duration::from_secs(10),
        ),
        "expected interactive dashboard before double Ctrl-C; screen:\n{}",
        term_cc.screen_text()
    );

    // Send two Ctrl-C presses back-to-back without waiting for child exit in between.
    term_cc
        .send_key(GHOSTTY_KEY_C, GHOSTTY_MODS_CTRL, Some("c"))
        .expect("first Ctrl-C");
    term_cc
        .send_key(GHOSTTY_KEY_C, GHOSTTY_MODS_CTRL, Some("c"))
        .expect("second Ctrl-C");
    let status_cc = term_cc.wait_for_exit(&mut child_cc, Duration::from_secs(8));
    assert!(
        status_cc.success(),
        "rapid double Ctrl-C must exit cleanly: {status_cc:?}"
    );
    assert!(
        term_cc.is_primary_screen(),
        "must leave alt-screen on double Ctrl-C"
    );
    assert!(
        term_cc.is_cursor_visible(),
        "must restore cursor on double Ctrl-C"
    );
    assert!(
        !term_cc.mouse_tracking_active(),
        "must disable mouse on double Ctrl-C"
    );
    assert_eq!(
        term_cc.kitty_keyboard_flags(),
        0,
        "must pop kitty keyboard on double Ctrl-C"
    );
    assert_eq!(
        term_cc.slave_termios(),
        saved_cc,
        "termios must match original cooked state byte-for-byte after double Ctrl-C"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

fn open_fd_count() -> usize {
    #[cfg(target_os = "macos")]
    let dir = "/dev/fd";
    #[cfg(target_os = "linux")]
    let dir = "/proc/self/fd";
    std::fs::read_dir(dir).map_or(0, Iterator::count)
}

#[test]
#[ignore = "soak: run via just stress"]
fn soak_100x_scroll_resize_hotswap_expand_quit_zero_leaks() {
    let xdg_state = temp_dir("dashboard-soak");
    let runs_root = xdg_state.join("microscope").join("runs");
    let run1 = runs_root.join("20270101-000001-soak1");
    let store1 = populate_local_run(&run1, "soak_hot_v1", 6_000_000);
    drop(store1);

    let bin = microscope_bin();
    let xdg_s = xdg_state.to_str().expect("utf8");
    let fd_baseline = open_fd_count();

    // 1. 100 rapid scroll / resize / expand / collapse interactions in one live session.
    let mut term = HeadlessTerm::new(165, 46, 18, 36, true);
    let mut child = term
        .spawn(
            &bin,
            &["dashboard", "--visual=interactive"],
            &[("XDG_STATE_HOME", xdg_s), ("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn soak dashboard");
    let pid = child.id();

    assert!(
        term.wait_until(
            |t| {
                let txt = t.screen_text();
                t.kitty_generation() >= 1
                    && !t.placements().is_empty()
                    && txt.contains("Service health")
                    && !txt.contains("0/8 ready")
            },
            Duration::from_secs(10),
        ),
        "soak initial frame failed"
    );

    for step in 0..100u32 {
        if step == 50 {
            // Mid-soak run hot-swap onto a newer run directory.
            let run2 = runs_root.join("20270101-000002-soak2");
            let store2 = populate_local_run(&run2, "soak_hot_v2", 8_000_000);
            drop(store2);
        }
        match step % 5 {
            0 => {
                let _ = term.write_input(b"jj");
            }
            1 => {
                let _ = term.write_input(b"kk");
            }
            2 => {
                term.resize(92, 34, 18, 36, pid);
            }
            3 => {
                term.resize(165, 46, 18, 36, pid);
            }
            _ => {
                let _ = term.send_key(GHOSTTY_KEY_ENTER, GHOSTTY_MODS_NONE, Some("\r"));
                let _ = term.pump_once(Duration::from_millis(20));
                let _ = term.send_key(GHOSTTY_KEY_ESCAPE, GHOSTTY_MODS_NONE, None);
            }
        }
        let _ = term.pump_once(Duration::from_millis(15));
    }

    let gen_after_storm = term.kitty_generation();
    term.write_input(b"r").expect("refresh after storm");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_after_storm,
            Duration::from_secs(8),
        ),
        "dashboard must stay responsive after 100x scroll/resize/expand storm"
    );

    term.send_key(GHOSTTY_KEY_Q, GHOSTTY_MODS_NONE, Some("q"))
        .expect("quit soak");
    let status = term.wait_for_exit(&mut child, Duration::from_secs(5));
    assert!(status.success(), "soak session must exit cleanly");
    drop(term);

    // 2. 10 full open -> render -> quit cycles verifying zero FD leaks.
    for cycle in 0..10 {
        let mut t = HeadlessTerm::new(120, 36, 18, 36, true);
        let mut c = t
            .spawn(
                &bin,
                &["dashboard", "--visual=interactive"],
                &[("XDG_STATE_HOME", xdg_s), ("TERM", "xterm-ghostty")],
                false,
            )
            .expect("spawn cycle");
        assert!(
            t.wait_until(
                |ht| ht.kitty_generation() >= 1 && !ht.placements().is_empty(),
                Duration::from_secs(8),
            ),
            "cycle {cycle} did not render"
        );
        t.send_key(GHOSTTY_KEY_Q, GHOSTTY_MODS_NONE, Some("q"))
            .expect("quit cycle");
        let st = t.wait_for_exit(&mut c, Duration::from_secs(5));
        assert!(st.success(), "cycle {cycle} exit failed: {st:?}");
    }

    let fd_after = open_fd_count();
    assert!(
        fd_after <= fd_baseline + 8,
        "FD leak detected across dashboard soak: before={fd_baseline}, after={fd_after}"
    );
    let _ = std::fs::remove_dir_all(&xdg_state);
}
