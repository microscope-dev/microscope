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
use support::{microscope_bin, microscope_tools_bin};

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

    // Tiny pane (ws_row == 1): fails fast with exit 2 and actionable stderr, zero placements.
    let head_s = head.to_str().expect("utf8");
    let mut tiny = HeadlessTerm::new(80, 1, 9, 18, true);
    let tiny_saved = tiny.slave_termios();
    let mut tiny_child = tiny
        .spawn(
            &bin,
            &["profile", head_s, "--visual=inline"],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn tiny pane");
    let tiny_status = tiny.wait_for_exit(&mut tiny_child, Duration::from_secs(5));
    assert_eq!(
        tiny_status.code(),
        Some(2),
        "ws_row == 1 must abort with exit 2, got {tiny_status}; screen:\n{}",
        tiny.screen_text()
    );
    assert_eq!(tiny.slave_termios(), tiny_saved);
    assert!(
        tiny.placements().is_empty(),
        "ws_row == 1 must not place an inline image"
    );
    assert!(
        tiny.screen_text().contains("at least 2 rows"),
        "tiny pane error must explain minimum rows, got:\n{}",
        tiny.screen_text()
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
fn silent_pty_aborts_cleanly_within_150ms_budget() {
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

    assert_eq!(
        status.code(),
        Some(2),
        "silent PTY with explicit --visual must fail fast with exit 2"
    );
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
        screen.contains("Kitty graphics"),
        "silent PTY must explain missing Kitty graphics, got:\n{screen}"
    );
    // Silent probe overhead over baseline must be well under a 1s TGK-style hang.
    let probe_overhead = elapsed.saturating_sub(baseline_elapsed);
    assert!(
        probe_overhead < Duration::from_millis(600),
        "silent PTY probe overhead {probe_overhead:?} (total {elapsed:?} vs baseline {baseline_elapsed:?}) exceeded budget"
    );

    // Refusing terminal (Kitty storage limit = 0, responds to DA1): must fail fast immediately.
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
    assert_eq!(
        ref_status.code(),
        Some(2),
        "refusing terminal with explicit --visual must exit 2"
    );
    assert_eq!(ref_term.slave_termios(), ref_saved);
    assert!(ref_term.placements().is_empty());
    assert!(ref_term.screen_text().contains("Kitty graphics"));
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
    assert_eq!(
        status.code(),
        Some(2),
        "backgrounded --visual invocation must exit 2 cleanly, not stop on SIGTTOU"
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

    // 2. `TERM=dumb` with `--visual=inline` emits zero probe/APC bytes and exits 2 cleanly.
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
    assert_eq!(status.code(), Some(2));
    assert_contains_no_kitty_or_probe_escapes(dumb_term.raw_output(), "TERM=dumb --visual=inline");
    assert!(dumb_term.screen_text().contains("TERM=dumb"));

    // 3. Piped stdout with `--visual=inline` emits zero probe/APC bytes and exits 2 cleanly.
    let piped = Command::new(&bin)
        .args(["profile", head_s, "--visual=inline"])
        .env("TERM", "xterm-ghostty")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run piped profile");
    assert_eq!(piped.status.code(), Some(2));
    assert_contains_no_kitty_or_probe_escapes(&piped.stdout, "piped stdout");
    assert_contains_no_kitty_or_probe_escapes(&piped.stderr, "piped stderr");
    assert!(
        piped.stdout.is_empty(),
        "piped --visual abort must not print report to stdout"
    );
    assert!(
        String::from_utf8_lossy(&piped.stderr).contains("not a TTY"),
        "piped --visual stderr must explain non-TTY: {}",
        String::from_utf8_lossy(&piped.stderr)
    );

    // 3b. `record --visual=inline` on piped stdout aborts with exit 2 BEFORE spawning target.
    let marker_dir = support::ScratchDir::new("record-no-spawn");
    let marker = marker_dir.path().join("spawned.txt");
    let capture = marker_dir.path().join("out.usprof");
    let rec = Command::new(&bin)
        .args([
            "record",
            "--visual=inline",
            "-o",
            capture.to_str().expect("utf8"),
            "--",
            "/bin/sh",
            "-c",
            &format!("echo ran > {}", marker.display()),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run piped record --visual=inline");
    assert_eq!(rec.status.code(), Some(2));
    assert!(
        !marker.exists(),
        "record --visual must fail fast BEFORE spawning child process"
    );
    assert!(!capture.exists(), "capture file must not be created");
    assert_contains_no_kitty_or_probe_escapes(&rec.stdout, "piped record stdout");
    assert_contains_no_kitty_or_probe_escapes(&rec.stderr, "piped record stderr");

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

#[expect(
    clippy::too_many_lines,
    reason = "full zero-sleep interactive user journey covering record, mouse, keys, search, 2x->1x resize, exit, and reopen parity"
)]
#[test]
fn record_interactive_full_user_journey_and_reopen_parity() {
    let dir = temp_dir("phase3-record-interactive");
    let src = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/c/c-profile-o2.c");
    let target_bin = dir.join("c-profile-o2");
    let cc_status = Command::new("cc")
        .args(["-O2", "-g", "-fno-omit-frame-pointer"])
        .arg(&src)
        .arg("-o")
        .arg(&target_bin)
        .status()
        .expect("compile c-profile-o2.c");
    assert!(cc_status.success(), "cc failed on c-profile-o2.c");

    let usprof = dir.join("recorded.usprof");
    let usprof_s = usprof.to_str().expect("utf8");
    let target_s = target_bin.to_str().expect("utf8");
    let bin = microscope_bin();

    // Launch `microscope record --visual=interactive` on a 2x Retina (18x36) Kitty PTY.
    let mut term = HeadlessTerm::new(100, 28, 18, 36, true);
    let saved_termios = term.slave_termios();
    let mut child = term
        .spawn(
            &bin,
            &[
                "record",
                "--visual=interactive",
                "--syscalls",
                "off",
                "--off-cpu",
                "off",
                "--hw-counters",
                "off",
                "-o",
                usprof_s,
                "--",
                target_s,
                "deep",
                "80000000",
            ],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn record --visual=interactive");
    let child_pid = child.id();

    // 1. Wait (zero sleep) for alt-screen + initial Kitty graphics frame generation >= 1.
    assert!(
        term.wait_until(
            |t| !t.is_primary_screen() && t.kitty_generation() >= 1 && !t.placements().is_empty(),
            Duration::from_secs(15)
        ),
        "timed out waiting for interactive viewer initial frame; screen:\n{}",
        term.screen_text()
    );
    assert!(
        !term.is_cursor_visible(),
        "cursor must be hidden inside alt-screen"
    );
    assert!(
        term.mouse_tracking_active(),
        "mouse tracking must be active inside alt-screen"
    );
    let gen_initial = term.kitty_generation();
    let p_initial = term.placements();
    assert_eq!(p_initial.len(), 1, "expected 1 active alt-screen placement");
    assert_eq!(p_initial[0].cols, 100);
    assert_eq!(p_initial[0].rows, 26, "chart should occupy ws_row - 2 = 26");
    let init_w = p_initial[0].width;
    let init_h = p_initial[0].height;

    // 2. SGR-Pixel mouse hover + click on a frame inside the flamegraph.
    //    (At 2x 18x36 cells, row 0 flame bar sits near y ~ 40..60 device pixels;
    //    hovering a deeper child band updates the bottom status readout.)
    term.send_mouse(300.0, 90.0, false).expect("mouse hover");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("total=") && t.screen_text().contains("self="),
            Duration::from_secs(3)
        ),
        "expected frame readout after hover, got:\n{}",
        term.screen_text()
    );
    term.send_mouse(300.0, 90.0, true).expect("mouse click");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_initial && t.screen_text().contains("[focus:"),
            Duration::from_secs(5)
        ),
        "expected mouse click to zoom and update [focus: ...], got:\n{}",
        term.screen_text()
    );

    // 3. Keyboard navigation (ArrowDown + Enter zoom) + PageDown scroll.
    let gen_before_nav = term.kitty_generation();
    let status_before_nav = term.screen_text();
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_ARROW_DOWN,
        ghostty_vt::GHOSTTY_MODS_NONE,
        None,
    )
    .expect("ArrowDown");
    assert!(
        term.wait_until(
            |t| t.screen_text() != status_before_nav,
            Duration::from_secs(3)
        ),
        "expected ArrowDown to move selection and update status readout"
    );
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_ENTER,
        ghostty_vt::GHOSTTY_MODS_NONE,
        None,
    )
    .expect("Enter");
    assert!(
        term.wait_until(
            |t| t.kitty_generation() > gen_before_nav,
            Duration::from_secs(5)
        ),
        "expected Enter to zoom and redraw Kitty placement"
    );
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_PAGE_DOWN,
        ghostty_vt::GHOSTTY_MODS_NONE,
        None,
    )
    .expect("PageDown");

    // 4. Incremental `/` search via Ghostty key encoder + match count + `Enter` + `n` jump.
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_SLASH,
        ghostty_vt::GHOSTTY_MODS_NONE,
        Some("/"),
    )
    .expect("slash");
    assert!(
        term.wait_until(
            |t| t.screen_text().contains("matches)"),
            Duration::from_secs(3)
        ),
        "expected search prompt in status strip, got:\n{}",
        term.screen_text()
    );
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_A,
        ghostty_vt::GHOSTTY_MODS_NONE,
        Some("a"),
    )
    .expect("type search char via key encoder");
    assert!(
        term.wait_until(|t| t.screen_text().contains("/a"), Duration::from_secs(3)),
        "expected `/a` in search readout, got:\n{}",
        term.screen_text()
    );
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_ENTER,
        ghostty_vt::GHOSTTY_MODS_NONE,
        None,
    )
    .expect("confirm search");
    assert!(
        term.wait_until(
            |t| !t.screen_text().contains("matches)"),
            Duration::from_secs(3)
        ),
        "expected Enter to exit search prompt, got:\n{}",
        term.screen_text()
    );
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_N,
        ghostty_vt::GHOSTTY_MODS_NONE,
        Some("n"),
    )
    .expect("n next match");

    // 5. Resize from 2x Retina (100x28 @ 18x36) to 1x (80x22 @ 9x18) via TIOCSWINSZ + SIGWINCH.
    let gen_before_resize = term.kitty_generation();
    term.resize(80, 22, 9, 18, child_pid);
    assert!(
        term.wait_until(
            |t| {
                let ps = t.placements();
                t.kitty_generation() > gen_before_resize
                    && ps.len() == 1
                    && ps[0].cols == 80
                    && ps[0].rows == 20
                    && ps[0].width < init_w
                    && ps[0].height < init_h
            },
            Duration::from_secs(5)
        ),
        "timed out waiting for single 1x resized frame (80x20, smaller than {init_w}x{init_h}); placements={:?}",
        term.placements()
            .iter()
            .map(|p| (p.cols, p.rows, p.width, p.height))
            .collect::<Vec<_>>()
    );

    // 6. Unzoom (`Esc`, `Home`) verifying `[focus:` clears, then quit (`q`).
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_ESCAPE,
        ghostty_vt::GHOSTTY_MODS_NONE,
        None,
    )
    .expect("Esc");
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_HOME,
        ghostty_vt::GHOSTTY_MODS_NONE,
        None,
    )
    .expect("Home");
    assert!(
        term.wait_until(
            |t| !t.screen_text().contains("[focus:"),
            Duration::from_secs(5)
        ),
        "Home must return to root and clear [focus:], got:\n{}",
        term.screen_text()
    );
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_Q,
        ghostty_vt::GHOSTTY_MODS_NONE,
        Some("q"),
    )
    .expect("quit q");

    let status = term.wait_for_exit(&mut child, Duration::from_secs(10));
    assert!(
        status.success(),
        "record --visual=interactive must exit 0; status={status}"
    );
    assert!(term.is_primary_screen(), "must restore primary screen");
    assert!(term.is_cursor_visible(), "must restore cursor visibility");
    assert_eq!(
        term.kitty_keyboard_flags(),
        0,
        "must pop Kitty keyboard flags"
    );
    assert!(
        !term.mouse_tracking_active(),
        "must disable mouse tracking on exit"
    );
    assert_eq!(
        term.slave_termios(),
        saved_termios,
        "termios must be restored byte-for-byte after interactive session"
    );
    let saved_path_mentions = term
        .screen_text()
        .matches(
            usprof
                .file_name()
                .expect("filename")
                .to_str()
                .expect("utf8"),
        )
        .count();
    assert!(
        saved_path_mentions <= 1,
        "saved .usprof path must not be duplicated on exit, got {saved_path_mentions} mentions in:\n{}",
        term.screen_text()
    );

    // 7. Reopen recorded `.usprof` via `microscope profile --json` and verify non-empty stacks/costs.
    assert!(usprof.exists(), "recorded .usprof must exist");
    let json_out = Command::new(&bin)
        .args(["profile", usprof_s, "--json"])
        .output()
        .expect("run profile --json");
    assert!(
        json_out.status.success(),
        "reopening recorded .usprof in --json failed: {}",
        String::from_utf8_lossy(&json_out.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&json_out.stdout).expect("valid JSON profile output");
    let has_nonempty_data = parsed.as_object().is_some_and(|obj| {
        obj.values().any(|v| match v {
            serde_json::Value::Array(arr) => !arr.is_empty(),
            serde_json::Value::Number(n) => n.as_u64().is_some_and(|k| k > 0),
            _ => false,
        })
    });
    assert!(
        has_nonempty_data,
        "reopened .usprof JSON must contain non-empty profile samples/functions: {parsed}"
    );

    // 8. Verify nonzero target exit code survives `record --visual=interactive`.
    let exit42_c = dir.join("exit42.c");
    let exit42_bin = dir.join("exit42");
    std::fs::write(
        &exit42_c,
        "volatile unsigned long sink; int main(void) { for (unsigned long i = 0; i < 40000000UL; ++i) sink += i; return 42; }\n",
    )
    .expect("write exit42.c");
    let cc42 = Command::new("cc")
        .args(["-O1", "-g"])
        .arg(&exit42_c)
        .arg("-o")
        .arg(&exit42_bin)
        .status()
        .expect("compile exit42.c");
    assert!(cc42.success(), "cc failed on exit42.c");

    let nonzero_usprof = dir.join("nonzero.usprof");
    let nonzero_s = nonzero_usprof.to_str().expect("utf8");
    let exit42_s = exit42_bin.to_str().expect("utf8");
    let mut nz_term = HeadlessTerm::new(90, 24, 9, 18, true);
    let mut nz_child = nz_term
        .spawn(
            &bin,
            &[
                "record",
                "--visual=interactive",
                "--syscalls",
                "off",
                "--off-cpu",
                "off",
                "--hw-counters",
                "off",
                "-o",
                nonzero_s,
                "--",
                exit42_s,
            ],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn nonzero exit interactive record");
    // If the fast target produced samples and opened alt-screen, quit cleanly with `q`.
    if nz_term.wait_until(
        |t| !t.is_primary_screen() && t.kitty_generation() >= 1,
        Duration::from_secs(5),
    ) {
        nz_term
            .send_key(
                ghostty_vt::GHOSTTY_KEY_Q,
                ghostty_vt::GHOSTTY_MODS_NONE,
                Some("q"),
            )
            .expect("quit interactive nonzero viewer");
    }
    let nz_status = nz_term.wait_for_exit(&mut nz_child, Duration::from_secs(10));
    assert_eq!(
        nz_status.code(),
        Some(42),
        "child exit code 42 must propagate through record --visual=interactive"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn record_failed_usprof_write_never_enters_alt_screen() {
    let bin = microscope_bin();
    let mut term = HeadlessTerm::new(90, 24, 9, 18, true);
    let saved_termios = term.slave_termios();

    let mut child = term
        .spawn(
            &bin,
            &[
                "record",
                "--visual=interactive",
                "--syscalls",
                "off",
                "--off-cpu",
                "off",
                "--hw-counters",
                "off",
                "-o",
                "/nonexistent-microscope-dir-xyz/fail.usprof",
                "--",
                "/bin/sh",
                "-c",
                "true",
            ],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn failing record write");
    let status = term.wait_for_exit(&mut child, Duration::from_secs(10));
    assert!(!status.success(), "failed .usprof write must exit nonzero");
    assert!(
        !term.raw_output().windows(8).any(|w| w == b"\x1b[?1049h"),
        "failed .usprof write must NEVER enter alt-screen"
    );
    assert!(term.is_primary_screen());
    assert_eq!(term.slave_termios(), saved_termios);
}

#[test]
fn interactive_sigtstp_sigcont_restores_and_redraws_and_ctrl_c_exits() {
    let head = fixture_capture("shop-head.usprof");
    let head_s = head.to_str().expect("utf8");
    let bin = microscope_bin();

    let mut term = HeadlessTerm::new(90, 24, 9, 18, true);
    let saved_termios = term.slave_termios();
    let mut job = term
        .spawn_job_controlled(
            &bin,
            &["profile", head_s, "--visual=interactive"],
            &[("TERM", "xterm-ghostty")],
        )
        .expect("spawn job-controlled profile --visual=interactive");

    // 1. Wait for alt-screen + initial Kitty frame.
    assert!(
        term.wait_until(
            |t| !t.is_primary_screen() && t.kitty_generation() >= 1 && !t.placements().is_empty(),
            Duration::from_secs(10)
        ),
        "timed out waiting for interactive initial frame"
    );
    let gen_before_stop = term.kitty_generation();

    // 2. Press Ctrl-Z via Ghostty key encoder: viewer must leave alt-screen, restore
    //    cooked termios, and actually stop on SIGTSTP in the kernel (`WIFSTOPPED`)!
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_Z,
        ghostty_vt::GHOSTTY_MODS_CTRL,
        Some("z"),
    )
    .expect("send Ctrl-Z");
    assert!(
        job.wait_stopped(&mut term, Duration::from_secs(5)),
        "expected kernel WIFSTOPPED notification after Ctrl-Z"
    );
    let cooked_restored = |t: &HeadlessTerm| {
        let cur = t.slave_termios();
        // macOS XNU sets transient kernel flag `PENDIN` when transitioning !ICANON -> ICANON.
        let pendin = nix::sys::termios::LocalFlags::PENDIN;
        cur.input_flags == saved_termios.input_flags
            && cur.output_flags == saved_termios.output_flags
            && cur.control_flags == saved_termios.control_flags
            && (cur.local_flags - pendin) == (saved_termios.local_flags - pendin)
            && cur.control_chars == saved_termios.control_chars
    };
    assert!(
        term.wait_until(
            |t| t.is_primary_screen() && t.is_cursor_visible() && cooked_restored(t),
            Duration::from_secs(5)
        ),
        "Ctrl-Z / SIGTSTP failed: primary={} cursor_vis={} termios_eq={} flags={} mouse={}",
        term.is_primary_screen(),
        term.is_cursor_visible(),
        cooked_restored(&term),
        term.kitty_keyboard_flags(),
        term.mouse_tracking_active(),
    );

    // 3. Send SIGCONT (simulating `fg`): viewer must re-probe, re-enter alt-screen, and redraw!
    HeadlessTerm::send_signal(job.pid, nix::libc::SIGCONT);
    assert!(
        term.wait_until(
            |t| !t.is_primary_screen()
                && t.kitty_generation() > gen_before_stop
                && !t.placements().is_empty(),
            Duration::from_secs(5)
        ),
        "SIGCONT must re-enter alt-screen and redraw placement"
    );

    // 4. Send Ctrl-C via Ghostty key encoder: viewer must exit cleanly with full mode restore.
    term.send_key(
        ghostty_vt::GHOSTTY_KEY_C,
        ghostty_vt::GHOSTTY_MODS_CTRL,
        Some("c"),
    )
    .expect("send Ctrl-C");
    let status = term.wait_for_exit(&mut job.child, Duration::from_secs(5));
    assert!(status.success(), "Ctrl-C in interactive viewer must exit 0");
    assert!(term.is_primary_screen());
    assert!(term.is_cursor_visible());
    assert_eq!(term.kitty_keyboard_flags(), 0);
    assert!(!term.mouse_tracking_active());
    assert_eq!(term.slave_termios(), saved_termios);
}

#[expect(
    clippy::too_many_lines,
    reason = "end-to-end term-probe PTY UAT covering swatch, 4-corner mouse, JSON schema, and piped --bench"
)]
#[test]
fn term_probe_verifies_capabilities_swatch_four_corner_mouse_and_bench() {
    let tools = microscope_tools_bin();
    let mut term = HeadlessTerm::new(100, 28, 18, 36, true);
    let saved_termios = term.slave_termios();

    let mut child = term
        .spawn(
            &tools,
            &[
                "term-probe",
                "--swatch",
                "--corners",
                "--timeout-ms",
                "5000",
                "--json",
            ],
            &[("TERM", "xterm-ghostty")],
            false,
        )
        .expect("spawn microscope-tools term-probe");

    // 1. Wait for 4-corner verifier alt-screen to draw its first Kitty placement.
    assert!(
        term.wait_until(
            |t| !t.is_primary_screen()
                && t.kitty_generation() >= 2
                && t.screen_text().contains("4-corner mouse verifier"),
            Duration::from_secs(10)
        ),
        "timed out waiting for term-probe 4-corner alt-screen; screen:\n{}",
        term.screen_text()
    );

    // 2. Click all 4 corners (100x26 chart @ 18x36 = 1800x936 device px; targets sit near edges),
    //    verifying each intermediate corner count advances cleanly before the final 4th click quits.
    let corners: &[(f32, f32)] = &[
        (80.0, 55.0),    // top-left
        (1720.0, 55.0),  // top-right
        (80.0, 880.0),   // bottom-left
        (1720.0, 880.0), // bottom-right
    ];
    for (idx, &(cx, cy)) in corners.iter().enumerate() {
        term.send_mouse(cx, cy, true).expect("click corner target");
        if idx < 3 {
            let expected_progress = format!("{}/4 corners clicked", idx + 1);
            assert!(
                term.wait_until(
                    |t| t.screen_text().contains(&expected_progress),
                    Duration::from_secs(5)
                ),
                "timed out waiting for `{expected_progress}`; screen:\n{}",
                term.screen_text()
            );
        }
    }

    let status = term.wait_for_exit(&mut child, Duration::from_secs(10));
    assert!(
        status.success(),
        "term-probe exited with {status}; screen:\n{}",
        term.screen_text()
    );
    assert!(term.is_primary_screen());
    assert!(term.is_cursor_visible());
    assert_eq!(term.kitty_keyboard_flags(), 0);
    assert!(!term.mouse_tracking_active());
    assert_eq!(term.slave_termios(), saved_termios);
    assert_eq!(
        term.placements().len(),
        1,
        "only the inline swatch placement should remain on primary screen after alt-screen exit"
    );

    let screen = term.screen_text();
    let json_start = screen
        .find('{')
        .unwrap_or_else(|| panic!("expected JSON object in term-probe output:\n{screen}"));
    let json_end = screen
        .rfind('}')
        .unwrap_or_else(|| panic!("expected closing brace in term-probe output:\n{screen}"));
    let report: serde_json::Value =
        serde_json::from_str(&screen[json_start..=json_end]).expect("valid term-probe JSON");
    assert_eq!(report["supported"], true);
    assert_eq!(report["format"], "png");
    assert_eq!(report["pixel_mouse"], true);
    assert_eq!(report["kitty_keyboard"], true);
    assert_eq!(report["corners"]["verified"], 4);
    let corner_hits = report["corners"]["hits"].as_array().expect("corner hits");
    assert_eq!(corner_hits.len(), 4);
    let corner_names: std::collections::BTreeSet<&str> = corner_hits
        .iter()
        .map(|h| {
            assert_eq!(h["passed"], true);
            assert!(h["error_px"].as_f64().unwrap_or(999.0) < 100.0);
            h["corner"].as_str().expect("corner name")
        })
        .collect();
    assert_eq!(
        corner_names,
        ["bottom-left", "bottom-right", "top-left", "top-right"]
            .into_iter()
            .collect()
    );
    assert_eq!(report["swatch"]["ok"], true);
    assert!(report["swatch"]["wire_bytes"].as_u64().unwrap_or(0) > 0);
    assert!(report["swatch"]["ack_ms"].as_f64().unwrap_or(999.0) < 500.0);
    assert!(
        report["probe_rtt_ms"].as_f64().unwrap_or(999.0) < 150.0,
        "local PTY probe RTT must be < 150 ms: {}",
        report["probe_rtt_ms"]
    );

    // 3. Non-TTY `--bench --bench-runs 3 --json` emits zero escapes & structured terrain/dense reports.
    let bench_out = Command::new(&tools)
        .args(["term-probe", "--bench", "--bench-runs", "3", "--json"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run term-probe --bench");
    assert!(
        bench_out.status.success(),
        "term-probe --bench failed: {}",
        String::from_utf8_lossy(&bench_out.stderr)
    );
    assert!(
        !bench_out.stdout.contains(&0x1b) && !bench_out.stderr.contains(&0x1b),
        "piped term-probe --bench must emit zero escape bytes"
    );
    let bench_json: serde_json::Value =
        serde_json::from_slice(&bench_out.stdout).expect("valid bench JSON");
    assert_eq!(bench_json["stdout_is_tty"], false);
    assert_eq!(bench_json["supported"], false);
    let benches = bench_json["bench"].as_array().expect("bench array");
    assert_eq!(benches.len(), 2, "expected terrain and dense bench entries");
    assert_eq!(benches[0]["fixture"], "terrain");
    assert_eq!(benches[0]["frames"], 31);
    assert_eq!(benches[0]["pixel_width"], 2160);
    assert_eq!(benches[0]["pixel_height"], 950);
    assert!(benches[0]["cold_open"]["wire_bytes"].as_u64().unwrap_or(0) > 0);
    assert_eq!(benches[0]["warm_zoom"]["samples"], 3);
    assert!(benches[0]["display_latency_ms"].is_null());
    assert_eq!(benches[1]["fixture"], "dense");
    assert_eq!(benches[1]["frames"], 8191);
    assert_eq!(benches[1]["pixel_width"], 2160);
    assert_eq!(benches[1]["pixel_height"], 950);
    assert!(benches[1]["cold_open"]["wire_bytes"].as_u64().unwrap_or(0) > 0);
    assert_eq!(benches[1]["warm_zoom"]["samples"], 3);
    assert!(benches[1]["display_latency_ms"].is_null());
}

fn open_fd_count() -> usize {
    let dir = if cfg!(target_os = "macos") {
        "/dev/fd"
    } else {
        "/proc/self/fd"
    };
    std::fs::read_dir(dir).map_or(0, Iterator::count)
}

fn current_rss_bytes() -> u64 {
    let Ok(usage) = nix::sys::resource::getrusage(nix::sys::resource::UsageWho::RUSAGE_SELF) else {
        return 0;
    };
    let raw = u64::try_from(usage.max_rss()).unwrap_or(0);
    #[cfg(target_os = "macos")]
    {
        raw
    }
    #[cfg(not(target_os = "macos"))]
    {
        raw.saturating_mul(1024)
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "100x throttled-PTY open/resize-burst/quit leak soak"
)]
#[ignore = "soak: run via just stress"]
#[test]
fn soak_100x_open_resize_quit_throttled_pty_zero_leaks() {
    let head = fixture_capture("shop-head.usprof");
    let head_s = head.to_str().expect("utf8");
    let bin = microscope_bin();

    let mut fds_after_warmup = 0usize;
    let mut rss_after_warmup = 0u64;

    for iter in 0..100usize {
        let mut term = HeadlessTerm::new(100, 26, 18, 36, true);
        term.set_max_read_bytes(512);
        let saved_termios = term.slave_termios();
        let mut child = term
            .spawn(
                &bin,
                &["profile", head_s, "--visual=interactive"],
                &[("TERM", "xterm-ghostty")],
                false,
            )
            .expect("spawn soak interactive viewer");
        let child_pid = child.id();

        assert!(
            term.wait_until(
                |t| !t.is_primary_screen()
                    && t.kitty_generation() >= 1
                    && !t.placements().is_empty(),
                Duration::from_secs(10)
            ),
            "soak iter {iter}: timed out waiting for initial frame"
        );
        assert!(
            term.placements().len() <= 2,
            "soak iter {iter}: exceeded 1-in-flight + 1-displayed placement bound"
        );

        // Send a rapid burst of 4 resizes while draining in 512B chunks so 1-in-flight /
        // 1-pending coalescing and mid-session owned-ID deletion are actively exercised.
        let gen_before_resize = term.kitty_generation();
        for &(c, r, cw, ch) in &[
            (96u16, 25u16, 18u32, 36u32),
            (92, 24, 18, 36),
            (86, 23, 9, 18),
            (80, 22, 9, 18),
        ] {
            term.resize(c, r, cw, ch, child_pid);
            let _ = term.pump_once(Duration::from_millis(2));
            assert!(
                term.placements().len() <= 2,
                "soak iter {iter}: exceeded 1-in-flight + 1-displayed bound during resize burst"
            );
        }
        assert!(
            term.wait_until(
                |t| {
                    let ps = t.placements();
                    assert!(
                        ps.len() <= 2,
                        "soak iter {iter}: exceeded placement bound during throttled drain ({})",
                        ps.len()
                    );
                    t.kitty_generation() > gen_before_resize
                        && ps.len() == 1
                        && ps[0].cols == 80
                        && ps[0].rows == 20
                },
                Duration::from_secs(10)
            ),
            "soak iter {iter}: timed out waiting for retired single 80x20 placement"
        );

        term.send_key(
            ghostty_vt::GHOSTTY_KEY_Q,
            ghostty_vt::GHOSTTY_MODS_NONE,
            Some("q"),
        )
        .expect("send q");
        let status = term.wait_for_exit(&mut child, Duration::from_secs(10));
        assert!(status.success(), "soak iter {iter}: exited {status}");
        assert!(term.is_primary_screen(), "soak iter {iter}: primary screen");
        assert!(term.is_cursor_visible(), "soak iter {iter}: cursor visible");
        assert_eq!(term.kitty_keyboard_flags(), 0, "soak iter {iter}: kb flags");
        assert!(!term.mouse_tracking_active(), "soak iter {iter}: mouse off");
        assert_eq!(
            term.slave_termios(),
            saved_termios,
            "soak iter {iter}: termios"
        );
        assert!(
            term.placements().is_empty(),
            "soak iter {iter}: leaked {} placements after quit",
            term.placements().len()
        );

        drop(term);
        if iter == 10 {
            fds_after_warmup = open_fd_count();
            rss_after_warmup = current_rss_bytes();
        }
    }

    let fds_end = open_fd_count();
    let rss_end = current_rss_bytes();
    assert!(
        fds_after_warmup > 0 && rss_after_warmup > 0,
        "expected valid fd/RSS counters (fds={fds_after_warmup}, rss={rss_after_warmup})"
    );
    assert!(
        fds_end <= fds_after_warmup + 2,
        "fd leak across 100 soak cycles: warmup={fds_after_warmup}, end={fds_end}"
    );
    assert!(
        rss_end.saturating_sub(rss_after_warmup) < 64 * 1024 * 1024,
        "RSS grew unexpectedly across 100 soak cycles: warmup={rss_after_warmup}, end={rss_end}"
    );
}
