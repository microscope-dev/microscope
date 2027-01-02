//! Live TTY driver for inline scrollback Kitty graphics (`--visual=inline`).

use std::io::{self, IsTerminal as _, Write as _};
use std::os::fd::AsFd as _;
use std::time::{Duration, Instant};

use microscope_visual::{LEVEL_HEIGHT, RasterImage};

use crate::sys::{self, InteractiveSignal, RawModeGuard, SignalPipe, TtyWindowSize};

use super::encode::{INLINE_MAX_LEVELS, clamp_inline_rows};
use super::engine::{EngineEvent, PROBE_TIMEOUT_MS, ProbeOutcome, ProtocolEngine, TerminalCaps};

/// Maximum time to wait for a terminal's `OK` reply after writing an inline frame.
const INLINE_ACK_TIMEOUT: Duration = Duration::from_millis(2_000);

/// Default fallback cell dimensions (logical px) when neither `CSI 16 t` nor `TIOCGWINSZ`
/// reports pixel dimensions.
const DEFAULT_CELL_W_PX: f64 = 9.0;
const DEFAULT_CELL_H_PX: f64 = 18.0;

/// Computed terminal layout geometry for an inline scrollback visual.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct InlineGeometry {
    /// Logical drawing width in CSS/drawing pixels.
    pub logical_width: f64,
    /// Logical drawing height in CSS/drawing pixels (capped at 22 stack levels / `ws_row - 1`).
    pub logical_height: f64,
    /// Device pixel ratio (`1.0` or `2.0`).
    pub scale: f32,
    pub(crate) cell_px: (f64, f64),
    /// Grid columns occupied by the placement (`c=`).
    pub cols: u16,
    /// Grid rows occupied by the placement (`r=`, clamped to `<= ws_row - 1`).
    pub rows: u16,
    /// Full terminal viewport height in rows (`ws_row`).
    pub ws_row: u16,
}

impl InlineGeometry {
    /// Shrink the placement to the drawing and return its device pixel scale.
    pub(crate) fn fit(&mut self, scene: &mut microscope_visual::ResolvedScene) -> f32 {
        let scale;
        (self.cols, self.rows, scale) = super::fit_scene(scene, self.cols, self.rows, self.cell_px);
        scale
    }
}

/// Outcome of attempting an inline terminal visualization.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InlineOutcome {
    /// Kitty graphics image was transmitted, acknowledged, and cursor parked below.
    Rendered,
    /// Terminal did not support Kitty graphics (or gate failed); caller should render text.
    FallbackToText,
}

/// Computes cell-aligned logical and backing pixel dimensions for an inline chart.
///
/// Caps vertical height at `min(desired_logical_height, 22 * LEVEL_HEIGHT)` and
/// `ws_row.saturating_sub(1)` cell rows so `CSI <N> A` never clamps at screen row 1.
#[must_use]
pub fn compute_inline_geometry(
    ws: TtyWindowSize,
    caps: &TerminalCaps,
    desired_logical_height: f64,
) -> Option<InlineGeometry> {
    if ws.cols == 0 || ws.rows < 2 {
        return None;
    }

    // Resolve device pixel dimensions per cell from CSI 16 t, CSI 14 t, or TIOCGWINSZ.
    let (col_px, row_px) = if let Some((cw, ch)) = caps.cell_px {
        (f64::from(cw), f64::from(ch))
    } else if let Some((aw, ah)) = caps.area_px {
        (
            f64::from(aw) / f64::from(ws.cols),
            f64::from(ah) / f64::from(ws.rows),
        )
    } else if ws.xpixel > 0 && ws.ypixel > 0 {
        (
            f64::from(ws.xpixel) / f64::from(ws.cols),
            f64::from(ws.ypixel) / f64::from(ws.rows),
        )
    } else {
        (DEFAULT_CELL_W_PX, DEFAULT_CELL_H_PX)
    };

    if col_px <= 0.0 || row_px <= 0.0 {
        return None;
    }

    // Infer Retina 2x scale when device cell height >= 28px (typical 14-18pt Retina = 30-38px).
    let scale = if row_px >= 28.0 { 2.0_f32 } else { 1.0_f32 };
    let scale_f64 = f64::from(scale);
    let logical_col_px = col_px / scale_f64;
    let logical_row_px = row_px / scale_f64;

    #[expect(clippy::cast_precision_loss, reason = "INLINE_MAX_LEVELS = 22")]
    let max_logical_h = (INLINE_MAX_LEVELS as f64) * LEVEL_HEIGHT;
    let target_logical_h = desired_logical_height.clamp(LEVEL_HEIGHT * 2.0, max_logical_h);

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "clamped positive cell row count"
    )]
    let desired_rows = (target_logical_h / logical_row_px)
        .ceil()
        .clamp(1.0, f64::from(u16::MAX)) as u16;
    let rows = clamp_inline_rows(desired_rows, ws.rows)?;

    let logical_width = (f64::from(ws.cols) * logical_col_px).clamp(160.0, 4096.0);
    let logical_height = (f64::from(rows) * logical_row_px).clamp(LEVEL_HEIGHT, max_logical_h);

    Some(InlineGeometry {
        logical_width,
        logical_height,
        scale,
        cell_px: (col_px, row_px),
        cols: ws.cols,
        rows,
        ws_row: ws.rows,
    })
}

/// Exit code returned when `--visual` is explicitly passed on a terminal that
/// cannot render Kitty graphics (non-TTY, backgrounded, `TERM=dumb`, `tmux`, or
/// unresponsive to the Kitty graphics probe).
pub const EXIT_UNSUPPORTED_VISUAL: u8 = 2;

/// Reason an explicit `--visual` request cannot render Kitty terminal graphics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VisualTerminalFailure {
    /// Standard output is not connected to a TTY (piped or redirected).
    NonTty,
    /// The process is not in the controlling terminal's foreground process group.
    Backgrounded,
    /// `TERM=dumb` disables terminal graphics probing.
    DumbTerm,
    /// Running inside `tmux`, which strips unwrapped Kitty graphics APC payloads.
    Tmux,
    /// Terminal pane is too small (`cols == 0` or `rows < 2`).
    TooSmall,
    /// Terminal refused or did not answer the `DA1`-fenced Kitty graphics probe.
    UnsupportedKitty,
}

/// Error returned when `--visual` is explicitly requested on an unsupported terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UnsupportedVisualError {
    pub mode: &'static str,
    pub reason: VisualTerminalFailure,
}

impl std::fmt::Display for UnsupportedVisualError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&visual_unsupported_message(self.mode, self.reason))
    }
}

impl std::error::Error for UnsupportedVisualError {}

/// Formats a clear, actionable stderr message explaining why `--visual` aborted.
#[must_use]
pub fn visual_unsupported_message(mode: &str, reason: VisualTerminalFailure) -> String {
    match reason {
        VisualTerminalFailure::NonTty => format!(
            "error: --visual={mode} requires an interactive terminal (stdout is not a TTY). \
             Omit --visual for text output or use --selection-json."
        ),
        VisualTerminalFailure::Backgrounded => format!(
            "error: --visual={mode} requires a foreground terminal (process is backgrounded). \
             Bring it to the foreground or omit --visual."
        ),
        VisualTerminalFailure::DumbTerm => format!(
            "error: --visual={mode} requires a terminal with Kitty graphics support \
             (TERM=dumb is not supported). Omit --visual for text output or use --web."
        ),
        VisualTerminalFailure::Tmux => format!(
            "error: --visual={mode} requires a terminal with Kitty graphics support \
             (tmux does not pass through unwrapped Kitty graphics). Run outside tmux in \
             Ghostty, Rex, Herdr, or Kitty, omit --visual for text output, or use --web."
        ),
        VisualTerminalFailure::TooSmall => format!(
            "error: --visual={mode} requires a terminal pane with at least 2 rows and 1 column. \
             Resize the pane or omit --visual for text output."
        ),
        VisualTerminalFailure::UnsupportedKitty => format!(
            "error: --visual={mode} requires a terminal with Kitty graphics support \
             (this terminal did not respond to the Kitty graphics probe). Try Ghostty, Rex, \
             Herdr, or Kitty, omit --visual for text output, or use --web."
        ),
    }
}

/// Checks whether stdout is a foreground non-`dumb` TTY without writing any bytes.
pub fn preflight_visual_terminal() -> Result<(), VisualTerminalFailure> {
    if !io::stdout().is_terminal() {
        return Err(VisualTerminalFailure::NonTty);
    }
    if std::env::var("TERM").is_ok_and(|t| t.eq_ignore_ascii_case("dumb")) {
        return Err(VisualTerminalFailure::DumbTerm);
    }
    let stdout = io::stdout();
    if !sys::is_foreground_tty(stdout.as_fd()) {
        return Err(VisualTerminalFailure::Backgrounded);
    }
    Ok(())
}

/// Checks whether inline graphics may probe the terminal without risking `SIGTTOU`
/// or leaking escape sequences into piped stdout or `TERM=dumb`.
#[must_use]
pub fn inline_tty_preflight() -> bool {
    preflight_visual_terminal().is_ok()
}

/// Runs preflight checks and the `150 ms` `DA1`-fenced Kitty capability probe,
/// returning `Ok(caps)` when Kitty graphics is supported or a typed failure reason.
///
/// Emits zero escape bytes on non-TTY, backgrounded, or `TERM=dumb` sessions, and
/// always restores cooked `termios` byte-identically.
pub fn probe_visual_terminal() -> Result<TerminalCaps, VisualTerminalFailure> {
    probe_visual_terminal_with_min_size(1, 2)
}

fn probe_visual_terminal_with_min_size(
    min_cols: u16,
    min_rows: u16,
) -> Result<TerminalCaps, VisualTerminalFailure> {
    preflight_visual_terminal()?;

    let tty = sys::open_controlling_tty().map_err(|_| VisualTerminalFailure::NonTty)?;
    if !sys::is_foreground_tty(tty.as_fd()) {
        return Err(VisualTerminalFailure::Backgrounded);
    }
    let ws = sys::tty_window_size(tty.as_fd()).map_err(|_| VisualTerminalFailure::TooSmall)?;
    if ws.cols < min_cols || ws.rows < min_rows {
        return Err(VisualTerminalFailure::TooSmall);
    }

    let sig_pipe = SignalPipe::install().ok();
    let mut raw_guard =
        RawModeGuard::enter(tty.as_fd()).map_err(|_| VisualTerminalFailure::NonTty)?;
    let mut engine = ProtocolEngine::new();
    let started = Instant::now();
    let probe_bytes = engine.start_probe(0);
    let probed = {
        let mut stdout = io::stdout().lock();
        if stdout.write_all(&probe_bytes).is_err() || stdout.flush().is_err() {
            None
        } else {
            poll_capability_probe(&tty, sig_pipe.as_ref(), &mut engine, started)
                .ok()
                .flatten()
        }
    };
    let _ = raw_guard.restore();
    drop(sig_pipe);

    probed.ok_or_else(|| {
        if std::env::var_os("TMUX").is_some() {
            VisualTerminalFailure::Tmux
        } else {
            VisualTerminalFailure::UnsupportedKitty
        }
    })
}

/// Verifies Kitty graphics support for an explicit `--visual=<mode>` flag, failing
/// fast with [`UnsupportedVisualError`] (exit code 2) when unsupported.
pub fn require_visual_terminal(mode: &'static str) -> Result<TerminalCaps, UnsupportedVisualError> {
    let (min_cols, min_rows) = if mode == "interactive" {
        (10, super::presenter::STATUS_ROWS.saturating_add(1))
    } else {
        (1, 2)
    };
    probe_visual_terminal_with_min_size(min_cols, min_rows)
        .map_err(|reason| UnsupportedVisualError { mode, reason })
}

/// Probes Kitty graphics capability and renders an inline scrollback image.
///
/// Runs the `150 ms` `DA1`-fenced probe, invokes `render` to produce an opaque RGBA8
/// [`RasterImage`], transmits it inline over stdout, awaits the terminal's `OK` reply,
/// and parks the cursor below the image with byte-identical `termios` restoration.
///
/// Falls back cleanly to [`InlineOutcome::FallbackToText`] on any gate failure, timeout,
/// rejection, tiny pane, short write, or raster work-cap error.
pub fn render_inline_to_terminal<F>(
    desired_logical_height: f64,
    render: F,
) -> io::Result<InlineOutcome>
where
    F: FnOnce(
        &TerminalCaps,
        &mut InlineGeometry,
    ) -> Result<Option<RasterImage>, microscope_visual::Error>,
{
    if !inline_tty_preflight() {
        return Ok(InlineOutcome::FallbackToText);
    }

    let Ok(tty) = sys::open_controlling_tty() else {
        return Ok(InlineOutcome::FallbackToText);
    };
    if !sys::is_foreground_tty(tty.as_fd()) {
        return Ok(InlineOutcome::FallbackToText);
    }
    let Ok(ws) = sys::tty_window_size(tty.as_fd()) else {
        return Ok(InlineOutcome::FallbackToText);
    };
    if ws.cols == 0 || ws.rows < 2 {
        return Ok(InlineOutcome::FallbackToText);
    }

    let sig_pipe = SignalPipe::install().ok();
    let Ok(mut raw_guard) = RawModeGuard::enter(tty.as_fd()) else {
        return Ok(InlineOutcome::FallbackToText);
    };

    let outcome = run_inline_session(&tty, sig_pipe.as_ref(), ws, desired_logical_height, render);
    let _ = raw_guard.restore();
    drop(sig_pipe);
    outcome
}

fn run_inline_session<F>(
    tty: &std::fs::File,
    sig_pipe: Option<&SignalPipe>,
    ws: TtyWindowSize,
    desired_logical_height: f64,
    render: F,
) -> io::Result<InlineOutcome>
where
    F: FnOnce(
        &TerminalCaps,
        &mut InlineGeometry,
    ) -> Result<Option<RasterImage>, microscope_visual::Error>,
{
    let mut engine = ProtocolEngine::new();
    let started = Instant::now();
    let probe_bytes = engine.start_probe(0);

    let mut stdout = io::stdout().lock();
    if stdout.write_all(&probe_bytes).is_err() || stdout.flush().is_err() {
        return Ok(InlineOutcome::FallbackToText);
    }

    let Some(caps) = poll_capability_probe(tty, sig_pipe, &mut engine, started)? else {
        return Ok(InlineOutcome::FallbackToText);
    };

    let Some(mut geom) = compute_inline_geometry(ws, &caps, desired_logical_height) else {
        return Ok(InlineOutcome::FallbackToText);
    };

    let Ok(Some(img)) = render(&caps, &mut geom) else {
        return Ok(InlineOutcome::FallbackToText);
    };

    let Ok(Some((frame_id, placed_rows, wire))) = engine.prepare_inline_frame(
        &img.rgba,
        img.width,
        img.height,
        geom.cols,
        geom.rows,
        geom.ws_row,
    ) else {
        return Ok(InlineOutcome::FallbackToText);
    };

    if stdout.write_all(&wire).is_err() || stdout.flush().is_err() {
        // Best-effort abort any partial APC sequence and delete the owned frame ID.
        let _ = stdout.write_all(b"\x1b\\");
        if let Some(del) = engine.delete_owned_id(frame_id) {
            let _ = stdout.write_all(&del);
        }
        let _ = stdout.flush();
        return Ok(InlineOutcome::FallbackToText);
    }

    if await_frame_ack(tty, sig_pipe, &mut engine, started, frame_id) {
        let park = ProtocolEngine::park_below_inline(placed_rows);
        let _ = stdout.write_all(&park);
        let _ = stdout.flush();
        Ok(InlineOutcome::Rendered)
    } else {
        if let Some(del) = engine.delete_owned_id(frame_id) {
            let _ = stdout.write_all(&del);
            let _ = stdout.flush();
        }
        Ok(InlineOutcome::FallbackToText)
    }
}

fn poll_tty_or_abort(
    tty: &std::fs::File,
    sig_pipe: Option<&SignalPipe>,
    remaining: Duration,
) -> Option<bool> {
    let Some(sp) = sig_pipe else {
        return sys::poll_readable(tty.as_fd(), remaining).ok();
    };
    match sys::poll_two_fds(tty.as_fd(), sp.read_fd(), remaining) {
        Ok([false, false]) => Some(false),
        Ok([_, true]) => {
            if sp.drain_signals().iter().any(|s| {
                matches!(
                    s,
                    InteractiveSignal::Int | InteractiveSignal::Term | InteractiveSignal::Hup
                )
            }) {
                None
            } else {
                Some(false)
            }
        }
        Ok([true, false]) => Some(true),
        Err(_) => None,
    }
}

fn poll_capability_probe(
    tty: &std::fs::File,
    sig_pipe: Option<&SignalPipe>,
    engine: &mut ProtocolEngine,
    started: Instant,
) -> io::Result<Option<TerminalCaps>> {
    let deadline = Duration::from_millis(PROBE_TIMEOUT_MS);
    let mut read_buf = [0u8; 4_096];
    loop {
        let elapsed = started.elapsed();
        let now_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
        if let Some(EngineEvent::ProbeFinished(outcome)) = engine.tick(now_ms) {
            return Ok(match outcome {
                ProbeOutcome::Supported(caps) => Some(caps),
                ProbeOutcome::Unsupported => None,
            });
        }
        let remaining = deadline.saturating_sub(elapsed);
        if remaining.is_zero() {
            return Ok(None);
        }
        match poll_tty_or_abort(tty, sig_pipe, remaining) {
            Some(false) => continue,
            Some(true) => {}
            None => return Ok(None),
        }
        let n = match sys::read_fd(tty.as_fd(), &mut read_buf) {
            Ok(0) => return Ok(None),
            Ok(n) => n,
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted
                    || e.kind() == io::ErrorKind::WouldBlock =>
            {
                continue;
            }
            Err(_) => return Ok(None),
        };
        let Some(slice) = read_buf.get(..n) else {
            return Ok(None);
        };
        let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        for ev in engine.feed(slice, now_ms) {
            if ev == EngineEvent::ProbeFinished(ProbeOutcome::Unsupported) {
                return Ok(None);
            }
        }
        if let Some(caps) = engine.capabilities() {
            return Ok(Some(caps));
        }
    }
}

fn await_frame_ack(
    tty: &std::fs::File,
    sig_pipe: Option<&SignalPipe>,
    engine: &mut ProtocolEngine,
    started: Instant,
    frame_id: u32,
) -> bool {
    let ack_started = Instant::now();
    let mut read_buf = [0u8; 4_096];
    loop {
        let elapsed = ack_started.elapsed();
        if elapsed >= INLINE_ACK_TIMEOUT {
            return false;
        }
        let remaining = INLINE_ACK_TIMEOUT.saturating_sub(elapsed);
        match poll_tty_or_abort(tty, sig_pipe, remaining) {
            Some(false) => continue,
            Some(true) => {}
            None => return false,
        }
        let n = match sys::read_fd(tty.as_fd(), &mut read_buf) {
            Ok(0) => return false,
            Ok(n) => n,
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted
                    || e.kind() == io::ErrorKind::WouldBlock =>
            {
                continue;
            }
            Err(_) => return false,
        };
        let Some(slice) = read_buf.get(..n) else {
            return false;
        };
        let now_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        for ev in engine.feed(slice, now_ms) {
            if let EngineEvent::FrameAck { id, ok, .. } = ev
                && id == frame_id
            {
                return ok;
            }
        }
    }
}
