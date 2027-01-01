//! Sans-I/O interactive alt-screen presenter enforcing 1-in-flight / 1-pending
//! full-frame replacement flow control, owned-ID cleanup, and sanitized status strips.

use microscope_visual::ThemeMode;

use super::encode::{
    KittyFormat, encode_alt_frame, encode_enter_alt_modes, encode_leave_alt_modes,
    encode_status_strip,
};
use super::engine::{EngineEvent, ProtocolEngine, TerminalCaps};
use super::parser::{MouseEvent, TermEvent};

/// Default fallback cell pixel size when neither `CSI 16 t` nor `TIOCGWINSZ` reports pixels.
const DEFAULT_CELL_W_PX: u16 = 9;
const DEFAULT_CELL_H_PX: u16 = 18;

/// Number of bottom plain-text readout rows reserved below the interactive chart.
pub const STATUS_ROWS: u16 = 2;

/// Unique key identifying a rendered interactive frame.
///
/// Newer keys coalesce over older pending keys in the 1-pending slot so rapid
/// resizes, scrolls, or pointer sweeps never queue stale frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderKey {
    pub data_rev: u64,
    pub cols: u16,
    pub chart_rows: u16,
    pub cell_w_px: u16,
    pub cell_h_px: u16,
    pub scale_x10: u16,
    pub theme: ThemeMode,
}

impl RenderKey {
    /// Computes the logical drawing viewport `(width, height)` and backing scale.
    #[must_use]
    pub fn logical_viewport(self) -> (f64, f64, f32) {
        let scale = f32::from(self.scale_x10) / 10.0;
        let scale_f64 = f64::from(scale).max(1.0);
        let cw = f64::from(self.cell_w_px.max(1)) / scale_f64;
        let ch = f64::from(self.cell_h_px.max(1)) / scale_f64;
        let width = (f64::from(self.cols) * cw).clamp(160.0, 4096.0);
        let height = (f64::from(self.chart_rows) * ch).clamp(44.0, 4096.0);
        (width, height, scale)
    }
}

/// Default probe RTT threshold (ms) above which Retina `2.0x` automatically steps
/// down to `1.0x` to keep remote SSH dashboard scrolling crisp unless overridden.
pub const RTT_DOWNSCALE_THRESHOLD_MS: f64 = 20.0;

/// Computes the effective backing pixel scale (`10` = `1.0x`, `20` = `2.0x`).
#[must_use]
pub fn effective_scale_x10(
    cell_h_px: u16,
    scale_override: Option<u8>,
    probe_rtt_ms: Option<f64>,
    rtt_downscale_ms: Option<f64>,
) -> u16 {
    if let Some(scale) = scale_override {
        return if scale >= 2 { 20 } else { 10 };
    }
    if let (Some(rtt), Some(threshold)) = (probe_rtt_ms, rtt_downscale_ms)
        && rtt.is_finite()
        && threshold.is_finite()
        && rtt > threshold
    {
        return 10;
    }
    if cell_h_px >= 28 { 20 } else { 10 }
}

/// Computes cell pixel dimensions and effective backing scale (`10` or `20`) from
/// probed capabilities, `TIOCGWINSZ` geometry, optional `--scale` override, and
/// measured probe RTT.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "pure geometry helper combining winsize, probed caps, and RTT/scale overrides"
)]
pub fn resolve_cell_metrics_with_scale(
    cols: u16,
    rows: u16,
    xpixel: u16,
    ypixel: u16,
    caps: &TerminalCaps,
    scale_override: Option<u8>,
    probe_rtt_ms: Option<f64>,
    rtt_downscale_ms: Option<f64>,
) -> (u16, u16, u16) {
    let (cw, ch) = if let Some((w, h)) = caps.cell_px {
        (w.max(1), h.max(1))
    } else if let Some((aw, ah)) = caps.area_px
        && cols > 0
        && rows > 0
    {
        ((aw / cols).max(1), (ah / rows).max(1))
    } else if xpixel > 0 && ypixel > 0 && cols > 0 && rows > 0 {
        ((xpixel / cols).max(1), (ypixel / rows).max(1))
    } else {
        (DEFAULT_CELL_W_PX, DEFAULT_CELL_H_PX)
    };
    let scale_x10 = effective_scale_x10(ch, scale_override, probe_rtt_ms, rtt_downscale_ms);
    (cw, ch, scale_x10)
}

/// Computes cell pixel dimensions and Retina scale (`1.0` or `2.0`) from probed
/// capabilities and `TIOCGWINSZ` geometry.
#[must_use]
pub fn resolve_cell_metrics(
    cols: u16,
    rows: u16,
    xpixel: u16,
    ypixel: u16,
    caps: &TerminalCaps,
) -> (u16, u16, u16) {
    resolve_cell_metrics_with_scale(cols, rows, xpixel, ypixel, caps, None, None, None)
}

/// Maps a terminal SGR mouse event (`?1016` pixel coordinates or 1-based cell
/// coordinates) into logical drawing coordinates `(x, y)` inside the chart region.
///
/// Returns `None` if the pointer lies outside the chart area (e.g. on the bottom
/// status strip rows).
#[must_use]
pub fn map_mouse_to_logical(
    ev: MouseEvent,
    pixel_mouse: bool,
    key: RenderKey,
) -> Option<(f64, f64)> {
    let (logical_w, logical_h, _) = key.logical_viewport();
    map_mouse(ev, pixel_mouse, key, logical_w, logical_h)
}

pub(super) fn map_mouse(
    ev: MouseEvent,
    pixel_mouse: bool,
    key: RenderKey,
    logical_w: f64,
    logical_h: f64,
) -> Option<(f64, f64)> {
    let chart_dev_height = f64::from(key.chart_rows) * f64::from(key.cell_h_px.max(1));
    let chart_dev_width = f64::from(key.cols) * f64::from(key.cell_w_px.max(1));
    if chart_dev_width <= 0.0 || chart_dev_height <= 0.0 {
        return None;
    }

    let (dev_x, dev_y) = if pixel_mouse {
        // SGR-Pixel (?1016) reports 1-based device pixel coordinates.
        (
            f64::from(ev.x.saturating_sub(1)),
            f64::from(ev.y.saturating_sub(1)),
        )
    } else {
        // Standard SGR (?1006) reports 1-based cell column/row coordinates.
        let col = f64::from(ev.x.saturating_sub(1));
        let row = f64::from(ev.y.saturating_sub(1));
        (
            (col + 0.5) * f64::from(key.cell_w_px.max(1)),
            (row + 0.5) * f64::from(key.cell_h_px.max(1)),
        )
    };

    if dev_x < 0.0 || dev_y < 0.0 || dev_x >= chart_dev_width || dev_y >= chart_dev_height {
        return None;
    }
    Some((
        (dev_x / chart_dev_width) * logical_w,
        (dev_y / chart_dev_height) * logical_h,
    ))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct InFlightFrame {
    id: u32,
    key: RenderKey,
}

/// Pure Sans-I/O state machine managing interactive alt-screen frames,
/// 1-in-flight / 1-pending backpressure, owned-ID retirement, and status strips.
pub struct InteractivePresenter {
    engine: ProtocolEngine,
    caps: TerminalCaps,
    displayed_id: Option<u32>,
    inflight: Option<InFlightFrame>,
    pending: Option<RenderKey>,
    worker_busy: bool,
    last_submitted_key: Option<RenderKey>,
}

impl InteractivePresenter {
    /// Creates an interactive presenter from an already-probed [`ProtocolEngine`].
    #[must_use]
    pub const fn new(engine: ProtocolEngine, caps: TerminalCaps) -> Self {
        Self {
            engine,
            caps,
            displayed_id: None,
            inflight: None,
            pending: None,
            worker_busy: false,
            last_submitted_key: None,
        }
    }

    /// Returns the negotiated terminal capabilities.
    #[must_use]
    pub const fn caps(&self) -> TerminalCaps {
        self.caps
    }

    /// Updates capabilities after a `SIGCONT` re-probe.
    pub const fn update_caps(&mut self, caps: TerminalCaps) {
        self.caps = caps;
    }

    /// Returns the currently displayed image ID, if any.
    #[must_use]
    pub const fn displayed_id(&self) -> Option<u32> {
        self.displayed_id
    }

    /// Returns the currently in-flight image ID awaiting a Kitty `OK` reply, if any.
    #[must_use]
    pub fn inflight_id(&self) -> Option<u32> {
        self.inflight.map(|f| f.id)
    }

    /// Returns the coalesced pending render key waiting for the worker/terminal, if any.
    #[must_use]
    pub const fn pending_key(&self) -> Option<RenderKey> {
        self.pending
    }

    /// Returns `true` if a render job is currently executing on the worker thread.
    #[must_use]
    pub const fn is_worker_busy(&self) -> bool {
        self.worker_busy
    }

    /// Returns the owned image IDs tracked by the underlying protocol engine.
    #[must_use]
    pub fn owned_ids(&self) -> &[u32] {
        self.engine.owned_ids()
    }

    /// Returns the exact bytes to enter alt-screen and interactive terminal modes.
    #[must_use]
    pub fn enter_modes_bytes(&self) -> Vec<u8> {
        encode_enter_alt_modes(self.caps.pixel_mouse, self.caps.kitty_keyboard)
    }

    /// Returns the exact bytes to delete all owned placements and pop modes in reverse order.
    #[must_use]
    pub fn leave_modes_bytes(&mut self) -> Vec<u8> {
        let ids: Vec<u32> = self.engine.owned_ids().to_vec();
        let _ = self.engine.delete_all_owned();
        self.displayed_id = None;
        self.inflight = None;
        self.engine.set_inflight_id(None);
        encode_leave_alt_modes(self.caps.pixel_mouse, self.caps.kitty_keyboard, &ids)
    }

    /// Requests rendering `key`.
    ///
    /// Returns `Some(key)` immediately if neither a render worker job nor a wire
    /// frame is currently in flight; otherwise coalesces `key` into the single
    /// 1-pending slot (dropping any older unstarted key).
    pub fn request_render(&mut self, key: RenderKey) -> Option<RenderKey> {
        if self.last_submitted_key == Some(key) && self.pending.is_none() {
            return None;
        }
        if !self.worker_busy && self.inflight.is_none() {
            self.pending = None;
            self.worker_busy = true;
            self.last_submitted_key = Some(key);
            Some(key)
        } else {
            self.pending = Some(key);
            None
        }
    }

    /// Cancels an active worker job (e.g. if rendering failed) and returns any
    /// coalesced pending render key ready to run next.
    pub fn on_worker_aborted(&mut self) -> Option<RenderKey> {
        self.worker_busy = false;
        self.try_dispatch_pending()
    }

    /// Encodes a worker-produced compressed payload (`Png` or `ZlibRgba`) as a
    /// full-frame alt-screen Kitty APC replacement anchored at `CSI 1;1H`.
    ///
    /// Enforces strictly `<= 1` in-flight frame: returns `None` if an earlier frame
    /// is still awaiting its ACK (re-queueing `key` into the 1-pending slot).
    #[must_use]
    pub fn transmit_rendered_frame(
        &mut self,
        key: RenderKey,
        width: u32,
        height: u32,
        encoded_payload: &[u8],
    ) -> Option<(u32, Vec<u8>)> {
        self.worker_busy = false;
        if self.inflight.is_some() {
            self.pending = Some(key);
            return None;
        }
        let id = self.engine.alloc_owned_id();
        self.inflight = Some(InFlightFrame { id, key });
        self.engine.set_inflight_id(Some(id));
        let wire = encode_alt_frame(
            id,
            self.caps.format,
            width,
            height,
            key.cols,
            key.chart_rows,
            encoded_payload,
        );
        Some((id, wire))
    }

    /// Encodes raw RGBA8 pixels directly (convenience helper for Sans-I/O tests).
    pub fn transmit_rgba_frame(
        &mut self,
        key: RenderKey,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Result<Option<(u32, Vec<u8>)>, microscope_visual::Error> {
        let payload = match self.caps.format {
            KittyFormat::Png => microscope_visual::encode_rgba_png(width, height, rgba)?,
            KittyFormat::ZlibRgba => microscope_visual::encode_rgba_zlib(rgba)?,
        };
        Ok(self.transmit_rendered_frame(key, width, height, &payload))
    }

    /// Feeds raw PTY input/reply bytes, retiring replaced image IDs on matching
    /// `FrameAck`s and updating live `?2031h` theme notifications, WITHOUT
    /// prematurely popping any pending render key.
    ///
    /// Callers in an interactive event loop should drain all available TTY bytes
    /// with this method, apply all resulting input events to the controller, and
    /// only then call [`request_render`](Self::request_render) or
    /// [`take_pending_if_idle`](Self::take_pending_if_idle) so scroll/key bursts
    /// never dispatch a stale pre-input frame.
    pub fn feed_pty_deferred(&mut self, bytes: &[u8], now_ms: u64) -> (Vec<u8>, Vec<TermEvent>) {
        let events = self.engine.feed(bytes, now_ms);
        let mut cleanup = Vec::new();
        let mut inputs = Vec::new();

        for ev in events {
            match ev {
                EngineEvent::FrameAck { id, ok, .. } => {
                    if let Some(inflight) = self.inflight
                        && inflight.id == id
                    {
                        self.inflight = None;
                        if ok {
                            if let Some(old_id) = self.displayed_id.replace(id)
                                && old_id != id
                                && let Some(del) = self.engine.delete_owned_id(old_id)
                            {
                                cleanup.extend_from_slice(&del);
                            }
                        } else if let Some(del) = self.engine.delete_owned_id(id) {
                            cleanup.extend_from_slice(&del);
                        }
                    }
                }
                EngineEvent::Input(term_ev) => {
                    if let TermEvent::ColorScheme { dark } = term_ev {
                        self.caps.theme = if dark {
                            ThemeMode::Dark
                        } else {
                            ThemeMode::Light
                        };
                    }
                    inputs.push(term_ev);
                }
                EngineEvent::ProbeFinished(_) => {}
            }
        }
        (cleanup, inputs)
    }

    /// Pops and marks active the coalesced pending render key if neither a worker
    /// job nor a wire frame is currently in flight.
    pub fn take_pending_if_idle(&mut self) -> Option<RenderKey> {
        self.try_dispatch_pending()
    }

    /// Feeds raw PTY input/reply bytes, retiring replaced image IDs on matching
    /// `FrameAck`s, updating live `?2031h` theme notifications, and returning:
    /// `(cleanup_wire_bytes, next_render_key_to_dispatch, input_events)`.
    pub fn feed_pty(
        &mut self,
        bytes: &[u8],
        now_ms: u64,
    ) -> (Vec<u8>, Option<RenderKey>, Vec<TermEvent>) {
        let (cleanup, inputs) = self.feed_pty_deferred(bytes, now_ms);
        let next_job = self.try_dispatch_pending();
        (cleanup, next_job, inputs)
    }

    /// Flushes a standalone pending `Esc` key when no follow-up escape bytes arrive.
    pub fn flush_pending_esc(&mut self) -> Vec<TermEvent> {
        self.engine
            .flush_pending_esc()
            .into_iter()
            .filter_map(|e| match e {
                EngineEvent::Input(ev) => Some(ev),
                _ => None,
            })
            .collect()
    }

    /// Returns `true` iff the parser currently holds an unfinished solitary `ESC` byte.
    #[must_use]
    pub const fn has_pending_esc(&self) -> bool {
        self.engine.has_pending_esc()
    }

    /// Handles `SIGTSTP` suspension: clears in-flight/displayed/pending state and emits
    /// reverse-order teardown bytes deleting all owned images without touching foreign IDs.
    #[must_use]
    pub fn on_suspend(&mut self) -> Vec<u8> {
        self.worker_busy = false;
        self.pending = None;
        self.last_submitted_key = None;
        self.leave_modes_bytes()
    }

    /// Builds sanitized 1–2 line plain-text bottom readout bytes positioned below the chart.
    #[must_use]
    pub fn status_strip_bytes(
        chart_rows: u16,
        cols: u16,
        line1: &str,
        line2: Option<&str>,
    ) -> Vec<u8> {
        encode_status_strip(chart_rows, cols, line1, line2)
    }

    fn try_dispatch_pending(&mut self) -> Option<RenderKey> {
        if self.worker_busy || self.inflight.is_some() {
            return None;
        }
        let next = self.pending.take()?;
        self.worker_busy = true;
        self.last_submitted_key = Some(next);
        Some(next)
    }
}
