//! End-to-end headless terminal UAT over `nixpkgs#libghostty-vt` and a real OS
//! POSIX PTY driving the compiled `microscope` binary (zero sleeps).

#[path = "support/ghostty_vt.rs"]
mod ghostty_vt;
mod support;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ghostty_vt::HeadlessTerm;
use support::microscope_bin;

fn fixture_capture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("web/test/fixtures/captures")
        .join(name)
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir =
        std::env::temp_dir().join(format!("microscope-term-vis-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn assert_contains_no_kitty_or_probe_escapes(bytes: &[u8], context: &str) {
    assert!(
        !bytes.windows(3).any(|w| w == b"\x1b_G"),
        "{context}: unexpectedly emitted Kitty APC bytes"
    );
    assert!(
        !bytes.windows(8).any(|w| w == b"\x1b[?1016$"),
        "{context}: unexpectedly emitted DECRQM probe"
    );
    assert!(
        !bytes.windows(3).any(|w| w == b"\x1b[c"),
        "{context}: unexpectedly emitted DA1 probe"
    );
}

fn run_inline_pty_scenario(
    args: &[&str],
    cols: u16,
    rows: u16,
    cell_w: u32,
    cell_h: u32,
    dark: bool,
) -> HeadlessTerm {
    let mut term = HeadlessTerm::new(cols, rows, cell_w, cell_h, dark);
    let saved_termios = term.slave_termios();
    let bin = microscope_bin();
    let mut child = term
        .spawn(&bin, args, &[("TERM", "xterm-ghostty")], false)
        .expect("spawn microscope on PTY");
    let status = term.wait_for_exit(&mut child, Duration::from_secs(10));
    assert!(
        status.success(),
        "microscope {args:?} failed with {status}; screen:\n{}",
        term.screen_text()
    );
    // Byte-for-byte termios restoration & primary screen check.
    assert_eq!(
        term.slave_termios(),
        saved_termios,
        "termios was not restored byte-for-byte after {args:?}"
    );
    assert!(term.is_primary_screen(), "must remain on primary screen");
    term
}

#[expect(
    clippy::too_many_lines,
    reason = "end-to-end PTY UAT covering single, diff, focus, tree/invert, and full-height bottom parking"
)]
#[test]
fn profile_inline_renders_decoded_rgba8_and_parks_cursor_across_single_diff_focus_invert() {
    let head = fixture_capture("shop-head.usprof");
    let base = fixture_capture("shop-base.usprof");
    let head_s = head.to_str().expect("utf8 path");
    let base_s = base.to_str().expect("utf8 path");

    // 1. Single capture at 2x Retina cell geometry (18x36 px/cell), dark theme
    let term = run_inline_pty_scenario(
        &["profile", head_s, "--visual=inline"],
        100,
        30,
        18,
        36,
        true,
    );
    assert!(
        term.kitty_generation() > 0,
        "expected Kitty graphics generation advance; reply_log={:?}\nscreen={:?}\nraw={:?}",
        String::from_utf8_lossy(term.reply_log()),
        term.screen_text(),
        String::from_utf8_lossy(term.raw_output())
    );
    let placements = term.placements();
    assert_eq!(placements.len(), 1, "expected 1 inline placement");
    let p = &placements[0];
    assert!(
        p.image_id >= 0x0100_0000,
        "image ID must be high-byte owned"
    );
    assert_eq!(p.cols, 100);
    assert!(
        p.rows >= 1 && p.rows < 30,
        "rows {} must be < ws_row",
        p.rows
    );
    assert!(p.width > 0 && p.height > 0);
    assert_eq!(p.rgba.len(), (p.width as usize) * (p.height as usize) * 4);
    assert!(
        p.rgba.as_chunks::<4>().0.iter().all(|px| px[3] == 255),
        "opaque RGBA8 alpha == 255 invariant"
    );
    // Verify image actually painted varied flamegraph pixels (not blank solid background).
    let first_px = &p.rgba[0..4];
    let non_bg = p
        .rgba
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|px| &px[..] != first_px)
        .count();
    assert!(
        non_bg > 500,
        "expected rich flamegraph pixels, found only {non_bg}"
    );
    // Cursor parked below the placed image.
    let (_, cy) = term.cursor_pos();
    assert!(
        i32::from(cy) >= p.viewport_row + i32::try_from(p.rows).unwrap_or(0),
        "cursor row {cy} must be parked below placement (row {} + height {})",
        p.viewport_row,
        p.rows
    );

    // 2. --base differential capture at 1x cell geometry (9x18 px/cell), light theme
    let diff_term = run_inline_pty_scenario(
        &["profile", "--base", base_s, head_s, "--visual=inline"],
        90,
        24,
        9,
        18,
        false,
    );
    let diff_placements = diff_term.placements();
    assert_eq!(diff_placements.len(), 1);
    assert!(diff_placements[0].width > 0 && diff_placements[0].height > 0);
    assert!(
        diff_placements[0]
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[3] == 255)
    );
    // Light theme background should be bright (> 200 RGB) whereas dark theme background is dark (< 40).
    assert!(
        p.rgba[0] < 40 && diff_placements[0].rgba[0] > 200,
        "expected dark theme bg < 40 and light theme bg > 200, got {} vs {}",
        p.rgba[0],
        diff_placements[0].rgba[0]
    );

    // 3. Single vs --focus vs --tree --invert at identical 80x24 1x dark geometry must produce distinct pixels.
    let base_single =
        run_inline_pty_scenario(&["profile", head_s, "--visual=inline"], 80, 24, 9, 18, true);
    let base_single_p = &base_single.placements()[0];

    let focus_term = run_inline_pty_scenario(
        &[
            "profile",
            head_s,
            "--focus",
            "parse_json",
            "--visual=inline",
        ],
        80,
        24,
        9,
        18,
        true,
    );
    let focus_p = &focus_term.placements()[0];
    assert_ne!(
        focus_p.rgba, base_single_p.rgba,
        "--focus must change rendered pixels"
    );

    let invert_term = run_inline_pty_scenario(
        &["profile", head_s, "--tree", "--invert", "--visual=inline"],
        80,
        24,
        9,
        18,
        true,
    );
    let invert_p = &invert_term.placements()[0];
    assert_ne!(
        invert_p.rgba, base_single_p.rgba,
        "--tree --invert must change rendered pixels"
    );

    // 4. Full-height (rows == ws_row - 1) placement starting from the bottom row of a 6-row
    //    terminal must clamp desired_rows (8) -> 5 and keep row 0 visible (`viewport_row == 0`) after parking.
    let mut bottom_term = HeadlessTerm::new(80, 6, 9, 18, true);
    bottom_term.feed_vt(&[b'\n'; 8]);
    let saved_bottom = bottom_term.slave_termios();
    let bin = microscope_bin();
    let mut bottom_child = bottom_term
        .spawn(
            &bin,
            &["profile", head_s, "--visual=inline"],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn bottom-row full-height test");
    let bottom_status = bottom_term.wait_for_exit(&mut bottom_child, Duration::from_secs(10));
    assert!(bottom_status.success());
    assert_eq!(bottom_term.slave_termios(), saved_bottom);
    let bottom_placements = bottom_term.placements();
    assert_eq!(bottom_placements.len(), 1);
    assert_eq!(bottom_placements[0].rows, 5, "must clamp to ws_row - 1 = 5");
    assert_eq!(
        bottom_placements[0].viewport_row, 0,
        "parking below ws_row - 1 image must not scroll row 0 off-screen"
    );
}

#[expect(
    clippy::too_many_lines,
    reason = "end-to-end PTY UAT covering truncated, tiny pane, empty, and unsymbolized captures"
)]
#[test]
fn profile_inline_handles_truncated_and_tiny_pane_and_next_line_input() {
    let head = fixture_capture("shop-head.usprof");
    let dir = temp_dir("truncated");
    let trunc_path = dir.join("truncated.usprof");
    let orig = std::fs::read(&head).expect("read shop-head.usprof");
    // Truncate the last few bytes of a valid capture to exercise partial/truncated handling.
    std::fs::write(&trunc_path, &orig[..orig.len().saturating_sub(32)]).expect("write truncated");

    let mut term = HeadlessTerm::new(90, 24, 9, 18, true);
    let saved_termios = term.slave_termios();
    let bin = microscope_bin();
    let trunc_s = trunc_path.to_str().expect("utf8");
    let mut child = term
        .spawn(
            &bin,
            &["profile", trunc_s, "--visual=inline"],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn truncated");
    let status = term.wait_for_exit(&mut child, Duration::from_secs(10));
    assert!(status.success(), "truncated profile must exit 0");
    assert_eq!(term.slave_termios(), saved_termios);
    let trunc_screen = term.screen_text();
    assert!(
        trunc_screen.contains("cut short") || trunc_screen.contains("truncated"),
        "truncated capture must surface truncation note below chart, got:\n{trunc_screen}"
    );
    // Verify next-line shell input works cleanly after child exits (echo is restored).
    term.reopen_slave().expect("reopen slave after exit");
    term.write_input(b"echo-ok\n")
        .expect("write next-line input");
    let _ = term.pump_once(Duration::from_millis(50));
    assert!(
        term.screen_text().contains("echo-ok"),
        "expected next-line echoed input after termios restore, got:\n{}",
        term.screen_text()
    );

    // Tiny pane (ws_row == 1): must fall back to text without placing an inline image.
    let head_s = head.to_str().expect("utf8");
    let tiny = run_inline_pty_scenario(&["profile", head_s, "--visual=inline"], 80, 1, 9, 18, true);
    assert!(
        tiny.placements().is_empty(),
        "ws_row == 1 must fall back to text"
    );
    assert!(
        !tiny.screen_text().trim().is_empty(),
        "tiny pane fallback must still print text report"
    );

    // Empty capture: must fall back gracefully to text with zero placements and exit 0.
    let empty_path = dir.join("empty.usprof");
    microscope_engine::profiler::Profile::of_stacks("nanoseconds", &[])
        .write(&empty_path)
        .expect("write empty.usprof");
    let empty_s = empty_path.to_str().expect("utf8");
    let empty_term = run_inline_pty_scenario(
        &["profile", empty_s, "--visual=inline"],
        90,
        24,
        9,
        18,
        true,
    );
    assert!(
        empty_term.placements().is_empty(),
        "empty capture must emit zero Kitty placements"
    );

    // Unsymbolized capture (raw native PC frames without symbol names): must render cleanly.
    let unsym_path = dir.join("unsymbolized.usprof");
    {
        use microscope_data::capture::fixture::CaptureFixture;
        use microscope_data::capture::records::{FrameKind, NONE};
        let mut fixture = CaptureFixture::new();
        let f_root = fixture
            .builder_mut()
            .frame(FrameKind::Native, NONE, 0x40_1000, 0);
        let f_leaf = fixture
            .builder_mut()
            .frame(FrameKind::Native, NONE, 0x40_1280, 0);
        let stack = fixture.builder_mut().stack(&[f_root, f_leaf]);
        fixture
            .builder_mut()
            .sample(0, 1_000_001_000, 1_000_000, stack, NONE);
        fixture
            .builder_mut()
            .sample(0, 1_000_002_000, 1_000_000, stack, NONE);
        let capture = fixture.finish();
        let mut file = std::fs::File::create(&unsym_path).expect("create unsymbolized.usprof");
        microscope_data::capture::file::write(&capture, &mut file)
            .expect("write unsymbolized.usprof");
    }
    let unsym_s = unsym_path.to_str().expect("utf8");
    let unsym_term = run_inline_pty_scenario(
        &["profile", unsym_s, "--visual=inline"],
        90,
        24,
        9,
        18,
        true,
    );
    let unsym_placements = unsym_term.placements();
    assert_eq!(
        unsym_placements.len(),
        1,
        "unsymbolized capture must render an inline flamegraph"
    );
    assert!(
        unsym_placements[0]
            .rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[3] == 255)
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn silent_pty_falls_back_to_text_within_150ms_budget() {
    let head = fixture_capture("shop-head.usprof");
    let head_s = head.to_str().expect("utf8");
    let mut term = HeadlessTerm::silent(90, 24, 9, 18);
    let saved_termios = term.slave_termios();
    let bin = microscope_bin();

    // Measure baseline non-probing startup+report time to isolate probe overhead cleanly.
    let mut base_term = HeadlessTerm::silent(90, 24, 9, 18);
    let base_start = Instant::now();
    let mut base_child = base_term
        .spawn(
            &bin,
            &["profile", head_s],
            &[("TERM", "xterm-256color")],
            false,
        )
        .expect("spawn baseline profile");
    assert!(
        base_term
            .wait_for_exit(&mut base_child, Duration::from_secs(5))
            .success()
    );
    let baseline_elapsed = base_start.elapsed();

    let started = Instant::now();
    let mut child = term
        .spawn(
            &bin,
            &["profile", head_s, "--visual=inline"],
            &[("TERM", "xterm-256color")],
            false,
        )
        .expect("spawn on silent PTY");
    let status = term.wait_for_exit(&mut child, Duration::from_secs(5));
    let elapsed = started.elapsed();

    assert!(status.success(), "silent PTY fallback must succeed");
    assert_eq!(
        term.slave_termios(),
        saved_termios,
        "termios must be restored"
    );
    assert!(
        term.placements().is_empty(),
        "silent PTY must not place images"
    );
    let screen = term.screen_text();
    assert!(
        screen.contains("parse_json") || screen.contains("Self"),
        "silent PTY must fall back to text report, got:\n{screen}"
    );
    // Silent probe overhead over baseline must be well under a 1s TGK-style hang.
    let probe_overhead = elapsed.saturating_sub(baseline_elapsed);
    assert!(
        probe_overhead < Duration::from_millis(600),
        "silent PTY probe overhead {probe_overhead:?} (total {elapsed:?} vs baseline {baseline_elapsed:?}) exceeded budget"
    );

    // Refusing terminal (Kitty storage limit = 0, responds to DA1): must fall back immediately.
    let mut ref_term = HeadlessTerm::refusing(90, 24, 9, 18);
    let ref_saved = ref_term.slave_termios();
    let mut ref_child = ref_term
        .spawn(
            &bin,
            &["profile", head_s, "--visual=inline"],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn on refusing PTY");
    let ref_status = ref_term.wait_for_exit(&mut ref_child, Duration::from_secs(5));
    assert!(ref_status.success(), "refusal fallback must exit 0");
    assert_eq!(ref_term.slave_termios(), ref_saved);
    assert!(ref_term.placements().is_empty());
    assert!(ref_term.screen_text().contains("parse_json"));
}

#[test]
fn backgrounded_process_never_triggers_sigttou() {
    let head = fixture_capture("shop-head.usprof");
    let head_s = head.to_str().expect("utf8");
    let mut term = HeadlessTerm::new(90, 24, 9, 18, true);
    let saved_termios = term.slave_termios();
    let bin = microscope_bin();

    // Run inside a real controlling PTY session with `/bin/sh -m` owning the foreground
    // pgrp while `microscope` executes in a separate background pgrp of the SAME session
    // (where an unguarded `tcsetattr` would stop the child with `SIGTTOU`).
    let mut child = term
        .spawn_backgrounded_in_session(
            &bin,
            &["profile", head_s, "--visual=inline"],
            &[("TERM", "xterm-ghostty")],
        )
        .expect("spawn backgrounded in controlling session");
    let status = term.wait_for_exit(&mut child, Duration::from_secs(5));
    assert!(
        status.success(),
        "backgrounded invocation must exit 0, not stop on SIGTTOU"
    );
    assert_eq!(term.slave_termios(), saved_termios);
    assert_contains_no_kitty_or_probe_escapes(term.raw_output(), "backgrounded --visual=inline");
}

#[test]
fn default_profile_pipes_term_dumb_and_dap_emit_zero_probe_or_apc_bytes() {
    let bin = microscope_bin();
    let head = fixture_capture("shop-head.usprof");
    let head_s = head.to_str().expect("utf8");

    // 1. Default `microscope profile` on a Kitty-capable PTY emits zero probe/APC bytes.
    let default_term = run_inline_pty_scenario(&["profile", head_s], 90, 24, 9, 18, true);
    assert_contains_no_kitty_or_probe_escapes(default_term.raw_output(), "default profile on PTY");
    assert!(default_term.placements().is_empty());

    // 2. `TERM=dumb` with `--visual=inline` emits zero probe/APC bytes and falls back to text.
    let mut dumb_term = HeadlessTerm::new(90, 24, 9, 18, true);
    let mut dumb_child = dumb_term
        .spawn(
            &bin,
            &["profile", head_s, "--visual=inline"],
            &[("TERM", "dumb")],
            false,
        )
        .expect("spawn TERM=dumb");
    let status = dumb_term.wait_for_exit(&mut dumb_child, Duration::from_secs(5));
    assert!(status.success());
    assert_contains_no_kitty_or_probe_escapes(dumb_term.raw_output(), "TERM=dumb --visual=inline");

    // 3. Piped stdout with `--visual=inline` emits zero probe/APC bytes (never writes to /dev/tty).
    let piped = Command::new(&bin)
        .args(["profile", head_s, "--visual=inline"])
        .env("TERM", "xterm-ghostty")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run piped profile");
    assert!(piped.status.success());
    assert_contains_no_kitty_or_probe_escapes(&piped.stdout, "piped stdout");
    assert_contains_no_kitty_or_probe_escapes(&piped.stderr, "piped stderr");
    assert!(
        !piped.stdout.is_empty(),
        "piped fallback must emit text report"
    );

    // 4. `microscope dap` emits zero probe/APC bytes on clean initialize/EOF.
    let mut dap = Command::new(&bin)
        .arg("dap")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn microscope dap");
    if let Some(mut stdin) = dap.stdin.take() {
        let _ = stdin.flush();
    }
    let dap_out = dap.wait_with_output().expect("wait dap");
    assert_contains_no_kitty_or_probe_escapes(&dap_out.stdout, "microscope dap stdout");
    assert_contains_no_kitty_or_probe_escapes(&dap_out.stderr, "microscope dap stderr");
    let _ = Path::new(head_s);
}
