//! Sans-I/O Kitty protocol state machine handling capability negotiation,
//! inline placement encoding, owned-ID accounting, and reply correlation.

use microscope_visual::ThemeMode;

use super::encode::{
    KittyFormat, build_probe_sequence, clamp_inline_rows, encode_delete_id, encode_inline_frame,
    encode_inline_park_below, high_byte_id_from_raw, random_image_id,
};
use super::parser::{TermEvent, TerminalParser};

/// Hard deadline for the batched `DA1`-fenced capability probe (`150 ms`).
pub const PROBE_TIMEOUT_MS: u64 = 150;

/// Terminal capabilities resolved by the capability probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalCaps {
    /// Preferred wire image format (`Png` if PNG probe succeeded, else `ZlibRgba`).
    pub format: KittyFormat,
    /// Cell pixel size `(width_px, height_px)` reported by `CSI 16 t`, if answered.
    pub cell_px: Option<(u16, u16)>,
    /// Text-area pixel size `(width_px, height_px)` reported by `CSI 14 t`, if answered.
    pub area_px: Option<(u16, u16)>,
    /// Whether `DECRQM ?1016` reported SGR-Pixel mouse support (`value == 1 || value == 2`).
    pub pixel_mouse: bool,
    /// Theme reported by `CSI ? 996 n` (defaults to `ThemeMode::Dark` when unanswered).
    pub theme: ThemeMode,
    /// Whether Kitty keyboard protocol query (`CSI ? u`) was answered.
    pub kitty_keyboard: bool,
}

/// Outcome of the `150 ms` `DA1`-fenced capability probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProbeOutcome {
    Supported(TerminalCaps),
    Unsupported,
}

/// Events emitted by [`ProtocolEngine`] as terminal bytes arrive or time advances.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineEvent {
    ProbeFinished(ProbeOutcome),
    FrameAck { id: u32, ok: bool, message: String },
    Input(TermEvent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeState {
    Idle,
    Probing {
        started_ms: u64,
        rgb_id: u32,
        png_id: u32,
        rgb_reply: Option<bool>,
        png_reply: Option<bool>,
    },
    Done(ProbeOutcome),
}

/// Pure Sans-I/O Kitty protocol engine (zero syscalls, deterministic clock).
pub struct ProtocolEngine {
    parser: TerminalParser,
    probe: ProbeState,
    cell_px: Option<(u16, u16)>,
    area_px: Option<(u16, u16)>,
    pixel_mouse: bool,
    theme: ThemeMode,
    kitty_keyboard: bool,
    next_id_seed: Option<u32>,
    owned_ids: Vec<u32>,
    inflight_id: Option<u32>,
}

impl Default for ProtocolEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl ProtocolEngine {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            parser: TerminalParser::new(),
            probe: ProbeState::Idle,
            cell_px: None,
            area_px: None,
            pixel_mouse: false,
            theme: ThemeMode::Dark,
            kitty_keyboard: false,
            next_id_seed: None,
            owned_ids: Vec::new(),
            inflight_id: None,
        }
    }

    /// Creates a deterministic engine seeded with `seed` (for tests and `prop_state_machine!`).
    #[must_use]
    pub const fn with_deterministic_seed(seed: u32) -> Self {
        let mut engine = Self::new();
        engine.next_id_seed = Some(seed);
        engine
    }

    fn next_high_byte_id(&mut self) -> u32 {
        self.next_id_seed
            .as_mut()
            .map_or_else(random_image_id, |s| {
                *s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                high_byte_id_from_raw(*s)
            })
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_high_byte_id();
        if !self.owned_ids.contains(&id) {
            self.owned_ids.push(id);
        }
        id
    }

    /// Returns all image IDs allocated and owned by this engine (all `>= 0x0100_0000`).
    #[must_use]
    pub fn owned_ids(&self) -> &[u32] {
        &self.owned_ids
    }

    /// Allocates and tracks a new high-byte owned image ID for alt-screen rendering.
    pub fn alloc_owned_id(&mut self) -> u32 {
        self.alloc_id()
    }

    /// Marks `id` as the currently in-flight image awaiting a matching `FrameAck`.
    pub const fn set_inflight_id(&mut self, id: Option<u32>) {
        self.inflight_id = id;
    }

    /// Returns the currently negotiated theme (updated live by `?2031h` `CSI ? 997 n`).
    #[must_use]
    pub const fn theme(&self) -> ThemeMode {
        self.theme
    }

    /// Returns resolved capabilities once probing completes successfully.
    #[must_use]
    pub const fn capabilities(&self) -> Option<TerminalCaps> {
        match self.probe {
            ProbeState::Done(ProbeOutcome::Supported(caps)) => Some(caps),
            _ => None,
        }
    }

    /// Returns the currently in-flight image ID awaiting a Kitty `OK` reply, if any.
    #[must_use]
    pub const fn inflight_id(&self) -> Option<u32> {
        self.inflight_id
    }

    /// Begins the `150 ms` `DA1`-fenced capability probe and returns the exact bytes to write.
    pub fn start_probe(&mut self, now_ms: u64) -> Vec<u8> {
        self.cell_px = None;
        self.area_px = None;
        self.pixel_mouse = false;
        self.theme = ThemeMode::Dark;
        self.kitty_keyboard = false;

        // `a=q` queries never store images, so do not register probe IDs in `owned_ids`.
        let rgb_id = self.next_high_byte_id();
        let mut png_id = self.next_high_byte_id();
        if png_id == rgb_id {
            png_id = high_byte_id_from_raw(rgb_id.wrapping_add(1));
        }
        self.probe = ProbeState::Probing {
            started_ms: now_ms,
            rgb_id,
            png_id,
            rgb_reply: None,
            png_reply: None,
        };
        build_probe_sequence(rgb_id, png_id)
    }

    /// Feeds raw bytes read from the PTY at monotonic timestamp `now_ms`.
    pub fn feed(&mut self, bytes: &[u8], now_ms: u64) -> Vec<EngineEvent> {
        let mut parsed = Vec::new();
        self.parser.feed(bytes, &mut parsed);
        let mut out = Vec::new();
        for ev in parsed {
            self.handle_term_event(ev, &mut out);
        }
        if let Some(ev) = self.tick(now_ms) {
            out.push(ev);
        }
        out
    }

    /// Advances the monotonic clock and resolves the probe if the `150 ms` deadline elapsed.
    pub const fn tick(&mut self, now_ms: u64) -> Option<EngineEvent> {
        let ProbeState::Probing {
            started_ms,
            rgb_reply,
            png_reply,
            ..
        } = self.probe
        else {
            return None;
        };
        if now_ms.saturating_sub(started_ms) < PROBE_TIMEOUT_MS {
            return None;
        }
        let outcome = self.resolve_probe_outcome(rgb_reply, png_reply);
        self.probe = ProbeState::Done(outcome);
        Some(EngineEvent::ProbeFinished(outcome))
    }

    /// Flushes a standalone pending `Esc` key when no CSI/APC bytes follow.
    pub fn flush_pending_esc(&mut self) -> Vec<EngineEvent> {
        let mut parsed = Vec::new();
        self.parser.flush_pending_esc(&mut parsed);
        parsed.into_iter().map(EngineEvent::Input).collect()
    }

    /// Returns `true` iff the streaming parser is currently holding a solitary `ESC` byte.
    #[must_use]
    pub const fn has_pending_esc(&self) -> bool {
        self.parser.has_pending_esc()
    }

    /// Encodes an inline scrollback frame using the negotiated format (`f=100` PNG or
    /// `f=32,o=z` zlib RGBA8), clamping `desired_rows` to `ws_row.saturating_sub(1)`.
    ///
    /// Returns `Ok(None)` when the pane is too small (`ws_row < 2`) or capabilities are
    /// unsupported.
    pub fn prepare_inline_frame(
        &mut self,
        rgba: &[u8],
        width: u32,
        height: u32,
        cols: u16,
        desired_rows: u16,
        ws_row: u16,
    ) -> Result<Option<(u32, u16, Vec<u8>)>, microscope_visual::Error> {
        let Some(caps) = self.capabilities() else {
            return Ok(None);
        };
        if cols == 0 || width == 0 || height == 0 {
            return Ok(None);
        }
        let Some(rows) = clamp_inline_rows(desired_rows, ws_row) else {
            return Ok(None);
        };
        let payload = match caps.format {
            KittyFormat::Png => microscope_visual::encode_rgba_png(width, height, rgba)?,
            KittyFormat::ZlibRgba => microscope_visual::encode_rgba_zlib(rgba)?,
        };
        let id = self.alloc_id();
        self.inflight_id = Some(id);
        let bytes = encode_inline_frame(id, caps.format, width, height, cols, rows, &payload);
        Ok(Some((id, rows, bytes)))
    }

    /// Encodes cursor parking below an inline image once its `OK` reply has arrived.
    #[must_use]
    pub fn park_below_inline(rows: u16) -> Vec<u8> {
        encode_inline_park_below(rows)
    }

    /// Builds quiet delete sequences for a specific owned image ID (never foreign IDs).
    #[must_use]
    pub fn delete_owned_id(&mut self, id: u32) -> Option<Vec<u8>> {
        let pos = self.owned_ids.iter().position(|&x| x == id)?;
        self.owned_ids.swap_remove(pos);
        Some(encode_delete_id(id))
    }

    /// Builds quiet delete sequences for every image ID owned by this engine.
    #[must_use]
    pub fn delete_all_owned(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        for id in self.owned_ids.drain(..) {
            out.extend_from_slice(&encode_delete_id(id));
        }
        out
    }

    fn handle_term_event(&mut self, ev: TermEvent, out: &mut Vec<EngineEvent>) {
        match ev {
            TermEvent::CellPixelSize {
                height_px,
                width_px,
            } => {
                if width_px > 0 && height_px > 0 {
                    self.cell_px = Some((width_px, height_px));
                }
                if matches!(self.probe, ProbeState::Done(_)) {
                    out.push(EngineEvent::Input(ev));
                }
            }
            TermEvent::AreaPixelSize {
                height_px,
                width_px,
            } => {
                if width_px > 0 && height_px > 0 {
                    self.area_px = Some((width_px, height_px));
                }
                if matches!(self.probe, ProbeState::Done(_)) {
                    out.push(EngineEvent::Input(ev));
                }
            }
            TermEvent::Decrqm { mode: 1016, value } => {
                self.pixel_mouse = value == 1 || value == 2;
            }
            TermEvent::ColorScheme { dark } => {
                self.theme = if dark {
                    ThemeMode::Dark
                } else {
                    ThemeMode::Light
                };
                if matches!(self.probe, ProbeState::Done(_)) {
                    out.push(EngineEvent::Input(ev));
                }
            }
            TermEvent::KittyKeyboardFlags(_) => {
                self.kitty_keyboard = true;
            }
            TermEvent::KittyReply { id, ok, message } => {
                if let ProbeState::Probing {
                    started_ms,
                    rgb_id,
                    png_id,
                    mut rgb_reply,
                    mut png_reply,
                } = self.probe
                {
                    if id == Some(rgb_id) {
                        rgb_reply = Some(ok);
                    } else if id == Some(png_id) {
                        png_reply = Some(ok);
                    } else {
                        // Ignore foreign/stale Kitty replies from other IDs.
                        return;
                    }
                    self.probe = ProbeState::Probing {
                        started_ms,
                        rgb_id,
                        png_id,
                        rgb_reply,
                        png_reply,
                    };
                    return;
                }

                // Outside probing: correlate strictly against our in-flight image ID.
                if let Some(expected_id) = self.inflight_id
                    && id == Some(expected_id)
                {
                    self.inflight_id = None;
                    out.push(EngineEvent::FrameAck {
                        id: expected_id,
                        ok,
                        message,
                    });
                }
            }
            TermEvent::Da1 => {
                if let ProbeState::Probing {
                    rgb_reply,
                    png_reply,
                    ..
                } = self.probe
                {
                    // Accept DA1 as end-of-batch ONLY after receiving at least one matching
                    // graphics reply so stale pre-existing DA1 bytes cannot abort probing early.
                    if rgb_reply.is_some() || png_reply.is_some() {
                        let outcome = self.resolve_probe_outcome(rgb_reply, png_reply);
                        self.probe = ProbeState::Done(outcome);
                        out.push(EngineEvent::ProbeFinished(outcome));
                    }
                }
            }
            other => {
                if matches!(self.probe, ProbeState::Done(_)) {
                    out.push(EngineEvent::Input(other));
                }
            }
        }
    }

    const fn resolve_probe_outcome(
        &self,
        rgb_reply: Option<bool>,
        png_reply: Option<bool>,
    ) -> ProbeOutcome {
        let format = if matches!(png_reply, Some(true)) {
            KittyFormat::Png
        } else if matches!(rgb_reply, Some(true)) {
            KittyFormat::ZlibRgba
        } else {
            return ProbeOutcome::Unsupported;
        };
        ProbeOutcome::Supported(TerminalCaps {
            format,
            cell_px: self.cell_px,
            area_px: self.area_px,
            pixel_mouse: self.pixel_mouse,
            theme: self.theme,
            kitty_keyboard: self.kitty_keyboard,
        })
    }
}
