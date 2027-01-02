//! `microscope-tools term-probe`: 2-second live Kitty capability, round-trip timing,
//! sRGB/Display-P3 swatch, 4-corner mouse coordinate verifier, and `2160x950` `terrain` /
//! `dense` latency benchmark.

use std::collections::BTreeMap;
use std::io::{self, IsTerminal as _, Write as _};
use std::os::fd::AsFd as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use microscope_visual::{
    Anchor, BUILT_IN_VISUALIZERS_WASM, Color, DataResult, Drawing, HostValue, Palette, Payload,
    ProfileFrame, ProfileTree, Projection, RasterOptions, RasterSession, ResolvedScene, Shape,
    ShapeBody, ThemeMode, VisualEngine, encode_value, hit_at, project, resolve_scene,
};
use serde::{Deserialize, Serialize};

use crate::sys::{self, RawModeGuard};

use super::encode::{KittyFormat, encode_inline_frame, encode_inline_park_below};
use super::engine::{EngineEvent, PROBE_TIMEOUT_MS, ProbeOutcome, ProtocolEngine, TerminalCaps};
use super::parser::{KeyEvent, MouseEvent, MouseKind};
use super::presenter::resolve_cell_metrics;
use super::viewer::{ControllerAction, InteractiveController, run_interactive_viewer};

/// Options driving `microscope-tools term-probe`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI boolean flags for term-probe subcommand"
)]
#[derive(Clone, Debug)]
pub struct TermProbeOptions {
    /// Emit structured JSON instead of a human-readable summary.
    pub json: bool,
    /// Render an inline sRGB/Display-P3 swatch and measure transmit + ACK latency.
    pub swatch: bool,
    /// Enter alt-screen to verify 4-corner SGR/SGR-Pixel mouse coordinate calibration.
    pub corners: bool,
    /// Benchmark cold open and `bench_runs` warm highlights/zooms on `terrain` and `dense` at `2160x950`.
    pub bench: bool,
    /// Number of warm highlight and warm zoom iterations per fixture.
    pub bench_runs: usize,
    /// Overall interactive timeout in milliseconds (default 2,000 ms for 2-second probe).
    pub timeout_ms: u64,
    /// Optional path to `profile-cases.json` for loading the canonical `terrain` fixture.
    pub fixture: Option<PathBuf>,
}

impl Default for TermProbeOptions {
    fn default() -> Self {
        Self {
            json: false,
            swatch: false,
            corners: false,
            bench: false,
            bench_runs: 50,
            timeout_ms: 2_000,
            fixture: None,
        }
    }
}

/// Complete machine-readable report emitted by `microscope-tools term-probe`.
#[expect(
    clippy::struct_excessive_bools,
    reason = "flat JSON capability flags matching CLI probe schema"
)]
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TermProbeReport {
    pub os: String,
    pub arch: String,
    pub term: Option<String>,
    pub term_program: Option<String>,
    pub in_tmux: bool,
    pub in_ssh: bool,
    pub stdout_is_tty: bool,
    pub foreground_tty: bool,
    pub supported: bool,
    pub format: Option<String>,
    pub pixel_mouse: bool,
    pub kitty_keyboard: bool,
    pub theme: String,
    pub ws_col: u16,
    pub ws_row: u16,
    pub cell_px: Option<(u16, u16)>,
    pub area_px: Option<(u16, u16)>,
    pub scale: f32,
    pub probe_rtt_ms: f64,
    pub swatch: Option<SwatchReport>,
    pub corners: Option<CornersReport>,
    pub bench: Option<Vec<FixtureBenchReport>>,
}

/// Swatch transmission and ACK verification summary.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SwatchReport {
    pub width: u32,
    pub height: u32,
    pub wire_bytes: usize,
    pub ack_ms: f64,
    pub ok: bool,
    pub colorspaces: Vec<String>,
}

/// Single corner calibration click result.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CornerHit {
    pub corner: String,
    pub expected_logical: (f64, f64),
    pub actual_logical: (f64, f64),
    pub error_px: f64,
    pub passed: bool,
}

/// 4-corner mouse coordinate verification summary.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CornersReport {
    pub verified: u8,
    pub expected: u8,
    pub hits: Vec<CornerHit>,
}

/// Per-stage latency breakdown for a cold open or zoom frame.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StageBreakdown {
    pub project_ms: f64,
    pub guest_ms: f64,
    pub resolve_ms: f64,
    pub raster_ms: f64,
    pub compress_ms: f64,
    pub encode_ms: f64,
    pub write_ack_ms: Option<f64>,
    pub total_ms: f64,
    pub wire_bytes: usize,
    pub queue_depth_max: usize,
}

/// Percentile summary in milliseconds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LatencyPercentiles {
    pub samples: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
    pub avg_wire_bytes: Option<usize>,
}

/// Latency and memory report for a single `2160x950` profile fixture (`terrain` or `dense`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FixtureBenchReport {
    pub fixture: String,
    pub frames: usize,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub runs: usize,
    pub cold_open: StageBreakdown,
    pub warm_highlight: LatencyPercentiles,
    pub warm_zoom: LatencyPercentiles,
    pub warm_zoom_p50_stages: StageBreakdown,
    pub peak_rss_bytes: Option<u64>,
    /// Physical display scanout timing is `None` when screen capture is unavailable.
    pub display_latency_ms: Option<f64>,
}

/// Runs `microscope-tools term-probe`, returning the report and printing either JSON or text.
#[expect(
    clippy::too_many_lines,
    reason = "top-level orchestration of probe, swatch, corners, and bench"
)]
pub fn run_term_probe(opts: &TermProbeOptions) -> Result<TermProbeReport> {
    let term = std::env::var("TERM").ok();
    let term_program = std::env::var("TERM_PROGRAM").ok();
    let in_tmux = std::env::var_os("TMUX").is_some();
    let in_ssh = std::env::var_os("SSH_TTY").is_some()
        || std::env::var_os("SSH_CONNECTION").is_some()
        || std::env::var_os("SSH_CLIENT").is_some();
    let stdout_is_tty = io::stdout().is_terminal();

    let mut foreground_tty = false;
    let mut supported = false;
    let mut format: Option<String> = None;
    let mut pixel_mouse = false;
    let mut kitty_keyboard = false;
    let mut theme = ThemeMode::Dark;
    let mut ws_col = 0u16;
    let mut ws_row = 0u16;
    let mut ws_width_px = 0u16;
    let mut ws_height_px = 0u16;
    let mut cell_px = None;
    let mut area_px = None;
    let mut scale = 1.0f32;
    let mut probe_rtt_ms = 0.0f64;
    let mut probed_caps: Option<TerminalCaps> = None;
    let mut swatch: Option<SwatchReport> = None;

    let dumb = term
        .as_deref()
        .is_some_and(|t| t.eq_ignore_ascii_case("dumb"));
    if stdout_is_tty
        && !dumb
        && super::inline::inline_tty_preflight()
        && let Ok(tty) = sys::open_controlling_tty()
        && sys::is_foreground_tty(tty.as_fd())
    {
        foreground_tty = true;
        if let Ok(ws) = sys::tty_window_size(tty.as_fd()) {
            ws_col = ws.cols;
            ws_row = ws.rows;
            ws_width_px = ws.xpixel;
            ws_height_px = ws.ypixel;
        }
        if let Ok((mut engine, caps_opt, rtt)) = probe_with_rtt(&tty) {
            probe_rtt_ms = rtt.as_secs_f64() * 1_000.0;
            if let Some(caps) = caps_opt {
                supported = true;
                format = Some(match caps.format {
                    KittyFormat::Png => "png".to_owned(),
                    KittyFormat::ZlibRgba => "zlib-rgba".to_owned(),
                });
                pixel_mouse = caps.pixel_mouse;
                kitty_keyboard = caps.kitty_keyboard;
                theme = caps.theme;
                cell_px = caps.cell_px;
                area_px = caps.area_px;
                let (_, _, scale_x10) =
                    resolve_cell_metrics(ws_col, ws_row, ws_width_px, ws_height_px, &caps);
                scale = f32::from(scale_x10) / 10.0;
                probed_caps = Some(caps);

                if opts.swatch && ws_row >= 8 && ws_col >= 40 {
                    swatch = Some(transmit_swatch_inline(
                        &tty,
                        &mut engine,
                        caps,
                        ws_col,
                        ws_row,
                        scale,
                    )?);
                }
            }
        }
    }

    let corners = if opts.corners && supported && probed_caps.is_some() {
        Some(run_four_corner_verifier(Duration::from_millis(
            opts.timeout_ms.max(500),
        ))?)
    } else {
        None
    };

    let bench = if opts.bench {
        let format_for_bench = probed_caps.map_or(KittyFormat::Png, |c| c.format);
        Some(run_profile_latency_bench(
            opts.bench_runs.max(1),
            format_for_bench,
            opts.fixture.as_deref(),
        )?)
    } else {
        None
    };

    let report = TermProbeReport {
        os: std::env::consts::OS.to_owned(),
        arch: std::env::consts::ARCH.to_owned(),
        term,
        term_program,
        in_tmux,
        in_ssh,
        stdout_is_tty,
        foreground_tty,
        supported,
        format,
        pixel_mouse,
        kitty_keyboard,
        theme: theme.as_str().to_owned(),
        ws_col,
        ws_row,
        cell_px,
        area_px,
        scale,
        probe_rtt_ms,
        swatch,
        corners,
        bench,
    };

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", format_report_text(&report));
    }
    Ok(report)
}

fn probe_with_rtt(
    tty: &std::fs::File,
) -> io::Result<(ProtocolEngine, Option<TerminalCaps>, Duration)> {
    let raw = RawModeGuard::enter(tty.as_fd())?;
    let mut engine = ProtocolEngine::new();
    let started = Instant::now();
    let probe_bytes = engine.start_probe(0);
    {
        let mut stdout = io::stdout().lock();
        stdout.write_all(&probe_bytes)?;
        stdout.flush()?;
    }

    let deadline = Duration::from_millis(PROBE_TIMEOUT_MS);
    let mut buf = [0u8; 4_096];
    let mut caps: Option<TerminalCaps> = None;
    loop {
        let elapsed = started.elapsed();
        let now_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        if let Some(EngineEvent::ProbeFinished(outcome)) = engine.tick(now_ms) {
            if let ProbeOutcome::Supported(c) = outcome {
                caps = Some(c);
            }
            break;
        }
        let rem = deadline.saturating_sub(elapsed);
        if rem.is_zero() {
            break;
        }
        if !sys::poll_readable(tty.as_fd(), rem)? {
            continue;
        }
        match sys::read_fd(tty.as_fd(), &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                let mut done = false;
                for ev in engine.feed(buf.get(..n).unwrap_or(&[]), now_ms) {
                    if let EngineEvent::ProbeFinished(outcome) = ev {
                        if let ProbeOutcome::Supported(c) = outcome {
                            caps = Some(c);
                        }
                        done = true;
                    }
                }
                if done {
                    break;
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted
                    || e.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => break,
        }
    }
    let rtt = started.elapsed();
    drop(raw);
    Ok((engine, caps, rtt))
}

fn transmit_swatch_inline(
    tty: &std::fs::File,
    engine: &mut ProtocolEngine,
    caps: TerminalCaps,
    ws_col: u16,
    ws_row: u16,
    scale: f32,
) -> Result<SwatchReport> {
    let drawing = build_swatch_drawing(caps.theme);
    let palette = match caps.theme {
        ThemeMode::Light => Palette::light(),
        ThemeMode::Dark => Palette::dark(),
    };
    let scene = resolve_scene(&drawing, &palette)?;
    let mut session = RasterSession::new();
    let img = session.rasterize_scene(
        &scene,
        RasterOptions {
            scale,
            ..RasterOptions::default()
        },
    )?;
    let payload = match caps.format {
        KittyFormat::Png => microscope_visual::encode_rgba_png(img.width, img.height, &img.rgba)?,
        KittyFormat::ZlibRgba => microscope_visual::encode_rgba_zlib(&img.rgba)?,
    };
    let cols = ws_col.clamp(20, 44);
    let rows = ws_row.saturating_sub(2).clamp(3, 6);
    let id = engine.alloc_owned_id();
    engine.set_inflight_id(Some(id));
    let wire = encode_inline_frame(id, caps.format, img.width, img.height, cols, rows, &payload);
    let wire_bytes = wire.len();

    let raw = RawModeGuard::enter(tty.as_fd())?;
    let started = Instant::now();
    let write_res = {
        let mut stdout = io::stdout().lock();
        stdout.write_all(&wire).and_then(|()| stdout.flush())
    };
    if let Err(err) = write_res {
        engine.set_inflight_id(None);
        let del = engine.delete_owned_id(id).unwrap_or_default();
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(b"\x1b\\");
        let _ = stdout.write_all(&del);
        let _ = stdout.flush();
        drop(raw);
        return Err(err.into());
    }
    let mut ack_ok = false;
    let ack_deadline = Duration::from_millis(500);
    let mut buf = [0u8; 1_024];
    'ack: while started.elapsed() < ack_deadline {
        let rem = ack_deadline.saturating_sub(started.elapsed());
        if !sys::poll_readable(tty.as_fd(), rem)? {
            continue;
        }
        match sys::read_fd(tty.as_fd(), &mut buf) {
            Ok(0) => break 'ack,
            Ok(n) => {
                let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                for ev in engine.feed(buf.get(..n).unwrap_or(&[]), now_ms) {
                    if let EngineEvent::FrameAck { id: ack_id, ok, .. } = ev
                        && ack_id == id
                    {
                        ack_ok = ok;
                        break 'ack;
                    }
                }
            }
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted
                    || e.kind() == io::ErrorKind::WouldBlock => {}
            Err(_) => break 'ack,
        }
    }
    let ack_ms = started.elapsed().as_secs_f64() * 1_000.0;
    if ack_ok {
        let park = encode_inline_park_below(rows);
        let mut stdout = io::stdout().lock();
        let _ = stdout.write_all(&park);
        let _ = stdout.write_all(b"\n");
        let _ = stdout.flush();
    } else {
        engine.set_inflight_id(None);
        if let Some(del) = engine.delete_owned_id(id) {
            let mut stdout = io::stdout().lock();
            let _ = stdout.write_all(&del);
            let _ = stdout.flush();
        }
    }
    drop(raw);

    Ok(SwatchReport {
        width: img.width,
        height: img.height,
        wire_bytes,
        ack_ms,
        ok: ack_ok,
        colorspaces: vec!["sRGB".to_owned(), "Display-P3-boundary".to_owned()],
    })
}

fn rect_shape(
    bounds: (f64, f64, f64, f64),
    radius: Option<f64>,
    fill: Option<Color>,
    stroke: Option<(Color, f64)>,
    select: Option<String>,
) -> Shape {
    let (x, y, width, height) = bounds;
    Shape {
        body: ShapeBody::Rect {
            x,
            y,
            width,
            height,
            radius,
        },
        fill,
        stroke: stroke.map(|(c, _)| c),
        stroke_width: stroke.map(|(_, w)| w),
        opacity: None,
        dash: Vec::new(),
        title: select.clone(),
        select,
    }
}

const fn text_shape(
    x: f64,
    y: f64,
    text: String,
    size: f64,
    fill: Color,
    anchor: Anchor,
    mono: bool,
) -> Shape {
    Shape {
        body: ShapeBody::Text {
            x,
            y,
            text,
            size: Some(size),
            weight: None,
            mono,
            anchor,
            middle_baseline: false,
        },
        fill: Some(fill),
        stroke: None,
        stroke_width: None,
        opacity: None,
        dash: Vec::new(),
        title: None,
        select: None,
    }
}

fn build_swatch_drawing(theme: ThemeMode) -> Drawing {
    let bg = match theme {
        ThemeMode::Dark => Color::Rgb(0x14, 0x17, 0x1f),
        ThemeMode::Light => Color::Rgb(0xf7, 0xf8, 0xfa),
    };
    let fg = match theme {
        ThemeMode::Dark => Color::Rgb(0xe6, 0xeb, 0xf5),
        ThemeMode::Light => Color::Rgb(0x1b, 0x22, 0x30),
    };
    let swatches: &[(&str, Color)] = &[
        ("sRGB R", Color::Rgb(0xe5, 0x39, 0x35)),
        ("sRGB G", Color::Rgb(0x43, 0xa0, 0x47)),
        ("sRGB B", Color::Rgb(0x1e, 0x88, 0xe5)),
        ("P3 Red", Color::Rgb(0xff, 0x2a, 0x2a)),
        ("P3 Grn", Color::Rgb(0x00, 0xd9, 0x64)),
        ("Gray50", Color::Rgb(0x80, 0x80, 0x80)),
    ];
    let mut shapes = vec![rect_shape(
        (0.0, 0.0, 360.0, 96.0),
        Some(4.0),
        Some(bg),
        None,
        None,
    )];
    let box_w = 54.0;
    for (idx, &(label, color)) in swatches.iter().enumerate() {
        #[expect(clippy::cast_precision_loss, reason = "swatch index <= 6")]
        let x = (idx as f64).mul_add(box_w + 4.0, 8.0);
        shapes.push(rect_shape(
            (x, 26.0, box_w, 44.0),
            Some(3.0),
            Some(color),
            Some((fg, 1.0)),
            None,
        ));
        shapes.push(text_shape(
            box_w.mul_add(0.5, x),
            84.0,
            label.to_owned(),
            10.0,
            fg,
            Anchor::Middle,
            true,
        ));
    }
    shapes.push(text_shape(
        10.0,
        17.0,
        "microscope term-probe: sRGB / Display-P3 swatch".to_owned(),
        11.0,
        fg,
        Anchor::Start,
        false,
    ));
    Drawing {
        width: 360.0,
        height: 96.0,
        caption: Some("term-probe swatch".to_owned()),
        time_axis: None,
        bands: None,
        shapes,
    }
}

struct CornersController {
    deadline: Instant,
    data_rev: u64,
    verified_mask: u8,
    hits: Vec<CornerHit>,
}

impl CornersController {
    fn new(timeout: Duration) -> Self {
        Self {
            deadline: Instant::now() + timeout,
            data_rev: 1,
            verified_mask: 0,
            hits: Vec::new(),
        }
    }

    fn corner_boxes(width: f64, height: f64) -> [(&'static str, f64, f64, f64, f64); 4] {
        let bw = (width * 0.16).clamp(36.0, 96.0);
        let bh = (height * 0.22).clamp(28.0, 72.0);
        let pad = 8.0;
        [
            ("top-left", pad, pad, bw, bh),
            ("top-right", (width - pad - bw).max(pad), pad, bw, bh),
            ("bottom-left", pad, (height - pad - bh).max(pad), bw, bh),
            (
                "bottom-right",
                (width - pad - bw).max(pad),
                (height - pad - bh).max(pad),
                bw,
                bh,
            ),
        ]
    }
}

impl InteractiveController for CornersController {
    fn build_scene(
        &mut self,
        _job_id: u64,
        width: f64,
        height: f64,
        theme: ThemeMode,
    ) -> Result<Option<ResolvedScene>, microscope_visual::Error> {
        let palette = match theme {
            ThemeMode::Light => Palette::light(),
            ThemeMode::Dark => Palette::dark(),
        };
        let bg = match theme {
            ThemeMode::Dark => Color::Rgb(0x11, 0x14, 0x1b),
            ThemeMode::Light => Color::Rgb(0xf6, 0xf7, 0xfa),
        };
        let fg = match theme {
            ThemeMode::Dark => Color::Rgb(0xe6, 0xeb, 0xf5),
            ThemeMode::Light => Color::Rgb(0x16, 0x1b, 0x26),
        };
        let mut shapes = vec![rect_shape(
            (0.0, 0.0, width, height),
            None,
            Some(bg),
            None,
            None,
        )];
        for (idx, &(name, x, y, bw, bh)) in Self::corner_boxes(width, height).iter().enumerate() {
            let done = (self.verified_mask & (1u8 << idx)) != 0;
            let fill = if done {
                Color::Rgb(0x2e, 0x7d, 0x32)
            } else {
                Color::Rgb(0x1e, 0x88, 0xe5)
            };
            shapes.push(rect_shape(
                (x, y, bw, bh),
                Some(4.0),
                Some(fill),
                Some((fg, 1.5)),
                Some(name.to_owned()),
            ));
            shapes.push(text_shape(
                bw.mul_add(0.5, x),
                bh.mul_add(0.5, y) + 4.0,
                if done {
                    format!("{name} OK")
                } else {
                    name.to_owned()
                },
                11.0,
                Color::Rgb(0xff, 0xff, 0xff),
                Anchor::Middle,
                true,
            ));
        }
        let drawing = Drawing {
            width,
            height,
            caption: Some("4-corner mouse verifier".to_owned()),
            time_axis: None,
            bands: None,
            shapes,
        };
        Ok(Some(resolve_scene(&drawing, &palette)?))
    }

    fn data_rev(&self) -> u64 {
        self.data_rev
    }

    fn on_key(&mut self, key: KeyEvent, _scene: Option<&ResolvedScene>) -> ControllerAction {
        match key {
            KeyEvent::Char('q' | 'Q') | KeyEvent::Esc | KeyEvent::Ctrl('c') => {
                ControllerAction::Quit
            }
            _ => ControllerAction::None,
        }
    }

    fn on_mouse(
        &mut self,
        ev: MouseEvent,
        logical_pos: Option<(f64, f64)>,
        scene: Option<&ResolvedScene>,
    ) -> ControllerAction {
        let MouseKind::Press(0) = ev.kind else {
            return ControllerAction::None;
        };
        let (Some((lx, ly)), Some(sc)) = (logical_pos, scene) else {
            return ControllerAction::None;
        };
        let Some(hit) = hit_at(sc, lx, ly) else {
            return ControllerAction::RedrawStatus;
        };
        let Some(corner_name) = hit.select.as_deref() else {
            return ControllerAction::None;
        };
        let boxes = Self::corner_boxes(sc.width, sc.height);
        if let Some((idx, &(_, x, y, bw, bh))) = boxes
            .iter()
            .enumerate()
            .find(|&(_, &(name, ..))| name == corner_name)
        {
            let cx = bw.mul_add(0.5, x);
            let cy = bh.mul_add(0.5, y);
            let err = (lx - cx).hypot(ly - cy);
            if (self.verified_mask & (1u8 << idx)) == 0 {
                self.verified_mask |= 1u8 << idx;
                self.hits.push(CornerHit {
                    corner: corner_name.to_owned(),
                    expected_logical: (cx, cy),
                    actual_logical: (lx, ly),
                    error_px: err,
                    passed: true,
                });
                self.data_rev = self.data_rev.saturating_add(1);
                if self.verified_mask == 0b1111 {
                    return ControllerAction::Quit;
                }
                return ControllerAction::RedrawFrame;
            }
        }
        ControllerAction::RedrawStatus
    }

    fn on_tick(&mut self) -> ControllerAction {
        if self.verified_mask == 0b1111 || Instant::now() >= self.deadline {
            ControllerAction::Quit
        } else {
            ControllerAction::None
        }
    }

    fn status_lines(&self) -> (String, Option<String>) {
        let count = self.verified_mask.count_ones();
        (
            format!("4-corner mouse verifier: {count}/4 corners clicked"),
            Some("Click TL, TR, BL, BR blue targets | Esc/q abort".to_owned()),
        )
    }
}

fn run_four_corner_verifier(timeout: Duration) -> Result<CornersReport> {
    let mut ctrl = CornersController::new(timeout);
    let _ = run_interactive_viewer(&mut ctrl)?;
    Ok(CornersReport {
        verified: u8::try_from(ctrl.verified_mask.count_ones()).unwrap_or(0),
        expected: 4,
        hits: ctrl.hits,
    })
}

#[derive(Deserialize)]
struct ProfileCasesFile {
    trees: BTreeMap<String, ProfileTree>,
}

fn build_dense_tree() -> ProfileTree {
    let mut frames = Vec::with_capacity(8_191);
    let mut stack: Vec<(usize, Option<usize>, usize)> = vec![(1, None, 0)];
    while let Some((heap_idx, parent, depth)) = stack.pop() {
        let pos = frames.len();
        let is_leaf = heap_idx >= 4_096;
        let self_weight = if is_leaf { 1_000.0 } else { 0.0 };
        let inclusive = 1_000.0 * f64::from(1_u32 << (12 - depth));
        frames.push(ProfileFrame {
            key: pos.to_string(),
            name: format!("node_{heap_idx}"),
            parent,
            depth,
            self_weight,
            inclusive,
            baseline: None,
        });
        if !is_leaf {
            stack.push((2 * heap_idx + 1, Some(pos), depth + 1));
            stack.push((2 * heap_idx, Some(pos), depth + 1));
        }
    }
    ProfileTree {
        frames,
        unit: "nanoseconds".to_owned(),
        from_ns: None,
        to_ns: None,
        resolution: None,
        truncated: false,
        functions: None,
    }
}

fn load_terrain_tree(explicit_path: Option<&std::path::Path>) -> Result<ProfileTree> {
    if let Some(path) = explicit_path {
        let raw = std::fs::read_to_string(path)?;
        let parsed: ProfileCasesFile = serde_json::from_str(&raw)?;
        let tree =
            parsed.trees.get("terrain").cloned().ok_or_else(|| {
                anyhow::anyhow!("fixture `{}` has no `terrain` tree", path.display())
            })?;
        return Ok(tree);
    }
    let candidates = [
        PathBuf::from("crates/microscope-visual/fixtures/profile-cases.json"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../microscope-visual/fixtures/profile-cases.json"),
    ];
    for path in candidates {
        if let Ok(raw) = std::fs::read_to_string(&path)
            && let Ok(parsed) = serde_json::from_str::<ProfileCasesFile>(&raw)
            && let Some(tree) = parsed.trees.get("terrain")
        {
            return Ok(tree.clone());
        }
    }
    // Deterministic fallback synthetic terrain tree (~255 frames) if run outside repo tree.
    let mut frames = Vec::with_capacity(255);
    let mut stack: Vec<(usize, Option<usize>, usize)> = vec![(1, None, 0)];
    while let Some((idx, parent, depth)) = stack.pop() {
        let pos = frames.len();
        let is_leaf = idx >= 128;
        frames.push(ProfileFrame {
            key: pos.to_string(),
            name: format!("terrain_fn_{idx}"),
            parent,
            depth,
            self_weight: if is_leaf { 1_000.0 } else { 100.0 },
            inclusive: 1_000.0 * f64::from(1_u32 << (7 - depth)),
            baseline: None,
        });
        if !is_leaf {
            stack.push((2 * idx + 1, Some(pos), depth + 1));
            stack.push((2 * idx, Some(pos), depth + 1));
        }
    }
    Ok(ProfileTree {
        frames,
        unit: "nanoseconds".to_owned(),
        from_ns: None,
        to_ns: None,
        resolution: None,
        truncated: false,
        functions: None,
    })
}

fn percentile(sorted: &[f64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    #[expect(
        clippy::cast_precision_loss,
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "percentile index into small latency sample slice"
    )]
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted
        .get(idx.min(sorted.len() - 1))
        .copied()
        .unwrap_or(0.0)
}

fn render_pipeline_once(
    compiled: &microscope_visual::CompiledVisualModule,
    which: u32,
    session: &mut RasterSession,
    png_encoder: &mut microscope_visual::PngEncoder,
    tree: &ProfileTree,
    focus: Option<&str>,
    format: KittyFormat,
) -> Result<(StageBreakdown, ResolvedScene, (u32, u32))> {
    const LOGICAL_W: f64 = 1080.0;
    const LOGICAL_H: f64 = 475.0;
    const SCALE: f32 = 2.0;

    let t0 = Instant::now();
    let projected = project(
        Projection::Flame,
        &BTreeMap::new(),
        &DataResult::Tree(tree.clone()),
        LOGICAL_W,
        0.0,
        LOGICAL_H,
        focus,
        &BTreeMap::new(),
    )?;
    let t_project = t0.elapsed();

    let palette = Palette::dark();
    let request = HostValue::Record(vec![
        ("input".to_owned(), projected.input),
        (
            "context".to_owned(),
            HostValue::Record(vec![
                ("previous".to_owned(), HostValue::Null),
                ("paths".to_owned(), HostValue::Record(Vec::new())),
                ("width".to_owned(), HostValue::Num(LOGICAL_W)),
                ("height".to_owned(), HostValue::Num(LOGICAL_H)),
                ("theme".to_owned(), HostValue::Str("dark".to_owned())),
                ("palette".to_owned(), palette.to_host_value()),
                ("zones".to_owned(), HostValue::List(Vec::new())),
                ("path_offsets".to_owned(), HostValue::Record(Vec::new())),
            ]),
        ),
        (
            "state".to_owned(),
            HostValue::Record(vec![
                ("controls".to_owned(), HostValue::Record(Vec::new())),
                ("selected".to_owned(), HostValue::Null),
            ]),
        ),
    ]);
    let encoded = encode_value(&request);
    let t1 = Instant::now();
    let answer = compiled.draw(which, &encoded, Some(tree.frames.len()))?;
    let t_guest = t1.elapsed();

    let Payload::Drawing(drawing) = answer.payload else {
        anyhow::bail!("profile export did not return Drawing");
    };
    let t2 = Instant::now();
    let scene = resolve_scene(&drawing, &palette)?;
    let t_resolve = t2.elapsed();

    let t3 = Instant::now();
    let (img_w, img_h, rgba) = session.rasterize_scene_ref(
        &scene,
        RasterOptions {
            scale: SCALE,
            ..RasterOptions::default()
        },
    )?;
    let t_raster = t3.elapsed();

    let t4 = Instant::now();
    let payload = match format {
        KittyFormat::Png => png_encoder.encode_opaque_rgba_as_rgb(img_w, img_h, rgba)?,
        KittyFormat::ZlibRgba => microscope_visual::encode_rgba_zlib(rgba)?,
    };
    let t_compress = t4.elapsed();

    let t5 = Instant::now();
    let apc = super::encode::encode_alt_frame(0x0100_0001, format, img_w, img_h, 120, 26, &payload);
    let t_encode = t5.elapsed();
    let total = t0.elapsed();

    Ok((
        StageBreakdown {
            project_ms: t_project.as_secs_f64() * 1_000.0,
            guest_ms: t_guest.as_secs_f64() * 1_000.0,
            resolve_ms: t_resolve.as_secs_f64() * 1_000.0,
            raster_ms: t_raster.as_secs_f64() * 1_000.0,
            compress_ms: t_compress.as_secs_f64() * 1_000.0,
            encode_ms: t_encode.as_secs_f64() * 1_000.0,
            write_ack_ms: None,
            total_ms: total.as_secs_f64() * 1_000.0,
            wire_bytes: apc.len(),
            queue_depth_max: 1,
        },
        scene,
        (img_w, img_h),
    ))
}

#[expect(
    clippy::too_many_lines,
    reason = "runs cold open, warm highlight, and warm zoom latency sweeps across benchmark fixtures"
)]
fn run_profile_latency_bench(
    runs: usize,
    format: KittyFormat,
    fixture_path: Option<&std::path::Path>,
) -> Result<Vec<FixtureBenchReport>> {
    let fixture_names = ["terrain", "dense"];
    let mut reports = Vec::with_capacity(fixture_names.len());

    for name in fixture_names {
        let tree = if name == "terrain" {
            load_terrain_tree(fixture_path)?
        } else {
            build_dense_tree()
        };
        let engine = VisualEngine::new();
        let compiled = engine.compile(BUILT_IN_VISUALIZERS_WASM)?;
        let which = compiled.index_of("profile").ok_or_else(|| {
            microscope_visual::Error::Module("missing built-in `profile` export".to_owned())
        })?;
        let mut session = RasterSession::new();
        let mut png_encoder = microscope_visual::PngEncoder::new();

        // Cold open
        let (cold_open, cold_scene, (pixel_width, pixel_height)) = render_pipeline_once(
            &compiled,
            which,
            &mut session,
            &mut png_encoder,
            &tree,
            None,
            format,
        )?;

        // Warm highlights (hit_at + status readout formatting)
        let mut hi_samples = Vec::with_capacity(runs);
        for i in 0..runs {
            #[expect(clippy::cast_precision_loss, reason = "benchmark index <= runs")]
            let x = 20.0 + ((i * 73) % 1020) as f64;
            #[expect(clippy::cast_precision_loss, reason = "benchmark index <= runs")]
            let y = 12.0 + ((i * 29) % 240) as f64;
            let t0 = Instant::now();
            let hit = hit_at(&cold_scene, x, y);
            let label = hit
                .as_ref()
                .and_then(|h| h.select.as_deref().or(h.title.as_deref()))
                .unwrap_or("root");
            let strip = super::encode::encode_status_strip(26, 120, label, Some("hint"));
            std::hint::black_box(&strip);
            hi_samples.push(t0.elapsed().as_secs_f64() * 1_000.0);
        }
        hi_samples.sort_by(f64::total_cmp);

        // Warm zooms across distinct focus targets
        let focus_keys: Vec<&str> = tree
            .frames
            .iter()
            .filter(|f| f.depth >= 1 && f.depth <= 4)
            .take(runs.max(8))
            .map(|f| f.key.as_str())
            .collect();
        let mut zoom_stages = Vec::with_capacity(runs);
        for i in 0..runs {
            let focus = focus_keys.get(i % focus_keys.len().max(1)).copied();
            let (stages, _, _) = render_pipeline_once(
                &compiled,
                which,
                &mut session,
                &mut png_encoder,
                &tree,
                focus,
                format,
            )?;
            zoom_stages.push(stages);
        }
        let mut zoom_totals: Vec<f64> = zoom_stages.iter().map(|s| s.total_ms).collect();
        zoom_totals.sort_by(f64::total_cmp);
        let avg_wire = zoom_stages
            .iter()
            .map(|s| s.wire_bytes)
            .sum::<usize>()
            .checked_div(zoom_stages.len());
        let p50_idx = zoom_stages
            .iter()
            .enumerate()
            .min_by(|(_, a), (_, b)| {
                let p50 = percentile(&zoom_totals, 0.50);
                (a.total_ms - p50)
                    .abs()
                    .total_cmp(&(b.total_ms - p50).abs())
            })
            .map_or(0, |(idx, _)| idx);
        let warm_zoom_p50_stages = zoom_stages
            .get(p50_idx)
            .cloned()
            .unwrap_or_else(|| cold_open.clone());

        reports.push(FixtureBenchReport {
            fixture: name.to_owned(),
            frames: tree.frames.len(),
            pixel_width,
            pixel_height,
            runs,
            cold_open,
            warm_highlight: LatencyPercentiles {
                samples: hi_samples.len(),
                p50_ms: percentile(&hi_samples, 0.50),
                p95_ms: percentile(&hi_samples, 0.95),
                max_ms: hi_samples.last().copied().unwrap_or(0.0),
                avg_wire_bytes: None,
            },
            warm_zoom: LatencyPercentiles {
                samples: zoom_totals.len(),
                p50_ms: percentile(&zoom_totals, 0.50),
                p95_ms: percentile(&zoom_totals, 0.95),
                max_ms: zoom_totals.last().copied().unwrap_or(0.0),
                avg_wire_bytes: avg_wire,
            },
            warm_zoom_p50_stages,
            peak_rss_bytes: sys::current_peak_rss_bytes(),
            display_latency_ms: None,
        });
    }
    Ok(reports)
}

fn format_report_text(report: &TermProbeReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "microscope term-probe ({}/{})", report.os, report.arch);
    let safe_term = report.term.as_deref().map_or_else(
        || "<unset>".to_owned(),
        super::encode::sanitize_terminal_text,
    );
    let safe_prog = report.term_program.as_deref().map_or_else(
        || "<unset>".to_owned(),
        super::encode::sanitize_terminal_text,
    );
    let _ = writeln!(
        out,
        "  env: TERM={safe_term} TERM_PROGRAM={safe_prog} tmux={} ssh={} tty={} fg={}",
        report.in_tmux, report.in_ssh, report.stdout_is_tty, report.foreground_tty
    );
    let _ = writeln!(
        out,
        "  kitty: supported={} format={} rtt={:.2}ms theme={} scale={:.1}x",
        report.supported,
        report.format.as_deref().unwrap_or("none"),
        report.probe_rtt_ms,
        report.theme,
        report.scale
    );
    let _ = writeln!(
        out,
        "  input/geometry: grid={}x{} cell_px={:?} area_px={:?} pixel_mouse={} kitty_kb={}",
        report.ws_col,
        report.ws_row,
        report.cell_px,
        report.area_px,
        report.pixel_mouse,
        report.kitty_keyboard
    );
    if let Some(s) = &report.swatch {
        let _ = writeln!(
            out,
            "  swatch: {}x{}px wire={}B ack={:.2}ms ok={} spaces={}",
            s.width,
            s.height,
            s.wire_bytes,
            s.ack_ms,
            s.ok,
            s.colorspaces.join(",")
        );
    }
    if let Some(c) = &report.corners {
        let _ = writeln!(out, "  corners: {}/{} verified", c.verified, c.expected);
    }
    if let Some(benches) = &report.bench {
        for b in benches {
            let _ = writeln!(
                out,
                "  bench {} ({} frames @ {}x{}, {} runs): cold={:.2}ms ({}B) warm_highlight p50={:.3}ms p95={:.3}ms | warm_zoom p50={:.2}ms p95={:.2}ms ({}B avg) rss={:?}B display=unmeasured",
                b.fixture,
                b.frames,
                b.pixel_width,
                b.pixel_height,
                b.runs,
                b.cold_open.total_ms,
                b.cold_open.wire_bytes,
                b.warm_highlight.p50_ms,
                b.warm_highlight.p95_ms,
                b.warm_zoom.p50_ms,
                b.warm_zoom.p95_ms,
                b.warm_zoom.avg_wire_bytes.unwrap_or(0),
                b.peak_rss_bytes,
            );
        }
    }
    out
}
